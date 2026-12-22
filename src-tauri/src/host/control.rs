//! What a client WITHOUT control (`state::has_control`) gets of its requests: the stream itself
//! as it asked for it, but nothing that changes this machine or hands out its data.
//!
//! - [`Start`]: whether a new session is such a client from the start.
//! - [`limit_stream`]: a stream request loses the parts that act on the host (monitor mode,
//!   virtual monitor, window size, muting the speakers).
//! - [`gate_outbound`]: clipboard and file data already queued when control is taken away.
//! - [`CutUploads`]: what is left of an upload when control is taken away.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pulsar_core::service::{DataMsg, StreamReq};
use tokio::sync::mpsc;

use crate::pairing::AuthVia;

/// What decides whether a new session starts without control.
pub(super) struct Start {
	/// The host user blocked the control of this paired device: always without.
	pub blocked: bool,
	/// "Allow without control" on the popup.
	pub allowed_to_watch: bool,
	/// We asked this device to connect back (reverse direction).
	pub reverse_back: bool,
	/// Settings → Security → "Start new connections without control".
	pub setting: bool,
	pub via: AuthVia,
	/// The pre-authorization of the device is for watching only.
	pub preauth_watches: bool,
	/// The device has a live session without control.
	pub live_watches: bool,
	/// The host user blocked, by hand, the pre-authorization / a live session of the device.
	pub preauth_blocked: bool,
	pub live_blocked: bool,
}

impl Start {
	pub(super) fn view_only(&self) -> bool {
		self.blocked
			|| self.allowed_to_watch
			|| (!self.reverse_back && (self.setting || self.inherits(self.live_watches, self.preauth_watches)))
	}

	/// Does it follow a block the host user set by hand (`ConnInfo::blocked`)?
	pub(super) fn by_hand(&self) -> bool {
		self.blocked || (!self.reverse_back && self.inherits(self.live_blocked, self.preauth_blocked))
	}

	fn inherits(&self, live: bool, preauth: bool) -> bool {
		// A device that may only watch must not get control by opening one more session. The
		// host user's Allow on the popup is newer than that, so it counts.
		(live && self.via != AuthVia::Operator) || (preauth && self.via == AuthVia::PreAuth)
	}
}

/// How often a session looks whether its control changed.
const POLL: Duration = Duration::from_millis(500);

/// Take out what acts on the host. Resolution, fps, bitrate, codec, monitor / window choice and
/// the client's own sound stay as asked. (The host's own "mute while streaming" setting is not
/// part of the request.)
fn limit(req: &mut StreamReq) {
	req.adapt = None;
	req.mute_host = false;
}

/// Would [`limit`] change this request?
fn acts_on_host(req: &StreamReq) -> bool {
	req.adapt.is_some() || req.mute_host
}

/// The client's newest request as it sent it.
struct Asked {
	req: StreamReq,
	/// It was carried out with control.
	control: bool,
	/// The copy [`follow`] queued, until it comes back through the session loop.
	queued: Option<StreamReq>,
}

/// Wrap the session's `on_stream`: without control a request goes through [`limit`] first. When
/// control is taken away or given mid-session, a request that acts on the host is carried out
/// again through `again` (the session's restream channel), so the host gets its monitor and
/// speakers back at once, or the client gets what it asked for.
///
/// `host_ordered`: this request is the host's own re-issue of the stored one, not the client's.
pub(super) fn limit_stream(
	mut on_stream: impl FnMut(StreamReq, SocketAddr) + Send + 'static,
	allowed: impl Fn() -> bool + Clone + Send + 'static,
	host_ordered: impl Fn() -> bool + Send + 'static,
	again: mpsc::Sender<StreamReq>,
) -> impl FnMut(StreamReq, SocketAddr) + Send + 'static {
	let asked: Arc<Mutex<Option<Asked>>> = Arc::new(Mutex::new(None));
	tokio::spawn(follow(asked.clone(), allowed.clone(), again));
	move |mut req, addr| {
		let control = allowed();
		{
			let mut slot = asked.lock().unwrap();
			match slot.as_mut() {
				// Ours, coming back: the client may have sent a newer one meanwhile.
				Some(a) if a.queued.as_ref() == Some(&req) => {
					a.queued = None;
					a.control = control;
					req = a.req.clone();
				}
				// The stored request may be a limited one: it never counts as "with control".
				Some(a) if host_ordered() => a.control &= control,
				_ => {
					// A queued copy still on its way must not count as the client's when it arrives.
					let queued = slot.take().and_then(|a| a.queued);
					*slot = Some(Asked { req: req.clone(), control, queued });
				}
			}
		}
		if !control {
			limit(&mut req);
		}
		on_stream(req, addr)
	}
}

