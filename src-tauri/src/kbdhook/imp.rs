//! Windows capture implementation: the Interception driver path (works under
//! ASTER multiseat) with a `WH_KEYBOARD_LL` hook fallback, plus the shared
//! key/mouse forwarding + leave-combo logic.

use super::*;
use libloading::Library;
use std::os::raw::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use tauri::Emitter;
use tokio::sync::mpsc::Sender;
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
	CallNextHookEx, DispatchMessageW, GetMessageW, PostThreadMessageW, SetWindowsHookExW,
	TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_UP,
	LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_LBUTTONDOWN,
	WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT,
	WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

mod keymap;
use keymap::{ll_key_to_evdev, scancode_to_evdev, vk_to_evdev};
use pulsar_core::input::mouse_button;
use windows_sys::Win32::UI::WindowsAndMessaging::{KillTimer, PeekMessageW, SetTimer, PM_NOREMOVE, WM_TIMER};


/// Mutable globals the callback reaches through a `OnceLock<Mutex<…>>`. The
/// callback is `extern "system"` and cannot capture, so everything it needs is
/// here. `tx` is a clone of the active play's input channel; swapping it (on
/// focus change between tabs) is just a re-store under the same lock.
struct Globals {
	tx: Option<Sender<InputEvent>>,
	app: Option<AppHandle>,
	hook_thread_id: u32,
	ctrl_down: bool,
	alt_down: bool,
	shift_down: bool,
	/// Ctrl / Shift of a combo that RELEASED control while they stayed physically down: when
	/// each was kept as held (see `keep_chord`). `None` = that boolean comes from real edges.
	chord_kept: [Option<std::time::Instant>; 2],
	/// Recent RightCtrl press times for the 3×RightCtrl release combo (≤1 s window).
	rctrl_presses: Vec<std::time::Instant>,
	/// Every key currently held DOWN on the host (forwarded down, no up yet). Flushed
	/// as up-strokes whenever the gate closes (disengage/disable) — otherwise a combo
	/// like Ctrl+Shift+M leaves Ctrl+Shift stuck on the host (their up-strokes arrive
	/// after the gate closed and are never forwarded).
	held: std::collections::HashSet<u32>,
	/// Tracks which combo trigger keys (overlay/end/fullscreen/detach: evdev 50, 16, 87,
	/// 44) are currently physically held. Used to detect the DOWN EDGE so autorepeat
	/// does not re-fire each action on every repeated key event while the chord is held.
	/// insert() returns true only on the first press (false on subsequent autorepeats),
	/// making this a precise rising-edge detector. Cleared on the key-up event.
	combo_held: std::collections::HashSet<u32>,
	/// Combo trigger keys whose CURRENT physical press was the real chord (the
	/// modifiers were held at the down-edge). Used to suppress only chord
	/// autorepeats, never a bare M/Q/Z repeat the user is typing into the remote.
	/// Cleared on the key-up and on re-arm.
	combo_active: std::collections::HashSet<u32>,
	/// Every mouse BUTTON currently held DOWN on the host (0=left/1=right/2=middle).
	/// Same guarantee as `held` for buttons: a press-and-hold (drag) followed by a
	/// disengage edge (click-outside implicit release, 3×RightCtrl, Ctrl+Alt+Z,
	/// focus-loss, disable) would otherwise leave the button stuck DOWN on the host —
	/// the up-stroke never gets forwarded because the gate has already closed.
	held_buttons: std::collections::HashSet<u8>,
	/// Main Tauri window HWND (raw, as isize), cached on engage. The WH_MOUSE_LL hook
	/// (Interception-less path) normalizes the cursor's absolute screen position against
	/// this window's client rect to send absolute `PointerMotion` — reading it in the hook
	/// callback avoids a Tauri window lookup on the LowLevelHooksTimeout-bounded thread.
	video_hwnd: isize,
	/// Per-device routing (split screen, a keyboard / mouse locked to a pane): what is held
	/// on each OWNER session, by play id — flushed to that session on every release edge so a
	/// key never sticks on a pane. `held` / `held_buttons` above stay the default session's.
	routed: std::collections::HashMap<u64, Routed>,
}

/// Keys / buttons held on one pane's session through per-device routing (see `Globals::routed`).
struct Routed {
	tx: Sender<InputEvent>,
	held: std::collections::HashSet<u32>,
	buttons: std::collections::HashSet<u8>,
}

impl Globals {
	/// The key is held on the host — on the default session or on any routed pane.
	fn is_held(&self, code: u32) -> bool {
		self.held.contains(&code) || self.routed.values().any(|r| r.held.contains(&code))
	}

	/// The held-set entry of a routed pane, created on first use.
	fn routed_for(&mut self, owner: u64, tx: &Sender<InputEvent>) -> &mut Routed {
		let r = self.routed.entry(owner).or_insert_with(|| Routed {
			tx: tx.clone(),
			held: std::collections::HashSet::new(),
			buttons: std::collections::HashSet::new(),
		});
		r.tx = tx.clone();
		r
	}
}

static GLOBALS: OnceLock<Mutex<Globals>> = OnceLock::new();
static ENABLED: AtomicBool = AtomicBool::new(false);
/// Set once the hook thread has installed the hook + recorded its thread id.
static THREAD_STARTED: AtomicBool = AtomicBool::new(false);
/// Click-to-engage gate (parity with the Linux evdev capture): the hook is ARMED
/// (ENABLED) for the whole native session, but until the user clicks the video it
/// neither forwards nor suppresses anything — the local desktop stays usable, and a
/// broken session can't trap the keyboard. Set by `engage()` (video click → renderer
/// `ov engage` line), cleared by `release_engage()` / the 3×RightCtrl combo.
static ENGAGED: AtomicBool = AtomicBool::new(false);

/// Hook armed AND engaged (the user is controlling) — drives the renderer's cursor
/// visibility (see `session_cmds::spawn_engage_sync`).
pub fn is_engaged() -> bool {
	ENABLED.load(Ordering::SeqCst) && ENGAGED.load(Ordering::SeqCst)
}
/// The play id the capture is currently armed for (same-session re-arm detection).
/// NOT reset by `disable()`: the real tab deactivate→reactivate path is the frontend
/// calling kbd_capture_stop()→disable() and THEN kbd_capture_start()→enable() for the
/// same id, so the engagement memory must survive disable() (see ENGAGED_MEMO).
static LAST_PLAY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
/// Engagement intent for `LAST_PLAY`, remembered ACROSS `disable()`. disable() drops the
/// live ENGAGED (capture must stop on a stop), but a stop immediately followed by an
/// enable() for the SAME id (the tab-switch churn) restores the user's engagement from
/// here — otherwise same-session preservation never fires (ENABLED is already false by
/// the time enable() runs). A different id ignores this and starts disengaged.
static ENGAGED_MEMO: AtomicBool = AtomicBool::new(false);
/// When `engage()` last flipped ENGAGED on — lets `enable()` tell a fresh click-to-engage
/// (the renderer's click that raced the frontend's arm) from a stale flag.
static ENGAGED_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);

fn recently_engaged() -> bool {
	ENGAGED_AT
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.map(|t| t.elapsed() < std::time::Duration::from_secs(3))
		.unwrap_or(false)
}
/// CLI kiosk (`--connect`) auto-engages on the next `enable()` (same as Linux).
static KIOSK_ENGAGE: AtomicBool = AtomicBool::new(false);
/// True for the lifetime of a kiosk-started session (`--connect`). Focus loss releases
/// it like any session, but focus coming back re-engages by itself (PENDING_ENGAGE); a
/// start while another app is focused waits for the focus. Cleared on `disable()`.
static KIOSK_SESSION: AtomicBool = AtomicBool::new(false);
/// Any app window focused (from the Tauri focus map via `set_focused`) — gates the
/// disengaged-state combos (Ctrl+Shift+M) so a GLOBAL hook never reacts while the
/// user is in another application.
static APP_FOCUSED: AtomicBool = AtomicBool::new(true);
/// An automatic engage (kiosk `--connect` start, game mode's connect-time engage, a kiosk
/// session's focus return) that came while another app was focused: the play id it is for,
/// `u64::MAX` = none. Capture engages when Pulsar gets the focus (Tauri focus event or the
/// foreground watcher) while that session is armed, never while the user is elsewhere —
/// starting a session from another app used to grab the keyboard right away. Survives
/// disable() (tab-activation churn right after connect); another session's enable() drops it.
static PENDING_ENGAGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

fn globals() -> &'static Mutex<Globals> {
	GLOBALS.get_or_init(|| {
		Mutex::new(Globals {
			tx: None,
			app: None,
			hook_thread_id: 0,
			ctrl_down: false,
			alt_down: false,
			shift_down: false,
			chord_kept: [None; 2],
			rctrl_presses: Vec::new(),
			held: std::collections::HashSet::new(),
			held_buttons: std::collections::HashSet::new(),
			combo_held: std::collections::HashSet::new(),
			combo_active: std::collections::HashSet::new(),
			video_hwnd: 0,
			routed: std::collections::HashMap::new(),
		})
	})
}

/// Forward one input event to the session.
///
/// The 256-slot input channel is drained one-await-per-event by the hold loop, so a
/// congested link can fill it. A bare `try_send` would then DROP the just-arrived
/// event — fatal if it's a button/key UP (a stuck key/button on the host that never
/// recovers mid-session). So coalescible motion may drop, but press/release EDGES
/// `blocking_send` to wait for a slot. The hook + Interception capture run on plain
/// `std::thread::spawn` threads (never a tokio worker), so blocking here is safe.
/// Hand an input event to the forwarder thread. NEVER blocks: `fwd` runs on the
/// WH_KEYBOARD_LL / WH_MOUSE_LL callback thread, and a callback that stalls past
/// LowLevelHooksTimeout (~300 ms) makes Windows SILENTLY REMOVE that hook. The old
/// `blocking_send` here did exactly that whenever the session channel was full — and the
/// pointer-motion try_sends keep it full — so the first key after a burst of mouse moves
/// killed the keyboard hook for good (mouse still working, no keys, no Ctrl+Alt+Z).
/// One unbounded queue + one thread keeps the events in order; the thread does the
/// (possibly blocking) send. Coalescible motion on a full channel is merged with the next
/// motion instead of dropped, so a congested moment doesn't lose mouse distance.
fn fwd(tx: &Sender<InputEvent>, ev: InputEvent) {
	use std::sync::mpsc;
	use std::sync::OnceLock;
	static Q: OnceLock<Mutex<mpsc::Sender<(Sender<InputEvent>, InputEvent)>>> = OnceLock::new();
	let q = Q.get_or_init(|| {
		let (qtx, qrx) = mpsc::channel::<(Sender<InputEvent>, InputEvent)>();
		std::thread::Builder::new()
			.name("kbdhook-fwd".into())
			.spawn(move || {
				// Edges wait for a slot; motion is merged (never dropped) while the session
				// channel is full — see `util::input_forwarder_loop`.
				crate::util::input_forwarder_loop(qrx, "kbd forwarder", |ev| {
					if matches!(ev, InputEvent::Key { .. }) {
						FWD_KEYS.fetch_add(1, Ordering::Relaxed);
					}
				});
			})
			.expect("spawn kbdhook forwarder");
		Mutex::new(qtx)
	});
	let _ = q.lock().unwrap_or_else(|e| e.into_inner()).send((tx.clone(), ev));
}

/// The active play's input channel (touchpad gesture reader, `win_gesture`). Never blocks.
pub(super) fn session_tx() -> Option<Sender<InputEvent>> {
	globals().try_lock().ok().and_then(|g| g.tx.clone())
}

/// [`fwd`] for the other capture threads of this module family.
pub(super) fn forward(tx: &Sender<InputEvent>, ev: InputEvent) {
	fwd(tx, ev)
}

/// Windows switches the keyboard layout on a bare Ctrl+Shift (and the input language on
/// Alt+Shift): modifiers pressed and released with no other key seen in between. While merely
/// app-focused the modifiers of a Ctrl+Shift combo DO reach the OS, but the hook swallows the
/// trigger key — so releasing them flipped the layout, and the layout switcher took the
/// foreground (seen as "focus lost to ForegroundStaging" right after a Ctrl+Shift+M). A
/// synthetic tap of an unassigned key in between breaks that sequence (the "menu mask key"
/// trick). Injected, so our hooks pass it through; nothing maps it, so nobody acts on it.
fn mask_modifier_hotkey() {
	use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
		SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
	};
	const VK_MASK: u16 = 0xE8; // unassigned
	let key = |flags| INPUT {
		r#type: INPUT_KEYBOARD,
		Anonymous: INPUT_0 {
			ki: KEYBDINPUT { wVk: VK_MASK, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 },
		},
	};
	let inputs = [key(0), key(KEYEVENTF_KEYUP)];
	// SAFETY: two well-formed keyboard INPUTs, the count and struct size match.
	unsafe {
		SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32);
	}
}

/// Send up-strokes for every key still held on the host and clear the set — called
/// whenever forwarding stops (disengage, disable) so no modifier stays stuck remotely.
///
/// MUST NOT be called while holding the `globals()` MutexGuard on the WH_KEYBOARD_LL
/// hook callback thread: `fwd` uses `blocking_send` for key/button UP edges, which would
/// stall the OS input queue (LowLevelHooksTimeout ~300 ms). Use `flush_held_wh` on the
/// hook thread instead.
fn flush_held(g: &mut Globals) {
	if let Some(tx) = &g.tx {
		for code in g.held.drain() {
			fwd(tx, InputEvent::Key { code, down: false });
		}
		// Same for held mouse buttons (drag-and-hold left/right/middle): release each
		// before the gate closes so a click-outside / leave-combo can't leave the host
		// with a stuck button (runaway drag-select). Mirrors the Linux flush_held.
		for button in g.held_buttons.drain() {
			fwd(tx, InputEvent::PointerButton { button, down: false });
		}
	} else {
		g.held.clear();
		g.held_buttons.clear();
	}
	// Per-device routing: each pane gets the up-strokes of what was held on IT.
	for (_, r) in g.routed.drain() {
		for code in r.held {
			fwd(&r.tx, InputEvent::Key { code, down: false });
		}
		for button in r.buttons {
			fwd(&r.tx, InputEvent::PointerButton { button, down: false });
		}
	}
	// Drop the LOCAL chord-modifier tracking too. The combos (Ctrl+Shift+M / Q / F11)
	// and the Ctrl+Alt+Z / 3×RightCtrl release gate on these booleans, and unlike Linux
	// (which re-queries the kernel via `chord_mods` at the trigger moment) Windows trusts
	// them — so a modifier whose UP-stroke is never observed after a disengage edge (the
	// physical key was released while the hook was bypassed, suppressed, or the event was
	// injected) would stay latched true and let a BARE later key mis-fire a combo while
	// merely app-focused. flush_held runs on EVERY disengage/teardown edge, so resetting
	// here keeps the combo gate from ever acting on a stale modifier after control drops.
	g.ctrl_down = false;
	g.alt_down = false;
	g.shift_down = false;
	g.chord_kept = [None; 2];
	g.rctrl_presses.clear();
}

/// Variant of `flush_held` safe to call on the WH_KEYBOARD_LL hook callback thread.
///
/// Drains `held`/`held_buttons` and resets modifier state UNDER the lock (via the
/// caller's `MutexGuard`), then returns the sender + collected events so the caller can
/// drop the guard BEFORE sending.  The actual sends (done by the caller with the guard
/// released) use `try_send` — bounded, non-blocking — which is the correct discipline
/// for the LL hook callback thread where ANY blocking stalls the OS input queue and
/// trips `LowLevelHooksTimeout` (~300 ms).  Up-strokes are never coalescible, so
/// `try_send` may drop them if the channel is full (256 slots); however, a combo fires
/// exactly once, the held set is bounded by physically-reachable keys (≤10 in practice),
/// and a full channel under extreme congestion is preferable to freezing the OS.
fn flush_held_wh(g: &mut std::sync::MutexGuard<'_, Globals>) -> (Option<FlushTx>, Vec<InputEvent>) {
	let tx = g.tx.clone();
	let mut events: Vec<InputEvent> = Vec::with_capacity(g.held.len() + g.held_buttons.len());
	for code in g.held.drain() {
		events.push(InputEvent::Key { code, down: false });
	}
	for button in g.held_buttons.drain() {
		events.push(InputEvent::PointerButton { button, down: false });
	}
	// Per-device routing: each pane's own up-strokes, to that pane.
	let routed = g
		.routed
		.drain()
		.map(|(_, r)| {
			let evs = r
				.held
				.into_iter()
				.map(|code| InputEvent::Key { code, down: false })
				.chain(r.buttons.into_iter().map(|button| InputEvent::PointerButton { button, down: false }))
				.collect();
			(r.tx, evs)
		})
		.collect();
	// Reset modifier tracking (same as flush_held — stale modifier booleans can mis-fire
	// combos on a later bare keypress while merely app-focused).
	g.ctrl_down = false;
	g.alt_down = false;
	g.shift_down = false;
	g.chord_kept = [None; 2];
	g.rctrl_presses.clear();
	(Some(FlushTx { tx, routed }), events)
}

/// Where `flush_held_wh`'s up-strokes go: the default session (`tx`, gets the event list
/// returned beside this) and each routed pane with its own list.
struct FlushTx {
	tx: Option<Sender<InputEvent>>,
	routed: Vec<(Sender<InputEvent>, Vec<InputEvent>)>,
}

/// How long the modifiers of a combo that released control count as still held (`keep_chord`).
const CHORD_KEEP: std::time::Duration = std::time::Duration::from_secs(5);

