//! "Turn off controller" from the couch interface: drop a wireless pad's link so it powers
//! down, like Steam Big Picture / ZerkSense5. The pad turns back on with its PS / Xbox button.
//!
//! - Bluetooth pad with a known address (DS4 / DualSense report it as their serial):
//!   Windows `IOCTL_BTH_DISCONNECT_DEVICE` on each radio (ZerkSense5's way), Linux BlueZ
//!   (`bluetoothctl disconnect`), macOS IOBluetooth `closeConnection`.
//! - Windows XInput pad on a wireless adapter (no address): xinput1_4's unexported
//!   `XInputPowerOffController` (ordinal 103), keyed by the XInput slot.
//! - A wired pad has nothing to turn off: the UI hides the action (`can_power_off`).

/// Whether `pad` can be turned off from here.
pub(crate) fn can_power_off(pad: &crate::controllers::PadView) -> bool {
	if !pad.wireless {
		return false;
	}
	if pad.bt_addr.is_some() {
		return true;
	}
	cfg!(windows) && pad.kind == pulsar_core::input::GamepadKind::Xbox && pad.player_index >= 0
}

/// Turn off the pad with `uuid`, or every wireless pad when `uuid` is None.
#[tauri::command]
pub(crate) async fn controller_power_off(uuid: Option<String>) -> Result<u32, String> {
	tokio::task::spawn_blocking(move || {
		let pads = crate::controllers::manager().map(|m| m.snapshot()).unwrap_or_default();
		let targets: Vec<_> = pads
			.into_iter()
			.filter(|p| uuid.as_ref().is_none_or(|u| &p.uuid == u))
			.filter(can_power_off)
			.collect();
		if targets.is_empty() {
			return Err("no wireless controller to turn off".to_string());
		}
		let mut done = 0u32;
		let mut last_err = String::new();
		for p in &targets {
			let r = match p.bt_addr {
				Some(addr) => bt_disconnect(addr),
				None => xinput_power_off(p.player_index),
			};
			match r {
				Ok(()) => {
					tracing::info!(uuid = %p.uuid, name = %p.name, "couch: controller turned off");
					done += 1;
				}
				Err(e) => {
					tracing::warn!(uuid = %p.uuid, error = %e, "couch: controller power-off failed");
					last_err = e;
				}
			}
		}
		if done == 0 { Err(last_err) } else { Ok(done) }
	})
	.await
	.map_err(|e| e.to_string())?
}

/// "a0:5a:5c:12:34:56" for an address.
#[allow(dead_code)]
fn mac_string(addr: u64) -> String {
	let b = addr.to_be_bytes();
	format!("{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", b[2], b[3], b[4], b[5], b[6], b[7])
}

#[cfg(windows)]
fn bt_disconnect(addr: u64) -> Result<(), String> {
	use windows_sys::Win32::Devices::Bluetooth::{
		BluetoothFindFirstRadio, BluetoothFindNextRadio, BluetoothFindRadioClose, BLUETOOTH_FIND_RADIO_PARAMS,
	};
	use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
	use windows_sys::Win32::System::IO::DeviceIoControl;
	const IOCTL_BTH_DISCONNECT_DEVICE: u32 = 0x0041_000C;

	let params = BLUETOOTH_FIND_RADIO_PARAMS { dwSize: std::mem::size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32 };
	let mut radio: HANDLE = std::ptr::null_mut();
	// SAFETY: plain Win32 calls; every radio handle is closed, the find handle too.
	unsafe {
		let find = BluetoothFindFirstRadio(&params, &mut radio);
		if find.is_null() {
			return Err("no Bluetooth radio".into());
		}
		let mut ok = false;
		loop {
			let mut a = addr;
			let mut ret = 0u32;
			if DeviceIoControl(
				radio,
				IOCTL_BTH_DISCONNECT_DEVICE,
				&mut a as *mut u64 as *const _,
				8,
				std::ptr::null_mut(),
				0,
				&mut ret,
				std::ptr::null_mut(),
			) != 0
			{
				ok = true;
			}
			CloseHandle(radio);
			if ok || BluetoothFindNextRadio(find, &mut radio) == 0 {
				break;
			}
		}
		BluetoothFindRadioClose(find);
		if ok { Ok(()) } else { Err("Windows refused to disconnect the controller".into()) }
	}
}

#[cfg(windows)]
fn xinput_power_off(slot: i32) -> Result<(), String> {
	use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
	if !(0..4).contains(&slot) {
		return Err("no XInput slot".into());
	}
	let dll: Vec<u16> = "xinput1_4.dll\0".encode_utf16().collect();
	// SAFETY: xinput1_4 ships with Windows 8+; ordinal 103 = XInputPowerOffController(DWORD),
	// the call the Xbox Game Bar uses. The module stays loaded (XInput is in use anyway).
	unsafe {
		let m = LoadLibraryW(dll.as_ptr());
		if m.is_null() {
			return Err("xinput1_4.dll not found".into());
		}
		let Some(f) = GetProcAddress(m, 103usize as *const u8) else {
			return Err("XInputPowerOffController missing".into());
		};
		let f: unsafe extern "system" fn(u32) -> u32 = std::mem::transmute(f);
		match f(slot as u32) {
			0 => Ok(()),
			e => Err(format!("XInputPowerOffController failed ({e})")),
		}
	}
}

#[cfg(target_os = "linux")]
fn bt_disconnect(addr: u64) -> Result<(), String> {
	let out = std::process::Command::new("bluetoothctl")
		.args(["disconnect", &mac_string(addr)])
		.output()
		.map_err(|e| format!("bluetoothctl: {e}"))?;
	let text = String::from_utf8_lossy(&out.stdout);
	if out.status.success() && !text.contains("Failed") && !text.contains("not available") {
		Ok(())
	} else {
		Err(text.trim().lines().last().unwrap_or("bluetoothctl failed").to_string())
	}
}

#[cfg(target_os = "macos")]
fn bt_disconnect(addr: u64) -> Result<(), String> {
	use objc2::runtime::{AnyClass, AnyObject};
	use objc2::msg_send;
	use objc2_foundation::NSString;

	#[link(name = "IOBluetooth", kind = "framework")]
	unsafe extern "C" {}

	let cls = AnyClass::get(c"IOBluetoothDevice").ok_or("IOBluetooth unavailable")?;
	let s = NSString::from_str(&mac_string(addr).replace(':', "-"));
	// SAFETY: +[IOBluetoothDevice deviceWithAddressString:] returns an autoreleased device or
	// nil; -closeConnection returns an IOReturn (0 = success).
	unsafe {
		let dev: *mut AnyObject = msg_send![cls, deviceWithAddressString: &*s];
		if dev.is_null() {
			return Err("controller not found".into());
		}
		let r: i32 = msg_send![dev, closeConnection];
		if r == 0 { Ok(()) } else { Err(format!("closeConnection failed ({r:#x})")) }
	}
}

#[cfg(not(windows))]
fn xinput_power_off(_slot: i32) -> Result<(), String> {
	Err("not supported on this OS".into())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn bt_disconnect(_addr: u64) -> Result<(), String> {
	Err("not supported on this OS".into())
}

#[cfg(test)]
mod tests {
	use super::mac_string;

	#[test]
	fn formats_mac() {
		assert_eq!(mac_string(0xa05a5c123456), "a0:5a:5c:12:34:56");
	}
}
