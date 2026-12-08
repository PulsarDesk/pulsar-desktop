//! Bluetooth discovery + pairing for the couch (gamepad-only) interface: pair a new
//! controller or headset without a mouse or keyboard.
//!
//! - Windows: WinRT (`Windows.Devices.Enumeration` association-endpoint watchers for classic
//!   and BLE, custom pairing that accepts Just Works / confirm / PIN "0000",
//!   `Windows.Devices.Radios` for the radio power).
//! - Linux: BlueZ through `bluetoothctl` (non-interactive one-shot commands). No binary or
//!   no `bluetoothd` → `supported` / `available` false.
//! - macOS: there is no public pairing CLI; `blueutil` (Homebrew) is used when installed,
//!   otherwise `supported` is false and the UI offers the system settings instead.
//!
//! The text parsing (bluetoothctl / blueutil output, class-of-device / appearance → kind)
//! is plain functions with unit tests so it is checked on every OS.

use serde::Serialize;

/// Radio state for the UI.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub(crate) struct BtStatus {
	/// A Bluetooth adapter is present (and the OS stack answers).
	pub available: bool,
	/// The adapter is switched on.
	pub powered: bool,
	/// This OS backend can scan + pair at all (false: only `bt_open_settings`).
	pub supported: bool,
}

/// One nearby or paired device.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct BtDevice {
	/// Opaque id to hand back to `bt_pair` / `bt_forget` (Windows device id, Linux MAC
	/// `AA:BB:CC:DD:EE:FF`, macOS address `aa-bb-cc-dd-ee-ff`).
	pub id: String,
	pub name: String,
	/// `"pad"`, `"audio"`, `"input"` or `"other"`.
	pub kind: String,
	pub paired: bool,
	pub connected: bool,
	/// Signal strength in dBm when the stack reports one.
	pub rssi: Option<i16>,
}

pub(crate) const KIND_PAD: &str = "pad";
pub(crate) const KIND_AUDIO: &str = "audio";
pub(crate) const KIND_INPUT: &str = "input";
pub(crate) const KIND_OTHER: &str = "other";

// ---------------------------------------------------------------- kind classification

/// Classic Bluetooth Class of Device (24-bit) → kind.
pub(crate) fn kind_from_cod(cod: u32) -> Option<&'static str> {
	let major = (cod >> 8) & 0x1F;
	match major {
		// Audio/Video: headset, headphones, speaker, …
		0x04 => Some(KIND_AUDIO),
		// Peripheral: minor bits 2..5 = 1 joystick, 2 gamepad; bits 6..7 = keyboard / pointing.
		0x05 => {
			let sub = (cod >> 2) & 0x0F;
			if sub == 0x01 || sub == 0x02 {
				Some(KIND_PAD)
			} else {
				Some(KIND_INPUT)
			}
		}
		0x00 | 0x1F => None, // miscellaneous / uncategorized: let the name decide
		_ => Some(KIND_OTHER),
	}
}

/// BLE GAP Appearance (16-bit) → kind.
pub(crate) fn kind_from_appearance(app: u16) -> Option<&'static str> {
	if app == 0 {
		return None;
	}
	match app >> 6 {
		// Human Interface Device: 0x03C3 joystick, 0x03C4 gamepad; keyboard, mouse, …
		0x0F => {
			if app == 0x03C3 || app == 0x03C4 {
				Some(KIND_PAD)
			} else {
				Some(KIND_INPUT)
			}
		}
		// Audio sink / audio source / wearable audio device (earbud, headset, headphones).
		0x21 | 0x22 | 0x25 => Some(KIND_AUDIO),
		_ => Some(KIND_OTHER),
	}
}

/// BlueZ `Icon:` (freedesktop icon name) → kind.
pub(crate) fn kind_from_icon(icon: &str) -> Option<&'static str> {
	let icon = icon.trim();
	if icon.is_empty() {
		return None;
	}
	if icon == "input-gaming" {
		Some(KIND_PAD)
	} else if icon.starts_with("audio-") || icon == "multimedia-player" {
		Some(KIND_AUDIO)
	} else if icon.starts_with("input-") {
		Some(KIND_INPUT)
	} else {
		Some(KIND_OTHER)
	}
}

/// Name heuristics for when the stack gives no class (blueutil, nameless BLE appearance).
pub(crate) fn kind_from_name(name: &str) -> Option<&'static str> {
	let n = name.to_ascii_lowercase();
	const PAD: &[&str] = &[
		"wireless controller", // DS4 / DualSense advertise this
		"dualsense",
		"dualshock",
		"xbox",
		"controller",
		"gamepad",
		"joy-con",
		"8bitdo",
		"stadia",
	];
	const AUDIO: &[&str] = &[
		"headset", "headphone", "earbud", "buds", "airpods", "speaker", "soundbar", "wh-", "wf-",
	];
	const INPUT: &[&str] = &["keyboard", "mouse", "trackpad", "touchpad"];
	if PAD.iter().any(|p| n.contains(p)) {
		Some(KIND_PAD)
	} else if AUDIO.iter().any(|p| n.contains(p)) {
		Some(KIND_AUDIO)
	} else if INPUT.iter().any(|p| n.contains(p)) {
		Some(KIND_INPUT)
	} else {
		None
	}
}

/// Combine every hint: a pad by name wins over a generic "input"/"other" class (some pads
/// report themselves as plain HID or miscellaneous), otherwise the class decides.
pub(crate) fn classify(cod: Option<u32>, appearance: Option<u16>, icon: Option<&str>, name: &str) -> String {
	let class = cod
		.and_then(kind_from_cod)
		.or_else(|| appearance.and_then(kind_from_appearance))
		.or_else(|| icon.and_then(kind_from_icon));
	let by_name = kind_from_name(name);
	let kind = match (class, by_name) {
		(Some(KIND_PAD), _) | (Some(KIND_AUDIO), _) => class,
		(Some(c), Some(KIND_PAD)) if c == KIND_INPUT || c == KIND_OTHER => Some(KIND_PAD),
		(Some(c), _) => Some(c),
		(None, n) => n,
	};
	kind.unwrap_or(KIND_OTHER).to_string()
}

/// Sort for the UI: connected, then paired, then pads/audio first, then by signal.
pub(crate) fn sort_devices(list: &mut [BtDevice]) {
	fn kind_rank(k: &str) -> u8 {
		match k {
			KIND_PAD => 0,
			KIND_AUDIO => 1,
			KIND_INPUT => 2,
			_ => 3,
		}
	}
	list.sort_by(|a, b| {
		b.connected
			.cmp(&a.connected)
			.then(b.paired.cmp(&a.paired))
			.then(kind_rank(&a.kind).cmp(&kind_rank(&b.kind)))
			.then(b.rssi.unwrap_or(i16::MIN).cmp(&a.rssi.unwrap_or(i16::MIN)))
			.then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
	});
}

