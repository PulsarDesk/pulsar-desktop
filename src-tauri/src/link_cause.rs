//! Where a viewed session's connection trouble comes from: this computer's own link to its router,
//! or somewhere past it. While the picture has trouble (packets lost for good, a round trip far
//! too long) the router is pinged twice a second. The renderer shows the answer under its
//! "recovering connection" notice (stdin `linkcause <cause>`), so the person knows what to fix.
//!
//! Nothing is sent while the session runs well, except one ping at the start: a router that never
//! answers pings can't be told from a lost one, so its silence counts only after an answer.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Time between two pings during trouble.
const EVERY: Duration = Duration::from_millis(500);
/// The pings judged: the last 5 s.
const WINDOW: usize = 10;
/// Trouble comes in bursts: it is over after this long without a new one.
const QUIET: Duration = Duration::from_secs(10);
/// A router answers in 1-10 ms, over a busy Wi-Fi in some tens. From here on it is the link.
const SLOW_MS: f32 = 100.0;
/// This many slow or lost pings blame the own link (one can be chance).
const BAD: usize = 2;
/// This many pings without more than one bad clear it.
const ENOUGH: usize = 6;
/// A session round trip from here on, and this many times the usual one, is trouble.
const RTT_MIN_MS: f32 = 200.0;
const RTT_FACTOR: f32 = 4.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Side {
	/// This computer's link to its router.
	Own,
	/// The internet, or the other computer's side.
	Beyond,
}

/// What the pings say (`None` = lost), nothing while they don't settle it. The own link stays
/// blamed for the rest of the trouble: a bad Wi-Fi is fine between two bursts.
fn judge(pings: &VecDeque<Option<f32>>, answers: bool, before: Option<Side>) -> Option<Side> {
	if before == Some(Side::Own) {
		return before;
	}
	let bad = pings.iter().filter(|p| p.map_or(answers, |ms| ms >= SLOW_MS)).count();
	let answered = pings.iter().flatten().count();
	if bad >= BAD {
		Some(Side::Own)
	} else if answered >= ENOUGH {
		Some(Side::Beyond)
	} else {
		before
	}
}

/// The renderer's word for it. On Wi-Fi the advice depends on the band.
fn word(side: Option<Side>, wifi: bool, band: Option<&str>) -> &'static str {
	match side {
		None => "none",
		Some(Side::Beyond) => "beyond",
		Some(Side::Own) if !wifi => "wired",
		Some(Side::Own) if band == Some("2.4") => "wifi24",
		Some(Side::Own) => "wifi",
	}
}

pub(crate) struct LinkCause {
	last: Mutex<Option<Instant>>,
	wake: tokio::sync::Notify,
}

impl LinkCause {
	/// Watch one session; it ends with the returned value. `say` gets each new word.
	pub(crate) fn start(say: impl Fn(&str) + Send + 'static) -> Arc<Self> {
		let me = Arc::new(Self { last: Mutex::new(None), wake: tokio::sync::Notify::new() });
		tokio::spawn(run(Arc::downgrade(&me), say));
		me
	}

	/// The picture just had trouble.
	pub(crate) fn trouble(&self) {
		*self.last.lock().unwrap() = Some(Instant::now());
		self.wake.notify_one();
	}

	/// A round trip of the session; `usual` is its median.
	pub(crate) fn rtt(&self, ms: f32, usual: f32) {
		if is_trouble(ms, usual) {
			self.trouble();
		}
	}

	fn busy(&self) -> bool {
		self.last.lock().unwrap().is_some_and(|t| t.elapsed() < QUIET)
	}
}

impl Drop for LinkCause {
	fn drop(&mut self) {
		self.wake.notify_one();
	}
}

fn is_trouble(ms: f32, usual: f32) -> bool {
	ms >= RTT_MIN_MS && ms >= usual * RTT_FACTOR
}

