//! Per-session handler factories extracted from `go_online`'s serve loop. Each
//! `make_*` builds and returns the same inline closure the host wired before, so
//! behavior is identical; `spawn_loopback_audio` is the Windows WASAPI helper
//! `make_on_stream` calls within this module.

use super::*;

/// In-process Opus/RTP encoder for the system-mix audio (Windows process loopback, macOS
/// ScreenCaptureKit, Linux `parec`) — no ffmpeg in the audio path.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[cfg_attr(not(windows), allow(dead_code))]
mod opus_rtp;
/// Its multistream encoder, for 5.1 and 7.1.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod opus_ms;
/// Multichannel PCM to the layout a client asked for.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[cfg_attr(not(windows), allow(dead_code))]
mod remix;
/// The system sound on Windows in the channels the output has, following them.
#[cfg(windows)]
mod surround_win;
/// A capture device picked by name.
#[cfg(any(windows, target_os = "macos"))]
mod named_source;

/// The default endpoint's loopback for the in-process encoder (no ffmpeg on the machine).
#[cfg(any(windows, test))]
mod endpoint_pcm;
/// DualSense-aware capture: the default endpoint's loopback while a virtual pad is plugged, so
/// the pad's own speaker/haptics audio stays out of the stream (process loopback otherwise).
#[cfg(windows)]
mod ds5_route;
/// Audio → App sounds: the system audio with some apps left out (every other app captured on
/// its own and summed).
#[cfg(windows)]
mod app_mix;

/// Windows: stream the host's system audio via **WASAPI loopback** (no
/// `virtual-audio-capturer` / Stereo Mix device required). Spawns the encoder ffmpeg
/// reading raw PCM on stdin (Opus/RTP to `dest`) plus a capture thread that feeds it
/// the default render endpoint's loopback. The ffmpeg is tracked in `procs`, so a
/// (re-)stream or session teardown kills it — which ends the capture thread via the
/// broken pipe. Returns whether it started (callers fall back to the dshow path).
///
/// `pinned_default` is the virtual-sink device-id when the host-silent sink redirect
/// is active for this stream (`Some` = the loopback re-asserts that id as the OS
/// default on every reinit so it keeps tapping the virtual sink — review HIGH-2);
/// `None` when not redirecting (or the mute-fallback path). `req_layout` is the
/// negotiated channel layout — the encode layout derives from the live endpoint's
/// real channel count but is CLAMPED to it (we never encode more channels than the
/// client asked for, even if the endpoint mix is wider).
#[cfg(windows)]
pub(super) fn spawn_loopback_audio(
	procs: &Arc<Mutex<Vec<Child>>>,
	ffmpeg: &str,
	dest: &str,
	pinned_default: Option<String>,
	req_layout: pulsar_core::audio::ChannelLayout,
	quality: pulsar_core::audio::AudioQuality,
	epoch: &crate::process::ProcEpoch,
) -> bool {
	// Without an ffmpeg CLI: the same endpoint in stereo through the in-process encoder.
	if !crate::process::ffmpeg_runs(ffmpeg) {
		return endpoint_pcm::start(dest, pinned_default, quality, epoch);
	}
	use pulsar_core::audio::LoopbackFormat;
	use std::process::Stdio;
	// Read the format of the SAME endpoint the capture will tap: the pinned virtual sink
	// (host-silent) when set, else the OS default. Matching them keeps ffmpeg's -f/-ar/-ac
	// in lockstep with the PCM the loopback writes (and dodges the SetDefaultEndpoint
	// propagation race that querying the default right after a redirect would hit).
	let fmt = match pulsar_core::audio::loopback_format(pinned_default.as_deref()) {
		Ok(f) => f,
		Err(_) => {
			return false;
		}
	};
	// Build + spawn the encoder ffmpeg for a given loopback format. Returned so the capture
	// thread can RESPAWN it when the default render endpoint changes to one with a different
	// mix format (sample rate / channels / bit depth) mid-session: ffmpeg's -f/-ar/-ac are
	// fixed for its lifetime, so the re-opened device's PCM would otherwise be parsed wrong
	// (garbled / wrong-pitch audio for the rest of the session). On respawn the encode layout
	// is re-derived from the new channel count too.
	let ffmpeg_owned = ffmpeg.to_string();
	let dest_owned = dest.to_string();
	let spawn_encoder = move |fmt: LoopbackFormat| -> Option<(Child, std::process::ChildStdin)> {
		let mut args: Vec<String> = vec![
			"-hide_banner".into(),
			"-loglevel".into(),
			"error".into(),
			// Read the raw PCM pipe with NO input buffering / NO startup probe: ffmpeg would
			// otherwise read + hold a chunk to "analyze" the stream (plus whatever burst the
			// WASAPI loopback delivers at open) before emitting the first packet, baking a
			// fixed audio delay behind the ultra-low-latency video for the whole session.
			"-fflags".into(),
			"nobuffer".into(),
			"-probesize".into(),
			"32".into(),
			"-analyzeduration".into(),
			"0".into(),
			"-f".into(),
			fmt.ffmpeg_sample_fmt().into(),
			"-ar".into(),
			fmt.rate.to_string(),
			"-ac".into(),
			fmt.channels.to_string(),
			"-i".into(),
			"pipe:0".into(),
		];
		// Encode at the layout the loopback endpoint actually delivers: the WASAPI mix
		// format's channel count (`fmt.channels`) is authoritative — a 5.1/7.1 endpoint
		// streams 6/8 real channels, a stereo one 2 — so derive the Opus layout from it
		// rather than blindly trusting the request, which would make ffmpeg up/down-mix
		// silently (e.g. -ac 6 over a 2-channel capture = 4 silent surround channels).
		let endpoint_layout = match fmt.channels {
			6 => pulsar_core::audio::ChannelLayout::Surround51,
			8 => pulsar_core::audio::ChannelLayout::Surround71,
			_ => pulsar_core::audio::ChannelLayout::Stereo,
		};
		// Clamp to the negotiated request: never encode MORE channels than the client asked
		// for (a stereo client must get stereo even off a 5.1 endpoint), but never claim more
		// than the endpoint actually delivers either. The redirect already set the virtual
		// sink's format to `req_layout`, so on the host-silent path these usually agree.
		let cap_layout = if (req_layout.channels()) < endpoint_layout.channels() {
			req_layout
		} else {
			endpoint_layout
		};
		args.extend(pulsar_core::audio::opus_rtp_output_quality(&dest_owned, cap_layout, quality));
		let mut cmd = std::process::Command::new(&ffmpeg_owned);
		cmd.args(&args).stdin(Stdio::piped());
		no_window(&mut cmd);
		let mut child = cmd.spawn().ok()?;
		let stdin = match child.stdin.take() {
			Some(s) => s,
			None => {
				let _ = child.kill();
				return None;
			}
		};
		crate::job::assign(&child); // tie ffmpeg to Pulsar's lifetime (job.rs), like spawn_tracked
		pulsar_prio::boost_child(&child); // audio encoder above the game, no EcoQoS (pulsar-prio)
		Some((child, stdin))
	};
	let (child, stdin) = match spawn_encoder(fmt) {
		Some(v) => v,
		None => return false,
	};
	let mut cur_pid = child.id();
	procs.lock().unwrap().push(child);
	let procs = procs.clone();
	std::thread::spawn(move || {
		// Runs until the pipe breaks (ffmpeg killed on teardown) or WASAPI errors — both expected.
		// When host-silent is active, `pinned_default` is the virtual sink's id: the capture
		// re-asserts it as the OS default before every (re)open, so a default-endpoint flip
		// mid-stream can't make us tap the host's real speakers (review HIGH-2). `None` =
		// the plain capture (identical to the old behavior).
		//
		// The capture is FORMAT-TRACKING (`fmt` = what the current ffmpeg was spawned with):
		// when a mid-session default-endpoint change re-opens an endpoint with a different mix
		// format, it stops (before any mismatched bytes are written) and hands the new format
		// back so we kill + respawn ffmpeg around it and resume — otherwise ffmpeg's fixed
		// -f/-ar/-ac would parse the new device's PCM wrong for the rest of the session.
		let mut stdin = stdin;
		let mut cur_fmt = fmt;
		loop {
			match pulsar_core::audio::run_loopback_capture_tracking(
				stdin,
				pinned_default.clone(),
				cur_fmt,
			) {
				Ok(Some(new_fmt)) => {
					// The default endpoint changed format. Spawn a new ffmpeg with the new
					// -f/-ar/-ac, then swap it into `procs` for the OLD one (matched by pid, so
					// we never touch the video/other tracked children) and kill the stale one.
					let (new_child, new_stdin) = match spawn_encoder(new_fmt) {
						Some(v) => v,
						None => return, // can't respawn (e.g. ffmpeg gone) → give up on audio
					};
					let new_pid = new_child.id();
					// Under the same lock teardown/(re)stream drain `procs`: if our old
					// child is already gone the session moved on, so don't track the new
					// one (it would be an untracked orphan) — kill it and stop.
					let mut old = {
						let mut g = procs.lock().unwrap();
						let Some(idx) = g.iter().position(|c| c.id() == cur_pid) else {
							drop(g);
							let mut new_child = new_child;
							let _ = new_child.kill();
							return;
						};
						let old = g.remove(idx);
						g.push(new_child);
						old
						// lock released here, before wait()
					};
					let _ = old.kill();
					let _ = old.wait();
					stdin = new_stdin;
					cur_fmt = new_fmt;
					cur_pid = new_pid;
					// loop: resume capture against the new endpoint/format
				}
				// Clean stop (pipe broke / ffmpeg gone) or a fatal WASAPI error — done.
				Ok(None) | Err(_) => return,
			}
		}
	});
	true
}

/// Windows **per-process** audio loopback (Phase 4 same-host co-op): stream ONLY `pid`'s
/// render audio (and its child-process tree) instead of the whole system mix. Spawns the
/// encoder ffmpeg (Opus/RTP to `dest`) + a capture thread feeding it
/// `pulsar_core::audio::run_process_loopback_capture(pid)`. The ffmpeg is tracked in `procs`
/// so a (re-)stream / teardown kills it, which ends the capture thread via the broken pipe.
/// Returns whether it started — the caller falls back to the default-endpoint loopback on
/// `false`.
///
/// Why this exists: two sessions to the SAME host both default-endpoint-loopback the same
/// full mix, so each pane hears BOTH games (doubled / echoed) with no per-app isolation.
/// Capturing per-process — keyed on the SAME PID Phase 2b resolves for the WGC window capture
/// — gives each stream just its own game's audio.
///
/// HONEST scope: process-loopback isolates one process tree's *render* audio. On a shared TV
/// the two games still mix acoustically in the room (physics), but the stream DUPLICATION /
/// echo is gone and each stream is now per-app, which is what enables downstream headphone /
/// L-R separation. Win10 20H1+ only (the caller gates on `process_loopback_supported()`); on
/// older hosts it never reaches here.
///
/// Unlike `spawn_loopback_audio` there is NO format-tracking respawn loop and NO pinned-
/// default re-assert: process-loopback delivers a FIXED format we dictate at Initialize
/// (`process_loopback_format` = 48 kHz stereo f32) and has no "default endpoint changed"
/// notion (it follows the process, not an endpoint), so the encoder's `-f/-ar/-ac` is fixed
/// for the session and the capture either runs until the pipe breaks or errors out.
///
/// `mode` picks the audio relative to `pid`'s tree: `Include` = only that app (co-op),
/// `Exclude` = everything but it (the host passes its own PID for the whole desktop; see
/// `start_audio_and_mute`). Returns `true` only once the capture is live, so the caller
/// can fall back to the default-endpoint loopback when activation fails.
#[cfg(windows)]
pub(super) fn spawn_process_loopback_audio(
	procs: &Arc<Mutex<Vec<Child>>>,
	ffmpeg: &str,
	dest: &str,
	pid: u32,
	req_layout: pulsar_core::audio::ChannelLayout,
	mode: pulsar_core::audio::ProcessLoopbackMode,
	quality: pulsar_core::audio::AudioQuality,
	epoch: &crate::process::ProcEpoch,
) -> bool {
	use std::process::Stdio;
	let fmt = pulsar_core::audio::process_loopback_format();
	// This capture is stereo (the fixed format pulsar-core Initializes with), so clamp the encode
	// layout to the SMALLER of the request and what we actually deliver. 5.1 / 7.1 has its own
	// (surround_win.rs).
	let cap_layout = {
		let endpoint_layout = pulsar_core::audio::ChannelLayout::Stereo;
		if req_layout.channels() < endpoint_layout.channels() {
			req_layout
		} else {
			endpoint_layout
		}
	};
	// Encode in-process (see opus_rtp.rs: ffmpeg's PCM reader held audio in 85 ms lumps) —
	// Opus, or uncompressed L16 for `AudioQuality::Raw`. ffmpeg stays the fallback should the
	// encoder or its socket fail to come up (Opus only there: Raw gets High).
	let codec = opus_rtp::Codec::for_quality(quality);
	let in_process = if cap_layout == pulsar_core::audio::ChannelLayout::Stereo {
		opus_rtp::rtp_dest(dest).and_then(|addr| {
			opus_rtp::RtpAudioSink::new(addr, codec, epoch.clone())
				.map_err(|e| tracing::warn!("audio: in-process encoder unavailable ({e}) — using ffmpeg"))
				.ok()
		})
	} else {
		None
	};
	let encoder = if let Some(sink) = in_process {
		if !ds5_route::start(sink, pid, mode, remix::Shape::STEREO) {
			return false;
		}
		codec.name()
	} else {
		if !crate::process::ffmpeg_runs(ffmpeg) {
			return false;
		}
		let mut args: Vec<String> = vec![
			"-hide_banner".into(),
			"-loglevel".into(),
			"error".into(),
			// Same no-input-buffering / no-probe flags as the default-endpoint loopback so
			// audio isn't held behind the ultra-low-latency video at startup.
			"-fflags".into(),
			"nobuffer".into(),
			"-probesize".into(),
			"32".into(),
			"-analyzeduration".into(),
			"0".into(),
			"-f".into(),
			fmt.ffmpeg_sample_fmt().into(),
			"-ar".into(),
			fmt.rate.to_string(),
			"-ac".into(),
			fmt.channels.to_string(),
			"-i".into(),
			"pipe:0".into(),
		];
		args.extend(pulsar_core::audio::opus_rtp_output_quality(dest, cap_layout, quality));
		let mut cmd = std::process::Command::new(ffmpeg);
		cmd.args(&args).stdin(Stdio::piped());
		no_window(&mut cmd);
		let mut child = match cmd.spawn() {
			Ok(c) => c,
			Err(_) => return false,
		};
		let stdin = match child.stdin.take() {
			Some(s) => s,
			None => {
				let _ = child.kill();
				return false;
			}
		};
		crate::job::assign(&child); // tie ffmpeg to Pulsar's lifetime (job.rs), like spawn_tracked
		pulsar_prio::boost_child(&child); // audio encoder above the game, no EcoQoS (pulsar-prio)
		if !start_process_capture(stdin, pid, mode, remix::Shape::STEREO) {
			let _ = child.kill();
			let _ = child.wait();
			return false;
		}
		procs.lock().unwrap().push(child);
		"ffmpeg"
	};
	match mode {
		pulsar_core::audio::ProcessLoopbackMode::Include => {
			tracing::info!(pid, encoder, "audio: per-process WASAPI loopback (co-op per-app isolation)")
		}
		pulsar_core::audio::ProcessLoopbackMode::Exclude => tracing::info!(
			encoder,
			"audio: system mix via process loopback (all but Pulsar; ignores the host's volume and mute)"
		),
	}
	true
}

/// macOS: stream the host's **system mix** — every app except Pulsar — captured by
/// ScreenCaptureKit (macOS 13+, `pulsar_core::audio::run_system_audio_capture`), the
/// counterpart of Windows' process loopback in `Exclude` mode. No BlackHole-style virtual device
/// needed. Stereo: ScreenCaptureKit records one or two channels only (Apple's documentation of
/// `SCStreamConfiguration.channelCount`), so a client that asked for 5.1 / 7.1 gets stereo from a
/// Mac.
/// Encoded in-process (Opus, or L16 for `AudioQuality::Raw`); an ffmpeg reading the PCM on its
/// stdin is the fallback should that encoder not come up. Returns `true` only once the capture is
/// live, so the caller can fall back to the ffmpeg AVFoundation input. Untested on macOS hardware.
#[cfg(target_os = "macos")]
pub(super) fn spawn_system_audio_mac(
	procs: &Arc<Mutex<Vec<Child>>>,
	ffmpeg: &str,
	dest: &str,
	req_layout: pulsar_core::audio::ChannelLayout,
	quality: pulsar_core::audio::AudioQuality,
	epoch: &crate::process::ProcEpoch,
) -> bool {
	use std::process::Stdio;
	let fmt = pulsar_core::audio::system_audio_format();
	let cap_layout = {
		let delivered = pulsar_core::audio::ChannelLayout::Stereo;
		if req_layout.channels() < delivered.channels() {
			req_layout
		} else {
			delivered
		}
	};
	let codec = opus_rtp::Codec::for_quality(quality);
	let in_process = if cap_layout == pulsar_core::audio::ChannelLayout::Stereo {
		opus_rtp::rtp_dest(dest).and_then(|addr| {
			opus_rtp::RtpAudioSink::new(addr, codec, epoch.clone())
				.map_err(|e| tracing::warn!("audio: in-process encoder unavailable ({e}) — using ffmpeg"))
				.ok()
		})
	} else {
		None
	};
	let encoder = if let Some(sink) = in_process {
		if !start_system_audio_capture(sink) {
			return false;
		}
		codec.name()
	} else {
		if !crate::process::ffmpeg_runs(ffmpeg) {
			return false;
		}
		let mut args: Vec<String> = vec![
			"-hide_banner".into(),
			"-loglevel".into(),
			"error".into(),
			"-fflags".into(),
			"nobuffer".into(),
			"-probesize".into(),
			"32".into(),
			"-analyzeduration".into(),
			"0".into(),
			"-f".into(),
			fmt.ffmpeg_sample_fmt().into(),
			"-ar".into(),
			fmt.rate.to_string(),
			"-ac".into(),
			fmt.channels.to_string(),
			"-i".into(),
			"pipe:0".into(),
		];
		args.extend(pulsar_core::audio::opus_rtp_output_quality(dest, cap_layout, quality));
		let mut cmd = std::process::Command::new(ffmpeg);
		cmd.args(&args).stdin(Stdio::piped());
		let mut child = match cmd.spawn() {
			Ok(c) => c,
			Err(_) => return false,
		};
		let Some(stdin) = child.stdin.take() else {
			let _ = child.kill();
			return false;
		};
		if !start_system_audio_capture(stdin) {
			let _ = child.kill();
			let _ = child.wait();
			return false;
		}
		procs.lock().unwrap().push(child);
		"ffmpeg"
	};
	tracing::info!(encoder, "audio: system mix via ScreenCaptureKit (all apps but Pulsar)");
	true
}

/// Linux: the PulseAudio / PipeWire-pulse source `input` (the default monitor, the host-silent
/// null sink's `.monitor`, or a user-named source) read by `parec` as raw 48 kHz f32 in
/// 10 ms fragments and encoded by the same in-process Opus / L16 encoder as Windows and macOS
/// (hidden-gaps 1.11c). ffmpeg's `-f pulse` input took the server's own fragment size (~50 ms)
/// and could only send Opus; this path also carries `AudioQuality::Raw`.
///
/// 5.1 / 7.1 for a client that asked for it when the source has more than two channels
/// ([`pulse_channels`]), decided when the stream starts: the server moves the running `parec` to a
/// new default output but keeps the channels it asked for.
///
/// `false` (the caller then runs ffmpeg `-f pulse`, stereo): no `parec` on the box (pulseaudio-utils), `PULSAR_LINUX_PAREC=0`. When `parec` starts but
/// ends without delivering a byte (no such source, no pulse server), or delivers nothing for
/// `PAREC_FIRST_DATA` (a hung server connection: it is killed then), its thread starts that
/// same ffmpeg fallback itself, under the `procs` lock and only while the stream generation
/// is still the one it was started for.
/// Untested on Linux hardware (written on Windows, 2026-11-15).
#[cfg(target_os = "linux")]
fn spawn_pulse_audio_linux(
	procs: &Arc<Mutex<Vec<Child>>>,
	ffmpeg: &str,
	input: &pulsar_core::audio::AudioInput,
	dest: &str,
	layout: pulsar_core::audio::ChannelLayout,
	quality: pulsar_core::audio::AudioQuality,
	epoch: &crate::process::ProcEpoch,
) -> bool {
	use std::io::{Read, Write};
	use std::process::Stdio;
	let pulsar_core::audio::AudioInput::Pulse(src) = input else { return false };
	if std::env::var("PULSAR_LINUX_PAREC").as_deref() == Ok("0") {
		return false;
	}
	let Some(addr) = opus_rtp::rtp_dest(dest) else { return false };
	// Recorded in 5.1 or 7.1 (whichever the source is nearer to), then put into the client's layout.
	let source = if layout.channels() > 2 { pulse_channels(src).unwrap_or(2) } else { 2 };
	let layout = remix::send_layout(layout, source);
	let channels: u16 = match source {
		_ if layout.channels() == 2 => 2,
		8.. => 8,
		_ => 6,
	};
	let codec = opus_rtp::Codec::for_layout(quality, layout);
	let link = opus_rtp::StreamLink::new();
	let mut sink = match opus_rtp::RtpAudioSink::on_link(addr, codec, layout, epoch.clone(), &link) {
		Ok(s) => s,
		Err(e) => {
			tracing::warn!("audio: in-process encoder unavailable ({e}) — using ffmpeg -f pulse");
			return false;
		}
	};
	let epoch_at_spawn = epoch.load(std::sync::atomic::Ordering::SeqCst);
	let mut cmd = std::process::Command::new("parec");
	cmd.args(parec_args(src, channels)).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
	// Dies with Pulsar, like every spawn_tracked child: a crashed host must not keep recording.
	crate::process::die_with_parent(&mut cmd);
	let mut child = match cmd.spawn() {
		Ok(c) => c,
		Err(e) => {
			tracing::info!("audio: parec unavailable ({e}) — using ffmpeg -f pulse");
			return false;
		}
	};
	let Some(mut out) = child.stdout.take() else {
		let _ = child.kill();
		let _ = child.wait();
		return false;
	};
	let parec_pid = child.id();
	procs.lock().unwrap().push(child);
	// Stereo whatever was asked: ffmpeg cannot send multistream Opus over RTP.
	let (_, fallback) =
		pulsar_core::audio::audio_command_quality(input, dest, pulsar_core::audio::ChannelLayout::Stereo, quality);
	let procs = procs.clone();
	let epoch = epoch.clone();
	let ffmpeg = ffmpeg.to_string();
	// First-data watchdog: a parec stuck on a hung server connection never ends on its own.
	// Killing it (still tracked, so its pid is still ours) ends the reader below, which then
	// falls back. Nothing to do once a byte arrived or the stream generation moved on.
	let got_data = Arc::new(std::sync::atomic::AtomicBool::new(false));
	{
		let (procs, epoch, got_data) = (procs.clone(), epoch.clone(), got_data.clone());
		let _ = std::thread::Builder::new().name("audio-parec-watch".into()).spawn(move || {
			std::thread::sleep(PAREC_FIRST_DATA);
			let mut g = procs.lock().unwrap();
			if got_data.load(std::sync::atomic::Ordering::SeqCst)
				|| epoch.load(std::sync::atomic::Ordering::SeqCst) != epoch_at_spawn
			{
				return;
			}
			if let Some(c) = g.iter_mut().find(|c| c.id() == parec_pid) {
				if matches!(c.try_wait(), Ok(None)) {
					tracing::warn!("audio: parec delivered nothing in {PAREC_FIRST_DATA:?}, stopping it");
					let _ = c.kill();
				}
			}
		});
	}
	let encoder = codec.name();
	tracing::info!(encoder, ?layout, source = %src, "audio: pulse source via parec (10 ms fragments)");
	let spawned = std::thread::Builder::new().name("audio-parec".into()).spawn(move || {
		// 10 ms of f32; parec's own fragments are this size too.
		let mut buf = vec![0u8; 480 * 4 * usize::from(channels)];
		let mut conv = (channels > 2)
			.then(|| remix::SurroundConverter::new(remix::Speakers::new(channels, 0), true, 48_000, layout));
		let mut mixed = Vec::new();
		let mut total = 0u64;
		// A voice call's far end (the client's voice, played here) is in this capture too —
		// the monitor hears everything the host plays, unlike the Windows / macOS captures that
		// leave Pulsar's own process out. Cancelled per channel against what was played.
		let mut echo = CallEcho::new(channels);
		loop {
			match out.read(&mut buf) {
				Ok(0) => break,
				Ok(n) => {
					if total == 0 {
						got_data.store(true, std::sync::atomic::Ordering::SeqCst);
					}
					total += n as u64;
					let mut data = echo.clean(&buf[..n]);
					if let Some(conv) = &mut conv {
						mixed.clear();
						conv.convert(&data, &mut mixed);
						std::mem::swap(&mut data, &mut mixed);
					}
					// Fails once the stream generation moved on (re-stream / teardown).
					if sink.write_all(&data).is_err() {
						break;
					}
				}
				Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
				Err(_) => break,
			}
		}
		drop(out);
		if total == 0 && !crate::process::ffmpeg_runs(&ffmpeg) {
			tracing::warn!("audio: parec delivered nothing and no ffmpeg CLI is installed — no sound in this stream");
		} else if total == 0 {
			// parec could not record at all. A teardown also ends it (its child is killed with
			// the session's processes, and the epoch moves on under the same lock the fallback
			// is spawned under, so it never outlives that teardown).
			match crate::process::spawn_tracked_current(&procs, &epoch, epoch_at_spawn, &ffmpeg, &fallback) {
				Ok(true) => {
					tracing::warn!("audio: parec delivered nothing — fell back to ffmpeg -f pulse");
					return;
				}
				Ok(false) => {}
				Err(e) => tracing::warn!("audio: ffmpeg -f pulse fallback failed: {e}"),
			}
		}
		tracing::info!(packets = sink.packets, "audio: parec capture ended");
	});
	if let Err(e) = spawned {
		tracing::warn!("audio: parec reader thread failed to start: {e}");
	}
	true
}

/// Removes a voice call's far end from raw f32le system audio of any width (the Linux monitor
/// capture), channel by channel; the server mixes the call into any of them, never into the LFE
/// of 5.1 / 7.1. Untouched while no far end plays; whole frames only (a partial frame waits).
#[cfg(target_os = "linux")]
struct CallEcho {
	/// One per channel, `None` for the LFE.
	streams: Vec<Option<pulsar_core::audio::aec::AecStream>>,
	pending: Vec<u8>,
}

#[cfg(target_os = "linux")]
impl CallEcho {
	fn new(channels: u16) -> Self {
		let lfe = |c: u16| channels > 2 && c == 3;
		Self {
			streams: (0..channels).map(|c| (!lfe(c)).then(pulsar_core::audio::aec::AecStream::new)).collect(),
			pending: Vec::new(),
		}
	}

	fn clean(&mut self, bytes: &[u8]) -> Vec<u8> {
		let channels = self.streams.len();
		// A pipe read may end inside a frame (4096 B are no whole number of 5.1 frames): the rest
		// waits, or a far end that starts next would be cancelled in the wrong channels.
		let whole = bytes.len() % (channels * 4) == 0;
		if self.pending.is_empty() && whole && !crate::pcm_out::far_end::active() {
			return bytes.to_vec();
		}
		self.pending.extend_from_slice(bytes);
		let frames = self.pending.len() / (channels * 4);
		let whole: Vec<u8> = self.pending.drain(..frames * channels * 4).collect();
		let Some(far) = crate::pcm_out::far_end::window(std::time::Instant::now(), frames) else {
			return whole;
		};
		let mut pcm: Vec<f32> = whole.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
		for (c, aec) in self.streams.iter_mut().enumerate() {
			let Some(aec) = aec else { continue };
			let near: Vec<f32> = pcm.iter().skip(c).step_by(channels).copied().collect();
			for (s, v) in pcm.iter_mut().skip(c).step_by(channels).zip(aec.process(&far, &near)) {
				*s = v;
			}
		}
		pcm.iter().flat_map(|v| v.to_le_bytes()).collect()
	}
}

/// How long `parec` gets to deliver its first bytes before it counts as hung (a pulse source
/// delivers silence too, so a working one is far inside this).
#[cfg(target_os = "linux")]
const PAREC_FIRST_DATA: std::time::Duration = std::time::Duration::from_secs(3);

/// How many channels pulse source `src` has; `None` = `pactl` is missing or does not know it.
#[cfg(target_os = "linux")]
fn pulse_channels(src: &str) -> Option<u16> {
	let pactl = |args: &[&str]| {
		let mut cmd = std::process::Command::new("pactl");
		// The labels of `pactl info` are translated otherwise.
		cmd.args(args).env("LC_ALL", "C").stdin(std::process::Stdio::null());
		let (tx, rx) = std::sync::mpsc::channel();
		// A hung server must not hold the stream start.
		std::thread::spawn(move || {
			let _ = tx.send(cmd.output());
		});
		let out = rx.recv_timeout(std::time::Duration::from_secs(2)).ok()?.ok()?;
		out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
	};
	source_channels(src, &pactl(&["info"])?, &pactl(&["list", "short", "sources"])?)
}

/// The channel count of `src` in the output of `pactl list short sources` (tab-separated: index,
/// name, driver, sample spec, state), with the default names resolved through `pactl info`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn source_channels(src: &str, info: &str, sources: &str) -> Option<u16> {
	let named = |label: &str| info.lines().find_map(|l| l.trim().strip_prefix(label)).map(|v| v.trim().to_string());
	let name = match src.trim() {
		"@DEFAULT_MONITOR@" => format!("{}.monitor", named("Default Sink:")?),
		"" | "default" | "@DEFAULT_SOURCE@" => named("Default Source:")?,
		s => s.to_string(),
	};
	let line = sources.lines().find(|l| l.split('\t').nth(1) == Some(name.as_str()))?;
	line.split('\t').nth(3)?.split_whitespace().find_map(|w| w.strip_suffix("ch")?.parse().ok())
}

/// `parec` arguments for pulse source `src`: raw 48 kHz f32le in `channels` (2, 6 or 8; past
/// stereo with the order of `remix.rs` spelled out, the server matches it by name), 10 ms latency
/// (its record fragment). "default" / empty = the server's default source (no `--device`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parec_args(src: &str, channels: u16) -> Vec<String> {
	const MAP: &str = "front-left,front-right,front-center,lfe,rear-left,rear-right,side-left,side-right";
	let mut a: Vec<String> =
		["--raw", "--format=float32le", "--rate=48000"].iter().map(|s| s.to_string()).collect();
	a.push(format!("--channels={channels}"));
	if channels > 2 {
		let map: Vec<&str> = MAP.split(',').take(usize::from(channels)).collect();
		a.push(format!("--channel-map={}", map.join(",")));
	}
	a.push("--latency-msec=10".into());
	let src = src.trim();
	if !src.is_empty() && src != "default" {
		a.push(format!("--device={src}"));
	}
	a
}

/// Run the ScreenCaptureKit system-audio capture into `sink` on its own thread until the sink
/// stops taking data (the encoder's stream generation was retired / ffmpeg's pipe broke) or SCK
/// stops the stream. Waits for the stream to be live (SCK's content query + start, usually well
/// under a second) so a failure falls back instead of leaving the session silent.
#[cfg(target_os = "macos")]
fn start_system_audio_capture<W: std::io::Write + Send + 'static>(sink: W) -> bool {
	let (live_tx, live_rx) = std::sync::mpsc::channel::<Result<(), String>>();
	let abandoned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let sink = AbandonableSink { inner: sink, abandoned: abandoned.clone() };
	let spawned = std::thread::Builder::new().name("sck-audio".into()).spawn(move || {
		let started = live_tx.clone();
		let r = pulsar_core::audio::run_system_audio_capture(sink, 0, move || {
			let _ = started.send(Ok(()));
		});
		if let Err(e) = r {
			tracing::warn!("audio: ScreenCaptureKit system audio ended: {e}");
			let _ = live_tx.send(Err(e));
		}
	});
	if spawned.is_err() {
		return false;
	}
	match live_rx.recv_timeout(std::time::Duration::from_secs(6)) {
		Ok(Ok(())) => true,
		other => {
			abandoned.store(true, std::sync::atomic::Ordering::SeqCst);
			tracing::warn!(?other, "audio: ScreenCaptureKit system audio did not start");
			false
		}
	}
}

/// Windows: tell the client whether the cursor is hidden — a game that grabbed the mouse hides
/// it and reads RELATIVE motion, which a client positioning the pointer absolutely turns into an
/// endless spin (`DataMsg::PointerLock`). Polled (100 ms, a change must hold for two polls);
/// the first state is always sent, so a re-stream re-syncs the client. Lives as long as this
/// stream generation (`ProcEpoch`), like the in-process audio encoder.
#[cfg(windows)]
fn spawn_pointer_lock_watch(out: tokio::sync::mpsc::Sender<DataMsg>, epoch: crate::process::ProcEpoch) {
	use std::sync::atomic::Ordering;
	let born = epoch.load(Ordering::SeqCst);
	let _ = std::thread::Builder::new().name("pointer-lock".into()).spawn(move || {
		use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorInfo, CURSORINFO, CURSOR_SHOWING};
		let hidden_now = || {
			// SAFETY: a zeroed CURSORINFO with its size set, as GetCursorInfo asks.
			let mut ci: CURSORINFO = unsafe { std::mem::zeroed() };
			ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
			let ok = unsafe { GetCursorInfo(&mut ci) } != 0;
			ok && ci.flags & CURSOR_SHOWING == 0
		};
		let mut sent: Option<bool> = None;
		let mut seen = hidden_now();
		while epoch.load(Ordering::SeqCst) == born && !out.is_closed() {
			let now = hidden_now();
			if now == seen && sent != Some(now) {
				tracing::info!(hidden = now, "host cursor → client pointer lock");
				let _ = out.try_send(DataMsg::PointerLock(now));
				sent = Some(now);
			}
			seen = now;
			std::thread::sleep(std::time::Duration::from_millis(100));
		}
	});
}

/// Tell the client when this host's monitor list changes mid-stream (a monitor plugged in or
/// removed, a resolution / refresh / primary change): `DataMsg::Displays` with the fresh list,
/// so its monitor picker matches without a reconnect. Woken by the OS display-change event
/// (display_watch.rs: `WM_DISPLAYCHANGE` on Windows, the CoreGraphics reconfiguration
/// callback on macOS, Wayland `wl_output` / X11 RandR events on Linux), then the list is read
/// again after a short settle (the new layout lands over a moment); while no event source is
/// live: compared every 3 s. Sends only when the list really differs. Lives as long as this
/// stream generation.
fn spawn_display_list_watch(
	out: tokio::sync::mpsc::Sender<DataMsg>,
	epoch: crate::process::ProcEpoch,
	#[cfg(windows)] follow: Option<DisplayFollow>,
) {
	use std::sync::atomic::Ordering;
	let born = epoch.load(Ordering::SeqCst);
	let _ = std::thread::Builder::new().name("display-list".into()).spawn(move || {
		let mut seen = crate::display_watch::generation();
		let mut last = crate::process::host_displays();
		#[cfg(windows)]
		let mut follow = follow;
		while epoch.load(Ordering::SeqCst) == born && !out.is_closed() {
			#[cfg(windows)]
			if let Some(f) = follow.as_mut() {
				f.tick(&out, &mut last);
			}
			// Re-read per turn: the macOS / Linux source can arm late or drop out.
			let event_driven = crate::display_watch::event_driven();
			// The epoch / channel checks run at least this often even with no display event.
			let tick = if event_driven {
				std::time::Duration::from_secs(1)
			} else {
				std::time::Duration::from_secs(3)
			};
			let g = crate::display_watch::wait_change(seen, tick);
			if event_driven {
				if g == seen {
					continue;
				}
				// Several broadcasts come per change; let them and the layout settle.
				std::thread::sleep(std::time::Duration::from_millis(800));
				seen = crate::display_watch::generation();
			}
			let now = crate::process::host_displays();
			if now != last {
				tracing::info!(count = now.len(), "host monitors changed → client");
				let _ = out.try_send(DataMsg::Displays(now.clone()));
				#[cfg(windows)]
				if let Some(f) = follow.as_mut() {
					f.list_changed(&out, &last, &now);
				}
				last = now;
			}
		}
	});
}