/// `AA:BB:CC:DD:EE:FF` (or `-` separated). Guards the ids handed to `bluetoothctl` / `blueutil`.
pub(crate) fn is_mac(s: &str) -> bool {
	let parts: Vec<&str> = s.split([':', '-']).collect();
	parts.len() == 6 && parts.iter().all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

// ---------------------------------------------------------------- BlueZ (bluetoothctl) parsing

/// Drop ANSI colour escapes and the `[bluetooth]#` prompt noise bluetoothctl may print.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn strip_ansi(s: &str) -> String {
	let mut out = String::with_capacity(s.len());
	let mut chars = s.chars().peekable();
	while let Some(c) = chars.next() {
		if c == '\u{1b}' {
			if chars.peek() == Some(&'[') {
				chars.next();
				// CSI: parameters until a final byte in 0x40..=0x7E.
				for c2 in chars.by_ref() {
					if ('\u{40}'..='\u{7e}').contains(&c2) {
						break;
					}
				}
			}
			continue;
		}
		if c == '\u{1}' || c == '\u{2}' || c == '\r' {
			continue; // readline prompt markers
		}
		out.push(c);
	}
	out
}

/// Trim a line and drop a leading `[bluetooth]# ` / `[Wireless Controller]> ` prompt.
fn strip_prompt(line: &str) -> &str {
	let l = line.trim();
	if l.starts_with('[') {
		if let Some(i) = l.find("]# ").or_else(|| l.find("]> ")) {
			return l[i + 3..].trim_start();
		}
	}
	l
}

/// `bluetoothctl devices` → `(MAC, name)`. Lines look like `Device AA:BB:CC:DD:EE:FF Name`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_bluez_devices(out: &str) -> Vec<(String, String)> {
	let out = strip_ansi(out);
	let mut v = Vec::new();
	for line in out.lines() {
		let line = strip_prompt(line);
		// Tolerate a `[NEW] ` / `[CHG] ` prefix.
		let line = line.strip_prefix("[NEW] ").or_else(|| line.strip_prefix("[CHG] ")).unwrap_or(line);
		let Some(rest) = line.strip_prefix("Device ") else { continue };
		let (mac, name) = rest.split_once(' ').unwrap_or((rest, ""));
		if !is_mac(mac) {
			continue;
		}
		let mac = mac.to_ascii_uppercase();
		if !v.iter().any(|(m, _): &(String, String)| *m == mac) {
			v.push((mac, name.trim().to_string()));
		}
	}
	v
}

/// `bluetoothctl info MAC` → device, or `None` when the device is unknown / nameless.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_bluez_info(mac: &str, out: &str) -> Option<BtDevice> {
	let out = strip_ansi(out);
	if !out.lines().any(|l| strip_prompt(l).starts_with("Device ")) {
		return None; // "Device AA:.. not available"
	}
	let mut name = None;
	let mut alias = None;
	let mut class = None;
	let mut appearance = None;
	let mut icon = None;
	let mut paired = false;
	let mut connected = false;
	let mut rssi = None;
	for line in out.lines() {
		let Some((key, val)) = strip_prompt(line).split_once(':') else { continue };
		let val = val.trim();
		match key.trim() {
			"Name" => name = Some(val.to_string()),
			"Alias" => alias = Some(val.to_string()),
			"Class" => class = parse_hex_or_dec(val).map(|v| v as u32),
			"Appearance" => appearance = parse_hex_or_dec(val).map(|v| v as u16),
			"Icon" => icon = Some(val.to_string()),
			"Paired" => paired = val.starts_with("yes"),
			"Connected" => connected = val.starts_with("yes"),
			"RSSI" => rssi = parse_rssi(val),
			_ => {}
		}
	}
	// `Name` is the remote name; `Alias` falls back to the address (dashes) when nameless.
	let name = name.or_else(|| alias.filter(|a| !is_mac(a))).unwrap_or_default();
	if name.trim().is_empty() {
		return None;
	}
	let kind = classify(class, appearance, icon.as_deref(), &name);
	Some(BtDevice {
		id: mac.to_ascii_uppercase(),
		name,
		kind,
		paired,
		connected,
		rssi,
	})
}

/// `0x002508` / `9480` → number.
fn parse_hex_or_dec(s: &str) -> Option<u64> {
	let s = s.split_whitespace().next()?;
	if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
		u64::from_str_radix(h, 16).ok()
	} else {
		s.parse().ok()
	}
}

/// BlueZ RSSI: `-60` (old) or `0xffffffc4 (-60)` (5.6x+).
fn parse_rssi(s: &str) -> Option<i16> {
	if let (Some(a), Some(b)) = (s.find('('), s.find(')')) {
		if a < b {
			return s[a + 1..b].trim().parse().ok();
		}
	}
	let first = s.split_whitespace().next()?;
	if let Some(h) = first.strip_prefix("0x") {
		return u32::from_str_radix(h, 16).ok().map(|v| v as i32 as i16);
	}
	first.parse().ok()
}

/// bluetoothctl prints failures as `Failed to pair: org.bluez.Error.X`; keep the last one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn bluez_failure(out: &str) -> Option<String> {
	strip_ansi(out)
		.lines()
		.map(str::trim)
		.filter(|l| l.starts_with("Failed") || l.contains("org.bluez.Error") || l.contains("not available"))
		.last()
		.map(str::to_string)
}

/// `bluetoothctl show` → (adapter present, powered).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_bluez_show(out: &str) -> (bool, bool) {
	let out = strip_ansi(out);
	let present = out.lines().any(|l| l.trim_start().starts_with("Controller "));
	let powered = out.lines().any(|l| {
		let l = l.trim();
		l.starts_with("Powered:") && l["Powered:".len()..].trim().starts_with("yes")
	});
	(present, present && powered)
}

// ---------------------------------------------------------------- blueutil (macOS) parsing

/// `blueutil --format json --paired` / `--inquiry N` → devices (nameless skipped).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_blueutil_json(out: &str) -> Vec<BtDevice> {
	let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(out.trim()) else {
		return Vec::new();
	};
	let mut v = Vec::new();
	for it in items {
		let Some(addr) = it.get("address").and_then(|a| a.as_str()) else { continue };
		let name = it.get("name").and_then(|n| n.as_str()).unwrap_or("").trim().to_string();
		if name.is_empty() || !is_mac(addr) {
			continue;
		}
		let rssi = ["RSSI", "rssi", "rawRSSI"]
			.iter()
			.find_map(|k| it.get(*k).and_then(|r| r.as_i64()))
			.filter(|r| *r != 0 && *r != 127)
			.map(|r| r as i16);
		v.push(BtDevice {
			id: addr.to_ascii_lowercase().replace(':', "-"),
			kind: classify(None, None, None, &name),
			name,
			paired: it.get("paired").and_then(|p| p.as_bool()).unwrap_or(false),
			connected: it.get("connected").and_then(|p| p.as_bool()).unwrap_or(false),
			rssi,
		});
	}
	v
}

