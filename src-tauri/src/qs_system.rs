//! The couch's quick settings for THIS machine: Wi-Fi network switching and the power
//! profile, driven from a gamepad.
//!
//! - **Windows:** the WLAN API — `WlanScan` (then waits for the scan-complete notification,
//!   at most ~3.5 s), `WlanGetAvailableNetworkList` (+ the BSS list for the band),
//!   `WlanConnect` with a stored profile, or `WlanSetProfile` with a generated profile XML
//!   (open / WPA-PSK / WPA2-PSK / WPA3-SAE) first; `WlanDisconnect`. Power: the power schemes
//!   (`PowerEnumerate` / `PowerGetActiveScheme` / `PowerSetActiveScheme`; `powercfg /list` as
//!   a fallback) plus the Windows 10/11 "power mode" overlay (`PowerGetEffectiveOverlayScheme`
//!   / `PowerSetActiveOverlayScheme`, undocumented powrprof exports loaded at run time).
//!   **Choice:** when the overlay API exists, the three power modes are listed (that is what
//!   Windows 11 Settings shows, and it only applies on the Balanced scheme) and Balanced
//!   itself is not listed as a scheme; other schemes (High performance, Ultimate, OEM ones)
//!   are listed next to them. Picking a mode while another scheme is active switches back to
//!   Balanced first. Without the overlay API every scheme is listed.
//! - **Linux:** NetworkManager's `nmcli` (scan + list, saved connections, connect, disconnect)
//!   and `powerprofilesctl` (power-profiles-daemon or tuned-ppd). Missing tools → Wi-Fi
//!   `available: false` / no power profiles.
//! - **macOS:** `networksetup` (Wi-Fi device, preferred networks, join) and `system_profiler
//!   SPAirPortDataType -json` (scan; the `airport` CLI is gone). macOS 14.4+ redacts network
//!   names without the Location permission: those are left out. Disconnecting is not offered
//!   (no tool without admin rights). Power: `pmset -g` read-only (Low Power Mode / power
//!   mode); changing it needs admin rights, so `qs_set_power` returns an error.
//!
//! The password is never logged; it goes into the profile XML escaped (Windows) or to the
//! CLI as its own argv element, never through a shell (Linux/macOS).

