//! OS-level keyboard + mouse capture for the Pulsar *client*: Windows WH_KEYBOARD_LL /
//! Interception (`imp.rs`), Linux evdev grab (`linux.rs`), macOS CGEventTap (`mac.rs`, via the
//! `pulsar-macinput` crate). The Windows notes follow.
//!
//! While the user is controlling a remote session, this captures EVERY key
//! (including OS-reserved ones the webview never sees — Win, Alt+Tab, Ctrl+Esc,
//! media keys) *before* Windows handles them, forwards each as an
//! `InputEvent::Key` to the active play session, and returns 1 to suppress it
//! locally. The hook is only armed while controlling, so the local desktop is
//! completely unaffected otherwise.
//!
//! The LL callback must be a plain `extern "system" fn` with NO captured state,
//! so the active sender + app handle live in process-global statics. The hook
//! also must run on a thread with a Windows message pump, so we own a dedicated
//! thread that installs the hook, pumps `GetMessageW`, and uninstalls on quit.

use pulsar_core::service::InputEvent;
use tauri::AppHandle;

/// Relative-mouse sensitivity (Settings / session menu): a multiplier on the device's raw
/// deltas — the ones a game that grabbed the mouse receives (1.0 = unchanged, as Moonlight
/// sends them). f32 bits.
static MOUSE_SENS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3f80_0000);

pub fn set_mouse_sensitivity(v: f32) {
	let v = if v.is_finite() { v.clamp(0.1, 4.0) } else { 1.0 };
	MOUSE_SENS.store(v.to_bits(), std::sync::atomic::Ordering::Relaxed);
}

pub fn mouse_sensitivity() -> f32 {
	f32::from_bits(MOUSE_SENS.load(std::sync::atomic::Ordering::Relaxed))
}

/// "Free cursor" (Settings → Display + the session menu's Display view, default OFF): in a
/// REMOTE-mode session the cursor is not trapped in the video. Leaving the video hands the
/// mouse and keyboard back to this PC, coming back over it takes control again (Parsec's
/// handover, issue #3). Game mode always keeps the confine, and so does a host pointer lock.
static POINTER_FREE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The armed capture belongs to a remote-mode session (set by `kbd_capture_start`).
static SESSION_REMOTE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_pointer_free(on: bool) {
	let was = POINTER_FREE.swap(on, std::sync::atomic::Ordering::SeqCst);
	if was != on {
		#[cfg(windows)]
		imp::pointer_free_changed();
		#[cfg(target_os = "macos")]
		mac::pointer_free_changed(on);
	}
}

pub fn pointer_free() -> bool {
	POINTER_FREE.load(std::sync::atomic::Ordering::SeqCst)
}

/// "Local cursor (0 ms)" (Settings → Display, default OFF): in a REMOTE-mode session keep
/// this PC's native OS cursor visible while controlling instead of hiding it behind the
/// host-rendered cursor. Auto-disables when a game locks the pointer (`PointerLock`).
static LOCAL_CURSOR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_local_cursor(on: bool) {
	let was = LOCAL_CURSOR.swap(on, std::sync::atomic::Ordering::SeqCst);
	// macOS hides the cursor in the event-tap engine, not in the renderer.
	#[cfg(target_os = "macos")]
	if was != on {
		mac::local_cursor_changed(on);
	}
	#[cfg(not(target_os = "macos"))]
	let _ = was;
}

pub fn local_cursor() -> bool {
	LOCAL_CURSOR.load(std::sync::atomic::Ordering::SeqCst)
}

/// The renderer's `localcursor 0|1` line: the setting, but only where the local cursor really
/// follows the mouse while engaged; elsewhere showing it would leave a frozen arrow on the
/// video. Re-sent by the engage sync loop (`session_cmds::spawn_engage_sync`), so a change of
/// the Windows capture mechanism or of the split routing reaches the renderers.
pub fn local_cursor_line() -> String {
	format!("localcursor {}", u8::from(local_cursor() && cursor_follows_mouse()))
}

