//! The one kernel driver the per-user install sets up: usbip-win2, for the virtual wired
//! DualSense a Pulsar host presents.
//!
//! `pulsar.exe` decides and does the work (`src-tauri/src/usbip_driver`): `--usbip-setup` and
//! `--usbip-remove`, and with `--check` it only answers whether there is something to do. That
//! needs no admin rights, so this installer raises a UAC prompt only when it must. An official
//! usbip-win2 on the PC is never changed. A declined prompt or a failure never fails the
//! Pulsar install: the host then just does not offer the virtual DualSense. The headless `/S`
//! install never prompts, so it skips the driver.

use std::path::Path;

// Exit codes of `pulsar.exe --usbip-*` (a test in the app compares the numbers).
const WOULD_ACT: i32 = 100;
const RESTART: i32 = 3010;
const NOT_ELEVATED: i32 = 5;
const USB_BOOT: i32 = 20;
const OLD_WINDOWS: i32 = 21;
const OTHER_PROGRAM: i32 = 26;
const IN_USE: i32 = 27;
/// ShellExecute's code for a declined UAC prompt (`firewall::run_elevated`).
const DECLINED: i32 = 1223;
const FAILED: i32 = 30;

pub const SETUP: &str = "--usbip-setup";
pub const REMOVE: &str = "--usbip-remove";

/// What `pulsar.exe <flag> --check` says. No prompt.
fn check(dir: &Path, flag: &str) -> i32 {
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const CREATE_NO_WINDOW: u32 = 0x0800_0000;
		std::process::Command::new(dir.join("pulsar.exe"))
			.args([flag, "--check"])
			.creation_flags(CREATE_NO_WINDOW)
			.status()
			.ok()
			.and_then(|s| s.code())
			.unwrap_or(FAILED)
	}
	#[cfg(not(windows))]
	{
		let _ = (dir, flag);
		0
	}
}

/// `Ok(true)`: the driver must be installed (needs admin rights). `Ok(false)`: nothing to do.
/// `Err`: this PC does not get it; the i18n key and the code to say so.
pub fn setup_needed(dir: &Path) -> Result<bool, Note> {
	needed(check(dir, SETUP))
}

fn needed(code: i32) -> Result<bool, Note> {
	match code {
		WOULD_ACT => Ok(true),
		_ => note(code).map_or(Ok(false), Err),
	}
}

/// Pulsar installed the driver and nothing else uses it, so an uninstall can offer to remove it.
pub fn removable(dir: &Path) -> bool {
	check(dir, REMOVE) == WOULD_ACT
}

/// A sentence for the user about the driver: an i18n key, and the code for `{code}` in it.
pub type Note = (&'static str, i32);

/// What to tell after the elevated run ended with `code`; `None` when all is well.
pub fn note(code: i32) -> Option<Note> {
	let key = match code {
		0 => return None,
		RESTART => "driver.restart",
		NOT_ELEVATED | DECLINED => "driver.declined",
		USB_BOOT => "driver.usbBoot",
		OLD_WINDOWS => "driver.oldWindows",
		_ => "driver.failed",
	};
	Some((key, code))
}

/// The same for a removal.
pub fn remove_note(code: i32) -> Option<Note> {
	let key = match code {
		0 => return None,
		RESTART => "driver.removeRestart",
		OTHER_PROGRAM | IN_USE => "driver.kept",
		NOT_ELEVATED | DECLINED => "driver.removeDeclined",
		_ => "driver.removeFailed",
	};
	Some((key, code))
}

/// The outcome of an elevated setup, checked once more: the exit code of an elevated child can
/// get lost on the way (it then reads as 0).
pub fn setup_outcome(dir: &Path, code: i32) -> Option<Note> {
	if code == 0 && check(dir, SETUP) == WOULD_ACT {
		return note(FAILED);
	}
	note(code)
}

/// Releases before 0.43 bundled usbip-win2's own 26 MB installer; the extract does not delete it.
pub fn delete_old_installer(dir: &Path) {
	for arch in ["x64", "arm64"] {
		let _ = std::fs::remove_file(dir.join("resources").join("usbip").join(format!("USBip-{arch}.exe")));
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_prompt_is_raised_only_when_there_is_something_to_do() {
		assert_eq!(needed(WOULD_ACT), Ok(true));
		assert_eq!(needed(0), Ok(false));
		assert_eq!(needed(USB_BOOT), Err(("driver.usbBoot", USB_BOOT)));
		assert_eq!(needed(-1), Err(("driver.failed", -1)));
	}

	#[test]
	fn every_outcome_has_a_text() {
		assert_eq!(note(0), None);
		assert_eq!(remove_note(0), None);
		for c in [RESTART, NOT_ELEVATED, DECLINED, USB_BOOT, OLD_WINDOWS, OTHER_PROGRAM, IN_USE, FAILED, -1] {
			for (key, _) in [note(c).unwrap(), remove_note(c).unwrap()] {
				assert_ne!(crate::i18n::t(key), key, "no text for {key}");
			}
		}
		assert_eq!(note(DECLINED).unwrap().0, note(NOT_ELEVATED).unwrap().0);
	}

	#[test]
	fn the_old_installer_is_deleted_and_nothing_else() {
		let dir = std::env::temp_dir().join(format!("pulsar-setup-drivers-{}", std::process::id()));
		let usbip = dir.join("resources").join("usbip");
		std::fs::create_dir_all(&usbip).unwrap();
		for f in ["USBip-x64.exe", "USBip-arm64.exe", "usbip2_ude.sys"] {
			std::fs::write(usbip.join(f), b"x").unwrap();
		}
		delete_old_installer(&dir);
		let left: Vec<_> = std::fs::read_dir(&usbip).unwrap().flatten().map(|e| e.file_name()).collect();
		assert_eq!(left, ["usbip2_ude.sys"]);
		std::fs::remove_dir_all(&dir).unwrap();
	}
}
