//! Copying files and folders over a session (`pulsar_core::transfer`): which folders a peer may
//! use, the list both windows show, the notices, and the commands behind the buttons.
//!
//! Every live session has one engine ([`Up`]). The client starts all copies, in both directions;
//! the host only allows and answers. What is needed to go on after a restart is kept per OS user,
//! apart for the two roles: as a host this device must not go on with what it started as a client
//! of the same peer. Details: `docs/agents/file-transfer.md`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use pulsar_core::transfer::{self, Config, Peer, Reason, Source, State, Status, Transfers};
use pulsar_core::Session;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::fs_browse;

/// The role this device has in the session a copy belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Side {
	/// We are the client; the session id is the play id.
	Play,
	/// We are the host; the session id is the `sid` of the Connections window.
	Host,
}

/// Unfinished copies nobody went on with are forgotten after this long.
const KEPT: Duration = Duration::from_secs(14 * 24 * 3600);
/// Rows kept in the list; the oldest finished ones go first.
const ROWS: usize = 100;
/// A copy that took longer than this gets a notice although the Files window is open.
const LONG: Duration = Duration::from_secs(10);

struct Engine {
	side: Side,
	session: u64,
	/// The peer's public key, hex.
	peer: String,
	/// Host: the client's label in the events (`SessionEvent::peer`).
	label: String,
	/// What it is called here.
	name: String,
	t: Transfers,
}

struct Item {
	side: Side,
	/// The session that spoke about it last.
	session: u64,
	status: Status,
	since: Instant,
}

#[derive(Default)]
struct Hub {
	engines: Vec<Engine>,
	items: Vec<Item>,
	/// Fetched folders, by transfer id.
	folders: HashSet<String>,
	/// Sent with a filter: the core keeps no such copy, so it ends with its session.
	passing: HashSet<String>,
}

static HUB: LazyLock<Mutex<Hub>> = LazyLock::new(Default::default);

fn hub() -> std::sync::MutexGuard<'static, Hub> {
	HUB.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a report from an engine changed.
struct Change {
	before: Option<State>,
	status: Status,
	peer_name: String,
	label: String,
	/// The live sessions with this peer: whose windows show it.
	sessions: Vec<u64>,
	/// It lost its session, and this engine has another one with the same peer.
	go_on: Option<Transfers>,
	since: Instant,
}

fn over(s: State) -> bool {
	matches!(s, State::Done | State::Failed(_))
}

impl Hub {
	fn engine(&self, side: Side, session: u64) -> Option<&Engine> {
		self.engines.iter().find(|e| e.side == side && e.session == session)
	}

	fn sessions(&self, side: Side, peer: &str) -> Vec<u64> {
		self.engines.iter().filter(|e| e.side == side && e.peer == peer).map(|e| e.session).collect()
	}

