//! Host side of device pairing: the trust store of paired client keys, the auth decision
//! that consults it, the `PairRequest` / `Unpair` handler and the Settings → Security
//! commands that list and revoke paired devices.
//!
//! A paired client is identified by its STATIC X25519 public key (`Session::peer_pubkey`) —
//! the same no-MITM-safe identity same-device pre-auth (`auth::preauth`) is keyed on, never
//! the spoofable relay id. Its post-quantum identity (`Session::peer_pq_key`) is bound to the
//! pairing when it pairs, or at the next connection the pairing lets in; from then on the key counts only
//! together with it. Pairing is authorized once, never silently: a session that proved
//! a password / one-time password pairs at once; any other session (let in by the operator's
//! Allow, pre-authorized, unattended), and any session without control, first gets a
//! pairing-specific Allow/Deny popup.
//!
//! A paired key skips the password and the Allow/Deny popup on later connections. It does
//! NOT skip the host's 2FA: with Settings → Security → 2FA on, a paired device still sends
//! the authenticator code (the safer default — pairing replaces the first factor, not both).
//!
//! "Block control" on a paired device is stored with it ([`set_block`]): every session of that
//! key starts without control, however it got in, until the host user allows it again. A device
//! that pairs after it was blocked by hand takes the block along ([`add_in`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use pulsar_core::service::{Credential, DataMsg};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

/// One trusted client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PairedDevice {
	/// The client's static X25519 public key, lowercase hex (64 chars).
	pub key: String,
	/// The client's display name at pairing time (its `PairRequest`).
	#[serde(default)]
	pub name: String,
	/// The peer label at pairing time (relay id "482 913 056" or a direct address).
	#[serde(default)]
	pub id: String,
	/// Epoch ms.
	#[serde(default)]
	pub paired_at: u64,
	/// Epoch ms of the last connection the pairing let in (0 = never since pairing).
	#[serde(default)]
	pub last_seen: u64,
	/// Hash of the client's post-quantum (ML-DSA-87) identity, lowercase hex
	/// (`pulsar_core::pq::key_hash`), bound on the first post-quantum connection the
	/// pairing let in. Once set, the X25519 key alone no longer passes: a quantum attacker
	/// who forged it still lacks this signing key. Empty = not bound yet (older client).
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub pq: String,
	/// The host user blocked its control: its sessions may only watch, until allowed again.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub blocked: bool,
	/// Linux Wayland: the portal's restore token of the monitor the host user shared with this
	/// device, so its next connection shows that monitor without the dialog. Goes with the
	/// pairing. Empty = the dialog asks.
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub screen: String,
}

/// The paired-devices list as stored in `<app_config_dir>/paired_devices.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TrustStore {
	#[serde(default)]
	pub devices: Vec<PairedDevice>,
	/// Blocked devices that unpaired THEMSELVES. Not trusted; kept so that a client cannot shed
	/// the block by unpairing. A list of its own: a Pulsar that does not know it trusts nobody
	/// in it. The host user allows or removes them like the paired ones.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub left_blocked: Vec<PairedDevice>,
}

/// Hex form of a public key (the store's key).
pub(crate) fn key_hex(key: &[u8; 32]) -> String {
	key.iter().map(|b| format!("{b:02x}")).collect()
}

/// Longest name / label kept per entry (a client chooses its name).
const NAME_MAX: usize = 64;
/// Most paired devices kept; pairing one more drops the least recently seen.
const MAX_DEVICES: usize = 64;

fn clip(s: &str) -> String {
	s.trim().chars().filter(|c| !c.is_control()).take(NAME_MAX).collect()
}

impl TrustStore {
	/// Read the store; a missing or corrupt file is an empty store (nobody trusted).
	pub fn load(path: &Path) -> Self {
		std::fs::read_to_string(path)
			.ok()
			.and_then(|raw| serde_json::from_str(&raw).ok())
			.unwrap_or_default()
	}

	pub fn save(&self, path: &Path) {
		if let Some(dir) = path.parent() {
			let _ = std::fs::create_dir_all(dir);
		}
		if let Ok(json) = serde_json::to_string_pretty(self) {
			crate::util::atomic_write_json(path, &json);
		}
	}

	pub fn is_trusted(&self, key: &[u8; 32]) -> bool {
		self.is_trusted_pq(key, None, false)
	}

	/// Like [`is_trusted`](Self::is_trusted), also checking the bound post-quantum identity:
	/// a device with one bound passes only with that same `pq` (`strict`), or — not strict,
	/// e.g. the tests — with any.
	pub fn is_trusted_pq(&self, key: &[u8; 32], pq: Option<&[u8; 32]>, strict: bool) -> bool {
		let k = key_hex(key);
		self.devices.iter().any(|d| {
			d.key == k && (!strict || d.pq.is_empty() || pq.is_some_and(|p| key_hex(p) == d.pq))
		})
	}

	/// Trust `key` with the post-quantum identity its client has now (or refresh both and its
	/// name/label if it already is). Returns true when it was new. Pairing again is how a device
	/// whose identity changed gets back in.
	pub fn add(&mut self, key: &[u8; 32], pq: Option<&[u8; 32]>, name: &str, id: &str, now_ms: u64) -> bool {
		let k = key_hex(key);
		let pq = pq.map(key_hex).unwrap_or_default();
		if let Some(d) = self.devices.iter_mut().find(|d| d.key == k) {
			if !name.trim().is_empty() {
				d.name = clip(name);
			}
			d.id = clip(id);
			if d.pq != pq {
				d.screen.clear();
			}
			d.pq = pq;
			return false;
		}
		// Pairing again does not lift the block.
		let left = self.left_blocked.len();
		self.left_blocked.retain(|d| d.key != k);
		let blocked = self.left_blocked.len() != left;
		if self.devices.len() >= MAX_DEVICES {
			if let Some(i) = self
				.devices
				.iter()
				.enumerate()
				.min_by_key(|(_, d)| (d.blocked, d.last_seen.max(d.paired_at)))
				.map(|(i, _)| i)
			{
				self.devices.remove(i);
			}
		}
		self.devices.push(PairedDevice {
			key: k,
			name: clip(name),
			id: clip(id),
			paired_at: now_ms,
			last_seen: 0,
			pq,
			blocked,
			screen: String::new(),
		});
		true
	}