async fn run(watch: Weak<LinkCause>, say: impl Fn(&str)) {
	let mut answers = crate::net_detail::gateway_ping().await.is_some();
	loop {
		// Asleep until the first trouble; a look every few seconds notices the session's end.
		loop {
			let Some(w) = watch.upgrade() else { return };
			if w.busy() {
				break;
			}
			let _ = tokio::time::timeout(Duration::from_secs(5), w.wake.notified()).await;
		}
		// The network may have changed since: read the adapter (and the router) again.
		let link = tokio::spawn(crate::net_detail::network_detail());
		let (mut pings, mut side) = (VecDeque::with_capacity(WINDOW), None);
		let mut said = "none";
		let mut detail = None;
		let mut link = Some(link);
		loop {
			match watch.upgrade() {
				None => return,
				Some(w) if !w.busy() => break,
				_ => {}
			}
			let at = Instant::now();
			let ping = crate::net_detail::gateway_ping().await;
			answers |= ping.is_some();
			if pings.len() == WINDOW {
				pings.pop_front();
			}
			pings.push_back(ping);
			if link.as_ref().is_some_and(|l| l.is_finished()) {
				detail = link.take().unwrap().await.ok().flatten();
			}
			side = judge(&pings, answers, side);
			// Which advice to give needs the adapter; the other answer does not.
			if side != Some(Side::Own) || link.is_none() {
				let (wifi, band) = detail.as_ref().map_or((false, None), |d| d.wifi_band());
				let now = word(side, wifi, band);
				if now != said {
					tracing::info!(cause = now, ?pings, "connection trouble: which side");
					say(now);
					said = now;
				}
			}
			tokio::time::sleep(EVERY.saturating_sub(at.elapsed())).await;
		}
		if said != "none" {
			say("none");
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn p(v: &[f32]) -> VecDeque<Option<f32>> {
		// 0 = lost.
		v.iter().map(|&ms| (ms > 0.0).then_some(ms)).collect()
	}

	#[test]
	fn the_router_tells_whose_side_it_is() {
		// The hotel Wi-Fi of 2026-12-27: 3-488 ms to its own router.
		assert_eq!(judge(&p(&[3.0, 120.0, 8.0, 488.0]), true, None), Some(Side::Own));
		assert_eq!(judge(&p(&[4.0, 0.0, 5.0, 0.0]), true, None), Some(Side::Own));
		assert_eq!(judge(&p(&[2.0, 3.0, 2.0, 4.0, 3.0, 2.0]), true, None), Some(Side::Beyond));
		// One slow ping is chance, and a few good ones prove nothing yet.
		assert_eq!(judge(&p(&[2.0, 300.0, 2.0]), true, None), None);
		assert_eq!(judge(&p(&[2.0, 3.0]), true, None), None);
		assert_eq!(judge(&p(&[2.0, 300.0, 2.0, 2.0, 3.0, 4.0, 2.0]), true, None), Some(Side::Beyond));
	}

	#[test]
	fn a_router_that_never_answers_says_nothing() {
		assert_eq!(judge(&p(&[0.0; 10]), false, None), None);
	}

	#[test]
	fn the_own_link_stays_blamed_between_bursts() {
		assert_eq!(judge(&p(&[2.0; 10]), true, Some(Side::Own)), Some(Side::Own));
		// The other way round it is corrected.
		assert_eq!(judge(&p(&[2.0, 300.0, 400.0]), true, Some(Side::Beyond)), Some(Side::Own));
	}

	#[test]
	fn the_advice_fits_the_link() {
		assert_eq!(word(None, true, None), "none");
		assert_eq!(word(Some(Side::Beyond), true, Some("2.4")), "beyond");
		assert_eq!(word(Some(Side::Own), true, Some("2.4")), "wifi24");
		assert_eq!(word(Some(Side::Own), true, Some("5")), "wifi");
		assert_eq!(word(Some(Side::Own), true, None), "wifi");
		assert_eq!(word(Some(Side::Own), false, None), "wired");
	}

	#[test]
	fn only_a_round_trip_far_over_the_usual_one_is_trouble() {
		assert!(is_trouble(500.0, 40.0));
		assert!(!is_trouble(150.0, 5.0));
		assert!(!is_trouble(280.0, 250.0));
	}

	/// Real pings, with trouble reported all along: `LINK_CAUSE_EXPECT` is the answer that has to
	/// come. For a Linux box whose link was made bad (`tc qdisc add dev eth0 root netem ...`).
	#[tokio::test]
	#[ignore = "needs a link in a known state"]
	async fn a_real_link_is_judged() {
		let want = std::env::var("LINK_CAUSE_EXPECT").unwrap();
		let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
		let t0 = Instant::now();
		let watch = LinkCause::start(move |c| tx.send((c.to_string(), t0.elapsed())).unwrap());
		let mut got = None;
		while got.is_none() && t0.elapsed() < Duration::from_secs(15) {
			watch.trouble();
			got = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await.ok().flatten();
		}
		println!("{got:?}");
		assert_eq!(got.map(|g| g.0), Some(want));
		// Without new trouble it is taken back.
		let end = tokio::time::timeout(QUIET + Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
		assert_eq!(end.0, "none");
	}
}
