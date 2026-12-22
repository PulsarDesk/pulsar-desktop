//! Pulsar's own toast notices (not the OS notification centre): a small borderless,
//! always-on-top window in the bottom-right corner of the primary monitor's work area that
//! stacks short notices — today "a file arrived" (the peer sent one over the session). The
//! window (label `toast`) loads `index.html` with `window.__TOAST__` set, so the Svelte app
//! renders only the toast stack; it is sized to its content, created WITHOUT activation (it
//! never steals focus from the game / remote session) and closed when the last notice expires.
//! Clicking a file notice opens its folder with the file selected.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

const LABEL: &str = "toast";
/// Logical size of one notice + the window chrome around the stack (must match
/// ToastWindow.svelte's layout: 64 px cards, 8 px gaps, 10 px padding).
const WIDTH: f64 = 340.0;
const ITEM_H: f64 = 64.0;
const GAP: f64 = 8.0;
const PAD: f64 = 10.0;
/// Distance from the work-area corner (logical px).
const MARGIN: f64 = 6.0;
/// Older notices make room for new ones beyond this many.
const MAX_VISIBLE: usize = 4;
const LIFETIME: Duration = Duration::from_secs(7);

/// One notice. `kind` picks the title/icon in the UI: `file-in` (a file arrived), `kbd-perm`
/// (macOS: the input capture needs the Accessibility permission), `pad-off` (a client
/// controller got no virtual pad here — `name` holds the cause), `input-off` (the client's
/// mouse / keyboard cannot reach this host — `name` holds the cause, a click fixes what can be
/// fixed: input_notice::fix), `input-on` (that fix worked), `guess-2fa` (`name` = how many wrong
/// codes; stays until closed); the file manager has no remote delete/rename yet, so
/// `file-del` / `file-mod` are reserved. `file-out`: a copy to the other side is through;
/// `file-stop`: one stopped (`note` = why); `file-ask`: one waits for an answer, because its folder
/// exists at the target (stays until that is given, the Files window opens, or the session ends).
#[derive(Clone, Serialize)]
pub(crate) struct Toast {
	id: u64,
	kind: &'static str,
	/// File name as saved (dedup suffix included).
	name: String,
	/// Who did it (the peer's display name or id), empty when unknown.
	peer: String,
	/// Full path, for "open the folder with the file selected".
	path: Option<String>,
	/// `chat-in`: the sender's peer key, so a click opens that client's chat.
	#[serde(skip)]
	chat_peer: Option<String>,
	/// `input-off`: the cause, for the click's fix.
	#[serde(skip)]
	input: Option<pulsar_core::input::InputFailure>,
	/// `call-in` / `call-out` / `call-on`: the call it shows (its buttons act on it). Such a
	/// card stays until the call layer removes it (no lifetime, never pushed out).
	#[serde(skip)]
	call: Option<crate::call::CallKey>,
	/// Call cards: wall-clock ms the phase began (the talk timer).
	since: u64,
	/// File notices: why a copy stopped (an id of `pulsar_core::transfer::Reason`), `left_out`
	/// when some of its files were, or empty.
	note: String,
	/// `file-out` / `file-stop` / `file-ask` on a client: the play whose Files window a click opens.
	#[serde(skip)]
	play: Option<u64>,
}

static TOASTS: Mutex<Vec<Toast>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(1);

/// Files from `peer` were saved; `path` is the (first) file or folder. `note`: see [`Toast`].
pub(crate) fn file_received(app: &AppHandle, peer: &str, name: &str, path: &Path, note: &str) {
	file_notice(app, "file-in", name, peer, note, Some(path), None);
}

/// A copy to the other side is through (`file-out`), or one stopped (`file-stop`). `play`: the
/// client session it belongs to.
pub(crate) fn file_note(app: &AppHandle, kind: &'static str, name: &str, peer: &str, note: &str, play: Option<u64>) {
	file_notice(app, kind, name, peer, note, None, play);
}

/// A folder that is copied exists at the target, and the Files window of `play`, which asks what to
/// do, is not on screen. One notice for all that this session asks.
pub(crate) fn file_question(app: &AppHandle, name: &str, peer: &str, play: u64) {
	let same = |t: &Toast| asks(t, play) && t.name == name && t.peer == peer;
	if TOASTS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(same) {
		return;
	}
	retain(|t| !asks(t, play));
	insert(app, Toast {
		id: 0,
		kind: "file-ask",
		name: name.into(),
		peer: peer.into(),
		path: None,
		chat_peer: None,
		input: None,
		call: None,
		since: 0,
		note: String::new(),
		play: Some(play),
	});
}