use serde::Serialize;

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub(crate) struct WifiNet {
	pub ssid: String,
	/// 0-100 %.
	pub signal: u8,
	pub secure: bool,
	/// A stored profile / connection exists for it.
	pub saved: bool,
	pub connected: bool,
	/// "2.4", "5" or "6" (GHz).
	pub band: Option<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub(crate) struct WifiList {
	/// False = no Wi-Fi adapter / no tool to manage it.
	pub available: bool,
	pub networks: Vec<WifiNet>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub(crate) struct PowerProfile {
	pub id: String,
	/// "saver" | "balanced" | "performance" | "other".
	pub kind: String,
	pub name: String,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub(crate) struct PowerState {
	pub profiles: Vec<PowerProfile>,
	pub active: Option<String>,
}

/// How long a connect may take before it is reported as failed.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// `qs_wifi_list`: scan, then the networks in range — one entry per SSID (strongest BSS),
/// the connected one first, then by signal.
#[tauri::command]
pub(crate) async fn qs_wifi_list() -> WifiList {
	tokio::task::spawn_blocking(imp::wifi_list).await.unwrap_or_default()
}

/// `qs_wifi_connect`: join a saved network (no password), or a new one / a saved one with a new
/// password. Waits until connected or failed (~20 s).
#[tauri::command]
pub(crate) async fn qs_wifi_connect(ssid: String, password: Option<String>) -> Result<(), String> {
	if ssid.is_empty() || ssid.len() > 32 {
		return Err("Invalid network name".into());
	}
	let password = password.filter(|p| !p.is_empty());
	// Never log the password itself.
	tracing::info!(ssid = %ssid, with_password = password.is_some(), "quick settings: Wi-Fi connect");
	let r = tokio::task::spawn_blocking(move || imp::wifi_connect(&ssid, password.as_deref()))
		.await
		.map_err(|e| e.to_string())?;
	if let Err(e) = &r {
		tracing::warn!(error = %e, "quick settings: Wi-Fi connect failed");
	}
	r
}

/// `qs_wifi_disconnect`: leave the current Wi-Fi network.
#[tauri::command]
pub(crate) async fn qs_wifi_disconnect() -> Result<(), String> {
	tracing::info!("quick settings: Wi-Fi disconnect");
	tokio::task::spawn_blocking(imp::wifi_disconnect).await.map_err(|e| e.to_string())?
}

/// `qs_power_state`: the power profiles this machine offers and the active one.
#[tauri::command]
pub(crate) async fn qs_power_state() -> PowerState {
	tokio::task::spawn_blocking(imp::power_state).await.unwrap_or_default()
}

/// `qs_set_power`: switch to the profile `id` (one from `qs_power_state`).
#[tauri::command]
pub(crate) async fn qs_set_power(id: String) -> Result<(), String> {
	tracing::info!(id = %id, "quick settings: power profile");
	tokio::task::spawn_blocking(move || imp::set_power(&id)).await.map_err(|e| e.to_string())?
}

/// One entry per SSID: the strongest signal (and its band) wins, the connected BSS's band
/// wins over everything; hidden / empty names are dropped. Sorted connected first, then by
/// signal, then by name.
fn merge(nets: Vec<WifiNet>) -> Vec<WifiNet> {
	let mut out: Vec<WifiNet> = Vec::new();
	for n in nets {
		if n.ssid.trim_matches(|c: char| c == '\0' || c.is_whitespace()).is_empty() {
			continue;
		}
		match out.iter_mut().find(|o| o.ssid == n.ssid) {
			Some(o) => {
				if n.connected && !o.connected {
					o.band = n.band.clone().or(o.band.take());
				} else if !o.connected && n.signal > o.signal && n.band.is_some() {
					o.band = n.band.clone();
				} else if o.band.is_none() {
					o.band = n.band.clone();
				}
				o.signal = o.signal.max(n.signal);
				o.secure |= n.secure;
				o.saved |= n.saved;
				o.connected |= n.connected;
			}
			None => out.push(n),
		}
	}
	out.sort_by(|a, b| b.connected.cmp(&a.connected).then(b.signal.cmp(&a.signal)).then_with(|| a.ssid.cmp(&b.ssid)));
	out
}

fn power_name(kind: &str) -> &'static str {
	match kind {
		"saver" => "Power saver",
		"balanced" => "Balanced",
		"performance" => "Performance",
		_ => "Other",
	}
}

/// Pure parsers and builders (each OS uses a part; all are unit-tested everywhere).
#[allow(dead_code)]
mod parse {
	use super::*;

	// ---- Windows: profile XML -------------------------------------------------------------

	/// The security of a network we write a profile for.
	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	pub(crate) enum WinSec {
		Open,
		/// WPA1-Personal; `aes` = CCMP, else TKIP.
		WpaPsk { aes: bool },
		Wpa2Psk,
		Wpa3Sae,
	}

	pub(crate) fn xml_escape(s: &str) -> String {
		let mut o = String::with_capacity(s.len());
		for c in s.chars() {
			match c {
				'&' => o.push_str("&amp;"),
				'<' => o.push_str("&lt;"),
				'>' => o.push_str("&gt;"),
				'"' => o.push_str("&quot;"),
				'\'' => o.push_str("&apos;"),
				c => o.push(c),
			}
		}
		o
	}

	/// A WLAN profile (`WlanSetProfile`) for `ssid` (raw bytes, in hex — names that are not
	/// UTF-8 still match), named `name`, auto-connect.
	pub(crate) fn wlan_profile_xml(name: &str, ssid: &[u8], sec: WinSec, password: Option<&str>) -> Result<String, String> {
		if ssid.is_empty() || ssid.len() > 32 {
			return Err("Invalid network name".into());
		}
		let hex: String = ssid.iter().map(|b| format!("{b:02X}")).collect();
		let shown = String::from_utf8_lossy(ssid);
		let (auth, enc) = match sec {
			WinSec::Open => ("open", "none"),
			WinSec::WpaPsk { aes } => ("WPAPSK", if aes { "AES" } else { "TKIP" }),
			WinSec::Wpa2Psk => ("WPA2PSK", "AES"),
			WinSec::Wpa3Sae => ("WPA3SAE", "AES"),
		};
		let key = if sec == WinSec::Open {
			String::new()
		} else {
			let pw = password.ok_or("This network needs a password")?;
			let key_type = psk_key_type(pw)?;
			format!(
				"<sharedKey><keyType>{key_type}</keyType><protected>false</protected><keyMaterial>{}</keyMaterial></sharedKey>",
				xml_escape(pw)
			)
		};
		Ok(format!(
			"<?xml version=\"1.0\"?>\
<WLANProfile xmlns=\"http://www.microsoft.com/networking/WLAN/profile/v1\">\
<name>{name}</name>\
<SSIDConfig><SSID><hex>{hex}</hex><name>{shown}</name></SSID></SSIDConfig>\
<connectionType>ESS</connectionType>\
<connectionMode>auto</connectionMode>\
<MSM><security>\
<authEncryption><authentication>{auth}</authentication><encryption>{enc}</encryption><useOneX>false</useOneX></authEncryption>\
{key}\
</security></MSM>\
</WLANProfile>",
			name = xml_escape(name),
			shown = xml_escape(&shown),
		))
	}

	/// WPA personal: a passphrase is 8-63 printable ASCII characters; 64 hex digits are the raw
	/// key.
	pub(crate) fn psk_key_type(pw: &str) -> Result<&'static str, String> {
		if pw.len() == 64 && pw.bytes().all(|b| b.is_ascii_hexdigit()) {
			return Ok("networkKey");
		}
		if pw.chars().count() < 8 {
			return Err("The password must be at least 8 characters".into());
		}
		if pw.len() > 63 {
			return Err("The password must be at most 63 characters".into());
		}
		Ok("passPhrase")
	}

	// ---- Windows: power ---------------------------------------------------------------------

	pub(crate) const SCHEME_SAVER: &str = "a1841308-3541-4fab-bc81-f71556f20b4a";
	pub(crate) const SCHEME_BALANCED: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
	pub(crate) const SCHEME_HIGH: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";
	pub(crate) const SCHEME_ULTIMATE: &str = "e9a42b02-d5df-448d-aa00-03f14749eb61";
	pub(crate) const MODE_EFFICIENCY: &str = "961cc777-2547-4f9d-8174-7d86181b8a7a";
	pub(crate) const MODE_BALANCED: &str = "00000000-0000-0000-0000-000000000000";
	pub(crate) const MODE_PERFORMANCE: &str = "ded574b5-45a0-4f42-8737-46345c09c238";

	pub(crate) fn scheme_kind(guid: &str) -> &'static str {
		match guid.to_ascii_lowercase().as_str() {
			SCHEME_SAVER => "saver",
			SCHEME_BALANCED => "balanced",
			SCHEME_HIGH | SCHEME_ULTIMATE => "performance",
			_ => "other",
		}
	}

	pub(crate) fn is_guid(s: &str) -> bool {
		let b = s.as_bytes();
		b.len() == 36
			&& b.iter().enumerate().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { *c == b'-' } else { c.is_ascii_hexdigit() })
	}

	/// `powercfg /list` → (guid, name, active). The labels are localised; the GUID, the name in
	/// parentheses and the trailing `*` are not.
	pub(crate) fn parse_powercfg(txt: &str) -> Vec<(String, String, bool)> {
		let mut out = Vec::new();
		for l in txt.lines() {
			let Some(guid) = l.split_whitespace().find(|w| is_guid(w)) else { continue };
			let rest = &l[l.find(guid).unwrap_or(0) + guid.len()..];
			let name = match (rest.find('('), rest.rfind(')')) {
				(Some(a), Some(b)) if b > a => rest[a + 1..b].trim().to_string(),
				_ => String::new(),
			};
			out.push((guid.to_ascii_lowercase(), name, l.trim_end().ends_with('*')));
		}
		out
	}

	/// The Windows power list. `schemes` = (guid, name); `overlay` = the effective power mode
	/// when the overlay API exists (see the module doc for the choice).
	pub(crate) fn win_power_state(schemes: &[(String, String)], active: Option<&str>, overlay: Option<&str>) -> PowerState {
		let active = active.map(str::to_ascii_lowercase);
		let mut st = PowerState::default();
		let scheme = |g: &str, n: &str| PowerProfile {
			id: format!("scheme:{g}"),
			kind: scheme_kind(g).into(),
			name: if n.is_empty() { power_name(scheme_kind(g)).into() } else { n.into() },
		};
		match overlay.map(str::to_ascii_lowercase) {
			Some(ov) => {
				for (g, kind, name) in [
					(MODE_EFFICIENCY, "saver", "Best power efficiency"),
					(MODE_BALANCED, "balanced", "Balanced"),
					(MODE_PERFORMANCE, "performance", "Best performance"),
				] {
					st.profiles.push(PowerProfile { id: format!("mode:{g}"), kind: kind.into(), name: name.into() });
				}
				if ![MODE_EFFICIENCY, MODE_BALANCED, MODE_PERFORMANCE].contains(&ov.as_str()) && active.as_deref() == Some(SCHEME_BALANCED) {
					st.profiles.push(PowerProfile { id: format!("mode:{ov}"), kind: "other".into(), name: "Custom power mode".into() });
				}
				for (g, n) in schemes.iter().filter(|(g, _)| !g.eq_ignore_ascii_case(SCHEME_BALANCED)) {
					st.profiles.push(scheme(&g.to_ascii_lowercase(), n));
				}
				st.active = active.map(|a| if a == SCHEME_BALANCED { format!("mode:{ov}") } else { format!("scheme:{a}") });
			}
			None => {
				for (g, n) in schemes {
					st.profiles.push(scheme(&g.to_ascii_lowercase(), n));
				}
				st.active = active.map(|a| format!("scheme:{a}"));
			}
		}
		st
	}

	// ---- Linux: nmcli / powerprofilesctl -----------------------------------------------------

	/// One `nmcli -t` line → its fields (`\:` and `\\` unescaped).
	pub(crate) fn nmcli_fields(line: &str) -> Vec<String> {
		let mut out = vec![String::new()];
		let mut esc = false;
		for c in line.chars() {
			if esc {
				out.last_mut().unwrap().push(c);
				esc = false;
			} else if c == '\\' {
				esc = true;
			} else if c == ':' {
				out.push(String::new());
			} else {
				out.last_mut().unwrap().push(c);
			}
		}
		out
	}

	/// `nmcli -t -f IN-USE,SSID,SIGNAL,SECURITY,FREQ dev wifi list` (unmerged; `saved` unset).
	pub(crate) fn parse_nmcli_wifi(txt: &str) -> Vec<WifiNet> {
		txt.lines()
			.filter_map(|l| {
				let f = nmcli_fields(l);
				if f.len() < 5 {
					return None;
				}
				let sec = f[3].trim();
				let mhz: Option<u32> = f[4].split_whitespace().next().and_then(|v| v.parse().ok());
				Some(WifiNet {
					ssid: f[1].clone(),
					signal: f[2].trim().parse::<u32>().unwrap_or(0).min(100) as u8,
					secure: !(sec.is_empty() || sec == "--"),
					saved: false,
					connected: f[0].trim() == "*",
					band: mhz.map(|m| crate::net_detail::band_of(m).0).filter(|b| !b.is_empty()),
				})
			})
			.collect()
	}

	/// `nmcli -t -f NAME,TYPE connection show` → the Wi-Fi connection names.
	pub(crate) fn parse_nmcli_saved(txt: &str) -> Vec<String> {
		txt.lines()
			.filter_map(|l| {
				let f = nmcli_fields(l);
				(f.len() >= 2 && (f[1] == "802-11-wireless" || f[1] == "wifi")).then(|| f[0].clone())
			})
			.collect()
	}

	/// `nmcli -t -f DEVICE,TYPE,STATE dev` → the connected Wi-Fi devices.
	pub(crate) fn parse_nmcli_wifi_devs(txt: &str) -> Vec<String> {
		txt.lines()
			.filter_map(|l| {
				let f = nmcli_fields(l);
				(f.len() >= 3 && f[1] == "wifi" && f[2].starts_with("connected")).then(|| f[0].clone())
			})
			.collect()
	}

	/// An nmcli failure (LC_ALL=C) → a message for the user.
	pub(crate) fn nmcli_error(stderr: &str, with_password: bool) -> String {
		let s = stderr.trim();
		if s.contains("Secrets were required") || s.contains("802.1X supplicant") || s.contains("(7)") {
			return if with_password { "Wrong password".into() } else { "This network needs a password".into() };
		}
		if s.contains("No network with SSID") {
			return "Network not found".into();
		}
		if s.contains("timed out") || s.contains("Timeout") {
			return "Timed out while connecting".into();
		}
		let line = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("Couldn't connect");
		line.trim().trim_start_matches("Error:").trim().to_string()
	}

	/// `powerprofilesctl list`:
	/// ```text
	///   performance:
	///     Driver:     platform_profile
	///
	/// * balanced:
	///     Driver:     platform_profile
	/// ```
	pub(crate) fn parse_powerprofilesctl(txt: &str) -> PowerState {
		let mut st = PowerState::default();
		for l in txt.lines() {
			// Profile lines are indented by at most two columns ("* " or "  "); details by more.
			let indent = l.len() - l.trim_start().len();
			let t = l.trim();
			let (active, t) = match t.strip_prefix('*') {
				Some(r) => (true, r.trim()),
				None => (false, t),
			};
			if indent > 2 || !t.ends_with(':') || t.contains(char::is_whitespace) {
				continue;
			}
			let id = t.trim_end_matches(':').to_string();
			if id.is_empty() {
				continue;
			}
			let kind = match id.as_str() {
				"power-saver" => "saver",
				"balanced" => "balanced",
				"performance" => "performance",
				_ => "other",
			};
			let name = if kind == "other" { id.clone() } else { power_name(kind).to_string() };
			if active {
				st.active = Some(id.clone());
			}
			st.profiles.push(PowerProfile { id, kind: kind.into(), name });
		}
		// Saver → balanced → performance, the order the tool may not keep.
		let rank = |k: &str| match k {
			"saver" => 0,
			"balanced" => 1,
			"performance" => 2,
			_ => 3,
		};
		st.profiles.sort_by_key(|p| rank(&p.kind));
		st
	}

	// ---- macOS: networksetup / system_profiler / pmset --------------------------------------

	/// `networksetup -listallhardwareports` → the Wi-Fi device (`en0`).
	pub(crate) fn parse_mac_wifi_device(txt: &str) -> Option<String> {
		let mut wifi = false;
		for l in txt.lines().map(str::trim) {
			if let Some(p) = l.strip_prefix("Hardware Port:") {
				let p = p.trim();
				wifi = p == "Wi-Fi" || p == "AirPort";
			} else if let Some(d) = l.strip_prefix("Device:") {
				if wifi {
					return Some(d.trim().to_string()).filter(|d| !d.is_empty());
				}
			}
		}
		None
	}

	/// `networksetup -listpreferredwirelessnetworks en0` → the saved network names.
	pub(crate) fn parse_mac_preferred(txt: &str) -> Vec<String> {
		txt.lines()
			.filter(|l| l.starts_with('\t') || l.starts_with("  "))
			.map(|l| l.trim().to_string())
			.filter(|l| !l.is_empty())
			.collect()
	}

	fn mac_band(v: &serde_json::Value) -> Option<String> {
		if let Some(ch) = v.as_str() {
			return if ch.contains("6GHz") {
				Some("6".into())
			} else if ch.contains("5GHz") {
				Some("5".into())
			} else if ch.contains("2GHz") || ch.contains("2.4GHz") {
				Some("2.4".into())
			} else {
				None
			};
		}
		v.as_u64().map(|c| if c <= 14 { "2.4".into() } else { "5".into() })
	}

	fn mac_net(n: &serde_json::Value, connected: bool) -> Option<WifiNet> {
		let ssid = n["_name"].as_str()?;
		if ssid.contains("redacted") {
			return None;
		}
		let sec = n["spairport_security_mode"].as_str().unwrap_or_default();
		let dbm = n["spairport_signal_noise"].as_str().and_then(|s| s.split_whitespace().next()?.parse::<i32>().ok());
		Some(WifiNet {
			ssid: ssid.to_string(),
			signal: dbm.map(dbm_pct).unwrap_or(0),
			secure: !sec.is_empty() && !sec.ends_with("_none"),
			saved: false,
			connected,
			band: mac_band(&n["spairport_network_channel"]),
		})
	}

	/// `system_profiler SPAirPortDataType -json` → the networks seen by `dev` (unmerged).
	pub(crate) fn parse_mac_scan(v: &serde_json::Value, dev: Option<&str>) -> Vec<WifiNet> {
		let Some(ifs) = v["SPAirPortDataType"][0]["spairport_airport_interfaces"].as_array() else {
			return Vec::new();
		};
		let Some(i) = ifs.iter().find(|i| dev.is_some_and(|d| i["_name"] == d)).or_else(|| ifs.first()) else {
			return Vec::new();
		};
		let mut out = Vec::new();
		if let Some(n) = mac_net(&i["spairport_current_network_information"], true) {
			out.push(n);
		}
		if let Some(list) = i["spairport_airport_other_local_wireless_networks"].as_array() {
			out.extend(list.iter().filter_map(|n| mac_net(n, false)));
		}
		out
	}

	/// `pmset -g` → the (read-only) power modes: `powermode` 0/1/2 (auto / low / high) where the
	/// Mac has it, else `lowpowermode` 0/1.
	pub(crate) fn parse_pmset(txt: &str) -> PowerState {
		let val = |key: &str| {
			txt.lines().find_map(|l| {
				let mut w = l.split_whitespace();
				(w.next() == Some(key)).then(|| w.next().and_then(|v| v.parse::<u32>().ok())).flatten()
			})
		};
		let (low, mode) = (val("lowpowermode"), val("powermode"));
		let Some(cur) = mode.or(low) else {
			return PowerState::default();
		};
		let mut st = PowerState {
			profiles: vec![
				PowerProfile { id: "low".into(), kind: "saver".into(), name: "Low Power".into() },
				PowerProfile { id: "auto".into(), kind: "balanced".into(), name: "Automatic".into() },
			],
			active: None,
		};
		if mode.is_some() && cur == 2 {
			st.profiles.push(PowerProfile { id: "high".into(), kind: "performance".into(), name: "High Power".into() });
		}
		st.active = Some(match (mode.is_some(), cur) {
			(_, 1) => "low",
			(true, 2) => "high",
			_ => "auto",
		}
		.into());
		st
	}

	/// dBm → 0-100 % (the usual -100 … -50 dBm scale).
	pub(crate) fn dbm_pct(dbm: i32) -> u8 {
		(2 * (dbm + 100)).clamp(0, 100) as u8
	}
}

