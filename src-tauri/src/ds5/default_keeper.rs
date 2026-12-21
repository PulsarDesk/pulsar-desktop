//! Keep the host's default audio output off the virtual DualSense speakers.
//!
//! A usbip virtual DualSense brings its own USB audio endpoint. Windows often makes a new
//! USB audio device the default output when it appears, so a game without DualSense support
//! (it plays to the default device) then sounds only from ONE pad's speaker: the one
//! plugged in first (seen 2026-12-19, Brotato, two pads).
//!
//! [`before_plug`] remembers the default output while it is not a pad. For [`WATCH`] after
//! each pad with an audio endpoint is plugged in ([`after_plug`]), a watcher puts that
//! device back whenever the default moves onto a pad's endpoint. A default moved anywhere
//! else (the host-silent redirect, the user) is left alone, and so is a pad the user picks
//! after the window.
//!
//! Endpoints are matched by name, which is enough here: the question is only "is the
//! default a DualSense / DS4 speaker", never "which pad's".

use std::sync::Mutex;
use std::time::{Duration, Instant};

use pulsar_core::audio::{
	default_render_device_id, find_render_devices_by_name, set_default_render_device,
};

/// In every DualSense ("DualSense Wireless Controller") and DS4 ("Wireless Controller")
/// endpoint name.
const PAD_NEEDLE: &str = "Wireless Controller";
/// How long after a plug-in the default is guarded. The endpoint shows up and Windows
/// switches within a few seconds of the usbip attach.
const WATCH: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(250);

/// The default output to restore (an endpoint id), taken while it was not a pad.
static KEEP: Mutex<Option<String>> = Mutex::new(None);
/// When the watcher stops; `Some` while a watcher thread runs.
static UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

fn pad_ids() -> Vec<String> {
	find_render_devices_by_name(PAD_NEEDLE)
		.map(|v| v.into_iter().map(|d| d.id).collect())
		.unwrap_or_default()
}

/// Before a virtual pad is plugged in: remember the current default output, unless it
/// already is a pad (then the one remembered earlier stays).
pub fn before_plug() {
	let Ok(Some(cur)) = default_render_device_id() else {
		return;
	};
	if pad_ids().contains(&cur) {
		return;
	}
	*KEEP.lock().unwrap() = Some(cur);
}

/// After a pad with an audio endpoint is plugged in: guard the default for [`WATCH`]
/// (extends a running watcher instead of starting a second one).
pub fn after_plug() {
	let mut until = UNTIL.lock().unwrap();
	let running = until.is_some();
	*until = Some(Instant::now() + WATCH);
	if running {
		return;
	}
	drop(until);
	let spawned = std::thread::Builder::new()
		.name("ds5-default-keeper".into())
		.spawn(|| loop {
			std::thread::sleep(POLL);
			{
				let mut until = UNTIL.lock().unwrap();
				if until.is_none_or(|t| Instant::now() >= t) {
					*until = None;
					return;
				}
			}
			restore_once();
		});
	if spawned.is_err() {
		*UNTIL.lock().unwrap() = None;
	}
}

/// Put the remembered default back if the default is now a pad's endpoint.
fn restore_once() {
	let Some(keep) = KEEP.lock().unwrap().clone() else {
		return;
	};
	let Ok(Some(cur)) = default_render_device_id() else {
		return;
	};
	if cur == keep {
		return;
	}
	let pads = pad_ids();
	if !pads.contains(&cur) || pads.contains(&keep) {
		return;
	}
	match set_default_render_device(&keep) {
		Ok(()) => {
			tracing::info!(pad = %cur, restored = %keep, "ds5 host: default output moved onto a virtual pad; restored")
		}
		Err(e) => {
			// The remembered device is gone or refused: stop trying.
			tracing::warn!(restored = %keep, "ds5 host: could not restore the default output: {e}");
			*KEEP.lock().unwrap() = None;
		}
	}
}
