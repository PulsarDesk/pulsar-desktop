//! Pulsar's own volume: one level (0-100) over everything Pulsar plays on this computer — the
//! session's audio, a voice call and its ringtone (`pcm_out`), and the session audio routed
//! to a DualSense's headphones (on top of that pad's own level). macOS has no per-app mixer,
//! so without it a loud host (a PS5) could only be turned down with the system volume.
//!
//! Set from Settings → Display → Audio (`ui.masterVolume`, pushed with `set_master_volume`)
//! or from the in-session menu's Audio view (`ov set mvol N`, applied here at once and
//! persisted by the webview). Every running renderer gets `audio vol=N` so its slider
//! follows. The curve is the headphone bar's: 1 % = -40 dB, 100 % = 0 dB, 0 % = mute.

use std::sync::atomic::{AtomicU8, Ordering};

/// The level a fresh install plays at (unity: what Pulsar played before this control).
pub const DEFAULT: u8 = 100;
const RANGE_DB: f32 = 40.0;

static LEVEL: AtomicU8 = AtomicU8::new(DEFAULT);

/// The current level, 0-100.
pub fn level() -> u8 {
	LEVEL.load(Ordering::Relaxed)
}

/// Set the level (clamped to 0-100).
pub fn set(level: u8) {
	LEVEL.store(level.min(100), Ordering::Relaxed);
}

/// Linear gain for the current level.
pub fn gain() -> f32 {
	gain_of(level())
}

/// Linear gain for a level: 0 = mute, 1..=100 spans -40..0 dB.
pub fn gain_of(level: u8) -> f32 {
	match level.min(100) {
		0 => 0.0,
		100 => 1.0,
		v => 10f32.powf((v as f32 - 100.0) / 99.0 * RANGE_DB / 20.0),
	}
}

/// The renderer line that carries the level (`audio vol=N`).
pub fn render_line() -> String {
	format!("audio vol={}", level())
}

/// The webview's saved level (and every change from Settings): applied at once and sent to
/// every running renderer so the in-session slider follows.
#[tauri::command]
pub(crate) fn set_master_volume(state: tauri::State<'_, crate::state::AppState>, level: u8) {
	set(level);
	let stdins: Vec<_> = state.plays.lock().unwrap().values().map(|p| p.render_stdin.clone()).collect();
	for si in stdins {
		use std::io::Write as _;
		if let Some(si) = si.lock().unwrap().as_mut() {
			let _ = writeln!(si, "{}", render_line());
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn curve() {
		assert_eq!(gain_of(0), 0.0);
		assert_eq!(gain_of(100), 1.0);
		assert_eq!(gain_of(250), 1.0, "clamped");
		assert!((20.0 * gain_of(1).log10() + 40.0).abs() < 0.01, "1 % = -40 dB");
		assert!((1..100).all(|v| gain_of(v) < gain_of(v + 1)));
	}
}