	/// Take in a report. `None`: it says nothing new.
	fn update(&mut self, side: Side, session: u64, mut s: Status) -> Option<Change> {
		if s.state == State::Failed(Reason::NotFound)
			&& self.folders.contains(&s.id)
			&& self.engine(side, session).is_some_and(|e| e.t.peer() == Peer::Old)
		{
			// An old host answers a folder like a missing file.
			s.state = State::Failed(Reason::PeerTooOld);
		}
		if s.state == State::Paused(Reason::Disconnected) && self.passing.contains(&s.id) {
			s.state = State::Failed(Reason::Incomplete);
		}
		let lost = s.state == State::Paused(Reason::Disconnected);
		let at = self.items.iter().position(|i| i.side == side && i.status.id == s.id && i.status.peer == s.peer);
		let mut before = None;
		let since = match at {
			Some(at) => {
				// Two windows on one host: the copy already runs in the other session.
				let elsewhere = self.items[at].session;
				if lost && elsewhere != session && self.engine(side, elsewhere).is_some() {
					return None;
				}
				let old = &mut self.items[at];
				before = Some(old.status.state);
				// Reports from outside a running copy carry no numbers: keep the last ones.
				if s.state != State::Running && s.bytes_total.is_none() && s.bytes == 0 {
					let state = s.state;
					s = Status { state, bytes_per_s: 0, current: String::new(), ..old.status.clone() };
				}
				(old.session, old.status) = (session, s.clone());
				old.since
			}
			None => {
				let since = Instant::now();
				self.items.push(Item { side, session, status: s.clone(), since });
				if self.items.len() > ROWS {
					if let Some(i) = self.items.iter().position(|i| over(i.status.state)) {
						self.items.remove(i);
					}
				}
				since
			}
		};
		if over(s.state) {
			self.folders.remove(&s.id);
			self.passing.remove(&s.id);
		}
		// The client started it, so only the client goes on with it.
		let go_on = (lost && side == Side::Play)
			.then(|| self.engines.iter().find(|e| e.side == side && e.peer == s.peer && e.session != session))
			.flatten()
			.map(|e| e.t.clone());
		Some(Change {
			before,
			peer_name: self.engine(side, session).map(|e| e.name.clone()).unwrap_or_default(),
			label: self.engine(side, session).map(|e| e.label.clone()).unwrap_or_default(),
			sessions: self.sessions(side, &s.peer),
			go_on,
			since,
			status: s,
		})
	}
}

/// A row as the windows get it.
#[derive(Clone, Serialize)]
pub(crate) struct View {
	#[serde(flatten)]
	status: Status,
	/// `saved_as` as text: a path need not be UTF-8.
	path: Option<String>,
}

impl From<Status> for View {
	fn from(mut status: Status) -> Self {
		let path = status.saved_as.take().map(|p| p.to_string_lossy().into_owned());
		Self { status, path }
	}
}

/// The `transfer` event.
#[derive(Clone, Serialize)]
struct Told {
	side: Side,
	sessions: Vec<u64>,
	item: View,
}

/// An engine reports.
fn told(app: &AppHandle, side: Side, session: u64, s: Status) {
	let Some(c) = hub().update(side, session, s) else { return };
	if let Some(t) = &c.go_on {
		tracing::info!(id = %c.status.id, "transfer: going on in another session with this device");
		t.resume(&c.status.id);
	}
	let _ = app.emit("transfer", Told { side, sessions: c.sessions.clone(), item: c.status.clone().into() });
	if c.before != Some(c.status.state) {
		tracing::info!(id = %c.status.id, state = ?c.status.state, outgoing = c.status.outgoing, files = c.status.files, bytes = c.status.bytes, "transfer");
		notify(app, side, session, &c);
	}
}

/// The state of a copy changed: tell the user where the list may not be on screen.
fn notify(app: &AppHandle, side: Side, session: u64, c: &Change) {
	let s = &c.status;
	let files = (side == Side::Play).then_some(session);
	let left_out = if s.problem_count > 0 { "left_out" } else { "" };
	match s.state {
		State::Done if !s.outgoing => {
			let Some(path) = &s.saved_as else { return };
			// One file or folder is called what it is called here now.
			let one = s.files_total == Some(1) || path.is_dir();
			let name = match path.file_name() {
				Some(n) if one => n.to_string_lossy().into_owned(),
				_ => s.name.clone(),
			};
			crate::toast::file_received(app, &c.peer_name, &name, path, left_out);
			if side == Side::Host {
				received(app, session, &c.label, &name, s.bytes, path.parent());
			}
		}
		State::Done if side == Side::Play => {
			if c.since.elapsed() > LONG || !crate::files_window::is_open(app, session) || !left_out.is_empty() {
				crate::toast::file_note(app, "file-out", &s.name, &c.peer_name, left_out, files);
			}
		}
		State::Paused(Reason::Paused | Reason::Disconnected) | State::Failed(Reason::Cancelled) => {}
		State::Paused(why) | State::Failed(why) => {
			let failed = over(s.state) && !s.outgoing && side == Side::Host;
			if side == Side::Play || matches!(why, Reason::NoSpace | Reason::DiskError) {
				crate::toast::file_note(app, "file-stop", &s.name, &c.peer_name, &reason_id(why), files);
			}
			if failed {
				let _ = app.emit(
					"file-recv",
					crate::events::FilePayload {
						peer: c.label.clone(),
						name: s.name.clone(),
						ok: false,
						folder: String::new(),
					},
				);
			}
		}
		_ => {}
	}
}