/// Ctrl+Shift stay "held" after the overlay combo released control.
///
/// The release flush drops the modifier tracking, and for a reason: a modifier whose up-stroke
/// is never seen must not let a bare key fire a combo later (see `flush_held`). But these two
/// ARE down — the combo just fired on them — and nothing else knows it: their down-strokes
/// were swallowed while engaged, so the OS key state says "up" and the webview gets the next M
/// as a bare "m". Without this, holding Ctrl+Shift and pressing M a second time did nothing:
/// the menu opened and would not close (2026-11-14).
///
/// Each one ends at its next real edge (its up-stroke reaches the hook, or the webview relay,
/// which runs while the menu is open), when Pulsar loses the focus, or after `CHORD_KEEP` — so
/// a missed up-stroke can't leave a bare M / Q acting as the combo for long.
fn keep_chord(g: &mut Globals) {
	g.ctrl_down = true;
	g.shift_down = true;
	g.chord_kept = [Some(std::time::Instant::now()); 2];
}

/// End what `keep_chord` kept (a modifier pressed for real since then stays as it is).
fn drop_kept_chord(g: &mut Globals) {
	if g.chord_kept[0].take().is_some() {
		g.ctrl_down = false;
	}
	if g.chord_kept[1].take().is_some() {
		g.shift_down = false;
	}
}

/// Send the up-stroke events collected by `flush_held_wh` AFTER the globals lock has
/// been dropped.  Uses `try_send` (non-blocking) — see `flush_held_wh` for rationale.
fn send_flush_events(flush: Option<FlushTx>, events: Vec<InputEvent>) {
	let Some(flush) = flush else { return };
	if let Some(tx) = flush.tx {
		for ev in events {
			let _ = tx.try_send(ev);
		}
	}
	for (tx, evs) in flush.routed {
		for ev in evs {
			let _ = tx.try_send(ev);
		}
	}
}

/// Arm kiosk auto-engage: the next `enable()` engages immediately (CLI `--connect`).
pub(super) fn arm_kiosk() {
	KIOSK_ENGAGE.store(true, Ordering::SeqCst);
}

// ─────────────────────── Free cursor (remote mode, issue #3) ───────────────────────
// With `kbdhook::free_pointer_session()` the engaged cursor is NOT clipped to the video: a
// move that leaves the video (no button held) releases control and passes through, and a
// move back over the video (Pulsar focused) engages again without a click. CONFINE keeps
// the video rect (the pointer normalization needs it) but no ClipCursor is applied. Only on
// the WH_MOUSE_LL path: the Interception path sends relative deltas and keeps the local
// cursor still, so it has no local position to hand over.

/// The handover is live for the armed session: setting on + remote mode, no host pointer lock
/// (a game that hid the cursor needs the confine), WH_MOUSE_LL mechanism.
fn free_mode() -> bool {
	super::free_pointer_session() && !POINTER_LOCK.load(Ordering::SeqCst) && MECHANISM.load(Ordering::SeqCst) == 2
}

/// A pass over the video may engage. Cleared by an explicit release (Ctrl+Alt+Z, 3×RightCtrl,
/// the overlay combo): the user asked to let go, so hovering must not grab it straight back
/// — the pointer has to leave the video first (or click it). Set again on leaving the video,
/// on a new session and when the session menu closes.
static HOVER_ARMED: AtomicBool = AtomicBool::new(true);
/// The session menu (overlay) is open: hovering the video must not take control from it.
static OVERLAY_OPEN: AtomicBool = AtomicBool::new(false);
/// The last engage/release edge came from the handover (see `kbdhook::hover_edge`).
static HOVER_EDGE: AtomicBool = AtomicBool::new(false);
/// The play id whose first handover engage already showed the "how to release" tooltip.
static HOVER_HINTED: AtomicU64 = AtomicU64::new(u64::MAX);

/// `release_engage_why` reason of the handover's release.
const HOVER_LEAVE: &str = "pointer left the video";

pub(super) fn hover_edge() -> bool {
	HOVER_EDGE.load(Ordering::SeqCst)
}

/// Thread message: re-evaluate the handover (cursor in/out of the video) on hook_thread.
const WM_HOVER: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x32;
static HOVER_QUEUED: AtomicBool = AtomicBool::new(false);

/// Ask hook_thread to run `handle_hover` after the current hook callback (posts only — safe
/// inside the LL callback, which must not touch window state or block).
fn request_hover() {
	let tid = HOOK_TID.load(Ordering::SeqCst);
	if tid != 0
		&& !HOVER_QUEUED.swap(true, Ordering::SeqCst)
		&& unsafe { PostThreadMessageW(tid, WM_HOVER, 0, 0) } == 0
	{
		HOVER_QUEUED.store(false, Ordering::SeqCst);
	}
}

fn mouse_button_down_locally() -> bool {
	use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
	// VK_LBUTTON 0x01, VK_RBUTTON 0x02, VK_MBUTTON 0x04.
	[0x01, 0x02, 0x04].iter().any(|vk| unsafe { GetAsyncKeyState(*vk) } as u16 & 0x8000 != 0)
}

/// hook_thread's WM_HOVER handler: engaged + cursor outside the video + no button held →
/// release; disengaged + cursor over the video + Pulsar focused → engage.
fn handle_hover() {
	use windows_sys::Win32::Foundation::{HWND, POINT};
	use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
	HOVER_QUEUED.store(false, Ordering::SeqCst);
	if !free_mode() || !ENABLED.load(Ordering::SeqCst) || !MOUSE_CAPTURE.load(Ordering::SeqCst) {
		return;
	}
	let (app, held) = {
		let g = globals().lock().unwrap_or_else(|e| e.into_inner());
		(g.app.clone(), !g.held_buttons.is_empty())
	};
	let Some(app) = app else { return };
	// Disengaged while another app is in front: nothing to engage (cheap exit — this runs on
	// every mouse move system-wide while a session is armed).
	if !ENGAGED.load(Ordering::SeqCst) && !APP_FOCUSED.load(Ordering::SeqCst) {
		return;
	}
	if VIDEO_MAIN.load(Ordering::SeqCst) == 0 {
		if let Some(h) = crate::tabwin::window_for_play(&app, LAST_PLAY.load(Ordering::SeqCst))
			.and_then(|w| w.hwnd().ok())
		{
			VIDEO_MAIN.store(h.0 as HWND as isize, Ordering::SeqCst);
		}
	}
	let mut pt = POINT { x: 0, y: 0 };
	if unsafe { GetCursorPos(&mut pt) } == 0 {
		return;
	}
	let inside =
		content_rect().is_some_and(|r| super::confine::contains(r, pt.x, pt.y)) && !over_ovbtn(pt.x, pt.y);
	if ENGAGED.load(Ordering::SeqCst) {
		if !inside && !held {
			HOVER_ARMED.store(true, Ordering::SeqCst);
			release_engage_why(&app, HOVER_LEAVE);
		}
		return;
	}
	if !inside {
		HOVER_ARMED.store(true, Ordering::SeqCst);
		return;
	}
	// A picture-in-picture session is taken with a click only (issue #18): the pointer
	// crosses a small window on its way to other apps all the time.
	if crate::pip::is_pip_play(LAST_PLAY.load(Ordering::SeqCst)) {
		return;
	}
	if !HOVER_ARMED.load(Ordering::SeqCst)
		|| OVERLAY_OPEN.load(Ordering::SeqCst)
		|| STREAM_STALLED.load(Ordering::SeqCst)
		|| mouse_button_down_locally()
		|| !matches!(foreground_owner(), FgOwner::Ours)
	{
		return;
	}
	// The first handover engage of a session keeps its tooltip (it says how to let go).
	let id = LAST_PLAY.load(Ordering::SeqCst);
	HOVER_EDGE.store(HOVER_HINTED.swap(id, Ordering::SeqCst) == id, Ordering::SeqCst);
	tracing::info!("pointer entered the video → engage (free cursor)");
	engage_edge(&app);
}

/// The renderer's overlay-open button (client fractions of the renderer window; None =
/// hidden). Over it the handover counts the pointer as outside the video, so the button
/// stays clickable instead of the click going to the remote.
static OVBTN_FRAC: Mutex<Option<(f32, f32, f32, f32)>> = Mutex::new(None);
/// The renderer window's screen rect as last measured by `content_rect` (LTRB).
static RENDER_RECT: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);

pub(super) fn set_ovbtn_frac(f: Option<(f32, f32, f32, f32)>) {
	*OVBTN_FRAC.lock().unwrap_or_else(|e| e.into_inner()) = f;
}

/// The screen point lies on the overlay-open button. try_lock only: also called from the LL
/// mouse callback (a busy lock = "not on it", the next move re-checks).
fn over_ovbtn(x: i32, y: i32) -> bool {
	let Some(f) = OVBTN_FRAC.try_lock().ok().and_then(|g| *g) else { return false };
	let Some((l, t, r, b)) = RENDER_RECT.try_lock().ok().and_then(|g| *g) else { return false };
	let (w, h) = ((r - l) as f32, (b - t) as f32);
	let fx = (x - l) as f32 / w;
	let fy = (y - t) as f32 / h;
	fx >= f.0 && fx < f.2 && fy >= f.1 && fy < f.3
}

/// The setting flipped: apply it to a live engagement right away (clip on / clip off).
pub(super) fn pointer_free_changed() {
	if ENGAGED.load(Ordering::SeqCst) {
		request_reclip(None);
	}
}

/// Cursor-confine rectangle (screen px, LTRB) re-asserted on every mouse event while
/// engaged — the OS clears ClipCursor on focus changes / display events, so a one-shot
/// clip wouldn't survive. `None` = not confined (released). Set by `confine_to_video`.
static CONFINE: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);

/// The Pulsar main window while confined (the renderer child is looked up under it).
static VIDEO_MAIN: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// Where the video sits inside the renderer window, as client fractions (from the renderer's
/// `vidsink-vrect` line). `None` = not reported yet → the whole renderer window.
static VIDEO_FRAC: Mutex<Option<(f32, f32, f32, f32)>> = Mutex::new(None);

pub fn set_video_frac(x0: f32, y0: f32, x1: f32, y1: f32) {
	let next = Some((x0, y0, x1, y1));
	let prev = std::mem::replace(&mut *VIDEO_FRAC.lock().unwrap_or_else(|e| e.into_inner()), next);
	// The picture area moved (letterbox / stretch / rotation change): re-clip right away.
	if prev != next && ENGAGED.load(Ordering::SeqCst) {
		request_reclip(None);
	}
}

/// The on-screen rectangle (screen px, LTRB) the video is actually drawn in: the renderer
/// child window (`PulsarRenderChild`) narrowed to its picture area (letterbox bars / stretch /
/// rotation as the renderer reports them). Falls back to the main window's client area.
/// `None` when nothing usable is on screen (inactive tab parks the child 1x1 offscreen).
fn content_rect() -> Option<(i32, i32, i32, i32)> {
	use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
	use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
	use windows_sys::Win32::UI::WindowsAndMessaging::{
		FindWindowExW, GetClientRect, GetCursorPos, GetWindowRect, IsWindowVisible,
	};
	let main = VIDEO_MAIN.load(Ordering::SeqCst) as HWND;
	if main.is_null() {
		return None;
	}
	let class: Vec<u16> = "PulsarRenderChild\0".encode_utf16().collect();
	// Several sessions = several renderer children: an inactive tab's is parked 1x1 offscreen,
	// and the FIRST one found was often that parked child — no usable rect, so the clip was
	// never re-applied and the mouse walked out of the video after a tab switch. Pick the
	// on-screen child under the cursor (split panes), else the largest on-screen one.
	let mut cursor = POINT { x: 0, y: 0 };
	let have_cursor = unsafe { GetCursorPos(&mut cursor) } != 0;
	let mut best: Option<(RECT, bool, i64)> = None;
	let mut child: HWND = std::ptr::null_mut();
	loop {
		child = unsafe { FindWindowExW(main, child, class.as_ptr(), std::ptr::null()) };
		if child.is_null() {
			break;
		}
		let mut r: RECT = unsafe { std::mem::zeroed() };
		if unsafe { IsWindowVisible(child) } == 0 || unsafe { GetWindowRect(child, &mut r) } == 0 {
			continue;
		}
		if r.right - r.left < 8 || r.bottom - r.top < 8 {
			continue;
		}
		let area = (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
		let under = have_cursor
			&& cursor.x >= r.left
			&& cursor.x < r.right
			&& cursor.y >= r.top
			&& cursor.y < r.bottom;
		let better = match best {
			None => true,
			Some((_, bu, ba)) => (under && !bu) || (under == bu && area > ba),
		};
		if better {
			best = Some((r, under, area));
		}
	}
	let mut rc: RECT = unsafe { std::mem::zeroed() };
	let (l, t, r, b, frac) = if let Some((r, _, _)) = best {
		*RENDER_RECT.lock().unwrap_or_else(|e| e.into_inner()) = Some((r.left, r.top, r.right, r.bottom));
		let frac = *VIDEO_FRAC.lock().unwrap_or_else(|e| e.into_inner());
		(r.left, r.top, r.right, r.bottom, frac)
	} else {
		if unsafe { GetClientRect(main, &mut rc) } == 0 {
			return None;
		}
		let mut tl = POINT { x: rc.left, y: rc.top };
		let mut br = POINT { x: rc.right, y: rc.bottom };
		unsafe {
			ClientToScreen(main, &mut tl);
			ClientToScreen(main, &mut br);
		}
		(tl.x, tl.y, br.x, br.y, None)
	};
	let rect = super::confine::video_rect((l, t, r, b), frac)?;
	// Trim to the virtual desktop (all monitors): Windows keeps the clip intersected with
	// it, so an untrimmed rect would never match GetClipCursor (see reassert_confine).
	use windows_sys::Win32::UI::WindowsAndMessaging::{
		GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
	};
	let (vx, vy, vw, vh) = unsafe {
		(
			GetSystemMetrics(SM_XVIRTUALSCREEN),
			GetSystemMetrics(SM_YVIRTUALSCREEN),
			GetSystemMetrics(SM_CXVIRTUALSCREEN),
			GetSystemMetrics(SM_CYVIRTUALSCREEN),
		)
	};
	if vw <= 0 || vh <= 0 {
		return Some(rect);
	}
	super::confine::intersect(rect, (vx, vy, vx + vw, vy + vh))
		.filter(|r| r.2 - r.0 >= super::confine::MIN_SIDE && r.3 - r.1 >= super::confine::MIN_SIDE)
}

/// Re-measure the video rect and re-apply the clip (the OS drops ClipCursor on focus and
/// display changes; the window can move, resize or go fullscreen). Runs on hook_thread —
/// from its 100 ms safety-net timer, the window/foreground WinEvents and the LL mouse hook's
/// overshoot request — and on the Interception thread; never inside an LL hook callback.
/// Only calls ClipCursor when the clip in force differs from the video rect. No-op when not
/// confined.
fn reassert_confine() {
	use windows_sys::Win32::Foundation::RECT;
	use windows_sys::Win32::UI::WindowsAndMessaging::{ClipCursor, GetClipCursor};
	if CONFINE.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
		return;
	}
	let Some((l, t, r, b)) = content_rect() else {
		return;
	};
	{
		let mut c = CONFINE.lock().unwrap_or_else(|e| e.into_inner());
		if c.is_none() {
			return; // released while we measured
		}
		*c = Some((l, t, r, b));
	}
	let mut cur: RECT = unsafe { std::mem::zeroed() };
	let have = unsafe { GetClipCursor(&mut cur) } != 0;
	if free_mode() {
		// Free cursor: the rect is kept for the pointer normalization only. Drop a clip of
		// ours still in force (the setting was just switched on, a pointer lock ended).
		if have && (cur.left, cur.top, cur.right, cur.bottom) == (l, t, r, b) {
			unsafe { ClipCursor(std::ptr::null()) };
		}
		return;
	}
	if have && (cur.left, cur.top, cur.right, cur.bottom) == (l, t, r, b) {
		return;
	}
	// Rate-limited diagnostic: how often Windows dropped/changed our clip.
	static REAPPLIED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
	static LAST_LOG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
	let n = REAPPLIED.fetch_add(1, Ordering::Relaxed) + 1;
	let now = now_ms();
	if n == 1 || now.saturating_sub(LAST_LOG_MS.load(Ordering::Relaxed)) >= 2000 {
		LAST_LOG_MS.store(now, Ordering::Relaxed);
		tracing::info!(
			n,
			was = ?(cur.left, cur.top, cur.right, cur.bottom),
			rect = ?(l, t, r, b),
			"cursor clip lost or stale while engaged — re-applied"
		);
	}
	let rc = RECT {
		left: l,
		top: t,
		right: r,
		bottom: b,
	};
	unsafe {
		ClipCursor(&rc);
	}
}

/// hook_thread's id (the PostThreadMessage target for `request_reclip`). 0 = not running.
static HOOK_TID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Thread message: re-assert the clip now (and move the cursor back inside, see RECLIP_POS).
const WM_RECLIP: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x31;
/// A WM_RECLIP is already queued — coalesces a burst of overshooting moves into one post.
static RECLIP_QUEUED: AtomicBool = AtomicBool::new(false);
/// Where the cursor must be put after the re-clip (the clamped spot of the last overshooting
/// move), packed by `confine::pack_pos`; valid only while RECLIP_HAS_POS is set (every u64,
/// incl. u64::MAX = (-1, -1), is a real position).
static RECLIP_POS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RECLIP_HAS_POS: AtomicBool = AtomicBool::new(false);

/// Ask hook_thread to re-assert the clip as soon as the current hook callback returns —
/// safe to call from inside the LL mouse callback (it only posts a message) and from any
/// other thread (renderer stats reader, Tauri commands).
fn request_reclip(pos: Option<(i32, i32)>) {
	if let Some((x, y)) = pos {
		RECLIP_POS.store(super::confine::pack_pos(x, y), Ordering::SeqCst);
		RECLIP_HAS_POS.store(true, Ordering::SeqCst);
	}
	let tid = HOOK_TID.load(Ordering::SeqCst);
	if tid != 0
		&& !RECLIP_QUEUED.swap(true, Ordering::SeqCst)
		&& unsafe { PostThreadMessageW(tid, WM_RECLIP, 0, 0) } == 0
	{
		RECLIP_QUEUED.store(false, Ordering::SeqCst);
	}
}

