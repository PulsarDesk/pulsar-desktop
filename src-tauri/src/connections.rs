//! The dedicated "active connections" management window — a separate, reusable
//! Tauri window (label `connections`) that lists all inbound connections and lets
//! the host disconnect them. Mirrors the Allow/Deny approval window (`auth.rs`):
//! it loads `index.html` with `window.__CONNECTIONS__=true` injected so the Svelte
//! app renders the `Connections` screen instead of the main shell.
//!
//! Focus policy is decided by the *incoming connection's mode* (set on the
//! `StreamReq`): a **Remote** connection brings the window forward (like the approval
//! popup); a **Game** connection keeps it **minimized** (taskbar only) so it neither steals
//! focus from the game running on this host for the client nor shows up in the client's
//! stream (a Desktop game stream captures the whole screen) — a host chat message doesn't
//! pop it either. The host opens it from the sidebar button (`show_connections`).
//! (Maintainer decision 2026-11-09; it used to be shown unfocused for a game session.)

use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindowBuilder};

use crate::state::{AppState, ConnMode};

const LABEL: &str = "connections";

/// The connections window has the keyboard focus (kept from its Focused events).
static FOCUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The host is looking at the chat: the connections window exists, is visible, not minimized
/// and focused. Safe from any thread.
pub(crate) fn chat_on_screen(app: &AppHandle) -> bool {
	FOCUSED.load(std::sync::atomic::Ordering::SeqCst)
		&& app
			.get_webview_window(LABEL)
			.is_some_and(|w| w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(true))
}

/// How to surface the connections window, decided by the incoming connection's mode.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Surface {
	/// Brand-new window opens MINIMIZED (taskbar only); an existing window left as-is.
	/// Used at accept time (mode unknown) and for everything a GAME session triggers.
	Background,
	/// Un-minimize + show + focus — a REMOTE first-stream, and the sidebar reveal button.
	Forward,
}

/// Open the connections window (if absent) or, when it already exists, bring it
/// forward only for [`Surface::Forward`]. [`Surface::Background`] opens a brand-new
/// window minimized and leaves an existing one untouched.
///
/// All window operations run on the main (event-loop) thread via
/// `run_on_main_thread`: this is called from a tokio worker thread (the serve loop),
/// and on Windows show/focus/close/build on a webview window only take effect on the
/// main thread (off-thread calls silently no-op).
pub(crate) fn open_or_update(app: &AppHandle, surface: Surface) {
	// Locked session: no new window (a webview build there wedges the event loop, see
	// ui_start.rs); an existing one is still updated.
	if app.get_webview_window(LABEL).is_none() && !crate::ui_start::windows_allowed() {
		return;
	}
	let handle = app.clone();
	let _ = app.run_on_main_thread(move || {
		if let Some(win) = handle.get_webview_window(LABEL) {
			match surface {
				Surface::Forward => {
					let _ = win.unminimize();
					let _ = win.show();
					let _ = win.set_focus();
				}
				Surface::Background => {}
			}
			return;
		}
		match WebviewWindowBuilder::new(&handle, LABEL, WebviewUrl::App("index.html".into()))
			.initialization_script("window.__CONNECTIONS__=true;")
			.background_color(crate::splash::window_bg(&handle))
			.title(crate::i18n::t("title.connections"))
			.inner_size(360.0, 440.0)
			.min_inner_size(300.0, 240.0)
			.resizable(true)
			// Always real (in the taskbar + alt-tab so the host can find it). Only a Forward
			// surface takes focus on build. Windows: a Background one is created hidden and then
			// shown straight into the taskbar (SW_SHOWMINNOACTIVE) — visible-then-minimize put it
			// on screen over the streamed game for a moment.
			.visible(!(cfg!(windows) && surface == Surface::Background))
			.focused(surface == Surface::Forward)
			.build()
		{
			Ok(win) => {
				// Track focus from the window's own events: is_focused() asked from another
				// thread (the chat handler runs on a tokio worker) reads Windows' per-thread
				// active window and always said "not focused" — the chat toast showed while
				// the host was typing in the chat (2026-11-15).
				win.on_window_event(|ev| match ev {
					tauri::WindowEvent::Focused(f) => FOCUSED.store(*f, std::sync::atomic::Ordering::SeqCst),
					tauri::WindowEvent::Destroyed => FOCUSED.store(false, std::sync::atomic::Ordering::SeqCst),
					_ => {}
				});
				FOCUSED.store(surface == Surface::Forward, std::sync::atomic::Ordering::SeqCst);
				match surface {
				// Remote: bring it forward, like the approval popup.
				Surface::Forward => {
					let _ = win.set_focus();
				}
				// Accept time (mode unknown) or a game session: send it to the taskbar so it
				// doesn't cover the streamed game or steal its focus.
				Surface::Background => {
					#[cfg(windows)]
					match win.hwnd() {
						Ok(hwnd) => {
							use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOWMINNOACTIVE};
							// SAFETY: the HWND of the window just built, on its own (main) thread.
							unsafe { ShowWindow(hwnd.0 as _, SW_SHOWMINNOACTIVE) };
						}
						Err(_) => {
							let _ = win.minimize();
							let _ = win.show();
						}
					}
					#[cfg(not(windows))]
					let _ = win.minimize();
				}
				}
			}
			Err(e) => tracing::warn!(%e, "connections window failed to open"),
		}
	});
}

