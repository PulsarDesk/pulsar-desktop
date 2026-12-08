//! Windows keyboards and mice for the split screen's per-pane assignment (`set_kbm_lock`).
//!
//! The list comes from Raw Input (`GetRawInputDeviceList`): every keyboard / mouse interface
//! with its interface path (`\\?\HID#VID_046D&PID_C52B&MI_00#…`). Names: the HID product
//! string, else the devnode's bus-reported description / friendly name. Interfaces of one
//! physical device (same container id) share one key — see `devkeys`. Remote Desktop and
//! other software devices (`ROOT#`, `SWD#`, `RDP_*`) are left out.
//!
//! Routing uses the same table: a Raw Input event names its device handle (`key_of_handle`),
//! an Interception device its hardware ids (`key_of_hwids`). Re-listed when the set of device
//! handles changes (plug / unplug), checked at most once a second.

use super::devkeys::{assign_keys, key_list, RawDev};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Table {
	/// The raw device handles this table was built from (sorted).
	handles: Vec<isize>,
	by_handle: HashMap<isize, (String, &'static str)>,
	/// (interface path without `\\?\`, upper case; key; kind).
	by_path: Vec<(String, String, &'static str)>,
	list: Vec<(String, &'static str)>,
	/// Bumped on every rebuild (the Interception index cache keys off it).
	pub(super) gen: u64,
}

static TABLE: Mutex<Option<Arc<Table>>> = Mutex::new(None);
static CHECKED: Mutex<Option<Instant>> = Mutex::new(None);
const RECHECK: Duration = Duration::from_secs(1);

fn wide(s: &str) -> Vec<u16> {
	s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(b: &[u16]) -> String {
	let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
	String::from_utf16_lossy(&b[..n])
}

/// The current raw keyboard / mouse handles with their type (0 = mouse, 1 = keyboard).
fn raw_handles() -> Vec<(isize, u32)> {
	use windows_sys::Win32::UI::Input::{GetRawInputDeviceList, RAWINPUTDEVICELIST};
	let sz = std::mem::size_of::<RAWINPUTDEVICELIST>() as u32;
	let mut n = 0u32;
	// SAFETY: a null list asks for the count only.
	if unsafe { GetRawInputDeviceList(std::ptr::null_mut(), &mut n, sz) } == u32::MAX {
		return Vec::new();
	}
	// A device may arrive between the two calls: leave room.
	let mut list: Vec<RAWINPUTDEVICELIST> = Vec::with_capacity(n as usize + 8);
	let mut cap = n + 8;
	// SAFETY: `list` has room for `cap` entries.
	let got = unsafe { GetRawInputDeviceList(list.as_mut_ptr(), &mut cap, sz) };
	if got == u32::MAX {
		return Vec::new();
	}
	// SAFETY: the call initialized `got` entries.
	unsafe { list.set_len(got as usize) };
	list.iter()
		.filter(|d| d.dwType == 0 || d.dwType == 1)
		.map(|d| (d.hDevice as isize, d.dwType))
		.collect()
}

/// The interface path of a raw device (`\\?\HID#…`).
fn device_path(h: isize) -> Option<String> {
	use windows_sys::Win32::UI::Input::{GetRawInputDeviceInfoW, RIDI_DEVICENAME};
	let mut chars = 0u32;
	// SAFETY: a null buffer asks for the size (in characters for RIDI_DEVICENAME).
	unsafe { GetRawInputDeviceInfoW(h as _, RIDI_DEVICENAME, std::ptr::null_mut(), &mut chars) };
	if chars == 0 || chars > 4096 {
		return None;
	}
	let mut buf = vec![0u16; chars as usize + 1];
	let mut len = buf.len() as u32;
	// SAFETY: `buf` holds `len` characters.
	let r = unsafe { GetRawInputDeviceInfoW(h as _, RIDI_DEVICENAME, buf.as_mut_ptr().cast(), &mut len) };
	if r == u32::MAX || r == 0 {
		return None;
	}
	let p = from_wide(&buf);
	(!p.is_empty()).then_some(p)
}

/// The HID product string ("G915", "USB Receiver"), opened without access rights (enough for
/// the string queries, and allowed for keyboards and mice the system holds open).
fn hid_product(path: &str) -> Option<String> {
	use windows_sys::Win32::Devices::HumanInterfaceDevice::HidD_GetProductString;
	use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
	use windows_sys::Win32::Storage::FileSystem::{
		CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
	};
	let w = wide(path);
	// SAFETY: NUL-terminated path; no security attributes / template.
	let h = unsafe {
		CreateFileW(w.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut())
	};
	if h == INVALID_HANDLE_VALUE || h.is_null() {
		return None;
	}
	let mut buf = [0u16; 128];
	// SAFETY: the buffer length is passed in bytes.
	let ok = unsafe { HidD_GetProductString(h, buf.as_mut_ptr().cast(), (buf.len() * 2) as u32) };
	// SAFETY: `h` is the handle opened above.
	unsafe { CloseHandle(h) };
	if !ok {
		return None;
	}
	let s = from_wide(&buf).trim().to_string();
	(!s.is_empty()).then_some(s)
}

/// Container id (the physical device; "this computer" for built-in ones) and the best devnode
/// name (bus-reported description, friendly name, device description) of an interface.
fn devnode_info(path: &str) -> (Option<u128>, Option<String>) {
	use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
		CM_Get_DevNode_PropertyW, CM_Get_Device_Interface_PropertyW, CM_Locate_DevNodeW,
		CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS,
	};
	use windows_sys::Win32::Devices::Properties::{
		DEVPKEY_Device_BusReportedDeviceDesc, DEVPKEY_Device_ContainerId, DEVPKEY_Device_DeviceDesc,
		DEVPKEY_Device_FriendlyName, DEVPKEY_Device_InstanceId,
	};
	use windows_sys::Win32::Foundation::DEVPROPKEY;
	let iface = wide(path);
	let iface_prop = |key: &DEVPROPKEY| -> Option<Vec<u8>> {
		let mut ty = 0u32;
		let mut buf = vec![0u8; 1024];
		let mut len = buf.len() as u32;
		// SAFETY: `iface` is NUL-terminated; buffer and size are valid.
		let r = unsafe { CM_Get_Device_Interface_PropertyW(iface.as_ptr(), key, &mut ty, buf.as_mut_ptr(), &mut len, 0) };
		(r == CR_SUCCESS).then(|| {
			buf.truncate(len as usize);
			buf
		})
	};
	let Some(id) = iface_prop(&DEVPKEY_Device_InstanceId) else {
		return (None, None);
	};
	let id: Vec<u16> = id.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
	let mut inst = 0u32;
	// SAFETY: `id` is the NUL-terminated instance id CfgMgr returned.
	if unsafe { CM_Locate_DevNodeW(&mut inst, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) } != CR_SUCCESS {
		return (None, None);
	}
	let node_prop = |key: &DEVPROPKEY| -> Option<Vec<u8>> {
		let mut ty = 0u32;
		let mut buf = vec![0u8; 1024];
		let mut len = buf.len() as u32;
		// SAFETY: buffer and size are valid.
		let r = unsafe { CM_Get_DevNode_PropertyW(inst, key, &mut ty, buf.as_mut_ptr(), &mut len, 0) };
		(r == CR_SUCCESS).then(|| {
			buf.truncate(len as usize);
			buf
		})
	};
	let text = |b: Vec<u8>| {
		let w: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
		let s = from_wide(&w).trim().to_string();
		(!s.is_empty()).then_some(s)
	};
	let container = node_prop(&DEVPKEY_Device_ContainerId).and_then(|b| {
		let g: [u8; 16] = b.get(..16)?.try_into().ok()?;
		let d1 = u32::from_le_bytes([g[0], g[1], g[2], g[3]]) as u128;
		let d2 = u16::from_le_bytes([g[4], g[5]]) as u128;
		let d3 = u16::from_le_bytes([g[6], g[7]]) as u128;
		let d4 = u64::from_be_bytes(g[8..16].try_into().ok()?) as u128;
		Some(d1 << 96 | d2 << 80 | d3 << 64 | d4)
	});
	let name = [&DEVPKEY_Device_BusReportedDeviceDesc, &DEVPKEY_Device_FriendlyName, &DEVPKEY_Device_DeviceDesc]
		.into_iter()
		.find_map(|k| node_prop(k).and_then(text));
	(container, name)
}

/// The interface path without `\\?\`, upper case — the form `hwid_matches` compares.
fn norm_path(p: &str) -> String {
	let p = p.strip_prefix(r"\\?\").or_else(|| p.strip_prefix(r"\??\")).unwrap_or(p);
	p.to_ascii_uppercase()
}

/// Remote Desktop's and other software (non-physical) keyboards / mice, and the pseudo
/// entries that are no device interface at all ("Microsoft Mouse RID", no `#`).
fn virtual_device(norm: &str) -> bool {
	!norm.contains('#') || norm.starts_with("ROOT#") || norm.starts_with("SWD#") || norm.contains("RDP_")
}

/// The container of non-removable devices ("this computer"): a laptop's keyboard, touchpad and
/// the vendor's hotkey / virtual HID devices. Their HID names are generic or placeholders
/// ("HIDI2C Device", "UMDF Virtual hidmini device Product string"), so each kind is listed once
/// as the built-in keyboard / mouse.
const COMPUTER_CONTAINER: u128 = 0x00000000_0000_0000_ffff_ffffffffffff;

fn build(handles: Vec<(isize, u32)>, gen: u64) -> Table {
	let mut devs: Vec<RawDev> = Vec::new();
	let mut paths: Vec<(isize, String)> = Vec::new();
	for &(h, ty) in &handles {
		let Some(path) = device_path(h) else { continue };
		let norm = norm_path(&path);
		if virtual_device(&norm) {
			continue;
		}
		let (container, node_name) = devnode_info(&path);
		let kind = if ty == 1 { "keyboard" } else { "mouse" };
		let name = if container == Some(COMPUTER_CONTAINER) {
			if ty == 1 { "Built-in keyboard" } else { "Built-in touchpad / mouse" }.to_string()
		} else {
			if norm.starts_with("HID#") { hid_product(&path) } else { None }.or(node_name).unwrap_or_default()
		};
		devs.push(RawDev { id: norm.clone(), group: container.map(|c| format!("{c:032x}")).unwrap_or_default(), name, kind });
		paths.push((h, norm));
	}
	let assigned = assign_keys(devs);
	let key_of: HashMap<&str, (&str, &'static str)> =
		assigned.iter().map(|(id, key, kind)| (id.as_str(), (key.as_str(), *kind))).collect();
	let mut by_handle = HashMap::new();
	for (h, norm) in &paths {
		if let Some((key, kind)) = key_of.get(norm.as_str()) {
			by_handle.insert(*h, (key.to_string(), *kind));
		}
	}
	let mut sorted: Vec<isize> = handles.iter().map(|(h, _)| *h).collect();
	sorted.sort_unstable();
	Table {
		handles: sorted,
		by_handle,
		by_path: assigned.iter().map(|(id, key, kind)| (id.clone(), key.clone(), *kind)).collect(),
		list: key_list(&assigned),
		gen,
	}
}

/// The device table, re-listed if a second has passed (or `force`) and the handle set moved.
pub(super) fn table(force: bool) -> Arc<Table> {
	let cur = TABLE.lock().unwrap_or_else(|e| e.into_inner()).clone();
	{
		let mut checked = CHECKED.lock().unwrap_or_else(|e| e.into_inner());
		// A forced check (an unknown handle on the input path) still waits a quarter second:
		// a filtered-out device (Remote Desktop's mouse) would otherwise re-list on every event.
		let every = if force { RECHECK / 4 } else { RECHECK };
		let due = checked.map_or(true, |t| t.elapsed() >= every);
		if let (Some(t), false) = (&cur, due) {
			return t.clone();
		}
		*checked = Some(Instant::now());
	}
	let handles = raw_handles();
	let mut sorted: Vec<isize> = handles.iter().map(|(h, _)| *h).collect();
	sorted.sort_unstable();
	if let Some(t) = &cur {
		if t.handles == sorted {
			return t.clone();
		}
	}
	let gen = cur.as_ref().map_or(1, |t| t.gen + 1);
	let t = Arc::new(build(handles, gen));
	tracing::info!(devices = ?t.list, "kbd: keyboard / mouse list (split per-device routing)");
	*TABLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(t.clone());
	t
}

/// Every physical keyboard / mouse: (key, "keyboard" | "mouse").
pub(super) fn devices() -> Vec<(String, &'static str)> {
	table(false).list.clone()
}

/// The device key of a Raw Input device handle (a new handle re-lists the devices).
pub(super) fn key_of_handle(h: isize) -> Option<String> {
	let t = table(false);
	if let Some((k, _)) = t.by_handle.get(&h) {
		return Some(k.clone());
	}
	table(true).by_handle.get(&h).map(|(k, _)| k.clone())
}

/// Key and kind of a Raw Input device handle (the device test).
pub(super) fn entry_of_handle(h: isize) -> Option<(String, &'static str)> {
	let t = table(false);
	if let Some(e) = t.by_handle.get(&h) {
		return Some(e.clone());
	}
	table(true).by_handle.get(&h).cloned()
}

/// The key of the `nth` interface of `kind` whose path matches these hardware ids (two
/// identical devices: Interception's index order and the path order are assumed alike).
pub(super) fn key_of_hwids(t: &Table, hwids: &[String], kind: &str, nth: usize) -> Option<String> {
	let mut cands: Vec<&String> = t
		.by_path
		.iter()
		.filter(|(p, _, k)| *k == kind && super::devkeys::hwid_matches(hwids, p))
		.map(|(_, key, _)| key)
		.collect();
	cands.dedup();
	cands.get(nth.min(cands.len().saturating_sub(1))).map(|k| (*k).clone())
}

#[cfg(test)]
mod tests {
	/// Lists this machine's keyboards / mice (`cargo test -p pulsar-tauri --lib list_this_machines -- --ignored --nocapture`).
	#[test]
	#[ignore = "reads the real devices"]
	fn list_this_machines_devices() {
		for (h, _) in super::raw_handles() {
			println!("{h:#x} {:?}", super::device_path(h));
		}
		let t = super::table(true);
		println!("{:#?}", t.list);
		assert!(t.list.iter().all(|(_, k)| *k == "keyboard" || *k == "mouse"));
	}
}
