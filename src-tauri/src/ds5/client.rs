//! Streaming client: drive the physical DualSense from the host's virtual wired DualSense.
//!
//! When the host advertises `FEAT_DS5`, the play loop (`play.rs`) hands each forwarded
//! DualSense to [`Ds5Client::sync`] instead of sending `GamepadSlot` for it. Each pad then
//! gets its own thread that owns a raw HID handle (`ds5::hid`) and a
//! `pulsar_core::input::ds5::pad::Pad`:
//! - pad input → `InputEvent::Ds5Input` (≤ 250 Hz, latest wins);
//! - host `DataMsg::Ds5Output` → state report; host `TAG_DS5` media slots → BT
//!   haptics/speaker reports (a USB pad plays them on its own audio device instead);
//!
//! - host `DataMsg::Ds5Mic` → the pad mic (BT pad mic stream / USB mic capture) →
//!   `TAG_DS5` mic media to the host; a USB pad's haptics + speaker play on its own audio
//!   device. Both live in `client_audio.rs`.
//!
//! - headphones in the pad's jack → the session's audio plays there instead of the client
//!   output, mixed with the host's pad slots (`headset.rs`).
//!
//! Settings (`Ds5Prefs`, Settings → Kontroller → DualSense) apply live through
//! [`set_prefs_all`]; each pad thread runs its own auto-degrade policy (`policy.rs`).
//!
//! Instances are registered per play id so the session loop (`play/hold.rs`) can route
//! host messages to the right pads without new plumbing.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use pulsar_core::input::ds5::degrade::Ds5Prefs;
use pulsar_core::input::ds5::pad::{Pad, PadInput};
use pulsar_core::input::ds5::report::{SetState, PID_DUALSENSE, PID_DUALSENSE_EDGE};
use pulsar_core::input::ds5::wire::{Ds5Media, Ds5Report, Ds5Transport};
use pulsar_core::input::ds5::Ds5Features;
use pulsar_core::service::{DataMsg, InputEvent};

use super::client_audio::{MediaTx, PadAudio};
use super::headset::{notice_keys, notice_text as headset_notice, PadHeadset};
use super::hid::{enumerate, Ds5Device, SdlHid};
use super::policy::{notice_text, PadPolicy};

/// `r` with every control let go — sticks centred, triggers, buttons (PS / touchpad click /
/// mute included) and both touch points up. Motion + timestamps stay as read, so the host
/// sees a pad lying still rather than a jump.
fn released(r: Ds5Report) -> Ds5Report {
	let mut s = r.0;
	s[0..4].fill(0x80); // LX LY RX RY
	s[4] = 0; // L2
	s[5] = 0; // R2
	s[7] = 0x08; // hat neutral, no face buttons
	s[8] = 0; // L1 R1 L2 R2 create options L3 R3
	s[9] = 0; // PS, touchpad click, mute (+ Edge paddles / Fn)
	s[32] |= 0x80; // touch point 0 lifted
	s[36] |= 0x80; // touch point 1 lifted
	Ds5Report(s)
}

/// Least gap between two `Ds5Input` sends (250 Hz).
const INPUT_GAP: Duration = Duration::from_millis(4);
/// Send the input at least this often even if unchanged (keepalive, like `GamepadSlot`).
const INPUT_KEEPALIVE: Duration = Duration::from_secs(1);

enum Cmd {
	Output(SetState),
	Media(Ds5Media),
	Prefs(Ds5Prefs),
	Mic(bool),
}

/// The user's DualSense settings (pushed by the UI with `set_ds5_settings`).
static PREFS: Mutex<Option<Ds5Prefs>> = Mutex::new(None);

/// Current settings (defaults until the UI pushed them). `PULSAR_DS5=0` forces the
/// passthrough off.
pub fn prefs() -> Ds5Prefs {
	let mut p = PREFS.lock().unwrap().unwrap_or_default();
	if std::env::var("PULSAR_DS5").as_deref() == Ok("0") {
		p.enabled = false;
	}
	p
}

/// New settings from the UI: stored for the next session and applied to every running
/// pad (features, jitter buffer, auto-degrade; `Ds5Caps` re-sent). The master switch
/// takes effect on the next connection.
pub fn set_prefs_all(p: Ds5Prefs) {
	*PREFS.lock().unwrap() = Some(p);
	for c in registry().lock().unwrap().values() {
		let mut inner = c.0.lock().unwrap();
		inner.prefs = p;
		for t in inner.pads.values() {
			let _ = t.tx.send(Cmd::Prefs(p));
		}
	}
}

