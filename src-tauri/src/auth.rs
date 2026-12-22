//! Connection authorization: the host's Allow/Deny popup, the client's password
//! prompt, the race between them, and the small Tauri commands that resolve them.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pulsar_core::service::{
	need_password, need_totp, recv_client_auth, recv_host_auth, recv_totp, send_auth, send_totp,
	AuthAttempt, ClientAuth, Credential, HostAuth, TotpReply,
};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tokio::sync::oneshot;

use self::throttle::Secret;
use crate::access::Proof;
use crate::events::{AuthPrompt, SessionEvent};
use crate::state::AppState;
use crate::twofa::CodeCheck;

/// Constant-time secret equality for the connect/one-time passwords.
///
/// A remote peer can flood `Auth(password)` guesses, so the secret check must not
/// leak the shared-prefix length through reject latency the way `str`/`String`
/// `==` does (it short-circuits on the first differing byte). We hash both the
/// candidate and the stored secret to fixed-length SHA-256 digests and compare
/// those digests in constant time — digesting also hides the secret's length
/// (a raw byte-slice compare would short-circuit on a length mismatch first).
pub(crate) fn secret_eq(a: &str, b: &str) -> bool {
	use sha2::{Digest, Sha256};
	use subtle::ConstantTimeEq;
	let da = Sha256::digest(a.as_bytes());
	let db = Sha256::digest(b.as_bytes());
	da.ct_eq(&db).into()
}

/// Per-peer auth throttle (brute-force / prompt-spam protection). Both passwords
/// (the rotating one-time pw and the persistent connect password) and the
/// Allow/Deny popup are remotely triggerable, so a hostile peer could spam
/// attempts or popups. After [`MAX_FAILURES`] wrong passwords the peer is locked
/// out for [`LOCKOUT`]: further sessions are rejected *without* opening a popup.
///
/// Every guess is charged BEFORE it is checked and given back when it was right, so
/// sessions opened in parallel share one allowance and a client that goes silent has paid.
/// Counted twice: per [`Source`] ([`begin`]), and per secret across all sources ([`take`]).
pub(crate) mod throttle {
	use std::collections::HashMap;
	use std::sync::{LazyLock, Mutex};
	use std::time::{Duration, Instant};

	/// The lasting secrets a client can guess at. Each has its own [`take`] budget. (The
	/// one-time password is long and rotates, see [`note_global_failure`].)
	#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
	pub(crate) enum Secret {
		/// The connect password (Settings → Security).
		Password,
		/// The 2FA code.
		Totp,
	}

	impl Secret {
		/// Wrong guesses all strangers together get before the budget is empty.
		fn burst(self) -> u32 {
			match self {
				Secret::Password => 20,
				Secret::Totp => 10,
			}
		}
	}

	/// One more guess per this long once a budget is empty: 288 a day.
	const REFILL: Duration = Duration::from_secs(300);
	/// 2FA codes: after [`SLOW_AFTER`] wrong ones within [`DAY`] only one more per hour, until
	/// they are a day old. Three of a million codes are valid at a time, so guessing without a
	/// pause gets in with a chance under 0.01 % a day, under 3 % a year. When it stops, the next guess of a device
	/// this host does not know is at most an hour away.
	const REFILL_SLOW: Duration = Duration::from_secs(3600);
	const SLOW_AFTER: usize = 20;
	/// The host user is told at this many wrong 2FA codes within a day, once a day.
	const ALERT_AFTER: usize = 10;
	const DAY: Duration = Duration::from_secs(86_400);

	/// Whom a guess is counted against.
	#[derive(Clone, Debug)]
	pub(crate) struct Source {
		id: String,
		known: bool,
	}

	impl Source {
		/// `known_key`: the client's static key when this host knows the device (paired, or it
		/// proved the connect password / 2FA before). Such a device has counters of its own, so
		/// strangers can neither use up its guesses nor lock it out by sharing its address.
		pub(crate) fn new(peer: &str, known_key: Option<&[u8; 32]>) -> Self {
			match known_key {
				Some(k) => Source { id: format!("key {}", crate::pairing::key_hex(k)), known: true },
				None => Source { id: key(peer), known: false },
			}
		}
	}

	/// What is left of a budget, and when it last grew.
	struct Budget {
		left: u32,
		at: Instant,
		/// When the guesses of the last [`DAY`] were paid for (right ones are taken out again).
		wrong: Vec<Instant>,
	}

	/// Per secret: one budget for all strangers (`""`), one per known device. An attacker
	/// gets new relay ids and addresses for free; neither gives a fresh budget.
	static BUDGETS: LazyLock<Mutex<HashMap<(Secret, String), Budget>>> =
		LazyLock::new(|| Mutex::new(HashMap::new()));

	fn budget_key(secret: Secret, src: &Source) -> (Secret, String) {
		(secret, if src.known { src.id.clone() } else { String::new() })
	}

	/// Pay for one guess at `secret`; false = nothing left, the guess must not be checked.
	pub(crate) fn take(secret: Secret, src: &Source) -> bool {
		take_at(secret, src, Instant::now())
	}

	pub(super) fn take_at(secret: Secret, src: &Source, now: Instant) -> bool {
		let mut g = BUDGETS.lock().unwrap();
		let b = g
			.entry(budget_key(secret, src))
			.or_insert(Budget { left: secret.burst(), at: now, wrong: Vec::new() });
		b.wrong.retain(|t| now.saturating_duration_since(*t) < DAY);
		let slow = secret == Secret::Totp && b.wrong.len() >= SLOW_AFTER;
		let refill = if slow { REFILL_SLOW } else { REFILL };
		let steps = (now.saturating_duration_since(b.at).as_secs() / refill.as_secs()) as u32;
		b.left = b.left.saturating_add(steps).min(secret.burst());
		b.at = if b.left == secret.burst() { now } else { b.at + refill * steps };
		if b.left == 0 {
			tracing::warn!(?secret, "auth throttle: too many wrong guesses overall — not checking this one");
			return false;
		}
		b.left -= 1;
		b.wrong.push(now);
		true
	}

	/// After a wrong 2FA code: how many there were in the last day, when the host user should
	/// hear about it now.
	pub(crate) fn totp_alert(src: &Source) -> Option<usize> {
		static TOLD: Mutex<Option<Instant>> = Mutex::new(None);
		totp_alert_at(src, Instant::now(), &TOLD)
	}

	pub(super) fn totp_alert_at(src: &Source, now: Instant, told: &Mutex<Option<Instant>>) -> Option<usize> {
		let wrong = BUDGETS.lock().unwrap().get(&budget_key(Secret::Totp, src))?.wrong.len();
		let mut told = told.lock().unwrap();
		if wrong < ALERT_AFTER || told.is_some_and(|t| now.saturating_duration_since(t) < DAY) {
			return None;
		}
		*told = Some(now);
		Some(wrong)
	}

	/// The guess was right: give it back.
	pub(crate) fn give_back(secret: Secret, src: &Source) {
		if let Some(b) = BUDGETS.lock().unwrap().get_mut(&budget_key(secret, src)) {
			b.left = (b.left + 1).min(secret.burst());
			b.wrong.pop();
		}
	}

	const MAX_FAILURES: u32 = 5;
	const LOCKOUT: Duration = Duration::from_secs(300);
	/// Failure counts reset if the last failure is older than this (a genuinely
	/// forgetful user shouldn't accumulate into a lockout across hours).
	const WINDOW: Duration = Duration::from_secs(600);

	/// Total wrong guesses across ALL peers before the host force-rotates the
	/// one-time password. The per-peer [`MAX_FAILURES`] lockout is keyed by the
	/// peer label, which for a relay connect is the attacker-chosen 9-digit id —
	/// an attacker who registers many ids (relay registration is unauthenticated)
	/// gets a fresh per-peer bucket each time, defeating that lockout. This global
	/// counter is source-independent: after this many wrong guesses (over the
	/// window, against a static OTP) the credential being brute-forced is rotated
	/// out from under the attacker regardless of which ids they cycle through.
	const GLOBAL_MAX_FAILURES: u32 = 20;

	/// Minimum interval between attacker-triggered OTP rotations.
	///
	/// An id-cycling attacker can hit the global threshold in as little as 20
	/// lightweight relay connections (each contributing one wrong guess via a
	/// fresh peer bucket). Without a cooldown they can rotate the displayed OTP
	/// on every batch of 20 — churning the code faster than a legitimate user
	/// can read and type it (denial-of-access, C9).
	///
	/// With this gate an attacker-triggered rotation is suppressed if one already
	/// happened within the last `ROTATION_COOLDOWN` seconds: the counter is reset
	/// (the batch of wrong guesses is consumed), but the displayed code is NOT
	/// changed again. The legitimate user therefore has at least this many seconds
	/// to complete a connection with a code they already read off the screen.
	///
	/// The single-use rotation that happens after a CORRECT OTP auth (called
	/// directly via `rotate_session_password`, not through this path) is NOT
	/// rate-limited — it always fires so the same code can never unlock a second
	/// session.
	const ROTATION_COOLDOWN: Duration = Duration::from_secs(60);

