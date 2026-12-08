//! "Test" for the split set-up's device picker: a short chime on one output device, and a
//! live level meter for one microphone (event `mic-level`). Both open their own SDL3 stream
//! on the named device, so they work with no session running and never touch a session's
//! own audio.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::audio_devices::{self as devs, Kind};

const RATE: f32 = 48_000.0;

/// Two rising notes (E5 → A5) with soft edges, s16le mono 48 kHz.
fn chime() -> Vec<u8> {
	let mut out = Vec::new();
	for (freq, ms) in [(659.25_f32, 180usize), (880.0, 260)] {
		let n = (RATE as usize * ms) / 1000;
		for i in 0..n {
			let t = i as f32 / RATE;
			// 8 ms attack, exponential decay: a bell, not a beep.
			let attack = (i as f32 / (RATE * 0.008)).min(1.0);
			let decay = (-(t / (ms as f32 / 1000.0)) * 3.0).exp();
			let v = (2.0 * std::f32::consts::PI * freq * t).sin() * attack * decay * 0.35;
			out.extend_from_slice(&((v * 32_767.0) as i16).to_le_bytes());
		}
	}
	out
}

/// Play the test chime on the output `name`. Errors when that device is not present.
#[tauri::command]
pub(crate) async fn test_speaker(name: String) -> Result<(), String> {
	tokio::task::spawn_blocking(move || {
		let mut out = crate::pcm_out::PcmOut::open_named(&name).ok_or_else(|| format!("output not found: {name}"))?;
		out.push(&chime(), false);
		// Keep the stream open until the chime has played.
		let end = Instant::now() + Duration::from_millis(1500);
		while out.queued_ms() > 0 && Instant::now() < end {
			std::thread::sleep(Duration::from_millis(30));
		}
		std::thread::sleep(Duration::from_millis(80));
		Ok(())
	})
	.await
	.map_err(|e| e.to_string())?
}

/// One meter reading: `level` 0..1 (peak, with a perceptual curve).
#[derive(Clone, Serialize)]
struct MicLevel {
	name: String,
	level: f32,
}

/// The running meter's generation; a new start or a stop ends the previous one.
static METER: AtomicU64 = AtomicU64::new(0);

/// A peak (0..1 of full scale) shown on a dB-like curve so speech fills the bar.
pub(crate) fn meter_level(peak: f32) -> f32 {
	if peak <= 0.0 {
		return 0.0;
	}
	// -60 dB → 0, 0 dB → 1.
	let db = 20.0 * peak.log10();
	((db + 60.0) / 60.0).clamp(0.0, 1.0)
}

/// Start (`on`) / stop the level meter of microphone `name`. While on it emits `mic-level`
/// about 20 times a second; it stops by itself after 60 s.
#[tauri::command]
pub(crate) fn mic_meter(app: AppHandle, name: String, on: bool) -> Result<(), String> {
	let gen = METER.fetch_add(1, Ordering::SeqCst) + 1;
	if !on {
		return Ok(());
	}
	if !devs::ensure_sdl() {
		return Err("audio unavailable".into());
	}
	let id = devs::devices(Kind::Mic).and_then(|l| devs::resolve(&name, &l)).ok_or_else(|| format!("microphone not found: {name}"))?;
	std::thread::Builder::new()
		.name("mic-meter".into())
		.spawn(move || run_meter(app, name, id, gen))
		.map_err(|e| e.to_string())?;
	Ok(())
}

fn run_meter(app: AppHandle, name: String, id: u32, gen: u64) {
	use sdl3_sys::audio::*;
	let spec = SDL_AudioSpec { format: SDL_AUDIO_S16LE, channels: 1, freq: 48_000 };
	// SAFETY: plain SDL3 calls; AUDIO is initialized (ensure_sdl). The stream is owned here
	// and destroyed before returning.
	let stream = unsafe { SDL_OpenAudioDeviceStream(SDL_AudioDeviceID(id), &spec, None, std::ptr::null_mut()) };
	if stream.is_null() {
		tracing::debug!(%name, err = %devs::sdl_error(), "mic meter: open failed");
		let _ = app.emit("mic-level", MicLevel { name, level: -1.0 });
		return;
	}
	unsafe { SDL_ResumeAudioStreamDevice(stream) };
	let end = Instant::now() + Duration::from_secs(60);
	let mut buf = [0u8; 9600];
	while METER.load(Ordering::SeqCst) == gen && Instant::now() < end {
		std::thread::sleep(Duration::from_millis(50));
		let mut peak = 0i32;
		loop {
			// SAFETY: `stream` is live; SDL writes at most `buf.len()` bytes.
			let got = unsafe {
				if SDL_GetAudioStreamAvailable(stream) <= 0 {
					break;
				}
				SDL_GetAudioStreamData(stream, buf.as_mut_ptr().cast(), buf.len() as i32)
			};
			if got <= 0 {
				break;
			}
			for c in buf[..got as usize].chunks_exact(2) {
				peak = peak.max((i16::from_le_bytes([c[0], c[1]]) as i32).abs());
			}
		}
		let level = meter_level(peak as f32 / 32_768.0);
		let _ = app.emit("mic-level", MicLevel { name: name.clone(), level });
	}
	// SAFETY: owned above, not used after this.
	unsafe { SDL_DestroyAudioStream(stream) };
	let _ = app.emit("mic-level", MicLevel { name, level: 0.0 });
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn chime_is_short_and_not_clipped() {
		let c = chime();
		let ms = c.len() / 96;
		assert!((400..500).contains(&ms), "{ms} ms");
		let peak = c.chunks_exact(2).map(|s| (i16::from_le_bytes([s[0], s[1]]) as i32).abs()).max().unwrap();
		assert!(peak > 8_000 && peak < 20_000, "peak {peak}");
	}

	#[test]
	fn meter_curve() {
		assert_eq!(meter_level(0.0), 0.0);
		assert_eq!(meter_level(1.0), 1.0);
		assert!((meter_level(0.001) - 0.0).abs() < 1e-6); // -60 dB
		assert!((meter_level(0.1) - 2.0 / 3.0).abs() < 1e-3); // -20 dB
	}
}
