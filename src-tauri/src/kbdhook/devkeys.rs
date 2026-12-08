//! Per-device keyboard / mouse keys for the split screen's per-pane assignment (`set_kbm_lock`),
//! shared by the Windows (Raw Input) and macOS (IOHIDManager) device lists. Pure: no OS calls,
//! unit-tested everywhere. Linux keys its evdev devices by kernel name (`linux.rs dev_key_of`).
//!
//! A key is the device's readable name ("Logitech G915", "Apple Internal Keyboard / Trackpad"):
//! it is what the set-up screen shows, and the lock map stores it. Rules:
//! - One physical device = one key per kind. A keyboard often has several keyboard interfaces
//!   (N-key rollover, a macro interface) that the OS lists apart; they share a `group` (the
//!   Windows container id, the macOS location id) and get one key, so locking the keyboard
//!   locks all of its interfaces.
//! - A receiver / combo device that is both a keyboard and a mouse lists once per kind under
//!   the same name; when the two kinds share a name the kind is added ("USB Receiver (mouse)")
//!   so the two keys differ.
//! - Two devices with the same name: the later one (by `id` order: interface path, location)
//!   gets " (2)", the next " (3)"... — stable while the same devices stay plugged in.

/// One OS-level device interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RawDev {
	/// Unique and stable for this interface (Windows interface path, macOS location id).
	pub id: String,
	/// Interfaces of one physical device share this (container id); empty = the `id` alone.
	pub group: String,
	/// Readable name; empty = unknown (a generic name per kind is used).
	pub name: String,
	/// "keyboard" or "mouse".
	pub kind: &'static str,
}

/// The fallback name of a device whose name is unknown.
fn generic(kind: &str) -> &'static str {
	if kind == "mouse" {
		"Mouse"
	} else {
		"Keyboard"
	}
}