/// Windows: keeps the client's monitor index on the monitor really streamed when the host's
/// outputs are renumbered. DXGI lists the adapter owning the PRIMARY monitor first, so making
/// another monitor primary swaps the indices (2026-11-21: `0=DISPLAY6, 1=DISPLAY1` became
/// `0=DISPLAY1, 1=DISPLAY6`); the client's next request (every ABR step carries the index) would
/// then move the stream to the other monitor. Tells the client the new index
/// (`DataMsg::StreamedDisplay`, which it follows without a restart) and moves the host's own
/// index stores with it.
#[cfg(windows)]
pub(super) struct DisplayFollow {
	/// The host's input / pointer-watch index (`cur_display`).
	cur_display: Arc<std::sync::atomic::AtomicU32>,
	/// Native capture: the output the capture thread streams (it follows its monitor by name,
	/// `RunExit::Moved`). `None` on the ffmpeg path — the monitor is then followed by name here.
	live_out: Option<Arc<std::sync::atomic::AtomicU32>>,
	/// The ffmpeg path's stored request (the watchers re-issue it): its index moves too.
	last_req: Arc<Mutex<Option<StreamReq>>>,
	/// The index the client was last told / asked for.
	announced: u32,
}

#[cfg(windows)]
impl DisplayFollow {
	pub(super) fn new(
		cur_display: Arc<std::sync::atomic::AtomicU32>,
		live_out: Option<Arc<std::sync::atomic::AtomicU32>>,
		last_req: Arc<Mutex<Option<StreamReq>>>,
		announced: u32,
	) -> Self {
		DisplayFollow { cur_display, live_out, last_req, announced }
	}

	fn announce(&mut self, out: &tokio::sync::mpsc::Sender<DataMsg>, idx: u32) {
		tracing::info!(from = self.announced, to = idx, "streamed monitor index changed → client follows");
		self.announced = idx;
		self.cur_display.store(idx, std::sync::atomic::Ordering::Relaxed);
		if let Some(r) = self.last_req.lock().unwrap().as_mut() {
			r.display_idx = idx;
		}
		let _ = out.try_send(DataMsg::StreamedDisplay(idx));
	}

	/// Native path, every turn: the capture moved to another index → tell the client. The list
	/// goes first when it changed, so the client sizes the stream from the new table.
	fn tick(&mut self, out: &tokio::sync::mpsc::Sender<DataMsg>, last: &mut Vec<pulsar_core::service::DisplayInfo>) {
		let Some(live) = self.live_out.as_ref() else { return };
		let idx = live.load(std::sync::atomic::Ordering::Relaxed);
		if idx == self.announced {
			return;
		}
		let now = crate::process::host_displays();
		if now != *last {
			tracing::info!(count = now.len(), "host monitors changed → client");
			let _ = out.try_send(DataMsg::Displays(now.clone()));
			*last = now;
		}
		self.announce(out, idx);
	}

	/// ffmpeg path: the streamed monitor (by name in the old list) sits at another index now.
	fn list_changed(
		&mut self,
		out: &tokio::sync::mpsc::Sender<DataMsg>,
		old: &[pulsar_core::service::DisplayInfo],
		now: &[pulsar_core::service::DisplayInfo],
	) {
		if self.live_out.is_some() {
			return;
		}
		let Some(name) = old.iter().find(|d| d.idx == self.announced).map(|d| d.name.clone()) else { return };
		let Some(idx) = now.iter().find(|d| d.name == name).map(|d| d.idx) else { return };
		if idx != self.announced {
			self.announce(out, idx);
		}
	}
}

/// Remote-desktop sessions: tell the client while the person AT this host is using their own
/// mouse (`takeover::active`, Windows + Linux + macOS detection), so it can show the host pointer
/// labelled "Host" next to its own one (issue #7). ~30 Hz while active (only on movement, plus
/// a 500 ms refresh), one `active: false` when it goes idle. Position = the host pointer within
/// the streamed monitor, 0..1 — Windows: GetCursorPos against the captured output; Linux X11:
/// XQueryPointer against the captured monitor (`takeover::PointerPos`); macOS: the pointer
/// against the streamed CGDirectDisplayID's bounds (`pulsar_core::displays::pointer_in`, the
/// live `cur_display`). `-1` = unknown (Wayland, a window capture, the pointer on another
/// monitor): the client then shows only the "host is using the mouse" notice. Lives as long as
/// this stream generation.
fn spawn_host_pointer_watch(
	out: tokio::sync::mpsc::Sender<DataMsg>,
	epoch: crate::process::ProcEpoch,
	#[cfg(any(windows, target_os = "macos"))] display: Arc<std::sync::atomic::AtomicU32>,
	#[cfg(target_os = "linux")] display_idx: u32,
	window_capture: bool,
) {
	use std::sync::atomic::Ordering;
	let born = epoch.load(Ordering::SeqCst);
	let _ = std::thread::Builder::new().name("host-pointer".into()).spawn(move || {
		#[cfg(target_os = "linux")]
		let mut reader = (!window_capture).then(|| crate::host::takeover::PointerPos::new(display_idx));
		#[allow(unused_mut)]
		let mut pos = || -> (f32, f32) {
			#[cfg(target_os = "linux")]
			if let Some(p) = reader.as_mut().and_then(|r| r.read()) {
				return p;
			}
			#[cfg(windows)]
			if !window_capture {
				use windows_sys::Win32::Foundation::POINT;
				use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
				let mut pt = POINT { x: 0, y: 0 };
				// SAFETY: plain Win32 call into a local POINT.
				if unsafe { GetCursorPos(&mut pt) } != 0 {
					if let Some(r) = pulsar_capture::display_rect(display.load(Ordering::Relaxed)) {
						let nx = (pt.x - r.mon_left) as f32 / r.mon_width.max(1) as f32;
						let ny = (pt.y - r.mon_top) as f32 / r.mon_height.max(1) as f32;
						if (0.0..=1.0).contains(&nx) && (0.0..=1.0).contains(&ny) {
							return (nx, ny);
						}
					}
				}
			}
			#[cfg(target_os = "macos")]
			if !window_capture {
				if let Some(p) = pulsar_core::displays::pointer_in(display.load(Ordering::Relaxed) as usize) {
					return p;
				}
			}
			let _ = window_capture;
			(-1.0, -1.0)
		};
		let mut was = false;
		let mut last: (f32, f32) = (-2.0, -2.0);
		let mut sent_at = std::time::Instant::now();
		while epoch.load(Ordering::SeqCst) == born && !out.is_closed() {
			let active = crate::host::takeover::active();
			if active {
				let p = pos();
				let moved = (p.0 - last.0).abs() > 0.0005 || (p.1 - last.1).abs() > 0.0005;
				if !was || moved || sent_at.elapsed() >= std::time::Duration::from_millis(500) {
					let _ = out.try_send(DataMsg::HostPointer { active: true, x: p.0, y: p.1 });
					last = p;
					sent_at = std::time::Instant::now();
				}
			} else if was {
				let _ = out.try_send(DataMsg::HostPointer { active: false, x: -1.0, y: -1.0 });
				last = (-2.0, -2.0);
			}
			if active != was {
				tracing::info!(active, "host user on their own mouse → client notice");
			}
			was = active;
			std::thread::sleep(std::time::Duration::from_millis(33));
		}
	});
}

/// macOS: the native capture was refused for want of the Screen Recording permission. Tell the
/// host's UI (it shows how to grant it) and the client (its stream-error line), since the ffmpeg
/// fallback then sees only the wallpaper and the menu bar.
#[cfg(target_os = "macos")]
fn notify_screen_permission(app_h: &AppHandle, out: &tokio::sync::mpsc::Sender<DataMsg>) {
	let _ = tauri::Emitter::emit(app_h, "host-screen-permission", false);
	let msg = crate::i18n::wire("host.screenPermission").to_string();
	let _ = out.try_send(DataMsg::Stats(format!("!{msg}")));
}

/// Run the process-loopback capture into `sink` on its own thread, until the sink stops taking
/// data (ffmpeg's pipe broke / the in-process encoder's stream was retired) or WASAPI errors.
/// Waits for the activation (milliseconds) so a failure falls back instead of leaving the
/// session silent; `false` = it did not start. `shape` = the channels to capture and hand on.
#[cfg(windows)]
fn start_process_capture<W: std::io::Write + Send + 'static>(
	sink: W,
	pid: u32,
	mode: pulsar_core::audio::ProcessLoopbackMode,
	shape: remix::Shape,
) -> bool {
	let (live_tx, live_rx) = std::sync::mpsc::channel::<Result<(), String>>();
	// Set when we stop waiting: the caller then starts a fallback capture, so a late
	// activation must not ALSO feed the stream (two senders = doubled samples and a
	// constantly restarting player on the client, seen 2026-11-11 when the activation
	// raced a USB audio device appearing).
	let abandoned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let sink = AbandonableSink { inner: sink, abandoned: abandoned.clone() };
	std::thread::spawn(move || {
		// A failure here means the per-app capture stopped; the session keeps its video and (if
		// the user toggles) can re-stream. No re-init loop: process-loopback has no
		// default-endpoint-change recovery to do.
		let started = live_tx.clone();
		let live = move || {
			let _ = started.send(Ok(()));
		};
		let r = match shape.source {
			None => pulsar_core::audio::run_process_loopback_capture_mode(sink, pid, mode, live),
			Some(from) => {
				let conv = remix::SurroundConverter::new(from, true, 48_000, shape.layout);
				surround_win::run_process_loopback(remix::Converted::new(conv, sink), pid, mode, from, live)
			}
		};
		if let Err(e) = r {
			tracing::warn!(pid, ?mode, "process-loopback capture ended: {e}");
			let _ = live_tx.send(Err(e)); // ignored once the capture was live
		}
	});
	match live_rx.recv_timeout(std::time::Duration::from_secs(2)) {
		Ok(Ok(())) => true,
		other => {
			abandoned.store(true, std::sync::atomic::Ordering::SeqCst);
			tracing::warn!(pid, ?mode, ?other, "audio: process-loopback did not start");
			false
		}
	}
}

/// A capture sink that refuses writes once its capture was abandoned (see
/// [`start_process_capture`]), so a late-starting capture ends instead of doubling the stream.
#[cfg(any(windows, target_os = "macos"))]
struct AbandonableSink<W> {
	inner: W,
	abandoned: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(any(windows, target_os = "macos"))]
impl<W: std::io::Write> std::io::Write for AbandonableSink<W> {
	fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
		if self.abandoned.load(std::sync::atomic::Ordering::Relaxed) {
			return Err(std::io::Error::new(
				std::io::ErrorKind::BrokenPipe,
				"process loopback started after its timeout; a fallback capture owns the stream",
			));
		}
		self.inner.write(buf)
	}
	fn flush(&mut self) -> std::io::Result<()> {
		self.inner.flush()
	}
}

// ---- Host-silent via Sunshine-style default-render-endpoint REDIRECTION ----
//
// The host-silent intent (`req.mute_host`) is satisfied by REDIRECTING the default
// render endpoint to a sinkless virtual sink that is on this PC and
// capturing THAT device's loopback — NOT by muting. Muting the captured endpoint
// latches silence into the loopback on post-mute codecs (the bug fixed 2026-06-13),
// so we never mute at capture-open. Restoring the original default on the last
// owner leaving puts the host's real speakers back. See `pulsar_core::audio::sink`.

/// Ordered candidates matched (case-insensitive substring) against the names of
/// **active** render endpoints to locate a sinkless virtual sink to redirect to.
///
/// We use whatever virtual sink is PRESENT (Sunshine's model); Pulsar installs none. A kernel
/// audio driver must be signed by Microsoft to load on modern Windows, and there is no free one
/// (`Virtual Audio Driver by MTT` is not; Pulsar shipped it until 0.48 and Windows never loaded
/// it; it is still taken where it works, on a PC in test mode). First **Steam Streaming
/// Speakers** (there whenever Steam is installed, what Sunshine uses by default), then common
/// virtual cables. [`find_render_device_by_name`] returns only ACTIVE endpoints, so a device
/// that does not work is skipped. With none of them the host's output is muted instead.
///
/// [`find_render_device_by_name`]: pulsar_core::audio::find_render_device_by_name
const VIRTUAL_SINK_CANDIDATES: &[&str] = &[
	"Steam Streaming Speakers",
	"Virtual Audio Driver by MTT",
	"VB-Audio",
	"CABLE Input",
];

/// Locate the first present+active virtual sink from [`VIRTUAL_SINK_CANDIDATES`].
/// `Ok(None)` if none is installed (→ caller falls back to the endpoint-mute path).
#[cfg(windows)]
fn locate_virtual_sink() -> Result<Option<pulsar_core::audio::SinkDevice>, String> {
	for needle in VIRTUAL_SINK_CANDIDATES {
		if let Some(dev) = pulsar_core::audio::find_render_device_by_name(needle)? {
			return Ok(Some(dev));
		}
	}
	Ok(None)
}

/// Sessions (by sid) currently requesting the host be SILENT (their `mute_host`
/// intent), with the channel layout each one asked for. GLOBAL ownership so a same-peer
/// reconnect's delayed teardown can't strand the redirect. Paired with `REDIRECT_GUARD`.
#[cfg(windows)]
static REDIRECT_OWNERS: std::sync::LazyLock<
	Mutex<std::collections::HashMap<u64, pulsar_core::audio::ChannelLayout>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// The layout the virtual sink needs for these owners: the widest one asked for, and no wider.
/// Games mix for the sink's channels, and Windows folds a 7.1 sink down to a stereo capture
/// about 13 dB quieter, so a sink left wide makes every stereo stream quiet.
#[cfg(any(windows, test))]
fn sink_layout_for(
	owners: &std::collections::HashMap<u64, pulsar_core::audio::ChannelLayout>,
) -> Option<pulsar_core::audio::ChannelLayout> {
	owners.values().copied().max_by_key(|l| l.channels())
}

/// The single live sink-redirect guard. `Some` while the owner set is non-empty
/// (the host is redirected to the virtual sink); dropping it restores the saved
/// default. Held in a static so it outlives the per-stream closure and is released
/// exactly when the last owner leaves (or the process dies → crash marker recovers).
#[cfg(windows)]
static REDIRECT_GUARD: std::sync::LazyLock<
	Mutex<Option<pulsar_core::audio::SinkRedirectGuard>>,
> = std::sync::LazyLock::new(|| Mutex::new(None));

/// When the virtual sink is unavailable (driver not installed) we fall back to the
/// endpoint mute toggle for an EXPLICIT user host-silent request — but only ever
/// applied AFTER capture is live (mute_with_fallback is called from the per-stream
/// path, where the loopback is already opened), never at capture-open. Tracks
/// whether we took that fallback so the matching unmute runs on release.
#[cfg(windows)]
static REDIRECT_MUTE_FALLBACK: std::sync::atomic::AtomicBool =
	std::sync::atomic::AtomicBool::new(false);

/// The device-id of the virtual sink the default render endpoint is CURRENTLY
/// redirected to (`Some` while `REDIRECT_GUARD` is `Some`). The loopback capture is
/// pinned to this id (re-asserted as the OS default on every reinit — review HIGH-2)
/// so it keeps tapping the virtual sink even if Windows flips the default off it.
/// Read by `start_audio_and_mute` when spawning the loopback; cleared on release.
#[cfg(windows)]
static REDIRECT_SINK_ID: std::sync::LazyLock<Mutex<Option<String>>> =
	std::sync::LazyLock::new(|| Mutex::new(None));

/// The channel layout currently installed on the virtual sink via
/// `set_render_device_format`. Tracked so that when the widest layout asked for changes
/// while the redirect is already armed (a second peer, a re-negotiated stream, a peer that
/// left) we re-apply the format, wider or narrower. Reset to `None` when the redirect is
/// torn down (owner set empties).
#[cfg(windows)]
static REDIRECT_SINK_LAYOUT: std::sync::LazyLock<
	Mutex<Option<pulsar_core::audio::ChannelLayout>>,
> = std::sync::LazyLock::new(|| Mutex::new(None));

/// Record `sid`'s host-silent wish and switch the redirect on/off when the owner set
/// flips between empty and non-empty. Sunshine model: redirect the default render
/// endpoint to the bundled virtual sink (never mute). `layout` is the negotiated
/// channel layout for this stream — BEFORE redirecting we set the virtual sink's
/// device format to that channel count (`set_render_device_format`), so the loopback
/// capture opens at the right width (a stereo-only sink would otherwise cap a 5.1/7.1
/// stream). A format failure is non-fatal (warn + keep the sink's existing format).
/// If the virtual sink can't be found (driver missing), signal the caller (via the
/// returned bool) to fall back to the endpoint mute toggle — applied by the caller
/// AFTER capture is live, never here (muting an already-open loopback is safe; opening
/// into a mute is not).
///
/// On the empty→non-empty transition the located virtual sink's device-id is stashed
/// in `REDIRECT_SINK_ID` so `start_audio_and_mute` can pin the loopback capture to it
/// (review HIGH-2 re-assert). Cleared on the non-empty→empty (restore) transition.
///
/// Returns `true` when no redirect could be set up and an endpoint-mute fallback is
/// WANTED — the caller (`start_audio_and_mute`) must then apply `mute_fallback(true)`
/// AFTER the loopback capture is spawned, never here: muting at capture-open latches
/// silence into the WASAPI loopback on post-mute codecs (the bug fixed 2026-06-13). The
/// `false`/restore transition undoes any prior mute fallback inline (unmuting an
/// already-open or closed capture is always safe).
#[cfg(windows)]
#[must_use = "returns true when a post-capture mute fallback must be applied by the caller"]
fn set_redirect_request(sid: u64, want: bool, layout: pulsar_core::audio::ChannelLayout) -> bool {
	let mut owners = REDIRECT_OWNERS.lock().unwrap();
	let was = !owners.is_empty();
	if want {
		owners.insert(sid, layout);
	} else {
		owners.remove(&sid);
	}
	let now = !owners.is_empty();
	if was == now {
		// Owner set didn't cross the empty↔non-empty boundary, so the redirect arm/disarm
		// state is unchanged. The widest layout asked for may have changed though: too narrow a
		// sink caps the surround streams, too wide a one makes the stereo streams quiet.
		let sink_id = REDIRECT_SINK_ID.lock().unwrap().clone();
		if let (Some(wanted), Some(id)) = (sink_layout_for(&owners), sink_id) {
			// Keep the owners lock held across the COM call so the boundary decision
			// and the sink-layout write are atomic against concurrent arm/disarm.
			let mut installed = REDIRECT_SINK_LAYOUT.lock().unwrap();
			if *installed != Some(wanted) {
				tracing::info!(sid, ?wanted, installed = ?*installed, "host-silent: changing virtual sink format for already-armed redirect");
				match pulsar_core::audio::set_render_device_format(&id, wanted) {
					Ok(()) => *installed = Some(wanted),
					Err(e) => tracing::warn!(?wanted, "set virtual sink device format (already armed) failed: {e} — keeping existing sink format"),
				}
			}
		}
		return false;
	}
	tracing::info!(sid, want, ?layout, owners = ?owners, "host-silent (sink-redirect) request");
	// Keep owners locked across the entire arm/disarm body so the boundary decision
	// and the guard/sink-id/layout writes are atomic against concurrent sessions.
	// There is no lock-order cycle: the body only acquires REDIRECT_GUARD/SINK_ID/LAYOUT,
	// none of which re-acquire REDIRECT_OWNERS.
	if now {
		// Going silent: locate a virtual sink and redirect the default to it.
		match locate_virtual_sink() {
			Ok(Some(dev)) => {
				// Set the sink's device format to the negotiated channel count FIRST, so
				// the redirected loopback opens at the right width. Best-effort: a failure
				// just leaves the sink at its existing (usually stereo) format.
				let installed = pulsar_core::audio::set_render_device_format(&dev.id, layout)
					.map_err(|e| tracing::warn!(?layout, "set virtual sink device format failed: {e} — keeping existing sink format"))
					.ok()
					.map(|()| layout);
				match pulsar_core::audio::SinkRedirectGuard::redirect_to(&dev.id) {
					Ok(guard) => {
						tracing::info!(sink = %dev.friendly_name, ?layout, "redirected default render endpoint to virtual sink (host-silent)");
						*REDIRECT_GUARD.lock().unwrap() = Some(guard);
						// Pin the loopback to this exact device-id (re-asserted as the OS
						// default on every reinit — review HIGH-2).
						*REDIRECT_SINK_ID.lock().unwrap() = Some(dev.id.clone());
						// Record the channel layout we just installed so later requests
						// can check whether a re-application is needed (C18 fix). `None` when it
						// failed: the next request tries again.
						*REDIRECT_SINK_LAYOUT.lock().unwrap() = installed;
						false
					}
					Err(e) => {
						tracing::warn!("sink redirect failed: {e} — falling back to endpoint mute (deferred to post-capture)");
						true
					}
				}
			}
			Ok(None) => {
				tracing::warn!(
					candidates = ?VIRTUAL_SINK_CANDIDATES,
					"no virtual sink present (Steam Streaming Speakers / cable / our driver) — falling back to endpoint mute (deferred to post-capture)"
				);
				true
			}
			Err(e) => {
				tracing::warn!("enumerating render endpoints failed: {e} — falling back to endpoint mute (deferred to post-capture)");
				true
			}
		}
	} else {
		// Last owner left: restore. Drop the guard (restores the saved default), clear
		// the pinned-sink id and installed layout, and/or undo any mute fallback we took.
		*REDIRECT_GUARD.lock().unwrap() = None;
		*REDIRECT_SINK_ID.lock().unwrap() = None;
		*REDIRECT_SINK_LAYOUT.lock().unwrap() = None;
		mute_fallback(false);
		false
	}
}

/// Endpoint-mute fallback for the rare no-virtual-sink case. Mirrors the redirect
/// transition: `true` mutes (only reached AFTER capture is live — see callers),
/// `false` unmutes. Tracks whether the fallback is active so we don't unmute a host
/// the user muted elsewhere.
#[cfg(windows)]
fn mute_fallback(mute: bool) {
	use std::sync::atomic::Ordering;
	if mute {
		if !REDIRECT_MUTE_FALLBACK.swap(true, Ordering::SeqCst) {
			// Write the crash-recovery marker BEFORE muting, so a crash immediately
			// after the mute syscall still leaves a marker for the next launch to act on.
			let _ = std::fs::write(pulsar_core::audio::mute_fallback_marker_path(), b"1");
			if let Err(e) = pulsar_core::audio::set_host_muted(true) {
				tracing::warn!("host mute fallback failed: {e}");
			}
		}
	} else if REDIRECT_MUTE_FALLBACK.swap(false, Ordering::SeqCst) {
		if let Err(e) = pulsar_core::audio::set_host_muted(false) {
			tracing::warn!("host unmute (fallback) failed: {e}");
		}
		// Clean exit: remove the crash-recovery marker so the next launch doesn't
		// attempt a spurious unmute.
		let _ = std::fs::remove_file(pulsar_core::audio::mute_fallback_marker_path());
	}
}

// ---- Host-silent on Linux/macOS via capture-source REDIRECTION (NOT muting) ----
//
// Muting a sink ALSO silences its monitor/loopback on Linux PulseAudio (verified:
// `pactl set-sink-mute @DEFAULT_SINK@ 1` then capturing the `.monitor` reads −91 dB)
// and on macOS, exactly like the Windows endpoint case. So the non-Windows
// host-silent intent is satisfied by REDIRECTING capture to a sinkless device — a
// PulseAudio null sink on Linux (Sunshine's model), a virtual-output switch on macOS
// — and recording THAT device's monitor, never by muting. `pulsar_core::audio::
// arm_host_silent` does the platform work and returns the capture source name + an
// RAII teardown guard. The owner set mirrors the Windows `REDIRECT_OWNERS` so a
// same-peer reconnect's delayed teardown can't strand the redirect.

/// Sessions (by sid) currently requesting the host be SILENT on Linux/macOS. GLOBAL
/// ownership like the Windows `REDIRECT_OWNERS`. Paired with `UNIX_SILENT_GUARD`.
#[cfg(not(windows))]
static UNIX_SILENT_OWNERS: std::sync::LazyLock<Mutex<std::collections::HashSet<u64>>> =
	std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

/// The single live host-silent guard (null sink / virtual-output switch). `Some`
/// while the owner set is non-empty; dropping it restores the previous default
/// device and tears down the null sink. Held in a static so it outlives the
/// per-stream closure and is released exactly when the last owner leaves.
#[cfg(not(windows))]
static UNIX_SILENT_GUARD: std::sync::LazyLock<
	Mutex<Option<pulsar_core::audio::HostSilentGuard>>,
> = std::sync::LazyLock::new(|| Mutex::new(None));

/// The capture **source** the host must record from while the redirect is live
/// (Linux: `pulsar_silent.monitor`; macOS: the virtual device name). `Some` while
/// `UNIX_SILENT_GUARD` is `Some`; read by `start_audio_and_mute` so the audio ffmpeg
/// taps the redirected monitor instead of the user's configured device. Cleared on
/// release.
#[cfg(not(windows))]
static UNIX_SILENT_SOURCE: std::sync::LazyLock<Mutex<Option<String>>> =
	std::sync::LazyLock::new(|| Mutex::new(None));

/// The pre-resolved AVFoundation `AudioInput` for the redirected virtual output device
/// on macOS. Populated once at arm-time (inside `set_unix_silent_request`) by running
/// `avfoundation_input_index` so the result is **cached** for the lifetime of the
/// redirect and every re-stream can look it up without spawning another blocking ffmpeg
/// process. `None` while the redirect is not armed or the index could not be resolved.
/// Cleared on disarm alongside `UNIX_SILENT_SOURCE`.
#[cfg(all(not(windows), not(target_os = "linux")))]
static UNIX_SILENT_AUDIO_INPUT: std::sync::LazyLock<
	Mutex<Option<pulsar_core::audio::AudioInput>>,
> = std::sync::LazyLock::new(|| Mutex::new(None));

/// When no sinkless device could be set up (no `pactl`/null-sink on Linux, no virtual
/// output on macOS) we fall back to the historic `set_host_muted` toggle for an
/// EXPLICIT host-silent request — but only applied from the per-stream path AFTER
/// capture is live (the post-mute latching caveat applies on every platform). Tracks
/// whether we took that fallback so the matching unmute runs on release.
#[cfg(not(windows))]
static UNIX_SILENT_MUTE_FALLBACK: std::sync::atomic::AtomicBool =
	std::sync::atomic::AtomicBool::new(false);

/// The capture source to record from for host audio: the redirected monitor while
/// host-silent is armed (Linux/macOS), else the user's configured input. The Linux
/// monitor source is wrapped as `AudioInput::Pulse(...)`; on macOS the host-silent
/// redirect switched the default OUTPUT to a virtual device (e.g. BlackHole), so the
/// program audio now leaves the speakers there — we must CAPTURE that same device,
/// not the user's configured mic, or the client would hear the mic while the program
/// audio is lost. The virtual device's AVFoundation **input** index was resolved once
/// at arm-time (via `avfoundation_input_index`) and cached in `UNIX_SILENT_AUDIO_INPUT`
/// by `set_unix_silent_request`; this function is a pure cache lookup on re-streams
/// with no subprocess invocation.
#[cfg(not(windows))]
fn effective_audio_input(
	configured: pulsar_core::audio::AudioInput,
) -> pulsar_core::audio::AudioInput {
	// Linux: the null sink's monitor is a PulseAudio source — capture it directly.
	#[cfg(target_os = "linux")]
	{
		match UNIX_SILENT_SOURCE.lock().unwrap().clone() {
			Some(src) => pulsar_core::audio::AudioInput::Pulse(src),
			None => configured,
		}
	}
	// macOS: read the pre-resolved AVFoundation input from the arm-time cache
	// (UNIX_SILENT_AUDIO_INPUT). No subprocess is run here — the blocking
	// `avfoundation_input_index` probe was executed once in `set_unix_silent_request`
	// when the redirect was first armed, so re-streams do a pure lock+clone lookup.
	#[cfg(not(target_os = "linux"))]
	{
		let armed = UNIX_SILENT_SOURCE.lock().unwrap().is_some();
		if !armed {
			return configured;
		}
		match UNIX_SILENT_AUDIO_INPUT.lock().unwrap().clone() {
			Some(input) => input,
			None => {
				// The arm-time probe couldn't resolve the index (warn already emitted
				// at arm-time in set_unix_silent_request). Fall back to the configured
				// input; the host's PROGRAM AUDIO is NOT being captured in this case.
				configured
			}
		}
	}
}

/// Resolve the AVFoundation **input** (audio capture) index for a device by name.
/// `ffmpeg -f avfoundation -list_devices true -i ""` prints the device list to STDERR
/// under an `AVFoundation audio devices:` header, one line per device as `[idx] Name`.
/// Returns the index of the first audio device whose name matches `target`
/// (case-insensitive substring, the same loose matching the redirect used to find the
/// virtual output), or `None` if ffmpeg fails or no audio device matches.
#[cfg(all(not(windows), not(target_os = "linux")))]
fn avfoundation_input_index(ffmpeg: &str, target: &str) -> Option<u32> {
	// Only the ffmpeg input takes an index; ScreenCaptureKit records the apps without one.
	if !crate::process::ffmpeg_runs(ffmpeg) {
		return None;
	}
	let out = std::process::Command::new(ffmpeg)
		.args(["-hide_banner", "-f", "avfoundation", "-list_devices", "true", "-i", ""])
		.output()
		.ok()?;
	let text = String::from_utf8_lossy(&out.stderr);
	let target_lc = target.to_lowercase();
	let mut in_audio = false;
	for line in text.lines() {
		let lower = line.to_ascii_lowercase();
		if lower.contains("avfoundation") && lower.contains("audio") && lower.contains("devices") {
			in_audio = true;
			continue;
		}
		if lower.contains("avfoundation") && lower.contains("video") && lower.contains("devices") {
			in_audio = false;
			continue;
		}
		if !in_audio {
			continue;
		}
		// A device line carries `[<idx>] <name>` (after ffmpeg's log prefix). Find the
		// LAST `[idx]` bracket pair on the line so we skip the `[AVFoundation indev @ …]`
		// log prefix and read the device index that immediately precedes the name.
		let Some(open) = line.rfind('[') else { continue };
		let rest = &line[open + 1..];
		let Some(close) = rest.find(']') else { continue };
		let idx: u32 = match rest[..close].trim().parse() {
			Ok(i) => i,
			Err(_) => continue,
		};
		let name = rest[close + 1..].trim();
		if !name.is_empty() && name.to_lowercase().contains(&target_lc) {
			return Some(idx);
		}
	}
	None
}

/// Record `sid`'s host-silent wish and arm/disarm the Linux/macOS capture-source
/// redirect when the owner set flips between empty and non-empty. Sunshine model:
/// route program audio to a sinkless device (null sink / virtual output) and capture
/// its monitor — never mute (muting silences the monitor too). If no sinkless device
/// is available, signal the caller (via the returned bool) to fall back to the
/// `set_host_muted` toggle, applied AFTER capture is live — never here.
///
/// On the empty→non-empty transition the redirect's capture source is stashed in
/// `UNIX_SILENT_SOURCE` so `start_audio_and_mute` taps it; cleared on restore.
///
/// `layout` is the negotiated channel layout for the session. On Linux it is forwarded
/// to `module-null-sink` so the null sink and its `.monitor` are created at the right
/// channel count (a null sink defaults to stereo, so without this a 5.1/7.1 request
/// would get a 2-channel monitor and ffmpeg would upmix stereo into a fake-surround
/// container). Mirrors the Windows path's `set_render_device_format(asked)` call.
///
/// Returns `true` when no sinkless device could be armed and an endpoint-mute fallback
/// is WANTED — the caller (`start_audio_and_mute`) must then apply `unix_mute_fallback(true)`
/// AFTER the capture is spawned, never here: a muted `@DEFAULT_SINK@` silences its
/// `.monitor` too (verified −91 dB), so opening the capture into the mute latches
/// silence. The `false`/restore transition undoes any prior mute fallback inline.
#[cfg(not(windows))]
#[must_use = "returns true when a post-capture mute fallback must be applied by the caller"]
fn set_unix_silent_request(
	sid: u64,
	want: bool,
	#[cfg_attr(target_os = "linux", allow(unused_variables))] ffmpeg: &str,
	layout: pulsar_core::audio::ChannelLayout,
) -> bool {
	let mut owners = UNIX_SILENT_OWNERS.lock().unwrap();
	let was = !owners.is_empty();
	if want {
		owners.insert(sid);
	} else {
		owners.remove(&sid);
	}
	let now = !owners.is_empty();
	if was == now {
		return false;
	}
	tracing::info!(sid, want, owners = ?owners, "host-silent (unix sink-redirect) request");
	// Keep owners locked across the entire arm/disarm body so the boundary decision
	// and the guard/source writes are atomic against concurrent sessions.
	// There is no lock-order cycle: the body only acquires UNIX_SILENT_GUARD/SOURCE/AUDIO_INPUT,
	// none of which re-acquire UNIX_SILENT_OWNERS.
	if now {
		// Going silent: arm the platform redirect (Linux null sink / macOS virtual out).
		// Pass the negotiated layout so the Linux null sink is created at the right
		// channel count — a stereo-only null sink against a 5.1/7.1 encode produces
		// a fake-surround container with empty/duplicated surround channels.
		match pulsar_core::audio::arm_host_silent(layout) {
			Ok(Some(hs)) => {
				tracing::info!(source = %hs.source, "armed host-silent capture redirect (unix)");
				// macOS: resolve the AVFoundation input index for the virtual output device
				// NOW (at arm-time, once per redirect lifetime) and cache it in
				// UNIX_SILENT_AUDIO_INPUT. This avoids re-running the blocking
				// `ffmpeg -list_devices` probe on every re-stream inside the async session
				// loop — the cache is a pure lookup for all subsequent calls to
				// `effective_audio_input` until the redirect is disarmed.
				#[cfg(not(target_os = "linux"))]
				{
					let cached_input = match avfoundation_input_index(ffmpeg, &hs.source) {
						Some(idx) => {
							tracing::info!(
								device = %hs.source,
								idx,
								"host-silent (macOS): resolved AVFoundation input index (cached for redirect lifetime)"
							);
							Some(pulsar_core::audio::AudioInput::AvFoundation(idx))
						}
						None => {
							tracing::warn!(
								device = %hs.source,
								"host-silent (macOS): output redirected to virtual device but its \
								 AVFoundation input index could not be resolved at arm-time — \
								 will capture the configured input instead"
							);
							None
						}
					};
					*UNIX_SILENT_AUDIO_INPUT.lock().unwrap() = cached_input;
				}
				*UNIX_SILENT_SOURCE.lock().unwrap() = Some(hs.source);
				*UNIX_SILENT_GUARD.lock().unwrap() = Some(hs.guard);
				false
			}
			Ok(None) => {
				tracing::warn!(
					"no sinkless device for host-silent (pactl null-sink / macOS virtual output) — falling back to mute (deferred to post-capture)"
				);
				true
			}
			Err(e) => {
				tracing::warn!("arming host-silent redirect failed: {e} — falling back to mute (deferred to post-capture)");
				true
			}
		}
	} else {
		// Last owner left: restore. Drop the guard (restores the previous default
		// device + unloads the null sink), clear the source, and undo any mute fallback.
		*UNIX_SILENT_GUARD.lock().unwrap() = None;
		*UNIX_SILENT_SOURCE.lock().unwrap() = None;
		#[cfg(not(target_os = "linux"))]
		{
			*UNIX_SILENT_AUDIO_INPUT.lock().unwrap() = None;
		}
		unix_mute_fallback(false);
		false
	}
}