/// Queue the client's request again when its control changed. Ends with the session.
async fn follow(
	asked: Arc<Mutex<Option<Asked>>>,
	allowed: impl Fn() -> bool,
	again: mpsc::Sender<StreamReq>,
) {
	loop {
		tokio::time::sleep(POLL).await;
		if again.is_closed() {
			break;
		}
		let control = allowed();
		let mut slot = asked.lock().unwrap();
		let Some(a) = slot.as_mut() else { continue };
		// One copy at a time; when it comes back, control is read again.
		if a.control == control || a.queued.is_some() || !acts_on_host(&a.req) {
			continue;
		}
		// Full: the next round tries again.
		if again.try_send(a.req.clone()).is_ok() {
			tracing::info!(control, "control changed: carrying out the stream request again");
			a.control = control;
			a.queued = Some(a.req.clone());
		}
	}
}

/// Put the session's outbound queue behind its control: clipboard text and file data still
/// waiting when control is taken away are dropped, a waiting folder listing becomes the
/// "no control" one. At most one message is past this point at a time. A cut file transfer
/// still gets its end marker, so the client reports it as failed at once.
pub(super) fn gate_outbound(
	mut rx: mpsc::Receiver<DataMsg>,
	allowed: impl Fn() -> bool + Send + 'static,
) -> mpsc::Receiver<DataMsg> {
	let (tx, out) = mpsc::channel(1);
	tokio::spawn(async move {
		// Room first, then the message: the check below is the last thing before it goes out.
		while let Ok(room) = tx.reserve().await {
			let msg = tokio::select! {
				// The session ended: drop `rx` too, its senders watch for that.
				_ = tx.closed() => break,
				m = rx.recv() => m,
			};
			let Some(msg) = msg else { break };
			let msg = match msg {
				DataMsg::Clipboard(_) | DataMsg::FileChunk { .. } if !allowed() => continue,
				DataMsg::FsEntries { path, .. } if !allowed() => {
					DataMsg::FsEntries { path, entries: crate::fs_browse::no_control() }
				}
				m => m,
			};
			room.send(msg);
		}
	});
	out
}

/// The uploads of one session that were refused or cut because the client has no control. What
/// still arrives of them is dropped, also when control is back before their end, and the client
/// is told once ([`tell`](Self::tell)).
#[derive(Default)]
pub(super) struct CutUploads {
	/// The newest ones by transfer id. A late message of an older one starts nothing: without
	/// its `FileBegin` it is never saved.
	ids: VecDeque<u32>,
	untold: bool,
}

impl CutUploads {
	const KEEP: usize = 64;

	/// Is `m` part of an upload that is not taken? `open` = the uploads under way: without
	/// control they are all cut.
	pub(super) fn drops<T>(&mut self, m: &DataMsg, allowed: bool, open: &mut HashMap<u32, T>) -> bool {
		let (id, begin) = match m {
			DataMsg::FileBegin { id, .. } => (*id, true),
			DataMsg::FileChunk { id, .. } | DataMsg::FileEnd { id } => (*id, false),
			_ => return false,
		};
		// An old client calls every transfer 0, so there a begin is always a new one.
		if begin && (allowed || id == 0) {
			self.ids.retain(|i| *i != id);
		}
		if allowed {
			return self.ids.contains(&id);
		}
		for (id, _) in open.drain() {
			self.cut(id);
		}
		// The end of an upload that is not known (any more) is no news.
		if !matches!(m, DataMsg::FileEnd { .. }) {
			self.cut(id);
		}
		true
	}

	fn cut(&mut self, id: u32) {
		if self.ids.contains(&id) {
			return;
		}
		if self.ids.len() == Self::KEEP {
			self.ids.pop_front();
		}
		self.ids.push_back(id);
		self.untold = true;
	}

