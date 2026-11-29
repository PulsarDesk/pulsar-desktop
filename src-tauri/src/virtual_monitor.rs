//! A virtual monitor of an exact size for screen adaptation (Windows): when a client asks the host to adapt to a
//! pane shape no real monitor mode has (a split screen's 960x1080 half), and the host allows it (Settings ›
//! Display › "Virtual monitor for screen adaptation"), the stream moves to a virtual monitor of exactly that size
//! made by the open-source Virtual Display Driver (VirtualDrivers/Virtual-Display-Driver, MIT, signed by the
//! SignPath Foundation; installed separately, e.g. by the Pulsar Seat installer or `winget install
//! VirtualDrivers.Virtual-Display-Driver`).
//!
//! The driver is driven as its own control app does: its settings file (`vdd_settings.xml`, the folder in
//! `HKLM\SOFTWARE\MikeTheTech\VirtualDisplayDriver\VDDPATH` or `C:\VirtualDisplayDriver`) lists the modes its
//! monitors offer, and its named pipe `\\.\pipe\MTTVirtualDisplayPipe` takes UTF-16 commands: `SETDISPLAYCOUNT n`
//! writes the monitor count and reloads the adapter (the new mode list with it), `PING` answers `PONG`.
//!
//! While the session lasts the virtual monitor is the PRIMARY display at the pane's size (the taskbar and new
//! windows go there, so the stream shows the desktop, not an empty extension); the session's end restores the
//! monitor count and the old layout. Other platforms: no such driver is used (Linux xrandr / macOS modes only).
#![cfg(windows)]

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const PIPE: &str = r"\\.\pipe\MTTVirtualDisplayPipe";

/// The driver's settings file.
fn settings_path() -> PathBuf {
	use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
	let key: Vec<u16> = "SOFTWARE\\MikeTheTech\\VirtualDisplayDriver\0".encode_utf16().collect();
	let value: Vec<u16> = "VDDPATH\0".encode_utf16().collect();
	let mut buf = [0u16; 260];
	let mut len = (buf.len() * 2) as u32;
	// SAFETY: the buffers outlive the call; `len` is its size in bytes.
	let rc = unsafe {
		RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len)
	};
	let dir = if rc == 0 {
		let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
		PathBuf::from(String::from_utf16_lossy(&buf[..n]))
	} else {
		PathBuf::from(r"C:\VirtualDisplayDriver")
	};
	dir.join("vdd_settings.xml")
}

/// One command to the driver's pipe; its answer (empty when it sends none).
fn command(cmd: &str) -> std::io::Result<String> {
	let mut pipe = std::fs::OpenOptions::new().read(true).write(true).open(PIPE)?;
	let bytes: Vec<u8> = cmd.encode_utf16().chain(std::iter::once(0)).flat_map(|u| u.to_le_bytes()).collect();
	pipe.write_all(&bytes)?;
	if cmd != "PING" {
		return Ok(String::new());
	}
	let mut out = vec![0u8; 512];
	let n = pipe.read(&mut out).unwrap_or(0);
	Ok(String::from_utf8_lossy(&out[..n]).trim_matches(char::from(0)).to_string())
}

/// The driver is installed and running (its pipe answers).
pub fn available() -> bool {
	command("PING").is_ok()
}

/// `<count>` of the settings file's `<monitors>`.
pub(crate) fn monitor_count(xml: &str) -> Option<u32> {
	let m = &xml[xml.find("<monitors>")?..];
	let c = &m[m.find("<count>")? + 7..];
	c[..c.find("</count>")?].trim().parse().ok()
}

/// The settings file with `w`x`h` at `hz` in its resolution list (unchanged when it is there already).
pub(crate) fn with_resolution(xml: &str, w: u32, h: u32, hz: u32) -> Option<String> {
	let entry = format!("<width>{w}</width>\n\t\t\t<height>{h}</height>\n\t\t\t<refresh_rate>{hz}</refresh_rate>");
	// Already listed (any refresh rate written the same way).
	let compact: String = xml.chars().filter(|c| !c.is_whitespace()).collect();
	if compact.contains(&format!("<width>{w}</width><height>{h}</height><refresh_rate>{hz}</refresh_rate>")) {
		return Some(xml.to_string());
	}
	let at = xml.find("</resolutions>")?;
	let mut out = String::with_capacity(xml.len() + 128);
	out.push_str(&xml[..at]);
	out.push_str(&format!("\t<resolution>\n\t\t\t{entry}\n\t\t</resolution>\n\t"));
	out.push_str(&xml[at..]);
	Some(out)
}

