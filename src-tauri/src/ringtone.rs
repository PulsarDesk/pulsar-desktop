//! The ringtone of an incoming voice call (`call`), played natively (SDL3 via `pcm_out`) so it
//! rings with no window on screen and no webview autoplay rules in the way.
//!
//! The choice lives in the webview's settings (`ui.ringtone`, `ui.ringtonePath`) and is pushed
//! here with `set_ringtone` at start and on every change. Built-in tones are synthesized (no
//! audio assets to license); a custom file is decoded in-process with symphonia (MP3, AAC /
//! M4A, ALAC, FLAC, Vorbis, WAV, AIFF, CAF; Ogg Opus through libopus) once to 48 kHz mono PCM
//! (the first [`CUSTOM_MAX_SECS`] seconds) and cached. Anything else (WMA, …) goes through the
//! ffmpeg CLI only when the user has one; otherwise the classic tone plays.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A custom file is cut here.
const CUSTOM_MAX_SECS: u32 = 40;
/// Silence between two plays of a custom file.
const CUSTOM_GAP_MS: usize = 800;
/// A ring stops on its own after this long (the call layer times out sooner).
const MAX_RING: Duration = Duration::from_secs(60);
/// A preview plays at most this long.
const PREVIEW: Duration = Duration::from_secs(6);

/// The built-in tones, as the settings name them.
pub const TONES: &[&str] = &["classic", "chime", "pulse", "none", "custom"];

struct Pref {
	tone: String,
	path: String,
	/// The ffmpeg CLI for formats symphonia lacks; `None` = not available.
	ffmpeg: Option<String>,
	/// (path, decoded PCM) of the last custom file decoded.
	cache: Option<(String, Arc<Vec<u8>>)>,
}

static PREF: Mutex<Pref> =
	Mutex::new(Pref { tone: String::new(), path: String::new(), ffmpeg: None, cache: None });

fn pref() -> std::sync::MutexGuard<'static, Pref> {
	PREF.lock().unwrap_or_else(|e| e.into_inner())
}

/// The settings' choice (`tone` one of [`TONES`], `path` the custom file). `ffmpeg` = the CLI
/// fallback for formats the native decoder lacks, when there is one.
pub fn set(tone: &str, path: &str, ffmpeg: Option<String>) {
	let mut p = pref();
	p.tone = if TONES.contains(&tone) { tone.to_string() } else { "classic".into() };
	p.path = path.trim().to_string();
	p.ffmpeg = ffmpeg;
}

/// A playing ringtone; dropping it stops the sound within ~20 ms.
pub struct Ringer {
	stop: Arc<AtomicBool>,
}

impl Drop for Ringer {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::SeqCst);
	}
}

/// Ring with the chosen tone until the returned handle is dropped (or [`MAX_RING`]).
pub fn ring() -> Ringer {
	let (tone, path) = {
		let p = pref();
		(p.tone.clone(), p.path.clone())
	};
	start(tone, path, MAX_RING)
}

/// The one preview playing (a new one replaces it).
static PREVIEWING: Mutex<Option<Ringer>> = Mutex::new(None);

/// Settings → "Play": `tone`/`path` as currently picked (not yet pushed with `set`).
pub fn preview(tone: &str, path: &str) {
	let r = start(tone.to_string(), path.to_string(), PREVIEW);
	*PREVIEWING.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
}

pub fn stop_preview() {
	PREVIEWING.lock().unwrap_or_else(|e| e.into_inner()).take();
}

fn start(tone: String, path: String, max: Duration) -> Ringer {
	let stop = Arc::new(AtomicBool::new(false));
	let flag = stop.clone();
	let spawned = std::thread::Builder::new().name("ringtone".into()).spawn(move || {
		if tone == "none" {
			return;
		}
		let cycle = match tone.as_str() {
			"custom" => custom_pcm(&path).unwrap_or_else(|| Arc::new(synth("classic"))),
			t => Arc::new(synth(t)),
		};
		play_loop(&cycle, &flag, max);
	});
	if let Err(e) = spawned {
		tracing::warn!("ringtone: thread failed to start: {e}");
	}
	Ringer { stop }
}