/// Merge a list into another by id: later entries refresh flags, keep the best signal.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn merge_devices(into: &mut Vec<BtDevice>, more: Vec<BtDevice>) {
	for d in more {
		if let Some(e) = into.iter_mut().find(|e| e.id == d.id) {
			e.paired |= d.paired;
			e.connected |= d.connected;
			if e.rssi.is_none() {
				e.rssi = d.rssi;
			}
			if e.kind == KIND_OTHER {
				e.kind = d.kind;
			}
		} else {
			into.push(d);
		}
	}
}

// ---------------------------------------------------------------- Tauri commands

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
	tokio::task::spawn_blocking(f).await.map_err(|e| e.to_string())
}

/// Adapter presence / power, and whether this OS backend can pair at all.
#[tauri::command]
pub(crate) async fn bt_status() -> BtStatus {
	blocking(sys::status).await.unwrap_or_default()
}

/// Discover for `secs` (clamped 3..=20) and return nearby + already-paired named devices.
#[tauri::command]
pub(crate) async fn bt_scan(secs: u8) -> Result<Vec<BtDevice>, String> {
	let secs = secs.clamp(3, 20);
	let mut list = blocking(move || sys::scan(secs)).await??;
	list.retain(|d| !d.name.trim().is_empty());
	sort_devices(&mut list);
	tracing::info!(count = list.len(), secs, "bluetooth: scan done");
	Ok(list)
}

/// Pair (Just Works / confirm / PIN 0000), then trust + connect where the OS needs it.
#[tauri::command]
pub(crate) async fn bt_pair(id: String) -> Result<(), String> {
	let r = blocking(move || sys::pair(&id)).await?;
	match &r {
		Ok(()) => tracing::info!("bluetooth: paired"),
		Err(e) => tracing::warn!(error = %e, "bluetooth: pair failed"),
	}
	r
}

/// Unpair / remove the device.
#[tauri::command]
pub(crate) async fn bt_forget(id: String) -> Result<(), String> {
	blocking(move || sys::forget(&id)).await?
}

/// Switch the radio on (or off).
#[tauri::command]
pub(crate) async fn bt_power(on: bool) -> Result<(), String> {
	blocking(move || sys::power(on)).await?
}

/// Open the OS Bluetooth settings (the fallback for anything we can't do).
#[tauri::command]
pub(crate) fn bt_open_settings() -> Result<(), String> {
	sys::open_settings()
}

/// Spawn a GUI helper and reap it off-thread (no zombie in the tray-resident app).
#[allow(dead_code)]
fn spawn_detached(mut cmd: std::process::Command) -> std::io::Result<()> {
	let mut child = cmd
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::null())
		.spawn()?;
	std::thread::spawn(move || {
		let _ = child.wait();
	});
	Ok(())
}

/// Run a command with a hard deadline; returns (success, stdout + stderr). A timed-out
/// child is killed. Used for bluetoothctl / blueutil (both can hang without a daemon).
#[cfg(unix)]
fn run_timed(program: &str, args: &[&str], secs: u64) -> Result<(bool, String), String> {
	use std::io::Read;
	use std::process::{Command, Stdio};
	use std::time::{Duration, Instant};
	let mut child = Command::new(program)
		.args(args)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.map_err(|e| format!("{program}: {e}"))?;
	let mut so = child.stdout.take();
	let mut se = child.stderr.take();
	let out_t = std::thread::spawn(move || {
		let mut s = String::new();
		if let Some(o) = so.as_mut() {
			let _ = o.read_to_string(&mut s);
		}
		s
	});
	let err_t = std::thread::spawn(move || {
		let mut s = String::new();
		if let Some(e) = se.as_mut() {
			let _ = e.read_to_string(&mut s);
		}
		s
	});
	let deadline = Instant::now() + Duration::from_secs(secs);
	let status = loop {
		match child.try_wait() {
			Ok(Some(st)) => break Some(st),
			Ok(None) if Instant::now() >= deadline => {
				let _ = child.kill();
				let _ = child.wait();
				break None;
			}
			Ok(None) => std::thread::sleep(Duration::from_millis(50)),
			Err(e) => return Err(e.to_string()),
		}
	};
	let mut text = out_t.join().unwrap_or_default();
	text.push_str(&err_t.join().unwrap_or_default());
	match status {
		Some(st) => Ok((st.success(), text)),
		None => Err(format!("{program} {} timed out after {secs} s", args.join(" "))),
	}
}

// ---------------------------------------------------------------- Linux: BlueZ

#[cfg(target_os = "linux")]
mod sys {
	use super::*;

	const CTL: &str = "bluetoothctl";

	fn has_ctl() -> bool {
		std::process::Command::new(CTL)
			.arg("--version")
			.stdin(std::process::Stdio::null())
			.stdout(std::process::Stdio::null())
			.stderr(std::process::Stdio::null())
			.status()
			.is_ok()
	}

	fn ctl(args: &[&str], secs: u64) -> Result<(bool, String), String> {
		run_timed(CTL, args, secs)
	}

	pub(super) fn status() -> BtStatus {
		if !has_ctl() {
			return BtStatus::default();
		}
		// Without bluetoothd, bluetoothctl waits forever ("Waiting to connect…"): bounded.
		let (available, powered) = ctl(&["show"], 4).map(|(_, o)| parse_bluez_show(&o)).unwrap_or((false, false));
		BtStatus { available, powered, supported: true }
	}

	pub(super) fn scan(secs: u8) -> Result<Vec<BtDevice>, String> {
		if !has_ctl() {
			return Err("bluetoothctl (BlueZ) is not installed".into());
		}
		// Discovery is owned by the bluetoothctl client: `--timeout` keeps it alive for N s.
		let t = secs.to_string();
		let _ = ctl(&["--timeout", &t, "scan", "on"], secs as u64 + 5);
		let (_, out) = ctl(&["devices"], 5)?;
		let mut list = Vec::new();
		for (mac, _) in parse_bluez_devices(&out) {
			if let Ok((_, info)) = ctl(&["info", &mac], 4) {
				if let Some(d) = parse_bluez_info(&mac, &info) {
					list.push(d);
				}
			}
		}
		Ok(list)
	}

