//! Small shared helpers + process-wide statics used across the command modules:
//! path resolution, relay/target address parsing, session lookup, fps/rotation
//! helpers, and the one-time CLI/probe statics.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use pulsar_core::proto::{DeviceId, PublicKey};
use pulsar_core::service::{DataMsg, InputEvent};
use pulsar_core::Node;
use tauri::{AppHandle, Manager};

use crate::events::AutoConnect;
use crate::state::AppState;

/// Cached result of the one-time ddagrab→CUDA→NVENC zero-copy probe (true only when
/// the display adapter is the NVIDIA GPU). Avoids re-probing every stream.
pub(crate) static DDAGRAB_ZEROCOPY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Serializes all read-modify-write operations on `known_peers.json` so that two
/// concurrent first-connects to different peers don't clobber each other's TOFU pin.
/// A plain `std::sync::Mutex` (not tokio) is fine here: the critical section is a
/// synchronous file read + write; holding it across an `.await` is never needed.
static PEERS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// CLI auto-connect target: `pulsar --connect <id|ip> [--connect-pw <pw>]` makes the app
/// connect to that device as soon as it's online — for a kiosk/unattended client and for
/// automated end-to-end testing (no manual ID entry / clicking). Set once in `run()`,
/// consumed once by the frontend on startup.
pub(crate) static AUTO_CONNECT: std::sync::OnceLock<Option<AutoConnect>> =
	std::sync::OnceLock::new();