/// Nothing of `play` waits for an answer any more, or its Files window shows the question.
pub(crate) fn question_over(app: &AppHandle, play: u64) {
	if retain(|t| !asks(t, play)) {
		sync(app);
	}
}

/// The host of `play` said its name: its question carries it, and so does the window a click opens.
pub(crate) fn question_from(app: &AppHandle, play: u64, peer: &str) {
	let changed = {
		let mut g = TOASTS.lock().unwrap_or_else(|e| e.into_inner());
		name_question(&mut g, play, peer)
	};
	if changed {
		sync(app);
	}
}

fn name_question(list: &mut [Toast], play: u64, peer: &str) -> bool {
	let mut changed = false;
	for t in list.iter_mut().filter(|t| asks(t, play) && t.peer != peer) {
		t.peer = peer.into();
		changed = true;
	}
	changed
}

fn asks(t: &Toast, play: u64) -> bool {
	t.kind == "file-ask" && t.play == Some(play)
}

/// Were some taken out?
fn retain(keep: impl Fn(&Toast) -> bool) -> bool {
	let mut g = TOASTS.lock().unwrap_or_else(|e| e.into_inner());
	let before = g.len();
	g.retain(keep);
	g.len() != before
}

fn file_notice(
	app: &AppHandle,
	kind: &'static str,
	name: &str,
	peer: &str,
	note: &str,
	path: Option<&Path>,
	play: Option<u64>,
) {
	let id = insert(
		app,
		Toast {
			id: 0,
			kind,
			name: name.into(),
			peer: peer.into(),
			path: path.map(|p| p.to_string_lossy().into_owned()),
			chat_peer: None,
			input: None,
			call: None,
			since: 0,
			note: note.into(),
			play,
		},
	);
	expire(app, id);
}

/// macOS: the input capture needs the Accessibility permission (`kbdhook/mac.rs`). Clicking the
/// notice opens System Settings at the right pane (`toast_open`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn kbd_permission(app: &AppHandle) {
	push(app, "kbd-perm", String::new(), String::new(), None);
}

/// A chat line from a connected client while the chat is not on screen here. `peer` = the
/// client's peer key, `from` = its name (its id when it sent none); clicking the notice opens
/// that client's chat.
pub(crate) fn chat_received(app: &AppHandle, peer: &str, from: &str, text: &str) {
	push_with(app, "chat-in", chat_preview(text), from.to_string(), None, Some(peer.to_string()));
}

/// The message as one short line for the notice (the full text is in the chat).
fn chat_preview(text: &str) -> String {
	let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
	if one_line.chars().count() <= 140 {
		one_line
	} else {
		one_line.chars().take(139).chain(std::iter::once('…')).collect()
	}
}

/// A remote-desktop session started while the Connections window stays in the taskbar
/// (issue #31); `name` = the client's name or id (empty = unknown). Clicking the notice
/// brings the Connections window forward.
pub(crate) fn connected(app: &AppHandle, name: &str) {
	push(app, "connected", String::new(), name.to_string(), None);
}

/// A client connected without the post-quantum upgrade (an older Pulsar); `text` says so.
pub(crate) fn not_pq(app: &AppHandle, text: String) {
	push(app, "pq-off", text, String::new(), None);
}

/// Somebody is guessing 2FA codes (`wrong` in the last day). Nobody may be at this machine, so
/// the notice stays until it is closed; a new one replaces the old (the caller limits how often).
pub(crate) fn guessing(app: &AppHandle, wrong: usize) {
	TOASTS.lock().unwrap_or_else(|e| e.into_inner()).retain(|t| t.kind != "guess-2fa");
	let id = insert(app, Toast {
		id: 0,
		kind: "guess-2fa",
		name: wrong.to_string(),
		peer: String::new(),
		path: None,
		chat_peer: None,
		input: None,
		call: None,
		since: 0,
		note: String::new(),
		play: None,
	});
	// Inside a locked session no window opens: show it once the host user is back.
	let app = app.clone();
	tauri::async_runtime::spawn(async move {
		while listed(id) && !crate::ui_start::headless() {
			if app.get_webview_window(LABEL).is_some() {
				return;
			}
			if crate::ui_start::windows_allowed() {
				sync(&app);
			}
			tokio::time::sleep(Duration::from_secs(5)).await;
		}
	});
}