	fn known(mac: &str) -> bool {
		ctl(&["info", mac], 4).map(|(_, o)| parse_bluez_info(mac, &o).is_some()).unwrap_or(false)
	}

	pub(super) fn pair(id: &str) -> Result<(), String> {
		if !is_mac(id) {
			return Err("invalid Bluetooth address".into());
		}
		let mac = id.to_ascii_uppercase().replace('-', ":");
		// BlueZ drops unpaired discovered devices ~30 s after discovery stops: re-discover.
		if !known(&mac) {
			let _ = ctl(&["--timeout", "8", "scan", "on"], 13);
		}
		// No `--timeout` here: with it bluetoothctl would always wait the full time.
		let (ok, out) = ctl(&["pair", &mac], 45)?;
		let paired = out.contains("Pairing successful") || out.contains("AlreadyExists");
		if !paired && (!ok || bluez_failure(&out).is_some()) {
			return Err(bluez_failure(&out).unwrap_or_else(|| "pairing failed".into()));
		}
		// Trust so the device may reconnect on its own (pads after the PS / Xbox button).
		let _ = ctl(&["trust", &mac], 6);
		match ctl(&["connect", &mac], 25) {
			Ok((_, o)) if o.contains("Connection successful") => {}
			Ok((_, o)) => tracing::warn!(out = %o.trim(), "bluetooth: paired, connect did not confirm"),
			Err(e) => tracing::warn!(error = %e, "bluetooth: paired, connect failed"),
		}
		Ok(())
	}

	pub(super) fn forget(id: &str) -> Result<(), String> {
		if !is_mac(id) {
			return Err("invalid Bluetooth address".into());
		}
		let mac = id.to_ascii_uppercase().replace('-', ":");
		let (ok, out) = ctl(&["remove", &mac], 10)?;
		if out.contains("removed") || (ok && bluez_failure(&out).is_none()) {
			Ok(())
		} else {
			Err(bluez_failure(&out).unwrap_or_else(|| "remove failed".into()))
		}
	}

	pub(super) fn power(on: bool) -> Result<(), String> {
		let arg = if on { "on" } else { "off" };
		let try_once = || -> Result<(), String> {
			let (ok, out) = ctl(&["power", arg], 8)?;
			if out.contains("succeeded") || (ok && bluez_failure(&out).is_none()) {
				Ok(())
			} else {
				Err(bluez_failure(&out).unwrap_or_else(|| format!("power {arg} failed")))
			}
		};
		match try_once() {
			Ok(()) => Ok(()),
			Err(e) if on && (e.contains("Blocked") || e.contains("rfkill")) => {
				// Soft-blocked by rfkill: unblock (works when /dev/rfkill is user-writable).
				let _ = run_timed("rfkill", &["unblock", "bluetooth"], 5);
				try_once()
			}
			Err(e) => Err(e),
		}
	}

	pub(super) fn open_settings() -> Result<(), String> {
		let candidates: &[(&str, &[&str])] = &[
			("gnome-control-center", &["bluetooth"]),
			("systemsettings", &["kcm_bluetooth"]),
			("blueman-manager", &[]),
		];
		for (prog, args) in candidates {
			let mut c = std::process::Command::new(prog);
			c.args(*args);
			if spawn_detached(c).is_ok() {
				return Ok(());
			}
		}
		Err("no Bluetooth settings app found".into())
	}
}

// ---------------------------------------------------------------- macOS: blueutil

#[cfg(target_os = "macos")]
mod sys {
	use super::*;

	/// A GUI app's PATH is only /usr/bin:/bin:/usr/sbin:/sbin — look in Homebrew first.
	fn blueutil() -> Option<String> {
		for p in ["/opt/homebrew/bin/blueutil", "/usr/local/bin/blueutil"] {
			if std::path::Path::new(p).exists() {
				return Some(p.to_string());
			}
		}
		std::env::var_os("PATH").and_then(|path| {
			std::env::split_paths(&path)
				.map(|d| d.join("blueutil"))
				.find(|p| p.exists())
				.map(|p| p.to_string_lossy().into_owned())
		})
	}

	fn need() -> Result<String, String> {
		blueutil().ok_or_else(|| "blueutil is not installed (brew install blueutil)".to_string())
	}

	fn check(out: Result<(bool, String), String>, what: &str) -> Result<String, String> {
		match out? {
			(true, o) => Ok(o),
			(false, o) => {
				let o = o.trim();
				Err(if o.is_empty() { format!("{what} failed") } else { o.to_string() })
			}
		}
	}

	pub(super) fn status() -> BtStatus {
		let Some(b) = blueutil() else {
			return BtStatus::default();
		};
		match run_timed(&b, &["--power"], 5) {
			Ok((true, o)) => BtStatus { available: true, powered: o.trim() == "1", supported: true },
			_ => BtStatus { available: false, powered: false, supported: true },
		}
	}

	pub(super) fn scan(secs: u8) -> Result<Vec<BtDevice>, String> {
		let b = need()?;
		let t = secs.to_string();
		let mut list = parse_blueutil_json(&check(run_timed(&b, &["--format", "json", "--paired"], 10), "list paired")?);
		// Inquiry is classic-only (IOBluetooth); a BLE-only pad shows once paired via Settings.
		match run_timed(&b, &["--format", "json", "--inquiry", &t], secs as u64 + 15) {
			Ok((_, o)) => merge_devices(&mut list, parse_blueutil_json(&o)),
			Err(e) => tracing::warn!(error = %e, "bluetooth: blueutil inquiry failed"),
		}
		Ok(list)
	}

	pub(super) fn pair(id: &str) -> Result<(), String> {
		let b = need()?;
		if !is_mac(id) {
			return Err("invalid Bluetooth address".into());
		}
		check(run_timed(&b, &["--pair", id], 45), "pair")?;
		if let Err(e) = check(run_timed(&b, &["--connect", id], 25), "connect") {
			tracing::warn!(error = %e, "bluetooth: paired, connect failed");
		}
		Ok(())
	}

	pub(super) fn forget(id: &str) -> Result<(), String> {
		let b = need()?;
		if !is_mac(id) {
			return Err("invalid Bluetooth address".into());
		}
		check(run_timed(&b, &["--unpair", id], 15), "unpair").map(|_| ())
	}

	pub(super) fn power(on: bool) -> Result<(), String> {
		let b = need()?;
		check(run_timed(&b, &["--power", if on { "1" } else { "0" }], 10), "power").map(|_| ())
	}

	pub(super) fn open_settings() -> Result<(), String> {
		let mut c = std::process::Command::new("open");
		c.arg("x-apple.systempreferences:com.apple.BluetoothSettings");
		spawn_detached(c).map_err(|e| e.to_string())
	}
}

// ---------------------------------------------------------------- Windows: WinRT

