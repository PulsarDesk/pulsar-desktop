//! Client-side I/O commands: the side channels (clipboard / chat / file / mic),
//! input forwarding, the Windows keyboard-capture toggle, and the fullscreen
//! window toggle (with the Win32 borderless-fullscreen helper).


use pulsar_core::service::{DataMsg, InputEvent};
use tauri::{AppHandle, State};

use crate::kbdhook;
use crate::process::ffmpeg_bin;
use crate::state::AppState;
use crate::util::{data_sender, forward};

/// Client → host: push clipboard text (read from the webview) to the remote.
#[tauri::command]
pub(crate) async fn send_clipboard(
	state: State<'_, AppState>,
	id: u64,
	text: String,
) -> Result<(), String> {
	data_sender(&state, id)?
		.send(DataMsg::Clipboard(text))
		.await
		.map_err(|_| crate::i18n::t("err.clipboard").to_string())
}

/// Client → host: send a chat line.
#[tauri::command]
pub(crate) async fn send_chat(
	state: State<'_, AppState>,
	id: u64,
	text: String,
) -> Result<(), String> {
	data_sender(&state, id)?
		.send(DataMsg::Chat(text))
		.await
		.map_err(|_| crate::i18n::t("err.message").to_string())
}

/// Host → client: reply to a connected SESSION's chat. Routed by session id (`sid`),
/// so two panes from one client device receive the host's replies on the right pane.
#[tauri::command]
pub(crate) async fn host_send_chat(
	state: State<'_, AppState>,
	sid: u64,
	text: String,
) -> Result<(), String> {
	// Look up the session's outbound sender + its peer (for the backlog key) under one lock.
	let entry = state
		.host_out
		.lock()
		.unwrap()
		.get(&sid)
		.map(|(peer, tx)| (peer.clone(), tx.clone()));
	let (peer, tx) = entry.ok_or_else(|| crate::i18n::t("err.notConnected").to_string())?;
	tx.send(DataMsg::Chat(text.clone()))
		.await
		.map_err(|_| crate::i18n::t("err.message").to_string())?;
	// Into the backlog too: sent lines have no broadcast event of their own, so a
	// re-opened connections window rebuilds the full conversation from here. Keyed by
	// peer (the chat modal groups history per device, matching inbound chat).
	{
		let mut log = state.chat_log.lock().unwrap();
		log.push((peer, text, true));
		let excess = log.len().saturating_sub(500);
		if excess > 0 {
			log.drain(..excess);
		}
	}
	Ok(())
}

/// The host-side chat backlog (peer, text, me) — seeds the connections window's
/// message modal with history from before that window existed.
#[tauri::command]
pub(crate) async fn chat_log(
	state: State<'_, AppState>,
) -> Result<Vec<(String, String, bool)>, String> {
	Ok(state.chat_log.lock().unwrap().clone())
}

/// Client → host: send a file (chunked over the session, saved on the host).
#[tauri::command]
pub(crate) async fn send_file(
	state: State<'_, AppState>,
	id: u64,
	name: String,
	data: Vec<u8>,
) -> Result<(), String> {
	// MUST mirror fs_browse.rs's CHUNK: the session transport is one datagram per
	// message, serde_json encodes Vec<u8> at ≈4 chars/byte worst case, and macOS
	// only sends ~9216-byte UDP datagrams by default (net.inet.udp.maxdgram) —
	// 2 KiB raw ≈ 8.3 KB JSON fits everywhere; bigger chunks fail EMSGSIZE and
	// are silently dropped (serve_with/hold swallow send errors).
	const CHUNK: usize = 2048;
	let tx = data_sender(&state, id)?;
	let chunks = data.len().div_ceil(CHUNK) as u32;
	// Tag every message of this transfer so it never collides with a concurrent
	// transfer's reassembly state on the receiver (see fs_browse::next_transfer_id).
	let xfer = crate::fs_browse::next_transfer_id();
	tx.send(DataMsg::FileBegin {
		id: xfer,
		name,
		size: data.len() as u64,
		chunks,
	})
	.await
	.map_err(|_| crate::i18n::t("err.file").to_string())?;
	for (i, ch) in data.chunks(CHUNK).enumerate() {
		tx.send(DataMsg::FileChunk {
			id: xfer,
			index: i as u32,
			data: ch.to_vec(),
		})
		.await
		.map_err(|_| crate::i18n::t("err.file").to_string())?;
	}
	tx.send(DataMsg::FileEnd { id: xfer })
		.await
		.map_err(|_| crate::i18n::t("err.file").to_string())
}

/// Client → host: send a local file by its HOME-relative path (the file panel's
/// "send" action). Unlike `send_file`, the webview never reads the bytes — Rust
/// streams them straight from disk with the same chunker the host's FsGet reply
/// uses, jailed to HOME exactly like the `local_ls` listing the path came from.
#[tauri::command]
pub(crate) async fn send_file_path(
	state: State<'_, AppState>,
	id: u64,
	path: String,
) -> Result<(), String> {
	let tx = data_sender(&state, id)?;
	crate::fs_browse::send_file_at(&tx, &path)
		.await
		.ok_or_else(|| crate::i18n::t("err.file").to_string())
}

/// Client: start streaming the microphone to the host (raw PCM over the session).
#[tauri::command]
pub(crate) async fn mic_start(
	app: tauri::AppHandle,
	state: State<'_, AppState>,
	id: u64,
) -> Result<(), String> {
	set_client_mic(&app, &state, id, true)
}

/// Client: stop streaming the microphone.
#[tauri::command]
pub(crate) async fn mic_stop(
	app: tauri::AppHandle,
	state: State<'_, AppState>,
	id: u64,
) -> Result<(), String> {
	set_client_mic(&app, &state, id, false)
}