struct PadThread {
	uuid: String,
	tx: Sender<Cmd>,
	stop: Arc<AtomicBool>,
}

impl Drop for PadThread {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Relaxed);
	}
}

struct Inner {
	/// Forwarded slot → its pad thread.
	pads: HashMap<u8, PadThread>,
	input_tx: tokio::sync::mpsc::Sender<InputEvent>,
	data_tx: Option<tokio::sync::mpsc::Sender<DataMsg>>,
	prefs: Ds5Prefs,
	play_id: u64,
	media_tx: MediaTx,
}

/// The DualSense passthrough state of one play session. Cheap to clone.
#[derive(Clone)]
pub struct Ds5Client(Arc<Mutex<Inner>>);

fn registry() -> &'static Mutex<HashMap<u64, Ds5Client>> {
	static R: OnceLock<Mutex<HashMap<u64, Ds5Client>>> = OnceLock::new();
	R.get_or_init(Default::default)
}

impl Ds5Client {
	/// Create and register for play session `play_id`.
	pub fn register(
		play_id: u64,
		input_tx: tokio::sync::mpsc::Sender<InputEvent>,
		prefs: Ds5Prefs,
	) -> Self {
		let c = Self(Arc::new(Mutex::new(Inner {
			pads: HashMap::new(),
			input_tx,
			data_tx: None,
			prefs,
			play_id,
			media_tx: MediaTx::default(),
		})));
		registry().lock().unwrap().insert(play_id, c.clone());
		c
	}

	/// Drop the session's pads (each thread stops and leaves its pad reset).
	pub fn unregister(play_id: u64) {
		release_claims(play_id);
		if let Some(c) = registry().lock().unwrap().remove(&play_id) {
			c.0.lock().unwrap().pads.clear();
		}
		crate::play_notice::take(play_id);
	}

	/// The session's client→host DataMsg queue (created after the reader starts).
	pub fn set_data_tx(play_id: u64, tx: tokio::sync::mpsc::Sender<DataMsg>) {
		if let Some(c) = registry().lock().unwrap().get(&play_id) {
			c.0.lock().unwrap().data_tx = Some(tx);
		}
	}

	/// The session's client→host raw payload path (pad mic media). Call from the session
	/// loop (inside the tokio runtime).
	pub fn set_media_sender(play_id: u64, sender: pulsar_core::SessionSender) {
		if let Some(c) = registry().lock().unwrap().get(&play_id) {
			super::client_audio::connect_media(&c.0.lock().unwrap().media_tx, sender);
		}
	}

	/// The forwarded DualSenses this tick: `(uuid, forwarded slot, HID path)`. Starts a pad
	/// thread for each new one and stops those that are gone or moved slots. Returns the
	/// uuids actually driven here, so the caller skips `GamepadSlot` only for those.
	pub fn sync(&self, pads: &[(String, u8, Option<CString>)]) -> Vec<String> {
		let mut inner = self.0.lock().unwrap();
		let me = inner.play_id;
		inner
			.pads
			.retain(|slot, t| pads.iter().any(|(u, s, _)| u == &t.uuid && s == slot));
		let mut driven = Vec::new();
		for (uuid, slot, path) in pads {
			let Some(dev) = find_device(path.as_ref()) else {
				continue;
			};
			// One physical pad, one driver: with two sessions open (two hosts) both wanted
			// the same DualSense and their output reports fought (lightbar flicker,
			// 2026-11-11). The newest session that wants the pad drives it; older ones let
			// go until it releases.
			if !claim_pad(dev.path.as_bytes(), me) {
				inner.pads.remove(slot);
				continue;
			}
			if inner.pads.get(slot).is_some_and(|t| &t.uuid == uuid) {
				driven.push(uuid.clone());
				continue;
			}
			let (tx, rx) = std::sync::mpsc::channel();
			let stop = Arc::new(AtomicBool::new(false));
			let ctx = PadCtx {
				slot: *slot,
				uuid: uuid.clone(),
				dev,
				rx,
				stop: stop.clone(),
				input_tx: inner.input_tx.clone(),
				data_tx: inner.data_tx.clone(),
				prefs: inner.prefs,
				play_id: inner.play_id,
				media_tx: inner.media_tx.clone(),
			};
			if std::thread::Builder::new()
				.name(format!("ds5-pad-{slot}"))
				.spawn(move || ctx.run())
				.is_ok()
			{
				inner.pads.insert(
					*slot,
					PadThread {
						uuid: uuid.clone(),
						tx,
						stop,
					},
				);
				driven.push(uuid.clone());
			}
		}
		driven
	}
}