/// hook_thread's WM_RECLIP handler: re-clip, then put the cursor on the clamped spot of the
/// overshooting move that was suppressed (so a swipe still reaches — and slides along — the
/// edge instead of stopping one delta short). SetCursorPos is injected input, which our LL
/// hook passes through untouched.
fn handle_reclip() {
	RECLIP_QUEUED.store(false, Ordering::SeqCst);
	let has_pos = RECLIP_HAS_POS.swap(false, Ordering::SeqCst);
	let pos = RECLIP_POS.load(Ordering::SeqCst);
	if !ENGAGED.load(Ordering::SeqCst) {
		return;
	}
	reassert_confine();
	if has_pos && !POINTER_LOCK.load(Ordering::SeqCst) && !free_mode() {
		let rect = *CONFINE.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(rect) = rect {
			let (x, y) = super::confine::unpack_pos(pos);
			let (x, y) = super::confine::clamp_into(rect, x, y);
			unsafe {
				windows_sys::Win32::UI::WindowsAndMessaging::SetCursorPos(x, y);
			}
		}
	}
}

/// Free the cursor (ClipCursor(NULL)) and forget the confine rect — for disengage paths
/// that don't go through `release_engage` (disable / implicit click-outside release).
fn clear_confine() {
	use windows_sys::Win32::UI::WindowsAndMessaging::ClipCursor;
	*CONFINE.lock().unwrap() = None;
	unsafe {
		ClipCursor(std::ptr::null());
	}
}

/// Confine the cursor to the VIDEO itself while engaged — the picture area of the renderer
/// window (letterbox bars excluded), so the pointer can neither leave Pulsar nor wander onto
/// the app's own tabs/chrome; Ctrl+Alt+Z / 3xRightCtrl release it. `on=false` frees it
/// (ClipCursor(NULL)). The rect is re-measured by `reassert_confine` (events + 100 ms timer).
fn confine_to_video(app: &AppHandle, on: bool) {
	use windows_sys::Win32::Foundation::{HWND, RECT};
	use windows_sys::Win32::UI::WindowsAndMessaging::ClipCursor;

	if !on {
		*CONFINE.lock().unwrap() = None;
		globals().lock().unwrap().video_hwnd = 0;
		unsafe {
			ClipCursor(std::ptr::null());
		}
		return;
	}
	// The window showing the armed session (main, or a detached tab window).
	let Some(main_hwnd) = crate::tabwin::window_for_play(app, LAST_PLAY.load(Ordering::SeqCst))
		.and_then(|w| w.hwnd().ok())
		.map(|h| h.0 as HWND)
	else {
		return;
	};
	// Cache the window for the WH_MOUSE_LL absolute-pointer normalization (see handle_mouse_wh).
	globals().lock().unwrap().video_hwnd = main_hwnd as isize;
	VIDEO_MAIN.store(main_hwnd as isize, Ordering::SeqCst);
	let Some((l, t, r, b)) = content_rect() else {
		return;
	};
	*CONFINE.lock().unwrap() = Some((l, t, r, b));
	if free_mode() {
		return; // free cursor: rect for the normalization only, no clip
	}
	let rc = RECT {
		left: l,
		top: t,
		right: r,
		bottom: b,
	};
	unsafe {
		ClipCursor(&rc);
	}
}

/// Take control: start forwarding + suppressing input. Idempotent; emits
/// `kbd-engaged` on the rising edge (drives the UI hint + renderer cursor state).
/// The stream is stopped (renderer `ov stalled 1`): no engaging until it is back.
static STREAM_STALLED: AtomicBool = AtomicBool::new(false);

pub(super) fn set_stream_stalled(app: &AppHandle, stalled: bool) {
	if STREAM_STALLED.swap(stalled, Ordering::SeqCst) != stalled {
		tracing::info!(stalled, "stream stopped/resumed → input capture {}", if stalled { "released + locked" } else { "allowed" });
	}
	if stalled {
		release_engage_why(app, "stream stopped");
	}
}

pub(super) fn engage(app: &AppHandle) {
	HOVER_EDGE.store(false, Ordering::SeqCst);
	engage_edge(app);
}

/// `engage` without resetting HOVER_EDGE (the handover sets it first).
fn engage_edge(app: &AppHandle) {
	PENDING_ENGAGE.store(u64::MAX, Ordering::SeqCst);
	if STREAM_STALLED.load(Ordering::SeqCst) {
		tracing::info!("engage refused: the stream is stopped");
		return;
	}
	if !ENGAGED.swap(true, Ordering::SeqCst) {
		*ENGAGED_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
		tracing::info!(kcalls = KCALLS.load(Ordering::Relaxed), app_focused = APP_FOCUSED.load(Ordering::SeqCst), "kbd capture ENGAGED");
		// Trap the cursor to the streamed screen so it can't roam to another monitor.
		confine_to_video(app, true);
		let _ = app.emit("kbd-engaged", ());
	}
}

/// An AUTOMATIC engage (not a click): engages only while Pulsar is the focused app,
/// otherwise waits for the focus (see PENDING_ENGAGE).
pub(super) fn engage_auto(app: &AppHandle, why: &str) {
	if crate::focus_gate::app_focused() {
		engage(app);
	} else {
		let id = LAST_PLAY.load(Ordering::SeqCst);
		PENDING_ENGAGE.store(id, Ordering::SeqCst);
		tracing::info!(id, why, "auto-engage deferred: Pulsar is not the focused app — engaging when it gets the focus");
	}
}

/// Pulsar got the focus: run a deferred auto-engage for the armed session, if any.
fn try_pending_engage() {
	let id = PENDING_ENGAGE.load(Ordering::SeqCst);
	if id == u64::MAX || !ENABLED.load(Ordering::SeqCst) || LAST_PLAY.load(Ordering::SeqCst) != id {
		return;
	}
	if !crate::focus_gate::app_focused() {
		return;
	}
	let app = globals().lock().unwrap_or_else(|e| e.into_inner()).app.clone();
	if let Some(app) = app {
		tracing::info!(id, "Pulsar focused → deferred auto-engage");
		engage(&app);
	}
}

/// Drop control WITHOUT ending the session (the user keeps the video and can click
/// back in). Emits `kbd-released` on the falling edge and releases any keys still
/// held on the host.
pub(super) fn release_engage(app: &AppHandle) {
	release_engage_why(app, "api");
}

/// `release_engage` with the caller named in the log line (focus loss vs overlay vs API).
pub(super) fn release_engage_why(app: &AppHandle, why: &str) {
	HOVER_EDGE.store(why == HOVER_LEAVE, Ordering::SeqCst);
	if why == "overlay" {
		HOVER_ARMED.store(false, Ordering::SeqCst); // the menu is opening over the video
	}
	pinch_end(true);
	// Already disengaged (e.g. by a combo) but a clip is still in force: free it anyway.
	if !ENGAGED.load(Ordering::SeqCst) && CONFINE.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
		clear_confine();
	}
	if ENGAGED.swap(false, Ordering::SeqCst) {
		tracing::info!(why, kcalls = KCALLS.load(Ordering::Relaxed), "kbd capture RELEASED");
		confine_to_video(app, false); // free the cursor — local desktop usable again
		// Collect flush events under the lock, then drop it BEFORE sending — `fwd`
		// uses `blocking_send` which PANICS when called from a tokio worker thread
		// (set_overlay / kbd_capture_stop are async Tauri commands). Use the
		// non-blocking flush_held_wh + send_flush_events pattern throughout.
		let (tx, events) = flush_held_wh(&mut globals().lock().unwrap_or_else(|e| e.into_inner()));
		send_flush_events(tx, events);
		let _ = app.emit("kbd-released", ());
	}
}

// ─────────────────────────── Interception path ───────────────────────────
// On machines where the Interception driver is installed (incl. ASTER multiseat,
// where WH_KEYBOARD_LL is bypassed) we capture *below* the OS hook layer via the
// driver's user-mode DLL, loaded at runtime so the app still runs without it.

type ItCreate = unsafe extern "C" fn() -> *mut c_void;
type ItPredicate = extern "C" fn(i32) -> i32;
type ItSetFilter = unsafe extern "C" fn(*mut c_void, ItPredicate, u16);
type ItWait = unsafe extern "C" fn(*mut c_void) -> i32;
type ItReceive = unsafe extern "C" fn(*mut c_void, i32, *mut u8, u32) -> i32;
type ItSend = unsafe extern "C" fn(*mut c_void, i32, *const u8, u32) -> i32;
/// `interception_get_hardware_id(ctx, device, buffer, size_in_bytes)` → bytes written (a
/// REG_MULTI_SZ of the device's hardware ids). Per-device routing maps a device index to its
/// Raw Input key with it.
type ItGetHwid = unsafe extern "C" fn(*mut c_void, i32, *mut c_void, u32) -> u32;

/// Resolved Interception entry points + a live context. `_lib` keeps the DLL
/// mapped (the fn pointers point into it). All calls happen on the capture
/// thread; the struct is treated as Send/Sync so it can live in a static.
struct Interception {
	_lib: Library,
	set_filter: ItSetFilter,
	wait: ItWait,
	receive: ItReceive,
	send: ItSend,
	is_kbd: ItPredicate,
	is_mouse: ItPredicate,
	get_hwid: Option<ItGetHwid>,
	ctx: *mut c_void,
}
unsafe impl Send for Interception {}
unsafe impl Sync for Interception {}

static INTERCEPT: OnceLock<Interception> = OnceLock::new();
/// 0 = undecided, 1 = Interception driver, 2 = WH_KEYBOARD_LL fallback.
static MECHANISM: AtomicU8 = AtomicU8::new(0);

/// The local cursor follows the mouse while engaged: true on the WH_MOUSE_LL path (absolute,
/// clipped to the video), false with Interception (relative deltas, the cursor stays still)
/// and while per-device routing is on (the mouse hook swallows every move). Undecided (no arm
/// yet) counts as true; the engage sync loop re-sends the line once it is known.
pub(super) fn cursor_follows_mouse() -> bool {
	MECHANISM.load(Ordering::SeqCst) != 1 && !ROUTING.load(Ordering::SeqCst)
}
/// Also capture the MOUSE (relative) — only in native-renderer mode, where there's
/// no webview canvas to read pointer events from.
static MOUSE_CAPTURE: AtomicBool = AtomicBool::new(false);

/// Turn the Interception keyboard (and, in native mode, mouse) filter on while
/// controlling, off otherwise. Only the controlling instance keeps it on, so
/// concurrent instances on the same box don't fight over input. No-op unless the
/// Interception mechanism is active.
fn set_capture_filter(on: bool) {
	if MECHANISM.load(Ordering::SeqCst) != 1 {
		return;
	}
	if let Some(it) = INTERCEPT.get() {
		// KEY_DOWN(0x01) | KEY_UP(0x02) while on; NONE(0x00) while off.
		unsafe { (it.set_filter)(it.ctx, it.is_kbd, if on { 0x0003 } else { 0x0000 }) };
		if MOUSE_CAPTURE.load(Ordering::SeqCst) {
			// FILTER_MOUSE_ALL (0xFFFF) captures move + buttons + wheel.
			unsafe { (it.set_filter)(it.ctx, it.is_mouse, if on { 0xFFFF } else { 0x0000 }) };
		}
	}
}

/// Load interception.dll and open a context. Returns None if the DLL is missing
/// or the driver isn't installed/active — the caller then falls back to the
/// WH_KEYBOARD_LL hook.
fn init_interception() -> Option<Interception> {
	// Search order: next to the exe / PATH (the dev layout), then the bundled copy
	// under resources/interception/ — the INSTALLED app ships it there (NSIS
	// `resources` list), and without this fallback an installed Pulsar silently
	// dropped to the WH_KEYBOARD_LL hook, which ASTER bypasses ("engaged but
	// nothing forwards" on multiseat machines).
	let lib = unsafe { Library::new("interception.dll") }.ok().or_else(|| {
		let p = std::env::current_exe()
			.ok()?
			.parent()?
			.join("resources")
			.join("interception")
			.join("interception.dll");
		unsafe { Library::new(p) }.ok()
	})?;
	unsafe {
		let create: ItCreate = *lib.get(b"interception_create_context\0").ok()?;
		let set_filter: ItSetFilter = *lib.get(b"interception_set_filter\0").ok()?;
		let wait: ItWait = *lib.get(b"interception_wait\0").ok()?;
		let receive: ItReceive = *lib.get(b"interception_receive\0").ok()?;
		let send: ItSend = *lib.get(b"interception_send\0").ok()?;
		let is_kbd: ItPredicate = *lib.get(b"interception_is_keyboard\0").ok()?;
		let is_mouse: ItPredicate = *lib.get(b"interception_is_mouse\0").ok()?;
		let get_hwid: Option<ItGetHwid> = lib.get(b"interception_get_hardware_id\0").ok().map(|f| *f);
		let ctx = create();
		if ctx.is_null() {
			return None;
		}
		Some(Interception {
			_lib: lib,
			set_filter,
			wait,
			receive,
			send,
			is_kbd,
			is_mouse,
			get_hwid,
			ctx,
		})
	}
}

// ─────────────── Per-device routing (split screen, `set_kbm_lock`) ───────────────
// While the screen is split and a keyboard / mouse is locked to a pane (`ROUTING`, refreshed
// by `kbdhook::refresh_kbm_routing` every 100 ms), each event goes to its device's lock owner;
// an unlocked device keeps the default (focused) session. Off, nothing below runs.
//
// - Interception: every stroke carries its device index; `interception_key` maps it to the Raw
//   Input key through the driver's hardware ids.
// - LL hooks: they carry no device. Raw Input (`RIDEV_INPUTSINK`, `raw_mouse_proc`) does, but
//   Windows calls the LL hooks FIRST and a key a hook swallows never reaches Raw Input (mouse
//   input still does — measured 2026-12-08). So while routing the keyboard hook (and the
//   renderer's, via its `kbroute 1` line) lets ordinary keys through, `raw_input_routed`
//   forwards them by device, and the focused renderer child drops the local key messages
//   while engaged. Keys the OS acts on before any window (Win, Alt+Tab, Alt+Esc, Ctrl+Esc —
//   `devkeys::routed_system_key`) are still swallowed by the hooks and go to the keyboard Raw
//   Input saw last. The mouse hook swallows everything; Raw Input forwards each mouse as
//   RELATIVE motion + buttons + wheel (one OS cursor, several panes).
// Unknown devices (injected input, the webview key relay) go to the default session.
static ROUTING: AtomicBool = AtomicBool::new(false);
/// The app handle routing looks the lock owners' sessions up with (set by `enable`).
static ROUTE_APP: Mutex<Option<AppHandle>> = Mutex::new(None);
/// The key of the keyboard Raw Input reported last (gets the hooks' swallowed system keys).
static LAST_RAW_KBD: Mutex<Option<String>> = Mutex::new(None);
/// Post to hook_thread: (un)register the Raw Input keyboard sink (wParam 1 / 0).
const WM_KBD_RAW: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x33;
/// hook_thread's Raw Input window (0 = none).
static RAW_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Routing on / off (see above); returns `on`. An edge releases everything held: it was
/// forwarded under the other rule and its up-stroke would now go elsewhere.
pub(super) fn set_routing(on: bool) -> bool {
	if ROUTING.swap(on, Ordering::SeqCst) != on {
		tracing::info!(on, mechanism = MECHANISM.load(Ordering::SeqCst), "kbd: split per-device keyboard / mouse routing");
		let (flush, evs) = flush_held_wh(&mut globals().lock().unwrap_or_else(|e| e.into_inner()));
		send_flush_events(flush, evs);
		let tid = HOOK_TID.load(Ordering::SeqCst);
		if tid != 0 {
			// SAFETY: a plain message to our own hook thread.
			unsafe { PostThreadMessageW(tid, WM_KBD_RAW, on as usize, 0) };
		}
	}
	on
}

/// The renderer's keyboard hook must let ordinary keys through (LL-hook routing only).
pub(super) fn renderer_passes_keys() -> bool {
	ROUTING.load(Ordering::SeqCst) && MECHANISM.load(Ordering::SeqCst) == 2
}

/// LL-hook routing is live for keys right now: the hooks let ordinary keys through and Raw
/// Input forwards them, so the webview / renderer key relays must not send them again.
fn raw_keys_live() -> bool {
	renderer_passes_keys() && ENGAGED.load(Ordering::SeqCst)
}

/// The lock owner's session for a device key (`None` = default session).
fn route_of(key: &str) -> Option<(u64, Sender<InputEvent>)> {
	let app = ROUTE_APP.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
	super::owner_tx(&app, key)
}

/// The Raw Input key of an Interception device index (1..=20), cached per device-list build.
fn interception_key(it: &Interception, device: i32) -> Option<String> {
	static CACHE: Mutex<(u64, Vec<Option<String>>)> = Mutex::new((0, Vec::new()));
	let t = super::win_devices::table(false);
	let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
	if c.0 != t.gen || c.1.is_empty() {
		*c = (t.gen, interception_keys(it, &t));
	}
	c.1.get(device as usize).cloned().flatten()
}