/// Run a tool with a deadline (stdout/stderr read on threads so a full pipe can't stall it).
/// `None` = missing tool or timed out (then killed).
#[cfg(unix)]
fn run(exe: &str, args: &[&str], timeout: std::time::Duration) -> Option<std::process::Output> {
	use std::io::Read;
	use std::process::{Command, Stdio};
	let mut child = Command::new(exe)
		.args(args)
		.env("LC_ALL", "C")
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.ok()?;
	let mut so = child.stdout.take()?;
	let mut se = child.stderr.take()?;
	let to = std::thread::spawn(move || {
		let mut b = Vec::new();
		let _ = so.read_to_end(&mut b);
		b
	});
	let te = std::thread::spawn(move || {
		let mut b = Vec::new();
		let _ = se.read_to_end(&mut b);
		b
	});
	let end = std::time::Instant::now() + timeout;
	let status = loop {
		match child.try_wait() {
			Ok(Some(s)) => break s,
			Ok(None) if std::time::Instant::now() < end => std::thread::sleep(std::time::Duration::from_millis(50)),
			_ => {
				let _ = child.kill();
				let _ = child.wait();
				return None;
			}
		}
	};
	Some(std::process::Output { status, stdout: to.join().unwrap_or_default(), stderr: te.join().unwrap_or_default() })
}

#[cfg(windows)]
mod imp {
	use super::parse::*;
	use super::*;

	use std::ffi::c_void;
	use std::sync::{Condvar, Mutex, OnceLock};
	use std::time::{Duration, Instant};

	use windows_sys::core::GUID;
	use windows_sys::Win32::Foundation::{LocalFree, HANDLE};
	use windows_sys::Win32::NetworkManagement::WiFi::*;
	use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
	use windows_sys::Win32::System::Power::{PowerEnumerate, PowerGetActiveScheme, PowerReadFriendlyName, PowerSetActiveScheme, ACCESS_SCHEME};

	/// One Wi-Fi operation at a time (a scan and a connect must not interleave).
	static OP: Mutex<()> = Mutex::new(());

	// ---- WLAN notifications -------------------------------------------------------------------

	struct Ev {
		seq: u64,
		guid: u128,
		code: i32,
		ssid: Vec<u8>,
		reason: u32,
	}

	/// The ACM notifications seen (the last 64), for every open handle that listens. Global, so
	/// the callback never points at freed memory.
	static EVENTS: Mutex<(u64, Vec<Ev>)> = Mutex::new((0, Vec::new()));
	static EVENTS_CV: Condvar = Condvar::new();

	fn g128(g: &GUID) -> u128 {
		((g.data1 as u128) << 96) | ((g.data2 as u128) << 80) | ((g.data3 as u128) << 64) | u64::from_be_bytes(g.data4) as u128
	}

	fn guid_str(g: &GUID) -> String {
		let v = g128(g);
		format!(
			"{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
			(v >> 96) as u32,
			(v >> 80) as u16,
			(v >> 64) as u16,
			(v >> 48) as u16,
			v & 0xffff_ffff_ffff
		)
	}