/// The dir holding Pulsar's data files (config, identity, pairings, pins, saved creds): the
/// per-user app config dir, or `%ProgramData%\Pulsar\shared` in shared mode
/// (`shared_mode.rs`, Settings → General → "Shared Pulsar for all users").
pub(crate) fn data_dir(app: &AppHandle) -> PathBuf {
	// Pulsar Split seat host: the per-seat dir the service made (`--data-dir`); never the
	// per-user or shared dir (and never resolve shared mode as SYSTEM).
	if let Some(d) = crate::seat::data_dir() {
		return d;
	}
	crate::shared_mode::data_dir(app.path().app_config_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

pub(crate) fn config_path(app: &AppHandle) -> PathBuf {
	data_dir(app).join("config.json")
}

/// File holding this device's persistent X25519 identity (32 secret bytes). Per-user mode:
/// the per-user app config dir, so the relay-assigned device ID is stable across restarts and
/// distinct per OS user (ASTER / Duo seats stay separate). Shared mode: one machine identity
/// in the admin-only shared dir (see `data_dir`).
pub(crate) fn identity_path(app: &AppHandle) -> PathBuf {
	data_dir(app).join("identity.key")
}

/// Per-user file pinning each connected device id → the X25519 public key we first
/// saw behind it (trust-on-first-use). The relay maps pubkey → id but never proves
/// WHICH pubkey owns an id to the requester — it only enforces `target == id` with
/// its own token check — so a malicious/compromised relay (the self-hostable,
/// ciphertext-only threat model) or an attacker that won the pubkey→id registration
/// race could otherwise answer in a known target's place with its own key and the
/// client would transparently trust it. Pinning the key here lets `connect_pinned`
/// hard-fail a later connect whose key changed, instead of silently substituting it.
fn known_peers_path(app: &AppHandle) -> PathBuf {
	data_dir(app).join("known_peers.json")
}

/// Compose the `known_peers.json` map key from a relay endpoint and a device id.
///
/// IDs are minted per-relay (each relay's `by_pubkey` is independent), so the same
/// 9-digit ID legitimately denotes DIFFERENT devices on different relays.  Scoping
/// the pin to `(relay, id)` prevents a TOFU pin learned on relay A from
/// short-circuiting (or hard-failing) a connect made through relay B, which is the
/// C17 bug: switching to a self-hosted relay where the same ID maps to a different
/// device made that device permanently unconnectable.
fn peer_key_entry(relay: &str, id: &DeviceId) -> String {
	// Normalise the relay string: strip surrounding whitespace and lower-case so that
	// "127.0.0.1:21116" and "127.0.0.1:21116 " aren't two different scopes.
	format!("{}/{}", relay.trim().to_ascii_lowercase(), id.0)
}

/// The pinned public key for a device id on a specific relay, if we've connected to it
/// before. Keyed by (relay, id) — see `peer_key_entry` — so that a pin learned on one
/// relay does not influence connects made through a different relay.
pub(crate) fn known_peer_key(app: &AppHandle, relay: &str, id: &DeviceId) -> Option<PublicKey> {
	let raw = std::fs::read_to_string(known_peers_path(app)).ok()?;
	let map: std::collections::HashMap<String, String> = serde_json::from_str(&raw).ok()?;
	let hex = map.get(&peer_key_entry(relay, id))?;
	let mut key = [0u8; 32];
	if hex.len() != 64 {
		return None;
	}
	for (i, b) in key.iter_mut().enumerate() {
		*b = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
	}
	Some(key)
}

/// Remove the pinned key for `(relay, id)` from known_peers.json, so the next
/// connect re-pins via TOFU. Called by the `forget_peer` Tauri command when the
/// user confirms they want to accept a new identity behind a known relay ID (e.g.
/// after `ConnError::IdentityChanged` is surfaced as a UI prompt).
pub(crate) fn forget_peer_key(app: &AppHandle, relay: &str, id: &DeviceId) {
	let path = known_peers_path(app);
	let _guard = PEERS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let mut map: std::collections::HashMap<String, String> = std::fs::read_to_string(&path)
		.ok()
		.and_then(|raw| serde_json::from_str(&raw).ok())
		.unwrap_or_default();
	let entry = peer_key_entry(relay, id);
	if !map.contains_key(&entry) {
		return; // nothing to do
	}
	map.remove(&entry);
	if let Ok(json) = serde_json::to_string(&map) {
		atomic_write_json(&path, &json);
	}
}

/// Record the pubkey first seen behind `(relay, id)` (TOFU). No-op if already
/// pinned — a later key change must NOT silently overwrite the pin (that is the
/// very substitution we guard against), so `connect_pinned` rejects the mismatched
/// connect upstream and this is never reached for a changed key on a known id.
fn pin_peer_key(app: &AppHandle, relay: &str, id: &DeviceId, key: &PublicKey) {
	let path = known_peers_path(app);
	// Hold the lock for the entire read-check-write sequence so two concurrent
	// first-connects to different peers can't each read the same on-disk map and
	// then clobber each other's pin with their respective std::fs::write calls.
	let _guard = PEERS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let mut map: std::collections::HashMap<String, String> = std::fs::read_to_string(&path)
		.ok()
		.and_then(|raw| serde_json::from_str(&raw).ok())
		.unwrap_or_default();
	let entry = peer_key_entry(relay, id);
	if map.contains_key(&entry) {
		return;
	}
	let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
	map.insert(entry, hex);
	if let Some(dir) = path.parent() {
		let _ = std::fs::create_dir_all(dir);
	}
	if let Ok(json) = serde_json::to_string(&map) {
		atomic_write_json(&path, &json);
	}
}

/// Write `json` to `path` atomically: write to a sibling `.tmp` file first, then
/// rename over `path`. On POSIX, `rename(2)` is atomic and POSIX-guaranteed; on
/// Windows, `std::fs::rename` is NOT atomic but is still far safer than an in-place
/// truncate-then-write (the worst outcome of a rename race is the tmp file being
/// orphaned, not a zero-byte or half-written target). This prevents a crash during
/// `std::fs::write` from leaving a partial/corrupt JSON that silently resets all pins.
/// The data is flushed to the disk before the rename: a power loss could otherwise leave the
/// new name on an empty file.
pub(crate) fn atomic_write_json(path: &std::path::Path, json: &str) {
	let tmp = path.with_extension("json.tmp");
	let write = || {
		use std::io::Write;
		let mut f = std::fs::File::create(&tmp)?;
		f.write_all(json.as_bytes())?;
		f.sync_all()
	};
	if let Err(e) = write() {
		tracing::warn!("could not write {}: {e}", tmp.display());
	} else {
		if let Err(e) = std::fs::rename(&tmp, path) {
			tracing::warn!("known_peers: rename failed, falling back to direct write: {e}");
			let _ = std::fs::write(path, json);
			let _ = std::fs::remove_file(&tmp);
		}
	}
}

/// Resolve a user-entered `host:port` (IP or DNS name) to a socket address.
/// Prefers IPv4 — the relay binds `0.0.0.0`, and `localhost` often resolves to
/// `::1` first, which would never reach an IPv4-only relay.
///
/// A host with no port (e.g. just a hostname/IP) gets the standard relay port —
/// so typing "192.168.1.50" works without also typing ":21116". The stored/
/// displayed config value is untouched; only the address actually used here
/// gets the default port.
pub(crate) async fn resolve_relay(addr: &str) -> Option<SocketAddr> {
	let with_port;
	let addr = if addr.contains(':') {
		addr
	} else {
		with_port = format!("{addr}:{}", pulsar_core::proto::DEFAULT_RELAY_PORT);
		with_port.as_str()
	};
	if let Ok(parsed) = addr.parse::<SocketAddr>() {
		return Some(parsed);
	}
	let resolved: Vec<SocketAddr> = tokio::net::lookup_host(addr).await.ok()?.collect();
	resolved
		.iter()
		.copied()
		.find(SocketAddr::is_ipv4)
		.or_else(|| resolved.first().copied())
}

/// Parse an `IP` or `IP:port` target into a socket address; a bare IP gets the
/// default node port. Returns `None` for a non-address (e.g. a 9-digit relay ID).
pub(crate) fn parse_target_addr(s: &str) -> Option<SocketAddr> {
	if let Ok(sa) = s.parse::<SocketAddr>() {
		return Some(sa);
	}
	if let Ok(ip) = s.parse::<IpAddr>() {
		return Some(SocketAddr::new(ip, pulsar_core::proto::DEFAULT_NODE_PORT));
	}
	None
}

/// Resolve a direct-connect target (`IP`, `IP:port`, `host`, or `host:port`) to a
/// socket address, defaulting to the node port. Extends [`parse_target_addr`] with
/// DNS resolution (IPv4 first — the host binds an IPv4 socket) so a hostname target
/// connects too, not only a literal IP. Returns `None` for a non-address (e.g. a
/// 9-digit relay ID), so the caller falls through to the relay-ID path.
pub(crate) async fn resolve_direct_target(s: &str) -> Option<SocketAddr> {
	if let Some(sa) = parse_target_addr(s) {
		return Some(sa);
	}
	// A bare relay ID (9 digits) has neither a dot nor a colon — skip DNS.
	if !s.contains('.') && !s.contains(':') {
		return None;
	}
	let with_port = if s.contains(':') {
		s.to_string()
	} else {
		format!("{s}:{}", pulsar_core::proto::DEFAULT_NODE_PORT)
	};
	let resolved: Vec<SocketAddr> = tokio::net::lookup_host(&with_port).await.ok()?.collect();
	resolved
		.iter()
		.copied()
		.find(SocketAddr::is_ipv4)
		.or_else(|| resolved.first().copied())
}

/// Resolve a typed target — a 9-digit relay ID, or an IP / IP:port for a direct
/// (relay-less) connect — and open a session. Returns the session + a display
/// label (grouped ID or the address). The ID path is unchanged; an IP routes to
/// `connect_direct` (in-band key exchange), after which OTP auth / serve are
/// byte-for-byte identical.
///
/// `discovery` enables the SAME-LAN FAST PATH for ID targets: when the LAN
/// beacon already knows this device id, connect straight to its LAN endpoint.
/// The relay rendezvous would hand two same-NAT peers their PUBLIC (hairpin)
/// addresses, and consumer routers forward a 15 Mbit hairpin flow with heavy
/// loss (measured 14.7% on this network) — the LAN path sidesteps the router's
/// WAN side entirely. Falls back to the relay rendezvous within 1.5 s.
pub(crate) async fn connect_target(
	app: &AppHandle,
	node: &Arc<Node>,
	discovery: Option<Arc<pulsar_core::discovery::Discovery>>,
	target: &str,
	network_mode: pulsar_core::config::NetworkMode,
	relay: &str,
) -> Result<(pulsar_core::Session, String), String> {
	let res = connect_target_inner(app, node, discovery, target, network_mode, relay).await;
	let res = match res {
		Ok((s, label)) => check_pq_pin(app, relay, &s).await.map(|()| (s, label)),
		Err(e) => Err(e),
	};
	if let Err(e) = &res {
		// Every failed connect lands in the log with the path that produced it — the UI only
		// shows the friendly mapping, which can't tell the paths apart.
		tracing::warn!(target, ?network_mode, error = %e, "connect failed");
	}
	res
}

/// Post-quantum TOFU, next to the X25519 pin: the hash of the ML-DSA-87 identity a relay
/// device id first showed (`known_peers_pq.json`, same `(relay, id)` keys). A later
/// connect to that id must show the same key AND still be post-quantum: a different key is
/// `IDENTITY_CHANGED`, a missing one (an attacker stripping the upgrade, or a downgrade to
/// an old build) is `PQ_DOWNGRADE`. Typed-IP targets have no id to pin (as for X25519).
async fn check_pq_pin(app: &AppHandle, relay: &str, s: &pulsar_core::Session) -> Result<(), String> {
	let id = s.peer();
	if id.0 == 0 {
		return Ok(());
	}
	let got = s.peer_pq_key().await.map(|k| k.iter().map(|b| format!("{b:02x}")).collect::<String>());
	let path = data_dir(app).join("known_peers_pq.json");
	let entry = peer_key_entry(relay, &id);
	let _guard = PEERS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let mut map: std::collections::HashMap<String, String> = std::fs::read_to_string(&path)
		.ok()
		.and_then(|raw| serde_json::from_str(&raw).ok())
		.unwrap_or_default();
	match (map.get(&entry), got) {
		(Some(pinned), Some(got)) if *pinned != got => {
			tracing::warn!(id = %id.grouped(), "post-quantum identity changed — refused");
			Err(format!("IDENTITY_CHANGED:{}", id.grouped()))
		}
		(Some(_), None) => {
			tracing::warn!(id = %id.grouped(), "device was post-quantum before, not now — refused");
			Err(format!("PQ_DOWNGRADE:{}", id.grouped()))
		}
		(None, Some(got)) => {
			map.insert(entry, got);
			if let Ok(json) = serde_json::to_string(&map) {
				atomic_write_json(&path, &json);
			}
			Ok(())
		}
		_ => Ok(()),
	}
}

/// Forget the post-quantum pin too (with `forget_peer_key`).
pub(crate) fn forget_peer_pq_key(app: &AppHandle, relay: &str, id: &DeviceId) {
	let path = data_dir(app).join("known_peers_pq.json");
	let _guard = PEERS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let mut map: std::collections::HashMap<String, String> = std::fs::read_to_string(&path)
		.ok()
		.and_then(|raw| serde_json::from_str(&raw).ok())
		.unwrap_or_default();
	if map.remove(&peer_key_entry(relay, id)).is_some() {
		if let Ok(json) = serde_json::to_string(&map) {
			atomic_write_json(&path, &json);
		}
	}
}

/// `ConnError::P2pFailed` reads "direct P2P connection failed and relay fallback is
/// disabled" — true ONLY in P2P-only mode. The core also returns it for a handshake that never
/// completed (and the direct-IP path, which has no relay at all), so outside P2P-only report
/// what the user can act on instead of pointing them at a Network setting that is already on.
fn describe_conn_error(
	e: &pulsar_core::ConnError,
	id: Option<DeviceId>,
	network_mode: pulsar_core::config::NetworkMode,
) -> String {
	use pulsar_core::config::NetworkMode;
	match (e, id) {
		(pulsar_core::ConnError::P2pFailed, Some(id)) if network_mode != NetworkMode::P2pOnly => {
			pulsar_core::ConnError::TargetUnreachable(id).to_string()
		}
		// Direct IP: no relay is involved, so "relay disabled" is never the reason.
		(pulsar_core::ConnError::P2pFailed, None) => {
			"the device did not answer at that address (timed out)".into()
		}
		_ => e.to_string(),
	}
}

async fn connect_target_inner(
	app: &AppHandle,
	node: &Arc<Node>,
	discovery: Option<Arc<pulsar_core::discovery::Discovery>>,
	target: &str,
	network_mode: pulsar_core::config::NetworkMode,
	relay: &str,
) -> Result<(pulsar_core::Session, String), String> {
	let s = target.trim();
	if let Some(addr) = resolve_direct_target(s).await {
		// An explicit IP/host target IS a direct connect by definition — honored even
		// in relay-only mode (there is no relay route to a raw address). No id to pin
		// against (the address IS the identity here), so no TOFU.
		let sess = node
			.connect_direct(addr, None)
			.await
			.map_err(|e| describe_conn_error(&e, None, network_mode))?;
		return Ok((sess, addr.to_string()));
	}
	let id = DeviceId::parse(s).ok_or_else(|| crate::i18n::t("err.badTarget").to_string())?;
	// TOFU: the key we pinned the FIRST time we connected to this (relay, id) pair,
	// if any. Scoped to the relay endpoint so that a pin learned on relay A does not
	// hard-fail (or silently pass) a connect made through relay B — the same 9-digit
	// ID can map to a different physical device on a different relay (C17 fix).
	let pinned = known_peer_key(app, relay, &id);
	// Relay-only must NOT take the same-LAN direct shortcut — the whole point of
	// that mode is that traffic goes through the relay (policy/diagnostics).
	let lan_allowed = !matches!(
		network_mode,
		pulsar_core::config::NetworkMode::RelayOnly
	);
	// A peer found over a VPN overlay (ZeroTier, Tailscale, ...) is not on a real LAN: keep its
	// address as an ALTERNATIVE path and decide after the regular connect (see below).
	let mut overlay_addr: Option<SocketAddr> = None;
	if let Some(disc) = discovery.filter(|_| lan_allowed) {
		let lan = disc
			.peers()
			.await
			.into_iter()
			.find(|p| p.id == Some(id))
			.map(|p| p.addr)
			.filter(|a| {
				let overlay = pulsar_core::discovery::is_overlay_vpn_addr(a.ip());
				if overlay {
					overlay_addr = Some(*a);
				}
				!overlay
			});
		if let Some(addr) = lan {
			match tokio::time::timeout(
				std::time::Duration::from_millis(1500),
				node.connect_direct(addr, pinned),
			)
			.await
			{
				Ok(Ok(sess)) => {
					tracing::info!(%addr, id = %id.grouped(), "same-LAN fast path: connected directly (discovery match)");
					if let Some(k) = sess.peer_pubkey().await {
						pin_peer_key(app, relay, &id, &k);
					}
					return Ok((sess, id.grouped()));
				}
				// The peer answered with a different key than we pinned: surface the
				// actionable identity-changed error immediately (with the real id, not
				// the DeviceId(0) placeholder from the direct path) rather than spending
				// another relay round-trip to discover the same thing.
				Ok(Err(pulsar_core::ConnError::IdentityChanged(_))) => {
					return Err(format!("IDENTITY_CHANGED:{}", id.grouped()));
				}
				_ => {
					tracing::info!(%addr, "LAN fast path failed — falling back to the relay rendezvous");
				}
			}
		}
	}
	// Path choice when the host is ALSO reachable over a VPN overlay: a relayed internet path
	// loses to the overlay's direct one (the relay is an extra hop — measured 2026-11-08:
	// ~125 ms relayed vs ~38 ms over ZeroTier). A direct internet path is timed against the
	// overlay and the clearly faster one wins: the two routes can differ a lot (an ISP peering
	// detour vs an overlay routed through a nearby node), and near-ties stay on the internet
	// path (no tunnel in the way).
	if let Some(addr) = overlay_addr {
		let internet = node.connect_pinned(id, pinned).await;
		let relayed = matches!(&internet, Ok(s) if s.transport() == pulsar_core::Transport::Relay);
		if let Some(inet) = internet.as_ref().ok().filter(|_| !relayed) {
			let direct_ms = inet.path_latency().await.and_then(|(d, _)| d);
			let t0 = std::time::Instant::now();
			let overlay = tokio::time::timeout(
				std::time::Duration::from_millis(1500),
				node.connect_direct(addr, pinned),
			)
			.await;
			// The handshake is one round trip (Hello → HelloAck) plus key derivation: a slight
			// over-estimate of the overlay's RTT, against the internet path's best probe.
			let overlay_ms = t0.elapsed().as_secs_f32() * 1000.0;
			match (overlay, direct_ms) {
				(Ok(Ok(sess)), Some(d)) if overlay_ms + OVERLAY_MARGIN_MS < d => {
					tracing::info!(%addr, overlay_ms, direct_ms = d, "path choice: VPN overlay (faster than direct internet P2P)");
					if let Ok(mut other) = internet {
						let _ = pulsar_core::service::send_bye(&mut other).await;
					}
					if let Some(k) = sess.peer_pubkey().await {
						pin_peer_key(app, relay, &id, &k);
					}
					return Ok((sess, id.grouped()));
				}
				(Ok(Ok(mut sess)), d) => {
					tracing::info!(overlay = %addr, overlay_ms, direct_ms = ?d, "path choice: direct internet P2P (the VPN overlay isn't clearly faster)");
					let _ = pulsar_core::service::send_bye(&mut sess).await;
				}
				_ => {
					tracing::info!(overlay = %addr, "path choice: direct internet P2P (the VPN overlay didn't answer)");
				}
			}
		} else if let Ok(Ok(sess)) = tokio::time::timeout(
			std::time::Duration::from_millis(1500),
			node.connect_direct(addr, pinned),
		)
		.await
		{
			tracing::info!(
				%addr,
				internet = if relayed { "relayed" } else { "failed" },
				"path choice: direct over the VPN overlay (the internet path would be {})",
				if relayed { "relayed" } else { "unavailable" }
			);
			if let Ok(mut other) = internet {
				// Let the host drop the unused relayed session right away.
				let _ = pulsar_core::service::send_bye(&mut other).await;
			}
			if let Some(k) = sess.peer_pubkey().await {
				pin_peer_key(app, relay, &id, &k);
			}
			return Ok((sess, id.grouped()));
		} else if relayed {
			tracing::info!(%addr, "path choice: relay (the VPN overlay path didn't answer)");
		}
		if let Ok(sess) = internet {
			if let Some(k) = sess.peer_pubkey().await {
				pin_peer_key(app, relay, &id, &k);
			}
			return Ok((sess, id.grouped()));
		}
	}
	let sess = node
		.connect_pinned(id, pinned)
		.await
		.map_err(|e| {
			// Surface a distinct, actionable message for a pinned-key mismatch so the
			// UI can show a "identity changed — forget and retry?" prompt rather than
			// the generic "target unreachable" message. The error string embeds the
			// sentinel prefix `IDENTITY_CHANGED:` + the grouped id so the frontend
			// can parse it without knowing about the Rust enum.
			if matches!(e, pulsar_core::ConnError::IdentityChanged(_)) {
				format!("IDENTITY_CHANGED:{}", id.grouped())
			} else {
				describe_conn_error(&e, Some(id), network_mode)
			}
		})?;
	if let Some(k) = sess.peer_pubkey().await {
		pin_peer_key(app, relay, &id, &k);
	}
	Ok((sess, id.grouped()))
}

/// The VPN overlay must beat a direct internet path by this much to be chosen (its RTT comes
/// from one handshake, the internet path's from the best of several probes).
const OVERLAY_MARGIN_MS: f32 = 15.0;

/// Look up a play session's side-channel sender (clipboard/chat/file/audio).
pub(crate) fn data_sender(
	state: &AppState,
	id: u64,
) -> Result<tokio::sync::mpsc::Sender<DataMsg>, String> {
	state
		.plays
		.lock()
		.unwrap()
		.get(&id)
		.map(|p| p.data_tx.clone())
		.ok_or_else(|| crate::i18n::t("err.session").into())
}

/// True for high-rate, idempotent-ish input that is SAFE to drop under backpressure
/// (the next sample supersedes it): pointer motion / scroll / gamepad snapshots. Press
/// and release EDGES (`PointerButton`/`Key`/`Char`) are NOT coalescible — dropping a
/// release leaves the host with a stuck button or held key (a stuck drag / runaway
/// key-repeat with no recovery until the session ends), so those must never be dropped.
pub(crate) fn is_coalescible_input(ev: &InputEvent) -> bool {
	matches!(
		ev,
		InputEvent::PointerMotion { .. }
			| InputEvent::PointerRelative { .. }
			| InputEvent::Scroll { .. }
			| InputEvent::Gamepad(_)
	)
}

/// Merge two coalescible input events of the same kind into one that means both: relative
/// motion and scroll deltas ADD (no distance lost), an absolute position or a pad snapshot
/// is superseded by the newer one. `Err` gives both back when they don't merge.
pub(crate) fn merge_motion(a: InputEvent, b: InputEvent) -> Result<InputEvent, (InputEvent, InputEvent)> {
	match (a, b) {
		(InputEvent::PointerRelative { dx, dy }, InputEvent::PointerRelative { dx: x, dy: y }) => {
			Ok(InputEvent::PointerRelative { dx: dx + x, dy: dy + y })
		}
		(InputEvent::Scroll { dx, dy }, InputEvent::Scroll { dx: x, dy: y }) => Ok(InputEvent::Scroll { dx: dx + x, dy: dy + y }),
		(InputEvent::PointerMotion { .. }, b @ InputEvent::PointerMotion { .. }) => Ok(b),
		(InputEvent::Gamepad(_), b @ InputEvent::Gamepad(_)) => Ok(b),
		(a, b) => Err((a, b)),
	}
}

/// One queued hand-off to [`input_forwarder_loop`]: the session channel + the event.
pub(crate) type FwdItem = (tokio::sync::mpsc::Sender<InputEvent>, InputEvent);

/// `try_send`, keeping the event (to merge with the next) when the channel is full.
fn try_or_keep(tx: tokio::sync::mpsc::Sender<InputEvent>, ev: InputEvent) -> Option<FwdItem> {
	match tx.try_send(ev) {
		Ok(()) => None,
		Err(tokio::sync::mpsc::error::TrySendError::Full(ev)) => Some((tx, ev)),
		Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => None,
	}
}

/// The forwarder-thread loop behind the Windows hook's and the macOS tap's `fwd`: one
/// ordered queue drained on a plain thread, so the capture callback never blocks.
///
/// Press/release edges wait for a channel slot (`blocking_send`: a dropped UP = a stuck
/// key on the host). Coalescible motion never waits — but on a FULL session channel it is
/// no longer dropped either: it is kept and merged with the following motion of its kind
/// ([`merge_motion`]), retried every millisecond and flushed before the next edge, so a
/// congested moment costs packets, not mouse distance (aim drift after a stall).
pub(crate) fn input_forwarder_loop(
	qrx: std::sync::mpsc::Receiver<FwdItem>,
	label: &'static str,
	mut on_edge: impl FnMut(&InputEvent),
) {
	use std::sync::mpsc::RecvTimeoutError;
	let mut backlog: Option<FwdItem> = None;
	loop {
		let next = if backlog.is_some() {
			match qrx.recv_timeout(std::time::Duration::from_millis(1)) {
				Ok(item) => Some(item),
				Err(RecvTimeoutError::Timeout) => None,
				Err(RecvTimeoutError::Disconnected) => break,
			}
		} else {
			match qrx.recv() {
				Ok(item) => Some(item),
				Err(_) => break,
			}
		};
		let Some((tx, mut ev)) = next else {
			if let Some((btx, bev)) = backlog.take() {
				backlog = try_or_keep(btx, bev);
			}
			continue;
		};
		if let Some((btx, bev)) = backlog.take() {
			if !btx.same_channel(&tx) {
				// Another session took over: best effort for the old one.
				let _ = btx.try_send(bev);
			} else if is_coalescible_input(&ev) {
				match merge_motion(bev, ev) {
					Ok(merged) => ev = merged,
					Err((old, new)) => {
						// Two motion kinds: the older one first, in order.
						let _ = btx.blocking_send(old);
						ev = new;
					}
				}
			} else {
				let _ = btx.blocking_send(bev);
			}
		}
		if is_coalescible_input(&ev) {
			backlog = try_or_keep(tx, ev);
		} else {
			on_edge(&ev);
			if tx.blocking_send(ev).is_err() {
				tracing::warn!("{label}: session channel closed");
			}
		}
	}
	// The capture side is gone: a last try for a motion still held back.
	if let Some((btx, bev)) = backlog {
		let _ = btx.try_send(bev);
	}
}

/// Forward an input event to a specific play session's host.
///
/// The 256-slot input channel is drained one-await-per-event by the hold loop, so a
/// congested link (relay under load, a brief stall) can fill it. On a full channel a
/// `try_send` would DROP the just-arrived event — fatal for press/release semantics if
/// the dropped one is a button/key UP (stuck input on the host). So we only drop
/// coalescible motion; edge events `await` a slot, preserving in-order delivery.
pub(crate) async fn forward(state: &AppState, id: u64, ev: InputEvent) {
	let tx = state.plays.lock().unwrap().get(&id).map(|p| p.input_tx.clone());
	let Some(tx) = tx else { return };
	if is_coalescible_input(&ev) {
		let _ = tx.try_send(ev);
	} else {
		let _ = tx.send(ev).await;
	}
}

/// Nearest stream fps the host offers ({30,60,120}) to a display's refresh rate.
pub(crate) fn nearest_fps(hz: u32) -> u32 {
	// Snap a measured refresh (59.94, 143.9, 164.8, ...) onto the common rate it means;
	// an uncommon panel rate (75, 100) is targeted as-is. 30..240.
	let hz = hz.clamp(30, 240);
	pulsar_core::adapt::ladder::FPS_STEPS
		.iter()
		.copied()
		.find(|f| (*f as i32 - hz as i32).abs() <= 2)
		.unwrap_or(hz)
}

/// Client display refresh → nearest supported stream fps. "Auto" fps targets the client's own
/// screen so motion is as smooth as the panel allows (a 60 Hz panel → 60, a 120 Hz panel → 120).
/// Linux reads it from GDK on the main thread; other platforms default to 60 for now.
#[cfg(target_os = "linux")]
pub(crate) async fn client_auto_fps(app: &AppHandle) -> u32 {
	use gdk::prelude::*;
	let (tx, rx) = tokio::sync::oneshot::channel::<u32>();
	let posted = app
		.run_on_main_thread(move || {
			let hz = gdk::Display::default()
				.and_then(|d| d.monitor(0))
				.map(|m| m.refresh_rate())
				.filter(|r| *r > 0)
				.map(|r| ((r as f64) / 1000.0).round() as u32)
				.unwrap_or(60);
			let _ = tx.send(hz);
		})
		.is_ok();
	let hz = if posted { rx.await.unwrap_or(60) } else { 60 };
	nearest_fps(hz)
}
/// Windows: the refresh of the monitor the Pulsar window is on (EnumDisplaySettings on that
/// monitor's device), so a 120/144/165 Hz panel gets a matching stream.
#[cfg(windows)]
pub(crate) async fn client_auto_fps(app: &AppHandle) -> u32 {
	use windows_sys::Win32::Graphics::Gdi::{
		EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromWindow, DEVMODEW, ENUM_CURRENT_SETTINGS,
		MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
	};
	let Some(hwnd) = crate::process::window_hwnd(app) else {
		return 60;
	};
	let (enum_hz, qdc_hz) = unsafe {
		let mon = MonitorFromWindow(hwnd as _, MONITOR_DEFAULTTONEAREST);
		let mut mi: MONITORINFOEXW = std::mem::zeroed();
		mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
		if GetMonitorInfoW(mon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO) == 0 {
			return 60;
		}
		let mut dm: DEVMODEW = std::mem::zeroed();
		dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
		let enum_hz = if EnumDisplaySettingsW(mi.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm) != 0
			&& dm.dmDisplayFrequency > 1
		{
			dm.dmDisplayFrequency
		} else {
			0
		};
		(enum_hz, qdc_refresh_hz(&mi.szDevice).unwrap_or(0))
	};
	// Windows 11 "Dynamic refresh rate": EnumDisplaySettings reports the rate the panel is
	// running at RIGHT NOW (60 on an idle desktop) while the configured mode is 120 — the
	// display-config path's refresh is the configured mode, so take the higher of the two.
	let hz = enum_hz.max(qdc_hz);
	tracing::info!(enum_hz, qdc_hz, "client display refresh");
	nearest_fps(if hz > 1 { hz } else { 60 })
}

/// The live (virtual) rate of the last display found running "Dynamic refresh rate" (0 = none
/// seen): `DisplayBoost` only switches modes when the session wants more than this.
#[cfg(windows)]
static DRR_PATH_HZ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Windows "Dynamic refresh rate" keeps the panel at its LOW rate for ordinary apps — measured
/// 2026-11-08 on a 120 Hz DRR laptop: a vsync'd window got ~60 presents/s, borderless
/// fullscreen too. Only a display mode the app sets makes it run at the top rate (118-119
/// presents/s), which is what games do. So while a session streams faster than the panel's
/// live rate, switch the panel to its top rate as a TEMPORARY mode (`CDS_FULLSCREEN`: never
/// written to the registry, and Windows reverts it if Pulsar exits or crashes) and restore the
/// user's own mode when the last session ends. Ref-counted across sessions (split view).
#[cfg(windows)]
pub(crate) struct DisplayBoost;

#[cfg(windows)]
static DISPLAY_BOOST: std::sync::Mutex<Option<(Vec<u16>, u32)>> = std::sync::Mutex::new(None);

#[cfg(windows)]
impl DisplayBoost {
	/// Boost the monitor Pulsar's window is on when the session targets `want_fps` above the
	/// panel's live Dynamic-refresh rate. `None` = nothing to do (fixed-rate panel, already at
	/// or above `want_fps`, or the mode switch was refused).
	pub(crate) fn acquire(app: &AppHandle, want_fps: u32) -> Option<DisplayBoost> {
		use windows_sys::Win32::Graphics::Gdi::{
			ChangeDisplaySettingsExW, EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromWindow,
			CDS_FULLSCREEN, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT,
			DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
		};
		let live = DRR_PATH_HZ.load(std::sync::atomic::Ordering::Relaxed);
		if live == 0 || want_fps <= live + 2 {
			return None;
		}
		let hwnd = crate::process::window_hwnd(app)?;
		unsafe {
			let mon = MonitorFromWindow(hwnd as _, MONITOR_DEFAULTTONEAREST);
			let mut mi: MONITORINFOEXW = std::mem::zeroed();
			mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
			if GetMonitorInfoW(mon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO) == 0 {
				return None;
			}
			let dev: Vec<u16> =
				mi.szDevice.iter().copied().take_while(|c| *c != 0).chain(std::iter::once(0)).collect();
			let mut g = DISPLAY_BOOST.lock().unwrap_or_else(|e| e.into_inner());
			if let Some((d, n)) = g.as_mut() {
				if *d == dev {
					*n += 1;
					return Some(DisplayBoost);
				}
				return None;
			}
			let top = qdc_refresh_hz(&mi.szDevice)?;
			if top <= live {
				return None;
			}
			let mut dm: DEVMODEW = std::mem::zeroed();
			dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
			if EnumDisplaySettingsW(dev.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm) == 0 {
				return None;
			}
			let from = dm.dmDisplayFrequency;
			dm.dmDisplayFrequency = top;
			dm.dmFields = DM_DISPLAYFREQUENCY | DM_PELSWIDTH | DM_PELSHEIGHT;
			let r = ChangeDisplaySettingsExW(dev.as_ptr(), &dm, std::ptr::null_mut(), CDS_FULLSCREEN, std::ptr::null());
			if r != DISP_CHANGE_SUCCESSFUL {
				tracing::warn!(code = r, "Dynamic refresh panel: temporary top-rate mode refused");
				return None;
			}
			tracing::info!(from, to = top, want_fps, "Dynamic refresh panel → temporary top-rate mode for the session");
			*g = Some((dev, 1));
			Some(DisplayBoost)
		}
	}
}

#[cfg(windows)]
impl Drop for DisplayBoost {
	fn drop(&mut self) {
		use windows_sys::Win32::Graphics::Gdi::ChangeDisplaySettingsExW;
		let mut g = DISPLAY_BOOST.lock().unwrap_or_else(|e| e.into_inner());
		if let Some((dev, n)) = g.as_mut() {
			*n = n.saturating_sub(1);
			if *n == 0 {
				// NULL mode + no flags = back to the user's registry mode (their Dynamic setting).
				unsafe {
					ChangeDisplaySettingsExW(dev.as_ptr(), std::ptr::null(), std::ptr::null_mut(), 0, std::ptr::null());
				}
				tracing::info!("Dynamic refresh panel: restored the user's display mode");
				*g = None;
			}
		}
	}
}

/// Refresh (Hz) of the active display path whose GDI source is `gdi_name` (`\\.\DISPLAYn`,
/// NUL-terminated), via QueryDisplayConfig. With Windows 11 "Dynamic refresh rate" on, the
/// path runs at a VIRTUAL rate (60 on an idle desktop) and boosts up to the panel mode's
/// physical rate: asked "virtual-refresh-rate aware" (QDC flag 0x40), such a path carries
/// DISPLAYCONFIG_PATH_BOOST_REFRESH_RATE (0x10) and its target mode holds the physical rate
/// (120) — the highest rate the panel will show, which is what we target then.
#[cfg(windows)]
fn qdc_refresh_hz(gdi_name: &[u16]) -> Option<u32> {
	use windows_sys::Win32::Devices::Display::{
		DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
		DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
		DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
	};
	const QDC_VIRTUAL_REFRESH_RATE_AWARE: u32 = 0x40;
	const PATH_BOOST_REFRESH_RATE: u32 = 0x10;
	const MODE_INFO_TYPE_TARGET: i32 = 2;
	let trim = |w: &[u16]| -> Vec<u16> { w.iter().copied().take_while(|c| *c != 0).collect() };
	let want = trim(gdi_name);
	let rate = |num: u32, den: u32| -> u32 {
		if den == 0 {
			0
		} else {
			(num as f64 / den as f64).round() as u32
		}
	};
	// Virtual-refresh aware first; an older Windows rejects the flag → plain query.
	for flags in [QDC_ONLY_ACTIVE_PATHS | QDC_VIRTUAL_REFRESH_RATE_AWARE, QDC_ONLY_ACTIVE_PATHS] {
		unsafe {
			let (mut np, mut nm) = (0u32, 0u32);
			if GetDisplayConfigBufferSizes(flags, &mut np, &mut nm) != 0 {
				continue;
			}
			let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = (0..np).map(|_| std::mem::zeroed()).collect();
			let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = (0..nm).map(|_| std::mem::zeroed()).collect();
			if QueryDisplayConfig(flags, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), std::ptr::null_mut()) != 0 {
				continue;
			}
			for p in paths.iter().take(np as usize) {
				let mut src: DISPLAYCONFIG_SOURCE_DEVICE_NAME = std::mem::zeroed();
				src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
				src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
				src.header.adapterId = p.sourceInfo.adapterId;
				src.header.id = p.sourceInfo.id;
				if DisplayConfigGetDeviceInfo(&mut src.header) != 0 || trim(&src.viewGdiDeviceName) != want {
					continue;
				}
				let r = p.targetInfo.refreshRate;
				let path_hz = rate(r.Numerator, r.Denominator);
				if p.flags & PATH_BOOST_REFRESH_RATE != 0 {
					// Dynamic refresh rate: the target mode's physical vsync is the ceiling.
					let idx = p.targetInfo.Anonymous.modeInfoIdx as usize;
					if let Some(m) = modes.get(idx).filter(|m| m.infoType == MODE_INFO_TYPE_TARGET) {
						let v = m.Anonymous.targetMode.targetVideoSignalInfo.vSyncFreq;
						let phys = rate(v.Numerator, v.Denominator);
						tracing::info!(path_hz, phys_hz = phys, "client display uses Dynamic refresh rate — targeting its top rate");
						DRR_PATH_HZ.store(path_hz, std::sync::atomic::Ordering::Relaxed);
						return Some(path_hz.max(phys));
					}
				}
				return Some(path_hz);
			}
		}
	}
	None
}
#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) async fn client_auto_fps(_app: &AppHandle) -> u32 {
	60
}