/// Mute fallback for the no-sinkless-device case (Linux/macOS). Mirrors the redirect
/// transition: `true` mutes (only reached AFTER capture is live — see callers),
/// `false` unmutes. Tracks whether the fallback is active so we don't unmute a host
/// the user muted elsewhere.
#[cfg(not(windows))]
fn unix_mute_fallback(mute: bool) {
	use std::sync::atomic::Ordering;
	if mute {
		if !UNIX_SILENT_MUTE_FALLBACK.swap(true, Ordering::SeqCst) {
			// Write the crash-recovery marker BEFORE muting, so a crash immediately
			// after the mute syscall still leaves a marker for the next launch to act on.
			let _ = std::fs::write(pulsar_core::audio::mute_fallback_marker_path(), b"1");
			if let Err(e) = pulsar_core::audio::set_host_muted(true) {
				tracing::warn!("host mute fallback failed: {e}");
			}
		}
	} else if UNIX_SILENT_MUTE_FALLBACK.swap(false, Ordering::SeqCst) {
		if let Err(e) = pulsar_core::audio::set_host_muted(false) {
			tracing::warn!("host unmute (fallback) failed: {e}");
		}
		// Clean exit: remove the crash-recovery marker so the next launch doesn't
		// attempt a spurious unmute.
		let _ = std::fs::remove_file(pulsar_core::audio::mute_fallback_marker_path());
	}
}

/// Teardown hook: drop `sid`'s host-silent request (restores the default render
/// endpoint when it was the last owner).
#[cfg(windows)]
pub(super) fn release_redirect(sid: u64) {
	// Layout is irrelevant on the release path (no format set, no redirect) — pass the
	// default; the owner-set transition only restores the saved default. The `false`
	// (release) transition never requests a mute fallback, so the return is moot here.
	let _ = set_redirect_request(sid, false, pulsar_core::audio::ChannelLayout::Stereo);
}
#[cfg(not(windows))]
pub(super) fn release_redirect(sid: u64) {
	// Drop this session's host-silent request; restores the host (default sink + null
	// sink teardown / output switch-back) when it was the last owner. The `false`
	// (release) transition never requests a mute fallback, so the return is moot here.
	// ffmpeg and layout are not used on the disarm (want=false) path — pass placeholders.
	let _ = set_unix_silent_request(sid, false, "", pulsar_core::audio::ChannelLayout::Stereo);
}

/// go_online re-run hook: a fresh serve loop has no live sessions, so clear any
/// stranded redirect owners and restore the host to a known-good default.
#[cfg(windows)]
pub(super) fn reset_redirect_all() {
	let mut owners = REDIRECT_OWNERS.lock().unwrap();
	if !owners.is_empty() {
		owners.clear();
		drop(owners);
		*REDIRECT_GUARD.lock().unwrap() = None;
		*REDIRECT_SINK_ID.lock().unwrap() = None;
		mute_fallback(false);
	}
}
#[cfg(not(windows))]
pub(super) fn reset_redirect_all() {
	let mut owners = UNIX_SILENT_OWNERS.lock().unwrap();
	if !owners.is_empty() {
		owners.clear();
		drop(owners);
		// Drop the guard (restores the default sink + unloads the null sink / switches
		// output back), clear the source, and undo any mute fallback.
		*UNIX_SILENT_GUARD.lock().unwrap() = None;
		*UNIX_SILENT_SOURCE.lock().unwrap() = None;
		#[cfg(not(target_os = "linux"))]
		{
			*UNIX_SILENT_AUDIO_INPUT.lock().unwrap() = None;
		}
		unix_mute_fallback(false);
	}
}

/// Startup crash-restore: a prior process that redirected the default render
/// endpoint to the virtual sink and died before its guard dropped left the host
/// pointing at the sinkless sink (real speakers silent). Restore the saved default
/// from the on-disk marker. No-op when there's no marker (clean previous exit).
pub(super) fn restore_stale_redirect() {
	pulsar_core::audio::restore_stale_redirect();
}

/// Startup crash-restore for the Linux/macOS host-silent null-sink / output redirect.
///
/// Linux: unloads any stranded `pulsar_silent` null sink (always; idempotent) and
/// restores the saved PulseAudio default sink from the crash-recovery marker if
/// present (so a crash/SIGKILL doesn't leave the user's speakers permanently silent).
///
/// macOS: restores the saved system default output from the crash-recovery marker if
/// the marker holds a non-virtual device name (guards against a double-redirect that
/// could permanently leave the user on a virtual audio device).
///
/// No-op on Windows (the Windows path is handled by `restore_stale_redirect` above).
/// Best-effort: never panics, never blocks the stream.
pub(super) fn restore_stale_host_silent() {
	#[cfg(not(windows))]
	pulsar_core::audio::restore_stale_host_silent();
}

/// Startup crash-restore for the endpoint-mute fallback. If the previous process
/// applied the deferred mute fallback (no virtual sink / null sink present) and then
/// died abnormally before the session ended, unmute the host's default output now.
/// No-op when the marker is absent (clean exit or fallback was never used).
/// Gated by the on-disk marker so a deliberate user mute is never clobbered.
pub(super) fn restore_stale_mute_fallback() {
	pulsar_core::audio::restore_stale_mute_fallback();
}

/// Start the host→client audio stream (Opus/RTP) and apply the requested host-silent
/// intent. Shared by the X11/Windows fall-through path and the Wayland branch so a
/// Wayland host streams audio + honors host-silent exactly like the X11 path.
/// Synchronous: it only spawns tracked children (`spawn_tracked`/`spawn_loopback_audio`)
/// and makes the (blocking) sink-redirect / mute call — it must run in the closure body,
/// not the async portal-capture task. Re-evaluated on every (re-)stream so live toggles
/// take effect.
///
/// **Host-silent is done by REDIRECTING the default render endpoint to the bundled
/// virtual sink (Sunshine's model), never by muting the captured endpoint** — muting it
/// latches silence into the WASAPI loopback on post-mute codecs. The redirect is applied
/// (on Windows) BEFORE the loopback capture is spawned, so the capture taps the new
/// (virtual-sink) default and stays live. On Linux/macOS, where capture is a separate
/// `.monitor`/system source (not the muted endpoint), the historic endpoint-mute path is
/// kept.
///
/// Returns a line for the host's activity list when the client gets no sound at all.
fn start_audio_and_mute(
	procs: &Arc<Mutex<Vec<Child>>>,
	ffmpeg: &str,
	app_h: &AppHandle,
	audio_dest: SocketAddr,
	req: &StreamReq,
	sid: u64,
	// Phase 4 same-host co-op: the process whose audio THIS session should capture in
	// isolation — the owning PID of the per-window (WGC) capture target (`target_hwnd` →
	// `window_pid`). `Some` only when this session streams a specific app window (launched
	// game / client-picked window) on Windows; `None` for Desktop / display capture / remote /
	// unresolved, which take the existing default-endpoint loopback (the whole system mix).
	// Always `None` off Windows (process-loopback is Windows-only) and on the Linux branches.
	#[cfg_attr(not(windows), allow(unused_variables))] target_pid: Option<u32>,
	// The session's stream generation: an in-process audio encoder stops when it moves on
	// (re-stream / teardown), as an ffmpeg encoder dies with the `procs` drain.
	#[cfg_attr(not(any(windows, target_os = "macos", target_os = "linux")), allow(unused_variables))] epoch: &crate::process::ProcEpoch,
) -> Option<&'static str> {
	let mut note = None;
	// Audio: a second ffmpeg streams Opus/RTP to `audio_dest` — the client's audio
	// port directly (legacy), or the local media-over-session intake (the forwarder
	// ships it through the encrypted session). Transmit + host-silent are driven by
	// the session-menu toggles in the request.
	let acfg = pulsar_core::Config::load(config_path(app_h));
	// The layout the client asked for (stereo, except the PS5 app with Surround on). It is sent
	// where the captured output has more than two channels, stereo otherwise; the captures decide.
	// The virtual sink of host-silent is set to it. `Config.audio_layout` is not asked: it has no
	// setting in the app and its stereo default kept every client at stereo.
	let asked = req.audio_layout;
	let stereo = pulsar_core::audio::ChannelLayout::Stereo;
	let have_ffmpeg = crate::process::ffmpeg_runs(ffmpeg);
	// A capture device picked by name, instead of the system mix.
	#[cfg(any(windows, target_os = "macos"))]
	let named = !acfg.audio_loopback();
	// Resolve host audio policy (game-mode override: forces transmit ON).
	// mute_host: OR — either the client's host-silent request (game mode) OR the host
	// owner's explicit config can arm host-silent; neither side can prevent the other
	// from requesting silence.
	// transmit: AND — either side can opt out of audio transmission.
	let pol = acfg.audio_settings().policy(req.game_mode);
	let transmit = pol.transmit && req.transmit_audio;
	let mute_host = pol.mute_host || req.mute_host;
	// Host-silent (Windows): set the virtual sink's device format to the negotiated
	// channel count and redirect the default render endpoint to it BEFORE opening the
	// loopback capture below, so the capture taps the (never-muted) virtual sink at the
	// right width and the client gets real audio while the host stays silent. The
	// owner-set guard restores the original default when the last session releases it.
	// If no virtual sink is present it returns `true` to request the endpoint-mute
	// fallback — which we DEFER until after the loopback capture is spawned (muting at
	// capture-open latches silence into the WASAPI loopback on post-mute codecs).
	#[cfg(windows)]
	let want_mute_fallback = set_redirect_request(sid, mute_host, asked);
	// Host-silent (Linux/macOS): arm the capture-source redirect BEFORE building the
	// capture command below, so the audio ffmpeg taps the redirected monitor (a null
	// sink on Linux) instead of the real default — the client gets audio while the
	// host's speakers stay silent, WITHOUT muting (muting silences the monitor too).
	// Re-evaluated every (re-)stream so a live toggle takes effect; the owner-set guard
	// restores the host when the last session releases it. If no sinkless device is
	// available it returns `true` to request the `set_host_muted` fallback — DEFERRED
	// to after the capture is spawned (a muted `@DEFAULT_SINK@` silences its `.monitor`
	// too, so opening the capture into the mute would latch silence).
	#[cfg(not(windows))]
	let want_mute_fallback = set_unix_silent_request(sid, mute_host, ffmpeg, asked);
	if transmit && audio_dest.port() > 0 {
		let dest = format!("rtp://{audio_dest}");
		// Windows: prefer WASAPI loopback — it taps whatever is playing on the
		// (possibly just-redirected) default output, so it works with NO
		// virtual-audio-capturer / Stereo Mix device installed. Falls back to the
		// dshow command if it can't start or a configured capture device is not found.
		// When host-silent is active, pin the loopback to the redirected virtual sink's
		// id (re-asserted on every reinit — review HIGH-2) so a default-endpoint flip
		// can't make it tap the host's real speakers.
		#[cfg(windows)]
		let started_audio = {
			let pinned = REDIRECT_SINK_ID.lock().unwrap().clone();
			// PHASE 4 (same-host co-op): when THIS session captures a specific app window we know
			// its owning PID — capture ONLY that process tree's audio so two same-host panes don't
			// each loopback the whole system mix (doubled / echoed). Preferred over the default-
			// endpoint loopback whenever a PID is present AND the OS supports process-loopback
			// (Win10 20H1+, build 19041). It works even with a host-silent redirect armed: it taps
			// the app's render stream directly (not an endpoint), and the redirect/mute still keeps
			// the host's own speakers silent. On older Windows, an unresolved PID, or a spawn
			// failure we fall through to the default-endpoint loopback unchanged (no regression).
			let process_started = match target_pid {
				Some(pid)
					if pulsar_core::audio::process_loopback_supported()
						&& surround_win::start(&dest, asked, req.audio_quality, Some(pid), epoch) =>
				{
					true
				}
				Some(pid) if pulsar_core::audio::process_loopback_supported() => {
					spawn_process_loopback_audio(
						procs,
						ffmpeg,
						&dest,
						pid,
						stereo,
						pulsar_core::audio::ProcessLoopbackMode::Include,
						req.audio_quality,
						epoch,
					)
				}
				Some(_) => {
					tracing::info!(
						"audio: per-process loopback unavailable (Win10 < 20H1) — using \
						 default-endpoint loopback (whole system mix)"
					);
					false
				}
				None => false,
			};
			// When a host-silent sink redirect is armed (pinned is Some), ALWAYS capture via a
			// loopback — the process loopback below, else the WASAPI loopback pinned to the
			// virtual sink — even if the user configured a
			// named dshow device (audio_loopback() is false with a named device). The redirect
			// has already moved program audio to the virtual sink, so a dshow tap on the user's
			// configured device would capture the wrong endpoint (the one that no longer receives
			// program audio) and the client would hear silence or the wrong source. Prefer the
			// loopback-of-redirected-sink path; only if that fails too, fall through to dshow.
			let pinned_active = pinned.is_some();
			let named = named && !pinned_active;
			let named_started = named
				&& !process_started
				&& named_source::start(&dest, &acfg.audio_input, asked, req.audio_quality, epoch);
			// A named device that does not open here: ffmpeg's DirectShow capture when there is one,
			// else the system mix rather than nothing.
			let system_mix = !named || !have_ffmpeg;
			if named && !named_started && !process_started && !have_ffmpeg {
				tracing::warn!(device = %acfg.audio_input, "audio: streaming the system mix instead");
			}
			let running = process_started || named_started;
			// Whole desktop: capture every process except Pulsar via process loopback. The
			// default-endpoint loopback taps AFTER the endpoint's volume and mute, so a host
			// muted or at 0 % streamed pure silence (measured: Realtek host muted at 0 %,
			// endpoint loopback silent, this path −14 dBFS on a test tone). Only Pulsar's own
			// process tree is left out (its WebView2 renders outside that tree, measured).
			// Also with a host-silent redirect armed: the apps then render to the virtual sink,
			// which becomes the default — so the host's volume slider is THAT sink's volume, and
			// the sink's endpoint loopback (below) streamed the client whatever level the host
			// set it to. Tapping the app streams keeps the client at full level; the redirect
			// still keeps the host's speakers silent.
			// `surround_win` does that in the channels the output has, and follows them; what comes
			// after it is the stereo capture alone (an ffmpeg encoder, or before Windows 10 2004).
			let followed = !running
				&& system_mix
				&& (asked.channels() > 2 || pulsar_core::audio::process_loopback_supported())
				&& surround_win::start(&dest, asked, req.audio_quality, None, epoch);
			let running = running || followed;
			let system_started = !running
				&& system_mix
				&& pulsar_core::audio::process_loopback_supported()
				&& spawn_process_loopback_audio(
					procs,
					ffmpeg,
					&dest,
					std::process::id(),
					stereo,
					pulsar_core::audio::ProcessLoopbackMode::Exclude,
					req.audio_quality,
					epoch,
				);
			running
				|| system_started
				|| (system_mix && spawn_loopback_audio(procs, ffmpeg, &dest, pinned, stereo, req.audio_quality, epoch))
		};
		// macOS: the system mix through ScreenCaptureKit (all apps but Pulsar) whenever the user
		// did not name an AVFoundation device — also with a host-silent redirect armed (SCK taps
		// the apps, not the output device, so the redirected-to virtual output does not matter).
		// Always stereo, whatever was asked (see `spawn_system_audio_mac`). macOS < 13 or a refused
		// start: the virtual output's own recording side when one is armed, then the ffmpeg
		// AVFoundation input below. A named device is recorded with SDL3; an AVFoundation index is
		// exact in ffmpeg only, so an installed one keeps it.
		#[cfg(target_os = "macos")]
		let started_audio = {
			let armed = UNIX_SILENT_SOURCE.lock().unwrap().clone();
			let device = acfg.audio_input.trim();
			let index = device.parse::<u32>().is_ok();
			let named = named && armed.is_none();
			let named_started = named
				&& !(index && have_ffmpeg)
				&& named_source::start(&dest, device, asked, req.audio_quality, epoch);
			let system_mix = !named || !have_ffmpeg;
			if named && !named_started && !have_ffmpeg {
				tracing::warn!(device, "audio: streaming the system mix instead");
			}
			named_started
				|| (system_mix
					&& pulsar_core::audio::system_audio_supported()
					&& spawn_system_audio_mac(procs, ffmpeg, &dest, stereo, req.audio_quality, epoch))
				|| armed.is_some_and(|out| named_source::start(&dest, &out, asked, req.audio_quality, epoch))
		};
		// Linux: the pulse source through `parec` into the in-process encoder (10 ms
		// fragments, Raw-capable); ffmpeg `-f pulse` below when it can't start.
		#[cfg(target_os = "linux")]
		let started_audio = spawn_pulse_audio_linux(
			procs,
			ffmpeg,
			&effective_audio_input(acfg.audio_input()),
			&dest,
			asked,
			req.audio_quality,
			epoch,
		);
		#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
		let started_audio = false;
		if !started_audio && !have_ffmpeg {
			tracing::error!("audio: {NO_AUDIO}");
			note = Some(NO_AUDIO);
		} else if !started_audio {
			// Direct-capture (dshow / pulse `.monitor` / avfoundation) fallback, always stereo:
			// ffmpeg cannot send multistream Opus over RTP.
			// On Linux/macOS, when host-silent armed a redirect, capture the redirected
			// device (Linux: the null sink's `.monitor`; macOS: the virtual output device's
			// AVFoundation input) instead of the user's configured device, so the stream
			// carries program audio while the speakers are silent.
			// On Windows, if we reach here while a redirect is armed it means the virtual-sink
			// loopback failed; fall back to the mute path rather than capturing the now-wrong
			// dshow device (the endpoint-mute fallback below will silence the speakers, but at
			// least the dshow device will still carry program audio in that scenario).
			#[cfg(windows)]
			let input = acfg.audio_input();
			#[cfg(not(windows))]
			let input = effective_audio_input(acfg.audio_input());
			let (_, aargs) =
				pulsar_core::audio::audio_command_quality(&input, &dest, stereo, req.audio_quality);
			if let Err(e) = spawn_tracked(procs, ffmpeg, &aargs) {
				tracing::error!("audio: {e}");
				note = Some(NO_AUDIO);
			}
		}
	}
	// Apply the DEFERRED endpoint-mute fallback (no virtual sink / null sink present),
	// now that the loopback/monitor capture above has been spawned. Muting only here —
	// never at capture-open — keeps a muted endpoint from latching silence into an
	// already-opened WASAPI loopback (Windows) or a muted `@DEFAULT_SINK@` from
	// silencing the `.monitor` the capture taps (Linux). The matching unmute runs on
	// the owner-set release transition (`mute_fallback(false)`/`unix_mute_fallback(false)`).
	if want_mute_fallback {
		#[cfg(windows)]
		mute_fallback(true);
		#[cfg(not(windows))]
		unix_mute_fallback(true);
	}
	note
}

/// Retransmit ring depth for media-over-session video (packets ≈ a few hundred ms
/// at 60 fps / 15 Mbit; ~1.5 MB worst case).
const NACK_RING: usize = 1024;

/// Sane lower bounds + defaults for the resolved stream geometry. The client
/// request and the host config can BOTH be 0 (request unset → fall to cfg; cfg
/// never configured → 0), and a 0 here is poison downstream: `-r 0` / GStreamer
/// `framerate=0/1` make ffmpeg/gst error out, and a 0×0 size reaches the native
/// NVENC/DXGI capture on Windows (where the `display_size` clamp is compiled out
/// and only ever shrinks) → an init crash or a dead stream. Clamp every resolved
/// value to a usable floor on ALL platforms before it flows into an encoder.
const MIN_FPS: u32 = 15;
const DEFAULT_FPS: u32 = 60;
const MIN_DIM: u32 = 320;
const DEFAULT_W: u32 = 1280;
const DEFAULT_H: u32 = 720;

/// Clamp a resolved fps to the usable floor: a 0 (both request and config unset)
/// becomes a sensible default rather than `-r 0`/`framerate=0/1`.
fn clamp_fps(fps: u32) -> u32 {
	if fps == 0 {
		DEFAULT_FPS
	} else {
		fps.max(MIN_FPS)
	}
}

/// Clamp resolved width/height to a usable floor: a 0 (both request and config
/// unset) becomes a default size; anything positive is floored to `MIN_DIM` so a
/// tiny/degenerate request can't crash the encoder.
fn clamp_dims(w: u32, h: u32) -> (u32, u32) {
	let w = if w == 0 { DEFAULT_W } else { w.max(MIN_DIM) };
	let h = if h == 0 { DEFAULT_H } else { h.max(MIN_DIM) };
	(w, h)
}

/// Media-over-session: bind the two LOOPBACK intake sockets the encoders will
/// target, and spawn the forwarder tasks that ship every received RTP datagram
/// through the encrypted session (`[tag][rtp…]` frames). The video forwarder keeps
/// a retransmit ring and serves NACK requests (registered into `nack_slot`).
/// Returns the (video, audio) intake ports, or `None` if binding failed (caller
/// falls back to the legacy direct flows).
fn spawn_media_forwarders(
	media_tx: &pulsar_core::SessionSender,
	nack_slot: &Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Vec<u16>>>>>,
	fwd_slot: &Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
	// FEC (Phase 2.1): `Some((rs, ratio ‰ atom))` when the client asked for parity — the video
	// forwarder sends Reed-Solomon parity per frame (`rs`) or XOR groups of `1/ratio`
	// datagrams; the ratio is read live (0 = off).
	fec: Option<(bool, Arc<std::sync::atomic::AtomicU16>)>,
	// Live target video bitrate (kbps, 0 = unknown) the wire pacer derives its rate from;
	// updated by `make_on_stream` on every request, including the live fast paths that keep
	// these forwarders running.
	pace_target_kbps: Arc<std::sync::atomic::AtomicU32>,
	// The client's pre-repair loss per stats window (window counter << 32 | permille), for the
	// pacer's learned boost cap (Pacer::on_loss_window).
	pace_loss: Arc<std::sync::atomic::AtomicU64>,
	// Per-session send counters (first copies / parity / retransmits) the host's FEC policy
	// rebuilds pre-repair loss from; bumped when a datagram actually leaves the pacer.
	sent: Arc<pulsar_core::service::media::MediaSendStats>,
	// The client rebuilds audio from Reed-Solomon parity (`StreamReq::audio_fec`): the audio
	// forwarder sends `TAG_AUDIO_FEC` shards behind each ~20 ms block (hidden-gaps 1.11a).
	audio_fec: bool,
) -> Option<(u16, u16)> {
	use pulsar_core::service::media;
	let bind = || -> Option<(tokio::net::UdpSocket, u16)> {
		// BIG receive buffer (like pulsar-core node.rs): the encoder bursts a whole
		// IDR into this loopback intake at once, and the OS default (64 KiB on
		// Windows) overflows instantly at high fps — at 1080p120 NVENC virtually
		// every packet was dropped here (the client saw a 1 fps green stream).
		let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None).ok()?;
		let _ = s.set_recv_buffer_size(4 * 1024 * 1024);
		let _ = s.set_send_buffer_size(4 * 1024 * 1024);
		s.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
			.ok()?;
		let s: std::net::UdpSocket = s.into();
		let port = s.local_addr().ok()?.port();
		s.set_nonblocking(true).ok()?;
		Some((tokio::net::UdpSocket::from_std(s).ok()?, port))
	};
	let (vsock, vport) = bind()?;
	let (asock, aport) = bind()?;

	let (nack_tx, mut nack_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u16>>();
	*nack_slot.lock().unwrap() = Some(nack_tx);

	let vtx = media_tx.clone();
	// `PULSAR_MOS_PACE=0` puts every datagram on the wire the moment it is ready (the old
	// behaviour), for A/B against the pacer.
	let pace_on = std::env::var("PULSAR_MOS_PACE").map(|v| v != "0").unwrap_or(true);
	let vh = tokio::spawn(async move {
		// Wire pacer shared by the video forwarder's video, parity and retransmit datagrams.
		use pulsar_core::adapt::pacer::{self, Class, Pacer};
		use std::sync::atomic::Ordering;
		// seq → datagram retransmit ring (linear scan is fine at this size).
		let mut ring: std::collections::VecDeque<(u16, Vec<u8>)> =
			std::collections::VecDeque::with_capacity(NACK_RING);
		let mut fec_xor = media::FecEncoder::new(0);
		let mut fec_rs = media::RsFecEncoder::new(0.0).with_parity_credit();
		let mut fec_logged: u16 = 0;
		let mut buf = vec![0u8; 2048];
		// Every video-path datagram (video, its FEC parity, NACK retransmits) leaves through ONE
		// pacer, so parity and retransmits share the video's budget instead of bursting on top
		// of it (see pulsar_core::adapt::pacer for why and how).
		let mut pacer = Pacer::new(pace_on, std::time::Instant::now());
		// Last loss window the pacer has seen (pace_loss high bits).
		let mut loss_gen = pacer::loss_word_gen(pace_loss.load(Ordering::Relaxed));
		// 2 s measurement window (intake + what actually left, per class) — the "video reaches
		// the client mangled/not at all" debugging needs to know WHERE the chain loses data,
		// and a field test on a poor link must tell congestion from policing/MTU loss: the
		// client logs what it received per window, this logs what left the host.
		let (mut m_pkts, mut m_bytes, mut m_gaps) = (0u64, 0u64, 0u64);
		let (mut m_nack, mut m_nack_miss, mut m_nack_unsent) = (0u64, 0u64, 0u64);
		let mut m_last_seq: Option<u16> = None;
		let mut m_at = std::time::Instant::now();
		// RsFecEncoder holds a small frame's block open for the next frame (multi-frame
		// blocks); when no frame follows (idle screen) the held parity is flushed once the
		// intake has been quiet for the grouping span, so the last frames before a pause
		// are protected too. `rs_held` = a block may be held (cleared after the flush).
		const RS_IDLE_FLUSH: std::time::Duration = std::time::Duration::from_millis(25);
		let mut last_video_at = std::time::Instant::now();
		let mut rs_held = false;
		const SEND_FAIL_GIVE_UP: std::time::Duration = std::time::Duration::from_secs(3);
		let mut send_fail_since: Option<std::time::Instant> = None;
		let mut send_fail_n: u64 = 0;
		'fwd: loop {
			if rs_held && last_video_at.elapsed() >= RS_IDLE_FLUSH {
				rs_held = false;
				let now = std::time::Instant::now();
				for parity in fec_rs.flush_pending() {
					pacer.push(Class::Parity, parity, None, now);
				}
			}
			// Put on the wire everything the pacer allows now. A failed send is skipped: one
			// transient socket error (e.g. WSAENOBUFS while two sessions burst 25 Mbit/s each)
			// used to end this loop for good — the session stayed up, audio kept playing and
			// the client sat on "stream stopped". Only a send path that keeps failing for
			// SEND_FAIL_GIVE_UP (the session really is gone) ends it; teardown aborts us anyway.
			while let Some((class, dg)) = pacer.pop(std::time::Instant::now()) {
				if let Err(e) = vtx.send(&dg).await {
					let now = std::time::Instant::now();
					let since = *send_fail_since.get_or_insert(now);
					send_fail_n += 1;
					if send_fail_n == 1 {
						tracing::warn!(error = ?e, ?class, "mos video forwarder: send failed (skipping)");
					}
					if now.duration_since(since) >= SEND_FAIL_GIVE_UP {
						tracing::warn!(error = ?e, failures = send_fail_n, "mos video forwarder: sends keep failing, stopping");
						break 'fwd;
					}
					continue;
				}
				if send_fail_since.take().is_some() {
					tracing::info!(failures = send_fail_n, "mos video forwarder: sends recovered");
					send_fail_n = 0;
				}
				match class {
					Class::Video => sent.add_video(dg.len()),
					Class::Parity => sent.add_parity(dg.len()),
					Class::Retransmit => sent.add_rtx(dg.len()),
				}
			}
			if m_at.elapsed() >= std::time::Duration::from_secs(2) {
				let now = std::time::Instant::now();
				let win_ms = (now.duration_since(m_at).as_millis() as u64).max(1);
				let st = pacer.take_stats();
				tracing::info!(
					window_ms = win_ms,
					intake_pkts = m_pkts,
					intake_kbps = m_bytes * 8 / win_ms,
					gaps_before_intake = m_gaps,
					video_pkts = st.video_pkts,
					video_bytes = st.video_bytes,
					parity_pkts = st.parity_pkts,
					parity_bytes = st.parity_bytes,
					rtx_pkts = st.rtx_pkts,
					rtx_bytes = st.rtx_bytes,
					nack_seqs = m_nack,
					nack_miss = m_nack_miss,
					nack_unsent = m_nack_unsent,
					target_kbps = pace_target_kbps.load(Ordering::Relaxed),
					pace_kbps = pacer.pace_kbps(now) as u64,
					boost_cap_kbps = pacer.boost_cap_kbps() as u64,
					paced = pace_on,
					max_qdelay_ms = st.max_qdelay_ms as u32,
					drops = st.drops,
					rtx_drops = st.rtx_drops,
					"mos video forwarder throughput"
				);
				(m_pkts, m_bytes, m_gaps) = (0, 0, 0);
				(m_nack, m_nack_miss, m_nack_unsent) = (0, 0, 0);
				m_at = now;
			}
			let mut wake = pacer.next_wake(std::time::Instant::now());
			if rs_held {
				let flush_at = last_video_at + RS_IDLE_FLUSH;
				wake = Some(wake.map_or(flush_at, |t| t.min(flush_at)));
			}
			tokio::select! {
				r = vsock.recv(&mut buf) => {
					// An oversized datagram makes recv return Err on Windows (WSAEMSGSIZE) —
					// keep the forwarder alive; one rogue local datagram must not kill video.
					// (Brief sleep so a persistent error can't busy-spin; teardown aborts us.)
					let Ok(n) = r else {
						tokio::time::sleep(std::time::Duration::from_millis(5)).await;
						continue;
					};
					let rtp = &buf[..n];
					// Same threat model as the audio intake below: this is an UNCONNECTED
					// loopback ephemeral port — forward only plausible RTP v2 with the video
					// payload type (96, both the native packetizer and the ffmpeg path).
					if n < 13 || rtp[0] >> 6 != 2 || (rtp[1] & 0x7F) != 96 {
						continue;
					}
					let now = std::time::Instant::now();
					let seq = media::rtp_seq(rtp);
					if let Some(seq) = seq {
						if let Some(last) = m_last_seq {
							let d = media::seq_forward(last, seq);
							if d > 1 && d < 0x8000 {
								m_gaps += (d - 1) as u64;
							}
						}
						m_last_seq = Some(seq);
						if ring.len() == NACK_RING {
							ring.pop_front();
						}
						ring.push_back((seq, rtp.to_vec()));
					}
					m_pkts += 1;
					m_bytes += n as u64;
					let milli = fec.as_ref().map_or(0, |(_, r)| r.load(Ordering::Relaxed));
					pacer.set_target(pace_target_kbps.load(Ordering::Relaxed), milli as f32 / 1000.0, now);
					let pl = pace_loss.load(Ordering::Relaxed);
					if pacer::loss_word_gen(pl) != loss_gen {
						loss_gen = pacer::loss_word_gen(pl);
						pacer.on_loss_window(pacer::loss_word_loss(pl));
					}
					pacer.push(Class::Video, media::frame(media::TAG_VIDEO, rtp), seq, now);
					// FEC parity behind every frame / group (zero-RTT repair on lossy paths).
					// Queued right behind the packet that completed its frame/group, so it
					// leaves straight after that data, inside the same pacing budget.
					if let Some((rs, _)) = fec.as_ref() {
						if milli != fec_logged {
							fec_logged = milli;
							tracing::info!(pct = milli as f32 / 10.0, rs, "fec parity ratio");
						}
						if let Some(seq) = seq {
							if *rs {
								let want = milli as f32 / 1000.0;
								if (want - fec_rs.ratio()).abs() > 1e-4 {
									fec_rs.set_ratio(want);
								}
								for parity in fec_rs.push(seq, rtp) {
									pacer.push(Class::Parity, parity, None, now);
								}
								last_video_at = now;
								rs_held = want > 0.0;
							} else {
								let n: u8 = if milli == 0 { 0 } else { (1000 / milli.max(1)).clamp(5, 32) as u8 };
								if n != fec_xor.n() {
									fec_xor.set_n(n);
								}
								if let Some(parity) = fec_xor.push(seq, rtp) {
									pacer.push(Class::Parity, parity, None, now);
								}
							}
						}
					}
				}
				q = nack_rx.recv() => {
					let Some(seqs) = q else {
						tracing::info!("mos video forwarder: nack channel closed, stopping");
						break;
					};
					// The peer controls `seqs` length and content (a relayed session
					// datagram can carry thousands of u16s), so DON'T do a linear ring
					// scan per requested seq (O(seqs*ring) CPU amplification). De-dup the
					// request into a set capped at the ring depth (honoring more is
					// pointless — the ring holds at most `NACK_RING` packets), then scan
					// the ring ONCE and re-send the matches. This bounds the work per NACK
					// datagram to O(ring + seqs) regardless of how big `seqs` is.
					let mut want: std::collections::HashSet<u16> =
						std::collections::HashSet::with_capacity(NACK_RING);
					for seq in seqs {
						if want.len() >= NACK_RING {
							break;
						}
						want.insert(seq);
					}
					m_nack += want.len() as u64;
					// A seq still waiting in the pacer (original not sent yet, or a retransmit
					// already queued) needs no second copy: it is about to leave anyway.
					let unsent = pacer.unsent_seqs();
					let now = std::time::Instant::now();
					let mut hit = 0u64;
					for (s, pkt) in ring.iter() {
						if want.contains(s) {
							hit += 1;
							if unsent.contains(s) {
								m_nack_unsent += 1;
							} else {
								// Retransmits go AHEAD of queued video (the client is already
								// stalled on them), through the same budget. Past their share of the
								// wire (`pacer::RTX_SHARE`) the pacer drops them instead: in a loss
								// storm they would only feed the bottleneck that drops them.
								pacer.push(Class::Retransmit, media::frame(media::TAG_VIDEO, pkt), Some(*s), now);
							}
						}
					}
					m_nack_miss += (want.len() as u64).saturating_sub(hit);
				}
				// The pacer's head datagram falls due (a whole-ms tokio timer; the pacer
				// batches whatever fell due in between).
				_ = async {
					match wake {
						Some(t) => tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await,
						None => std::future::pending::<()>().await,
					}
				} => {}
			}
		}
	});
	let atx = media_tx.clone();
	let ah = tokio::spawn(async move {
		let mut buf = vec![0u8; 4096];
		let mut afec = audio_fec.then(media::AudioFecEncoder::new);
		loop {
			// recv Err (e.g. WSAEMSGSIZE from an oversized rogue datagram on Windows)
			// must NOT kill the forwarder — skip and keep serving. (Brief sleep so a
			// persistent error can't busy-spin; teardown aborts this task.)
			let Ok(n) = asock.recv(&mut buf).await else {
				tokio::time::sleep(std::time::Duration::from_millis(5)).await;
				continue;
			};
			// Forward only plausible RTP v2 + payload-type 97 (Opus: ffmpeg's or the in-process
			// encoder's) or 98 (uncompressed L16, `AudioQuality::Raw`). This intake is an
			// UNCONNECTED loopback ephemeral port: without the check, anything a local process
			// throws at it — an orphaned encoder from a previous session, RTCP on a port
			// collision — is wrapped as TAG_AUDIO and fed VERBATIM to the client's opus decoder,
			// where a single invalid packet is a FATAL codec error (observed live: C2 err 14 →
			// dead audio + a main-thread exception storm that froze the video).
			let pt = buf[1] & 0x7F;
			if n < 13
				|| buf[0] >> 6 != 2
				|| (pt != pulsar_core::audio::OPUS_PAYLOAD_TYPE && pt != pulsar_core::audio::L16_PAYLOAD_TYPE)
			{
				continue;
			}
			if atx
				.send(&media::frame(media::TAG_AUDIO, &buf[..n]))
				.await
				.is_err()
			{
				// A transient socket error must not end the audio for good (same as video);
				// teardown aborts this task when the session really ends.
				continue;
			}
			// Parity for the block this packet closes (ffmpeg's and the in-process encoder's
			// streams alike: it only needs the RTP header). Already framed with its tag.
			if let Some(enc) = afec.as_mut() {
				for parity in enc.push(&buf[..n]) {
					let _ = atx.send(&parity).await;
				}
			}
		}
	});
	fwd_slot.lock().unwrap().extend([vh, ah]);
	Some((vport, aport))
}

