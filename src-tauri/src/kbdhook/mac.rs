//! macOS capture: the Tauri side of `pulsar-macinput` (a CGEventTap — see that crate's docs
//! for what is captured and when). Same public surface and semantics as the Windows
//! `imp.rs`: armed for the whole native session, inert until engaged (a click on the video,
//! game mode's connect-time engage, a hover with the free cursor), every key and the mouse go
//! to the host while engaged, Ctrl+Shift+M / Q / F11, Ctrl+Alt+Z and 3×RightCtrl behave the
//! same, focus loss releases and every held key/button is flushed on release.
//!
//! Needs the Accessibility permission. Without it `enable` arms nothing: the session keeps its
//! webview input path (the canvas forwards pointer + keys, OS shortcuts stay local), the user
//! gets macOS's own prompt once and a Pulsar notice that opens the right Settings pane.
//!
//! Untested on macOS hardware.

use super::*;
use pulsar_macinput as mi;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tauri::Emitter;
use tokio::sync::mpsc::Sender;

/// Hand an event to the forwarder thread: never blocks (the tap callback must return fast),
/// keeps the order, merges (never drops) coalescible motion while the session channel is full
/// — the same discipline as the Windows hook (`imp.rs` `fwd`, `util::input_forwarder_loop`).
fn fwd(tx: &Sender<InputEvent>, ev: InputEvent) {
	use std::sync::mpsc;
	static Q: OnceLock<Mutex<mpsc::Sender<(Sender<InputEvent>, InputEvent)>>> = OnceLock::new();
	let q = Q.get_or_init(|| {
		let (qtx, qrx) = mpsc::channel::<(Sender<InputEvent>, InputEvent)>();
		std::thread::Builder::new()
			.name("macinput-fwd".into())
			.spawn(move || crate::util::input_forwarder_loop(qrx, "mac input forwarder", |_| {}))
			.expect("spawn mac input forwarder");
		Mutex::new(qtx)
	});
	let _ = q.lock().unwrap_or_else(|e| e.into_inner()).send((tx.clone(), ev));
}

/// The capture's output: input events to the armed session, edges as the app's Tauri events.
struct TauriSink {
	app: AppHandle,
	tx: Sender<InputEvent>,
}

impl mi::Sink for TauriSink {
	fn send(&self, ev: mi::Out) {
		// Per-device routing (split screen): the tap still swallows keys and mouse locally and
		// fires the combos, but the input itself goes out per device from IOHIDManager
		// (`hid_input`). Its flushes are dropped too — it forwarded nothing.
		if ROUTING.load(Ordering::SeqCst) && !matches!(ev, mi::Out::Swipe { .. }) {
			return;
		}
		let ev = match ev {
			mi::Out::Key { code, down } => InputEvent::Key { code, down },
			mi::Out::Motion { x, y } => InputEvent::PointerMotion { x, y },
			mi::Out::Relative { dx, dy } => InputEvent::PointerRelative { dx, dy },
			mi::Out::Button { button, down } => InputEvent::PointerButton { button, down },
			mi::Out::Scroll { dx, dy } => InputEvent::Scroll { dx, dy },
			mi::Out::Swipe { horizontal, dir } => swipe_event(horizontal, dir),
		};
		fwd(&self.tx, ev);
	}

	fn signal(&self, s: mi::Signal) {
		if matches!(s, mi::Signal::Released | mi::Signal::Detach | mi::Signal::Leave | mi::Signal::OverlayToggle(_)) {
			flush_routed();
		}
		let _ = match s {
			mi::Signal::Engaged => self.app.emit("kbd-engaged", ()),
			mi::Signal::Released => self.app.emit("kbd-released", ()),
			mi::Signal::Detach => self.app.emit("kbd-detach", ()),
			mi::Signal::OverlayToggle(kept) => self.app.emit("overlay-toggle", kept),
			mi::Signal::Leave => self.app.emit("kbd-leave", ()),
			mi::Signal::FullscreenToggle => self.app.emit("fullscreen-toggle", ()),
			mi::Signal::Shortcut(name) => self.app.emit("shortcut", name),
		};
	}

	fn scale(&self, dx: f64, dy: f64) -> (f64, f64) {
		super::scale_relative(dx, dy)
	}
}