/// Host display orientation in degrees (0/90/180/270) for the given GDI device name (Windows:
/// `"DISPLAY1"` — the trimmed form stored in `DisplayInfo::name`; `None` queries the primary
/// display). The captured framebuffer carries this rotation, so the client renders the video
/// rotated by the inverse to show it upright. `PULSAR_HOST_ROTATE` forces a value for all
/// monitors (override/test). Windows-only auto-detect; other host OSes always return 0.
///
/// Passing the streamed monitor's device name is important when the streamed display is NOT the
/// primary: `EnumDisplaySettingsW(NULL, …)` only returns the primary's orientation. A rotated
/// secondary/non-primary monitor would be reported as 0 (wrong) without this.
pub(crate) fn display_rotation(device_name: Option<&str>) -> u32 {
	if let Some(d) = std::env::var("PULSAR_HOST_ROTATE")
		.ok()
		.and_then(|s| s.parse::<u32>().ok())
	{
		return d % 360;
	}
	display_rotation_detect(device_name)
}

#[cfg(windows)]
fn display_rotation_detect(device_name: Option<&str>) -> u32 {
	use windows_sys::Win32::Graphics::Gdi::{
		EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS,
	};
	unsafe {
		let mut dm: DEVMODEW = std::mem::zeroed();
		dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
		// Build the wide device-name string (`\\.\DISPLAYn`) when a specific monitor is
		// requested; pass null to query the primary (EnumDisplaySettingsW contract).
		let name_wide: Option<Vec<u16>> = device_name.map(|n| {
			let full = format!(r"\\.\{n}");
			full.encode_utf16().chain(std::iter::once(0u16)).collect()
		});
		let name_ptr = match name_wide.as_deref() {
			Some(s) => s.as_ptr(),
			None => std::ptr::null(),
		};
		if EnumDisplaySettingsW(name_ptr, ENUM_CURRENT_SETTINGS, &mut dm) != 0 {
			// dmDisplayOrientation (display branch of the DEVMODE union): DMDO_90=1/180=2/270=3.
			return match dm.Anonymous1.Anonymous2.dmDisplayOrientation {
				1 => 90,
				2 => 180,
				3 => 270,
				_ => 0,
			};
		}
	}
	0
}
#[cfg(not(windows))]
fn display_rotation_detect(_device_name: Option<&str>) -> u32 {
	0
}