/// A native capture thread whose encoded-frame count stays flat this long is treated as wedged
/// (an in-thread monitor switch rebuild takes well under this).
#[cfg(any(windows, target_os = "macos"))]
const NATIVE_WEDGED_AFTER: std::time::Duration = std::time::Duration::from_secs(5);
/// A native capture thread that is alive but has encoded nothing for this long is stuck inside
/// a GPU call. Longer than [`NATIVE_WEDGED_AFTER`] on purpose: a DXGI re-init after a display
/// mode change (a fullscreen game starting) retries for about 5 s without encoding, and ends —
/// with frames again, or with the thread gone.
#[cfg(windows)]
const NATIVE_STUCK_AFTER: std::time::Duration = std::time::Duration::from_secs(8);
/// The two in ticks of the native stream's 2 Hz stats reporter, which watches the count too:
/// a FRESH capture without a single frame after [`NATIVE_WEDGED_AFTER`] (its own no-frame
/// watchdog tried the other source at 2.5 s), a running one after [`NATIVE_STUCK_AFTER`].
#[cfg(windows)]
const NATIVE_DRY_TICKS: u32 = (NATIVE_WEDGED_AFTER.as_millis() / 500) as u32;
#[cfg(windows)]
const NATIVE_STUCK_TICKS: u32 = (NATIVE_STUCK_AFTER.as_millis() / 500) as u32;
/// How long a restream waits for the previous native capture thread to exit before detaching it.
#[cfg(any(windows, target_os = "macos"))]
const NATIVE_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// If `req` differs from the previous native request ONLY in fields the LIVE `CaptureHandle` can
/// absorb without a full capture+encode+audio rebuild — the monitor (`display_idx`) and/or the
/// target bitrate (`bitrate_kbps`, to a concrete >0 value) — return `(display_changed,
/// bitrate_changed)`. Otherwise `None` (codec/encoder/res/fps/audio/etc. changed → full rebuild).
///
/// This is what keeps a session-menu MONITOR switch AND the client's adaptive-bitrate steps off
/// the slow path: a monitor change is an in-thread re-capture (`switch_output`), a bitrate change
/// is a live `nvEncReconfigureEncoder` (`set_bitrate`) — neither spawns a second encoder. Before
/// this, an adaptive bitrate step landing during a switch made the restream "not display-only" →
/// a full rebuild that STACKED with the switch (two encoders → the host's encode load doubled,
/// and the switch time went erratic 1-8 s). Comparing via the derived `PartialEq` (with both live
/// fields normalized) means any field added to `StreamReq` later defaults to the safe full path.
fn live_change(prev: &StreamReq, req: &StreamReq) -> Option<(bool, bool)> {
	let display_changed = prev.display_idx != req.display_idx;
	let bitrate_changed = prev.bitrate_kbps != req.bitrate_kbps;
	// A loss-recovery flip (Phase 0.3) has no live knob on the native path — it recovers via
	// the on-demand IDR already — so it is ABSORBED here (never a full rebuild, which would
	// itself be a visible gap on the very link that is losing packets).
	let recovery_changed = prev.loss_recovery != req.loss_recovery;
	if !display_changed && !bitrate_changed && !recovery_changed {
		return None;
	}
	// A STANDALONE bitrate change to "0" (auto → host default) must take the full path so the
	// host re-resolves the default. But a MONITOR switch must NEVER be demoted to a full restart
	// just because a bitrate step (incl. →0) coincided with it — that full restart is what
	// stacked a 2nd encoder + caused the erratic/stuck switches. When the display also changed we
	// handle the switch live and simply keep the current live bitrate (ignore the →0).
	if bitrate_changed && req.bitrate_kbps == 0 && !display_changed {
		return None;
	}
	let mut probe = prev.clone();
	probe.display_idx = req.display_idx;
	probe.bitrate_kbps = req.bitrate_kbps;
	probe.loss_recovery = req.loss_recovery;
	if probe == *req {
		// Only signal a live bitrate apply for a concrete >0 target (set_bitrate(0) is meaningless);
		// a coincident →0 is dropped here and the rebuilt encoder keeps the current live bitrate.
		Some((display_changed, bitrate_changed && req.bitrate_kbps > 0))
	} else {
		None
	}
}

/// Apply (or revert) screen adaptation for one [`StreamReq`] against the session's shared
/// [`AdaptState`](crate::display_mode::AdaptState). Called at the top of every restream so the
/// captured monitor tracks the client's intent:
///
/// * `req.window_hwnd.is_some()` → per-window (WGC) capture has no monitor mode, so adaptation is
///   skipped entirely. If a previous full-monitor stream had adapted the display, we revert it
///   first (the capture target left the monitor), then forget the target.
/// * `req.adapt == Some((w, h))` and the `(display_idx, w, h)` target DIFFERS from the last one we
///   acted on → if we already hold an applied mode (display/pane changed), revert it first, then
///   switch the monitor to the best-fit mode for the pane and store the new `PrevMode` + target.
///   `set_best_mode` returning `None` (current mode already best, or the apply failed) still
///   records the target so we don't re-run the best-fit on every subsequent identical restream.
/// * `req.adapt == None` and we hold an applied mode → revert and clear (the client turned
///   adaptation off; e.g. it went full-screen). A `None` adapt with nothing applied is a no-op.
///
/// All mutation goes through the one `Arc<Mutex<AdaptState>>` the [`SessionCleanupGuard`] also
/// holds, so whatever is left applied here is reverted on teardown. The monitor switch exists on
/// Windows, Linux (X11 / wlroots / KDE / GNOME Wayland) and macOS; the per-window fit works on
/// Windows, Linux X11 and macOS (`display_mode::fit_window`; a no-op stub elsewhere).
/// With `allow_virtual` (Settings › Display › virtual monitor) and a pane shape no real mode of the monitor has,
/// the stream moves to a virtual monitor of exactly that size (`virtual_monitor`): its capture index is returned,
/// and the caller streams it instead of `req.display_idx`.
fn apply_screen_adaptation(
	req: &StreamReq,
	adapt_state: &Arc<Mutex<crate::display_mode::AdaptState>>,
	allow_virtual: bool,
) -> Option<u32> {
	let mut st = adapt_state.lock().unwrap();
	// A virtual monitor for the pane (Windows): kept while the same shape is asked, made when no real mode is
	// close to it (more than 2 % off), closed otherwise.
	#[cfg(windows)]
	{
		let want = req.adapt.filter(|_| allow_virtual && req.window_hwnd.is_none());
		if let Some((w, h)) = want {
			if let Some(v) = st.virt.as_ref().filter(|v| v.size == (w, h)) {
				return Some(v.display_idx);
			}
			let off = crate::display_mode::best_aspect_dist(req.display_idx, w, h).map_or(true, |d| d > 200);
			if off {
				if let Some(v) = st.virt.take() {
					crate::virtual_monitor::close(v);
				}
				if let Some(prev) = st.prev.take() {
					crate::display_mode::revert(prev);
				}
				st.last = None;
				let hz = if req.fps > 60 { 120 } else { 60 };
				if let Some(v) = crate::virtual_monitor::open(w, h, hz) {
					let idx = v.display_idx;
					st.virt = Some(v);
					return Some(idx);
				}
			}
		}
		if let Some(v) = st.virt.take() {
			crate::virtual_monitor::close(v);
		}
	}
	#[cfg(not(windows))]
	let _ = allow_virtual;
	// Per-window capture overrides the monitor — drop any monitor-mode change we applied. With an
	// adapt target the WINDOW itself is fitted to the pane's shape instead (restored later).
	if let Some(hwnd) = req.window_hwnd {
		if let Some(prev) = st.prev.take() {
			crate::display_mode::revert(prev);
		}
		st.last = None;
		match req.adapt {
			Some((w, h)) => {
				let target = (hwnd, w, h);
				if st.win_last == Some(target) {
					return None;
				}
				// Another window / pane size: restore the old placement first, then fit anew.
				if let Some(prev) = st.win_prev.take() {
					crate::display_mode::restore_window(prev);
				}
				st.win_prev = crate::display_mode::fit_window(hwnd, w, h);
				st.win_last = Some(target);
			}
			None => {
				if let Some(prev) = st.win_prev.take() {
					crate::display_mode::restore_window(prev);
				}
				st.win_last = None;
			}
		}
		return None;
	}
	// Back to a whole-monitor capture: give a fitted window back its own placement.
	if let Some(prev) = st.win_prev.take() {
		crate::display_mode::restore_window(prev);
	}
	st.win_last = None;
	match req.adapt {
		Some((w, h)) => {
			let target = (req.display_idx, w, h);
			// Same target we already acted on → nothing to do (don't re-run the best-fit every
			// frame, and don't flap the mode). `last` is set even when no mode was applied.
			if st.last == Some(target) {
				return None;
			}
			// A different target (display switched, or a different pane size): revert the prior
			// change FIRST so the previous monitor (or the previous mode on the same monitor) is
			// restored before we switch to the new best fit.
			if let Some(prev) = st.prev.take() {
				crate::display_mode::revert(prev);
			}
			st.prev = crate::display_mode::set_best_mode(req.display_idx, w, h);
			// Remember the target regardless of whether a mode was actually applied (None = the
			// current mode was already the best fit or the switch failed) so identical restreams
			// don't retry.
			st.last = Some(target);
		}
		None => {
			// Adaptation turned off → restore the original mode if we changed it.
			if let Some(prev) = st.prev.take() {
				crate::display_mode::revert(prev);
			}
			st.last = None;
		}
	}
	None
}

/// How long a Wayland AV1 encoder has for its first picture before the start counts as failed
/// (PipeWire repeats the last frame every second on a still screen).
#[cfg(target_os = "linux")]
const AV1_FIRST_PICTURE_WITHIN: std::time::Duration = std::time::Duration::from_secs(4);

