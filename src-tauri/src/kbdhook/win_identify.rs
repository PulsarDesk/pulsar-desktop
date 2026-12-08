//! Windows side of the split set-up's device test (`kbdhook::input_identify`): which keyboard /
//! mouse just sent input, by its `win_devices` key.
//!
//! A message-only window on its own thread takes the keyboard and mouse Raw Input
//! (`RIDEV_INPUTSINK`). Raw Input has ONE target window per usage per process, so while the test
//! runs it holds the registrations the capture's hook_thread window may have had (relative mouse
//! for pointer-locked games, per-device routing): every event is first handed to the capture's
//! own handling (`imp::raw_input`), then reported. At the end the registrations go back — to
//! hook_thread's window if it (still) wants them, else to whatever was registered before the
//! test (snapshot), else removed. The capture does not register while the test holds them
//! (`owns_raw`).
//!
//! It only observes. Input a hook or the Interception driver swallows never reaches Raw Input:
//! the Interception capture thread reports its strokes itself (imp.rs `capture_thread`); keys
//! swallowed by the LL keyboard hook while control is engaged (no Interception) are not seen.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::Input::{
	GetRegisteredRawInputDevices, RegisterRawInputDevices, RAWINPUTDEVICE, RIDEV_INPUTSINK, RIDEV_REMOVE,
	RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
};

/// The test thread runs.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// Its thread id (WM_QUIT target).
static TID: AtomicU32 = AtomicU32::new(0);
/// The test's window holds the keyboard + mouse Raw Input registrations.
static OWNS: AtomicBool = AtomicBool::new(false);
/// What was registered for (usage, flags, target window) before the test, usages 2 and 6.
static SNAPSHOT: Mutex<Vec<(u16, u32, isize)>> = Mutex::new(Vec::new());

/// The test's window holds the Raw Input registrations (the capture must not take them).
pub(super) fn owns_raw() -> bool {
	OWNS.load(SeqCst)
}

pub(super) fn start() {
	if RUNNING.swap(true, SeqCst) {
		return;
	}
	let spawned = std::thread::Builder::new().name("input-identify".into()).spawn(|| unsafe { run() });
	if spawned.is_err() {
		RUNNING.store(false, SeqCst);
	}
}

pub(super) fn stop() {
	let tid = TID.load(SeqCst);
	if tid != 0 {
		// SAFETY: a plain message to the test's own thread.
		unsafe {
			windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
				tid,
				windows_sys::Win32::UI::WindowsAndMessaging::WM_QUIT,
				0,
				0,
			)
		};
	}
}

/// The process' current keyboard / mouse registrations.
unsafe fn snapshot() -> Vec<(u16, u32, isize)> {
	let sz = std::mem::size_of::<RAWINPUTDEVICE>() as u32;
	let mut n = 0u32;
	GetRegisteredRawInputDevices(std::ptr::null_mut(), &mut n, sz);
	if n == 0 {
		return Vec::new();
	}
	let mut v: Vec<RAWINPUTDEVICE> = Vec::with_capacity(n as usize);
	let got = GetRegisteredRawInputDevices(v.as_mut_ptr(), &mut n, sz);
	if got == u32::MAX {
		return Vec::new();
	}
	v.set_len(got as usize);
	v.iter()
		.filter(|r| r.usUsagePage == 0x01 && (r.usUsage == 0x02 || r.usUsage == 0x06))
		.map(|r| (r.usUsage, r.dwFlags, r.hwndTarget as isize))
		.collect()
}

unsafe fn register(usage: u16, flags: u32, hwnd: isize) -> bool {
	let rid = RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: usage, dwFlags: flags, hwndTarget: hwnd as HWND };
	RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) != 0
}

/// Give the registrations back (see the module doc for the order).
unsafe fn restore() {
	use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;
	let snap = std::mem::take(&mut *SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()));
	let hook = super::imp::raw_hook_hwnd();
	OWNS.store(false, SeqCst);
	for usage in [0x02u16, 0x06] {
		let hook_wants = hook != 0 && (usage == 0x02 || super::imp::raw_hook_wants_keyboard());
		let ok = if hook_wants {
			register(usage, RIDEV_INPUTSINK, hook)
		} else if let Some(&(_, flags, hwnd)) = snap
			.iter()
			.find(|(u, _, h)| *u == usage && *h != hook && (*h == 0 || IsWindow(*h as HWND) != 0))
		{
			register(usage, flags, hwnd)
		} else {
			register(usage, RIDEV_REMOVE, 0)
		};
		if !ok {
			tracing::warn!(usage, err = %std::io::Error::last_os_error(), "input identify: Raw Input registration not restored");
		}
	}
}

