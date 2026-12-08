//! Quick settings (couch / game mode): control THIS machine's display from a gamepad panel —
//! brightness, resolution + refresh rate, HDR.
//!
//! Which display: on Windows the monitor the Pulsar window is on (`MonitorFromWindow`, the
//! primary when the window can't be resolved); on Linux and macOS the primary display (X11
//! `xrandr` primary output, KDE priority 1, GNOME primary logical monitor, wlroots the first
//! enabled output, macOS the main display).
//!
//! Per OS:
//! * **Windows** — modes: `EnumDisplaySettingsW` (current orientation and colour depth), set
//!   with `ChangeDisplaySettingsExW(CDS_UPDATEREGISTRY)` like the Settings app. HDR:
//!   `DisplayConfigGetDeviceInfo` advanced-colour info (the Windows 11 24H2 `_2` variant first,
//!   which tells HDR apart from ACM wide colour on SDR panels) and `DisplayConfigSetDeviceInfo`
//!   (`SET_HDR_STATE`, else `SET_ADVANCED_COLOR_STATE`). Brightness: WMI
//!   `WmiMonitorBrightness` (through PowerShell CIM, off the UI thread) for built-in panels,
//!   DDC/CI (`dxva2`) for external monitors.
//! * **Linux** — modes through the same tools as screen adaptation (`display_mode::linux`):
//!   X11 `xrandr`, KDE `kscreen-doctor`, GNOME Mutter D-Bus, wlroots `wlr-randr`. GNOME applies
//!   with Mutter's "temporary" method (the shared helper's; the change lasts until logout and
//!   GNOME shows no confirmation dialog), wlroots/X11 changes last for the session (they have
//!   no saved config of their own), KDE saves it. HDR: KDE `kscreen-doctor output.X.hdr.*`
//!   only. Brightness: `/sys/class/backlight` for a built-in panel (`brightnessctl` to write,
//!   else a direct write), `ddcutil` (VCP 0x10) for an external monitor.
//! * **macOS** — modes: CoreGraphics, sizes in points (what System Settings shows; the HiDPI
//!   variant of a size), applied `kCGConfigurePermanently`. Brightness: the third-party
//!   `brightness` CLI when installed (no private frameworks), else `None`. HDR: `None`.
//!
//! Modes are listed largest first (width, height, refresh rate descending), each
//! width × height × Hz once, without modes smaller than 1280 × 720 (either orientation).
//!
//! Tested: Windows state read (ARM64 laptop). Untested: every write path, Linux and macOS on
//! hardware (Linux type-checked on WSL, macOS not compiled).

use serde::{Deserialize, Serialize};

/// One display mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Mode {
	pub width: u32,
	pub height: u32,
	pub hz: u32,
}

/// What the quick-settings panel shows for this machine's display.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DisplayState {
	/// 0–100; `None` = the brightness can't be controlled here.
	pub brightness: Option<u8>,
	pub modes: Vec<Mode>,
	pub current: Option<Mode>,
	/// `None` = no HDR switch for this display on this OS.
	pub hdr: Option<bool>,
	pub name: String,
	/// Display scaling in percent (`None` = not adjustable here) and the offered steps.
	pub scale: Option<u32>,
	pub scales: Vec<u32>,
	/// Variable refresh rate on / off; `None` = the display can't, or no switch on this OS.
	pub vrr: Option<bool>,
}

/// Small modes are useless on a TV / monitor panel: drop anything under 1280 × 720 (a
/// portrait display's 720 × 1280 counts as big enough).
fn big_enough(m: &Mode) -> bool {
	m.width.max(m.height) >= 1280 && m.width.min(m.height) >= 720
}

/// Filter, sort (largest first) and dedupe a raw mode list.
pub(crate) fn tidy_modes(mut v: Vec<Mode>) -> Vec<Mode> {
	v.retain(big_enough);
	v.sort_unstable_by(|a, b| b.cmp(a));
	v.dedup();
	v
}

/// `cur` in a `min..=max` range as a 0–100 percentage.
pub(crate) fn pct_of(min: u32, cur: u32, max: u32) -> u8 {
	if max <= min {
		return 0;
	}
	let c = cur.clamp(min, max) - min;
	((c as u64 * 100 + (max - min) as u64 / 2) / (max - min) as u64) as u8
}

/// A 0–100 percentage as a raw value in `min..=max`.
pub(crate) fn raw_of(min: u32, max: u32, pct: u8) -> u32 {
	if max <= min {
		return min;
	}
	min + (((max - min) as u64 * pct.min(100) as u64 + 50) / 100) as u32
}

/// Whether a monitor's EDID says it can run a variable refresh rate (VRR / Adaptive-Sync /
/// FreeSync / HDMI VRR): an AMD FreeSync or HDMI Forum VRR block in a CTA-861 extension, a
/// DisplayID Adaptive-Sync block, or (EDID 1.4) "continuous frequency" with a refresh range of
/// 20 Hz or more — how VRR laptop panels say it.
pub(crate) fn edid_vrr(edid: &[u8]) -> bool {
	if edid.len() < 128 {
		return false;
	}
	// Base block: EDID 1.4 feature byte bit 0 + the range-limits descriptor (tag 0xFD).
	if edid[0x12] == 1 && edid[0x13] >= 4 && edid[0x18] & 1 != 0 {
		for d in (0x36..0x7E).step_by(18) {
			let b = &edid[d..d + 18];
			if b[0] == 0 && b[1] == 0 && b[3] == 0xFD {
				// Byte 4 bits 0/1 add 255 to the min / max vertical rate.
				let min = b[5] as u32 + if b[4] & 1 != 0 { 255 } else { 0 };
				let max = b[6] as u32 + if b[4] & 2 != 0 { 255 } else { 0 };
				if max >= min + 20 {
					return true;
				}
			}
		}
	}
	for ext in edid[128..].chunks_exact(128) {
		match ext[0] {
			// CTA-861: data blocks from byte 4 up to the detailed timings (byte 2).
			0x02 => {
				let end = (ext[2] as usize).clamp(4, 127);
				let mut i = 4;
				while i < end {
					let tag = ext[i] >> 5;
					let len = (ext[i] & 0x1F) as usize;
					let body = &ext[(i + 1).min(127)..(i + 1 + len).min(127)];
					if tag == 3 && body.len() >= 3 {
						let oui = u32::from(body[0]) | u32::from(body[1]) << 8 | u32::from(body[2]) << 16;
						// AMD FreeSync.
						if oui == 0x00_001A {
							return true;
						}
						// HDMI Forum: VRRmax = byte 9 + bits 7:6 of byte 8 (body offsets 8 / 9).
						if oui == 0xC4_5DD8 && body.len() >= 10 {
							let max = u32::from(body[9]) | u32::from(body[8] >> 6) << 8;
							if max > 0 {
								return true;
							}
						}
					}
					i += 1 + len;
				}
			}
			// DisplayID: data blocks after the 5-byte section header; tag 0x2B = Adaptive-Sync.
			0x70 => {
				let mut i = 5;
				while i + 3 <= 127 {
					let (tag, len) = (ext[i], ext[i + 2] as usize);
					if tag == 0 {
						break;
					}
					if tag == 0x2B {
						return true;
					}
					i += 3 + len;
				}
			}
			_ => {}
		}
	}
	false
}

/// The Windows "Variable refresh rate" switch inside `DirectXUserGlobalSettings`
/// (`Key=Value;` pairs): its state, and the string with it set to `on`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn dx_vrr(settings: &str) -> bool {
	settings.split(';').any(|kv| kv.trim() == "VRROptimizeEnable=1")
}
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn dx_vrr_set(settings: &str, on: bool) -> String {
	let mut out: String = settings
		.split(';')
		.filter(|kv| !kv.trim().is_empty() && !kv.trim().starts_with("VRROptimizeEnable="))
		.map(|kv| format!("{};", kv.trim()))
		.collect();
	out.push_str(if on { "VRROptimizeEnable=1;" } else { "VRROptimizeEnable=0;" });
	out
}

/// Windows display scaling steps (`DisplayConfig` DPI scale is an index into these).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WIN_SCALES: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// The scales offered on KDE Plasma (percent).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const KDE_SCALES: [u32; 10] = [50, 75, 80, 100, 125, 150, 175, 200, 250, 300];

