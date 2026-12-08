//! Waking a sleeping host before connecting to it: a PlayStation (its Remote Play wake) or a PC
//! (Wake-on-LAN magic packet, `wol.rs`: the PC sends its MAC with `credential` 0).
//!
//! A PS5 host sends a trusted client [`DataMsg::WakeInfo`](pulsar_core::service::DataMsg::WakeInfo): its Remote Play
//! wake credential and MAC address. They are kept per peer (the same key as `adapt_memory`: the host's ID, or its
//! address for a direct connect) in the app config dir (`wake.json`), with the host's last LAN address. When a
//! connect to that peer starts, the client sends the console's DDP `WAKEUP` ([`pulsar_core::wake`]) to that address
//! and to the LAN broadcast, unless the user turned it off ("Wake a sleeping PS5", on by default). An awake console
//! ignores it; a console in rest mode on this LAN powers up, and the connect waits for it (see `play.rs`).

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

/// What waking one host takes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WakeEntry {
	pub mac: String,
	pub credential: u64,
	pub port: u16,
	/// The host's address the last time it was reached directly (on a LAN).
	#[serde(default)]
	pub ip: Option<IpAddr>,
}

static ENABLED: AtomicBool = AtomicBool::new(true);

/// The user's switch (`ui.wakeHosts`, on by default), pushed by the UI.
#[tauri::command]
pub(crate) fn set_wake_hosts(on: bool) {
	ENABLED.store(on, Ordering::Relaxed);
}

pub(crate) fn enabled() -> bool {
	ENABLED.load(Ordering::Relaxed)
}

fn path(app: &AppHandle) -> Option<PathBuf> {
	app.path().app_config_dir().ok().map(|d| d.join("wake.json"))
}

fn load(app: &AppHandle) -> HashMap<String, WakeEntry> {
	path(app)
		.and_then(|p| std::fs::read_to_string(p).ok())
		.and_then(|t| serde_json::from_str(&t).ok())
		.unwrap_or_default()
}

/// Keep `peer`'s wake details (a host that sent them), with its LAN address when the session is direct.
pub(crate) fn remember(app: &AppHandle, peer: &str, mac: String, credential: u64, port: u16, ip: Option<IpAddr>) {
	// A PlayStation sends its credential; a PC (Wake-on-LAN) only a MAC.
	if peer.is_empty() || (credential == 0 && crate::wol::parse_mac(&mac).is_none()) {
		return;
	}
	let mut all = load(app);
	let old_ip = all.get(peer).and_then(|e| e.ip);
	let entry = WakeEntry { mac, credential, port, ip: ip.or(old_ip) };
	if all.get(peer) == Some(&entry) {
		return;
	}
	all.insert(peer.to_string(), entry);
	if let (Some(p), Ok(text)) = (path(app), serde_json::to_string_pretty(&all)) {
		if let Some(dir) = p.parent() {
			let _ = std::fs::create_dir_all(dir);
		}
		let _ = std::fs::write(p, text);
	}
	tracing::info!(peer, "wake: this host can be woken from rest (credential kept)");
}

/// The wake details of `peer`, if it ever sent them.
pub(crate) fn entry(app: &AppHandle, peer: &str) -> Option<WakeEntry> {
	load(app).remove(peer)
}

/// Sends the `WAKEUP` to `peer` when it can be woken and the user did not turn it off. Returns whether it was sent
/// (the caller may then give the connect more time). Never blocks for long (a few UDP sends).
pub(crate) fn wake(app: &AppHandle, peer: &str) -> bool {
	if !enabled() {
		return false;
	}
	send(app, peer)
}

/// Send the wake (whatever kind `peer` sent) regardless of the user's auto-wake switch: the
/// couch's explicit "Wake" action.
pub(crate) fn send(app: &AppHandle, peer: &str) -> bool {
	let Some(e) = entry(app, peer) else { return false };
	let res = if e.credential == 0 {
		crate::wol::send_magic(&e.mac, e.ip, e.port)
	} else {
		pulsar_core::wake::send_wakeup(e.ip, e.port, e.credential)
	};
	match res {
		Ok(()) => {
			tracing::info!(peer, ip = ?e.ip, pc = e.credential == 0, "wake: sent (a host asleep on this LAN powers up)");
			true
		}
		Err(err) => {
			tracing::warn!(peer, %err, "wake: could not send WAKEUP");
			false
		}
	}
}

/// The couch's "Wake" on an offline device: `false` when this host never sent wake details.
#[tauri::command]
pub(crate) fn wake_host(app: AppHandle, peer: String) -> bool {
	send(&app, &peer)
}

/// The hosts this client can wake (their ids / addresses as `wake_host` takes them).
#[tauri::command]
pub(crate) fn wakeable_hosts(app: AppHandle) -> Vec<String> {
	load(&app).into_keys().collect()
}