#[cfg(windows)]
mod sys {
	use super::*;
	use std::collections::HashMap;
	use std::sync::{Arc, Mutex};
	use windows::Devices::Bluetooth::{BluetoothDevice, BluetoothLEDevice};
	use windows::Devices::Enumeration::{
		DeviceInformation, DeviceInformationCustomPairing, DeviceInformationKind, DeviceInformationUpdate,
		DevicePairingKinds, DevicePairingRequestedEventArgs, DevicePairingResultStatus, DeviceUnpairingResultStatus,
		DeviceWatcher,
	};
	use windows::Devices::Radios::{Radio, RadioAccessStatus, RadioKind, RadioState};
	use windows::Foundation::{IPropertyValue, PropertyType, TypedEventHandler};
	use windows_collections::IIterable;
	use windows_core::{HSTRING, IInspectable, Interface, Ref};

	const P_PAIRED: &str = "System.Devices.Aep.IsPaired";
	const P_CONNECTED: &str = "System.Devices.Aep.IsConnected";
	const P_RSSI: &str = "System.Devices.Aep.SignalStrength";
	const P_COD: &str = "System.Devices.Aep.Bluetooth.Cod";
	const P_APPEARANCE: &str = "System.Devices.Aep.Bluetooth.Le.Appearance";
	const P_ADDRESS: &str = "System.Devices.Aep.DeviceAddress";
	/// Make the unpaired watchers actively inquire / scan instead of only listening.
	const ISSUE_INQUIRY: &str = " AND System.Devices.Aep.Bluetooth.IssueInquiry:=System.StructuredQueryType.Boolean#True";

	fn e(err: windows_core::Error) -> String {
		err.message().to_string()
	}

	fn props(list: &[&str]) -> IIterable<HSTRING> {
		IIterable::<HSTRING>::from(list.iter().map(|s| HSTRING::from(*s)).collect::<Vec<_>>())
	}

	/// Every Bluetooth radio (a machine can list more than one, e.g. a USB dongle next to
	/// the built-in one); "powered" = any of them on.
	fn bt_radios() -> Vec<Radio> {
		// Without an access request an unpackaged app can read a stale / Off state.
		let _ = Radio::RequestAccessAsync().ok().and_then(|op| op.join().ok());
		let Some(radios) = Radio::GetRadiosAsync().ok().and_then(|op| op.join().ok()) else {
			return Vec::new();
		};
		radios.into_iter().filter(|r| r.Kind().ok() == Some(RadioKind::Bluetooth)).collect()
	}

	pub(super) fn status() -> BtStatus {
		let radios = bt_radios();
		BtStatus {
			available: !radios.is_empty(),
			powered: radios.iter().any(|r| r.State().ok() == Some(RadioState::On)),
			supported: true,
		}
	}

	pub(super) fn power(on: bool) -> Result<(), String> {
		let access = Radio::RequestAccessAsync().map_err(e)?.join().map_err(e)?;
		if access != RadioAccessStatus::Allowed {
			return Err(format!("radio access denied ({})", access.0));
		}
		let radios = bt_radios();
		if radios.is_empty() {
			return Err("no Bluetooth radio".into());
		}
		let want = if on { RadioState::On } else { RadioState::Off };
		let mut last = Err("radio state change refused".to_string());
		for r in radios {
			let st = r.SetStateAsync(want).map_err(e)?.join().map_err(e)?;
			if st == RadioAccessStatus::Allowed {
				last = Ok(());
			} else if last.is_err() {
				last = Err(format!("radio state change refused ({})", st.0));
			}
		}
		last
	}

	fn value(info: &DeviceInformation, key: &str) -> Option<IPropertyValue> {
		let map = info.Properties().ok()?;
		let v: IInspectable = map.Lookup(&HSTRING::from(key)).ok()?;
		v.cast::<IPropertyValue>().ok()
	}

	fn prop_bool(info: &DeviceInformation, key: &str) -> Option<bool> {
		value(info, key).and_then(|v| v.GetBoolean().ok())
	}

	fn prop_int(info: &DeviceInformation, key: &str) -> Option<i64> {
		let v = value(info, key)?;
		match v.Type().ok()? {
			PropertyType::UInt8 => v.GetUInt8().ok().map(i64::from),
			PropertyType::Int16 => v.GetInt16().ok().map(i64::from),
			PropertyType::UInt16 => v.GetUInt16().ok().map(i64::from),
			PropertyType::Int32 => v.GetInt32().ok().map(i64::from),
			PropertyType::UInt32 => v.GetUInt32().ok().map(i64::from),
			PropertyType::Int64 => v.GetInt64().ok(),
			_ => None,
		}
	}

	fn prop_str(info: &DeviceInformation, key: &str) -> Option<String> {
		value(info, key).and_then(|v| v.GetString().ok()).map(|s| s.to_string())
	}

	fn to_device(info: &DeviceInformation, ble: bool) -> Option<(String, BtDevice)> {
		let name = info.Name().ok()?.to_string().trim().to_string();
		if name.is_empty() {
			return None;
		}
		let id = info.Id().ok()?.to_string();
		let paired = prop_bool(info, P_PAIRED)
			.or_else(|| info.Pairing().ok().and_then(|p| p.IsPaired().ok()))
			.unwrap_or(false);
		let cod = prop_int(info, P_COD).map(|v| v as u32).filter(|v| *v != 0);
		let app = prop_int(info, P_APPEARANCE).map(|v| v as u16);
		let rssi = prop_int(info, P_RSSI).map(|v| v as i16).filter(|v| *v != 0 && *v > -128);
		// Address for dedup (a dual-mode device shows as both classic and BLE endpoints).
		let addr = prop_str(info, P_ADDRESS)
			.or_else(|| id.rsplit('-').next().map(str::to_string))
			.unwrap_or_else(|| id.clone())
			.to_ascii_lowercase();
		let _ = ble;
		Some((
			addr,
			BtDevice {
				id,
				kind: classify(cod, app, None, &name),
				name,
				paired,
				connected: prop_bool(info, P_CONNECTED).unwrap_or(false),
				rssi,
			},
		))
	}

	type Seen = Arc<Mutex<HashMap<String, (DeviceInformation, bool)>>>;