fn listed(id: u64) -> bool {
	TOASTS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|t| t.id == id)
}

/// A connected client's controller could not get a virtual pad on this host; `text` is the
/// localized cause (crate::pad_notice::host_text).
pub(crate) fn pad_unavailable(app: &AppHandle, text: String) {
	push(app, "pad-off", text, String::new(), None);
}

/// The client's mouse / keyboard cannot reach this host (`f`); `text` is the localized cause
/// (crate::input_notice::host_text). A click runs crate::input_notice::fix.
pub(crate) fn input_unavailable(app: &AppHandle, f: pulsar_core::input::InputFailure, text: String) {
	push_full(app, "input-off", text, String::new(), None, None, Some(f));
}

/// A remote-input note without a fix behind its click: `input-on` (the fix worked) or an
/// `input-off` that nothing here can fix (e.g. the uinput rule is there but no local seat).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn input_note(app: &AppHandle, ok: bool, text: String) {
	push(app, if ok { "input-on" } else { "input-off" }, text, String::new(), None);
}

/// A call card (`call-in` / `call-out` / `call-on`) for `key`, with `peer` the other side's
/// name. Stays until [`remove`]; returns its id.
pub(crate) fn call_card(app: &AppHandle, kind: &'static str, peer: &str, key: crate::call::CallKey, since: u64) -> u64 {
	insert(app, Toast {
		id: 0,
		kind,
		name: String::new(),
		peer: peer.to_string(),
		path: None,
		chat_peer: None,
		input: None,
		call: Some(key),
		since,
		note: String::new(),
		play: None,
	})
}

/// A call that ended on the other side: `call-missed`, `call-declined`, `call-noanswer`,
/// `call-ended`.
pub(crate) fn call_notice(app: &AppHandle, kind: &'static str, peer: &str) {
	push(app, kind, String::new(), peer.to_string(), None);
}

/// Take a notice down (a call card when its call moves on).
pub(crate) fn remove(app: &AppHandle, id: u64) {
	dismiss(app, id);
}

fn push(app: &AppHandle, kind: &'static str, name: String, peer: String, path: Option<PathBuf>) {
	push_with(app, kind, name, peer, path, None);
}

fn push_with(
	app: &AppHandle,
	kind: &'static str,
	name: String,
	peer: String,
	path: Option<PathBuf>,
	chat_peer: Option<String>,
) {
	push_full(app, kind, name, peer, path, chat_peer, None);
}

fn push_full(
	app: &AppHandle,
	kind: &'static str,
	name: String,
	peer: String,
	path: Option<PathBuf>,
	chat_peer: Option<String>,
	input: Option<pulsar_core::input::InputFailure>,
) {
	let id = insert(
		app,
		Toast {
			id: 0,
			kind,
			name,
			peer,
			path: path.map(|p| p.to_string_lossy().into_owned()),
			chat_peer,
			input,
			call: None,
			since: 0,
			note: String::new(),
			play: None,
		},
	);
	expire(app, id);
}

fn expire(app: &AppHandle, id: u64) {
	let app = app.clone();
	tauri::async_runtime::spawn(async move {
		tokio::time::sleep(LIFETIME).await;
		dismiss(&app, id);
	});
}

/// Add `t` (its id assigned here) and show the stack. Past [`MAX_VISIBLE`], the oldest
/// ordinary notices make room; call cards, the guessing notice and questions are never pushed out.
fn insert(app: &AppHandle, mut t: Toast) -> u64 {
	let id = NEXT.fetch_add(1, Ordering::Relaxed);
	t.id = id;
	{
		let mut g = TOASTS.lock().unwrap_or_else(|e| e.into_inner());
		g.push(t);
		make_room(&mut g);
	}
	sync(app);
	id
}

fn make_room(g: &mut Vec<Toast>) {
	while g.len() > MAX_VISIBLE {
		match g.iter().position(|t| t.call.is_none() && t.kind != "guess-2fa" && t.kind != "file-ask") {
			Some(i) => {
				g.remove(i);
			}
			None => break,
		}
	}
}

fn dismiss(app: &AppHandle, id: u64) {
	if retain(|t| t.id != id) {
		sync(app);
	}
}