/// Feed `cycle` to the output again and again, ~200 ms ahead, until stopped or `max`.
fn play_loop(cycle: &[u8], stop: &AtomicBool, max: Duration) {
	if cycle.is_empty() {
		return;
	}
	let Some(mut out) = crate::pcm_out::PcmOut::open() else {
		tracing::warn!("ringtone: no output device opens");
		return;
	};
	let until = Instant::now() + max;
	let mut pos = 0usize;
	// 20 ms per push.
	const STEP: usize = 1920;
	while !stop.load(Ordering::SeqCst) && Instant::now() < until {
		while out.queued_ms() < 200 {
			let end = (pos + STEP).min(cycle.len());
			out.push(&cycle[pos..end], false);
			pos = if end >= cycle.len() { 0 } else { end };
		}
		std::thread::sleep(Duration::from_millis(15));
	}
	// Dropping `out` cuts what is still queued: a stop is immediate.
}

/// The custom file decoded (cached by path); `None` when it is unset or unreadable (the caller
/// falls back to the classic tone).
fn custom_pcm(path: &str) -> Option<Arc<Vec<u8>>> {
	let path = path.trim();
	if path.is_empty() {
		return None;
	}
	let ffmpeg = {
		let p = pref();
		if let Some((cp, pcm)) = &p.cache {
			if cp == path {
				return Some(pcm.clone());
			}
		}
		p.ffmpeg.clone()
	};
	let mut pcm = match decode_file(std::path::Path::new(path)) {
		Ok(pcm) if pcm.len() > 9600 => pcm,
		r => {
			let why = r.err().unwrap_or_else(|| "no sound".into());
			let Some(ffmpeg) = ffmpeg else {
				tracing::warn!(%path, "ringtone: the custom file does not decode ({why}) — the classic tone plays");
				return None;
			};
			tracing::info!(%path, "ringtone: native decode failed ({why}), trying the ffmpeg CLI");
			decode_ffmpeg(&ffmpeg, path)?
		}
	};
	pcm.truncate(pcm.len() & !1);
	pcm.extend(std::iter::repeat_n(0u8, CUSTOM_GAP_MS * 96));
	let pcm = Arc::new(pcm);
	pref().cache = Some((path.to_string(), pcm.clone()));
	Some(pcm)
}