/// Client: the session's microphone on or off (the mic switch, and a voice call — `call`).
/// Idempotent. Off sends `AudioEnd` so the host closes its player at once.
pub(crate) fn set_client_mic(app: &tauri::AppHandle, state: &AppState, id: u64, on: bool) -> Result<(), String> {
	let (tx, mic_slot, render_seed) = {
		let plays = state.plays.lock().unwrap();
		let Some(p) = plays.get(&id) else {
			return if on { Err(crate::i18n::t("err.session").to_string()) } else { Ok(()) };
		};
		(p.data_tx.clone(), p.mic.clone(), p.render_seed.clone())
	};
	if on {
		// Hold the slot lock across check→start→insert (no await): two concurrent
		// invocations could otherwise both pass the is_some() check and both capture,
		// sending duplicate Audio frames for the session's lifetime.
		let mut slot = mic_slot.lock().unwrap();
		if slot.is_some() {
			return Ok(()); // already on
		}
		// The capture thread picks the device (session menu → Microphone device), falls back to
		// the system default and retries on its own (`mic_capture`).
		// ffmpeg is only the last-resort recorder when SDL audio cannot start (and only if the user
		// has one).
		let ffmpeg = crate::process::ffmpeg_available(app).then(|| ffmpeg_bin(app));
		let mic = crate::mic_capture::start(tx, ffmpeg, Some(id))
			.map_err(|_| crate::i18n::t("err.micRecorder").to_string())?;
		*slot = Some(mic);
	} else {
		// Dropping the capture stops its thread (and reaps a fallback recorder process).
		let mic = mic_slot.lock().unwrap().take();
		let was_on = mic.is_some();
		drop(mic);
		if was_on {
			let _ = tx.try_send(DataMsg::AudioEnd);
		}
	}
	// Record the mic bit in the audio truth so a codec/monitor-switch respawn re-seeds the
	// fresh renderer's overlay with it (set_play_audio preserves this bit but never sets it —
	// the mic state is owned here).
	if let Some(seed) = render_seed.lock().unwrap().audio.as_mut() {
		seed.2 = on;
	}
	Ok(())
}

/// Long-lived OS clipboard handle. On X11 pasted data is served BY the owning
/// process — a per-call `Clipboard::new()` dropped at return would make every
/// `write_clipboard_text` evaporate immediately, so one instance lives for the
/// app's lifetime.
static CLIPBOARD: std::sync::Mutex<Option<arboard::Clipboard>> = std::sync::Mutex::new(None);

fn with_clipboard<R>(
	f: impl FnOnce(&mut arboard::Clipboard) -> Result<R, arboard::Error>,
) -> Result<R, String> {
	let mut g = CLIPBOARD.lock().unwrap();
	if g.is_none() {
		*g = Some(arboard::Clipboard::new().map_err(|e| e.to_string())?);
	}
	f(g.as_mut().unwrap()).map_err(|e| e.to_string())
}

/// Read the OS clipboard app-side. The webview's `navigator.clipboard.readText()`
/// silently fails on the Linux native-video path (occluded/unfocused WebKitGTK), so
/// the overlay's "Send clipboard to the other side" reads here instead.
#[tauri::command]
pub(crate) fn read_clipboard_text() -> Result<String, String> {
	with_clipboard(|c| c.get_text())
}

/// Write the OS clipboard app-side (inbound host clipboard / copy actions) — same
/// WebKitGTK constraint as `read_clipboard_text`.
#[tauri::command]
pub(crate) fn write_clipboard_text(text: String) -> Result<(), String> {
	with_clipboard(|c| c.set_text(text))
}

/// Client: forward absolute pointer motion (normalized 0..1) to the host.
#[tauri::command]
pub(crate) async fn input_pointer(
	state: State<'_, AppState>,
	id: u64,
	x: f64,
	y: f64,
) -> Result<(), String> {
	forward(&state, id, InputEvent::PointerMotion { x, y }).await;
	Ok(())
}

/// Client: forward a mouse button (0=left, 1=right, 2=middle) press/release.
#[tauri::command]
pub(crate) async fn input_button(
	state: State<'_, AppState>,
	id: u64,
	button: u8,
	down: bool,
) -> Result<(), String> {
	forward(&state, id, InputEvent::PointerButton { button, down }).await;
	Ok(())
}

/// Client: forward a scroll delta.
#[tauri::command]
pub(crate) async fn input_scroll(
	state: State<'_, AppState>,
	id: u64,
	dx: f64,
	dy: f64,
) -> Result<(), String> {
	forward(&state, id, InputEvent::Scroll { dx, dy }).await;
	Ok(())
}

/// Open webview pinches per play session (see `input_pinch`).
static WEB_PINCH: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u64, crate::pinch::PinchForwarder>>> =
	std::sync::OnceLock::new();

/// Client: a touchpad pinch seen by the webview (WebKit `gesture*` events on macOS, or the
/// Ctrl + wheel Chromium/WebKit synthesize). `phase` 0 = begin, 1 = update, 2 = end; `scale`
/// cumulative since begin. Forwarded as `InputEvent::Pinch` to hosts that inject gestures
/// (`FEAT_PINCH`), as Ctrl + wheel steps to the rest (`crate::pinch`).
#[tauri::command]
pub(crate) async fn input_pinch(
	state: State<'_, AppState>,
	id: u64,
	phase: u8,
	scale: f64,
) -> Result<(), String> {
	let events = {
		let mut map = WEB_PINCH.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
		let f = map.entry(id).or_default();
		let out = match phase {
			0 => {
				let mut out = f.begin(crate::pinch::host_pinch());
				if (scale - 1.0).abs() > f64::EPSILON {
					out.extend(f.update(scale));
				}
				out
			}
			1 => f.update(scale),
			_ => f.end(),
		};
		if !f.active() {
			map.remove(&id);
		}
		out
	};
	for ev in events {
		forward(&state, id, ev).await;
	}
	Ok(())
}

