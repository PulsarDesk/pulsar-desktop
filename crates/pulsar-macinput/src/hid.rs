//! Per-device keyboards and mice (IOHIDManager) for the split screen's per-pane assignment.
//!
//! The event tap sees every key and mouse event but not which device sent it. IOHIDManager does:
//! it lists the keyboards (generic desktop / keyboard) and mice (generic desktop / mouse) and,
//! opened without seizing, reports every element value change with its device. The app
//! (src-tauri `kbdhook/mac.rs`) names the devices, and while a device is locked to a split pane
//! it forwards that device's HID values to the pane while the tap keeps swallowing the events
//! locally. Opening the manager needs the Input Monitoring permission (macOS asks once); until
//! it is granted [`devices`] is `None` and nothing is routed.
//!
//! Layout: the HID-value → wire mapping is pure and unit-tested everywhere; the IOKit layer is
//! macOS-only (a stub elsewhere).

use crate::Out;

/// What a device is listed as (one IOHIDDevice may be both).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
	Keyboard,
	Mouse,
}

/// One HID device the manager matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidDev {
	/// The `IOHIDDeviceRef` (stable while the device stays connected).
	pub handle: usize,
	/// `kIOHIDLocationIDKey` (stable per port); 0 = unknown.
	pub location: u32,
	/// `kIOHIDProductKey` ("Apple Internal Keyboard / Trackpad", "G502"); may be empty.
	pub product: String,
	pub keyboard: bool,
	pub mouse: bool,
}

/// One input value from a device, already in the wire's terms.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HidInput {
	pub handle: usize,
	pub kind: Kind,
	pub out: Out,
}

/// HID keyboard usage (page 0x07) → evdev code (the wire's key space), after the Linux kernel's
/// `hid_keyboard[]` table. `None`: no key (rollover / reserved) or none the host knows.
pub fn usage_to_evdev(usage: u32) -> Option<u32> {
	Some(match usage {
		0x04..=0x1D => [30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44]
			[(usage - 0x04) as usize],
		0x1E..=0x26 => 2 + (usage - 0x1E), // 1..9
		0x27 => 11,                        // 0
		0x28 => 28,                        // Enter
		0x29 => 1,                         // Esc
		0x2A => 14,                        // Backspace
		0x2B => 15,                        // Tab
		0x2C => 57,                        // Space
		0x2D => 12,                        // -
		0x2E => 13,                        // =
		0x2F => 26,                        // [
		0x30 => 27,                        // ]
		0x31 => 43,                        // \
		0x32 => 43,                        // non-US # (same position as \)
		0x33 => 39,                        // ;
		0x34 => 40,                        // '
		0x35 => 41,                        // `
		0x36 => 51,                        // ,
		0x37 => 52,                        // .
		0x38 => 53,                        // /
		0x39 => 58,                        // Caps Lock
		0x3A..=0x45 => [59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88][(usage - 0x3A) as usize], // F1..F12
		0x46 => 99,  // Print Screen
		0x47 => 70,  // Scroll Lock
		0x48 => 119, // Pause
		0x49 => 110, // Insert
		0x4A => 102, // Home
		0x4B => 104, // Page Up
		0x4C => 111, // Delete
		0x4D => 107, // End
		0x4E => 109, // Page Down
		0x4F => 106, // Right
		0x50 => 105, // Left
		0x51 => 108, // Down
		0x52 => 103, // Up
		0x53 => 69,  // Num Lock
		0x54 => 98,  // KP /
		0x55 => 55,  // KP *
		0x56 => 74,  // KP -
		0x57 => 78,  // KP +
		0x58 => 96,  // KP Enter
		0x59..=0x61 => [79, 80, 81, 75, 76, 77, 71, 72, 73][(usage - 0x59) as usize], // KP 1..9
		0x62 => 82,  // KP 0
		0x63 => 83,  // KP .
		0x64 => 86,  // non-US \ (ISO key left of Z)
		0x65 => 127, // Application / Menu
		0x67 => 117, // KP =
		0x68..=0x73 => 183 + (usage - 0x68), // F13..F24
		0x85 => 121, // KP , (Brazil)
		0x87 => 89,  // International1 (JIS Ro)
		0x88 => 93,  // International2 (Katakana/Hiragana)
		0x89 => 124, // International3 (Yen)
		0x8A => 92,  // International4 (Henkan)
		0x8B => 94,  // International5 (Muhenkan)
		0x90 => 122, // LANG1 (Hangeul)
		0x91 => 123, // LANG2 (Hanja)
		0xE0 => 29,  // Left Ctrl
		0xE1 => 42,  // Left Shift
		0xE2 => 56,  // Left Alt (Option)
		0xE3 => 125, // Left GUI (Command)
		0xE4 => 97,  // Right Ctrl
		0xE5 => 54,  // Right Shift
		0xE6 => 100, // Right Alt
		0xE7 => 126, // Right GUI
		_ => return None,
	})
}