fn reason_id(r: Reason) -> String {
	serde_json::to_value(r).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

/// Host: a client's files are here. The main window's notice and the activity list.
fn received(app: &AppHandle, sid: u64, peer: &str, name: &str, bytes: u64, folder: Option<&Path>) {
	let _ = app.emit(
		"file-recv",
		crate::events::FilePayload {
			peer: peer.into(),
			name: name.into(),
			ok: true,
			folder: folder.map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(),
		},
	);
	let _ = app.emit(
		"session",
		crate::events::SessionEvent {
			kind: "file".into(),
			peer: peer.into(),
			sid,
			detail: format!("{name} · {bytes} B"),
		},
	);
}

// ---------------------------------------------------------------------------
// The engines
// ---------------------------------------------------------------------------

/// Where unfinished copies of this role are kept. Always per OS user, also in shared mode: they
/// name this user's files.
fn state_dir(app: &AppHandle, side: Side) -> PathBuf {
	let base = match crate::seat::data_dir() {
		Some(d) => d,
		None => app.path().app_local_data_dir().unwrap_or_else(|_| crate::util::data_dir(app)),
	};
	base.join("transfers").join(match side {
		Side::Play => "client",
		Side::Host => "host",
	})
}

/// At app start: forget what was left too long ago.
pub(crate) fn sweep(app: &AppHandle) {
	let dirs = [state_dir(app, Side::Play), state_dir(app, Side::Host)];
	std::thread::spawn(move || dirs.iter().for_each(|d| transfer::sweep(d, KEPT)));
}

/// The engine of one live session; dropped with it.
pub(crate) struct Up {
	side: Side,
	session: u64,
	pub(crate) t: Transfers,
}

impl Drop for Up {
	fn drop(&mut self) {
		hub().engines.retain(|e| !(e.side == self.side && e.session == self.session));
	}
}

async fn start(app: &AppHandle, side: Side, session: u64, sess: &Session, label: String, mut config: Config) -> Up {
	let peer = sess.peer_pubkey().await.map(|k| crate::pairing::key_hex(&k)).unwrap_or_default();
	let dir = config.state_dir.clone();
	config.on_status = Arc::new({
		let app = app.clone();
		move |s| told(&app, side, session, s)
	});
	let t = Transfers::start(sess, config).await;
	hub().engines.push(Engine { side, session, peer: peer.clone(), name: label.clone(), label, t: t.clone() });
	// The engine goes on with the rest by itself and says so. A host's half only moves when the
	// client goes on with it, but it can be given up here.
	for s in transfer::stored(&dir) {
		if s.peer == peer && (s.paused || side == Side::Host) {
			show_stored(app, side, session, s);
		}
	}
	Up { side, session, t }
}

fn show_stored(app: &AppHandle, side: Side, session: u64, s: transfer::Stored) {
	let mut g = hub();
	if g.items.iter().any(|i| i.side == side && i.status.id == s.id && i.status.peer == s.peer) {
		return;
	}
	let c = g.update(side, session, waiting_status(s));
	drop(g);
	if let Some(c) = c {
		let _ = app.emit("transfer", Told { side, sessions: c.sessions, item: c.status.into() });
	}
}

fn waiting_status(s: transfer::Stored) -> Status {
	Status {
		id: s.id,
		peer: s.peer,
		outgoing: s.outgoing,
		name: s.name,
		state: State::Paused(if s.paused { Reason::Paused } else { Reason::Disconnected }),
		files: 0,
		bytes: 0,
		files_total: None,
		bytes_total: None,
		bytes_per_s: 0,
		current: String::new(),
		problems: Vec::new(),
		problem_count: 0,
		links: 0,
		saved_as: None,
		confirmed: true,
	}
}

/// The client end of an accepted session.
pub(crate) async fn client(app: &AppHandle, id: u64, sess: &Session) -> Up {
	let mut config = Config::new(state_dir(app, Side::Play));
	config.accept = Arc::new(move |_| client_accepts(peer_kind(Side::Play, id)));
	start(app, Side::Play, id, sess, String::new(), config).await
}

/// Files the client did not ask for: refused. Except from an old host, which has no other way to
/// send one, and may name a file it was asked for differently (a link).
fn client_accepts(host: Peer) -> Result<PathBuf, Reason> {
	match host {
		Peer::Old => Ok(crate::files::received_dir()),
		_ => Err(Reason::Refused),
	}
}

/// The host end of an accepted session. `allowed`: has this client control right now?
pub(crate) async fn host(
	app: &AppHandle,
	sid: u64,
	sess: &Session,
	label: String,
	allowed: impl Fn() -> bool + Send + Sync + 'static,
) -> Up {
	let dir = state_dir(app, Side::Host);
	let config = if crate::seat::active() {
		// SYSTEM, in the seat user's session: nothing goes in or out (contract §6 item 16).
		Config::new(dir)
	} else {
		let app = app.clone();
		host_config(dir, fs_browse::canonical_home(), crate::util::data_dir(&app), allowed, move || {
			fs_browse::refuse_upload(&app, sid)
		})
	};
	start(app, Side::Host, sid, sess, label, config).await
}

/// Is this the engine's thread for the files of an old peer?
fn on_old_thread() -> bool {
	std::thread::current().name() == Some("xfer-old")
}

/// The uploads of a client from before this protocol that are refused or cut because it has no
/// control: it is told once for each. The core does not say which upload a piece belongs to, so
/// pieces that follow each other count as one; an old client sends them without a break.
#[derive(Default)]
struct OldUploads {
	last: Option<Instant>,
	told: bool,
}

impl OldUploads {
	/// After this much silence the next piece belongs to another upload.
	const BREAK: Duration = Duration::from_secs(5);

	/// A piece came in. Must the client be told now?
	fn tell(&mut self, allowed: bool, now: Instant) -> bool {
		if self.last.replace(now).is_none_or(|t| now.duration_since(t) > Self::BREAK) {
			self.told = false;
		}
		!allowed && !std::mem::replace(&mut self.told, true)
	}

	/// An upload that is taken starts: cutting it is news again.
	fn begins(&mut self) {
		self.told = false;
	}
}

/// What a client may do here. `home`: the folder tree it sees, `own`: Pulsar's data folder.
/// `refused_old`: a client from before this protocol sent a file it may not send.
fn host_config(
	state_dir: PathBuf,
	home: Option<PathBuf>,
	own: PathBuf,
	allowed: impl Fn() -> bool + Send + Sync + 'static,
	refused_old: impl Fn() + Send + Sync + 'static,
) -> Config {
	let mut config = Config::new(state_dir);
	let uploads = Arc::new(Mutex::new(OldUploads::default()));
	config.allowed = Arc::new({
		let uploads = uploads.clone();
		move || {
			let ok = allowed();
			// The core drops such a file without a word, and an old client would show it as sent. On
			// this thread of its, the question is only asked when a piece of one has come in.
			if on_old_thread() && uploads.lock().unwrap_or_else(|e| e.into_inner()).tell(ok, Instant::now()) {
				refused_old();
			}
			ok
		}
	});
	config.accept = Arc::new({
		let (home, own) = (home.clone(), own.clone());
		move |o| {
			if on_old_thread() {
				uploads.lock().unwrap_or_else(|e| e.into_inner()).begins();
			}
			match o.dest.as_str() {
				"" => Ok(crate::files::received_dir()),
				dest => fs_browse::writable_in(home.as_deref().ok_or(Reason::Refused)?, dest, &own).map(crate::files::plain).ok_or_else(|| {
					tracing::info!(dest, "transfer: refused, not a folder a client may write to");
					Reason::Refused
				}),
			}
		}
	});
	config.resolve = Arc::new(move |path| {
		let real = fs_browse::resolve_in(home.as_deref()?, path, &own)?;
		let own = fs_browse::canonical_or_same(&own);
		Some(Source::path(real).filter(move |p| !fs_browse::is_own(p, &own)))
	});
	config
}

/// The peer said its name.
pub(crate) fn set_name(side: Side, session: u64, name: &str) {
	if let Some(e) = hub().engines.iter_mut().find(|e| e.side == side && e.session == session) {
		e.name = name.into();
	}
}

fn engine(side: Side, session: u64) -> Option<Transfers> {
	hub().engine(side, session).map(|e| e.t.clone())
}

fn peer_kind(side: Side, session: u64) -> Peer {
	engine(side, session).map_or(Peer::Unknown, |t| t.peer())
}

/// The pairing with this device was removed: its copies stop, and nothing of them goes on later.
pub(crate) fn forget(app: &AppHandle, side: Side, key: &[u8; 32]) {
	let peer = crate::pairing::key_hex(key);
	let (engines, ids) = {
		let mut g = hub();
		let engines: Vec<Transfers> =
			g.engines.iter().filter(|e| e.side == side && e.peer == peer).map(|e| e.t.clone()).collect();
		let mine = |i: &Item| i.side == side && i.status.peer == peer;
		let ids: Vec<String> =
			g.items.iter().filter(|i| mine(i) && !over(i.status.state)).map(|i| i.status.id.clone()).collect();
		if engines.is_empty() {
			g.items.retain(|i| !mine(i));
		}
		(engines, ids)
	};
	for t in &engines {
		ids.iter().for_each(|id| t.cancel(id));
	}
	let (dir, key) = (state_dir(app, side), *key);
	std::thread::spawn(move || transfer::forget_peer(&dir, &key));
}

// ---------------------------------------------------------------------------
// Sending and fetching (client)
// ---------------------------------------------------------------------------

fn no_session() -> String {
	crate::i18n::t("err.session").into()
}

fn play_engine(id: u64) -> Result<Transfers, String> {
	engine(Side::Play, id).ok_or_else(no_session)
}

/// Pulsar's own folders, which hold the identity and passwords.
fn own_folders(app: &AppHandle) -> Vec<PathBuf> {
	let p = app.path();
	[p.app_config_dir(), p.app_data_dir(), p.app_local_data_dir(), p.app_cache_dir(), p.app_log_dir()]
		.into_iter()
		.flatten()
		.chain([crate::util::data_dir(app)])
		.collect()
}

/// Something of ours to send. Pulsar's own folders never go out, also not inside a folder that
/// holds them. `None`: it is one of them, or not there.
///
/// `true`: it is filtered.
fn source(path: &Path, own: &[PathBuf]) -> Option<(Source, bool)> {
	let real = std::fs::canonicalize(path).ok()?;
	let own: Vec<PathBuf> = own.iter().map(|o| fs_browse::canonical_or_same(o)).collect();
	if own.iter().any(|o| fs_browse::is_own(&real, o)) {
		return None;
	}
	if !own.iter().any(|o| o.starts_with(&real)) {
		return Some((Source::path(path), false));
	}
	// The core cannot keep a filter: such a copy does not go on in another session.
	let mut s = Source::path(real).filter(move |p| !own.iter().any(|o| fs_browse::is_own(p, o)));
	if let Some(n) = path.file_name() {
		s = s.named(n.to_string_lossy());
	}
	Some((s, true))
}

fn send(app: &AppHandle, id: u64, paths: &[PathBuf], dest: &str) -> Result<String, String> {
	let t = play_engine(id)?;
	if t.peer() == Peer::Old && paths.iter().any(|p| p.is_dir()) {
		return Err(crate::i18n::t("err.oldPeer").into());
	}
	let own = own_folders(app);
	let (sources, filtered): (Vec<Source>, Vec<bool>) = paths.iter().filter_map(|p| source(p, &own)).unzip();
	if sources.is_empty() || sources.len() < paths.len() {
		return Err(crate::i18n::t("err.file").into());
	}
	// Under the lock its first report waits for.
	let mut g = hub();
	let id = t.send(sources, dest);
	if filtered.contains(&true) {
		g.passing.insert(id.clone());
	}
	Ok(id)
}

/// Send files and folders by their full paths (dropped on a window). `dest`: the host's folder
/// as its listing names it, "" = its folder for received files.
#[tauri::command]
pub(crate) async fn transfer_send(app: AppHandle, id: u64, paths: Vec<PathBuf>, dest: String) -> Result<String, String> {
	send(&app, id, &paths, &dest)
}

/// Send a file or folder of the panel's local side, by its HOME-relative path.
#[tauri::command]
pub(crate) async fn send_file_path(app: AppHandle, id: u64, path: String, dest: Option<String>) -> Result<String, String> {
	let real = fs_browse::resolve_jailed(&path, &crate::util::data_dir(&app))
		.ok_or_else(|| crate::i18n::t("err.file").to_string())?;
	send(&app, id, &[real], dest.as_deref().unwrap_or(""))
}

/// Get a file or (`folder`) folder of the host by its HOME-relative path, into the local folder
/// `into` as the panel names it ("" = the folder for received files).
#[tauri::command]
pub(crate) async fn fs_get(
	app: AppHandle,
	id: u64,
	path: String,
	folder: Option<bool>,
	into: Option<String>,
) -> Result<String, String> {
	let folder = folder.unwrap_or(false);
	let t = play_engine(id)?;
	if folder && t.peer() == Peer::Old {
		return Err(crate::i18n::t("err.oldPeer").into());
	}
	let into = match into.as_deref().unwrap_or("") {
		"" => crate::files::received_dir(),
		rel => fs_browse::resolve_jailed(rel, &crate::util::data_dir(&app))
			.filter(|p| p.is_dir())
			.map(crate::files::plain)
			.ok_or_else(|| crate::i18n::t("err.folder").to_string())?,
	};
	// Its first report may come before the call returns: note the folder under the same lock.
	let mut g = hub();
	let got = t.fetch(&path, into);
	if folder {
		g.folders.insert(got.clone());
	}
	Ok(got)
}

/// Pick files (or a folder) in the system's dialog and send them. `Ok(None)`: cancelled.
async fn pick_and_send(
	app: &AppHandle,
	owner: Option<tauri::WebviewWindow>,
	id: u64,
	folder: bool,
	dest: &str,
) -> Result<Option<String>, String> {
	let dialog = with_owner(rfd::AsyncFileDialog::new(), owner);
	let picked = if folder { dialog.pick_folders().await } else { dialog.pick_files().await };
	let paths: Vec<PathBuf> = picked.unwrap_or_default().iter().map(|f| f.path().to_path_buf()).collect();
	if paths.is_empty() {
		return Ok(None);
	}
	send(app, id, &paths, dest)?;
	Ok(Some(match &paths[..] {
		[one] => one.file_name().unwrap_or(one.as_os_str()).to_string_lossy().into_owned(),
		[first, rest @ ..] => {
			format!("{} (+{})", first.file_name().unwrap_or_default().to_string_lossy(), rest.len())
		}
		[] => String::new(),
	}))
}

/// Owned by the window: an unowned dialog opened BEHIND the session (the click landed in the
/// renderer's child window, another process, so this one never got the foreground).
fn with_owner(d: rfd::AsyncFileDialog, owner: Option<tauri::WebviewWindow>) -> rfd::AsyncFileDialog {
	// macOS: a window's handle may only be asked for on the main thread, and the panel comes to
	// the front without it.
	#[cfg(not(target_os = "macos"))]
	if let Some(w) = owner {
		return d.set_parent(&w);
	}
	let _ = owner;
	d
}

/// The Files window's "send files" / "send a folder". False = cancelled.
#[tauri::command]
pub(crate) async fn transfer_pick(
	app: AppHandle,
	window: tauri::WebviewWindow,
	id: u64,
	folder: bool,
	dest: String,
) -> Result<bool, String> {
	Ok(pick_and_send(&app, Some(window), id, folder, &dest).await?.is_some())
}

/// The session menu's "send file": the picker over the session, the answer as an in-stream note.
pub(crate) fn pick_from_menu(app: &AppHandle, id: u64) {
	let app = app.clone();
	tauri::async_runtime::spawn(async move {
		let owner = crate::tabwin::window_for_play(&app, id);
		match pick_and_send(&app, owner, id, false, "").await {
			Ok(Some(name)) => {
				crate::play_notice::push(id, crate::i18n::t("files.sending").replace("{name}", &name))
			}
			Ok(None) => {}
			Err(e) => crate::play_notice::push(id, e),
		}
	});
}

// ---------------------------------------------------------------------------
// The list
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub(crate) struct List {
	/// The other side takes single files only.
	old: bool,
	items: Vec<View>,
}

/// The copies with the device of this session, oldest first, also those of its earlier sessions.
#[tauri::command]
pub(crate) fn transfer_list(side: Side, session: u64) -> List {
	let g = hub();
	let peer = g.engine(side, session).map(|e| e.peer.as_str());
	List {
		old: g.engine(side, session).is_some_and(|e| e.t.peer() == Peer::Old),
		items: g
			.items
			.iter()
			.filter(|i| i.side == side && Some(i.status.peer.as_str()) == peer)
			.map(|i| i.status.clone().into())
			.collect(),
	}
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Action {
	Pause,
	Resume,
	Cancel,
	/// Show what was saved in the file manager.
	Show,
	/// Take a finished one off the list.
	Remove,
}

#[tauri::command]
pub(crate) fn transfer_action(side: Side, session: u64, id: String, action: Action) -> Result<(), String> {
	let t = || engine(side, session).ok_or_else(no_session);
	match action {
		Action::Pause => t()?.pause(&id),
		Action::Resume => t()?.resume(&id),
		Action::Cancel => t()?.cancel(&id),
		Action::Show => {
			let g = hub();
			let item = g.items.iter().find(|i| i.side == side && i.status.id == id);
			if let Some(p) = item.and_then(|i| i.status.saved_as.clone()) {
				drop(g);
				crate::toast::reveal_in_folder(&p);
			}
		}
		Action::Remove => {
			hub().items.retain(|i| !(i.side == side && i.status.id == id && over(i.status.state)));
		}
	}
	Ok(())
}

/// The folder received files go to.
#[tauri::command]
pub(crate) fn received_folder() -> String {
	crate::files::received_dir().to_string_lossy().into_owned()
}

/// Pick another folder for received files, or (`reset`) go back to the usual one. Returns the
/// one in use now. The only way to change it: a peer has none.
#[tauri::command]
pub(crate) async fn pick_received_folder(app: AppHandle, window: tauri::WebviewWindow, reset: bool) -> Result<String, String> {
	if reset {
		crate::files::set_received_dir(&app, None)?;
	} else {
		let dialog = rfd::AsyncFileDialog::new().set_directory(crate::files::received_dir());
		if let Some(f) = with_owner(dialog, Some(window)).pick_folder().await {
			crate::files::set_received_dir(&app, Some(f.path().to_path_buf()))?;
		}
	}
	Ok(received_folder())
}

#[cfg(test)]
#[path = "transfers/tests.rs"]
mod tests;
