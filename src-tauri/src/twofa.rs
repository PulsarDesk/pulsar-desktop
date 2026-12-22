//! Settings → Security → two-factor auth for incoming connections (RustDesk-style TOTP).
//!
//! Enrolling: `totp_begin` mints a secret and renders its QR / manual code; the user adds
//! it to an authenticator app and proves it with one code (`totp_verify`); only then the UI
//! stores the secret in the config (`Config::totp_secret`). The host side of the check is
//! `auth::host_totp`.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

/// What the enrollment dialog shows.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TotpSetup {
	/// The base32 secret (what the UI saves once it is verified).
	secret: String,
	/// The same in 4-character groups, for typing it into an app by hand.
	secret_grouped: String,
	/// `otpauth://` URI (some authenticators accept it pasted).
	uri: String,
	/// The URI as an inline SVG QR code.
	qr_svg: String,
}

/// A fresh TOTP secret + its QR for this device (`Pulsar (<device name>)` in the app).
#[tauri::command]
pub(crate) fn totp_begin(state: tauri::State<'_, crate::state::AppState>) -> TotpSetup {
	let name = state.config.lock().unwrap().device_name.clone();
	let label = if name.trim().is_empty() { "Pulsar".to_string() } else { format!("Pulsar ({})", name.trim()) };
	let e = pulsar_relay::generate_totp(&label, "Pulsar");
	TotpSetup { secret: e.secret, secret_grouped: e.secret_grouped, uri: e.uri, qr_svg: e.qr_svg }
}

/// Whether `code` is the current authenticator code for `secret` (the enrollment proof).
#[tauri::command]
pub(crate) fn totp_verify(secret: String, code: String) -> bool {
	pulsar_core::totp::code_valid_now(&secret, &code)
}

/// What a client's code is worth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodeCheck {
	Right,
	/// Right, but it already let a session in.
	Used,
	Wrong,
}

/// The codes that let a session in, for as long as they could be sent again. A code is valid in
/// its own 30 s step and the ones next to it: 90 s.
struct UsedCodes(Mutex<Vec<(String, Instant)>>);

static USED: UsedCodes = UsedCodes(Mutex::new(Vec::new()));
const USED_FOR: Duration = Duration::from_secs(120);

/// Host: check a client's code against `secret`. Each code lets one session in.
pub(crate) fn check_code(secret: &str, code: &str) -> CodeCheck {
	let unix = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map(|d| d.as_secs())
		.unwrap_or(0);
	USED.check(secret, code, unix, Instant::now())
}

impl UsedCodes {
	fn check(&self, secret: &str, code: &str, unix: u64, now: Instant) -> CodeCheck {
		if !pulsar_core::totp::code_valid(secret, code, unix) {
			return CodeCheck::Wrong;
		}
		// As `code_valid` reads it, so a space does not make it another code.
		let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
		// Looked up and noted under one lock: of two sessions sending it together one gets in.
		let mut used = self.0.lock().unwrap_or_else(|e| e.into_inner());
		used.retain(|(_, at)| now.saturating_duration_since(*at) < USED_FOR);
		if used.iter().any(|(c, _)| *c == code) {
			return CodeCheck::Used;
		}
		used.push((code, now));
		CodeCheck::Right
	}
}

/// A device's identity as its session proved it: the static X25519 key and, when it has one, the
/// post-quantum identity. Never its relay id or address, which others can have too.
pub(crate) type DeviceKey = ([u8; 32], Option<[u8; 32]>);

/// How long a right code also covers the device's next sessions (a quick reconnect, a second
/// pane, launching from the library): a code works once, and the next one can be 30 s away.
const PROOF_FOR: Duration = Duration::from_secs(90);

/// Devices whose right code was accepted: when, and for which 2FA secret. In memory only. Only a
/// fresh code writes an entry; using one does not renew it.
struct Proofs(Mutex<HashMap<DeviceKey, (Instant, String)>>);

static PROOFS: LazyLock<Proofs> = LazyLock::new(|| Proofs(Mutex::new(HashMap::new())));

/// `device` sent a right code for `secret`.
pub(crate) fn note_proof(device: Option<DeviceKey>, secret: &str) {
	if let Some(d) = device {
		PROOFS.note(d, secret, Instant::now());
	}
}

