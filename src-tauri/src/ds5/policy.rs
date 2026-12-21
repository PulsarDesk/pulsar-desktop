//! Per-pad DualSense settings + automatic feature shedding ("automatic shedding") on the
//! streaming client. The policy itself is pure and lives in
//! `pulsar_core::input::ds5::degrade`; this wires it to one pad thread (`client.rs`).
//!
//! - `Off` = the feature is off.
//! - `Otomatik` (Auto) = on, sheddable while the Bluetooth link is weak (speaker → mic →
//!   HD haptics; shed haptics keep the motors going as classic rumble).
//! - `On` = always on, never shed.
//!
//! The headset route ("Controller headset jack", `headset.rs`) is shed last, after speaker,
//! mic and haptics. Shed, the session audio goes silent; it never falls back to the client
//! output while the headphones are in (maintainer's rule: no sound anywhere else). Note that
//! with the route on, shedding speaker or haptics does not shrink the BT reports (the Opus
//! frame carries the session audio anyway); the order is the maintainer's priority.

use std::time::{Duration, Instant};

use pulsar_core::input::ds5::degrade::{
	Change, Degrader, Ds5Prefs, LinkMonitor, Shed, WARMUP_WINDOWS, WINDOW,
};
use pulsar_core::input::ds5::headset::Route;
use pulsar_core::input::ds5::pad::Pad;
use pulsar_core::input::ds5::wire::Ds5Transport;
use pulsar_core::input::ds5::Ds5Features;

pub struct PadPolicy {
	prefs: Ds5Prefs,
	deg: Degrader,
	mon: LinkMonitor,
	bt: bool,
	/// Whether the pad mic is actually streaming (a game on the host has it open and it is
	/// allowed; `client_audio.rs` decides). Only a live mic counts as in use for shedding.
	mic_live: bool,
	/// Session audio is flowing to the pad's headset jack.
	headset_live: bool,
	/// Windows seen so far (the first [`WARMUP_WINDOWS`] are not judged).
	windows: u32,
	/// When the host last sent pad-speaker audio / non-silent haptics. Shedding a feature
	/// that is not flowing gains nothing (and its notice would mislead).
	speaker_at: Option<Instant>,
	haptics_at: Option<Instant>,
}

/// A speaker / haptics stream counts as flowing for this long after its last frame.
const LIVE_FOR: Duration = WINDOW.saturating_mul(2);

impl PadPolicy {
	pub fn new(prefs: Ds5Prefs, transport: Ds5Transport, pad: &Pad, now: Instant) -> Self {
		Self {
			prefs,
			deg: Degrader::new(),
			mon: LinkMonitor::new(now, pad.stats()),
			bt: transport == Ds5Transport::Bt,
			mic_live: false,
			headset_live: false,
			windows: 0,
			speaker_at: None,
			haptics_at: None,
		}
	}

	/// What the user's settings allow now, minus shed features (`mic` = the mic may stream
	/// when the host asks for it).
	pub fn allowed(&self) -> Ds5Features {
		self.deg.features(&self.prefs)
	}

	/// The features the pad applies now (`mic` only while it is live).
	pub fn features(&self) -> Ds5Features {
		let mut f = self.allowed();
		f.mic &= self.mic_live;
		f
	}

	/// What the settings and auto-degrade allow for the headset route.
	pub fn headset(&self) -> Route {
		self.deg.headset(&self.prefs)
	}

	/// The headset route started or stopped carrying session audio.
	pub fn set_headset_live(&mut self, live: bool) {
		self.headset_live = live;
	}

	/// One host media slot arrived: `speaker` = it carried pad-speaker audio, `haptics` = its
	/// haptics frame was not silent.
	pub fn on_media(&mut self, now: Instant, speaker: bool, haptics: bool) {
		if speaker {
			self.speaker_at = Some(now);
		}
		if haptics {
			self.haptics_at = Some(now);
		}
	}

	/// The pad mic started or stopped streaming.
	pub fn set_mic_live(&mut self, live: bool) {
		self.mic_live = live;
	}

	/// What to tell the host (`Ds5Caps`): the allowed set, so the host asks for the mic
	/// only if it may stream. While haptics are shed but rumble is on, the host keeps
	/// sending haptics: the client turns their energy into rumble.
	pub fn caps(&self) -> Ds5Features {
		let mut f = self.allowed();
		f.haptics |= self.fallback();
		f
	}