/// `kscreen-doctor -j`: output `name`'s scale (percent), and its VRR policy as on/off when the
/// output can do VRR (KScreen `Capability::Vrr` = 0x2; policy 0 = never).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn kde_scale_vrr(json: &str, name: &str) -> (Option<u32>, Option<bool>) {
	let Some(o) = serde_json::from_str::<serde_json::Value>(json).ok().and_then(|v| {
		v.get("outputs")?.as_array()?.iter().find(|o| o.get("name").and_then(|n| n.as_str()) == Some(name)).cloned()
	}) else {
		return (None, None);
	};
	let scale = o.get("scale").and_then(|s| s.as_f64()).map(|s| (s * 100.0).round() as u32);
	let vrr = match o.get("capabilities").and_then(|c| c.as_u64()) {
		Some(c) if c & 0x2 != 0 => o.get("vrrPolicy").and_then(|p| p.as_u64()).map(|p| p != 0),
		_ => None,
	};
	(scale, vrr)
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

/// The window's native handle (Windows `HWND` as an integer, 0 elsewhere / unknown).
fn window_handle(window: &tauri::WebviewWindow) -> isize {
	#[cfg(windows)]
	{
		window.hwnd().map(|h| h.0 as isize).unwrap_or(0)
	}
	#[cfg(not(windows))]
	{
		let _ = window;
		0
	}
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
	tokio::task::spawn_blocking(f).await.map_err(|e| format!("display task failed: {e}"))?
}

/// The display's brightness, modes, current mode, HDR state and name.
#[tauri::command]
pub async fn qs_display_state(window: tauri::WebviewWindow) -> DisplayState {
	let hwnd = window_handle(&window);
	blocking(move || Ok(imp::state(hwnd))).await.unwrap_or_else(|e| {
		tracing::warn!("qs_display_state: {e}");
		DisplayState::default()
	})
}

/// Set the display's brightness (0–100).
#[tauri::command]
pub async fn qs_set_brightness(window: tauri::WebviewWindow, pct: u8) -> Result<(), String> {
	let hwnd = window_handle(&window);
	blocking(move || imp::set_brightness(hwnd, pct.min(100))).await
}

/// Switch the display to `width` × `height` @ `hz` (a normal, persistent mode change).
#[tauri::command]
pub async fn qs_set_mode(window: tauri::WebviewWindow, width: u32, height: u32, hz: u32) -> Result<(), String> {
	let hwnd = window_handle(&window);
	let r = blocking(move || imp::set_mode(hwnd, Mode { width, height, hz })).await;
	match &r {
		Ok(()) => tracing::info!(width, height, hz, "quick settings: display mode changed"),
		Err(e) => tracing::warn!(width, height, hz, "quick settings: display mode change failed: {e}"),
	}
	r
}

/// Turn HDR on / off for the display.
#[tauri::command]
pub async fn qs_set_hdr(window: tauri::WebviewWindow, on: bool) -> Result<(), String> {
	let hwnd = window_handle(&window);
	let r = blocking(move || imp::set_hdr(hwnd, on)).await;
	if let Err(e) = &r {
		tracing::warn!(on, "quick settings: HDR switch failed: {e}");
	}
	r
}

/// Set the display scaling (percent, one of `DisplayState::scales`).
#[tauri::command]
pub async fn qs_set_scale(window: tauri::WebviewWindow, pct: u32) -> Result<(), String> {
	let hwnd = window_handle(&window);
	let r = blocking(move || imp::set_scale(hwnd, pct)).await;
	match &r {
		Ok(()) => tracing::info!(pct, "quick settings: display scale changed"),
		Err(e) => tracing::warn!(pct, "quick settings: display scale change failed: {e}"),
	}
	r
}

/// Turn variable refresh rate on / off.
#[tauri::command]
pub async fn qs_set_vrr(window: tauri::WebviewWindow, on: bool) -> Result<(), String> {
	let hwnd = window_handle(&window);
	let r = blocking(move || imp::set_vrr(hwnd, on)).await;
	if let Err(e) = &r {
		tracing::warn!(on, "quick settings: VRR switch failed: {e}");
	}
	r
}

// ---------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------

/// Advanced-colour bits (`DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2`, Windows 11 24H2+):
/// HDR switch state when the display supports HDR (bit 4), from "HDR user enabled" (bit 5).
#[cfg_attr(not(windows), allow(dead_code))]
fn hdr_from_info2(value: u32) -> Option<bool> {
	(value & (1 << 4) != 0).then_some(value & (1 << 5) != 0)
}

/// Advanced-colour bits (`DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO`, older Windows): supported
/// (bit 0) and not "wide colour enforced" (bit 2, ACM on an SDR panel — not an HDR switch),
/// enabled = bit 1.
#[cfg_attr(not(windows), allow(dead_code))]
fn hdr_from_info(value: u32) -> Option<bool> {
	(value & 1 != 0 && value & (1 << 2) == 0).then_some(value & (1 << 1) != 0)
}

#[cfg(windows)]
mod imp {
	use super::{pct_of, raw_of, tidy_modes, DisplayState, Mode};
	use windows_sys::Win32::Devices::Display::{
		DestroyPhysicalMonitors, DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes,
		GetMonitorBrightness, GetNumberOfPhysicalMonitorsFromHMONITOR, GetPhysicalMonitorsFromHMONITOR,
		QueryDisplayConfig, SetMonitorBrightness, DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
		DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
		DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE, DISPLAYCONFIG_MODE_INFO,
		DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, PHYSICAL_MONITOR,
		QDC_ONLY_ACTIVE_PATHS,
	};
	use windows_sys::Win32::Foundation::{HWND, LUID, POINT};
	use windows_sys::Win32::Graphics::Gdi::{
		ChangeDisplaySettingsExW, EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow,
		CDS_TEST, CDS_UPDATEREGISTRY, DEVMODEW, DISP_CHANGE_RESTART, DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL,
		DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, HMONITOR, MONITORINFOEXW,
		MONITOR_DEFAULTTOPRIMARY,
	};

	/// `DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2` / `_SET_HDR_STATE` (Windows 11 24H2;
	/// not in windows-sys 0.61).
	const GET_ADVANCED_COLOR_INFO_2: i32 = 15;
	const SET_HDR_STATE: i32 = 16;
	/// `DISPLAYCONFIG_OUTPUT_TECHNOLOGY_*` of a built-in panel: LVDS, DisplayPort embedded, UDI
	/// embedded, internal.
	const BUILTIN_TECH: [i32; 4] = [6, 11, 13, i32::MIN /* 0x80000000 */];

	/// `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO[_2]` (the `_2` variant only adds the last field).
	#[repr(C)]
	struct ColorInfo {
		header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
		value: u32,
		color_encoding: i32,
		bits_per_color_channel: u32,
		active_color_mode: i32,
	}

	/// `DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE` / `DISPLAYCONFIG_SET_HDR_STATE` (same layout).
	#[repr(C)]
	struct SetState {
		header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
		value: u32,
	}

	/// The target display: its monitor handle and GDI name (`\\.\DISPLAYn`, NUL-terminated).
	struct Target {
		hmon: HMONITOR,
		device: Vec<u16>,
	}

	fn target(hwnd: isize) -> Option<Target> {
		unsafe {
			let hmon = if hwnd != 0 {
				MonitorFromWindow(hwnd as HWND, MONITOR_DEFAULTTOPRIMARY)
			} else {
				MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
			};
			if hmon.is_null() {
				return None;
			}
			let mut mi: MONITORINFOEXW = std::mem::zeroed();
			mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
			if GetMonitorInfoW(hmon, &mut mi as *mut MONITORINFOEXW as *mut _) == 0 {
				return None;
			}
			let device: Vec<u16> = mi.szDevice.iter().copied().take_while(|c| *c != 0).chain(std::iter::once(0)).collect();
			Some(Target { hmon, device })
		}
	}

	fn trim(w: &[u16]) -> Vec<u16> {
		w.iter().copied().take_while(|c| *c != 0).collect()
	}

	/// The active display path of a GDI device: its target (adapter, id), whether it is a
	/// built-in panel, and the monitor's friendly name.
	struct Path {
		adapter: LUID,
		id: u32,
		src_adapter: LUID,
		src_id: u32,
		builtin: bool,
		friendly: String,
		/// The monitor's device path (`\\?\DISPLAY#…`), for its EDID.
		device_path: String,
	}