/// Client: forward a keyboard evdev keycode press/release.
#[tauri::command]
pub(crate) async fn input_key(
	state: State<'_, AppState>,
	id: u64,
	code: u32,
	down: bool,
) -> Result<(), String> {
	forward(&state, id, InputEvent::Key { code, down }).await;
	Ok(())
}

/// Client: forward a resolved Unicode character to type verbatim (layout-independent).
/// The webview resolves a printable keypress through ITS OWN keyboard layout to this
/// codepoint, so the host inserts it regardless of the host's active layout (matching the
/// Linux/Windows native hook's `Char` path). The UI sends a one-char string; an empty or
/// multi-`char` string (no scalar value) is ignored.
#[tauri::command]
pub(crate) async fn input_char(
	state: State<'_, AppState>,
	id: u64,
	ch: String,
) -> Result<(), String> {
	let Some(c) = ch.chars().next().filter(|_| ch.chars().count() == 1) else {
		return Ok(());
	};
	forward(&state, id, InputEvent::Char(c)).await;
	Ok(())
}

/// One pen sample from the webview (PointerEvent with `pointerType === 'pen'`).
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PenArg {
	x: f32,
	y: f32,
	#[serde(default)]
	pressure: f32,
	#[serde(default)]
	tilt_x: f32,
	#[serde(default)]
	tilt_y: f32,
	#[serde(default)]
	twist: f32,
	#[serde(default)]
	in_range: bool,
	#[serde(default)]
	contact: bool,
	#[serde(default)]
	eraser: bool,
	#[serde(default)]
	barrel: bool,
}

impl From<PenArg> for pulsar_core::input::pen_touch::PenState {
	fn from(p: PenArg) -> Self {
		Self {
			x: p.x,
			y: p.y,
			pressure: p.pressure,
			tilt_x: p.tilt_x,
			tilt_y: p.tilt_y,
			twist: p.twist,
			in_range: p.in_range,
			contact: p.contact,
			eraser: p.eraser,
			barrel: p.barrel,
		}
	}
}

/// Client: forward the pen state (position 0..1, pressure, tilt, eraser, barrel, hover).
/// The hold loop sends it as `InputEvent::Pen` to a `FEAT_PEN` host, as mouse to others.
#[tauri::command]
pub(crate) async fn input_pen(state: State<'_, AppState>, id: u64, pen: PenArg) -> Result<(), String> {
	forward(&state, id, InputEvent::Pen(pen.into())).await;
	Ok(())
}

/// Client: forward every finger on the video (empty = all lifted) as one touch frame.
#[tauri::command]
pub(crate) async fn input_touch(
	state: State<'_, AppState>,
	id: u64,
	points: Vec<pulsar_core::input::pen_touch::TouchPoint>,
) -> Result<(), String> {
	let frame = pulsar_core::input::pen_touch::TouchFrame::new(&points);
	forward(&state, id, InputEvent::Touch(frame)).await;
	Ok(())
}

/// SPLIT MODE: the frontend calls this whenever the focused pane changes, with that pane's
/// play/session id (0 = none). It records the focus into [`AppState::focused_session`], which the
/// controller forward gate (play.rs) reads to route UNLOCKED pads + which kb/mouse routing follows.
///
/// On a real focus CHANGE (and only while split mode is active) it also FLUSHES any held keyboard
/// keys / mouse buttons via `kbdhook::disable()` — that path runs the same internal `flush_held`
/// (sends an UP for every key/button still held + resets the modifier chord state) as a normal
/// disengage edge, so a key held down in the old pane can't stay stuck on the old host. The
/// frontend re-arms capture for the newly-focused pane immediately after (its existing
/// `kbd_capture_start(newId)` call), exactly like the single-session tab-switch flow
/// (disable()→enable()). With split mode OFF this is a no-op flush so existing single-session
/// behavior is unchanged.
#[tauri::command]
pub(crate) async fn set_active_session(
	state: State<'_, AppState>,
	play_id: u64,
) -> Result<(), String> {
	use std::sync::atomic::Ordering;
	let prev = state.focused_session.swap(play_id, Ordering::SeqCst);
	// The mouse hook's pen / touch exemption follows the focused pane's host.
	if let Some((pen, touch)) = state.plays.lock().unwrap().get(&play_id).map(|p| p.host_pen_touch) {
		crate::kbdhook::set_host_pen_touch(pen, touch);
	}
	let split_on = state.split_pane_count.load(Ordering::SeqCst) > 1;
	if split_on && prev != play_id {
		// Release+flush held keys/buttons from the previously-focused pane so nothing sticks on
		// its host. The frontend re-arms capture for the new pane right after this returns.
		crate::kbdhook::disable();
	}
	Ok(())
}

/// SPLIT MODE: apply a controller-lock toggle from a session's egui overlay. The overlay emits the
/// `ctrllock` command with payload `"<uuid>,<0|1>"` (mirroring `ctrldisable` exactly); the renderer
/// stdout reader tags it with that renderer's own session id (`cur_id`) and the frontend forwards
/// it here with that `play_id`. This is the backend application of the contract's `ctrllock` wire:
///   * `locked = true`  → `set_controller_lock(uuid, play_id)`: only this session forwards the pad.
///   * `locked = false` → `clear_controller_lock(uuid)` IF this session currently owns the lock
///     (so a stale unlock from another pane can't release a lock it doesn't hold).
/// The play.rs forward gate reads `CONTROLLER_SESSION_LOCK` live, so the change takes effect on the
/// next pad tick with no reconnect.
#[tauri::command]
pub(crate) async fn set_controller_lock(
	uuid: String,
	play_id: u64,
	locked: bool,
) -> Result<(), String> {
	if locked {
		crate::split_join::paint(&uuid, play_id);
		crate::controllers::set_controller_lock(uuid, play_id);
	} else if crate::controllers::controller_lock_owner(&uuid) == Some(play_id) {
		crate::controllers::clear_controller_lock(&uuid);
	}
	Ok(())
}