	fn parse_guid(s: &str) -> Option<GUID> {
		if !is_guid(s) {
			return None;
		}
		u128::from_str_radix(&s.replace('-', ""), 16).ok().map(GUID::from_u128)
	}

	unsafe extern "system" fn on_note(d: *mut L2_NOTIFICATION_DATA, _ctx: *mut c_void) {
		// SAFETY: the WLAN service passes a valid notification for the call's duration.
		let Some(d) = (unsafe { d.as_ref() }) else { return };
		if d.NotificationSource != WLAN_NOTIFICATION_SOURCE_ACM {
			return;
		}
		let code = d.NotificationCode as i32;
		let (ssid, reason) = if code == wlan_notification_acm_connection_complete || code == wlan_notification_acm_connection_attempt_fail {
			if d.pData.is_null() || (d.dwDataSize as usize) < std::mem::offset_of!(WLAN_CONNECTION_NOTIFICATION_DATA, strProfileXml) {
				return;
			}
			// SAFETY: these codes carry a WLAN_CONNECTION_NOTIFICATION_DATA (size checked).
			let c = unsafe { std::ptr::read_unaligned(d.pData as *const WLAN_CONNECTION_NOTIFICATION_DATA) };
			let n = (c.dot11Ssid.uSSIDLength as usize).min(32);
			(c.dot11Ssid.ucSSID[..n].to_vec(), c.wlanReasonCode)
		} else if code == wlan_notification_acm_scan_complete {
			(Vec::new(), 0)
		} else if code == wlan_notification_acm_scan_fail {
			let r = if !d.pData.is_null() && d.dwDataSize >= 4 {
				// SAFETY: scan_fail carries a WLAN_REASON_CODE (u32).
				unsafe { std::ptr::read_unaligned(d.pData as *const u32) }
			} else {
				0
			};
			(Vec::new(), r)
		} else {
			return;
		};
		let mut g = EVENTS.lock().unwrap_or_else(|e| e.into_inner());
		g.0 += 1;
		let seq = g.0;
		g.1.push(Ev { seq, guid: g128(&d.InterfaceGuid), code, ssid, reason });
		if g.1.len() > 64 {
			let k = g.1.len() - 64;
			g.1.drain(..k);
		}
		EVENTS_CV.notify_all();
	}

	fn events_seq() -> u64 {
		EVENTS.lock().unwrap_or_else(|e| e.into_inner()).0
	}

	/// The first event after `since` on `guid` that `want` accepts → (seq, code, reason).
	fn wait_for(guid: &GUID, since: u64, timeout: Duration, want: impl Fn(&Ev) -> bool) -> Option<(u64, i32, u32)> {
		let end = Instant::now() + timeout;
		let id = g128(guid);
		let mut g = EVENTS.lock().unwrap_or_else(|e| e.into_inner());
		loop {
			if let Some(e) = g.1.iter().find(|e| e.seq > since && e.guid == id && want(e)) {
				return Some((e.seq, e.code, e.reason));
			}
			let left = end.checked_duration_since(Instant::now())?;
			g = EVENTS_CV.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
		}
	}

	// ---- WLAN handle ---------------------------------------------------------------------------

	struct Wlan {
		h: HANDLE,
		listening: bool,
	}

	impl Wlan {
		fn open() -> Option<Wlan> {
			let mut ver = 0u32;
			let mut h: HANDLE = std::ptr::null_mut();
			// SAFETY: plain out-params; closed in Drop.
			(unsafe { WlanOpenHandle(2, std::ptr::null(), &mut ver, &mut h) } == 0).then_some(Wlan { h, listening: false })
		}

		fn listen(&mut self) {
			// SAFETY: `on_note` only touches globals.
			let rc = unsafe {
				WlanRegisterNotification(self.h, WLAN_NOTIFICATION_SOURCE_ACM, 0, Some(on_note), std::ptr::null(), std::ptr::null(), std::ptr::null_mut())
			};
			self.listening = rc == 0;
		}

		fn interfaces(&self) -> Vec<WLAN_INTERFACE_INFO> {
			let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
			// SAFETY: the API allocates the list; freed below.
			if unsafe { WlanEnumInterfaces(self.h, std::ptr::null(), &mut list) } != 0 || list.is_null() {
				return Vec::new();
			}
			// SAFETY: `dwNumberOfItems` entries follow inline.
			let v = unsafe { std::slice::from_raw_parts((*list).InterfaceInfo.as_ptr(), (*list).dwNumberOfItems as usize).to_vec() };
			unsafe { WlanFreeMemory(list as *const _) };
			v
		}

		/// The connected Wi-Fi adapter, else the first one.
		fn pick(&self) -> Option<GUID> {
			let ifs = self.interfaces();
			ifs.iter().find(|i| i.isState == wlan_interface_state_connected).or_else(|| ifs.first()).map(|i| i.InterfaceGuid)
		}

		/// The current association: (SSID bytes, BSSID).
		fn current(&self, guid: &GUID) -> Option<(Vec<u8>, [u8; 6])> {
			let mut size = 0u32;
			let mut data: *mut c_void = std::ptr::null_mut();
			// SAFETY: out-params; `data` is a WLAN_CONNECTION_ATTRIBUTES the API allocates.
			let rc = unsafe {
				WlanQueryInterface(self.h, guid, wlan_intf_opcode_current_connection, std::ptr::null(), &mut size, &mut data, std::ptr::null_mut())
			};
			if rc != 0 || data.is_null() {
				return None;
			}
			let conn = unsafe { std::ptr::read_unaligned(data as *const WLAN_CONNECTION_ATTRIBUTES) };
			unsafe { WlanFreeMemory(data) };
			if conn.isState != wlan_interface_state_connected {
				return None;
			}
			let a = conn.wlanAssociationAttributes;
			let n = (a.dot11Ssid.uSSIDLength as usize).min(32);
			Some((a.dot11Ssid.ucSSID[..n].to_vec(), a.dot11Bssid))
		}

		fn available(&self, guid: &GUID) -> Vec<WLAN_AVAILABLE_NETWORK> {
			let mut list: *mut WLAN_AVAILABLE_NETWORK_LIST = std::ptr::null_mut();
			// SAFETY: the API allocates the list; freed below.
			if unsafe { WlanGetAvailableNetworkList(self.h, guid, 0, std::ptr::null(), &mut list) } != 0 || list.is_null() {
				return Vec::new();
			}
			let v = unsafe { std::slice::from_raw_parts((*list).Network.as_ptr(), (*list).dwNumberOfItems as usize).to_vec() };
			unsafe { WlanFreeMemory(list as *const _) };
			v
		}

		/// Every BSS seen: (SSID bytes, BSSID, RSSI dBm, centre MHz).
		fn bss(&self, guid: &GUID) -> Vec<(Vec<u8>, [u8; 6], i32, u32)> {
			let mut bss: *mut WLAN_BSS_LIST = std::ptr::null_mut();
			// SAFETY: out-param list the API allocates; freed below. No SSID filter: with one,
			// `bSecurityEnabled` must match too (see net_detail).
			let rc = unsafe { WlanGetNetworkBssList(self.h, guid, std::ptr::null(), dot11_BSS_type_any, 0, std::ptr::null(), &mut bss) };
			if rc != 0 || bss.is_null() {
				return Vec::new();
			}
			let entries = unsafe { std::slice::from_raw_parts((*bss).wlanBssEntries.as_ptr(), (*bss).dwNumberOfItems as usize) };
			let v = entries
				.iter()
				.map(|e| {
					let n = (e.dot11Ssid.uSSIDLength as usize).min(32);
					(e.dot11Ssid.ucSSID[..n].to_vec(), e.dot11Bssid, e.lRssi, e.ulChCenterFrequency / 1000)
				})
				.collect();
			unsafe { WlanFreeMemory(bss as *const _) };
			v
		}
	}

	impl Drop for Wlan {
		fn drop(&mut self) {
			// SAFETY: the handle opened in `open`.
			unsafe {
				if self.listening {
					WlanRegisterNotification(self.h, WLAN_NOTIFICATION_SOURCE_NONE, 0, None, std::ptr::null(), std::ptr::null(), std::ptr::null_mut());
				}
				WlanCloseHandle(self.h, std::ptr::null());
			}
		}
	}

	fn ssid_bytes(s: &DOT11_SSID) -> &[u8] {
		&s.ucSSID[..(s.uSSIDLength as usize).min(32)]
	}

	fn wide(s: &str) -> Vec<u16> {
		s.encode_utf16().chain(std::iter::once(0)).collect()
	}

	fn from_wide(w: &[u16]) -> String {
		String::from_utf16_lossy(&w[..w.iter().position(|c| *c == 0).unwrap_or(w.len())])
	}