	fn path(device: &[u16]) -> Option<Path> {
		let want = trim(device);
		unsafe {
			let (mut np, mut nm) = (0u32, 0u32);
			if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != 0 {
				return None;
			}
			let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = (0..np).map(|_| std::mem::zeroed()).collect();
			let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = (0..nm).map(|_| std::mem::zeroed()).collect();
			if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), std::ptr::null_mut()) != 0 {
				return None;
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
				let mut tn: DISPLAYCONFIG_TARGET_DEVICE_NAME = std::mem::zeroed();
				tn.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
				tn.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
				tn.header.adapterId = p.targetInfo.adapterId;
				tn.header.id = p.targetInfo.id;
				let got = DisplayConfigGetDeviceInfo(&mut tn.header) == 0;
				let friendly = if got { String::from_utf16_lossy(&trim(&tn.monitorFriendlyDeviceName)) } else { String::new() };
				let device_path = if got { String::from_utf16_lossy(&trim(&tn.monitorDevicePath)) } else { String::new() };
				return Some(Path {
					adapter: p.targetInfo.adapterId,
					id: p.targetInfo.id,
					src_adapter: p.sourceInfo.adapterId,
					src_id: p.sourceInfo.id,
					device_path,
					builtin: BUILTIN_TECH.contains(&p.targetInfo.outputTechnology),
					friendly,
				});
			}
		}
		None
	}

	unsafe fn devmode_at(device: &[u16], i: u32) -> Option<DEVMODEW> {
		let mut dm: DEVMODEW = std::mem::zeroed();
		dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
		(EnumDisplaySettingsW(device.as_ptr(), i, &mut dm) != 0).then_some(dm)
	}

	fn mode_of(dm: &DEVMODEW) -> Mode {
		Mode { width: dm.dmPelsWidth, height: dm.dmPelsHeight, hz: dm.dmDisplayFrequency }
	}

	/// Every mode at the current colour depth (raw, untidied) and the current mode.
	fn modes(device: &[u16]) -> (Vec<(Mode, DEVMODEW)>, Option<DEVMODEW>) {
		unsafe {
			let cur = devmode_at(device, ENUM_CURRENT_SETTINGS);
			let mut out = Vec::new();
			for i in 0u32.. {
				let Some(dm) = devmode_at(device, i) else { break };
				if cur.is_some_and(|c| c.dmBitsPerPel != dm.dmBitsPerPel) {
					continue;
				}
				out.push((mode_of(&dm), dm));
			}
			(out, cur)
		}
	}

	fn hdr_get(p: &Path) -> Option<bool> {
		unsafe {
			let mut ci: ColorInfo = std::mem::zeroed();
			ci.header.r#type = GET_ADVANCED_COLOR_INFO_2;
			ci.header.size = std::mem::size_of::<ColorInfo>() as u32;
			ci.header.adapterId = p.adapter;
			ci.header.id = p.id;
			if DisplayConfigGetDeviceInfo(&mut ci.header) == 0 {
				return super::hdr_from_info2(ci.value);
			}
			let mut ci: ColorInfo = std::mem::zeroed();
			ci.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO;
			// The pre-24H2 struct has no `active_color_mode`.
			ci.header.size = (std::mem::size_of::<ColorInfo>() - 4) as u32;
			ci.header.adapterId = p.adapter;
			ci.header.id = p.id;
			if DisplayConfigGetDeviceInfo(&mut ci.header) == 0 {
				return super::hdr_from_info(ci.value);
			}
			None
		}
	}

	fn hdr_set(p: &Path, on: bool) -> Result<(), String> {
		unsafe {
			let mut rc = 0;
			for ty in [SET_HDR_STATE, DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE] {
				let mut st = SetState { header: std::mem::zeroed(), value: on as u32 };
				st.header.r#type = ty;
				st.header.size = std::mem::size_of::<SetState>() as u32;
				st.header.adapterId = p.adapter;
				st.header.id = p.id;
				rc = DisplayConfigSetDeviceInfo(&st.header);
				if rc == 0 {
					return Ok(());
				}
			}
			Err(format!("DisplayConfigSetDeviceInfo failed ({rc})"))
		}
	}

	// --- Brightness: WMI (built-in panel) -------------------------------------------------

	fn powershell(script: &str) -> Result<String, String> {
		let mut cmd = std::process::Command::new("powershell.exe");
		cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script]);
		crate::process::no_window(&mut cmd);
		let out = cmd.output().map_err(|e| format!("powershell: {e}"))?;
		if out.status.success() {
			Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
		} else {
			Err(format!("powershell: {}", String::from_utf8_lossy(&out.stderr).trim()))
		}
	}

	fn wmi_get() -> Option<u8> {
		let s = powershell(
			"(Get-CimInstance -Namespace root/wmi -ClassName WmiMonitorBrightness -ErrorAction Stop | Select-Object -First 1).CurrentBrightness",
		)
		.ok()?;
		s.lines().next()?.trim().parse::<u8>().ok().map(|v| v.min(100))
	}

	fn wmi_set(pct: u8) -> Result<(), String> {
		powershell(&format!(
			"$m = Get-CimInstance -Namespace root/wmi -ClassName WmiMonitorBrightnessMethods -ErrorAction Stop | Select-Object -First 1; \
			 if (-not $m) {{ throw 'no WmiMonitorBrightnessMethods' }}; \
			 Invoke-CimMethod -InputObject $m -MethodName WmiSetBrightness -Arguments @{{Timeout=[uint32]0; Brightness=[byte]{pct}}} -ErrorAction Stop | Out-Null"
		))
		.map(drop)
	}

	// --- Brightness: DDC/CI (external monitor) --------------------------------------------

	/// Run `f` on the monitor's physical monitors (released afterwards); the first `Some` wins.
	fn with_physical<T>(hmon: HMONITOR, mut f: impl FnMut(&PHYSICAL_MONITOR) -> Option<T>) -> Option<T> {
		unsafe {
			let mut n = 0u32;
			if GetNumberOfPhysicalMonitorsFromHMONITOR(hmon, &mut n) == 0 || n == 0 {
				return None;
			}
			let mut pm: Vec<PHYSICAL_MONITOR> = (0..n).map(|_| std::mem::zeroed()).collect();
			if GetPhysicalMonitorsFromHMONITOR(hmon, n, pm.as_mut_ptr()) == 0 {
				return None;
			}
			let r = pm.iter().find_map(&mut f);
			DestroyPhysicalMonitors(n, pm.as_ptr());
			r
		}
	}

	fn ddc_get(hmon: HMONITOR) -> Option<u8> {
		with_physical(hmon, |m| unsafe {
			let (mut min, mut cur, mut max) = (0u32, 0u32, 0u32);
			(GetMonitorBrightness(m.hPhysicalMonitor, &mut min, &mut cur, &mut max) != 0 && max > min)
				.then(|| pct_of(min, cur, max))
		})
	}

	fn ddc_set(hmon: HMONITOR, pct: u8) -> Result<(), String> {
		with_physical(hmon, |m| unsafe {
			let (mut min, mut cur, mut max) = (0u32, 0u32, 0u32);
			if GetMonitorBrightness(m.hPhysicalMonitor, &mut min, &mut cur, &mut max) == 0 || max <= min {
				return None;
			}
			(SetMonitorBrightness(m.hPhysicalMonitor, raw_of(min, max, pct)) != 0).then_some(())
		})
		.ok_or_else(|| "the monitor does not take a brightness over DDC/CI".to_string())
	}

	// --- Scale (DPI) and VRR -----------------------------------------------------------------

	/// Undocumented `DisplayConfig` DPI scale get / set (what Settings → Display uses): relative
	/// steps around the recommended scale, on the SOURCE of a path.
	const GET_DPI_SCALE: i32 = -3;
	const SET_DPI_SCALE: i32 = -4;
	#[repr(C)]
	struct DpiGet {
		header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
		min: i32,
		cur: i32,
		max: i32,
	}
	#[repr(C)]
	struct DpiSet {
		header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
		rel: i32,
	}

	/// (current scale %, the offered scales %, the recommended index) of a path's source.
	fn scale_get(p: &Path) -> Option<(u32, Vec<u32>, usize)> {
		unsafe {
			let mut g: DpiGet = std::mem::zeroed();
			g.header.r#type = GET_DPI_SCALE;
			g.header.size = std::mem::size_of::<DpiGet>() as u32;
			g.header.adapterId = p.src_adapter;
			g.header.id = p.src_id;
			if DisplayConfigGetDeviceInfo(&mut g.header) != 0 {
				return None;
			}
			let rec = g.min.unsigned_abs() as usize;
			let top = (rec as i32 + g.max).clamp(0, super::WIN_SCALES.len() as i32 - 1) as usize;
			let cur = (rec as i32 + g.cur).clamp(0, top as i32) as usize;
			Some((super::WIN_SCALES[cur], super::WIN_SCALES[..=top].to_vec(), rec))
		}
	}

	fn scale_set(p: &Path, pct: u32) -> Result<(), String> {
		let (_, offered, rec) = scale_get(p).ok_or("this display's scale can't be read")?;
		let idx = offered.iter().position(|s| *s == pct).ok_or_else(|| format!("{pct} % is not offered for this display"))?;
		unsafe {
			let mut s: DpiSet = std::mem::zeroed();
			s.header.r#type = SET_DPI_SCALE;
			s.header.size = std::mem::size_of::<DpiSet>() as u32;
			s.header.adapterId = p.src_adapter;
			s.header.id = p.src_id;
			s.rel = idx as i32 - rec as i32;
			let rc = DisplayConfigSetDeviceInfo(&s.header);
			if rc != 0 {
				return Err(format!("DisplayConfigSetDeviceInfo (scale) failed ({rc})"));
			}
		}
		Ok(())
	}

	/// The monitor's EDID, from its device path (`\\?\DISPLAY#<model>#<instance>#{guid}` →
	/// `HKLM\SYSTEM\CurrentControlSet\Enum\DISPLAY\<model>\<instance>\Device Parameters`).
	fn edid(p: &Path) -> Option<Vec<u8>> {
		use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_BINARY};
		let parts: Vec<&str> = p.device_path.trim_start_matches(r"\\?\").split('#').collect();
		if parts.len() < 3 {
			return None;
		}
		let key: Vec<u16> = format!(r"SYSTEM\CurrentControlSet\Enum\DISPLAY\{}\{}\Device Parameters", parts[1], parts[2])
			.encode_utf16()
			.chain(std::iter::once(0))
			.collect();
		let val: Vec<u16> = "EDID".encode_utf16().chain(std::iter::once(0)).collect();
		let mut buf = vec![0u8; 4096];
		let mut len = buf.len() as u32;
		// SAFETY: NUL-terminated strings; `buf` holds `len` bytes.
		let rc = unsafe {
			RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), val.as_ptr(), RRF_RT_REG_BINARY, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len)
		};
		(rc == 0).then(|| {
			buf.truncate(len as usize);
			buf
		})
	}

	const DX_KEY: &str = r"Software\Microsoft\DirectX\UserGpuPreferences";
	const DX_VALUE: &str = "DirectXUserGlobalSettings";

	fn dx_settings() -> String {
		use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
		let key: Vec<u16> = DX_KEY.encode_utf16().chain(std::iter::once(0)).collect();
		let val: Vec<u16> = DX_VALUE.encode_utf16().chain(std::iter::once(0)).collect();
		let mut buf = vec![0u16; 2048];
		let mut len = (buf.len() * 2) as u32;
		// SAFETY: as above.
		let rc = unsafe {
			RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), val.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len)
		};
		if rc != 0 {
			return String::new();
		}
		let n = (len as usize / 2).min(buf.len());
		String::from_utf16_lossy(&buf[..n]).trim_end_matches('\0').to_string()
	}

	/// The Windows "Variable refresh rate" switch (Settings → Display → Graphics), when the
	/// display can do VRR.
	fn vrr_get(p: &Path) -> Option<bool> {
		edid(p).filter(|e| super::edid_vrr(e)).map(|_| super::dx_vrr(&dx_settings()))
	}

	fn vrr_set(on: bool) -> Result<(), String> {
		use windows_sys::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};
		let data: Vec<u16> = super::dx_vrr_set(&dx_settings(), on).encode_utf16().chain(std::iter::once(0)).collect();
		let key: Vec<u16> = DX_KEY.encode_utf16().chain(std::iter::once(0)).collect();
		let val: Vec<u16> = DX_VALUE.encode_utf16().chain(std::iter::once(0)).collect();
		// SAFETY: NUL-terminated strings; `data` is `len` bytes.
		let rc = unsafe {
			RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), val.as_ptr(), REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32)
		};
		if rc != 0 {
			return Err(format!("RegSetKeyValueW failed ({rc})"));
		}
		Ok(())
	}

	pub fn set_scale(hwnd: isize, pct: u32) -> Result<(), String> {
		let t = target(hwnd).ok_or("no display")?;
		let p = path(&t.device).ok_or("no active display path")?;
		scale_set(&p, pct)
	}

	pub fn set_vrr(hwnd: isize, on: bool) -> Result<(), String> {
		let t = target(hwnd).ok_or("no display")?;
		let p = path(&t.device).ok_or("no active display path")?;
		if vrr_get(&p).is_none() {
			return Err("this display does not report variable refresh rate".into());
		}
		vrr_set(on)
	}

	// --- Commands --------------------------------------------------------------------------

	pub fn state(hwnd: isize) -> DisplayState {
		let Some(t) = target(hwnd) else {
			return DisplayState::default();
		};
		let p = path(&t.device);
		let (all, cur) = modes(&t.device);
		let builtin = p.as_ref().is_some_and(|p| p.builtin);
		let brightness = if builtin { wmi_get().or_else(|| ddc_get(t.hmon)) } else { ddc_get(t.hmon) };
		let gdi = String::from_utf16_lossy(&trim(&t.device)).trim_start_matches(r"\\.\").to_string();
		let sc = p.as_ref().and_then(scale_get);
		let name = match &p {
			Some(p) if !p.friendly.is_empty() => p.friendly.clone(),
			Some(p) if p.builtin => "Built-in display".to_string(),
			_ => gdi,
		};
		DisplayState {
			brightness,
			modes: tidy_modes(all.into_iter().map(|(m, _)| m).collect()),
			current: cur.as_ref().map(mode_of),
			hdr: p.as_ref().and_then(hdr_get),
			name,
			scale: sc.as_ref().map(|s| s.0),
			scales: sc.map(|s| s.1).unwrap_or_default(),
			vrr: p.as_ref().and_then(vrr_get),
		}
	}

	pub fn set_brightness(hwnd: isize, pct: u8) -> Result<(), String> {
		let t = target(hwnd).ok_or("no display")?;
		let builtin = path(&t.device).is_some_and(|p| p.builtin);
		if builtin {
			match wmi_set(pct) {
				Ok(()) => return Ok(()),
				Err(e) => tracing::debug!("quick settings: WMI brightness failed ({e}); trying DDC/CI"),
			}
		}
		ddc_set(t.hmon, pct)
	}

	pub fn set_mode(hwnd: isize, want: Mode) -> Result<(), String> {
		let t = target(hwnd).ok_or("no display")?;
		let (all, _) = modes(&t.device);
		let (_, mut dm) = all
			.into_iter()
			.find(|(m, _)| *m == want)
			.ok_or_else(|| format!("{}x{} @ {} Hz is not a mode of this display", want.width, want.height, want.hz))?;
		dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;
		unsafe {
			let rc = ChangeDisplaySettingsExW(t.device.as_ptr(), &dm, std::ptr::null_mut(), CDS_TEST, std::ptr::null());
			if rc != DISP_CHANGE_SUCCESSFUL {
				return Err(format!("Windows refused the mode ({rc})"));
			}
			let rc =
				ChangeDisplaySettingsExW(t.device.as_ptr(), &dm, std::ptr::null_mut(), CDS_UPDATEREGISTRY, std::ptr::null());
			match rc {
				DISP_CHANGE_SUCCESSFUL => Ok(()),
				DISP_CHANGE_RESTART => Err("Windows applies this mode after a restart".into()),
				_ => Err(format!("ChangeDisplaySettingsExW failed ({rc})")),
			}
		}
	}

	pub fn set_hdr(hwnd: isize, on: bool) -> Result<(), String> {
		let t = target(hwnd).ok_or("no display")?;
		let p = path(&t.device).ok_or("no active display path")?;
		if hdr_get(&p).is_none() {
			return Err("this display has no HDR mode".into());
		}
		hdr_set(&p, on)
	}
}