/// SPLIT MODE (couch co-op): lock a physical KEYBOARD/MOUSE (by its stable evdev device key) to one
/// pane so two players can use separate kb+mouse. Mirrors `set_controller_lock`: the kbdhook routes
/// a locked device's input to its owner; an unlocked device follows the focused pane (unchanged).
/// `locked=false` only clears the lock if THIS session owns it (a stale unlock can't steal a lock).
#[tauri::command]
pub(crate) async fn set_kbm_lock(
	dev_key: String,
	play_id: u64,
	locked: bool,
) -> Result<(), String> {
	if locked {
		crate::controllers::set_kbm_lock(dev_key, play_id);
	} else if crate::controllers::kbm_lock_owner(&dev_key) == Some(play_id) {
		crate::controllers::clear_kbm_lock(&dev_key);
	}
	Ok(())
}

/// SPLIT SET-UP device test: while on, every keyboard / mouse that sends input is reported as
/// `input-activity` `{ key, kind }` (keys as `list_input_devices`). Re-call `true` every few
/// seconds while the test is shown; it goes off by itself 20 s after the last call.
#[tauri::command]
pub(crate) fn input_identify(app: tauri::AppHandle, on: bool) {
	crate::kbdhook::input_identify(&app, on);
}

/// SPLIT MODE: the keyboards/mice the local capture is holding, by stable key, for the per-pane
/// assignment UI (each is lockable via `set_kbm_lock`). All three OSes (macOS: empty until Input
/// Monitoring is granted) — see `kbdhook::captured_input_devices`.
#[tauri::command]
pub(crate) async fn list_input_devices() -> Result<Vec<String>, String> {
	Ok(crate::kbdhook::captured_input_devices())
}

/// SPLIT MODE: each captured keyboard / mouse's kind, by its `list_input_devices` key
/// ("keyboard" / "mouse").
#[tauri::command]
pub(crate) async fn input_device_kinds() -> std::collections::BTreeMap<String, String> {
	crate::kbdhook::captured_input_kinds().into_iter().map(|(k, v)| (k, v.to_string())).collect()
}

/// SPLIT MODE: the frontend reports the number of panes currently shown (1..=4) here. Stored into
/// [`AppState::split_pane_count`], which `reap_excess_resident_pool` uses as its cap so up to 4
/// live per-pane renderers are not SIGTERM'd as "excess". Clamped to at least 1.
#[tauri::command]
pub(crate) async fn set_pane_count(
	state: State<'_, AppState>,
	count: usize,
) -> Result<(), String> {
	state
		.split_pane_count
		.store(count.max(1), std::sync::atomic::Ordering::SeqCst);
	Ok(())
}

/// Client (Windows): arm the low-level keyboard hook for play `id`, so OS-reserved
/// keys (Win, Alt+Tab, Ctrl+Esc, media) are captured before Windows handles them,
/// forwarded to the host, and suppressed locally. No-op on non-Windows. Called from
/// the UI when the user takes control of a session.
#[tauri::command]
pub(crate) async fn kbd_capture_start(
	app: AppHandle,
	state: State<'_, AppState>,
	id: u64,
	mouse: bool,
) -> Result<(), String> {
	let tx = state
		.plays
		.lock()
		.unwrap()
		.get(&id)
		.map(|p| (p.input_tx.clone(), p.game_mode));
	match tx {
		Some((tx, game_mode)) => {
			// Free cursor (Settings → Display) applies to remote-mode sessions only.
			kbdhook::set_session_remote(!game_mode);
			// `mouse` = also capture the mouse (native-renderer mode, no canvas).
			// Compute the desired suspend state from the authoritative overlay set (the
			// source of truth, owned here in the Tauri layer — the kbdhook static can't
			// see it). A re-arm while THIS session's overlay is still on screen must start
			// SUSPENDED so the evdev grab doesn't eat local input; enable() blindly
			// clearing SUSPENDED was the desync bug. (Per-id, not "any tab" — another
			// tab's open overlay must not suspend this one.)
			let start_suspended = state.overlay_open.lock().unwrap().contains(&id);
			ARMED_PLAY.store(id, std::sync::atomic::Ordering::SeqCst);
			kbdhook::enable(app, tx, mouse, id, start_suspended);
			Ok(())
		}
		None => Err(crate::i18n::t("err.session").into()),
	}
}

/// Client: disarm the keyboard hook (control released / canvas blurred / leave
/// combo). Local keys behave normally again. No-op on non-Windows.
#[tauri::command]
pub(crate) async fn kbd_capture_stop(id: Option<u64>) -> Result<(), String> {
	use std::sync::atomic::Ordering;
	// `id`: stop only if THAT session holds the capture — with tab windows, the window
	// losing input may disarm after the newly focused one already armed its own session.
	if let Some(id) = id {
		if ARMED_PLAY.load(Ordering::SeqCst) != id {
			return Ok(());
		}
	}
	ARMED_PLAY.store(u64::MAX, Ordering::SeqCst);
	kbdhook::disable();
	Ok(())
}

/// The session `kbd_capture_start` armed last (u64::MAX = none) — see `kbd_capture_stop`.
static ARMED_PLAY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

/// Client (native renderer): explicit click-to-engage. The in-app video container is
/// input pass-through, so a click on the video lands on the webview underneath — the
/// session screen forwards it here and the armed evdev capture takes the devices.
/// `auto` = not a click (game mode's connect-time engage): engages only while Pulsar is the
/// focused app, otherwise when it gets the focus (`kbdhook::engage_auto`).
#[tauri::command]
pub(crate) fn kbd_engage(app: AppHandle, auto: Option<bool>) -> Result<(), String> {
	if auto.unwrap_or(false) {
		kbdhook::engage_auto(&app);
	} else {
		kbdhook::engage(&app);
	}
	Ok(())
}

