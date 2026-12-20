//! The exact controller model for the UI ("DualSense Edge (PS5)", "Xbox Elite Series 2"),
//! from the USB vendor / product id in the SDL GUID (`PadView::uuid`). The core's
//! `GamepadKind::label` only names the family ("DualSense", "Xbox").

use pulsar_core::input::{model_name as model, vid_pid_from_sdl_guid, GamepadKind};

/// The UI label of a pad: its model, else the family for Sony / Xbox, else the OS name.
pub(crate) fn label(uuid: &str, kind: GamepadKind, name: &str) -> String {
	let mut guid = [0u8; 16];
	// A duplicate pad's key is `<guid>-<tag>` (see controllers::unique_uuid).
	let uuid = uuid.get(..32).unwrap_or(uuid);
	let ok = uuid.len() == 32
		&& (0..16).all(|i| match u8::from_str_radix(&uuid[i * 2..i * 2 + 2], 16) {
			Ok(b) => {
				guid[i] = b;
				true
			}
			Err(_) => false,
		});
	if ok {
		let (vid, pid) = vid_pid_from_sdl_guid(guid);
		if let Some(m) = model(vid, pid) {
			return m.to_string();
		}
	}
	match kind {
		GamepadKind::Ds3 | GamepadKind::Ds4 | GamepadKind::Ds5 | GamepadKind::Xbox => kind.label().to_string(),
		_ if !name.trim().is_empty() => name.trim().to_string(),
		_ => kind.label().to_string(),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const SONY: u16 = 0x054C;
	const MICROSOFT: u16 = 0x045E;

	/// An SDL GUID hex with this vendor / product (little-endian at bytes 4 and 8).
	fn guid(vid: u16, pid: u16) -> String {
		let mut g = [0u8; 16];
		g[0] = 0x03;
		g[4..6].copy_from_slice(&vid.to_le_bytes());
		g[8..10].copy_from_slice(&pid.to_le_bytes());
		g.iter().map(|b| format!("{b:02x}")).collect()
	}

	#[test]
	fn models() {
		assert_eq!(label(&guid(SONY, 0x0CE6), GamepadKind::Ds5, "Wireless Controller"), "DualSense (PS5)");
		assert_eq!(label(&guid(SONY, 0x0DF2), GamepadKind::Ds5, ""), "DualSense Edge (PS5)");
		assert_eq!(label(&guid(SONY, 0x09CC), GamepadKind::Ds4, ""), "DualShock 4 (PS4)");
		assert_eq!(label(&guid(MICROSOFT, 0x028E), GamepadKind::Xbox, ""), "Xbox 360");
		assert_eq!(label(&guid(MICROSOFT, 0x0B00), GamepadKind::Xbox, ""), "Xbox Elite Series 2");
		// Unknown Microsoft pad: the family; an unknown brand: what the OS calls it.
		assert_eq!(label(&guid(MICROSOFT, 0x1234), GamepadKind::Xbox, "x"), "Xbox");
		assert_eq!(label(&guid(0x2DC8, 0x6101), GamepadKind::Standard, "8BitDo Pro 2"), "8BitDo Pro 2");
		assert_eq!(label("bad", GamepadKind::Standard, ""), "Standard gamepad");
	}
}
