//! Copying files and folders over a session (`pulsar_core::transfer`): which folders a peer may
//! use, the list both windows show, the notices, and the commands behind the buttons.
//!
//! Every live session has one engine ([`Up`]). The client starts all copies, in both directions;
//! the host only allows and answers. What is needed to go on after a restart is kept per OS user,
//! apart for the two roles: as a host this device must not go on with what it started as a client
//! of the same peer. Details: `docs/agents/file-transfer.md`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use pulsar_core::transfer::{self, Config, Existing, Offer, Peer, Reason, Source, State, Status, Target, Transfers};
use pulsar_core::Session;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::fs_browse;

mod drive;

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
	/// Host: when an old client was last told that it has no control.
	refused: Option<Instant>,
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
}

static HUB: LazyLock<Mutex<Hub>> = LazyLock::new(Default::default);

fn hub() -> std::sync::MutexGuard<'static, Hub> {
	HUB.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a report from an engine changed.
struct Change {
	before: Option<State>,
	/// It waits for this user's answer, and this session has not said so yet.
	asks: bool,
	/// Nothing waits for an answer about this device any more.
	answered: bool,
	status: Status,
	peer_name: String,
	label: String,
	/// The live sessions with this peer: whose windows show it.
	sessions: Vec<u64>,
	since: Instant,
}