/// Client: whether the OS-level input capture can run on this machine — Windows always,
/// macOS once Pulsar has the Accessibility permission (the CGEventTap needs it), Linux false
/// (its evdev grab is engaged by game mode only). The session UI takes control through the
/// OS capture when true, through the webview canvas otherwise.
#[tauri::command]
pub(crate) fn kbd_os_capture() -> bool {
	kbdhook::os_capture_available()
}

/// Client (macOS): ask for the Accessibility permission the input capture needs (macOS's
/// prompt the first time, then System Settings → Privacy & Security → Accessibility).
#[tauri::command]
pub(crate) fn kbd_request_permission() {
	kbdhook::request_permission();
}

/// Client (Windows native): a key edge the webview received while the session tab is active —
/// fed to the capture's key handler (see kbdhook::imp::web_key). Sync so edges stay in order.
#[tauri::command]
pub(crate) fn kbd_web_key(code: u32, down: bool) -> Result<(), String> {
	kbdhook::web_key(code, down);
	Ok(())
}

/// Client (native): position the in-app native video over the session tab's content
/// area. Linux: moves the pass-through GDK container, mapping viewport CSS px to GDK
/// logical px via `(vw, vh)` when GTK's `text-scaling-factor` != 1.0 (WebKitGTK scales CSS
/// px by it while `GdkWindow` stays in GDK logical px). Windows: streams `viewrect` (scaled
/// to PHYSICAL px) to the renderer child over stdin — same effect, chrome/tabs stay visible.
/// macOS: the same `viewrect` line in points (the renderer's panel follows it). Zero area
/// hides it (the tab went inactive / the session screen unmounted).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub(crate) fn native_view_rect(
	app: AppHandle,
	state: State<'_, AppState>,
	id: u64,
	x: i32,
	y: i32,
	w: i32,
	h: i32,
	vw: Option<i32>,
	vh: Option<i32>,
) -> Result<(), String> {
	#[cfg(all(unix, not(target_os = "macos")))]
	{
		let _ = &state;
		crate::render::native_container_rect(&app, id, x, y, w, h, vw, vh);
	}
	#[cfg(not(all(unix, not(target_os = "macos"))))]
	let _ = (vw, vh);
	#[cfg(windows)]
	{
		// CSS px → physical px (the Win32 child lives in physical client coords).
		let scale = crate::tabwin::window_for_play(&app, id)
			.and_then(|w| w.scale_factor().ok())
			.unwrap_or(1.0);
		let px = |v: i32| (v as f64 * scale).round() as i32;
		let (rx, ry, rw, rh) = (px(x), px(y), px(w), px(h));
		use std::io::Write as _;
		// Pull the render_stdin Arc out under the lock, then DROP the plays guard before the
		// blocking child-stdin write — a full/backed-up pipe must not stall every other
		// state.plays user (forward() on each input event, the setters). Mirrors render_hint.
		// Record the rect into RenderSeed under the same lock so a codec/monitor-switch
		// respawn can replay it — otherwise the fresh child defaults to the whole client
		// area and buries the app chrome until the user resizes the window.
		let stdin = state.plays.lock().unwrap().get(&id).map(|p| {
			p.render_seed.lock().unwrap().viewrect = Some((rx, ry, rw, rh));
			p.render_stdin.clone()
		});
		if let Some(stdin) = stdin {
			if let Some(si) = stdin.lock().unwrap().as_mut() {
				let _ = writeln!(si, "viewrect {rx} {ry} {rw} {rh}");
			}
		}
	}
	#[cfg(target_os = "macos")]
	{
		// macOS: the renderer keeps its panel over this rect, in POINTS from the window's
		// top-left (CSS px == Cocoa points; the panel's backing scale does the rest).
		use std::io::Write as _;
		let stdin = state.plays.lock().unwrap().get(&id).map(|p| {
			p.render_seed.lock().unwrap().viewrect = Some((x, y, w, h));
			p.render_stdin.clone()
		});
		if let Some(stdin) = stdin {
			if let Some(si) = stdin.lock().unwrap().as_mut() {
				let _ = writeln!(si, "viewrect {x} {y} {w} {h}");
			}
		}
		// The input capture's confine / normalization rect (kbdhook/mac.rs): the same rect
		// the renderer panel covers, or the webview canvas when no renderer of ours runs.
		kbdhook::set_view_rect(&app, id, x, y, w, h);
	}
	Ok(())
}