	fn band_at(mhz: u32) -> Option<String> {
		Some(crate::net_detail::band_of(mhz).0).filter(|b| !b.is_empty())
	}

	pub(super) fn wifi_list() -> WifiList {
		let _op = OP.lock().unwrap_or_else(|e| e.into_inner());
		let Some(mut w) = Wlan::open() else { return WifiList::default() };
		let Some(guid) = w.pick() else { return WifiList::default() };
		w.listen();
		let since = events_seq();
		// SAFETY: valid handle + interface GUID.
		if unsafe { WlanScan(w.h, &guid, std::ptr::null(), std::ptr::null(), std::ptr::null()) } == 0 && w.listening {
			wait_for(&guid, since, Duration::from_millis(3500), |e| {
				e.code == wlan_notification_acm_scan_complete || e.code == wlan_notification_acm_scan_fail
			});
		}
		let cur = w.current(&guid);
		let bss = w.bss(&guid);
		let nets = w
			.available(&guid)
			.iter()
			.filter(|n| n.dot11BssType == dot11_BSS_type_infrastructure)
			.map(|n| {
				let raw = ssid_bytes(&n.dot11Ssid);
				let connected = n.dwFlags & WLAN_AVAILABLE_NETWORK_CONNECTED != 0;
				let mine = bss.iter().filter(|b| b.0 == raw);
				let hit = match (&cur, connected) {
					(Some((_, bssid)), true) => bss.iter().find(|b| b.0 == raw && b.1 == *bssid).or_else(|| mine.max_by_key(|b| b.2)),
					_ => mine.max_by_key(|b| b.2),
				};
				WifiNet {
					ssid: String::from_utf8_lossy(raw).into_owned(),
					signal: n.wlanSignalQuality.min(100) as u8,
					secure: n.bSecurityEnabled != 0,
					saved: n.dwFlags & WLAN_AVAILABLE_NETWORK_HAS_PROFILE != 0,
					connected,
					band: hit.and_then(|b| band_at(b.3)),
				}
			})
			.collect();
		WifiList { available: true, networks: merge(nets) }
	}

	fn win_sec(n: &WLAN_AVAILABLE_NETWORK) -> Result<WinSec, String> {
		if n.bSecurityEnabled == 0 {
			return Ok(WinSec::Open);
		}
		match n.dot11DefaultAuthAlgorithm {
			DOT11_AUTH_ALGO_WPA3_SAE => Ok(WinSec::Wpa3Sae),
			DOT11_AUTH_ALGO_RSNA_PSK => Ok(WinSec::Wpa2Psk),
			DOT11_AUTH_ALGO_WPA_PSK => Ok(WinSec::WpaPsk { aes: n.dot11DefaultCipherAlgorithm != DOT11_CIPHER_ALGO_TKIP }),
			DOT11_AUTH_ALGO_OWE => Err("Enhanced Open (OWE) networks can't be added here yet; connect once from Windows settings".into()),
			DOT11_AUTH_ALGO_80211_OPEN | DOT11_AUTH_ALGO_80211_SHARED_KEY => Err("WEP networks are not supported".into()),
			_ => Err("This network uses enterprise sign-in; connect once from Windows settings".into()),
		}
	}

	fn reason_text(code: u32, secured: bool) -> String {
		if secured && (code == WLAN_REASON_CODE_MSMSEC_PSK_MISMATCH_SUSPECTED || code == WLAN_REASON_CODE_MSMSEC_KEY_SUCCESS_TIMEOUT) {
			return "Wrong password".into();
		}
		let mut buf = [0u16; 512];
		// SAFETY: the buffer and its length in characters.
		let rc = unsafe { WlanReasonCodeToString(code, buf.len() as u32, buf.as_mut_ptr(), std::ptr::null()) };
		let t = if rc == 0 { from_wide(&buf) } else { String::new() };
		if t.trim().is_empty() {
			format!("Couldn't connect (reason {code:#x})")
		} else {
			format!("Couldn't connect: {}", t.trim())
		}
	}

	fn set_profile(w: &Wlan, guid: &GUID, xml: &str) -> Result<(), String> {
		let x = wide(xml);
		let mut reason = 0u32;
		// SAFETY: NUL-terminated XML; all-user profile first, the user's own when that's denied.
		let mut rc = unsafe { WlanSetProfile(w.h, guid, 0, x.as_ptr(), std::ptr::null(), 1, std::ptr::null(), &mut reason) };
		if rc == 5 {
			rc = unsafe { WlanSetProfile(w.h, guid, WLAN_PROFILE_USER, x.as_ptr(), std::ptr::null(), 1, std::ptr::null(), &mut reason) };
		}
		if rc == 0 {
			Ok(())
		} else {
			Err(format!("Windows rejected the network settings (error {rc}, reason {reason:#x})"))
		}
	}