	/// Stop trusting the key given as hex. Returns true when an entry was removed.
	pub fn remove_hex(&mut self, key_hex: &str) -> bool {
		let k = key_hex.trim().to_ascii_lowercase();
		let before = self.devices.len() + self.left_blocked.len();
		self.devices.retain(|d| d.key != k);
		self.left_blocked.retain(|d| d.key != k);
		self.devices.len() + self.left_blocked.len() != before
	}

	/// The device asked to be forgotten: stop trusting it, but keep a block the host user set.
	pub fn leave(&mut self, key: &[u8; 32]) -> bool {
		let k = key_hex(key);
		let Some(i) = self.devices.iter().position(|d| d.key == k) else { return false };
		let mut d = self.devices.remove(i);
		d.screen.clear();
		if d.blocked {
			self.left_blocked.push(d);
		}
		true
	}

	/// Did the host user block the control of this key?
	pub fn is_blocked(&self, key: &[u8; 32]) -> bool {
		let k = key_hex(key);
		self.devices.iter().any(|d| d.key == k && d.blocked) || self.left_blocked.iter().any(|d| d.key == k)
	}

	/// Is there an entry for this key, trusted or only blocked?
	pub fn is_listed(&self, key: &[u8; 32]) -> bool {
		self.is_trusted(key) || self.is_blocked(key)
	}

	/// Block / allow the control of a listed device. Returns whether that changed anything.
	pub fn set_blocked(&mut self, key: &[u8; 32], on: bool) -> bool {
		if !self.is_listed(key) || self.is_blocked(key) == on {
			return false;
		}
		let k = key_hex(key);
		// Allowed and not paired: nothing left to keep.
		self.left_blocked.retain(|d| d.key != k);
		if let Some(d) = self.devices.iter_mut().find(|d| d.key == k) {
			d.blocked = on;
		}
		true
	}

	/// The remembered screen share of a device that is trusted right now.
	#[cfg(any(target_os = "linux", test))]
	pub fn screen(&self, key: &[u8; 32], pq: Option<&[u8; 32]>) -> Option<String> {
		let k = key_hex(key);
		let d = self.devices.iter().find(|d| d.key == k)?;
		(self.is_trusted_pq(key, pq, true) && !d.screen.is_empty()).then(|| d.screen.clone())
	}

	/// Remember (or, with `None`, forget) the screen share of a device that is trusted right now.
	/// Returns whether that changed anything.
	#[cfg(any(target_os = "linux", test))]
	pub fn set_screen(&mut self, key: &[u8; 32], pq: Option<&[u8; 32]>, token: Option<String>) -> bool {
		if !self.is_trusted_pq(key, pq, true) {
			return false;
		}
		let k = key_hex(key);
		let token = token.unwrap_or_default();
		match self.devices.iter_mut().find(|d| d.key == k) {
			Some(d) if d.screen != token => {
				d.screen = token;
				true
			}
			_ => false,
		}
	}

	/// Stamp a connection the pairing let in.
	pub fn touch(&mut self, key: &[u8; 32], now_ms: u64) -> bool {
		self.touch_pq(key, now_ms, None)
	}

	/// [`touch`](Self::touch), binding `pq` (the client's post-quantum identity) when the
	/// device has none bound yet.
	pub fn touch_pq(&mut self, key: &[u8; 32], now_ms: u64, pq: Option<&[u8; 32]>) -> bool {
		let k = key_hex(key);
		match self.devices.iter_mut().find(|d| d.key == k) {
			Some(d) => {
				d.last_seen = now_ms;
				if d.pq.is_empty() {
					if let Some(p) = pq {
						d.pq = key_hex(p);
					}
				}
				true
			}
			None => false,
		}
	}
}

// ---------------------------------------------------------------------------
// The auth decision (pure, unit-tested)
// ---------------------------------------------------------------------------

/// The first step of the host's auth decision for an incoming session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gate {
	/// Unattended access is on: no password asked.
	Open,
	/// Same-device pre-auth (a live or very recent authorized session from this key).
	PreAuth,
	/// A paired key: no password, no popup.
	Paired,
	/// This peer is locked out for wrong guesses: reject without a popup.
	Locked,
	/// Ask: up-front password, then the Allow/Deny popup raced against the password prompt.
	Challenge,
}

/// Decide how an incoming session is authorized. A paired key is checked BEFORE the
/// per-peer lockout: the lockout throttles password guesses (keyed on the relay id or
/// address), and a paired device guesses nothing — so a stranger's wrong guesses under a
/// shared address can't lock a paired device out. An unpaired peer gets the lockout as before.
pub(crate) fn gate(require_auth: bool, preauthorized: bool, paired: bool, locked: bool) -> Gate {
	if !require_auth {
		Gate::Open
	} else if preauthorized {
		Gate::PreAuth
	} else if paired {
		Gate::Paired
	} else if locked {
		Gate::Locked
	} else {
		Gate::Challenge
	}
}

/// What let an accepted session in — drives the 2FA and the pairing decisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthVia {
	Unattended,
	PreAuth,
	Paired,
	/// The one-time password or the persistent connect password.
	Password,
	/// The host user clicked Allow on the popup.
	Operator,
}

/// Does an up-front password attempt authorize the session? `otp_consumed` = it proved the
/// one-time password AND that code was still current (consumed atomically); `configured` =
/// the host has at least one password. A wrong (or empty) attempt never does.
pub(crate) fn password_ok(cred: Credential, otp_consumed: bool, configured: bool) -> bool {
	configured
		&& match cred {
			Credential::Fixed => true,
			Credential::OneTime => otp_consumed,
			_ => false,
		}
}

/// Must this session also send the 2FA code? Only when 2FA is on, and not for a session
/// the host user approved on the popup (a human vouched for it) or a pre-authorized 2nd
/// pane of a device that already passed it. A PAIRED device still sends it.
pub(crate) fn needs_totp(via: AuthVia, totp_on: bool) -> bool {
	totp_on && matches!(via, AuthVia::Unattended | AuthVia::Paired | AuthVia::Password)
}

/// [`needs_totp`] for a device: one whose key just sent a right code is not asked again
/// (`twofa::proved`). Its address plays no part.
pub(crate) fn asks_totp(via: AuthVia, secret: &str, device: Option<crate::twofa::DeviceKey>) -> bool {
	needs_totp(via, !secret.is_empty()) && !crate::twofa::proved(device, secret)
}

/// How the host answers a `PairRequest`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PairDecision {
	/// Trust the key now: this session proved a password / OTP (or is already paired —
	/// re-pairing only refreshes the name).
	Accept,
	/// Ask the host user on a pairing popup first.
	AskOperator,
}