/// One HID element value as wire input: keyboard keys (page 0x07), mouse X / Y / wheel
/// (page 0x01), horizontal wheel (consumer AC Pan, page 0x0C usage 0x238) and buttons 1..5
/// (page 0x09). Relative motion is the device's raw count (no acceleration, like Raw Input on
/// Windows); the wheel is a notch = 100 browser px (+y down, +x right).
pub fn value_to_out(page: u32, usage: u32, value: i64) -> Option<(Kind, Out)> {
	match (page, usage) {
		(0x07, u) => usage_to_evdev(u).map(|code| (Kind::Keyboard, Out::Key { code, down: value != 0 })),
		(0x01, 0x30) if value != 0 => Some((Kind::Mouse, Out::Relative { dx: value as f64, dy: 0.0 })),
		(0x01, 0x31) if value != 0 => Some((Kind::Mouse, Out::Relative { dx: 0.0, dy: value as f64 })),
		(0x01, 0x38) if value != 0 => Some((Kind::Mouse, Out::Scroll { dx: 0.0, dy: -(value as f64) * 100.0 })),
		(0x0C, 0x238) if value != 0 => Some((Kind::Mouse, Out::Scroll { dx: value as f64 * 100.0, dy: 0.0 })),
		// HID buttons 1 left, 2 right, 3 middle, 4 back, 5 forward → the wire's 0..4.
		(0x09, b @ 1..=5) => Some((Kind::Mouse, Out::Button { button: (b - 1) as u8, down: value != 0 })),
		_ => None,
	}
}

pub use os::{devices, set_activity, set_handler, start};

/// The routing callback (`set_handler`) and the device-test observer (`set_activity`): every
/// device value while set. Two separate slots, so the test never disturbs the routing.
pub type Handler = std::sync::Arc<dyn Fn(HidInput) + Send + Sync>;

#[cfg(not(target_os = "macos"))]
mod os {
	use super::{Handler, HidDev};
	/// No IOHIDManager here.
	pub fn start() {}
	pub fn devices() -> Option<(u64, Vec<HidDev>)> {
		None
	}
	pub fn set_handler(_h: Option<Handler>) {}
	pub fn set_activity(_h: Option<Handler>) {}
}

#[cfg(target_os = "macos")]
mod os {
	#![allow(non_upper_case_globals, non_snake_case)]
	use super::{value_to_out, Handler, HidDev, HidInput};
	use crate::sys::{
		kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFArrayRef, CFDictionaryKeyCallBacks,
		CFDictionaryRef, CFDictionaryValueCallBacks, CFRelease, CFRunLoopGetCurrent, CFRunLoopRef, CFRunLoopRun,
		CFStringCreateWithCString, CFStringRef, CFTypeRef,
	};
	use std::ffi::c_void;
	use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
	use std::sync::Mutex;

	type IOHIDManagerRef = *mut c_void;
	type IOHIDDeviceRef = *mut c_void;
	type IOHIDValueRef = *mut c_void;
	type IOHIDElementRef = *mut c_void;
	type IOReturn = i32;
	type IOHIDDeviceCallback =
		unsafe extern "C" fn(context: *mut c_void, result: IOReturn, sender: *mut c_void, device: IOHIDDeviceRef);
	type IOHIDValueCallback =
		unsafe extern "C" fn(context: *mut c_void, result: IOReturn, sender: *mut c_void, value: IOHIDValueRef);

	const kCFStringEncodingUTF8: u32 = 0x0800_0100;
	const kCFNumberSInt32Type: isize = 3;