/// A chat line arrived while the chat is not on screen: make sure the window exists (a new one
/// opens minimized, never over what the host is doing) and flash its taskbar button until the
/// host looks at it. The toast (toast::chat_received) says who wrote what.
pub(crate) fn notify_chat(app: &AppHandle) {
	open_or_update(app, Surface::Background);
	let handle = app.clone();
	// Queued after the build above (same main-thread queue), so the window exists by now.
	let _ = app.run_on_main_thread(move || {
		if let Some(win) = handle.get_webview_window(LABEL) {
			if !FOCUSED.load(std::sync::atomic::Ordering::SeqCst) {
				let _ = win.request_user_attention(Some(tauri::UserAttentionType::Informational));
			}
		}
	});
}

/// The chat to open when the window (re)appears: the toast's sender, until the window takes it.
static PENDING_CHAT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// A chat toast was clicked: bring the window forward on `peer`'s chat. A window that is not
/// listening yet (just built) takes it with [`take_pending_chat`] on mount.
pub(crate) fn open_chat(app: &AppHandle, peer: Option<String>) {
	*PENDING_CHAT.lock().unwrap() = peer.clone();
	open_or_update(app, Surface::Forward);
	if let Some(p) = peer {
		use tauri::Emitter;
		let _ = app.emit_to(LABEL, "open-chat", p);
	}
}

/// The connections window asks which chat to open (see [`open_chat`]); taken once.
#[tauri::command]
pub(crate) fn take_pending_chat() -> Option<String> {
	PENDING_CHAT.lock().unwrap().take()
}

/// Close the connections window if it exists (called when the last connection ends).
/// Runs on the main thread (see `open_or_update`).
pub(crate) fn close(app: &AppHandle) {
	let handle = app.clone();
	let _ = app.run_on_main_thread(move || {
		if let Some(win) = handle.get_webview_window(LABEL) {
			let _ = win.close();
		}
	});
}

/// One row of the connections window's list — ONE per live SESSION (not per device).
/// A single client device with two concurrent sessions (couch co-op / split panes)
/// produces two rows that share `peer` but differ by `sid`.
#[derive(serde::Serialize)]
pub(crate) struct ConnRow {
	/// This session's id — the key the kick / view-only actions pass back so they
	/// target exactly this session, not a sibling pane from the same device.
	pub(crate) sid: u64,
	/// The connected device's grouping key (relay id or ip:port). Shared across a
	/// device's concurrent sessions, so the UI can group rows by device.
	pub(crate) peer: String,
	pub(crate) since_ms: u64,
	pub(crate) mode: ConnMode,
	pub(crate) view_only: bool,
	/// Pushed identity decorations (`DataMsg::PeerName`/`Avatar`), when the client
	/// sent them — so a window opened AFTER the push still shows who connected.
	pub(crate) name: Option<String>,
	pub(crate) avatar: Option<String>,
	/// The client's own relay device ID (`DataMsg::PeerId`), when pushed — shown
	/// instead of the `peer` ip:port on direct/same-LAN connects.
	pub(crate) client_id: Option<String>,
}

/// The connections window's initial snapshot (it then stays live via `session` events).
/// `active` is keyed by sid now, so this yields one row PER SESSION; identity
/// decorations (`peer_meta`/`peer_ids`) are per-device, looked up by each row's `peer`.
#[tauri::command]
pub(crate) async fn list_connections(state: State<'_, AppState>) -> Result<Vec<ConnRow>, String> {
	let meta = state.peer_meta.lock().unwrap().clone();
	let ids = state.peer_ids.lock().unwrap().clone();
	let g = state.active.lock().unwrap();
	Ok(g.iter()
		.map(|(sid, ci)| {
			let (name, avatar) = meta.get(&ci.peer).cloned().unwrap_or((None, None));
			ConnRow {
				sid: *sid,
				peer: ci.peer.clone(),
				since_ms: ci.since_ms,
				mode: ci.mode,
				view_only: ci.view_only,
				name,
				avatar,
				client_id: ids.get(&ci.peer).cloned(),
			}
		})
		.collect())
}

/// "Sadece izleme" toggle: revoke/restore a connected SESSION's CONTROL — the serve
/// loop's input handler drops its events while set, and files, clipboard and launch are
/// refused (`state::has_control`); the stream keeps running. Keyed by
/// the row's `sid` so one pane of a same-host co-op pair can be view-only-d alone. A PAIRED
/// device is blocked as a whole, and stays so until allowed again (`pairing::set_block`);
/// one that pairs while blocked takes the block along.
#[tauri::command]
pub(crate) async fn set_view_only(
	app: AppHandle,
	state: State<'_, AppState>,
	sid: u64,
	on: bool,
) -> Result<(), String> {
	let one = || {
		if let Some(ci) = state.active.lock().unwrap().get_mut(&sid) {
			(ci.view_only, ci.blocked) = (on, on);
			// A follow-up session of this device starts the same way.
			if let Some(k) = &ci.peer_key {
				crate::auth::preauth::set_view_only(k, on);
			}
		}
	};
	match crate::state::peer_key(&state.active, sid) {
		Some(k) => crate::pairing::set_block(&app, &k, on, one).map(|_| ()),
		None => {
			one();
			Ok(())
		}
	}
}

/// Sidebar "Connections" button → reveal/focus the (possibly hidden) window.
#[tauri::command]
pub(crate) async fn show_connections(app: AppHandle) -> Result<(), String> {
	open_or_update(&app, Surface::Forward);
	Ok(())
}
