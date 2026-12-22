//! The audio capture endpoints of this machine (WASAPI `eCapture`, active ones), by friendly
//! name — the host's audio-source setting lists these. Replaced the ffmpeg
//! `-list_devices true -f dshow` listing.

use windows::core::{GUID, PWSTR};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{eCapture, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ};
use windows::Win32::System::Variant::VT_LPWSTR;

/// `PKEY_Device_FriendlyName` ({a45c254e-df1c-4efd-8020-67d146a850e0}, 14), declared here so
/// the FunctionDiscovery feature is not needed for one constant.
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
	fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
	pid: 14,
};

/// Friendly names of the active audio capture endpoints ("Microphone (Realtek(R) Audio)", …),
/// in the system's order. Empty when WASAPI cannot be asked.
pub fn audio_capture_devices() -> Vec<String> {
	// SAFETY: COM calls on interfaces created here; the PROPVARIANT is cleared after use.
	unsafe {
		let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
		let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
			return Vec::new();
		};
		let Ok(devs) = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
			return Vec::new();
		};
		let n = devs.GetCount().unwrap_or(0);
		let mut names = Vec::new();
		for i in 0..n {
			let Ok(dev) = devs.Item(i) else { continue };
			let Ok(store) = dev.OpenPropertyStore(STGM_READ) else { continue };
			let Ok(mut v) = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) else { continue };
			let name = string_of(&v);
			let _ = PropVariantClear(&mut v);
			if let Some(name) = name.filter(|s| !s.trim().is_empty()) {
				names.push(name);
			}
		}
		names
	}
}

/// The string in a `VT_LPWSTR` PROPVARIANT.
unsafe fn string_of(v: &PROPVARIANT) -> Option<String> {
	let inner = &v.Anonymous.Anonymous;
	if inner.vt != VT_LPWSTR {
		return None;
	}
	let p: PWSTR = inner.Anonymous.pwszVal;
	if p.is_null() {
		return None;
	}
	p.to_string().ok()
}

#[cfg(test)]
mod tests {
	/// Lists this machine's capture endpoints (printed); none may be blank.
	#[test]
	fn capture_devices_have_names() {
		let names = super::audio_capture_devices();
		eprintln!("audio capture devices: {names:?}");
		assert!(names.iter().all(|n| !n.trim().is_empty()));
	}
}