	static ATTEMPTS: LazyLock<Mutex<HashMap<String, (u32, Instant)>>> =
		LazyLock::new(|| Mutex::new(HashMap::new()));

	/// Source-independent wrong-guess counter: (count, first-failure instant, last-rotation instant).
	///
	/// The third field tracks when we last performed an attacker-triggered rotation so
	/// we can enforce [`ROTATION_COOLDOWN`] (C9 fix).
	static GLOBAL_FAILURES: LazyLock<Mutex<(u32, Instant, Option<Instant>)>> =
		LazyLock::new(|| Mutex::new((0, Instant::now(), None)));

	/// Throttle key: a relay id passes through, but a direct peer's label is
	/// "ip:port" with a NEW EPHEMERAL PORT per connection — keyed verbatim, an
	/// attacker reconnecting per guess would never accumulate failures. Strip
	/// the port so the counter sticks to the address.
	///
	/// Parse with `SocketAddr` so the port is stripped ONLY for an unambiguous
	/// host:port — this handles IPv4 ("1.2.3.4:9000" → "1.2.3.4") AND bracketed
	/// IPv6 ("[fe80::1]:9000" → "fe80::1"). The old naive `rsplit_once(':')`
	/// mangled BARE IPv6 ("fe80::1:9000" → "fe80::1") differently each reconnect
	/// (the ephemeral port looks like just another hextet), so an IPv6 attacker
	/// never accumulated failures → no lockout. Anything that isn't a real
	/// socket address (a bare hostname, a relay id) is keyed verbatim.
	///
	/// IPv6 is keyed by its /64: one machine can use every address in it.
	fn key(peer: &str) -> String {
		let Ok(sa) = peer.parse::<std::net::SocketAddr>() else {
			return peer.to_string();
		};
		match sa.ip().to_canonical() {
			std::net::IpAddr::V4(ip) => ip.to_string(),
			std::net::IpAddr::V6(ip) => {
				let s = ip.segments();
				format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
			}
		}
	}

	/// Remaining lockout, if the peer is currently locked out.
	pub(crate) fn locked_out(src: &Source) -> Option<Duration> {
		let g = ATTEMPTS.lock().unwrap();
		let (n, at) = g.get(&src.id)?;
		if *n >= MAX_FAILURES {
			let end = *at + LOCKOUT;
			let now = Instant::now();
			if now < end {
				return Some(end - now);
			}
		}
		None
	}

	/// Start one guess: charge it to `src`. False when `src` is locked out (the guess must
	/// not be checked). A right guess is given back with [`refund`].
	pub(crate) fn begin(src: &Source) -> bool {
		let mut g = ATTEMPTS.lock().unwrap();
		if g.len() > 1024 {
			g.retain(|_, (_, at)| at.elapsed() <= WINDOW);
		}
		let e = g.entry(src.id.clone()).or_insert((0, Instant::now()));
		// Reset the counter if the failure window has expired OR if a previous
		// lockout has fully elapsed.  Without the second condition a user who
		// retries exactly once after the 300 s lockout expires — while still
		// within the 600 s WINDOW — is instantly re-locked on that single wrong
		// guess because the count is still >= MAX_FAILURES (C15 fix).
		let lockout_served = e.0 >= MAX_FAILURES && e.1.elapsed() >= LOCKOUT;
		if e.1.elapsed() > WINDOW || lockout_served {
			*e = (0, Instant::now());
		}
		if e.0 >= MAX_FAILURES {
			return false;
		}
		e.0 += 1;
		e.1 = Instant::now();
		if e.0 >= MAX_FAILURES {
			tracing::warn!(attempts = e.0, "auth throttle: peer locked out unless this guess is right");
		}
		true
	}

	/// The guess [`begin`] charged was right.
	pub(crate) fn refund(src: &Source) {
		if let Some(e) = ATTEMPTS.lock().unwrap().get_mut(&src.id) {
			e.0 = e.0.saturating_sub(1);
		}
	}

	/// Count a wrong guess against the source-independent global counter; returns
	/// true exactly when the global threshold is crossed AND enough time has
	/// elapsed since the last attacker-triggered rotation, meaning the host should
	/// force-rotate the one-time password (and resets the counter so the next
	/// rotation needs a fresh batch of failures).
	///
	/// This defeats the relay-id rotation that sidesteps the per-peer
	/// [`begin`] lockout: no matter how many ids an attacker cycles, the
	/// OTP they are guessing changes after [`GLOBAL_MAX_FAILURES`] total wrong
	/// attempts.
	///
	/// The [`ROTATION_COOLDOWN`] gate (C9 fix) prevents an id-cycling attacker
	/// from churning the displayed OTP faster than a legitimate user can act: if
	/// the threshold is crossed but a rotation already happened within the cooldown
	/// window, the counter is reset (the bad-guess batch is consumed) but `false`
	/// is returned — the code the user already read stays valid until the cooldown
	/// expires.
	pub(crate) fn note_global_failure() -> bool {
		let mut g = GLOBAL_FAILURES.lock().unwrap();
		if g.1.elapsed() > WINDOW {
			*g = (0, Instant::now(), g.2);
		}
		g.0 += 1;
		if g.0 >= GLOBAL_MAX_FAILURES {
			// Consume the batch unconditionally (reset count) so the attacker
			// doesn't "save up" a rotation that fires the moment the cooldown
			// expires.
			g.0 = 0;
			g.1 = Instant::now();
			// Enforce the cooldown: only signal rotation if we haven't done one
			// recently. This is the C9 availability fix.
			let cooldown_elapsed = g.2.map_or(true, |t| t.elapsed() >= ROTATION_COOLDOWN);
			if cooldown_elapsed {
				tracing::warn!("auth throttle: global wrong-guess limit — rotating one-time password");
				g.2 = Some(Instant::now());
				true
			} else {
				tracing::warn!(
					"auth throttle: global wrong-guess limit reached but rotation suppressed \
					 (cooldown active — C9 protection); attacker batch consumed, OTP unchanged"
				);
				false
			}
		} else {
			false
		}
	}

	/// Successful auth clears the per-peer slate.
	///
	/// NOTE: we intentionally do NOT reset [`GLOBAL_FAILURES`] here. That counter
	/// is source-independent (it accumulates wrong guesses from ANY peer) and exists
	/// to cap sustained brute-forcing by an attacker who cycles relay ids to defeat
	/// the per-peer lockout. Resetting it on every successful auth — including a
	/// passwordless operator Allow or a connect-password login — would let an attacker
	/// interleave their id-cycling batches with normal legitimate traffic and keep
	/// the counter at zero indefinitely, completely disarming the OTP-rotation guard.
	/// The only intended reset is the 600 s WINDOW elapsed check inside
	/// [`note_global_failure`]: after that quiet period the counter expires naturally.
	pub(crate) fn clear(src: &Source) {
		ATTEMPTS.lock().unwrap().remove(&src.id);
	}

	/// Reset the global failure counter to a clean state (count=0, no prior rotation).
	/// Only available in test builds to ensure test isolation (the static is process-global).
	#[cfg(test)]
	pub(crate) fn reset_global_for_test() {
		*GLOBAL_FAILURES.lock().unwrap() = (0, Instant::now(), None);
	}
}

/// The result of [`check_password`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PwCheck {
	/// Right.
	Accepted(Proof),
	Wrong,
	/// This source is locked out: nothing was checked.
	Locked,
}

/// Host: check one password attempt against the live one-time password and the connect
/// password `fixed`, within the [`throttle`] limits. The empty probe ("I have no password
/// yet") is `Wrong` and costs nothing.
///
/// With the connect password's overall budget used up only the one-time password is
/// checked, so a guest holding a code still gets in; the client sees a wrong password.
pub(crate) async fn check_password(
	session: &mut pulsar_core::Session,
	app: &AppHandle,
	attempt: AuthAttempt,
	src: &throttle::Source,
	fixed: &str,
) -> PwCheck {
	if attempt.is_empty() {
		return PwCheck::Wrong;
	}
	if !throttle::begin(src) {
		return PwCheck::Locked;
	}
	let paid = !fixed.is_empty() && throttle::take(Secret::Password, src);
	let fixed = if paid { fixed } else { "" };
	// The LIVE one-time password (it may have rotated since the connection began): PAKE for
	// new clients, plaintext compare for old ones. It is then consumed atomically
	// (try_consume_otp matches AND rotates in one critical section), so two concurrent
	// attempts can never both use the same code.
	let otp = crate::commands::current_otp(app);
	let cred = attempt.verify(session, &otp, fixed).await;
	let otp_used = if cred == Credential::OneTime { crate::commands::try_consume_otp(app, &otp) } else { None };
	if crate::pairing::password_ok(cred, otp_used.is_some(), !otp.is_empty() || paid) {
		throttle::refund(src);
		if paid {
			throttle::give_back(Secret::Password, src);
		}
		return PwCheck::Accepted(otp_used.map_or(Proof::Fixed, Proof::OneTime));
	}
	// Also count it against the source-independent limit of the one-time password: rotate it
	// after enough TOTAL wrong guesses, whatever ids they came from.
	if throttle::note_global_failure() {
		crate::commands::rotate_session_password(app, false);
	}
	PwCheck::Wrong
}