/// How long a session's want for a pad stays valid without being renewed by `sync`
/// (the play loop calls `sync` at least ~1 Hz with its keepalive).
const CLAIM_TTL: Duration = Duration::from_secs(3);

/// HID path (lowercased) → play id → when that session last asked to drive the pad.
fn wants() -> &'static Mutex<HashMap<Vec<u8>, HashMap<u64, Instant>>> {
	static W: OnceLock<Mutex<HashMap<Vec<u8>, HashMap<u64, Instant>>>> = OnceLock::new();
	W.get_or_init(Default::default)
}

/// Record that `play_id` wants the pad at `path`; true when it is the one to drive it
/// (the newest live session that wants it).
fn claim_pad(path: &[u8], play_id: u64) -> bool {
	claim_at(&mut wants().lock().unwrap(), path, play_id, Instant::now())
}

fn claim_at(
	w: &mut HashMap<Vec<u8>, HashMap<u64, Instant>>,
	path: &[u8],
	play_id: u64,
	now: Instant,
) -> bool {
	let e = w.entry(path.to_ascii_lowercase()).or_default();
	e.insert(play_id, now);
	e.retain(|_, t| now.saturating_duration_since(*t) < CLAIM_TTL);
	e.keys().max() == Some(&play_id)
}

/// A session ended: drop all its wants so an older session can take the pad back.
fn release_claims(play_id: u64) {
	let mut w = wants().lock().unwrap();
	for e in w.values_mut() {
		e.remove(&play_id);
	}
	w.retain(|_, e| !e.is_empty());
}

/// Route a host `Ds5Output` to the pad at `slot` of play session `play_id`.
pub fn on_output(play_id: u64, slot: u8, report: &[u8]) {
	let Some(s) = SetState::from_bytes(report) else {
		return;
	};
	send(play_id, slot, Cmd::Output(s));
}

/// Route a `TAG_DS5` media payload (the whole session payload, tag included).
pub fn on_media(play_id: u64, payload: &[u8]) {
	if let Some(m @ Ds5Media::Slot { slot, .. }) = Ds5Media::decode(payload) {
		send(play_id, slot, Cmd::Media(m));
	}
}

/// Route a host `Ds5Mic` to the pad at `slot`.
pub fn on_mic(play_id: u64, slot: u8, on: bool) {
	send(play_id, slot, Cmd::Mic(on));
}

/// How many pads the passthrough drives in play session `play_id`.
fn pad_count(play_id: u64) -> usize {
	registry()
		.lock()
		.unwrap()
		.get(&play_id)
		.map_or(0, |c| c.0.lock().unwrap().pads.len())
}

fn send(play_id: u64, slot: u8, cmd: Cmd) {
	let reg = registry().lock().unwrap();
	if let Some(c) = reg.get(&play_id) {
		if let Some(t) = c.0.lock().unwrap().pads.get(&slot) {
			let _ = t.tx.send(cmd);
		}
	}
}

/// The HID device for SDL's pad path; falls back to the only DualSense when SDL gave no
/// path (non-hidapi driver).
fn find_device(path: Option<&CString>) -> Option<Ds5Device> {
	let devs: Vec<Ds5Device> = enumerate()
		.into_iter()
		.filter(|d| d.product_id == PID_DUALSENSE || d.product_id == PID_DUALSENSE_EDGE)
		.collect();
	if let Some(p) = path {
		if let Some(d) = devs
			.iter()
			.find(|d| d.path.as_bytes().eq_ignore_ascii_case(p.as_bytes()))
		{
			return Some(d.clone());
		}
	}
	(devs.len() == 1).then(|| devs[0].clone())
}

/// Pads (uuid) whose vibration test pulse waits for their pad thread
/// (`controllers::apply_rumble` hands it over: SDL must not write to a passthrough pad).
fn test_pulses() -> &'static Mutex<HashSet<String>> {
	static T: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
	T.get_or_init(Default::default)
}

/// Play the Controllers vibration test on a passthrough pad.
pub fn request_test_pulse(uuid: &str) {
	test_pulses().lock().unwrap().insert(uuid.to_string());
}

fn take_test_pulse(uuid: &str) -> bool {
	test_pulses().lock().unwrap().remove(uuid)
}