/// Make the window match the list: create it (unactivated) for the first notice, resize +
/// re-anchor it to the corner as the stack grows/shrinks, close it when empty. Window
/// operations run on the main thread (off-thread ones silently no-op on Windows).
fn sync(app: &AppHandle) {
	let list = TOASTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
	let handle = app.clone();
	let _ = app.run_on_main_thread(move || {
		let existing = handle.get_webview_window(LABEL);
		if list.is_empty() {
			if let Some(w) = existing {
				let _ = w.close();
			}
			return;
		}
		let n = list.len() as f64;
		let (w, h) = (WIDTH + 2.0 * PAD, n * ITEM_H + (n - 1.0) * GAP + 2.0 * PAD);
		// Bottom-right of the primary monitor's work area (above the taskbar), in logical px.
		let (x, y) = match handle.primary_monitor().ok().flatten() {
			Some(m) => {
				let s = m.scale_factor();
				let wa = m.work_area();
				let right = (wa.position.x as f64 + wa.size.width as f64) / s;
				let bottom = (wa.position.y as f64 + wa.size.height as f64) / s;
				(right - w - MARGIN, bottom - h - MARGIN)
			}
			None => (100.0, 100.0),
		};
		match existing {
			Some(win) => {
				let _ = win.set_size(tauri::LogicalSize::new(w, h));
				let _ = win.set_position(tauri::LogicalPosition::new(x, y));
				let _ = win.set_always_on_top(true);
				let _ = handle.emit_to(LABEL, "toasts", &list);
			}
			// Locked session: no new toast window (ui_start.rs).
			None if !crate::ui_start::windows_allowed() => {}
			None => {
				let init = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
				let built = WebviewWindowBuilder::new(&handle, LABEL, WebviewUrl::App("index.html".into()))
					.initialization_script(format!("window.__TOAST__={init};"))
					.title("Pulsar")
					.inner_size(w, h)
					.position(x, y)
					.resizable(false)
					.decorations(false)
					.shadow(false)
					.transparent(true)
					.background_color(tauri::window::Color(0, 0, 0, 0))
					.always_on_top(true)
					.skip_taskbar(true)
					// Shown without activation: a notice must never steal the keyboard from the
					// game / remote session the user is in.
					.focused(false)
					.visible(true)
					.build();
				if let Err(e) = built {
					tracing::warn!(%e, "toast window failed to open");
				}
			}
		}
	});
}

/// The current notices (the toast window reads them on mount, then follows `toasts`).
#[tauri::command]
pub(crate) fn toast_list() -> Vec<Toast> {
	TOASTS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Dismiss a notice (its × or after a click).
#[tauri::command]
pub(crate) fn toast_close(app: AppHandle, id: u64) {
	dismiss(&app, id);
}

/// A click on a notice: a file notice opens its folder with the file selected, the
/// permission notice the permission's settings; any notice is then dismissed.
#[tauri::command]
pub(crate) fn toast_open(app: AppHandle, id: u64) {
	let found = TOASTS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|t| t.id == id).cloned();
	let Some(Toast { kind, path, chat_peer, input, call, play, peer, .. }) = found else { return };
	// A call card acts through its buttons only (toast_call); a click elsewhere keeps it.
	if call.is_some() {
		return;
	}
	if kind == "kbd-perm" {
		crate::kbdhook::request_permission();
	}
	if let Some(f) = input {
		crate::input_notice::fix(&app, f);
	}
	if kind == "chat-in" {
		crate::connections::open_chat(&app, chat_peer);
	}
	if let Some(play) = play {
		tauri::async_runtime::spawn(crate::files_window::open_files_window(app.clone(), play, peer));
	}
	if kind == "connected" || (kind == "file-stop" && play.is_none()) {
		crate::connections::open_or_update(&app, crate::connections::Surface::Forward);
	}
	if let Some(p) = path {
		reveal_in_folder(Path::new(&p));
	}
	dismiss(&app, id);
}

/// A call card's button: `accept`, `decline` or `hangup` on the call it shows.
#[tauri::command]
pub(crate) fn toast_call(app: AppHandle, id: u64, action: String) {
	let key = TOASTS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.iter()
		.find(|t| t.id == id)
		.and_then(|t| t.call);
	if let Some(key) = key {
		crate::call::action(&app, key, &action);
	}
}