/// True, taskbar-covering fullscreen. A transparent Tauri window isn't treated as
/// a real fullscreen app on Windows (the shell keeps the taskbar on top), so we
/// cover the current monitor manually and stay above the taskbar — the same
/// borderless-fullscreen trick games use. Restores the windowed geometry on exit.
#[tauri::command]
pub(crate) fn set_window_fullscreen(
	window: tauri::WebviewWindow,
	state: State<'_, AppState>,
	on: bool,
	// Leaving fullscreen because the user grabbed the title bar and started dragging:
	// `[x ratio across the window, y offset in CSS px]` of the grab point. The restored window
	// is moved under the cursor at the same spot and a native drag starts, like Windows does
	// for a maximized window — instead of dragging a monitor-sized fullscreen window around.
	drag_from: Option<[f64; 2]>,
) -> Result<(), String> {
	tracing::info!(on, ?drag_from, "set_window_fullscreen");
	let _ = &state; // no longer needed (native fullscreen tracks the pre-fullscreen geometry)
	// Use the platform's NATIVE borderless fullscreen (tao/winit). The window is non-transparent
	// + frameless now, so on Windows the shell treats it as a real fullscreen app: the taskbar
	// auto-hides but stays summonable, Alt+Tab and the Win key behave normally, and the content
	// fills the monitor edge-to-edge — none of which the old manual SetWindowPos/topmost hack
	// (`win_fullscreen`, kept below for reference) could get right all at once.
	let w = window.clone();
	// Window ops must run on the UI/event thread (a Tauri command runs off it; calling these
	// off-thread can silently no-op, esp. on the GTK backend).
	let _ = window.run_on_main_thread(move || {
		use std::sync::atomic::{AtomicBool, Ordering};
		// Fullscreen from a MAXIMIZED window (title-bar maximize / Win+Up / snap) breaks on
		// Windows: tao keeps the maximized state underneath, so the window doesn't cover the
		// monitor cleanly and leaving fullscreen lands in a half-maximized state. Un-maximize
		// first and maximize again after leaving, so the user gets back what they had.
		static WAS_MAXIMIZED: AtomicBool = AtomicBool::new(false);
		let fs = w.is_fullscreen().unwrap_or(false);
		// Maximized WHILE fullscreen (Win+Up, a maximize call): restore that on leaving too.
		if !on && fs && w.is_maximized().unwrap_or(false) {
			WAS_MAXIMIZED.store(true, Ordering::Relaxed);
		}
		if on && !fs {
			let max = w.is_maximized().unwrap_or(false);
			WAS_MAXIMIZED.store(max, Ordering::Relaxed);
			if max {
				let _ = w.unmaximize();
			}
		}
		// Leaving fullscreen: the window's own pin ("Keep on top", winpin.rs) decides — this
		// also self-heals any stray always-on-top the old fullscreen path could have left set.
		if !on {
			crate::winpin::reapply(&w);
		}
		let _ = w.set_fullscreen(on);
		let mut maximized = false;
		if !on && fs && WAS_MAXIMIZED.swap(false, Ordering::Relaxed) {
			let _ = w.maximize();
			maximized = true;
		}
		if let (false, Some([rx, oy])) = (on, drag_from) {
			// Maximized: the native caption drag restores it under the cursor by itself.
			if !maximized {
				if let (Ok(c), Ok(sz), Ok(scale)) = (w.cursor_position(), w.outer_size(), w.scale_factor()) {
					let x = c.x - rx.clamp(0.0, 1.0) * sz.width as f64;
					let y = c.y - (oy * scale).clamp(0.0, sz.height as f64);
					let _ = w.set_position(tauri::PhysicalPosition::new(x.round() as i32, y.round() as i32));
				}
			}
			let _ = w.start_dragging();
		}
		tracing::info!(on, was_fullscreen = fs, "set_window_fullscreen applied");
		// Keep input focus on the toplevel after the toggle — otherwise (Linux) X moves focus to
		// the embedded native-renderer child window, which flips kbdhook's FOCUSED to false and
		// silently kills the evdev combos (F11/M/Q) until the user clicks back in.
		// (Not during a drag-out: the modal move loop already owns the window.)
		if on || drag_from.is_none() {
			let _ = w.set_focus();
		}
	});
	Ok(())
}

/// Windows borderless-fullscreen via raw Win32: cover the window's monitor and go
/// top-most, which (unlike `set_fullscreen` on a transparent window) reliably hides
/// the taskbar. Restores the saved windowed rect when turning off.
#[cfg(windows)]
#[allow(dead_code)] // superseded by native set_fullscreen; kept for reference / quick revert
fn win_fullscreen(
	window: &tauri::WebviewWindow,
	on: bool,
	saved: Option<(tauri::PhysicalPosition<i32>, tauri::PhysicalSize<u32>)>,
) {
	use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
	use windows_sys::Win32::Graphics::Gdi::{
		ClientToScreen, GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
	};
	use windows_sys::Win32::UI::WindowsAndMessaging::{
		GetClientRect, GetWindowRect, SetWindowPos, ShowWindow, HWND_NOTOPMOST, HWND_TOPMOST,
		SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_RESTORE,
	};
	use windows_sys::Win32::Graphics::Dwm::{
		DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE,
	};
	let Ok(handle) = window.hwnd() else {
		return;
	};
	let hwnd: HWND = handle.0 as _;
	unsafe {
		// Frameless fullscreen polish: kill the 1px DWM edge border + the rounded corners while
		// fullscreen (at the exact monitor rect they'd peek the desktop at the edges/corners);
		// restore the defaults on exit. DWMWA_COLOR_NONE = 0xFFFF_FFFE, _DEFAULT = 0xFFFF_FFFF;
		// DWMWCP_DONOTROUND = 1, DWMWCP_DEFAULT = 0.
		let border: u32 = if on { 0xFFFF_FFFE } else { 0xFFFF_FFFF };
		let corner: i32 = if on { 1 } else { 0 };
		DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR as u32, (&border as *const u32).cast(), 4);
		DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE as u32, (&corner as *const i32).cast(), 4);
		// The window is already FRAMELESS (decorations:false — the app draws its own title bar):
		// tao's undecorated WM_NCCALCSIZE keeps the client rect == the FULL window, so we must NOT
		// touch the window style here. Stripping WS_THICKFRAME (what the old DECORATED path did)
		// left the client rect inset by the resize border, so `fill_children_to_client` snapped the
		// webview in by that margin → the desktop showed through as gaps around the fullscreen
		// content. Just cover the monitor / restore the windowed rect; tao gives a gap-free client.
		if on {
			// Clear any maximize/minimize first, else SetWindowPos is clamped to the
			// work area (taskbar stays visible).
			ShowWindow(hwnd, SW_RESTORE);
			let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
			let mut mi: MONITORINFO = std::mem::zeroed();
			mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
			if GetMonitorInfoW(mon, &mut mi) != 0 {
				let r: RECT = mi.rcMonitor;
				let (mw, mh) = (r.right - r.left, r.bottom - r.top);
				// HWND_TOPMOST is what actually hides the taskbar on this setup (the shell's
				// non-topmost fullscreen auto-hide didn't trigger here — likely ASTER). Alt+Tab is
				// handled by the `Focused` handler in lib.rs (on blur it drops topmost AND sinks the
				// window to the bottom so the activated app comes forward).
				//
				// tao's frameless window keeps an ~8px resize border (left/right/bottom) that
				// GetClientRect excludes, so the webview — snapped to the client by
				// fill_children_to_client — would leave that border as a desktop gap down the edges.
				// Position at the monitor once, MEASURE the per-side client inset, then re-position
				// EXPANDED by it so the CLIENT (= the webview) covers the monitor exactly with the
				// NC border off-screen (fine — we're topmost, so the cover needn't be the exact rect).
				SetWindowPos(hwnd, HWND_TOPMOST, r.left, r.top, mw, mh, SWP_SHOWWINDOW | SWP_FRAMECHANGED);
				let (mut wr, mut cr) = (std::mem::zeroed::<RECT>(), std::mem::zeroed::<RECT>());
				let mut tl = POINT { x: 0, y: 0 };
				GetWindowRect(hwnd, &mut wr);
				GetClientRect(hwnd, &mut cr);
				ClientToScreen(hwnd, &mut tl);
				let il = (tl.x - wr.left).max(0);
				let it = (tl.y - wr.top).max(0);
				let ir = (wr.right - (tl.x + cr.right)).max(0);
				let ib = (wr.bottom - (tl.y + cr.bottom)).max(0);
				SetWindowPos(
					hwnd,
					HWND_TOPMOST,
					r.left - il,
					r.top - it,
					mw + il + ir,
					mh + it + ib,
					SWP_SHOWWINDOW | SWP_FRAMECHANGED,
				);
			}
		} else if let Some((p, s)) = saved {
			SetWindowPos(
				hwnd,
				HWND_NOTOPMOST,
				p.x,
				p.y,
				s.width as i32,
				s.height as i32,
				SWP_SHOWWINDOW | SWP_FRAMECHANGED,
			);
		} else {
			SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
		}
		// The webview child (WRY_WEBVIEW) keeps its PRE-toggle bounds: wry only re-lays
		// it out on size events of the OLD frame, so after the style change it sits
		// inset by the former 8px resize borders — a transparent gutter showing the
		// desktop around the fullscreen video. Snap every direct child to the fresh
		// client rect (webview AND the render child; the frontend's viewrect then
		// repositions the video inside it).
		fill_children_to_client(hwnd);
	}
}