fn interception_keys(it: &Interception, t: &super::win_devices::Table) -> Vec<Option<String>> {
	let mut out: Vec<Option<String>> = vec![None; 21];
	let Some(get) = it.get_hwid else {
		tracing::warn!("kbd: interception_get_hardware_id missing — per-device routing sends everything to the selected screen");
		return out;
	};
	// Identical devices share their hardware ids: the n-th of them takes the n-th path.
	let mut seen: Vec<(Vec<String>, usize)> = Vec::new();
	for dev in 1..=20i32 {
		let mut buf = [0u16; 512];
		// SAFETY: the size is the buffer's, in bytes.
		let n = unsafe { get(it.ctx, dev, buf.as_mut_ptr().cast(), (buf.len() * 2) as u32) } as usize;
		if n == 0 {
			continue;
		}
		let ids = super::devkeys::parse_multi_sz(&buf[..(n / 2).min(buf.len())]);
		if ids.is_empty() {
			continue;
		}
		let kind = if (it.is_kbd)(dev) != 0 { "keyboard" } else { "mouse" };
		let nth = match seen.iter_mut().find(|(h, _)| *h == ids) {
			Some((_, c)) => {
				*c += 1;
				*c - 1
			}
			None => {
				seen.push((ids.clone(), 1));
				0
			}
		};
		out[dev as usize] = super::win_devices::key_of_hwids(t, &ids, kind, nth);
	}
	tracing::info!(devices = ?out.iter().enumerate().filter_map(|(i, k)| k.as_ref().map(|k| (i, k.clone()))).collect::<Vec<_>>(), "kbd: Interception devices → keys");
	out
}

/// (Un)register the Raw Input keyboard sink on hook_thread's window — only while routing, so
/// the process' keyboard Raw Input registration is left alone otherwise.
unsafe fn register_raw_keyboard(on: bool) {
	use windows_sys::Win32::UI::Input::{RegisterRawInputDevices, RAWINPUTDEVICE, RIDEV_INPUTSINK, RIDEV_REMOVE};
	let hwnd = RAW_HWND.load(Ordering::SeqCst);
	// No window, or the device test holds the registration (it restores this one when done).
	if hwnd == 0 || super::win_identify::owns_raw() {
		return;
	}
	let rid = RAWINPUTDEVICE {
		usUsagePage: 0x01,
		usUsage: 0x06,
		dwFlags: if on { RIDEV_INPUTSINK } else { RIDEV_REMOVE },
		hwndTarget: if on { hwnd as _ } else { std::ptr::null_mut() },
	};
	if RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) == 0 {
		tracing::warn!(on, err = %std::io::Error::last_os_error(), "RegisterRawInputDevices(keyboard) failed — routed keys go to the selected screen");
	}
}

/// One Raw Input event while LL-hook routing is on (hook_thread, outside any hook callback).
unsafe fn raw_input_routed(raw: &windows_sys::Win32::UI::Input::RAWINPUT) {
	use windows_sys::Win32::UI::Input::{RIM_TYPEKEYBOARD, RIM_TYPEMOUSE};
	static PAUSE_TAIL: AtomicBool = AtomicBool::new(false);
	let dev = raw.header.hDevice as isize;
	if raw.header.dwType == RIM_TYPEKEYBOARD {
		let kb = raw.data.keyboard;
		// Injected keys (no device) pass the hooks as always; 0xFF = half of an escape sequence.
		if dev == 0 || kb.VKey == 0xFF {
			return;
		}
		let key = super::win_devices::key_of_handle(dev);
		*LAST_RAW_KBD.lock().unwrap_or_else(|e| e.into_inner()) = key.clone();
		// RI_KEY_BREAK 0x01, RI_KEY_E0 0x02, RI_KEY_E1 0x04 — Interception's bits.
		let down = kb.Flags & 0x01 == 0;
		let evdev = if kb.Flags & 0x04 != 0 {
			// Pause = E1 1D then 45: the 1D carries the edge, the 45 that follows is dropped.
			(kb.MakeCode == 0x1D).then(|| {
				PAUSE_TAIL.store(true, Ordering::SeqCst);
				119
			})
		} else if kb.MakeCode == 0x45 && PAUSE_TAIL.swap(false, Ordering::SeqCst) {
			None
		} else {
			scancode_to_evdev(kb.MakeCode, kb.Flags & 0x02 != 0)
		};
		if let Some(ev) = evdev {
			queue_key_src(ev, down, KeySrc::Dev(key));
		}
	} else if raw.header.dwType == RIM_TYPEMOUSE && MOUSE_CAPTURE.load(Ordering::SeqCst) {
		let m = raw.data.mouse;
		let flags = m.Anonymous.Anonymous.usButtonFlags;
		let data = m.Anonymous.Anonymous.usButtonData as i16;
		if dev == 0 {
			// Injected (a touchpad's synthesized scroll): only its wheel, to the default session.
			if flags & 0x0C00 != 0 {
				handle_mouse(flags & 0x0C00, 0x01, data, 0, 0, None);
			}
			return;
		}
		let route = super::win_devices::key_of_handle(dev).and_then(|k| route_of(&k));
		handle_mouse(flags, m.usFlags as u16, data, m.lLastX, m.lLastY, route);
	}
}

/// Persistent capture thread for the Interception path. Mirrors the proven probe:
/// set the keyboard filter ONCE and **block** on `interception_wait` (the
/// `wait_with_timeout` variant proved unreliable on the installed driver — it
/// never delivered keys). Every key flows through here; we only *suppress + forward*
/// while ENABLED (controlling), otherwise we pass it straight through so local
/// typing is unaffected.
fn capture_thread() {
	let Some(it) = INTERCEPT.get() else { return };
	// NOTE: the filter is toggled by enable()/disable() (set only while THIS
	// instance is controlling), so non-controlling instances don't steal keys from
	// the active one (multi-instance on the same ASTER box). The thread just blocks
	// until a filtered key arrives.
	let mut stroke = [0u8; 24];
	// Pause arrives as two strokes, E1 1D then 45 (the second looks like Num Lock): the
	// verdict of the first (suppress or pass), applied to the tail when it comes.
	let mut pause_tail: Option<bool> = None;
	loop {
		let device = unsafe { (it.wait)(it.ctx) }; // blocks until a keystroke
		if device <= 0 {
			continue;
		}
		let n = unsafe { (it.receive)(it.ctx, device, stroke.as_mut_ptr(), 1) };
		if n <= 0 {
			continue;
		}
		let armed = ENABLED.load(Ordering::SeqCst);
		// Device test (split set-up): a stroke the driver captured never reaches Raw Input.
		if super::identify_on() {
			if let Some(k) = interception_key(it, device) {
				super::identify_activity(&k, if (it.is_kbd)(device) != 0 { "keyboard" } else { "mouse" });
			}
		}
		// Split screen with a keyboard / mouse locked to a pane: the stroke goes to the pane
		// its device is locked to. Off (the usual case) nothing is looked up.
		let route = if armed && ROUTING.load(Ordering::SeqCst) {
			interception_key(it, device).and_then(|k| route_of(&k))
		} else {
			None
		};
		let suppress = if !armed {
			false // not controlling → pass everything straight through
		} else if (it.is_kbd)(device) != 0 {
			// Keyboard stroke: code@0, state@2 (KEY_UP 0x01, E0 0x02, E1 0x04).
			let code = u16::from_le_bytes([stroke[0], stroke[1]]);
			let state = u16::from_le_bytes([stroke[2], stroke[3]]);
			if let (Some(verdict), 0x45) = (pause_tail.take(), code) {
				verdict // the 45 half of Pause's E1 1D 45: same fate as its first half
			} else if state & 0x04 != 0 {
				// E1 sequence = Pause (E1 1D 45): the 1D stroke carries the edge as evdev
				// KEY_PAUSE, the 45 stroke that follows is swallowed or passed with it.
				if code == 0x1D {
					let verdict = handle_key_routed(119, state & 0x01 == 0, route);
					pause_tail = Some(verdict);
					verdict
				} else {
					false
				}
			} else {
				match scancode_to_evdev(code, state & 0x02 != 0) {
					Some(ev) => handle_key_routed(ev, state & 0x01 == 0, route),
					None => false,
				}
			}
		} else {
			// Mouse stroke: state@0 (button/wheel flags), flags@2 (0x01=ABSOLUTE),
			// rolling@4 (wheel), x@8, y@12 (i32 deltas for relative mice).
			let mstate = u16::from_le_bytes([stroke[0], stroke[1]]);
			let mflags = u16::from_le_bytes([stroke[2], stroke[3]]);
			let rolling = i16::from_le_bytes([stroke[4], stroke[5]]);
			let x = i32::from_le_bytes([stroke[8], stroke[9], stroke[10], stroke[11]]);
			let y = i32::from_le_bytes([stroke[12], stroke[13], stroke[14], stroke[15]]);
			handle_mouse(mstate, mflags, rolling, x, y, route)
		};
		if !suppress {
			unsafe { (it.send)(it.ctx, device, stroke.as_ptr(), 1) };
		}
	}
}

/// [`handle_key_routed`] with the default route (the tests' entry point).
#[cfg(test)]
fn handle_key(evdev: u32, down: bool) -> bool {
	handle_key_routed(evdev, down, None)
}

/// Shared key handling for both capture paths: track modifiers, fire the leave
/// combos (Ctrl+Shift+Q leave, Ctrl+Shift+F11 fullscreen — Parsec-style Ctrl+Shift+key;
/// the chords don't collide with any Win11 shell shortcut), forward
/// to the active session. Returns true if the key should be SUPPRESSED locally (it
/// then only acts on the remote).
///
/// `route`: the split pane this key's keyboard is locked to (per-device routing) — that pane's
/// play id + session sender; `None` = the default session, exactly as before. Combos act the
/// same whichever keyboard pressed them; only the forwarding and held-key bookkeeping follow it.
fn handle_key_routed(evdev: u32, down: bool, route: Option<(u64, Sender<InputEvent>)>) -> bool {
	let mut g = globals().lock().unwrap();
	match evdev {
		// L/R Ctrl
		29 | 97 => {
			g.ctrl_down = down;
			g.chord_kept[0] = None; // a real edge: no longer kept
		}
		56 | 100 => g.alt_down = down, // L/R Alt
		// L/R Shift
		42 | 54 => {
			g.shift_down = down;
			g.chord_kept[1] = None;
		}
		_ => {}
	}
	if g.chord_kept.iter().flatten().any(|at| at.elapsed() > CHORD_KEEP) {
		drop_kept_chord(&mut g);
	}
	// Rising-edge detection for combo trigger keys: insert() returns true only on the
	// FIRST press (autorepeat finds the key already in the set → returns false). The
	// else branch clears on key-up, which runs before the ENGAGED gate below, so the
	// set is always cleaned up even when the gate is not taken (e.g. disengaged state
	// where the combos still fire via APP_FOCUSED). Keeping this separate from `held`
	// avoids the dead-lock the combo branches would create: they return early BEFORE
	// the g.held update at the bottom, so a combo_edge check on `held` would never see
	// the first press (held lacks the key at combo-fire time for the same reason).
	// The user's shortcuts (keep on top / small window, Ctrl+Shift+<key>) are combos too.
	let shortcut = u16::try_from(evdev).ok().and_then(super::shortcut_of);
	let combo_key = matches!(evdev, 50 | 16 | 87 | 44) || shortcut.is_some();

	let combo_edge = if combo_key {
		if down {
			let edge = g.combo_held.insert(evdev);
			if edge {
				// Record whether this DOWN-edge is the real chord (modifiers held
				// now), so the key's autorepeat can be suppressed even after a combo's
				// flush_held_wh resets the modifier booleans — WITHOUT eating a BARE
				// M/Q/Z repeat meant for the remote (bare press → chord=false → not
				// recorded → its repeats forward). Mirrors linux.rs keeping the chord
				// test so a bare m/q/z still repeats.
				let chord = ((evdev == 50 || evdev == 16 || evdev == 87 || shortcut.is_some())
					&& g.ctrl_down
					&& g.shift_down)
					|| (evdev == 44 && g.ctrl_down && g.alt_down);
				if chord {
					g.combo_active.insert(evdev);
				}
			}
			edge
		} else {
			g.combo_held.remove(&evdev);
			g.combo_active.remove(&evdev);
			false
		}
	} else {
		false
	};
	// Suppress autorepeat of a combo trigger key while its chord is still held.
	// The down-edge already fired the action; subsequent OS autorepeat events have
	// combo_edge=false (insert() found the key already in combo_held). Without this
	// guard: F11 repeats forward to the host (ENGAGED stays true after fullscreen
	// toggle), and M repeats leak to the local desktop after ENGAGED is cleared.
	// Mirrors linux.rs:716-732 (ev.value()==2 while chord held → continue).
	if combo_key && down && !combo_edge
		&& g.combo_active.contains(&evdev)
		&& (ENGAGED.load(Ordering::SeqCst) || APP_FOCUSED.load(Ordering::SeqCst))
	{
		// Trigger key physically held and already fired its edge → suppress its
		// autorepeat. Two bugs this replaces:
		// (r17-kbd-autorepeat-suppress-unfocused) The old guard read modifier
		// booleans (ctrl_down && shift_down / ctrl_down && alt_down) but carried
		// no ENGAGED||APP_FOCUSED ownership condition, so when Pulsar was
		// disengaged AND another app had focus the hook still swallowed combo-key
		// (M/Q/F11/Z) autorepeats that belonged to the other app.
		// (r17-win-combo-autorepeat-leak) flush_held_wh (called synchronously in
		// the overlay/detach combo blocks) resets ctrl_down/shift_down/alt_down
		// to false; since modifier keys don't autorepeat, those booleans stayed
		// false after the combo fired, so the old 'chord' test was false → the
		// still-held M/Z autorepeats leaked to the local desktop.
		// FIX: combo_active (set only when the down-edge had the chord modifiers) is
		// the discriminator, NOT the modifier booleans (which flush_held_wh resets)
		// and NOT bare combo_held membership. So a BARE M/Q/Z repeat is never in
		// combo_active and forwards to the host normally — the host injects one
		// keydown per event and generates NO repeat of its own, so eating bare
		// repeats would drop remote characters (the r18 regression this fixes).
		return true;
	}
	// Overlay-toggle combo: Ctrl+Shift+M — must work BOTH engaged and merely
	// app-focused (disengaged): the user released control but still wants the menu.
	// Never fires while another app has focus (the hook is global).
	if combo_edge
		&& evdev == 50
		&& g.ctrl_down
		&& g.shift_down
		&& (ENGAGED.load(Ordering::SeqCst) || APP_FOCUSED.load(Ordering::SeqCst))
	{
		// Release control RIGHT HERE, synchronously. The overlay's own release
		// (set_overlay → kbdhook::release) arrives over a webview IPC roundtrip that
		// can lag SECONDS while the video child occludes the webview (WebView2
		// occlusion throttling) — until it landed, the user's next click was still
		// captured and went to the host ("first click swallowed").
		//
		// C16 fix: collect flush events + clone app handle under the lock, then DROP
		// the guard before sending — the WH_KEYBOARD_LL callback thread must not block
		// (LowLevelHooksTimeout ~300 ms), and flush sends must not hold the mutex
		// (blocks disable()/set_focused() during recovery).
		let (flush_tx, flush_evs, was_engaged, app_handle) = if ENGAGED.swap(false, Ordering::SeqCst) {
			tracing::info!("kbd capture RELEASED (overlay combo, immediate)");
			HOVER_EDGE.store(false, Ordering::SeqCst);
			HOVER_ARMED.store(false, Ordering::SeqCst);
			// Free the cursor too (the other release combos do): the menu must be usable and
			// the pointer able to leave the window; without this the clip stayed until an
			// Alt+Tab made Windows drop it.
			clear_confine();
			let (tx, evs) = flush_held_wh(&mut g);
			// The chord's Ctrl+Shift are still down: the same press on M closes the menu again.
			keep_chord(&mut g);
			(tx, evs, true, g.app.clone())
		} else {
			(None, Vec::new(), false, g.app.clone())
		};
		drop(g);
		send_flush_events(flush_tx, flush_evs);
		if was_engaged {
			if let Some(app) = &app_handle {
				let _ = app.emit("kbd-released", ());
			}
		} else {
			mask_modifier_hotkey();
		}
		// Every press, engaged or not (the RELEASED line above only covers the engaged one):
		// "pressed twice before the menu opened" reports need both presses in the log.
		tracing::info!(was_engaged, "overlay combo → overlay-toggle");
		if let Some(app) = &app_handle {
			// `true` = Ctrl+Shift were kept as held (`keep_chord`): the webview relay must
			// treat the next M / Q / F11 as the combo although its event carries no modifiers.
			let _ = app.emit("overlay-toggle", was_engaged);
		}
		return true;
	}
	// End combo: Ctrl+Shift+Q — ends the session. Like the overlay combo it must work
	// BOTH engaged and merely app-focused (the user released control, video still up).
	if combo_edge
		&& evdev == 16
		&& g.ctrl_down
		&& g.shift_down
		&& (ENGAGED.load(Ordering::SeqCst) || APP_FOCUSED.load(Ordering::SeqCst))
	{
		// C16 fix: collect flush events under lock, drop guard, then send non-blocking.
		let (flush_tx, flush_evs) = flush_held_wh(&mut g);
		let app_handle = g.app.clone();
		drop(g);
		send_flush_events(flush_tx, flush_evs); // un-stick the chord on the (still-alive) host
		if !ENGAGED.load(Ordering::SeqCst) {
			mask_modifier_hotkey();
		}
		if let Some(app) = &app_handle {
			let _ = app.emit("kbd-leave", ());
		}
		return true; // never leak the Q locally
	}
	// Fullscreen combo: Ctrl+Shift+F11 — toggles the window's fullscreen state; the
	// session AND control state stay as they are (this is NOT the leave combo).
	if combo_edge
		&& evdev == 87
		&& g.ctrl_down
		&& g.shift_down
		&& (ENGAGED.load(Ordering::SeqCst) || APP_FOCUSED.load(Ordering::SeqCst))
	{
		// Emit OUTSIDE the globals lock: the mouse hook callback takes that lock, and a
		// Tauri IPC emit under it could stall the callback past LowLevelHooksTimeout.
		let app_handle = g.app.clone();
		drop(g);
		if !ENGAGED.load(Ordering::SeqCst) {
			mask_modifier_hotkey();
		}
		if let Some(app) = &app_handle {
			let _ = app.emit("fullscreen-toggle", ());
		}
		return true;
	}
	// The user's shortcuts (issue #18): keep on top / small window. Control stays as it is.
	if let Some(name) = shortcut.filter(|_| {
		combo_edge && g.ctrl_down && g.shift_down && (ENGAGED.load(Ordering::SeqCst) || APP_FOCUSED.load(Ordering::SeqCst))
	}) {
		let app_handle = g.app.clone();
		drop(g);
		if !ENGAGED.load(Ordering::SeqCst) {
			mask_modifier_hotkey();
		}
		if let Some(app) = &app_handle {
			let _ = app.emit("shortcut", name);
		}
		return true;
	}
	// Click-to-engage gate: armed but not engaged → behave as if no hook were
	// installed (no forward, no suppress) so local typing is unaffected.
	if !ENGAGED.load(Ordering::SeqCst) {
		return false;
	}
	// Release combo (matches the on-screen hint): 3×RightCtrl within 1 s DISENGAGES
	// capture (session stays alive; click the video to take control again).
	// Guard: only count true key-down edges (first press), NOT OS autorepeat.
	// g.held was populated by the forwarding path at the bottom for prior key-down events,
	// so on the FIRST physical press g.held lacks 97; every autorepeat finds it present
	// (it was inserted on the first press). This mirrors Linux linux.rs 'ev.value()==1'.
	if down && evdev == 97 && !g.is_held(97) {
		let now = std::time::Instant::now();
		g.rctrl_presses
			.retain(|t| now.duration_since(*t).as_millis() < 1000);
		g.rctrl_presses.push(now);
		if g.rctrl_presses.len() >= 3 {
			g.rctrl_presses.clear();
			// The combo's own down-stroke is on the host too — count it, then flush
			// everything held so nothing stays stuck remotely.
			// C16 fix: collect flush events + app handle under lock, drop guard BEFORE
			// sending — WH_KEYBOARD_LL callback thread must never block on a send.
			g.held.insert(97);
			let (flush_tx, flush_evs) = flush_held_wh(&mut g);
			ENGAGED.store(false, Ordering::SeqCst);
			tracing::info!("kbd capture RELEASED (3xRightCtrl)");
			HOVER_EDGE.store(false, Ordering::SeqCst);
			HOVER_ARMED.store(false, Ordering::SeqCst); // explicit let-go: no hover re-grab
			clear_confine();
			let app_handle = g.app.clone();
			drop(g);
			send_flush_events(flush_tx, flush_evs);
			if let Some(app) = &app_handle {
				let _ = app.emit("kbd-released", ());
				// The USER detached (vs a focus-loss release): the webview drops its control too.
				let _ = app.emit("kbd-detach", ());
			}
			return true;
		}
	}
	// Release combo #2 (the one the engage hint advertises): Ctrl+Alt+Z (evdev 44)
	// — Parsec's detach shortcut, same behavior as 3×RightCtrl above.
	if combo_edge && evdev == 44 && g.ctrl_down && g.alt_down {
		ENGAGED.store(false, Ordering::SeqCst);
		tracing::info!("kbd capture RELEASED (Ctrl+Alt+Z)");
		HOVER_EDGE.store(false, Ordering::SeqCst);
		HOVER_ARMED.store(false, Ordering::SeqCst); // explicit let-go: no hover re-grab
		clear_confine();
		// Un-stick everything held on the host (the chord's up-strokes won't be forwarded).
		// C16 fix: collect flush events + app handle under lock, drop guard BEFORE sending.
		let (flush_tx, flush_evs) = flush_held_wh(&mut g);
		let app_handle = g.app.clone();
		drop(g);
		send_flush_events(flush_tx, flush_evs);
		if let Some(app) = &app_handle {
			let _ = app.emit("kbd-released", ());
			let _ = app.emit("kbd-detach", ()); // user detach (see 3×RightCtrl)
		}
		return true; // never leak the Z locally
	}
	// Clone the sender and build the event BEFORE releasing the lock so the
	// held-set update is atomic with the send decision.  Then drop the lock and
	// call fwd() outside it.
	//
	// This matters on the WH_KEYBOARD_LL path: ll_keyboard_proc runs on the
	// hook callback thread, where ANY blocking is forbidden — it stalls the OS
	// input queue and trips LowLevelHooksTimeout (~300 ms).  fwd() calls
	// blocking_send for non-coalescible edges, so holding the globals() Mutex
	// while blocking also prevents disable()/flush_held()/set_focused() from
	// acquiring the lock (they need it for teardown/recovery).  Drop the guard
	// first so the lock is always free before any potentially-blocking send.
	if let Some((owner, tx)) = route {
		// Per-device routing: the pane's own held set (flushed to that pane).
		let r = g.routed_for(owner, &tx);
		if down {
			r.held.insert(evdev);
		} else {
			r.held.remove(&evdev);
		}
		drop(g);
		fwd(&tx, InputEvent::Key { code: evdev, down });
		return true;
	}
	if let Some(tx) = g.tx.clone() {
		// Track held-on-host keys for the disengage flush (under the lock).
		if down {
			g.held.insert(evdev);
		} else {
			g.held.remove(&evdev);
		}
		// Release the globals lock BEFORE any send — on the WH path this must
		// not block while the OS input queue is held (LL hook callback thread).
		drop(g);
		// Key repeat re-fires down=true; forward each (the host de-dupes).
		fwd(&tx, InputEvent::Key { code: evdev, down });
		return true;
	}
	false
}