/// Has this user to say what happens to a folder that exists?
fn asks(s: &Status) -> bool {
	s.question.as_ref().is_some_and(|q| q.answer_here)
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

	/// What waits for this user's answer about the device of client session `session`: the newest
	/// such copy, the device's name, and the sessions whose windows show it.
	fn question(&self, session: u64) -> Option<(String, String, Vec<u64>)> {
		let e = self.engine(Side::Play, session)?;
		let mut items = self.items.iter().rev();
		let i = items.find(|i| i.side == Side::Play && i.status.peer == e.peer && asks(&i.status))?;
		Some((i.status.name.clone(), e.name.clone(), self.sessions(Side::Play, &e.peer)))
	}

	/// What is not over yet with a device.
	fn open<'a>(&'a self, side: Side, peer: &'a str) -> impl Iterator<Item = &'a Item> {
		self.items.iter().filter(move |i| i.side == side && i.status.peer == peer && !over(i.status.state))
	}

	/// List what is unfinished with a device, as far as it is not listed yet.
	fn take_in(&mut self, side: Side, session: u64, left: impl Iterator<Item = Status>) {
		for s in left {
			if !self.items.iter().any(|i| i.side == side && i.status.id == s.id && i.status.peer == s.peer) {
				// The question itself is news: the engine brings it.
				self.update(side, session, Status { question: None, ..s });
			}
		}
	}

	/// Take in a report. `None`: it says nothing new.
	fn update(&mut self, side: Side, session: u64, mut s: Status) -> Option<Change> {
		let lost = s.state == State::Paused(Reason::Disconnected);
		let at = self.items.iter().position(|i| i.side == side && i.status.id == s.id && i.status.peer == s.peer);
		// (A list of every top item, for four reports a second to every window.)
		s.saved.truncate(1);
		let (mut before, mut asked) = (None, false);
		let asking = asks(&s);
		let (since, news) = match at {
			Some(at) => {
				// Two windows on one host: the copy already runs in the other session.
				let elsewhere = self.items[at].session;
				if lost && elsewhere != session && self.engine(side, elsewhere).is_some() {
					return None;
				}
				let old = &mut self.items[at];
				before = Some(old.status.state);
				asked = asks(&old.status);
				let again = old.session != session;
				// Reports from outside a running copy carry no numbers: keep the last ones.
				if s.state != State::Running && s.bytes_total.is_none() && s.bytes == 0 {
					let (state, question) = (s.state, s.question);
					s = Status { state, question, bytes_per_s: 0, current: String::new(), ..old.status.clone() };
				}
				let news = asking && (!asked || again);
				(old.session, old.status) = (session, s.clone());
				(old.since, news)
			}
			None => {
				let since = Instant::now();
				self.items.push(Item { side, session, status: s.clone(), since });
				if self.items.len() > ROWS {
					if let Some(i) = self.items.iter().position(|i| over(i.status.state)) {
						self.items.remove(i);
					}
				}
				(since, asking)
			}
		};
		let open = |i: &Item| i.side == side && i.status.peer == s.peer && asks(&i.status);
		Some(Change {
			before,
			asks: news,
			answered: asked && !self.items.iter().any(open),
			peer_name: self.engine(side, session).map(|e| e.name.clone()).unwrap_or_default(),
			label: self.engine(side, session).map(|e| e.label.clone()).unwrap_or_default(),
			sessions: self.sessions(side, &s.peer),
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
	/// What was saved first, as text: a path need not be UTF-8.
	path: Option<String>,
}

impl From<Status> for View {
	fn from(mut status: Status) -> Self {
		let path = status.saved_as().map(|p| p.to_string_lossy().into_owned());
		(status.saved, status.folder) = (Vec::new(), None);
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
	if side == Side::Host && refused_old(&s) {
		let mut g = hub();
		// One that ran until now stays in the list; a folder's worth of refused files does not.
		let listed = g.items.iter().any(|i| i.side == side && i.status.id == s.id && i.status.peer == s.peer);
		let e = g.engines.iter_mut().find(|e| e.side == side && e.session == session);
		let tell = e.is_some_and(|e| {
			let due = e.refused.is_none_or(|t| t.elapsed() > Duration::from_secs(2));
			if due {
				e.refused = Some(Instant::now());
			}
			due
		});
		drop(g);
		if tell {
			fs_browse::refuse_upload(app, session);
		}
		if !listed {
			return;
		}
	}
	let Some(c) = hub().update(side, session, s) else { return };
	let _ = app.emit("transfer", Told { side, sessions: c.sessions.clone(), item: c.status.clone().into() });
	if c.before != Some(c.status.state) {
		tracing::info!(id = %c.status.id, state = ?c.status.state, outgoing = c.status.outgoing, files = c.status.files, bytes = c.status.bytes, "transfer");
		notify(app, side, session, &c);
	}
	if side == Side::Play {
		// (Not for a session that has just ended: nothing would take that notice away again.)
		let live = c.sessions.contains(&session);
		if c.asks && live {
			ask(app, session, false);
		}
		if c.answered {
			c.sessions.iter().for_each(|s| crate::toast::question_over(app, *s));
		}
	}
}

/// Whatever waits for this user's answer in client session `session` is in a Files window on screen,
/// or a notice asks. `leaving`: this session's window is just being closed.
pub(crate) fn ask(app: &AppHandle, session: u64, leaving: bool) {
	// (Not under the lock: looking at a window waits for the main thread, which may want it.)
	let found = hub().question(session);
	let Some((name, peer, sessions)) = found else {
		return crate::toast::question_over(app, session);
	};
	let seen = on_screen(&sessions, leaving.then_some(session), |s| crate::files_window::is_open(app, s));
	// One notice, however many windows there are on this device.
	sessions.iter().filter(|s| seen || **s != session).for_each(|s| crate::toast::question_over(app, *s));
	if seen {
		return;
	}
	crate::toast::file_question(app, &name, &peer, session);
	// Answered, or the session ended, in the meantime: nothing else would take the notice away.
	let still = hub().question(session).is_some();
	if !still {
		crate::toast::question_over(app, session);
	}
}

/// Does one of these sessions show its Files window? One that is `leaving` is still listed as open.
fn on_screen(sessions: &[u64], leaving: Option<u64>, open: impl Fn(u64) -> bool) -> bool {
	sessions.iter().any(|s| Some(*s) != leaving && open(*s))
}

/// A client from before this protocol sent a file without control. It would show it as sent, so it
/// is told; nothing came in, so the list here is not.
fn refused_old(s: &Status) -> bool {
	!s.outgoing && s.state == State::Failed(Reason::NoControl)
}

/// The state of a copy changed: tell the user where the list may not be on screen.
fn notify(app: &AppHandle, side: Side, session: u64, c: &Change) {
	let s = &c.status;
	let files = (side == Side::Play).then_some(session);
	let left_out = if s.problem_count > 0 { "left_out" } else { "" };
	match s.state {
		State::Done if !s.outgoing => {
			let Some(path) = s.saved_as() else { return };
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
			// A host's user is only told what is up to this device.
			let ours = !s.outgoing
				&& matches!(
					why,
					Reason::NoSpace | Reason::DiskError | Reason::ReadOnly | Reason::NoFolder | Reason::NoDrive
				);
			if side == Side::Play || ours {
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
	app: AppHandle,
	side: Side,
	session: u64,
	pub(crate) t: Transfers,
}

impl Drop for Up {
	fn drop(&mut self) {
		hub().engines.retain(|e| !(e.side == self.side && e.session == self.session));
		if self.side == Side::Play {
			// Its Files window is gone, too. The next session asks again.
			crate::toast::question_over(&self.app, self.session);
		}
	}
}

async fn start(app: &AppHandle, side: Side, session: u64, sess: &Session, label: String, mut config: Config) -> Up {
	let peer = sess.peer_pubkey().await.map(|k| crate::pairing::key_hex(&k)).unwrap_or_default();
	let dir = config.state_dir.clone();
	// What an earlier session or run left is no news: the engine says it all again now, and only
	// what differs from this gets a notice.
	let left = tokio::task::spawn_blocking(move || transfer::stored(&dir)).await.unwrap_or_default();
	hub().take_in(side, session, left.iter().filter(|s| s.peer == peer).map(transfer::Stored::status));
	// Until this engine is on the hub nobody knows whose windows its reports belong to.
	let early = Arc::new(Mutex::new(Some(Vec::new())));
	config.on_status = Arc::new({
		let (app, early) = (app.clone(), early.clone());
		move |s| {
			if let Some(kept) = early.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
				kept.push(s);
				return;
			}
			told(&app, side, session, s)
		}
	});
	let t = Transfers::start(sess, config).await;
	hub().engines.push(Engine { side, session, peer, name: label.clone(), label, t: t.clone(), refused: None });
	{
		// Held, so that later reports stay behind these.
		let mut early = early.lock().unwrap_or_else(|e| e.into_inner());
		early.take().into_iter().flatten().for_each(|s| told(app, side, session, s));
	}
	Up { app: app.clone(), side, session, t }
}

/// The folders the copies of a session go to, as `accept` named them and as they really are.
#[derive(Clone, Default)]
struct Targets(Arc<Mutex<Vec<(PathBuf, PathBuf)>>>);

impl Targets {
	fn add(&self, folder: &Path) {
		let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
		if !g.iter().any(|(f, _)| f == folder) {
			g.push((folder.into(), fs_browse::canonical_or_same(folder)));
		}
	}

	/// Is it `ok` to change `p` in one of them? That gets the real folder and the real path, also
	/// of what is not there yet: the engine follows no link below a target.
	fn any(&self, p: &Path, ok: impl Fn(&Path, &Path) -> bool) -> bool {
		let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
		g.iter().any(|(folder, real)| p.strip_prefix(folder).is_ok_and(|below| ok(real, &real.join(below))))
	}
}

/// The client end of an accepted session.
pub(crate) async fn client(app: &AppHandle, id: u64, sess: &Session) -> Up {
	let config = client_config(state_dir(app, Side::Play), own_folders(app), move || peer_kind(Side::Play, id));
	start(app, Side::Play, id, sess, String::new(), config).await
}

/// What the client's engine may do. `own`: Pulsar's folders, `host`: what the other side can do.
fn client_config(state_dir: PathBuf, own: Vec<PathBuf>, host: impl Fn() -> Peer + Send + Sync + 'static) -> Config {
	let mut config = Config::new(state_dir);
	config.existing = Existing::Ask;
	let targets = Targets::default();
	config.accept = Arc::new({
		let targets = targets.clone();
		move |o| client_accepts(o, host()).inspect(|t| targets.add(&t.folder))
	});
	config.before_write = Some(Arc::new(|w| drive::before_write(w.target)));
	// A folder that is updated may hold ours; what a host puts there is not for them.
	let ours: Vec<PathBuf> = own.iter().map(|o| fs_browse::canonical_or_same(o)).collect();
	config.overwrite = Some(Arc::new(move |p| {
		targets.any(p, |_, real| !ours.iter().any(|o| fs_browse::is_own(real, o)))
	}));
	config.restore = Arc::new(move |path| source(Path::new(path), &own));
	config
}

/// Files the client did not ask for: refused. Except from an old host, which has no other way to
/// send one, and may name a file it was asked for differently (a link).
fn client_accepts(o: &Offer, host: Peer) -> Result<Target, Reason> {
	match &o.target {
		Some(t) if o.requested => begun(o, t),
		_ if host == Peer::Old => drive::begin(crate::files::received_dir()),
		_ => Err(Reason::Refused),
	}
}

/// Its folder was chosen before: it stays that one.
fn begun(o: &Offer, t: &Target) -> Result<Target, Reason> {
	// One that was just asked for has the folder, but not yet the mark of its drive.
	if o.going_on || !t.note.is_empty() {
		drive::go_on(t)
	} else {
		drive::begin(t.folder.clone())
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
		host_config(dir, fs_browse::canonical_home(), crate::util::data_dir(app), allowed)
	};
	start(app, Side::Host, sid, sess, label, config).await
}

/// What a client may do here. `home`: the folder tree it sees, `own`: Pulsar's data folder.
fn host_config(
	state_dir: PathBuf,
	home: Option<PathBuf>,
	own: PathBuf,
	allowed: impl Fn() -> bool + Send + Sync + 'static,
) -> Config {
	let mut config = Config::new(state_dir);
	config.allowed = Arc::new(allowed);
	let targets = Targets::default();
	config.accept = Arc::new({
		let (home, own, targets) = (home.clone(), own.clone(), targets.clone());
		move |o| host_accepts(o, home.as_deref(), &own).inspect(|t| targets.add(&t.folder))
	});
	config.before_write = Some(Arc::new(|w| drive::before_write(w.target)));
	config.overwrite = Some(Arc::new({
		let (home, own) = (home.clone(), fs_browse::canonical_or_same(&own));
		move |p| targets.any(p, |folder, real| fs_browse::updatable_in(folder, home.as_deref(), real, &own))
	}));
	let serve = move |path: &str| {
		let real = fs_browse::resolve_in(home.as_deref()?, path, &own)?;
		let own = fs_browse::canonical_or_same(&own);
		Some(Source::path(real).filter(move |p| !fs_browse::is_own(p, &own)).key(path))
	};
	config.resolve = Arc::new(serve);
	config.restore = config.resolve.clone();
	config
}

/// Where a client's files go: the folder for received files, or one below HOME it has open.
fn host_accepts(o: &Offer, home: Option<&Path>, own: &Path) -> Result<Target, Reason> {
	let open = || home.and_then(|h| fs_browse::writable_in(h, &o.dest, own)).map(crate::files::plain);
	match &o.target {
		// It stays where it began, also when another folder was picked meanwhile. A folder that is
		// not there is not refused: its drive may come back.
		Some(t) if o.dest.is_empty() || !t.folder.is_dir() || open().as_ref() == Some(&t.folder) => drive::go_on(t),
		None if o.dest.is_empty() => drive::begin(crate::files::received_dir()),
		began => match open().filter(|_| began.is_none()) {
			Some(folder) => drive::begin(folder),
			None => {
				tracing::info!(dest = o.dest, "transfer: refused, not a folder a client may write to");
				Err(Reason::Refused)
			}
		},
	}
}

/// The peer said its name.
pub(crate) fn set_name(app: &AppHandle, side: Side, session: u64, name: &str) {
	if let Some(e) = hub().engines.iter_mut().find(|e| e.side == side && e.session == session) {
		e.name = name.into();
	}
	if side == Side::Play {
		// A question an earlier session left is asked before the host says its name.
		crate::toast::question_from(app, session, name);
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
	let (app, dir, key, live) = (app.clone(), state_dir(app, side), *key, !engines.is_empty());
	drop(engines);
	std::thread::spawn(move || forget_stored(&dir, side, &key, live, |session, s| told(&app, side, session, s)));
}

/// Delete what is kept of a device's copies. `live`: an engine was told to cancel them. It needs what
/// is kept to tell the other side and us, so it gets a moment; what it said nothing about is
/// `tell`-ed as cancelled here, or it would stay in the list with buttons that do nothing.
fn forget_stored(dir: &Path, side: Side, key: &[u8; 32], live: bool, tell: impl Fn(u64, Status)) {
	let peer = crate::pairing::key_hex(key);
	let end = Instant::now() + Duration::from_secs(2);
	while live && Instant::now() < end && hub().open(side, &peer).next().is_some() {
		std::thread::sleep(Duration::from_millis(20));
	}
	transfer::forget_peer(dir, key);
	let left: Vec<(u64, Status)> = hub().open(side, &peer).map(|i| (i.session, i.status.clone())).collect();
	for (session, s) in left {
		tell(session, Status { state: State::Failed(Reason::Cancelled), question: None, bytes_per_s: 0, ..s });
	}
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
fn source(path: &Path, own: &[PathBuf]) -> Option<Source> {
	let real = std::fs::canonicalize(path).ok()?;
	let own: Vec<PathBuf> = own.iter().map(|o| fs_browse::canonical_or_same(o)).collect();
	if own.iter().any(|o| fs_browse::is_own(&real, o)) {
		return None;
	}
	if !own.iter().any(|o| o.starts_with(&real)) {
		return Some(Source::path(path));
	}
	let mut s = Source::path(real).filter(move |p| !own.iter().any(|o| fs_browse::is_own(p, o)));
	if let Some(n) = path.file_name() {
		s = s.named(n.to_string_lossy());
	}
	// After a restart the engine asks for it by this, and it gets its filter again (`restore`).
	if let Some(key) = path.to_str() {
		s = s.key(key);
	}
	Some(s)
}

fn send(app: &AppHandle, id: u64, paths: &[PathBuf], dest: &str) -> Result<String, String> {
	let t = play_engine(id)?;
	if t.peer() == Peer::Old && paths.iter().any(|p| p.is_dir()) {
		return Err(crate::i18n::t("err.oldPeer").into());
	}
	let own = own_folders(app);
	let sources: Vec<Source> = paths.iter().filter_map(|p| source(p, &own)).collect();
	if sources.is_empty() || sources.len() < paths.len() {
		return Err(crate::i18n::t("err.file").into());
	}
	Ok(t.send(sources, dest))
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
	Ok(t.fetch(&path, folder, into))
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
	/// The folder exists over there: bring it up to date, ...
	Update,
	/// ... or leave it and make another one.
	NewCopy,
	/// Show what was saved in the file manager.
	Show,
	/// Take a finished one off the list.
	Remove,
}

#[tauri::command]
pub(crate) fn transfer_action(app: AppHandle, side: Side, session: u64, id: String, action: Action) -> Result<(), String> {
	let t = || engine(side, session).ok_or_else(no_session);
	// The session may have ended a moment ago: the answer counts for the next one.
	let answer = |existing| match engine(side, session) {
		Some(t) => t.answer(&id, existing),
		None => transfer::answer(&state_dir(&app, side), &id, existing),
	};
	match action {
		Action::Pause => t()?.pause(&id),
		Action::Resume => t()?.resume(&id),
		Action::Cancel => t()?.cancel(&id),
		Action::Update => {
			answer(Existing::Update);
		}
		Action::NewCopy => {
			answer(Existing::NewCopy);
		}
		Action::Show => {
			let g = hub();
			let item = g.items.iter().find(|i| i.side == side && i.status.id == id);
			if let Some(p) = item.and_then(|i| i.status.saved_as().map(Path::to_path_buf)) {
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