// ---------------------------------------------------------------------------
// Linux
// ---------------------------------------------------------------------------

/// `ddcutil detect --brief` → `(display number, DRM connector without the `cardN-` prefix)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_ddc_detect(text: &str) -> Vec<(u32, Option<String>)> {
	let mut out: Vec<(u32, Option<String>)> = Vec::new();
	for line in text.lines() {
		let l = line.trim();
		if let Some(n) = l.strip_prefix("Display ") {
			if let Ok(n) = n.trim().parse() {
				out.push((n, None));
			}
		} else if let Some(c) = l.strip_prefix("DRM connector:") {
			if let Some(last) = out.last_mut() {
				let c = c.trim();
				let c = match c.split_once('-') {
					Some((card, rest)) if card.starts_with("card") => rest,
					_ => c,
				};
				last.1 = Some(c.to_string());
			}
		} else if l.starts_with("Invalid display") {
			// "Invalid display" sections (no DDC) carry no number; a following connector line
			// must not land on the previous valid display.
			out.push((0, None));
		}
	}
	out.retain(|(n, _)| *n > 0);
	out
}

/// `ddcutil getvcp 10 --brief` → `(current, max)` (`VCP 10 C 50 100`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_vcp_brief(text: &str) -> Option<(u32, u32)> {
	text.lines().find_map(|l| {
		let t: Vec<&str> = l.split_whitespace().collect();
		match t.as_slice() {
			["VCP", code, "C", cur, max, ..] if code.eq_ignore_ascii_case("10") => Some((cur.parse().ok()?, max.parse().ok()?)),
			_ => None,
		}
	})
}