	#[link(name = "CoreFoundation", kind = "framework")]
	extern "C" {
		static kCFRunLoopDefaultMode: CFStringRef;
		static kCFTypeArrayCallBacks: [usize; 5];
		fn CFNumberCreate(allocator: CFTypeRef, the_type: isize, value_ptr: *const c_void) -> CFTypeRef;
		fn CFDictionaryCreate(
			allocator: CFTypeRef,
			keys: *const *const c_void,
			values: *const *const c_void,
			num_values: isize,
			key_callbacks: *const CFDictionaryKeyCallBacks,
			value_callbacks: *const CFDictionaryValueCallBacks,
		) -> CFDictionaryRef;
		fn CFArrayCreate(
			allocator: CFTypeRef,
			values: *const *const c_void,
			num_values: isize,
			callbacks: *const [usize; 5],
		) -> CFArrayRef;
		fn CFGetTypeID(cf: CFTypeRef) -> usize;
		fn CFStringGetTypeID() -> usize;
		fn CFNumberGetTypeID() -> usize;
		fn CFStringGetCString(s: CFStringRef, buffer: *mut std::ffi::c_char, size: isize, encoding: u32) -> u8;
		fn CFNumberGetValue(number: CFTypeRef, the_type: isize, value_ptr: *mut c_void) -> u8;
	}

	#[link(name = "IOKit", kind = "framework")]
	extern "C" {
		fn IOHIDManagerCreate(allocator: CFTypeRef, options: u32) -> IOHIDManagerRef;
		fn IOHIDManagerSetDeviceMatchingMultiple(manager: IOHIDManagerRef, multiple: CFArrayRef);
		fn IOHIDManagerRegisterDeviceMatchingCallback(
			manager: IOHIDManagerRef,
			callback: IOHIDDeviceCallback,
			context: *mut c_void,
		);
		fn IOHIDManagerRegisterDeviceRemovalCallback(
			manager: IOHIDManagerRef,
			callback: IOHIDDeviceCallback,
			context: *mut c_void,
		);
		fn IOHIDManagerRegisterInputValueCallback(
			manager: IOHIDManagerRef,
			callback: IOHIDValueCallback,
			context: *mut c_void,
		);
		fn IOHIDManagerScheduleWithRunLoop(manager: IOHIDManagerRef, run_loop: CFRunLoopRef, mode: CFStringRef);
		fn IOHIDManagerOpen(manager: IOHIDManagerRef, options: u32) -> IOReturn;
		fn IOHIDDeviceGetProperty(device: IOHIDDeviceRef, key: CFStringRef) -> CFTypeRef;
		fn IOHIDDeviceConformsTo(device: IOHIDDeviceRef, usage_page: u32, usage: u32) -> u8;
		fn IOHIDValueGetElement(value: IOHIDValueRef) -> IOHIDElementRef;
		fn IOHIDValueGetIntegerValue(value: IOHIDValueRef) -> isize;
		fn IOHIDElementGetUsagePage(element: IOHIDElementRef) -> u32;
		fn IOHIDElementGetUsage(element: IOHIDElementRef) -> u32;
		fn IOHIDElementGetDevice(element: IOHIDElementRef) -> IOHIDDeviceRef;
	}

	/// The manager thread runs (started once per run, see `start`).
	static RUNNING: AtomicBool = AtomicBool::new(false);
	/// `IOHIDManagerOpen` succeeded (Input Monitoring granted).
	static OPEN: AtomicBool = AtomicBool::new(false);
	/// When the last start attempt failed (a later `start` retries after a while: the user may
	/// have granted Input Monitoring meanwhile).
	static FAILED_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
	/// Bumped on every device arrival / removal.
	static GEN: AtomicU64 = AtomicU64::new(1);
	static DEVICES: Mutex<Vec<HidDev>> = Mutex::new(Vec::new());
	static HANDLER: Mutex<Option<Handler>> = Mutex::new(None);
	static ACTIVITY: Mutex<Option<Handler>> = Mutex::new(None);

	fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
		m.lock().unwrap_or_else(|e| e.into_inner())
	}

	fn cfstr(s: &std::ffi::CStr) -> CFStringRef {
		// SAFETY: a NUL-terminated UTF-8 string.
		unsafe { CFStringCreateWithCString(std::ptr::null(), s.as_ptr(), kCFStringEncodingUTF8) }
	}

	unsafe fn prop_string(dev: IOHIDDeviceRef, key: &std::ffi::CStr) -> String {
		let k = cfstr(key);
		let v = IOHIDDeviceGetProperty(dev, k);
		CFRelease(k);
		if v.is_null() || CFGetTypeID(v) != CFStringGetTypeID() {
			return String::new();
		}
		let mut buf = [0 as std::ffi::c_char; 256];
		if CFStringGetCString(v, buf.as_mut_ptr(), buf.len() as isize, kCFStringEncodingUTF8) == 0 {
			return String::new();
		}
		std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy().trim().to_string()
	}

	unsafe fn prop_u32(dev: IOHIDDeviceRef, key: &std::ffi::CStr) -> u32 {
		let k = cfstr(key);
		let v = IOHIDDeviceGetProperty(dev, k);
		CFRelease(k);
		if v.is_null() || CFGetTypeID(v) != CFNumberGetTypeID() {
			return 0;
		}
		let mut n: i32 = 0;
		CFNumberGetValue(v, kCFNumberSInt32Type, &mut n as *mut i32 as *mut c_void);
		n as u32
	}

	unsafe extern "C" fn device_added(_ctx: *mut c_void, _res: IOReturn, _sender: *mut c_void, dev: IOHIDDeviceRef) {
		let d = HidDev {
			handle: dev as usize,
			location: prop_u32(dev, c"LocationID"),
			product: prop_string(dev, c"Product"),
			keyboard: IOHIDDeviceConformsTo(dev, 0x01, 0x06) != 0,
			mouse: IOHIDDeviceConformsTo(dev, 0x01, 0x02) != 0,
		};
		let mut list = lock(&DEVICES);
		list.retain(|x| x.handle != d.handle);
		list.push(d);
		GEN.fetch_add(1, SeqCst);
	}

	unsafe extern "C" fn device_removed(_ctx: *mut c_void, _res: IOReturn, _sender: *mut c_void, dev: IOHIDDeviceRef) {
		lock(&DEVICES).retain(|x| x.handle != dev as usize);
		GEN.fetch_add(1, SeqCst);
	}

	unsafe extern "C" fn value_changed(_ctx: *mut c_void, _res: IOReturn, _sender: *mut c_void, value: IOHIDValueRef) {
		let handler = lock(&HANDLER).clone();
		let activity = lock(&ACTIVITY).clone();
		if handler.is_none() && activity.is_none() {
			return;
		}
		let el = IOHIDValueGetElement(value);
		if el.is_null() {
			return;
		}
		let Some((kind, out)) =
			value_to_out(IOHIDElementGetUsagePage(el), IOHIDElementGetUsage(el), IOHIDValueGetIntegerValue(value) as i64)
		else {
			return;
		};
		let input = HidInput { handle: IOHIDElementGetDevice(el) as usize, kind, out };
		if let Some(a) = activity {
			a(input);
		}
		if let Some(h) = handler {
			h(input);
		}
	}

	/// A matching dictionary `{DeviceUsagePage: page, DeviceUsage: usage}`.
	unsafe fn matching(page: i32, usage: i32) -> CFDictionaryRef {
		let keys = [cfstr(c"DeviceUsagePage"), cfstr(c"DeviceUsage")];
		let vals = [
			CFNumberCreate(std::ptr::null(), kCFNumberSInt32Type, &page as *const i32 as *const c_void),
			CFNumberCreate(std::ptr::null(), kCFNumberSInt32Type, &usage as *const i32 as *const c_void),
		];
		let d = CFDictionaryCreate(
			std::ptr::null(),
			keys.as_ptr() as *const *const c_void,
			vals.as_ptr() as *const *const c_void,
			2,
			&kCFTypeDictionaryKeyCallBacks,
			&kCFTypeDictionaryValueCallBacks,
		);
		for k in keys {
			CFRelease(k);
		}
		for v in vals {
			CFRelease(v);
		}
		d
	}

	/// Start the manager thread (idempotent; a failed open is retried after 10 s).
	pub fn start() {
		if RUNNING.load(SeqCst) {
			return;
		}
		if lock(&FAILED_AT).is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(10)) {
			return;
		}
		if RUNNING.swap(true, SeqCst) {
			return;
		}
		let spawned = std::thread::Builder::new().name("macinput-hid".into()).spawn(|| unsafe {
			let mgr = IOHIDManagerCreate(std::ptr::null(), 0);
			if mgr.is_null() {
				*lock(&FAILED_AT) = Some(std::time::Instant::now());
				RUNNING.store(false, SeqCst);
				return;
			}
			let dicts = [matching(0x01, 0x06), matching(0x01, 0x02)];
			let arr = CFArrayCreate(std::ptr::null(), dicts.as_ptr() as *const *const c_void, 2, &kCFTypeArrayCallBacks);
			IOHIDManagerSetDeviceMatchingMultiple(mgr, arr);
			CFRelease(arr);
			for d in dicts {
				CFRelease(d);
			}
			IOHIDManagerRegisterDeviceMatchingCallback(mgr, device_added, std::ptr::null_mut());
			IOHIDManagerRegisterDeviceRemovalCallback(mgr, device_removed, std::ptr::null_mut());
			IOHIDManagerRegisterInputValueCallback(mgr, value_changed, std::ptr::null_mut());
			IOHIDManagerScheduleWithRunLoop(mgr, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
			// kIOHIDOptionsTypeNone: shared, the system keeps getting the input. Without the Input
			// Monitoring permission this fails (kIOReturnNotPermitted) and macOS asks for it.
			let r = IOHIDManagerOpen(mgr, 0);
			if r != 0 {
				tracing::warn!(ret = format!("{r:#x}"), "macOS: IOHIDManagerOpen failed (Input Monitoring not granted?) — keyboards / mice follow the selected screen");
				CFRelease(mgr as CFTypeRef);
				*lock(&FAILED_AT) = Some(std::time::Instant::now());
				RUNNING.store(false, SeqCst);
				return;
			}
			OPEN.store(true, SeqCst);
			tracing::info!("macOS: HID manager open (split per-device keyboards / mice)");
			CFRunLoopRun();
		});
		if spawned.is_err() {
			RUNNING.store(false, SeqCst);
		}
	}

	/// The matched devices and their list generation; `None` until the manager is open.
	pub fn devices() -> Option<(u64, Vec<HidDev>)> {
		start();
		OPEN.load(SeqCst).then(|| (GEN.load(SeqCst), lock(&DEVICES).clone()))
	}

	/// Set (device test on) / clear the activity observer.
	pub fn set_activity(h: Option<Handler>) {
		if h.is_some() {
			start();
		}
		*lock(&ACTIVITY) = h;
	}

	/// Set (routing on) / clear the value handler.
	pub fn set_handler(h: Option<Handler>) {
		if h.is_some() {
			start();
		}
		*lock(&HANDLER) = h;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn keyboard_usages_map_to_evdev() {
		assert_eq!(usage_to_evdev(0x04), Some(30)); // A
		assert_eq!(usage_to_evdev(0x1D), Some(44)); // Z
		assert_eq!(usage_to_evdev(0x1E), Some(2)); // 1
		assert_eq!(usage_to_evdev(0x27), Some(11)); // 0
		assert_eq!(usage_to_evdev(0x45), Some(88)); // F12
		assert_eq!(usage_to_evdev(0x52), Some(103)); // Up
		assert_eq!(usage_to_evdev(0x61), Some(73)); // KP 9
		assert_eq!(usage_to_evdev(0x73), Some(194)); // F24
		assert_eq!(usage_to_evdev(0xE3), Some(125)); // Left Command → Meta
		assert_eq!(usage_to_evdev(0xE6), Some(100)); // Right Option → Right Alt
		assert_eq!(usage_to_evdev(0x01), None); // ErrorRollOver
		assert_eq!(usage_to_evdev(0xFFFF_FFFF), None);
	}

	#[test]
	fn the_letter_row_matches_the_evdev_order() {
		// Q W E R T Y = HID 0x14 0x1A 0x08 0x15 0x17 0x1C → evdev 16..21.
		let qwerty: Vec<u32> = [0x14, 0x1A, 0x08, 0x15, 0x17, 0x1C].iter().map(|&u| usage_to_evdev(u).unwrap()).collect();
		assert_eq!(qwerty, vec![16, 17, 18, 19, 20, 21]);
	}

	#[test]
	fn mouse_values_become_wire_events() {
		assert_eq!(value_to_out(0x01, 0x30, -3), Some((Kind::Mouse, Out::Relative { dx: -3.0, dy: 0.0 })));
		assert_eq!(value_to_out(0x01, 0x31, 5), Some((Kind::Mouse, Out::Relative { dx: 0.0, dy: 5.0 })));
		assert_eq!(value_to_out(0x01, 0x30, 0), None);
		assert_eq!(value_to_out(0x01, 0x38, 1), Some((Kind::Mouse, Out::Scroll { dx: 0.0, dy: -100.0 })));
		assert_eq!(value_to_out(0x0C, 0x238, -1), Some((Kind::Mouse, Out::Scroll { dx: -100.0, dy: 0.0 })));
		assert_eq!(value_to_out(0x09, 1, 1), Some((Kind::Mouse, Out::Button { button: 0, down: true })));
		assert_eq!(value_to_out(0x09, 5, 0), Some((Kind::Mouse, Out::Button { button: 4, down: false })));
		assert_eq!(value_to_out(0x09, 6, 1), None);
		assert_eq!(value_to_out(0x07, 0x04, 1), Some((Kind::Keyboard, Out::Key { code: 30, down: true })));
	}
}