/// An Interception wheel stroke (`state` bits, raw `rolling` delta) as a wire scroll.
fn interception_wheel(state: u16, rolling: i16) -> Option<InputEvent> {
	let px = rolling as f64 * 100.0 / 120.0;
	if state & 0x400 != 0 {
		Some(InputEvent::Scroll { dx: 0.0, dy: -px })
	} else if state & 0x800 != 0 {
		Some(InputEvent::Scroll { dx: px, dy: 0.0 })
	} else {
		None
	}
}

/// Forward a captured mouse stroke (native-renderer mode) to the host as relative
/// motion + buttons + wheel, and suppress it locally (cursor lock — the mouse only
/// drives the remote). Returns true (suppress) whenever a session is active.
///
/// `route`: the split pane this mouse is locked to (per-device routing), `None` = the default
/// session. Also fed by Raw Input on the LL-hook path while routing (`raw_input_routed`), whose
/// `usButtonFlags` / `usButtonData` use the same bits as Interception's state / rolling.
fn handle_mouse(state: u16, flags: u16, rolling: i16, x: i32, y: i32, route: Option<(u64, Sender<InputEvent>)>) -> bool {
	// Same click-to-engage gate as handle_key: not engaged → local mouse untouched.
	if !ENGAGED.load(Ordering::SeqCst) {
		return false;
	}
	let mut g = globals().lock().unwrap();
	if g.tx.is_none() {
		return false;
	}
	// A physical click while the LOCAL cursor sits OUTSIDE every Pulsar window must not
	// go to the host — the user is clicking another application. (This happens when the
	// device's MOVES bypass the driver capture — e.g. precision-touchpad pointer
	// injection — so the cursor roams freely while buttons are still intercepted.)
	// Implicit release, Parsec-style: disengage and pass the click through, so the
	// FIRST click switches apps instead of silently clicking the remote.
	if state & (0x001 | 0x004 | 0x010) != 0 {
		use windows_sys::Win32::System::Threading::GetCurrentProcessId;
		use windows_sys::Win32::UI::WindowsAndMessaging::{
			GetAncestor, GetCursorPos, GetWindowThreadProcessId, WindowFromPoint, GA_ROOT,
		};
		let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
		if unsafe { GetCursorPos(&mut pt) } != 0 {
			let hw = unsafe { WindowFromPoint(pt) };
			// Compare the TOP-LEVEL ancestor's process: the window under the cursor over
			// the video is the pulsar-render CHILD (a different process), but its root is
			// our Tauri window — only a root owned by another app counts as "outside".
			let root = if hw.is_null() {
				hw
			} else {
				unsafe { GetAncestor(hw, GA_ROOT) }
			};
			let mut pid = 0u32;
			unsafe { GetWindowThreadProcessId(root, &mut pid) };
			if !root.is_null() && pid != unsafe { GetCurrentProcessId() } {
				tracing::info!("click outside Pulsar while engaged → implicit release, click passes through");
				ENGAGED.store(false, Ordering::SeqCst);
				clear_confine();
				let (flush_tx, flush_evs) = flush_held_wh(&mut g);
				let app_handle = g.app.clone();
				drop(g);
				send_flush_events(flush_tx, flush_evs);
				if let Some(app) = &app_handle {
					let _ = app.emit("kbd-released", ());
				}
				return false; // the click acts locally (activates the other app)
			}
		}
	}
	let tx = match (&route, &g.tx) {
		(Some((_, rtx)), _) => rtx.clone(),
		(None, Some(t)) => t.clone(),
		(None, None) => return false,
	};
	let tx = &tx;
	// Keep the cursor trapped to the streamed screen — the OS drops ClipCursor on focus
	// flaps (e.g. the render-child activation), so re-assert it on each mouse event.
	reassert_confine();
	// Relative movement (skip absolute-coordinate mice — 0x001 = ABSOLUTE flag).
	// Through `fwd` like the buttons below (not a direct try_send): the same ordered queue
	// keeps a click behind the motion that preceded it, and a full channel merges motion
	// instead of dropping it. Batching to the wire happens in the session loop.
	if flags & 0x001 == 0 && (x != 0 || y != 0) {
		let (dx, dy) = super::scale_relative(x as f64, y as f64);
		if dx != 0.0 || dy != 0.0 {
			fwd(tx, InputEvent::PointerRelative { dx, dy });
		}
	}
	// Buttons (Interception mouse-state bitflags → 0=left, 1=right, 2=middle, 3=back,
	// 4=forward). Side buttons reach only hosts with FEAT_MOUSE_X (play/hold.rs).
	for (bit, button, down) in [
		(0x001u16, 0u8, true),
		(0x002, 0, false),
		(0x004, 1, true),
		(0x008, 1, false),
		(0x010, 2, true),
		(0x020, 2, false),
		// BUTTON_4 / BUTTON_5 = the side buttons X1 (back) / X2 (forward).
		(0x040, mouse_button::BACK, true),
		(0x080, mouse_button::BACK, false),
		(0x100, mouse_button::FORWARD, true),
		(0x200, mouse_button::FORWARD, false),
	] {
		if state & bit != 0 {
			if down {
				// Diagnostic: every locally-SUPPRESSED physical click while engaged.
				tracing::info!(button, "physical click suppressed (engaged) → forwarded to host");
			}
			fwd(tx, InputEvent::PointerButton { button, down });
		}
	}
	// Wheel: state carries INTERCEPTION_MOUSE_WHEEL (0x400) or INTERCEPTION_MOUSE_HWHEEL
	// (0x800); `rolling` is the raw signed delta in WHEEL_DELTA units (120 per notch, finer on
	// hi-res wheels), +up / +right. The wire is browser px (100 per notch, +y down, +x right)
	// like the WM_MOUSEWHEEL path — the raw 120s used to go out as px, so this path scrolled
	// 1.2x too far, and the horizontal wheel was dropped entirely.
	if rolling != 0 {
		if let Some(ev) = interception_wheel(state, rolling) {
			fwd(tx, ev);
		}
	}
	// Track held buttons for the disengage flush (mirror `g.held` for keys). Done after
	// the `tx` borrow above so the disjoint `g.held_buttons` field can be mutated. A
	// press-and-hold (drag) leaves the button in the set until its up-stroke arrives;
	// if a disengage edge fires first, flush_held() releases it on the host.
	let held_set = match &route {
		Some((owner, rtx)) => &mut g.routed_for(*owner, rtx).buttons,
		None => &mut g.held_buttons,
	};
	for (bit, button, down) in [
		(0x001u16, 0u8, true),
		(0x002, 0, false),
		(0x004, 1, true),
		(0x008, 1, false),
		(0x010, 2, true),
		(0x020, 2, false),
		// BUTTON_4 / BUTTON_5 = the side buttons X1 (back) / X2 (forward).
		(0x040, mouse_button::BACK, true),
		(0x080, mouse_button::BACK, false),
		(0x100, mouse_button::FORWARD, true),
		(0x200, mouse_button::FORWARD, false),
	] {
		if state & bit != 0 {
			if down {
				held_set.insert(button);
			} else {
				held_set.remove(&button);
			}
		}
	}
	true
}

/// WH_MOUSE_LL analogue of `handle_mouse` for the Interception-LESS path. The LL mouse
/// hook delivers ABSOLUTE screen coordinates (not the relative deltas Interception gives),
/// so we normalize the cursor position against the video window's client rect and send
/// absolute `PointerMotion` (0..1) — the same event the webview canvas used to send, which
/// the host injects as an absolute pointer. Without this, a machine without the Interception
/// driver captures NO mouse at all (the native renderer occludes the webview, so the JS
/// pointer path is dead too), leaving the viewer unable to control the remote. `msg` is the
/// WM_* message; `data` is MSLLHOOKSTRUCT.mouseData (wheel delta in the high word). Returns
/// true to SUPPRESS the event locally (engaged → the cursor only drives the remote).
/// A touchpad pinch is being forwarded as `InputEvent::Pinch`.
static PINCH_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Cumulative pinch scale (f64 bits) and when its last step arrived (ms, `now_ms`).
static PINCH_SCALE_BITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PINCH_LAST_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Zoom per 120 units of the Ctrl + wheel Windows synthesizes for a touchpad pinch.
const PINCH_STEP: f64 = 1.12;
/// No pinch step for this long (and the synthesized Ctrl released) = the gesture ended.
const PINCH_IDLE_MS: u64 = 200;

/// The FOCUSED session's host injects real pen / touch (`FEAT_PEN` / `FEAT_TOUCH`): set by
/// play.rs at start and by `set_active_session` on a split-mode focus change, from that
/// play's own `host_pen_touch`. The renderer then forwards WM_POINTER pen / touch itself
/// (`pen` / `touch` stdout lines), so the mouse Windows synthesizes from that input must not
/// be forwarded as well.
static HOST_PEN: AtomicBool = AtomicBool::new(false);
static HOST_TOUCH: AtomicBool = AtomicBool::new(false);

pub fn set_host_pen_touch(pen: bool, touch: bool) {
	HOST_PEN.store(pen, Ordering::SeqCst);
	HOST_TOUCH.store(touch, Ordering::SeqCst);
}

/// Mouse input Windows synthesized from a pen or a finger carries `MI_WP_SIGNATURE`
/// (0xFF515700) in `dwExtraInfo`; bit 0x80 marks touch. `Some(true)` = touch, `Some(false)` =
/// pen, `None` = a real mouse.
fn pen_touch_origin(extra: usize) -> Option<bool> {
	const MI_WP_SIGNATURE: usize = 0xFF51_5700;
	((extra & 0xFFFF_FF00) == MI_WP_SIGNATURE).then_some(extra & 0x80 != 0)
}

/// The renderer's WM_POINTER forwarding covers this synthesized mouse event.
fn forwarded_as_pen_touch(extra: usize) -> bool {
	match pen_touch_origin(extra) {
		Some(true) => HOST_TOUCH.load(Ordering::SeqCst),
		Some(false) => HOST_PEN.load(Ordering::SeqCst),
		None => false,
	}
}

/// The host's cursor is hidden — a game grabbed the mouse and reads RELATIVE motion
/// (`DataMsg::PointerLock`). The hook path below positions the host pointer ABSOLUTELY, which
/// such a game turns into an endless spin; while this is on it sends raw-input deltas instead
/// (`raw_mouse_proc`) and freezes the local cursor. The Interception path is relative anyway.
static POINTER_LOCK: AtomicBool = AtomicBool::new(false);
/// Each session's last host report lives in `kbdhook::POINTER_LOCKED` (per play id), so
/// `enable()` for a session can apply ITS state: the host reports the lock only on change, and
/// it often arrives BEFORE the new session's capture is enabled — a plain reset there dropped
/// it, so every reconnect into a game sent absolute motion (endless camera spin, 2026-11-11).
/// Only the armed session's report touches the live `POINTER_LOCK`: a game in a background tab
/// locking its pointer must not freeze the cursor of the tab being controlled.
pub fn set_pointer_lock(id: u64, on: bool) {
	if LAST_PLAY.load(Ordering::SeqCst) != id {
		return; // another session's report; `enable()` applies it when that one is armed
	}
	let was = POINTER_LOCK.swap(on, Ordering::SeqCst);
	// Free cursor: a pointer lock switches the confine on/off — apply it now, not on the tick.
	if was != on && ENGAGED.load(Ordering::SeqCst) && super::free_pointer_session() {
		request_reclip(None);
	}
}

/// The pointer-lock state a session starting capture should use: its own last report.
fn pointer_lock_for(id: u64) -> bool {
	super::pointer_locked(id)
}