/// Build the per-session `on_stream` handler. A (re-)stream request restarts
/// capture: it kills any ffmpeg/native capture already running for this session,
/// then spawns the new encode (native DXGI+NVENC on Windows, else ffmpeg), pushes
/// the encode summary + display rotation to the client, starts the audio stream,
/// and applies the requested host-mute. On Wayland it routes through the portals.
#[allow(clippy::too_many_arguments)]
pub(super) fn make_on_stream(
	stream_cfg: Arc<Mutex<crate::state::StreamCfg>>,
	procs: Arc<Mutex<Vec<Child>>>,
	// Stream generation for `procs` — bumped by every drain so an in-flight encode
	// fallback chain can't outlive the stream it was started for.
	proc_epoch: crate::process::ProcEpoch,
	active: Arc<Mutex<std::collections::HashMap<u64, crate::state::ConnInfo>>>,
	incoming: Arc<Mutex<std::collections::HashMap<u64, (String, oneshot::Sender<()>)>>>,
	host_out: Arc<
		Mutex<std::collections::HashMap<u64, (String, tokio::sync::mpsc::Sender<DataMsg>)>>,
	>,
	// Always None now: every session is registered under its own sid in `incoming` at
	// accept time (Phase 1 same-host co-op — no peer-collision to defer around).
	stop_tx: Option<oneshot::Sender<()>>,
	out_tx: tokio::sync::mpsc::Sender<DataMsg>,
	since_ms: u64,
	sid: u64,
	self_name: String,
	#[cfg(any(windows, target_os = "macos"))] native_slot: Arc<Mutex<Option<pulsar_capture::CaptureHandle>>>,
	// The monitor (`display_idx`) the current stream captures, published for the input path so an
	// absolute (webview) pointer lands on the streamed screen, not always the primary. Windows +
	// macOS.
	#[cfg(any(windows, target_os = "macos"))] cur_display: Arc<std::sync::atomic::AtomicU32>,
	// Live-confirmed output Arc from the active CaptureHandle (C4): the input closure reads from
	// this instead of cur_display on the native path so it sees the monitor the capture thread is
	// ACTUALLY streaming — not the optimistically-requested value written before the rebuild completes.
	#[cfg(windows)] native_out_arc: Arc<Mutex<Option<Arc<std::sync::atomic::AtomicU32>>>>,
	// Monotonic build-generation Arc from the active CaptureHandle (C8): the input closure
	// re-resolves display_rect/set_monitor when this advances — catching same-index resolution
	// changes that shift the virtual-desktop geometry without changing the monitor index.
	#[cfg(windows)] native_gen_arc: Arc<Mutex<Option<Arc<std::sync::atomic::AtomicU32>>>>,
	// Publishes the HWND the CURRENT stream actually per-window (WGC) captures, for the input path
	// (Bug 0). Set to the window target ONLY when the native NVENC per-window path started; cleared
	// to `None` on every other outcome (whole-monitor ddagrab, ffmpeg fallback, 4:4:4, or a
	// capture-start error). `on_input` gates its per-window PostMessage routing on THIS — never on
	// the raw `launched_hwnd`, which can point at a window the stream isn't actually showing.
	// The id is per OS (HWND / X11 XID / CGWindowID), matching `pulsar_core::input::WindowInput`.
	win_capture_hwnd: Arc<Mutex<Option<i64>>>,
	// Per-window (WGC) capture target discovered when THIS session launched a game in game mode
	// (Phase 2b co-op): `on_launch`'s resolver thread stores the launched app's top-level HWND
	// here. When the StreamReq does NOT itself carry a `window_hwnd`, this is used so a game-mode
	// session captures the launched game's window instead of the whole monitor — per-app co-op
	// capture. `None` => no launched-window target (Desktop entry / display-mode session) → the
	// existing monitor/DXGI path. An explicit client-picked `req.window_hwnd` takes precedence.
	launched_hwnd: Arc<Mutex<Option<i64>>>,
	stats_out: tokio::sync::mpsc::Sender<DataMsg>,
	app_h: AppHandle,
	peer: String,
	media_tx: pulsar_core::SessionSender,
	nack_slot: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Vec<u16>>>>>,
	fwd_slot: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
	fec_n: Arc<std::sync::atomic::AtomicU16>,
	pace_loss: Arc<std::sync::atomic::AtomicU64>,
	media_sent: Arc<pulsar_core::service::media::MediaSendStats>,
	#[cfg(target_os = "linux")] restore_token: Arc<Mutex<Option<String>>>,
	// Wayland: the request the portal picker was last answered for + the monitor it streams
	// (per session, beside `restore_token`).
	#[cfg(target_os = "linux")] wayland_pick: Arc<Mutex<crate::process::WaylandPick>>,
	// The client's identity: while it is paired, its Wayland screen share is remembered.
	#[cfg(target_os = "linux")] device: Option<crate::twofa::DeviceKey>,
	#[cfg(target_os = "linux")] cap_slot: Arc<Mutex<Option<pulsar_core::capture::WaylandCapture>>>,
	#[cfg(target_os = "linux")] libav_slot: Arc<Mutex<Option<super::libav::LibavHost>>>,
	#[cfg(target_os = "linux")] cap_gen: Arc<std::sync::atomic::AtomicU64>,
	// Records the latest StreamReq so the host-side display-mode watcher can re-issue it to
	// restart capture at the new geometry.  On Windows this is only populated when
	// native_started=false (ffmpeg fallback); native DXGI sessions self-heal via ACCESS_LOST.
	last_req_store: Arc<Mutex<Option<StreamReq>>>,
	// Raised by the host's own watchers (display mode / streamed window / keyframe-by-restart /
	// a dead in-process engine, `host::send_host_restart`) right before they re-issue the stored
	// request: an IDENTICAL request that must restart capture in full, so neither the "nothing
	// changed" fast paths (in-process libav / X11 gst) nor the bitrate-step absorbs below take
	// it (new capture geometry / an IDR). Every OS.
	host_restart: Arc<std::sync::atomic::AtomicBool>,
	// The channel those watchers use: a start that failed with every encoder tries itself again
	// through it (`FailedStart`).
	retry_tx: tokio::sync::mpsc::Sender<StreamReq>,
	// Set by failover.rs right before it re-issues a request through the restream channel: the
	// next request is a restart the host ordered (this session's native capture stalled, or
	// NVENC is back for a session on a fallback encoder) and is carried out in full.
	#[cfg(windows)] force_restart: Arc<std::sync::atomic::AtomicBool>,
	// Whether the caps this session's client was sent listed NVENC (true until it asks). A
	// client drops the codecs its decoder cannot take from the encoder families it was told
	// (an RK3588's rkmpp and native-NVENC HEVC), so a stream is never put on NVENC when it was
	// not among them — NVENC can come back mid-session (`process::nv`).
	#[cfg(windows)] nvenc_told: Arc<std::sync::atomic::AtomicBool>,
	// Per-session screen-adaptation state (Parsec-style). When a StreamReq carries
	// `adapt: Some((paneW, paneH))` this handler switches the captured monitor to the best-fit
	// display mode and records the original here; the SessionCleanupGuard reverts it on teardown.
	// Shared by Arc with the guard so the apply-side and the revert-side see the same state.
	// Windows-only effect (the set/revert are no-ops off Windows).
	adapt_state: Arc<Mutex<crate::display_mode::AdaptState>>,
) -> impl FnMut(StreamReq, SocketAddr) + Send + 'static {
	let mut announced = false;
	// stop_tx is None: the session was registered under its own sid at accept time, so
	// `incoming[sid]` already holds the real sender — no re-insert needed.
	let mut stop_tx = stop_tx;
	// Cursor side-channel poller's liveness flag (Linux KMS path). Held across re-streams so a
	// re-stream can stop the prior poller before (maybe) starting a new one — avoids stacking
	// pollers when a session re-requests while still on the cursorless KMS capture.
	#[cfg(target_os = "linux")]
	let mut cursor_alive: Option<std::sync::Arc<std::sync::atomic::AtomicBool>> = None;
	// The last request that actually (re)started the Wayland portal+gst capture, kept so a
	// bitrate-only re-stream (ABR) can be absorbed instead of tearing the live pipeline down.
	#[cfg(target_os = "linux")]
	let mut last_wl_req: Option<StreamReq> = None;
	// What the Wayland raw-frame NVENC SDK encoder of that capture really does (RFI / intra
	// refresh, filled in by its factory once built): whether the restream fast path absorbs a
	// recovery flip (`nvenc_frames::short_gop`). None = the capture has no SDK encoder.
	#[cfg(target_os = "linux")]
	let mut wl_heals: Option<Arc<super::nvenc_frames::BuiltHeals>> = None;
	// The request the running in-process libav encode was started with (X11 hosts): a
	// bitrate / recovery-only re-request is applied live on it instead of restarting.
	#[cfg(target_os = "linux")]
	let mut last_libav_req: Option<StreamReq> = None;
	// X11 gst hosts (RK3588 / Orange Pi MPP): the IN-PROCESS `ximagesrc` pipeline (held in
	// `cap_slot`, `pulsar_core::capture::start_pipeline`) and its request — a bitrate /
	// recovery-only re-request is applied live on it, no restart — or the `gst-launch` child.
	// Shared with the thread that starts that pipeline off the session loop (it can fall back
	// to a `gst-launch` child, recorded here too). See `x11_gst::X11GstRun`.
	#[cfg(target_os = "linux")]
	let x11_run: Arc<Mutex<super::x11_gst::X11GstRun>> = Arc::new(Mutex::new(Default::default()));
	// Wayland window casts: the portal restore token of THIS session's window pick, kept
	// apart from the session's screen token so a re-stream (resolution / codec change)
	// re-opens the same window without the dialog, and a window pick never replaces the
	// screen pick. Cleared when the session streams the screen again (the next window
	// request asks anew).
	#[cfg(target_os = "linux")]
	let wl_window_token: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
	// The previous request that started a LIVE native (DXGI+NVENC) capture, kept so a re-stream
	// that only changed `display_idx` can switch the monitor IN PLACE (CaptureHandle::switch_output)
	// instead of tearing the whole pipeline down. `None` whenever the current stream isn't native
	// (ffmpeg fallback) — then a monitor change falls through to the normal restart. macOS: the
	// same for the ScreenCaptureKit + VideoToolbox capture.
	#[cfg(any(windows, target_os = "macos"))]
	let mut last_native_req: Option<StreamReq> = None;
	// How long the native capture thread's encoded-frame count has been flat, sampled on every
	// request (the client re-sends one every ~2 s, and keeps asking while its video is silent).
	#[cfg(any(windows, target_os = "macos"))]
	let mut native_watch = pulsar_capture::ProgressWatch::default();
	// Set when THIS session's native path stalled, to `process::nvenc_back_epoch()` at that
	// moment: the session keeps off NVENC until the driver has come back since (the count
	// moved on). Without it a restart would walk straight back into the capture that just
	// stalled whenever the driver itself turned out to be fine.
	#[cfg(windows)]
	let mut native_stalled_at: Option<u64> = None;
	// The encoder the running native capture was started with, and the ones (Media Foundation, the
	// software MFT) that failed for THIS session (stalled, stuck, or their build failed): the
	// session goes on with the next encoder. Nothing global — such a stall says nothing about
	// NVENC (which has its own bookkeeping, `native_stalled_at`) or other sessions.
	#[cfg(windows)]
	let mut native_enc = pulsar_capture::NativeEncoder::Nvenc;
	#[cfg(windows)]
	let mut native_off: Vec<pulsar_capture::NativeEncoder> = Vec::new();
	// The request the running ffmpeg CLI encode (Windows/macOS software/fallback path) was
	// started with, and when: ffmpeg can't change its bitrate live, so every ABR step used to
	// restart capture (a visible gap + keyframe each time → stutter, and the gap itself read as
	// congestion → more steps). Small/rapid bitrate-only steps are absorbed instead.
	// Linux: only while the stream really is on the CLI (VA-API / QSV / kmsgrab fallbacks) —
	// the in-process libav and Wayland pipelines take steps live above, and a stream on one of
	// them clears this so a request for a dead engine is never absorbed.
	let mut last_ff_req: Option<(StreamReq, std::time::Instant)> = None;
	// Set while no encoder could be started for the last request: when it is tried again.
	let mut failed_start: Option<FailedStart> = None;
	// Counts the full (re)starts: a retry queued for an older one does nothing.
	let start_no = Arc::new(std::sync::atomic::AtomicU64::new(0));
	// Cancel flag for the current stream's G2 native encode-stats reporter thread (spawned per
	// native (re)stream below). Held across restreams so a slow-path restream/teardown can stop
	// the PRIOR reporter before a new one starts — binding the reporter to its stream generation
	// instead of leaking one detached 2 Hz thread per restream (each re-pushing the OLD stream's
	// now-frozen encode-ms label for the rest of the session).
	#[cfg(any(windows, target_os = "macos"))]
	let mut stats_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>> = None;
	// The video target the media forwarder's wire pacer paces against. Shared with the running
	// forwarder and refreshed on EVERY request below, before any fast path returns: an ABR step
	// is applied live (the forwarders keep running), so they'd otherwise pace a stale rate.
	let pace_target_kbps = Arc::new(std::sync::atomic::AtomicU32::new(0));
	move |mut req: StreamReq, addr: SocketAddr| {
		// SECURITY: media goes only through the encrypted session (media-over-session, see the
		// media destinations below). A request without it (a pre-mos client) gets NO stream and
		// a stream-error line on the client, never plaintext RTP — refused before any fast path
		// or baseline bookkeeping, so it leaves the running stream's state untouched.
		if !req.media_over_session {
			tracing::warn!(%addr, "stream request without media-over-session — refusing a plaintext stream");
			let msg = crate::i18n::wire("host.plaintextRefused").to_string();
			let _ = stats_out.try_send(DataMsg::Stats(format!("!{msg}")));
			return;
		}
		// Client-requested bitrate wins; 0 falls back to the host config (as the encoders do).
		let eff_target = if req.bitrate_kbps > 0 {
			req.bitrate_kbps
		} else {
			stream_cfg.lock().unwrap().bitrate_kbps
		};
		pace_target_kbps.store(eff_target, std::sync::atomic::Ordering::Relaxed);
		// SCREEN ADAPTATION (Parsec-style) — run FIRST, before any fast-path return, so every
		// restream re-evaluates it: switch the captured monitor to the best-fit display mode for
		// the client's split pane, and revert on a later `adapt: None` (full teardown reverts via
		// SessionCleanupGuard). Per-window capture (WGC) has no monitor mode, so it ignores adapt
		// entirely. The mode change is intentionally allowed to trip the host display-mode watcher
		// / native encoder rebuild downstream — that's how the capture picks up the new geometry.
		let allow_virtual = stream_cfg.lock().unwrap().virtual_monitor;
		if let Some(idx) = apply_screen_adaptation(&req, &adapt_state, allow_virtual) {
			// The stream goes to the session's virtual monitor (the pane's exact size).
			req.display_idx = idx;
		}
		// A restart the host itself ordered (failover.rs, the window watcher): no live fast path
		// and no "unchanged bitrate step" absorb may swallow it.
		#[cfg(windows)]
		let forced = force_restart.swap(false, std::sync::atomic::Ordering::SeqCst);
		#[cfg(not(windows))]
		let forced = false;
		// A restart the host's own watchers ordered (`host::send_host_restart`): an identical
		// request that must rebuild capture (new display geometry, a closed window, an IDR by
		// restart on an encoder with no live keyframe hook) — no "unchanged" fast path or bitrate
		// absorb may take it. The Wayland portal capture follows size changes itself and ignores it.
		let host_ordered = host_restart.swap(false, std::sync::atomic::Ordering::SeqCst);
		// A window stream keeps its newest request for the window watcher (a step applied live
		// below returns before the window source is registered again).
		#[cfg(not(windows))]
		super::window_src::note_request(sid, &req);
		// last_req_store is updated below (after native_started is resolved) so the
		// display-mode watcher only fires for ffmpeg-path sessions on Windows.
		// WAYLAND BITRATE-ONLY FAST PATH — the client's ABR re-sends the full StreamReq just to
		// nudge the encode bitrate every couple seconds. gst-launch'd x264enc can't be
		// reconfigured live, and a full portal+gst restart here SIGKILLs the running gst (killing
		// the visible video) and then usually can't reach PAUSED because KWin is still tearing down
		// the old PipeWire cast — permanently black video behind a live session. So if a capture is
		// already live and ONLY the bitrate differs from the streaming request, keep the live
		// pipeline running (must be BEFORE the forwarder/audio teardown below, else we'd strand gst
		// on dead loopback ports). Real geometry/fps/codec/audio-toggle changes fall through.
		// IN-PROCESS LIBAV FAST PATH (X11 hosts): the encoder runs inside the app — a
		// bitrate step or a loss-recovery flip is applied live, no restart, no gap.
		#[cfg(target_os = "linux")]
		{
			let slot = libav_slot.lock().unwrap();
			// A host-ordered restart (new X11 geometry: host resolution change, streamed window
			// resized / closed) must rebuild x11grab, which keeps the size it opened with.
			if let (Some(engine), Some(prev)) = (slot.as_ref().filter(|_| !host_ordered), last_libav_req.as_ref()) {
				let mut probe = prev.clone();
				probe.bitrate_kbps = req.bitrate_kbps;
				probe.loss_recovery = req.loss_recovery;
				if probe == req && engine.is_alive() && !host_ordered {
					if req.bitrate_kbps > 0 && req.bitrate_kbps != prev.bitrate_kbps {
						engine.set_bitrate(req.bitrate_kbps);
					}
					if req.loss_recovery != prev.loss_recovery {
						engine.set_recovery(req.loss_recovery);
					}
					drop(slot);
					last_libav_req = Some(req.clone());
					refresh_last_req(&last_req_store, &req);
					tracing::info!(
						bitrate_kbps = req.bitrate_kbps,
						recovery = ?req.loss_recovery,
						"libav restream applied live on the in-process encoder"
					);
					return;
				}
			}
		}
		// X11 GST FAST PATHS (RK3588 / Orange Pi MPP hosts, `x11_gst.rs`). In-process `ximagesrc`
		// pipeline: a bitrate step goes to the running encoder (`bps`), a recovery flip to the
		// forced-key-unit timer — no restart, no gap. Full restart instead: a host-ordered restart
		// (new geometry / closed window), a dead pipeline (bus error), or one whose encoded-frame
		// count stopped moving (a driver call hung without a bus error — the Windows
		// NATIVE_WEDGED_AFTER lesson). While it is still STARTING (off the session loop), a
		// same-shape request only updates what it applies once up.
		#[cfg(target_os = "linux")]
		if !(pulsar_core::capture::is_wayland() && !super::mock_capture())
			&& super::x11_gst::try_live(&x11_run, &cap_slot, &req, host_ordered)
		{
			refresh_last_req(&last_req_store, &req);
			return;
		}
		// `gst-launch` child (KMS zero-copy / no in-process gst): it can't change its bitrate, so
		// a bitrate-only step it can live with is absorbed (`cli_bitrate_absorbs`: never a real
		// down-step, an up-step at most every 6 s) — the same rule as the ffmpeg CLI path on
		// Windows/macOS. The forwarder's pacer keeps the rate the child really encodes at. A dead
		// child, a host-ordered restart or any other change restarts.
		#[cfg(target_os = "linux")]
		if !host_ordered {
			if let Some(running) = super::x11_gst::child_absorbs(&x11_run, &procs, &req, cli_bitrate_absorbs) {
				pace_target_kbps.store(running, std::sync::atomic::Ordering::Relaxed);
				refresh_last_req(&last_req_store, &req);
				tracing::info!(
					from = running,
					to = req.bitrate_kbps,
					"gst child restream: bitrate-only step absorbed (a restart is a visible gap)"
				);
				return;
			}
		}
		// Wayland: a host-ordered re-issue (`host_ordered`) is absorbed here as before — tearing
		// the portal cast down for it is what leaves the video black (above); a PipeWire cast
		// renegotiates its size on a mode change itself (not verified on hardware).
		#[cfg(target_os = "linux")]
		if (pulsar_core::capture::is_wayland() && !super::mock_capture()) {
			let followed = crate::process::wayland_followed(req.display_idx, &mut wayland_pick.lock().unwrap());
			let slot = cap_slot.lock().unwrap();
			if let (Some(cap), Some(prev)) = (slot.as_ref().filter(|_| !forced), last_wl_req.as_ref()) {
				let mut probe = prev.clone();
				// It moved to the monitor that streams already.
				if followed {
					probe.display_idx = req.display_idx;
				}
				probe.bitrate_kbps = req.bitrate_kbps;
				probe.loss_recovery = req.loss_recovery;
				if probe == req {
					// The pipeline is in-process now: apply the bitrate and the recovery mode
					// LIVE on the running encoder (no restart, no portal churn).
					let applied = if req.bitrate_kbps > 0 { cap.set_bitrate(req.bitrate_kbps) } else { false };
					// Not where the built NVENC SDK encoder absorbs the flip (see `short_gop`).
					let sdk = if cap.is_raw_frames() { wl_heals.as_ref().and_then(|h| h.get()) } else { None };
					cap.set_short_gop(super::nvenc_frames::short_gop(req.loss_recovery, sdk));
					last_wl_req = Some(req.clone());
					refresh_last_req(&last_req_store, &req);
					tracing::info!(
						bitrate_kbps = req.bitrate_kbps,
						applied,
						in_process = cap.is_in_process(),
						recovery = ?req.loss_recovery,
						"wayland restream applied live on the in-process pipeline"
					);
					return;
				}
			}
		}
		// FAST PATH — a live, in-session restream the running native capture can absorb without a
		// full rebuild: a MONITOR switch (`switch_output` → in-thread re-capture on the new GPU)
		// and/or an adaptive BITRATE step (`set_bitrate` → live nvEncReconfigureEncoder). Crucially
		// this keeps a bitrate step from forcing a full restart that STACKS a second encoder onto a
		// concurrent switch (the doubled encode load + erratic switch time). Audio, the media
		// forwarders, the ffmpeg probe, and the announce state are all left untouched.
		// WEDGED PIPELINE — the fast path below only writes atomics the capture thread polls, so
		// it cannot revive a thread that died or that is stuck inside a GPU call. 2026-11-11: the
		// capture + NVENC threads of both host processes froze for 43 s and 81 s while audio and
		// data flowed; every client restream was absorbed here as `bitrate=true` and nothing
		// changed. A thread that has encoded nothing for NATIVE_WEDGED_AFTER (it re-encodes the
		// last surface on a static screen, so a healthy one never goes flat) is retired without
		// waiting on it, and this request takes the full restart below.
		#[cfg(windows)]
		{
			let mut slot = native_slot.lock().unwrap();
			let verdict = slot
				.as_ref()
				.map(|h| (h.is_alive(), native_watch.observe(h.frames_encoded(), std::time::Instant::now())));
			if let Some((alive, flat)) = verdict {
				if forced || !alive || flat >= NATIVE_WEDGED_AFTER {
					let h = slot.take().expect("checked above");
					drop(slot);
					// A forced restart already waited its 5 s in the stats reporter.
					let wait = std::time::Duration::from_millis(if forced { 500 } else { 1500 });
					let joined = h.stop_within(wait);
					tracing::warn!(
						alive,
						forced,
						flat_ms = flat.as_millis() as u64,
						joined,
						"native capture is not encoding → full restart (thread retired{})",
						if joined { "" } else { ", detached while stuck" }
					);
					// Not stoppable (inside a GPU call), encoding nothing for longer than any
					// re-init takes, or retired by the stats reporter for just that: the restart
					// below must not walk into the same capture again — NVENC is off until a
					// probe child gets an answer from the driver (`process::nv`). A thread that
					// simply died is no such sign; it gets its plain restart.
					let other = native_enc != pulsar_capture::NativeEncoder::Nvenc;
					// A stand-in for NVENC is also restarted when that is back (`failover`): no stall.
					let nvenc_back = native_stalled_at.is_some_and(|at| at != crate::process::nvenc_back_epoch());
					if alive && other && ((forced && !nvenc_back) || !joined || flat >= NATIVE_STUCK_AFTER) {
						tracing::warn!(encoder = ?native_enc, "native capture stalled → this session takes the next encoder");
						native_off.push(native_enc);
					} else if other {
						// A plain restart.
					} else if alive && (forced || !joined || flat >= NATIVE_STUCK_AFTER) {
						// (The reporter made the report itself before it forced this restart;
						// a second one would only send another probe.)
						if !forced {
							crate::process::nvenc_report_stall(if joined {
								"the native capture stopped encoding"
							} else {
								"the native capture thread is stuck in a GPU call"
							});
						}
						native_stalled_at = Some(crate::process::nvenc_back_epoch());
					}
					native_watch.reset();
					last_native_req = None;
					// The retired stream's request is also `last_ff_req` (the "unchanged
					// request" check below): a retire must restart, never be absorbed.
					last_ff_req = None;
				}
			}
		}
		// The baseline's monitor is the one the capture streams NOW: the capture follows its
		// monitor when a primary change renumbers the outputs (RunExit::Moved), so the index
		// stored at the last request may name another monitor by now — a client pick of that
		// index would then look "unchanged" and be dropped.
		#[cfg(windows)]
		if let (Some(prev), Some(h)) = (last_native_req.as_mut(), native_slot.lock().unwrap().as_ref()) {
			prev.display_idx = h.current_output();
		}
		#[cfg(windows)]
		if let Some((disp, bitrate)) =
			last_native_req.as_ref().and_then(|prev| live_change(prev, &req))
		{
			let handled = {
				let slot = native_slot.lock().unwrap();
				match slot.as_ref() {
					Some(h) => {
						// Bitrate FIRST: an accompanying switch_output rebuilds the encoder, which
						// seeds itself from the live target — so the new target must be set before it.
						if bitrate && req.bitrate_kbps > 0 {
							h.set_bitrate(req.bitrate_kbps);
						}
						if disp {
							h.switch_output(req.display_idx);
						}
						// Publish the ACTUALLY-confirmed output for the input path (not the
						// optimistically-requested one). The capture thread writes current_output()
						// after each successful build including reverts, so this reflects the real
						// streaming monitor. Using req.display_idx here would point input at monitor
						// B even when the thread reverted to A after a failed switch-build (C1).
						let actual = h.current_output();
						cur_display.store(actual, std::sync::atomic::Ordering::Relaxed);
						// Keep last_native_req.display_idx pinned to the CONFIRMED output, not the
						// requested one. This means a retry of the same monitor B (after a revert
						// to A) still sees live_change(A, B) → display_changed=true → issues
						// switch_output(B) again, rather than being a silent live_change(B,B)=None
						// that falls to the slow path. Once the thread lands on B, current_output()
						// returns B and subsequent fast-path calls advance the baseline to B. (C1)
						let mut confirmed_req = req.clone();
						confirmed_req.display_idx = actual;
						last_native_req = Some(confirmed_req);
						true
					}
					None => false,
				}
			};
			if handled {
				// Stored only while NVENC is expected back (see the end of a full restart).
				refresh_last_req(&last_req_store, &req);
				tracing::info!(display_idx = req.display_idx, disp, bitrate, "native live restream (fast path)");
				return;
			}
			// The native handle is gone (a prior restream fell back to ffmpeg) — fall through to
			// the normal restart below.
		}
		// macOS native (ScreenCaptureKit + VideoToolbox): the same two steps as above without the
		// NVENC driver bookkeeping. A thread that died or stopped encoding (it re-encodes the last
		// frame on a still screen, so a healthy one never goes flat) is retired and this request
		// takes the full restart below; otherwise a monitor switch / bitrate step is applied live.
		#[cfg(target_os = "macos")]
		{
			let mut slot = native_slot.lock().unwrap();
			let verdict = slot
				.as_ref()
				.map(|h| (h.is_alive(), native_watch.observe(h.frames_encoded(), std::time::Instant::now())));
			if let Some((alive, flat)) = verdict {
				if !alive || flat >= NATIVE_WEDGED_AFTER {
					let h = slot.take().expect("checked above");
					drop(slot);
					let joined = h.stop_within(std::time::Duration::from_millis(1500));
					tracing::warn!(
						alive,
						flat_ms = flat.as_millis() as u64,
						joined,
						"macOS native capture is not encoding → full restart"
					);
					native_watch.reset();
					last_native_req = None;
					// `last_ff_req` holds the retired stream's request too (it doubles as the
					// "unchanged request" check): this request must restart, never be absorbed.
					last_ff_req = None;
				}
			}
		}
		#[cfg(target_os = "macos")]
		if let Some((disp, bitrate)) =
			last_native_req.as_ref().filter(|_| !forced && !host_ordered).and_then(|prev| live_change(prev, &req))
		{
			let handled = {
				let slot = native_slot.lock().unwrap();
				match slot.as_ref() {
					Some(h) => {
						if bitrate && req.bitrate_kbps > 0 {
							h.set_bitrate(req.bitrate_kbps);
						}
						if disp {
							h.switch_output(req.display_idx);
						}
						// Baseline = the display actually streamed (a failed switch reverts).
						let mut confirmed_req = req.clone();
						confirmed_req.display_idx = h.current_output();
						last_native_req = Some(confirmed_req);
						true
					}
					None => false,
				}
			};
			if handled {
				// The watchers re-issue the stored request: keep its bitrate the live one.
				refresh_last_req(&last_req_store, &req);
				tracing::info!(display_idx = req.display_idx, disp, bitrate, "macOS native live restream (fast path)");
				return;
			}
		}
		// FFMPEG BITRATE-ONLY: ffmpeg can't change its bitrate live, so a step it can live with is
		// absorbed (`cli_bitrate_absorbs`: a deep down-step always restarts — the link is the
		// limit, latency first — a small one at most once per 3 s, an up-step once per 6 s). A
		// deferred step is not lost: the client keeps re-sending, and each request compares
		// against what ffmpeg is actually streaming. The pacer keeps that real rate. A recovery-mode flip still
		// restarts (short GOP needs a new encoder). Every OS: Linux X11 hosts on the CLI chain
		// (AMD/Intel VA-API / QSV when the in-process engine could not start, kmsgrab) restarted
		// ffmpeg on every ABR step before 2026-11-15 (a stream on an in-process engine, Wayland or
		// X11 gst clears `last_ff_req`). Never for a restart the host ordered itself (`forced` /
		// `host_ordered`): that request is identical to the running one ON PURPOSE (new geometry,
		// or a keyframe the CLI can only give by restarting). `last_ff_req` is set on every full
		// restart, native ones included: for a native stream it is what keeps the client's
		// periodic, unchanged re-request from restarting it (the live fast path above returns only
		// on a change); retiring a native thread clears it.
		if let Some((prev, at)) =
			last_ff_req.as_ref().filter(|_| !forced && !host_ordered && failed_start.is_none())
		{
			let mut probe = prev.clone();
			probe.bitrate_kbps = req.bitrate_kbps;
			if probe == req && cli_bitrate_absorbs(prev.bitrate_kbps, req.bitrate_kbps, at.elapsed()) {
				pace_target_kbps.store(prev.bitrate_kbps, std::sync::atomic::Ordering::Relaxed);
				refresh_last_req(&last_req_store, &req);
				tracing::info!(
					from = prev.bitrate_kbps,
					to = req.bitrate_kbps,
					"ffmpeg restream: bitrate-only step absorbed (a restart is a visible gap)"
				);
				return;
			}
		}
		// Nothing could be started for this request a moment ago: not again before the retry is due,
		// whoever asks (the client's keyframe requests re-issue it every 1.5 s). Each attempt holds
		// the session for seconds and may leave a thread behind in a GPU driver.
		let same_as_failed = match (&failed_start, last_ff_req.as_ref()) {
			(Some(f), Some((prev, _))) => {
				let mut probe = prev.clone();
				probe.bitrate_kbps = req.bitrate_kbps;
				let same = probe == req;
				if same && !forced && !f.due(std::time::Instant::now()) {
					refresh_last_req(&last_req_store, &req);
					return;
				}
				same
			}
			_ => false,
		};
		if !same_as_failed {
			failed_start = None;
		}
		let this_start = start_no.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
		last_ff_req = Some((req.clone(), std::time::Instant::now()));
		let cfg = stream_cfg.lock().unwrap().clone();
		// A (re-)stream supersedes any prior cursor poller; the (maybe) new KMS branch below
		// starts a fresh one. Stopping here keeps it at most one per session.
		#[cfg(target_os = "linux")]
		if let Some(flag) = cursor_alive.take() {
			flag.store(false, std::sync::atomic::Ordering::SeqCst);
		}

		// Media destinations. Media-over-session (client opted in + this host advertised
		// `mos`): the encoders target LOCAL loopback intakes whose forwarders ship each
		// datagram through the encrypted session — ONE external socket total. A re-stream
		// replaces the forwarders (fresh retransmit ring / NACK channel).
		// SECURITY: it is the only encrypted media path. The legacy flow (plain UDP RTP
		// straight to the client's ports) is never used any more: a request without
		// `media_over_session` (a pre-mos client) or a forwarder that could not start gets
		// NO stream and a stream-error line on the client, never plaintext media.
		for h in fwd_slot.lock().unwrap().drain(..) {
			h.abort();
		}
		*nack_slot.lock().unwrap() = None;
		let lo = std::net::IpAddr::from([127, 0, 0, 1]);
		let (vdest, adest) = match spawn_media_forwarders(
			&media_tx,
			&nack_slot,
			&fwd_slot,
			(req.fec || req.fec_rs).then(|| (req.fec_rs, fec_n.clone())),
			pace_target_kbps.clone(),
			pace_loss.clone(),
			media_sent.clone(),
			req.audio_fec,
		) {
			Some((vp, ap)) => (
				SocketAddr::new(lo, vp),
				SocketAddr::new(lo, if req.audio_port > 0 { ap } else { 0 }),
			),
			None => {
				tracing::error!("media forwarders failed to start — no stream (never plaintext)");
				let msg = crate::i18n::wire("host.mediaForwarderFailed").to_string();
				let _ = stats_out.try_send(DataMsg::Stats(format!("!{msg}")));
				// The running encode (if any) now feeds dead loopback intakes: forget every
				// live-restream baseline so the client's next request takes the full restart
				// (which replaces that encode) instead of being absorbed as a bitrate step.
				#[cfg(not(target_os = "linux"))]
				{
					last_ff_req = None;
				}
				#[cfg(any(windows, target_os = "macos"))]
				{
					last_native_req = None;
				}
				#[cfg(target_os = "linux")]
				{
					last_wl_req = None;
					last_libav_req = None;
				}
				return;
			}
		};

		// First stream request reveals this connection's mode: upgrade the connections
		// window entry and bring the window forward (Remote) or leave it minimized (Game).
		// Done once (not on re-streams) so a live resolution change doesn't re-pop it.
		if !announced {
			announced = true;
			let mode = if req.game_mode {
				crate::state::ConnMode::Game
			} else {
				crate::state::ConnMode::Remote
			};
			// Upgrade THIS session's active entry (keyed by sid) with the confirmed mode
			// (accept-time pre-registered it as Remote as a default; now we know the real
			// value). Same-host co-op: each session has its own sid key, so this never
			// touches a sibling pane from the same device. Only the mode changes, under one
			// lock: a view_only flag the operator toggled meanwhile (C9) and the client's
			// cursor-label preference (pushed before StartStream) stay as they are.
			active
				.lock()
				.unwrap()
				.entry(sid)
				.and_modify(|ci| ci.mode = mode)
				.or_insert_with(|| crate::state::ConnInfo {
					peer: peer.clone(),
					since_ms,
					mode,
					view_only: true,
					blocked: false,
					peer_key: None,
					cursor_label: true,
				});
			// stop_tx is None now in the normal flow (the session was registered under its
			// own sid at accept time, so there is no collision to defer around). The defensive
			// re-insert is kept (keyed by sid) for any future caller that passes Some.
			if let Some(tx) = stop_tx.take() {
				incoming.lock().unwrap().insert(sid, (peer.clone(), tx));
			}
			host_out
				.lock()
				.unwrap()
				.insert(sid, (peer.clone(), out_tx.clone()));
			// Open or update the connections window. Game: keep it minimized (taskbar only) —
			// it must not cover the game, steal its focus or appear in a Desktop game stream;
			// the host opens it from the sidebar. Remote: bring it forward only when the host
			// asked for that (Settings → Security); by default it also stays in the taskbar
			// and a toast says who connected, so the host's own game or work keeps the focus
			// (issue #31). Clicking the toast brings the window forward.
			let forward = !req.game_mode
				&& app_h.state::<AppState>().config.lock().unwrap().connections_window_forward;
			crate::connections::open_or_update(
				&app_h,
				if forward {
					crate::connections::Surface::Forward
				} else {
					crate::connections::Surface::Background
				},
			);
			if !req.game_mode && !forward {
				let st = app_h.state::<AppState>();
				let name = st
					.peer_meta
					.lock()
					.unwrap()
					.get(&peer)
					.and_then(|m| m.0.clone())
					.filter(|n| !n.trim().is_empty())
					.or_else(|| st.peer_ids.lock().unwrap().get(&peer).cloned())
					.unwrap_or_default();
				crate::toast::connected(&app_h, &name);
			}
			// Identity push (host → client) is ALSO deferred to here: at accept time
			// the client is still inside query_stream_caps' wait loop, which discards
			// every non-StreamCaps frame — a PeerName/Avatar queued there never
			// reached its UI. By the first stream request the client's hold loop owns
			// the read side. Avatar resolve may decode a full-size wallpaper → too
			// slow for this closure, so it runs on a blocking thread; honors the
			// avatar_mode setting (anonymous = nothing sent); best-effort.
			let _ = stats_out.try_send(DataMsg::PeerName(self_name.clone()));
			let av_tx = stats_out.clone();
			let av_app = app_h.clone();
			let av_mode = tauri::Manager::state::<AppState>(&app_h)
				.config
				.lock()
				.unwrap()
				.avatar_mode
				.clone();
			tokio::task::spawn_blocking(move || {
				if let Some(png) = crate::avatar::avatar_png(&av_app, &av_mode) {
					let _ = av_tx.try_send(DataMsg::Avatar(png));
				}
			});
		}

		// Wayland: x11grab of rootless Xwayland is black, so capture the
		// real screen (and inject input) through the desktop portals.
		#[cfg(target_os = "linux")]
		if (pulsar_core::capture::is_wayland() && !super::mock_capture()) {
			// Record the req that this full (re)start streams, so a later bitrate-only ABR
			// re-stream is absorbed by the fast path above instead of restarting the pipeline.
			last_wl_req = Some(req.clone());
			// Not an ffmpeg CLI video stream: never absorb a step for it below.
			last_ff_req = None;
			// A (re-)stream restarts capture: kill any audio ffmpeg already running for
			// this session before spawning the new one, so a live re-stream (resolution/
			// codec/fps/audio-toggle change) doesn't stack audio encoders. (The video
			// capture is restarted separately via `cap_slot` in the async task below.)
			crate::process::drain_procs(&procs, &proc_epoch);
			let ip = vdest.ip().to_string();
			let port = vdest.port();
			// Client-requested bitrate wins; 0 falls back to the host config.
			let eff_bitrate = if req.bitrate_kbps > 0 {
				req.bitrate_kbps
			} else {
				cfg.bitrate_kbps
			};
			let req_fps = if req.fps > 0 { req.fps } else { cfg.fps };
			// Negotiate against the host panel (see the main path below for the rationale).
			let panel_hz = crate::util::host_panel_hz();
			let eff_fps = match panel_hz {
				Some(hz) => req_fps.min(hz),
				None => req_fps,
			};
			// Floor it: req_fps/cfg.fps can both be 0 → GStreamer framerate=0/1 errors.
			let eff_fps = clamp_fps(eff_fps);
			tracing::info!(
				req_fps,
				cfg_fps = cfg.fps,
				panel_hz = panel_hz.unwrap_or(0),
				eff_fps,
				"host stream fps resolved (wayland)"
			);
			let (bitrate, fps) = (eff_bitrate, eff_fps);
			// Pick the gst encoder family + codec from what THIS box validated
			// (mpp/vaapi/nv hardware first, x264 terminal) honoring the request.
			// Falls back to plain x264/H.264 when nothing probed (gst missing —
			// the spawn then fails visibly, same as the old hardcoded pipeline).
			let enc_pref = if req.encoder.is_empty() {
				cfg.encoder.clone()
			} else {
				req.encoder.clone()
			};
			let validated = super::linux_encoders(crate::process::validated_gst_encoders());
			let ask = codec_to_stream(&req.codec, &req.decode_codecs, req.follows_codec, |c| validated.iter().any(|(_, have)| have.contains(&c)));
			let (genc, gcodec) = crate::process::pick_gst(&validated, &enc_pref, &ask)
				.unwrap_or((pipeline::gst::GstEncoder::X264, pipeline::VCodec::H264));
			if codec_from_str(&ask) == pipeline::VCodec::Av1 && gcodec != pipeline::VCodec::Av1 {
				// The client's decoder is set up for AV1 and no encoder here has it (any more):
				// another codec would stay black. Its next connection gets caps without AV1.
				cap_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
				if let Some(old) = cap_slot.lock().unwrap().take() {
					tokio::spawn(old.stop());
				}
				super::linux_av1::report(&stats_out, &app_h, &peer, sid, crate::i18n::wire("host.av1Failed").to_string());
				return;
			}
			if let Some(msg) = other_codec_error(&ask, &req.decode_codecs, (!validated.is_empty()).then_some(gcodec)) {
				cap_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
				if let Some(old) = cap_slot.lock().unwrap().take() {
					tokio::spawn(old.stop());
				}
				super::linux_av1::report(&stats_out, &app_h, &peer, sid, msg);
				return;
			}
			// NVIDIA: the NVENC SDK encoder on the portal's raw frames (reference-frame
			// invalidation on a client-reported loss); pulsar-core falls back to the gst encoder
			// on the same portal session when it cannot be built.
			let sdk = super::nvenc_frames::for_stream(&req, genc, gcodec, fps, bitrate, vdest);
			// The gst encoder: the pick's own, or another family's when only the SDK has the codec.
			let gst_enc = crate::process::gst_encoder_for(&validated, genc, gcodec, |e| {
				crate::process::gst_fragment(e, gcodec, bitrate, fps, req.loss_recovery)
			})
			// Nothing validated: a plain x264 start fails visibly.
			.or_else(|| {
				(gcodec == pipeline::VCodec::H264).then(|| {
					let x264 = pipeline::gst::GstEncoder::X264;
					let f = pipeline::gst::encoder_fragment_with(x264, gcodec, bitrate, fps, req.loss_recovery);
					(x264, f.expect("x264/h264 fragment always builds"))
				})
			});
			let (gst_family, fragment) = match gst_enc {
				Some((e, f)) => (Some(e), f),
				// Empty = the SDK encoder or nothing (`capture::start_full_with_au`).
				None => (None, String::new()),
			};
			// Encode summary for the client's stats panel (the Wayland path never sent
			// one before, so the panel showed nothing).
			let fps_part = if eff_fps != req_fps {
				format!("{}fps ({} {})", fps, crate::i18n::wire("stream.fpsRequested"), req_fps)
			} else {
				format!("{}fps", fps)
			};
			let wl_label = format!(
				"{} · {} · — · {} · {} {}",
				codec_part(gcodec, &req.codec),
				gst_family.unwrap_or(genc).label(),
				fps_part,
				(bitrate as f32 / 1000.0).round() as u32,
				crate::i18n::wire("stream.mbitTarget")
			);
			crate::hw_report::journal::note_host_stream(&wl_label, "portal (PipeWire)");
			let _ = stats_out.try_send(DataMsg::Stats(wl_label));
			// Per-window capture (the client's "Pencere" pick, or the game this session
			// launched): Wayland gives no program other programs' windows, so the portal
			// dialog offers windows only and the person at the host picks one. Scaled into the
			// client's requested box (`fit_within` of the cast) so a resize never changes the
			// encoded size. Untested on Wayland hardware.
			let wl_window = matches!(
				super::window_src::current_target(req.window_hwnd.or_else(|| *launched_hwnd.lock().unwrap())),
				Some(super::window_src::Target::Portal)
			);
			let source = if wl_window {
				let w = if req.width > 0 { req.width } else { cfg.width };
				let h = if req.height > 0 { req.height } else { cfg.height };
				pulsar_core::capture::Source::Window { max: clamp_dims(w, h) }
			} else {
				*wl_window_token.lock().unwrap() = None;
				pulsar_core::capture::Source::Screen
			};
			// A paired device's monitor share outlives the session (`pairing::set_screen`): its
			// next connection starts without the dialog. Never a window, never another client.
			let trusted = device.filter(|(k, pq)| !wl_window && crate::pairing::is_paired(&app_h, k, pq.as_ref()));
			// The token of the kind being opened (both live for this session only; a new
			// connection opens the dialog again, a paired device's excepted).
			let token_slot = if wl_window { wl_window_token.clone() } else { restore_token.clone() };
			// Screen casts: the portal can't be told which monitor to share: its restore token
			// silently brings the last pick back. When the client asks for a different monitor
			// than the one the last portal pick showed, drop the token so the picker opens again
			// and the person at the host chooses (the dialog decides). Only for a NEW request: a
			// re-stream of the request already answered restores silently even when the host
			// person picked another monitor. Untested on Wayland hardware.
			let token = if wl_window {
				token_slot.lock().unwrap().clone()
			} else {
				let monitors = pulsar_core::displays::count();
				let last = *wayland_pick.lock().unwrap();
				if crate::process::wayland_wants_repick(req.display_idx, last, monitors) {
					tracing::info!(
						requested = req.display_idx,
						?last,
						"wayland: another monitor requested — re-opening the portal picker"
					);
					None
				} else {
					let own = token_slot.lock().unwrap().clone();
					own.or_else(|| trusted.and_then(|(k, pq)| crate::pairing::screen(&app_h, &k, pq.as_ref())))
				}
			};
			// A new dialog, or the share remembered for this pairing. One the host user gave before
			// the device paired (again) stays one for this session: the next connection asks once.
			let trusted = trusted
				.filter(|(k, pq)| token.is_none() || crate::pairing::screen(&app_h, k, pq.as_ref()) == token);
			let remember = trusted.map(|(k, pq)| {
				let app = app_h.clone();
				Box::new(move |token| crate::pairing::set_screen(&app, &k, pq.as_ref(), token))
					as pulsar_core::capture::RememberFn
			});
			// No token = the picker dialog shows: its answer belongs to THIS request.
			let picker_shown = token.is_none();
			let requested_idx = req.display_idx;
			let wayland_pick = wayland_pick.clone();
			let (frames, heals) = sdk.unzip();
			wl_heals = heals;
			// AV1 out of a gst encoder: the app sends its temporal units.
			let mut on_au = None;
			let mut au_count = None;
			let mut av1 = None;
			if gcodec == pipeline::VCodec::Av1 {
				match super::linux_av1::packetizer(vdest, fps, pace_target_kbps.clone()) {
					Ok((f, n)) => (on_au, au_count) = (Some(f), Some(n)),
					Err(e) => tracing::warn!("no socket for the AV1 packetizer: {e}"),
				}
				av1 = Some(super::linux_av1::Av1Start {
					tried: frames.is_some().then_some(genc).into_iter().chain(gst_family).collect(),
					req: req.clone(),
					retry_tx: retry_tx.clone(),
					host_restart: host_restart.clone(),
					stats: stats_out.clone(),
					app_h: app_h.clone(),
					peer: peer.clone(),
					sid,
				});
			}
			// The stats line once the SDK encoder took the stream (the one above names the gst pick).
			let sdk_label = format!(
				"{} · {} · — · {} · {} {}",
				codec_part(gcodec, &req.codec),
				HwEncoder::Nvenc.label(),
				fps_part,
				(bitrate as f32 / 1000.0).round() as u32,
				crate::i18n::wire("stream.mbitTarget")
			);
			// AppImage: an encoder that only validated on the system gst runs there.
			let system_gst = gst_family.is_some_and(|e| crate::process::gst_on_system(e, gcodec));
			let restore_token = token_slot;
			let cap_slot = cap_slot.clone();
			// This (re-)stream's generation: capture::start can sit in the portal
			// dialog for seconds; teardown and any newer re-stream bump the counter,
			// telling a stale task to discard its fresh capture (see go_online).
			let gen = cap_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
			let cap_gen = cap_gen.clone();
			// Clone for the spawned capture task; the param `app_h` stays owned so the
			// synchronous audio+host-mute below (and FnMut re-calls) can still use it.
			let app_h_task = app_h.clone();
			let audio_peer = peer.clone();
			let peer = peer.clone();
			let stats_task = stats_out.clone();
			tokio::spawn(async move {
				use std::sync::atomic::Ordering;
				// Already superseded before we even started (overlapping re-streams):
				// leave the prior capture to the newer task.
				if cap_gen.load(Ordering::SeqCst) != gen {
					return;
				}
				// A (re-)stream restarts capture: stop the prior WaylandCapture FIRST —
				// kill its gst-launch AND close the portal session. WaylandCapture has no
				// Drop and the gst child has PR_SET_PDEATHSIG, so a bare overwrite would
				// neither kill it nor stop the duplicate RTP (and the compositor would keep
				// showing "screen is being shared"). Take the Option in its own statement so
				// the MutexGuard is dropped before the `.await` (std guards are !Send).
				let prev = cap_slot.lock().unwrap().take();
				if let Some(p) = prev {
					p.stop().await;
				}
				// The portal screen-picker inside capture::start can stay open for
				// seconds. If the session tears down meanwhile (both the disconnect
				// cleanup and the abort guard bump cap_gen), drop the start future
				// instead of leaving the dialog up — capture.rs's SessionCloseGuard
				// then closes the portal session and dismisses the picker.
				// Restoring a share takes its permission out of the portal and puts it back when
				// the cast starts: one at a time (a wait that a dialog cannot hold up for long),
				// and given a moment to finish when superseded, or the next start has to ask.
				let restoring = token.is_some();
				let mut superseded: Option<std::time::Instant> = None;
				let started = {
					let start_fut = async {
						static RESTORE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
						let _one = if restoring {
							tokio::time::timeout(std::time::Duration::from_secs(3), RESTORE.lock()).await.ok()
						} else {
							None
						};
						// Superseded (or the device revoked) while waiting: leave the share alone.
						if cap_gen.load(Ordering::SeqCst) != gen {
							return None;
						}
						let res = pulsar_core::capture::start_remembered(
							&ip, port, &fragment, token, system_gst, source, frames, on_au, remember,
						)
						.await;
						Some(res)
					};
					tokio::pin!(start_fut);
					loop {
						tokio::select! {
							res = &mut start_fut => break res,
							_ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {
								if cap_gen.load(Ordering::SeqCst) != gen {
									let since = *superseded.get_or_insert_with(std::time::Instant::now);
									if !restoring || since.elapsed() >= std::time::Duration::from_secs(2) {
										break None;
									}
								}
							}
						}
					}
				};
				let Some(start_res) = started else { return };
				match start_res {
					Ok((cap, new_token)) => {
						// Superseded while it finished: the newer start's pick and token count.
						if cap_gen.load(Ordering::SeqCst) != gen {
							cap.stop().await;
							return;
						}
						// None = the portal kept nothing, and the token used here is spent.
						*restore_token.lock().unwrap() = new_token;
						// Which monitor the portal pick actually streams (its geometry in the
						// output layout), for the next re-stream's repick decision. Screen casts
						// only: a window cast has no monitor (and its own token).
						if !wl_window {
							let picked = cap
								.stream_rect()
								.and_then(|(x, y, w, h)| {
									pulsar_core::displays::index_of_rect(&pulsar_core::displays::list(), x, y, w, h)
								})
								.map(|p| p as u32);
							{
								let mut pick = wayland_pick.lock().unwrap();
								if picker_shown || pick.requested.is_none() {
									pick.requested = Some(requested_idx);
								}
								pick.picked = picked;
							}
							if let Some(p) = picked.filter(|p| *p != requested_idx) {
								// The person at the host shared another monitor than the client
								// asked for: move the client's picker (and its next requests) there.
								tracing::warn!(
									requested = requested_idx,
									picked = p,
									"wayland: the portal pick streams another monitor than the client asked for"
								);
								let _ = stats_task.try_send(DataMsg::StreamedDisplay(p));
							}
						}
						// Until its first picture, an AV1 gst encoder counts as not started.
						let mut first_au = au_count.filter(|_| !cap.is_raw_frames());
						if cap.is_raw_frames() {
							crate::hw_report::journal::note_host_stream(&sdk_label, "portal (PipeWire)");
							let _ = stats_task.try_send(DataMsg::Stats(sdk_label));
						}
						// Store under the slot lock ONLY while still current: a session
						// that tore down (or re-streamed) during the portal dialog gets
						// its fresh capture STOPPED instead of stored into a dead slot
						// (orphaned "screen is being shared" + gst until app exit).
						let stale = {
							let mut slot = cap_slot.lock().unwrap();
							if cap_gen.load(Ordering::SeqCst) == gen {
								*slot = Some(cap);
								None
							} else {
								Some(cap)
							}
						};
						if let Some(c) = stale {
							c.stop().await;
							return;
						}
						let _ = app_h_task.emit(
							"session",
							SessionEvent {
								kind: "stream".into(),
								peer: peer.clone(),
								sid,
								detail: if wl_window { "Wayland · pencere" } else { "Wayland · ekran + kontrol" }
									.into(),
							},
						);
						// Nothing else notices a pipeline that dies mid-stream (gst error/EOS,
						// the gst-launch fallback exiting): the viewer would sit on its last
						// frame or black. Report it once, like a failed start.
						let started_at = std::time::Instant::now();
						loop {
							tokio::time::sleep(std::time::Duration::from_secs(1)).await;
							if cap_gen.load(Ordering::SeqCst) != gen {
								return;
							}
							let alive = cap_slot.lock().unwrap().as_ref().map(|c| c.is_alive());
							if first_au.as_ref().is_some_and(|n| n.load(Ordering::Relaxed) > 0) {
								first_au = None;
							}
							let given_up = alive == Some(false) || started_at.elapsed() >= AV1_FIRST_PICTURE_WITHIN;
							if first_au.is_some() && given_up {
								// Out of the slot first: a restart must not be absorbed by it.
								let dead = {
									let mut slot = cap_slot.lock().unwrap();
									if cap_gen.load(Ordering::SeqCst) != gen {
										return;
									}
									slot.take()
								};
								if let Some(c) = dead {
									c.stop().await;
								}
								if let Some(av1) = av1.take() {
									av1.failed("the encoder put out no picture");
								}
								return;
							}
							match alive {
								Some(true) => continue,
								None => return,
								Some(false) => break,
							}
						}
						tracing::error!("wayland capture pipeline died mid-stream");
						let msg = crate::i18n::wire("host.captureStopped").to_string();
						let _ = stats_task.try_send(DataMsg::Stats(format!("!{msg}")));
						let _ = app_h_task.emit(
							"session",
							SessionEvent {
								kind: "stream".into(),
								peer,
								sid,
								detail: msg,
							},
						);
					}
					Err(e) => {
						// LOG it (not just the UI event): a headless/CLI host has no webview for the
						// toast, so a Wayland capture failure (portal/pipewire/gst) was otherwise invisible.
						tracing::error!(err = %e, "wayland capture::start failed");
						// Superseded while it finished: the newer start (or the end of the session) counts.
						if cap_gen.load(Ordering::SeqCst) != gen {
							return;
						}
						// The AV1 encoder itself failed (not the portal, which was never asked or
						// was dismissed).
						let encoder_failed = e.downcast_ref::<pulsar_core::capture::StartError>().is_some();
						if let Some(av1) = av1.take().filter(|_| encoder_failed) {
							av1.failed(&e.to_string());
							return;
						}
						// And tell the CLIENT ("!" = stream error, see on_failed below): the
						// viewer otherwise waited on a black screen with no hint why.
						let msg = format!("{}: {e}", crate::i18n::wire("host.captureFailed"));
						let _ = stats_task.try_send(DataMsg::Stats(format!("!{msg}")));
						let _ = app_h_task.emit(
							"session",
							SessionEvent {
								kind: "stream".into(),
								peer,
								sid,
								detail: msg,
							},
						);
					}
				}
			});
			// Audio + host-mute on Wayland too (the early return above used to skip both,
			// so a Wayland host streamed silent video and never muted in game mode). Runs
			// synchronously in the closure body, like the X11 path; the Pulse `.monitor`
			// ffmpeg is tracked in `procs` and killed on (re-)stream/teardown.
			let ffmpeg = ffmpeg_bin(&app_h);
			// No per-process audio loopback on the Wayland path (process-loopback is Windows-only).
			if let Some(note) = start_audio_and_mute(&procs, &ffmpeg, &app_h, adest, &req, sid, None, &proc_epoch) {
				let _ = app_h.emit(
					"session",
					SessionEvent { kind: "stream".into(), peer: audio_peer, sid, detail: note.into() },
				);
			}
			return;
		}

		// A (re-)stream request restarts capture: kill any ffmpeg already running for this
		// session before spawning the new one (this is how a live resolution change from the
		// client takes effect). The epoch bump inside also retires the PREVIOUS stream's
		// encode fallback chain, if one is still walking its candidate list.
		crate::process::drain_procs(&procs, &proc_epoch);
		// The previous stream's in-process window source (macOS ScreenCaptureKit), if any.
		#[cfg(not(windows))]
		super::window_src::stop(sid);
		#[cfg(target_os = "linux")]
		if let Some(engine) = libav_slot.lock().unwrap().take() {
			engine.stop();
			last_libav_req = None;
		}
		// X11 gst: retire the prior in-process `ximagesrc` pipeline (in `cap_slot` — on an X11
		// host the slot never holds a portal capture) without blocking this loop: taken out of
		// the slot at once, torn down on a helper thread that an in-process start below joins
		// first (`x11_gst::retire`). The child (`procs`) was killed by the drain above.
		#[cfg(target_os = "linux")]
		let x11_teardown = if !(pulsar_core::capture::is_wayland() && !super::mock_capture()) {
			super::x11_gst::retire(&x11_run, &cap_slot, &cap_gen)
		} else {
			None
		};
		// The generation THIS stream's children (and its fallback chain) belong to.
		let stream_epoch = proc_epoch.load(std::sync::atomic::Ordering::SeqCst);
		// Same for the native capture thread, if the prior (re)stream used it.
		#[cfg(windows)]
		if let Some(h) = native_slot.lock().unwrap().take() {
			// Bounded: a thread stuck inside a GPU call must not hang this restream.
			if !h.stop_within(NATIVE_STOP_WAIT) {
				tracing::warn!(
					wait_ms = NATIVE_STOP_WAIT.as_millis() as u64,
					"native capture thread did not stop in time — detached, restarting anyway"
				);
				// It sits inside a GPU call. The capture this restream is about to start must
				// not walk into the same driver (its build would only time out): NVENC is off
				// until a probe child gets an answer (`process::nv`) — or, for another
				// encoder, this session takes the next one.
				if native_enc != pulsar_capture::NativeEncoder::Nvenc {
					native_off.push(native_enc);
				} else {
					crate::process::nvenc_report_stall("the native capture thread is stuck in a GPU call");
					native_stalled_at = Some(crate::process::nvenc_back_epoch());
				}
			}
			native_watch.reset();
		}
		#[cfg(target_os = "macos")]
		if let Some(h) = native_slot.lock().unwrap().take() {
			if !h.stop_within(NATIVE_STOP_WAIT) {
				tracing::warn!("macOS native capture thread did not stop in time — detached, restarting anyway");
			}
			native_watch.reset();
		}
		// Stop the prior stream's G2 encode-stats reporter (bound to that now-stopped capture)
		// so it doesn't linger past this restream re-pushing the old, now-frozen encode-ms label
		// — one leaked thread per restream otherwise. (Full session teardown is handled instead by
		// the shared out_tx closing, which the reporter treats as its other exit condition.)
		#[cfg(any(windows, target_os = "macos"))]
		if let Some(c) = stats_cancel.take() {
			c.store(true, std::sync::atomic::Ordering::Relaxed);
		}
		// Clear the live-confirmed output Arc so on_input falls back to cur_display while
		// no native handle is active (ffmpeg path or between teardown and a new handle). (C4)
		// Also clear the build-generation Arc (C8) for the same reason.
		#[cfg(windows)]
		{
			*native_out_arc.lock().unwrap() = None;
			*native_gen_arc.lock().unwrap() = None;
		}
		// Client-requested size/fps/bitrate win; 0 falls back to the host config.
		let eff_w = if req.width > 0 { req.width } else { cfg.width };
		let eff_h = if req.height > 0 {
			req.height
		} else {
			cfg.height
		};
		let req_fps = if req.fps > 0 { req.fps } else { cfg.fps };
		// Negotiate against the host panel: encoding above the host's own refresh just
		// produces duplicate frames at extra cost (the user-visible "I picked 120,
		// nothing changes" was a 120-req on a slower panel), so clamp to it when known.
		let panel_hz = crate::util::host_panel_hz();
		let eff_fps = match panel_hz {
			Some(hz) => req_fps.min(hz),
			None => req_fps,
		};
		// Diagnostic ceiling (`PULSAR_MAX_FPS`): bisect client-decoder fps limits live.
		let eff_fps = match std::env::var("PULSAR_MAX_FPS")
			.ok()
			.and_then(|v| v.parse::<u32>().ok())
		{
			Some(m) => eff_fps.min(m),
			None => eff_fps,
		};
		// Floor it AFTER every adjustment: req_fps, cfg.fps, the panel clamp and the
		// diagnostic ceiling can all drive this to 0 → `-r 0` / native NVENC with a
		// 0 fps. A 0 here is poison on every path, so clamp last.
		let eff_fps = clamp_fps(eff_fps);
		tracing::info!(
			req_fps,
			cfg_fps = cfg.fps,
			panel_hz = panel_hz.unwrap_or(0),
			eff_fps,
			"host stream fps resolved"
		);
		let eff_bitrate = if req.bitrate_kbps > 0 {
			req.bitrate_kbps
		} else {
			cfg.bitrate_kbps
		};
		// Clamp the capture resolution to the host's actual screen. ffmpeg's x11grab/gdigrab grab a
		// REGION of size `-video_size`, which must be ≤ the screen or ffmpeg dies ("Capture area …
		// outside the screen size") and streams NO video — hit when a 1440p-configured stream
		// targets a 1080p host (e.g. an Orange Pi acting as host). Windows captures via the native
		// DXGI path (scales internally), so this only guards the ffmpeg capture path.
		#[cfg(not(windows))]
		let (eff_w, eff_h) = match crate::util::display_size(&cfg.display) {
			Some((sw, sh)) if eff_w > sw || eff_h > sh => (sw, sh),
			_ => (eff_w, eff_h),
		};
		// Floor the resolved size on ALL platforms: req+cfg can both be 0 (0×0 reaches
		// native NVENC/DXGI on Windows, where the clamp above is compiled out and only
		// shrinks anyway) → encoder init crash / dead stream. Apply after the Unix
		// screen-clamp so a legitimately-clamped size is preserved, only floored.
		let (eff_w, eff_h) = clamp_dims(eff_w, eff_h);
		// The client's size is a BOX (its ladder point, built from the monitor size it knew): fit
		// the streamed monitor's own aspect into it. The ffmpeg `-s` scale, ScreenCaptureKit and
		// the Linux paths encode exactly this size, so a box of another aspect squashed the
		// picture — a monitor that changed mode mid-session (its twin unplugged: 16:9 → 16:10)
		// streamed stretched until a reconnect (2026-11-21). A window capture fits its window's
		// own aspect further down.
		let (eff_w, eff_h) = if req.window_hwnd.is_none() {
			match crate::process::host_displays().into_iter().find(|d| d.idx == req.display_idx) {
				Some(d) if d.width > 0 && d.height > 0 => {
					let fit = pulsar_capture::fit_aspect(d.width, d.height, eff_w, eff_h);
					if fit != (eff_w, eff_h) {
						tracing::info!(
							asked = %format!("{eff_w}x{eff_h}"),
							monitor = %format!("{}x{}", d.width, d.height),
							stream = %format!("{}x{}", fit.0, fit.1),
							"stream size fitted to the monitor's aspect"
						);
					}
					fit
				}
				_ => (eff_w, eff_h),
			}
		} else {
			(eff_w, eff_h)
		};
		// PER-WINDOW capture off Windows (Windows resolves its WGC target further down): the
		// client's window pick (`req.window_hwnd`), else the window of the game this session
		// launched. Linux X11 grabs the X window by id. macOS captures it through
		// ScreenCaptureKit: the NATIVE path below (SCK window → VideoToolbox in-process: live
		// bitrate, keyframe on request) when it is taken, else a loopback frame server for
		// ffmpeg (`window_capture::serve_for`, started after the native decision so ONE
		// ScreenCaptureKit stream runs per window). The stream is the window's own aspect
		// fitted into the requested box (never upscaled). A window that is gone (or a
		// ScreenCaptureKit start that fails) streams the screen instead — as Windows does
		// when its window capture can't start. A window stream also maps the session's
		// pointer onto the window and brings it to the front (`window_src::began`); the
		// host's window watcher restarts the stream when it is resized or closed. Run off
		// the async workers (`blocking`): the ScreenCaptureKit query can wait ~5 s behind the
		// Screen Recording prompt. Untested on Linux X11 / macOS hardware.
		#[cfg(target_os = "macos")]
		let window_box = (eff_w, eff_h);
		#[cfg(not(windows))]
		let host_window: Option<(super::window_src::Target, (u32, u32))> = {
			use super::window_src::{self as ws, Target};
			let want = req.window_hwnd.or_else(|| *launched_hwnd.lock().unwrap());
			ws::blocking(|| {
				let picked = match ws::current_target(want) {
					Some(t @ (Target::X11(id) | Target::Mac(id))) => match ws::window_size(id) {
						Some(size) => Some((t, ws::encode_size(size, (eff_w, eff_h)))),
						None => {
							tracing::warn!(id, "the chosen window is gone, streaming the screen");
							None
						}
					},
					_ => None,
				};
				// macOS registers the window once its source has started (below).
				if let Some((Target::X11(id), _)) = picked {
					ws::began(sid, id, req.clone());
				}
				picked
			})
		};
		#[cfg(not(windows))]
		let (eff_w, eff_h) = host_window.as_ref().map_or((eff_w, eff_h), |(_, s)| *s);
		// The macOS window this stream should show (`None` = the screen).
		#[cfg(target_os = "macos")]
		let mac_window: Option<u64> = match host_window {
			Some((super::window_src::Target::Mac(id), _)) => Some(id),
			_ => None,
		};
		// The X window this stream grabs (gst `ximagesrc xid=` / x11grab `-window_id`).
		#[cfg(target_os = "linux")]
		let win_xid: Option<u64> = match host_window {
			Some((super::window_src::Target::X11(id), ..)) => Some(id),
			_ => None,
		};
		let ffmpeg = ffmpeg_bin(&app_h);
		// The viewer picks the encoder live from the session menu (sent in the
		// stream request); an empty request falls back to the host's own setting.
		// `resolve` still degrades gracefully if this host lacks that encoder.
		let enc_pref = if req.encoder.is_empty() {
			cfg.encoder.clone()
		} else {
			req.encoder.clone()
		};
		// Probe the encoders ONCE: which backends exist, and (per backend) which
		// codecs. `resolve` degrades the encoder; `resolve_codec` then degrades the codec
		// to what that encoder can actually emit (requested → H.264 → first available), so a
		// HEVC/AV1 request on a build lacking it falls back instead of failing.
		let enc_text = crate::process::encoders_text(&ffmpeg);
		let encoder = pipeline::resolve(encoder_from_str(&enc_pref), &pipeline::detect(&enc_text));
		// An AUTO pick refined by the startup probe (Windows): name detection lists every
		// family the ffmpeg build was compiled with — on a GP108 box `h264_nvenc` is listed
		// with no NVENC silicon behind it, so the quality-order pick lands on a dead encoder
		// every session. The startup probe (real one-frame encodes + the native NVENC SDK
		// session check) already knows which families actually work here; when it has
		// finished, resolve Auto against THAT set so the first spawn is a working one. An
		// explicit client/host pick is honored unchanged (the runtime fallback chain below
		// rescues it if it turns out dead). Off-Windows, resolve_encoder_validated performs
		// the equivalent degrade a few lines down.
		#[cfg(windows)]
		let encoder = {
			let is_auto = matches!(encoder_from_str(&enc_pref), pipeline::HwEncoder::Auto);
			let probed = tauri::Manager::state::<AppState>(&app_h)
				.local_caps
				.lock()
				.unwrap()
				.clone();
			match (is_auto, probed) {
				(true, Some(lc)) => {
					let validated: Vec<pipeline::HwEncoder> = lc
						.encoders
						.iter()
						.filter(|e| !e.codecs.is_empty())
						.map(|e| encoder_from_str(&e.id))
						.filter(|e| *e != pipeline::HwEncoder::Auto)
						.collect();
					if validated.is_empty() {
						encoder
					} else {
						let refined = pipeline::resolve(pipeline::HwEncoder::Auto, &validated);
						if refined != encoder {
							tracing::info!(
								name_pick = ?encoder,
								probe_pick = ?refined,
								"auto encoder refined by startup probe"
							);
						}
						refined
					}
				}
				_ => encoder,
			}
		};
		// [vk-ddagrab-1] Windows + Ddagrab: Vulkan and VAAPI encoders are incompatible with
		// the ddagrab capture path. ddagrab uses `-filter_complex` (complex filtergraph) while
		// command.rs unconditionally appends `-vf format=...,hwupload` for Vulkan — ffmpeg refuses
		// to combine simple and complex filtergraphs on the same stream. VAAPI similarly has no
		// D3D11→VAAPI mapping on Windows. Degrade both to a working encoder (re-resolve without
		// them) so the ffmpeg fallback path produces a live stream rather than dying silently.
		// (Only applies to the ffmpeg fallback path; the native DXGI+NVENC path doesn't go through
		// command.rs at all and is separately gated on encoder==Nvenc below.)
		#[cfg(windows)]
		let encoder = {
			let is_ddagrab =
				capture_from_str(&cfg.capture) == pipeline::CaptureMethod::Ddagrab;
			if is_ddagrab
				&& matches!(
					encoder,
					pipeline::HwEncoder::Vulkan | pipeline::HwEncoder::Vaapi
				) {
				let available_without_compat_issue: Vec<_> = pipeline::detect(&enc_text)
					.into_iter()
					.filter(|e| {
						!matches!(e, pipeline::HwEncoder::Vulkan | pipeline::HwEncoder::Vaapi)
					})
					.collect();
				let degraded =
					pipeline::resolve(pipeline::HwEncoder::Auto, &available_without_compat_issue);
				tracing::warn!(
					original = ?encoder,
					resolved = ?degraded,
					"ddagrab+Vulkan/VAAPI incompatible on Windows — degrading encoder"
				);
				degraded
			} else {
				encoder
			}
		};
		// An encoder ffmpeg merely *lists* (a generic build lists h264_nvenc even with no NVIDIA
		// GPU) but can't initialize here must be dropped, not used — else it fails at spawn and
		// sends no video (the Orange-Pi-as-host case: h264_nvenc → "Cannot load libcuda.so.1";
		// the GP108/AMD-Windows case: nvenc picked by name, no silicon). Validate + degrade to
		// a working encoder (ultimately libx264) on every platform; on Windows the nvenc verdict
		// is the NVENC SDK's. The runtime fallback chain below remains the second safety net.
		let encoder = crate::process::resolve_encoder_validated(
			&ffmpeg,
			encoder,
			&enc_text,
			&cfg.vaapi_device,
		);
		// Two reasons to keep THIS session off NVENC although it works:
		// * its native path stalled and the driver has not come back since — the probe sent
		//   then answered at once, so the driver was not it and the capture would stall again;
		// * NVENC answered only after this client was sent its caps (they did not list it): the
		//   codec it then chose may be one its decoder cannot take from NVENC — unless it asks
		//   for NVENC by name.
		// The stream takes the best other family.
		#[cfg(windows)]
		let native_stalled = match native_stalled_at {
			Some(at) if crate::process::nvenc_back_epoch() > at => {
				native_stalled_at = None;
				false
			}
			at => at.is_some(),
		};
		#[cfg(windows)]
		let encoder = if encoder == HwEncoder::Nvenc
			&& (native_stalled
				|| (!nvenc_told.load(std::sync::atomic::Ordering::SeqCst)
					&& encoder_from_str(&req.encoder) != HwEncoder::Nvenc))
		{
			let mut avail: Vec<HwEncoder> = pipeline::detect(&enc_text)
				.into_iter()
				.filter(|e| !matches!(e, HwEncoder::Nvenc | HwEncoder::Vulkan | HwEncoder::Vaapi))
				.collect();
			let other = loop {
				let c = pipeline::resolve(HwEncoder::Auto, &avail);
				if c == HwEncoder::Software
					|| !crate::process::validated_codecs(&ffmpeg, c, &cfg.vaapi_device).is_empty()
				{
					break c;
				}
				avail.retain(|e| *e != c);
			};
			tracing::info!(encoder = ?other, native_stalled, "this session keeps off NVENC");
			other
		} else {
			encoder
		};
		// The codec the client set its decoder up for (its SDP is written before this request, so
		// it cannot follow another one): an encoder pick that lacks it — "software" while HEVC was
		// negotiated, on a host whose software encoder is H.264 only — gives way to one that has it.
		// A codec nothing here encodes gives way to one that both sides have (`codec_to_stream`).
		#[cfg(any(windows, target_os = "macos"))]
		let skip = {
			#[allow(unused_mut)]
			let mut skip = vec![HwEncoder::Vulkan, HwEncoder::Vaapi];
			#[cfg(windows)]
			if native_stalled || !nvenc_told.load(std::sync::atomic::Ordering::SeqCst) {
				skip.push(HwEncoder::Nvenc);
			}
			skip
		};
		let ask = codec_to_stream(&req.codec, &req.decode_codecs, req.follows_codec, |c| {
			#[cfg(any(windows, target_os = "macos"))]
			let e = crate::process::encoder_for_codec(&ffmpeg, encoder, c, &cfg.vaapi_device, &skip);
			#[cfg(target_os = "linux")]
			let e = encoder;
			#[cfg(target_os = "linux")]
			if !cfg!(feature = "libav")
				&& super::linux_encoders(crate::process::validated_gst_encoders()).iter().any(|(_, have)| have.contains(&c))
			{
				return true;
			}
			// ffmpeg on Linux: no AV1 (see `av1_wanted` below), and on the CPU only H.264.
			#[cfg(target_os = "linux")]
			if !cfg!(feature = "libav") && (c == pipeline::VCodec::Av1 || (e == HwEncoder::Software && c != pipeline::VCodec::H264)) {
				return false;
			}
			crate::process::validated_codecs(&ffmpeg, e, &cfg.vaapi_device).contains(&c)
		});
		if ask != req.codec {
			tracing::warn!(asked = %req.codec, codec = %ask, "no encoder here has the requested codec, streaming another one");
		}
		let want = pipeline::VCodec::from_wire(&ask);
		#[cfg(any(windows, target_os = "macos"))]
		let encoder = match want {
			Some(w) => {
				let e = crate::process::encoder_for_codec(&ffmpeg, encoder, w, &cfg.vaapi_device, &skip);
				if e != encoder {
					tracing::info!(picked = ?encoder, encoder = ?e, codec = ?w, "the picked encoder lacks the negotiated codec");
				}
				e
			}
			None => encoder,
		};
		// Validate the codec with a real one-frame encode probe (cached) — catches "listed
		// but the GPU/driver can't init it" (e.g. av1_nvenc on Ampere), degrading to a codec
		// that actually works rather than producing a dead stream.
		let codec = crate::process::resolve_codec_validated(
			&ffmpeg,
			encoder,
			codec_from_str(&ask),
			&cfg.vaapi_device,
		);
		// Clamp to what the CLIENT can decode (its startup probe travels in the
		// request): never stream a codec the other side can't show. H.264 software
		// decode exists almost everywhere, so it is the usual meeting point — but the
		// client occasionally prunes h264 out of its set entirely (e.g. only HEVC
		// validated), so prefer h264 only when it is actually listed, otherwise fall
		// back to the FIRST codec the client really advertised rather than blindly
		// streaming a codec it can't show.
		let codec = if !req.decode_codecs.is_empty()
			&& !req.decode_codecs.iter().any(|c| codec_from_str(c) == codec)
		{
			if req.decode_codecs.iter().any(|c| codec_from_str(c) == pipeline::VCodec::H264) {
				pipeline::VCodec::H264
			} else {
				codec_from_str(&req.decode_codecs[0])
			}
		} else {
			codec
		};
		// Nothing here encodes the negotiated codec: keep it, so the stream ends in one clear error
		// below instead of an H.264 stream on an HEVC / AV1 decoder (black for good).
		// (Linux hosts have more encoders than `encoder` names: only its software pick is settled.)
		let codec = match want {
			Some(w) if encoder == HwEncoder::Software => w,
			Some(w)
				if cfg!(any(windows, target_os = "macos"))
					&& (req.decode_codecs.is_empty()
						|| req.decode_codecs.iter().any(|c| codec_from_str(c) == w)) =>
			{
				w
			}
			_ => codec,
		};
		// Linux X11: `ximagesrc` into the NVENC SDK encoder (NVIDIA) or a gst encoder
		// (mpp / va / nv / x264), instead of ffmpeg. A `libav` build keeps its own engine and
		// comes here only for a "rkmpp" pick, or when its ffmpeg has no working HW encoder (the
		// Orange Pi 5 case: rkmpp encode exists only as GStreamer mpph26Xenc); never for x264.
		#[cfg(target_os = "linux")]
		{
			// Client-selected host monitor → ximagesrc capture region (None = whole root /
			// single-monitor host). The idx indexes process::linux_displays() (xrandr order),
			// the same list StreamCaps advertised.
			let region: Option<(i32, i32, u32, u32)> = {
				let displays = crate::process::linux_displays();
				displays
					.get(req.display_idx as usize)
					.filter(|_| displays.len() > 1)
					.map(|(_, x, y, w, h, _)| (*x, *y, *w, *h))
			};
			// Without the in-process libav engine (cargo feature `libav` off — the default build
			// links no FFmpeg, issue #24) EVERY X11 stream takes this in-process gst path: it is
			// the one with live bitrate, keyframe on request and short-GOP recovery. gst x264 is
			// then a candidate too (last in `GstEncoder::PRIORITY`; the client's "software"
			// pick names it). The ffmpeg CLI below stays the fallback when no gst encoder
			// validates and an ffmpeg is installed (`process::ffmpeg_available`), and comes
			// first where only its encoder is hardware (`process::x11_takes_gst`).
			let libav_engine = cfg!(feature = "libav");
			let want_gst = !libav_engine
				|| enc_pref == "rkmpp"
				|| (encoder == HwEncoder::Software && enc_pref != "software");
			let input_target = win_xid.and_then(|id| i64::try_from(id).ok());
			// The same encoder list the caps answer was made from: the gst families and what the
			// NVENC SDK encodes. AV1 never comes from ffmpeg (its RTP muxer strips the OBU size
			// fields the client needs), so without the libav engine it is this path or an error.
			let hw: Vec<_> = if want_gst {
				super::linux_encoders(crate::process::validated_gst_encoders())
					.into_iter()
					.filter(|(e, _)| !libav_engine || *e != pipeline::gst::GstEncoder::X264)
					.collect()
			} else {
				Vec::new()
			};
			let picked = crate::process::pick_gst(&hw, &enc_pref, &ask);
			let av1_wanted = want == Some(pipeline::VCodec::Av1);
			if !libav_engine && av1_wanted && picked.is_none_or(|(_, c)| c != pipeline::VCodec::Av1) {
				super::linux_av1::report(&stats_out, &app_h, &peer, sid, crate::i18n::wire("host.av1Failed").to_string());
				return;
			}
			// What an installed ffmpeg's hardware encoder has for this request.
			let ff_hw = |c: pipeline::VCodec| {
				c != pipeline::VCodec::Av1
					&& encoder != HwEncoder::Software
					&& crate::process::ffmpeg_available(&app_h)
					&& crate::process::resolve_codec_validated(&ffmpeg, encoder, c, &cfg.vaapi_device) == c
			};
			// No encoder here has the negotiated codec any more, and an installed ffmpeg has none in
			// hardware either: the client moves on by this error.
			if let Some((_, got)) = picked.filter(|_| !libav_engine) {
				if let Some(msg) = other_codec_error(&ask, &req.decode_codecs, Some(got)).filter(|_| !want.is_some_and(&ff_hw)) {
					super::linux_av1::report(&stats_out, &app_h, &peer, sid, msg);
					return;
				}
			}
			if want_gst {
				tracing::info!(
					families = hw.len(),
					%enc_pref,
					req_codec = %req.codec,
					"x11 gst hw-encode candidates"
				);
				let takes_gst = |p: &(pipeline::gst::GstEncoder, pipeline::VCodec)| {
					libav_engine || crate::process::x11_takes_gst(*p, want.unwrap_or(p.1), ff_hw)
				};
				if let Some((genc, gcodec)) = picked.filter(takes_gst) {
					use pulsar_core::service::LossRecovery;
					// NVIDIA: the NVENC SDK encoder on ximagesrc's raw frames, first.
					let sdk = super::nvenc_frames::for_stream(&req, genc, gcodec, eff_fps, eff_bitrate, vdest)
						.filter(|_| super::x11_gst::in_process_allowed());
					// The gst encoder: the pick's own, or another family's when only the SDK has
					// the codec (`None`: the SDK or nothing).
					let gst_enc = crate::process::gst_encoder_for(&hw, genc, gcodec, |e| {
						crate::process::gst_fragment(e, gcodec, eff_bitrate, eff_fps, req.loss_recovery)
					});
					if sdk.is_some() || gst_enc.is_some() {
						let gst_family = gst_enc.as_ref().map(|(e, _)| *e);
						// The family whose name the stats line shows.
						let shown = gst_family.unwrap_or(genc);
						let on_system = gst_family.is_some_and(|e| crate::process::gst_on_system(e, gcodec));
						// The requested size, where it is not the captured monitor's own.
						let native = region.map(|(_, _, w, h)| (w, h)).or_else(|| crate::util::display_size(&cfg.display));
						let size = native
							.is_some_and(|(w, h)| (w & !1, h & !1) != (eff_w, eff_h))
							.then_some((eff_w, eff_h));
						// Zero-copy KMS capture (scanout DMABuf → MPP): game mode only — the
						// X HW cursor is NOT in the KMS frame (own DRM plane), fine in-game,
						// unusable for remote desktop. Probed, never assumed.
						// `PULSAR_KMS`: 0 = never (bisect back to ximagesrc), 1 = force even
						// for remote sessions (testing / hosts running a software cursor),
						// unset = game-mode-gated default — EXTENDED so a remote session can
						// also use KMS when the client draws the cursor itself
						// (`cursor_external`): the missing hardware cursor is then supplied
						// out-of-band (see `cursor.rs`), which was the only thing that pinned
						// KMS to game mode. The cursor side-channel + PULSAR_KMS=1 stay the
						// safety net (side-channel down / explicit force → old behavior).
						let kms_mode = match std::env::var("PULSAR_KMS").as_deref() {
							Ok("0") => false,
							Ok("1") => true,
							_ => req.game_mode || req.cursor_external,
						};
						// [kms-multimon-1] KMS captures the WHOLE scanout of the primary CRTC and
						// cannot crop to a specific monitor region. When a non-primary monitor is
						// selected (`region` has a non-zero origin) downgrade to x11_pipeline which
						// crops via ximagesrc startx/starty/endx/endy, honoring `region`. Single-
						// monitor and primary-at-(0,0) stay on the fast zero-copy KMS path.
						let kms_region_safe =
							region.map_or(true, |(x, y, _, _)| x == 0 && y == 0);
						// A window grab never takes KMS (that is the whole scanout). The scanout
						// reaches the encoder at its own size: a smaller requested size is not
						// applied here, since the copying capture costs far more than the pixels.
						let kms = kms_mode
							&& win_xid.is_none()
							&& genc == pipeline::gst::GstEncoder::Mpp
							&& crate::process::kms_encode_ok(genc, gcodec)
							&& kms_region_safe;
						// Cursor side-channel: the KMS scan-out frame has NO hardware cursor
						// (own DRM plane), so when the client asked to draw it itself
						// (`cursor_external`) start the X pointer poller that streams the cursor
						// position+shape out-of-band. The poller stops when `stats_out` closes
						// (session teardown) — a re-stream that drops KMS simply doesn't start a
						// new one and the old one self-stops with the prior session.
						if kms && req.cursor_external {
							let flag =
								std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
							cursor_alive = Some(flag.clone());
							crate::host::cursor::spawn(stats_out.clone(), flag);
						}
						// MPP eats BGRx via the RGA blitter — skip the CPU convert.
						// It scales there too. (Not for a window grab: its pipeline always converts
						// + scales.)
						let direct_bgrx = gst_family == Some(pipeline::gst::GstEncoder::Mpp) && win_xid.is_none();
						// One description builder for both runners: the in-process pipeline takes
						// the plain `fragment` (its encode meter is pad probes on the encoder), a
						// `gst-launch` child the `encpace`-metered one.
						let vip = vdest.ip().to_string();
						let build = |frag: &str, bgrx: bool| -> String {
							if kms {
								pipeline::gst::kms_pipeline(eff_fps, frag, &vip, vdest.port())
							} else if let Some(xid) = win_xid {
								pipeline::gst::x11_window_pipeline(
									&cfg.display,
									xid,
									eff_fps,
									(eff_w, eff_h),
									frag,
									&vip,
									vdest.port(),
								)
							} else {
								pipeline::gst::x11_pipeline_sized(
									&cfg.display,
									eff_fps,
									frag,
									&vip,
									vdest.port(),
									bgrx,
									region,
									size,
								)
							}
						};
						let fps_part = if eff_fps != req_fps {
							format!(
								"{}fps ({} {})",
								eff_fps,
								crate::i18n::wire("stream.fpsRequested"),
								req_fps
							)
						} else {
							format!("{}fps", eff_fps)
						};
						// Resolution part: surface a host-clamped request ("1080p (istenen
						// 1440p)") so the overlay res "Aktif:" line reads as a negotiation —
						// same pattern as `fps_part`. eff_h was clamped to the host screen above.
						let res_part = if req.height > 0 && req.height != eff_h {
							format!(
								"{}p ({} {}p)",
								eff_h,
								crate::i18n::wire("stream.fpsRequested"),
								req.height
							)
						} else {
							format!("{}p", eff_h)
						};
						let label = |family: &str| {
							format!(
								"{} · {}{} · {} · {} · {} {}",
								codec_part(gcodec, &req.codec),
								family,
								if kms { " (KMS)" } else { "" },
								res_part,
								fps_part,
								(eff_bitrate as f32 / 1000.0).round() as u32,
								crate::i18n::wire("stream.mbitTarget")
							)
						};
						let base_label = label(shown.label());
						// The `gst-launch` child runner: the `encpace`-metered description (built with
						// the request's recovery GOP — a child restarts on every recovery flip) and,
						// for BGRx-direct, its CPU-convert twin for the RGA >4G watchdog. AV1 has
						// none: nothing would send a child's temporal units.
						let av1 = gcodec == pipeline::VCodec::Av1;
						let child_run = gst_enc.as_ref().filter(|_| !av1).map(|(_, fragment)| {
							// Encode-pace meter: an identity right AFTER the encoder (the
							// fragment's first ` ! ` joins encoder→parse; props carry no `!`).
							let metered = fragment.replacen(" ! ", " ! identity name=encpace silent=false ! ", 1);
							super::x11_gst::X11GstChild {
								procs: procs.clone(),
								proc_epoch: proc_epoch.clone(),
								stream_epoch,
								desc_bgrx: (!kms && direct_bgrx).then(|| build(&metered, true)),
								desc_plain: build(&metered, false),
								system: kms || on_system,
								stats: stats_out.clone(),
								label: base_label.clone(),
							}
						});
						// IN-PROCESS first (every pipeline but KMS): the same description runs
						// inside the app, so ABR steps / keyframe requests / recovery flips apply
						// live (fast path above, `on_nack` via `cap_slot`). KMS keeps the child:
						// only the CAP_SYS_ADMIN `~/pulsar-gst-launch` may read the scanout FB.
						// The start (MPP init + the first encoded frame, up to 2 × 2.6 s when the
						// BGRx variant fails) runs on its own thread, never on this session loop;
						// it falls back to the child itself. Its description is built with the
						// NORMAL GOP: recovery runs only through the short-GOP key-unit timer, so a
						// later flip back to Normal really returns to the long GOP. An encoder that
						// only works on the system's GStreamer (AppImage) has no in-process start.
						let gst_in_process = !kms && !on_system && super::x11_gst::in_process_wanted();
						let in_process = sdk.is_some() || gst_in_process || child_run.is_none();
						let started = if in_process {
							let my_gen = cap_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
							let mut on_au = None;
							if av1 {
								match super::linux_av1::packetizer(vdest, eff_fps, pace_target_kbps.clone()) {
									Ok((f, _)) => on_au = Some(f),
									Err(e) => tracing::warn!("no socket for the AV1 packetizer: {e}"),
								}
							}
							let gst = gst_family.filter(|_| gst_in_process).and_then(|e| {
								let f = crate::process::gst_fragment(e, gcodec, eff_bitrate, eff_fps, LossRecovery::Normal)?;
								Some(super::x11_gst::X11GstInProc {
									desc_bgrx: direct_bgrx.then(|| build(&f, true)),
									desc_plain: build(&f, false),
									on_au,
								})
							});
							let (sdk, heals) = sdk.unzip();
							let av1_start = av1.then(|| super::linux_av1::Av1Start {
								tried: sdk.is_some().then_some(genc).into_iter().chain(gst_family).collect(),
								req: req.clone(),
								retry_tx: retry_tx.clone(),
								host_restart: host_restart.clone(),
								stats: stats_out.clone(),
								app_h: app_h.clone(),
								peer: peer.clone(),
								sid,
							});
							let now = std::time::Instant::now();
							x11_run.lock().unwrap().inproc = Some(super::x11_gst::X11InProc {
								req: req.clone(),
								since: now,
								starting: true,
								frames: 0,
								frames_at: now,
								heals,
							});
							let job = super::x11_gst::X11InProcStart {
								cap_slot: cap_slot.clone(),
								cap_gen: cap_gen.clone(),
								my_gen,
								x11_run: x11_run.clone(),
								teardown: x11_teardown,
								sdk: sdk.map(|factory| super::x11_gst::X11SdkStart {
									desc: pipeline::gst::x11_frames_pipeline(
										&cfg.display,
										eff_fps,
										win_xid,
										region,
										if win_xid.is_some() { Some((eff_w, eff_h)) } else { size },
									),
									factory,
									label: label(HwEncoder::Nvenc.label()),
								}),
								gst,
								av1: av1_start,
								start_req: req.clone(),
								stats: stats_out.clone(),
								label: base_label.clone(),
								child: child_run,
								app_h: app_h.clone(),
								peer: peer.clone(),
								sid,
								detail: format!("{} · {}p", shown.label(), eff_h),
							};
							match std::thread::Builder::new()
								.name("pulsar-x11-gst-start".into())
								.spawn(move || job.run())
							{
								Ok(_) => true,
								Err(e) => {
									tracing::warn!("x11 gst start thread could not spawn: {e}");
									x11_run.lock().unwrap().inproc = None;
									false
								}
							}
						} else {
							// Not waited for: a child spawn is milliseconds; only the in-process
							// start must not overlap the old pipeline's teardown.
							drop(x11_teardown);
							let pid = child_run.as_ref().and_then(|c| c.spawn(true));
							if let Some(pid) = pid.clone() {
								// Remembered for the bitrate-step absorb (fast path above); the
								// RGA fallback swaps in its new child's pid.
								x11_run.lock().unwrap().child = Some((req.clone(), std::time::Instant::now(), pid));
							}
							pid.is_some()
						};
						// The host's watchers (display mode / streamed window / keyframe-by-restart)
						// re-issue this request — before 2026-11-15 the gst path returned without
						// storing it, so they never fired on an X11 gst host.
						*last_req_store.lock().unwrap() = Some(req.clone());
						// The window this stream shows is the input target (`None` = the screen).
						*win_capture_hwnd.lock().unwrap() = input_target;
						crate::coop::set_capture(sid, input_target);
						// Not an ffmpeg CLI stream: its steps go to `x11_gst` (live / child absorb
						// above), never to the ffmpeg CLI absorb, which would keep a dead pipeline.
						last_ff_req = None;
						tracing::info!(encoder = ?genc, codec = ?gcodec, started, in_process, "x11 gst encode spawned");
						if started {
							crate::hw_report::journal::note_host_stream(&base_label, if kms { "KMS" } else { "ximagesrc" });
						}
						let _ = stats_out.try_send(DataMsg::Stats(base_label));
						let _ = stats_out.try_send(DataMsg::DisplayRotation(display_rotation(None)));
						// No per-process audio loopback on the x11/gst (Linux) path (Windows-only).
						let audio_note =
							start_audio_and_mute(&procs, &ffmpeg, &app_h, adest, &req, sid, None, &proc_epoch);
						let mut detail = format!("{} · {}p", shown.label(), eff_h)
							+ if started { "" } else { crate::i18n::wire("host.gstFailed") };
						if let Some(note) = audio_note {
							push_note(&mut detail, note);
						}
						let _ = app_h.emit(
							"session",
							SessionEvent { kind: "stream".into(), peer: peer.clone(), sid, detail },
						);
						return;
					}
				}
				if !libav_engine && !crate::process::ffmpeg_available(&app_h) {
					tracing::warn!(
						%enc_pref,
						"x11: no GStreamer encoder validated and no ffmpeg CLI installed — the stream cannot start \
						 (install gstreamer1.0-plugins-ugly for x264, or a GPU encoder plugin)"
					);
				}
			}
		}
		let capture = capture_from_str(&cfg.capture);
		// What the ffmpeg CLI itself encodes (empty without one): `enc_text` also names the native
		// encoders, which it cannot be asked to run.
		let ff_text = crate::process::ffmpeg_encoders_text(&ffmpeg);
		// The GDI capture setting exists only in ffmpeg. Without one that can stream this codec the
		// native capture takes over, and the host's activity list says so.
		#[cfg(windows)]
		let gdi_replaced = capture == CaptureMethod::Gdigrab
			&& !pipeline::detect(&ff_text).iter().any(|e| e.available_codecs(&ff_text).contains(&codec));
		#[cfg(windows)]
		let capture = if gdi_replaced {
			tracing::warn!("the GDI capture setting needs an ffmpeg CLI — using the native capture");
			CaptureMethod::Ddagrab
		} else {
			capture
		};
		// NVENC + ddagrab: probe ONCE whether the fully zero-copy
		// D3D11→CUDA→NVENC path works (display on the NVIDIA GPU). On a
		// hybrid box it doesn't, and we use the GPU-scale path instead.
		let gpu_zerocopy = if encoder == HwEncoder::Nvenc
			&& capture == CaptureMethod::Ddagrab
			&& HwEncoder::Nvenc.available_codecs(&ff_text).contains(&codec)
		{
			let ff = ffmpeg.clone();
			*DDAGRAB_ZEROCOPY.get_or_init(|| probe_ddagrab_zerocopy(&ff))
		} else {
			false
		};
		// Linux / ffmpeg path (non-gst): when a second monitor is selected, x11grab must
		// use the `DISPLAY+x,y` origin form to grab the right monitor instead of the root
		// origin. Also clamp eff_w/eff_h to the SELECTED monitor (not the root screen) so
		// the capture region never overflows that monitor's bounds. Single-monitor / primary
		// at (0,0) keeps the plain display string (no change in behavior).
		#[cfg(not(any(target_os = "linux", target_os = "macos")))]
		let cap_display = cfg.display.clone();
		// macOS ffmpeg fallback: avfoundation names its screens "Capture screen N" in
		// CoreGraphics' active-list order (a bare index would count the cameras first) — the
		// same `CGGetActiveDisplayList` index `host_displays` advertised (pulsar_core::displays).
		// Publish that display for the input injector's absolute pointer mapping too.
		// Untested on macOS hardware.
		#[cfg(target_os = "macos")]
		let cap_display = {
			let screens = pulsar_core::displays::count();
			let idx = if screens == 0 { 0 } else { req.display_idx.min(screens as u32 - 1) };
			if let Some(id) = pulsar_core::displays::platform_id(idx as usize) {
				pulsar_core::macos_capture::set_streamed_display(id);
			}
			crate::process::avfoundation_screen(req.display_idx, screens)
		};
		#[cfg(target_os = "linux")]
		let (cap_display, eff_w, eff_h) = {
			let displays = crate::process::linux_displays();
			if win_xid.is_some() {
				// A window grab: the bare display (no monitor origin), the window's own size.
				(cfg.display.clone(), eff_w, eff_h)
			} else if let Some((_, x, y, w, h, _)) = displays
				.get(req.display_idx as usize)
				.filter(|_| displays.len() > 1)
			{
				let display_str = if *x == 0 && *y == 0 {
					cfg.display.clone()
				} else {
					format!("{}+{},{}", cfg.display, x, y)
				};
				// Clamp eff_w/eff_h to the selected monitor's dimensions.
				let cw = if eff_w > *w { *w } else { eff_w };
				let ch = if eff_h > *h { *h } else { eff_h };
				(display_str, cw, ch)
			} else {
				(cfg.display.clone(), eff_w, eff_h)
			}
		};
		// [ddagrab-outputidx-1] Windows ffmpeg fallback: clamp the client-requested monitor
		// index and pass it to StreamPlan so ddagrab captures the SELECTED monitor, not always
		// output_idx=0 (primary). Uses the same clamping logic as the native DXGI path above.
		// Non-Windows: output_idx is unused (ddagrab is Windows-only); default to 0.
		#[cfg(windows)]
		let ffmpeg_display_idx = {
			let display_count = pulsar_capture::list_displays().len() as u32;
			if display_count > 0 {
				req.display_idx.min(display_count - 1)
			} else {
				0
			}
		};
		#[cfg(not(windows))]
		let ffmpeg_display_idx: u32 = 0;
		// 4:4:4 only when the client asked AND decodes it in the codec actually streamed (its
		// renderer's probe really decoded a 4:4:4 keyframe — `StreamReq::decode_yuv444`). Every
		// other client gets 4:2:0: a 4:4:4 stream on a 4:2:0-only decoder was a black screen.
		let yuv444 = req.wants_yuv444(codec.wire_id());
		if req.yuv444 && !yuv444 {
			tracing::info!(?codec, decode_yuv444 = ?req.decode_yuv444, "4:4:4 asked for, but the client cannot show it in this codec: 4:2:0");
		}
		// Which encoders may encode it: ONLY the Windows native NVENC path
		// (`CaptureConfig::yuv444` below; it checks the GPU's 4:4:4 caps and falls back to 4:2:0
		// on the same path). The ffmpeg chain never gets 4:4:4 (`StreamPlan::yuv444` = false):
		// AMF / VAAPI refuse `yuv444p` + `rext`, so the fallback chain ended on a CPU
		// libx264/libx265 4:4:4 encode; on a Linux NVENC/X11 host it pushed the stream off the
		// in-process libav path (live bitrate, keyframe on request, RFI) onto the ffmpeg CLI.
		// The same latency trade the macOS host refuses — 4:2:0 in-process on every OS instead.
		if yuv444 && !(cfg!(windows) && encoder == HwEncoder::Nvenc) {
			tracing::info!(?encoder, "4:4:4 asked for, but only native NVENC (Windows) encodes it: 4:2:0");
		}
		// That output's own size (DXGI desktop coordinates, the order `ddagrab=output_idx`
		// counts in): the hybrid NVENC ffmpeg branch clamps the request to it per axis (never
		// upscales; a request at or above it streams that size) and scales a smaller request on
		// the NVIDIA GPU (`StreamPlan::capture_size`). Off Windows there is no ddagrab: unused.
		#[cfg(windows)]
		let ffmpeg_capture_size = pulsar_capture::list_displays()
			.into_iter()
			.find(|d| d.0 == ffmpeg_display_idx)
			.map(|d| (d.2, d.3))
			.filter(|&(w, h)| w > 0 && h > 0);
		#[cfg(not(windows))]
		let ffmpeg_capture_size: Option<(u32, u32)> = None;
		let plan = StreamPlan {
			encoder,
			codec,
			width: eff_w,
			height: eff_h,
			fps: eff_fps,
			bitrate_kbps: eff_bitrate,
			capture,
			display: cap_display,
			vaapi_device: cfg.vaapi_device.clone(),
			dest: format!("rtp://{vdest}"),
			// Quality bias: explicit client preference wins; `Balanced` defers to
			// game_mode (no regression — game mode → lowest latency, remote → quality).
			low_latency: match req.quality {
				QualityPref::Quality => false,
				QualityPref::Latency => true,
				QualityPref::Balanced => req.game_mode,
			},
			gpu_zerocopy,
			output_idx: ffmpeg_display_idx,
			capture_size: ffmpeg_capture_size,
			hdr: req.hdr,
			// Never 4:4:4 on the ffmpeg chain (see above).
			yuv444: false,
			loss_recovery: req.loss_recovery,
			// Off Windows: the window picked above (Windows' own window capture is WGC on the
			// native path below; its ffmpeg fallback streams the monitor). A macOS window is
			// filled in after the native attempt (`mac_window_src`).
			#[cfg(not(windows))]
			window: match &host_window {
				Some((super::window_src::Target::X11(id), _)) => Some(pipeline::WindowInput::X11 { id: *id }),
				_ => None,
			},
			#[cfg(windows)]
			window: None,
		};
		// NATIVE WINDOWS path: DXGI Desktop Duplication + NVENC SDK → RTP
		// (Sunshine-technique, steady client-fps). Used for NVENC on Windows
		// unless PULSAR_FFMPEG_CAPTURE=1. Init happens inside the capture thread
		// and is reported back synchronously — Ok ⇒ streaming started; Err ⇒ fall
		// back to ffmpeg with zero behaviour change.
		// Set when the native attempt failed for an NVENC-specific reason: the ffmpeg
		// fallback chain must then not waste its first ~candidate on h264_nvenc (if the
		// SDK can't open a session, ffmpeg's nvenc will die the same way).
		#[allow(unused_mut, unused_variables)]
		let mut native_nvenc_failed = false;
		// G2: holds the native NVENC encode-us atom (set in the Windows Ok(h) arm below) so the
		// post-resolve `if native_started` branch can spawn the encode-stat reporter thread.
		#[allow(unused_mut)]
		let mut native_enc_us: Option<std::sync::Arc<std::sync::atomic::AtomicU32>> = None;
		// The native capture's live numbers (source DXGI/WGC, encode tick, fresh fps), logged by
		// the same reporter thread every 30 s.
		#[cfg(any(windows, target_os = "macos"))]
		let mut native_stats: Option<std::sync::Arc<pulsar_capture::LiveStats>> = None;
		// Effective per-window (WGC) capture target for THIS stream (Phase 2b co-op): the client's
		// explicit pick (`req.window_hwnd`, from its window picker) wins; otherwise the window the
		// resolver discovered for a game this session launched in game mode (`launched_hwnd`). When
		// `Some`, the native path captures that single window via WGC instead of the whole monitor —
		// letting two same-host panes share one monitor / target two app windows. `None` => the
		// existing display/DXGI path, unchanged. Only meaningful on Windows (WGC is Windows-only).
		#[cfg_attr(not(windows), allow(unused_variables))]
		let target_hwnd: Option<i64> = req
			.window_hwnd
			.or_else(|| *launched_hwnd.lock().unwrap());
		// Which encoders the Windows native path tries, in order: NVENC; the capture GPU's own
		// hardware encoder through Media Foundation (in-process: live bitrate, keyframe on request,
		// long-term-reference loss recovery, emit-on-arrival; `pulsar-capture` `encode/mf.rs`) where
		// that GPU has the codec; another GPU's hardware encoder over a copy (NVENC, then Media
		// Foundation); Microsoft's software H.264 encoder. Each only for the negotiated
		// codec, and not again in a session where it stalled or failed. A "software" pick takes the
		// last one only. `PULSAR_NATIVE_MF=0` leaves the Media Foundation step out.
		#[cfg(windows)]
		let native_chain: Vec<pulsar_capture::NativeEncoder> = {
			use pulsar_capture::NativeEncoder as N;
			let nc = native_codec(codec);
			let hw = encoder != HwEncoder::Software;
			// AV1 on AMD / Intel: an installed ffmpeg that encodes it there keeps the stream; the
			// Media Foundation AV1 encoder never ran on that hardware.
			let av1_on_ffmpeg = codec == pipeline::VCodec::Av1 && crate::process::av1_prefers_ffmpeg(&ffmpeg, encoder);
			let mf = hw
				&& native_mf_wanted(HwEncoder::MediaFoundation)
				&& !av1_on_ffmpeg
				&& if target_hwnd.is_some() {
					pulsar_capture::mf_codecs().contains(&nc)
				} else {
					pulsar_capture::mf_codecs_for_output(ffmpeg_display_idx).contains(&nc)
				};
			// NVENC as a later step: only while it answers, and never for a session kept off it.
			let nvenc_later = hw
				&& encoder != HwEncoder::Nvenc
				&& !native_stalled
				&& !av1_on_ffmpeg
				&& nvenc_told.load(std::sync::atomic::Ordering::SeqCst)
				&& crate::process::nvenc_codecs_now().contains(&nc);
			let mf_other = hw
				&& native_mf_wanted(HwEncoder::MediaFoundation)
				&& !av1_on_ffmpeg
				&& pulsar_capture::mf_codecs_other_gpu(target_hwnd.is_none().then_some(ffmpeg_display_idx)).contains(&nc);
			let sw = codec == pipeline::VCodec::H264 && pulsar_capture::mf_software_h264();
			[(encoder == HwEncoder::Nvenc, N::Nvenc), (mf, N::MediaFoundation), (nvenc_later, N::Nvenc), (mf_other, N::MediaFoundationOther), (sw, N::MfSoftware)]
				.into_iter()
				.filter(|(on, e)| *on && !native_off.contains(e))
				.map(|(_, e)| e)
				.collect()
		};
		// What was started natively and failed (for the error the client gets when nothing works).
		#[allow(unused_mut)]
		let mut native_tried: Vec<&'static str> = Vec::new();
		// The native path runs for the normal display capture (ddagrab) OR whenever a
		// per-window WGC target is set — WGC is a separate capture SOURCE that does not need the
		// ddagrab display-capture method, whichever encoder (`native_chain`). HDR stays
		// native on NVENC (the capture streams HDR10 from a monitor in HDR mode, SDR otherwise —
		// `CaptureConfig::hdr`), and so does 4:4:4 (NVENC H.264 High 4:4:4 / HEVC RExt where the
		// GPU encodes it, else 4:2:0 — `CaptureConfig::yuv444`; an HDR10 build is 4:2:0). The
		// Media Foundation path and the software encoder stream SDR 4:2:0 for either request.
		// PULSAR_FFMPEG_CAPTURE still forces ffmpeg.
		// Set when the screen itself could not be captured (UAC prompt, lock screen, exclusive
		// fullscreen): no encoder is to blame, and the next one would wait for the same screen.
		#[cfg(windows)]
		let mut capture_refused = false;
		#[cfg(windows)]
		let mut try_native = |native_encoder: pulsar_capture::NativeEncoder| -> bool {
			if capture_refused {
				return false;
			}
			let ncodec = native_codec(codec);
			// Clamp the client-requested monitor index to the current attached-output count.
			// A stale client picker (built from an earlier QueryStreamCaps) may send an index
			// that no longer exists after a hot-unplug, and find_output's silent fallback to
			// output 0 would leave cur_out_t / current_output() reporting the stale index while
			// actually streaming output 0 — desyncing video and absolute-pointer input (C8).
			// Clamping here is a cheap early guard; find_output's own actual_idx tracking in
			// device.rs is the definitive fix for the case where an unplug happens mid-session.
			let display_count = pulsar_capture::list_displays().len() as u32;
			let clamped_display_idx = if display_count > 0 {
				req.display_idx.min(display_count - 1)
			} else {
				0
			};
			match pulsar_capture::start_capture_encode(pulsar_capture::CaptureConfig {
				width: eff_w,
				height: eff_h,
				fps: eff_fps,
				bitrate_kbps: eff_bitrate,
				dest: format!("rtp://{vdest}"),
				codec: ncodec,
				// Client-selected host monitor (session menu); DXGI maps this index 1:1
				// to the attached-output list `StreamCaps::displays` was built from.
				// Clamped above against the live display count so an out-of-range index
				// (stale client picker after a hot-unplug) is corrected before it reaches
				// find_output and causes a silent fallback + input-mapping desync (C8).
				output_idx: clamped_display_idx,
				low_latency: plan.low_latency,
				// Periodic intra refresh instead of scheduled IDRs when the client asked for
				// it (a Linux client that resumes on a partial picture); applied at (re)build.
				intra_refresh: req.loss_recovery == pulsar_core::service::LossRecovery::IntraRefresh,
				// Reference-frame invalidation for a client that resumes at the recovery tag.
				rfi: req.rfi,
				// 4:4:4 for a client that shows it (see `yuv444` above).
				yuv444,
				draw_mouse: true,
				// Phase 2b co-op: when the session targets a specific WINDOW (client-picked via
				// `req.window_hwnd`, or the game this session launched in game mode), capture that
				// single window via Windows Graphics Capture instead of duplicating the whole
				// monitor — so two same-host panes can share one monitor / target two app windows.
				// `output_idx` is then ignored by the capture crate (WGC tracks a window, not a
				// monitor). `None` (no window target) => the full-monitor DXGI source, unchanged.
				window_hwnd: target_hwnd.map(|h| h as isize),
				encoder: native_encoder,
				// HDR10 only on the new `hdr10` opt-in (a new client sets it when this host
				// advertised FEAT_HDR and its renderer decodes + shows the codec's 10-bit stream)
				// and only while the monitor is in HDR mode; SDR otherwise (pulsar-capture decides
				// per build). Never on the legacy `hdr` bit: old desktop clients and the mobile app
				// set that from a setting alone and cannot all show 10-bit PQ.
				hdr: req.hdr10,
			}) {
				Ok(h) => {
					native_enc = native_encoder;
					tracing::info!(?codec, picked = ?encoder, encoder = ?native_encoder, "native capture started");
					// Publish the confirmed capture monitor for the input path. Use
					// h.current_output() rather than clamped_display_idx: the thread writes
					// current_output() from the actual_idx returned by find_output (which may
					// differ from clamped_display_idx if a second unplug happened between our
					// clamp above and the thread's first build). This is the confirmed real idx.
					cur_display.store(h.current_output(), std::sync::atomic::Ordering::Relaxed);
					// Expose the handle's current_output Arc to on_input so the input closure can
					// track the LIVE confirmed output without locking native_slot per event (C4).
					// The atom is written by the capture thread after every build (including reverts),
					// so on_input always reads the monitor that is actually being streamed — not the
					// optimistically-requested value that cur_display carries before a rebuild lands.
					*native_out_arc.lock().unwrap() = Some(h.current_output_arc());
					// Expose the build-generation Arc so on_input can detect same-index resolution
					// changes and re-resolve display_rect/set_monitor even when the index is unchanged (C8).
					*native_gen_arc.lock().unwrap() = Some(h.build_gen_arc());
					native_enc_us = Some(h.encode_us_arc()); // G2: before h is moved into the slot
					native_stats = Some(h.stats_arc());
					*native_slot.lock().unwrap() = Some(h);
					true
				}
				Err(e) => {
					// This error string was silently discarded for months — a GP108 (no NVENC
					// silicon) host produced a dead stream with zero trace anywhere. Log it,
					// and remember an nvenc-shaped failure so the ffmpeg chain skips nvenc.
					let msg = e.to_string();
					if msg.starts_with(pulsar_capture::CAPTURE_INIT_ERROR) {
						tracing::warn!(error = %msg, encoder = ?native_encoder, "native capture could not get the screen");
						capture_refused = true;
						return false;
					}
					native_tried.push(native_label(native_encoder).label());
					if native_encoder != pulsar_capture::NativeEncoder::Nvenc {
						// This encoder could not start here (no MFT for the codec, a refused media
						// type, a build that timed out): the session goes on with the next one
						// from now on. Nothing about NVENC is implied.
						tracing::warn!(error = %msg, encoder = ?native_encoder, "native capture failed — trying the next encoder");
						native_off.push(native_encoder);
						false
					} else {
						tracing::warn!(error = %msg, "native DXGI+NVENC capture failed — trying the next encoder");
						// The build never finished: its thread sits inside a GPU call (device
						// creation on an NVIDIA driver that stopped answering). ffmpeg's nvenc
						// would walk into the same call, so the chain below skips it, and NVENC
						// stays off until a probe child gets an answer (`process::nv`).
						let init_stuck = e.kind() == std::io::ErrorKind::TimedOut;
						if init_stuck {
							crate::process::nvenc_report_stall("the native capture never finished building");
							native_stalled_at = Some(crate::process::nvenc_back_epoch());
						}
						native_nvenc_failed = init_stuck || msg.contains("nvenc") || msg.contains("nvEnc");
						false
					}
				}
			}
		};
		#[cfg(windows)]
		let native_started = (capture == CaptureMethod::Ddagrab || target_hwnd.is_some())
			&& std::env::var_os("PULSAR_FFMPEG_CAPTURE").is_none()
			&& native_chain.into_iter().any(&mut try_native);
		// NATIVE macOS path: ScreenCaptureKit + VideoToolbox in-process (pulsar-capture `mac/`):
		// live bitrate, keyframe on request, live display switch — what the ffmpeg CLI cannot do.
		// Taken when the resolved encoder is VideoToolbox — or software, which here is VideoToolbox's
		// own fallback encoder (it still takes the hardware when there is one) — for a display or
		// ONE window (`mac_window`: SCK desktop-independent window, same encoder). The ffmpeg chain below
		// stays the fallback (macOS < 12.3, no Screen Recording permission, a codec VideoToolbox
		// refuses). An HDR request is streamed SDR here like on the ffmpeg path (neither
		// captures HDR on macOS yet), so it no longer forces ffmpeg. A 4:4:4 request stays here
		// too and streams 4:2:0: the native encoder has no 4:4:4 yet, and leaving the low-latency
		// path for the ffmpeg CLI (whose VideoToolbox 4:4:4 is unverified) would trade latency
		// for a maybe. A window this path does not take goes through the loopback frame server.
		// PULSAR_FFMPEG_CAPTURE=1 forces ffmpeg. Untested on macOS hardware.
		// Set when the native start failed in a way the ffmpeg window source would only repeat
		// (no Screen Recording permission, ScreenCaptureKit not answering): a window then
		// streams the screen at once instead of waiting through a second SCK query + start.
		#[cfg(target_os = "macos")]
		let mut mac_sck_unusable = false;
		// The client was told about the missing Screen Recording permission already.
		#[allow(unused_mut)]
		let mut permission_told = false;
		#[cfg(target_os = "macos")]
		let native_started = if matches!(encoder, HwEncoder::VideoToolbox | HwEncoder::Software)
			&& capture == CaptureMethod::AvFoundation
			&& codec != pipeline::VCodec::Av1
			&& std::env::var_os("PULSAR_FFMPEG_CAPTURE").is_none()
		{
			let display_count = pulsar_capture::list_displays().len() as u32;
			let clamped_display_idx = if display_count > 0 {
				req.display_idx.min(display_count - 1)
			} else {
				0
			};
			match pulsar_capture::start_capture_encode(pulsar_capture::CaptureConfig {
				width: eff_w,
				height: eff_h,
				fps: eff_fps,
				bitrate_kbps: eff_bitrate,
				dest: format!("rtp://{vdest}"),
				codec: if codec == pipeline::VCodec::H265 {
					pulsar_capture::Codec::H265
				} else {
					pulsar_capture::Codec::H264
				},
				output_idx: clamped_display_idx,
				low_latency: plan.low_latency,
				// VideoToolbox has no periodic intra refresh / reference invalidation: keyframes
				// on request heal a loss instead.
				intra_refresh: false,
				rfi: req.rfi,
				// The native VideoToolbox encoder is 4:2:0 only (see above).
				yuv444: false,
				draw_mouse: true,
				// A `CGWindowID`: SCK captures that window; `eff_w × eff_h` already has its
				// aspect (fitted above).
				window_hwnd: mac_window.and_then(|id| isize::try_from(id).ok()),
				// macOS host: ScreenCaptureKit here is set up for 8-bit NV12, so the stream is SDR
				// (no HDR capture on macOS yet — docs/agents/host-encode.md).
				hdr: false,
				encoder: pulsar_capture::NativeEncoder::default(),
			}) {
				Ok(h) => {
					native_enc_us = Some(h.encode_us_arc());
					native_stats = Some(h.stats_arc());
					*native_slot.lock().unwrap() = Some(h);
					if let Some(id) = mac_window {
						super::window_src::blocking(|| super::window_src::began(sid, id, req.clone()));
					}
					true
				}
				Err(e) => {
					tracing::warn!(
						error = %e,
						"macOS native capture (ScreenCaptureKit + VideoToolbox) failed — falling back to ffmpeg"
					);
					native_tried.push(HwEncoder::VideoToolbox.label());
					if e.kind() == std::io::ErrorKind::PermissionDenied {
						permission_told = true;
						// Once, not on every retry of a start that failed.
						if failed_start.is_none() {
							notify_screen_permission(&app_h, &stats_out);
						}
					}
					mac_sck_unusable =
						matches!(e.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::TimedOut);
					false
				}
			}
		} else {
			false
		};
		#[cfg(not(any(windows, target_os = "macos")))]
		let native_started = false;
		// macOS window without the native path: serve the window's frames on loopback for the
		// ffmpeg chain (raw NV12 → VideoToolbox CLI), sized by its own ScreenCaptureKit query.
		// A start that fails streams the screen at the requested box (not the window's shape).
		// Only for what the native path does not take (AV1, PULSAR_FFMPEG_CAPTURE)
		// or a VideoToolbox refusal: after a permission / timeout failure it would run the same
		// SCK query again for up to ~10 s more (`mac_sck_unusable`).
		#[cfg(target_os = "macos")]
		let mac_window_src: Option<(String, (u32, u32))> = match mac_window {
			Some(id) if !native_started && mac_sck_unusable => {
				tracing::warn!(id, "ScreenCaptureKit unusable (permission / no answer), streaming the screen");
				None
			}
			Some(id) if !native_started => super::window_src::blocking(|| {
				match pulsar_core::window_capture::serve_for(sid, id, window_box, eff_fps) {
					Ok(src) => {
						super::window_src::began(sid, id, req.clone());
						Some(src)
					}
					Err(e) => {
						tracing::warn!(id, "window capture failed to start, streaming the screen: {e}");
						None
					}
				}
			}),
			_ => None,
		};
		#[cfg(target_os = "macos")]
		let plan = match (mac_window, native_started, &mac_window_src) {
			(Some(_), false, Some((url, (w, h)))) => StreamPlan {
				width: *w,
				height: *h,
				window: Some(pipeline::WindowInput::RawNv12 { url: url.clone() }),
				..plan
			},
			(Some(_), false, None) => StreamPlan { width: window_box.0, height: window_box.1, window: None, ..plan },
			_ => plan,
		};
		#[cfg(target_os = "macos")]
		let eff_h = plan.height;

		// Publish the per-window capture state for the input path (Bug 0): the current stream routes
		// kb/mouse to WindowInput ONLY when it ACTUALLY WGC-captured a specific window — i.e. the
		// native path started AND a window target was set. Every other outcome (whole-monitor
		// ddagrab, ffmpeg fallback, 4:4:4, or a start_capture_encode error) streams the whole
		// monitor, so the window must NOT be the input target even if `launched_hwnd` holds an HWND.
		#[cfg(windows)]
		{
			*win_capture_hwnd.lock().unwrap() = if native_started { target_hwnd } else { None };
			// Same-host co-op: which window this session captures (another pane may play a
			// second instance of the same game — see coop.rs).
			crate::coop::set_capture(sid, if native_started { target_hwnd } else { None });
		}
		// Linux X11 / macOS: the window `host_window` resolved above is what this stream shows
		// (X11: x11grab -window_id / libav / gst ximagesrc xid=; macOS: the native SCK window →
		// VideoToolbox path, or the SCK window source over rawvideo for ffmpeg), so its id is
		// the input target: `WindowInput` (X11 SendEvent / XTest when in front, macOS
		// CGEventPostToPid). A screen stream (Wayland window casts included: no id) clears it.
		#[cfg(not(windows))]
		{
			let w = match &host_window {
				Some((super::window_src::Target::X11(id), _)) => i64::try_from(*id).ok(),
				#[cfg(target_os = "macos")]
				Some((super::window_src::Target::Mac(id), _)) if native_started || mac_window_src.is_some() => {
					i64::try_from(*id).ok()
				}
				_ => None,
			};
			*win_capture_hwnd.lock().unwrap() = w;
			crate::coop::set_capture(sid, w);
		}

		// Remember this request for the in-place monitor-switch fast path — but ONLY when the
		// native capture actually started. If we fell back to ffmpeg there's no CaptureHandle to
		// switch_output on, so a later monitor change must take the full restart path.
		#[cfg(any(windows, target_os = "macos"))]
		{
			last_native_req = if native_started { Some(req.clone()) } else { None };
		}
		// C19: When the native path was NOT taken (native_started=false) the ffmpeg fallback
		// captures whichever monitor plan.output_idx (= ffmpeg_display_idx, clamped) points to.
		// native_out_arc was already cleared above so on_input falls back to cur_display — but
		// cur_display still holds the previously-confirmed native monitor index (e.g. monitor B
		// from a prior native session), causing absolute-pointer events to be mapped onto the wrong
		// screen for the rest of the session. Update cur_display to the CLAMPED ffmpeg display idx
		// so the input mapping matches what is actually being streamed. [ddagrab-outputidx-1]
		#[cfg(windows)]
		if !native_started {
			cur_display.store(ffmpeg_display_idx, std::sync::atomic::Ordering::Relaxed);
		}
		// macOS: the monitor avfoundation captures (`cap_display` = `Capture screen N`, clamped
		// the same way) is what absolute pointer moves map onto.
		#[cfg(target_os = "macos")]
		{
			let n = pulsar_core::displays::count();
			let idx = if n == 0 { 0 } else { req.display_idx.min(n as u32 - 1) };
			cur_display.store(idx, std::sync::atomic::Ordering::Relaxed);
		}

		// Remember the latest request so the host-side display-mode watcher can re-issue it
		// to restart capture at the new geometry when the host's own resolution/refresh changes.
		// On Windows: only store when the ffmpeg path is active (native_started=false); native
		// DXGI sessions self-heal via ACCESS_LOST in pulsar-capture so the watcher must NOT
		// fire for them (it would restart ffmpeg on top of a running native capture). Clearing
		// to None here ensures the watcher stays inert for the duration of a native session even
		// if a prior ffmpeg session on this same connection left a stale entry.
		// Linux: native_started is always false, so the request is always stored. macOS: the
		// native ScreenCaptureKit -> VideoToolbox path (display or window) clears it like Windows
		// does (a keyframe request is served by request_idr, not a restart). The window watcher
		// does not read this store: a window stream's request lives in `window_src` (`began`).
		// A native stream that stands in for a stalled NVENC is stored too: `failover` restarts it
		// from here when the driver is back.
		#[cfg(windows)]
		let stand_in = native_stalled_at.is_some() && native_enc != pulsar_capture::NativeEncoder::Nvenc;
		#[cfg(not(windows))]
		let stand_in = false;
		if !native_started || stand_in {
			*last_req_store.lock().unwrap() = Some(req.clone());
		} else {
			// Native path active: clear any stale req from a prior ffmpeg session so the
			// watcher can't trigger a spurious restart.
			*last_req_store.lock().unwrap() = None;
		}

		// Encode summary (codec · encoder · res · fps · bitrate target) — the base the
		// client's stats panel shows; the ffmpeg path appends a live "… ms kodlama"
		// part from the encode-pace meter below.
		// Reflect the RESOLVED codec (after `resolve_codec` fallback), not the request —
		// the client uses this to pick its decoder, so it must match what we actually send.
		// The software encoder is held to a size and frame rate a CPU keeps up with.
		#[cfg(windows)]
		let (eff_h, eff_fps) = if native_started && native_enc == pulsar_capture::NativeEncoder::MfSoftware {
			let (_, h, fps) = pulsar_capture::software_encoder_limits(eff_w, eff_h, eff_fps, plan.low_latency);
			(h, fps)
		} else {
			(eff_h, eff_fps)
		};
		// The fps part is the overlay's FPS-combo "Aktif:" truth line (overlay.rs act(3)).
		// When the host clamped the request to its panel, surface BOTH so "I picked 120,
		// nothing changes" reads as a negotiation, not a bug: "60fps (requested 120)".
		let fps_part = if eff_fps != req_fps {
			format!("{}fps ({} {})", eff_fps, crate::i18n::wire("stream.fpsRequested"), req_fps)
		} else {
			format!("{}fps", eff_fps)
		};
		// Resolution part: when the client asked for a height the host couldn't honor
		// (clamped to the host screen / config), surface BOTH so the overlay's res
		// "Aktif:" line reads as a negotiation ("1080p (istenen 1440p)"), not a bug —
		// same pattern as `fps_part` above.
		let res_part = if req.height > 0 && req.height != eff_h {
			format!("{}p ({} {}p)", eff_h, crate::i18n::wire("stream.fpsRequested"), req.height)
		} else {
			format!("{}p", eff_h)
		};
		// The native path names the encoder that took the stream (the pick may have been AMF / QSV
		// on an AMD / Intel host, or one that failed to start).
		#[cfg(windows)]
		let label_encoder = if native_started { native_label(native_enc) } else { encoder };
		#[cfg(not(windows))]
		let label_encoder = if native_started { HwEncoder::VideoToolbox } else { encoder };
		// A 4:4:4 stream is marked by the native path, from what its encoder really got
		// (`CaptureStats::yuv444`), in the reporter below (the ffmpeg chain is always 4:2:0).
		let base_label = format!(
			"{} · {} · {} · {} · {} {}",
			codec_part(codec, &req.codec),
			label_encoder.label(),
			res_part,
			fps_part,
			(eff_bitrate as f32 / 1000.0).round() as u32,
			crate::i18n::wire("stream.mbitTarget")
		);
		// In-process libav encode (Linux X11, decision 1): try it before the ffmpeg CLI so the
		// controller's bitrate steps and keyframe requests apply live. A start failure (device,
		// encoder or output) falls back to the CLI chain below, unchanged.
		#[cfg(target_os = "linux")]
		let libav_started = if !native_started && !(pulsar_core::capture::is_wayland() && !super::mock_capture()) {
			// The client's RFI ask reaches the NVENC SDK encoder (libavcodec ignores it).
			let params = super::libav::Params::from_plan(&plan).map(|mut p| {
				p.rfi = req.rfi;
				p
			});
			match params.map(super::libav::LibavHost::start) {
				Some(Ok(engine)) => {
					*libav_slot.lock().unwrap() = Some(engine);
					last_libav_req = Some(req.clone());
					// Steps go to the engine (fast path above); if it dies, the next request
					// must restart, not be absorbed as a CLI step.
					last_ff_req = None;
					true
				}
				Some(Err(e)) => {
					tracing::warn!("libav host encode failed to start, using the ffmpeg CLI: {e}");
					false
				}
				None => false,
			}
		} else {
			false
		};
		#[cfg(not(target_os = "linux"))]
		let libav_started = false;
		let started = if native_started {
			// G2: native NVENC has no ffmpeg meter — spawn a ~2 Hz reporter that reads the
			// capture thread's encode-us EWMA + re-pushes the Stats label with the encode part
			// (the same 6th `· {ms} kodlama` field the ffmpeg path appends in the else branch).
			if let Some(enc_us) = native_enc_us.clone() {
				let stats_enc = stats_out.clone();
				let label_enc = base_label.clone();
				#[cfg(any(windows, target_os = "macos"))]
				let cap_stats = native_stats.clone();
				#[cfg(any(windows, target_os = "macos"))]
				let mut ticks: u32 = 0;
				// For the stall watchdog below: the request to restart with, and how long the
				// encoded-frame count has been standing.
				#[cfg(windows)]
				let (req_fo, mut last_encoded, mut flat_ticks) = (req.clone(), 0u32, 0u32);
				// The monitor the capture streams at restart time, not the one it started on: it
				// follows its monitor across a primary-change renumbering (RunExit::Moved).
				#[cfg(windows)]
				let cur_out_fo = native_out_arc.lock().unwrap().clone();
				// Another encoder's stall is this session's business (it takes the next one after
				// the restart), not a sign that the NVIDIA driver stopped answering.
				#[cfg(windows)]
				let stall_is_nvenc = native_enc == pulsar_capture::NativeEncoder::Nvenc;
				// Bind this reporter to the stream generation: a slow-path restream/teardown flips
				// this flag (above) so THIS thread exits instead of lingering and re-pushing the old
				// stream's now-frozen encode-ms label. Store it so the next restream can cancel us.
				#[cfg(any(windows, target_os = "macos"))]
				let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
				#[cfg(any(windows, target_os = "macos"))]
				{
					stats_cancel = Some(cancel.clone());
				}
				std::thread::spawn(move || loop {
					std::thread::sleep(std::time::Duration::from_millis(500));
					// Exit once this stream generation is gone (restreamed / native handle stopped).
					#[cfg(any(windows, target_os = "macos"))]
					if cancel.load(std::sync::atomic::Ordering::Relaxed) {
						break;
					}
					#[cfg(any(windows, target_os = "macos"))]
					{
						ticks = ticks.wrapping_add(1);
					}
					// The capture encodes nothing: not one frame since it started (NATIVE_DRY_TICKS),
					// or none any more (NATIVE_STUCK_TICKS — a healthy one re-encodes the last
					// surface on a still screen, so its count never stands that long). 2026-11-13:
					// with the NVIDIA driver not answering, a fresh capture built and then stayed
					// dry, and the client sat on "no picture" until the host app was restarted.
					// Hand the stream to the next encoder now; `process::nv` brings it back when
					// the driver answers.
					#[cfg(windows)]
					if let Some(cs) = cap_stats.as_ref() {
						let n = cs.snapshot().encoded;
						if n != last_encoded {
							last_encoded = n;
							flat_ticks = 0;
						} else {
							flat_ticks += 1;
						}
						let limit = if n == 0 { NATIVE_DRY_TICKS } else { NATIVE_STUCK_TICKS };
						// The capture thread says its encoder is dead: no need to wait for the rest.
						if cs.snapshot().failed {
							flat_ticks = flat_ticks.max(limit);
						}
						if flat_ticks == limit {
							let why = if n == 0 {
								"a fresh native capture delivered no frame"
							} else {
								"the native capture stopped encoding"
							};
							if stall_is_nvenc {
								crate::process::nvenc_report_stall(why);
							}
							let mut req_now = req_fo.clone();
							if let Some(cur) = cur_out_fo.as_ref() {
								req_now.display_idx = cur.load(std::sync::atomic::Ordering::Relaxed);
							}
							let queued = super::failover::restart(sid, req_now);
							tracing::error!(encoded = n, queued, "{why} → restarting the stream on the next encoder");
						}
					}
					// 7 s in and not one frame encoded (both capture sources dry — the capture
					// thread's no-frame watchdog already tried the other one): tell the client
					// ("!" = stream error) instead of leaving it on "preparing stream".
					#[cfg(any(windows, target_os = "macos"))]
					if let Some(cs) = cap_stats.as_ref().filter(|_| ticks == 14) {
						let c = cs.snapshot();
						if c.encoded == 0 {
							tracing::error!(source = c.source, "native capture delivered no frame in 7 s");
							// macOS: no GPU is involved in the wording — the usual cause there is
							// ScreenCaptureKit / the Screen Recording grant.
							#[cfg(target_os = "macos")]
							let key = "host.captureNoFramesMac";
							#[cfg(not(target_os = "macos"))]
							let key = "host.captureNoFrames";
							let msg = crate::i18n::wire(key).to_string();
							let _ = stats_enc.try_send(DataMsg::Stats(format!("!{msg}")));
						}
					}
					#[cfg(any(windows, target_os = "macos"))]
					if let Some(cs) = cap_stats.as_ref().filter(|_| ticks % 60 == 4) {
						let c = cs.snapshot();
						#[cfg(windows)]
						let ran = mark_native_path(label_enc.clone(), c.other_gpu, eff_h, c.limited_height);
						#[cfg(not(windows))]
						let ran = label_enc.clone();
						crate::hw_report::journal::note_host_stream(&ran, c.source);
						tracing::info!(
							source = c.source,
							tick_p50_ms = c.submit_p50_us as f32 / 1000.0,
							tick_p90_ms = c.submit_p90_us as f32 / 1000.0,
							fresh_per_s = c.fresh_per_s,
							rfi_recovered = c.rfi_recovered,
							rfi_declined = c.rfi_declined,
							hdr = c.hdr,
							"native capture"
						);
					}
					// HDR10 stream: tell the client where this host's SDR content sits (Windows "SDR
					// content brightness") and the monitor's peak, so its SDR tone-map keeps the
					// desktop as bright as on an SDR stream (DataMsg::HdrMeta). Every 2 s: the session
					// transport is lossy and the slider can move mid-stream. Only Windows has an HDR
					// capture (macOS / Linux hosts stream SDR — docs/agents/host-encode.md).
					#[cfg(windows)]
					if let Some((sdr_white_nits, peak_nits)) =
						cap_stats.as_ref().filter(|_| ticks % 4 == 1).and_then(|c| c.hdr_reference())
					{
						let _ = stats_enc.try_send(DataMsg::HdrMeta { sdr_white_nits, peak_nits });
					}
					let us = enc_us.load(std::sync::atomic::Ordering::Relaxed);
					if us == 0 {
						continue;
					}
					// Only a CLOSED channel (session torn down) ends the reporter. A transient Full
					// must NOT: this per-session channel is shared with chat/clipboard/file-manager
					// replies, so a momentary backlog would otherwise permanently kill the live
					// stream's encode-ms stat.
					// The measured capture path may encode on the display GPU itself (Media
					// Foundation) instead of NVENC: name the encoder that actually runs.
					#[cfg(windows)]
					let label_now = if cap_stats.as_ref().is_some_and(|c| c.snapshot().source == "dxgi-mf") {
						label_enc.replacen(HwEncoder::Nvenc.label(), HwEncoder::MediaFoundation.label(), 1)
					} else {
						label_enc.clone()
					};
					// The encoder sits on another GPU than the monitor, or could not carry the size.
					#[cfg(windows)]
					let label_now = match cap_stats.as_ref().map(|c| c.snapshot()) {
						Some(c) => mark_native_path(label_now, c.other_gpu, eff_h, c.limited_height),
						None => label_now,
					};
					// The codec leads the label ("H.265 · …"): mark a stream NVENC encodes in 4:4:4.
					#[cfg(windows)]
					let label_now = if cap_stats.as_ref().is_some_and(|c| c.snapshot().yuv444) {
						label_now.replacen(" · ", " 4:4:4 · ", 1)
					} else {
						label_now
					};
					#[cfg(not(windows))]
					let label_now = label_enc.clone();
					// The native capture streams real HDR10 right now (an HDR monitor, FEAT_HDR).
					#[cfg(windows)]
					let label_now = if cap_stats.as_ref().is_some_and(|c| c.snapshot().hdr) {
						format!("{label_now} · HDR10")
					} else {
						label_now
					};
					if let Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) = stats_enc.try_send(
						DataMsg::Stats(format!(
							"{label_now} · {:.1} {}",
							us as f32 / 1000.0,
							crate::i18n::wire("stream.msEncode")
						)),
					) {
						break;
					}
				});
			}
			true
		} else if libav_started {
			true
		} else {
			// Runtime-fallback candidate list for the ffmpeg CLI (empty without one; only encoders
			// it lists itself), quality order: the resolved pick first, then every other family
			// that can emit `codec` (the client's SDP is already written for this codec — it
			// CANNOT change mid-chain), Software as the terminal candidate. Name/probe detection alone is not trustworthy (an encoder
			// can be listed with no working hardware behind it), so each candidate is
			// spawned under a health watchdog and the chain moves on until one produces
			// real frames. Windows gets a gdigrab+software absolute last resort: ddagrab
			// needs DXGI duplication access, which protected content or another duplication
			// owner can deny while GDI capture still works.
			let mut candidates: Vec<(pipeline::HwEncoder, pipeline::CaptureMethod)> = Vec::new();
			{
				let mut avail = pipeline::detect(&ff_text);
				#[cfg(windows)]
				{
					if capture == CaptureMethod::Ddagrab {
						avail.retain(|e| {
							!matches!(e, pipeline::HwEncoder::Vulkan | pipeline::HwEncoder::Vaapi)
						});
					}
					// The SDK couldn't even open a session — ffmpeg's nvenc dies the same way.
					if native_nvenc_failed {
						avail.retain(|e| *e != HwEncoder::Nvenc);
					}
				}
				if avail.contains(&encoder) && encoder.available_codecs(&ff_text).contains(&codec) {
					candidates.push((encoder, capture));
				}
				loop {
					if avail.is_empty() {
						break;
					}
					let best = pipeline::resolve(pipeline::HwEncoder::Auto, &avail);
					if !avail.contains(&best) {
						// resolve()'s terminal Software fallback isn't actually in `avail`.
						break;
					}
					avail.retain(|e| *e != best);
					if best != encoder && best.available_codecs(&ff_text).contains(&codec) {
						candidates.push((best, capture));
					}
				}
				let sw_ok =
					pipeline::HwEncoder::Software.available_codecs(&ff_text).contains(&codec);
				if sw_ok && !candidates.iter().any(|(e, _)| *e == pipeline::HwEncoder::Software) {
					candidates.push((pipeline::HwEncoder::Software, capture));
				}
				#[cfg(windows)]
				if sw_ok && capture == CaptureMethod::Ddagrab {
					candidates.push((pipeline::HwEncoder::Software, CaptureMethod::Gdigrab));
				}
			}
			// Rebuild the ffmpeg command per candidate. The zerocopy graph is the
			// ddagrab→CUDA→NVENC mapping — only valid for the original NVENC plan; every
			// fallback takes the generic path.
			let mk_args = {
				let base = plan;
				move |enc: pipeline::HwEncoder, cap: pipeline::CaptureMethod| {
					let p = pipeline::StreamPlan {
						encoder: enc,
						codec: base.codec,
						width: base.width,
						height: base.height,
						fps: base.fps,
						bitrate_kbps: base.bitrate_kbps,
						capture: cap,
						display: base.display.clone(),
						vaapi_device: base.vaapi_device.clone(),
						dest: base.dest.clone(),
						low_latency: base.low_latency,
						gpu_zerocopy: base.gpu_zerocopy
							&& enc == pipeline::HwEncoder::Nvenc
							&& cap == base.capture,
						output_idx: base.output_idx,
						capture_size: base.capture_size,
						hdr: base.hdr,
						yuv444: base.yuv444,
						loss_recovery: base.loss_recovery,
						window: base.window.clone(),
					};
					pipeline::encode_command(&p).1
				}
			};
			// The stats label must follow the encoder the chain SETTLES on, not the initial
			// pick — the pace meter re-reads it per tick and a fallback re-pushes it.
			let live_label = std::sync::Arc::new(std::sync::Mutex::new(base_label.clone()));
			let stats_enc = stats_out.clone();
			let label_ms = live_label.clone();
			let on_ms = move |ms: f32| {
				let l = label_ms.lock().unwrap().clone();
				let _ = stats_enc.try_send(DataMsg::Stats(format!(
					"{l} · {ms:.1} {}",
					crate::i18n::wire("stream.msEncode")
				)));
			};
			let stats_settle = stats_out.clone();
			let label_settle = live_label.clone();
			let codec_lbl = codec_part(codec, &req.codec);
			let res_settle = res_part.clone();
			let fps_settle = fps_part.clone();
			let mbit_settle = (eff_bitrate as f32 / 1000.0).round() as u32;
			// Compare against the encoder the label was BUILT with, not the chain's attempt
			// index: when the native NVENC failure pruned nvenc, candidate 0 is already a
			// different encoder, and the stats panel would otherwise claim NVENC forever.
			let labeled_enc = encoder;
			let rot_settle = stats_out.clone();
			let planned_capture = capture;
			let on_settled = move |enc: pipeline::HwEncoder, cap: pipeline::CaptureMethod| {
				// GDI grabs the LOGICAL (already upright) desktop, unlike ddagrab's unrotated
				// duplication surface: once the chain lands on gdigrab after a ddagrab start,
				// retract the rotation reported for ddagrab or the client double-rotates.
				if cap == CaptureMethod::Gdigrab && planned_capture != CaptureMethod::Gdigrab {
					let _ = rot_settle.try_send(DataMsg::DisplayRotation(0));
				}
				if enc == labeled_enc {
					return;
				}
				let new_label = format!(
					"{} · {} · {} · {} · {} {}",
					codec_lbl,
					enc.label(),
					res_settle,
					fps_settle,
					mbit_settle,
					crate::i18n::wire("stream.mbitTarget")
				);
				crate::hw_report::journal::note_host_stream(&new_label, capture_report_name(cap));
				*label_settle.lock().unwrap() = new_label.clone();
				let _ = stats_settle.try_send(DataMsg::Stats(new_label));
			};
			// Every candidate died: tell the CLIENT too (Stats travels the session), not just
			// the host toast — a viewer stuck on black with zero feedback was the old bug.
			let mut tried = native_tried;
			for (e, _) in &candidates {
				if !tried.contains(&e.label()) {
					tried.push(e.label());
				}
			}
			// H.264 is the way out only when the client decodes it too.
			let h264_works = codec != pipeline::VCodec::H264
				&& (req.decode_codecs.is_empty()
					|| req.decode_codecs.iter().any(|c| codec_from_str(c) == pipeline::VCodec::H264))
				&& crate::process::software_codecs(&ffmpeg).contains(&pipeline::VCodec::H264);
			#[cfg(windows)]
			let refused = capture_refused && candidates.is_empty();
			#[cfg(not(windows))]
			let refused = false;
			let msg =
				if refused { NO_SCREEN.to_string() } else { no_encoder_message(&tried, codec, h264_works) };
			let app_fail = app_h.clone();
			let peer_fail = peer.clone();
			let stats_fail = stats_out.clone();
			let on_failed = move || {
				// A leading "!" marks a stream ERROR on the Stats channel — the one host→client
				// text path every peer already speaks, so no wire change: a current client
				// shows it as the session's video error (and on its renderer banner), an
				// older one merely prints it in its stats panel.
				let _ = stats_fail.try_send(DataMsg::Stats(format!("!{msg}")));
				let _ = app_fail.emit(
					"session",
					SessionEvent {
						kind: "stream".into(),
						peer: peer_fail,
						sid,
						detail: msg,
					},
				);
			};
			if candidates.is_empty() {
				// Nothing left to start: say so once, and try every native encoder again later
				// (`FailedStart`). The client need not ask: without a picture it may send nothing.
				#[cfg(windows)]
				{
					native_off.clear();
					// A driver that hangs keeps NVENC off by itself (`process::nv`).
					native_stalled_at = None;
				}
				let mut failed = FailedStart::after(failed_start.as_ref(), std::time::Instant::now());
				tracing::error!(?codec, ?tried, refused, retry_in = ?failed.wait, "the stream did not start");
				// A refused screen is often back within seconds (a UAC prompt): only the second time,
				// since a client that is still connecting gives up at the error line.
				if !failed.told && (!refused || failed.count > 1) {
					failed.told = true;
					if !permission_told {
						on_failed();
					}
				}
				let (tx, flag, latest, store) =
					(retry_tx.clone(), host_restart.clone(), start_no.clone(), last_req_store.clone());
				let wait = failed.wait;
				tokio::spawn(async move {
					tokio::time::sleep(wait).await;
					if latest.load(std::sync::atomic::Ordering::SeqCst) != this_start {
						return; // another start came since
					}
					let Some(req) = store.lock().unwrap().clone() else { return };
					// Closed = the session ended; full = a restart is queued already.
					let _ = super::send_host_restart(&tx, &flag, req);
				});
				failed_start = Some(failed);
				false
			} else {
				crate::process::spawn_encode_with_fallback(
					&procs,
					&proc_epoch,
					stream_epoch,
					&ffmpeg,
					candidates,
					mk_args,
					on_ms,
					on_settled,
					on_failed,
				);
				true
			}
		};
		if started {
			failed_start = None;
			// The native path names its capture source once it runs (the reporter above).
			let source = if native_started {
				""
			} else if libav_started {
				"x11grab (in the app)"
			} else {
				capture_report_name(capture)
			};
			crate::hw_report::journal::note_host_stream(&base_label, source);
			// (Not over the error line of a stream that did not start.)
			let _ = stats_out.try_send(DataMsg::Stats(base_label));
		}
		// Tell the client our display orientation so it can render the video upright even if
		// this host's screen is rotated (e.g. a tent-mode laptop). The NATIVE capture path
		// (pulsar-capture) already BAKES the rotation into the encoded stream via the
		// VideoProcessor Blt, so we report 0 then (avoids double-rotation); the ffmpeg fallback
		// path does NOT rotate, so it reports the real rotation for the client to apply.
		//
		// On Windows, query the STREAMED monitor's GDI device name so
		// EnumDisplaySettingsW reads the right monitor's orientation — querying NULL
		// (primary) would report the wrong rotation if a non-primary monitor is being
		// streamed (C11). list_displays() is cheap (DXGI enum, already called above).
		#[cfg(windows)]
		let streamed_device_name: Option<String> = if !native_started {
			pulsar_capture::list_displays()
				.into_iter()
				.find(|(idx, _, _, _, _)| *idx == req.display_idx)
				.map(|(_, name, _, _, _)| name)
		} else {
			None
		};
		// gdigrab (GDI) captures the logical desktop — already upright — so it carries no
		// rotation either; only the ffmpeg ddagrab path streams the unrotated surface.
		let reported_rotation = if native_started || capture == CaptureMethod::Gdigrab {
			0
		} else {
			#[cfg(windows)]
			{
				display_rotation(streamed_device_name.as_deref())
			}
			#[cfg(not(windows))]
			{
				display_rotation(None)
			}
		};
		let _ = stats_out.try_send(DataMsg::DisplayRotation(reported_rotation));
		// PHASE 4 (same-host co-op): if this stream captures a SPECIFIC app window (`target_hwnd`
		// — the client's pick or the launched game's resolved window), resolve that window's
		// owning PID so the audio loopback captures ONLY that process tree, matching the video
		// target. `None` for whole-display / Desktop / unresolved capture → default-endpoint
		// loopback. Windows-only (process-loopback + `window_pid` are Windows-only).
		#[cfg(windows)]
		let audio_pid = target_hwnd.and_then(|h| pulsar_capture::window_pid(h as isize));
		#[cfg(not(windows))]
		let audio_pid: Option<u32> = None;
		let audio_note = start_audio_and_mute(&procs, &ffmpeg, &app_h, adest, &req, sid, audio_pid, &proc_epoch);
		#[cfg(windows)]
		spawn_pointer_lock_watch(stats_out.clone(), proc_epoch.clone());
		// A window capture follows its window, not a monitor index.
		#[cfg(windows)]
		let follow = target_hwnd.is_none().then(|| {
			DisplayFollow::new(
				cur_display.clone(),
				if native_started { native_out_arc.lock().unwrap().clone() } else { None },
				last_req_store.clone(),
				cur_display.load(std::sync::atomic::Ordering::Relaxed),
			)
		});
		spawn_display_list_watch(
			stats_out.clone(),
			proc_epoch.clone(),
			#[cfg(windows)]
			follow,
		);
		super::app_audio::spawn_list_watch(stats_out.clone(), proc_epoch.clone());
		if !req.game_mode {
			spawn_host_pointer_watch(
				stats_out.clone(),
				proc_epoch.clone(),
				#[cfg(any(windows, target_os = "macos"))]
				cur_display.clone(),
				#[cfg(target_os = "linux")]
				req.display_idx,
				target_hwnd.is_some(),
			);
		}
		// (A stream that did not start was reported above.)
		let mut detail = if started { format!("{} · {}p", label_encoder.label(), eff_h) } else { String::new() };
		#[cfg(windows)]
		if gdi_replaced {
			push_note(&mut detail, GDI_REPLACED);
		}
		if let Some(note) = audio_note {
			push_note(&mut detail, note);
		}
		if !detail.is_empty() {
			let _ = app_h.emit(
				"session",
				SessionEvent { kind: "stream".into(), peer: peer.clone(), sid, detail },
			);
		}
	}
}