/// Open the platform file manager on `path`'s folder with `path` selected (Explorer
/// `/select,`, Finder `open -R`, the freedesktop FileManager1 `ShowItems` call — with a
/// plain "open the folder" fallback where that isn't available).
pub(crate) fn reveal_in_folder(path: &Path) {
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		// Explorer parses `/select,"<path>"` itself; let Rust's own quoting stay out of it.
		let mut cmd = std::process::Command::new("explorer");
		cmd.raw_arg(format!("/select,\"{}\"", crate::files::for_explorer(path)));
		let _ = cmd.spawn();
	}
	#[cfg(target_os = "macos")]
	{
		let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
	}
	// On its own thread: starting a file manager over D-Bus takes seconds, and a command runs on
	// the window's thread.
	#[cfg(all(unix, not(target_os = "macos")))]
	{
		let path = path.to_path_buf();
		std::thread::spawn(move || show_items(&path));
	}
}

#[cfg(all(unix, not(target_os = "macos")))]
fn show_items(path: &Path) {
	let shown = std::process::Command::new("gdbus")
		.args([
			"call",
			"--session",
			"--timeout",
			"8",
			"--dest",
			"org.freedesktop.FileManager1",
			"--object-path",
			"/org/freedesktop/FileManager1",
			"--method",
			"org.freedesktop.FileManager1.ShowItems",
		])
		.arg(format!("['{}']", file_uri(path)))
		.arg("")
		.status()
		.map(|s| s.success())
		.unwrap_or(false);
	if shown {
		return;
	}
	if let Some(dir) = path.parent() {
		let mut c = std::process::Command::new("xdg-open");
		c.arg(dir);
		// A file manager must not keep a session boost (pulsar-prio).
		pulsar_prio::unboost_command(&mut c);
		let _ = c.status();
	}
}

/// `file://` URI with every byte outside the unreserved set percent-encoded.
#[cfg(all(unix, not(target_os = "macos")))]
fn file_uri(path: &Path) -> String {
	use std::os::unix::ffi::OsStrExt;
	let mut s = String::from("file://");
	for &b in path.as_os_str().as_bytes() {
		if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
			s.push(b as char);
		} else {
			s.push_str(&format!("%{b:02X}"));
		}
	}
	s
}

#[cfg(test)]
mod tests {
	use super::{asks, chat_preview, make_room, name_question, Toast, MAX_VISIBLE};

	fn toast(id: u64, kind: &'static str) -> Toast {
		Toast {
			id,
			kind,
			name: String::new(),
			peer: String::new(),
			path: None,
			chat_peer: None,
			input: None,
			call: None,
			since: 0,
			note: String::new(),
			play: None,
		}
	}

	/// Whoever guesses the codes must not be able to push the notice about it off the screen.
	#[test]
	fn other_notices_do_not_push_the_guessing_notice_out() {
		let mut list = vec![toast(1, "guess-2fa")];
		for id in 2..20 {
			list.push(toast(id, "chat-in"));
			make_room(&mut list);
		}
		assert_eq!(list.iter().map(|t| t.id).collect::<Vec<_>>(), [1, 17, 18, 19]);
		assert_eq!(list.len(), MAX_VISIBLE);
	}

	#[test]
	fn a_question_stays_until_it_is_answered() {
		let mut list = vec![Toast { play: Some(4), ..toast(1, "file-ask") }];
		for id in 2..20 {
			list.push(toast(id, "file-in"));
			make_room(&mut list);
		}
		assert_eq!(list[0].id, 1);
		assert!(asks(&list[0], 4) && !asks(&list[0], 5));
		assert!(!asks(&Toast { play: Some(4), ..toast(2, "file-stop") }, 4));
	}

	#[test]
	fn a_question_gets_the_name_the_host_says_later() {
		let ask = |id, play| Toast { play: Some(play), ..toast(id, "file-ask") };
		let mut list = vec![ask(1, 4), ask(2, 5), Toast { play: Some(4), ..toast(3, "file-stop") }];
		assert!(name_question(&mut list, 4, "Salon PC"));
		assert_eq!(list.iter().map(|t| t.peer.as_str()).collect::<Vec<_>>(), ["Salon PC", "", ""]);
		assert!(!name_question(&mut list, 4, "Salon PC"), "nothing new to show");
	}

	#[test]
	fn a_chat_line_becomes_one_short_line() {
		assert_eq!(chat_preview("merhaba\n  nasılsın"), "merhaba nasılsın");
		let long = "a".repeat(300);
		let p = chat_preview(&long);
		assert_eq!(p.chars().count(), 140);
		assert!(p.ends_with('…'));
	}
}