/// A message-only window on the hook thread that takes raw mouse input (`RIDEV_INPUTSINK`:
/// also while the renderer child — another process — holds the focus). Raw input carries the
/// device's own deltas, unclipped by the screen edge or the cursor confine.
unsafe fn raw_mouse_window(hmod: windows_sys::Win32::Foundation::HMODULE) {
	use windows_sys::Win32::UI::Input::{RegisterRawInputDevices, RAWINPUTDEVICE, RIDEV_INPUTSINK};
	use windows_sys::Win32::UI::WindowsAndMessaging::{
		CreateWindowExW, RegisterClassW, HWND_MESSAGE, WNDCLASSW,
	};
	let name: Vec<u16> = "PulsarRawMouse\0".encode_utf16().collect();
	let mut wc: WNDCLASSW = std::mem::zeroed();
	wc.lpfnWndProc = Some(raw_mouse_proc);
	wc.hInstance = hmod;
	wc.lpszClassName = name.as_ptr();
	RegisterClassW(&wc);
	let hwnd = CreateWindowExW(
		0,
		name.as_ptr(),
		name.as_ptr(),
		0,
		0,
		0,
		0,
		0,
		HWND_MESSAGE,
		std::ptr::null_mut(),
		hmod,
		std::ptr::null(),
	);
	if hwnd.is_null() {
		tracing::warn!("raw mouse window failed — no relative mouse for pointer-locked games");
		return;
	}
	RAW_HWND.store(hwnd as isize, Ordering::SeqCst);
	// The device test holds the registration right now: it passes every event on to
	// `raw_input` and hands the registration to this window when it ends.
	if super::win_identify::owns_raw() {
		return;
	}
	let rid = RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x02, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd };
	if RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) == 0 {
		tracing::warn!("RegisterRawInputDevices(mouse) failed — no relative mouse for pointer-locked games");
	}
	if ROUTING.load(Ordering::SeqCst) {
		register_raw_keyboard(true);
	}
}

unsafe extern "system" fn raw_mouse_proc(
	hwnd: windows_sys::Win32::Foundation::HWND,
	msg: u32,
	wp: WPARAM,
	lp: LPARAM,
) -> LRESULT {
	use windows_sys::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_INPUT};
	if msg == WM_INPUT {
		if let Some(raw) = read_raw(lp) {
			raw_input(&raw);
		}
	}
	DefWindowProcW(hwnd, msg, wp, lp)
}

/// The `RAWINPUT` of a WM_INPUT (keyboard / mouse; `None` = unreadable).
pub(super) unsafe fn read_raw(lp: LPARAM) -> Option<windows_sys::Win32::UI::Input::RAWINPUT> {
	use windows_sys::Win32::UI::Input::{GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTHEADER, RID_INPUT};
	let mut raw: RAWINPUT = std::mem::zeroed();
	let mut size = std::mem::size_of::<RAWINPUT>() as u32;
	let got = GetRawInputData(
		lp as HRAWINPUT,
		RID_INPUT,
		&mut raw as *mut RAWINPUT as *mut core::ffi::c_void,
		&mut size,
		std::mem::size_of::<RAWINPUTHEADER>() as u32,
	);
	(got != u32::MAX).then_some(raw)
}

/// What the capture does with one Raw Input event: per-device routing (split screen), else the
/// relative deltas of a host pointer lock. Called by hook_thread's window, and by the device
/// test's window while it holds the process' Raw Input registration (`win_identify`).
pub(super) unsafe fn raw_input(raw: &windows_sys::Win32::UI::Input::RAWINPUT) {
	use windows_sys::Win32::UI::Input::RIM_TYPEMOUSE;
	if !ENGAGED.load(Ordering::SeqCst) || MECHANISM.load(Ordering::SeqCst) == 1 {
		return;
	}
	// Per-device routing (split screen): every keyboard / mouse event goes out from here.
	if ROUTING.load(Ordering::SeqCst) {
		raw_input_routed(raw);
		return;
	}
	// MOUSE_MOVE_ABSOLUTE (0x01): a tablet / remote-desktop pointer — no deltas to give.
	if POINTER_LOCK.load(Ordering::SeqCst)
		&& MOUSE_CAPTURE.load(Ordering::SeqCst)
		&& raw.header.dwType == RIM_TYPEMOUSE
		&& raw.data.mouse.usFlags & 0x01 == 0
	{
		let (dx, dy) = (raw.data.mouse.lLastX, raw.data.mouse.lLastY);
		if dx != 0 || dy != 0 {
			// try_lock: never stall the hook thread (it also runs the LL hooks).
			let tx = globals().try_lock().ok().and_then(|g| g.tx.clone());
			if let Some(tx) = tx {
				let (dx, dy) = super::scale_relative(dx as f64, dy as f64);
				if dx != 0.0 || dy != 0.0 {
					fwd(&tx, InputEvent::PointerRelative { dx, dy });
				}
			}
		}
	}
}

/// hook_thread's Raw Input window (0 = no hook thread) — the device test restores the
/// registrations to it.
pub(super) fn raw_hook_hwnd() -> isize {
	RAW_HWND.load(Ordering::SeqCst)
}

/// hook_thread's window wants the keyboard Raw Input too (LL-hook routing).
pub(super) fn raw_hook_wants_keyboard() -> bool {
	ROUTING.load(Ordering::SeqCst)
}

fn now_ms() -> u64 {
	static T0: OnceLock<std::time::Instant> = OnceLock::new();
	T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

fn ctrl_down_locally() -> bool {
	unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x11) as u16 & 0x8000 != 0 }
}

/// Close a forwarded pinch. `force` = control is going away (no idle/Ctrl checks).
fn pinch_end(force: bool) {
	if !PINCH_ACTIVE.load(Ordering::SeqCst) {
		return;
	}
	if !force
		&& (now_ms().saturating_sub(PINCH_LAST_MS.load(Ordering::SeqCst)) < PINCH_IDLE_MS || ctrl_down_locally())
	{
		return;
	}
	if !PINCH_ACTIVE.swap(false, Ordering::SeqCst) {
		return;
	}
	let scale = f64::from_bits(PINCH_SCALE_BITS.load(Ordering::SeqCst));
	let tx = globals().lock().unwrap_or_else(|e| e.into_inner()).tx.clone();
	if let Some(tx) = tx {
		fwd(&tx, InputEvent::Pinch { phase: 2, scale });
	}
}

fn handle_mouse_wh(msg: u32, x: i32, y: i32, data: u32) -> bool {
	use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
	use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
	use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;
	// Only the native-renderer path captures the mouse (webview sessions read the pointer
	// from the canvas instead — mirrors the Interception filter gate at set_capture_filter).
	if !MOUSE_CAPTURE.load(Ordering::SeqCst) {
		return false;
	}
	if !ENGAGED.load(Ordering::SeqCst) {
		// Free cursor: a move may bring the pointer over the video → engage (on hook_thread).
		if msg == WM_MOUSEMOVE && free_mode() {
			request_hover();
		}
		return false; // disengaged → local mouse untouched (click-to-engage gate)
	}
	// Per-device routing: Raw Input forwards every mouse by device (`raw_input_routed`, it still
	// gets what this hook swallows); the local cursor stays still.
	if ROUTING.load(Ordering::SeqCst) {
		return true;
	}
	// Pointer lock: the raw-input deltas drive the host; keep the local cursor still (a
	// game's view would otherwise also follow the absolute position). Decided BEFORE the
	// globals try_lock below — a busy lock used to let the move through, so the local cursor
	// crept (and on a fast swipe escaped) while the host had the pointer locked.
	if msg == WM_MOUSEMOVE && POINTER_LOCK.load(Ordering::SeqCst) {
		return true;
	}
	// try_lock, never block: this runs inside the WH_MOUSE_LL callback (see ll_keyboard_proc
	// on why a stalled LL callback is fatal). Busy lock → drop this one event, still
	// suppressing it locally while engaged (a lost move is invisible, the next one lands).
	let Ok(mut g) = globals().try_lock() else {
		return msg != WM_MOUSEMOVE;
	};
	let Some(tx) = g.tx.clone() else {
		return false;
	};
	let hwnd = g.video_hwnd as HWND;
	// NO reassert_confine() here: ClipCursor needs the raw-input thread, which is blocked
	// waiting for THIS callback to return — so every engaged mouse move stalled the hook
	// thread until LowLevelHooksTimeout, and Windows silently REMOVED our keyboard hook
	// (keys never reached the remote, Ctrl+Alt+Z / 3×RightCtrl dead). The confine is
	// re-asserted from hook_thread's timer instead, outside any hook callback.
	match msg {
		WM_MOUSEMOVE => {
			// Normalize against the VIDEO rect (the same one the cursor is clipped to): the
			// main window's client area also holds the tab bar, which skewed the remote
			// pointer. try_lock: never block in the hook callback.
			let video = CONFINE.try_lock().ok().and_then(|c| *c);
			if let Some(rect) = video.filter(|(l, t, r, b)| r - l > 1 && b - t > 1) {
				let dragging = !g.held_buttons.is_empty();
				drop(g);
				let inside = super::confine::contains(rect, x, y);
				if free_mode() && !dragging && inside && over_ovbtn(x, y) {
					// Free cursor onto the overlay-open button: hand control back so the
					// button takes the click (it sits on the video).
					request_hover();
					return false;
				}
				if !inside && free_mode() {
					// Free cursor: the pointer is leaving the video. A drag that started inside
					// keeps driving the remote (pinned to the edge) until its button is up;
					// otherwise nothing is forwarded and hook_thread hands control back.
					if dragging {
						let (nx, ny) = super::confine::normalize(rect, x, y);
						fwd(&tx, InputEvent::PointerMotion { x: nx, y: ny });
					} else {
						request_hover();
					}
					return false; // the cursor moves on locally
				}
				let (nx, ny) = super::confine::normalize(rect, x, y);
				fwd(&tx, InputEvent::PointerMotion { x: nx, y: ny });
				if !inside {
					// The move would leave the video: Windows dropped our clip (focus flap,
					// another app's ClipCursor, display change) and the safety-net timer has
					// not caught it yet. Suppress it — the cursor stays inside — and have
					// hook_thread re-clip and park the cursor on the edge right after this
					// callback (ClipCursor/SetCursorPos must not run in here, see above).
					request_reclip(Some(super::confine::clamp_into(rect, x, y)));
					return true;
				}
				return false;
			}
			// Normalize the absolute screen position against the video window's client rect.
			if hwnd.is_null() {
				return true;
			}
			let normalized = unsafe {
				let mut rc: RECT = std::mem::zeroed();
				if GetClientRect(hwnd, &mut rc) == 0 || rc.right <= rc.left || rc.bottom <= rc.top {
					None
				} else {
					let mut tl = POINT { x: rc.left, y: rc.top };
					let mut br = POINT { x: rc.right, y: rc.bottom };
					ClientToScreen(hwnd, &mut tl);
					ClientToScreen(hwnd, &mut br);
					if br.x <= tl.x || br.y <= tl.y {
						None
					} else {
						let nx = ((x - tl.x) as f64 / (br.x - tl.x) as f64).clamp(0.0, 1.0);
						let ny = ((y - tl.y) as f64 / (br.y - tl.y) as f64).clamp(0.0, 1.0);
						Some((nx, ny))
					}
				}
			};
			drop(g);
			if let Some((nx, ny)) = normalized {
				fwd(&tx, InputEvent::PointerMotion { x: nx, y: ny }); // queued: keeps order vs clicks
			}
			// Let the move through locally. This path sends ABSOLUTE positions read from the
			// hook's `pt` — suppressing the move froze the real cursor, so every following
			// `pt` was the frozen spot + one tiny delta and the remote pointer only jittered
			// in place ("tries to move but doesn't"). The cursor stays trapped over the video
			// by reassert_confine() (ClipCursor) and hidden by the renderer while engaged.
			return false;
		}
		WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
		| WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
			let (button, down) = match msg {
				WM_LBUTTONDOWN => (0u8, true),
				WM_LBUTTONUP => (0, false),
				WM_RBUTTONDOWN => (1, true),
				WM_RBUTTONUP => (1, false),
				WM_MBUTTONDOWN => (2, true),
				WM_MBUTTONUP => (2, false),
				// MSLLHOOKSTRUCT.mouseData high word = XBUTTON1 / XBUTTON2. Engaged, the side
				// buttons act on the remote only (they used to be swallowed and dropped);
				// hosts without FEAT_MOUSE_X never get them (play/hold.rs).
				_ => {
					let Some(b) = mouse_button::from_win_xbutton((data >> 16) as u16) else {
						drop(g);
						return true;
					};
					(b, msg == WM_XBUTTONDOWN)
				}
			};
			if down {
				g.held_buttons.insert(button);
			} else if !g.held_buttons.remove(&button) {
				// An UP whose DOWN we never saw: the click-to-engage press went to the
				// renderer BEFORE control engaged. Let its release through locally (the
				// renderer/OS button state stays consistent) and don't forward it — the
				// engaging click must not reach the host at all.
				drop(g);
				return false;
			}
			let released_all = !down && g.held_buttons.is_empty();
			drop(g);
			fwd(&tx, InputEvent::PointerButton { button, down });
			if released_all && free_mode() {
				request_hover(); // a drag may have ended outside the video
			}
		}
		WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
			// High word of mouseData = signed wheel delta (120 per notch; precision touchpads
			// send finer steps). The wire unit is BROWSER wheel pixels (100 per notch, +y =
			// down, +x = right), what the host's injector and the Linux path use. Sending raw
			// notches here (+1 = up) made Windows-client scrolling ~100x too slow AND inverted.
			let raw = (data >> 16) as i16 as f64;
			if raw == 0.0 {
				drop(g);
				return true;
			}
			let px = raw * 100.0 / 120.0;
			let (dx, dy) = if msg == WM_MOUSEHWHEEL { (px, 0.0) } else { (0.0, -px) };
			// Touchpad pinch-zoom arrives as Ctrl + wheel where Windows synthesizes the Ctrl
			// (an injected key our keyboard hooks pass through, so the host never sees it).
			// Ctrl down locally but not held on the host → wrap this wheel step in Ctrl so the
			// remote app zooms instead of scrolling. A physically held (forwarded) Ctrl is
			// already in `held`.
			let ctrl_local = ctrl_down_locally();
			let wrap_ctrl = ctrl_local && !g.is_held(29) && !g.is_held(97);
			drop(g);
			// Host injects real pinch gestures: forward the pinch itself (begin / scale / end)
			// instead of Ctrl + wheel. The end is detected by hook_thread's pinch timer.
			if wrap_ctrl && msg == WM_MOUSEWHEEL && crate::pinch::host_pinch() {
				let factor = PINCH_STEP.powf(raw / 120.0);
				let was = PINCH_ACTIVE.swap(true, Ordering::SeqCst);
				let prev = if was { f64::from_bits(PINCH_SCALE_BITS.load(Ordering::SeqCst)) } else { 1.0 };
				let scale = (prev * factor).clamp(0.05, 20.0);
				PINCH_SCALE_BITS.store(scale.to_bits(), Ordering::SeqCst);
				PINCH_LAST_MS.store(now_ms(), Ordering::SeqCst);
				if !was {
					fwd(&tx, InputEvent::Pinch { phase: 0, scale: 1.0 });
				}
				fwd(&tx, InputEvent::Pinch { phase: 1, scale });
				return true;
			}
			if wrap_ctrl {
				fwd(&tx, InputEvent::Key { code: 29, down: true });
			}
			fwd(&tx, InputEvent::Scroll { dx, dy });
			if wrap_ctrl {
				fwd(&tx, InputEvent::Key { code: 29, down: false });
			}
		}
		_ => {
			drop(g);
		}
	}
	true // engaged → suppress locally; the event only acts on the remote
}

/// The LL mouse callback (Interception-less path). Runs on the hook thread for every mouse
/// event system-wide; forwards to `handle_mouse_wh` and suppresses locally when engaged.
unsafe extern "system" fn ll_mouse_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
	if ncode < 0 || !ENABLED.load(Ordering::SeqCst) {
		return CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam);
	}
	let ms = &*(lparam as *const MSLLHOOKSTRUCT);
	// Never consume injected events (our own ClipCursor side effects, accessibility tools)
	// EXCEPT the wheel: Windows synthesizes touchpad pinch-zoom (Ctrl+wheel) and some
	// precision-touchpad scrolling as injected wheel input, and while control is engaged that
	// gesture belongs to the remote.
	let wheel = matches!(wparam as u32, WM_MOUSEWHEEL | WM_MOUSEHWHEEL);
	if ms.flags & LLMHF_INJECTED != 0 && !wheel {
		return CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam);
	}
	// Mouse synthesized from pen / touch that the renderer already sends as real pen / touch:
	// leave it alone (the renderer window gets its WM_POINTER either way).
	if forwarded_as_pen_touch(ms.dwExtraInfo) {
		return CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam);
	}
	if handle_mouse_wh(wparam as u32, ms.pt.x, ms.pt.y, ms.mouseData) {
		return 1; // SUPPRESS locally — the event only acts on the remote.
	}
	CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam)
}