/// Same-host co-op pre-authorization: once a DEVICE has an authorized live session,
/// a NEW session from that same device is treated as already authorized — we skip the
/// one-time-password consume AND the Allow/Deny popup. This is required for couch co-op
/// / split-pane: the OTP is single-use and rotates on consume, so pane B literally
/// cannot present pane A's code; without this skip the 2nd pane could never connect.
///
/// Keyed on the peer's STATIC X25519 PUBLIC KEY (`Session::peer_pubkey`), NOT the
/// spoofable relay device id — so a malicious relay substituting a different peer
/// behind a known id is NOT silently pre-authorized (preserves the no-MITM property).
/// The live sessions are kept per pubkey, so the entry is dropped only when the
/// LAST session for that device ends; unattended hosts (`!require_auth`) never reach
/// this path (they auto-allow), so this purely affects password-gated hosts.
///
/// When the host user disconnects or revokes the device, all of it goes ([`forget`]).
pub(crate) mod preauth {
	use std::collections::HashMap;
	use std::sync::{LazyLock, Mutex};
	use std::time::{Duration, Instant};

	/// A client's post-quantum identity (`Session::peer_pq_key`), if it showed one.
	type Pq = Option<[u8; 32]>;

	/// pubkey → the live authorized sessions (`sid`) of that device, with the identity of each. By
	/// id, not a count: one that was forgotten must not take a newer session's place away when it ends.
	static PREAUTHED: LazyLock<Mutex<HashMap<[u8; 32], HashMap<u64, Pq>>>> =
		LazyLock::new(|| Mutex::new(HashMap::new()));

	/// pubkey → last successful-auth time. A games-FETCH authorizes a short-lived session that
	/// closes (refcount → 0) BEFORE the user picks a game and the LAUNCH opens a second session —
	/// so the launch would re-prompt for the OTP even though the same device just authed. Remember
	/// the device for a short window so the connect→fetch→launch flow auths only ONCE.
	/// The flags: that device may only watch, and so may a follow-up session ([`view_only`]); the
	/// host user blocked it by hand ([`blocked`]). Last its post-quantum identity.
	static RECENT: LazyLock<Mutex<HashMap<[u8; 32], (Instant, bool, bool, Pq)>>> =
		LazyLock::new(|| Mutex::new(HashMap::new()));

	/// How long a successful auth pre-authorizes the SAME device for a follow-up connection.
	/// Covers the user reading the game list + picking one between the fetch and the launch.
	const RECENT_TTL: Duration = Duration::from_secs(90);

	/// Is a session from this pubkey already authorized — either ≥1 live session (same-host co-op)
	/// OR a successful auth within [`RECENT_TTL`] (the fetch→launch gap)? Called at auth time to
	/// decide whether to skip the OTP consume + Allow/Deny popup. Only for the same post-quantum
	/// identity: the pubkey alone does not ride on what another client was let in for.
	pub(crate) fn is_authorized(pubkey: &[u8; 32], pq: Option<&[u8; 32]>) -> bool {
		if PREAUTHED.lock().unwrap().get(pubkey).is_some_and(|live| live.values().any(|p| p.as_ref() == pq)) {
			return true;
		}
		RECENT
			.lock()
			.unwrap()
			.get(pubkey)
			.is_some_and(|(t, .., p)| p.as_ref() == pq && t.elapsed() < RECENT_TTL)
	}

	/// Was the device last let in (or put back) without control? The pre-authorization of a
	/// follow-up session must not hand out more than the host user gave.
	pub(crate) fn view_only(pubkey: &[u8; 32]) -> bool {
		RECENT.lock().unwrap().get(pubkey).is_some_and(|(_, v, ..)| *v)
	}

	/// Did the host user block the control of this device by hand, since it last logged in?
	pub(crate) fn blocked(pubkey: &[u8; 32]) -> bool {
		RECENT.lock().unwrap().get(pubkey).is_some_and(|(_, _, b, _)| *b)
	}

	/// The host user took control from this device, or gave it.
	pub(crate) fn set_view_only(pubkey: &[u8; 32], on: bool) {
		if let Some(e) = RECENT.lock().unwrap().get_mut(pubkey) {
			(e.1, e.2) = (on, on);
		}
	}

	/// Record that session `sid` of this device became authorized (list it + stamp
	/// the recent-auth time so a follow-up connect within [`RECENT_TTL`] skips re-auth).
	/// Call once per accepted session, AFTER approval.
	pub(crate) fn add(pubkey: [u8; 32], pq: Pq, sid: u64, view_only: bool, blocked: bool) {
		// The flag first: a session connecting meanwhile must not see the device authorized
		// without also seeing that it may only watch.
		RECENT.lock().unwrap().insert(pubkey, (Instant::now(), view_only, blocked, pq));
		PREAUTHED.lock().unwrap().entry(pubkey).or_default().insert(sid, pq);
	}

	/// Drop session `sid` of this device (and the entry with its last one). Called on session
	/// teardown; a session that is not listed (any more) changes nothing.
	pub(crate) fn remove(pubkey: &[u8; 32], sid: u64) {
		let mut g = PREAUTHED.lock().unwrap();
		if let Some(live) = g.get_mut(pubkey) {
			live.remove(&sid);
			if live.is_empty() {
				g.remove(pubkey);
			}
		}
	}

	/// Hosts this client asked to connect BACK (the session menu's "reverse direction"), by their
	/// static pubkey → when asked. The client started the role swap itself, so that host's
	/// connect within [`REVERSE_TTL`] is let in without a password or an Allow/Deny popup — once.
	static REVERSE: LazyLock<Mutex<HashMap<[u8; 32], (Instant, Pq)>>> =
		LazyLock::new(|| Mutex::new(HashMap::new()));
	const REVERSE_TTL: Duration = Duration::from_secs(60);

	/// We asked the host with this key to connect back to us (reverse direction).
	pub(crate) fn expect_reverse(pubkey: [u8; 32], pq: Pq) {
		REVERSE.lock().unwrap().insert(pubkey, (Instant::now(), pq));
	}

	/// Is this incoming device the host we asked to connect back? Consumes the expectation.
	/// One with another post-quantum identity is not that host.
	pub(crate) fn take_reverse(pubkey: &[u8; 32], pq: Option<&[u8; 32]>) -> bool {
		let mut g = REVERSE.lock().unwrap();
		g.retain(|_, (t, _)| t.elapsed() < REVERSE_TTL);
		g.get(pubkey).is_some_and(|(_, p)| p.as_ref() == pq) && g.remove(pubkey).is_some()
	}

	/// Drop the recent-auth grace for this device (it removed its own pairing): a reconnect
	/// within [`RECENT_TTL`] must authenticate again. Live sessions stay listed.
	pub(crate) fn forget_recent(pubkey: &[u8; 32]) {
		RECENT.lock().unwrap().remove(pubkey);
		crate::twofa::forget_proof(pubkey);
	}

	/// Devices passed to [`forget`], and when (see [`forgotten_since`]).
	static FORGOTTEN: LazyLock<Mutex<HashMap<[u8; 32], Instant>>> =
		LazyLock::new(|| Mutex::new(HashMap::new()));

	/// The host user disconnected or revoked this device: nothing it did before lets a new
	/// session in, not even another pane that is still open.
	pub(crate) fn forget(pubkey: &[u8; 32]) {
		// Marked last, under a lock held all along: a session that was let in by what goes away
		// here waits in `forgotten_since` and finds the mark.
		let mut marks = FORGOTTEN.lock().unwrap();
		PREAUTHED.lock().unwrap().remove(pubkey);
		forget_recent(pubkey);
		marks.insert(*pubkey, Instant::now());
	}

	/// Was the device forgotten at or after `at`? For a session that was let in without proving
	/// anything itself, on what the device did before `at`.
	pub(crate) fn forgotten_since(pubkey: &[u8; 32], at: Instant) -> bool {
		FORGOTTEN.lock().unwrap().get(pubkey).is_some_and(|t| *t >= at)
	}

	/// The owner changed the access settings (`access`).
	/// Also the go_online re-run hook: a fresh serve loop has no live sessions, so clear the set
	/// (mirrors `reset_redirect_all`). Prevents a stranded pre-auth entry from a session
	/// whose teardown was skipped by an abort surviving across reconnects.
	pub(crate) fn clear_all() {
		PREAUTHED.lock().unwrap().clear();
		RECENT.lock().unwrap().clear();
		crate::twofa::forget_proofs();
	}
}

