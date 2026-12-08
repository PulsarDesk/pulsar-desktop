//! This device's own battery (a laptop, a handheld PC) for the couch interface's top bar,
//! next to the clock. `None` on a machine without one (a desktop PC, an Orange Pi).
//!
//! - Windows: `GetSystemPowerStatus`.
//! - Linux: `/sys/class/power_supply/*` entries of `type` Battery (`capacity`, `status`).
//! - macOS: `pmset -g batt` (no extra crates; polled about once a minute).

#[derive(serde::Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
	/// Charge, 0-100.
	pub percent: u8,
	/// On mains power (charging or full).
	pub charging: bool,
}

#[tauri::command]
pub(crate) fn system_battery() -> Option<Battery> {
	read()
}

#[cfg(windows)]
fn read() -> Option<Battery> {
	use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
	let mut s: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
	// SAFETY: plain Win32 call filling a caller-owned struct.
	if unsafe { GetSystemPowerStatus(&mut s) } == 0 {
		return None;
	}
	// BatteryFlag 128 = no system battery, 255 = unknown; BatteryLifePercent 255 = unknown.
	if s.BatteryFlag & 128 != 0 || s.BatteryFlag == 255 || s.BatteryLifePercent > 100 {
		return None;
	}
	Some(Battery { percent: s.BatteryLifePercent, charging: s.ACLineStatus == 1 })
}

#[cfg(target_os = "linux")]
fn read() -> Option<Battery> {
	let dir = std::fs::read_dir("/sys/class/power_supply").ok()?;
	let mut ac = false;
	let mut best: Option<Battery> = None;
	for e in dir.flatten() {
		let p = e.path();
		let get = |f: &str| std::fs::read_to_string(p.join(f)).map(|s| s.trim().to_string()).unwrap_or_default();
		match get("type").as_str() {
			"Mains" | "USB" => ac |= get("online") == "1",
			// `scope` Device = a mouse / pad battery reported here too: not this machine's.
			"Battery" if get("scope") != "Device" => {
				let Ok(pct) = get("capacity").parse::<u8>() else { continue };
				let status = get("status");
				let b = Battery { percent: pct.min(100), charging: status == "Charging" || status == "Full" };
				best = Some(best.map_or(b, |o| if b.percent < o.percent { b } else { o }));
			}
			_ => {}
		}
	}
	best.map(|b| Battery { charging: b.charging || ac, ..b })
}

#[cfg(target_os = "macos")]
fn read() -> Option<Battery> {
	let out = std::process::Command::new("/usr/bin/pmset").args(["-g", "batt"]).output().ok()?;
	parse_pmset(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn read() -> Option<Battery> {
	None
}

/// `pmset -g batt`: "Now drawing from 'AC Power'" then " -InternalBattery-0 (id=…)\t85%;
/// charging; …". No InternalBattery line = no battery.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_pmset(s: &str) -> Option<Battery> {
	let line = s.lines().find(|l| l.contains("InternalBattery"))?;
	let pct = line.split('\t').nth(1)?.split('%').next()?.trim().parse::<u8>().ok()?;
	let ac = s.contains("'AC Power'");
	Some(Battery { percent: pct.min(100), charging: ac })
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn pmset_battery() {
		let s = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=4653155)\t85%; discharging; 4:12 remaining present: true\n";
		assert_eq!(parse_pmset(s), Some(Battery { percent: 85, charging: false }));
		let s = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t100%; charged; 0:00 remaining present: true\n";
		assert_eq!(parse_pmset(s), Some(Battery { percent: 100, charging: true }));
	}

	#[test]
	fn pmset_desktop_mac() {
		assert_eq!(parse_pmset("Now drawing from 'AC Power'\n"), None);
	}

	#[test]
	fn reads_without_panicking() {
		let _ = read();
	}
}
