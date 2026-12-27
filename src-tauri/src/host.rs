//! Host role: bind the node, register with the relay, and serve incoming sessions
//! (auth → games → stream → input → side-channels). `go_online` is the single
//! long-lived entry point; the per-session stream/file/audio handlers (and the
//! Windows WASAPI loopback helper) live in the `handlers` submodule.

use std::net::SocketAddr;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use pulsar_core::input::{
	create_virtual_pad_checked, EmulationTarget, GamepadKind, ResolvedTarget, VirtualGamepad,
};

/// Create the virtual pad for a client controller at `slot`. When the host has no real
/// backend (macOS without the virtual-HID entitlement, Windows without ViGEmBus, Linux
/// without a writable `/dev/uinput`) the pad is a no-op: tell the client why
/// ([`DataMsg::PadUnavailable`], shown as a notice in its session) and, once per session
/// (`told`), the person at the host (a toast naming the cause).
fn create_pad_or_tell(
	kind: GamepadKind,
	target: EmulationTarget,
	slot: u8,
	out: &tokio::sync::mpsc::Sender<pulsar_core::service::DataMsg>,
	app: &AppHandle,
	told: &mut bool,
) -> Box<dyn VirtualGamepad> {
	let (pad, failure) = create_virtual_pad_checked(kind, target);
	if let Some(f) = failure {
		tracing::warn!(slot, reason = f.as_wire(), "virtual pad unavailable → client notice");
		let _ = out.try_send(pulsar_core::service::DataMsg::PadUnavailable {
			slot,
			reason: f.as_wire().to_string(),
		});
		if !*told {
			*told = true;
			crate::toast::pad_unavailable(app, crate::pad_notice::host_text(f));
		}
	}
	pad
}

/// Spawn a thread that forwards the game's rumble from a virtual pad back to the client's
/// physical controller (as [`DataMsg::Rumble`]). No-op when the backend has no rumble
/// reader (non-DS4). The thread exits when the pad is unplugged (`next()` → `None`) or the
/// outbound channel closes (session ended).
fn spawn_rumble_forward(
	pad: &dyn VirtualGamepad,
	slot: u8,
	tx: tokio::sync::mpsc::Sender<pulsar_core::service::DataMsg>,
) {
	use pulsar_core::service::DataMsg;
	if let Some(mut reader) = pad.rumble_reader() {
		tracing::info!(slot, "rumble: DS4 notifier thread started (host)");
		std::thread::spawn(move || {
			while let Some((large, small)) = reader.next() {
				tracing::info!(
					slot,
					large,
					small,
					"rumble: host got from game → forwarding"
				);
				if tx
					.blocking_send(DataMsg::Rumble { slot, large, small })
					.is_err()
				{
					break;
				}
			}
			tracing::info!(slot, "rumble: DS4 notifier thread ended (host)");
		});
	} else {
		tracing::info!("rumble: pad has NO rumble_reader (not a ViGEm pad?)");
	}
}
use pulsar_core::pipeline::{self, CaptureMethod, HwEncoder, StreamPlan};
use pulsar_core::proto::DeviceId;
use pulsar_core::service::{
	accept, need_password, recv_auth, reject, send_bye_via, serve_with, DataHandlers, DataMsg,
	GameInfo, InputEvent, QualityPref, StreamReq,
};
use pulsar_core::{Discovery, Node};
use tauri::{AppHandle, Emitter, Manager as _, State};
use tokio::sync::oneshot;

use crate::events::{AvatarPayload, DataPayload, ReverseReq, SessionEvent};
use crate::process::{
	capture_from_str, codec_from_str, encoder_from_str, ffmpeg_bin, launch_host_game, no_window,
	probe_ddagrab_zerocopy, spawn_tracked,
};
use crate::state::AppState;
use crate::util::{config_path, display_rotation, identity_path, resolve_relay, DDAGRAB_ZEROCOPY};

#[cfg(target_os = "linux")]
pub(crate) mod cursor;
mod handlers;
// What a client without control gets of its stream and data requests.
mod control;
// Audio → App sounds: which host apps a client left out of the session audio (issue #13).
pub(crate) mod app_audio;
/// Windows: host-ordered stream restarts around an NVIDIA driver that stops answering.
#[cfg(windows)]
pub(crate) mod failover;
/// Desktop injector: SYSTEM helper (UAC / lock screen) first, SendInput fallback.
mod sysinput;
pub(crate) mod takeover;
// Per-window capture off Windows (X11 / Wayland portal / macOS ScreenCaptureKit).
#[cfg(not(windows))]
pub(crate) mod window_src;
// In-process libav X11 encode: only with the `libav` cargo feature (nothing links FFmpeg by
// default — issue #24); otherwise a stand-in whose engine never exists (`libav_off.rs`).
#[cfg(all(target_os = "linux", feature = "libav"))]
mod libav;
#[cfg(all(target_os = "linux", not(feature = "libav")))]
#[path = "host/libav_off.rs"]
mod libav;
// NVENC SDK helpers shared by the Wayland raw-frame encoder and the libav engine.
#[cfg(target_os = "linux")]
mod nvenc_sdk;
// Capture-time RTP timestamps for the libav host (pure; tested on every OS).
mod capture_clock;
// libav.rs's VA-API / QSV rate + graph rules: compiled everywhere so they are tested on every OS.
mod libav_policy;
// X11 GStreamer host encode (RK3588 MPP): in-process runner + `gst-launch` child.
#[cfg(target_os = "linux")]
mod x11_gst;
// The NVENC SDK encoder on raw captured frames (Wayland portal, X11 ximagesrc): RFI.
#[cfg(target_os = "linux")]
mod nvenc_frames;
// AV1 out of GStreamer: packetizer + failed starts.
#[cfg(target_os = "linux")]
mod linux_av1;

/// Dev aid for UX work: `PULSAR_MOCK_CAPTURE=1` makes this host stream a synthetic test
/// pattern (`lavfi testsrc2`, software H.264/H.265) instead of the screen, skips the Wayland
/// portal, and ignores remote mouse/keyboard (nothing reaches the real desktop). Linux only.
pub(crate) fn mock_capture() -> bool {
	cfg!(target_os = "linux") && std::env::var_os("PULSAR_MOCK_CAPTURE").is_some_and(|v| v == "1")
}
use handlers::{make_on_audio, make_on_stream};

/// Re-issue the stored request as a restart the HOST ordered (display mode / streamed window
/// changed, a keyframe-by-restart): raise `flag` so `make_on_stream` carries this identical
/// request out in full instead of absorbing it as "nothing changed". The flag is lowered again
/// when the request could not be queued, so it can't leak onto the next client request.
fn send_host_restart(
	tx: &tokio::sync::mpsc::Sender<StreamReq>,
	flag: &AtomicBool,
	req: StreamReq,
) -> Result<(), tokio::sync::mpsc::error::TrySendError<StreamReq>> {
	flag.store(true, Ordering::SeqCst);
	let sent = tx.try_send(req);
	if sent.is_err() {
		flag.store(false, Ordering::SeqCst);
	}
	sent
}

/// Transport features this host advertises in its `StreamCaps` reply: it can carry
/// the RTP media inside the session (single socket) and honors NACK retransmits.
/// Windows: the whole process runs at HIGH priority while it hosts. The capture thread is
/// already TIME_CRITICAL (+ MMCSS), but the forwarder, the pacer and the session's ping replies
/// run on ordinary tokio threads, and a game loading or quitting on this machine starved them
/// for hundreds of ms — measured entering/leaving a game: a 370 ms hole in the video, then
/// 17–19 frames at once, RTT 584–934 ms, the bitrate cut to a third. Sunshine runs at HIGH for
/// the same reason. Back to NORMAL when the last session ends. (Child encoders don't inherit
/// it — `pulsar_prio::boost_child` raises them to ABOVE_NORMAL; the WebView2 UI is separate
/// processes.) macOS / Linux have no process-wide class an unprivileged app may raise: there the
/// session's threads are raised one by one (crates/pulsar-prio: QoS / nice via setpriority or
/// rtkit), and the per-session `pulsar_prio::session()` guard covers the async workers on every
/// OS. Linux caveat: nice only weighs threads inside one CPU cgroup / autogroup, so where the
/// desktop puts the game in its own systemd scope it does not put the host above the game
/// (see the crate docs).
fn hosting_priority(on: bool) {
	#[cfg(windows)]
	{
		use windows_sys::Win32::System::Threading::{
			GetCurrentProcess, SetPriorityClass, HIGH_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
		};
		// SAFETY: the pseudo-handle of this process; no other state.
		let ok = unsafe {
			SetPriorityClass(GetCurrentProcess(), if on { HIGH_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS })
		} != 0;
		tracing::info!(high = on, ok, "host process priority");
	}
	#[cfg(not(windows))]
	let _ = on;
}

fn media_features() -> Vec<String> {
	use pulsar_core::service::media::{FEAT_AUDIO_FEC, FEAT_FEC, FEAT_FEC_RS, FEAT_MOS, FEAT_NACK};
	#[allow(unused_mut)]
	let mut v = vec![
		FEAT_MOS.to_string(),
		FEAT_NACK.to_string(),
		FEAT_FEC.to_string(),
		FEAT_FEC_RS.to_string(),
		// Audio parity for a client that asks (`StreamReq::audio_fec`), every OS: the
		// session's audio forwarder builds it from the RTP stream, whatever encoded it.
		FEAT_AUDIO_FEC.to_string(),
	];
	// Real pinch gestures: Windows = two-finger touch injection, Linux = a virtual uinput
	// touchpad pinch (libinput gesture), macOS = a trackpad magnify gesture (pulsar-core
	// `DesktopInput::pinch`). Linux/macOS untested on hardware. Other targets: the client
	// keeps sending Ctrl + wheel.
	#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
	v.push(pulsar_core::service::media::FEAT_PINCH.to_string());
	// Reference-frame invalidation: the native NVENC path heals a client-reported loss without
	// a keyframe. This is what the machine can do; `limit_loss_features` takes it out of a caps
	// answer when the encoder that would run cannot. A stream whose encoder still turns out not
	// to (another encoder pick, a fallback encoder, a Wayland window cast) ignores the report —
	// `on_rfi` below never answers it with a keyframe, since a hole the client's NACK repair
	// fills must cost nothing. The client's renderer asks for the keyframe itself once its
	// repair gave up: at once until this stream has shown a recovery frame, later after its
	// recovery wait (pulsar-render `stream/rtp.rs` `Depacketizer::rfi_proven`).
	#[cfg(windows)]
	v.push(pulsar_core::service::media::FEAT_RFI.to_string());
	// Linux: the NVENC SDK encoder (pulsar_capture::NvencCuda) of the Wayland and X11 paths —
	// once the background probe found NVENC on a CUDA device (see `linux_nvenc_sdk`). The
	// GStreamer encoders have neither.
	#[cfg(target_os = "linux")]
	if linux_nvenc_sdk() {
		v.push(pulsar_core::service::media::FEAT_RFI.to_string());
	}
	// Intra refresh that really happens: the NVENC SDK paths (Windows native, Linux CUDA) roll an
	// intra wave when the client asks (`LossRecovery::IntraRefresh`). Media Foundation / AMF and
	// the Wayland pipeline don't — a client that asked would only get a short GOP — so a client
	// asks for it only from hosts that say so (a game session over a WAN / phone link).
	#[cfg(windows)]
	if pulsar_capture::nvenc_supported() {
		v.push(pulsar_core::service::media::FEAT_IR.to_string());
	}
	#[cfg(target_os = "linux")]
	if linux_nvenc_sdk() {
		v.push(pulsar_core::service::media::FEAT_IR.to_string());
	}
	// HDR10: the Windows native NVENC path captures a monitor in HDR mode as FP16 and streams
	// 10-bit PQ (HEVC Main10 / AV1); needs an NVENC with HEVC or AV1. No other host path has an
	// HDR capture (ffmpeg grabs, macOS ScreenCaptureKit / VideoToolbox here, Linux x11grab /
	// PipeWire all hand over 8-bit SDR — see docs/agents/host-encode.md), so they never claim it.
	// The display GPU's own Media Foundation HEVC encoder does it too when it takes Main10 from
	// P010 (`pulsar_capture::mf_hevc_main10`, e.g. Qualcomm Snapdragon, measured 2026-11-29).
	#[cfg(windows)]
	if pulsar_capture::nvenc_codecs()
		.iter()
		.any(|c| matches!(c, pulsar_capture::Codec::H265 | pulsar_capture::Codec::Av1))
		|| pulsar_capture::mf_hevc_main10()
	{
		v.push(pulsar_core::service::media::FEAT_HDR.to_string());
	}
	// Pen + multi-touch: real injection on Windows (synthetic pointer devices) and Linux
	// (uinput tablet + multitouch screen); on macOS the pen is a CGEvent tablet and touch is
	// mapped to mouse + scroll (no public touch injection). Clients send the mouse fallback
	// to hosts without these.
	v.push(pulsar_core::service::media::FEAT_PEN.to_string());
	v.push(pulsar_core::service::media::FEAT_TOUCH.to_string());
	// 3 / 4-finger touchpad gestures, done as this host's user configured them (Windows
	// precision-touchpad settings, macOS trackpad prefs, GNOME / KDE defaults), injected as
	// the matching shortcut. Untested on hardware.
	#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
	v.push(pulsar_core::service::media::FEAT_GESTURE.to_string());
	// Mouse side buttons (back / forward): SendInput XBUTTON1/2 on Windows, uinput
	// BTN_SIDE/BTN_EXTRA on Linux, "other" mouse buttons 3/4 on macOS — the global injectors
	// and the per-window ones (pulsar-core `input::mouse_button`). The Windows secure-desktop
	// helper (pulsar-sysagent) drops them: its protocol has no XBUTTON flags.
	#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
	v.push(pulsar_core::service::media::FEAT_MOUSE_X.to_string());
	// The session-start bandwidth probe (pulsar-core serve loop answers it on every platform).
	v.push(pulsar_core::service::media::FEAT_PROBE.to_string());
	// DualSense passthrough: a virtual wired DualSense over USB/IP (usbip-win2 / vhci-hcd).
	if crate::ds5::host::available() {
		v.push(pulsar_core::input::ds5::wire::FEAT_DS5.to_string());
	}
	// Uncompressed audio (RTP L16) from the in-process encoder: Windows process / endpoint
	// loopback, macOS ScreenCaptureKit (`spawn_system_audio_mac`), Linux `parec`
	// (`spawn_pulse_audio_linux`). A host that ends up on an ffmpeg path (a failed
	// start, no `parec`) or that sends 5.1 / 7.1 sends High Opus instead.
	#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
	v.push(pulsar_core::service::media::FEAT_AUDIO_RAW.to_string());
	v
}

/// A feature this host lists beside its caps when it encodes AV1 only through an encoder that
/// never ran on real hardware: AMD / Intel Media Foundation, and every Linux one. AV1 is then
/// left out of `StreamCaps::codecs`, because every client's automatic pick takes AV1 first; a
/// client that knows this feature may still offer it as a codec picked by name (the host
/// streams it).
pub(crate) const FEAT_AV1_BY_REQUEST: &str = "av1-by-request";

/// Part of a host's stream error that tells the client to go on in H.264
/// (`handlers::no_encoder_message`). A client that knows it does so by itself
/// (`play::decoder::host_failed`), so the words are part of the protocol between versions.
pub(crate) const CHOOSE_H264: &str = "Choose H.264 as the codec";
/// The same for a host whose AV1 encoder did not start (the start of `host.av1Failed`).
pub(crate) const AV1_FAILED: &str = "AV1 could not start on this host";

/// The codec part of the stats line of a stream that is not in the codec the client `asked` for.
/// The client looks for it (`play::decoder::host_moved`).
pub(crate) fn other_codec_part(codec: pulsar_core::pipeline::VCodec, asked: pulsar_core::pipeline::VCodec) -> String {
	let requested = crate::i18n::wire("stream.fpsRequested");
	format!("{} ({requested} {})", handlers::vcodec_label(codec), handlers::vcodec_label(asked))
}

/// What the encoder that carries a stream does about a lost frame without a keyframe:
/// `(reference-frame invalidation, intra refresh)`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn loss_healing(will: HwEncoder, nvenc_sdk: bool, mf_ltr: bool) -> (bool, bool) {
	match will {
		HwEncoder::Nvenc => (nvenc_sdk, nvenc_sdk),
		// Long-term references answer a hole report the same way; no intra wave.
		HwEncoder::MediaFoundation | HwEncoder::Amf | HwEncoder::Qsv => (mf_ltr, false),
		_ => (false, false),
	}
}

/// Take reference-frame invalidation and intra refresh out of a caps answer when the encoder this
/// host would really start with (its encoder setting against the families it lists) has neither:
/// such a client keeps asking for keyframes, which every encoder answers. Reads remembered
/// probe answers only — never waits on a driver.
fn limit_loss_features(app: &AppHandle, caps: &mut pulsar_core::service::StreamCaps) {
	use pulsar_core::service::media::{FEAT_IR, FEAT_RFI};
	let state = tauri::Manager::state::<AppState>(app);
	let cfg = state.stream_cfg.lock().unwrap().clone();
	let pref = encoder_from_str(&cfg.encoder);
	#[allow(unused_mut)]
	let mut families: Vec<HwEncoder> = caps.encoders.iter().map(|e| encoder_from_str(e)).collect();
	#[cfg(windows)]
	let (rfi, ir) = {
		// Listed, but not answering right now: the stream starts on the next family.
		if crate::process::nvenc_codecs_now().is_empty() {
			families.retain(|e| *e != HwEncoder::Nvenc);
		}
		let will = pipeline::resolve(pref, &families);
		// The GDI capture setting runs in ffmpeg, when there is one.
		let native = crate::process::native_capture_on()
			&& (capture_from_str(&cfg.capture) == CaptureMethod::Ddagrab
				|| !crate::process::ffmpeg_runs(&ffmpeg_bin(app)));
		// Which vendors' long-term references are used: `pulsar_capture::mf_ltr_allowed`
		// (Qualcomm; AMD and Intel in H.264 with `PULSAR_MF_LTR=1`).
		let mf_ltr = native
			&& handlers::native_mf_wanted(will)
			// Probed already (this answer may be the guard's, while the probe is still stuck).
			&& state.local_caps.lock().unwrap().is_some()
			&& pulsar_capture::mf_vendor_codecs().iter().any(|(v, c)| !c.is_empty() && pulsar_capture::mf_ltr_allowed(*v, pulsar_capture::Codec::H264));
		loss_healing(will, native, mf_ltr)
	};
	#[cfg(target_os = "linux")]
	let (rfi, ir) = {
		// The order a stream start picks in (none validated: an installed ffmpeg's families).
		let gst = state.local_caps.lock().unwrap().as_ref().map(|lc| lc.gst_encoders.clone()).unwrap_or_default();
		let list = linux_encoders(gst);
		if !list.is_empty() && !cfg!(feature = "libav") {
			families = list.iter().map(|(e, _)| encoder_from_str(e.wire_id())).collect();
		}
		loss_healing(linux_encoder(pref, &families), !linux_sdk_codecs().is_empty(), false)
	};
	#[cfg(target_os = "macos")]
	let (rfi, ir) = {
		let _ = (pref, &families);
		(false, false)
	};
	caps.features.retain(|f| (rfi || f != FEAT_RFI) && (ir || f != FEAT_IR));
}

/// The family a Linux stream starts on: the setting when it is listed, else the first listed
/// (hardware first, `process::pick_gst`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_encoder(pref: HwEncoder, families: &[HwEncoder]) -> HwEncoder {
	if families.contains(&pref) {
		return pref;
	}
	families.first().copied().unwrap_or(HwEncoder::Software)
}

#[cfg(test)]
mod loss_feature_tests {
	use super::{linux_encoder, loss_healing, HwEncoder as E};

	#[test]
	fn only_the_encoder_that_runs_counts() {
		assert_eq!(loss_healing(E::Nvenc, true, false), (true, true));
		// NVENC through GStreamer or ffmpeg.
		assert_eq!(loss_healing(E::Nvenc, false, true), (false, false));
		assert_eq!(loss_healing(E::MediaFoundation, true, true), (true, false));
		assert_eq!(loss_healing(E::Amf, true, false), (false, false));
		assert_eq!(loss_healing(E::Software, true, true), (false, false));
		assert_eq!(loss_healing(E::Vaapi, true, true), (false, false));
	}

	#[test]
	fn linux_pick_follows_the_gst_order() {
		// An Intel + NVIDIA laptop encodes on VA-API unless NVENC is chosen.
		let hybrid = [E::Vaapi, E::Nvenc, E::Software];
		assert_eq!(linux_encoder(E::Auto, &hybrid), E::Vaapi);
		assert_eq!(linux_encoder(E::Nvenc, &hybrid), E::Nvenc);
		assert_eq!(linux_encoder(E::Software, &hybrid), E::Software);
		assert_eq!(linux_encoder(E::Nvenc, &[E::Software]), E::Software);
		assert_eq!(linux_encoder(E::Auto, &[]), E::Software);
	}
}