/// Maximum number of Allow/Deny popups that may be open at the same time.
///
/// An id-cycling attacker who sends a fresh connection on each of N relay ids
/// would otherwise open N always-on-top, focused, Critical-attention windows —
/// a desktop-level denial of service. This cap limits the damage: once this
/// many popups are open, a new connection gets no window of its own and only a
/// password can let it in ([`popup_plan`]).
const MAX_CONCURRENT_POPUPS: usize = 3;

/// What a connection that has to ask gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PopupPlan {
	/// The Allow/Deny popup, raced against the password.
	Show,
	/// Too many popups are open: the password alone decides. Refusing here would let anyone
	/// who keeps [`MAX_CONCURRENT_POPUPS`] requests open lock out an owner who types the password.
	PasswordOnly,
	/// No popup and no password to check: nothing could let it in.
	Refuse,
}

fn popup_plan(open: usize, has_password: bool) -> PopupPlan {
	if open < MAX_CONCURRENT_POPUPS {
		PopupPlan::Show
	} else if has_password {
		PopupPlan::PasswordOnly
	} else {
		PopupPlan::Refuse
	}
}

/// Count of currently-open Allow/Deny popup windows.
static OPEN_POPUP_COUNT: AtomicUsize = AtomicUsize::new(0);

/// RAII guard that holds one slot in [`OPEN_POPUP_COUNT`] and releases it — plus
/// closes the popup window if it is still open — on drop.
///
/// Owning this guard for the full lifetime of [`race_host_auth`] (including across
/// every `.await` point) ensures the count is ALWAYS decremented, even when:
///   - the operator closes the decorated popup via the OS title-bar X / Alt+F4
///     (the `WindowEvent::Destroyed` handler resolves the pending oneshot, the race
///     exits normally, and the guard drops);
///   - the per-session task is aborted (e.g. `go_online` is re-run while a race is
///     in progress): Tokio cancels the future at the current `.await` point, which
///     drops the guard and triggers `Drop::drop`, releasing the slot even though the
///     code after the `select!` loop never runs (C2 fix).
///
/// `close_approval_window` now only closes the OS window; the counter update is
/// exclusively managed here, preventing any double-decrement.
pub(crate) struct PopupSlotGuard {
	app: AppHandle,
	id: u64,
}

impl Drop for PopupSlotGuard {
	fn drop(&mut self) {
		// Release the popup slot unconditionally. Saturating to guard against any
		// hypothetical double-drop (shouldn't happen, but safe).
		OPEN_POPUP_COUNT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
			Some(n.saturating_sub(1))
		})
		.ok();
		// Seat host: a request still open here was cut short (task aborted).
		crate::seat::auth_abandon(self.id);
		// Close the window if it is still open (it may already be gone if the
		// operator dismissed it with the OS chrome — that's fine).
		if let Some(win) = self.app.get_webview_window(&format!("approve-{}", self.id)) {
			let _ = win.close();
		}
	}
}

/// Spawn the Allow/Deny popup as a separate, focused, always-on-top window that
/// requests the user's attention (they may be in another app).
///
/// Returns a [`PopupSlotGuard`] on success. The caller MUST hold the guard for the
/// entire duration of the auth race — dropping it (including on task cancellation)
/// unconditionally releases the popup slot and closes the window.
pub(crate) fn open_approval_window(
	app: &AppHandle,
	id: u64,
	peer: &str,
	pw_status: &str,
	peer_key: Option<&[u8; 32]>,
	peer_name: &str,
) -> Option<PopupSlotGuard> {
	// Pulsar Split seat host: nobody sits at the seat — the operator at the Pulsar Split
	// manager answers (`auth.request` → `auth.decide`). Same slot cap as the popups.
	if crate::seat::auth_request(id, pw_status == "pair", peer, peer_key, peer_name, pw_status) {
		OPEN_POPUP_COUNT.fetch_add(1, Ordering::Relaxed);
		return Some(PopupSlotGuard { app: app.clone(), id });
	}
	// Locked session: nobody can answer, and building a webview there wedges the event loop
	// (ui_start.rs). No popup = the password path alone decides, like a failed window.
	if !crate::ui_start::windows_allowed() {
		tracing::info!(%peer, "session locked — no approval popup (password only)");
		return None;
	}
	// A relay id is a grouped 9-digit string ("482 913 056"); normalize it to plain
	// digits for the popup. A DIRECT (relay-less) connect's `peer` is an address like
	// "192.168.1.5:9000" — digit-stripping that yields meaningless "192168159000", so
	// pass it through verbatim (the popup renders it as-is, ungrouped). Detect a relay
	// id by: despaced value is exactly 9 ASCII digits.
	let despaced: String = peer.chars().filter(|c| !c.is_whitespace()).collect();
	let is_relay_id = despaced.len() == 9 && despaced.chars().all(|c| c.is_ascii_digit());
	let peer_q: String = if is_relay_id {
		despaced
	} else {
		// Escape for safe injection into a JS double-quoted string literal.
		peer.replace('\\', "\\\\").replace('"', "\\\"")
	};
	// Inject the request details before the page loads (more reliable than a query
	// string surviving the asset URL).
	let init = format!("window.__APPROVE__={{id:{id},peer:\"{peer_q}\",pw:\"{pw_status}\"}};");
	match WebviewWindowBuilder::new(
		app,
		format!("approve-{id}"),
		WebviewUrl::App("index.html".into()),
	)
	.initialization_script(&init)
	.background_color(crate::splash::window_bg(app))
	.title(crate::i18n::t("title.approve"))
	.inner_size(400.0, 300.0)
	.resizable(false)
	.always_on_top(true)
	.center()
	.focused(true)
	.build()
	{
		Ok(win) => {
			OPEN_POPUP_COUNT.fetch_add(1, Ordering::Relaxed);
			let _ = win.request_user_attention(Some(tauri::UserAttentionType::Critical));
			// The call above lands before the popup is on screen, and Windows does not flash a
			// window that is not shown yet: ask again once it is, and flash the main window's
			// taskbar button too, so a host busy in another app sees Pulsar wants an answer.
			let handle = app.clone();
			let label = format!("approve-{id}");
			std::thread::spawn(move || {
				std::thread::sleep(std::time::Duration::from_millis(400));
				let h = handle.clone();
				let _ = handle.run_on_main_thread(move || {
					if let Some(w) = h.get_webview_window(&label) {
						if !w.is_focused().unwrap_or(false) {
							let _ = w.request_user_attention(Some(tauri::UserAttentionType::Critical));
						}
					}
					if let Some(main) = h.get_webview_window("main") {
						if !main.is_focused().unwrap_or(false) {
							let _ = main.request_user_attention(Some(tauri::UserAttentionType::Critical));
						}
					}
				});
			});
			Some(PopupSlotGuard { app: app.clone(), id })
		}
		Err(e) => {
			tracing::warn!(%e, "approval window failed to open");
			None
		}
	}
}

/// Close the approval popup window.
///
/// The counter decrement is handled exclusively by [`PopupSlotGuard::drop`]; this
/// function only closes the OS window so the caller does not need to hold a window
/// handle when signalling early exit (e.g. idle timeout).
fn close_approval_window(app: &AppHandle, id: u64) {
	// Close the window if it is still open (it may already be gone if the
	// operator dismissed it with the OS chrome — that's fine, we just skip).
	if let Some(win) = app.get_webview_window(&format!("approve-{id}")) {
		let _ = win.close();
	}
	// Answered (or timed out): the main window's taskbar button stops asking for attention.
	if let Some(main) = app.get_webview_window("main") {
		let _ = main.request_user_attention(None);
	}
}

/// The operator's answer to the Allow/Deny popup. `view_only` grants the session but
/// immediately revokes its CONTROL (the serve loop drops the client's input) — the
/// popup's de-emphasized secondary action. Only meaningful when `allow` is true.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AuthDecision {
	pub allow: bool,
	pub view_only: bool,
}

/// The approval popup's Allow / Allow-view-only / Deny buttons call this to resolve
/// the request.
#[tauri::command]
pub(crate) async fn respond_request(
	state: State<'_, AppState>,
	id: u64,
	allow: bool,
	view_only: bool,
) -> Result<(), String> {
	if let Some(tx) = state.pending.lock().unwrap().remove(&id) {
		let _ = tx.send(AuthDecision {
			allow,
			view_only: allow && view_only,
		});
	}
	Ok(())
}

/// Result of [`race_host_auth`]: whether the connection was approved, and how.
pub(crate) struct RaceOutcome {
	pub approved: bool,
	/// The password that let it in (a one-time password is already used up and rotated here).
	/// None for a passwordless Allow.
	pub proof: Option<Proof>,
	/// The operator picked "Allow view-only" — the session is accepted but starts
	/// with control revoked. False for every non-popup path (password, auto-allow).
	pub view_only: bool,
	/// The host USER let it in (Allow on the popup), not a password. A host with 2FA on
	/// asks for the code only when no human approved (see `host_totp`).
	pub by_operator: bool,
}

