//! The access settings (Settings → Security: the connect password, the one-time password,
//! unattended access and 2FA) and what a change of them ends.
//!
//! When the owner changes one, no device rides on having been let in under the old ones: every
//! pre-authorization (`auth::preauth`) and 2FA grace (`twofa::proved`) ends, also the one of a
//! session that is live now, and a session still being let in must rest on something that counts
//! under the new settings ([`enter`]). Live sessions and paired devices stay.
//!
//! Everything here runs under the lock of the app config, so that a change and a session coming
//! in never miss each other.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use pulsar_core::config::Config;

use crate::pairing::AuthVia;

/// Counts the owner's changes of any access setting.
static CHANGES: AtomicU64 = AtomicU64::new(0);
/// Those that made a one-time password already used worthless: a new one by hand, or the switch.
/// Its rotation after each use does not count.
static OTP_CHANGES: AtomicU64 = AtomicU64::new(0);

/// Edit the config. A change of the access settings ends every grace.
pub(crate) fn change<R>(config: &Mutex<Config>, edit: impl FnOnce(&mut Config) -> R) -> R {
	let mut c = config.lock().unwrap();
	let old = c.clone();
	let r = edit(&mut c);
	if old.otp_active() != c.otp_active() {
		OTP_CHANGES.fetch_add(1, Ordering::SeqCst);
	}
	if old.unattended_access != c.unattended_access
		|| old.one_time_password != c.one_time_password
		|| old.connect_password != c.connect_password
		|| old.totp_secret != c.totp_secret
	{
		end_graces(&c);
	}
	r
}

/// The owner replaced the one-time password by hand. Call with the lock of its store held too.
pub(crate) fn otp_replaced(config: &MutexGuard<'_, Config>) {
	OTP_CHANGES.fetch_add(1, Ordering::SeqCst);
	end_graces(config);
}

fn end_graces(_locked: &MutexGuard<'_, Config>) {
	CHANGES.fetch_add(1, Ordering::SeqCst);
	crate::auth::preauth::clear_all();
}

/// The changes so far, for [`LetIn::inherited`]. Read before looking at a grace.
pub(crate) fn changes(_locked: &MutexGuard<'_, Config>) -> u64 {
	CHANGES.load(Ordering::SeqCst)
}

/// The same for [`Proof::OneTime`]. Read with the lock of the one-time password held.
pub(crate) fn otp_changes() -> u64 {
	OTP_CHANGES.load(Ordering::SeqCst)
}

/// The password a session proved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Proof {
	/// The connect password.
	Fixed,
	/// The one-time password (now used up), at this count of [`otp_changes`].
	OneTime(u64),
}

/// What a session was let in by.
pub(crate) struct LetIn {
	pub via: AuthVia,
	/// Set for [`AuthVia::Password`].
	pub proof: Option<Proof>,
	/// The connect password and the 2FA secret it was checked against.
	pub connect_password: String,
	pub totp_secret: String,
	/// It rests on a grace, looked up at this count of [`changes`].
	pub inherited: Option<u64>,
}

impl LetIn {
	/// Would it still be let in by this under the settings of now?
	fn counts(&self, now: &MutexGuard<'_, Config>) -> bool {
		if self.inherited.is_some_and(|n| n != changes(now)) {
			return false;
		}
		let first = match self.via {
			AuthVia::Unattended => now.unattended_access,
			AuthVia::Password => match self.proof {
				Some(Proof::Fixed) => now.connect_password == self.connect_password,
				Some(Proof::OneTime(n)) => now.otp_active() && n == otp_changes(),
				None => false,
			},
			AuthVia::PreAuth | AuthVia::Paired | AuthVia::Operator => true,
		};
		let totp_on = !now.totp_secret.is_empty();
		first && (!crate::pairing::needs_totp(self.via, totp_on) || now.totp_secret == self.totp_secret)
	}

	/// As what its session asks to pair (`pairing::pair_decision`). A password lets it pair
	/// unasked only while it still counts. After a change it is like a pairing that is not in the
	/// list any more: the host user is asked, unless the device was paired meanwhile.
	pub(crate) fn pairs_as(&self, config: &Mutex<Config>) -> AuthVia {
		if self.via == AuthVia::Password && !self.counts(&config.lock().unwrap()) {
			return AuthVia::Paired;
		}
		self.via
	}
}

/// A session passed every check: it comes in, and `grant` gives its device the
/// pre-authorization. False, without the grant, when the settings changed meanwhile and what let
/// it in no longer counts.
pub(crate) fn enter(config: &Mutex<Config>, by: &LetIn, grant: impl FnOnce()) -> bool {
	let now = config.lock().unwrap();
	let ok = by.counts(&now);
	if ok {
		grant();
	}
	ok
}