/// Resize all direct children of `hwnd` to its current client rect (Win32 child
/// coords are client-relative, so that's (0,0,w,h)).
/// Snap every DIRECT child window (the WRY_WEBVIEW host + the native video render child) to the
/// parent's client rect. Used on a fullscreen resize: native `set_fullscreen` resizes the main
/// window, but the occluded webview's `ResizeObserver` is starved so the frontend's render-child
/// report can fire with a stale (windowed) rect — leaving the video small with black bars. Snapping
/// here (driven by the actual `Resized` event) restores the immersive fill synchronously, like the
/// old `win_fullscreen` path. Only correct WHILE fullscreen (caller gates on it) — windowed leaves
/// the render child to the frontend, which tracks the video area, not the whole window.
#[cfg(windows)]
pub(crate) unsafe fn fill_children_to_client(hwnd: windows_sys::Win32::Foundation::HWND) {
	use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
	use windows_sys::Win32::UI::WindowsAndMessaging::{
		EnumChildWindows, GetAncestor, GetClientRect, MoveWindow, GA_PARENT,
	};
	let mut rc: RECT = std::mem::zeroed();
	if GetClientRect(hwnd, &mut rc) == 0 || rc.right <= 0 || rc.bottom <= 0 {
		return;
	}
	struct Ctx {
		parent: HWND,
		w: i32,
		h: i32,
	}
	unsafe extern "system" fn cb(child: HWND, lp: LPARAM) -> i32 {
		let ctx = &*(lp as *const Ctx);
		// Direct children only — grandchildren (the webview's internal chain) follow
		// their own parent's resize.
		if GetAncestor(child, GA_PARENT) == ctx.parent {
			// Skip a PARKED child: an inactive session tab's renderer hides itself as 1×1
			// offscreen and caches that geometry, so it never re-parks. Filling it here left the
			// background tab's video covering the whole window (chrome + tabs grey) after leaving
			// fullscreen.
			let mut r: RECT = std::mem::zeroed();
			if GetClientRect(child, &mut r) != 0 && r.right <= 1 && r.bottom <= 1 {
				return 1;
			}
			MoveWindow(child, 0, 0, ctx.w, ctx.h, 1);
		}
		1
	}
	let ctx = Ctx {
		parent: hwnd,
		w: rc.right,
		h: rc.bottom,
	};
	EnumChildWindows(hwnd, Some(cb), &ctx as *const Ctx as LPARAM);
}