	/// Must the client be told now? Once per upload; uploads cut together count as one.
	pub(super) fn tell(&mut self) -> bool {
		std::mem::take(&mut self.untold)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

	/// The client hears once that its upload was cut, and nothing of it is taken afterwards.
	#[test]
	fn a_cut_upload_is_told_once() {
		let begin = |id| DataMsg::FileBegin { id, name: "a".into(), size: 4, chunks: 2 };
		let chunk = |id| DataMsg::FileChunk { id, index: 0, data: vec![1] };
		let end = |id| DataMsg::FileEnd { id };
		let mut c = CutUploads::default();
		let mut open: HashMap<u32, ()> = HashMap::new();
		let mut step = |m: DataMsg, allowed: bool, open: &mut HashMap<u32, ()>| (c.drops(&m, allowed, open), c.tell());
		// With control everything is taken.
		assert_eq!(step(begin(1), true, &mut open), (false, false));
		assert_eq!(step(chunk(1), true, &mut open), (false, false));
		open.extend([(1, ()), (2, ())]);
		// Cut half way: both uploads go, one notice.
		assert_eq!(step(chunk(1), false, &mut open), (true, true));
		assert!(open.is_empty());
		assert_eq!(step(chunk(1), false, &mut open), (true, false));
		assert_eq!(step(chunk(2), false, &mut open), (true, false));
		// Control is back before the end marker: the rest is still dropped, in silence.
		assert_eq!(step(chunk(1), true, &mut open), (true, false));
		assert_eq!(step(end(1), true, &mut open), (true, false));
		// A new upload is taken.
		assert_eq!(step(begin(3), true, &mut open), (false, false));
		assert_eq!(step(end(3), true, &mut open), (false, false));
		// The end marker is the first thing that arrives without control.
		open.insert(4, ());
		assert_eq!(step(end(4), false, &mut open), (true, true));
		// Started without control: told once each, also when a chunk overtakes the begin.
		assert_eq!(step(chunk(5), false, &mut open), (true, true));
		assert_eq!(step(begin(5), false, &mut open), (true, false));
		assert_eq!(step(end(5), false, &mut open), (true, false));
		assert_eq!(step(begin(6), false, &mut open), (true, true));
		// A stray end is no news.
		assert_eq!(step(end(99), false, &mut open), (true, false));
		// An old client: every transfer is 0.
		for _ in 0..2 {
			assert_eq!(step(begin(0), false, &mut open), (true, true));
			assert_eq!(step(chunk(0), false, &mut open), (true, false));
		}
		assert_eq!(step(chunk(0), true, &mut open), (true, false));
		assert_eq!(step(begin(0), true, &mut open), (false, false));
		assert_eq!(step(chunk(0), true, &mut open), (false, false));
		// Other messages are none of its business.
		assert_eq!(step(DataMsg::Unpair, false, &mut open), (false, false));
	}

	#[test]
	fn a_watching_device_gets_no_control_from_another_session() {
		use AuthVia::*;
		let start = |via| Start {
			blocked: false,
			allowed_to_watch: false,
			reverse_back: false,
			setting: false,
			via,
			preauth_watches: false,
			live_watches: false,
			preauth_blocked: false,
			live_blocked: false,
		};
		for via in [Unattended, PreAuth, Paired, Password, Operator] {
			assert!(!start(via).view_only(), "{via:?}: control by default");
			assert!(Start { blocked: true, reverse_back: true, ..start(via) }.view_only());
			assert!(Start { allowed_to_watch: true, ..start(via) }.view_only());
			assert!(Start { setting: true, ..start(via) }.view_only());
			assert!(!Start { setting: true, live_watches: true, reverse_back: true, ..start(via) }.view_only());
			// Another pane of it only watches: only a click on Allow gives this one control.
			assert_eq!(Start { live_watches: true, ..start(via) }.view_only(), via != Operator);
			// Its last session only watched: a new login counts, the pre-authorization does not.
			assert_eq!(Start { preauth_watches: true, ..start(via) }.view_only(), via == PreAuth);
			// Only a block set by hand is passed on as one.
			let watches = Start { setting: true, allowed_to_watch: true, live_watches: true, preauth_watches: true, ..start(via) };
			assert!(!watches.by_hand());
			assert!(Start { blocked: true, ..start(via) }.by_hand());
			assert_eq!(Start { live_blocked: true, ..start(via) }.by_hand(), via != Operator);
			assert_eq!(Start { preauth_blocked: true, ..start(via) }.by_hand(), via == PreAuth);
		}
	}

	fn req() -> StreamReq {
		serde_json::from_value(serde_json::json!({
			"port": 1, "codec": "h265", "encoder": "auto", "width": 1920, "height": 1080, "fps": 120,
			"bitrate_kbps": 30000, "display_idx": 1, "game_mode": true,
			"mute_host": true, "adapt": [960, 1080],
		}))
		.unwrap()
	}

	fn limited() -> StreamReq {
		StreamReq { adapt: None, mute_host: false, ..req() }
	}

	#[test]
	fn only_what_acts_on_the_host_is_taken_out() {
		let mut r = req();
		assert!(acts_on_host(&r));
		limit(&mut r);
		assert_eq!(r, limited());
		assert!(!acts_on_host(&r));
	}

	/// The wrapped handler with a switchable control, and what reached the inner one.
	struct Rig {
		control: Arc<AtomicBool>,
		host: Arc<AtomicBool>,
		seen: Arc<Mutex<Vec<StreamReq>>>,
		handler: Box<dyn FnMut(StreamReq, SocketAddr) + Send>,
		again: mpsc::Receiver<StreamReq>,
	}

	impl Rig {
		fn new(control: bool) -> Self {
			let control = Arc::new(AtomicBool::new(control));
			let host = Arc::new(AtomicBool::new(false));
			let seen: Arc<Mutex<Vec<StreamReq>>> = Default::default();
			let (tx, again) = mpsc::channel(4);
			let handler = limit_stream(
				{
					let seen = seen.clone();
					move |r, _| seen.lock().unwrap().push(r)
				},
				{
					let c = control.clone();
					move || c.load(SeqCst)
				},
				{
					let h = host.clone();
					move || h.load(SeqCst)
				},
				tx,
			);
			Rig { control, host, seen, handler: Box::new(handler), again }
		}
		fn ask(&mut self, r: StreamReq) {
			(self.handler)(r, "127.0.0.1:1".parse().unwrap());
		}
		fn last(&self) -> StreamReq {
			self.seen.lock().unwrap().last().unwrap().clone()
		}
		async fn queued(&mut self) -> Option<StreamReq> {
			tokio::time::timeout(POLL * 4, self.again.recv()).await.ok().flatten()
		}
	}

	#[tokio::test]
	async fn control_decides_what_reaches_the_host() {
		let mut rig = Rig::new(true);
		rig.ask(req());
		assert_eq!(rig.last(), req(), "with control nothing changes");
		// Taken away: the same request comes back and loses its host part.
		rig.control.store(false, SeqCst);
		let r = rig.queued().await.expect("revoking carries the request out again");
		rig.ask(r);
		assert_eq!(rig.last(), limited());
		assert!(rig.queued().await.is_none(), "once per change");
		// A quality change of the client keeps working and stays limited.
		rig.ask(StreamReq { bitrate_kbps: 5000, ..req() });
		assert_eq!(rig.last(), StreamReq { bitrate_kbps: 5000, ..limited() });
		// The host re-issues the stored (limited) request: the client's own is not forgotten.
		rig.host.store(true, SeqCst);
		rig.ask(limited());
		rig.host.store(false, SeqCst);
		rig.control.store(true, SeqCst);
		let r = rig.queued().await.expect("giving control carries it out in full");
		// A newer request of the client overtakes the queued copy: it must win.
		rig.ask(StreamReq { bitrate_kbps: 8000, ..req() });
		rig.ask(r);
		assert_eq!(rig.last(), StreamReq { bitrate_kbps: 8000, ..req() });
	}

	#[tokio::test]
	async fn a_request_that_leaves_the_host_alone_is_not_repeated() {
		let mut rig = Rig::new(true);
		rig.ask(limited());
		rig.control.store(false, SeqCst);
		assert!(rig.queued().await.is_none());
	}

	#[tokio::test]
	async fn queued_data_is_dropped_when_control_goes() {
		let control = Arc::new(AtomicBool::new(true));
		let (tx, rx) = mpsc::channel(256);
		let mut out = gate_outbound(rx, {
			let c = control.clone();
			move || c.load(SeqCst)
		});
		tx.send(DataMsg::Clipboard("first".into())).await.unwrap();
		assert!(matches!(out.recv().await, Some(DataMsg::Clipboard(t)) if t == "first"));
		control.store(false, SeqCst);
		for i in 0..100 {
			tx.send(DataMsg::Clipboard("secret".into())).await.unwrap();
			tx.send(DataMsg::FileChunk { id: 7, index: i, data: vec![1] }).await.unwrap();
		}
		let file = pulsar_core::service::FsEntry { name: "a.txt".into(), dir: false, size: 1, sentinel: false };
		tx.send(DataMsg::FsEntries { path: "docs".into(), entries: vec![file] }).await.unwrap();
		tx.send(DataMsg::FileEnd { id: 7 }).await.unwrap();
		tx.send(DataMsg::Chat("hi".into())).await.unwrap();
		match out.recv().await {
			Some(DataMsg::FsEntries { path, entries }) => {
				assert_eq!(path, "docs");
				assert!(entries.len() == 1 && entries[0].sentinel);
			}
			m => panic!("{m:?}"),
		}
		assert!(matches!(out.recv().await, Some(DataMsg::FileEnd { id: 7 })));
		assert!(matches!(out.recv().await, Some(DataMsg::Chat(_))));
		control.store(true, SeqCst);
		tx.send(DataMsg::Clipboard("again".into())).await.unwrap();
		assert!(matches!(out.recv().await, Some(DataMsg::Clipboard(t)) if t == "again"));
		// The session ends: the senders see their queue closed, idle or not.
		drop(out);
		tokio::time::timeout(Duration::from_secs(5), tx.closed()).await.expect("queue closed");
	}
}