	/// A stored profile's XML (key protected — it can be set back as is).
	fn get_profile(w: &Wlan, guid: &GUID, name: &str) -> Option<String> {
		let n = wide(name);
		let mut xml: windows_sys::core::PWSTR = std::ptr::null_mut();
		let mut flags = 0u32;
		// SAFETY: the API allocates the string; freed below.
		if unsafe { WlanGetProfile(w.h, guid, n.as_ptr(), std::ptr::null(), &mut xml, &mut flags, std::ptr::null_mut()) } != 0 || xml.is_null() {
			return None;
		}
		let mut len = 0;
		// SAFETY: NUL-terminated.
		while unsafe { *xml.add(len) } != 0 {
			len += 1;
		}
		let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(xml, len) });
		unsafe { WlanFreeMemory(xml as *const _) };
		Some(s)
	}

	pub(super) fn wifi_connect(ssid: &str, password: Option<&str>) -> Result<(), String> {
		let _op = OP.lock().unwrap_or_else(|e| e.into_inner());
		let mut w = Wlan::open().ok_or("Wi-Fi is not available on this computer")?;
		let guid = w.pick().ok_or("No Wi-Fi adapter found")?;
		w.listen();
		if let Some((cur, _)) = w.current(&guid) {
			if password.is_none() && String::from_utf8_lossy(&cur) == ssid {
				return Ok(());
			}
		}
		let nets = w.available(&guid);
		let mine: Vec<&WLAN_AVAILABLE_NETWORK> = nets
			.iter()
			.filter(|n| n.dot11BssType == dot11_BSS_type_infrastructure && String::from_utf8_lossy(ssid_bytes(&n.dot11Ssid)) == ssid)
			.collect();
		let raw = mine.first().map(|n| ssid_bytes(&n.dot11Ssid).to_vec()).unwrap_or_else(|| ssid.as_bytes().to_vec());
		let profile = mine
			.iter()
			.filter(|n| n.dwFlags & WLAN_AVAILABLE_NETWORK_HAS_PROFILE != 0)
			.map(|n| from_wide(&n.strProfileName))
			.find(|p| !p.is_empty());
		let secured = mine.first().map(|n| n.bSecurityEnabled != 0).unwrap_or(true);

		// (profile name, its previous XML) when we wrote one — undone on failure.
		let mut written: Option<(String, Option<String>)> = None;
		let name = match (password, &profile) {
			(None, Some(p)) => p.clone(),
			_ => {
				let n = mine.first().ok_or("Network not found")?;
				let sec = win_sec(n)?;
				if sec != WinSec::Open && password.is_none() {
					return Err("This network needs a password".into());
				}
				let name = profile.clone().unwrap_or_else(|| ssid.to_string());
				let xml = wlan_profile_xml(&name, &raw, sec, password)?;
				let prev = profile.as_ref().and_then(|p| get_profile(&w, &guid, p));
				set_profile(&w, &guid, &xml)?;
				written = Some((name.clone(), prev));
				name
			}
		};

		let r = connect_and_wait(&w, &guid, &name, &raw, secured);
		if r.is_err() {
			if let Some((name, prev)) = written {
				match prev {
					Some(x) => {
						let _ = set_profile(&w, &guid, &x);
					}
					None => {
						let n = wide(&name);
						// SAFETY: NUL-terminated profile name.
						unsafe { WlanDeleteProfile(w.h, &guid, n.as_ptr(), std::ptr::null()) };
					}
				}
			}
		}
		r
	}

	fn connect_and_wait(w: &Wlan, guid: &GUID, profile: &str, raw: &[u8], secured: bool) -> Result<(), String> {
		let pname = wide(profile);
		let mut dssid = DOT11_SSID { uSSIDLength: raw.len() as u32, ucSSID: [0; 32] };
		dssid.ucSSID[..raw.len()].copy_from_slice(raw);
		let params = WLAN_CONNECTION_PARAMETERS {
			wlanConnectionMode: wlan_connection_mode_profile,
			strProfile: pname.as_ptr(),
			pDot11Ssid: &mut dssid,
			pDesiredBssidList: std::ptr::null_mut(),
			dot11BssType: dot11_BSS_type_infrastructure,
			dwFlags: 0,
		};
		let mut since = events_seq();
		// SAFETY: the parameters and the strings they point at outlive the call.
		let rc = unsafe { WlanConnect(w.h, guid, &params, std::ptr::null()) };
		if rc != 0 {
			return Err(format!("Windows refused to connect (error {rc})"));
		}
		let end = Instant::now() + CONNECT_TIMEOUT;
		let mut last_fail = 0u32;
		if w.listening {
			// `attempt_fail` comes per tried BSS; `connection_complete` is the final word.
			while let Some(left) = end.checked_duration_since(Instant::now()) {
				let ev = wait_for(guid, since, left, |e| {
					(e.code == wlan_notification_acm_connection_complete || e.code == wlan_notification_acm_connection_attempt_fail) && e.ssid == raw
				});
				match ev {
					Some((_, code, reason)) if code == wlan_notification_acm_connection_complete => {
						return if reason == WLAN_REASON_CODE_SUCCESS { Ok(()) } else { Err(reason_text(reason, secured)) };
					}
					Some((seq, _, reason)) => {
						last_fail = reason;
						since = seq;
					}
					None => break,
				}
			}
		} else {
			// No notifications: poll the association.
			while Instant::now() < end {
				std::thread::sleep(Duration::from_millis(250));
				if w.current(guid).is_some_and(|(s, _)| s == raw) {
					return Ok(());
				}
			}
		}
		if w.current(guid).is_some_and(|(s, _)| s == raw) {
			return Ok(());
		}
		Err(if last_fail != 0 { reason_text(last_fail, secured) } else { "Timed out while connecting".into() })
	}

	pub(super) fn wifi_disconnect() -> Result<(), String> {
		let _op = OP.lock().unwrap_or_else(|e| e.into_inner());
		let w = Wlan::open().ok_or("Wi-Fi is not available on this computer")?;
		for i in w.interfaces().iter().filter(|i| i.isState == wlan_interface_state_connected) {
			// SAFETY: valid handle + interface GUID.
			let rc = unsafe { WlanDisconnect(w.h, &i.InterfaceGuid, std::ptr::null()) };
			if rc != 0 {
				return Err(format!("Couldn't disconnect (error {rc})"));
			}
		}
		Ok(())
	}

	// ---- Power -------------------------------------------------------------------------------

	type GetOverlay = unsafe extern "system" fn(*mut GUID) -> u32;
	type SetOverlay = unsafe extern "system" fn(*const GUID) -> u32;

	/// The undocumented power-mode overlay exports (Windows 10 1709+); `None` where missing.
	fn overlay_api() -> Option<(GetOverlay, SetOverlay)> {
		static API: OnceLock<Option<(usize, usize)>> = OnceLock::new();
		let (g, s) = (*API.get_or_init(|| {
			let name = wide("powrprof.dll");
			// SAFETY: a system DLL, never unloaded.
			let m = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
			if m.is_null() {
				return None;
			}
			let g = unsafe { GetProcAddress(m, b"PowerGetEffectiveOverlayScheme\0".as_ptr()) }?;
			let s = unsafe { GetProcAddress(m, b"PowerSetActiveOverlayScheme\0".as_ptr()) }?;
			Some((g as usize, s as usize))
		}))?;
		// SAFETY: the exports' signatures: HRESULT/DWORD f(GUID*) and f(const GUID*).
		unsafe { Some((std::mem::transmute::<usize, GetOverlay>(g), std::mem::transmute::<usize, SetOverlay>(s))) }
	}

	fn overlay() -> Option<String> {
		let (get, _) = overlay_api()?;
		let mut g = GUID::from_u128(0);
		// SAFETY: out-param.
		(unsafe { get(&mut g) } == 0).then(|| guid_str(&g))
	}

	fn active_scheme() -> Option<String> {
		let mut p: *mut GUID = std::ptr::null_mut();
		// SAFETY: the API allocates the GUID; LocalFree below.
		if unsafe { PowerGetActiveScheme(std::ptr::null_mut(), &mut p) } != 0 || p.is_null() {
			return None;
		}
		let s = guid_str(unsafe { &*p });
		unsafe { LocalFree(p as _) };
		Some(s)
	}

	fn schemes_api() -> Vec<(String, String)> {
		let mut out = Vec::new();
		for i in 0..64u32 {
			let mut g = GUID::from_u128(0);
			let mut size = std::mem::size_of::<GUID>() as u32;
			// SAFETY: a GUID-sized buffer.
			let rc = unsafe {
				PowerEnumerate(std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), ACCESS_SCHEME, i, &mut g as *mut GUID as *mut u8, &mut size)
			};
			if rc != 0 {
				break;
			}
			let mut len = 0u32;
			// SAFETY: size query, then a buffer of that size.
			let name = unsafe {
				if PowerReadFriendlyName(std::ptr::null_mut(), &g, std::ptr::null(), std::ptr::null(), std::ptr::null_mut(), &mut len) == 0 && len >= 2 {
					let mut buf = vec![0u16; (len as usize).div_ceil(2)];
					if PowerReadFriendlyName(std::ptr::null_mut(), &g, std::ptr::null(), std::ptr::null(), buf.as_mut_ptr() as *mut u8, &mut len) == 0 {
						from_wide(&buf)
					} else {
						String::new()
					}
				} else {
					String::new()
				}
			};
			out.push((guid_str(&g), name));
		}
		out
	}

	fn schemes_powercfg() -> Vec<(String, String)> {
		let mut c = std::process::Command::new("powercfg");
		c.arg("/list");
		crate::process::no_window(&mut c);
		c.output()
			.ok()
			.map(|o| parse_powercfg(&String::from_utf8_lossy(&o.stdout)).into_iter().map(|(g, n, _)| (g, n)).collect())
			.unwrap_or_default()
	}

	pub(super) fn power_state() -> PowerState {
		let mut schemes = schemes_api();
		if schemes.is_empty() {
			schemes = schemes_powercfg();
		}
		win_power_state(&schemes, active_scheme().as_deref(), overlay().as_deref())
	}

	fn set_scheme(g: &str) -> Result<(), String> {
		let guid = parse_guid(g).ok_or("Unknown power profile")?;
		// SAFETY: a valid GUID.
		let rc = unsafe { PowerSetActiveScheme(std::ptr::null_mut(), &guid) };
		if rc == 0 {
			Ok(())
		} else {
			Err(format!("Windows refused to change the power plan (error {rc})"))
		}
	}

	pub(super) fn set_power(id: &str) -> Result<(), String> {
		if let Some(g) = id.strip_prefix("scheme:") {
			return set_scheme(g);
		}
		if let Some(g) = id.strip_prefix("mode:") {
			let guid = parse_guid(g).ok_or("Unknown power profile")?;
			let (_, set) = overlay_api().ok_or("Power modes are not supported on this Windows version")?;
			// Power modes apply on the Balanced plan only.
			if active_scheme().as_deref() != Some(SCHEME_BALANCED) {
				set_scheme(SCHEME_BALANCED)?;
			}
			// SAFETY: a valid GUID.
			let rc = unsafe { set(&guid) };
			return if rc == 0 { Ok(()) } else { Err(format!("Windows refused to change the power mode (error {rc:#x})")) };
		}
		Err("Unknown power profile".into())
	}
}

#[cfg(target_os = "linux")]
mod imp {
	use super::parse::*;
	use super::*;
	use std::time::Duration;

	fn nmcli(args: &[&str], secs: u64) -> Option<std::process::Output> {
		run("nmcli", args, Duration::from_secs(secs))
	}

	fn saved() -> Vec<String> {
		nmcli(&["-t", "-f", "NAME,TYPE", "connection", "show"], 10)
			.filter(|o| o.status.success())
			.map(|o| parse_nmcli_saved(&String::from_utf8_lossy(&o.stdout)))
			.unwrap_or_default()
	}

	pub(super) fn wifi_list() -> WifiList {
		let list = |rescan: &str| {
			nmcli(&["-t", "-f", "IN-USE,SSID,SIGNAL,SECURITY,FREQ", "dev", "wifi", "list", "--rescan", rescan], 20).filter(|o| o.status.success())
		};
		// A rescan is refused right after another one: fall back to the cached list.
		let Some(out) = list("yes").or_else(|| list("no")) else { return WifiList::default() };
		let saved = saved();
		let nets = parse_nmcli_wifi(&String::from_utf8_lossy(&out.stdout))
			.into_iter()
			.map(|mut n| {
				n.saved = saved.contains(&n.ssid);
				n
			})
			.collect();
		WifiList { available: true, networks: merge(nets) }
	}