/// Host: the primary display's refresh rate in Hz, or `None` if unknown. Used to NEGOTIATE the
/// stream fps so the host never encodes faster than its own panel can scan out — a client that
/// asks for 120 fps on a 60 Hz host gets capped to 60 (no point encoding duplicate frames; and the
/// extra load was the user-visible "I picked 120, nothing changes" symptom). `PULSAR_HOST_HZ` forces a
/// value (override if the auto-detect is wrong, or to test). Windows reads `dmDisplayFrequency`
/// (same DEVMODE the rotation detect uses); Linux parses the active `xrandr` mode's `*` rate;
/// other host OSes return `None` and the caller leaves the requested fps as-is.
pub(crate) fn host_panel_hz() -> Option<u32> {
	if let Some(h) = std::env::var("PULSAR_HOST_HZ")
		.ok()
		.and_then(|s| s.parse::<u32>().ok())
		.filter(|h| *h > 0)
	{
		return Some(h);
	}
	host_panel_hz_detect()
}

#[cfg(windows)]
fn host_panel_hz_detect() -> Option<u32> {
	use windows_sys::Win32::Graphics::Gdi::{
		EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS,
	};
	unsafe {
		let mut dm: DEVMODEW = std::mem::zeroed();
		dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
		if EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut dm) != 0 {
			// dmDisplayFrequency: 0 or 1 mean "default/unknown" (per the Win32 docs) — treat as
			// unknown so the caller doesn't clamp to a bogus 1 Hz.
			let hz = dm.dmDisplayFrequency;
			return (hz > 1).then_some(hz);
		}
	}
	None
}