/// Windows: the WH_MOUSE_LL path moves the cursor; Interception and per-device routing do not.
#[cfg(windows)]
fn cursor_follows_mouse() -> bool {
	imp::cursor_follows_mouse()
}
/// Linux: remote-mode control arms the evdev capture keyboard-only and the pointer goes over the
/// canvas (absolute), so the X cursor moves. When the capture also grabs the mouse (EVIOCGRAB:
/// game mode, a tab re-arm restoring control, kiosk, the renderer's own engage) it sends
/// relative motion and the X cursor stays still.
#[cfg(target_os = "linux")]
fn cursor_follows_mouse() -> bool {
	!linux::mouse_armed()
}
/// macOS hides / shows the cursor in the event-tap engine itself (relative mode keeps it hidden).
#[cfg(not(any(windows, target_os = "linux")))]
fn cursor_follows_mouse() -> bool {
	true
}

/// Plays whose host holds a pointer lock right now (`DataMsg::PointerLock`), so a renderer
/// spawned mid-lock (codec / monitor switch) is seeded with `ptrlock 1` instead of showing the
/// local cursor over a game that froze it.
static POINTER_LOCKED: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());

pub fn note_pointer_lock(id: u64, on: bool) {
	let mut g = POINTER_LOCKED.lock().unwrap_or_else(|e| e.into_inner());
	g.retain(|&x| x != id);
	if on {
		g.push(id);
	}
}

/// Whether play `id`'s host holds a pointer lock (its last report).
pub fn pointer_locked(id: u64) -> bool {
	POINTER_LOCKED.lock().unwrap_or_else(|e| e.into_inner()).contains(&id)
}

/// The renderer's `ptrlock 0|1` line for play `id`.
pub fn ptrlock_line(id: u64) -> String {
	format!("ptrlock {}", u8::from(pointer_locked(id)))
}

/// Drop the lock state of plays that ended.
pub fn retain_pointer_locks(live: &[u64]) {
	POINTER_LOCKED.lock().unwrap_or_else(|e| e.into_inner()).retain(|x| live.contains(x));
}

/// The user's shortcuts (issue #18, Settings → General): Ctrl+Shift+<evdev key> toggles "keep on
/// top" / sends the session to a small window. 0 = off. Caught like the built-in combos (engaged
/// or merely Pulsar focused) and emitted as `shortcut` "pin" / "pip".
static SC_PIN: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
static SC_PIP: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

pub fn set_shortcuts(pin: u16, pip: u16) {
	SC_PIN.store(pin, std::sync::atomic::Ordering::SeqCst);
	SC_PIP.store(pip, std::sync::atomic::Ordering::SeqCst);
	#[cfg(target_os = "macos")]
	mac::shortcuts_changed(pin as u32, pip as u32);
}

/// The shortcut evdev `code` triggers (with Ctrl+Shift), if any.
pub fn shortcut_of(code: u16) -> Option<&'static str> {
	use std::sync::atomic::Ordering::SeqCst;
	if code == 0 {
		None
	} else if code == SC_PIN.load(SeqCst) {
		Some("pin")
	} else if code == SC_PIP.load(SeqCst) {
		Some("pip")
	} else {
		None
	}
}

/// Settings → General → the two shortcuts' keys (evdev codes, 0 = off).
#[tauri::command]
pub(crate) fn set_window_shortcuts(pin: u16, pip: u16) {
	set_shortcuts(pin, pip);
}

pub fn set_session_remote(remote: bool) {
	SESSION_REMOTE.store(remote, std::sync::atomic::Ordering::SeqCst);
}

/// "Show the other side's cursor" (Settings → Display + session menu, default ON, remote
/// mode only): the renderer marks the host's pointer while the person at the host uses it.
static HOST_CURSOR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_host_cursor(on: bool) {
	HOST_CURSOR.store(on, std::sync::atomic::Ordering::SeqCst);
}

pub fn host_cursor() -> bool {
	HOST_CURSOR.load(std::sync::atomic::Ordering::SeqCst)
}

/// The free-cursor handover applies to the armed session (setting on + remote mode).
#[allow(dead_code)] // only the Windows capture reads it (macOS reads the parts at enable)
pub(crate) fn free_pointer_session() -> bool {
	pointer_free() && SESSION_REMOTE.load(std::sync::atomic::Ordering::SeqCst)
}