/// Whether this Linux host can encode with the NVENC SDK on CUDA (and so heal a loss with
/// reference-frame invalidation). The probe opens a CUDA context and an NVENC session, so it
/// runs once on its own thread (started by `go_online`); until it answered this is `false` —
/// a caps answer never waits on the driver.
#[cfg(target_os = "linux")]
fn linux_nvenc_sdk() -> bool {
	use std::sync::atomic::{AtomicU8, Ordering};
	// 0 = not started, 1 = probing, 2 = no, 3 = yes.
	static STATE: AtomicU8 = AtomicU8::new(0);
	if STATE.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
		let spawned = std::thread::Builder::new().name("nvenc-sdk-probe".into()).spawn(|| {
			// The encoders' own switch (`0` / `false` / `off`): a host whose SDK encoder is off must
			// not advertise RFI — its clients would wait out every recovery tag that never comes.
			let ok = pulsar_capture::nvenc_supported() && nvenc_sdk::sdk_enabled(std::env::var("PULSAR_NVENC_SDK").ok().as_deref());
			crate::process::nvenc_report(pulsar_capture::nvenc_codecs(), pulsar_capture::nvenc_error());
			tracing::info!(codecs = ?pulsar_capture::nvenc_codecs(), ok, "Linux NVENC SDK (CUDA) probe");
			STATE.store(if ok { 3 } else { 2 }, Ordering::SeqCst);
		});
		if spawned.is_err() {
			STATE.store(2, Ordering::SeqCst);
		}
	}
	STATE.load(Ordering::SeqCst) == 3
}

/// The codecs a stream can have from the NVENC SDK here; empty until its probe answered
/// ([`linux_nvenc_sdk`]), and on an X11 host that captures outside the app
/// (`x11_gst::in_process_allowed`).
#[cfg(target_os = "linux")]
fn linux_sdk_codecs() -> Vec<pulsar_core::pipeline::VCodec> {
	let runs = linux_nvenc_sdk() && (linux_portal_capture() || cfg!(feature = "libav") || x11_gst::in_process_allowed());
	if !runs {
		return Vec::new();
	}
	// Cached by now: never a driver call.
	pulsar_capture::nvenc_codecs().iter().map(|&c| crate::process::vcodec_of(c)).collect()
}

/// What this host streams with, best first: the validated gst families (`gst`) and the NVENC
/// SDK (`process::linux_encoders`). The caps answer, the settings list and the stream start all
/// read it.
///
/// NVIDIA goes first on X11 (every encoder gets its frames from system memory there) and on a
/// Wayland desktop that an NVIDIA GPU shows. On a Wayland desktop shown by another GPU that GPU's
/// own encoder goes first: it takes the picture without a copy.
#[cfg(target_os = "linux")]
pub(crate) fn linux_encoders(gst: Vec<crate::process::GstFamily>) -> Vec<crate::process::GstFamily> {
	let nvidia_first = !linux_portal_capture() || crate::drm_node::nvidia_shows_the_desktop();
	crate::process::linux_encoders(gst, &linux_sdk_codecs(), nvidia_first)
}

/// Whether streams come from the Wayland portal (else from X11).
#[cfg(target_os = "linux")]
fn linux_portal_capture() -> bool {
	pulsar_core::capture::is_wayland() && !mock_capture()
}

/// RAII guard that ensures per-session resources are released when the session task
/// ends — either naturally (session disconnect) or forcibly (via `JoinHandle::abort()`
/// in `go_online`'s drain loop on a reconnect/settings change).
///
/// Without this, `abort()` cancels the future at the current `.await` point inside
/// `serve_with` and skips the post-`tokio::select!` cleanup block, leaving:
///   - ffmpeg encoder children running orphaned (GPU leak / NVENC 100% failure mode)
///   - on Linux: the XDG ScreenCast portal session live (compositor keeps showing
///     "your screen is being shared" even though nothing is captured)
///   - host audio redirected until the next `go_online` calls `reset_redirect_all`
///   - `incoming`/`host_out`/`active`/`peer_meta` maps retaining stale entries for
///     the aborted peer (ghost connection leaking ~50-70 KB avatar data-URL + a
///     dead mpsc sender per ghost)
///   - the Connections window showing the now-dead peer indefinitely (it only
///     removes a row on a `disconnected` SessionEvent)
///   - `hostSessions` in +page.svelte permanently non-empty (the boot/idle
///     auto-updater is gated on `hostSessions.length === 0` and never fires again
///     until the app is fully restarted)
///
/// `Drop` performs the critical synchronous parts immediately; the Linux portal
/// close (async D-Bus call) is fire-and-forget spawned so the runtime cleans it up
/// in the background. All operations are idempotent so double-calling (guard drop +
/// normal teardown) is safe.
struct SessionCleanupGuard {
	procs: Arc<Mutex<Vec<Child>>>,
	/// Stream-generation counter, bumped with every `procs` drain (`process::drain_procs`).
	/// The encode fallback chain spawns its candidates on its own thread, so without this
	/// a teardown landing between two candidates would leave the next ffmpeg alive and
	/// untracked — still capturing this host's screen and streaming it to a client that
	/// is already gone.
	proc_epoch: crate::process::ProcEpoch,
	/// The RTP forwarder tasks for this session's current stream (vh/ah).  Each holds
	/// a strong `Arc<Node>` clone (via `SessionSender`), so without an abort here
	/// a `JoinHandle::abort()` of the *session* task cancels the session future but
	/// leaves the forwarders running indefinitely — they block in `vsock/asock.recv()`
	/// and never observe the session going away, so the old `Node` (and its bound UDP
	/// socket) is never dropped.  We abort + do NOT await (same rationale as `procs`
	/// kill: blocking Drop stalls the executor thread running `abort()`; the async
	/// runtime will poll each aborted task to completion and release the `Arc<Node>`
	/// shortly after this Drop returns).
	fwd_slot: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
	#[cfg(target_os = "linux")]
	cap_slot: Arc<Mutex<Option<pulsar_core::capture::WaylandCapture>>>,
	/// The in-process libav encode (Linux X11 hosts), stopped with the session.
	#[cfg(target_os = "linux")]
	libav_slot: Arc<Mutex<Option<libav::LibavHost>>>,
	/// This session's capture generation counter (shared with on_stream). Bumped in
	/// Drop so a capture::start task still in the portal picker — when cap_slot is
	/// empty — observes the change and aborts, dismissing the dialog.
	#[cfg(target_os = "linux")]
	cap_gen: Arc<std::sync::atomic::AtomicU64>,
	/// Display-mode watcher task; aborted here so an abort()-path teardown (e.g.
	/// go_online reconnect) cancels it immediately instead of waiting up to ~1.5 s
	/// for the next restream_tx.is_closed() check.  On Windows this watcher is
	/// active only for ffmpeg-path sessions (native DXGI self-heals via ACCESS_LOST;
	/// the watcher fires only when last_req_store is populated, which on_stream does
	/// only when native_started=false).
	mode_watcher: tokio::task::JoinHandle<()>,
	sid: u64,
	/// Bookkeeping maps that must be cleaned up even on the abort() path so the
	/// Connections window and +page.svelte's `hostSessions` do not show phantom
	/// peers and so the auto-updater liveness gate is not permanently suppressed.
	/// These are all the same Arcs captured in the session closure.
	incoming:
		Arc<Mutex<std::collections::HashMap<u64, (String, tokio::sync::oneshot::Sender<()>)>>>,
	host_out: Arc<
		Mutex<
			std::collections::HashMap<
				u64,
				(
					String,
					tokio::sync::mpsc::Sender<pulsar_core::service::DataMsg>,
				),
			>,
		>,
	>,
	active: Arc<Mutex<std::collections::HashMap<u64, crate::state::ConnInfo>>>,
	peer_meta: Arc<Mutex<std::collections::HashMap<String, (Option<String>, Option<String>)>>>,
	peer: String,
	/// Same-host co-op pre-auth bookkeeping: the peer's pubkey, when we registered a
	/// pre-auth entry for this session. Dropping the LAST live session for this pubkey removes the
	/// entry (so a future connect from this device must re-authenticate). Removal is done
	/// HERE (the guard always drops, on both the normal and abort paths) — exactly once.
	preauth_pubkey: Option<[u8; 32]>,
	/// Per-session screen-adaptation state. If this session switched the captured monitor's
	/// display mode for a split pane (Windows/Linux/macOS, `StreamReq::adapt`), the original mode is stored
	/// here; Drop reverts it so the host's resolution is ALWAYS restored on teardown — on both
	/// the normal end and the abort() path (Drop covers both). `take()`n so it's idempotent (a
	/// second drop / a prior revert via an `adapt: None` restream sees `None` and no-ops). The
	/// same Arc is held by the on_stream handler, which applies/updates it during the session.
	adapt_state: Arc<Mutex<crate::display_mode::AdaptState>>,
	app_handle: AppHandle,
	/// This session's virtual DualSenses: unplugged here on every exit path (the ViGEm /
	/// Duo pads of `GamepadSlot` live in the `on_input` closure and drop with `serve_with`'s
	/// future, which every path also drops).
	ds5_host: crate::ds5::host::Ds5Host,
}

impl Drop for SessionCleanupGuard {
	fn drop(&mut self) {
		// Kill any live ffmpeg encoder children. `std::process::Child::drop` does NOT
		// kill the OS process, so the orphan-NVENC-100%-GPU failure mode requires an
		// explicit `kill()`. Draining through `drain_procs` also bumps the epoch, which
		// is what stops an in-flight encode fallback chain from spawning one more
		// candidate into this dead session. After draining, the normal teardown block
		// finds the vec empty and is a no-op (safe double-call).
		crate::process::drain_procs(&self.procs, &self.proc_epoch);
		// Abort the RTP media-forwarder tasks (vh/ah).  Each holds a strong
		// `Arc<Node>` clone (via `SessionSender`) and blocks in `vsock/asock.recv()`;
		// without this abort they keep the old `Node` alive after the session task is
		// cancelled, pinning its UDP socket and relay heartbeat indefinitely.
		// We do NOT await here (same reasoning as the `procs` kill above: Drop must
		// not block the executor thread).  The runtime will poll each aborted task to
		// completion shortly after this Drop returns, releasing the `Arc<Node>`.
		// After draining, the normal teardown block finds the vec empty — safe no-op.
		for h in self.fwd_slot.lock().unwrap().drain(..) {
			h.abort();
		}
		// Abort the display-mode watcher immediately so it does not linger for up
		// to ~1.5 s waiting for its next restream_tx.is_closed() check.
		// abort() is safe to call after the task has already finished.
		self.mode_watcher.abort();
		// Unplug this session's virtual DualSenses (non-blocking: the unplug runs on its own
		// thread). Idempotent; a pad still being plugged in is unplugged once it is up.
		self.ds5_host.shutdown();
		// Screen adaptation (Parsec-style): if this session switched the captured monitor's
		// display mode for a split pane, restore the ORIGINAL mode now so the host is never
		// left stuck at a wrong resolution. This is the teardown guarantee — it fires on BOTH
		// the normal end and the abort() path (Drop covers both). `take()` makes it idempotent
		// (a second drop, or a prior revert from an `adapt: None` restream, finds None).
		{
			let mut st = self.adapt_state.lock().unwrap();
			if let Some(prev) = st.prev.take() {
				crate::display_mode::revert(prev);
			}
			// A host window resized to a split pane's shape goes back to where it was.
			if let Some(prev) = st.win_prev.take() {
				crate::display_mode::restore_window(prev);
			}
			// The session's virtual monitor goes (and the old display layout comes back).
			#[cfg(windows)]
			if let Some(v) = st.virt.take() {
				crate::virtual_monitor::close(v);
			}
		}
		// Linux: close the XDG ScreenCast portal session so the compositor's
		// "your screen is being shared" indicator disappears.
		// `WaylandCapture::stop` is async, so we fire-and-forget a background task.
		// The runtime is still live when this Drop runs: abort() fires from within the
		// running Tokio executor, not from its shutdown path.
		#[cfg(target_os = "linux")]
		{
			// Bump FIRST so a capture::start STILL SITTING IN THE PORTAL PICKER (nothing
			// in cap_slot yet) sees the stale generation and drops its start future,
			// which dismisses the picker (capture.rs's SessionCloseGuard). Covers the
			// abort() teardown path, where serve_with's own cleanup (which also bumps
			// cap_gen) is skipped.
			self.cap_gen
				.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			if let Some(engine) = self.libav_slot.lock().unwrap().take() {
				engine.stop();
			}
			if let Some(cap) = self.cap_slot.lock().unwrap().take() {
				let _ = tokio::spawn(cap.stop());
			}
		}
		// Release per-session redirect ownership; idempotent if already released
		// by the normal teardown block.
		handlers::release_redirect(self.sid);
		// This session's streamed window (macOS: its ScreenCaptureKit source) is forgotten.
		#[cfg(not(windows))]
		window_src::end(self.sid);
		// Same-host co-op pre-auth: drop this session's pre-auth entry. Done HERE only
		// (the guard always drops, on both the normal and abort paths) so it
		// happens exactly once — the normal teardown tail does NOT also remove it. When the
		// LAST session for this device ends the entry is removed, so a future connect from
		// it must re-authenticate. None when this was an unattended (no-auth) session.
		if let Some(pk) = self.preauth_pubkey {
			crate::auth::preauth::remove(&pk, self.sid);
		}
		// C3: Emit a `disconnected` SessionEvent and clean up the bookkeeping maps
		// even when this session task was cancelled by `JoinHandle::abort()` (the
		// go_online reconnect path). Without this, the abort() path skips the entire
		// post-tokio::select! cleanup tail, leaving:
		//   - stale (sid, dead-sender) entries in incoming/host_out/active/peer_meta
		//   - the Connections window showing a phantom peer row forever
		//   - +page.svelte's `hostSessions` permanently non-empty → auto-updater wedged
		// All operations below are idempotent (sid-guarded compare-and-remove), so
		// double-execution with the normal teardown path is safe: the normal path runs
		// first (or may already have run), finds the maps empty / entries already gone,
		// and is a no-op.
		let sid = self.sid;
		let peer = self.peer.clone();
		crate::coop::set_capture(sid, None);
		// Keyed by sid now: this entry is uniquely ours, so a plain remove() is correct —
		// a same-DEVICE co-op session has its OWN sid key and is never touched here.
		self.incoming.lock().unwrap().remove(&sid);
		self.host_out.lock().unwrap().remove(&sid);
		// peer_still_live: any OTHER active session sharing this peer (couch co-op) — used
		// to refcount the per-DEVICE identity cache so session B's teardown doesn't blank
		// session A's still-live name/avatar.
		let (removed, peer_still_live, conns_emptied) = {
			let mut g = self.active.lock().unwrap();
			let removed = g.remove(&sid).is_some();
			let peer_still_live = g.values().any(|ci| ci.peer == peer);
			(removed, peer_still_live, g.is_empty())
		};
		if removed && !peer_still_live {
			// Last session for this device left — release the ~50-70 KB avatar data-URL
			// and peer name cached for it; a reconnect will re-push them.
			self.peer_meta.lock().unwrap().remove(&peer);
		}
		if conns_emptied {
			crate::connections::close(&self.app_handle);
			hosting_priority(false);
		}
		// Emit the `disconnected` SessionEvent (carrying this session's sid) so both the
		// Connections window and +page.svelte's `hostSessions` drop THIS session's row.
		// Gated on `removed` (we actually held the slot): the row is keyed by sid, so this
		// only drops our own pane — a same-device co-op session's row survives.
		if removed {
			let _ = self.app_handle.emit(
				"session",
				crate::events::SessionEvent {
					kind: "disconnected".into(),
					peer,
					sid,
					detail: String::new(),
				},
			);
		}
	}
}

/// Bind the node and register with the configured relay; returns this device's
/// grouped ID. Fails (so the UI shows "offline") when the relay is unreachable.
///
/// The UI's entry point. Its first call after the host came online WITHOUT the UI (locked
/// session — see `headless.rs`) adopts that node instead of rebinding, so sessions accepted
/// meanwhile survive the window showing up.
#[tauri::command]
pub(crate) async fn go_online(
	app: AppHandle,
	state: State<'_, AppState>,
	// A fresh one-shot TOTP/2FA code for a relay that requires it (v4 relay auth). The UI
	// passes it only when the user just typed it; it is never stored. `None`/empty on an
	// open or password-only relay.
	relay_password: Option<String>,
	relay_totp: Option<String>,
) -> Result<String, String> {
	crate::headless::note_ui_call();
	// Start the NVENC SDK probe early, so the first client's caps already know about RFI.
	#[cfg(target_os = "linux")]
	let _ = linux_nvenc_sdk();
	// One go_online at a time (see AppState::go_online_lock).
	let _online_guard = state.go_online_lock.lock().await;
	let creds_empty = [&relay_password, &relay_totp]
		.iter()
		.all(|v| v.as_deref().map_or(true, |s| s.trim().is_empty()));
	let node_alive = state.node.lock().unwrap().is_some();
	let key = crate::headless::key_of(&state.config.lock().unwrap());
	if let Some(id) = crate::headless::take_adoptable(&key, creds_empty, node_alive) {
		tracing::info!(%id, "go_online: UI adopts the node brought up without it");
		return Ok(id);
	}
	bring_online(app, state.clone(), relay_password, relay_totp).await
}