/// Connector names that are the same port (`DP-1` from DRM vs `DP1` from an X driver).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn same_connector(a: &str, b: &str) -> bool {
	let n = |s: &str| s.chars().filter(|c| *c != '-').collect::<String>().to_ascii_lowercase();
	n(a) == n(b)
}

/// A built-in panel's connector (`eDP-1`, `LVDS1`, `DSI-1`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn builtin_connector(name: &str) -> bool {
	let n = name.to_ascii_lowercase();
	n.starts_with("edp") || n.starts_with("lvds") || n.starts_with("dsi")
}

/// Pick the backlight device the desktop itself would use: firmware > platform > raw
/// (`/sys/class/backlight/*/type`), then by name.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn pick_backlight(mut devs: Vec<(String, String)>) -> Option<String> {
	let rank = |t: &str| match t.trim() {
		"firmware" => 0,
		"platform" => 1,
		"raw" => 2,
		_ => 3,
	};
	devs.sort_by(|a, b| rank(&a.1).cmp(&rank(&b.1)).then_with(|| a.0.cmp(&b.0)));
	devs.into_iter().next().map(|d| d.0)
}

/// `kscreen-doctor -j`: the primary output (`priority` 1, enabled), else the first enabled.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn kde_primary(json: &str) -> Option<String> {
	let v: serde_json::Value = serde_json::from_str(json).ok()?;
	let outs = v.get("outputs")?.as_array()?;
	let enabled = |o: &&serde_json::Value| o.get("enabled").and_then(|e| e.as_bool()).unwrap_or(false);
	let name = |o: &serde_json::Value| o.get("name").and_then(|n| n.as_str()).map(str::to_string);
	outs.iter()
		.filter(enabled)
		.find(|o| o.get("priority").and_then(|p| p.as_u64()) == Some(1))
		.or_else(|| outs.iter().find(enabled))
		.and_then(name)
}

/// `kscreen-doctor -j`: HDR on/off of output `name`, `None` when it has no HDR capability
/// (KScreen `Capability::HighDynamicRange` = 0x8; without a `capabilities` field the `hdr` key
/// alone decides).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn kde_hdr(json: &str, name: &str) -> Option<bool> {
	let v: serde_json::Value = serde_json::from_str(json).ok()?;
	let o = v.get("outputs")?.as_array()?.iter().find(|o| o.get("name").and_then(|n| n.as_str()) == Some(name))?;
	let hdr = o.get("hdr")?.as_bool()?;
	match o.get("capabilities").and_then(|c| c.as_u64()) {
		Some(c) if c & 0x8 == 0 => None,
		_ => Some(hdr),
	}
}

/// The entry of `cands` (`(mode, handle)`) matching `want`: same size, the refresh rate that
/// rounds to `want.hz`, closest to it on a tie (60.000 before 59.940).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn pick_rate<'a, H>(cands: &'a [(u32, u32, f64, H)], want: Mode) -> Option<&'a H> {
	cands
		.iter()
		.filter(|(w, h, hz, _)| *w == want.width && *h == want.height && hz.round() as u32 == want.hz)
		.min_by(|a, b| (a.2 - want.hz as f64).abs().total_cmp(&(b.2 - want.hz as f64).abs()))
		.map(|c| &c.3)
}

#[cfg(target_os = "linux")]
mod imp {
	use super::{
		builtin_connector, kde_hdr, kde_primary, kde_scale_vrr, parse_ddc_detect, parse_vcp_brief, pct_of, pick_backlight, pick_rate,
		raw_of, same_connector, tidy_modes, DisplayState, Mode,
	};
	use crate::display_mode::linux::{self as dm, gnome, WlOutput};
	use pulsar_capture::display_mode::xrandr;

	/// The output-management path this session has (same order as screen adaptation).
	enum Backend {
		X11,
		Kde,
		Gnome,
		Wlr,
		None,
	}

	fn backend() -> Backend {
		if !pulsar_core::capture::is_wayland() {
			return if dm::has_tool("xrandr") { Backend::X11 } else { Backend::None };
		}
		let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_ascii_lowercase();
		if desktop.contains("kde") && dm::has_tool("kscreen-doctor") {
			Backend::Kde
		} else if desktop.contains("gnome") {
			Backend::Gnome
		} else if dm::has_tool("wlr-randr") {
			Backend::Wlr
		} else {
			Backend::None
		}
	}

	/// One output's name, modes as `(w, h, hz, tool handle)` and current index.
	struct Out {
		name: String,
		modes: Vec<(u32, u32, f64, String)>,
		current: Option<usize>,
	}

	fn from_wl(o: &WlOutput) -> Out {
		Out {
			name: o.name.clone(),
			modes: o.modes.iter().map(|(c, h)| (c.w, c.h, c.hz, h.clone())).collect(),
			current: o.current,
		}
	}

	fn x11_out() -> Result<Out, String> {
		let outs = xrandr::parse(&dm::run("xrandr", &["--current".into()])?);
		let o = outs
			.iter()
			.find(|o| o.connected && o.primary && o.geom.is_some())
			.or_else(|| outs.iter().find(|o| o.connected && o.geom.is_some()))
			.ok_or("no active X11 output")?;
		let cur = xrandr::current(o);
		let mut modes = Vec::new();
		let mut current = None;
		for (mi, m) in o.modes.iter().enumerate() {
			if m.interlaced {
				continue;
			}
			for (ri, r) in m.rates.iter().enumerate() {
				if cur == Some((mi, ri)) {
					current = Some(modes.len());
				}
				// Handle = "mode<TAB>rate" (what `--mode` / `--rate` take).
				modes.push((m.w, m.h, r.hz, format!("{}\t{}", m.name, r.text)));
			}
		}
		Ok(Out { name: o.name.clone(), modes, current })
	}

	fn kde_json() -> Result<String, String> {
		dm::run("kscreen-doctor", &["-j".into()])
	}

	fn kde_out(json: &str) -> Result<Out, String> {
		let outs = dm::parse_kde(json);
		let name = kde_primary(json).ok_or("no enabled KDE output")?;
		outs.iter().find(|o| o.name == name).map(from_wl).ok_or_else(|| format!("output {name} missing"))
	}

	fn gnome_out(st: &gnome::GState) -> Result<Out, String> {
		let outs = gnome::outputs(st);
		let primary = st.logical.iter().find(|l| l.primary).and_then(|l| l.connectors.first()).cloned();
		outs.iter()
			.find(|o| o.enabled && Some(&o.name) == primary.as_ref())
			.or_else(|| outs.iter().find(|o| o.enabled))
			.map(from_wl)
			.ok_or_else(|| "no enabled GNOME monitor".to_string())
	}

	fn wlr_out() -> Result<Out, String> {
		let outs = dm::parse_wlr(&dm::run("wlr-randr", &["--json".into()])?);
		outs.iter().find(|o| o.enabled).map(from_wl).ok_or_else(|| "no enabled wlroots output".to_string())
	}

	/// The target output, plus KDE's JSON (for HDR) when on KDE.
	fn output() -> Result<(Backend, Out, Option<String>), String> {
		match backend() {
			Backend::X11 => Ok((Backend::X11, x11_out()?, None)),
			Backend::Kde => {
				let j = kde_json()?;
				Ok((Backend::Kde, kde_out(&j)?, Some(j)))
			}
			Backend::Gnome => Ok((Backend::Gnome, gnome_out(&gnome::state()?)?, None)),
			Backend::Wlr => Ok((Backend::Wlr, wlr_out()?, None)),
			Backend::None => Err("this desktop has no output-management tool (xrandr / kscreen-doctor / wlr-randr / Mutter)".into()),
		}
	}

	fn as_mode(m: &(u32, u32, f64, String)) -> Mode {
		Mode { width: m.0, height: m.1, hz: m.2.round() as u32 }
	}

	// --- Brightness ------------------------------------------------------------------------

	const BACKLIGHT: &str = "/sys/class/backlight";

	fn backlight() -> Option<String> {
		let devs = std::fs::read_dir(BACKLIGHT)
			.ok()?
			.flatten()
			.map(|e| {
				let n = e.file_name().to_string_lossy().into_owned();
				let t = std::fs::read_to_string(e.path().join("type")).unwrap_or_default();
				(n, t)
			})
			.collect();
		pick_backlight(devs)
	}

	fn read_u32(path: String) -> Option<u32> {
		std::fs::read_to_string(path).ok()?.trim().parse().ok()
	}

	fn backlight_get(dev: &str) -> Option<u8> {
		let max = read_u32(format!("{BACKLIGHT}/{dev}/max_brightness"))?;
		let cur = read_u32(format!("{BACKLIGHT}/{dev}/brightness"))?;
		(max > 0).then(|| pct_of(0, cur, max))
	}