/// Arm capture for `tx`'s session. The first call picks a mechanism: the
/// Interception driver if present (works under ASTER), else WH_KEYBOARD_LL. Later
/// calls just swap in the active sender + app handle and flip ENABLED.
pub fn enable(app: AppHandle, tx: Sender<InputEvent>, mouse: bool, id: u64, _start_suspended: bool) {
	// A re-arm of the SAME live play session must preserve the user's engagement —
	// resetting it mid-control silently stopped forwarding with no UI cue (Linux
	// parity; see kbdhook/linux.rs enable). The real trigger is a disable()→enable()
	// pair (tab switch), so ENABLED is already false here — key same_session off
	// LAST_PLAY (which survives disable()), NOT off ENABLED.
	// (`start_suspended` is the Linux overlay-grab gate; Windows has no evdev grab —
	// the overlay floats over the live canvas — so it's unused here, kept for a shared
	// signature.)
	let same_session = LAST_PLAY.load(Ordering::SeqCst) == id;
	// Re-resolved on the next hover / engage: the session may now live in another window
	// (a dragged-out tab), and the renderer child is looked up under that one.
	VIDEO_MAIN.store(0, Ordering::SeqCst);
	// A different session starts unlocked: a stopped-stream lock must not outlive the session
	// (its renderer reports the new stream's state itself).
	if !same_session {
		// A deferred auto-engage belongs to the session it was made for.
		if PENDING_ENGAGE.load(Ordering::SeqCst) != id {
			PENDING_ENGAGE.store(u64::MAX, Ordering::SeqCst);
		}
		STREAM_STALLED.store(false, Ordering::SeqCst);
		HOVER_ARMED.store(true, Ordering::SeqCst);
		// Same for a host pointer lock: a stopped session's lock must not leak into this one,
		// but this session's own report may already be here (it is sent only on change).
		POINTER_LOCK.store(pointer_lock_for(id), Ordering::SeqCst);
	}
	tracing::info!(
		id,
		same_session,
		mouse,
		memo = ENGAGED_MEMO.load(Ordering::SeqCst),
		kiosk = KIOSK_ENGAGE.load(Ordering::SeqCst),
		focused = crate::focus_gate::app_focused(),
		"kbd capture enable()"
	);
	LAST_PLAY.store(id, Ordering::SeqCst);
	*ROUTE_APP.lock().unwrap_or_else(|e| e.into_inner()) = Some(app.clone());
	{
		let mut g = globals().lock().unwrap();
		g.tx = Some(tx);
		g.app = Some(app.clone());
		g.ctrl_down = false;
		g.alt_down = false;
		g.shift_down = false;
		g.chord_kept = [None; 2];
		g.rctrl_presses.clear();
		g.combo_held.clear();
		g.combo_active.clear();
	}
	// Sessions start DISENGAGED (click-to-engage) — except a kiosk `--connect` start,
	// which engages immediately like the Linux evdev path. KIOSK_ENGAGE is LATCHED
	// (not consumed): the frontend re-arms capture on tab-activation churn, and a
	// one-shot left that second enable() disengaged (see kbdhook/linux.rs).
	// A picture-in-picture session is never auto-engaged, kiosk or not: it is taken with a click
	// (issue #18) — the kiosk's engage-on-focus would send the click that focuses it to the host.
	let pip = crate::pip::is_pip_play(id);
	let kiosk = KIOSK_ENGAGE.load(Ordering::SeqCst) && !pip;
	KIOSK_SESSION.store(kiosk, Ordering::SeqCst);
	if kiosk && !ENGAGED.load(Ordering::SeqCst) {
		// Only while Pulsar is focused — a `--connect` launch the user tabbed away from
		// waits for the focus instead of taking the keyboard from the other app.
		engage_auto(&app, "kiosk start");
	} else if kiosk {
		tracing::info!("kbd capture enable(): kiosk, keeping the live engagement");
	} else if same_session {
		// Restore the engagement this id had when last active (disable() cleared the live
		// ENGAGED but stashed it in ENGAGED_MEMO). engage() emits kbd-engaged on the edge so
		// the renderer cursor/hint resyncs; a remembered-disengaged session stays off.
		// A LIVE engagement wins over a stale memo: a re-arm without a disable() in between
		// (effect re-run on the same tab) used to clear the user's control silently.
		// Not into a picture-in-picture window: the control the session had in its old window
		// does not follow it there (a click takes it).
		if ENGAGED_MEMO.load(Ordering::SeqCst) && !pip {
			engage(&app);
		} else if ENGAGED.load(Ordering::SeqCst) {
			tracing::info!("kbd capture enable(): keeping the live engagement");
		}
	} else if ENGAGED.load(Ordering::SeqCst) && recently_engaged() {
		// New id, but the renderer's click-to-engage (`ov engage` → engage_render) landed a
		// moment BEFORE the frontend armed the capture — that click belongs to THIS session,
		// so don't throw it away (the user had to click twice). Anything older is stale.
		tracing::info!("kbd capture enable(): keeping the renderer's fresh engagement");
	} else {
		ENGAGED.store(false, Ordering::SeqCst);
	}
	// Native-renderer sessions also capture the mouse (relative); webview sessions
	// read the pointer from the canvas instead, so keep mouse capture off there.
	MOUSE_CAPTURE.store(mouse, Ordering::SeqCst);
	ENABLED.store(true, Ordering::SeqCst);
	// A deferred auto-engage for this session whose focus came while capture was disarmed —
	// never for a picture-in-picture session (one left over from its old window would fire).
	if pip {
		PENDING_ENGAGE.store(u64::MAX, Ordering::SeqCst);
	}
	try_pending_engage();
	match MECHANISM.load(Ordering::SeqCst) {
		0 => {
			// First arm — decide the capture mechanism once.
			if let Some(it) = init_interception() {
				tracing::info!("kbd capture mechanism: Interception driver");
				let _ = INTERCEPT.set(it);
				MECHANISM.store(1, Ordering::SeqCst);
				std::thread::spawn(capture_thread);
			} else {
				// Visible in the log on machines where this matters (ASTER multiseat
				// physical input is INVISIBLE to the LL hook — capture will look
				// engaged but forward nothing).
				tracing::warn!("kbd capture mechanism: WH_KEYBOARD_LL fallback (interception.dll not loaded)");
				MECHANISM.store(2, Ordering::SeqCst);
				THREAD_STARTED.store(true, Ordering::SeqCst);
				std::thread::spawn(hook_thread);
			}
		}
		2 => {
			// WH fallback tears its thread down on disable; re-spawn if needed.
			if !THREAD_STARTED.swap(true, Ordering::SeqCst) {
				std::thread::spawn(hook_thread);
			}
		}
		_ => {} // Interception: persistent thread; the filter is what arms it.
	}
	// Interception: turn the filter ON so this (controlling) instance captures.
	set_capture_filter(true);
}

/// Disarm: stop suppressing + forwarding, drop the sender, and tear the hook
/// thread down cleanly (posts WM_QUIT, which exits the pump and unhooks).
pub fn disable() {
	tracing::info!(engaged = ENGAGED.load(Ordering::SeqCst), kcalls = KCALLS.load(Ordering::Relaxed), "kbd capture disable()");
	pinch_end(true);
	ENABLED.store(false, Ordering::SeqCst);
	// Remember the engagement before dropping the live flag so a same-id re-arm (tab
	// switch = disable()→enable()) can restore it. LAST_PLAY is deliberately kept too;
	// a different id still starts disengaged.
	ENGAGED_MEMO.store(ENGAGED.load(Ordering::SeqCst), Ordering::SeqCst);
	ENGAGED.store(false, Ordering::SeqCst);
	clear_confine(); // free the cursor when the session is torn down / tab switched away
	KIOSK_SESSION.store(false, Ordering::SeqCst);
	// Interception: drop the filter so we stop capturing (frees keys for any other
	// instance + the local OS).
	set_capture_filter(false);
	let (tid, tx, flush_events) = {
		let mut g = globals().lock().unwrap_or_else(|e| e.into_inner());
		// Collect flush events under the lock (non-blocking — flush_held_wh uses
		// try_send-safe collection). Send them AFTER dropping the guard so that
		// blocking_send is never attempted from a tokio worker thread (kbd_capture_stop
		// is an async Tauri command; blocking_send panics when entered() == true and
		// would also poison the mutex).
		let (tx, flush_events) = flush_held_wh(&mut g);
		g.tx = None;
		// ctrl_down/alt_down/shift_down already reset by flush_held_wh above.
		let tid = g.hook_thread_id;
		(tid, tx, flush_events)
	};
	// Send outside the lock with non-blocking try_send (flush_held_wh collected them).
	send_flush_events(tx, flush_events);
	if tid != 0 {
		unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
		THREAD_STARTED.store(false, Ordering::SeqCst);
	}
}

/// Overlay open/close. On Windows the webview HW-decodes and the overlay floats
/// over the still-live canvas, so there's no grab to release — capture stays ON
/// (Ctrl+Shift+M only opens the menu; see `handle_key`). Only the free-cursor handover
/// reads it.
pub fn overlay_suspend(suspend: bool) {
	// Free cursor: no hover engage while the session menu is open; closing it re-arms the
	// handover (the pointer is usually still over the video, so it engages on the next move).
	OVERLAY_OPEN.store(suspend, Ordering::SeqCst);
	if !suspend {
		HOVER_ARMED.store(true, Ordering::SeqCst);
	}
}

/// Window focus changed. Losing ALL app focus while engaged must DISENGAGE the
/// capture (Linux parity): a global LL/Interception hook otherwise keeps eating the
/// keyboard while the user is in another app — the mouse looked free (they clicked
/// away) but every keystroke still went to the remote.
pub fn set_focused(focused: bool) {
	tracing::info!(focused, engaged = ENGAGED.load(Ordering::SeqCst), "app focus changed");
	// A click over the live video lands on the pulsar-render CHILD (a separate
	// process), which momentarily deactivates the Tauri webview window — Windows
	// reports focused=false then true within milliseconds. Disengaging on that flap
	// released the capture mid-click (host input devices re-armed → the click fell
	// into the recreate gap: "cursor moves but clicks do nothing"). Focus moving to
	// a window whose TOP-LEVEL root is still ours is NOT the user leaving the app.
	if !focused {
		match foreground_owner() {
			FgOwner::Ours => {
				tracing::info!("focus moved within our own window tree — keeping engagement");
				return;
			}
			FgOwner::None => {
				// GetForegroundWindow() is NULL while activation is in flight (the
				// child/webview handoff) — decide on a settled reading instead of
				// dropping control on a transient.
				tracing::info!("focus lost with no foreground window — deferring the decision");
				std::thread::spawn(|| {
					std::thread::sleep(std::time::Duration::from_millis(150));
					match foreground_owner() {
						FgOwner::Ours => tracing::info!("deferred focus check: ours — keeping engagement"),
						owner => {
							tracing::info!(?owner, "deferred focus check: foreign — releasing");
							focus_lost();
						}
					}
				});
				return;
			}
			owner => {
				tracing::info!(?owner, "focus lost to another process");
			}
		}
	}
	APP_FOCUSED.store(focused, Ordering::SeqCst);
	if focused {
		try_pending_engage();
	} else {
		focus_lost();
	}
}

// Foreground ownership lives in focus_gate (shared with the controller gates).
use crate::focus_gate::win::{foreground_owner, FgOwner};

/// The app really lost focus: drop the engagement. A kiosk (`--connect`) session releases
/// too — the global hook must never eat keys typed into another app — but takes control
/// back by itself when Pulsar is focused again (PENDING_ENGAGE).
fn focus_lost() {
	APP_FOCUSED.store(false, Ordering::SeqCst);
	// From here a modifier's up-stroke can be missed (where the hook is not called, keys only
	// arrive through Pulsar's own windows): what `keep_chord` kept ends now.
	drop_kept_chord(&mut globals().lock().unwrap_or_else(|e| e.into_inner()));
	if ENGAGED.load(Ordering::SeqCst) {
		if KIOSK_SESSION.load(Ordering::SeqCst) {
			PENDING_ENGAGE.store(LAST_PLAY.load(Ordering::SeqCst), Ordering::SeqCst);
		}
		let app = globals().lock().unwrap().app.clone();
		match app {
			Some(app) => release_engage_why(&app, "focus-loss"),
			None => ENGAGED.store(false, Ordering::SeqCst),
		}
	}
}

/// Owns the hooks for their lifetime: install → pump messages → uninstall.
///
/// The KEYBOARD hook lives on its OWN thread (`kbd_hook_thread`), the mouse hook on this one —
/// RustDesk's layout (rdev grab: keyboard-only hook thread, `KEYBOARD_ONLY`). Sharing one
/// thread, the keyboard hook stopped being called once control was engaged (the mouse hook
/// kept firing): keys reached the local webview but never the remote, and the release combos
/// (Ctrl+Alt+Z / 3×RightCtrl) were dead.
fn hook_thread() {
	unsafe {
		let hmod = GetModuleHandleW(std::ptr::null());
		// Keyboard hook thread first; it reports its id so disable() can stop it with us.
		let (ktx, krx) = std::sync::mpsc::channel::<u32>();
		let kbd = std::thread::Builder::new()
			.name("kbdhook-kbd".into())
			.spawn(move || kbd_hook_thread(ktx))
			.ok();
		let kbd_tid = krx.recv_timeout(std::time::Duration::from_secs(2)).unwrap_or(0);
		if kbd_tid == 0 {
			tracing::warn!("keyboard hook thread failed to start — no keyboard capture");
		}
		// MOUSE hook: without the Interception driver this is the ONLY way the viewer captures
		// the mouse (the native renderer occludes the webview, so the JS pointer path is dead).
		let mouse_hook: HHOOK = SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse_proc), hmod, 0);
		if mouse_hook.is_null() {
			tracing::warn!("WH_MOUSE_LL hook install failed — mouse capture unavailable (keyboard still active)");
		}
		// Relative deltas for pointer-locked games (see POINTER_LOCK); WM_INPUT is dispatched
		// by this thread's message loop below.
		raw_mouse_window(hmod);
		// Foreground watcher: with the renderer child holding the keyboard focus the app gets
		// no Focused(false) when another app takes the foreground (Start, Win+L, a toast
		// click...), so watch the foreground directly and drop control the moment it leaves us.
		let fg_hook = windows_sys::Win32::UI::Accessibility::SetWinEventHook(
			windows_sys::Win32::UI::WindowsAndMessaging::EVENT_SYSTEM_FOREGROUND,
			windows_sys::Win32::UI::WindowsAndMessaging::EVENT_SYSTEM_FOREGROUND,
			std::ptr::null_mut(),
			Some(foreground_event),
			0,
			0,
			windows_sys::Win32::UI::WindowsAndMessaging::WINEVENT_OUTOFCONTEXT,
		);
		let my_tid = GetCurrentThreadId();
		tracing::debug!(tid = my_tid, kbd_tid, mouse_ok = !mouse_hook.is_null(), "kbd: LL hooks installed");
		globals().lock().unwrap().hook_thread_id = my_tid;
		HOOK_TID.store(my_tid, Ordering::SeqCst);
		RECLIP_QUEUED.store(false, Ordering::SeqCst);
		HOVER_QUEUED.store(false, Ordering::SeqCst);
		// Event-driven re-clip: our windows moving/resizing/minimizing/restoring (DPI and
		// display changes move them too) and a desktop switch (UAC / secure desktop / lock
		// screen drop every clip). The foreground case is in foreground_event.
		let my_pid = windows_sys::Win32::System::Threading::GetCurrentProcessId();
		let win_hooks = [
			// EVENT_SYSTEM_MOVESIZESTART..EVENT_SYSTEM_MINIMIZEEND (0x000A..0x0017), ours only.
			(0x000Au32, 0x0017u32, my_pid),
			// EVENT_OBJECT_LOCATIONCHANGE, ours only (the callback keeps OBJID_WINDOW only).
			(0x800B, 0x800B, my_pid),
			// EVENT_SYSTEM_DESKTOPSWITCH, system-wide.
			(0x0020, 0x0020, 0),
		]
		.map(|(lo, hi, pid)| {
			windows_sys::Win32::UI::Accessibility::SetWinEventHook(
				lo,
				hi,
				std::ptr::null_mut(),
				Some(reclip_event),
				pid,
				0,
				windows_sys::Win32::UI::WindowsAndMessaging::WINEVENT_OUTOFCONTEXT,
			)
		});
		let mut msg: MSG = std::mem::zeroed();
		// Re-assert the cursor confine from here (outside any hook callback — see handle_mouse_wh).
		// 100 ms safety net behind the event-driven re-clips (cheap: no ClipCursor call unless
		// the clip in force differs). It was 500 ms and the only re-assert on the hook path, so
		// after Windows dropped the clip a fast swipe had half a second to leave the video.
		let timer = SetTimer(std::ptr::null_mut(), 0, 100, None);
		// Fast tick that closes a forwarded touchpad pinch once its steps stop.
		let pinch_timer = SetTimer(std::ptr::null_mut(), 0, 50, None);
		// GetMessageW returns 0 on WM_QUIT, -1 on error.
		while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
			if msg.message == WM_RECLIP && msg.hwnd.is_null() {
				handle_reclip();
				continue;
			}
			if msg.message == WM_HOVER && msg.hwnd.is_null() {
				handle_hover();
				continue;
			}
			if msg.message == WM_KBD_RAW && msg.hwnd.is_null() {
				register_raw_keyboard(msg.wParam != 0);
				continue;
			}
			if msg.message == WM_TIMER && pinch_timer != 0 && msg.wParam == pinch_timer {
				pinch_end(false);
				continue;
			}
			if msg.message == WM_TIMER {
				if ENGAGED.load(Ordering::SeqCst) {
					reassert_confine();
				}
				// Health line for the keyboard hook (only when the count moved): a hook Windows
				// silently removed shows up as a count that stops while keys are being typed.
				static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
				let n = KCALLS.load(Ordering::Relaxed);
				if LAST.swap(n, Ordering::Relaxed) != n {
					tracing::debug!(kcalls = n, engaged = ENGAGED.load(Ordering::SeqCst), "kbd: keyboard hook alive");
				}
				continue;
			}
			TranslateMessage(&msg);
			DispatchMessageW(&msg);
		}
		if timer != 0 {
			KillTimer(std::ptr::null_mut(), timer);
		}
		if pinch_timer != 0 {
			KillTimer(std::ptr::null_mut(), pinch_timer);
		}
		if !mouse_hook.is_null() {
			UnhookWindowsHookEx(mouse_hook);
		}
		if !fg_hook.is_null() {
			windows_sys::Win32::UI::Accessibility::UnhookWinEvent(fg_hook);
		}
		for h in win_hooks {
			if !h.is_null() {
				windows_sys::Win32::UI::Accessibility::UnhookWinEvent(h);
			}
		}
		let _ = HOOK_TID.compare_exchange(my_tid, 0, Ordering::SeqCst, Ordering::SeqCst);
		RAW_HWND.store(0, Ordering::SeqCst);
		if kbd_tid != 0 {
			PostThreadMessageW(kbd_tid, WM_QUIT, 0, 0);
		}
		if let Some(h) = kbd {
			let _ = h.join();
		}
		// Compare-and-clear: a fast disable()→enable() churn can spawn a NEW hook
		// thread before this (old) one drains WM_QUIT. The new thread has already
		// stored its own id; blindly zeroing here would clobber the LIVE thread's id,
		// so a later disable() would PostThreadMessageW(0,…) (a no-op) and leak the
		// live thread with the keyboard still hooked. Only clear if it's still ours.
		let mut g = globals().lock().unwrap();
		if g.hook_thread_id == my_tid {
			g.hook_thread_id = 0;
		}
	}
}