#[cfg(target_os = "linux")]
fn host_panel_hz_detect() -> Option<u32> {
	// `--current`: no output re-probe (see process::linux_displays).
	let out = std::process::Command::new("xrandr").arg("--current").output().ok()?;
	let text = String::from_utf8_lossy(&out.stdout);
	// The active mode line carries the current rate marked with a trailing `*`, e.g.
	// "   1920x1080     60.00*+   59.94    50.00". Take the first `*`-marked token.
	for line in text.lines() {
		for tok in line.split_whitespace() {
			if let Some(rate) = tok.strip_suffix('*').or_else(|| tok.strip_suffix("*+")) {
				if let Ok(hz) = rate.parse::<f64>() {
					let hz = hz.round() as u32;
					if hz > 1 {
						return Some(hz);
					}
				}
			}
		}
	}
	None
}

#[cfg(not(any(windows, target_os = "linux")))]
fn host_panel_hz_detect() -> Option<u32> {
	None
}

/// Host: the primary display's pixel size `(width, height)`, or `None` if unknown. Used to clamp
/// the ffmpeg capture (`x11grab -video_size`) so the host never asks to grab a region LARGER than
/// its screen — ffmpeg dies with "Capture area WxH … outside the screen size" and sends no video
/// (hit when a 1440p-configured stream targets a 1080p host, e.g. an Orange Pi acting as host).
/// Windows captures via the native DXGI path (scales internally), so this is Linux/X11-only;
/// other OSes return `None` and the caller leaves the requested size as-is.
#[cfg(target_os = "linux")]
pub(crate) fn display_size(display: &str) -> Option<(u32, u32)> {
	let disp = if display.is_empty() { ":0" } else { display };
	let out = std::process::Command::new("xrandr")
		.arg("--current") // no output re-probe (see process::linux_displays)
		.env("DISPLAY", disp)
		.output()
		.ok()?;
	let text = String::from_utf8_lossy(&out.stdout);
	// "Screen 0: minimum 320 x 200, current 1920 x 1080, maximum 16384 x 16384"
	let after = text.split("current").nth(1)?;
	let mut nums = after
		.split(|c: char| !c.is_ascii_digit())
		.filter(|s| !s.is_empty());
	let w: u32 = nums.next()?.parse().ok()?;
	let h: u32 = nums.next()?.parse().ok()?;
	(w > 0 && h > 0).then_some((w, h))
}
#[cfg(not(target_os = "linux"))]
pub(crate) fn display_size(_display: &str) -> Option<(u32, u32)> {
	None
}