/// Host: open the Allow/Deny popup AND, at the same time, race it against a correct
/// password arriving over the session. Accept on whichever lands first — so the
/// host can approve passwordlessly while the client is still being asked for one.
/// `custom_pw` is the persistent connect password (Settings → Security; may be empty).
pub(crate) async fn race_host_auth(
	session: &mut pulsar_core::Session,
	app: &AppHandle,
	pending: &Arc<Mutex<HashMap<u64, oneshot::Sender<AuthDecision>>>>,
	next_req: &Arc<AtomicU64>,
	peer: &str,
	src: &throttle::Source,
	custom_pw: &str,
	peer_key: Option<&[u8; 32]>,
) -> RaceOutcome {
	// Cap concurrent popups: an id-cycling attacker opens a fresh connection on
	// each relay id, each reaching this race before the popup limit is known.
	// If the cap is already at the maximum: no new popup, no new window, no new
	// attention steal (C8 fix). The password still works, within the throttle.
	let has_password = !custom_pw.is_empty() || !crate::commands::current_otp(app).is_empty();
	let plan = popup_plan(OPEN_POPUP_COUNT.load(Ordering::Relaxed), has_password);
	if plan != PopupPlan::Show {
		tracing::warn!(
			%peer,
			limit = MAX_CONCURRENT_POPUPS,
			?plan,
			"auth: concurrent popup cap reached — not opening a new window"
		);
	}
	if plan == PopupPlan::Refuse {
		return RaceOutcome { approved: false, proof: None, view_only: false, by_operator: false };
	}

	let id = next_req.fetch_add(1, Ordering::SeqCst);
	let (tx, mut rx) = oneshot::channel::<AuthDecision>();
	pending.lock().unwrap().insert(id, tx);
	if plan == PopupPlan::Show {
		let _ = app.emit(
			"session",
			SessionEvent {
				kind: "request".into(),
				peer: peer.into(),
				// Pre-accept (Allow/Deny popup): no session id assigned yet.
				sid: 0,
				detail: "wait".into(),
			},
		);
	}
	// Hold the guard for the entire race. Its Drop impl decrements OPEN_POPUP_COUNT
	// and closes the window regardless of how the race exits — normal return, timeout,
	// or future cancellation (task abort via JoinHandle::abort when go_online restarts).
	// This is the C2 fix: a cancelled task can no longer leak a popup slot.
	let _popup_guard = match plan {
		PopupPlan::Show => open_approval_window(app, id, peer, "wait", peer_key, ""),
		_ => None,
	};

	// Inactivity deadline: a client that sends NO password attempt within this
	// window is auto-denied. ONLY actual password submissions (ClientAuth::Password)
	// re-arm this timer — bare keepalives (Ping) must NOT re-arm it, because a
	// peer that keeps pinging without ever sending a password would otherwise pin
	// the popup open indefinitely (C8 root cause fix).
	const IDLE: std::time::Duration = std::time::Duration::from_secs(60);
	// Absolute budget: regardless of password retries the popup is always closed
	// and the peer is denied after this wall-clock cap. This bounds the popup
	// lifetime even for a peer that keeps submitting wrong passwords forever.
	const MAX_TOTAL: std::time::Duration = std::time::Duration::from_secs(120);

	let idle_deadline = tokio::time::sleep(IDLE);
	tokio::pin!(idle_deadline);
	let absolute_deadline = tokio::time::sleep(MAX_TOTAL);
	tokio::pin!(absolute_deadline);

	// (approved, proof, view_only, by_operator)
	let result: (bool, Option<Proof>, bool, bool) = loop {
		tokio::select! {
			biased;
			d = &mut rx => break match d {
				Ok(dec) if dec.allow => (true, None, dec.view_only, true),
				_ => (false, None, false, false),
			},
			// Idle timeout: client sent no useful message recently → deny.
			_ = &mut idle_deadline => {
				tracing::debug!(%peer, "auth: idle timeout — auto-denying");
				break (false, None, false, false);
			}
			// Absolute budget exhausted: deny regardless of activity.
			_ = &mut absolute_deadline => {
				tracing::warn!(%peer, "auth: absolute time budget exhausted — denying");
				break (false, None, false, false);
			}
			msg = recv_client_auth(session) => {
				match msg {
					ClientAuth::Attempt(attempt) => {
						// A real password attempt: re-arm the idle deadline so the
						// operator has time to respond after a retry, but the absolute
						// cap above still applies regardless.
						idle_deadline.as_mut().reset(tokio::time::Instant::now() + IDLE);
						// Either the rotating one-time password or the persistent
						// connect password (Settings → Security) unlocks the session.
						// The connect password is a snapshot: it is never rotated.
						match check_password(session, app, attempt, src, custom_pw).await {
							PwCheck::Accepted(proof) => break (true, Some(proof), false, false),
							PwCheck::Locked => break (false, None, false, false),
							PwCheck::Wrong if throttle::locked_out(src).is_some() => {
								break (false, None, false, false);
							}
							PwCheck::Wrong => {}
						}
						let _ = need_password(session).await; // wrong → ask client to retry
					}
					// Keepalive / Ping: do NOT re-arm the idle deadline. A peer that
					// only sends pings without ever submitting a password would
					// otherwise hold the popup open forever (C8 root cause). The
					// absolute deadline above is the only bound for a pure-keepalive
					// attacker; the idle deadline auto-denies once keepalives stop.
					ClientAuth::Keepalive => {}
					ClientAuth::Gone => break (false, None, false, false),
				}
			}
		}
	};
	pending.lock().unwrap().remove(&id);
	crate::seat::auth_finish(id, result.0, result.3, result.2);
	// close_approval_window closes the OS window; _popup_guard.drop() (below) handles
	// OPEN_POPUP_COUNT. Call it explicitly here so the window closes before we return
	// (the guard will still decrement the counter when it drops at end-of-scope).
	if plan == PopupPlan::Show {
		close_approval_window(app, id);
	}
	RaceOutcome {
		approved: result.0,
		proof: result.1,
		view_only: result.2,
		by_operator: result.3,
	}
}

/// Host: ask the host user to PAIR a device (the pairing popup: `open_approval_window` with
/// `pw = "pair"`). `Some(allow)` once they decide (the popup denies itself after 30 s),
/// `None` when no popup could be shown (the concurrent-popup cap, a window error) or nobody
/// answered in time.
pub(crate) async fn ask_operator_pair(
	app: &AppHandle,
	pending: &Arc<Mutex<HashMap<u64, oneshot::Sender<AuthDecision>>>>,
	next_req: &Arc<AtomicU64>,
	peer: &str,
	peer_key: &[u8; 32],
	peer_name: &str,
) -> Option<bool> {
	if OPEN_POPUP_COUNT.load(Ordering::Relaxed) >= MAX_CONCURRENT_POPUPS {
		tracing::warn!(%peer, "pairing: concurrent popup cap reached — not asking");
		return None;
	}
	let id = next_req.fetch_add(1, Ordering::SeqCst);
	let (tx, rx) = oneshot::channel::<AuthDecision>();
	pending.lock().unwrap().insert(id, tx);
	let guard = open_approval_window(app, id, peer, "pair", Some(peer_key), peer_name);
	let out = if guard.is_some() {
		match tokio::time::timeout(std::time::Duration::from_secs(40), rx).await {
			Ok(Ok(d)) => Some(d.allow),
			_ => None,
		}
	} else {
		None
	};
	pending.lock().unwrap().remove(&id);
	crate::seat::auth_ended(
		id,
		match out {
			Some(true) => "paired",
			Some(false) => "denied",
			None => "timeout",
		},
	);
	close_approval_window(app, id);
	drop(guard);
	tracing::info!(%peer, decision = ?out, "pairing: operator decision");
	out
}

/// Which secret the client prompt asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptKind {
	Password,
	Totp,
}

/// The open client prompt: its answer channel, request id and what it asks for.
type OpenPrompt = (oneshot::Receiver<Option<String>>, u64, PromptKind);

fn open_pw_prompt(
	app: &AppHandle,
	pw_pending: &Arc<Mutex<HashMap<u64, oneshot::Sender<Option<String>>>>>,
	next_auth: &Arc<AtomicU64>,
	peer: &str,
	kind: PromptKind,
	retry: bool,
) -> (u64, oneshot::Receiver<Option<String>>) {
	let id = next_auth.fetch_add(1, Ordering::SeqCst);
	let (tx, rx) = oneshot::channel::<Option<String>>();
	pw_pending.lock().unwrap().insert(id, tx);
	let _ = app.emit(
		"auth-prompt",
		AuthPrompt {
			req: id,
			peer: peer.into(),
			kind: if kind == PromptKind::Totp { "totp" } else { "password" },
			retry,
		},
	);
	(id, rx)
}

