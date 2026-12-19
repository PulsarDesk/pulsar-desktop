//! The exact controller model for the UI ("DualSense Edge (PS5)", "Xbox Elite Series 2"),
//! from the USB vendor / product id in the SDL GUID (`PadView::uuid`). The core's
//! `GamepadKind::label` only names the family ("DualSense", "Xbox").

use pulsar_core::input::{vid_pid_from_sdl_guid, GamepadKind};

const SONY: u16 = 0x054C;
const MICROSOFT: u16 = 0x045E;
const NINTENDO: u16 = 0x057E;

/// The model name of a vendor + product id, when known.
pub(crate) fn model(vid: u16, pid: u16) -> Option<&'static str> {
	Some(match (vid, pid) {
		(SONY, 0x0268) => "DualShock 3 (PS3)",
		(SONY, 0x05C4 | 0x09CC | 0x0BA0 | 0x0BA1) => "DualShock 4 (PS4)",
		(SONY, 0x0CE6) => "DualSense (PS5)",
		(SONY, 0x0DF2) => "DualSense Edge (PS5)",
		(MICROSOFT, 0x028E | 0x028F | 0x0291 | 0x02A1 | 0x0719) => "Xbox 360",
		(MICROSOFT, 0x02E3) => "Xbox Elite",
		(MICROSOFT, 0x0B00 | 0x0B05 | 0x0B22) => "Xbox Elite Series 2",
		(MICROSOFT, 0x0B12 | 0x0B13) => "Xbox Series X|S",
		(MICROSOFT, 0x0B0A) => "Xbox Adaptive Controller",
		(MICROSOFT, 0x02D1 | 0x02DD | 0x02EA | 0x02E0 | 0x02FD | 0x0B20 | 0x02FF) => "Xbox One",
		(NINTENDO, 0x2009) => "Switch Pro Controller",
		(NINTENDO, 0x2006) => "Joy-Con (L)",
		(NINTENDO, 0x2007) => "Joy-Con (R)",
		(NINTENDO, 0x200E) => "Joy-Con (L/R)",
		_ => return None,
	})
}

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