#[cfg(windows)]
pub(crate) fn is_executable(p: &std::path::Path) -> bool {
	matches!(
		p.extension()
			.and_then(|e| e.to_str())
			.map(|e| e.to_lowercase())
			.as_deref(),
		Some("exe") | Some("bat") | Some("cmd") | Some("lnk")
	)
}

#[cfg(not(windows))]
pub(crate) fn is_executable(p: &std::path::Path) -> bool {
	use std::os::unix::fs::PermissionsExt;
	std::fs::metadata(p)
		.map(|m| m.permissions().mode() & 0o111 != 0)
		.unwrap_or(false)
}

#[cfg(test)]
mod conn_error_tests {
	use super::describe_conn_error;
	use pulsar_core::config::NetworkMode;
	use pulsar_core::proto::DeviceId;
	use pulsar_core::ConnError;

	#[test]
	fn p2p_failed_only_blames_the_relay_setting_in_p2p_only_mode() {
		let id = DeviceId::new(123_456_789).unwrap();
		let unreachable = ConnError::TargetUnreachable(id).to_string();
		for mode in [NetworkMode::Auto, NetworkMode::RelayOnly] {
			assert_eq!(
				describe_conn_error(&ConnError::P2pFailed, Some(id), mode),
				unreachable
			);
		}
		assert_eq!(
			describe_conn_error(&ConnError::P2pFailed, Some(id), NetworkMode::P2pOnly),
			ConnError::P2pFailed.to_string()
		);
		// Direct IP never involves the relay; the text must hit the UI's "unreachable" mapping.
		assert!(
			describe_conn_error(&ConnError::P2pFailed, None, NetworkMode::Auto)
				.contains("timed out")
		);
		// Everything else passes through untouched.
		assert_eq!(
			describe_conn_error(&ConnError::RelayTimeout, Some(id), NetworkMode::Auto),
			ConnError::RelayTimeout.to_string()
		);
	}
}