/// User-facing text for a client auth send failure. A password for an old host is
/// refused locally (it would travel in a form a MITM relay could read).
fn auth_err(e: pulsar_core::ConnError) -> String {
	match e {
		pulsar_core::ConnError::PeerOutdated => crate::i18n::t("err.peer_outdated").into(),
		e => e.to_string(),
	}
}

/// Client: authenticate over the session. Sends an empty request first (which makes
/// the host show its Allow/Deny popup + ask us to prompt), then races the host's
/// approval against the user typing the password. A host with 2FA on then asks for the
/// authenticator code (`NeedTotp`) — the same prompt, in its code form. Returns
/// `Ok(true)` if accepted.
pub(crate) async fn client_authenticate(
	sess: &mut pulsar_core::Session,
	app: &AppHandle,
	pw_pending: &Arc<Mutex<HashMap<u64, oneshot::Sender<Option<String>>>>>,
	next_auth: &Arc<AtomicU64>,
	peer: &str,
	saved_pw: Option<&str>,
) -> Result<bool, String> {
	// A password saved for this device (Devices → edit) goes up front, so a host that
	// accepts it never opens the prompt. An old host can't take a PAKE password: fall back
	// to the empty probe (the prompt then appears as before).
	let mut upfront = saved_pw.filter(|p| !p.is_empty());
	match upfront {
		Some(pw) => match send_auth(sess, pw).await {
			Err(pulsar_core::ConnError::PeerOutdated) => {
				upfront = None;
				send_auth(sess, "").await.map_err(auth_err)?
			}
			r => r.map_err(auth_err)?,
		},
		None => send_auth(sess, "").await.map_err(auth_err)?,
	}
	let mut prompt: Option<OpenPrompt> = None;
	let cleanup = |id: u64| {
		pw_pending.lock().unwrap().remove(&id);
	};
	// (Re)open the prompt for `kind` unless that same prompt is already up: a repeated ask
	// that only answers our probe must not flash a new modal. A retry always re-opens it
	// (the UI shows "wrong").
	let reprompt = |cur: Option<OpenPrompt>, kind: PromptKind, retry: bool| -> OpenPrompt {
		match cur {
			Some(p) if p.2 == kind && !retry => p,
			cur => {
				if let Some((_, id, _)) = cur {
					cleanup(id);
				}
				let (id, rx) = open_pw_prompt(app, pw_pending, next_auth, peer, kind, retry);
				(rx, id, kind)
			}
		}
	};
	// Every message here is one UDP datagram, and nothing re-sent a lost one: a lost probe or
	// a lost verdict parked the connect for the whole 40 s AUTH_TIMEOUT (2026-11-09, a
	// policed 3 Mbit link: the host accepted, its `Ok` never arrived). So the empty probe is
	// repeated while no answer has come at all; a host that already accepted answers it with
	// `Ok` again (pulsar-core serve loop), one still deciding with `NeedPassword`, one waiting
	// for the 2FA code with `NeedTotp`.
	let mut answered = false;
	let mut probes = 0u32;
	loop {
		match prompt.take() {
			// Waiting for both the host's reply and the user's answer.
			Some((mut rx, id, kind)) => {
				tokio::select! {
					biased;
					ans = &mut rx => {
						cleanup(id);
						match ans {
							Ok(Some(a)) if kind == PromptKind::Totp => send_totp(sess, &a).await.map_err(auth_err)?,
							Ok(Some(a)) => send_auth(sess, &a).await.map_err(auth_err)?,
							_ => return Ok(false), // user cancelled
						}
					}
					out = recv_host_auth(sess) => match out {
						HostAuth::Ok => { cleanup(id); return Ok(true); }
						HostAuth::Denied | HostAuth::Gone => { cleanup(id); return Ok(false); }
						// The prompt is already open and the user hasn't submitted (submitting
						// leaves this branch): this answers a probe below, or repeats the first ask.
						HostAuth::NeedPassword => prompt = Some(reprompt(Some((rx, id, kind)), PromptKind::Password, false)),
						HostAuth::NeedTotp(retry) => prompt = Some(reprompt(Some((rx, id, kind)), PromptKind::Totp, retry)),
						HostAuth::Other => prompt = Some((rx, id, kind)), // keepalive: keep waiting
					},
					// While the host user decides on the Allow/Deny popup (or the user reads the
					// code off their phone), keep asking: if a verdict was lost, the host answers
					// this probe again.
					_ = tokio::time::sleep(PROMPT_PROBE_EVERY) => {
						send_auth(sess, "").await.map_err(auth_err)?;
						prompt = Some((rx, id, kind));
					}
				}
			}
			// Not prompting yet: read the host's reply, re-probing while it hasn't answered.
			None => {
				let out = if answered || probes >= PROBE_MAX {
					recv_host_auth(sess).await
				} else {
					// A saved password went up front as a PAKE offer: an empty probe would drop
					// the client's PAKE state (the host's reply could then never be confirmed and
					// would count as a wrong guess), so wait longer and repeat the offer instead.
					let every = if upfront.is_some() { UPFRONT_PROBE_EVERY } else { PROBE_EVERY };
					match tokio::time::timeout(every, recv_host_auth(sess)).await {
						Ok(out) => out,
						Err(_) => {
							probes += 1;
							send_auth(sess, upfront.unwrap_or("")).await.map_err(auth_err)?;
							continue;
						}
					}
				};
				answered = true;
				match out {
					HostAuth::Ok => return Ok(true),
					HostAuth::Denied | HostAuth::Gone => return Ok(false),
					HostAuth::NeedPassword => prompt = Some(reprompt(None, PromptKind::Password, false)),
					HostAuth::NeedTotp(retry) => prompt = Some(reprompt(None, PromptKind::Totp, retry)),
					HostAuth::Other => {}
				}
			}
		}
	}
}

/// How long the host waits for the client's 2FA code after asking for it.
const TOTP_WAIT: std::time::Duration = std::time::Duration::from_secs(90);
/// Wrong 2FA codes in one connection attempt before the host gives up on it.
const TOTP_MAX_TRIES: u32 = 5;

/// Host: the second factor. Called when a connection passed the password (or unattended
/// access let it in) and this host has a 2FA secret. Asks the client for the current
/// authenticator code and checks it; wrong codes count against the same per-source throttle
/// as wrong passwords, and against the 2FA budget of all sources. A client too old to answer is refused (it would otherwise wait on
/// a message it cannot read). Returns whether the code was right.
pub(crate) async fn host_totp(
	session: &mut pulsar_core::Session,
	app: &AppHandle,
	secret: &str,
	peer: &str,
	src: &throttle::Source,
	device: Option<crate::twofa::DeviceKey>,
	revoked: impl Fn() -> bool,
) -> bool {
	if !session.peer_supports_totp().await {
		tracing::info!(%peer, "2FA: client too old to answer the TOTP challenge — rejecting");
		return false;
	}
	let deadline = tokio::time::Instant::now() + TOTP_WAIT;
	let mut wrong = 0u32;
	let _ = need_totp(session, false).await;
	loop {
		let reply = match tokio::time::timeout_at(deadline, recv_totp(session)).await {
			Ok(r) => r,
			Err(_) => {
				tracing::info!(%peer, "2FA: no code in time — rejecting");
				return false;
			}
		};
		match reply {
			TotpReply::Code(code) => {
				if revoked() {
					tracing::info!(%peer, "2FA: the pairing was removed meanwhile — rejecting");
					return false;
				}
				// Before looking at the code: the answer is the same for a right one.
				if !throttle::begin(src) {
					tracing::warn!(%peer, "2FA: throttled — rejecting");
					return false;
				}
				if !throttle::take(Secret::Totp, src) {
					// Not checked, so not this source's fault: others used up the budget.
					throttle::refund(src);
					tracing::warn!(%peer, "2FA: throttled — rejecting");
					return false;
				}
				let check = crate::twofa::check_code(secret, &code);
				if check != CodeCheck::Wrong {
					throttle::refund(src);
					throttle::give_back(Secret::Totp, src);
				}
				if check == CodeCheck::Right {
					tracing::info!(%peer, "2FA: code accepted");
					crate::twofa::note_proof(device, secret);
					return true;
				}
				// A used code is no guess, but the client hears the same: ask for another one.
				wrong += 1;
				tracing::info!(%peer, wrong, ?check, "2FA: code not accepted");
				if check == CodeCheck::Wrong {
					if let Some(n) = throttle::totp_alert(src) {
						crate::toast::guessing(app, n);
					}
				}
				if wrong >= TOTP_MAX_TRIES {
					return false;
				}
				let _ = need_totp(session, true).await;
			}
			TotpReply::Probe => {
				let _ = need_totp(session, wrong > 0).await;
			}
			TotpReply::Other => {}
			TotpReply::Gone => return false,
		}
	}
}