	/// Haptics are off (shed by auto-degrade OR turned off by the user) and rumble allowed:
	/// the haptics stream is played as classic rumble. Games that render vibration only as
	/// haptics audio (Ghost of Tsushima) otherwise give no vibration at all with HD haptics
	/// off (reported 2026-12-21).
	pub fn fallback(&self) -> bool {
		!self.allowed().haptics && self.prefs.rumble.enabled()
	}

	/// Settings changed live.
	pub fn set_prefs(&mut self, prefs: Ds5Prefs) {
		// A jitter-buffer-only edit leaves auto-degrade's window counters alone.
		let mut was = self.prefs;
		was.jitter_ms = prefs.jitter_ms;
		self.prefs = prefs;
		if was != prefs {
			self.deg.reconcile(&prefs);
		}
	}

	pub fn on_input(&mut self, now: Instant) {
		self.mon.on_input(now);
	}

	/// Call every loop; returns a shed/restore step when one happened (BT pads only: a
	/// USB pad's audio does not go over HID).
	pub fn tick(&mut self, now: Instant, pad: &mut Pad) -> Option<Change> {
		let max_write = pad.take_window_max_write_us();
		let w = self.mon.tick(now, pad.stats(), max_write)?;
		self.windows = self.windows.saturating_add(1);
		if !self.bt || self.windows <= WARMUP_WINDOWS {
			return None;
		}
		let flowing = |at: Option<Instant>| at.is_some_and(|t| now.saturating_duration_since(t) < LIVE_FOR);
		let f = self.prefs.features();
		let live = Ds5Features {
			mic: self.mic_live,
			speaker: f.speaker && flowing(self.speaker_at),
			haptics: f.haptics && flowing(self.haptics_at),
			..f
		};
		let c = self
			.deg
			.on_window_with_headset(&w, &self.prefs, live, self.headset_live);
		if let Some(c) = c {
			tracing::info!(?c, window = ?w, "ds5 client: auto-degrade");
		}
		c
	}
}

/// The user notice for a shed/restore step.
pub fn notice_text(c: Change) -> &'static str {
	let key = match (c.feature, c.shed) {
		(Shed::Speaker, true) => "ds5.shed.speaker",
		(Shed::Mic, true) => "ds5.shed.mic",
		(Shed::Haptics, true) => "ds5.shed.haptics",
		(Shed::Speaker, false) => "ds5.restore.speaker",
		(Shed::Mic, false) => "ds5.restore.mic",
		(Shed::Haptics, false) => "ds5.restore.haptics",
		(Shed::Headset, true) => "ds5.shed.headset",
		(Shed::Headset, false) => "ds5.restore.headset",
	};
	crate::i18n::t(key)
}

#[cfg(test)]
mod tests {
	use super::*;
	use pulsar_core::input::ds5::degrade::{Mode, WINDOW};
	use pulsar_core::input::ds5::pad::HidIo;