/// The name this device advertises (LAN beacon, relay identity, the name pushed to peers):
/// the user's own device name, or — while it is still a default — the OS user's display name.
/// The core's default device name is the machine HOSTNAME, so every Windows account on one PC
/// (or two Duo sessions) used to show up as the same "DESKTOP-AB12CD"; a hostname-equal name
/// counts as "not chosen" and the signed-in user's name is shown instead.
/// The core's placeholder device name: "Pulsar Device", or "Pulsar Device" in configs saved
/// by older versions. Either counts as "not chosen".
pub(crate) fn is_placeholder_name(n: &str) -> bool {
	matches!(n, "Pulsar Device" | "Pulsar Cihazı")
}

pub(crate) fn announce_name(device_name: &str) -> String {
	// Seat host: the seat display name, verbatim (unique per machine already).
	if let Some(n) = crate::seat::announce_name() {
		return n;
	}
	let n = device_name.trim();
	let host = machine_hostname();
	if n.is_empty() || is_placeholder_name(n) || host.as_deref().is_some_and(|h| h.eq_ignore_ascii_case(n)) {
		pulsar_core::discovery::os_display_name()
	} else {
		n.to_string()
	}
}

/// The name this device puts in its LAN discovery beacon, which is broadcast every 2 s to
/// everyone on the network (a café, a hotel): a name the user CHOSE (Settings device name, a
/// seat's display name), else the machine's hostname (already public on the LAN through DHCP,
/// mDNS and NetBIOS) — never the OS user's real name, which [`announce_name`] falls back to
/// for authenticated peers. A saved name equal to that real name counts as not chosen, as in
/// Settings. Empty only when the machine has no hostname (receivers show a generic label).
/// Capped at the receivers' 64-byte limit.
pub(crate) fn beacon_name(device_name: &str) -> String {
	if let Some(n) = crate::seat::announce_name() {
		return cap_utf8(n.trim(), 64);
	}
	beacon_name_from(
		device_name,
		machine_hostname().as_deref(),
		&pulsar_core::discovery::os_display_name(),
	)
}