	fn backlight_set(dev: &str, pct: u8) -> Result<(), String> {
		if dm::has_tool("brightnessctl") {
			match dm::run("brightnessctl", &["-q".into(), "-d".into(), dev.into(), "set".into(), format!("{pct}%")]) {
				Ok(_) => return Ok(()),
				Err(e) => tracing::debug!("quick settings: brightnessctl failed ({e}); writing sysfs"),
			}
		}
		let max = read_u32(format!("{BACKLIGHT}/{dev}/max_brightness")).ok_or("no max_brightness")?;
		// Never write 0 through sysfs: on many panels that is backlight off (black screen).
		let raw = raw_of(0, max, pct).max(1);
		std::fs::write(format!("{BACKLIGHT}/{dev}/brightness"), raw.to_string())
			.map_err(|e| format!("backlight {dev}: {e} (install brightnessctl or allow writes to the backlight)"))
	}

	/// The `ddcutil` display number of connector `name` (the only one when there is one).
	fn ddc_display(name: &str) -> Option<u32> {
		if !dm::has_tool("ddcutil") {
			return None;
		}
		let list = parse_ddc_detect(&dm::run("ddcutil", &["detect".into(), "--brief".into()]).ok()?);
		list.iter()
			.find(|(_, c)| c.as_deref().is_some_and(|c| same_connector(c, name)))
			.or(if list.len() == 1 { list.first() } else { None })
			.map(|d| d.0)
	}

	fn ddc_get(display: u32) -> Option<u8> {
		let t = dm::run("ddcutil", &["--display".into(), display.to_string(), "getvcp".into(), "10".into(), "--brief".into()]).ok()?;
		let (cur, max) = parse_vcp_brief(&t)?;
		(max > 0).then(|| pct_of(0, cur, max))
	}

	fn ddc_set(display: u32, pct: u8) -> Result<(), String> {
		let t = dm::run("ddcutil", &["--display".into(), display.to_string(), "getvcp".into(), "10".into(), "--brief".into()])?;
		let (_, max) = parse_vcp_brief(&t).ok_or("ddcutil: no brightness (VCP 10) on this monitor")?;
		dm::run("ddcutil", &["--display".into(), display.to_string(), "setvcp".into(), "10".into(), raw_of(0, max, pct).to_string()])
			.map(drop)
	}

	/// Built-in panel (or an unknown output name) → the backlight; else DDC/CI.
	fn uses_backlight(name: Option<&str>) -> bool {
		name.is_none_or(builtin_connector)
	}

	fn brightness_get(name: Option<&str>) -> Option<u8> {
		if uses_backlight(name) {
			if let Some(v) = backlight().and_then(|d| backlight_get(&d)) {
				return Some(v);
			}
		}
		ddc_get(ddc_display(name?)?)
	}

	// --- Commands --------------------------------------------------------------------------

	/// (current scale %, offered %) of the target output: KDE (`kscreen-doctor`) or GNOME (the
	/// current mode's supported scales). None elsewhere.
	fn scale_info(be: &Backend, out: &Out, kde: Option<&str>) -> Option<(u32, Vec<u32>)> {
		match be {
			Backend::Kde => {
				let cur = kde_scale_vrr(kde?, &out.name).0?;
				let mut v = super::KDE_SCALES.to_vec();
				if !v.contains(&cur) {
					v.push(cur);
					v.sort_unstable();
				}
				Some((cur, v))
			}
			Backend::Gnome => {
				let st = gnome::state().ok()?;
				let cur = (gnome::scale_of(&st, &out.name)? * 100.0).round() as u32;
				let mode = st.monitors.iter().find(|m| m.connector == out.name)?.modes.iter().find(|m| m.current)?.clone();
				let mut v: Vec<u32> = mode.scales.iter().map(|s| (s * 100.0).round() as u32).collect();
				v.dedup();
				(!v.is_empty()).then_some((cur, v))
			}
			_ => None,
		}
	}

	pub fn set_scale(_hwnd: isize, pct: u32) -> Result<(), String> {
		let (be, out, _) = output()?;
		match be {
			Backend::Kde => {
				dm::run("kscreen-doctor", &[format!("output.{}.scale.{}", out.name, pct as f64 / 100.0)]).map(drop)
			}
			Backend::Gnome => {
				let st = gnome::state()?;
				let mode = st
					.monitors
					.iter()
					.find(|m| m.connector == out.name)
					.and_then(|m| m.modes.iter().find(|m| m.current))
					.ok_or("no current GNOME mode")?;
				let want = pct as f64 / 100.0;
				// Mutter only takes its own (fractional) values: the closest one.
				let scale = mode
					.scales
					.iter()
					.copied()
					.min_by(|a, b| (a - want).abs().total_cmp(&(b - want).abs()))
					.ok_or("no supported scale")?;
				gnome::set_mode(&out.name, &mode.id, scale)
			}
			_ => Err("display scaling can be changed on KDE Plasma and GNOME".into()),
		}
	}

	pub fn set_vrr(_hwnd: isize, on: bool) -> Result<(), String> {
		let (be, out, kde) = output()?;
		if !matches!(be, Backend::Kde) || kde.as_deref().and_then(|j| kde_scale_vrr(j, &out.name).1).is_none() {
			return Err("VRR can only be switched on KDE Plasma with a VRR-capable display".into());
		}
		let policy = if on { "automatic" } else { "never" };
		dm::run("kscreen-doctor", &[format!("output.{}.vrrpolicy.{policy}", out.name)]).map(drop)
	}

	pub fn state(_hwnd: isize) -> DisplayState {
		let (out, kde, be) = match output() {
			Ok((b, o, j)) => (Some(o), j, Some(b)),
			Err(e) => {
				tracing::debug!("quick settings: {e}");
				(None, None, None)
			}
		};
		let sc = be.as_ref().zip(out.as_ref()).and_then(|(b, o)| scale_info(b, o, kde.as_deref()));
		let vrr = kde.as_deref().zip(out.as_ref()).and_then(|(j, o)| kde_scale_vrr(j, &o.name).1);
		let name = out.as_ref().map(|o| o.name.clone());
		DisplayState {
			brightness: brightness_get(name.as_deref()),
			modes: out.as_ref().map(|o| tidy_modes(o.modes.iter().map(as_mode).collect())).unwrap_or_default(),
			current: out.as_ref().and_then(|o| o.current.map(|i| as_mode(&o.modes[i]))),
			hdr: kde.as_deref().zip(name.as_deref()).and_then(|(j, n)| kde_hdr(j, n)),
			name: name.unwrap_or_default(),
			scale: sc.as_ref().map(|s| s.0),
			scales: sc.map(|s| s.1).unwrap_or_default(),
			vrr,
		}
	}

	pub fn set_brightness(_hwnd: isize, pct: u8) -> Result<(), String> {
		let name = output().ok().map(|(_, o, _)| o.name);
		if uses_backlight(name.as_deref()) {
			if let Some(dev) = backlight() {
				return backlight_set(&dev, pct);
			}
		}
		let display = name.as_deref().and_then(ddc_display).ok_or("no backlight and no DDC/CI monitor (ddcutil) found")?;
		ddc_set(display, pct)
	}

	pub fn set_mode(_hwnd: isize, want: Mode) -> Result<(), String> {
		let (be, out, _) = output()?;
		let handle = pick_rate(&out.modes, want)
			.ok_or_else(|| format!("{}x{} @ {} Hz is not a mode of {}", want.width, want.height, want.hz, out.name))?
			.clone();
		match be {
			Backend::X11 => {
				let (mode, rate) = handle.split_once('\t').ok_or("bad xrandr mode")?;
				dm::run("xrandr", &["--output".into(), out.name, "--mode".into(), mode.into(), "--rate".into(), rate.into()]).map(drop)
			}
			Backend::Kde => dm::run("kscreen-doctor", &[format!("output.{}.mode.{handle}", out.name)]).map(drop),
			Backend::Gnome => {
				let st = gnome::state()?;
				let scale = gnome::scale_of(&st, &out.name).unwrap_or(1.0);
				gnome::set_mode(&out.name, &handle, scale)
			}
			Backend::Wlr => dm::run("wlr-randr", &["--output".into(), out.name, "--mode".into(), handle]).map(drop),
			Backend::None => Err("no output-management tool".into()),
		}
	}

	pub fn set_hdr(_hwnd: isize, on: bool) -> Result<(), String> {
		let (be, out, kde) = output()?;
		if !matches!(be, Backend::Kde) || kde.as_deref().and_then(|j| kde_hdr(j, &out.name)).is_none() {
			return Err("HDR can only be switched on KDE Plasma with an HDR-capable display".into());
		}
		let verb = if on { "enable" } else { "disable" };
		dm::run("kscreen-doctor", &[format!("output.{}.hdr.{verb}", out.name)]).map(drop)
	}
}