/// How long the vibration test runs (as `controllers::TEST_RUMBLE_MS`).
const TEST_PULSE: Duration = Duration::from_millis(500);

/// What the pad applies: the policy's features, minus HD haptics while the pad's
/// vibration strength is "off" (`controllers::rumble_level`; the motors are scaled by
/// `Pad::set_rumble_level`).
fn with_level(mut f: Ds5Features, rumble_level: u8) -> Ds5Features {
	if rumble_level == 0 {
		f.haptics = false;
	}
	f
}

struct PadCtx {
	uuid: String,
	slot: u8,
	dev: Ds5Device,
	rx: Receiver<Cmd>,
	stop: Arc<AtomicBool>,
	input_tx: tokio::sync::mpsc::Sender<InputEvent>,
	data_tx: Option<tokio::sync::mpsc::Sender<DataMsg>>,
	prefs: Ds5Prefs,
	play_id: u64,
	media_tx: MediaTx,
}

impl PadCtx {
	fn send_caps(&self, slot: u8, caps: pulsar_core::input::ds5::Ds5Features) {
		if let Some(tx) = &self.data_tx {
			let _ = tx.try_send(DataMsg::Ds5Caps {
				slot,
				transport: self.dev.transport,
				features: caps,
			});
		}
	}

	fn run(self) {
		let slot = self.slot;
		let mut hid = match SdlHid::open(&self.dev) {
			Ok(h) => h,
			Err(e) => {
				tracing::warn!(slot, "ds5 client: open failed: {e}");
				return;
			}
		};
		// The pad mic starts off: it streams only while the host says a game has the mic
		// open (`Ds5Mic`, see client_audio.rs) and the policy allows it.
		let feats = Ds5Features {
			mic: false,
			..self.prefs.features()
		};
		let (mut pad, pad_features) = match Pad::open(&mut hid, self.dev.transport, feats) {
			Ok(p) => p,
			Err(e) => {
				tracing::warn!(slot, "ds5 client: init failed: {e}");
				return;
			}
		};
		// Network jitter: by default start after ~64 ms of slots, cap at ~256 ms (the first
		// WAN test overflowed and underran the local-bridge sized 8-slot FIFO).
		let (pre, max) = self.prefs.jitter_slots();
		pad.set_jitter_buffer(pre, max);
		let mut policy = PadPolicy::new(self.prefs, self.dev.transport, &pad, Instant::now());
		// The per-pad Controllers settings (vibration strength, disabled), re-read every loop.
		let mut level = crate::controllers::rumble_level(&self.uuid);
		let mut disabled = crate::controllers::is_controller_disabled(&self.uuid);
		let mut test_until: Option<Instant> = None;
		pad.set_rumble_level(level);
		pad.set_features(with_level(policy.features(), level));
		// Haptics off from the start: play their energy as classic rumble right away.
		pad.set_rumble_fallback(policy.fallback());
		tracing::info!(slot, transport = ?self.dev.transport, "ds5 client: driving pad");
		self.send_caps(slot, policy.caps());
		if let Some(tx) = &self.data_tx {
			for (id, data) in pad_features {
				if id == 0x05 || id == 0x20 {
					let _ = tx.try_send(DataMsg::Ds5Feature { slot, id, data });
				}
			}
		}
		let mut audio = PadAudio::new(slot, &self.dev, self.media_tx.clone());
		audio.set_jitter_ms(self.prefs.jitter_ms);
		let mut headset =
			PadHeadset::new(self.play_id, slot, self.uuid.clone(), self.dev.transport);
		let mut buf = [0u8; 600];
		let mut latest: Option<Ds5Report> = None;
		let mut sent: Option<(Ds5Report, Instant)> = None;
		let mut last_log = Instant::now();
		// Media arrival jitter (diagnostics): slots per window and the longest gap.
		let (mut media_n, mut media_gap_max, mut media_last) =
			(0u32, Duration::ZERO, None::<Instant>);
		while !self.stop.load(Ordering::Relaxed) {
			let now_level = crate::controllers::rumble_level(&self.uuid);
			if now_level != level {
				level = now_level;
				pad.set_rumble_level(level);
				pad.set_features(with_level(policy.features(), level));
			}
			let now_disabled = crate::controllers::is_controller_disabled(&self.uuid);
			if now_disabled && !disabled {
				// Disabled in Controllers: stop what the game left running on the pad.
				pad.release(true, true, false);
			}
			disabled = now_disabled;
			// Vibration test: full motors scaled by the pad's level (masked when rumble is
			// off), then stopped.
			if take_test_pulse(&self.uuid) && !disabled {
				let mut s = SetState::default();
				s.set_rumble(255, 255);
				pad.set_output(s);
				test_until = Some(Instant::now() + TEST_PULSE);
			}
			if test_until.is_some_and(|t| Instant::now() >= t) {
				test_until = None;
				pad.release(false, true, false);
			}
			while let Ok(cmd) = self.rx.try_recv() {
				match cmd {
					// A disabled pad gets nothing from the host (as on the SDL path).
					Cmd::Output(_) | Cmd::Media(_) if disabled => {}
					Cmd::Output(s) => {
						// The volume-bar label takes the pad's colour: only what reaches the pad.
						let mut shown = s;
						shown.mask(&policy.features());
						headset.on_host_state(&shown);
						pad.set_output(s);
					}
					Cmd::Media(Ds5Media::Slot {
						haptics, speaker, ..
					}) => {
						let now = Instant::now();
						if let Some(t) = media_last {
							media_gap_max = media_gap_max.max(now - t);
						}
						media_last = Some(now);
						media_n += 1;
						policy.on_media(
							now,
							speaker.is_some(),
							haptics.is_some_and(|h| h.iter().any(|&b| b != 0)),
						);
						// Any transport, whichever way the slot's audio is played below.
						pad.feed_rumble_fallback(haptics.as_ref());
						let feats = with_level(policy.features(), level);
						if headset.on_host_slot(haptics, speaker.as_ref(), &feats) {
							// Mixed into the headset stream (session audio + pad speaker).
						} else if !audio.on_slot(haptics, speaker.clone(), &feats)
							&& self.dev.transport == Ds5Transport::Bt
						{
							pad.push_slot(haptics, speaker);
						}
					}
					Cmd::Media(_) => {}
					Cmd::Prefs(p) => {
						policy.set_prefs(p);
						let (pre, max) = p.jitter_slots();
						pad.set_jitter_buffer(pre, max);
						audio.set_jitter_ms(p.jitter_ms);
						// Masking only stops new effects; `set_features` also releases the
						// triggers / rumble / LEDs in force when one is turned off.
						pad.set_features(with_level(policy.features(), level));
						pad.set_rumble_fallback(policy.fallback());
						self.send_caps(slot, policy.caps());
					}
					Cmd::Mic(on) => audio.mic.on_host(on),
				}
			}
			// Mic on/off follows the host + what the policy allows (mic shed = not allowed).
			audio.tick(&mut pad, &with_level(policy.allowed(), level));
			policy.set_mic_live(audio.pad_mic());
			let was_shed =
				policy.headset() == pulsar_core::input::ds5::headset::Route::Shed;
			if let Some(change) = policy.tick(Instant::now(), &mut pad) {
				pad.set_features(with_level(policy.features(), level));
				pad.set_rumble_fallback(policy.fallback());
				self.send_caps(slot, policy.caps());
				crate::play_notice::push(self.play_id, notice_text(change));
			}
			// Headphones in the jack: session audio to the pad (or silent while shed).
			let was_routed = headset.routed();
			let switches = headset.tick(
				policy.headset(),
				&mut pad,
				&mut audio,
				&with_level(policy.features(), level),
			);
			for k in notice_keys(&switches, was_routed, was_shed) {
				crate::play_notice::push(
					self.play_id,
					headset_notice(k, slot, pad_count(self.play_id)),
				);
			}
			policy.set_headset_live(headset.routed());
			let wait = pad.poll(Instant::now(), &mut hid);
			match hid.read_timeout(&mut buf, wait.as_millis().clamp(0, 2) as i32) {
				Ok(0) => {}
				Ok(n) => {
					policy.on_input(Instant::now());
					match pad.on_input(&buf[..n]) {
						Some(PadInput::State(s)) => {
							crate::controllers::set_ds5_input(&self.dev.path, &s);
							headset.on_state(&s);
							latest = Ds5Report::from_usb_input(&s);
						}
						Some(PadInput::Mic(opus)) => audio.on_pad_mic(opus),
						None => {}
					}
				}
				Err(e) => {
					tracing::warn!(slot, "ds5 client: pad read failed ({e}); stopping");
					break;
				}
			}
			// Focus gate (focus_gate.rs): while another app is focused — or this session's menu
			// is open (the pad drives the menu then, like the other pads in play.rs) — the host
			// gets this pad as released (keepalive keeps repeating it); host output still plays.
			// A pad disabled in Controllers is held released too.
			let hold = disabled
				|| !crate::focus_gate::pad_forward_allowed()
				|| crate::focus_gate::overlay_open(self.play_id);
			let gated = hold.then(|| latest.map(released)).flatten();
			if let Some(r) = gated.or(latest) {
				let due = match sent {
					Some((last, at)) => {
						at.elapsed() >= INPUT_GAP && (last != r || at.elapsed() >= INPUT_KEEPALIVE)
					}
					None => true,
				};
				if due
					&& self
						.input_tx
						.try_send(InputEvent::Ds5Input { slot, report: r })
						.is_ok()
				{
					sent = Some((r, Instant::now()));
				}
			}
			if last_log.elapsed() > Duration::from_secs(10) {
				last_log = Instant::now();
				tracing::info!(
					slot,
					stats = ?pad.stats(),
					media_slots = media_n,
					media_gap_max_ms = media_gap_max.as_millis() as u64,
					audio = ?audio.counters(),
					headset = headset.routed(),
					headset_slots = headset.slots,
					"ds5 client"
				);
				media_n = 0;
				media_gap_max = Duration::ZERO;
			}
		}
		// The host's virtual pad keeps its last input: let every control go there first, so
		// a button held when this session stops driving (tab switch, pad handed to another
		// session) doesn't stay pressed on that host.
		if let Some(r) = sent.map(|(r, _)| r) {
			let _ = self.input_tx.try_send(InputEvent::Ds5Input {
				slot,
				report: released(r),
			});
		}
		// Leave the pad clean: triggers off, no rumble.
		// Every feature on so the reset reaches the pad, except the mic: a BT pad left
		// streaming its mic sends mic-carrying input reports that SDL's own driver
		// misreads as random button presses once we let go (2026-11-11).
		pad.set_features(Ds5Features {
			mic: false,
			..Ds5Features::all()
		});
		pad.release(true, true, false);
		let _ = pad.poll(Instant::now() + Duration::from_millis(10), &mut hid);
		crate::controllers::clear_ds5_input(&self.dev.path);
		tracing::info!(slot, "ds5 client: pad released");
	}
}