/// `control` = the session may act on this machine now (`state::has_control`). A paired device
/// comes back without a password, so a client that may only watch cannot pair itself. `paired` =
/// its key is trusted right now: a revoked one that is still connected cannot pair itself again.
pub(crate) fn pair_decision(via: AuthVia, control: bool, paired: bool) -> PairDecision {
	match via {
		AuthVia::Password if !control => PairDecision::AskOperator,
		AuthVia::Paired if !paired => PairDecision::AskOperator,
		AuthVia::Password | AuthVia::Paired => PairDecision::Accept,
		AuthVia::Operator | AuthVia::PreAuth | AuthVia::Unattended => PairDecision::AskOperator,
	}
}

// ---------------------------------------------------------------------------
// The app's store (file-backed)
// ---------------------------------------------------------------------------

/// Serializes read-modify-write of the store file.
static STORE_LOCK: Mutex<()> = Mutex::new(());

fn store_path(app: &AppHandle) -> PathBuf {
	crate::util::data_dir(app).join("paired_devices.json")
}

fn now_ms() -> u64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map(|d| d.as_millis() as u64)
		.unwrap_or(0)
}

/// Is this client key paired with this host?
pub(crate) fn is_paired(app: &AppHandle, key: &[u8; 32], pq: Option<&[u8; 32]>) -> bool {
	let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	TrustStore::load(&store_path(app)).is_trusted_pq(key, pq, true)
}

/// The Wayland screen share remembered for this paired client (`None` = the dialog asks).
#[cfg(target_os = "linux")]
pub(crate) fn screen(app: &AppHandle, key: &[u8; 32], pq: Option<&[u8; 32]>) -> Option<String> {
	let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	TrustStore::load(&store_path(app)).screen(key, pq)
}

/// Remember what the portal answered for this client, if it is (still) paired: a revoke while the
/// dialog was open leaves nothing behind.
#[cfg(target_os = "linux")]
pub(crate) fn set_screen(app: &AppHandle, key: &[u8; 32], pq: Option<&[u8; 32]>, token: Option<String>) {
	let path = store_path(app);
	let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let mut s = TrustStore::load(&path);
	if s.set_screen(key, pq, token) {
		s.save(&path);
	}
}

/// Keys of clients that once proved the connect password or a 2FA code here (same format as
/// the paired devices). They get NO access from it: only their own guess budget
/// (`auth::throttle`), so strangers' wrong guesses never lock out the owner's devices.
fn known_path(app: &AppHandle) -> PathBuf {
	crate::util::data_dir(app).join("known_clients.json")
}

pub(crate) fn is_known(app: &AppHandle, key: &[u8; 32]) -> bool {
	let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	TrustStore::load(&known_path(app)).is_trusted(key)
}

pub(crate) fn note_known(app: &AppHandle, key: &[u8; 32]) {
	let path = known_path(app);
	let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let mut s = TrustStore::load(&path);
	s.add(key, None, "", "", now_ms());
	s.touch(key, now_ms());
	s.save(&path);
}

/// Stamp `last_seen` for a connection the pairing let in.
pub(crate) fn touch(app: &AppHandle, key: &[u8; 32], pq: Option<&[u8; 32]>) {
	let path = store_path(app);
	let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let mut s = TrustStore::load(&path);
	if s.touch_pq(key, now_ms(), pq) {
		s.save(&path);
	}
}

fn add(app: &AppHandle, key: &[u8; 32], pq: Option<&[u8; 32]>, name: &str, id: &str) {
	add_in(&store_path(app), &app.state::<crate::state::AppState>().active, key, pq, name, id, |_| true);
	note_added(app, id);
}

/// Trust `key`, with the post-quantum identity `pq`, in the store at `path` when `may` (told whether
/// this very device is trusted already) says so.
/// When the host user blocked the device by hand before, the block is stored with it and covers
/// all its sessions from now on. All under the lock [`set_block`] takes: a click on "Block control"
/// at this moment is either seen here or finds the device paired.
fn add_in(
	path: &Path,
	active: &Mutex<HashMap<u64, crate::state::ConnInfo>>,
	key: &[u8; 32],
	pq: Option<&[u8; 32]>,
	name: &str,
	id: &str,
	may: impl FnOnce(bool) -> bool,
) -> bool {
	let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let mut s = TrustStore::load(path);
	if !may(s.is_trusted_pq(key, pq, true)) {
		return false;
	}
	s.add(key, pq, name, id, now_ms());
	if crate::state::blocked_by_hand(active, key) || crate::auth::preauth::blocked(key) {
		s.set_blocked(key, true);
		crate::state::set_control(active, key, false);
	}
	s.save(path);
	true
}

/// Trust `key` when its session may pair without asking. Decided and stored under one lock, so a
/// revoke happens before it (and is seen) or after it (and removes the key again).
fn add_unasked(
	app: &AppHandle,
	(key, pq): &crate::twofa::DeviceKey,
	name: &str,
	id: &str,
	via: AuthVia,
	control: impl Fn() -> bool,
) -> bool {
	let added = add_in(&store_path(app), &app.state::<crate::state::AppState>().active, key, pq.as_ref(), name, id, |paired| {
		pair_decision(via, control(), paired) == PairDecision::Accept
	});
	if added {
		note_added(app, id);
	}
	added
}

fn note_added(app: &AppHandle, id: &str) {
	tracing::info!(%id, "pairing: client key trusted");
	let _ = app.emit("paired-devices-changed", ());
	let _ = app.emit("connections-changed", ());
	crate::seat::trust_changed();
}

/// The host user removes the device: its block goes too.
fn remove(app: &AppHandle, key_hex: &str) -> bool {
	forget(app, key_hex, |s| s.remove_hex(key_hex))
}

fn forget(app: &AppHandle, key_hex: &str, take: impl FnOnce(&mut TrustStore) -> bool) -> bool {
	let path = store_path(app);
	let removed = {
		let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
		let mut s = TrustStore::load(&path);
		let removed = take(&mut s);
		if removed {
			s.save(&path);
		}
		let path = known_path(app);
		let mut known = TrustStore::load(&path);
		if known.remove_hex(key_hex) {
			known.save(&path);
		}
		removed
	};
	if removed {
		// Revocation must also end the short pre-auth grace for this key, or a reconnect
		// within `preauth::RECENT_TTL` would still skip the password.
		if let Some(k) = parse_key(key_hex) {
			crate::auth::preauth::forget_recent(&k);
			// What it copies here stops, and nothing of it is kept to go on with.
			crate::transfers::forget(app, crate::transfers::Side::Host, &k);
		}
		tracing::info!("pairing: client key revoked");
		let _ = app.emit("paired-devices-changed", ());
		crate::seat::trust_changed();
	}
	removed
}