// ---------------------------------------------------------------------------
// macOS
// ---------------------------------------------------------------------------

/// `brightness -l` → the main display's brightness (0.0–1.0) as a percentage.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_mac_brightness(text: &str) -> Option<u8> {
	// "display 0: main, active, awake, online, built-in, ID 0x…" then "display 0: brightness 0.500000".
	let main = text.lines().find_map(|l| {
		let (head, rest) = l.split_once(':')?;
		rest.split(',').any(|t| t.trim() == "main").then(|| head.trim().to_string())
	});
	text.lines().find_map(|l| {
		let (head, rest) = l.split_once(':')?;
		if main.as_deref().is_some_and(|m| m != head.trim()) {
			return None;
		}
		let v: f64 = rest.trim().strip_prefix("brightness")?.trim().parse().ok()?;
		Some((v.clamp(0.0, 1.0) * 100.0).round() as u8)
	})
}

#[cfg(target_os = "macos")]
mod imp {
	use super::{parse_mac_brightness, tidy_modes, DisplayState, Mode};
	use std::ffi::c_void;

	type CGDirectDisplayID = u32;
	type CGError = i32;
	type CGDisplayModeRef = *const c_void;
	type CGDisplayConfigRef = *mut c_void;
	type CFArrayRef = *const c_void;
	type CFIndex = isize;

	/// `kCGConfigurePermanently`: a normal change, kept across logins like System Settings'.
	const K_CG_CONFIGURE_PERMANENTLY: u32 = 2;

	#[link(name = "CoreGraphics", kind = "framework")]
	extern "C" {
		fn CGMainDisplayID() -> CGDirectDisplayID;
		fn CGDisplayIsBuiltin(display: CGDirectDisplayID) -> u32;
		fn CGDisplayCopyDisplayMode(display: CGDirectDisplayID) -> CGDisplayModeRef;
		fn CGDisplayCopyAllDisplayModes(display: CGDirectDisplayID, options: *const c_void) -> CFArrayRef;
		fn CGDisplayModeGetWidth(mode: CGDisplayModeRef) -> usize;
		fn CGDisplayModeGetHeight(mode: CGDisplayModeRef) -> usize;
		fn CGDisplayModeGetRefreshRate(mode: CGDisplayModeRef) -> f64;
		fn CGDisplayModeIsUsableForDesktopGUI(mode: CGDisplayModeRef) -> bool;
		fn CGDisplayModeRelease(mode: CGDisplayModeRef);
		fn CGBeginDisplayConfiguration(config: *mut CGDisplayConfigRef) -> CGError;
		fn CGConfigureDisplayWithDisplayMode(
			config: CGDisplayConfigRef,
			display: CGDirectDisplayID,
			mode: CGDisplayModeRef,
			options: *const c_void,
		) -> CGError;
		fn CGCompleteDisplayConfiguration(config: CGDisplayConfigRef, option: u32) -> CGError;
		fn CGCancelDisplayConfiguration(config: CGDisplayConfigRef) -> CGError;
	}

	#[link(name = "CoreFoundation", kind = "framework")]
	extern "C" {
		fn CFArrayGetCount(array: CFArrayRef) -> CFIndex;
		fn CFArrayGetValueAtIndex(array: CFArrayRef, idx: CFIndex) -> *const c_void;
		fn CFRelease(cf: *const c_void);
	}

	fn mode_of(m: CGDisplayModeRef) -> Mode {
		unsafe {
			Mode {
				width: CGDisplayModeGetWidth(m) as u32,
				height: CGDisplayModeGetHeight(m) as u32,
				hz: CGDisplayModeGetRefreshRate(m).round() as u32,
			}
		}
	}

	/// Run `f` over the main display's desktop-usable modes (the array is released after).
	fn with_modes<T>(f: impl FnOnce(CGDirectDisplayID, &[CGDisplayModeRef]) -> T) -> Option<T> {
		unsafe {
			let d = CGMainDisplayID();
			let all = CGDisplayCopyAllDisplayModes(d, std::ptr::null());
			if all.is_null() {
				return None;
			}
			let modes: Vec<CGDisplayModeRef> = (0..CFArrayGetCount(all))
				.map(|i| CFArrayGetValueAtIndex(all, i) as CGDisplayModeRef)
				.filter(|m| !m.is_null() && CGDisplayModeIsUsableForDesktopGUI(*m))
				.collect();
			let r = f(d, &modes);
			CFRelease(all);
			Some(r)
		}
	}

	fn brightness_cli(args: &[&str]) -> Result<String, String> {
		let out = std::process::Command::new("brightness").args(args).output().map_err(|e| format!("brightness: {e}"))?;
		if out.status.success() {
			Ok(String::from_utf8_lossy(&out.stdout).into_owned())
		} else {
			Err(format!("brightness: {}", String::from_utf8_lossy(&out.stderr).trim()))
		}
	}

	pub fn state(_hwnd: isize) -> DisplayState {
		let modes = with_modes(|_, ms| ms.iter().map(|m| mode_of(*m)).collect()).unwrap_or_default();
		let current = unsafe {
			let c = CGDisplayCopyDisplayMode(CGMainDisplayID());
			(!c.is_null()).then(|| {
				let m = mode_of(c);
				CGDisplayModeRelease(c);
				m
			})
		};
		let builtin = unsafe { CGDisplayIsBuiltin(CGMainDisplayID()) != 0 };
		DisplayState {
			brightness: brightness_cli(&["-l"]).ok().as_deref().and_then(parse_mac_brightness),
			modes: tidy_modes(modes),
			current,
			hdr: None,
			name: if builtin { "Built-in display" } else { "Main display" }.to_string(),
			..Default::default()
		}
	}

	pub fn set_brightness(_hwnd: isize, pct: u8) -> Result<(), String> {
		brightness_cli(&["-m", &format!("{:.2}", pct as f64 / 100.0)])
			.map(drop)
			.map_err(|e| format!("{e} (install the `brightness` command-line tool)"))
	}

	pub fn set_mode(_hwnd: isize, want: Mode) -> Result<(), String> {
		with_modes(|d, ms| unsafe {
			let m = *ms
				.iter()
				.find(|m| mode_of(**m) == want)
				.ok_or_else(|| format!("{}x{} @ {} Hz is not a mode of this display", want.width, want.height, want.hz))?;
			let mut cfg: CGDisplayConfigRef = std::ptr::null_mut();
			let rc = CGBeginDisplayConfiguration(&mut cfg);
			if rc != 0 {
				return Err(format!("CGBeginDisplayConfiguration: {rc}"));
			}
			let rc = CGConfigureDisplayWithDisplayMode(cfg, d, m, std::ptr::null());
			if rc != 0 {
				CGCancelDisplayConfiguration(cfg);
				return Err(format!("CGConfigureDisplayWithDisplayMode: {rc}"));
			}
			match CGCompleteDisplayConfiguration(cfg, K_CG_CONFIGURE_PERMANENTLY) {
				0 => Ok(()),
				rc => Err(format!("CGCompleteDisplayConfiguration: {rc}")),
			}
		})
		.unwrap_or_else(|| Err("CGDisplayCopyAllDisplayModes returned nothing".into()))
	}

	pub fn set_scale(_hwnd: isize, _pct: u32) -> Result<(), String> {
		Err("display scaling is not switched from here on macOS".into())
	}

	pub fn set_vrr(_hwnd: isize, _on: bool) -> Result<(), String> {
		Err("VRR is not switched from here on macOS".into())
	}

	pub fn set_hdr(_hwnd: isize, _on: bool) -> Result<(), String> {
		Err("HDR can't be switched from Pulsar on macOS".into())
	}
}

