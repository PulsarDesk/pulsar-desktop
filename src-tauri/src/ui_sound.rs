//! Navigation sounds of the couch interface (gaming mode's TV launcher): a soft tick when the
//! controller focus moves, a rising pair on select, a falling pair on back, a short sweep on a
//! tab change. Played natively through SDL3 (`pcm_out`), so there are no webview autoplay
//! rules in the way (a pad press is not a "user gesture" to the webview) and every OS sounds
//! the same. The tones are synthesized: no audio assets to license.
//!
//! [`Cue::Startup`] is the couch splash's sound: a calm low swell (breath of noise into a soft
//! E major 9 chord over a sub, one quiet high tone on top, ~2.2 s); see [`render_startup`].
//! Every cue plays at the volume the UI passes (the settings' interface volume).
//!
//! One worker thread owns the output: it opens the device on the first cue and closes it after
//! [`IDLE`] without one, so an idle Pulsar holds no audio device. A new cue cuts the one still
//! playing (fast scrolling must not pile ticks up).

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::pcm_out::PcmOut;

const RATE: f32 = 48_000.0;
/// The output closes after this long without a cue.
const IDLE: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cue {
	Move,
	Select,
	Back,
	Page,
	Startup,
}

impl Cue {
	fn parse(s: &str) -> Option<Cue> {
		Some(match s {
			"move" => Cue::Move,
			"select" => Cue::Select,
			"back" => Cue::Back,
			"page" => Cue::Page,
			"startup" => Cue::Startup,
			_ => return None,
		})
	}
}

/// One note: start / end frequency (a glide when they differ), length, peak level (0-1).
struct Note(f32, f32, f32, f32);

fn notes(cue: Cue) -> &'static [Note] {
	match cue {
		Cue::Move => &[Note(1980.0, 1980.0, 0.022, 0.07)],
		Cue::Select => &[Note(1046.5, 1046.5, 0.045, 0.11), Note(1568.0, 1568.0, 0.07, 0.11)],
		Cue::Back => &[Note(1318.5, 1318.5, 0.045, 0.1), Note(880.0, 880.0, 0.07, 0.1)],
		// Two short rising steps: as present as Select, but a swipe rather than a press.
		Cue::Page => &[Note(880.0, 1108.7, 0.05, 0.12), Note(1318.5, 1480.0, 0.06, 0.1)],
		Cue::Startup => &[],
	}
}

/// One voice of the startup sound: start (s), frequency (Hz), length (s), attack (s), peak
/// level. Each voice is a pair of sines detuned by a few cents (a slow, soft chorus).
struct Voice(f32, f32, f32, f32, f32);