/// Keys the host user revoked, and when (see [`end_if_revoked`]).
static REVOKED: LazyLock<Mutex<HashMap<[u8; 32], Instant>>> = LazyLock::new(Default::default);

fn mark_revoked(key: &[u8; 32]) {
	REVOKED.lock().unwrap_or_else(|e| e.into_inner()).insert(*key, Instant::now());
}

/// Was the device revoked at or after `began`? A session that began connecting then does not
/// come in on anything it proved: neither at the 2FA prompt nor after it.
pub(crate) fn revoked_since(key: &[u8; 32], began: Instant) -> bool {
	let g = REVOKED.lock().unwrap_or_else(|e| e.into_inner());
	g.get(key).is_some_and(|at| *at >= began)
}

/// End every live session of a revoked device, control first: nothing it still sends counts.
fn end_sessions(app: &AppHandle, key: &[u8; 32]) {
	let state = app.state::<crate::state::AppState>();
	let sids = crate::state::take_control(&state.active, key);
	crate::auth::preauth::forget(key);
	let mut incoming = state.incoming.lock().unwrap();
	for sid in sids {
		if let Some((peer, stop)) = incoming.remove(&sid) {
			tracing::info!(%peer, sid, "pairing revoked: ending the session");
			let _ = stop.send(());
		}
	}
}

/// A session just listed as live that began connecting at `began`: end it when its device was
/// revoked since (a 2FA prompt can take a minute). A revoke after this call finds it listed.
pub(crate) fn end_if_revoked(app: &AppHandle, key: Option<&[u8; 32]>, began: Instant) {
	if let Some(k) = key.filter(|k| revoked_since(k, began)) {
		end_sessions(app, k);
	}
}

/// Did the host user block the control of the device with this key?
pub(crate) fn is_blocked(app: &AppHandle, key: Option<&[u8; 32]>) -> bool {
	let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	key.is_some_and(|k| TrustStore::load(&store_path(app)).is_blocked(k))
}

/// A session was just listed as live: apply a block set while it was being let in, and tell the
/// Connections window how it starts. (`set_block` changes the store and the live sessions under
/// the same lock, so one of the two finds this session.)
pub(crate) fn session_listed(app: &AppHandle, key: Option<&[u8; 32]>) {
	if let Some(k) = key {
		let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
		if TrustStore::load(&store_path(app)).is_blocked(k) {
			crate::state::take_control(&app.state::<crate::state::AppState>().active, k);
		}
	}
	let _ = app.emit("connections-changed", ());
}

/// The host user blocks (`on`) or allows the control of a device: applied to all its live
/// sessions and to a follow-up one that skips the password. For a paired device it is also kept
/// across reconnects and restarts.
pub(crate) fn set_block(app: &AppHandle, key: &[u8; 32], on: bool) -> Result<(), String> {
	let kept = set_block_in(&store_path(app), &app.state::<crate::state::AppState>().active, key, on);
	let _ = app.emit("connections-changed", ());
	let Some(saved) = kept else { return Ok(()) };
	tracing::info!(on, "control block of a paired device changed");
	let _ = app.emit("paired-devices-changed", ());
	if saved {
		Ok(())
	} else {
		tracing::warn!("the control block could not be saved");
		Err("could not save the paired devices".into())
	}
}

/// [`set_block`] with the store at `path`. `None` = nothing to keep there (not a paired device, or
/// it was not blocked), else whether it was saved.
fn set_block_in(
	path: &Path,
	active: &Mutex<HashMap<u64, crate::state::ConnInfo>>,
	key: &[u8; 32],
	on: bool,
) -> Option<bool> {
	let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let mut s = TrustStore::load(path);
	let keep = s.is_listed(key) && (on || s.is_blocked(key));
	if keep && s.set_blocked(key, on) {
		s.save(path);
	}
	// The flag for a follow-up session first: one that is being listed right now finds it.
	crate::auth::preauth::set_view_only(key, on);
	crate::state::set_control(active, key, !on);
	keep.then(|| TrustStore::load(path).is_blocked(key) == on)
}

fn parse_key(hex: &str) -> Option<[u8; 32]> {
	let hex = hex.trim();
	if hex.len() != 64 {
		return None;
	}
	let mut k = [0u8; 32];
	for (i, b) in k.iter_mut().enumerate() {
		*b = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
	}
	Some(k)
}

/// Settings → Security → Paired devices.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PairedView {
	key: String,
	/// Short fingerprint for display (first 16 hex chars, grouped).
	fingerprint: String,
	name: String,
	id: String,
	paired_at: u64,
	last_seen: u64,
	/// Its control is blocked.
	blocked: bool,
	/// False: it unpaired itself, only its block is left.
	paired: bool,
}

#[tauri::command]
pub(crate) fn list_paired_devices(app: AppHandle) -> Vec<PairedView> {
	let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let s = TrustStore::load(&store_path(&app));
	let left = s.left_blocked.into_iter().map(|d| (d, false));
	s.devices
		.into_iter()
		.map(|d| (d, true))
		.chain(left)
		.map(|(d, paired)| PairedView {
			fingerprint: d
				.key
				.get(..16)
				.unwrap_or(&d.key)
				.as_bytes()
				.chunks(4)
				.map(|c| String::from_utf8_lossy(c).into_owned())
				.collect::<Vec<_>>()
				.join(" "),
			key: d.key,
			name: d.name,
			id: d.id,
			paired_at: d.paired_at,
			last_seen: d.last_seen,
			blocked: d.blocked,
			paired,
		})
		.collect()
}

#[tauri::command]
pub(crate) fn revoke_paired_device(app: AppHandle, key: String) -> bool {
	revoke(&app, &key)
}

/// Settings → Security → Paired devices: give a blocked device its control back.
#[tauri::command]
pub(crate) fn allow_paired_device(app: AppHandle, key: String) -> Result<bool, String> {
	match parse_key(&key) {
		Some(k) if is_blocked(&app, Some(&k)) => set_block(&app, &k, false).map(|_| true),
		_ => Ok(false),
	}
}