// English like every line that travels or is logged (`i18n::wire`).
/// The host's activity line when the GDI capture setting could not be used.
#[cfg(windows)]
const GDI_REPLACED: &str = "GDI capture needs ffmpeg, using the native capture";
/// The host's activity line when no audio capture could start.
#[cfg(windows)]
const NO_AUDIO: &str = "no sound: the system audio capture did not start";
#[cfg(target_os = "macos")]
const NO_AUDIO: &str = "no sound: recording system audio needs macOS 13 with the Screen Recording permission, or ffmpeg";
#[cfg(not(any(windows, target_os = "macos")))]
const NO_AUDIO: &str = "no sound: install pulseaudio-utils (parec) or ffmpeg";

/// The client's error line when the screen could not be captured at all.
#[cfg(windows)]
const NO_SCREEN: &str =
	"The host's screen cannot be captured right now (lock screen, a UAC prompt or a fullscreen app).";
#[cfg(not(windows))]
const NO_SCREEN: &str = "The host's screen cannot be captured right now.";

/// A stream no encoder could be started for, and when it is tried again: after 5 s, then twice as
/// long each time, at most a minute.
struct FailedStart {
	count: u32,
	at: std::time::Instant,
	wait: std::time::Duration,
	/// The client and the host's window were told.
	told: bool,
}