#[cfg(test)]
mod focus_tests {
	use super::released;
	use pulsar_core::input::ds5::report::STATE_LEN;
	use pulsar_core::input::ds5::wire::Ds5Report;

	#[test]
	fn released_report_lets_every_control_go() {
		let mut s = [0u8; STATE_LEN];
		s[0..4].copy_from_slice(&[0x00, 0xff, 0x10, 0xe0]); // sticks deflected
		s[4] = 0xff; // L2
		s[5] = 0x80; // R2
		s[6] = 0x42; // sequence counter
		s[7] = 0x20 | 0x02; // cross + hat right
		s[8] = 0x03; // L1 R1
		s[9] = 0x01; // PS
		s[15] = 0x55; // gyro byte
		s[32] = 0x05; // touch 0 down (bit 7 clear)
		s[36] = 0x86; // touch 1 already up
		let r = released(Ds5Report(s)).0;
		assert_eq!(&r[0..4], &[0x80; 4]);
		assert_eq!((r[4], r[5]), (0, 0));
		assert_eq!(r[7], 0x08, "hat neutral, no face buttons");
		assert_eq!((r[8], r[9]), (0, 0));
		assert_eq!(r[32] & 0x80, 0x80);
		assert_eq!(r[36], 0x86);
		assert_eq!((r[6], r[15]), (0x42, 0x55), "counter + motion untouched");
		assert_eq!(released(Ds5Report(r)).0, r, "idempotent");
	}
}

#[cfg(test)]
mod claim_tests {
	use super::*;

	#[test]
	fn newest_session_drives_the_pad_and_the_older_one_takes_it_back() {
		let mut w = HashMap::new();
		let t0 = Instant::now();
		assert!(claim_at(&mut w, b"HID#A", 1, t0));
		// A second session wants the same pad (path case differs): it wins, 1 lets go.
		assert!(claim_at(&mut w, b"hid#a", 2, t0));
		assert!(!claim_at(&mut w, b"HID#A", 1, t0 + Duration::from_millis(500)));
		// Another pad is independent.
		assert!(claim_at(&mut w, b"HID#B", 1, t0));
		// Session 2 stops asking (closed): after the TTL session 1 drives again.
		assert!(claim_at(&mut w, b"HID#A", 1, t0 + CLAIM_TTL + Duration::from_millis(1)));
	}
}
