//! The app's rules around the engine, over a real session on loopback: this file's host and
//! client halves with `serve_with` between them, as `host.rs` and `play/hold.rs` run them.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};

use pulsar_core::service::{send_data, serve_with, DataHandlers, DataMsg};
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
		{
			let n = told_old.clone();
			move || {
				n.fetch_add(1, SeqCst);
			}
		},
	);
	if received {
		let (rules, to) = (config.accept.clone(), dir.join("received"));
		config.accept = Arc::new(move |o| match rules(o) {
			Ok(_) if o.dest.is_empty() => Ok(to.clone()),
			r => r,
		});
	}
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
	let mut config = Config::new(dir.join("state/client"));
	config.on_status = Arc::new({
		let seen = seen.clone();
		move |s| seen.lock().unwrap().push(s)
	});
	let t = Transfers::start(&sess, config).await;
	let (raw, mut raw_rx) = tokio::sync::mpsc::channel(8);
	let looping = tokio::spawn({
		let t = t.clone();
		async move {
			loop {
				tokio::select! {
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
	let (s, filtered) = source(&mine.join("Oyun"), &[mine.join("Oyun/other")]).unwrap();
	assert!(filtered);
	assert!(source(&mine.join("Oyun/other"), &[mine.join("Oyun/other")]).is_none());
	let id = r.client.send(vec![s], "Games");
	assert_eq!(r.end(&id).await.state, State::Done);
	let there = r.home.join("Games/Oyun");
	assert_eq!(std::fs::read(there.join("data/a.bin")).unwrap(), [7; 200_000]);
	assert!(there.join("ğ boş.txt").is_file() && there.join("empty").is_dir());
	assert!(!there.join("other").exists() && !there.join("dev.pulsar.app").exists());

	// The other way: the host keeps its own folder too.
	write(r.home.join("Games/Oyun/dev.pulsar.app/identity.key"), b"secret");
	let into = r.dir.join("got");
	let id = r.client.fetch("Games/Oyun", into.clone());
	let s = r.end(&id).await;
	assert_eq!(s.state, State::Done);
	assert_eq!(s.saved_as.map(|p| std::fs::canonicalize(p).unwrap()), Some(std::fs::canonicalize(into.join("Oyun")).unwrap()));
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
		let id = r.client.fetch(path, r.dir.join("got"));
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
	let id = r.client.fetch("a.txt", r.dir.join("got"));
	r.until(&id, "no control", |s| {
		matches!(s.state, State::Paused(Reason::NoControl) | State::Failed(Reason::NoControl))
	})
	.await;
}

/// The core refuses such a file without a word; `host_config` notices it by the name of the
/// engine's thread for old peers. This fails when that name changes.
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

#[test]
fn an_old_client_is_told_once_per_upload() {
	let mut u = OldUploads::default();
	let mut now = Instant::now();
	let mut step = |u: &mut OldUploads, allowed, after| {
		now += after;
		u.tell(allowed, now)
	};
	let (ms, pause) = (Duration::from_millis(1), OldUploads::BREAK + Duration::from_secs(1));
	// With control nothing is said.
	u.begins();
	assert!(!step(&mut u, true, ms));
	// Cut half way: once, however long the rest takes.
	assert!(step(&mut u, false, ms));
	for _ in 0..60 {
		assert!(!step(&mut u, false, Duration::from_secs(1)));
	}
	// Control is back, and gone again before the end: the same upload.
	assert!(!step(&mut u, true, ms));
	assert!(!step(&mut u, false, ms));
	// The next one, refused from its start.
	assert!(step(&mut u, false, pause));
	assert!(!step(&mut u, false, ms));
	// One that was taken, right after it.
	u.begins();
	assert!(step(&mut u, false, ms));
}

fn status(id: &str, state: State, bytes: u64) -> Status {
	let mut s = waiting_status(transfer::Stored {
		id: id.into(),
		peer: "p".into(),
		outgoing: true,
		name: "Oyun".into(),
		paused: false,
	});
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
		});
	}
	let c = h.update(Side::Play, 1, status("a", State::Running, 40)).unwrap();
	assert_eq!((c.before, c.sessions, c.peer_name.as_str()), (None, vec![1, 2], "pc 1"));
	// The second window took it over: the first one's goodbye is old news.
	h.update(Side::Play, 2, status("a", State::Running, 50)).unwrap();
	assert!(h.update(Side::Play, 1, status("a", State::Paused(Reason::Disconnected), 40)).is_none());
	// The second one closes: go on in the first.
	let gone = status("a", State::Paused(Reason::Disconnected), 60);
	assert!(h.update(Side::Play, 2, gone).unwrap().go_on.is_some());
	// The last one closes: nothing to go on in.
	h.engines.retain(|e| e.session == 1);
	h.update(Side::Play, 1, status("a", State::Running, 70)).unwrap();
	let c = h.update(Side::Play, 1, status("a", State::Paused(Reason::Disconnected), 70)).unwrap();
	assert!(c.go_on.is_none());

	// A report without numbers keeps the last ones.
	let mut bare = status("a", State::Paused(Reason::Paused), 0);
	bare.bytes_total = None;
	let c = h.update(Side::Play, 1, bare).unwrap();
	assert_eq!((c.status.bytes, c.status.bytes_total), (70, Some(100)));

	// The core keeps nothing of a filtered copy: it does not claim to go on later.
	h.passing.insert("f".into());
	let c = h.update(Side::Play, 1, status("f", State::Paused(Reason::Disconnected), 9)).unwrap();
	assert_eq!(c.status.state, State::Failed(Reason::Incomplete));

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
	assert_eq!(client_accepts(Peer::New), Err(Reason::Refused));
	assert_eq!(client_accepts(Peer::Unknown), Err(Reason::Refused));
}