impl FailedStart {
	/// One more failure at `now`, after `prev` (of the same request).
	fn after(prev: Option<&FailedStart>, now: std::time::Instant) -> Self {
		let count = prev.map_or(0, |p| p.count) + 1;
		let secs = (5u64 << (count - 1).min(4)).min(60);
		FailedStart { count, at: now, wait: std::time::Duration::from_secs(secs), told: prev.is_some_and(|p| p.told) }
	}

	fn due(&self, now: std::time::Instant) -> bool {
		now.saturating_duration_since(self.at) >= self.wait
	}
}

#[cfg(test)]
mod sink_layout_tests {
	use super::sink_layout_for;
	use pulsar_core::audio::ChannelLayout::{Stereo, Surround51, Surround71};
	use std::collections::HashMap;

	#[test]
	fn the_sink_follows_the_widest_owner_both_ways() {
		let mut owners = HashMap::new();
		assert_eq!(sink_layout_for(&owners), None);
		owners.insert(1, Surround71);
		assert_eq!(sink_layout_for(&owners), Some(Surround71));
		// The same session goes back to stereo.
		owners.insert(1, Stereo);
		assert_eq!(sink_layout_for(&owners), Some(Stereo));
		// A second one asks for 5.1, then leaves.
		owners.insert(2, Surround51);
		assert_eq!(sink_layout_for(&owners), Some(Surround51));
		owners.remove(&2);
		assert_eq!(sink_layout_for(&owners), Some(Stereo));
	}
}