/// The couch splash's sound, s16le 48 kHz mono: a calm, low swell rather than a jingle — an
/// airy breath of filtered noise rising into a soft E major 9 chord with a sub under it, and
/// one quiet high tone ringing out over the top (~2.2 s). Slow attacks, no stepping notes.
fn render_startup() -> Vec<u8> {
	const V: &[Voice] = &[
		// Sub and the open chord (E2 B2 G#3 D#4 F#4), swelling in together.
		Voice(0.00, 82.41, 2.1, 0.55, 0.20),
		Voice(0.05, 123.47, 2.0, 0.50, 0.10),
		Voice(0.10, 207.65, 1.9, 0.50, 0.06),
		Voice(0.15, 311.13, 1.8, 0.50, 0.04),
		Voice(0.20, 369.99, 1.7, 0.50, 0.035),
		// The high tone (B5), late and quiet.
		Voice(0.55, 987.77, 1.6, 0.08, 0.025),
	];
	const DETUNE: f32 = 1.0035; // ~6 cents
	let total = V.iter().map(|v| v.0 + v.2).fold(0.0f32, f32::max);
	let len = (RATE * total) as usize + 1;
	let mut mix = vec![0.0f32; len];
	for &Voice(start, f, secs, attack, level) in V {
		let at = (RATE * start) as usize;
		let n = (RATE * secs) as usize;
		let a = (RATE * attack) as usize;
		let (mut p1, mut p2) = (0.0f32, 0.0f32);
		for i in 0..n {
			p1 += std::f32::consts::TAU * f / RATE;
			p2 += std::f32::consts::TAU * f * DETUNE / RATE;
			let t = i as f32 / n as f32;
			// Smooth rise, then a long cosine fall to exactly zero.
			let rise = if i < a { 0.5 - 0.5 * (std::f32::consts::PI * i as f32 / a as f32).cos() } else { 1.0 };
			let fall = 0.5 + 0.5 * (std::f32::consts::PI * t).cos();
			mix[at + i] += (p1.sin() + p2.sin()) * 0.5 * rise * fall * level;
		}
	}
	// The breath: noise through a one-pole low-pass whose cutoff opens then closes (0-0.9 s).
	let mut seed: u32 = 0x9e37_79b9;
	let mut lp = 0.0f32;
	let n = (RATE * 0.9) as usize;
	for (i, m) in mix.iter_mut().enumerate().take(n) {
		seed ^= seed << 13;
		seed ^= seed >> 17;
		seed ^= seed << 5;
		let white = (seed as f32 / u32::MAX as f32) * 2.0 - 1.0;
		let t = i as f32 / n as f32;
		let shape = (std::f32::consts::PI * t).sin();
		let cutoff = 200.0 + 2600.0 * shape;
		let k = 1.0 - (-std::f32::consts::TAU * cutoff / RATE).exp();
		lp += k * (white - lp);
		*m += lp * shape * shape * 0.05;
	}
	let mut out = Vec::with_capacity(len * 2);
	for v in mix {
		let s = (v.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
		out.extend_from_slice(&s.to_le_bytes());
	}
	out
}

/// s16le 48 kHz mono PCM of `cue`: each note a sine with a touch of its octave (a rounder,
/// less "beep" tone), a 2 ms attack and an exponential decay to silence.
pub fn render(cue: Cue) -> Vec<u8> {
	if cue == Cue::Startup {
		return render_startup();
	}
	let mut out = Vec::new();
	for &Note(f0, f1, secs, level) in notes(cue) {
		let n = (RATE * secs) as usize;
		let attack = (RATE * 0.002) as usize;
		let mut phase = 0.0f32;
		for i in 0..n {
			let t = i as f32 / n as f32;
			let f = f0 + (f1 - f0) * t;
			phase += std::f32::consts::TAU * f / RATE;
			let env = (i as f32 / attack as f32).min(1.0) * (-5.0 * t).exp();
			let v = (phase.sin() + 0.25 * (2.0 * phase).sin()) / 1.25 * env * level;
			let s = (v.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
			out.extend_from_slice(&s.to_le_bytes());
		}
	}
	out
}

/// A cue and its volume (0-1).
type Play = (Cue, f32);

fn worker() -> &'static Mutex<Sender<Play>> {
	static TX: OnceLock<Mutex<Sender<Play>>> = OnceLock::new();
	TX.get_or_init(|| {
		let (tx, rx) = mpsc::channel();
		std::thread::Builder::new()
			.name("ui-sound".into())
			.spawn(move || run(rx))
			.ok();
		Mutex::new(tx)
	})
}

/// `pcm` (s16le) scaled by `vol`.
fn scaled(pcm: &[u8], vol: f32) -> Vec<u8> {
	pcm.chunks_exact(2)
		.flat_map(|b| ((i16::from_le_bytes([b[0], b[1]]) as f32 * vol) as i16).to_le_bytes())
		.collect()
}

fn run(rx: Receiver<Play>) {
	let pcm: Vec<(Cue, Vec<u8>)> = [Cue::Move, Cue::Select, Cue::Back, Cue::Page, Cue::Startup]
		.into_iter()
		.map(|c| (c, render(c)))
		.collect();
	let mut out: Option<PcmOut> = None;
	loop {
		match rx.recv_timeout(IDLE) {
			Ok((cue, vol)) => {
				if out.is_none() {
					out = PcmOut::open();
				}
				if let (Some(o), Some((_, data))) = (out.as_mut(), pcm.iter().find(|(c, _)| *c == cue)) {
					o.clear();
					if vol >= 0.999 {
						o.push(data, false);
					} else {
						o.push(&scaled(data, vol), false);
					}
				}
			}
			Err(RecvTimeoutError::Timeout) => out = None,
			Err(RecvTimeoutError::Disconnected) => return,
		}
	}
}

/// Play a couch cue (`move` / `select` / `back` / `page` / `startup`) at `volume` (0-100,
/// absent = full). Fire and forget.
#[tauri::command]
pub(crate) fn ui_sound(cue: String, volume: Option<u8>) {
	let Some(cue) = Cue::parse(&cue) else { return };
	let vol = volume.map_or(1.0, |v| v.min(100) as f32 / 100.0);
	if vol <= 0.0 {
		return;
	}
	if let Ok(tx) = worker().lock() {
		let _ = tx.send((cue, vol));
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn cues_are_short_and_end_silent() {
		for c in [Cue::Move, Cue::Select, Cue::Back, Cue::Page] {
			let pcm = render(c);
			let ms = pcm.len() / 96;
			assert!((15..=150).contains(&ms), "{c:?}: {ms} ms");
			let last = i16::from_le_bytes([pcm[pcm.len() - 2], pcm[pcm.len() - 1]]);
			assert!(last.abs() < 600, "{c:?} ends at {last}");
		}
	}

	#[test]
	fn startup_is_short_and_ends_silent() {
		let pcm = render(Cue::Startup);
		let ms = pcm.len() / 96;
		assert!((1500..=2600).contains(&ms), "{ms} ms");
		let last = i16::from_le_bytes([pcm[pcm.len() - 2], pcm[pcm.len() - 1]]);
		assert!(last.abs() < 200, "ends at {last}");
		assert_eq!(scaled(&pcm, 0.5).len(), pcm.len());
	}

	#[test]
	fn parse_names() {
		assert_eq!(Cue::parse("move"), Some(Cue::Move));
		assert_eq!(Cue::parse("page"), Some(Cue::Page));
		assert_eq!(Cue::parse("boom"), None);
	}

	/// `PULSAR_WAV=<path> cargo test -p pulsar-tauri --lib ui_sound::tests::write_startup_wav`
	/// writes the start sound to a WAV to listen to.
	#[test]
	fn write_startup_wav() {
		let Ok(path) = std::env::var("PULSAR_WAV") else { return };
		let pcm = render(Cue::Startup);
		let mut w = Vec::new();
		w.extend_from_slice(b"RIFF");
		w.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
		w.extend_from_slice(b"WAVEfmt ");
		w.extend_from_slice(&16u32.to_le_bytes());
		w.extend_from_slice(&1u16.to_le_bytes());
		w.extend_from_slice(&1u16.to_le_bytes());
		w.extend_from_slice(&48_000u32.to_le_bytes());
		w.extend_from_slice(&96_000u32.to_le_bytes());
		w.extend_from_slice(&2u16.to_le_bytes());
		w.extend_from_slice(&16u16.to_le_bytes());
		w.extend_from_slice(b"data");
		w.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
		w.extend_from_slice(&pcm);
		std::fs::write(path, w).unwrap();
	}
}