/// Did `device` send a right code for `secret` within [`PROOF_FOR`]?
pub(crate) fn proved(device: Option<DeviceKey>, secret: &str) -> bool {
	device.is_some_and(|d| PROOFS.covers(&d, secret, Instant::now()))
}

/// Ask this device for a code again (revoked, unpaired or disconnected by the host user).
pub(crate) fn forget_proof(key: &[u8; 32]) {
	PROOFS.forget(key);
}

/// Ask every device again (an access setting changed, or this host went offline).
pub(crate) fn forget_proofs() {
	PROOFS.0.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

impl Proofs {
	fn note(&self, device: DeviceKey, secret: &str, now: Instant) {
		let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
		g.retain(|_, (at, _)| now.saturating_duration_since(*at) < PROOF_FOR);
		g.insert(device, (now, secret.to_string()));
	}

	fn covers(&self, device: &DeviceKey, secret: &str, now: Instant) -> bool {
		let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
		g.get(device)
			.is_some_and(|(at, s)| s == secret && now.saturating_duration_since(*at) < PROOF_FOR)
	}

	fn forget(&self, key: &[u8; 32]) {
		self.0.lock().unwrap_or_else(|e| e.into_inner()).retain(|(k, _), _| k != key);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_proof_covers_its_device_for_90_seconds_and_does_not_renew() {
		let p = Proofs(Mutex::new(HashMap::new()));
		let t = Instant::now();
		let at = |s| t + Duration::from_secs(s);
		let device = ([1; 32], Some([2; 32]));
		assert!(!p.covers(&device, SECRET, t));
		p.note(device, SECRET, t);
		// Used every second: it still ends 90 s after the code.
		assert!((0..90).all(|s| p.covers(&device, SECRET, at(s))));
		assert!(!p.covers(&device, SECRET, at(90)));
		// A fresh code starts a new one.
		p.note(device, SECRET, at(100));
		assert!(p.covers(&device, SECRET, at(189)) && !p.covers(&device, SECRET, at(190)));
	}

	#[test]
	fn a_proof_is_for_one_identity_and_one_secret() {
		let p = Proofs(Mutex::new(HashMap::new()));
		let t = Instant::now();
		p.note(([1; 32], Some([2; 32])), SECRET, t);
		assert!(!p.covers(&([3; 32], Some([2; 32])), SECRET, t), "another key");
		assert!(!p.covers(&([1; 32], Some([3; 32])), SECRET, t), "another post-quantum identity");
		assert!(!p.covers(&([1; 32], None), SECRET, t), "no post-quantum identity");
		assert!(!p.covers(&([1; 32], Some([2; 32])), "another secret", t));
		p.note(([4; 32], None), SECRET, t);
		p.forget(&[1; 32]);
		assert!(!p.covers(&([1; 32], Some([2; 32])), SECRET, t));
		assert!(p.covers(&([4; 32], None), SECRET, t), "only the forgotten device is asked again");
	}

	// The RFC 6238 test secret; 287082 is its code at 59 s, 081804 at 1111111109 s.
	const SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

	#[test]
	fn a_code_lets_one_session_in() {
		let used = UsedCodes(Mutex::new(Vec::new()));
		let t = Instant::now();
		assert_eq!(used.check(SECRET, "000000", 59, t), CodeCheck::Wrong);
		assert_eq!(used.check(SECRET, "287082", 30, t), CodeCheck::Right);
		assert_eq!(used.check(SECRET, "287082", 30, t), CodeCheck::Used);
		assert_eq!(used.check(SECRET, "287 082", 59, t), CodeCheck::Used);
		// The last second it is valid in.
		assert_eq!(used.check(SECRET, "287082", 89, t + Duration::from_secs(89)), CodeCheck::Used);
		assert_eq!(used.check(SECRET, "287082", 90, t + Duration::from_secs(90)), CodeCheck::Wrong);
		// Another code is not held back.
		assert_eq!(used.check(SECRET, "081804", 1_111_111_109, t), CodeCheck::Right);
	}

	#[test]
	fn sessions_sending_it_together_get_one_in() {
		let used = UsedCodes(Mutex::new(Vec::new()));
		let t = Instant::now();
		let right = std::thread::scope(|s| {
			let runs: Vec<_> = (0..8).map(|_| s.spawn(|| used.check(SECRET, "287082", 59, t))).collect();
			runs.into_iter().map(|r| r.join().unwrap()).filter(|c| *c == CodeCheck::Right).count()
		});
		assert_eq!(right, 1);
	}
}