#[cfg(test)]
mod failed_start_tests {
	use super::FailedStart;
	use std::time::{Duration, Instant};

	#[test]
	fn the_retry_waits_longer_each_time_up_to_a_minute() {
		let t = Instant::now();
		let mut prev: Option<FailedStart> = None;
		for want in [5, 10, 20, 40, 60, 60] {
			let f = FailedStart::after(prev.as_ref(), t);
			assert_eq!(f.wait, Duration::from_secs(want));
			assert!(!f.due(t + Duration::from_secs(want - 1)));
			assert!(f.due(t + Duration::from_secs(want)));
			prev = Some(f);
		}
	}
}

fn push_note(detail: &mut String, note: &str) {
	if !detail.is_empty() {
		detail.push_str(" · ");
	}
	detail.push_str(note);
}

/// The one error line for a stream no encoder could carry. `tried` = the encoders that were
/// started; `h264_works` = the host could encode H.264 instead of `codec`.
fn no_encoder_message(tried: &[&str], codec: pipeline::VCodec, h264_works: bool) -> String {
	let mut m = if tried.is_empty() {
		format!("The host has no working video encoder for {}.", vcodec_label(codec))
	} else {
		format!("{} ({}).", crate::i18n::wire("host.encodeFailed"), tried.join(", "))
	};
	if h264_works {
		m.push_str(&format!(" {} in the session menu, or connect again with it.", super::CHOOSE_H264));
		return m;
	}
	m.push_str(if cfg!(target_os = "linux") {
		" Install GStreamer's x264 plugin (gst-plugins-ugly) or ffmpeg on the host."
	} else {
		" Update the graphics driver on the host, or install ffmpeg there."
	});
	m
}

/// The error for a Linux stream whose best encoder (`got`; `None` = there is none) has another
/// codec than the negotiated one: the client's decoder cannot follow, the picture would stay
/// black. `None` = nothing is wrong.
#[cfg(target_os = "linux")]
fn other_codec_error(want: &str, client_decodes: &[String], got: Option<pipeline::VCodec>) -> Option<String> {
	let want = pipeline::VCodec::from_wire(want).filter(|w| Some(*w) != got)?;
	let h264_works = got == Some(pipeline::VCodec::H264)
		&& (client_decodes.is_empty() || client_decodes.iter().any(|c| codec_from_str(c) == pipeline::VCodec::H264));
	Some(no_encoder_message(&[], want, h264_works))
}

#[cfg(all(test, target_os = "linux"))]
mod other_codec_tests {
	use super::other_codec_error;
	use pulsar_core::pipeline::VCodec;

	#[test]
	fn a_codec_no_encoder_has_is_an_error_that_names_h264() {
		let says_h264 = |m: Option<String>| m.map(|m| m.contains(crate::host::CHOOSE_H264));
		assert_eq!(other_codec_error("h265", &[], Some(VCodec::H265)), None);
		assert_eq!(says_h264(other_codec_error("h265", &[], Some(VCodec::H264))), Some(true));
		assert_eq!(says_h264(other_codec_error("h265", &[], None)), Some(false));
		assert_eq!(says_h264(other_codec_error("h265", &["h265".into()], Some(VCodec::H264))), Some(false));
	}
}

/// The encoder family a native capture encoder is shown as.
#[cfg(windows)]
fn native_label(e: pulsar_capture::NativeEncoder) -> HwEncoder {
	match e {
		pulsar_capture::NativeEncoder::Nvenc => HwEncoder::Nvenc,
		pulsar_capture::NativeEncoder::MediaFoundation | pulsar_capture::NativeEncoder::MediaFoundationOther => HwEncoder::MediaFoundation,
		pulsar_capture::NativeEncoder::MfSoftware => HwEncoder::Software,
	}
}

/// The stats label ("codec · encoder · {height}p · …") with what the native path did: the encoder
/// runs on another GPU, or streams `limited` lines because it cannot carry `height` (0 = it can).
#[cfg(windows)]
fn mark_native_path(label: String, other_gpu: bool, height: u32, limited: u32) -> String {
	let mut parts: Vec<String> = label.split(" · ").map(str::to_owned).collect();
	if let (true, Some(p)) = (other_gpu, parts.get_mut(1)) {
		p.push_str(" (other GPU)");
	}
	if let (true, Some(p)) = (limited > 0, parts.get_mut(2)) {
		*p = p.replacen(&format!("{height}p"), &format!("{limited}p (encoder limit)"), 1);
	}
	parts.join(" · ")
}

#[cfg(all(test, windows))]
mod native_path_label_tests {
	#[test]
	fn the_label_names_the_other_gpu_and_the_encoder_limit() {
		let l = || "H.264 · Media Foundation · 4320p · 60fps · 40 Mbit".to_string();
		assert_eq!(super::mark_native_path(l(), false, 4320, 0), l());
		assert_eq!(
			super::mark_native_path(l(), true, 4320, 2304),
			"H.264 · Media Foundation (other GPU) · 2304p (encoder limit) · 60fps · 40 Mbit"
		);
	}
}

/// The capture method as the hardware report names it.
fn capture_report_name(c: CaptureMethod) -> &'static str {
	match c {
		CaptureMethod::Ddagrab => "ddagrab (installed ffmpeg)",
		CaptureMethod::Gdigrab => "gdigrab (installed ffmpeg)",
		CaptureMethod::AvFoundation => "avfoundation (installed ffmpeg)",
		CaptureMethod::Kmsgrab => "kmsgrab (installed ffmpeg)",
		CaptureMethod::X11grab => "x11grab (installed ffmpeg)",
	}
}

#[cfg(test)]
mod no_encoder_message_tests {
	use super::{no_encoder_message, pipeline::VCodec};

	#[test]
	fn names_the_codec_what_was_tried_and_the_way_out() {
		let m = no_encoder_message(&[], VCodec::H265, true);
		assert!(m.contains("H.265") && m.contains("Choose H.264"), "{m}");
		let m = no_encoder_message(&["NVIDIA NVENC", "Software (CPU)"], VCodec::H264, false);
		assert!(m.contains("NVIDIA NVENC, Software (CPU)") && !m.contains("Choose H.264") && m.contains("ffmpeg"), "{m}");
	}
}

/// The codec to stream for a request that names `asked`: itself while an encoder here has it
/// (`can`), else HEVC, then H.264, whichever the client decodes and an encoder has. A client that
/// does not list its decoders gets H.264. `asked` again when nothing fits: the stream then ends in
/// one clear error. The stats line names the change ([`codec_part`]) and the client follows it;
/// one that does not (`follows`, every version before this) would stay black and gets the error.
fn codec_to_stream(asked: &str, client_decodes: &[String], follows: bool, can: impl Fn(pipeline::VCodec) -> bool) -> String {
	use pipeline::VCodec::{H264, H265};
	let Some(want) = pipeline::VCodec::from_wire(asked).filter(|w| follows && !can(*w)) else {
		return asked.to_string();
	};
	let decodes = |c| match client_decodes {
		[] => c == H264,
		list => list.iter().any(|x| pipeline::VCodec::from_wire(x) == Some(c)),
	};
	let other = [H265, H264].into_iter().find(|&c| c != want && decodes(c) && can(c));
	other.map_or(asked, |c| c.wire_id()).to_string()
}

/// The codec part of the stats line: `H.265`, or `H.265 (requested AV1)` when the stream is not in
/// the codec the client asked for.
fn codec_part(codec: pipeline::VCodec, asked: &str) -> String {
	match pipeline::VCodec::from_wire(asked) {
		Some(a) if a != codec => super::other_codec_part(codec, a),
		_ => vcodec_label(codec).to_string(),
	}
}

#[cfg(test)]
mod codec_to_stream_tests {
	use super::{codec_part, codec_to_stream, pipeline::VCodec};

	fn set(v: &[&str]) -> Vec<String> {
		v.iter().map(|s| s.to_string()).collect()
	}

	#[test]
	fn a_codec_no_encoder_has_gives_way_to_one_both_sides_have() {
		let all = set(&["h264", "h265", "av1"]);
		let nvenc = |c| c != VCodec::Av1; // RTX 30: no AV1 encoder
		assert_eq!(codec_to_stream("av1", &all, true, nvenc), "h265");
		assert_eq!(codec_to_stream("av1", &set(&["h264", "av1"]), true, nvenc), "h264");
		assert_eq!(codec_to_stream("av1", &[], true, nvenc), "h264", "decoders unknown: the safe one");
		assert_eq!(codec_to_stream("h265", &all, true, |c| c == VCodec::H264), "h264");
		// Never a codec the client does not decode or nothing here encodes.
		assert_eq!(codec_to_stream("av1", &set(&["av1"]), true, nvenc), "av1");
		assert_eq!(codec_to_stream("av1", &all, true, |_| false), "av1");
		// What works stays, and so does a name this version does not know.
		assert_eq!(codec_to_stream("av1", &all, true, |_| true), "av1");
		assert_eq!(codec_to_stream("auto", &all, true, nvenc), "auto");
	}

	#[test]
	fn a_client_that_cannot_follow_keeps_its_codec_and_gets_the_error() {
		// Desktop up to 0.48.1, the phone apps and the PS5 client: the field is not in their request.
		let old = r#"{"port":5000,"audio_port":5002,"width":1920,"height":1080,"fps":60,"bitrate_kbps":15000,"codec":"av1","encoder":"auto"}"#;
		let old: pulsar_core::service::StreamReq = serde_json::from_str(old).unwrap();
		assert!(!old.follows_codec);
		let nvenc = |c| c != VCodec::Av1;
		assert_eq!(codec_to_stream(&old.codec, &set(&["h264", "h265", "av1"]), old.follows_codec, nvenc), "av1");
		let m = super::no_encoder_message(&["NVIDIA NVENC"], VCodec::Av1, true);
		assert!(m.contains(crate::host::CHOOSE_H264), "{m}");
	}

	#[test]
	fn a_live_switch_to_a_missing_codec_is_followed_by_the_client() {
		let all = set(&["h264", "h265", "av1"]);
		let nvenc = |c| c != VCodec::Av1;
		// One session: H.264, then AV1 picked, then the client follows to what really streams.
		let line = |asked: &str| {
			let codec = VCodec::from_wire(&codec_to_stream(asked, &all, true, nvenc)).unwrap();
			format!("{} · NVIDIA NVENC · 1080p · 60fps · 15 Mbit target", codec_part(codec, asked))
		};
		assert_eq!(crate::play::decoder::host_moved(&line("h264"), "h264"), None);
		assert!(line("av1").starts_with("H.265 (requested AV1) · "), "{}", line("av1"));
		assert_eq!(crate::play::decoder::host_moved(&line("av1"), "av1"), Some("h265"));
		assert_eq!(crate::play::decoder::host_moved(&line("h265"), "h265"), None);
		// Late lines of the stream before a switch move nothing.
		assert_eq!(crate::play::decoder::host_moved(&line("h264"), "av1"), None);
		assert_eq!(crate::play::decoder::host_moved(&line("av1"), "h265"), None);
	}
}

/// Short human label for a codec (stats panel strings).
pub(super) fn vcodec_label(c: pipeline::VCodec) -> &'static str {
	match c {
		pipeline::VCodec::H265 => "H.265",
		pipeline::VCodec::Av1 => "AV1",
		pipeline::VCodec::H264 => "H.264",
	}
}

/// Whether a bitrate-only re-request can leave a running CLI encoder — the ffmpeg CLI
/// (Windows/macOS fallback) or a `gst-launch` child (Linux KMS / no in-process gst), neither of
/// which can change its bitrate — streaming at `running_kbps` instead of restarting it (a
/// visible gap plus a keyframe, and the gap itself reads as congestion to the client's ABR):
/// - the same rate (the client's periodic re-send, `0` = auto included): keep it;
/// - a deep DOWN-step (25 %+ cut): never absorbed, at any time — the link can't carry the rate;
///   holding it means sustained queueing / loss on the latency-critical path, so latency wins
///   over the gap;
/// - a small DOWN-step (10-25 %, one ABR cut is ~15 %): absorbed for 3 s after the encoder
///   started, restarts after. Restarting on every cut gave a restart (gap + IDR on an already
///   congested link) up to every 1.5 s under congestion (2026-11-16 review); the pacer holds
///   the real rate meanwhile and two quick cuts add up to a deep one;
/// - an UP-step beyond 10 %: at most once per 6 s since the encoder started (a deferred one
///   isn't lost: the client keeps re-sending and each request compares against what really
///   runs);
/// - `0` (auto → the host default) on one side only: never absorbed (re-resolve in full).
fn cli_bitrate_absorbs(running_kbps: u32, new_kbps: u32, since_start: std::time::Duration) -> bool {
	if new_kbps == running_kbps {
		return true;
	}
	if running_kbps == 0 || new_kbps == 0 {
		return false;
	}
	let ratio = new_kbps as f32 / running_kbps as f32;
	if ratio < 0.75 {
		return false;
	}
	if ratio < 0.9 {
		return since_start < std::time::Duration::from_secs(3);
	}
	ratio <= 1.1 || since_start < std::time::Duration::from_secs(6)
}

/// Keep the stored request (`last_req_store`, which the host's watchers re-issue) on the latest
/// one when a fast path absorbs it: a re-issued stale request used to put an old bitrate back
/// on the encoder, over the client's ABR. Only an already-stored request is replaced — on
/// Windows the store stays empty for native sessions (they self-heal), and must.
fn refresh_last_req(store: &Mutex<Option<StreamReq>>, req: &StreamReq) {
	if let Some(stored) = store.lock().unwrap().as_mut() {
		*stored = req.clone();
	}
}

#[cfg(test)]
mod cli_bitrate_absorb_tests {
	use super::cli_bitrate_absorbs;
	use std::time::Duration;

	#[test]
	fn down_steps_restart_up_steps_at_most_every_6s() {
		let early = Duration::from_secs(2);
		let late = Duration::from_secs(10);
		// The same rate (a periodic re-send, auto included) and a step inside the band: keep it.
		assert!(cli_bitrate_absorbs(20_000, 20_000, early));
		assert!(cli_bitrate_absorbs(0, 0, early));
		assert!(cli_bitrate_absorbs(20_000, 18_500, late));
		assert!(cli_bitrate_absorbs(20_000, 21_500, late));
		// A real down-step restarts at once, however soon after the start (the 2026-11-15
		// review: 20 → 8 Mbit/s within 6 s used to keep sending 20).
		assert!(!cli_bitrate_absorbs(20_000, 8_000, early));
		assert!(!cli_bitrate_absorbs(20_000, 14_000, Duration::ZERO));
		// A single ~15 % ABR cut waits 3 s after a restart (no restart storm), then restarts.
		assert!(cli_bitrate_absorbs(20_000, 17_000, early));
		assert!(!cli_bitrate_absorbs(20_000, 17_000, late));
		assert!(!cli_bitrate_absorbs(20_000, 15_500, late));
		// An up-step: deferred within 6 s of the start, taken after.
		assert!(cli_bitrate_absorbs(20_000, 27_000, early));
		assert!(!cli_bitrate_absorbs(20_000, 27_000, late));
		// Auto (0) on one side re-resolves the host default: full restart.
		assert!(!cli_bitrate_absorbs(0, 10_000, Duration::ZERO));
		assert!(!cli_bitrate_absorbs(20_000, 0, Duration::ZERO));
	}
}

/// The per-session `on_audio` handler: the client's mic (a call, or the mic switch) played
/// on this host's output (`pcm_out::voice_sink`: SDL3 on every OS, the old player process as
/// the fallback).
pub(super) fn make_on_audio() -> impl FnMut(DataMsg) + Send + 'static {
	crate::pcm_out::voice_sink()
}

/// The native Media Foundation path takes the streams an ffmpeg CLI encoder would carry on a
/// host without NVENC: Media Foundation itself (Qualcomm and other ARM hosts), AMF (AMD) and
/// QSV (Intel) — their MFTs are the same GPUs' encoders. `PULSAR_NATIVE_MF=0` keeps the ffmpeg
/// CLI on all of them. Untested on AMD / Intel hardware (measured on a Snapdragon X host).
#[cfg(windows)]
pub(super) fn native_mf_wanted(encoder: HwEncoder) -> bool {
	matches!(encoder, HwEncoder::MediaFoundation | HwEncoder::Amf | HwEncoder::Qsv)
		&& std::env::var("PULSAR_NATIVE_MF").map(|v| v != "0").unwrap_or(true)
}

#[cfg(windows)]
fn native_codec(codec: pipeline::VCodec) -> pulsar_capture::Codec {
	match codec {
		pipeline::VCodec::H264 => pulsar_capture::Codec::H264,
		pipeline::VCodec::H265 => pulsar_capture::Codec::H265,
		pipeline::VCodec::Av1 => pulsar_capture::Codec::Av1,
	}
}

#[cfg(test)]
mod parec_tests {
	use super::{parec_args, source_channels};

	/// Reads as a pipe gives them (pages): only whole frames come out, and nothing is lost.
	#[cfg(target_os = "linux")]
	#[test]
	fn the_call_echo_stage_keeps_frames_whole() {
		for channels in [2u16, 6, 8] {
			let frame = usize::from(channels) * 4;
			let pcm: Vec<u8> = (0..480 * 10 * u32::from(channels)).flat_map(|i| (i as f32).to_le_bytes()).collect();
			let mut echo = super::CallEcho::new(channels);
			let mut out = Vec::new();
			for read in pcm.chunks(4096) {
				let got = echo.clean(read);
				assert_eq!(got.len() % frame, 0, "{channels} channels");
				out.extend(got);
			}
			assert_eq!(out.len(), pcm.len(), "{channels} channels");
		}
	}

	#[test]
	fn parec_reads_raw_stereo_f32_in_10ms_fragments() {
		let a = parec_args("@DEFAULT_MONITOR@", 2);
		for want in ["--raw", "--format=float32le", "--rate=48000", "--channels=2", "--latency-msec=10"] {
			assert!(a.iter().any(|x| x == want), "{want} in {a:?}");
		}
		assert_eq!(a.last().unwrap(), "--device=@DEFAULT_MONITOR@");
		// The server default needs no device argument.
		assert!(!parec_args("default", 2).iter().any(|x| x.starts_with("--device")));
		assert!(!parec_args(" ", 2).iter().any(|x| x.starts_with("--device")));
		assert!(!a.iter().any(|x| x.starts_with("--channel-map")), "stereo is asked for as before");
		let has = |n: u16, x: &str| parec_args("s", n).iter().any(|a| a == x);
		assert!(has(6, "--channels=6") && has(8, "--channels=8"));
		assert!(has(6, "--channel-map=front-left,front-right,front-center,lfe,rear-left,rear-right"));
		assert!(has(8, "--channel-map=front-left,front-right,front-center,lfe,rear-left,rear-right,side-left,side-right"));
	}

	#[test]
	fn a_pulse_source_tells_its_channels() {
		let info = "Server Name: PulseAudio (on PipeWire 1.2.7)\nDefault Sink: alsa_output.hdmi\nDefault Source: mic\n";
		let sources = "56\talsa_output.hdmi.monitor\tPipeWire\ts32le 8ch 48000Hz\tRUNNING\n\
			57\tmic\tPipeWire\ts16le 1ch 44100Hz\tSUSPENDED\n\
			58\tpulsar_silent.monitor\tPipeWire\tfloat32le 6ch 48000Hz\tIDLE\n";
		let of = |s: &str| source_channels(s, info, sources);
		assert_eq!(of("@DEFAULT_MONITOR@"), Some(8));
		assert_eq!(of(""), Some(1));
		assert_eq!(of("default"), Some(1));
		assert_eq!(of("pulsar_silent.monitor"), Some(6));
		assert_eq!(of("pulsar_silent"), None, "whole names only");
		assert_eq!(source_channels("@DEFAULT_MONITOR@", "", sources), None);
	}
}