/// The trust store's devices (seat host `trust.list`).
pub(crate) fn devices(app: &AppHandle) -> Vec<PairedDevice> {
	let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	TrustStore::load(&store_path(app)).devices
}

/// The host user revokes one paired key (Settings, seat host `trust.revoke`) and with it the
/// device's live sessions. False when it was not paired.
pub(crate) fn revoke(app: &AppHandle, key_hex: &str) -> bool {
	let key = parse_key(key_hex).filter(|k| is_listed(app, k));
	if let Some(k) = &key {
		// Before the key goes: a session that asks to pair from here on finds itself without
		// control, one that is still connecting finds the mark.
		mark_revoked(k);
		crate::state::take_control(&app.state::<crate::state::AppState>().active, k);
	}
	let removed = remove(app, key_hex);
	if let Some(k) = &key {
		end_sessions(app, k);
	}
	removed
}

/// Is the key in the list (paired, or only blocked), whatever post-quantum identity it has?
fn is_listed(app: &AppHandle, key: &[u8; 32]) -> bool {
	let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	TrustStore::load(&store_path(app)).is_listed(key)
}

// ---------------------------------------------------------------------------
// The PairRequest / Unpair handler for one accepted session
// ---------------------------------------------------------------------------

/// One session's pairing state: one decision per session, repeated requests re-send it.
enum PairState {
	Idle,
	Pending,
	Done(bool, String),
}