/// Decode the first [`CUSTOM_MAX_SECS`] of an audio file to s16le 48 kHz mono, in-process.
fn decode_file(path: &std::path::Path) -> Result<Vec<u8>, String> {
	use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
	use symphonia::core::codecs::audio::AudioDecoderOptions;
	use symphonia::core::errors::Error;
	use symphonia::core::formats::probe::Hint;
	use symphonia::core::formats::{FormatOptions, TrackType};
	use symphonia::core::io::MediaSourceStream;
	use symphonia::core::meta::MetadataOptions;

	let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
	let mss = MediaSourceStream::new(Box::new(file), Default::default());
	let mut hint = Hint::new();
	if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
		hint.with_extension(ext);
	}
	let mut format = symphonia::default::get_probe()
		.probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
		.map_err(|e| format!("unknown format: {e}"))?;
	let track = format.default_track(TrackType::Audio).ok_or("no audio track")?;
	let id = track.id;
	let params = track.codec_params.as_ref().and_then(|p| p.audio()).ok_or("no audio parameters")?.clone();

	enum Dec {
		Sym(Box<dyn symphonia::core::codecs::audio::AudioDecoder>),
		Opus(opus::Decoder, usize),
	}
	let mut dec = if params.codec == CODEC_ID_OPUS {
		let ch = params.channels.as_ref().map_or(2, |c| c.count()).clamp(1, 2);
		let d = opus::Decoder::new(48_000, if ch == 1 { opus::Channels::Mono } else { opus::Channels::Stereo })
			.map_err(|e| e.to_string())?;
		Dec::Opus(d, ch)
	} else {
		Dec::Sym(
			symphonia::default::get_codecs()
				.make_audio_decoder(&params, &AudioDecoderOptions::default())
				.map_err(|e| format!("unsupported codec: {e}"))?,
		)
	};

	// Mono f32 at the source rate.
	let mut mono: Vec<f32> = Vec::new();
	let mut rate = params.sample_rate.unwrap_or(48_000);
	let mut interleaved: Vec<f32> = Vec::new();
	loop {
		if mono.len() as u64 >= rate as u64 * CUSTOM_MAX_SECS as u64 {
			break;
		}
		let packet = match format.next_packet() {
			Ok(Some(p)) => p,
			Ok(None) => break,
			Err(Error::IoError(_)) => break, // truncated file: keep what decoded
			Err(e) => return Err(e.to_string()),
		};
		if packet.track_id != id {
			continue;
		}
		match &mut dec {
			Dec::Sym(d) => match d.decode(&packet) {
				Ok(buf) => {
					rate = buf.spec().rate();
					let ch = buf.num_planes().max(1);
					interleaved.resize(buf.samples_interleaved(), 0.0);
					buf.copy_to_slice_interleaved(&mut interleaved);
					mono.extend(interleaved.chunks_exact(ch).map(|f| f.iter().sum::<f32>() / ch as f32));
				}
				Err(Error::DecodeError(_)) => continue,
				Err(e) => return Err(e.to_string()),
			},
			Dec::Opus(d, ch) => {
				rate = 48_000;
				let mut out = vec![0f32; 5760 * *ch];
				if let Ok(n) = d.decode_float(&packet.data, &mut out, false) {
					mono.extend(out[..n * *ch].chunks_exact(*ch).map(|f| f.iter().sum::<f32>() / *ch as f32));
				}
			}
		}
	}
	if mono.is_empty() {
		return Err("no samples".into());
	}
	mono.truncate(rate as usize * CUSTOM_MAX_SECS as usize);
	Ok(to_s16_48k(&mono, rate))
}

/// Mono f32 at `rate` → s16le at 48 kHz (linear interpolation: plenty for a ringtone).
fn to_s16_48k(mono: &[f32], rate: u32) -> Vec<u8> {
	let rate = rate.max(1) as f64;
	let n = (mono.len() as f64 * 48_000.0 / rate) as usize;
	let mut out = Vec::with_capacity(n * 2);
	for i in 0..n {
		let t = i as f64 * rate / 48_000.0;
		let j = t as usize;
		let fr = (t - j as f64) as f32;
		let a = mono[j.min(mono.len() - 1)];
		let b = mono[(j + 1).min(mono.len() - 1)];
		let v = a + (b - a) * fr;
		out.extend_from_slice(&((v.clamp(-1.0, 1.0) * 32_767.0) as i16).to_le_bytes());
	}
	out
}

/// The ffmpeg CLI fallback (formats symphonia lacks).
fn decode_ffmpeg(ffmpeg: &str, path: &str) -> Option<Vec<u8>> {
	let mut cmd = std::process::Command::new(ffmpeg);
	cmd.args(["-hide_banner", "-loglevel", "error", "-i"])
		.arg(path)
		.args(["-vn", "-t", &CUSTOM_MAX_SECS.to_string(), "-f", "s16le", "-ac", "1", "-ar", "48000", "-"]);
	crate::process::no_window(&mut cmd);
	// The call is already ringing: a slow decoder gives way to the classic tone.
	match crate::replay::output_within(&mut cmd, Duration::from_secs(8)) {
		Ok(o) if o.status.success() && o.stdout.len() > 9600 => Some(o.stdout),
		Ok(_) => {
			tracing::warn!(%path, "ringtone: the custom file does not decode — the classic tone plays");
			None
		}
		Err(e) => {
			tracing::warn!(%path, "ringtone: ffmpeg gave nothing ({e}) — the classic tone plays");
			None
		}
	}
}