/// How often the client repeats its empty access probe while the host hasn't answered at all,
/// and how many times (then it just waits, bounded by the caller's AUTH_TIMEOUT).
const PROBE_EVERY: std::time::Duration = std::time::Duration::from_millis(800);
const PROBE_MAX: u32 = 12;
/// The re-probe interval while a saved password's PAKE offer is in flight (each repeat
/// restarts the PAKE, so give one round trip plenty of room first).
const UPFRONT_PROBE_EVERY: std::time::Duration = std::time::Duration::from_secs(3);
/// How often it re-probes while its password prompt is open (the host user is deciding).
const PROMPT_PROBE_EVERY: std::time::Duration = std::time::Duration::from_secs(3);

/// Unit tests for the throttle module.
#[cfg(test)]
mod tests {
	use super::throttle::{self, Secret, Source};
	use std::sync::Mutex;
	use std::time::{Duration, Instant};

	/// Serializes the two global-counter tests so they don't race on
	/// `GLOBAL_FAILURES` (a process-global static).  Per-peer tests do not need
	/// this lock — they use distinct peer keys and `clear()` is idempotent.
	static GLOBAL_TEST_LOCK: Mutex<()> = Mutex::new(());

	/// Interleaving `clear()` calls (which happen on every approved connection,
	/// including passwordless Allow and connect_password logins) must NOT reset the
	/// source-independent global counter — otherwise an attacker who cycles relay ids
	/// and waits for any legitimate login between batches would permanently prevent
	/// the global threshold from being crossed and the OTP would never rotate.
	#[test]
	fn global_counter_not_reset_by_clear() {
		let _guard = GLOBAL_TEST_LOCK.lock().unwrap();
		// Ensure clean state: a prior test or a prior rotation in this process
		// must not leave a `last_rotation` that suppresses this test's rotation.
		throttle::reset_global_for_test();
		// Record GLOBAL_MAX_FAILURES - 1 wrong guesses from different "peers"
		// (simulating relay-id cycling), interleaved with successful auths from
		// unrelated peers via clear().  The counter must NOT revert to zero.
		// GLOBAL_MAX_FAILURES = 20; we drive it to 19 with interspersed clears.
		let mut rotated = false;
		for i in 0..19u32 {
			// Simulate a legitimate user getting approved between every two guesses.
			if i % 2 == 0 {
				throttle::clear(&Source::new(&format!("legit-peer-{i}"), None));
			}
			// Wrong guess from an attacker cycling ids.
			if throttle::note_global_failure() {
				rotated = true;
				break;
			}
		}
		// After 19 failures (none of which were reset by the clear() calls) the
		// counter should be at 19, not zero.  One more failure must cross the
		// threshold and signal rotation.
		assert!(!rotated, "OTP rotated too early (expected exactly 20 failures)");
		let triggered = throttle::note_global_failure(); // 20th failure
		assert!(triggered, "global OTP-rotation guard did not fire after 20 total failures interleaved with successful auths");
	}

	/// C9 fix: a second attacker batch of 20 wrong guesses that arrives immediately
	/// after the first rotation must NOT trigger a second rotation — the cooldown
	/// gate must suppress it so the legitimate user's displayed code stays valid.
	#[test]
	fn global_rotation_cooldown_prevents_rapid_rechurn() {
		let _guard = GLOBAL_TEST_LOCK.lock().unwrap();
		// Start from a state where a rotation just happened (last_rotation = now).
		throttle::reset_global_for_test();
		// Drive 20 failures to trigger the first rotation (no prior rotation → fires).
		for _ in 0..20u32 {
			throttle::note_global_failure();
		}
		// At this point last_rotation = Some(now). Drive another 20 failures immediately.
		let mut second_rotation = false;
		for _ in 0..20u32 {
			if throttle::note_global_failure() {
				second_rotation = true;
			}
		}
		// The cooldown must have suppressed the second rotation.
		assert!(
			!second_rotation,
			"C9: attacker triggered a second OTP rotation within the cooldown window; \
			 the displayed code was churned away from the legitimate user"
		);
	}

	/// A clear() from an approved peer must still reset THAT peer's per-peer
	/// attempt counter (this is the intended behaviour — not a regression).
	#[test]
	fn clear_resets_per_peer_counter() {
		let peer = &Source::new("per-peer-clear-test", None);
		// Record some failures for the peer.
		assert!(throttle::begin(peer));
		assert!(throttle::begin(peer));
		// Should not be locked out yet (threshold is 5).
		assert!(throttle::locked_out(peer).is_none());
		// Clearing removes the entry.
		throttle::clear(peer);
		// After clear, locked_out returns None (no entry).
		assert!(throttle::locked_out(peer).is_none());
	}

	/// Attempts are charged when they start: sessions opened together share the allowance,
	/// and a right one is given back.
	#[test]
	fn parallel_attempts_share_one_allowance() {
		let src = &Source::new("parallel-attempts-test", None);
		let started = (0..20).filter(|_| throttle::begin(src)).count();
		assert_eq!(started, 5);
		assert!(throttle::locked_out(src).is_some());
		throttle::refund(src);
		assert!(throttle::locked_out(src).is_none());
		assert!(throttle::begin(src));
	}

	/// A new port or another address of the same IPv6 /64 is the same source.
	#[test]
	fn sources_group_addresses() {
		let begin = |p: &str| throttle::begin(&Source::new(p, None));
		for i in 0..5 {
			assert!(begin(&format!("[2001:db8:1:2::{i}]:900{i}")));
			assert!(begin(&format!("203.0.113.7:900{i}")));
		}
		assert!(!begin("[2001:db8:1:2:ffff::1]:9000"));
		assert!(begin("[2001:db8:1:3::1]:9000"));
		assert!(!begin("[::ffff:203.0.113.7]:9000"));
		assert!(begin("203.0.113.8:9000"));
	}

	/// New relay ids do not give fresh guesses, a known device keeps its own, and an empty
	/// budget grows back (never a permanent lockout). The only test on the strangers' budget.
	#[test]
	fn strangers_share_a_budget_and_known_devices_do_not() {
		let now = Instant::now();
		let owner = &Source::new("482 913 056", Some(&[7; 32]));
		for (secret, burst) in [(Secret::Totp, 10), (Secret::Password, 20)] {
			let stranger = |i: u32, at| throttle::take_at(secret, &Source::new(&format!("id {i}"), None), at);
			assert_eq!((0..1000).filter(|i| stranger(*i, now)).count(), burst);
			assert!(throttle::take_at(secret, owner, now));
			throttle::give_back(secret, owner);
			// One more per 5 minutes, up to the burst again.
			assert!(!stranger(1, now + Duration::from_secs(299)));
			assert!(stranger(2, now + Duration::from_secs(300)));
			assert!(!stranger(3, now + Duration::from_secs(599)));
			assert!(stranger(4, now + Duration::from_secs(600)));
			let later = now + Duration::from_secs(86_400);
			assert_eq!((0..1000).filter(|i| stranger(*i, later)).count(), burst);
			// The known device's budget is bounded too.
			assert_eq!((0..1000).filter(|_| throttle::take_at(secret, owner, now)).count(), burst);
		}
		// A right guess is given back.
		let guest = &Source::new("guest", Some(&[8; 32]));
		for _ in 0..50 {
			assert!(throttle::take_at(Secret::Totp, guest, now));
			throttle::give_back(Secret::Totp, guest);
		}
	}

	/// Guessing without a pause gets about one 2FA code an hour, the host user hears of it once a
	/// day, and a quiet day brings the full budget back.
	#[test]
	fn sustained_2fa_guessing_slows_down_and_alerts_once_a_day() {
		let now = Instant::now();
		let told = Mutex::new(None);
		// A budget of its own (the strangers' one belongs to the test above).
		let src = &Source::new("guesser", Some(&[11; 32]));
		let (mut day1, mut rest, mut alerts) = (0, 0, Vec::new());
		for minute in 0..30 * 1440u64 {
			let at = now + Duration::from_secs(minute * 60);
			if throttle::take_at(Secret::Totp, src, at) {
				*(if minute < 1440 { &mut day1 } else { &mut rest }) += 1;
				alerts.extend(throttle::totp_alert_at(src, at, &told));
			}
		}
		assert!((40..=45).contains(&day1), "{day1}");
		assert!(rest <= 29 * 25, "{rest}");
		assert_eq!(alerts[0], 10);
		assert!((29..=30).contains(&alerts.len()), "{}", alerts.len());
		let later = now + Duration::from_secs(32 * 86_400);
		assert_eq!((0..100).filter(|_| throttle::take_at(Secret::Totp, src, later)).count(), 10);
	}