unsafe fn run() {
	use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
	use windows_sys::Win32::System::Threading::GetCurrentThreadId;
	use windows_sys::Win32::UI::WindowsAndMessaging::{
		CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, PeekMessageW, RegisterClassW,
		TranslateMessage, HWND_MESSAGE, MSG, PM_NOREMOVE, WNDCLASSW,
	};
	let mut msg: MSG = std::mem::zeroed();
	PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
	TID.store(GetCurrentThreadId(), SeqCst);
	let hmod = GetModuleHandleW(std::ptr::null());
	let name: Vec<u16> = "PulsarInputIdentify\0".encode_utf16().collect();
	let mut wc: WNDCLASSW = std::mem::zeroed();
	wc.lpfnWndProc = Some(proc_);
	wc.hInstance = hmod;
	wc.lpszClassName = name.as_ptr();
	RegisterClassW(&wc); // fails harmlessly on a second run (class already there)
	let hwnd = CreateWindowExW(0, name.as_ptr(), name.as_ptr(), 0, 0, 0, 0, 0, HWND_MESSAGE, std::ptr::null_mut(), hmod, std::ptr::null());
	if hwnd.is_null() {
		tracing::warn!("input identify: window failed — no device test");
	} else {
		*SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()) = snapshot();
		OWNS.store(true, SeqCst);
		let kb = register(0x06, RIDEV_INPUTSINK, hwnd as isize);
		let ms = register(0x02, RIDEV_INPUTSINK, hwnd as isize);
		tracing::info!(kb, ms, "input identify: Raw Input taken");
		// `stop()` may have come before TID was set: honour it.
		if super::identify_on() {
			while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
				TranslateMessage(&msg);
				DispatchMessageW(&msg);
			}
		}
		restore();
		DestroyWindow(hwnd);
		tracing::info!("input identify: Raw Input given back");
	}
	TID.store(0, SeqCst);
	RUNNING.store(false, SeqCst);
	// Turned on again while this thread was ending: start over.
	if super::identify_on() {
		start();
	}
}

unsafe extern "system" fn proc_(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
	use windows_sys::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_INPUT};
	if msg == WM_INPUT {
		if let Some(raw) = super::imp::read_raw(lp) {
			// The capture first (routing / pointer-lock deltas), exactly as its own window would.
			super::imp::raw_input(&raw);
			let dev = raw.header.hDevice as isize;
			let active = match raw.header.dwType {
				RIM_TYPEKEYBOARD => raw.data.keyboard.VKey != 0xFF,
				RIM_TYPEMOUSE => {
					let m = raw.data.mouse;
					m.lLastX != 0 || m.lLastY != 0 || m.Anonymous.Anonymous.usButtonFlags != 0
				}
				_ => false,
			};
			if dev != 0 && active {
				if let Some((key, kind)) = super::win_devices::entry_of_handle(dev) {
					super::identify_activity(&key, kind);
				}
			}
		}
	}
	DefWindowProcW(hwnd, msg, wp, lp)
}

#[cfg(test)]
mod tests {
	use super::*;

	unsafe fn dummy_window() -> isize {
		use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
		use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DefWindowProcW, RegisterClassW, HWND_MESSAGE, WNDCLASSW};
		let hmod = GetModuleHandleW(std::ptr::null());
		let name: Vec<u16> = "PulsarIdentifyTestOwner\0".encode_utf16().collect();
		let mut wc: WNDCLASSW = std::mem::zeroed();
		wc.lpfnWndProc = Some(DefWindowProcW);
		wc.hInstance = hmod;
		wc.lpszClassName = name.as_ptr();
		RegisterClassW(&wc);
		CreateWindowExW(0, name.as_ptr(), name.as_ptr(), 0, 0, 0, 0, 0, HWND_MESSAGE, std::ptr::null_mut(), hmod, std::ptr::null())
			as isize
	}

	fn wait(cond: impl Fn() -> bool) -> bool {
		for _ in 0..200 {
			if cond() {
				return true;
			}
			std::thread::sleep(std::time::Duration::from_millis(10));
		}
		false
	}

	/// The test takes the keyboard + mouse registrations and gives back exactly what was there
	/// (`cargo test -p pulsar-tauri --lib identify_takes -- --ignored`).
	#[test]
	#[ignore = "registers Raw Input in the test process"]
	fn identify_takes_and_restores_raw_input() {
		unsafe {
			let owner = dummy_window();
			assert_ne!(owner, 0);
			assert!(register(0x02, RIDEV_INPUTSINK, owner)); // someone else's mouse registration
			let before = snapshot();
			assert_eq!(before, vec![(0x02, RIDEV_INPUTSINK, owner)]);
			super::super::IDENTIFY_ON.store(true, SeqCst);
			start();
			assert!(wait(|| owns_raw() && TID.load(SeqCst) != 0));
			let during = snapshot();
			assert_eq!(during.len(), 2);
			assert!(during.iter().all(|(_, _, h)| *h != owner && *h != 0));
			super::super::IDENTIFY_ON.store(false, SeqCst);
			stop();
			assert!(wait(|| !RUNNING.load(SeqCst)));
			assert_eq!(snapshot(), before, "mouse back to its owner, keyboard removed");
		}
	}
}