	pub(super) fn wifi_connect(ssid: &str, password: Option<&str>) -> Result<(), String> {
		let was_saved = saved().iter().any(|s| s == ssid);
		let wait = CONNECT_TIMEOUT.as_secs().to_string();
		// The password is its own argv element (never a shell string).
		let mut args: Vec<&str> = vec!["-w", &wait];
		match password {
			None if was_saved => args.extend(["connection", "up", "id", ssid]),
			_ => {
				args.extend(["dev", "wifi", "connect", ssid]);
				if let Some(p) = password {
					args.extend(["password", p]);
				}
			}
		}
		let out = nmcli(&args, CONNECT_TIMEOUT.as_secs() + 5).ok_or("Couldn't run nmcli (NetworkManager missing?)")?;
		if out.status.success() {
			return Ok(());
		}
		// A failed first join can leave a half-made connection behind: drop it.
		if !was_saved && saved().iter().any(|s| s == ssid) {
			let _ = nmcli(&["connection", "delete", "id", ssid], 10);
		}
		Err(nmcli_error(&String::from_utf8_lossy(&out.stderr), password.is_some()))
	}

	pub(super) fn wifi_disconnect() -> Result<(), String> {
		let out = nmcli(&["-t", "-f", "DEVICE,TYPE,STATE", "dev"], 10).ok_or("Couldn't run nmcli (NetworkManager missing?)")?;
		for dev in parse_nmcli_wifi_devs(&String::from_utf8_lossy(&out.stdout)) {
			let o = nmcli(&["dev", "disconnect", &dev], 15).ok_or("nmcli timed out")?;
			if !o.status.success() {
				return Err(nmcli_error(&String::from_utf8_lossy(&o.stderr), false));
			}
		}
		Ok(())
	}

	pub(super) fn power_state() -> PowerState {
		run("powerprofilesctl", &["list"], Duration::from_secs(5))
			.filter(|o| o.status.success())
			.map(|o| parse_powerprofilesctl(&String::from_utf8_lossy(&o.stdout)))
			.unwrap_or_default()
	}

	pub(super) fn set_power(id: &str) -> Result<(), String> {
		// Only an id the tool listed (never something that reads like an option).
		if !power_state().profiles.iter().any(|p| p.id == id) {
			return Err("Unknown power profile".into());
		}
		let o = run("powerprofilesctl", &["set", id], Duration::from_secs(10)).ok_or("Couldn't run powerprofilesctl")?;
		if o.status.success() {
			Ok(())
		} else {
			let e = String::from_utf8_lossy(&o.stderr);
			Err(e.lines().last().unwrap_or("Couldn't change the power profile").trim().to_string())
		}
	}
}

#[cfg(target_os = "macos")]
mod imp {
	use super::parse::*;
	use super::*;
	use std::time::Duration;

	const NETWORKSETUP: &str = "/usr/sbin/networksetup";

	fn device() -> Option<String> {
		let o = run(NETWORKSETUP, &["-listallhardwareports"], Duration::from_secs(10))?;
		parse_mac_wifi_device(&String::from_utf8_lossy(&o.stdout))
	}

	pub(super) fn wifi_list() -> WifiList {
		let Some(dev) = device() else { return WifiList::default() };
		let saved = run(NETWORKSETUP, &["-listpreferredwirelessnetworks", &dev], Duration::from_secs(10))
			.map(|o| parse_mac_preferred(&String::from_utf8_lossy(&o.stdout)))
			.unwrap_or_default();
		let scan = run("/usr/sbin/system_profiler", &["SPAirPortDataType", "-json"], Duration::from_secs(30))
			.and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
			.map(|v| parse_mac_scan(&v, Some(&dev)))
			.unwrap_or_default();
		let nets = scan
			.into_iter()
			.map(|mut n| {
				n.saved = saved.contains(&n.ssid);
				n
			})
			.collect();
		WifiList { available: true, networks: merge(nets) }
	}

	pub(super) fn wifi_connect(ssid: &str, password: Option<&str>) -> Result<(), String> {
		let dev = device().ok_or("No Wi-Fi adapter found")?;
		// The password is its own argv element (never a shell string).
		let mut args = vec!["-setairportnetwork", dev.as_str(), ssid];
		if let Some(p) = password {
			args.push(p);
		}
		let o = run(NETWORKSETUP, &args, CONNECT_TIMEOUT).ok_or("Timed out while connecting")?;
		// networksetup exits 0 even on failure; any output is an error message.
		let msg = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
		let msg = msg.trim();
		if o.status.success() && msg.is_empty() {
			return Ok(());
		}
		if msg.contains("Could not find network") {
			return Err("Network not found".into());
		}
		if password.is_some() && msg.contains("Failed to join") {
			return Err(format!("Couldn't join {ssid} (wrong password?)"));
		}
		Err(msg.lines().next().unwrap_or("Couldn't connect").to_string())
	}

	pub(super) fn wifi_disconnect() -> Result<(), String> {
		Err("Disconnecting from Wi-Fi is not supported on macOS; use Control Center".into())
	}

	pub(super) fn power_state() -> PowerState {
		run("/usr/bin/pmset", &["-g"], Duration::from_secs(5))
			.map(|o| parse_pmset(&String::from_utf8_lossy(&o.stdout)))
			.unwrap_or_default()
	}

	pub(super) fn set_power(_id: &str) -> Result<(), String> {
		Err("Changing the power mode on macOS needs administrator rights; use System Settings > Battery".into())
	}
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod imp {
	use super::*;
	pub(super) fn wifi_list() -> WifiList {
		WifiList::default()
	}
	pub(super) fn wifi_connect(_ssid: &str, _password: Option<&str>) -> Result<(), String> {
		Err("Not supported on this system".into())
	}
	pub(super) fn wifi_disconnect() -> Result<(), String> {
		Err("Not supported on this system".into())
	}
	pub(super) fn power_state() -> PowerState {
		PowerState::default()
	}
	pub(super) fn set_power(_id: &str) -> Result<(), String> {
		Err("Not supported on this system".into())
	}
}

#[cfg(test)]
mod tests {
	use super::parse::*;
	use super::*;

	fn net(ssid: &str, signal: u8, connected: bool, band: &str) -> WifiNet {
		WifiNet { ssid: ssid.into(), signal, connected, band: Some(band.into()), ..Default::default() }
	}

	#[test]
	fn merge_keeps_strongest_and_sorts() {
		let out = merge(vec![
			net("A", 40, false, "2.4"),
			net("B", 90, false, "5"),
			net("A", 70, false, "5"),
			net("C", 20, true, "2.4"),
			net("C", 80, false, "5"),
			net("", 99, false, "5"),
			net("\0\0", 99, false, "5"),
		]);
		let names: Vec<_> = out.iter().map(|n| (n.ssid.as_str(), n.signal, n.band.as_deref().unwrap())).collect();
		// C is connected (first); its band stays the connected BSS's.
		assert_eq!(names, vec![("C", 80, "2.4"), ("B", 90, "5"), ("A", 70, "5")]);
	}

	#[test]
	fn profile_xml_escapes_and_picks_security() {
		let x = wlan_profile_xml("Tom & <Jerry>", "Tom & <Jerry>".as_bytes(), WinSec::Wpa2Psk, Some("p<a>ss&\"w'd")).unwrap();
		assert!(x.contains("<name>Tom &amp; &lt;Jerry&gt;</name>"));
		assert!(x.contains("<hex>546F6D2026203C4A657272793E</hex>"));
		assert!(x.contains("<authentication>WPA2PSK</authentication><encryption>AES</encryption>"));
		assert!(x.contains("<keyType>passPhrase</keyType>"));
		assert!(x.contains("<keyMaterial>p&lt;a&gt;ss&amp;&quot;w&apos;d</keyMaterial>"));
		assert!(!x.contains("p<a>ss"));

		let x = wlan_profile_xml("Home", b"Home", WinSec::Wpa3Sae, Some("12345678")).unwrap();
		assert!(x.contains("<authentication>WPA3SAE</authentication>"));
		let x = wlan_profile_xml("Cafe", b"Cafe", WinSec::Open, None).unwrap();
		assert!(x.contains("<authentication>open</authentication><encryption>none</encryption>"));
		assert!(!x.contains("sharedKey"));
		let x = wlan_profile_xml("Old", b"Old", WinSec::WpaPsk { aes: false }, Some("12345678")).unwrap();
		assert!(x.contains("<authentication>WPAPSK</authentication><encryption>TKIP</encryption>"));

		assert!(wlan_profile_xml("Home", b"Home", WinSec::Wpa2Psk, None).is_err());
		assert!(wlan_profile_xml("Home", b"Home", WinSec::Wpa2Psk, Some("short")).is_err());
		assert_eq!(psk_key_type(&"a".repeat(64)), Ok("networkKey"));
		assert!(psk_key_type(&"z".repeat(64)).is_err());
	}