/// EVENT_SYSTEM_FOREGROUND callback (out-of-context, delivered on hook_thread's pump).
unsafe extern "system" fn foreground_event(
	_hook: windows_sys::Win32::UI::Accessibility::HWINEVENTHOOK,
	_event: u32,
	_hwnd: windows_sys::Win32::Foundation::HWND,
	_id_object: i32,
	_id_child: i32,
	_thread: u32,
	_time: u32,
) {
	match foreground_owner() {
		// Back in Pulsar (alt-tab, taskbar, a click on the video): a deferred auto-engage
		// runs now. No Tauri focus event comes when the renderer child takes the focus.
		FgOwner::Ours => {
			APP_FOCUSED.store(true, Ordering::SeqCst);
			try_pending_engage();
			// A foreground change resets the cursor clip — the engage click on the renderer
			// child (another process) does it too. Put it back at once, not on the next tick.
			if ENGAGED.load(Ordering::SeqCst) {
				reassert_confine();
			}
		}
		FgOwner::Other { pid, class } => {
			if ENGAGED.load(Ordering::SeqCst) {
				tracing::info!(pid, %class, "foreground moved to another app while engaged");
				focus_lost();
			} else {
				APP_FOCUSED.store(false, Ordering::SeqCst);
			}
		}
		FgOwner::None => {}
	}
}

/// Window move/size/minimize + desktop-switch WinEvents (out-of-context, on hook_thread's
/// pump): re-clip while engaged. LOCATIONCHANGE also fires for carets and the cursor, so only
/// whole-window changes (OBJID_WINDOW = 0, CHILDID_SELF = 0) count.
unsafe extern "system" fn reclip_event(
	_hook: windows_sys::Win32::UI::Accessibility::HWINEVENTHOOK,
	event: u32,
	hwnd: windows_sys::Win32::Foundation::HWND,
	id_object: i32,
	id_child: i32,
	_thread: u32,
	_time: u32,
) {
	if !ENGAGED.load(Ordering::SeqCst) {
		return;
	}
	if event == 0x800B && (hwnd.is_null() || id_object != 0 || id_child != 0) {
		return;
	}
	// EVENT_SYSTEM_DESKTOPSWITCH: Ctrl+Alt+Del, a UAC prompt or the lock screen took the input
	// desktop. Our LL hooks see nothing there — the Ctrl/Alt key-ups of a Ctrl+Alt+Del never
	// reach us — so the host kept Ctrl+Alt held and this PC stayed captured (2026-11-21: inputs
	// "locked" on both sides). Drop control: up-strokes for everything held go to the host and
	// the cursor is freed; the user clicks back in afterwards.
	if event == 0x0020 {
		let app = globals().lock().unwrap_or_else(|e| e.into_inner()).app.clone();
		if let Some(app) = app {
			release_engage_why(&app, "desktop switch (Ctrl+Alt+Del / UAC / lock screen)");
		}
		return;
	}
	reassert_confine();
}

/// The keyboard-only LL hook thread: install, pump, uninstall on WM_QUIT (posted by
/// `hook_thread` on teardown). Nothing else runs on this thread, so the keyboard callback
/// is never queued behind mouse callbacks.
fn kbd_hook_thread(report: std::sync::mpsc::Sender<u32>) {
	unsafe {
		let mut msg: MSG = std::mem::zeroed();
		// Create this thread's message queue BEFORE hooking (PostThreadMessage target).
		PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
		let hmod = GetModuleHandleW(std::ptr::null());
		let hook: HHOOK = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0);
		if hook.is_null() {
			tracing::warn!(err = %std::io::Error::last_os_error(), "WH_KEYBOARD_LL hook install failed");
			let _ = report.send(0);
			return;
		}
		let _ = report.send(GetCurrentThreadId());
		// Installed ONCE for the thread's lifetime (RustDesk's rdev grab does the same): no
		// periodic re-install. Heartbeat every 2 s while engaged — proves this thread is
		// pumping (a blocked pump = no callbacks) and shows where keyboard focus sits.
		let timer = SetTimer(std::ptr::null_mut(), 0, 2000, None);
		while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
			if msg.message == WM_TIMER {
				if ENGAGED.load(Ordering::SeqCst) {
					tracing::info!(
						kcalls = KCALLS.load(Ordering::Relaxed),
						render_keys = RENDER_KEYS.load(Ordering::Relaxed),
						render_hook_keys = RENDER_HOOK_KEYS.load(Ordering::Relaxed),
						web_keys = WEB_KEYS.load(Ordering::Relaxed),
						fwd_keys = FWD_KEYS.load(Ordering::Relaxed),
						focus = %focus_owner(),
						"kbd thread heartbeat"
					);
				}
				continue;
			}
			TranslateMessage(&msg);
			DispatchMessageW(&msg);
		}
		if timer != 0 {
			KillTimer(std::ptr::null_mut(), timer);
		}
		UnhookWindowsHookEx(hook);
	}
}

/// Diagnostic: the window with keyboard focus in the foreground thread, as "pid:class".
fn focus_owner() -> String {
	use windows_sys::Win32::UI::WindowsAndMessaging::{
		GetClassNameW, GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO,
	};
	unsafe {
		let mut gti: GUITHREADINFO = std::mem::zeroed();
		gti.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
		if GetGUIThreadInfo(0, &mut gti) == 0 {
			return "?".into();
		}
		let h = if gti.hwndFocus.is_null() { gti.hwndActive } else { gti.hwndFocus };
		if h.is_null() {
			return "none".into();
		}
		let mut pid = 0u32;
		GetWindowThreadProcessId(h, &mut pid);
		let mut buf = [0u16; 64];
		let n = GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32);
		format!("{pid}:{}", String::from_utf16_lossy(&buf[..n.max(0) as usize]))
	}
}

/// Key edges that came in through the webview fallback (`web_key`) / were forwarded to the host.
static WEB_KEYS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RENDER_KEYS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RENDER_HOOK_KEYS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FWD_KEYS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A key edge the WEBVIEW saw (its keydown/keyup), fed into the same `handle_key` the LL hook
/// uses — combos (Ctrl+Alt+Z, Ctrl+Shift+M/Q/F11, 3×RightCtrl), held-key bookkeeping and
/// forwarding all behave identically.
///
/// Why: on some machines WH_KEYBOARD_LL is never called while Pulsar's WebView2 window has
/// keyboard focus (seen 2026-11-07 on a Windows on ARM laptop: zero
/// callbacks while the session window was focused, normal counts the moment another app was
/// focused; the mouse hook kept working). The webview DOES get those keys, so it relays them.
/// No double-send where the hook works: while engaged the hook suppresses every mapped key
/// (returns 1), so the webview never sees it; while disengaged `handle_key` ignores plain keys
/// and the hook already swallows the combo triggers.
pub fn web_key(evdev: u32, down: bool) {
	if !ENABLED.load(Ordering::SeqCst) {
		return;
	}
	WEB_KEYS.fetch_add(1, Ordering::Relaxed);
	// Per-device routing: Raw Input already forwards this key, by its keyboard.
	if raw_keys_live() {
		return;
	}
	queue_key(evdev, down);
}

/// A key edge the native renderer's child window received while it held the keyboard focus
/// (it takes the focus on engage so the LL hook can capture Alt+Tab / Win). Reaching here
/// means the hook did NOT swallow it, so it takes the same path as `web_key`.
pub fn render_key(vk: u16, down: bool, from_hook: bool) {
	if !ENABLED.load(Ordering::SeqCst) {
		return;
	}
	if let Some(evdev) = vk_to_evdev(vk) {
		if from_hook {
			RENDER_HOOK_KEYS.fetch_add(1, Ordering::Relaxed);
		} else {
			RENDER_KEYS.fetch_add(1, Ordering::Relaxed);
		}
		if raw_keys_live() {
			// Per-device routing: the renderer's hook swallowed only an OS-handled key (no Raw
			// Input for it) — it goes with the keyboard seen last; every other key reached Raw
			// Input, which forwards it.
			if from_hook {
				queue_key_src(evdev, down, KeySrc::LastRaw);
			}
			return;
		}
		queue_key(evdev, down);
	}
}

/// Keyboard LL callbacks seen (cheap health counter, reported by hook_thread's timer).
static KCALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Modifier state as the HOOK sees it (atomics, so the callback never takes a lock).
static HOOK_CTRL: AtomicBool = AtomicBool::new(false);
static HOOK_ALT: AtomicBool = AtomicBool::new(false);
static HOOK_SHIFT: AtomicBool = AtomicBool::new(false);

/// Hand a key edge to the worker that runs `handle_key` (combos, forwarding, held-key
/// bookkeeping, `app.emit`). Never blocks: unbounded queue, one long-lived thread.
fn queue_key(evdev: u32, down: bool) {
	queue_key_src(evdev, down, KeySrc::Default)
}

/// Which session a queued key goes to (per-device routing; resolved on the worker, never in a
/// hook callback).
enum KeySrc {
	/// The default (focused) session — every key while routing is off.
	Default,
	/// This keyboard's lock owner (Raw Input named it; `None` = unknown device).
	Dev(Option<String>),
	/// A key the hooks swallowed while routing (no Raw Input for it): the keyboard seen last.
	LastRaw,
}

fn queue_key_src(evdev: u32, down: bool, src: KeySrc) {
	use std::sync::mpsc;
	static Q: OnceLock<Mutex<mpsc::Sender<(u32, bool, KeySrc)>>> = OnceLock::new();
	let q = Q.get_or_init(|| {
		let (tx, rx) = mpsc::channel::<(u32, bool, KeySrc)>();
		std::thread::Builder::new()
			.name("kbdhook-keys".into())
			.spawn(move || {
				for (evdev, down, src) in rx {
					let route = match src {
						KeySrc::Default => None,
						KeySrc::Dev(key) => key.and_then(|k| route_of(&k)),
						KeySrc::LastRaw => {
							let key = LAST_RAW_KBD.lock().unwrap_or_else(|e| e.into_inner()).clone();
							key.and_then(|k| route_of(&k))
						}
					};
					let _ = handle_key_routed(evdev, down, route);
				}
			})
			.expect("spawn kbdhook key worker");
		Mutex::new(tx)
	});
	// Uncontended (only the hook thread sends) — a lock-free fast path in practice.
	let _ = q.lock().unwrap_or_else(|e| e.into_inner()).send((evdev, down, src));
}

/// The LL keyboard callback. It must return FAST and never block: once a callback overruns
/// LowLevelHooksTimeout Windows SILENTLY REMOVES the hook for good — the viewer then sends no
/// keys at all and Ctrl+Alt+Z / 3×RightCtrl can't release (seen on a Windows on ARM laptop
/// 2026-11-07: the hook went dead after its first key while a pass-through callback kept
/// working). So the callback only reads atomics, decides suppress-or-pass, and queues the
/// edge; ALL logic (globals mutex, combo emits over Tauri IPC, logging, forwarding) runs on
/// the `kbdhook-keys` worker. No tracing, no locks (beyond the uncontended queue) here.
unsafe extern "system" fn ll_keyboard_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
	KCALLS.fetch_add(1, Ordering::Relaxed);
	// Per docs: if ncode < 0 we must pass through untouched.
	if ncode < 0 || !ENABLED.load(Ordering::SeqCst) {
		return CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam);
	}
	let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
	// Never consume injected events (we don't inject on the client, but this
	// keeps us robust against feedback loops / accessibility tools).
	if kb.flags & LLKHF_INJECTED != 0 {
		return CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam);
	}
	let msg = wparam as u32;
	let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN) && (kb.flags & LLKHF_UP == 0);
	// By VK, told apart / completed by the scancode (Numpad Enter, JIS Yen / Ro, and VKs
	// without a US meaning such as VK_OEM_8 = TR-Q `*?\`, VK_CLEAR = Numpad 5, Ctrl+Break).
	let Some(evdev) = ll_key_to_evdev(kb.vkCode as u16, kb.scanCode as u16, kb.flags & LLKHF_EXTENDED != 0) else {
		// Neither the VK nor the scancode maps. Engaged, every key belongs to the remote: one
		// the remote cannot take must not act on the desktop behind the session (an IME key
		// switching the local input method), so it is swallowed — except the volume / media
		// keys, which keep driving THIS machine. Disengaged it types locally as always.
		if ENGAGED.load(Ordering::SeqCst) && !keymap::local_only_vk(kb.vkCode as u16) {
			return 1;
		}
		return CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam);
	};
	match evdev {
		29 | 97 => HOOK_CTRL.store(down, Ordering::Relaxed),
		56 | 100 => HOOK_ALT.store(down, Ordering::Relaxed),
		42 | 54 => HOOK_SHIFT.store(down, Ordering::Relaxed),
		_ => {}
	}
	// Per-device routing (split screen): ordinary keys pass so Raw Input can name their keyboard
	// (`raw_input_routed` forwards them; the focused renderer drops them locally while engaged).
	// Only keys the OS acts on before any window are swallowed here — they go with the keyboard
	// Raw Input saw last.
	if raw_keys_live() {
		if super::devkeys::routed_system_key(evdev, HOOK_ALT.load(Ordering::Relaxed), HOOK_CTRL.load(Ordering::Relaxed)) {
			queue_key_src(evdev, down, KeySrc::LastRaw);
			return 1;
		}
		return CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam);
	}
	// Same suppress rule handle_key applies: engaged → every key acts only on the remote;
	// disengaged-but-app-focused → only the Ctrl+Shift+M/Q/F11 combo triggers are eaten
	// (their actions run on the worker), everything else types locally as normal.
	let suppress = if ENGAGED.load(Ordering::SeqCst) {
		true
	} else {
		matches!(evdev, 50 | 16 | 87)
			&& HOOK_CTRL.load(Ordering::Relaxed)
			&& HOOK_SHIFT.load(Ordering::Relaxed)
			&& APP_FOCUSED.load(Ordering::SeqCst)
	};
	queue_key(evdev, down);
	if suppress {
		1 // SUPPRESS locally — the key only acts on the remote.
	} else {
		CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam)
	}
}

#[cfg(test)]
mod chord_tests {
	use super::*;

	#[test]
	fn interception_wheel_is_browser_px_both_axes() {
		// One notch up = 120 raw → 100 px toward the top (dy negative), not 120.
		assert_eq!(interception_wheel(0x400, 120), Some(InputEvent::Scroll { dx: 0.0, dy: -100.0 }));
		// A hi-res 1/8 notch down.
		assert_eq!(interception_wheel(0x400, -15), Some(InputEvent::Scroll { dx: 0.0, dy: 12.5 }));
		// The horizontal wheel (tilt right) is forwarded, + = right.
		assert_eq!(interception_wheel(0x800, 120), Some(InputEvent::Scroll { dx: 100.0, dy: 0.0 }));
		assert_eq!(interception_wheel(0x001, 120), None);
	}

	#[test]
	fn pen_and_touch_synthesized_mouse_is_recognized() {
		assert_eq!(super::pen_touch_origin(0xFF51_5700), Some(false));
		assert_eq!(super::pen_touch_origin(0xFF51_5780), Some(true));
		assert_eq!(super::pen_touch_origin(0xFF51_5781), Some(true));
		assert_eq!(super::pen_touch_origin(0), None);
		assert_eq!(super::pen_touch_origin(0x1234_5700), None);
	}

	fn overlay_combo_while_engaged() {
		APP_FOCUSED.store(true, Ordering::SeqCst);
		ENGAGED.store(true, Ordering::SeqCst);
		handle_key(29, true); // Ctrl
		handle_key(42, true); // Shift
		assert!(handle_key(50, true), "Ctrl+Shift+M is the overlay combo");
		assert!(!ENGAGED.load(Ordering::SeqCst), "the combo releases control");
		handle_key(50, false);
	}

	/// One test for all of it: `handle_key` works on process-wide state.
	#[test]
	fn the_overlay_combo_fires_again_while_its_modifiers_stay_down() {
		// The menu opened on Ctrl+Shift+M; Ctrl+Shift never came up; M again closes it.
		overlay_combo_while_engaged();
		assert!(handle_key(50, true), "second M with the chord still held");
		handle_key(50, false);
		// Shift comes up for real: Ctrl+M is no combo, and a bare M after both are up neither.
		handle_key(42, false);
		assert!(!handle_key(50, true));
		handle_key(50, false);
		handle_key(29, false);
		assert!(!handle_key(50, true));
		handle_key(50, false);

		// Up-strokes that were never seen: the kept chord ends by itself.
		overlay_combo_while_engaged();
		let long_ago = std::time::Instant::now().checked_sub(CHORD_KEEP + std::time::Duration::from_secs(1)).unwrap();
		globals().lock().unwrap().chord_kept = [Some(long_ago); 2];
		assert!(!handle_key(50, true), "a kept chord ends after CHORD_KEEP");
		handle_key(50, false);

		// So it does when Pulsar loses the focus.
		overlay_combo_while_engaged();
		focus_lost();
		APP_FOCUSED.store(true, Ordering::SeqCst);
		assert!(!handle_key(50, true), "a kept chord ends with the focus");
		handle_key(50, false);

		// A modifier pressed for real after the combo is not "kept": it outlives the limit.
		overlay_combo_while_engaged();
		handle_key(29, false);
		handle_key(42, false);
		handle_key(29, true);
		handle_key(42, true);
		{
			let g = globals().lock().unwrap();
			assert_eq!(g.chord_kept, [None; 2]);
			assert!(g.ctrl_down && g.shift_down);
		}
		assert!(handle_key(50, true));
		handle_key(50, false);
		handle_key(29, false);
		handle_key(42, false);
		APP_FOCUSED.store(false, Ordering::SeqCst);
	}
}