/// For tests that use the process-wide graces: a change of the settings ends them all.
#[cfg(test)]
pub(crate) fn test_lock() -> MutexGuard<'static, ()> {
	static LOCK: Mutex<()> = Mutex::new(());
	LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::auth::preauth;
	use crate::twofa;

	const KEY: [u8; 32] = [0xAC; 32];
	const DEVICE: Option<twofa::DeviceKey> = Some((KEY, None));

	/// Password "old", one-time password on, 2FA secret "S".
	fn config() -> Mutex<Config> {
		Mutex::new(Config {
			connect_password: "old".into(),
			totp_secret: "S".into(),
			unattended_access: false,
			one_time_password: true,
			..Config::default()
		})
	}

	/// Every kind of change the owner can make.
	fn owner_changes() -> Vec<(&'static str, fn(&Mutex<Config>))> {
		vec![
			("new password", |c| change(c, |c| c.connect_password = "new".into())),
			("password removed", |c| change(c, |c| c.connect_password.clear())),
			("one-time password off", |c| change(c, |c| c.one_time_password = false)),
			("new one-time password", |c| otp_replaced(&c.lock().unwrap())),
			("unattended on", |c| change(c, |c| c.unattended_access = true)),
			("2FA set up again", |c| change(c, |c| c.totp_secret = "T".into())),
			("2FA off", |c| change(c, |c| c.totp_secret.clear())),
		]
	}

	#[test]
	fn a_change_ends_every_grace_also_of_a_live_session() {
		let _g = test_lock();
		for (what, apply) in owner_changes() {
			let c = config();
			preauth::add(KEY, None, 1, false, false);
			twofa::note_proof(DEVICE, "S");
			// Saved with only other settings changed: nothing happens.
			change(&c, |c| c.device_name = "other".into());
			assert!(preauth::is_authorized(&KEY, None) && twofa::proved(DEVICE, "S"), "{what}");
			apply(&c);
			assert!(!preauth::is_authorized(&KEY, None) && !twofa::proved(DEVICE, "S"), "{what}");
			preauth::remove(&KEY, 1);
			assert!(!preauth::is_authorized(&KEY, None), "{what}: the end of the session starts no new grace");
			// It logs in under the new settings: a grace again.
			preauth::add(KEY, None, 2, false, false);
			preauth::remove(&KEY, 2);
			assert!(preauth::is_authorized(&KEY, None), "{what}");
			preauth::forget(&KEY);
		}
	}

	/// Which sessions still get in when `apply` happens after they passed their checks.
	fn enters(apply: fn(&Mutex<Config>), via: AuthVia, proof: Option<Proof>, inherited: bool) -> bool {
		let c = config();
		let inherited = inherited.then(|| changes(&c.lock().unwrap()));
		let by = LetIn { via, proof, connect_password: "old".into(), totp_secret: "S".into(), inherited };
		apply(&c);
		let mut granted = false;
		let entered = enter(&c, &by, || granted = true);
		assert_eq!(entered, granted);
		entered
	}

	#[test]
	fn what_let_a_session_in_must_still_count_when_it_enters() {
		use AuthVia::*;
		let _g = test_lock();
		let one_time = || Some(Proof::OneTime(otp_changes()));
		let nothing: fn(&Mutex<Config>) = |c| change(c, |c| c.device_name = "other".into());
		for (via, proof) in [(Password, Some(Proof::Fixed)), (Password, one_time()), (Paired, None), (Operator, None)] {
			assert!(enters(nothing, via, proof, false), "{via:?}");
		}
		assert!(enters(nothing, PreAuth, None, true));
		for (what, apply) in owner_changes() {
			assert!(!enters(apply, PreAuth, None, true), "{what}");
			// The host we asked to connect back: no grace.
			assert!(enters(apply, PreAuth, None, false), "{what}");
			assert!(enters(apply, Operator, None, false), "{what}");
			assert_eq!(enters(apply, Paired, None, false), what != "2FA set up again", "{what}");
			let password = !["new password", "password removed", "2FA set up again"].contains(&what);
			assert_eq!(enters(apply, Password, Some(Proof::Fixed), false), password, "{what}");
			let otp = ["new password", "password removed", "2FA off"].contains(&what);
			assert_eq!(enters(apply, Password, one_time(), false), otp, "{what}");
		}
	}

	/// A session that is live during the change goes on, but its old password pairs nothing.
	#[test]
	fn a_live_session_pairs_unasked_only_while_its_password_counts() {
		use crate::pairing::{pair_decision, PairDecision};
		let _g = test_lock();
		let one_time = Some(Proof::OneTime(otp_changes()));
		let by = |via, proof| LetIn { via, proof, connect_password: "old".into(), totp_secret: "S".into(), inherited: None };
		let c = config();
		change(&c, |c| c.device_name = "other".into());
		let (fixed, otp) = (by(AuthVia::Password, Some(Proof::Fixed)), by(AuthVia::Password, one_time));
		let asks = |by: &LetIn, paired| pair_decision(by.pairs_as(&c), true, paired) == PairDecision::AskOperator;
		assert!(!asks(&fixed, false) && !asks(&otp, false));
		change(&c, |c| c.connect_password = "new".into());
		assert!(asks(&fixed, false) && !asks(&otp, false));
		assert!(!asks(&fixed, true), "paired meanwhile: only its name is refreshed");
		otp_replaced(&c.lock().unwrap());
		assert!(asks(&otp, false));
		for via in [AuthVia::Unattended, AuthVia::PreAuth, AuthVia::Paired, AuthVia::Operator] {
			assert_eq!(by(via, None).pairs_as(&c), via);
		}
	}

	#[test]
	fn an_unattended_session_enters_only_while_that_is_on() {
		let _g = test_lock();
		let c = config();
		change(&c, |c| c.unattended_access = true);
		let by = LetIn { via: AuthVia::Unattended, proof: None, connect_password: String::new(), totp_secret: "S".into(), inherited: None };
		assert!(enter(&c, &by, || {}));
		change(&c, |c| c.unattended_access = false);
		assert!(!enter(&c, &by, || {}));
	}

	#[test]
	fn two_factor_turned_on_meanwhile_needs_its_code() {
		let _g = test_lock();
		let c = config();
		c.lock().unwrap().totp_secret.clear();
		let by = |via, proof| LetIn { via, proof, connect_password: "old".into(), totp_secret: String::new(), inherited: None };
		change(&c, |c| c.totp_secret = "S".into());
		assert!(!enter(&c, &by(AuthVia::Password, Some(Proof::Fixed)), || {}));
		assert!(!enter(&c, &by(AuthVia::Paired, None), || {}));
		assert!(enter(&c, &by(AuthVia::Operator, None), || {}), "the person at the host let it in");
	}
}