	fn watcher(aqs: &HSTRING, ble: bool, seen: &Seen) -> windows_core::Result<DeviceWatcher> {
		let full = props(&[P_PAIRED, P_CONNECTED, P_RSSI, P_COD, P_APPEARANCE, P_ADDRESS]);
		let w = match DeviceInformation::CreateWatcherWithKindAqsFilterAndAdditionalProperties(
			aqs,
			&full,
			DeviceInformationKind::AssociationEndpoint,
		) {
			Ok(w) => w,
			// An unknown property key fails the whole call: retry with the basic set.
			Err(_) => DeviceInformation::CreateWatcherWithKindAqsFilterAndAdditionalProperties(
				aqs,
				&props(&[P_PAIRED, P_CONNECTED, P_RSSI, P_ADDRESS]),
				DeviceInformationKind::AssociationEndpoint,
			)?,
		};
		let s = seen.clone();
		w.Added(&TypedEventHandler::new(move |_: Ref<DeviceWatcher>, info: Ref<DeviceInformation>| {
			if let Some(info) = info.as_ref() {
				if let Ok(id) = info.Id() {
					s.lock().unwrap().insert(id.to_string(), (info.clone(), ble));
				}
			}
			Ok(())
		}))?;
		let s = seen.clone();
		w.Updated(&TypedEventHandler::new(move |_: Ref<DeviceWatcher>, up: Ref<DeviceInformationUpdate>| {
			if let Some(up) = up.as_ref() {
				if let Ok(id) = up.Id() {
					if let Some((info, _)) = s.lock().unwrap().get(&id.to_string()) {
						let _ = info.Update(up);
					}
				}
			}
			Ok(())
		}))?;
		Ok(w)
	}

	pub(super) fn scan(secs: u8) -> Result<Vec<BtDevice>, String> {
		let seen: Seen = Arc::default();
		let inquiry = HSTRING::from(ISSUE_INQUIRY);
		let with_inquiry = |sel: HSTRING| HSTRING::from(format!("{sel}{inquiry}"));
		// Classic (DualShock 4, DualSense, most headsets) and BLE (Xbox Series pads, some
		// earbuds), each paired + unpaired.
		let selectors = [
			(BluetoothDevice::GetDeviceSelectorFromPairingState(true).map_err(e)?, false),
			(with_inquiry(BluetoothDevice::GetDeviceSelectorFromPairingState(false).map_err(e)?), false),
			(BluetoothLEDevice::GetDeviceSelectorFromPairingState(true).map_err(e)?, true),
			(with_inquiry(BluetoothLEDevice::GetDeviceSelectorFromPairingState(false).map_err(e)?), true),
		];
		let mut watchers = Vec::new();
		for (aqs, ble) in &selectors {
			let w = match watcher(aqs, *ble, &seen) {
				Ok(w) => w,
				Err(err) if aqs.to_string().ends_with(ISSUE_INQUIRY) => {
					// Older builds may reject the inquiry clause: plain selector then.
					let plain = aqs.to_string().trim_end_matches(ISSUE_INQUIRY).to_string();
					tracing::debug!(error = %err, "bluetooth: watcher without inquiry clause");
					match watcher(&HSTRING::from(plain), *ble, &seen) {
						Ok(w) => w,
						Err(err) => {
							tracing::warn!(error = %err, "bluetooth: watcher failed");
							continue;
						}
					}
				}
				Err(err) => {
					tracing::warn!(error = %err, "bluetooth: watcher failed");
					continue;
				}
			};
			if w.Start().is_ok() {
				watchers.push(w);
			}
		}
		if watchers.is_empty() {
			return Err("Bluetooth enumeration failed".into());
		}
		std::thread::sleep(std::time::Duration::from_secs(secs as u64));
		for w in &watchers {
			let _ = w.Stop();
		}
		let snapshot: Vec<(DeviceInformation, bool)> = seen.lock().unwrap().values().cloned().collect();
		// Dedup by address: prefer the paired entry, then the classic one.
		let mut by_addr: HashMap<String, (BtDevice, bool)> = HashMap::new();
		for (info, ble) in snapshot {
			let Some((addr, d)) = to_device(&info, ble) else { continue };
			match by_addr.get_mut(&addr) {
				Some((cur, cur_ble)) => {
					let better = (d.paired && !cur.paired) || (d.paired == cur.paired && *cur_ble && !ble);
					let (conn, rssi) = (cur.connected || d.connected, cur.rssi.or(d.rssi));
					let cur_kind = cur.kind.clone();
					if better {
						*cur = d;
						*cur_ble = ble;
					}
					cur.connected = conn;
					cur.rssi = cur.rssi.or(rssi);
					if cur.kind == KIND_OTHER {
						cur.kind = cur_kind;
					}
				}
				None => {
					by_addr.insert(addr, (d, ble));
				}
			}
		}
		// The association endpoints keep their last IsConnected / SignalStrength while the
		// radio is off (seen on a Snapdragon laptop): nothing is connected or in range then.
		let radio_on = status().powered;
		Ok(by_addr
			.into_values()
			.map(|(mut d, _)| {
				if !radio_on {
					d.connected = false;
					d.rssi = None;
				}
				d
			})
			.collect())
	}

	fn info_for(id: &str) -> Result<DeviceInformation, String> {
		DeviceInformation::CreateFromIdAsyncWithKindAndAdditionalProperties(
			&HSTRING::from(id),
			&props(&[P_PAIRED]),
			DeviceInformationKind::AssociationEndpoint,
		)
		.map_err(e)?
		.join()
		.map_err(e)
	}

	fn pair_ok(st: DevicePairingResultStatus) -> bool {
		st == DevicePairingResultStatus::Paired || st == DevicePairingResultStatus::AlreadyPaired
	}

	pub(super) fn pair(id: &str) -> Result<(), String> {
		let info = info_for(id)?;
		let pairing = info.Pairing().map_err(e)?;
		if pairing.IsPaired().unwrap_or(false) {
			return Ok(());
		}
		// Custom pairing: no Windows dialog, accept whatever ceremony the device asks for.
		let custom_status = (|| -> windows_core::Result<DevicePairingResultStatus> {
			let custom = pairing.Custom()?;
			let token = custom.PairingRequested(&TypedEventHandler::new(
				|_: Ref<DeviceInformationCustomPairing>, args: Ref<DevicePairingRequestedEventArgs>| {
					if let Some(a) = args.as_ref() {
						let kind = a.PairingKind()?;
						if kind == DevicePairingKinds::ProvidePin {
							a.AcceptWithPin(&HSTRING::from("0000"))?;
						} else {
							// ConfirmOnly (Just Works), DisplayPin, ConfirmPinMatch.
							a.Accept()?;
						}
					}
					Ok(())
				},
			))?;
			let kinds = DevicePairingKinds::ConfirmOnly
				| DevicePairingKinds::DisplayPin
				| DevicePairingKinds::ProvidePin
				| DevicePairingKinds::ConfirmPinMatch;
			let r = custom.PairAsync(kinds)?.join();
			let _ = custom.RemovePairingRequested(token);
			r?.Status()
		})();
		match custom_status {
			Ok(st) if pair_ok(st) => return Ok(()),
			Ok(st) => tracing::warn!(status = st.0, "bluetooth: custom pairing failed, trying basic"),
			Err(err) => tracing::warn!(error = %err, "bluetooth: custom pairing error, trying basic"),
		}
		let st = pairing.PairAsync().map_err(e)?.join().map_err(e)?.Status().map_err(e)?;
		if pair_ok(st) {
			Ok(())
		} else {
			Err(format!("pairing failed ({})", pair_status_text(st)))
		}
	}