/// A swallowed Dock swipe → the wire gesture. The event has no finger count: it is the count
/// this Mac's user set for that swipe (System Settings → Trackpad), read from the prefs.
fn swipe_event(horizontal: bool, dir: mi::gesture::SwipeDir) -> InputEvent {
	use mi::gesture::SwipeDir;
	use pulsar_core::input::gesture::{mac, GestureKind};
	let prefs = mac::read().unwrap_or_default();
	let fingers = mac::dock_swipe_fingers(&prefs, horizontal);
	let kind = match dir {
		SwipeDir::Up => GestureKind::SwipeUp,
		SwipeDir::Down => GestureKind::SwipeDown,
		SwipeDir::Left => GestureKind::SwipeLeft,
		SwipeDir::Right => GestureKind::SwipeRight,
	};
	tracing::info!(fingers, ?kind, "touchpad gesture (Dock swipe)");
	crate::gesture::event(fingers, kind)
}

/// Ask for the permission at most once per run (macOS shows its own prompt only once per
/// install anyway) and show Pulsar's notice with the way to grant it.
fn permission_missing(app: &AppHandle) {
	static ASKED: AtomicBool = AtomicBool::new(false);
	if mi::trusted() || ASKED.swap(true, Ordering::SeqCst) {
		return;
	}
	tracing::warn!("macOS: Accessibility permission missing — OS shortcuts stay local (webview input path)");
	let _ = mi::request_trust();
	crate::toast::kbd_permission(app);
}

pub fn enable(app: AppHandle, tx: Sender<InputEvent>, mouse: bool, id: u64, _start_suspended: bool) {
	*lock(&DEFAULT_TX) = Some(tx.clone());
	*lock(&ROUTE_APP) = Some(app.clone());
	let arm = mi::Arm {
		id,
		mouse,
		remote: super::SESSION_REMOTE.load(Ordering::SeqCst),
		free_cursor: super::pointer_free(),
		click_only: crate::pip::is_pip_play(id),
	};
	if mi::enable(Arc::new(TauriSink { app: app.clone(), tx }), arm) {
		return;
	}
	if mi::trusted() {
		// Trusted but no tap (CGEventTapCreate failed — e.g. a stale grant on a rebuilt
		// unsigned binary — or the tap is still starting): nothing engages through the tap,
		// so the UI must keep the canvas path in charge.
		tracing::warn!("macOS: Accessibility granted but the event tap is not running — webview input path");
		let _ = app.emit("kbd-released", ());
	} else {
		permission_missing(&app);
	}
}

pub fn disable() {
	mi::disable();
	flush_routed();
	*lock(&DEFAULT_TX) = None;
}

/// Session menu open/close: the overlay is drawn by the renderer over the live video, there is
/// no grab to suspend — only the free-cursor handover reads it (as on Windows).
pub fn overlay_suspend(suspend: bool) {
	mi::overlay_open(suspend);
}

pub fn set_focused(focused: bool) {
	mi::set_focused(focused);
}

pub fn engage(_app: &AppHandle) {
	mi::engage();
}

pub fn engage_auto(_app: &AppHandle) {
	mi::engage_auto();
}

pub fn release(_app: &AppHandle) {
	mi::release("overlay");
}

pub fn arm_kiosk() {
	mi::arm_kiosk();
}

pub fn set_stream_stalled(stalled: bool) {
	mi::set_stream_stalled(stalled);
}

pub fn web_key(evdev: u32, down: bool) {
	mi::web_key(evdev, down);
}

pub fn set_video_frac(x0: f32, y0: f32, x1: f32, y1: f32) {
	mi::set_video_frac(x0, y0, x1, y1);
}

pub fn set_ovbtn_frac(f: Option<(f32, f32, f32, f32)>) {
	mi::set_ovbtn_frac(f);
}

pub fn set_pointer_lock(id: u64, on: bool) {
	mi::set_pointer_lock(id, on);
}

pub fn pointer_free_changed(on: bool) {
	mi::set_pointer_free(on);
}

pub fn local_cursor_changed(on: bool) {
	mi::set_local_cursor(on);
}

pub fn shortcuts_changed(pin: u32, pip: u32) {
	mi::set_shortcuts(pin, pip);
}

pub fn is_engaged() -> bool {
	mi::is_engaged()
}

pub fn hover_edge() -> bool {
	mi::hover_edge()
}

/// Pulsar or one of its renderer children is the frontmost app — read fresh at most every
/// 100 ms (the controller gate asks on every pad report).
pub fn app_focused() -> bool {
	static CACHE: Mutex<Option<(std::time::Instant, bool)>> = Mutex::new(None);
	let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
	if let Some((at, v)) = *c {
		if at.elapsed() < std::time::Duration::from_millis(100) {
			return v;
		}
	}
	let v = mi::app_focused_now();
	*c = Some((std::time::Instant::now(), v));
	v
}