/// One cycle of a built-in tone (s16le 48 kHz mono), shared with mobile (`pulsar_core::call`).
pub fn synth(tone: &str) -> Vec<u8> {
	pulsar_core::call::tone_pcm(tone)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn built_in_tones_have_sound_and_a_pause() {
		for t in ["classic", "chime", "pulse"] {
			let pcm = synth(t);
			assert!(pcm.len() > 96 * 1500, "{t}: at least 1.5 s");
			assert_eq!(pcm.len() % 2, 0);
			let samples: Vec<i16> = pcm.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
			let peak = samples.iter().map(|v| v.unsigned_abs()).max().unwrap();
			assert!(peak > 5000, "{t}: audible (peak {peak})");
			// The cycle ends quiet, so looping it does not click.
			assert!(samples[samples.len() - 1].unsigned_abs() < 50, "{t}: ends in silence");
		}
		assert!(synth("none").is_empty());
	}

	/// A 44.1 kHz stereo 16-bit WAV of a 440 Hz tone, `secs` long.
	fn wav(secs: f32) -> Vec<u8> {
		let n = (44_100.0 * secs) as usize;
		let mut data = Vec::with_capacity(n * 4);
		for i in 0..n {
			let v = ((i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 16_000.0) as i16;
			data.extend_from_slice(&v.to_le_bytes());
			data.extend_from_slice(&v.to_le_bytes());
		}
		let mut f = Vec::new();
		f.extend_from_slice(b"RIFF");
		f.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
		f.extend_from_slice(b"WAVEfmt ");
		f.extend_from_slice(&16u32.to_le_bytes());
		f.extend_from_slice(&1u16.to_le_bytes()); // PCM
		f.extend_from_slice(&2u16.to_le_bytes());
		f.extend_from_slice(&44_100u32.to_le_bytes());
		f.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
		f.extend_from_slice(&4u16.to_le_bytes());
		f.extend_from_slice(&16u16.to_le_bytes());
		f.extend_from_slice(b"data");
		f.extend_from_slice(&(data.len() as u32).to_le_bytes());
		f.extend_from_slice(&data);
		f
	}

	#[test]
	fn a_wav_decodes_natively_to_48k_mono() {
		let p = std::env::temp_dir().join(format!("pulsar-ringtone-test-{}.wav", std::process::id()));
		std::fs::write(&p, wav(2.0)).unwrap();
		let pcm = decode_file(&p).unwrap();
		let _ = std::fs::remove_file(&p);
		// 2 s at 48 kHz mono s16 (± one sample of resampling).
		assert!((pcm.len() as i64 - 2 * 96_000).abs() <= 4, "{}", pcm.len());
		let s: Vec<i16> = pcm.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
		let peak = s.iter().map(|v| v.unsigned_abs()).max().unwrap();
		assert!((15_000..=16_500).contains(&peak), "peak {peak}");
		// 440 Hz: ~880 zero crossings a second.
		let zc = s.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
		assert!((1700..=1820).contains(&zc), "zero crossings {zc}");
	}

	#[test]
	fn a_long_file_is_cut() {
		let p = std::env::temp_dir().join(format!("pulsar-ringtone-long-{}.wav", std::process::id()));
		std::fs::write(&p, wav(CUSTOM_MAX_SECS as f32 + 3.0)).unwrap();
		let pcm = decode_file(&p).unwrap();
		let _ = std::fs::remove_file(&p);
		assert!(pcm.len() <= CUSTOM_MAX_SECS as usize * 96_000 + 4);
	}

	#[test]
	fn garbage_is_an_error_not_a_panic() {
		let p = std::env::temp_dir().join(format!("pulsar-ringtone-bad-{}.mp3", std::process::id()));
		std::fs::write(&p, b"not audio at all").unwrap();
		assert!(decode_file(&p).is_err());
		let _ = std::fs::remove_file(&p);
	}
}