	struct Io;
	impl HidIo for Io {
		fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
			Ok(buf.len())
		}
		fn get_feature(&mut self, id: u8, len: usize) -> std::io::Result<Vec<u8>> {
			let mut v = vec![0; len];
			v[0] = id;
			Ok(v)
		}
	}

	fn pad(t: Ds5Transport) -> Pad {
		Pad::open(&mut Io, t, Ds5Features::all()).unwrap().0
	}

	#[test]
	fn off_features_and_closed_mic_stay_off() {
		let p = Ds5Prefs {
			leds: Mode::Off,
			..Default::default()
		};
		let pad = pad(Ds5Transport::Bt);
		let pol = PadPolicy::new(p, Ds5Transport::Bt, &pad, Instant::now());
		let f = pol.features();
		assert!(!f.leds && !f.mic);
		assert!(f.triggers && f.haptics && f.speaker && f.rumble);
		assert!(!pol.fallback());
	}

	#[test]
	fn shed_haptics_keep_host_haptics_for_the_rumble_fallback() {
		let p = Ds5Prefs {
			speaker: Mode::Off,
			..Default::default()
		};
		let mut pad = pad(Ds5Transport::Bt);
		let t0 = Instant::now();
		let mut pol = PadPolicy::new(p, Ds5Transport::Bt, &pad, t0);
		// No input for whole windows = a bad link (after the warm-up); speaker is off and
		// the mic is not live, so haptics go first.
		let mut change = None;
		for i in 1..=2 + WARMUP_WINDOWS {
			pol.on_media(t0 + WINDOW * i, false, true);
			change = pol.tick(t0 + WINDOW * i, &mut pad).or(change);
		}
		let c = change.expect("shed after two bad windows");
		assert_eq!((c.feature, c.shed), (Shed::Haptics, true));
		assert!(!pol.features().haptics);
		assert!(pol.fallback());
		assert!(pol.caps().haptics, "the host keeps sending haptics frames");
		// Rumble off: no fallback, the host can stop haptics.
		pol.set_prefs(Ds5Prefs {
			rumble: Mode::Off,
			..p
		});
		assert!(!pol.fallback() && !pol.caps().haptics);
		// Auto-degrade off restores everything.
		pol.set_prefs(Ds5Prefs {
			auto_degrade: false,
			..p
		});
		assert!(pol.features().haptics);
	}

	#[test]
	fn headset_is_shed_after_everything_else() {
		let mut pad = pad(Ds5Transport::Bt);
		let t0 = Instant::now();
		let mut pol = PadPolicy::new(Ds5Prefs::default(), Ds5Transport::Bt, &pad, t0);
		pol.set_headset_live(true);
		pol.set_mic_live(true);
		let mut order = Vec::new();
		for i in 1..=WARMUP_WINDOWS + 10 {
			pol.on_media(t0 + WINDOW * i, true, true);
			if let Some(c) = pol.tick(t0 + WINDOW * i, &mut pad) {
				order.push(c.feature);
			}
		}
		assert_eq!(
			order,
			vec![Shed::Speaker, Shed::Mic, Shed::Haptics, Shed::Headset]
		);
		assert_eq!(pol.headset(), Route::Shed);
		pol.set_prefs(Ds5Prefs {
			headset: Mode::Off,
			..Default::default()
		});
		assert_eq!(pol.headset(), Route::Off);
	}

	#[test]
	fn streams_that_are_not_flowing_are_not_shed() {
		let mut pad = pad(Ds5Transport::Bt);
		let t0 = Instant::now();
		let mut pol = PadPolicy::new(Ds5Prefs::default(), Ds5Transport::Bt, &pad, t0);
		// The game never opens the pad speaker: haptics (flowing) go first, not the speaker.
		let mut change = None;
		for i in 1..=2 + WARMUP_WINDOWS {
			pol.on_media(t0 + WINDOW * i, false, true);
			change = pol.tick(t0 + WINDOW * i, &mut pad).or(change);
		}
		let c = change.expect("shed after two bad windows");
		assert_eq!((c.feature, c.shed), (Shed::Haptics, true));
	}

	#[test]
	fn haptics_off_arms_the_rumble_fallback_from_the_start() {
		let p = Ds5Prefs {
			haptics: Mode::Off,
			..Default::default()
		};
		let pad = pad(Ds5Transport::Usb);
		let pol = PadPolicy::new(p, Ds5Transport::Usb, &pad, Instant::now());
		assert!(pol.fallback(), "default rumble plays the haptics as rumble");
		assert!(pol.caps().haptics && !pol.features().haptics);
	}

	#[test]
	fn a_jitter_only_change_keeps_the_sheds() {
		let mut pad = pad(Ds5Transport::Bt);
		let t0 = Instant::now();
		let p = Ds5Prefs::default();
		let mut pol = PadPolicy::new(p, Ds5Transport::Bt, &pad, t0);
		for i in 1..=2 + WARMUP_WINDOWS {
			pol.on_media(t0 + WINDOW * i, true, true);
			pol.tick(t0 + WINDOW * i, &mut pad);
		}
		assert!(!pol.features().speaker, "speaker shed");
		pol.set_prefs(Ds5Prefs { jitter_ms: 200, ..p });
		assert!(!pol.features().speaker, "still shed");
	}

	#[test]
	fn usb_pads_never_shed() {
		let mut pad = pad(Ds5Transport::Usb);
		let t0 = Instant::now();
		let mut pol = PadPolicy::new(Ds5Prefs::default(), Ds5Transport::Usb, &pad, t0);
		for i in 1..=6 {
			assert!(pol.tick(t0 + WINDOW * i, &mut pad).is_none());
		}
	}

	#[test]
	fn notice_keys_exist() {
		for f in [Shed::Speaker, Shed::Mic, Shed::Haptics, Shed::Headset] {
			for shed in [true, false] {
				let t = notice_text(Change { feature: f, shed });
				assert!(t.contains("Bluetooth"), "{t}");
			}
		}
	}
}