	#[test]
	fn powercfg_list_is_parsed() {
		let txt = "\r\nExisting Power Schemes (* Active)\r\n-----------------------------------\r\n\
Power Scheme GUID: 381b4222-f694-41f0-9685-ff5bb260df2e  (Balanced) *\r\n\
Power Scheme GUID: 8C5E7FDA-E8BF-4A96-9A85-A6E23A8C635C  (High performance)\r\n\
Güç Düzeni GUID'si: a1841308-3541-4fab-bc81-f71556f20b4a  (Güç tasarrufu)\r\n";
		let v = parse_powercfg(txt);
		assert_eq!(v.len(), 3);
		assert_eq!(v[0], (SCHEME_BALANCED.into(), "Balanced".into(), true));
		assert_eq!(v[1], (SCHEME_HIGH.into(), "High performance".into(), false));
		assert_eq!(v[2], (SCHEME_SAVER.into(), "Güç tasarrufu".into(), false));
	}

	#[test]
	fn windows_power_prefers_the_overlay_on_balanced() {
		let schemes = vec![(SCHEME_BALANCED.to_string(), "Balanced".to_string()), (SCHEME_ULTIMATE.to_string(), "Ultimate Performance".to_string())];
		let st = win_power_state(&schemes, Some(SCHEME_BALANCED), Some(MODE_PERFORMANCE));
		let ids: Vec<_> = st.profiles.iter().map(|p| (p.id.as_str(), p.kind.as_str())).collect();
		assert_eq!(
			ids,
			vec![
				("mode:961cc777-2547-4f9d-8174-7d86181b8a7a", "saver"),
				("mode:00000000-0000-0000-0000-000000000000", "balanced"),
				("mode:ded574b5-45a0-4f42-8737-46345c09c238", "performance"),
				("scheme:e9a42b02-d5df-448d-aa00-03f14749eb61", "performance"),
			]
		);
		assert_eq!(st.active.as_deref(), Some("mode:ded574b5-45a0-4f42-8737-46345c09c238"));

		// Another plan active: that plan is the active entry.
		let st = win_power_state(&schemes, Some(SCHEME_ULTIMATE), Some(MODE_BALANCED));
		assert_eq!(st.active.as_deref(), Some("scheme:e9a42b02-d5df-448d-aa00-03f14749eb61"));

		// No overlay API: plain plans.
		let st = win_power_state(&schemes, Some(SCHEME_BALANCED), None);
		assert_eq!(st.profiles.len(), 2);
		assert_eq!(st.profiles[0].kind, "balanced");
		assert_eq!(st.active.as_deref(), Some("scheme:381b4222-f694-41f0-9685-ff5bb260df2e"));
	}

	#[test]
	fn nmcli_wifi_list_is_parsed() {
		let txt = "*:Home:72:WPA2:5180 MHz\n:Home:40:WPA2:2437 MHz\n:Cafe\\:Free:55::2412 MHz\n:Back\\\\slash:30:--:5955 MHz\n::90:WPA2:5200 MHz\n:Neighbour:61:WPA1 WPA2:2462 MHz\n";
		let v = parse_nmcli_wifi(txt);
		assert_eq!(v.len(), 6);
		assert_eq!(v[0], WifiNet { ssid: "Home".into(), signal: 72, secure: true, saved: false, connected: true, band: Some("5".into()) });
		assert_eq!((v[2].ssid.as_str(), v[2].secure, v[2].band.as_deref()), ("Cafe:Free", false, Some("2.4")));
		assert_eq!((v[3].ssid.as_str(), v[3].secure, v[3].band.as_deref()), ("Back\\slash", false, Some("6")));
		let m = merge(v);
		assert_eq!(m.iter().map(|n| n.ssid.as_str()).collect::<Vec<_>>(), vec!["Home", "Neighbour", "Cafe:Free", "Back\\slash"]);
	}

	#[test]
	fn nmcli_saved_devices_and_errors() {
		assert_eq!(
			parse_nmcli_saved("Wired connection 1:802-3-ethernet\nHome:802-11-wireless\nWork\\:5G:802-11-wireless\nlo:loopback\n"),
			vec!["Home".to_string(), "Work:5G".to_string()]
		);
		assert_eq!(
			parse_nmcli_wifi_devs("wlan0:wifi:connected\np2p-dev-wlan0:wifi-p2p:disconnected\neth0:ethernet:unavailable\nwlan1:wifi:disconnected\n"),
			vec!["wlan0".to_string()]
		);
		assert_eq!(
			nmcli_error("Error: Connection activation failed: Secrets were required, but not provided.\n", true),
			"Wrong password"
		);
		assert_eq!(nmcli_error("Error: No network with SSID 'X' found.\n", false), "Network not found");
		assert_eq!(nmcli_error("Error: something else\n", false), "something else");
	}

	#[test]
	fn powerprofilesctl_list_is_parsed() {
		let txt = "  performance:\n    CpuDriver:\tamd_pstate\n    PlatformDriver:\tplatform_profile\n    Degraded:   no\n\n* balanced:\n    CpuDriver:\tamd_pstate\n    PlatformDriver:\tplatform_profile\n\n  power-saver:\n    CpuDriver:\tamd_pstate\n";
		let st = parse_powerprofilesctl(txt);
		assert_eq!(st.profiles.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec!["power-saver", "balanced", "performance"]);
		assert_eq!(st.profiles[0].kind, "saver");
		assert_eq!(st.active.as_deref(), Some("balanced"));
		assert_eq!(parse_powerprofilesctl(""), PowerState::default());
	}

	#[test]
	fn mac_outputs_are_parsed() {
		let ports = "\nHardware Port: Ethernet\nDevice: en1\nEthernet Address: aa\n\nHardware Port: Wi-Fi\nDevice: en0\nEthernet Address: bb\n";
		assert_eq!(parse_mac_wifi_device(ports).as_deref(), Some("en0"));
		assert_eq!(parse_mac_wifi_device("Hardware Port: Ethernet\nDevice: en1\n"), None);
		assert_eq!(
			parse_mac_preferred("Preferred networks on en0:\n\tHome\n\tCafe Free\n"),
			vec!["Home".to_string(), "Cafe Free".to_string()]
		);

		let json = serde_json::json!({"SPAirPortDataType": [{"spairport_airport_interfaces": [{
			"_name": "en0",
			"spairport_current_network_information": {"_name": "Home", "spairport_network_channel": "149 (5GHz, 80MHz)",
				"spairport_security_mode": "spairport_security_mode_wpa2_personal", "spairport_signal_noise": "-55 dBm / -92 dBm"},
			"spairport_airport_other_local_wireless_networks": [
				{"_name": "Cafe", "spairport_network_channel": "6 (2GHz, 20MHz)", "spairport_security_mode": "spairport_security_mode_none", "spairport_signal_noise": "-70 dBm / -90 dBm"},
				{"_name": "<redacted>", "spairport_network_channel": 36},
				{"_name": "Six", "spairport_network_channel": "37 (6GHz, 160MHz)", "spairport_security_mode": "spairport_security_mode_wpa3_personal"}
			]
		}]}]});
		let v = parse_mac_scan(&json, Some("en0"));
		assert_eq!(v.len(), 3);
		assert_eq!(v[0], WifiNet { ssid: "Home".into(), signal: 90, secure: true, saved: false, connected: true, band: Some("5".into()) });
		assert_eq!((v[1].secure, v[1].band.as_deref(), v[1].signal), (false, Some("2.4"), 60));
		assert_eq!((v[2].secure, v[2].band.as_deref(), v[2].signal), (true, Some("6"), 0));

		let st = parse_pmset("System-wide power settings:\nCurrently in use:\n standby              1\n lowpowermode         1\n hibernatemode        3\n");
		assert_eq!(st.active.as_deref(), Some("low"));
		assert_eq!(st.profiles.len(), 2);
		let st = parse_pmset(" powermode            2\n");
		assert_eq!(st.active.as_deref(), Some("high"));
		assert_eq!(st.profiles.len(), 3);
		assert_eq!(parse_pmset(" sleep 1\n"), PowerState::default());
	}

	/// Prints this machine's Wi-Fi list and power state (read-only; run with
	/// `--ignored --nocapture`).
	#[test]
	#[ignore]
	fn print_this_machine() {
		let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
		rt.block_on(async {
			let t = std::time::Instant::now();
			let w = qs_wifi_list().await;
			println!("qs_wifi_list ({:?}): {}", t.elapsed(), serde_json::to_string_pretty(&w).unwrap());
			let p = qs_power_state().await;
			println!("qs_power_state: {}", serde_json::to_string_pretty(&p).unwrap());
		});
	}
}