fn beacon_name_from(device_name: &str, host: Option<&str>, real_name: &str) -> String {
	let n = device_name.trim();
	let real = real_name.trim();
	let chosen = !n.is_empty() && !is_placeholder_name(n) && !(!real.is_empty() && n == real);
	cap_utf8(if chosen { n } else { host.unwrap_or("").trim() }, 64)
}

fn cap_utf8(s: &str, max: usize) -> String {
	let mut end = s.len().min(max);
	while !s.is_char_boundary(end) {
		end -= 1;
	}
	s[..end].to_string()
}

pub(crate) fn machine_hostname() -> Option<String> {
	#[cfg(windows)]
	let h = std::env::var("COMPUTERNAME").ok();
	#[cfg(not(windows))]
	let h = std::fs::read_to_string("/proc/sys/kernel/hostname")
		.ok()
		.or_else(|| std::env::var("HOSTNAME").ok())
		.or_else(|| {
			std::process::Command::new("hostname")
				.output()
				.ok()
				.and_then(|o| String::from_utf8(o.stdout).ok())
		});
	h.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod net_tests {
	/// Every host packetizer caps its RTP packets at the same size: the native one
	/// (pulsar-capture, which cannot see pulsar-core on every OS), and the core's (gst, the
	/// ffmpeg CLI URL, libav here) — sized for a 1280-byte overlay / relay MTU.
	#[test]
	fn rtp_sizes_agree() {
		assert_eq!(pulsar_capture::rtp::MTU, pulsar_core::service::media::RTP_MAX_PACKET);
	}

	/// The LAN beacon carries a chosen name, else the hostname — never the OS user's real
	/// name, even when a config saved it as the device name; capped at the receivers' 64
	/// bytes on a char boundary.
	#[test]
	fn beacon_name_is_a_chosen_name_or_the_hostname() {
		let f = super::beacon_name_from;
		assert_eq!(f("", Some("DESKTOP-1"), "Ada Lovelace"), "DESKTOP-1");
		assert_eq!(f("  ", Some("DESKTOP-1"), "Ada Lovelace"), "DESKTOP-1");
		assert_eq!(f("Pulsar Cihazı", Some("DESKTOP-1"), "Ada Lovelace"), "DESKTOP-1");
		assert_eq!(f("Pulsar Device", Some("DESKTOP-1"), "Ada Lovelace"), "DESKTOP-1");
		assert_eq!(f("Ada Lovelace", Some("DESKTOP-1"), "Ada Lovelace"), "DESKTOP-1");
		assert_eq!(f("Ada Lovelace", None, "Ada Lovelace"), "");
		assert_eq!(f("", None, "Ada Lovelace"), "");
		assert_eq!(f("Salon PC", Some("DESKTOP-1"), "Ada Lovelace"), "Salon PC");
		assert_eq!(f("Salon PC", Some("DESKTOP-1"), ""), "Salon PC");
		let long = "ş".repeat(40); // 80 bytes
		let capped = f(&long, None, "");
		assert!(capped.len() <= 64 && capped.chars().all(|c| c == 'ş'), "{capped}");
		// The live one never yields the OS user's real name for a default config.
		let real = pulsar_core::discovery::os_display_name();
		if super::machine_hostname().is_some_and(|h| h != real) {
			assert_ne!(super::beacon_name(""), real);
		}
	}
}

#[cfg(test)]
mod forwarder_tests {
	use pulsar_core::service::InputEvent;

	#[test]
	fn motion_merges_by_kind() {
		let r = |dx, dy| InputEvent::PointerRelative { dx, dy };
		assert_eq!(super::merge_motion(r(1.0, 2.0), r(3.0, -1.0)), Ok(r(4.0, 1.0)));
		let s = |dy| InputEvent::Scroll { dx: 0.0, dy };
		assert_eq!(super::merge_motion(s(10.0), s(2.5)), Ok(s(12.5)));
		let m = |x| InputEvent::PointerMotion { x, y: 0.5 };
		assert_eq!(super::merge_motion(m(0.1), m(0.2)), Ok(m(0.2)));
		assert!(super::merge_motion(r(1.0, 0.0), s(1.0)).is_err());
	}

	#[test]
	fn a_full_channel_keeps_motion_distance_and_edge_order() {
		let (tx, mut rx) = tokio::sync::mpsc::channel::<InputEvent>(1);
		let (qtx, qrx) = std::sync::mpsc::channel();
		let th = std::thread::spawn(move || super::input_forwarder_loop(qrx, "test", |_| {}));
		// The channel holds one event and nobody drains it yet: everything after the first
		// motion backs up in the forwarder.
		for _ in 0..50 {
			qtx.send((tx.clone(), InputEvent::PointerRelative { dx: 1.0, dy: -2.0 })).unwrap();
		}
		let click = InputEvent::PointerButton { button: 0, down: true };
		qtx.send((tx.clone(), click)).unwrap();
		drop(qtx);
		drop(tx);
		std::thread::sleep(std::time::Duration::from_millis(30));
		let mut got = vec![];
		while let Some(ev) = rx.blocking_recv() {
			got.push(ev);
		}
		th.join().unwrap();
		assert_eq!(got.last(), Some(&click), "{got:?}");
		assert!(got.len() < 10, "motion was not merged: {got:?}");
		let (sx, sy) = got.iter().fold((0.0, 0.0), |(x, y), e| match e {
			InputEvent::PointerRelative { dx, dy } => (x + dx, y + dy),
			_ => (x, y),
		});
		assert_eq!((sx, sy), (50.0, -100.0));
	}
}