/// Assign every interface its device key. Returns `(id, key, kind)` for each input interface,
/// in `id` order.
pub(crate) fn assign_keys(mut devs: Vec<RawDev>) -> Vec<(String, String, &'static str)> {
	devs.sort_by(|a, b| a.id.cmp(&b.id));
	devs.dedup_by(|a, b| a.id == b.id);
	// Groups (kind, group) in order of their first member.
	struct Group {
		kind: &'static str,
		group: String,
		name: String,
		members: Vec<String>,
	}
	let mut groups: Vec<Group> = Vec::new();
	for d in &devs {
		let g = if d.group.is_empty() { format!("id:{}", d.id) } else { d.group.clone() };
		let name = d.name.trim().to_string();
		match groups.iter_mut().find(|x| x.kind == d.kind && x.group == g) {
			Some(x) => {
				if x.name.is_empty() {
					x.name = name;
				}
				x.members.push(d.id.clone());
			}
			None => groups.push(Group { kind: d.kind, group: g, name, members: vec![d.id.clone()] }),
		}
	}
	for g in groups.iter_mut() {
		if g.name.is_empty() {
			g.name = generic(g.kind).to_string();
		}
	}
	// A name used by both kinds gets the kind added (each kind's list stays readable).
	let names: Vec<String> = groups.iter().map(|g| g.name.clone()).collect();
	let kinds_of = |n: &str| {
		let mut k: Vec<&str> = groups.iter().filter(|g| g.name == n).map(|g| g.kind).collect();
		k.sort();
		k.dedup();
		k.len()
	};
	let mut base: Vec<String> = Vec::with_capacity(groups.len());
	for (i, g) in groups.iter().enumerate() {
		base.push(if kinds_of(&names[i]) > 1 { format!("{} ({})", g.name, g.kind) } else { g.name.clone() });
	}
	// Numeric suffixes for the remaining duplicates; every key ends up unique.
	let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
	let mut keys: Vec<String> = Vec::with_capacity(groups.len());
	for b in &base {
		let mut key = b.clone();
		let mut n = 2;
		while used.contains(&key) {
			key = format!("{b} ({n})");
			n += 1;
		}
		used.insert(key.clone());
		keys.push(key);
	}
	let mut out: Vec<(String, String, &'static str)> = Vec::new();
	for (g, key) in groups.iter().zip(keys) {
		for m in &g.members {
			out.push((m.clone(), key.clone(), g.kind));
		}
	}
	out.sort_by(|a, b| a.0.cmp(&b.0));
	out
}

/// The device list the UI gets: each key once, with its kind, in a stable order.
pub(crate) fn key_list(assigned: &[(String, String, &'static str)]) -> Vec<(String, &'static str)> {
	let mut out: Vec<(String, &'static str)> = Vec::new();
	for (_, key, kind) in assigned {
		if !out.iter().any(|(k, _)| k == key) {
			out.push((key.clone(), kind));
		}
	}
	out
}

/// The session a device's input goes to: its lock owner while the screen is split, otherwise
/// `None` = the default (focused) session — the same rule as Linux `kbm_route`.
pub(crate) fn route_owner(split_panes: usize, lock_owner: Option<u64>) -> Option<u64> {
	if split_panes > 1 {
		lock_owner
	} else {
		None
	}
}

/// Per-device routing is on: the screen is split and at least one keyboard / mouse is locked
/// to a pane. Off, every capture path behaves exactly as without per-device routing.
pub(crate) fn routing_active(split_panes: usize, any_lock: bool) -> bool {
	split_panes > 1 && any_lock
}

/// One of an Interception device's hardware ids (`HID\VID_046D&PID_C52B&REV_1203&MI_00&Col01`,
/// `ACPI\PNP0303`) in the form of a Raw Input interface path (`HID#VID_046D&PID_C52B&MI_00&COL01`):
/// upper case, `\` → `#`, the `REV_xxxx` part dropped (paths carry none). `*PNP0303`-style
/// compatible ids give `None`.
fn hwid_prefix(hwid: &str) -> Option<String> {
	let h = hwid.trim();
	if h.is_empty() || h.starts_with('*') {
		return None;
	}
	let up = h.to_ascii_uppercase().replace('\\', "#");
	let parts: Vec<&str> = up.split('&').filter(|p| !p.starts_with("REV_")).collect();
	Some(parts.join("&"))
}

/// An Interception device (its hardware ids) is the Raw Input interface at `norm_path`
/// (without `\\?\`, upper case): the path starts with one of the ids, followed by `#`.
pub(crate) fn hwid_matches(hwids: &[String], norm_path: &str) -> bool {
	hwids.iter().filter_map(|h| hwid_prefix(h)).any(|p| {
		norm_path.len() > p.len() && norm_path.starts_with(&p) && norm_path.as_bytes()[p.len()] == b'#'
	})
}

/// A REG_MULTI_SZ (UTF-16, NUL-separated, double-NUL-terminated) as strings.
pub(crate) fn parse_multi_sz(w: &[u16]) -> Vec<String> {
	w.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

/// Windows, per-device keyboard routing through Raw Input: a key the LL hooks must still
/// swallow (the OS acts on it before any window sees it — Win, Alt+Tab, Alt+Esc, Ctrl+Esc,
/// Alt+F4, Alt+Space). Every other key passes the hooks so Raw Input reports its device.
/// evdev codes; `alt` / `ctrl` = held now.
pub(crate) fn routed_system_key(evdev: u32, alt: bool, ctrl: bool) -> bool {
	matches!(evdev, 125 | 126) || (alt && matches!(evdev, 15 | 1 | 62 | 57)) || (ctrl && evdev == 1)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn interception_hardware_ids_match_raw_input_paths() {
		let usb = vec![
			r"HID\VID_046D&PID_C52B&REV_1211&MI_00&Col01".to_string(),
			r"HID\VID_046D&PID_C52B&MI_00&Col01".to_string(),
			r"HID\VID_046D&UP:0001_U:0006".to_string(),
		];
		assert!(hwid_matches(&usb, "HID#VID_046D&PID_C52B&MI_00&COL01#8&1A2B&0&0000#{884B96C3-56EF-11D1-BC8C-00A0C91405DD}"));
		// Another collection / interface of the same receiver is not this device.
		assert!(!hwid_matches(&usb, "HID#VID_046D&PID_C52B&MI_00&COL02#8&1A2B&0&0001#{X}"));
		assert!(!hwid_matches(&usb, "HID#VID_046D&PID_C52B&MI_01#8&3C&0&0000#{X}"));
		let ps2 = vec![r"ACPI\VEN_PNP&DEV_0303".to_string(), r"ACPI\PNP0303".to_string(), "*PNP0303".to_string()];
		assert!(hwid_matches(&ps2, r"ACPI#PNP0303#4&2A&0#{884B96C3-56EF-11D1-BC8C-00A0C91405DD}"));
		assert!(!hwid_matches(&ps2, r"ACPI#PNP03031#4&2A&0#{X}"));
		let bt = vec![r"HID\{00001124-0000-1000-8000-00805f9b34fb}_VID&0002046d_PID&b35b&Col01".to_string()];
		assert!(hwid_matches(&bt, "HID#{00001124-0000-1000-8000-00805F9B34FB}_VID&0002046D_PID&B35B&COL01#9&1&0#{X}"));
		assert!(!hwid_matches(&[], "HID#X#Y"));
	}

	#[test]
	fn multi_sz_splits_on_nuls() {
		let w: Vec<u16> = "A\\B\0C\0\0".encode_utf16().collect();
		assert_eq!(parse_multi_sz(&w), vec!["A\\B".to_string(), "C".to_string()]);
		assert!(parse_multi_sz(&[0, 0]).is_empty());
	}

	#[test]
	fn only_os_handled_keys_stay_in_the_hook_while_routing() {
		assert!(routed_system_key(125, false, false)); // Win
		assert!(routed_system_key(15, true, false)); // Alt+Tab
		assert!(routed_system_key(62, true, false)); // Alt+F4
		assert!(routed_system_key(1, false, true)); // Ctrl+Esc
		assert!(!routed_system_key(15, false, false)); // Tab
		assert!(!routed_system_key(30, true, true)); // Ctrl+Alt+A
		assert!(!routed_system_key(56, false, false)); // Alt itself
	}

	fn d(id: &str, group: &str, name: &str, kind: &'static str) -> RawDev {
		RawDev { id: id.into(), group: group.into(), name: name.into(), kind }
	}

	#[test]
	fn interfaces_of_one_device_share_a_key() {
		let out = assign_keys(vec![
			d("hid#1&mi_00", "c1", "BlackWidow", "keyboard"),
			d("hid#1&mi_01", "c1", "", "keyboard"),
			d("hid#1&mi_02", "c1", "BlackWidow", "keyboard"),
		]);
		assert!(out.iter().all(|(_, k, _)| k == "BlackWidow"));
		assert_eq!(key_list(&out), vec![("BlackWidow".to_string(), "keyboard")]);
	}

	#[test]
	fn identical_devices_are_numbered_in_id_order() {
		let out = assign_keys(vec![
			d("b", "c2", "USB Keyboard", "keyboard"),
			d("a", "c1", "USB Keyboard", "keyboard"),
			d("c", "c3", "USB Keyboard", "keyboard"),
		]);
		let keys: Vec<_> = out.iter().map(|(id, k, _)| (id.as_str(), k.as_str())).collect();
		assert_eq!(keys, vec![("a", "USB Keyboard"), ("b", "USB Keyboard (2)"), ("c", "USB Keyboard (3)")]);
	}

	#[test]
	fn a_name_shared_by_both_kinds_gets_the_kind() {
		let out = assign_keys(vec![
			d("k", "rx", "USB Receiver", "keyboard"),
			d("m", "rx", "USB Receiver", "mouse"),
			d("z", "other", "G502", "mouse"),
		]);
		assert_eq!(
			key_list(&out),
			vec![
				("USB Receiver (keyboard)".to_string(), "keyboard"),
				("USB Receiver (mouse)".to_string(), "mouse"),
				("G502".to_string(), "mouse")
			]
		);
	}

	#[test]
	fn unknown_names_fall_back_per_kind_and_never_collide() {
		let out = assign_keys(vec![
			d("1", "", "", "keyboard"),
			d("2", "", "", "keyboard"),
			d("3", "", "Keyboard (2)", "keyboard"),
			d("4", "", " ", "mouse"),
		]);
		let keys: Vec<_> = out.iter().map(|(_, k, _)| k.as_str()).collect();
		// The second unknown keyboard took "Keyboard (2)" first; the device really named so is
		// numbered on top of it — odd, but unique.
		assert_eq!(keys, vec!["Keyboard", "Keyboard (2)", "Keyboard (2) (2)", "Mouse"]);
		let mut uniq = keys.clone();
		uniq.sort();
		uniq.dedup();
		assert_eq!(uniq.len(), keys.len());
	}

	#[test]
	fn duplicate_ids_are_listed_once() {
		let out = assign_keys(vec![d("x", "", "Kb", "keyboard"), d("x", "", "Kb", "keyboard")]);
		assert_eq!(out.len(), 1);
	}

	#[test]
	fn routing_only_while_split_with_a_lock() {
		assert_eq!(route_owner(1, Some(7)), None);
		assert_eq!(route_owner(2, Some(7)), Some(7));
		assert_eq!(route_owner(4, None), None);
		assert!(!routing_active(1, true));
		assert!(!routing_active(2, false));
		assert!(routing_active(2, true));
	}
}
