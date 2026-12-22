//! The app's rules around the engine, over a real session on loopback: this file's host and
//! client halves with `serve_with` between them, as `host.rs` and `play/hold.rs` run them.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};

use pulsar_core::service::{send_data, send_keepalive, serve_with, DataHandlers, DataMsg};
use pulsar_core::{NetworkMode, Node};

use super::*;

const WAIT: Duration = Duration::from_secs(30);

struct Rig {
	dir: PathBuf,
	/// What the client sees of the host.
	home: PathBuf,
	control: Arc<AtomicBool>,
	/// Times an old client was told that it has no control.
	told_old: Arc<AtomicU32>,
	client: Transfers,
	seen: Arc<Mutex<Vec<Status>>>,
	raw: tokio::sync::mpsc::Sender<DataMsg>,
	tasks: Vec<tokio::task::JoinHandle<()>>,
	_nodes: [Arc<Node>; 2],
}

impl Drop for Rig {
	fn drop(&mut self) {
		self.tasks.iter().for_each(|t| t.abort());
		let _ = std::fs::remove_dir_all(&self.dir);
	}
}

fn write(p: impl AsRef<Path>, data: &[u8]) {
	std::fs::create_dir_all(p.as_ref().parent().unwrap()).unwrap();
	std::fs::write(p, data).unwrap();
}

async fn rig(name: &str) -> Rig {
	rig_saving(name, false).await
}

/// `received`: what comes without a folder is saved in `<dir>/received`.
async fn rig_saving(name: &str, received: bool) -> Rig {
	let dir = std::env::temp_dir().join(format!("pulsar-xfer-{name}-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	std::fs::create_dir_all(dir.join("home/Games")).unwrap();
	let dir = std::fs::canonicalize(dir).unwrap();
	let home = dir.join("home");
	let nobody = "127.0.0.1:9".parse().unwrap();
	let bind = || Node::bind("127.0.0.1:0".parse().unwrap(), nobody, NetworkMode::Auto);
	let (host, client) = (bind().await.unwrap(), bind().await.unwrap());
	let (control, told_old) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicU32::new(0)));
	let mut config = host_config(
		dir.join("state/host"),
		Some(home.clone()),
		home.join("own"),
		{
			let c = control.clone();
			move || c.load(SeqCst)
		},
	);
	if received {
		let (rules, to) = (config.accept.clone(), dir.join("received"));
		config.accept = Arc::new(move |o| match rules(o) {
			Ok(_) if o.dest.is_empty() => Ok(to.clone().into()),
			r => r,
		});
	}
	config.on_status = Arc::new({
		let n = told_old.clone();
		move |s| {
			n.fetch_add(refused_old(&s) as u32, SeqCst);
		}
	});
	let serving = tokio::spawn({
		let host = host.clone();
		async move {
			let session = host.next_incoming().await.unwrap();
			let t = Transfers::start(&session, config).await;
			let handlers = DataHandlers { transfers: Some(t), ..Default::default() };
			serve_with(session, Vec::new, |_| {}, |_, _| {}, |_| {}, handlers).await;
		}
	});
	let mut sess = client.connect_direct(host.local_addr().unwrap(), None).await.unwrap();
	let seen = Arc::new(Mutex::new(Vec::new()));
	let mut config = client_config(dir.join("state/client"), Vec::new(), || Peer::New);
	config.on_status = Arc::new({
		let seen = seen.clone();
		move |s| seen.lock().unwrap().push(s)
	});
	let t = Transfers::start(&sess, config).await;
	let (raw, mut raw_rx) = tokio::sync::mpsc::channel(8);
	let looping = tokio::spawn({
		let t = t.clone();
		async move {
			// A silent client is gone for the host after a few seconds.
			let mut ping = tokio::time::interval(Duration::from_millis(500));
			loop {
				tokio::select! {
					_ = ping.tick() => { let _ = send_keepalive(&mut sess).await; }
					m = sess.recv() => match m {
						Some(b) => { t.on_payload(&b); }
						None => break,
					},
					Some(m) = raw_rx.recv() => { let _ = send_data(&sess, &m).await; }
				}
			}
		}
	});
	Rig { dir, home, control, told_old, client: t, seen, raw, tasks: vec![serving, looping], _nodes: [host, client] }
}

impl Rig {
	fn last(&self, id: &str) -> Option<Status> {
		self.seen.lock().unwrap().iter().rev().find(|s| s.id == id).cloned()
	}