/// Confine the OS pointer to the main window while the VNC-style control path is
/// engaged (phone hosts / native remote), so the cursor can't walk off the app
/// mid-drag. tao's Linux `set_cursor_grab` is a silent no-op, so Linux issues a raw
/// server-side `XGrabPointer` with `confine_to` on the app's own X connection.
/// NOT `gdk_pointer_grab`: GDK's grab adds a CLIENT-side redirect that reroutes every
/// button event to the grab window's widget (the toplevel), so the webview stopped
/// receiving clicks entirely. With a raw X grab and `owner_events=True` the server
/// delivers events to this client's windows exactly as if no grab were active — the
/// webview keeps clicking — while the pointer stays confined to the toplevel.
/// Windows/macOS use tao's grab (ClipCursor / CGAssociateMouseAndMouseCursorPosition).
#[tauri::command]
pub(crate) async fn confine_pointer(app: AppHandle, on: bool, id: Option<u64>) -> Result<(), String> {
	#[cfg(all(unix, not(target_os = "macos")))]
	{
		use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
		// Each call supersedes the previous one (a pending retry of an older `on` stops).
		static GEN: AtomicU64 = AtomicU64::new(0);
		// Whether a confine is WANTED right now. Checked on the main thread right before every
		// grab attempt, so a retry can never land after the release (a stuck pointer grab
		// outlives the session and locks the user's mouse to the window).
		static WANTED: AtomicBool = AtomicBool::new(false);
		let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
		WANTED.store(on, Ordering::SeqCst);
		if !on {
			let _ = app.run_on_main_thread(|| unsafe {
				x11_confine(None);
			});
			return Ok(());
		}
		// The grab is requested from the very click that takes control — while that button
		// is still down the pointer is actively grabbed elsewhere (AlreadyGrabbed) and the
		// confinement silently never happened. Retry until it lands (the button is released
		// within moments), giving up after ~2 s or as soon as a newer call supersedes us.
		std::thread::spawn(move || {
			for attempt in 0..40 {
				if GEN.load(Ordering::SeqCst) != gen {
					return;
				}
				let (tx, rx) = std::sync::mpsc::channel();
				let a = app.clone();
				let _ = app.run_on_main_thread(move || {
					// Re-check ON the main thread: a release queued meanwhile must win.
					if !WANTED.load(Ordering::SeqCst) || GEN.load(Ordering::SeqCst) != gen {
						let _ = tx.send(x11::xlib::GrabSuccess); // nothing to do — stop retrying
						return;
					}
					let _ = tx.send(unsafe { x11_confine(Some((&a, id))) });
				});
				match rx.recv_timeout(std::time::Duration::from_secs(1)) {
					Ok(status) if status == x11::xlib::GrabSuccess => return,
					Ok(status) if attempt == 39 => {
						tracing::warn!("confine_pointer: XGrabPointer kept failing status={status}");
					}
					_ => {}
				}
				std::thread::sleep(std::time::Duration::from_millis(50));
			}
		});
	}
	#[cfg(any(not(unix), target_os = "macos"))]
	{
		use tauri::Manager;
		// Window-level grab only here — on the window showing that session.
		let win = match id {
			Some(id) => crate::tabwin::window_for_play(&app, id),
			None => app.get_webview_window("main"),
		};
		if let Some(w) = win {
			let _ = w.set_cursor_grab(on);
		}
	}
	Ok(())
}

/// Raw X11 confine (see `confine_pointer`): `Some((app, play))` grabs the pointer confined
/// to that play's video container (the session's video area) — or, without a shown
/// container, to the main toplevel — and returns the `XGrabPointer` status; `None` ungrabs.
/// Main thread only.
#[cfg(all(unix, not(target_os = "macos")))]
unsafe fn x11_confine(target: Option<(&AppHandle, Option<u64>)>) -> i32 {
	use gtk::glib::Cast;
	use gtk::glib::translate::ToGlibPtr;
	use gtk::prelude::WidgetExt;
	use tauri::Manager;
	use x11::xlib;
	let dpy = gtk::gdk::Display::default()
		.and_then(|d| d.downcast::<gdkx11::X11Display>().ok())
		.map(|d| {
			let stash = ToGlibPtr::<*mut gdkx11::ffi::GdkX11Display>::to_glib_none(&d);
			gdkx11::ffi::gdk_x11_display_get_xdisplay(stash.0)
		});
	let Some(dpy) = dpy else { return xlib::GrabSuccess }; // not on X11 (native Wayland override)
	let Some((app, play)) = target else {
		xlib::XUngrabPointer(dpy, xlib::CurrentTime);
		xlib::XFlush(dpy);
		return xlib::GrabSuccess;
	};
	let xid = play
		.and_then(|id| crate::tabwin::window_for_play(app, id))
		.or_else(|| app.get_webview_window("main"))
		.and_then(|w| w.gtk_window().ok())
		.and_then(|gw| gw.window())
		.and_then(|gdkw| gdkw.downcast::<gdkx11::X11Window>().ok())
		.map(|x| x.xid());
	let Some(xid) = xid else { return xlib::GrabSuccess };
	let confine = play
		.and_then(crate::render::visible_container_xid)
		.map(|c| c as xlib::Window)
		.unwrap_or(xid);
	let mask = (xlib::PointerMotionMask
		| xlib::ButtonPressMask
		| xlib::ButtonReleaseMask
		| xlib::ButtonMotionMask) as u32;
	let status = xlib::XGrabPointer(
		dpy,
		xid,
		xlib::True,
		mask,
		xlib::GrabModeAsync,
		xlib::GrabModeAsync,
		confine, // confine_to: the session's video container (else the app toplevel)
		0,   // keep the current cursor
		xlib::CurrentTime,
	);
	xlib::XFlush(dpy);
	if status == xlib::GrabSuccess {
		let (mut rx, mut ry, mut cw, mut ch) = (0, 0, 0u32, 0u32);
		let (mut root, mut child) = (0, 0);
		let (mut bw, mut depth) = (0u32, 0u32);
		xlib::XGetGeometry(dpy, confine, &mut root, &mut rx, &mut ry, &mut cw, &mut ch, &mut bw, &mut depth);
		xlib::XTranslateCoordinates(dpy, confine, root, 0, 0, &mut rx, &mut ry, &mut child);
		tracing::info!(
			play = ?play,
			to_container = confine != xid,
			x = rx,
			y = ry,
			w = cw,
			h = ch,
			"confine_pointer: pointer confined"
		);
	}
	status
}