/// The session area of play `id` (CSS px = points, relative to its window): the confine /
/// normalization rect while no renderer window of ours is on screen. Zero area = hidden.
pub fn set_view_rect(app: &AppHandle, id: u64, x: i32, y: i32, w: i32, h: i32) {
	if w <= 0 || h <= 0 {
		mi::set_view(id, None);
		return;
	}
	let window = crate::tabwin::window_for_play(app, id)
		.and_then(|win| win.ns_window().ok())
		.and_then(mi::ns_window_number);
	mi::set_view(
		id,
		window.map(|window| mi::View { window, rect: (x as f64, y as f64, w as f64, h as f64) }),
	);
}

/// The OS-level capture runs (Accessibility granted and the event tap created): the session
/// UI then takes control through it instead of the webview canvas path.
pub fn os_capture_available() -> bool {
	mi::tap_ready()
}

/// "Grant the permission": macOS's prompt (first time) and the Accessibility settings pane.
pub fn request_permission() {
	if !mi::request_trust() {
		mi::open_accessibility_settings();
	}
}

// ─────────────── Per-device routing (split screen, `set_kbm_lock`) ───────────────
// CGEvents carry no device. IOHIDManager (`pulsar_macinput::hid`, Input Monitoring permission)
// lists the keyboards / mice and reports each value with its device. While the screen is split
// and a device is locked to a pane (`ROUTING`, from `kbdhook::refresh_kbm_routing`), and
// control is engaged, every HID value goes to its device's lock owner (unlocked devices: the
// armed session) and the tap's own forwarding is dropped (`TauriSink::send`); the tap still
// swallows the events locally and fires the combos. Mice go out as relative motion (raw counts,
// no acceleration). Off, nothing here runs and the tap forwards as always.
//
// Untested on macOS hardware. Known gaps: with the free cursor in a remote-mode session the
// local cursor still moves (only the tap's absolute motion is dropped); keys the tap does not
// swallow (it leaves Fn and the volume keys local) still reach the host as HID values.

static ROUTING: AtomicBool = AtomicBool::new(false);
/// The armed session's sender (unlocked devices) and the app (lock owners' senders).
static DEFAULT_TX: Mutex<Option<Sender<InputEvent>>> = Mutex::new(None);
static ROUTE_APP: Mutex<Option<AppHandle>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
	m.lock().unwrap_or_else(|e| e.into_inner())
}

/// HID device list generation → keys (`devkeys::assign_keys`).
struct Keys {
	gen: u64,
	by: std::collections::HashMap<(usize, mi::hid::Kind), String>,
	list: Vec<(String, &'static str)>,
}
static KEYS: Mutex<Option<Keys>> = Mutex::new(None);

/// Rebuild the keys when the HID list changed; `None` = no HID access.
fn keys() -> Option<std::sync::MutexGuard<'static, Option<Keys>>> {
	let (gen, devs) = mi::hid::devices()?;
	let mut k = lock(&KEYS);
	if k.as_ref().is_some_and(|k| k.gen == gen) {
		return Some(k);
	}
	let mut raw = Vec::new();
	for d in &devs {
		// Location first: a stable order across runs (the handle is only a tie-breaker).
		let base = format!("{:08x}:{:016x}", d.location, d.handle);
		let group = if d.location != 0 { format!("{:08x}", d.location) } else { String::new() };
		if d.keyboard {
			raw.push(super::devkeys::RawDev { id: format!("{base}:k"), group: group.clone(), name: d.product.clone(), kind: "keyboard" });
		}
		if d.mouse {
			raw.push(super::devkeys::RawDev { id: format!("{base}:m"), group, name: d.product.clone(), kind: "mouse" });
		}
	}
	let assigned = super::devkeys::assign_keys(raw);
	let mut by = std::collections::HashMap::new();
	for (id, key, kind) in &assigned {
		let handle = id.split(':').nth(1).and_then(|h| usize::from_str_radix(h, 16).ok()).unwrap_or(0);
		let kind = if *kind == "mouse" { mi::hid::Kind::Mouse } else { mi::hid::Kind::Keyboard };
		by.insert((handle, kind), key.clone());
	}
	let list = super::devkeys::key_list(&assigned);
	tracing::info!(devices = ?list, "macOS: keyboard / mouse list (split per-device routing)");
	*k = Some(Keys { gen, by, list });
	Some(k)
}

/// Every keyboard / mouse IOHIDManager lists: (key, "keyboard" | "mouse"). Empty until Input
/// Monitoring is granted (the UI then shows "follows the selected screen").
pub fn devices() -> Vec<(String, &'static str)> {
	keys().and_then(|k| k.as_ref().map(|k| k.list.clone())).unwrap_or_default()
}