/// The last engage/release edge came from the free-cursor handover (pointer entering or
/// leaving the video), not a click, a combo or focus: the renderer skips its helper tooltip
/// for it (it would flash on every pass over the video).
#[cfg(windows)]
pub fn hover_edge() -> bool {
	imp::hover_edge()
}
#[cfg(target_os = "macos")]
pub fn hover_edge() -> bool {
	mac::hover_edge()
}
#[cfg(not(any(windows, target_os = "macos")))]
pub fn hover_edge() -> bool {
	false
}

/// Scale a relative delta by the sensitivity. The host injects whole counts, so the fraction
/// is carried per capture thread — slow moves at 0.25× still add up instead of vanishing.
#[allow(dead_code)] // not every platform's capture sends relative motion
pub(crate) fn scale_relative(dx: f64, dy: f64) -> (f64, f64) {
	thread_local!(static CARRY: std::cell::Cell<(f64, f64)> = const { std::cell::Cell::new((0.0, 0.0)) });
	let s = mouse_sensitivity() as f64;
	if (s - 1.0).abs() < 1e-6 {
		return (dx, dy);
	}
	CARRY.with(|c| {
		let (cx, cy) = c.get();
		let (x, y) = (cx + dx * s, cy + dy * s);
		let (ox, oy) = (x.trunc(), y.trunc());
		c.set((x - ox, y - oy));
		(ox, oy)
	})
}