/// The body of [`go_online`]. The caller holds `AppState::go_online_lock`.
pub(crate) async fn bring_online(
	app: AppHandle,
	state: State<'_, AppState>,
	relay_password: Option<String>,
	relay_totp: Option<String>,
) -> Result<String, String> {
	// Shared mode: only the machine-wide host lease holder registers (one host per PC).
	crate::shared_mode::lease::may_host()?;
	// Per-user mode: one host per Windows user across sessions (the same account signed in
	// twice must not register one identity twice).
	crate::user_host::may_host(&app)?;
	// Remote input permission (Linux /dev/uinput, macOS Accessibility): with unattended access
	// on, a toast now, so the person here can fix it before anyone connects (input_notice.rs;
	// once per process).
	crate::input_notice::host_started(&app);
	// Remove the virtual pads a killed Pulsar left behind (orphaned Duo HID devices, Duo /
	// USB/IP pads whose creating process is gone), once per process and off this thread
	// (SetupAPI + maybe `usbip`): a dead pad is otherwise picked over the session's new one.
	// Windows only (a no-op elsewhere); needs elevation (logged and skipped otherwise).
	{
		static PAD_CLEANUP: std::sync::Once = std::sync::Once::new();
		// Not for a Pulsar Split seat host: pads belong to the service there (contract §5).
		PAD_CLEANUP.call_once(|| {
			if crate::seat::active() {
				return;
			}
			let _ = std::thread::Builder::new()
				.name("pad-cleanup".into())
				.spawn(pulsar_core::input::pad_cleanup::startup);
		});
	}
	// Pre-warm ALL encoder probes off the hot path: the first QueryStreamCaps must
	// answer within the client's 2 s window, but a cold probe chain (one-frame ffmpeg
	// encodes per backend×codec + the gst pipelines) takes several seconds. Results
	// are cached per process, so this makes the first caps reply instant. (Verified
	// failure mode on the Pi: cold probes > 2 s → client timed out → auto codec fell
	// back to H.264 even though MPP HEVC was available.)
	{
		let ffmpeg = crate::process::ffmpeg_bin(&app);
		#[cfg(target_os = "linux")]
		let stream_cfg = state.stream_cfg.clone();
		#[cfg(not(target_os = "linux"))]
		let vaapi = state.stream_cfg.lock().unwrap().vaapi_device.clone();
		std::thread::spawn(move || {
			// Linux: settle the VA-API node first (probes the candidates on a multi-GPU box).
			#[cfg(target_os = "linux")]
			let vaapi = crate::process::settle_vaapi_node(&ffmpeg, &stream_cfg);
			let _ = crate::process::validated_encoders(&ffmpeg, &vaapi);
			#[cfg(target_os = "linux")]
			let _ = crate::process::validated_gst_encoders();
		});
	}

	let cfg = state.config.lock().unwrap().clone();
	// go_online is re-runnable (startup, manual retry, relay/network settings change).
	// Tear down any previous serve loop + node FIRST so we don't leak a stale node
	// (its UDP socket, relay heartbeat, serve task, LAN beacon) on every reconnect.
	// Aborting the serve loop drops its Arc<Node> clone; taking state.node drops ours,
	// so the old node reaches strong-count 0 and its recv_loop/heartbeat_loop exit.
	// Collect ALL live task handles before aborting so we can await them below.
	// Awaiting is necessary when cfg.node_port is pinned: abort() only SCHEDULES
	// cancellation; each aborted task holds a strong Arc<Node> clone (its Session +
	// SessionSender keep the node alive), and that Arc — together with its UDP
	// socket — is not dropped until the runtime actually polls the cancelled future
	// to completion. If we don't await, the only yield point before rebinding the
	// pinned port is `resolve_relay().await`, which returns synchronously (no poll
	// of the reactor) when the relay string is already a SocketAddr (IP literal,
	// e.g. 192.168.1.5:21116 — the normal LAN-relay case). On a current-thread or
	// busy executor the aborted tasks may not have run their drop yet, leaving the
	// old socket bound and the rebind failing with address-in-use.
	let mut teardown_handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
	if let Some(h) = state.serve_task.lock().unwrap().take() {
		h.abort();
		teardown_handles.push(h);
	}
	// Abort the independently-spawned per-session tasks too: each owns a strong
	// Arc<Node> (its Session + SessionSender), so without this they'd keep the old
	// node at strong-count > 0 — its UDP socket stays bound (a re-bind to a pinned
	// node_port would then fail address-in-use) and its relay heartbeat keeps
	// pinging the OLD relay.
	for h in state.session_tasks.lock().unwrap().drain(..) {
		h.abort();
		teardown_handles.push(h);
	}
	// Await all aborted tasks to completion — this ensures their Arc<Node> clones
	// (and thus the old UDP socket) are fully dropped BEFORE we rebind the port.
	// `abort()` + `await` resolves immediately with `Err(JoinError::cancelled())`;
	// we ignore that error. This is the only deterministic way to guarantee the
	// socket is free when cfg.node_port is pinned.
	for h in teardown_handles {
		let _ = h.await;
	}
	// Second drain — close the teardown-accept race (C20): after serve_task has
	// been awaited its final synchronous iteration (accept→spawn→push) has
	// completed, so any session handle pushed after the first drain is now
	// visible.  Abort + await those too so no orphan Arc<Node> (and its UDP
	// socket) escapes teardown.  Collect into a local Vec first so the
	// MutexGuard is dropped before the await points (the guard is !Send).
	let late_handles: Vec<_> = state.session_tasks.lock().unwrap().drain(..).collect();
	for h in late_handles {
		h.abort();
		let _ = h.await;
	}
	let _ = state.node.lock().unwrap().take();
	// The old node (and its port) is gone: clear the advertised port now, so a
	// go_online that fails below doesn't leave Home showing a copyable ip:port
	// that no longer accepts connections. The success path re-publishes the
	// real port further down.
	state
		.node_port
		.store(0, std::sync::atomic::Ordering::SeqCst);
	let _ = app.emit("node-port", 0u16);
	// A previous serve loop's sessions may not have torn down cleanly (independent
	// spawns survive the accept-loop abort) — never carry a stale sink-redirect over.
	handlers::reset_redirect_all();
	// Likewise clear any stranded same-host co-op pre-auth entries: a fresh serve loop has
	// no live sessions, so no device should remain pre-authorized from the prior loop.
	crate::auth::preauth::clear_all();
	// Crash-restore for the Sunshine-style sink redirect: a prior process that
	// redirected the default render endpoint to the virtual sink and died before its
	// guard dropped left the host on the sinkless sink (real speakers silent). Restore
	// the saved default from the on-disk marker (no-op for a clean previous exit).
	handlers::restore_stale_redirect();
	// Crash-restore for the Linux/macOS host-silent null-sink / output redirect: a
	// prior process that crashed/SIGKILL'd before the HostSilentGuard::drop ran left
	// PulseAudio (Linux) pointing at the `pulsar_silent` null sink as the default
	// (real speakers silent) or macOS pointing at a virtual output device. Restore the
	// saved default from the on-disk marker and (Linux) unload the stranded null sink.
	// No-op for a clean previous exit or on Windows (Windows uses restore_stale_redirect).
	handlers::restore_stale_host_silent();
	// Crash-restore for the endpoint-mute fallback (no-virtual-sink / no-null-sink
	// case): a prior process that fell back to endpoint-mute and died before the
	// session ended left the host output muted. Unmute iff our marker says we set it
	// (never touches a mute the user set independently). No-op for a clean exit.
	handlers::restore_stale_mute_fallback();
	// Relay selection. With the in-app relay toggled on (Settings → Network) we run one
	// ourselves and register against it on loopback — the configured address is ignored,
	// because a local relay has no address for the user to type. Starting it here (rather
	// than only from the toggle) also covers launch: the setting is persisted, so the
	// first go_online of the next run brings the relay back up before registering.
	let relay = if cfg.use_local_relay {
		let status = crate::local_relay::ensure_running(&app, 0).await?;
		let addr: SocketAddr = ([127, 0, 0, 1], status.port).into();
		tracing::info!(%addr, "go_online: using the in-app relay");
		addr
	} else {
		tracing::info!(relay = %cfg.relay, "go_online: resolving relay");
		resolve_relay(&cfg.relay)
			.await
			.ok_or_else(|| format!("{}: {}", crate::i18n::t("err.relayResolve"), cfg.relay))?
	};
	tracing::info!(%relay, "go_online: binding node + registering");
	let local: SocketAddr = "0.0.0.0:0".parse().unwrap();
	// Identity advertised on the network: the user's chosen device name, or — when
	// it's the generic default — the OS user's name, so relay-less peers are still
	// recognizable ("Jane Doe" instead of "Pulsar Device").
	let announce_name = crate::util::announce_name(&cfg.device_name);
	// Port policy: an explicitly configured port (Settings → Network) is binding — if it's
	// already taken, FAIL with a clear error instead of silently sliding to another
	// port (the user pinned it for a firewall rule / port-forward; a silent ephemeral
	// fallback made those rules quietly useless). Unset (0) = a RANDOM ephemeral port
	// every launch — the LAN beacon and the Home screen's "ip:port" always carry the
	// real port, so discovery/direct connects keep working.
	// A pinned port is used as-is. For the "random" default we re-prefer the port this run
	// already bound (see `AppState::sticky_port`) so repeated go_online calls don't keep
	// moving our address; 0 (a fresh ephemeral) only on the first bind of the process.
	let sticky = state.sticky_port.load(std::sync::atomic::Ordering::SeqCst);
	let want_port = if cfg.node_port != 0 {
		cfg.node_port
	} else {
		sticky
	};
	let preferred = SocketAddr::new(local.ip(), want_port);
	// Persisted per-user identity → the relay hands back the SAME 9-digit ID every
	// launch (stable device ID). Different OS users keep separate identity files.
	// Pulsar Split seat host: the identity from `secrets.load`, never a file.
	let identity = match crate::seat::identity() {
		Some(id) => id,
		None if crate::seat::active() => return Err("seat identity not loaded".into()),
		None => crate::shared_mode::load_identity(&identity_path(&app))?,
	};
	// Credentials for a relay with an auth policy (v4/v5). Normal case: we already hold an
	// ACCESS KEY for this relay from a previous authentication, so registration is silent.
	// The password and 2FA code are one-shot values typed into the connect-time prompt —
	// neither is ever persisted; the key the relay issues in return is (see below).
	let one_shot = |v: &Option<String>| {
		v.as_deref()
			.map(str::trim)
			.filter(|s| !s.is_empty())
			.map(str::to_string)
	};
	let relay_creds = pulsar_core::RelayCreds {
		key: cfg.relay_key_for(&cfg.relay).map(str::to_string),
		password: one_shot(&relay_password),
		totp: one_shot(&relay_totp),
	};
	let node = match Node::bind_with_identity_creds(
		preferred,
		relay,
		cfg.network_mode,
		announce_name.clone(),
		identity.clone(),
		relay_creds,
	)
	.await
	{
		Ok(n) => n,
		Err(e) if cfg.node_port != 0 => {
			return Err(format!(
				"{} ({}): {e}",
				crate::i18n::t("err.portInUse"),
				cfg.node_port
			));
		}
		// The remembered ephemeral port is a preference, not a promise: if something else
		// took it meanwhile, fall back to a fresh one rather than failing to go online.
		Err(_) if want_port != 0 => {
			tracing::info!(
				port = want_port,
				"remembered node port unavailable — taking a fresh one"
			);
			state
				.sticky_port
				.store(0, std::sync::atomic::Ordering::SeqCst);
			match Node::bind_with_identity_creds(
				SocketAddr::new(local.ip(), 0),
				relay,
				cfg.network_mode,
				announce_name.clone(),
				identity.clone(),
				pulsar_core::RelayCreds {
					key: cfg.relay_key_for(&cfg.relay).map(str::to_string),
					password: one_shot(&relay_password),
					totp: one_shot(&relay_totp),
				},
			)
			.await
			{
				Ok(n) => n,
				Err(e) => return Err(e.to_string()),
			}
		}
		Err(e) => return Err(e.to_string()),
	};

	// Settings → Network → router port mapping (NAT-PMP / UPnP), done on the first register().
	node.set_port_mapping(cfg.port_mapping);

	// Start LAN discovery BEFORE registering so it works even when the relay is
	// unreachable (offline mode): we announce ourselves (id-less) and find peers on
	// the local network regardless of relay state. Replaces any prior beacon.
	let node_port = node.local_addr().map(|a| a.port()).unwrap_or(0);
	// Remember it so the next go_online in this run re-binds the SAME port.
	if node_port != 0 {
		state
			.sticky_port
			.store(node_port, std::sync::atomic::Ordering::SeqCst);
	}
	// Surface the live port to the UI (Home shows "ip:port" for direct connects):
	// state for late mounts + an event for screens already up.
	state
		.node_port
		.store(node_port, std::sync::atomic::Ordering::SeqCst);
	let _ = app.emit("node-port", node_port);
	// Seat host: `config.apply.lan_discovery` may turn the beacon off.
	if !crate::seat::lan_discovery() {
		if let Some(d) = state.discovery.lock().unwrap().take() {
			d.set_paused(true);
		}
	}
	let discovery = if !crate::seat::lan_discovery() {
		None
	} else {
		// The beacon carries only a name the user chose (never the OS user's real name: it
		// is broadcast to the whole network) — see `util::beacon_name`.
		let beacon = crate::util::beacon_name(&cfg.device_name);
		match Discovery::start(beacon.clone(), node_port, node.public_key(), None).await {
			Ok(d) => {
				tracing::info!(port = node_port, name = %beacon, "LAN discovery beacon started");
				// Honor the current serve gate: a beacon (re)started while in gaming mode must
				// stay silent (don't advertise a pure client on the LAN), and so must an
				// unattended host (see `beacon_silent`).
				if beacon_silent(&app) {
					d.set_paused(true);
				}
				*state.discovery.lock().unwrap() = Some(d.clone());
				Some(d)
			}
			Err(e) => {
				tracing::warn!(%e, "LAN discovery failed to start");
				None
			}
		}
	};

	// Issue a fresh one-time password for this online session (unless unattended
	// access is on, in which case no password is required, or the one-time password is
	// switched off — Settings → Security; clients then use the connect password).
	let password = if cfg.otp_active() {
		pulsar_core::service::gen_password()
	} else {
		String::new()
	};
	*state.password.lock().unwrap() = password;

	// Host role: serve published games, start streams, and surface activity.
	let games = state.games.clone();
	let stream_cfg = state.stream_cfg.clone();
	// Read the live password per connection (so `new_password` takes effect).
	let password_store = state.password.clone();
	let pending = state.pending.clone();
	let next_req = state.next_req.clone();
	let incoming = state.incoming.clone();
	let host_out = state.host_out.clone();
	let active = state.active.clone();
	// Track every per-session task so a later `go_online` can abort them and release
	// the strong Arc<Node> they each hold (otherwise the old node never drops).
	let session_tasks = state.session_tasks.clone();
	#[cfg(target_os = "linux")]
	let restore_token = state.restore_token.clone();
	let serve_node = node.clone();
	let app_h = app.clone();
	// Our display name, pushed to every connecting client (PeerName decoration).
	let self_name = announce_name.clone();
	let serve_handle = tokio::spawn(async move {
		while let Some(session) = serve_node.next_incoming().await {
			let self_name = self_name.clone();
			let games = games.clone();
			let stream_cfg = stream_cfg.clone();
			// ffmpeg children for THIS session live here and are killed on teardown
			// below — never in a global pool, so a client's exit can't orphan them.
			let procs: Arc<Mutex<Vec<Child>>> = Arc::new(Mutex::new(Vec::new()));
			// Stream generation for THIS session's children — see `process::drain_procs`.
			let proc_epoch: crate::process::ProcEpoch =
				Arc::new(std::sync::atomic::AtomicU64::new(0));
			// Native capture handle for this session (Windows DXGI/WGC+NVENC, macOS
			// ScreenCaptureKit+VideoToolbox), when the native path is used instead of ffmpeg.
			// Stopped at the same drain sites as `procs`.
			#[cfg(any(windows, target_os = "macos"))]
			let native_slot: Arc<Mutex<Option<pulsar_capture::CaptureHandle>>> = Arc::new(Mutex::new(None));
			let password_store = password_store.clone();
			let pending = pending.clone();
			let next_req = next_req.clone();
			let incoming = incoming.clone();
			let host_out = host_out.clone();
			let active = active.clone();
			// PER-SESSION restore token (was a shared AppState clone): start each new
			// incoming connection with `None` so the Wayland ScreenCast picker prompts
			// on EVERY new connection (re-consent per remote viewer). The token the
			// portal returns is still reused WITHIN this session for re-streams
			// (resolution/codec/monitor changes) so those don't re-prompt. A PAIRED device's
			// monitor share is remembered across connections (`pairing::screen`).
			#[cfg(target_os = "linux")]
			let restore_token: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
			// Per-session too: which client request the portal picker was last answered for
			// and which monitor that pick streams (the repick decision, process.rs).
			#[cfg(target_os = "linux")]
			let wayland_pick: Arc<Mutex<crate::process::WaylandPick>> = Arc::new(Mutex::new(Default::default()));
			let app_h = app_h.clone();
			let peer = {
				let id = session.peer();
				if id.0 >= DeviceId::MIN {
					id.grouped()
				} else {
					// Direct (relay-less) connect has no relay id — key by the address.
					session
						.peer_addr()
						.await
						.map(|a| a.to_string())
						.unwrap_or_else(|| "direct".into())
				}
			};
			// This session's id: used so a same-peer reconnection that replaced our
			// `incoming`/`host_out` entries isn't evicted when THIS (older) session tears
			// down (both maps are keyed by `peer`, which collides across reconnects).
			let sid = session.id();
			// The peer's static X25519 public key — the no-MITM-safe identity the same-host
			// co-op pre-auth set is keyed on (NOT the spoofable relay id). Captured here while
			// the session is still owned; `None` only if the session state was already torn
			// down (then pre-auth simply doesn't apply and normal auth runs).
			let peer_pubkey = session.peer_pubkey().await;
			let session_handle = tokio::spawn(async move {
				let mut session = session;
				// The client's first message is its access request (password may be
				// empty). Auto-allow no-auth hosts or a correct password; otherwise
				// pop an attention-grabbing Allow/Deny window for the host user.
				// Bounded wait: a peer that establishes a session but never sends
				// Auth would otherwise pin this task (and its SessionState +
				// unbounded channel) forever — UDP gives no close.
				let provided = match tokio::time::timeout(
					std::time::Duration::from_secs(60),
					recv_auth(&mut session),
				)
				.await
				{
					Ok(Some(p)) => p,
					_ => return,
				};
				// The client's verified post-quantum identity (pairing binds it, see pairing.rs). Only
				// now: the session arrives before its upgrade, a client sends its first message after it.
				let peer_pq = session.peer_pq_key().await;
				// Gaming mode (pure client): the user put this device into a personality
				// where it may NOT be a host, so refuse every inbound connection right
				// here — before any Allow/Deny popup or password race — and tell the UI.
				// Registration with the relay stays alive (outbound connects still work);
				// only inbound serving is gated. Active sessions are kicked separately by
				// the UI when the mode is entered.
				if app_h
					.state::<AppState>()
					.hosting_disabled
					.load(std::sync::atomic::Ordering::Relaxed)
				{
					let _ = reject(&mut session).await;
					tracing::info!(%peer, "inbound refused — hosting disabled (gaming mode)");
					let _ = app_h.emit(
						"session",
						SessionEvent {
							kind: "rejected".into(),
							peer: peer.clone(),
							sid,
							detail: String::new(),
						},
					);
					return;
				}
				// Auth: a correct up-front password is accepted immediately. Otherwise
				// the host's Allow/Deny popup AND the client's password prompt appear
				// at the SAME time; accept on whichever lands first (so the host can
				// approve passwordlessly). Unattended hosts auto-allow. The persistent
				// connect password (Settings → Security) is accepted alongside the
				// one-time password; wrong attempts are rate-limited per peer, and a
				// locked-out peer is rejected up front WITHOUT an Allow/Deny popup
				// (otherwise repeated connects could spam attention-grabbing windows).
				//
				// Read unattended_access LIVE from the current config so a toggle in
				// Settings → Security takes effect immediately — without needing a
				// go_offline/go_online cycle.  go_online only set require_auth once at
				// startup; if the user disabled unattended access while online the
				// captured bool would be stale and new connections would still bypass
				// auth.  Symmetrically, enabling unattended access while online would
				// still demand a password until a reconnect.
				let (require_auth, access_changes) = {
					let st = app_h.state::<AppState>();
					let cfg = st.config.lock().unwrap();
					(!cfg.unattended_access, crate::access::changes(&cfg))
				};
				// If auth just became required but no OTP exists yet (because
				// unattended_access was ON when go_online ran, so we set the password
				// to ""), lazily generate one now and emit it so the Home screen can
				// display it.  This is idempotent: if another connection already
				// generated it, we find it non-empty and skip. Not while the one-time
				// password is switched off (Settings → Security): none is issued then.
				let otp_on = app_h.state::<AppState>().config.lock().unwrap().otp_active();
				if require_auth && otp_on {
					let mut pw_guard = password_store.lock().unwrap();
					if pw_guard.is_empty() {
						let fresh = pulsar_core::service::gen_password();
						*pw_guard = fresh.clone();
						drop(pw_guard);
						let _ = app_h.emit("session-password", fresh);
					}
				}
				// Same-host co-op pre-auth: if this DEVICE already has an authorized live
				// session, treat the new same-device session as pre-authorized — skip the
				// single-use OTP consume AND the Allow/Deny popup. Required because the OTP
				// rotates on consume, so a 2nd pane could never present a valid code. Keyed on
				// the no-MITM-safe pubkey (a relay can't substitute a peer behind an id).
				// Unattended hosts never reach here (require_auth=false → auto-allow below).
				let auth_began = std::time::Instant::now();
				// The host we asked to connect back (reverse direction) — we started it.
				let reverse_back = require_auth
					&& peer_pubkey.as_ref().is_some_and(|k| crate::auth::preauth::take_reverse(k, peer_pq.as_ref()));
				let preauthorized = require_auth
					&& (reverse_back
						|| peer_pubkey
							.as_ref()
							.is_some_and(|k| crate::auth::preauth::is_authorized(k, peer_pq.as_ref())));
				if reverse_back {
					tracing::info!(%peer, "reverse direction: the host we asked to connect back — skipping OTP + popup");
				} else if preauthorized {
					tracing::info!(%peer, "same-device session pre-authorized (existing authorized session) — skipping OTP + popup");
				}
				// Set to true only when the operator picks "Allow view-only" in the popup —
				// the session starts with control revoked (see the ConnInfo insert below).
				let mut approved_view_only = false;
				// The host USER clicked Allow (vs. a password / unattended let it in).
				let mut by_operator = false;
				// Paired device (Settings → Security → Paired devices): its static key is in the
				// trust store, so no password and no popup — the same no-MITM-safe pubkey identity
				// as the pre-auth above. 2FA still applies (see `pairing::needs_totp`).
				let paired = require_auth
					&& !preauthorized
					&& peer_pubkey.as_ref().is_some_and(|k| crate::pairing::is_paired(&app_h, k, peer_pq.as_ref()));
				// Whom wrong guesses count against: a device this host knows by its key, else
				// the peer label.
				let known = peer_pubkey.filter(|k| {
					paired || crate::pairing::is_known(&app_h, k) || crate::pairing::is_paired(&app_h, k, peer_pq.as_ref())
				});
				let src = crate::auth::throttle::Source::new(&peer, known.as_ref());
				// The password that let it in, and the connect password it was checked against.
				let mut proof: Option<crate::access::Proof> = None;
				let mut custom_pw = String::new();
				let gate = crate::pairing::gate(
					require_auth,
					preauthorized,
					paired,
					crate::auth::throttle::locked_out(&src).is_some(),
				);
				if gate == crate::pairing::Gate::Paired {
					tracing::info!(%peer, "paired device — skipping password + popup");
				}
				let approved = if gate == crate::pairing::Gate::Locked {
					tracing::warn!(%peer, "auth throttled: rejecting without prompt");
					false
				} else if gate == crate::pairing::Gate::Challenge {
					custom_pw = app_h
						.state::<crate::state::AppState>()
						.config
						.lock()
						.unwrap()
						.connect_password
						.clone();
					// Two credentials: the ONE-TIME password is single-use and rotates the
					// moment it lets a connection in; the persistent connect password
					// (Settings → Security) is reusable and never rotates. A wrong up-front
					// guess is counted (an attacker could send one and go silent), the empty
					// probe ("I have no password yet") is not.
					match crate::auth::check_password(&mut session, &app_h, provided, &src, &custom_pw).await {
						crate::auth::PwCheck::Accepted(p) => {
							proof = Some(p);
							true
						}
						crate::auth::PwCheck::Locked => {
							tracing::warn!(%peer, "auth throttled: rejecting without prompt");
							false
						}
						crate::auth::PwCheck::Wrong => {
							let _ = need_password(&mut session).await;
							let outcome = crate::auth::race_host_auth(
								&mut session,
								&app_h,
								&pending,
								&next_req,
								&peer,
								&src,
								&custom_pw,
								peer_pubkey.as_ref(),
							)
							.await;
							proof = outcome.proof;
							approved_view_only = outcome.view_only;
							by_operator = outcome.by_operator;
							outcome.approved
						}
					}
				} else {
					true
				};
				// Optional 2FA (Settings → Security): a connection a password or unattended
				// access let in must also send the authenticator code. One the host user
				// approved on the popup doesn't (a human already vouched for it), and a 2nd
				// pane of an already-authorized device is pre-authorized.
				let auth_via = match gate {
					crate::pairing::Gate::Open => crate::pairing::AuthVia::Unattended,
					crate::pairing::Gate::PreAuth => crate::pairing::AuthVia::PreAuth,
					crate::pairing::Gate::Paired => crate::pairing::AuthVia::Paired,
					_ if by_operator => crate::pairing::AuthVia::Operator,
					_ => crate::pairing::AuthVia::Password,
				};
				let (totp_secret, totp_changes) = {
					let st = app_h.state::<AppState>();
					let cfg = st.config.lock().unwrap();
					(cfg.totp_secret.clone(), crate::access::changes(&cfg))
				};
				// Not again right after this device's key sent a code.
				let device = peer_pubkey.map(|k| (k, peer_pq));
				// Since when this session rests on what its device did before (pre-auth, a recent
				// 2FA code) instead of proving it itself; checked again once it is listed. With the
				// count of `access::changes` then.
				let mut trusted_since =
					(gate == crate::pairing::Gate::PreAuth && !reverse_back).then_some((auth_began, access_changes));
				let totp_check = std::time::Instant::now();
				let totp = crate::pairing::asks_totp(auth_via, &totp_secret, device);
				if !totp && crate::pairing::needs_totp(auth_via, !totp_secret.is_empty()) {
					trusted_since = Some((totp_check, totp_changes));
				}
				// Its pairing was removed while it was connecting (it may have sat at the 2FA prompt).
				let revoked = || peer_pubkey.as_ref().is_some_and(|k| crate::pairing::revoked_since(k, auth_began));
				let approved = if approved && totp {
					crate::auth::host_totp(&mut session, &app_h, &totp_secret, &peer, &src, device, revoked).await
				} else {
					approved
				};
				// Refused here, before it hears that it is in. A removal later than this ends it once
				// it is listed (`pairing::end_if_revoked`).
				let approved = if approved && revoked() {
					// A code accepted at the same moment earns no grace either.
					if let Some(k) = &peer_pubkey {
						crate::auth::preauth::forget_recent(k);
					}
					tracing::info!(%peer, "the pairing was removed while this session was being let in");
					false
				} else {
					approved
				};
				// Without control from the start? See `control::Start`.
				let start = || {
					let s = control::Start {
						blocked: crate::pairing::is_blocked(&app_h, peer_pubkey.as_ref()),
						allowed_to_watch: approved_view_only,
						reverse_back,
						setting: app_h.state::<AppState>().config.lock().unwrap().start_view_only,
						via: auth_via,
						preauth_watches: peer_pubkey.is_some_and(|k| crate::auth::preauth::view_only(&k)),
						live_watches: peer_pubkey.is_some_and(|k| crate::state::watches_only(&active, &k)),
						preauth_blocked: peer_pubkey.is_some_and(|k| crate::auth::preauth::blocked(&k)),
						live_blocked: peer_pubkey.is_some_and(|k| crate::state::blocked_by_hand(&active, &k)),
					};
					(s.view_only(), s.by_hand())
				};
				let let_in = crate::access::LetIn {
					via: auth_via,
					proof,
					connect_password: custom_pw,
					totp_secret,
					inherited: trusted_since.map(|(_, changes)| changes),
				};
				// Same-host co-op: mark this DEVICE authorized so a subsequent same-pubkey
				// session (2nd pane) skips the OTP + popup. Only on password-gated hosts —
				// unattended (!require_auth) hosts auto-allow and don't need pre-auth. The
				// matching `preauth::remove` runs on this session's teardown (both paths).
				// Refused when the owner changed the access settings meanwhile and what let this
				// session in no longer counts.
				let approved = approved && {
					let (view_only, blocked) = start();
					let entered = crate::access::enter(&app_h.state::<AppState>().config, &let_in, || {
						if let Some(pk) = peer_pubkey.filter(|_| require_auth) {
							crate::auth::preauth::add(pk, peer_pq, sid, view_only, blocked);
						}
					});
					if !entered {
						tracing::info!(%peer, "the access settings changed while this session was being let in");
					}
					entered
				};
				if approved && auth_via == crate::pairing::AuthVia::Paired {
					if let Some(pk) = peer_pubkey.as_ref() {
						crate::pairing::touch(&app_h, pk, peer_pq.as_ref());
					}
				}
				if approved {
					crate::auth::throttle::clear(&src);
					// Every factor passed: this device keeps its own guess budget from now on.
					if let Some(k) = peer_pubkey.as_ref().filter(|_| proof == Some(crate::access::Proof::Fixed) || totp) {
						crate::pairing::note_known(&app_h, k);
					}
				}
				if !approved {
					let _ = reject(&mut session).await;
					tracing::info!(%peer, "connection rejected");
					let _ = app_h.emit(
						"session",
						SessionEvent {
							kind: "rejected".into(),
							peer: peer.clone(),
							sid,
							detail: String::new(),
						},
					);
					return;
				}
				let _ = accept(&mut session).await;
				tracing::info!(%peer, "incoming session connected");
				// An older Pulsar on the client skips the post-quantum upgrade: tell the host.
				if !session.is_pq().await {
					tracing::warn!(%peer, "incoming session is not post-quantum (older Pulsar)");
					crate::toast::not_pq(&app_h, crate::i18n::t("warn.notPqClient").replace("{peer}", &peer));
				}
				hosting_priority(true);
				let _ = app_h.emit(
					"session",
					SessionEvent {
						kind: "connected".into(),
						peer: peer.clone(),
						sid,
						detail: String::new(),
					},
				);
				// Connection time for the connections window.
				let since_ms = std::time::SystemTime::now()
					.duration_since(std::time::UNIX_EPOCH)
					.map(|d| d.as_millis() as u64)
					.unwrap_or(0);
				// stop channel: the receiver drives the tokio::select! below; the sender is
				// registered in `incoming` so the host UI can kick this peer at any time.
				let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

				// Side channels: a queue the host UI drains to push chat/clipboard back
				// to this client (registered by peer id in `host_out` so `host_send_*`
				// can find it).
				let (out_tx, out_rx) = tokio::sync::mpsc::channel::<DataMsg>(256);
				// A clone for on_stream to push the encode summary to the client.
				let stats_out = out_tx.clone();
				// A clone for the file-manager handler's replies (FsEntries / file stream).
				let fs_out = out_tx.clone();
				// A clone for the pairing handler's PairResult replies.
				let pair_out = out_tx.clone();
				// A clone the on_input gamepad path uses to forward the game's rumble back to
				// the client (one dedicated thread per emulated DS4 pad).
				let rumble_out = out_tx.clone();
				// A clone for the on_input "your input does not reach this host" notices.
				let input_out = out_tx.clone();

				// C9: Register this session at accept time (not deferred to the first
				// StartStream) so the host operator can always see and kick any
				// authenticated peer — including data-channel-only, scripted, or
				// malicious clients that never send StartStream.
				//
				// PHASE 1 (same-host co-op): the maps are keyed by SESSION id now, so a
				// new session from a peer that's ALREADY connected NO LONGER collides — it
				// always registers under its own sid. There is no stop_tx to clobber, so the
				// old "skip-if-peer-present shadow" (which existed only to avoid overwriting a
				// live session's `incoming[peer]` and tearing it down) is gone: two panes from
				// one client device now hold two independent sessions, neither evicting the
				// other. make_on_stream therefore never re-inserts `incoming` (it always
				// receives None for stop_tx); it only upgrades the `active` mode + re-inserts
				// `host_out[sid]` on the first StartStream.
				//
				// Mode defaults to Remote; make_on_stream upgrades it to Game/Remote and
				// OPENS the connections window on the first StartStream (the correct mode
				// is only known then). We do NOT open the window here at accept time: a
				// metadata-only connection — the mobile game-library fetch (auth +
				// request_games + Bye, never a StartStream) — would otherwise flash the
				// window open and shut on every fetch, though no real session forms. The
				// session is still REGISTERED here (active/incoming/host_out), so any peer
				// remains listed + kickable the moment the window is open for a real session.
				let stop_tx_opt: Option<oneshot::Sender<()>> = {
					// Read again: the host user may have changed it since the approval.
					let (view_only, blocked) = start();
					active.lock().unwrap().insert(
						sid,
						crate::state::ConnInfo {
							peer: peer.clone(),
							since_ms,
							// Unknown until StartStream; make_on_stream will overwrite.
							mode: crate::state::ConnMode::Remote,
							view_only,
							blocked,
							peer_key: peer_pubkey,
							cursor_label: true,
						},
					);
					incoming
						.lock()
						.unwrap()
						.insert(sid, (peer.clone(), stop_tx));
					host_out
						.lock()
						.unwrap()
						.insert(sid, (peer.clone(), out_tx.clone()));
					// Voice calls: say we take them (repeated until the client answers).
					crate::call::session_up(&app_h, crate::call::CallKey::Host(sid));
					// Wake-on-LAN: this (approved, so trusted) client may wake this PC later.
					if let Some(w) = crate::wol::host_wake_info() {
						let _ = out_tx.try_send(w);
					}
					None
				};

				// Its pairing was revoked while it was still connecting: end it like the live ones.
				crate::pairing::end_if_revoked(&app_h, peer_pubkey.as_ref(), auth_began);
				// The same when the host user disconnected the device while this session was being let
				// in on its earlier authentication.
				if let (Some(k), Some((at, _))) = (&peer_pubkey, trusted_since) {
					if crate::auth::preauth::forgotten_since(k, at) {
						tracing::info!(%peer, "device was disconnected meanwhile: ending its new session");
						crate::auth::disconnect(&active, &incoming, sid);
					}
				}
				// The host user blocked the device between the look above and the listing.
				if let (Some(k), (_, true)) = (&peer_pubkey, start()) {
					crate::state::set_control(&active, k, false);
				}
				crate::pairing::session_listed(&app_h, peer_pubkey.as_ref());

				// Media-over-session: a send-only session handle for the RTP forwarder
				// tasks (they transmit concurrently with the serve loop's recv), and the
				// NACK channel slot the active video forwarder registers itself into.
				let media_tx = session.sender();
				// DualSense passthrough: virtual wired DualSense per client slot (ds5/host.rs).
				let ds5_host = crate::ds5::host::Ds5Host::new(out_tx.clone(), media_tx.clone(), format!("{peer:?}"));
				let nack_slot: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Vec<u16>>>>> =
					Arc::new(Mutex::new(None));
				// The running RTP forwarder tasks for this session's CURRENT stream; a
				// re-stream aborts + replaces them (same lifecycle as `procs`).
				let fwd_slot: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> =
					Arc::new(Mutex::new(Vec::new()));
				// FEC parity ratio for the video forwarder in ‰ (0 = no parity): sized from the
				// loss the client reports in its stats (adaptive streaming Phase 2.1 / 2.4), read
				// live by the forwarder — Reed-Solomon per frame for clients that decode it
				// (`StreamReq::fec_rs`), XOR groups of `1/ratio` for XOR-only clients.
				// A session that crosses the internet (relay, or direct to a non-LAN address)
				// starts WITH parity (`fec_policy::FecPolicy`): its first losses would otherwise
				// cost a keyframe before the first stats window could turn parity on. The policy
				// re-judges the path from the client's RTT each window (relay → direct LAN
				// upgrade, overlay VPNs with private addresses).
				let fec_policy = {
					let relayed = !matches!(session.live_transport().await, pulsar_core::Transport::Direct);
					let peer_ip = session.peer_addr().await.map(|a| a.ip());
					pulsar_core::adapt::fec_policy::FecPolicy::new(pulsar_core::adapt::fec_policy::starts_on_wan(relayed, peer_ip))
				};
				let fec_n: Arc<std::sync::atomic::AtomicU16> =
					Arc::new(std::sync::atomic::AtomicU16::new(pulsar_core::adapt::fec_policy::ratio_milli(fec_policy.ratio())));
				// What the video forwarder put on the wire (first copies / parity / NACK
				// retransmits): logged per client stats window, and the packet count the
				// pre-repair loss is rebuilt from.
				let media_sent: Arc<pulsar_core::service::media::MediaSendStats> = Arc::new(Default::default());
				// The client's pre-repair loss per stats window for the video forwarder's pacer (see
				// pulsar_core::adapt::pacer::Pacer::on_loss_window): high 32 bits = window counter, low 32 = loss in ‰.
				let pace_loss: Arc<std::sync::atomic::AtomicU64> = Arc::new(std::sync::atomic::AtomicU64::new(0));

				// Per-session: hold the screen capture so it can be stopped when this
				// client disconnects. (Input injection is via uinput in `on_input`.)
				#[cfg(target_os = "linux")]
				let cap_slot: Arc<Mutex<Option<pulsar_core::capture::WaylandCapture>>> =
					Arc::new(Mutex::new(None));
				// The in-process libav encode for X11 hosts (adaptive streaming decision 1):
				// bitrate + recovery apply live, keyframes are forced on request — no restart.
				#[cfg(target_os = "linux")]
				let libav_slot: Arc<Mutex<Option<libav::LibavHost>>> = Arc::new(Mutex::new(None));
				// Generation guard for the async portal-capture task: capture::start can
				// sit in the portal dialog for seconds, racing teardown and overlapping
				// re-streams. Every (re-)stream bumps + captures it, teardown bumps it,
				// and a task whose generation went stale STOPS its fresh capture instead
				// of storing it into a dead/superseded session (orphaned portal cast).
				#[cfg(target_os = "linux")]
				let cap_gen: Arc<std::sync::atomic::AtomicU64> = Arc::new(std::sync::atomic::AtomicU64::new(0));
				// Records the latest StreamReq so the host-side display-mode watcher can
				// re-issue it to restart capture at the new geometry.  On Windows this is
				// populated only when the ffmpeg fallback path is active (native_started=false);
				// native DXGI sessions self-heal via ACCESS_LOST in pulsar-capture.
				let last_req_store: Arc<Mutex<Option<StreamReq>>> = Arc::new(Mutex::new(None));
				// Per-session screen-adaptation state (Parsec-style): when a StreamReq carries
				// `adapt: Some((paneW,paneH))` the on_stream handler switches the captured monitor
				// to the best-fit mode and stores the original here; the SessionCleanupGuard reverts
				// it on teardown (normal end AND abort()). Shared by Arc between the two so the
				// handler applies and the guard restores. Windows-only effect (no-op stubs else).
				let adapt_state: Arc<Mutex<crate::display_mode::AdaptState>> =
					Arc::new(Mutex::new(crate::display_mode::AdaptState::default()));
				// Producer half of the re-stream channel feeding `serve_with`'s restream branch:
				// when the HOST's own display mode changes mid-session the watcher re-sends the
				// last StreamReq so capture restarts at the new geometry (ffmpeg/Wayland/gdigrab
				// have no DXGI ACCESS_LOST signal).  On Windows this only fires for ffmpeg-path
				// sessions because on_stream only populates last_req_store when native_started=false.
				let (restream_tx, restream_rx) = tokio::sync::mpsc::channel::<StreamReq>(4);
				// Also handed to on_nack: on the ffmpeg fallback path (no live CaptureHandle to force
				// an IDR on) a client keyframe-request — MediaNack([0]) — re-issues the last StreamReq
				// here so capture restarts with a fresh IDR (see on_nack below for the gating).
				let nack_restream_tx = restream_tx.clone();
				let control_restream_tx = restream_tx.clone();
				// Set right before the HOST's own watchers re-issue the stored request (display
				// mode / streamed window changed, a keyframe-by-restart, a dead in-process engine):
				// that request is identical to the running one on purpose, and must restart capture
				// in full — no "nothing changed" fast path / bitrate absorb (CLI or in-process
				// libav) may swallow it, or capture keeps its old geometry / never gets its IDR.
				// Every OS. (Windows' `force_restart` below is failover.rs's own, with NVENC-stall
				// meaning: it also retires NVENC.)
				let host_restart = Arc::new(std::sync::atomic::AtomicBool::new(false));
				// And to failover.rs: the stream handler's own restarts when the native NVENC path
				// stalls on a driver that stopped answering, and when NVENC is back.
				// `nvenc_told`: whether the caps this client was sent listed NVENC (true until it
				// asks) — a stream is never moved onto an encoder family its client was not told.
				#[cfg(windows)]
				let nvenc_told = Arc::new(std::sync::atomic::AtomicBool::new(true));
				#[cfg(windows)]
				let force_restart =
					failover::register(sid, restream_tx.clone(), last_req_store.clone(), nvenc_told.clone());
				// Per-window capture off Windows: x11grab keeps the size it opened with and a
				// ScreenCaptureKit stream scales the window into its old frame, so when the
				// streamed window settles at a new size — or is closed — re-issue the window
				// stream's request once, as a host-ordered restart (`host_restart`: no live fast
				// path in on_stream may absorb it as unchanged; the restart re-reads the size, or
				// streams the screen when the window is gone). The request comes from
				// `window_src` (recorded when the window source started, native or ffmpeg), not
				// from `last_req_store`: that one is empty while a native capture runs (the macOS
				// SCK window -> VideoToolbox path). Inert while no window is streamed. Exits with
				// the session. Untested on Linux X11 / macOS hardware.
				#[cfg(not(windows))]
				{
					let restream_tx = restream_tx.clone();
					let host_restart = host_restart.clone();
					tokio::spawn(async move {
						let mut debounce = window_src::Debounce::default();
						loop {
							tokio::time::sleep(std::time::Duration::from_secs(1)).await;
							if restream_tx.is_closed() {
								break;
							}
							let seen = tokio::task::spawn_blocking(move || window_src::check(sid))
								.await
								.ok()
								.flatten();
							let Some(change) = debounce.feed(seen) else { continue };
							let Some(req) = window_src::restart_request(sid) else { continue };
							tracing::info!(sid, ?change, "streamed window changed -> restarting capture");
							// Don't fire again before the restart registers the window anew.
							window_src::ended(sid);
							// The request is unchanged: without the flag a live fast path (native
							// encoder, libav) or the ffmpeg bitrate-step absorb would swallow it.
							if let Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) =
								send_host_restart(&restream_tx, &host_restart, req)
							{
								break;
							}
						}
					});
				}
				// Linux X11: the in-process libav encode ended on its own (not stopped by a
				// restream/teardown, which take it out of the slot first) — e.g. the VA-API / QSV
				// runtime guard gave up on an encoder that stopped producing packets, or a bitrate
				// re-open failed twice. Re-issue the stored request at once (marked as a host
				// restart) so a fresh engine — or the ffmpeg CLI, once the guard turned the
				// in-process hardware path off — takes over instead of the video staying frozen
				// until the client's next request.
				#[cfg(target_os = "linux")]
				{
					let last_req_store = last_req_store.clone();
					let restream_tx = restream_tx.clone();
					let host_restart = host_restart.clone();
					let libav_slot = libav_slot.clone();
					tokio::spawn(async move {
						loop {
							tokio::time::sleep(std::time::Duration::from_millis(500)).await;
							if restream_tx.is_closed() {
								break;
							}
							let dead = libav_slot.lock().unwrap().as_ref().is_some_and(|e| !e.is_alive());
							if !dead {
								continue;
							}
							let Some(req) = last_req_store.lock().unwrap().clone() else { continue };
							tracing::warn!(sid, "in-process encode ended on its own -> restarting the stream");
							match send_host_restart(&restream_tx, &host_restart, req) {
								// Give the restart time to replace the dead engine.
								Ok(_) => tokio::time::sleep(std::time::Duration::from_secs(2)).await,
								Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
								Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break,
							}
						}
					});
				}
				// Poll the host's own display geometry; on a STABLE change to the streamed
				// display's size, re-issue the stored StreamReq once so capture rebuilds at the
				// new size. Inert when nothing has streamed yet (no stored req) and on platforms
				// where `host_displays()` is empty (Wayland w/o Mutter, macOS) — there it just
				// loops without ever firing. Exits when the channel closes (session teardown).
				let mode_watcher = {
					let last_req_store = last_req_store.clone();
					let host_restart = host_restart.clone();
					tokio::spawn(async move {
						// Baseline size of the currently-streamed display; re-baselined on a monitor
						// switch. `None` until the first stream request establishes a display_idx.
						let mut baseline: Option<(u32, (u32, u32))> = None;
						loop {
							tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
							// Stop once the consumer (serve_with) dropped its receiver.
							if restream_tx.is_closed() {
								break;
							}
							let Some(req) = last_req_store.lock().unwrap().clone() else {
								// Nothing has streamed yet — keep waiting for the first request.
								continue;
							};
							let idx = req.display_idx;
							// host_displays() may shell out (xrandr / gdbus), so keep it off the runtime.
							let size = tokio::task::spawn_blocking(move || {
								crate::process::host_displays()
									.into_iter()
									.find(|d| d.idx == idx)
									.map(|d| (d.width, d.height))
							})
							.await
							.ok()
							.flatten();
							let Some(size) = size else {
								continue; // display not enumerable (empty list / disconnected) — skip
							};
							match baseline {
								// First observation, or the streamed monitor changed: (re-)baseline,
								// don't fire (a monitor switch already restarts capture on its own).
								None => baseline = Some((idx, size)),
								Some((bidx, _)) if bidx != idx => baseline = Some((idx, size)),
								Some((_, bsize)) if bsize != size => {
									// Confirm the new size is STABLE across one more poll before acting,
									// so we don't restart mid-transition (some drivers report an
									// intermediate mode while applying a change).
									tokio::time::sleep(std::time::Duration::from_millis(700)).await;
									let confirm = tokio::task::spawn_blocking(move || {
										crate::process::host_displays()
											.into_iter()
											.find(|d| d.idx == idx)
											.map(|d| (d.width, d.height))
									})
									.await
									.ok()
									.flatten();
									if confirm == Some(size) {
										// Re-read the freshest StreamReq AFTER the confirm sleep so
										// we don't clobber a client request that arrived during those
										// 700 ms (e.g. monitor switch, codec change, resolution pick).
										let fresh_req = last_req_store.lock().unwrap().clone();
										let Some(fresh_req) = fresh_req else {
											// Session was torn down during the sleep — nothing to do.
											continue;
										};
										// If the client switched to a different display during the
										// confirm window, skip this watcher-triggered restream
										// entirely: the client's own StartStream already restarted
										// capture on the new monitor; firing again with the old idx
										// would override that switch.
										if fresh_req.display_idx != idx {
											// The client switched to a different display during the
											// confirm window. Clear the baseline so the next poll
											// does a clean first-observation re-baseline for the new
											// monitor (B). Using `size` here would be wrong: `size`
											// was measured for the OLD monitor A, not B, so
											// `(B_idx, A_size)` would cause a spurious bsize!=size
											// mismatch on the very next poll and trigger a needless
											// capture restart.
											baseline = None;
											continue;
										}
										tracing::info!(
											display_idx = idx,
											w = size.0,
											h = size.1,
											"host display mode changed -> restarting capture"
										);
										// Channel full (a prior restart still in flight) → skip
										// this send but keep looping; next poll re-detects delta.
										// Closed → session torn down; exit the watcher.
										match send_host_restart(&restream_tx, &host_restart, fresh_req) {
											Ok(_) => {
												baseline = Some((idx, size));
											}
											Err(tokio::sync::mpsc::error::TrySendError::Full(
												_,
											)) => {
												// Don't update baseline — next poll must still see the delta.
											}
											Err(
												tokio::sync::mpsc::error::TrySendError::Closed(_),
											) => {
												break;
											}
										}
									}
								}
								_ => {}
							}
						}
					})
				};
				// The monitor (`display_idx`) the current stream is capturing, so the input path
				// can map an absolute (webview) pointer onto the streamed screen instead of always
				// the primary. `on_stream` publishes the selected idx here; `on_input` reads it.
				// Windows (the native multi-monitor absolute-pointer mapping) and macOS (the
				// avfoundation `Capture screen N` monitor → its CGDirectDisplayID bounds).
				#[cfg(any(windows, target_os = "macos"))]
				let cur_display: Arc<std::sync::atomic::AtomicU32> =
					Arc::new(std::sync::atomic::AtomicU32::new(0));
				// On the native (DXGI+NVENC) path the input closure reads the capture thread's OWN
				// current_output Arc instead of cur_display. cur_display is set synchronously at
				// switch-request time (before the thread rebuilds), so it reflects the OLD monitor
				// for the entire rebuild window — causing absolute pointer events to land on the
				// wrong screen after a one-shot monitor switch (C4). The capture thread writes its
				// current_output atom only AFTER each successful build (including reverts), so
				// reading from it gives the monitor the thread is ACTUALLY streaming, never the
				// optimistically-requested one. native_out_arc is Some while a CaptureHandle is
				// active and None otherwise (ffmpeg path / session teardown). Windows-only.
				#[cfg(windows)]
				let native_out_arc: Arc<Mutex<Option<Arc<std::sync::atomic::AtomicU32>>>> =
					Arc::new(Mutex::new(None));
				// Monotonic build-generation counter from the CaptureHandle (C8): the capture
				// thread bumps this after EVERY successful build, including same-index resolution-
				// change rebuilds. The input closure re-resolves display_rect()/set_monitor()
				// whenever this advances — catching host resolution changes that leave the monitor
				// index unchanged but shift the virtual-desktop geometry. Windows-only.
				#[cfg(windows)]
				let native_gen_arc: Arc<Mutex<Option<Arc<std::sync::atomic::AtomicU32>>>> =
					Arc::new(Mutex::new(None));

				// Per-window (WGC) capture target discovered when THIS session launched a game in
				// game mode (Phase 2b co-op): `on_launch` spawns a resolver that polls the launched
				// app's PID for its top-level window and stores the HWND (as i64) here; `make_on_stream`
				// reads it and, when set, builds a per-window WGC CaptureConfig instead of duplicating
				// the whole monitor — so two same-host panes can each launch+capture their OWN game on
				// one monitor. `None` until a launch resolves a window (or the launch had none, e.g.
				// the Desktop entry), in which case the stream takes the normal display path.
				let launched_hwnd: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
				// The HWND the CURRENT stream is ACTUALLY per-window (WGC) capturing, published by
				// `make_on_stream` (Bug 0). `launched_hwnd` only records the resolver's discovered
				// window; the stream may still fall back to WHOLE-MONITOR capture (no NVENC /
				// 4:4:4 / PULSAR_FFMPEG_CAPTURE / a capture-start error), in which case the video
				// shows the monitor, not the window. `on_input` must gate its per-window PostMessage
				// routing on THIS (the confirmed capture target) — NOT on `launched_hwnd` — so kb/
				// mouse never diverts into a window the client can't even see. Set to the target only
				// when the native WGC path started with that window; cleared to `None` on every other
				// path. The id is per OS: HWND (Windows, WGC), X11 XID (Linux), CGWindowID (macOS);
				// `WindowInput` exists on all three. Only the Windows capture path publishes a
				// window today; Linux/macOS stay `None` (global injector) until their per-window
				// capture sets it (see make_on_stream).
				let win_capture_hwnd: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
				let provider = {
					let games = games.clone();
					let ffmpeg = crate::process::ffmpeg_bin(&app_h);
					move || {
						games
							.lock()
							.unwrap()
							.iter()
							.map(|h| {
								// The built-in Desktop card shows a FRESH live thumbnail of the
								// host's screen ("what you'd stream now"); every other game uses
								// its configured cover image (if any).
								let image = if h.id == "desktop" {
									crate::process::desktop_thumb_data_url(&ffmpeg)
										.unwrap_or_default()
								} else {
									h.image.clone()
								};
								GameInfo {
									id: h.id.clone(),
									title: h.title.clone(),
									kind: h.kind.clone(),
									image,
								}
							})
							.collect::<Vec<_>>()
					}
				};
				// Files, the clipboard, launching, the role swap and pairing without a popup need
				// control, like input does.
				let allowed = {
					let active = active.clone();
					move || crate::state::has_control(&active, sid)
				};
				let on_launch = {
					let allowed = allowed.clone();
					let games = games.clone();
					let app_h = app_h.clone();
					let peer = peer.clone();
					let launched_hwnd = launched_hwnd.clone();
					move |id: String| {
						if !allowed() {
							tracing::info!(%peer, "launch refused — this client has no control");
							return;
						}
						// Match by id first, then tolerantly by title (case-insensitive) so a
						// CLI `--app <name>` works. An unmatched app (incl. "Desktop"/"Desktop")
						// launches nothing — the host still streams the whole desktop.
						let found = {
							let g = games.lock().unwrap();
							g.iter()
								.find(|h| h.id == id)
								.or_else(|| {
									g.iter().find(|h| h.title.eq_ignore_ascii_case(id.trim()))
								})
								.cloned()
						};
						if let Some(g) = found {
							let _ = app_h.emit(
								"session",
								SessionEvent {
									kind: "launch".into(),
									peer: peer.clone(),
									sid,
									detail: g.title.clone(),
								},
							);
							// Launch the app and capture its PID. In GAME mode, resolve its top-level
							// window off-thread (games create windows async / launchers re-parent) and
							// stash the HWND so this session's next StartStream WGC-captures that window
							// instead of the whole monitor — per-app co-op capture (Phase 2b). The
							// resolver is best-effort + bounded (~10 s); on no-window it leaves the slot
							// None and the stream falls back to the display path. Reset the slot before
							// each launch so a re-launch (or a launch after a prior game closed) can't
							// capture a stale window. The Desktop entry launches nothing (pid None) →
							// slot stays None → whole-desktop capture, unchanged.
							*launched_hwnd.lock().unwrap() = None;
							// Same-host co-op: a copy of this game already runs for another pane
							// → start this one isolated (renamed single-instance locks, own input,
							// optionally its own profile). Falls back to the normal launch.
							let coop_on = app_h.state::<AppState>().config.lock().unwrap().coop_isolation;
							let isolated = if coop_on && crate::coop::running_copies(&g.id) > 0 {
								crate::process::spawn_shell(&g.cmd_start);
								crate::coop::launch_isolated(&g)
							} else {
								None
							};
							let launched = isolated.or_else(|| launch_host_game(&g));
							if let Some(pid) = launched {
								crate::coop::note_launch(&g.id, pid);
							}
							if let Some(pid) = launched {
								let slot = launched_hwnd.clone();
								std::thread::spawn(move || {
									if let Some(hwnd) = crate::process::resolve_launched_window(pid)
									{
										*slot.lock().unwrap() = Some(hwnd);
									}
								});
							}
						}
					}
				};
				let on_stream = make_on_stream(
					stream_cfg.clone(),
					procs.clone(),
					proc_epoch.clone(),
					active.clone(),
					incoming.clone(),
					host_out.clone(),
					stop_tx_opt,
					out_tx,
					since_ms,
					sid,
					self_name.clone(),
					#[cfg(any(windows, target_os = "macos"))]
					native_slot.clone(),
					#[cfg(any(windows, target_os = "macos"))]
					cur_display.clone(),
					#[cfg(windows)]
					native_out_arc.clone(),
					#[cfg(windows)]
					native_gen_arc.clone(),
					win_capture_hwnd.clone(),
					launched_hwnd.clone(),
					stats_out.clone(),
					app_h.clone(),
					peer.clone(),
					media_tx.clone(),
					nack_slot.clone(),
					fwd_slot.clone(),
					fec_n.clone(),
					pace_loss.clone(),
					media_sent.clone(),
					#[cfg(target_os = "linux")]
					restore_token.clone(),
					#[cfg(target_os = "linux")]
					wayland_pick.clone(),
					#[cfg(target_os = "linux")]
					peer_pubkey.map(|k| (k, peer_pq)),
					#[cfg(target_os = "linux")]
					cap_slot.clone(),
					#[cfg(target_os = "linux")]
					libav_slot.clone(),
					#[cfg(target_os = "linux")]
					cap_gen.clone(),
					last_req_store.clone(),
					host_restart.clone(),
					nack_restream_tx.clone(),
					#[cfg(windows)]
					force_restart.clone(),
					#[cfg(windows)]
					nvenc_told.clone(),
					adapt_state.clone(),
				);
				// Route the client's input: controllers into a virtual gamepad, and
				// mouse/keyboard into a uinput desktop injector — both created lazily.
				let on_input = {
					let ds5_host = ds5_host.clone();
					// One virtual pad per player slot (0-based). The legacy `Gamepad` variant
					// maps to slot 0; `GamepadSlot`/`GamepadDisconnect` address slots directly.
					// Pads are created lazily on the first frame for a slot and dropped on
					// disconnect so the host releases the emulated device (ViGEm/uinput).
					let mut pads: std::collections::HashMap<
						u8,
						(ResolvedTarget, Box<dyn VirtualGamepad>),
					> = std::collections::HashMap::new();
					// Opened on the first event that needs it; a failed open is retried at most
					// every 5 s (input_notice::SessionNotice::open_due), so a permission fixed
					// mid-session (the uinput rule) heals this session too.
					let mut desktop: Option<sysinput::HostInput> = None;
					// PHASE 3B (same-host co-op): per-WINDOW input target. When THIS session captures
					// a specific window (a launched game / picked app — Phase 2b stashed its HWND in
					// `launched_hwnd`), its kb/mouse is delivered to THAT window's message pump via
					// `WindowInput` (PostMessage) instead of the OS-global `SendInput` desktop cursor —
					// so two co-op panes on one host don't fight over the single system focus. The HWND
					// resolves asynchronously after launch, so we (re)build the injector lazily when the
					// stashed target changes. `None` HWND (display capture / Desktop entry / unresolved)
					// keeps the global `DesktopInput` path, unchanged. HONEST CEILING: PostMessage reaches
					// Win32 message-pump apps only, NOT DirectInput/RawInput/GetAsyncKeyState games — see
					// `pulsar_core::input::WindowInput` docs; those need OS multiseat (out of scope).
					// Gate per-window routing on the CONFIRMED capture target (Bug 0): the HWND the
					// current stream is actually WGC-capturing, published by make_on_stream. Reading
					// `launched_hwnd` directly here routed kb/mouse into the window even when the stream
					// fell back to whole-monitor capture (non-NVENC host / 4:4:4 / capture error) —
					// clicks remapped onto an invisible window while the video showed the monitor.
					// Linux (X11 SendEvent/XTest) and macOS (CGEventPostToPid) have the same
					// `WindowInput` API; each backend documents its own ceiling.
					let win_capture_hwnd_in = win_capture_hwnd.clone();
					let mut window_input: Option<pulsar_core::input::WindowInput> = None;
					// The window id currently bound to `window_input` (so we only rebuild when it changes).
					let mut bound_hwnd: Option<i64> = None;
					// Keys whose DOWN went through the global desktop injector while the captured
					// window was in front (see `WindowInput::in_front`): their UP takes the same path
					// even if the focus moved meanwhile, or the key would stay latched.
					let mut desk_keys: std::collections::HashSet<u32> = std::collections::HashSet::new();
					// Same-host co-op isolation (opt-in): when another pane plays a second instance
					// of the game THIS session captures, its controllers/keyboard/mouse go to this
					// instance only, through the injected ProtoInput component (see coop.rs).
					#[cfg(windows)]
					let mut coop = crate::coop::SessionRouter::new(sid);
					#[cfg(windows)]
					let coop_app = app_h.clone();
					// Virtual pads the host can't create are reported (create_pad_or_tell).
					let pad_app = app_h.clone();
					let mut pad_told = false;
					// Last plain-gamepad (Xbox/DS4) frame per slot. A slot the client forwards as a
					// plain pad must not get a virtual DualSense too: when the client leaves the
					// DualSense passthrough (emulation switched to Xbox), the passthrough thread's
					// last released `Ds5Input` can arrive after its `GamepadDisconnect` and used to
					// plug the DualSense back in — the game then saw both pads and rumbled the
					// wrong one (Forza, 2026-12-21).
					let mut plain_seen: std::collections::HashMap<u8, std::time::Instant> =
						std::collections::HashMap::new();
					// Input that cannot reach this desktop is reported (input_notice.rs).
					let mut input_notice = crate::input_notice::SessionNotice::new(input_out, app_h.clone());
					// Which monitor's geometry is currently applied to the desktop injector, so we
					// only re-resolve the virtual-desktop rect when the streamed monitor changes.
					// `u32::MAX` = "none applied yet" (forces the first resolve).
					#[cfg(any(windows, target_os = "macos"))]
					let cur_display = cur_display.clone();
					// macOS: the streamed monitor index last applied to the injector.
					#[cfg(target_os = "macos")]
					let mut applied_mac_display: u32 = u32::MAX;
					// ... and the display-change generation / time it was resolved at: an unplug
					// or rearrangement can keep the index but move it to another display.
					#[cfg(target_os = "macos")]
					let mut applied_mac_gen: u64 = u64::MAX;
					#[cfg(target_os = "macos")]
					let mut applied_mac_at = std::time::Instant::now();
					#[cfg(windows)]
					let native_out_arc = native_out_arc.clone();
					#[cfg(windows)]
					let native_gen_arc = native_gen_arc.clone();
					#[cfg(windows)]
					let mut applied_display: u32 = u32::MAX;
					// Last build-generation we resolved geometry for. Starts at u32::MAX so
					// the first event always resolves. On a same-index resolution change the
					// capture thread bumps the generation without changing the index — this
					// sentinel ensures we detect that and re-call display_rect/set_monitor (C8).
					#[cfg(windows)]
					let mut applied_gen: u32 = u32::MAX;
					// Display-topology generation (display_watch: WM_DISPLAYCHANGE) the geometry was
					// resolved at. A primary change or a mode change on ANOTHER monitor moves the
					// streamed monitor in the virtual desktop (and the virtual desktop's extent, which
					// the absolute SendInput mapping scales by) without a capture rebuild — the
					// cached rect then put the pointer off-screen (2026-11-21: cursor gone, no motion).
					#[cfg(windows)]
					let mut applied_topo: u64 = u64::MAX;
					// "Sadece izleme" gate: read per-event (cheap map lookup) so the
					// Connections-window toggle takes effect mid-session, sid-guarded
					// against a same-peer reconnection's newer entry.
					let view_active = active.clone();
					// Tracks the view-only state we last saw so we can detect the
					// FALSE->TRUE edge and flush any input held at the instant control was
					// revoked: the gate below then drops the matching key-up/button-up, so
					// without this a held Shift/Ctrl or mouse button (drag-select) stays
					// stuck on the host until teardown.
					let mut was_view_only = false;
					// Wayland: the portal capture knows where the streamed monitor sits in the
					// output layout; absolute moves are confined to it (see DesktopInput::set_region).
					#[cfg(target_os = "linux")]
					let input_cap = cap_slot.clone();
					// Input is injected WITHOUT any pointer rotation. The host video is always presented
					// UPRIGHT (the native capture bakes the display rotation into the frame, or a rotated
					// ffmpeg stream is un-rotated by the client), and Windows SendInput addresses the same
					// logical desktop coordinate space the upright video shows — coords inject as-is.
					// (Rotating here would DOUBLE-correct vs the baked-upright video → 180°-mirrored clicks.)
					// The pen as last injected for this session: in contact (tip down). The
					// takeover gate lets only real lift edges of a pen that was down through.
					let mut pen_down = false;
					// Touchpad gestures (3 / 4 fingers): the host user's own action for each,
					// read from this host's settings per gesture (pulsar-core `input::gesture`).
					let mut gestures = pulsar_core::input::gesture::HostGestures::new();
					// The client's pointer is relative (captured / locked: a native-renderer game
					// client, or host pointer lock) — the last pointer motion it sent was relative.
					// With a game session it picks whole-notch wheel output on Windows.
					#[cfg(windows)]
					let mut rel_pointer = false;
					move |ev: InputEvent| {
						// View-only: drop EVERY input event for this session (gamepad too)
						// while the host user has control revoked.
						let (view_only, remote_mode) = view_active
							.lock()
							.unwrap()
							.get(&sid)
							.map(|ci| (ci.view_only, ci.mode == crate::state::ConnMode::Remote))
							// Not listed: no control, as for everything else (`state::has_control`).
							.unwrap_or((true, true));
						#[cfg(windows)]
						match ev {
							InputEvent::PointerRelative { .. } => rel_pointer = true,
							InputEvent::PointerMotion { .. } => rel_pointer = false,
							_ => {}
						}
						let pointer = matches!(
							ev,
							InputEvent::PointerMotion { .. }
								| InputEvent::PointerRelative { .. }
								| InputEvent::PointerButton { .. }
								| InputEvent::Scroll { .. }
								| InputEvent::Pinch { .. }
								| InputEvent::Pen(_)
								| InputEvent::Touch(_)
						);
						// Where the streamed screen sits in the virtual desktop, for the client's
						// labelled pointer drawn while its input is held back (remote_cursor).
						let ghost_region = || -> Option<crate::remote_cursor::Region> {
							#[cfg(target_os = "linux")]
							{
								window_src::input_area(sid)
									.or_else(|| input_cap.lock().unwrap().as_ref().and_then(|c| c.pointer_region()))
									.map(|r| (r.x, r.y, r.w, r.h))
							}
							#[cfg(windows)]
							{
								let idx = cur_display.load(std::sync::atomic::Ordering::Relaxed);
								let r = pulsar_capture::display_rect(idx)?;
								let (vw, vh) = (r.virt_width.max(1) as f64, r.virt_height.max(1) as f64);
								Some((
									(r.mon_left - r.virt_left) as f64 / vw,
									(r.mon_top - r.virt_top) as f64 / vh,
									r.mon_width as f64 / vw,
									r.mon_height as f64 / vh,
								))
							}
							#[cfg(not(any(target_os = "linux", windows)))]
							{
								None
							}
						};
						if view_only && pointer && remote_mode {
							crate::remote_cursor::held_back(sid, &ev, ghost_region());
						}
						if view_only {
							// On the FALSE->TRUE edge, release whatever was held at the instant
							// control was revoked (every later up-event is about to be dropped):
							// keys/buttons on the desktop injector and the virtual gamepad to neutral.
							if !was_view_only {
								was_view_only = true;
								if let Some(d) = desktop.as_mut() {
									d.flush_held();
								}
								// Release anything held on the per-window injector too (Phase 3B), so a
								// window-captured session can't latch a key/drag in the target window
								// when control is revoked mid-press.
								if let Some(w) = window_input.as_mut() {
									w.flush_held();
								}
								for (_, p) in pads.values_mut() {
									p.apply(&pulsar_core::input::GamepadState::default());
								}
							}
							return;
						}
						was_view_only = false;
						// The host user is on their own mouse: hold the client's pointer back
						// (button releases still go through, so nothing stays pressed) and show
						// where it points instead. Remote-desktop sessions only.
						if pointer && remote_mode {
							// Lifts go through too: a pen that was down leaving contact (or range),
							// a pen leaving range, the last finger up. A hovering pen (in range, no
							// contact) is held back like PointerMotion — the client re-sends it every
							// KEEPALIVE and it would move the host cursor under the host user.
							let release = match &ev {
								InputEvent::PointerButton { down, .. } => !down,
								InputEvent::Pen(p) => !p.in_range || (pen_down && !p.contact),
								InputEvent::Touch(f) => f.is_empty(),
								_ => false,
							};
							if takeover::active() && !release {
								crate::remote_cursor::held_back(sid, &ev, ghost_region());
								return;
							}
							crate::remote_cursor::applied(sid);
						}
						if let InputEvent::Pen(p) = &ev {
							pen_down = p.in_range && p.contact;
						}
						// Maximum virtual gamepads per session: matches the client's play.rs
						// append_idx.min(3) ceiling so an authenticated peer cannot create more
						// than 4 virtual gamepads or storm plug/unplug by cycling the target field.
						const MAX_PADS: u8 = 4;
						#[cfg(windows)]
						let coop_inst = {
							let target = *win_capture_hwnd_in.lock().unwrap();
							let enabled = coop_app.state::<AppState>().config.lock().unwrap().coop_isolation;
							coop.poll(target, enabled).map(|i| (i, target.unwrap_or_default()))
						};
						match ev {
							// Legacy single-pad variant → Player 1 (slot 0), Xbox emulation.
							InputEvent::Gamepad(state) => {
								pads.entry(0)
									.or_insert_with(|| {
										(
											ResolvedTarget::Xbox360,
											create_pad_or_tell(
												GamepadKind::Xbox,
												EmulationTarget::Auto,
												0,
												&rumble_out,
												&pad_app,
												&mut pad_told,
											),
										)
									})
									.1
									.apply(&state);
							}
							// Slot-tagged controller (multi-pad). The `target` field carries the
							// client's chosen emulation target (Auto/Xbox360/Ds4). create_virtual_pad_target
							// now honors the resolved (kind, target) — DS4 target gives a DS4 backend,
							// Xbox360 (or Auto+Xbox) gives Xbox360. The pad is recreated only when the
							// resolved target changes, so ViGEm/uinput replug is bounded and rare.
							InputEvent::GamepadSlot {
								slot,
								kind,
								target,
								state,
							} => {
								if slot >= MAX_PADS {
									return;
								}
								let want = target.resolve(kind);
								let need_create = match pads.get(&slot) {
									Some((have, _)) => *have != want,
									None => true,
								};
								if plain_seen.insert(slot, std::time::Instant::now()).is_none() || need_create {
									// This slot is a plain pad now: no virtual DualSense next to it.
									ds5_host.disconnect(slot);
								}
								if need_create {
									if pads.len() >= MAX_PADS as usize && !pads.contains_key(&slot)
									{
										// At the cap: refuse to create a BRAND-NEW slot's
										// virtual device. An in-place recreate of an EXISTING
										// slot (its emulation target changed) does NOT grow the
										// map (insert replaces), so it must proceed — otherwise
										// that pad returns before apply() every tick and goes
										// permanently input-dead after a target switch.
										return;
									}
									let pad = create_pad_or_tell(
										kind,
										target,
										slot,
										&rumble_out,
										&pad_app,
										&mut pad_told,
									);
									// Forward the game's rumble back to the client's physical pad
									// (ViGEm DS4 and Xbox 360 backends; no-op for others). The thread ends when
									// this pad is dropped (its notification IOCTL aborts).
									spawn_rumble_forward(pad.as_ref(), slot, rumble_out.clone());
									pads.insert(slot, (want, pad));
								}
								pads.get_mut(&slot).unwrap().1.apply(&state);
								// Co-op: this instance sees exactly this session's pads.
								#[cfg(windows)]
								if let Some((inst, _)) = coop_inst {
									let slots: Vec<u32> =
										pads.values_mut().filter_map(|(_, p)| p.xinput_slot()).collect();
									coop.sync_pads(inst, slots);
								}
							}
							// A client controller went away: neutralize to all-zero but keep the
							// Box alive so the emulated device stays registered on the host —
							// avoids reconnect churn when the client briefly re-enumerates pads.
							InputEvent::Ds5Input { slot, report } => {
								// A straggler from a passthrough that just ended (see `plain_seen`).
								// Plain frames repeat at least every second (keepalive), so 2 s
								// after the last one the slot is free for a DualSense again.
								let plain_now = plain_seen
									.get(&slot)
									.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2));
								if !plain_now {
									ds5_host.on_input(slot, &report);
								}
							}
							InputEvent::GamepadDisconnect { slot } => {
								if slot >= MAX_PADS {
									return;
								}
								ds5_host.disconnect(slot);
								if let Some((_, p)) = pads.get_mut(&slot) {
									p.apply(&pulsar_core::input::GamepadState::default());
								}
							}
							other => {
								// Co-op isolation: kb/mouse go to THIS session's game instance only.
								#[cfg(windows)]
								if let Some((inst, hwnd)) = coop_inst {
									if coop.route(inst, hwnd, &other) {
										return;
									}
								}
								// PHASE 3B: pick the per-session input target. If this session captured a
								// specific window (Phase 2b stashed its HWND in `launched_hwnd`), route the
								// kb/mouse to that window's message pump (`WindowInput`/PostMessage) instead
								// of the global desktop (`DesktopInput`/SendInput). The HWND resolves async
								// after launch; rebuild the injector when the stashed target changes, and
								// fall back to the global path if the window is gone or none is set.
								let mut routed_to_window = false;
								{
									let target = *win_capture_hwnd_in.lock().unwrap();
									if target != bound_hwnd {
										// Target changed (resolved / re-launched / cleared): rebuild. Before
										// routing kb/mouse to the window path, release everything the client is
										// holding on the GLOBAL desktop injector (SendInput): its up-strokes are
										// about to be delivered to the window instead, so without this a held
										// Shift/Ctrl or a drag button stays latched on the host desktop until
										// teardown (stuck-modifier — Bug 2). flush_held is idempotent and a
										// no-op when nothing is held. The OLD window injector (Some(a)→Some(b)/
										// →None) self-releases on Drop when window_input is reassigned below.
										if let Some(d) = desktop.as_mut() {
											d.flush_held();
										}
										desk_keys.clear(); // flush_held above released them
										bound_hwnd = target;
										window_input = match target {
											Some(h) => pulsar_core::input::WindowInput::new(h),
											None => None,
										};
									}
									// Drop a dead window's injector so a closed game falls back to global.
									if window_input
										.as_ref()
										.map(|w| !w.is_alive())
										.unwrap_or(false)
									{
										window_input = None;
									}
									if let Some(w) = window_input.as_mut() {
										routed_to_window = true;
										// The window path exists so two co-op panes don't fight over the one
										// system focus. When the captured window IS in front (always, for a
										// single session) the keyboard goes through `SendInput` instead:
										// posted WM_KEYDOWNs skip Raw Input and the global key state, so
										// Steam Big Picture scrolled its page on the arrows instead of moving
										// the selection (Steam Input never saw them), and Raw-Input /
										// GetAsyncKeyState games ignored them. The mouse stays on the window
										// path: its coordinates are relative to the captured window.
										let front = w.in_front();
										match &other {
											InputEvent::Key { code, down } => {
												let via_desktop = if *down { front } else { desk_keys.contains(code) };
												if via_desktop {
													if *down {
														desk_keys.insert(*code);
													} else {
														desk_keys.remove(code);
													}
													routed_to_window = false;
												} else {
													w.key(*code, *down)
												}
											}
											InputEvent::Char(_) if front => routed_to_window = false,
											InputEvent::PointerMotion { x, y } => w.pointer(*x, *y),
											InputEvent::PointerRelative { dx, dy } => {
												w.pointer_relative(*dx, *dy)
											}
											InputEvent::PointerButton { button, down } => {
												w.button(*button, *down)
											}
											InputEvent::Scroll { dx, dy } => w.scroll(*dx, *dy),
											InputEvent::Char(c) => w.type_char(*c),
											// Controllers never reach the desktop/window injector; a pinch
											// is screen-level touch input, so the global injector takes it.
											InputEvent::Gamepad(_)
											| InputEvent::GamepadSlot { .. }
											| InputEvent::GamepadDisconnect { .. }
											| InputEvent::Ds5Input { .. }
											| InputEvent::Pinch { .. }
											// Pen / touch are screen-level pointer devices: the
											// global injector takes them (no per-window pen path).
											| InputEvent::Pen(_)
											| InputEvent::Touch(_)
											// A gesture is a desktop shortcut (Task View, Spaces, ...).
											| InputEvent::Gesture { .. } => {
												routed_to_window = false;
											}
										}
									}
								}
								// Global desktop path: used when there's no window target (display capture).
								// Skipped when the event was already delivered to the target window above.
								if routed_to_window {
									return;
								}
								let now = std::time::Instant::now();
								if desktop.is_none() && !mock_capture() && input_notice.open_due(now) {
									match sysinput::HostInput::new() {
										Ok(d) => {
											desktop = Some(d);
											input_notice.opened();
										}
										Err(e) => {
											tracing::warn!("desktop input unavailable: {e}");
											input_notice.open_failed(&e, now);
										}
									}
								}
								// Input permission (Linux /dev/uinput, macOS Accessibility, where the
								// injector opens without the grant and drops every event): the client
								// hears it in its session loop (input_notice.rs; once while it passes,
								// every minute while it fails).
								if !mock_capture() {
									input_notice.preflight(now);
								}
								// Windows: an elevated window in front swallows this input (UIPI) unless
								// the SYSTEM helper injects; tell the client (rate-limited).
								#[cfg(windows)]
								if let Some(d) = desktop.as_mut() {
									let helper = d.system_helper_active();
									input_notice.check_window(&other, helper);
								}
								// Windows: resolve the streamed monitor's rect for pen / touch (a pen-only
								// client never sends PointerMotion, which is where the pointer resolves it).
								// Same reading as the PointerMotion arm below (C4/C8/C23).
								#[cfg(windows)]
								macro_rules! resolve_monitor {
									($d:expr) => {{
										let idx = match native_out_arc.lock().unwrap().as_ref() {
											Some(arc) => arc.load(std::sync::atomic::Ordering::Relaxed),
											None => cur_display.load(std::sync::atomic::Ordering::Relaxed),
										};
										let gen = match native_gen_arc.lock().unwrap().as_ref() {
											Some(arc) => arc.load(std::sync::atomic::Ordering::Relaxed),
											None => 0,
										};
										let topo = crate::display_watch::generation();
										if idx != applied_display || gen != applied_gen || topo != applied_topo {
											if let Some(r) = pulsar_capture::display_rect(idx) {
												applied_display = idx;
												applied_gen = gen;
												applied_topo = topo;
												$d.set_monitor(Some(pulsar_core::input::MonitorRect {
													mon_left: r.mon_left,
													mon_top: r.mon_top,
													mon_width: r.mon_width,
													mon_height: r.mon_height,
													virt_left: r.virt_left,
													virt_top: r.virt_top,
													virt_width: r.virt_width,
													virt_height: r.virt_height,
												}));
											}
										}
									}};
								}
								// macOS: aim pointer / pen / touch at the streamed monitor's
								// CGDirectDisplayID (`cur_display`, the client's pick), re-resolved when the
								// streamed index changes, on a display-change event, and at least every
								// second (covers a watcher that is not live yet). Before any event kind, so
								// a pen-only client lands on the right display too. Untested on macOS
								// hardware.
								#[cfg(target_os = "macos")]
								if let Some(d) = desktop.as_mut() {
									let idx = cur_display.load(std::sync::atomic::Ordering::Relaxed);
									let gen = crate::display_watch::generation();
									if idx != applied_mac_display
										|| gen != applied_mac_gen
										|| applied_mac_at.elapsed() >= std::time::Duration::from_secs(1)
									{
										applied_mac_display = idx;
										applied_mac_gen = gen;
										applied_mac_at = std::time::Instant::now();
										d.set_display(pulsar_core::displays::platform_id(idx as usize));
									}
								}
								if let Some(d) = desktop.as_mut() {
									match other {
										InputEvent::PointerMotion { x, y } => {
											// Absolute (webview) pointer: map onto the streamed monitor's place in the
											// virtual desktop. Re-resolve only when the captured monitor changed — a bare
											// ABSOLUTE move would otherwise always land on the PRIMARY display.
											#[cfg(windows)]
											{
												// On the native (DXGI+NVENC) path, prefer the capture thread's own
												// current_output Arc over cur_display. cur_display is written at
												// switch-request time (before the thread rebuilds), so it reflects the OLD
												// monitor for the entire rebuild window — causing pointer events to land on
												// the wrong screen after a one-shot menu switch (C4). The thread writes
												// its current_output atom only AFTER each confirmed build (including
												// reverts), so reading it gives the monitor actually being streamed. When
												// no native handle is active (ffmpeg path), fall back to cur_display. (C4)
												let (idx, gen) =
													{
														let out_guard =
															native_out_arc.lock().unwrap();
														let gen_guard =
															native_gen_arc.lock().unwrap();
														let idx = match out_guard.as_ref() {
														Some(arc) => arc.load(std::sync::atomic::Ordering::Relaxed),
														None => cur_display.load(std::sync::atomic::Ordering::Relaxed),
													};
														let gen = match gen_guard.as_ref() {
														Some(arc) => arc.load(std::sync::atomic::Ordering::Relaxed),
														None => 0,
													};
														(idx, gen)
													};
												// Re-resolve the monitor geometry when the index changes (different
												// monitor selected) OR when the build generation advances (same-index
												// resolution change — the virtual-desktop layout shifts and the old
												// mon_width/virt_* are stale → offset clicks on multi-monitor — C8).
												// applied_display/applied_gen are only advanced when display_rect()
												// returns Some — a transient None (DXGI enumeration momentarily failing
												// during a TDR/hotplug/mode-switch) is retried on the next pointer event
												// instead of latching the primary-only fallback permanently (C23).
												let topo = crate::display_watch::generation();
										if idx != applied_display || gen != applied_gen || topo != applied_topo {
													if let Some(r) =
														pulsar_capture::display_rect(idx)
													{
														applied_display = idx;
														applied_gen = gen;
												applied_topo = topo;
														d.set_monitor(Some(
															pulsar_core::input::MonitorRect {
																mon_left: r.mon_left,
																mon_top: r.mon_top,
																mon_width: r.mon_width,
																mon_height: r.mon_height,
																virt_left: r.virt_left,
																virt_top: r.virt_top,
																virt_width: r.virt_width,
																virt_height: r.virt_height,
															},
														));
													}
													// If display_rect returned None, we leave applied_display/applied_gen
													// unchanged so the next PointerMotion retries the resolve.
												}
											}
											// Re-read per move (a re-stream can pick another monitor); cheap.
											// A streamed X11 window wins: the client's 0..1 pointer is on
											// THAT window (its rect in the root, refreshed while it moves).
											#[cfg(target_os = "linux")]
											d.set_region(window_src::input_area(sid).or_else(|| {
												input_cap.lock().unwrap().as_ref().and_then(|c| c.pointer_region())
											}));
											// macOS: the streamed display was resolved above (every event); a
											// streamed window's frame wins over it. Untested on macOS hardware.
											#[cfg(target_os = "macos")]
											d.set_window_rect(window_src::input_area(sid));
											d.pointer(x, y)
										}
										InputEvent::PointerRelative { dx, dy } => {
											// Resolve the captured monitor's geometry HERE too — not only on absolute
											// PointerMotion. A native-renderer / game client sends ONLY relative motion, so
											// without this `d.monitor` stays None, pointer_relative's cursor clamp is
											// skipped, and the host cursor drifts off the streamed monitor onto another one.
											// Mirrors the PointerMotion resolve above (same C4/C8/C23 reasoning).
											#[cfg(windows)]
											{
												let (idx, gen) =
													{
														let out_guard =
															native_out_arc.lock().unwrap();
														let gen_guard =
															native_gen_arc.lock().unwrap();
														let idx = match out_guard.as_ref() {
														Some(arc) => arc.load(std::sync::atomic::Ordering::Relaxed),
														None => cur_display.load(std::sync::atomic::Ordering::Relaxed),
													};
														let gen = match gen_guard.as_ref() {
														Some(arc) => arc.load(std::sync::atomic::Ordering::Relaxed),
														None => 0,
													};
														(idx, gen)
													};
												let topo = crate::display_watch::generation();
										if idx != applied_display || gen != applied_gen || topo != applied_topo {
													if let Some(r) =
														pulsar_capture::display_rect(idx)
													{
														applied_display = idx;
														applied_gen = gen;
												applied_topo = topo;
														d.set_monitor(Some(
															pulsar_core::input::MonitorRect {
																mon_left: r.mon_left,
																mon_top: r.mon_top,
																mon_width: r.mon_width,
																mon_height: r.mon_height,
																virt_left: r.virt_left,
																virt_top: r.virt_top,
																virt_width: r.virt_width,
																virt_height: r.virt_height,
															},
														));
													}
												}
											}
											let (rdx, rdy) = (dx, dy);
											d.pointer_relative(rdx, rdy)
										}
										InputEvent::PointerButton { button, down } => {
											d.button(button, down)
										}
										InputEvent::Scroll { dx, dy } => {
											// Windows: whole WHEEL_DELTA notches in a game session or
											// while the pointer is relative — games often do
											// `delta / 120` as an integer, so hi-res 1/8-notch steps
											// would be a dead wheel there (pulsar-core `input::wheel`).
											// Hi-res units for the desktop. Linux uinput sends both
											// axes anyway; macOS posts line events.
											#[cfg(windows)]
											d.set_whole_notch_wheel(!remote_mode || rel_pointer);
											d.scroll(dx, dy)
										}
										InputEvent::Key { code, down } => d.key(code, down),
										InputEvent::Char(c) => d.type_char(c),
										InputEvent::Pinch { phase, scale } => d.pinch(phase, scale),
										InputEvent::Gesture { fingers, kind } => {
											let action = gestures.action(fingers, kind);
											tracing::info!(fingers, ?kind, ?action, "touchpad gesture");
											for e in action.events() {
												match e {
													InputEvent::Key { code, down } => d.key(code, down),
													InputEvent::PointerButton { button, down } => d.button(button, down),
													_ => {}
												}
											}
										}
										// Pen / touch land on the streamed monitor like absolute motion
										// (Windows: the rect last resolved for the pointer; Linux: the
										// portal region, re-read here like PointerMotion does).
										InputEvent::Pen(p) => {
											#[cfg(windows)]
											resolve_monitor!(d);
											#[cfg(target_os = "linux")]
											d.set_region(
												input_cap.lock().unwrap().as_ref().and_then(|c| c.pointer_region()),
											);
											d.pen(p)
										}
										InputEvent::Touch(f) => {
											#[cfg(windows)]
											resolve_monitor!(d);
											#[cfg(target_os = "linux")]
											d.set_region(
												input_cap.lock().unwrap().as_ref().and_then(|c| c.pointer_region()),
											);
											d.touch(f)
										}
										// Controller variants are routed to virtual pads in the outer
										// match and never reach the desktop injector.
										InputEvent::Gamepad(_)
										| InputEvent::GamepadSlot { .. }
										| InputEvent::GamepadDisconnect { .. }
										// DualSense passthrough: not advertised (FEAT_DS5) yet, step 5.
										| InputEvent::Ds5Input { .. } => {}
									}
								}
							}
						}
					}
				};
				// Side channels (clipboard / chat / file / mic audio) from this client.
				let on_clipboard = {
					let allowed = allowed.clone();
					let app_h = app_h.clone();
					let peer = peer.clone();
					move |text: String| {
						if !allowed() {
							return;
						}
						// Sync on: it goes straight into the host's clipboard. Off: the old flow
						// (a "{peer} shared the clipboard" notification with a Copy button).
						if crate::clipboard_sync::apply_remote(&text) {
							return;
						}
						let _ = app_h.emit(
							"clipboard",
							DataPayload {
								peer: peer.clone(),
								text,
							},
						);
					}
				};
				let on_chat = {
					let app_h = app_h.clone();
					let peer = peer.clone();
					let chat_log = tauri::Manager::state::<AppState>(&app_h).chat_log.clone();
					let chat_names = tauri::Manager::state::<AppState>(&app_h).peer_meta.clone();
					move |text: String| {
						// Backlog first (the connections window may be CLOSED — events
						// broadcast only to live windows), then surface the window: the
						// connections window's message modal is the host chat UI now.
						// Capped: the log lives for the (tray-resident) app's lifetime.
						{
							let mut log = chat_log.lock().unwrap();
							log.push((peer.clone(), text.clone(), false));
							let excess = log.len().saturating_sub(500);
							if excess > 0 {
								log.drain(..excess);
							}
						}
						// The chat is on screen when the connections window (the host chat UI) is
						// visible and not minimized: the line just appears there. Otherwise a toast
						// in the bottom-right corner says who wrote what, and the window only opens
						// in the background (taskbar) — it used to jump to the front over whatever
						// the host was doing, for a remote session's every line; a game session's
						// lines went unnoticed. Clicking the toast opens the chat.
						// (On screen = the host is looking at it: visible, not minimized and focused.
						// A window behind other windows gets the toast + taskbar flash too.)
						let chat_on_screen = crate::connections::chat_on_screen(&app_h);
						if !chat_on_screen {
							let from = chat_names
								.lock()
								.unwrap()
								.get(&peer)
								.and_then(|m| m.0.clone())
								.filter(|n| !n.trim().is_empty())
								.unwrap_or_else(|| peer.clone());
							crate::toast::chat_received(&app_h, &peer, &from, &text);
							crate::connections::notify_chat(&app_h);
						}
						let _ = app_h.emit(
							"host-chat",
							DataPayload {
								peer: peer.clone(),
								text,
							},
						);
					}
				};
				// Copies of files and folders with this client. The guard lives in this task, so
				// the abort() path drops it too.
				let files = crate::transfers::host(&app_h, sid, &session, peer.clone(), allowed.clone()).await;
				let on_audio = make_on_audio();
				let on_reverse = {
					let allowed = allowed.clone();
					let app_h = app_h.clone();
					move |id: String| {
						// We would open a session to that peer, clipboard sync included.
						if !allowed() {
							tracing::info!(%id, "reverse request refused — this client has no control");
							return;
						}
						// The controlling peer asked us to reverse roles: surface it so the
						// host UI can connect back to `id` (it must be online/serving). We become
						// the client, so Pulsar comes to the front (it may be minimized / in the tray).
						tracing::info!(%id, "reverse request — connecting back, bringing Pulsar forward");
						crate::pad_wake::bring_forward(&app_h);
						let _ = app_h.emit("reverse-request", ReverseReq { id });
					}
				};
				// What this host can ACTUALLY stream, best-first — answers the client's
				// `QueryStreamCaps` so its "auto" codec resolves to what we will really
				// send (the client writes its decoder SDP before the stream starts).
				// Wayland advertises the validated GStreamer families used by stream start;
				// other platforms keep the merged startup capabilities.
				let stream_caps = {
					let stream_cfg = stream_cfg.clone();
					let app_h = app_h.clone();
					move || {
						use pulsar_core::pipeline::{HwEncoder, VCodec};
						use pulsar_core::service::StreamCaps;
						// Startup-probed caps: derive the reply instantly when available
						// (the background probe at launch ran the SAME validation chain).
						let probed = tauri::Manager::state::<AppState>(&app_h)
							.local_caps
							.lock()
							.unwrap()
							.clone();
						// The merged UI list retains the first backend label (often FFmpeg)
						// even when the same family also passed the GStreamer probe. Linux
						// must use the independent snapshot, not filter that merged list.
						#[cfg(target_os = "linux")]
						let list = linux_encoders(match probed.as_ref() {
							Some(lc) => lc.gst_encoders.clone(),
							None => crate::process::validated_gst_encoders(),
						});
						#[cfg(target_os = "linux")]
						if pulsar_core::capture::is_wayland() {
							let (codecs, encoders) = crate::caps::wayland_stream_caps(&list);
							let mut features = media_features();
							if crate::caps::linux_av1(&list) {
								features.push(FEAT_AV1_BY_REQUEST.to_string());
							}
							return StreamCaps {
								codecs,
								encoders,
								features,
								displays: crate::process::host_displays(),
							};
						}
						#[cfg(not(target_os = "linux"))]
						let list: Vec<(pulsar_core::pipeline::gst::GstEncoder, Vec<VCodec>)> = Vec::new();
						// The in-process hardware families (X11), and their HEVC.
						let hw = || list.iter().filter(|(e, _)| *e != pulsar_core::pipeline::gst::GstEncoder::X264);
						let list_h265 = hw().any(|(_, codecs)| codecs.contains(&VCodec::H265));
						let with_hw = |mut encoders: Vec<String>| {
							for (e, _) in hw() {
								let id = e.wire_id().to_string();
								if !encoders.contains(&id) {
									// HW families ahead of the terminal software entry.
									let pos = encoders.iter().position(|e| e == "software").unwrap_or(encoders.len());
									encoders.insert(pos, id);
								}
							}
							encoders
						};
						if let Some(lc) = probed {
							// Empty when nothing encodes here: `software` is only claimed where
							// a software encoder exists (`process::software_codecs`).
							let encoders = with_hw(lc.encoders.iter().map(|e| e.id.clone()).collect());
							#[cfg_attr(not(windows), allow(unused_mut))]
							let mut hw_h265 = list_h265
								|| lc.encoders.iter().any(|e| {
									e.id != "software" && e.codecs.iter().any(|c| c == "h265")
								});
							// AV1 only from a validated HARDWARE encoder (software realtime AV1
							// isn't viable on the hosts we target — same rule as hw_h265). Mirrors
							// the inline fallback so the probed and inline paths advertise the same
							// codecs; without this AV1 is never negotiated even when both ends support it.
							#[cfg(not(target_os = "linux"))]
							#[cfg_attr(not(windows), allow(unused_mut))]
							let mut hw_av1 = lc.encoders.iter().any(|e| {
								e.id != "software" && e.codecs.iter().any(|c| c == "av1")
							});
							// Linux: not an installed ffmpeg's (see `caps::linux_av1`), and only
							// for a client that picks it by name.
							#[cfg(target_os = "linux")]
							let hw_av1 = crate::caps::linux_av1(&list);
							// While the NVIDIA driver hangs, a codec only NVENC encodes here would get
							// this client no picture at all: H.264 always has an encoder. NVENC stays
							// in `encoders`, so the stream can still move to it when it is back.
							#[cfg(windows)]
							if crate::process::nvenc_stalled() {
								let ffmpeg = crate::process::ffmpeg_bin(&app_h);
								let others = |c: &str| {
									lc.encoders.iter().any(|e| {
										e.id != "nvenc" && e.id != "software" && e.codecs.iter().any(|x| x == c)
									}) || crate::process::software_codecs(&ffmpeg)
										.contains(&crate::process::codec_from_str(c))
								};
								hw_h265 &= others("h265");
								hw_av1 &= others("av1");
							}
							// Only an untested Media Foundation AV1: not for an automatic pick.
							#[cfg(windows)]
							let av1_auto = {
								let ffmpeg = crate::process::ffmpeg_bin(&app_h);
								lc.encoders.iter().any(|e| {
									e.id != "software"
										&& e.codecs.iter().any(|c| c == "av1")
										&& crate::process::av1_auto_ok(&ffmpeg, encoder_from_str(&e.id))
								})
							};
							#[cfg(not(windows))]
							let av1_auto = !cfg!(target_os = "linux");
							// Quality-descending, best-first.
							let mut codecs = Vec::new();
							let mut features = media_features();
							if hw_av1 && av1_auto {
								codecs.push("av1".to_string());
							} else if hw_av1 {
								features.push(FEAT_AV1_BY_REQUEST.to_string());
							}
							if hw_h265 {
								codecs.push("h265".to_string());
							}
							codecs.push("h264".to_string());
							return StreamCaps {
								codecs,
								encoders,
								features,
								displays: crate::process::host_displays(),
							};
						}
						// Fallback (probe still running): compute inline, same chain.
						// On X11, GStreamer covers HW encoders FFmpeg lacks (Orange Pi MPP).
						let cfg = stream_cfg.lock().unwrap().clone();
						let ffmpeg = crate::process::ffmpeg_bin(&app_h);
						// Encoder backends that really work here (cached one-frame probes),
						// merged with the gst HARDWARE families (same wire vocabulary, so e.g.
						// "rkmpp" appears once whether ffmpeg-rockchip or gst serves it).
						let encoders = with_hw(
							crate::process::validated_encoders(&ffmpeg, &cfg.vaapi_device)
								.into_iter()
								.map(|e| crate::process::encoder_wire_id(e).to_string())
								.collect(),
						);
						// The encoder the host would pick for its configured preference — drives
						// which codecs we can promise. Software realtime HEVC isn't viable on the
						// hosts we target, so H.265 is offered only from a hardware encoder
						// (ffmpeg-validated or a gst HW family).
						let enc_text = crate::process::encoders_text(&ffmpeg);
						let encoder = pulsar_core::pipeline::resolve(
							crate::process::encoder_from_str(&cfg.encoder),
							&pulsar_core::pipeline::detect(&enc_text),
						);
						let encoder = crate::process::resolve_encoder_validated(
							&ffmpeg,
							encoder,
							&enc_text,
							&cfg.vaapi_device,
						);
						let ffmpeg_hw = |c: VCodec| {
							!matches!(encoder, HwEncoder::Software)
								&& crate::process::resolve_codec_validated(
									&ffmpeg,
									encoder,
									c,
									&cfg.vaapi_device,
								) == c
						};
						// Quality-descending; H.265/AV1 only from validated HW encoders.
						let mut codecs = Vec::new();
						let mut features = media_features();
						#[cfg(windows)]
						let av1_auto = crate::process::av1_auto_ok(&ffmpeg, encoder);
						#[cfg(not(windows))]
						let av1_auto = !cfg!(target_os = "linux");
						#[cfg(target_os = "linux")]
						let hw_av1 = crate::caps::linux_av1(&list);
						#[cfg(not(target_os = "linux"))]
						let hw_av1 = ffmpeg_hw(VCodec::Av1);
						if hw_av1 {
							if av1_auto {
								codecs.push("av1".to_string());
							} else {
								features.push(FEAT_AV1_BY_REQUEST.to_string());
							}
						}
						if ffmpeg_hw(VCodec::H265) || list_h265 {
							codecs.push("h265".to_string());
						}
						codecs.push("h264".to_string());
						tracing::info!(?codecs, ?encoders, "stream caps reply");
						StreamCaps {
							codecs,
							encoders,
							features,
							displays: crate::process::host_displays(),
						}
					}
				};
				// The client pushed its identity image: surface it to every window — the
				// connections list renders it next to this peer's id — and remember it in
				// peer_meta so a LATER-opened connections window's snapshot still has it.
				let peer_meta = tauri::Manager::state::<AppState>(&app_h).peer_meta.clone();
				let on_avatar = {
					let app_h = app_h.clone();
					let peer = peer.clone();
					let peer_meta = peer_meta.clone();
					move |png: Vec<u8>| {
						tracing::info!(%peer, bytes = png.len(), "client identity image received");
						let url = crate::avatar::data_url(&png);
						peer_meta
							.lock()
							.unwrap()
							.entry(peer.clone())
							.or_insert((None, None))
							.1 = Some(url.clone());
						let _ = app_h.emit(
							"peer-avatar",
							AvatarPayload {
								peer: peer.clone(),
								data_url: url,
							},
						);
					}
				};
				// Same for the pushed display name (DataMsg::PeerName).
				let on_peer_name = {
					let app_h = app_h.clone();
					let peer = peer.clone();
					let peer_meta = peer_meta.clone();
					move |name: String| {
						peer_meta
							.lock()
							.unwrap()
							.entry(peer.clone())
							.or_insert((None, None))
							.0 = Some(name.clone());
						crate::transfers::set_name(&app_h, crate::transfers::Side::Host, sid, &name);
						let _ = app_h.emit("peer-name", (peer.clone(), name));
					}
				};
				// The client's "show my pointer with my name here" preference (DataMsg::CursorLabel).
				let on_cursor_label = {
					let active = active.clone();
					move |on: bool| {
						if let Some(ci) = active.lock().unwrap().get_mut(&sid) {
							ci.cursor_label = on;
						}
					}
				};
				// The client pushed its OWN device ID (DataMsg::PeerId): remember it keyed
				// by this connection's peer-key and broadcast it so every connections window
				// shows the client's id instead of its ip:port (direct/same-LAN connects).
				let on_peer_id = {
					let app_h = app_h.clone();
					let peer = peer.clone();
					let peer_ids = tauri::Manager::state::<AppState>(&app_h).peer_ids.clone();
					move |id: String| {
						peer_ids.lock().unwrap().insert(peer.clone(), id.clone());
						let _ = app_h.emit("peer-id", (peer.clone(), id));
					}
				};
				// NACK requests from the client → the active video forwarder's channel.
				let on_nack = {
					let nack_slot = nack_slot.clone();
					#[cfg(any(windows, target_os = "macos"))]
					let native_idr = native_slot.clone();
					// Wayland (in-process GStreamer): a keyframe request forces a key unit on the
					// live pipeline — no restart.
					#[cfg(target_os = "linux")]
					let wl_cap = cap_slot.clone();
					#[cfg(target_os = "linux")]
					let libav_kf = libav_slot.clone();
					// ffmpeg-fallback keyframe recovery for the MediaNack([0]) sentinel below:
					// last_req_store is Some only on the ffmpeg path (native sessions clear it and
					// use request_idr above); the restart channel re-issues that req so a fresh
					// ffmpeg/capture opens on an IDR, and last_kf_restart debounces the client's
					// ~400 ms nack cadence so it can't restart-storm.
					let last_req_store = last_req_store.clone();
					let host_restart = host_restart.clone();
					let mut last_kf_restart: Option<std::time::Instant> = None;
					move |seqs: Vec<u16>| {
						// MediaNack([0]) is the client's keyframe-request sentinel (its decoder
						// was rebuilt mid-session and needs an IDR now, not at the next scheduled
						// GOP). seq 0 is ~never in the retransmit ring, so before this the sentinel
						// was a silent no-op.
						if seqs.contains(&0) {
							// Whether a LIVE encoder took the request: then the IDR is already on its
							// way and the restart below would only add a gap (and, re-issuing the
							// stored request, used to put a stale bitrate back on the encoder).
							#[allow(unused_mut)]
							let mut idr_live = false;
							// Native (NVENC / VideoToolbox) path: force an immediate IDR on the live encoder.
							#[cfg(any(windows, target_os = "macos"))]
							if let Some(h) = native_idr.lock().unwrap().as_ref() {
								h.request_idr();
								idr_live = true;
							}
							// In-process GStreamer (Wayland portal capture, or the X11 RK3588 MPP
							// pipeline): `false` on a `gst-launch` child backend. X11 libav: only a
							// live engine (a dead one is restarted by the request below).
							#[cfg(target_os = "linux")]
							if let Some(c) = wl_cap.lock().unwrap().as_ref() {
								idr_live |= c.request_keyframe();
							}
							#[cfg(target_os = "linux")]
							if let Some(e) = libav_kf.lock().unwrap().as_ref() {
								if e.is_alive() {
									e.request_keyframe();
									idr_live = true;
								}
							}
							// ffmpeg fallback (no live CaptureHandle): a spawned CLI ffmpeg has no
							// runtime force-keyframe hook, so re-issue the last StreamReq — a fresh
							// ffmpeg/capture opens on an IDR. Gated to DESKTOP sessions (game mode's
							// ~0.25 s GOP self-heals faster than a restart's rebuild, so a restart
							// there would only regress it) and debounced (1.5 s) so the client's
							// ~400 ms nack cadence can't restart-storm. last_req_store is populated
							// only on the ffmpeg path, so native sessions skip this branch entirely.
							if let Some(req) = last_req_store.lock().unwrap().clone().filter(|_| !idr_live) {
								let due = last_kf_restart
									.map(|t| t.elapsed() >= std::time::Duration::from_millis(1500))
									.unwrap_or(true);
								// Phase 0.4: once the client asked for a loss-recovery mode (short
								// GOP / intra refresh) the stream heals itself within ≤ 0.5 s, so
								// the restart — a visible gap on an already-lossy link — is skipped.
								if !req.game_mode && !req.loss_recovery.is_active() && due {
									// Full (a restart already queued / in flight) or Closed (session
									// torn down) → skip; the next nack or the natural GOP still recovers.
									// Host-ordered: an identical request, which the fast paths
									// would otherwise absorb as "nothing changed".
									if send_host_restart(&nack_restream_tx, &host_restart, req).is_ok() {
										last_kf_restart = Some(std::time::Instant::now());
									}
								}
							}
						}
						if let Some(tx) = nack_slot.lock().unwrap().as_ref() {
							let _ = tx.send(seqs);
						}
					}
				};
				// A hole the client reported at once (reference-frame invalidation, see
				// DataMsg::MediaRfi) — while its NACK repair may still fill it. Only the native
				// NVENC capture can act on it; any other path ignores it, and the client asks for
				// a keyframe itself if the repair fails (so a repaired hole never costs one).
				let on_rfi = {
					#[cfg(any(windows, target_os = "macos"))]
					let native = native_slot.clone();
					// Linux X11: the in-process encode's NVENC SDK encoder (a libavcodec encode
					// drops it).
					#[cfg(target_os = "linux")]
					let libav = libav_slot.clone();
					// Linux Wayland / X11: the raw-frame capture's NVENC SDK encoder.
					#[cfg(target_os = "linux")]
					let wl_rfi = cap_slot.clone();
					move |first: u16, last: u16| {
						// macOS: VideoToolbox declines it (counted); the client's repair heals.
						#[cfg(any(windows, target_os = "macos"))]
						if let Some(h) = native.lock().unwrap().as_ref() {
							h.request_rfi(first, last);
						}
						#[cfg(target_os = "linux")]
						if let Some(e) = libav.lock().unwrap().as_ref() {
							e.request_rfi(first, last);
						}
						#[cfg(target_os = "linux")]
						if let Some(c) = wl_rfi.lock().unwrap().as_ref() {
							c.request_rfi(first, last);
						}
						let _ = (first, last);
					}
				};
				let handlers = DataHandlers {
					outbound: Some(control::gate_outbound(out_rx, allowed.clone())),
					// Seat host (SYSTEM): no clipboard, file transfer or file browser — they
					// would act as SYSTEM in the seat user's session (contract §6 item 16).
					on_clipboard: if crate::seat::active() { Box::new(|_: String| {}) } else { Box::new(on_clipboard) },
					on_chat: Box::new(on_chat),
					// Not called: `transfers` takes the files of old clients too.
					on_file: Box::new(|_: pulsar_core::service::DataMsg| {}),
					transfers: Some(files.t.clone()),
					on_audio: Box::new(on_audio),
					on_call: Box::new({
						let app_h = app_h.clone();
						move |sig| crate::call::on_signal(&app_h, crate::call::CallKey::Host(sid), sig)
					}),
					// Audio → App sounds: the list watcher answers with the fresh list.
					// Host-wide, so only with control.
					on_audio_app_mute: Box::new(app_audio::make_on_mute(stats_out.clone(), allowed.clone())),
					on_reverse: Box::new(on_reverse),
					// No separate large art: a desktop host's covers travel in the list itself.
					game_art: Box::new(|_: &str| String::new()),
					stream_caps: Box::new({
						let answer = crate::caps_guard::guarded(app_h.clone(), media_features, stream_caps);
						let app_h = app_h.clone();
						move || {
							let mut caps = answer();
							limit_loss_features(&app_h, &mut caps);
							// What THIS client was told (the guard may have answered its fallback).
							#[cfg(windows)]
							nvenc_told.store(
								caps.encoders.iter().any(|e| e == "nvenc"),
								std::sync::atomic::Ordering::SeqCst,
							);
							caps
						}
					}),
					// The host's visible top-level windows the client can pick as a per-window
					// capture target (Phase 2b co-op) — answers the client's QueryWindows.
					// Cheap (one EnumWindows / _NET_CLIENT_LIST / SCShareableContent pass), called
					// on demand when the client opens its window picker. Per OS: WGC windows on
					// Windows, X11 client windows, ScreenCaptureKit windows on macOS, and on
					// Wayland ONE entry that opens the portal's window dialog at the host
					// (`window_src::list`).
					windows: Box::new(|| {
						// pulsar-capture (and its WGC/EnumWindows window source) is a Windows-only
						// dependency; the other OSes list through pulsar-core.
						#[cfg(windows)]
						{
							pulsar_capture::list_capture_windows()
								.into_iter()
								.map(|(hwnd, title)| pulsar_core::service::WindowInfo {
									hwnd: hwnd as i64,
									title,
								})
								.collect()
						}
						#[cfg(not(windows))]
						{
							window_src::list()
						}
					}),
					on_nack: Box::new(on_nack),
					on_rfi: Some(Box::new(on_rfi)),
					on_avatar: Box::new(on_avatar),
					on_peer_name: Box::new(on_peer_name),
					on_peer_id: Box::new(on_peer_id),
					on_cursor_label: Box::new(on_cursor_label),
					// File manager: FsList/FsGet from this client, answered through the
					// same outbound queue (HOME-jailed, needs control; see fs_browse).
					on_fs: if crate::seat::active() {
						Box::new(|_: pulsar_core::service::DataMsg| {})
					} else {
						Box::new(crate::fs_browse::make_on_fs(fs_out, crate::util::data_dir(&app_h), allowed.clone()))
					},
					// DualSense passthrough: Ds5Caps / Ds5Feature for the slot's virtual pad.
					on_ds5: Box::new({
						let ds5_host = ds5_host.clone();
						move |m| ds5_host.on_data(m)
					}),
					// DualSense pad mic (TAG_DS5 media from the client) → the slot's virtual pad. It is
					// part of the controller, so it needs control too.
					on_ds5_media: Box::new({
						let ds5_host = ds5_host.clone();
						let allowed = allowed.clone();
						move |p| {
							if allowed() {
								ds5_host.on_media(p)
							}
						}
					}),
					// Pairing (PairRequest / Unpair): trust this session's key, after the pairing
					// popup unless this session proved a password that still counts (see `pairing`).
					on_pair: Box::new(crate::pairing::make_on_pair(
						app_h.clone(),
						peer.clone(),
						peer_pubkey.map(|k| (k, peer_pq)),
						{
							let app_h = app_h.clone();
							move || let_in.pairs_as(&app_h.state::<AppState>().config)
						},
						pair_out,
						pending.clone(),
						next_req.clone(),
						{
							let peer_meta = peer_meta.clone();
							let peer = peer.clone();
							std::sync::Arc::new(move || {
								peer_meta.lock().unwrap().get(&peer).and_then(|m| m.0.clone())
							})
						},
						allowed.clone(),
					)),
					// The client's adaptive controller's per-window feedback (Phase 0 / 2.4):
					// logged next to the host's own encode stats, and the one input to the FEC
					// parity sizing (Phase 2.1) — the forwarder reads `fec_n` live. The parity is
					// sized from the PRE-repair loss (`FecPolicy`): the client's `loss` is what
					// NACK + parity left over, so sizing from it switched working parity off.
					// The window's wire counters go in too: the policy raises parity only for
					// loss our own rate did not cause, and keeps video + parity + retransmits
					// within a margin of the client's wire target (`kbps` here is the client's
					// ENCODER rate, net of the parity share it deducts — see `budget_cap`).
					on_stats: {
						let fec_n = fec_n.clone();
						let pace_loss = pace_loss.clone();
						let media_sent = media_sent.clone();
						let mut control = pulsar_core::adapt::fec_policy::HostFecControl::new(
							fec_policy,
							&media_sent,
							std::time::Instant::now(),
						);
						Box::new(move |cs| {
							use std::sync::atomic::Ordering;
							let step = control.on_stats(&cs, &media_sent, std::time::Instant::now());
							let (sent, window_ms) = (step.sent, step.window_ms);
							let policy = control.policy();
								// The pacer learns from it whether its boosted drains are being dropped.
								{
									let word = pulsar_core::adapt::pacer::next_loss_word(
										pace_loss.load(Ordering::Relaxed),
										step.raw_loss_permille,
									);
									pace_loss.store(word, Ordering::Relaxed);
								}
							let n = step.ratio_milli;
							if n != fec_n.load(Ordering::Relaxed) {
								fec_n.store(n, Ordering::Relaxed);
							}
							// Wire rate per kind over the window (kbit/s): congestion vs policing
							// vs MTU trouble shows here against the client's raw loss.
							let kbit = |bytes: u64| if window_ms == 0 { 0 } else { bytes * 8 / window_ms as u64 };
							tracing::info!(
								loss_pct = cs.loss * 100.0,
								raw_loss_pct = policy.last_raw_loss() * 100.0,
								rtt = cs.rtt_ms,
								jitter = cs.jitter_ms,
								kbps = cs.kbps,
								point = %cs.point,
								recovery = ?cs.recovery,
								nack_sent = cs.nack_sent,
								nack_ok = cs.nack_ok,
								fec_ok = cs.fec_ok,
								fec_pct = n as f32 / 10.0,
								// Why the parity stayed under what the loss asked for (congestive /
								// single-window / rate-up / step-limit / budget; empty = it did not),
								// and the client's wire target the budget is held to.
								fec_hold = policy.hold_reason(),
								target_kbps = policy.target_kbps() as u32,
								wan = policy.is_wan(),
								window_ms,
								video_pkts = sent.video_pkts,
								video_kbps = kbit(sent.video_bytes),
								parity_pkts = sent.parity_pkts,
								parity_kbps = kbit(sent.parity_bytes),
								rtx_pkts = sent.rtx_pkts,
								rtx_kbps = kbit(sent.rtx_bytes),
								wire_kbps = kbit(sent.bytes()),
								"client stats"
							);
						})
					},
					// Host-initiated re-stream: fed by the display-mode watcher above.
					// On Windows this fires only for ffmpeg-path sessions (native DXGI self-heals
					// via ACCESS_LOST; last_req_store is only populated when native_started=false).
					restream: Some(restream_rx),
				};
				// Guard that runs critical cleanup even if this task is cancelled via
				// `JoinHandle::abort()` (e.g. by `go_online` on a reconnect). Abort
				// skips the post-`tokio::select!` block below, so we duplicate the
				// essential teardown inside `Drop` as a safety net. The normal path still
				// runs the block below; every operation is idempotent so double-execution
				// is safe (procs drain finds an empty vec, cap_slot.take() returns None,
				// release_redirect is a no-op when already removed, and the map removals
				// are sid-guarded so they silently no-op when already cleared).
				// Wi-Fi low-latency mode while this session streams (see wlan_lowlat.rs).
				let _wlan = crate::wlan_lowlat::acquire();
				// 1 ms timer while streaming: the video pacer's wakes stay on time (see timer_res.rs).
				let _timer = crate::timer_res::acquire();
				// Display + system kept awake from the first stream request until the session
				// ends, whatever capture path / encoder serves it (see keep_awake.rs). The
				// guard lives in the closure, so it drops with serve_with's future — on the
				// normal end and on the abort() path alike. A session that never sends a
				// StreamReq does not hold it.
				let on_stream = {
					// Without control it changes nothing on this machine (control.rs).
					let mut on_stream = control::limit_stream(
						on_stream,
						allowed.clone(),
						move || {
							#[cfg(windows)]
							if force_restart.load(Ordering::SeqCst) {
								return true;
							}
							host_restart.load(Ordering::SeqCst)
						},
						control_restream_tx,
					);
					let mut awake: Option<crate::keep_awake::Guard> = None;
					move |req: StreamReq, addr: SocketAddr| {
						if awake.is_none() {
							awake = Some(crate::keep_awake::acquire("host session"));
						}
						on_stream(req, addr)
					}
				};
				// Session scheduling on every OS (crates/pulsar-prio, hidden-gaps 1.13): Windows
				// EcoQoS / ignored-timer opt-out, macOS App Nap opt-out, and the async workers that
				// run the forwarder, the wire pacer and the session loop raised while it streams.
				let _prio = pulsar_prio::session();
				tracing::info!(process = %pulsar_prio::session_report(), "host session priority on");
				let _cleanup_guard = SessionCleanupGuard {
					procs: procs.clone(),
					proc_epoch: proc_epoch.clone(),
					fwd_slot: fwd_slot.clone(),
					#[cfg(target_os = "linux")]
					cap_slot: cap_slot.clone(),
					#[cfg(target_os = "linux")]
					libav_slot: libav_slot.clone(),
					#[cfg(target_os = "linux")]
					cap_gen: cap_gen.clone(),
					mode_watcher,
					sid,
					incoming: incoming.clone(),
					host_out: host_out.clone(),
					active: active.clone(),
					peer_meta: peer_meta.clone(),
					peer: peer.clone(),
					// We registered a pre-auth entry iff this is a password-gated host (the
					// add() above had the same condition) — drop it on the guard's teardown.
					preauth_pubkey: if require_auth { peer_pubkey } else { None },
					// Same Arc the on_stream handler applies adaptation into — Drop reverts it.
					adapt_state: adapt_state.clone(),
					app_handle: app_h.clone(),
					ds5_host: ds5_host.clone(),
				};
				tokio::select! {
					_ = serve_with(session, provider, on_launch, on_stream, on_input, handlers) => {}
					// Host kicked this client from the UI (disconnect_peer / _all / go-offline
					// all fire stop_tx). serve_with — and thus the live Session — is still
					// alive inside THIS branch (select! only drops the other future once the
					// block finishes), so send an explicit Bye NOW over the cloned sender. Over
					// a relay the client's recv never returns None when we vanish, so without
					// this it hangs on the frozen last frame until its silence watchdog; the Bye
					// ends it at once. A natural serve_with end (the other arm) = the client
					// already left, so no Bye is sent there.
					_ = &mut stop_rx => {
						let _ = send_bye_via(&media_tx).await;
					}
				}
				// Session ended (peer gone or host kicked): kill this session's ffmpeg
				// so capture/encode stops at once and the GPU is freed. Held mouse
				// buttons / modifier keys are released by DesktopInput's Drop (the
				// on_input closure is dropped when serve_with's future ends above).
				// (SessionCleanupGuard above also covers these for the abort() path.)
				crate::process::drain_procs(&procs, &proc_epoch);
				// Stop the media-over-session forwarder tasks (their session is gone).
				for h in fwd_slot.lock().unwrap().drain(..) {
					h.abort();
				}
				// The host display-mode watcher is aborted by SessionCleanupGuard::drop
				// (both on the normal path here and on the abort() path from go_online).
				// Stop the native capture thread (releases the NVENC session + DXGI duplication).
				#[cfg(any(windows, target_os = "macos"))]
				if let Some(h) = native_slot.lock().unwrap().take() {
					h.stop();
				}
				// Drop this session's Sunshine-style sink redirect request so the default
				// render endpoint is restored when this was the last owner (a same-peer
				// reconnect keeps it redirected through the OLD session's delayed teardown).
				handlers::release_redirect(sid);
				// Compare-and-remove: only drop the entries if they still belong to THIS
				// session. A same-peer reconnection may have already overwritten them with
				// its own (newer) sid; removing unconditionally would kill the live one.
				// Keyed by sid now: this entry is uniquely ours, so a plain remove() is
				// correct — a same-DEVICE co-op session has its OWN sid key and is untouched.
				incoming.lock().unwrap().remove(&sid);
				// Before host_out goes: the call's capture writes into it.
				crate::call::session_gone(&app_h, crate::call::CallKey::Host(sid));
				host_out.lock().unwrap().remove(&sid);
				tracing::info!(%peer, "session disconnected");
				// Drop this session's row from the connections window's list; close the
				// window once the LAST connection ends. peer_still_live = any OTHER active
				// session sharing this device (couch co-op), used to refcount the per-device
				// identity cache so a co-op sibling's teardown keeps our name/avatar.
				let (removed, peer_still_live, conns_emptied) = {
					let mut g = active.lock().unwrap();
					let removed = g.remove(&sid).is_some();
					let peer_still_live = g.values().any(|ci| ci.peer == peer);
					(removed, peer_still_live, g.is_empty())
				};
				if removed && !peer_still_live {
					// Last session for this device left — release its cached ~50-70 KB
					// avatar data-URL + name; a reconnect re-pushes them.
					peer_meta.lock().unwrap().remove(&peer);
				}
				if conns_emptied {
					crate::connections::close(&app_h);
					hosting_priority(false);
				}
				// Stop this session's screen capture — closes the portal session so
				// KDE/GNOME stops showing "screen is being shared".
				#[cfg(target_os = "linux")]
				{
					// Bump FIRST: an in-flight capture::start (portal dialog can take
					// seconds) then sees the stale generation and stops its fresh
					// capture instead of storing it into this dead session.
					cap_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
					let cap = cap_slot.lock().unwrap().take();
					if let Some(cap) = cap {
						cap.stop().await;
					}
				}
				// Tell the UI "disconnected" (carrying this session's sid) when we actually
				// held the slot. The Connections window keys rows by sid, so this drops only
				// THIS session's row — a same-device co-op session's row survives.
				if removed {
					let _ = app_h.emit(
						"session",
						SessionEvent {
							kind: "disconnected".into(),
							peer,
							sid,
							detail: String::new(),
						},
					);
				}
			});
			// Track this session task so the next go_online can abort it (releasing the
			// strong Arc<Node> it holds). Prune already-finished handles first so the
			// list cannot grow without bound across many short-lived connections.
			{
				let mut tasks = session_tasks.lock().unwrap();
				tasks.retain(|h| !h.is_finished());
				tasks.push(session_handle);
			}
		}
	});

	// Node + serve loop go live BEFORE registering: LAN discovery already
	// announces this host (started pre-register, by design), so direct LAN
	// connects must find a consumer behind `next_incoming()` even when the
	// relay is unreachable — otherwise the documented offline-LAN flow hangs
	// every connecting client at auth.
	*state.node.lock().unwrap() = Some(node.clone());
	// Never let a replaced serve task live on: it holds a strong Arc<Node> (see
	// AppState::go_online_lock).
	if let Some(old) = state.serve_task.lock().unwrap().replace(serve_handle) {
		old.abort();
	}

	// Register with the relay. If it's unreachable we stay "offline" for the UI
	// (the Err) but keep the node + serve loop + LAN discovery running so
	// same-network devices still appear AND can connect.
	let id = match node.register().await {
		Ok(id) => id,
		// v4 relay auth: the relay wants a credential we don't (yet) have. Report exactly
		// which factors are still missing so the UI prompts for just those and retries.
		Err(pulsar_core::ConnError::RelayAuthRequired { password, totp }) => {
			tracing::info!(password, totp, "relay requires authentication — prompting");
			return Err(format!("RELAY_AUTH_REQUIRED:{password}:{totp}"));
		}
		Err(pulsar_core::ConnError::RelayAuthFailed) => {
			tracing::warn!("relay authentication failed (wrong password / 2FA)");
			return Err("RELAY_AUTH_FAILED".to_string());
		}
		Err(pulsar_core::ConnError::RelayAuthThrottled) => {
			tracing::warn!("the relay checks no logins from this address for now (too many failed ones)");
			return Err("RELAY_AUTH_THROTTLED".to_string());
		}
		Err(pulsar_core::ConnError::RelayFull) => {
			tracing::warn!("the relay takes no more devices from this address");
			return Err("RELAY_FULL".to_string());
		}
		Err(e) => {
			tracing::info!(error = %e, "relay unreachable — staying offline, LAN discovery + serving still active");
			return Err(e.to_string());
		}
	};
	tracing::info!(%id, "go_online: registered with relay");
	crate::shared_mode::lease::note_registered(&id.grouped());
	// The relay hands back a durable ACCESS KEY the first time this device satisfies its
	// password/2FA prompt. Persist it against the relay address so every later launch
	// registers silently — the prompt is a once-per-device event, not a stored password.
	if let Some(key) = node.issued_relay_key().await {
		let path = config_path(&app);
		let mut guard = state.config.lock().unwrap();
		let relay_addr = guard.relay.clone();
		// Seat host: the service stores the key (DPAPI); never a config.json in the seat dir.
		if crate::seat::relay_key_issued(&key) {
			guard.set_relay_key(&relay_addr, Some(key));
			drop(guard);
			tracing::info!("relay access key handed to the Pulsar Split service");
		} else {
		guard.set_relay_key(&relay_addr, Some(key));
		let snapshot = guard.clone();
		drop(guard);
		if let Err(e) = snapshot.save(&path) {
			tracing::warn!(error = %e, "could not persist the relay access key");
		} else {
			tracing::info!("relay access key stored — this device won't be prompted again");
		}
		}
	}
	// Tell the UI whether this relay advertises E2E as required (v4). Pulsar always
	// encrypts, so this only drives a "relay forces E2E" lock indicator in Settings.
	let _ = app.emit("relay-e2e", node.relay_e2e_required().await);
	// Now that we have a relay id, advertise it on the LAN too.
	if let Some(d) = &discovery {
		d.set_id(Some(id)).await;
	}

	// Watch for an ID ROTATION: a full relay restart loses its pubkey→id map and
	// re-registration mints a DIFFERENT 9-digit id. Without this the Home screen
	// and the LAN beacon keep advertising the dead old id forever (connects fail
	// with TargetOffline) until the user toggles offline/online. Re-advertise the
	// new id to both. Holds a Weak<Node> + the id-change signal handle so it does
	// NOT pin the node alive: it exits when go_online tears the node down (the next
	// call's `state.node.take()` drops the last strong ref → upgrade() fails).
	{
		let id_signal = node.id_changed_handle();
		let weak = std::sync::Arc::downgrade(&node);
		let watch_app = app.clone();
		let watch_disc = discovery.clone();
		tokio::spawn(async move {
			loop {
				id_signal.notified().await;
				let Some(n) = weak.upgrade() else { return };
				let new_id = n.self_id().await;
				drop(n);
				let Some(new_id) = new_id else { continue };
				tracing::warn!(id = %new_id, "relay reissued a new device ID — re-advertising");
				if let Some(d) = &watch_disc {
					d.set_id(Some(new_id)).await;
				}
				let _ = watch_app.emit("node-id", new_id.grouped());
			}
		});
	}

	// Watch for a post-registration INCOMPATIBLE VERSION: the relay was redeployed
	// with a newer protocol version while this node was already online. The node is
	// stranded (every heartbeat and re-register attempt will be refused). Surface
	// "update required" to the UI and go offline cleanly so the user sees the error
	// instead of silently advertising a dead id. Same Weak<Node> pattern: exits when
	// go_online tears the node down (next call's `state.node.take()` drops it).
	{
		let ver_signal = node.version_error_handle();
		let weak = std::sync::Arc::downgrade(&node);
		let watch_app = app.clone();
		let watch_disc = discovery.clone();
		tokio::spawn(async move {
			ver_signal.notified().await;
			// If the node is already gone (normal go_online teardown), nothing to do.
			if weak.upgrade().is_none() {
				return;
			}
			tracing::warn!(
				"relay rejected re-registration: incompatible protocol version — going offline"
			);
			// Clear the relay id from the LAN beacon so it stops advertising a dead id.
			if let Some(d) = &watch_disc {
				d.set_id(None).await;
			}
			// Perform the same deterministic teardown that go_online does at its top so
			// the serve task, all per-session tasks, and the node (with its UDP socket +
			// heartbeat) are actually released — not just the AppState strong reference.
			// A bare node.take() only drops ONE Arc while serve_handle and every live
			// session task each hold their own strong clone; those keep the heartbeat
			// pinging an incompatible relay and the UDP socket bound indefinitely.
			teardown_node(&watch_app.state::<AppState>()).await;
			// Emit the version-error event — the UI sets online=false and shows the
			// "update required" message (same text as the initial-register path).
			let _ = watch_app.emit("node-version-error", ());
		});
	}

	Ok(id.grouped())
}