/// Routing on / off (see above); returns `on`. An edge releases what the routed path held.
pub fn set_routing(_app: &AppHandle, on: bool) -> bool {
	if ROUTING.swap(on, Ordering::SeqCst) != on {
		tracing::info!(on, "macOS: split per-device keyboard / mouse routing");
		if on {
			let h: mi::hid::Handler = Arc::new(hid_input);
			mi::hid::set_handler(Some(h));
		} else {
			mi::hid::set_handler(None);
		}
		flush_routed();
	}
	on
}

/// What the routed path holds down on each session (play id; `u64::MAX` = the armed session).
struct Held {
	tx: Sender<InputEvent>,
	keys: std::collections::HashSet<u32>,
	buttons: std::collections::HashSet<u8>,
}
static HELD: Mutex<Option<std::collections::HashMap<u64, Held>>> = Mutex::new(None);
/// Chord modifiers as the HID values report them (any keyboard): Ctrl, Shift, Left Option.
static MODS: Mutex<(bool, bool, bool)> = Mutex::new((false, false, false));

/// Up-strokes for everything the routed path still holds, each to its own session.
fn flush_routed() {
	let held = lock(&HELD).take();
	for (_, h) in held.unwrap_or_default() {
		for code in h.keys {
			fwd(&h.tx, InputEvent::Key { code, down: false });
		}
		for button in h.buttons {
			fwd(&h.tx, InputEvent::PointerButton { button, down: false });
		}
	}
	*lock(&MODS) = (false, false, false);
}

/// One HID value (IOHIDManager thread) while routing is on.
fn hid_input(inp: mi::hid::HidInput) {
	if !ROUTING.load(Ordering::SeqCst) || !mi::is_engaged() {
		return;
	}
	let key = keys().and_then(|k| k.as_ref().and_then(|k| k.by.get(&(inp.handle, inp.kind)).cloned()));
	let app = lock(&ROUTE_APP).clone();
	let (slot, tx) = match key.zip(app).and_then(|(k, app)| super::owner_tx(&app, &k)) {
		Some((owner, tx)) => (owner, tx),
		None => match lock(&DEFAULT_TX).clone() {
			Some(tx) => (u64::MAX, tx),
			None => return,
		},
	};
	let ev = match inp.out {
		mi::Out::Key { code, down } => {
			let mut m = lock(&MODS);
			match code {
				29 | 97 => m.0 = down,
				42 | 54 => m.1 = down,
				56 => m.2 = down,
				_ => {}
			}
			// Pulsar's combos (Ctrl+Shift+M / Q / F11, Ctrl+Option+Z): the tap acts on them; their
			// trigger key must not reach the pane as well.
			let (ctrl, shift, alt) = *m;
			drop(m);
			if down && ((ctrl && shift && matches!(code, 50 | 16 | 87)) || (ctrl && alt && code == 44)) {
				return;
			}
			InputEvent::Key { code, down }
		}
		mi::Out::Relative { dx, dy } => {
			let (dx, dy) = super::scale_relative(dx, dy);
			if dx == 0.0 && dy == 0.0 {
				return;
			}
			InputEvent::PointerRelative { dx, dy }
		}
		mi::Out::Button { button, down } => InputEvent::PointerButton { button, down },
		mi::Out::Scroll { dx, dy } => InputEvent::Scroll { dx, dy },
		_ => return,
	};
	{
		let mut held = lock(&HELD);
		let h = held.get_or_insert_with(Default::default).entry(slot).or_insert_with(|| Held {
			tx: tx.clone(),
			keys: Default::default(),
			buttons: Default::default(),
		});
		h.tx = tx.clone();
		match ev {
			InputEvent::Key { code, down: true } => {
				h.keys.insert(code);
			}
			InputEvent::Key { code, down: false } => {
				h.keys.remove(&code);
			}
			InputEvent::PointerButton { button, down: true } => {
				h.buttons.insert(button);
			}
			InputEvent::PointerButton { button, down: false } => {
				h.buttons.remove(&button);
			}
			_ => {}
		}
	}
	fwd(&tx, ev);
}

/// Device test on / off (`kbdhook::input_identify`): report which keyboard / mouse sends input,
/// from the IOHIDManager values (a separate observer: the routing handler is untouched).
/// Nothing is seen without Input Monitoring (the device list is empty then, too).
pub fn identify(on: bool) {
	if on {
		let h: mi::hid::Handler = Arc::new(|inp: mi::hid::HidInput| {
			let key = keys().and_then(|k| k.as_ref().and_then(|k| k.by.get(&(inp.handle, inp.kind)).cloned()));
			if let Some(key) = key {
				let kind = if inp.kind == mi::hid::Kind::Mouse { "mouse" } else { "keyboard" };
				super::identify_activity(&key, kind);
			}
		});
		mi::hid::set_activity(Some(h));
	} else {
		mi::hid::set_activity(None);
	}
}