	async fn until(&self, id: &str, what: &str, ok: impl Fn(&Status) -> bool) -> Status {
		let start = Instant::now();
		loop {
			match self.last(id) {
				Some(s) if ok(&s) => return s,
				s => assert!(start.elapsed() < WAIT, "{what}: still {s:?}"),
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	}

	async fn end(&self, id: &str) -> Status {
		self.until(id, "the end", |s| over(s.state)).await
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn folders_go_both_ways_without_pulsars_own_files() {
	let r = rig("both").await;
	let mine = r.dir.join("mine");
	write(mine.join("Oyun/data/a.bin"), &[7; 200_000]);
	write(mine.join("Oyun/ğ boş.txt"), b"");
	std::fs::create_dir_all(mine.join("Oyun/empty")).unwrap();
	write(mine.join("Oyun/dev.pulsar.app/identity.key"), b"secret");
	write(mine.join("Oyun/other/device.json"), b"secret");

	// Pulsar's data folder is inside what is sent: it stays here.
	let s = source(&mine.join("Oyun"), &[mine.join("Oyun/other")]).unwrap();
	assert!(source(&mine.join("Oyun/other"), &[mine.join("Oyun/other")]).is_none());
	let id = r.client.send(vec![s], "Games");
	assert_eq!(r.end(&id).await.state, State::Done);
	let there = r.home.join("Games/Oyun");
	assert_eq!(std::fs::read(there.join("data/a.bin")).unwrap(), [7; 200_000]);
	assert!(there.join("ğ boş.txt").is_file() && there.join("empty").is_dir());
	assert!(!there.join("other").exists() && !there.join("dev.pulsar.app").exists());

	// A folder that is not there is not made: a drive may belong there.
	let id = r.client.fetch("Games/Oyun", true, r.dir.join("unplugged"));
	r.until(&id, "no folder", |s| s.state == State::Paused(Reason::NoFolder)).await;
	assert!(!r.dir.join("unplugged").exists());
	r.client.cancel(&id);

	// The other way: the host keeps its own folder too.
	write(r.home.join("Games/Oyun/dev.pulsar.app/identity.key"), b"secret");
	let into = r.dir.join("got");
	std::fs::create_dir_all(&into).unwrap();
	let id = r.client.fetch("Games/Oyun", true, into.clone());
	let s = r.end(&id).await;
	assert_eq!(s.state, State::Done);
	assert_eq!(s.saved_as().map(|p| std::fs::canonicalize(p).unwrap()), Some(std::fs::canonicalize(into.join("Oyun")).unwrap()));
	assert_eq!(std::fs::read(into.join("Oyun/data/a.bin")).unwrap(), [7; 200_000]);
	assert!(!into.join("Oyun/dev.pulsar.app").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_reaches_only_what_it_may() {
	let r = rig("jail").await;
	write(r.dir.join("outside.txt"), b"secret");
	write(r.home.join("own/device.json"), b"secret");
	write(r.dir.join("mine/a.txt"), b"x");
	std::fs::create_dir_all(r.home.join(".config/autostart")).unwrap();
	for path in ["../outside.txt", "own", "own/device.json", "missing"] {
		let id = r.client.fetch(path, false, r.dir.join("got"));
		assert_eq!(r.end(&id).await.state, State::Failed(Reason::NotFound), "{path}");
	}
	for dest in ["..", "own", ".config/autostart", "missing", "/tmp"] {
		let id = r.client.send(vec![Source::path(r.dir.join("mine/a.txt"))], dest);
		assert_eq!(r.end(&id).await.state, State::Failed(Reason::Refused), "{dest}");
	}
	assert!(!r.home.join(".config/autostart/a.txt").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_moves_without_control() {
	let r = rig("control").await;
	write(r.dir.join("mine/big.bin"), &vec![1; 60_000_000]);
	let id = r.client.send(vec![Source::path(r.dir.join("mine/big.bin"))], "Games");
	r.until(&id, "some of it", |s| s.bytes > 0).await;
	r.control.store(false, SeqCst);
	r.until(&id, "no control", |s| {
		matches!(s.state, State::Paused(Reason::NoControl) | State::Failed(Reason::NoControl))
	})
	.await;
	// `notify` speaks at a change of state: the sender is told once.
	tokio::time::sleep(Duration::from_secs(1)).await;
	let mut states: Vec<State> = r.seen.lock().unwrap().iter().filter(|s| s.id == id).map(|s| s.state).collect();
	states.dedup();
	let stops = states.iter().filter(|s| matches!(s, State::Paused(Reason::NoControl) | State::Failed(Reason::NoControl)));
	assert_eq!(stops.count(), 1, "{states:?}");
	assert!(!r.home.join("Games/big.bin").exists());
	write(r.home.join("a.txt"), b"x");
	let id = r.client.fetch("a.txt", false, r.dir.join("got"));
	r.until(&id, "no control", |s| {
		matches!(s.state, State::Paused(Reason::NoControl) | State::Failed(Reason::NoControl))
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_client_without_control_is_told() {
	let r = rig("old").await;
	r.control.store(false, SeqCst);
	tokio::time::sleep(Duration::from_millis(300)).await;
	assert_eq!(r.told_old.load(SeqCst), 0, "nothing was sent yet");
	r.raw.send(DataMsg::FileBegin { id: 1, name: "a.txt".into(), size: 1, chunks: 1 }).await.unwrap();
	r.raw.send(DataMsg::FileChunk { id: 1, index: 0, data: vec![1] }).await.unwrap();
	let start = Instant::now();
	while r.told_old.load(SeqCst) == 0 {
		assert!(start.elapsed() < WAIT, "the old client hears nothing");
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	tokio::time::sleep(Duration::from_millis(300)).await;
	assert_eq!(r.told_old.load(SeqCst), 1, "once for the whole file");
}

/// Control is taken in the middle of an old client's upload: it hears that once, nothing of the
/// file stays, and its rest is dropped in silence, also when control is back before the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_clients_cut_upload_is_told_once() {
	// Saved below a folder of this test: the folder for received files is the user's.
	let r = rig_saving("oldcut", true).await;
	let got = r.dir.join("received");
	let begin = |id| DataMsg::FileBegin { id, name: "a.bin".into(), size: 4096, chunks: 2 };
	let chunk = |id, index| DataMsg::FileChunk { id, index, data: vec![1; 2048] };
	let files = || std::fs::read_dir(&got).map_or(0, |d| d.count());
	let wait = |what: &'static str, ok: Box<dyn Fn() -> bool>| async move {
		let start = Instant::now();
		while !ok() {
			assert!(start.elapsed() < WAIT, "{what}");
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	};
	let settle = || tokio::time::sleep(Duration::from_millis(200));

	r.raw.send(begin(1)).await.unwrap();
	r.raw.send(chunk(1, 0)).await.unwrap();
	let dir = got.clone();
	wait("the upload starts", Box::new(move || std::fs::read_dir(&dir).is_ok_and(|d| d.count() == 1))).await;
	assert_eq!(r.told_old.load(SeqCst), 0);
	r.control.store(false, SeqCst);
	// Longer than any pause between two notices may be.
	for _ in 0..15 {
		r.raw.send(chunk(1, 1)).await.unwrap();
		settle().await;
	}
	assert_eq!(r.told_old.load(SeqCst), 1, "once for the whole file");
	assert_eq!(files(), 0, "nothing of it stays");
	r.control.store(true, SeqCst);
	r.raw.send(chunk(1, 1)).await.unwrap();
	r.raw.send(DataMsg::FileEnd { id: 1 }).await.unwrap();
	settle().await;
	assert_eq!((r.told_old.load(SeqCst), files()), (1, 0));
	// A new upload is taken, and cutting it is news again.
	r.raw.send(begin(2)).await.unwrap();
	r.raw.send(chunk(2, 0)).await.unwrap();
	r.raw.send(chunk(2, 1)).await.unwrap();
	let file = got.join("a.bin");
	wait("the next upload arrives", Box::new(move || file.metadata().is_ok_and(|m| m.len() == 4096))).await;
	r.raw.send(begin(3)).await.unwrap();
	r.raw.send(chunk(3, 0)).await.unwrap();
	let dir = got.clone();
	wait("the third upload starts", Box::new(move || std::fs::read_dir(&dir).is_ok_and(|d| d.count() == 2))).await;
	r.control.store(false, SeqCst);
	r.raw.send(chunk(3, 1)).await.unwrap();
	settle().await;
	assert_eq!((r.told_old.load(SeqCst), files()), (2, 1));
}

fn status(id: &str, state: State, bytes: u64) -> Status {
	let mut s = Status { id: id.into(), peer: "p".into(), outgoing: true, name: "Oyun".into(), confirmed: true, ..Status::default() };
	(s.state, s.bytes, s.bytes_total) = (state, bytes, Some(100));
	s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_moves_to_the_session_that_is_left() {
	let r = rig("hub").await;
	let mut h = Hub::default();
	for session in [1, 2] {
		h.engines.push(Engine {
			side: Side::Play,
			session,
			peer: "p".into(),
			label: String::new(),
			name: format!("pc {session}"),
			t: r.client.clone(),
			refused: None,
		});
	}
	let c = h.update(Side::Play, 1, status("a", State::Running, 40)).unwrap();
	assert_eq!((c.before, c.sessions, c.peer_name.as_str()), (None, vec![1, 2], "pc 1"));
	// The second window took it over: the first one's goodbye is old news.
	h.update(Side::Play, 2, status("a", State::Running, 50)).unwrap();
	assert!(h.update(Side::Play, 1, status("a", State::Paused(Reason::Disconnected), 40)).is_none());
	// The second one closes, and the engine goes on in the first.
	h.update(Side::Play, 2, status("a", State::Paused(Reason::Disconnected), 60)).unwrap();
	h.engines.retain(|e| e.session == 1);
	let c = h.update(Side::Play, 1, status("a", State::Running, 70)).unwrap();
	assert_eq!((c.before, c.sessions), (Some(State::Paused(Reason::Disconnected)), vec![1]));

	// A report without numbers keeps the last ones.
	let mut bare = status("a", State::Paused(Reason::Paused), 0);
	bare.bytes_total = None;
	let c = h.update(Side::Play, 1, bare).unwrap();
	assert_eq!((c.status.bytes, c.status.bytes_total), (70, Some(100)));

	// As a host this device has its own list, also for the same peer.
	assert!(h.update(Side::Host, 9, status("a", State::Running, 1)).unwrap().before.is_none());
	// The list stays bounded, and what still runs stays in it.
	for i in 0..2 * ROWS {
		h.update(Side::Play, 1, status(&format!("n{i}"), State::Done, 100));
	}
	assert_eq!(h.items.len(), ROWS);
	assert_eq!(h.items.iter().filter(|i| i.status.id == "a").count(), 2);
}

#[test]
fn a_client_takes_unasked_files_from_an_old_host_only() {
	let o = Offer::default();
	assert_eq!(client_accepts(&o, Peer::New), Err(Reason::Refused));
	assert_eq!(client_accepts(&o, Peer::Unknown), Err(Reason::Refused));
	// A target alone is no request: only what this device asked for is.
	let o = Offer { target: Some(std::env::temp_dir().into()), ..o };
	assert_eq!(client_accepts(&o, Peer::New), Err(Reason::Refused));
	// What was asked for goes where it was asked to, whatever the host is.
	let t = client_accepts(&Offer { requested: true, ..o }, Peer::New).unwrap();
	assert_eq!(t.folder, std::env::temp_dir());
	assert!(!t.note.is_empty(), "the drive is remembered");
}

#[test]
fn a_host_keeps_the_target_a_copy_began_with() {
	let home = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("pulsar-target-{}", std::process::id()));
	for d in ["Games", "Other", ".ssh"] {
		std::fs::create_dir_all(home.join(d)).unwrap();
	}
	let accept = |o: &Offer| host_accepts(o, Some(&home), &home.join("own"));
	let folder = |d: &str| crate::files::plain(home.join(d));
	let new = Offer { dest: "Games".into(), folder: true, ..Offer::default() };
	let began = accept(&new).unwrap();
	assert_eq!(began.folder, folder("Games"));
	assert!(!began.note.is_empty());
	let later = Offer { going_on: true, target: Some(began.clone()), ..new.clone() };
	assert_eq!(accept(&later), Ok(began.clone()));
	// The folder for received files may be another one by now.
	let received = Offer { dest: String::new(), ..later.clone() };
	assert_eq!(accept(&received), Ok(began.clone()));
	// Its drive is out: it waits. (The engine says so for a folder that is only gone.)
	let out = Target { note: folder("Games/nothing here").to_str().unwrap().into(), ..began.clone() };
	assert_eq!(accept(&Offer { target: Some(out), ..later.clone() }), Err(Reason::NoDrive));
	let gone = Target { folder: folder("Games/gone"), note: String::new() };
	assert_eq!(accept(&Offer { dest: "Games/gone".into(), target: Some(gone.clone()), ..later.clone() }), Ok(gone));
	// What a client asks for is checked each time, also for a copy that goes on.
	for dest in ["Other", ".ssh", "..", "own"] {
		assert_eq!(accept(&Offer { dest: dest.into(), ..later.clone() }), Err(Reason::Refused), "{dest}");
	}
	assert_eq!(accept(&Offer { dest: "missing".into(), ..new }), Err(Reason::Refused));
	let _ = std::fs::remove_dir_all(&home);
}

/// A question as the engine asks it: its type cannot be made here.
async fn asked(r: &Rig) -> Status {
	let mine = r.dir.join("mine");
	write(mine.join("Oyun/save.dat"), b"old, from the client");
	write(r.home.join("Games/Oyun/save.dat"), b"newer, at the host");
	write(r.home.join("Games/Oyun/mod.txt"), b"only at the host");
	let id = r.client.send(vec![Source::path(mine.join("Oyun"))], "Games");
	r.until(&id, "the question", asks).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_that_exists_is_asked_about() {
	let r = rig("ask").await;
	let there = r.home.join("Games");
	let q = asked(&r).await;
	assert_eq!((q.state, q.question.as_ref().unwrap().folders.as_slice()), (State::Waiting, &["Oyun".to_string()][..]));
	assert_eq!(std::fs::read(there.join("Oyun/save.dat")).unwrap(), b"newer, at the host", "nothing moves before the answer");
	assert!(r.client.answer(&q.id, Existing::Update));
	assert_eq!(r.end(&q.id).await.state, State::Done);
	assert_eq!(std::fs::read(there.join("Oyun/save.dat")).unwrap(), b"old, from the client");
	assert!(there.join("Oyun/mod.txt").is_file(), "an update deletes nothing");

	// The same folder again, as a new copy.
	std::fs::write(r.dir.join("mine/Oyun/save.dat"), b"third").unwrap();
	let id = r.client.send(vec![Source::path(r.dir.join("mine/Oyun"))], "Games");
	r.until(&id, "the question", asks).await;
	assert!(r.client.answer(&id, Existing::NewCopy));
	assert_eq!(r.end(&id).await.state, State::Done);
	assert_eq!(std::fs::read(there.join("Oyun/save.dat")).unwrap(), b"old, from the client");
	assert_eq!(std::fs::read(there.join("Oyun (1)/save.dat")).unwrap(), b"third");

	// Fetching asks here as well, about a folder of this device.
	write(r.dir.join("got/Oyun/save.dat"), b"mine");
	let id = r.client.fetch("Games/Oyun", true, r.dir.join("got"));
	let s = r.until(&id, "the question", asks).await;
	assert!(!s.outgoing);
	r.client.cancel(&id);
	assert_eq!(r.end(&id).await.state, State::Failed(Reason::Cancelled));
	assert_eq!(std::fs::read(r.dir.join("got/Oyun/save.dat")).unwrap(), b"mine");
}

/// What the client may not reach does not become reachable by an update.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_leaves_pulsars_own_files_alone() {
	let r = rig("askown").await;
	let mine = r.dir.join("mine");
	for d in [&mine, &r.home.join("Games")] {
		write(d.join("Oyun/a.txt"), d.to_str().unwrap().as_bytes());
		write(d.join("Oyun/dev.pulsar.app/identity.key"), d.to_str().unwrap().as_bytes());
	}
	// (`source` would leave that folder out; another client need not.)
	let id = r.client.send(vec![Source::path(mine.join("Oyun"))], "Games");
	r.until(&id, "the question", asks).await;
	assert!(r.client.answer(&id, Existing::Update));
	let s = r.end(&id).await;
	assert_eq!(s.state, State::Done);
	let there = r.home.join("Games");
	let is = |p: &str, d: &Path| assert_eq!(std::fs::read(there.join(p)).unwrap(), d.to_str().unwrap().as_bytes(), "{p}");
	is("Oyun/a.txt", &mine);
	is("Oyun/dev.pulsar.app/identity.key", &there);
	assert!(s.problem_count > 0 && s.problems.iter().all(|p| p.reason == Reason::Refused), "{:?}", s.problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_is_told_once_per_session() {
	let r = rig("hubask").await;
	let q = asked(&r).await;
	let mut h = Hub::default();
	// After a restart it is on the list first, without a word.
	h.take_in(Side::Play, 1, [q.clone()].into_iter());
	assert!(h.items[0].status.question.is_none());
	let c = h.update(Side::Play, 1, q.clone()).unwrap();
	assert!(c.asks && c.status.question.is_some());
	let c = h.update(Side::Play, 1, q.clone()).unwrap();
	assert!(!c.asks && !c.answered);
	assert_eq!(serde_json::to_value(View::from(c.status)).unwrap()["question"]["folders"][0], "Oyun");
	// The next session asks again.
	assert!(h.update(Side::Play, 2, q.clone()).unwrap().asks);
	// Two of them: the notice goes with the last one.
	h.update(Side::Play, 2, Status { id: "other".into(), ..q.clone() }).unwrap();
	let answer = |id: &str| Status { id: id.into(), question: None, ..q.clone() };
	assert!(!h.update(Side::Play, 2, answer("other")).unwrap().answered);
	assert!(h.update(Side::Play, 2, answer(&q.id)).unwrap().answered);
	assert!(h.items.iter().all(|i| i.status.question.is_none()));
}

/// A Files window that is closed or minimized leaves its question to a notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_outlives_the_window_that_showed_it() {
	let r = rig("leave").await;
	let q = asked(&r).await;
	let mut h = Hub::default();
	for (session, peer) in [(1, q.peer.as_str()), (2, q.peer.as_str()), (3, "another")] {
		let (peer, name, t) = (peer.into(), format!("pc {session}"), r.client.clone());
		h.engines.push(Engine { side: Side::Play, session, peer, label: String::new(), name, t, refused: None });
	}
	h.update(Side::Play, 1, q.clone());
	assert_eq!(h.question(1), Some(("Oyun".into(), "pc 1".into(), vec![1, 2])));
	assert!(h.question(2).is_some() && h.question(3).is_none(), "every window on that device, and no other");
	// A window that goes is still there for Tauri; another one on the same device shows it as well.
	assert!(on_screen(&[1, 2], None, |s| s == 1));
	assert!(!on_screen(&[1, 2], Some(1), |s| s == 1));
	assert!(on_screen(&[1, 2], Some(1), |_| true));
	h.engines.retain(|e| e.session != 1);
	assert!(h.question(1).is_none(), "its session is over");
	h.update(Side::Play, 2, Status { question: None, ..q });
	assert!(h.question(2).is_none(), "answered");
}

/// The pairing is removed while a copy asks, or is paused: it leaves the list also when the engine had
/// nothing left to report about.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_pairing_leaves_no_question_behind() {
	let r = rig("unpair").await;
	let q = asked(&r).await;
	let mut key = [0u8; 32];
	(0..32).for_each(|i| key[i] = u8::from_str_radix(&q.peer[2 * i..2 * i + 2], 16).unwrap());
	hub().update(Side::Play, 77, q.clone());
	let state = r.dir.join("state/client");
	let heard = Mutex::new(Vec::new());
	forget_stored(&state, Side::Play, &key, false, |session, s| {
		hub().update(Side::Play, session, s.clone());
		heard.lock().unwrap().push((session, s.id, s.state, s.question));
	});
	assert_eq!(*heard.lock().unwrap(), [(77, q.id.clone(), State::Failed(Reason::Cancelled), None)]);
	assert!(transfer::stored(&state).is_empty());
	assert!(hub().open(Side::Play, &q.peer).next().is_none());
	hub().items.retain(|i| i.status.peer != q.peer);
}

/// The app was closed with a question open and a copy half way whose source has a filter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_keeps_questions_and_filters() {
	let r = rig("keep").await;
	let q = asked(&r).await;
	let state = r.dir.join("state/client");
	let left = transfer::stored(&state);
	let s = left.iter().find(|s| s.id == q.id).unwrap().status();
	assert_eq!((s.state, asks(&s)), (State::Waiting, true));
	assert!(transfer::answer(&state, &q.id, Existing::NewCopy), "also without a session");
	// The filter comes back by the source's key.
	let own = r.dir.join("mine/Oyun/other");
	write(own.join("device.json"), b"secret");
	let config = client_config(state, vec![own.clone()], || Peer::New);
	assert!((config.restore)(r.dir.join("mine/Oyun").to_str().unwrap()).is_some());
	assert!((config.restore)(own.to_str().unwrap()).is_none());
}

#[test]
fn a_view_carries_no_long_lists() {
	let mut s = status("a", State::Done, 100);
	s.saved = vec!["one".into(), "two".into()];
	s.folder = Some("here".into());
	let v = serde_json::to_value(View::from(s)).unwrap();
	assert_eq!((v["path"].as_str(), v["saved"].as_array().map(Vec::len)), (Some("one"), Some(0)));
	assert!(v["folder"].is_null());
}