	/// A few typos do not raise the alarm, and right codes do not count.
	#[test]
	fn typos_do_not_alert() {
		let (now, told) = (Instant::now(), Mutex::new(None));
		let src = &Source::new("owner", Some(&[12; 32]));
		for _ in 0..50 {
			assert!(throttle::take_at(Secret::Totp, src, now));
			throttle::give_back(Secret::Totp, src);
		}
		for _ in 0..9 {
			assert!(throttle::take_at(Secret::Totp, src, now));
			assert_eq!(throttle::totp_alert_at(src, now, &told), None);
		}
	}

	/// A known device's lockout does not depend on what others do under its address.
	#[test]
	fn known_device_is_not_locked_out_by_its_address() {
		let peer = "198.51.100.4:9000";
		for _ in 0..5 {
			throttle::begin(&Source::new(peer, None));
		}
		assert!(throttle::locked_out(&Source::new(peer, None)).is_some());
		assert!(throttle::begin(&Source::new(peer, Some(&[9; 32]))));
	}

	/// Requests that hold every popup slot must not keep an owner with the password out.
	#[test]
	fn full_popup_slots_leave_the_password_usable() {
		use super::{popup_plan, PopupPlan, MAX_CONCURRENT_POPUPS};
		assert_eq!(popup_plan(0, true), PopupPlan::Show);
		assert_eq!(popup_plan(MAX_CONCURRENT_POPUPS - 1, false), PopupPlan::Show);
		assert_eq!(popup_plan(MAX_CONCURRENT_POPUPS, true), PopupPlan::PasswordOnly);
		assert_eq!(popup_plan(MAX_CONCURRENT_POPUPS + 1, false), PopupPlan::Refuse);
	}

	/// The static key alone does not ride on what another post-quantum identity was let in for.
	#[test]
	fn a_grace_is_for_one_identity() {
		let _g = crate::access::test_lock();
		use super::preauth;
		let (key, pq, other) = ([0xE5; 32], [1; 32], [2; 32]);
		preauth::add(key, Some(pq), 1, false, false);
		let holds = || [Some(&pq), Some(&other), None].map(|p| preauth::is_authorized(&key, p));
		assert_eq!(holds(), [true, false, false], "live");
		preauth::remove(&key, 1);
		assert_eq!(holds(), [true, false, false], "the 90 s after it");
		preauth::forget(&key);
		assert_eq!(holds(), [false; 3]);
		// The host we asked to connect back: once, and only that one.
		preauth::expect_reverse(key, Some(pq));
		assert!(!preauth::take_reverse(&key, Some(&other)) && !preauth::take_reverse(&key, None));
		assert!(preauth::take_reverse(&key, Some(&pq)) && !preauth::take_reverse(&key, Some(&pq)));
	}

	/// A follow-up session of a device let in without control starts without control.
	#[test]
	fn preauth_remembers_view_only() {
		let _g = crate::access::test_lock();
		use super::preauth;
		let key = [42; 32];
		preauth::add(key, None, 1, true, false);
		assert!(preauth::is_authorized(&key, None) && preauth::view_only(&key));
		preauth::remove(&key, 1);
		assert!(preauth::is_authorized(&key, None) && preauth::view_only(&key));
		preauth::set_view_only(&key, false);
		assert!(!preauth::view_only(&key));
		preauth::set_view_only(&key, true);
		assert!(preauth::view_only(&key) && preauth::blocked(&key));
		preauth::forget_recent(&key);
		assert!(!preauth::is_authorized(&key, None));
		// Revoking also ends what a live session gives its device.
		preauth::add(key, None, 2, false, false);
		preauth::forget_recent(&key);
		assert!(preauth::is_authorized(&key, None));
		preauth::forget(&key);
		assert!(!preauth::is_authorized(&key, None));
	}

	/// What today's quick reconnects rely on: a second pane while one is open, and a new session
	/// shortly after the last one ended by itself (network drop, client restart, library launch).
	#[test]
	fn preauth_covers_a_second_pane_and_a_quick_reconnect() {
		let _g = crate::access::test_lock();
		use super::preauth;
		let key = [43; 32];
		let began = Instant::now();
		preauth::add(key, None, 1, false, false);
		preauth::add(key, None, 2, false, false);
		preauth::remove(&key, 1);
		assert!(preauth::is_authorized(&key, None));
		preauth::remove(&key, 2);
		assert!(preauth::is_authorized(&key, None), "a session that ended by itself leaves the 90 s");
		assert!(!preauth::forgotten_since(&key, began));
	}

	/// The host user disconnects one of two panes: the device has to authenticate again, the other
	/// pane is left alone, and a session that authenticated since keeps its place.
	#[test]
	fn a_disconnected_device_must_authenticate_again() {
		let _g = crate::access::test_lock();
		use super::{disconnect, preauth};
		use crate::state::{ConnInfo, ConnMode};
		use std::collections::HashMap;
		let key = [44; 32];
		let other = [45; 32];
		let device = Some((key, None));
		let conn = |peer_key| ConnInfo {
			peer: "1".into(),
			since_ms: 0,
			mode: ConnMode::Remote,
			view_only: false,
			blocked: false,
			peer_key: Some(peer_key),
			cursor_label: true,
		};
		let active = Mutex::new(HashMap::from([(1, conn(key)), (2, conn(key)), (3, conn(other))]));
		let (tx1, mut rx1) = tokio::sync::oneshot::channel();
		let (tx2, mut rx2) = tokio::sync::oneshot::channel();
		let incoming = Mutex::new(HashMap::from([(1, ("1".to_string(), tx1)), (2, ("1".to_string(), tx2))]));
		let began = Instant::now();
		preauth::add(key, None, 1, false, false);
		preauth::add(key, None, 2, false, false);
		preauth::add(other, None, 3, false, false);
		crate::twofa::note_proof(device, "S");
		disconnect(&active, &incoming, 1);
		assert!(rx1.try_recv().is_ok() && rx2.try_recv().is_err(), "only that pane ends");
		assert!(!preauth::is_authorized(&key, None) && !crate::twofa::proved(device, "S"));
		assert!(preauth::is_authorized(&other, None), "another device is not touched");
		// A session let in on the old pre-authorization while this happened is caught by the mark.
		assert!(preauth::forgotten_since(&key, began));
		assert!(!preauth::forgotten_since(&key, Instant::now() + Duration::from_millis(1)));
		// It logs in again; the old panes ending do not take that away.
		preauth::add(key, None, 4, false, false);
		preauth::remove(&key, 1);
		preauth::remove(&key, 2);
		preauth::forget_recent(&key);
		assert!(preauth::is_authorized(&key, None));
		preauth::remove(&key, 4);
		assert!(!preauth::is_authorized(&key, None));
	}
}

/// The client password prompt replies here (`null` = cancelled).
#[tauri::command]
pub(crate) async fn submit_password(
	state: State<'_, AppState>,
	req: u64,
	password: Option<String>,
) -> Result<(), String> {
	if let Some(tx) = state.pw_pending.lock().unwrap().remove(&req) {
		let _ = tx.send(password);
	}
	Ok(())
}

/// Host: forcibly disconnect a connected SESSION by its session id. The connections
/// window passes the row's `sid` so kicking pane B of a same-host co-op pair leaves
/// pane A (a different sid from the same device) untouched. The device's next session has to
/// authenticate again (a paired one still needs no password).
#[tauri::command]
pub(crate) async fn disconnect_peer(
	state: State<'_, AppState>,
	sid: u64,
) -> Result<(), String> {
	disconnect(&state.active, &state.incoming, sid);
	Ok(())
}

/// End session `sid`. The host user wants its device gone, so neither its pre-authorization nor
/// its last 2FA code brings it back ([`preauth::forget`]).
pub(crate) fn disconnect(
	active: &Mutex<HashMap<u64, crate::state::ConnInfo>>,
	incoming: &Mutex<HashMap<u64, (String, oneshot::Sender<()>)>>,
	sid: u64,
) {
	if let Some(k) = crate::state::peer_key(active, sid) {
		preauth::forget(&k);
	}
	let session = incoming.lock().unwrap().remove(&sid);
	if let Some((_peer, tx)) = session {
		let _ = tx.send(());
	}
}

/// Host: forcibly disconnect EVERY connected session. Called when the app enters gaming mode
/// (a pure-client personality where nobody may be connected to this machine) — authoritative
/// over the `incoming` map, so it tears down sessions even if the UI's session list missed one.
#[tauri::command]
pub(crate) async fn disconnect_all_peers(
	app: AppHandle,
	state: State<'_, AppState>,
) -> Result<(), String> {
	preauth::clear_all();
	let entries: Vec<_> = state.incoming.lock().unwrap().drain().collect();
	for (_sid, (_peer, tx)) in entries {
		let _ = tx.send(());
	}
	// Entering gaming mode kicks every inbound session, so the Active Connections
	// window has nothing left to show — close it. The per-session teardown path
	// doesn't always reach it (e.g. a window opened manually from the sidebar with
	// nothing connected), so close it explicitly here.
	crate::connections::close(&app);
	Ok(())
}