	fn pair_status_text(st: DevicePairingResultStatus) -> String {
		match st {
			DevicePairingResultStatus::NotReadyToPair => "not ready to pair".into(),
			DevicePairingResultStatus::NotPaired => "not paired".into(),
			DevicePairingResultStatus::ConnectionRejected => "connection rejected".into(),
			DevicePairingResultStatus::TooManyConnections => "too many connections".into(),
			DevicePairingResultStatus::HardwareFailure => "hardware failure".into(),
			DevicePairingResultStatus::AuthenticationTimeout => "authentication timeout".into(),
			DevicePairingResultStatus::AuthenticationNotAllowed => "authentication not allowed".into(),
			DevicePairingResultStatus::AuthenticationFailure => "authentication failure".into(),
			DevicePairingResultStatus::NoSupportedProfiles => "no supported profiles".into(),
			DevicePairingResultStatus::ProtectionLevelCouldNotBeMet => "protection level could not be met".into(),
			DevicePairingResultStatus::AccessDenied => "access denied".into(),
			DevicePairingResultStatus::PairingCanceled => "canceled".into(),
			DevicePairingResultStatus::RejectedByHandler => "rejected".into(),
			DevicePairingResultStatus::RemoteDeviceHasAssociation => "device already has an association".into(),
			DevicePairingResultStatus::Failed => "failed".into(),
			other => format!("status {}", other.0),
		}
	}

	pub(super) fn forget(id: &str) -> Result<(), String> {
		let info = info_for(id)?;
		let st = info.Pairing().map_err(e)?.UnpairAsync().map_err(e)?.join().map_err(e)?.Status().map_err(e)?;
		if st == DeviceUnpairingResultStatus::Unpaired || st == DeviceUnpairingResultStatus::AlreadyUnpaired {
			Ok(())
		} else {
			Err(format!("unpair failed (status {})", st.0))
		}
	}

	pub(super) fn open_settings() -> Result<(), String> {
		let mut c = std::process::Command::new("cmd");
		c.args(["/C", "start", "", "ms-settings:bluetooth"]);
		crate::process::no_window(&mut c);
		spawn_detached(c).map_err(|e| e.to_string())
	}

	#[cfg(test)]
	mod tests {
		/// Real scan on this machine (prints only; never pairs or forgets).
		/// `cargo test -p pulsar-tauri --lib bt_pair -- --ignored --nocapture`
		#[test]
		#[ignore]
		fn real_scan_5s() {
			let st = super::status();
			println!("status: {st:?}");
			for r in super::bt_radios() {
				println!("  radio {:?} state {:?}", r.Name().map(|n| n.to_string()), r.State().map(|s| s.0));
			}
			let mut list = super::scan(5).expect("scan");
			crate::bt_pair::sort_devices(&mut list);
			println!("{} device(s):", list.len());
			for d in &list {
				println!("  {}", serde_json::to_string(d).unwrap());
			}
		}
	}
}

