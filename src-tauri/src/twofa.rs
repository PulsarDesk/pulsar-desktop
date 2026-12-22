//! Settings → Security → two-factor auth for incoming connections (RustDesk-style TOTP).
//!
//! Enrolling: `totp_begin` mints a secret and renders its QR / manual code; the user adds
//! it to an authenticator app and proves it with one code (`totp_verify`); only then the UI
//! stores the secret in the config (`Config::totp_secret`). The host side of the check is
//! `auth::host_totp`.

use std::sync::Mutex;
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

#[cfg(test)]
mod tests {
	use super::*;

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