/// A virtual monitor this session made: its output, and what to give back.
pub struct VirtualMonitor {
	/// Its index in `pulsar_capture::list_displays()` (the capture's output index).
	pub display_idx: u32,
	pub size: (u32, u32),
	/// The monitor count before (written back at the end).
	count_before: u32,
	layout: Option<crate::display_mode::Layout>,
}

/// A virtual monitor of `w`x`h` at `hz`, made the primary display. `None` (logged) when the driver is missing,
/// its settings cannot be written (the host runs without the rights for its folder), or no new monitor appears.
pub fn open(w: u32, h: u32, hz: u32) -> Option<VirtualMonitor> {
	if !available() {
		tracing::info!("virtual-monitor: the Virtual Display Driver is not installed (its pipe does not answer)");
		return None;
	}
	let path = settings_path();
	let xml = match std::fs::read_to_string(&path) {
		Ok(x) => x,
		Err(e) => {
			tracing::warn!(path = %path.display(), %e, "virtual-monitor: cannot read the driver's settings");
			return None;
		}
	};
	let count_before = monitor_count(&xml).unwrap_or(1);
	let updated = with_resolution(&xml, w, h, hz)?;
	if updated != xml {
		if let Err(e) = std::fs::write(&path, &updated) {
			tracing::warn!(path = %path.display(), %e, "virtual-monitor: cannot add the mode to the driver's settings");
			return None;
		}
	}
	let before: Vec<String> = pulsar_capture::list_displays().into_iter().map(|d| d.1).collect();
	// One more monitor; the driver reloads and reads the new mode list.
	if let Err(e) = command(&format!("SETDISPLAYCOUNT {}", count_before + 1)) {
		tracing::warn!(%e, "virtual-monitor: SETDISPLAYCOUNT failed");
		return None;
	}
	// The new output (a name that was not there).
	let deadline = Instant::now() + Duration::from_secs(6);
	let found = loop {
		if let Some(d) = pulsar_capture::list_displays().into_iter().find(|d| !before.contains(&d.1)) {
			break Some(d);
		}
		if Instant::now() > deadline {
			break None;
		}
		std::thread::sleep(Duration::from_millis(200));
	};
	let Some(d) = found else {
		tracing::warn!("virtual-monitor: no new monitor appeared; count back to {count_before}");
		let _ = command(&format!("SETDISPLAYCOUNT {count_before}"));
		return None;
	};
	let layout = crate::display_mode::make_primary_at(&d.1, w, h);
	// The primary switch renumbers nothing in DXGI's list, but look again by name to be sure.
	let display_idx = pulsar_capture::list_displays().iter().position(|x| x.1 == d.1).unwrap_or(d.0 as usize) as u32;
	tracing::info!(name = %d.1, display_idx, w, h, hz, primary = layout.is_some(), "virtual-monitor: on for this session");
	Some(VirtualMonitor { display_idx, size: (w, h), count_before, layout })
}

/// The session ends (or no longer needs it): the old layout back, the monitor count back.
pub fn close(vm: VirtualMonitor) {
	if let Some(layout) = vm.layout {
		crate::display_mode::restore_layout(layout);
	}
	match command(&format!("SETDISPLAYCOUNT {}", vm.count_before)) {
		Ok(_) => tracing::info!(count = vm.count_before, "virtual-monitor: off"),
		Err(e) => tracing::warn!(%e, "virtual-monitor: could not set the monitor count back"),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const XML: &str = "<?xml version='1.0' encoding='utf-8'?>\n<vdd_settings>\n\t<monitors>\n\t\t<count>1</count>\n\t</monitors>\n\t<resolutions>\n\t\t<resolution>\n\t\t\t<width>1920</width>\n\t\t\t<height>1080</height>\n\t\t\t<refresh_rate>60</refresh_rate>\n\t\t</resolution>\n\t</resolutions>\n</vdd_settings>\n";

	#[test]
	fn reads_the_monitor_count() {
		assert_eq!(monitor_count(XML), Some(1));
		assert_eq!(monitor_count("<vdd_settings/>"), None);
	}

	#[test]
	fn adds_a_resolution_once() {
		let once = with_resolution(XML, 960, 1080, 120).unwrap();
		assert!(once.contains("<width>960</width>"));
		assert_eq!(monitor_count(&once), Some(1));
		let twice = with_resolution(&once, 960, 1080, 120).unwrap();
		assert_eq!(once, twice, "already listed: unchanged");
		// The listed 1920x1080 at 60 is found too.
		assert_eq!(with_resolution(XML, 1920, 1080, 60).unwrap(), XML);
		assert!(with_resolution("<vdd_settings/>", 960, 1080, 60).is_none());
	}
}