/// Abort the serve loop + every per-session task (awaited, so their `Arc<Node>` clones are
/// really gone) and drop the node.
async fn teardown_node(state: &AppState) {
	let mut teardown_handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
	if let Some(h) = state.serve_task.lock().unwrap().take() {
		h.abort();
		teardown_handles.push(h);
	}
	for h in state.session_tasks.lock().unwrap().drain(..) {
		h.abort();
		teardown_handles.push(h);
	}
	for h in teardown_handles {
		let _ = h.await;
	}
	// Second drain — close the teardown-accept race: after serve_task has been
	// awaited its last synchronous accept→spawn may have pushed a new handle.
	let late_handles: Vec<_> = state.session_tasks.lock().unwrap().drain(..).collect();
	for h in late_handles {
		h.abort();
		let _ = h.await;
	}
	let _ = state.node.lock().unwrap().take();
}

/// Whether the LAN beacon must stay silent: in gaming mode (a pure client, not connectable) and
/// while unattended access is on. An unattended host needs no password and no approval, and the
/// beacon carries the node's address + port, which is all a typed direct connect needs — so on a
/// shared network (café, hotel, office) announcing it would hand control to anyone there. Clients
/// that know its id still reach it over the LAN: the relay rendezvous carries both sides' LAN
/// candidates, so the punch picks the direct LAN path. It only leaves the LAN lists.
pub(crate) fn beacon_silent(app: &AppHandle) -> bool {
	let state = app.state::<AppState>();
	state
		.hosting_disabled
		.load(std::sync::atomic::Ordering::Relaxed)
		|| state.config.lock().unwrap().unattended_access
}

/// Re-apply the beacon's name and silence after a settings change (device name, unattended
/// access) or a serve-gate change.
pub(crate) async fn refresh_beacon(app: &AppHandle) {
	let state = app.state::<AppState>();
	let disc = state.discovery.lock().unwrap().clone();
	let Some(d) = disc else { return };
	let name = crate::util::beacon_name(&state.config.lock().unwrap().device_name);
	d.set_paused(beacon_silent(app));
	d.set_name(name).await;
}

/// Take this host fully offline (shared mode: the session lost the machine-wide host lease,
/// another session's Pulsar takes over with the same identity). Caller holds
/// `AppState::go_online_lock`. Silences + drops the LAN beacon too, so two instances never
/// announce the same key.
pub(crate) async fn go_offline(app: &AppHandle) {
	let state = app.state::<AppState>();
	let disc = state.discovery.lock().unwrap().take();
	if let Some(d) = disc {
		d.set_id(None).await;
		d.set_paused(true);
	}
	teardown_node(&state).await;
	handlers::reset_redirect_all();
	crate::auth::preauth::clear_all();
	state
		.node_port
		.store(0, std::sync::atomic::Ordering::SeqCst);
	let _ = app.emit("node-port", 0u16);
}