// Any other target: no client-side capture.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn enable(
	_app: AppHandle,
	_tx: tokio::sync::mpsc::Sender<InputEvent>,
	_mouse: bool,
	_id: u64,
	_start_suspended: bool,
) {
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn disable() {}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn overlay_suspend(_suspend: bool) {}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn set_focused(_focused: bool) {}

#[cfg(any(windows, test))]
mod confine;
// Per-device keyboard / mouse keys + the routing rule (split screen, `set_kbm_lock`); each OS
// uses a part of it.
#[cfg_attr(not(windows), allow(dead_code))]
mod devkeys;
#[cfg(windows)]
mod imp;
#[cfg(windows)]
mod win_devices;
#[cfg(windows)]
mod win_identify;
#[cfg(windows)]
mod win_gesture;
#[cfg(windows)]
pub use imp::{disable, enable, overlay_suspend, set_focused};

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub use mac::{
	app_focused, arm_kiosk as arm_kiosk_engage, disable, enable, is_engaged, os_capture_available,
	overlay_suspend, request_permission, set_focused, set_view_rect,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod linux_pinch;
#[cfg(target_os = "linux")]
pub use linux::{
	app_focused, arm_kiosk_engage, disable, enable, engage, engage_render, input_active, is_engaged,
	overlay_suspend, release, set_focused, set_render_focused,
};

// Windows now has the same click-to-engage lifecycle as Linux: the hook is armed for
// the whole native session but inert until `engage` (video click → renderer
// `ov engage`); 3×RightCtrl disengages, Ctrl+Shift+Q ends (see imp::handle_key).
#[cfg(windows)]
pub fn engage(app: &AppHandle) {
	imp::engage(app)
}
/// An AUTOMATIC engage (game mode's connect-time "control immediately"), not a click:
/// Windows engages only while Pulsar is the focused app and otherwise waits for the focus
/// (imp::engage_auto). Linux's evdev grab is already held only while focused, so a plain
/// engage there takes the devices when the user focuses Pulsar.
#[cfg(windows)]
pub fn engage_auto(app: &AppHandle) {
	imp::engage_auto(app, "connect")
}
#[cfg(target_os = "macos")]
pub fn engage_auto(app: &AppHandle) {
	mac::engage_auto(app)
}
#[cfg(not(any(windows, target_os = "macos")))]
pub fn engage_auto(app: &AppHandle) {
	engage(app)
}
#[cfg(windows)]
pub fn engage_render(app: &AppHandle) {
	imp::engage(app)
}
#[cfg(windows)]
pub fn release(app: &AppHandle) {
	imp::release_engage_why(app, "overlay")
}
#[cfg(windows)]
pub fn arm_kiosk_engage() {
	imp::arm_kiosk()
}
/// The stream stopped (`true`) / came back: while stopped no click, combo or kiosk start
/// engages the input capture, and an active one is released.
#[cfg(windows)]
pub fn set_stream_stalled(app: &AppHandle, stalled: bool) {
	imp::set_stream_stalled(app, stalled)
}
#[cfg(target_os = "macos")]
pub fn set_stream_stalled(_app: &AppHandle, stalled: bool) {
	mac::set_stream_stalled(stalled)
}
#[cfg(not(any(windows, target_os = "macos")))]
pub fn set_stream_stalled(_app: &AppHandle, _stalled: bool) {}
/// A key edge seen by the webview (fallback for when WH_KEYBOARD_LL isn't called; see
/// imp::web_key). evdev code space, same as the hook.
#[cfg(windows)]
pub fn web_key(evdev: u32, down: bool) {
	imp::web_key(evdev, down)
}
#[cfg(target_os = "macos")]
pub fn web_key(evdev: u32, down: bool) {
	mac::web_key(evdev, down)
}
#[cfg(not(any(windows, target_os = "macos")))]
pub fn web_key(_evdev: u32, _down: bool) {}
/// A key the native renderer's focused child window received (Windows VK, left/right
/// resolved): same fallback role as `web_key`.
#[cfg(windows)]
pub fn render_key(vk: u16, down: bool, from_hook: bool) {
	imp::render_key(vk, down, from_hook)
}
#[cfg(not(windows))]
pub fn render_key(_vk: u16, _down: bool, _from_hook: bool) {}
/// Where the video sits inside the native renderer's window (client fractions).
#[cfg(windows)]
pub fn set_video_frac(x0: f32, y0: f32, x1: f32, y1: f32) {
	imp::set_video_frac(x0, y0, x1, y1)
}
#[cfg(target_os = "macos")]
pub fn set_video_frac(x0: f32, y0: f32, x1: f32, y1: f32) {
	mac::set_video_frac(x0, y0, x1, y1)
}
#[cfg(not(any(windows, target_os = "macos")))]
pub fn set_video_frac(_x0: f32, _y0: f32, _x1: f32, _y1: f32) {}
/// Where the renderer's overlay-open button sits (client fractions; None = hidden).
#[cfg(windows)]
pub fn set_ovbtn_frac(f: Option<(f32, f32, f32, f32)>) {
	imp::set_ovbtn_frac(f)
}
#[cfg(target_os = "macos")]
pub fn set_ovbtn_frac(f: Option<(f32, f32, f32, f32)>) {
	mac::set_ovbtn_frac(f)
}
#[cfg(not(any(windows, target_os = "macos")))]
pub fn set_ovbtn_frac(_f: Option<(f32, f32, f32, f32)>) {}
/// The host hid its cursor (a game grabbed the mouse): send relative motion meanwhile.
#[cfg(windows)]
pub fn set_pointer_lock(id: u64, on: bool) {
	imp::set_pointer_lock(id, on)
}
#[cfg(target_os = "macos")]
pub fn set_pointer_lock(id: u64, on: bool) {
	mac::set_pointer_lock(id, on)
}
#[cfg(not(any(windows, target_os = "macos")))]
pub fn set_pointer_lock(_id: u64, _on: bool) {}
/// Whether the connected host injects real pinch gestures (`FEAT_PINCH`). Read by every
/// pinch capture path (Windows hook, Linux touchpad reader, webview `input_pinch`).
pub fn set_host_pinch(on: bool) {
	crate::pinch::set_host_pinch(on)
}
/// App start: the touchpad gesture reader (Windows: Raw Input + the crash recovery of the
/// local gesture settings it switches off while engaged; `dir` holds the saved settings).
#[cfg(windows)]
pub fn gesture_startup(dir: std::path::PathBuf) {
	win_gesture::startup(dir)
}
#[cfg(not(windows))]
pub fn gesture_startup(_dir: std::path::PathBuf) {}
/// App exit: give back any local touchpad gesture setting switched off while engaged.
#[cfg(windows)]
pub fn gesture_shutdown() {
	win_gesture::shutdown()
}
#[cfg(not(windows))]
pub fn gesture_shutdown() {}
/// Whether the connected host injects real pen / touch (`FEAT_PEN` / `FEAT_TOUCH`): the
/// Windows mouse hook then leaves the mouse synthesized from pen / touch to the renderer's
/// WM_POINTER forwarding. Elsewhere the webview's PointerEvents carry pen / touch.
#[cfg(windows)]
pub fn set_host_pen_touch(pen: bool, touch: bool) {
	imp::set_host_pen_touch(pen, touch)
}
#[cfg(not(windows))]
pub fn set_host_pen_touch(_pen: bool, _touch: bool) {}
/// The renderer's `pentouch <pen> <touch>` stdin line: which of pen / touch its window
/// forwards as WM_POINTER (Windows; the other renderers ignore the line). From the play's
/// own host features (`PlaySession::host_pen_touch`), never another pane's.
pub fn pen_touch_line(pen: bool, touch: bool) -> String {
	format!("pentouch {} {}", pen as u8, touch as u8)
}
#[cfg(windows)]
pub fn is_engaged() -> bool {
	imp::is_engaged()
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn is_engaged() -> bool {
	false
}
// The standalone-render-window focus channel is Linux-only (evdev focus gate).
#[cfg(not(target_os = "linux"))]
pub fn set_render_focused(_focused: bool) {}

/// The keyboards / mice that can be assigned to one split pane (`set_kbm_lock`), by stable key.
/// Linux: the devices the evdev grab holds. Windows: every physical keyboard / mouse Raw Input
/// lists (`win_devices`). macOS: the IOHIDManager list (`pulsar_macinput::hid`), empty until
/// Input Monitoring is granted. Empty = the UI shows "follows the selected screen".
#[cfg(target_os = "linux")]
pub fn captured_input_devices() -> Vec<String> {
	linux::captured_list()
}
#[cfg(windows)]
pub fn captured_input_devices() -> Vec<String> {
	win_devices::devices().into_iter().map(|(k, _)| k).collect()
}
#[cfg(target_os = "macos")]
pub fn captured_input_devices() -> Vec<String> {
	mac::devices().into_iter().map(|(k, _)| k).collect()
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn captured_input_devices() -> Vec<String> {
	Vec::new()
}
/// Each listed device's kind ("keyboard" / "mouse"), by the same key.
#[cfg(target_os = "linux")]
pub fn captured_input_kinds() -> Vec<(String, &'static str)> {
	linux::captured_kinds()
}
#[cfg(windows)]
pub fn captured_input_kinds() -> Vec<(String, &'static str)> {
	win_devices::devices()
}
#[cfg(target_os = "macos")]
pub fn captured_input_kinds() -> Vec<(String, &'static str)> {
	mac::devices()
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn captured_input_kinds() -> Vec<(String, &'static str)> {
	Vec::new()
}

// ─────────────── Input identify (split set-up: "press a key / move this mouse") ───────────────
// While on (`input_identify(true)`, re-called by the UI every few seconds; off by itself 20 s
// after the last call), every keyboard / mouse that sends input is reported as the Tauri event
// `input-activity` `{ key, kind }` — `key` exactly as `captured_input_devices` lists it, `kind`
// "keyboard" | "mouse" — at most ~8 per second per device. It only observes: nothing is
// swallowed or redirected, and the capture / routing keeps working meanwhile.
// Windows: Raw Input (`win_identify.rs`) + the Interception capture thread. Linux: a
// non-grabbing evdev read (`linux.rs identify_thread`). macOS: the IOHIDManager values
// (`pulsar_macinput::hid::set_activity`).

struct Identify {
	until: std::time::Instant,
	app: AppHandle,
	last: std::collections::HashMap<String, std::time::Instant>,
}
static IDENTIFY: std::sync::Mutex<Option<Identify>> = std::sync::Mutex::new(None);
/// Cheap "identify is on" for the input paths (the deadline lives in `IDENTIFY`).
static IDENTIFY_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const IDENTIFY_TTL: std::time::Duration = std::time::Duration::from_secs(20);
const IDENTIFY_EVERY: std::time::Duration = std::time::Duration::from_millis(125);

#[derive(serde::Serialize, Clone)]
struct InputActivity {
	key: String,
	kind: &'static str,
}

/// `input_identify(on)`: start / keep alive (`true`) or stop (`false`) the device test.
pub fn input_identify(app: &AppHandle, on: bool) {
	use std::sync::atomic::Ordering::SeqCst;
	let started = {
		let mut g = IDENTIFY.lock().unwrap_or_else(|e| e.into_inner());
		if on {
			let until = std::time::Instant::now() + IDENTIFY_TTL;
			match g.as_mut() {
				Some(i) => {
					i.until = until;
					false
				}
				None => {
					*g = Some(Identify { until, app: app.clone(), last: Default::default() });
					true
				}
			}
		} else if g.take().is_none() {
			return;
		} else {
			false
		}
	};
	IDENTIFY_ON.store(on, SeqCst);
	if !on {
		tracing::info!("input identify off");
		os_identify(false);
		return;
	}
	if started {
		tracing::info!("input identify on");
		os_identify(true);
		// Safety net: off by itself when the UI stops re-calling (popup closed without an off).
		std::thread::Builder::new()
			.name("input-identify-ttl".into())
			.spawn(|| loop {
				std::thread::sleep(std::time::Duration::from_secs(1));
				let mut g = IDENTIFY.lock().unwrap_or_else(|e| e.into_inner());
				match g.as_ref() {
					None => return,
					Some(i) if i.until <= std::time::Instant::now() => {
						*g = None;
						drop(g);
						IDENTIFY_ON.store(false, SeqCst);
						tracing::info!("input identify off (no re-call for 20 s)");
						os_identify(false);
						return;
					}
					Some(_) => {}
				}
			})
			.ok();
	}
}

/// The device test is on (cheap; for the input paths).
#[allow(dead_code)] // not every OS asks
pub(crate) fn identify_on() -> bool {
	IDENTIFY_ON.load(std::sync::atomic::Ordering::Relaxed)
}

/// A device sent input: report it if the test is on (throttled per key).
#[allow(dead_code)] // not every OS reports
pub(crate) fn identify_activity(key: &str, kind: &'static str) {
	use tauri::Emitter;
	if !identify_on() {
		return;
	}
	let app = {
		let mut g = IDENTIFY.lock().unwrap_or_else(|e| e.into_inner());
		let Some(i) = g.as_mut() else { return };
		let now = std::time::Instant::now();
		if i.last.get(key).is_some_and(|t| now.duration_since(*t) < IDENTIFY_EVERY) {
			return;
		}
		i.last.insert(key.to_string(), now);
		i.app.clone()
	};
	let _ = app.emit("input-activity", InputActivity { key: key.to_string(), kind });
}

#[cfg(windows)]
fn os_identify(on: bool) {
	if on {
		win_identify::start();
	} else {
		win_identify::stop();
	}
}
#[cfg(target_os = "linux")]
fn os_identify(on: bool) {
	linux::identify(on);
}
#[cfg(target_os = "macos")]
fn os_identify(on: bool) {
	mac::identify(on);
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn os_identify(_on: bool) {}

/// Re-read whether per-device keyboard / mouse routing is on (split screen AND a device locked
/// to a pane — `devkeys::routing_active`) and hand it to the Windows / macOS capture; returns
/// it. Called by the engage sync loop every 100 ms (`session_cmds::spawn_engage_sync`). Linux
/// reads the lock map per device batch itself (`linux.rs kbm_route`) and reports false here.
pub fn refresh_kbm_routing(app: &AppHandle) -> bool {
	use tauri::Manager;
	let state = app.state::<crate::state::AppState>();
	let on = devkeys::routing_active(
		state.split_pane_count.load(std::sync::atomic::Ordering::SeqCst),
		crate::controllers::kbm_any_lock(),
	);
	#[cfg(windows)]
	return imp::set_routing(on);
	#[cfg(target_os = "macos")]
	return mac::set_routing(app, on);
	#[cfg(not(any(windows, target_os = "macos")))]
	{
		let _ = on;
		false
	}
}

/// The renderer's `kbroute <0|1>` stdin line (Windows, LL-hook capture): while per-device
/// routing is on its keyboard hook lets ordinary keys through so Raw Input can tell which
/// keyboard sent them (see imp.rs "Per-device routing"). `None` = nothing to send.
#[cfg(windows)]
pub fn render_route_line() -> Option<String> {
	Some(format!("kbroute {}", imp::renderer_passes_keys() as u8))
}
#[cfg(not(windows))]
pub fn render_route_line() -> Option<String> {
	None
}

/// The input sender for a device of the split screen: its lock owner's session while routing
/// applies (`devkeys::route_owner`), `None` = the default (focused) session.
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn owner_tx(app: &AppHandle, dev_key: &str) -> Option<(u64, tokio::sync::mpsc::Sender<InputEvent>)> {
	use tauri::Manager;
	let state = app.state::<crate::state::AppState>();
	let owner = devkeys::route_owner(
		state.split_pane_count.load(std::sync::atomic::Ordering::SeqCst),
		crate::controllers::kbm_lock_owner(dev_key),
	)?;
	let tx = state.plays.lock().unwrap_or_else(|e| e.into_inner()).get(&owner).map(|p| p.input_tx.clone())?;
	Some((owner, tx))
}

// macOS: the CGEventTap capture (kbdhook/mac.rs). A click on the video engages from the tap
// itself; the webview / renderer paths below land on the same engage.
#[cfg(target_os = "macos")]
pub fn engage(app: &AppHandle) {
	mac::engage(app)
}
#[cfg(target_os = "macos")]
pub fn engage_render(app: &AppHandle) {
	mac::engage(app)
}
#[cfg(target_os = "macos")]
pub fn release(app: &AppHandle) {
	mac::release(app)
}

// Any other target: no client-side capture — all lifecycle hooks are no-ops.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn engage(_app: &AppHandle) {}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn engage_render(_app: &AppHandle) {}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn release(_app: &AppHandle) {}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn arm_kiosk_engage() {}

/// The OS-level capture can run here: Windows always (LL hooks / Interception), macOS once the
/// Accessibility permission is granted. Linux's evdev grab is engaged only in game mode by the
/// UI, so it reports false (the remote-mode canvas path stays as it is there).
#[cfg(windows)]
pub fn os_capture_available() -> bool {
	true
}
#[cfg(not(any(windows, target_os = "macos")))]
pub fn os_capture_available() -> bool {
	false
}
/// Ask for whatever permission the OS capture needs (macOS: Accessibility). No-op elsewhere.
#[cfg(not(target_os = "macos"))]
pub fn request_permission() {}
/// Where the session area sits in its window — only macOS's capture uses it (confine rect
/// while no renderer window is on screen); Windows/Linux position their renderer from it.
#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
pub fn set_view_rect(_app: &AppHandle, _id: u64, _x: i32, _y: i32, _w: i32, _h: i32) {}

#[cfg(test)]
mod sensitivity_tests {
	use super::{scale_relative, set_mouse_sensitivity};

	#[test]
	fn scaling_carries_the_fraction_so_slow_moves_add_up() {
		set_mouse_sensitivity(0.25);
		// Four 1-count moves at 0.25× make exactly one count, not four zeros.
		let sum: f64 = (0..4).map(|_| scale_relative(1.0, -1.0).0).sum();
		assert_eq!(sum, 1.0);
		set_mouse_sensitivity(2.0);
		assert_eq!(scale_relative(3.0, -5.0), (6.0, -10.0));
		set_mouse_sensitivity(1.0);
		assert_eq!(scale_relative(7.0, 1.0), (7.0, 1.0));
		set_mouse_sensitivity(f32::NAN); // garbage from the UI → unchanged
		assert_eq!(scale_relative(2.0, 2.0), (2.0, 2.0));
	}
}