/// Build the session's `DataHandlers::on_pair`. `fallback_name` names the device when the
/// client sent none (its pushed display name, else the peer label). `via` (now, see
/// `access::LetIn::pairs_as`) and `control`: see [`pair_decision`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn make_on_pair(
	app: AppHandle,
	peer: String,
	device: Option<crate::twofa::DeviceKey>,
	via: impl Fn() -> AuthVia + Send + 'static,
	out: tokio::sync::mpsc::Sender<DataMsg>,
	pending: Arc<Mutex<std::collections::HashMap<u64, tokio::sync::oneshot::Sender<crate::auth::AuthDecision>>>>,
	next_req: Arc<std::sync::atomic::AtomicU64>,
	fallback_name: Arc<dyn Fn() -> Option<String> + Send + Sync>,
	control: impl Fn() -> bool + Send + 'static,
) -> impl FnMut(DataMsg) + Send + 'static {
	let state = Arc::new(Mutex::new(PairState::Idle));
	move |m: DataMsg| {
		let reply = |out: &tokio::sync::mpsc::Sender<DataMsg>, paired: bool, reason: &str| {
			let _ = out.try_send(DataMsg::PairResult { paired, reason: reason.into() });
		};
		let Some((key, pq)) = device else {
			reply(&out, false, "unsupported");
			return;
		};
		match m {
			DataMsg::Unpair => {
				// The client's own wish: it must not lift a block (`TrustStore::leave`).
				forget(&app, &key_hex(&key), |s| s.leave(&key));
				*state.lock().unwrap() = PairState::Done(false, String::new());
				reply(&out, false, "");
			}
			DataMsg::PairRequest { name } => {
				let mut st = state.lock().unwrap();
				match &*st {
					PairState::Pending => return,
					PairState::Done(p, r) => {
						reply(&out, *p, r);
						return;
					}
					PairState::Idle => {}
				}
				let name = if name.trim().is_empty() {
					fallback_name().unwrap_or_else(|| peer.clone())
				} else {
					name
				};
				match add_unasked(&app, &(key, pq), &name, &peer, via(), &control) {
					true => {
						*st = PairState::Done(true, String::new());
						reply(&out, true, "");
					}
					false => {
						*st = PairState::Pending;
						drop(st);
						let (app, peer, out, state) = (app.clone(), peer.clone(), out.clone(), state.clone());
						let (pending, next_req) = (pending.clone(), next_req.clone());
						tokio::spawn(async move {
							let (paired, reason) =
								match crate::auth::ask_operator_pair(&app, &pending, &next_req, &peer, &key, &name).await {
									Some(true) => {
										add(&app, &key, pq.as_ref(), &name, &peer);
										(true, "")
									}
									Some(false) => (false, "denied"),
									None => (false, "timeout"),
								};
							*state.lock().unwrap() = PairState::Done(paired, reason.into());
							let _ = out.try_send(DataMsg::PairResult { paired, reason: reason.into() });
						});
					}
				}
			}
			_ => {}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn tmp(name: &str) -> PathBuf {
		let dir = std::env::temp_dir().join(format!("pulsar-pair-test-{}-{name}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		dir.join("paired_devices.json")
	}

	const A: [u8; 32] = [0xAB; 32];
	const B: [u8; 32] = [0x01; 32];

	#[test]
	fn a_remembered_screen_belongs_to_one_trusted_device() {
		let mut s = TrustStore::default();
		// Not paired: nothing is kept.
		assert!(!s.set_screen(&A, None, Some("t".into())));
		s.add(&A, None, "pc", "1", 1);
		s.add(&B, None, "tv", "2", 1);
		assert_eq!(s.screen(&A, None), None);
		assert!(s.set_screen(&A, None, Some("t1".into())));
		assert!(!s.set_screen(&A, None, Some("t1".into())));
		assert_eq!(s.screen(&A, None).as_deref(), Some("t1"));
		assert_eq!(s.screen(&B, None), None);
		// The person shared a window this time: the monitor is forgotten.
		assert!(s.set_screen(&A, None, None));
		assert_eq!(s.screen(&A, None), None);
	}

	#[test]
	fn a_remembered_screen_goes_with_the_pairing() {
		let (pq, other) = ([0x5A; 32], [0x77; 32]);
		let mut s = TrustStore::default();
		s.add(&A, Some(&pq), "pc", "1", 1);
		assert!(s.set_screen(&A, Some(&pq), Some("t".into())));
		// The key with another identity neither reads nor replaces it.
		assert_eq!(s.screen(&A, Some(&other)), None);
		assert_eq!(s.screen(&A, None), None);
		assert!(!s.set_screen(&A, Some(&other), Some("x".into())));
		// Pairing again keeps it for the same identity only.
		s.add(&A, Some(&pq), "pc", "1", 2);
		assert_eq!(s.screen(&A, Some(&pq)).as_deref(), Some("t"));
		s.add(&A, Some(&other), "pc", "1", 3);
		assert_eq!(s.screen(&A, Some(&other)), None);
		// Removed by the host user.
		s.set_screen(&A, Some(&other), Some("t".into()));
		assert!(s.remove_hex(&key_hex(&A)));
		s.add(&A, Some(&other), "pc", "1", 4);
		assert_eq!(s.screen(&A, Some(&other)), None);
		// Left by itself while blocked: only the block stays.
		s.set_screen(&A, Some(&other), Some("t".into()));
		s.set_blocked(&A, true);
		assert!(s.leave(&A));
		assert!(s.left_blocked[0].screen.is_empty());
		s.add(&A, Some(&other), "pc", "1", 5);
		assert_eq!(s.screen(&A, Some(&other)), None);
	}

	#[test]
	fn a_remembered_screen_survives_a_restart_and_old_files_have_none() {
		let path = tmp("screen");
		let mut s = TrustStore::default();
		s.add(&A, None, "pc", "1", 1);
		s.save(&path);
		assert!(!std::fs::read_to_string(&path).unwrap().contains("screen"));
		assert_eq!(TrustStore::load(&path).screen(&A, None), None);
		s.set_screen(&A, None, Some("t".into()));
		s.save(&path);
		assert_eq!(TrustStore::load(&path).screen(&A, None).as_deref(), Some("t"));
	}

	#[test]
	fn a_bound_post_quantum_identity_must_match() {
		let mut s = TrustStore::default();
		s.add(&A, None, "pc", "1", 1);
		let pq = [0x5A; 32];
		let other = [0x77; 32];
		// Not bound yet: the X25519 key alone passes (an older client), with or without pq.
		assert!(s.is_trusted_pq(&A, None, true));
		assert!(s.is_trusted_pq(&A, Some(&pq), true));
		// The first post-quantum connection binds it ...
		assert!(s.touch_pq(&A, 2, Some(&pq)));
		// ... after which only that identity passes; a later touch never rebinds it.
		assert!(s.is_trusted_pq(&A, Some(&pq), true));
		assert!(!s.is_trusted_pq(&A, Some(&other), true));
		assert!(!s.is_trusted_pq(&A, None, true));
		assert!(s.touch_pq(&A, 3, Some(&other)));
		assert!(!s.is_trusted_pq(&A, Some(&other), true));
	}

	/// A file from before the field: no prompt, bound at the next connection, and only pairing
	/// again moves it to another identity.
	#[test]
	fn an_old_pairing_is_bound_and_pairing_again_repairs_it() {
		let _g = crate::access::test_lock();
		let p = tmp("bind");
		let (pq, other) = ([0x5A; 32], [0x77; 32]);
		std::fs::create_dir_all(p.parent().unwrap()).unwrap();
		std::fs::write(&p, format!(r#"{{"devices":[{{"key":"{}","name":"pc","id":"1"}}]}}"#, key_hex(&A))).unwrap();
		let passes = |pq: Option<&[u8; 32]>| TrustStore::load(&p).is_trusted_pq(&A, pq, true);
		assert!(passes(None) && passes(Some(&pq)));
		let mut s = TrustStore::load(&p);
		assert!(s.touch_pq(&A, 2, Some(&pq)));
		s.save(&p);
		assert!(passes(Some(&pq)) && !passes(Some(&other)) && !passes(None));
		let active = Mutex::new(HashMap::new());
		// A session of the other identity is not "paired already": it cannot rebind by itself.
		let mut told = None;
		assert!(!add_in(&p, &active, &A, Some(&other), "pc", "1", |paired| {
			told = Some(paired);
			paired
		}));
		assert_eq!(told, Some(false));
		assert!(passes(Some(&pq)) && !passes(Some(&other)));
		// Accepted again (a password, or the host user): the identity it has now counts.
		assert!(add_in(&p, &active, &A, Some(&other), "pc", "1", |_| true));
		assert!(passes(Some(&other)) && !passes(Some(&pq)));
		assert_eq!(TrustStore::load(&p).devices.len(), 1);
		// A new pairing is bound at once.
		assert!(add_in(&p, &active, &B, Some(&pq), "tv", "2", |_| true));
		assert!(!TrustStore::load(&p).is_trusted_pq(&B, Some(&other), true));
	}

	#[test]
	fn store_add_persist_revoke() {
		let p = tmp("persist");
		let mut s = TrustStore::load(&p);
		assert!(s.devices.is_empty(), "missing file = nobody trusted");
		assert!(!s.is_trusted(&A));
		assert!(s.add(&A, None, "Laptop", "482 913 056", 10));
		assert!(!s.add(&A, None, "Laptop 2", "482 913 056", 20), "re-pair refreshes, not duplicates");
		assert_eq!(s.devices.len(), 1);
		assert_eq!(s.devices[0].name, "Laptop 2");
		assert_eq!(s.devices[0].paired_at, 10);
		s.save(&p);

		let mut back = TrustStore::load(&p);
		assert!(back.is_trusted(&A));
		assert!(!back.is_trusted(&B));
		assert!(back.touch(&A, 99));
		assert!(!back.touch(&B, 99));
		assert_eq!(back.devices[0].last_seen, 99);

		assert!(back.remove_hex(&key_hex(&A).to_uppercase()), "hex compare is case-insensitive");
		assert!(!back.remove_hex(&key_hex(&A)), "second revoke is a no-op");
		back.save(&p);
		assert!(!TrustStore::load(&p).is_trusted(&A), "revocation persists");
	}

	/// A block by hand covers every open session of the device, paired or not, and nobody else.
	/// A session that was connecting when its device was removed is refused; the next one is judged anew.
	#[test]
	fn a_removal_counts_for_sessions_that_were_connecting() {
		let (key, other) = ([0xE3; 32], [0xE4; 32]);
		let began = Instant::now();
		assert!(!revoked_since(&key, began));
		mark_revoked(&key);
		assert!(revoked_since(&key, began) && !revoked_since(&other, began));
		std::thread::sleep(std::time::Duration::from_millis(20));
		assert!(!revoked_since(&key, Instant::now()));
	}

	#[test]
	fn a_block_covers_all_sessions_of_an_unpaired_device() {
		let _g = crate::access::test_lock();
		let p = tmp("block-unpaired");
		let (guest, other) = ([0xE1; 32], [0xE2; 32]);
		let conn = |key| crate::state::ConnInfo {
			peer: "1".into(),
			since_ms: 0,
			mode: crate::state::ConnMode::Remote,
			view_only: false,
			blocked: false,
			peer_key: Some(key),
			cursor_label: true,
		};
		let active = Mutex::new(HashMap::from([(1, conn(guest)), (2, conn(guest)), (3, conn(other))]));
		crate::auth::preauth::add(guest, None, 1, false, false);
		let control = || [1, 2, 3].map(|sid| crate::state::has_control(&active, sid));
		assert_eq!(set_block_in(&p, &active, &guest, true), None, "nothing to store");
		assert_eq!(control(), [false, false, true]);
		// A follow-up session starts the same way.
		assert!(crate::auth::preauth::view_only(&guest) && crate::auth::preauth::blocked(&guest));
		assert_eq!(set_block_in(&p, &active, &guest, false), None);
		assert_eq!(control(), [true, true, true]);
		assert!(!crate::auth::preauth::view_only(&guest) && !crate::auth::preauth::blocked(&guest));
		assert!(!TrustStore::load(&p).is_listed(&guest));
		// Paired: the same, and stored.
		add_in(&p, &active, &guest, None, "a", "1", |_| true);
		assert_eq!(set_block_in(&p, &active, &guest, true), Some(true));
		assert_eq!(control(), [false, false, true]);
		assert!(TrustStore::load(&p).is_blocked(&guest));
		assert_eq!(set_block_in(&p, &active, &guest, false), Some(true));
		assert_eq!(control(), [true, true, true]);
		assert!(!TrustStore::load(&p).is_blocked(&guest));
		crate::auth::preauth::forget(&guest);
	}

	#[test]
	fn a_block_is_kept_until_the_host_user_lifts_it() {
		let p = tmp("block");
		let mut s = TrustStore::default();
		assert!(!s.set_blocked(&A, true), "not paired: nothing to keep");
		s.add(&A, None, "Laptop", "1", 1);
		s.add(&B, None, "Other", "1", 1);
		assert!(s.set_blocked(&A, true) && !s.set_blocked(&A, true));
		s.save(&p);
		// A restart, a reconnect and pairing again keep it; the same id with another key is free.
		let mut s = TrustStore::load(&p);
		assert!(s.is_blocked(&A) && s.is_trusted(&A) && !s.is_blocked(&B));
		s.touch_pq(&A, 5, Some(&[7; 32]));
		s.add(&A, None, "Laptop 2", "2", 6);
		assert!(s.is_blocked(&A));
		assert!(s.set_blocked(&A, false) && !s.is_blocked(&A) && s.is_trusted(&A));
		s.set_blocked(&A, true);
		assert!(s.remove_hex(&key_hex(&A)));
		assert!(!s.is_listed(&A), "removing the pairing removes the block");
		s.add(&A, None, "Laptop", "1", 7);
		assert!(!s.is_blocked(&A));
	}

	/// Blocked by hand and paired afterwards: the block is stored. Merely started without
	/// control: it is not.
	#[test]
	fn a_block_set_before_pairing_is_stored_with_it() {
		let _g = crate::access::test_lock();
		use crate::auth::preauth;
		let p = tmp("block-first");
		let key = |n: u8| [n; 32];
		let conn = |k, view_only, blocked| crate::state::ConnInfo {
			peer: "1".into(),
			since_ms: 0,
			mode: crate::state::ConnMode::Remote,
			view_only,
			blocked,
			peer_key: Some(k),
			cursor_label: true,
		};
		let active = Mutex::new(HashMap::from([
			(1, conn(key(0xD1), true, true)),
			// A second pane of the blocked device that still has control.
			(2, conn(key(0xD1), false, false)),
			(3, conn(key(0xD2), true, false)),
		]));
		let stored = |k: u8| {
			let s = TrustStore::load(&p);
			(s.is_trusted(&key(k)), s.is_blocked(&key(k)))
		};
		assert!(!add_in(&p, &active, &key(0xD1), None, "a", "1", |_| false));
		assert_eq!(stored(0xD1), (false, false), "refused: nothing is stored");
		assert!(add_in(&p, &active, &key(0xD1), None, "a", "1", |_| true));
		assert_eq!(stored(0xD1), (true, true));
		assert!(!crate::state::has_control(&active, 2), "the block covers the whole device");
		assert!(add_in(&p, &active, &key(0xD2), None, "b", "2", |_| true));
		assert_eq!(stored(0xD2), (true, false), "started without control: no block");
		// The blocked session is gone, the device came back on its pre-authorization.
		preauth::add(key(0xD3), None, 9, false, false);
		preauth::set_view_only(&key(0xD3), true);
		assert!(add_in(&p, &active, &key(0xD3), None, "c", "3", |_| true));
		assert_eq!(stored(0xD3), (true, true));
		// Allowed again before it paired.
		preauth::add(key(0xD4), None, 10, true, true);
		preauth::set_view_only(&key(0xD4), false);
		assert!(add_in(&p, &active, &key(0xD4), None, "d", "4", |_| true));
		assert_eq!(stored(0xD4), (true, false));
	}

	#[test]
	fn a_client_cannot_shed_its_block() {
		let p = tmp("leave");
		let mut s = TrustStore::default();
		s.add(&A, None, "Laptop", "1", 1);
		s.add(&B, None, "Other", "2", 1);
		s.set_blocked(&A, true);
		assert!(s.leave(&A) && s.leave(&B) && !s.leave(&B));
		assert!(!s.is_listed(&B), "not blocked: forgotten");
		s.save(&p);
		let mut s = TrustStore::load(&p);
		assert!(!s.is_trusted(&A) && s.is_blocked(&A), "no longer trusted, still blocked");
		s.add(&A, None, "Laptop", "1", 2);
		assert!(s.is_trusted(&A) && s.is_blocked(&A) && s.left_blocked.is_empty());
		s.leave(&A);
		assert!(s.set_blocked(&A, false) && !s.is_listed(&A));
		s.add(&A, None, "Laptop", "1", 3);
		s.set_blocked(&A, true);
		s.leave(&A);
		assert!(s.remove_hex(&key_hex(&A)) && !s.is_listed(&A));
		// Many new pairings do not push a blocked device out.
		s.add(&A, None, "Laptop", "1", 1);
		s.set_blocked(&A, true);
		for i in 0..MAX_DEVICES as u8 + 3 {
			s.add(&[i.wrapping_add(2); 32], None, "d", "id", 100 + i as u64);
		}
		assert!(s.is_blocked(&A) && s.devices.len() == MAX_DEVICES);
	}

	/// A file of an older Pulsar loads as it is and is written back the same.
	#[test]
	fn an_old_store_loads_unchanged() {
		let old = format!(
			r#"{{"devices":[{{"key":"{}","name":"PC","id":"1","paired_at":5,"last_seen":6}}]}}"#,
			key_hex(&A)
		);
		let s: TrustStore = serde_json::from_str(&old).unwrap();
		assert!(s.is_trusted(&A) && !s.is_blocked(&A) && s.left_blocked.is_empty());
		assert_eq!(serde_json::to_string(&s).unwrap(), old);
	}

	#[test]
	fn store_corrupt_file_trusts_nobody() {
		let p = tmp("corrupt");
		std::fs::create_dir_all(p.parent().unwrap()).unwrap();
		std::fs::write(&p, "{not json").unwrap();
		assert!(!TrustStore::load(&p).is_trusted(&A));
	}

	#[test]
	fn store_caps_and_sanitizes_names() {
		let mut s = TrustStore::default();
		s.add(&A, None, &format!("  x\u{7}{}", "n".repeat(200)), "id", 1);
		assert_eq!(s.devices[0].name.chars().count(), NAME_MAX);
		assert!(!s.devices[0].name.contains('\u{7}'));
		for i in 0..MAX_DEVICES as u8 + 3 {
			s.add(&[i.wrapping_add(2); 32], None, "d", "id", 100 + i as u64);
		}
		assert_eq!(s.devices.len(), MAX_DEVICES);
	}

	#[test]
	fn gate_paired_unpaired_revoked() {
		// Paired key: no password, no popup — even while its address is locked out.
		assert_eq!(gate(true, false, true, false), Gate::Paired);
		assert_eq!(gate(true, false, true, true), Gate::Paired);
		// Unpaired (or revoked = no longer in the store): the normal challenge / lockout.
		assert_eq!(gate(true, false, false, false), Gate::Challenge);
		assert_eq!(gate(true, false, false, true), Gate::Locked);
		// Pre-auth wins (a live authorized session of this device), unattended opens.
		assert_eq!(gate(true, true, false, false), Gate::PreAuth);
		assert_eq!(gate(false, false, false, true), Gate::Open);

		// Revoked: the store no longer trusts the key → the gate falls back to Challenge.
		let mut s = TrustStore::default();
		s.add(&A, None, "x", "y", 1);
		assert_eq!(gate(true, false, s.is_trusted(&A), false), Gate::Paired);
		s.remove_hex(&key_hex(&A));
		assert_eq!(gate(true, false, s.is_trusted(&A), false), Gate::Challenge);
	}

	#[test]
	fn wrong_password_never_authorizes() {
		assert!(!password_ok(Credential::None, false, true), "wrong password");
		assert!(!password_ok(Credential::None, true, true));
		assert!(!password_ok(Credential::OneTime, false, true), "stale OTP (already consumed)");
		assert!(password_ok(Credential::OneTime, true, true));
		assert!(password_ok(Credential::Fixed, false, true));
		assert!(!password_ok(Credential::Fixed, false, false), "no password configured");
	}

	#[test]
	fn paired_device_still_needs_2fa() {
		assert!(needs_totp(AuthVia::Paired, true));
		assert!(needs_totp(AuthVia::Password, true));
		assert!(needs_totp(AuthVia::Unattended, true));
		assert!(!needs_totp(AuthVia::Operator, true));
		assert!(!needs_totp(AuthVia::PreAuth, true));
		assert!(!needs_totp(AuthVia::Paired, false));
	}

	/// Two devices behind one address (or relay id): the code of one does not cover the other.
	#[test]
	fn a_recent_code_covers_only_the_key_that_sent_it() {
		let _g = crate::access::test_lock();
		use crate::twofa::{forget_proof, note_proof};
		let (a, b) = (Some(([0xA1; 32], None)), Some(([0xB1; 32], None)));
		let all = [AuthVia::Unattended, AuthVia::Paired, AuthVia::Password];
		assert!(all.iter().all(|v| asks_totp(*v, "S", a)));
		note_proof(a, "S");
		assert!(all.iter().all(|v| !asks_totp(*v, "S", a)));
		assert!(all.iter().all(|v| asks_totp(*v, "S", b)), "another key is asked");
		assert!(asks_totp(AuthVia::Unattended, "S", None), "no key, no cover");
		assert!(asks_totp(AuthVia::Unattended, "T", a), "2FA was set up again");
		note_proof(None, "S");
		assert!(asks_totp(AuthVia::Unattended, "S", None));
		forget_proof(&[0xA1; 32]);
		assert!(asks_totp(AuthVia::Unattended, "S", a));
		// What a revoke and an unpair call.
		note_proof(a, "S");
		crate::auth::preauth::forget(&[0xA1; 32]);
		assert!(asks_totp(AuthVia::Unattended, "S", a));
	}

	#[test]
	fn pairing_is_never_silent() {
		assert_eq!(pair_decision(AuthVia::Password, true, false), PairDecision::Accept);
		assert_eq!(pair_decision(AuthVia::Paired, true, true), PairDecision::Accept);
		// Without control a password session must be asked for; a paired one already is.
		assert_eq!(pair_decision(AuthVia::Password, false, false), PairDecision::AskOperator);
		assert_eq!(pair_decision(AuthVia::Paired, false, true), PairDecision::Accept);
		// Its pairing was revoked while it is connected: no silent way back.
		assert_eq!(pair_decision(AuthVia::Paired, true, false), PairDecision::AskOperator);
		// Allow on the CONNECT popup didn't consent to permanent trust; pre-auth and
		// unattended proved nothing in this session → the pairing popup asks.
		assert_eq!(pair_decision(AuthVia::Operator, true, false), PairDecision::AskOperator);
		assert_eq!(pair_decision(AuthVia::PreAuth, true, false), PairDecision::AskOperator);
		assert_eq!(pair_decision(AuthVia::Unattended, true, false), PairDecision::AskOperator);
	}

	#[test]
	fn a_revoke_reaches_sessions_that_began_before_it() {
		let key = [0xC4; 32];
		let before = Instant::now();
		assert!(!revoked_since(&key, before));
		REVOKED.lock().unwrap().insert(key, Instant::now());
		assert!(revoked_since(&key, before));
		assert!(!revoked_since(&key, Instant::now() + std::time::Duration::from_millis(1)));
		assert!(!revoked_since(&[0xC5; 32], before));
	}

	#[test]
	fn parse_key_roundtrip() {
		assert_eq!(parse_key(&key_hex(&A)), Some(A));
		assert_eq!(parse_key("abc"), None);
		assert_eq!(parse_key(&"zz".repeat(32)), None);
	}
}