// ---------------------------------------------------------------- other targets

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod sys {
	use super::*;
	pub(super) fn status() -> BtStatus {
		BtStatus::default()
	}
	pub(super) fn scan(_: u8) -> Result<Vec<BtDevice>, String> {
		Err("Bluetooth pairing is not supported on this OS".into())
	}
	pub(super) fn pair(_: &str) -> Result<(), String> {
		Err("Bluetooth pairing is not supported on this OS".into())
	}
	pub(super) fn forget(_: &str) -> Result<(), String> {
		Err("Bluetooth pairing is not supported on this OS".into())
	}
	pub(super) fn power(_: bool) -> Result<(), String> {
		Err("Bluetooth power is not supported on this OS".into())
	}
	pub(super) fn open_settings() -> Result<(), String> {
		Err("no Bluetooth settings on this OS".into())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const BLUEZ_DEVICES: &str = "Device 4C:B9:9B:11:22:33 Wireless Controller\n\
		Device 70:BF:92:AA:BB:CC WH-1000XM4\n\
		Device 5A:01:02:03:04:05 5A-01-02-03-04-05\n\
		garbage line\n";

	const BLUEZ_INFO_PAD: &str = "Device 4C:B9:9B:11:22:33 (public)\n\
		\tName: Wireless Controller\n\
		\tAlias: Wireless Controller\n\
		\tClass: 0x00002508 (9480)\n\
		\tIcon: input-gaming\n\
		\tPaired: yes\n\
		\tBonded: yes\n\
		\tTrusted: yes\n\
		\tBlocked: no\n\
		\tConnected: no\n\
		\tLegacyPairing: no\n\
		\tUUID: Human Interface Device... (00001124-0000-1000-8000-00805f9b34fb)\n\
		\tRSSI: 0xffffffc4 (-60)\n";

	const BLUEZ_INFO_HEADSET: &str = "\x1b[0;94m[bluetooth]\x1b[0m# Device 70:BF:92:AA:BB:CC (public)\n\
		\tName: WH-1000XM4\n\
		\tAlias: WH-1000XM4\n\
		\tClass: 0x240404\n\
		\tIcon: audio-headset\n\
		\tPaired: no\n\
		\tConnected: no\n\
		\tRSSI: -71\n";

	const BLUEZ_INFO_NAMELESS: &str = "Device 5A:01:02:03:04:05 (random)\n\
		\tAlias: 5A-01-02-03-04-05\n\
		\tPaired: no\n\
		\tConnected: no\n\
		\tRSSI: -90\n";

	const BLUEZ_INFO_XBOX_BLE: &str = "Device 98:7A:14:00:00:01 (public)\n\
		\tName: Xbox Wireless Controller\n\
		\tAlias: Xbox Wireless Controller\n\
		\tAppearance: 0x03c4\n\
		\tIcon: input-gaming\n\
		\tPaired: yes\n\
		\tConnected: yes\n";

	#[test]
	fn cod_kinds() {
		assert_eq!(kind_from_cod(0x002508), Some(KIND_PAD)); // DS4 / DualSense: peripheral gamepad
		assert_eq!(kind_from_cod(0x002504), Some(KIND_PAD)); // joystick
		assert_eq!(kind_from_cod(0x002540), Some(KIND_INPUT)); // keyboard
		assert_eq!(kind_from_cod(0x002580), Some(KIND_INPUT)); // mouse
		assert_eq!(kind_from_cod(0x240404), Some(KIND_AUDIO)); // headset
		assert_eq!(kind_from_cod(0x5a020c), Some(KIND_OTHER)); // phone
		assert_eq!(kind_from_cod(0x001f00), None);
	}

	#[test]
	fn appearance_kinds() {
		assert_eq!(kind_from_appearance(0x03C4), Some(KIND_PAD));
		assert_eq!(kind_from_appearance(0x03C1), Some(KIND_INPUT)); // keyboard
		assert_eq!(kind_from_appearance(0x0941), Some(KIND_AUDIO)); // earbud
		assert_eq!(kind_from_appearance(0x0841), Some(KIND_AUDIO)); // audio sink
		assert_eq!(kind_from_appearance(0x0040), Some(KIND_OTHER)); // phone
		assert_eq!(kind_from_appearance(0), None);
	}

	#[test]
	fn classify_combines() {
		assert_eq!(classify(None, None, None, "DualSense Wireless Controller"), KIND_PAD);
		assert_eq!(classify(Some(0x002580), None, None, "8BitDo Pro 2"), KIND_PAD);
		assert_eq!(classify(Some(0x240404), None, None, "Xbox headset"), KIND_AUDIO);
		assert_eq!(classify(None, None, Some("input-keyboard"), "K380"), KIND_INPUT);
		assert_eq!(classify(None, None, None, "Living room TV"), KIND_OTHER);
	}

	#[test]
	fn bluez_devices_list() {
		let v = parse_bluez_devices(BLUEZ_DEVICES);
		assert_eq!(v.len(), 3);
		assert_eq!(v[0], ("4C:B9:9B:11:22:33".to_string(), "Wireless Controller".to_string()));
		assert_eq!(v[1].1, "WH-1000XM4");
	}

	#[test]
	fn bluez_info_pad() {
		let d = parse_bluez_info("4C:B9:9B:11:22:33", BLUEZ_INFO_PAD).unwrap();
		assert_eq!(
			d,
			BtDevice {
				id: "4C:B9:9B:11:22:33".into(),
				name: "Wireless Controller".into(),
				kind: KIND_PAD.into(),
				paired: true,
				connected: false,
				rssi: Some(-60),
			}
		);
	}

	#[test]
	fn bluez_info_headset_with_ansi() {
		let d = parse_bluez_info("70:bf:92:aa:bb:cc", BLUEZ_INFO_HEADSET).unwrap();
		assert_eq!(d.id, "70:BF:92:AA:BB:CC");
		assert_eq!(d.kind, KIND_AUDIO);
		assert!(!d.paired);
		assert_eq!(d.rssi, Some(-71));
	}

	#[test]
	fn bluez_info_skips_nameless_and_unknown() {
		assert!(parse_bluez_info("5A:01:02:03:04:05", BLUEZ_INFO_NAMELESS).is_none());
		assert!(parse_bluez_info("11:22:33:44:55:66", "Device 11:22:33:44:55:66 not available\n").is_none());
	}

	#[test]
	fn bluez_info_ble_pad() {
		let d = parse_bluez_info("98:7A:14:00:00:01", BLUEZ_INFO_XBOX_BLE).unwrap();
		assert_eq!(d.kind, KIND_PAD);
		assert!(d.paired && d.connected);
		assert_eq!(d.rssi, None);
	}

	#[test]
	fn bluez_show_and_failure() {
		let show = "Controller 00:1A:7D:DA:71:13 (public)\n\tName: box\n\tPowered: yes\n\tDiscoverable: no\n";
		assert_eq!(parse_bluez_show(show), (true, true));
		assert_eq!(parse_bluez_show("Controller 00:1A:7D:DA:71:13 (public)\n\tPowered: no\n"), (true, false));
		assert_eq!(parse_bluez_show("No default controller available\n"), (false, false));
		let out = "Attempting to pair with 4C:B9:9B:11:22:33\nFailed to pair: org.bluez.Error.AuthenticationFailed\n";
		assert_eq!(bluez_failure(out).as_deref(), Some("Failed to pair: org.bluez.Error.AuthenticationFailed"));
		assert_eq!(bluez_failure("Attempting to pair\nPairing successful\n"), None);
	}

	#[test]
	fn blueutil_json() {
		let paired = r#"[{"address":"4c-b9-9b-11-22-33","recentAccessDate":"2026-12-01T10:00:00+03:00","paired":true,"favourite":false,"connected":true,"name":"DualSense Wireless Controller","slave":false},
			{"address":"aa-bb-cc-dd-ee-ff","paired":true,"connected":false,"name":""}]"#;
		let inquiry = r#"[{"address":"70-BF-92-AA-BB-CC","paired":false,"connected":false,"name":"WH-1000XM4","RSSI":-58},
			{"address":"4c-b9-9b-11-22-33","paired":true,"connected":true,"name":"DualSense Wireless Controller","RSSI":-40}]"#;
		let mut list = parse_blueutil_json(paired);
		assert_eq!(list.len(), 1);
		assert_eq!(list[0].kind, KIND_PAD);
		assert!(list[0].connected);
		merge_devices(&mut list, parse_blueutil_json(inquiry));
		assert_eq!(list.len(), 2);
		assert_eq!(list[0].rssi, Some(-40));
		assert_eq!(list[1].id, "70-bf-92-aa-bb-cc");
		assert_eq!(list[1].kind, KIND_AUDIO);
		assert!(parse_blueutil_json("not json").is_empty());
	}

	#[test]
	fn mac_check_and_sort() {
		assert!(is_mac("4C:B9:9B:11:22:33"));
		assert!(is_mac("4c-b9-9b-11-22-33"));
		assert!(!is_mac("4C:B9:9B:11:22"));
		assert!(!is_mac("--pair"));
		let d = |name: &str, kind: &str, paired: bool, rssi: Option<i16>| BtDevice {
			id: name.into(),
			name: name.into(),
			kind: kind.into(),
			paired,
			connected: false,
			rssi,
		};
		let mut v = vec![
			d("tv", KIND_OTHER, false, Some(-40)),
			d("buds", KIND_AUDIO, false, Some(-50)),
			d("pad", KIND_PAD, false, Some(-80)),
			d("old pad", KIND_PAD, true, None),
		];
		sort_devices(&mut v);
		let names: Vec<_> = v.iter().map(|d| d.name.as_str()).collect();
		assert_eq!(names, ["old pad", "pad", "buds", "tv"]);
	}

	#[test]
	fn serializes_snake_case() {
		let s = serde_json::to_string(&BtStatus { available: true, powered: false, supported: true }).unwrap();
		assert_eq!(s, r#"{"available":true,"powered":false,"supported":true}"#);
	}
}