// ---------------------------------------------------------------------------
// Other targets
// ---------------------------------------------------------------------------

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod imp {
	use super::{DisplayState, Mode};
	pub fn state(_hwnd: isize) -> DisplayState {
		DisplayState::default()
	}
	pub fn set_brightness(_hwnd: isize, _pct: u8) -> Result<(), String> {
		Err("not supported on this OS".into())
	}
	pub fn set_mode(_hwnd: isize, _want: Mode) -> Result<(), String> {
		Err("not supported on this OS".into())
	}
	pub fn set_hdr(_hwnd: isize, _on: bool) -> Result<(), String> {
		Err("not supported on this OS".into())
	}
	pub fn set_scale(_hwnd: isize, _pct: u32) -> Result<(), String> {
		Err("not supported on this OS".into())
	}
	pub fn set_vrr(_hwnd: isize, _on: bool) -> Result<(), String> {
		Err("not supported on this OS".into())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn m(width: u32, height: u32, hz: u32) -> Mode {
		Mode { width, height, hz }
	}

	#[test]
	fn modes_are_filtered_sorted_and_deduped() {
		let v = tidy_modes(vec![
			m(1920, 1080, 60),
			m(800, 600, 60),
			m(2560, 1440, 144),
			m(1920, 1080, 60),
			m(1920, 1080, 120),
			m(1280, 720, 60),
			m(1024, 768, 60),
			m(720, 1280, 60),
			m(1280, 600, 60),
		]);
		assert_eq!(
			v,
			vec![m(2560, 1440, 144), m(1920, 1080, 120), m(1920, 1080, 60), m(1280, 720, 60), m(720, 1280, 60)]
		);
	}

	#[test]
	fn percent_round_trip() {
		assert_eq!(pct_of(0, 50, 100), 50);
		assert_eq!(pct_of(0, 128, 255), 50);
		assert_eq!(pct_of(10, 10, 10), 0);
		assert_eq!(pct_of(0, 999, 100), 100);
		assert_eq!(raw_of(0, 255, 50), 128);
		assert_eq!(raw_of(0, 100, 200), 100);
		assert_eq!(raw_of(5, 5, 50), 5);
		for p in 0..=100u8 {
			assert_eq!(pct_of(0, raw_of(0, 937, p), 937), p);
		}
	}

	#[test]
	fn hdr_bits() {
		// _2: HDR supported (bit 4), user enabled (bit 5).
		assert_eq!(hdr_from_info2(0b11_0001), Some(true));
		assert_eq!(hdr_from_info2(0b01_0001), Some(false));
		// ACM wide colour on an SDR panel: no HDR switch.
		assert_eq!(hdr_from_info2(0b1100_0011), None);
		// Legacy: supported, enabled; wide-colour-enforced = no switch.
		assert_eq!(hdr_from_info(0b011), Some(true));
		assert_eq!(hdr_from_info(0b001), Some(false));
		assert_eq!(hdr_from_info(0b111), None);
		assert_eq!(hdr_from_info(0), None);
	}

	#[test]
	fn ddcutil_parsing() {
		let detect = "Display 1\n   I2C bus:  /dev/i2c-4\n   DRM connector:  card0-DP-1\n   Monitor: DEL:DELL U2720Q:ABC\n\n\
			Invalid display\n   I2C bus:  /dev/i2c-6\n   DRM connector:  card0-eDP-1\n\n\
			Display 2\n   I2C bus:  /dev/i2c-7\n   DRM connector:  card1-HDMI-A-1\n";
		assert_eq!(
			parse_ddc_detect(detect),
			vec![(1, Some("DP-1".to_string())), (2, Some("HDMI-A-1".to_string()))]
		);
		assert_eq!(parse_vcp_brief("VCP 10 C 50 100\n"), Some((50, 100)));
		assert_eq!(parse_vcp_brief("VCP 10 ERR\n"), None);
		assert!(same_connector("DP-1", "DP1"));
		assert!(!same_connector("DP-1", "DP-2"));
		assert!(builtin_connector("eDP-1") && builtin_connector("LVDS1") && !builtin_connector("HDMI-A-1"));
	}

	#[test]
	fn backlight_pick_prefers_firmware() {
		let devs = vec![
			("intel_backlight".to_string(), "raw\n".to_string()),
			("acpi_video0".to_string(), "firmware\n".to_string()),
		];
		assert_eq!(pick_backlight(devs).as_deref(), Some("acpi_video0"));
		assert_eq!(pick_backlight(vec![]), None);
	}

	#[test]
	fn kde_json_primary_and_hdr() {
		let j = r#"{"outputs":[
			{"name":"eDP-1","enabled":true,"priority":2,"hdr":false,"capabilities":7},
			{"name":"DP-2","enabled":true,"priority":1,"hdr":true,"capabilities":15},
			{"name":"HDMI-A-1","enabled":false,"priority":0}
		]}"#;
		assert_eq!(kde_primary(j).as_deref(), Some("DP-2"));
		assert_eq!(kde_hdr(j, "DP-2"), Some(true));
		assert_eq!(kde_hdr(j, "eDP-1"), None);
		assert_eq!(kde_hdr(j, "HDMI-A-1"), None);
		let no_prio = r#"{"outputs":[{"name":"A","enabled":false},{"name":"B","enabled":true,"hdr":false}]}"#;
		assert_eq!(kde_primary(no_prio).as_deref(), Some("B"));
		assert_eq!(kde_hdr(no_prio, "B"), Some(false));
	}

	#[test]
	fn rate_pick_prefers_exact() {
		let c = vec![
			(1920, 1080, 59.94, "a"),
			(1920, 1080, 60.0, "b"),
			(1920, 1080, 144.0, "c"),
			(2560, 1440, 60.0, "d"),
		];
		assert_eq!(pick_rate(&c, m(1920, 1080, 60)), Some(&"b"));
		assert_eq!(pick_rate(&c, m(1920, 1080, 144)), Some(&"c"));
		assert_eq!(pick_rate(&c, m(1920, 1080, 75)), None);
	}

	#[test]
	fn mac_brightness_cli() {
		let t = "display 0: main, active, awake, online, built-in, ID 0x4280a80\n\
			display 0: brightness 0.750000\n\
			display 1: active, awake, online, external, ID 0x1\n\
			display 1: brightness 0.200000\n";
		assert_eq!(parse_mac_brightness(t), Some(75));
		assert_eq!(parse_mac_brightness("display 0: failed to get brightness\n"), None);
	}

	#[test]
	fn state_json_shape() {
		let s = DisplayState { brightness: Some(40), modes: vec![m(1920, 1080, 60)], current: Some(m(1920, 1080, 60)), hdr: None, name: "X".into(), ..Default::default() };
		assert_eq!(
			serde_json::to_string(&s).unwrap(),
			r#"{"brightness":40,"modes":[{"width":1920,"height":1080,"hz":60}],"current":{"width":1920,"height":1080,"hz":60},"hdr":null,"name":"X","scale":null,"scales":[],"vrr":null}"#
		);
	}

	/// Prints this machine's display state (reads only). `cargo test -p pulsar-tauri --lib
	/// qs_display -- --ignored --nocapture`
	#[test]
	#[ignore]
	fn print_state() {
		let s = imp::state(0);
		println!("{}", serde_json::to_string_pretty(&s).unwrap());
	}

	/// `cargo test -p pulsar-tauri --lib qs_display::tests::real -- --ignored --nocapture`
	#[test]
	#[ignore]
	fn real() {
		let s = imp::state(0);
		println!("name={} scale={:?} scales={:?} vrr={:?} hdr={:?}", s.name, s.scale, s.scales, s.vrr, s.hdr);
	}

	#[test]
	fn vrr_from_edid() {
		// EDID 1.4, continuous frequency, range 48–165 Hz.
		let mut e = vec![0u8; 128];
		e[0x12] = 1;
		e[0x13] = 4;
		e[0x18] = 1;
		e[0x36 + 3] = 0xFD;
		e[0x36 + 5] = 48;
		e[0x36 + 6] = 165;
		assert!(edid_vrr(&e));
		// Same range, no continuous-frequency bit: not VRR.
		e[0x18] = 0;
		assert!(!edid_vrr(&e));
		// A CTA extension with the AMD FreeSync block.
		let mut x = vec![0u8; 128];
		x[0] = 0x02;
		x[2] = 20;
		x[4] = (3 << 5) | 5;
		x[5..8].copy_from_slice(&[0x1A, 0x00, 0x00]);
		e[0x7E] = 1;
		e.extend(x);
		assert!(edid_vrr(&e));
		assert!(!edid_vrr(&[0u8; 10]));
	}

	#[test]
	fn dx_vrr_switch() {
		assert!(!dx_vrr("SwapEffectUpgradeEnable=1;"));
		let on = dx_vrr_set("SwapEffectUpgradeEnable=1;VRROptimizeEnable=0;", true);
		assert_eq!(on, "SwapEffectUpgradeEnable=1;VRROptimizeEnable=1;");
		assert!(dx_vrr(&on));
		assert!(!dx_vrr(&dx_vrr_set(&on, false)));
	}

	#[test]
	fn kde_scale_and_vrr() {
		let j = r#"{"outputs":[{"name":"DP-1","scale":1.25,"capabilities":2,"vrrPolicy":2},{"name":"HDMI-1","scale":1,"capabilities":0,"vrrPolicy":0}]}"#;
		assert_eq!(kde_scale_vrr(j, "DP-1"), (Some(125), Some(true)));
		assert_eq!(kde_scale_vrr(j, "HDMI-1"), (Some(100), None));
	}
}
