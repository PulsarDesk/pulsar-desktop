//! Is the drive a copy is saved on still there, and the one it began on? Without this a copy goes
//! on in the empty folder a drive was mounted at, or takes another stick for the first one.
//!
//! The copy keeps the drive's mark in `Target::note`: on Windows the volume's serial number,
//! elsewhere the folder it is mounted at (device numbers change from boot to boot). Empty: not
//! known, so nothing is checked.

use std::path::{Path, PathBuf};

use pulsar_core::transfer::{Reason, Target};

/// The target of a copy that begins. Its folder has to be there: one that is not was most likely
/// a drive's.
pub(super) fn begin(folder: PathBuf) -> Result<Target, Reason> {
	if !folder.is_dir() {
		return Err(if imp::gone(&folder) { Reason::NoDrive } else { Reason::NoFolder });
	}
	Ok(Target { note: imp::mark(&folder).unwrap_or_default(), folder })
}

/// The target of a copy that goes on, as it was when it began. (The engine itself looks whether the
/// folder is there.)
pub(super) fn go_on(t: &Target) -> Result<Target, Reason> {
	let same = !imp::gone(&t.folder) && (t.note.is_empty() || imp::same(t));
	same.then(|| t.clone()).ok_or(Reason::NoDrive)
}

/// Asked before each piece that is written, so it only does what costs next to nothing.
pub(super) fn before_write(t: &Target) -> Result<(), Reason> {
	if imp::unplugged(t) {
		return Err(Reason::NoDrive);
	}
	Ok(())
}

#[cfg(unix)]
mod imp {
	use super::*;
	use std::os::unix::fs::MetadataExt;

	fn device(p: &Path) -> Option<u64> {
		Some(std::fs::metadata(p).ok()?.dev())
	}

	/// The folder the drive of `folder` is mounted at.
	pub(super) fn mark(folder: &Path) -> Option<String> {
		let real = std::fs::canonicalize(folder).ok()?;
		let on = device(&real)?;
		let mount = real.ancestors().take_while(|p| device(p) == Some(on)).last()?;
		Some(mount.to_str()?.to_string())
	}

	/// Is something still mounted there? An empty mount point is on the drive of its parent.
	fn mounted(at: &Path) -> bool {
		match at.parent() {
			None => true,
			Some(parent) => device(at).is_some_and(|d| device(parent) != Some(d)),
		}
	}

	pub(super) fn same(t: &Target) -> bool {
		mounted(Path::new(&t.note))
	}

	pub(super) fn gone(_: &Path) -> bool {
		false
	}

	pub(super) fn unplugged(t: &Target) -> bool {
		!t.note.is_empty() && !same(t)
	}
}

#[cfg(windows)]
mod imp {
	use super::*;
	use std::os::windows::ffi::OsStrExt;
	use std::path::{Component, Prefix};
	use windows_sys::Win32::Storage::FileSystem::{GetLogicalDrives, GetVolumeInformationW, GetVolumePathNameW};

	/// The serial number of the volume `folder` is on.
	pub(super) fn mark(folder: &Path) -> Option<String> {
		let path: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
		let mut root = vec![0u16; path.len().max(260)];
		let mut serial = 0u32;
		let (none, no_text) = (std::ptr::null_mut(), std::ptr::null_mut());
		// SAFETY: NUL-terminated strings, a buffer of the length given, and null where a result is
		// not wanted.
		let ok = unsafe {
			GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
				&& GetVolumeInformationW(root.as_ptr(), no_text, 0, &mut serial, none, none, std::ptr::null_mut(), 0) != 0
		};
		ok.then(|| format!("{serial:08x}"))
	}

	pub(super) fn same(t: &Target) -> bool {
		mark(&t.folder).as_deref() == Some(&t.note)
	}

	/// Is there no drive of this letter? (Windows only looks at a table, not at the drives.)
	pub(super) fn gone(folder: &Path) -> bool {
		let letter = match folder.components().next() {
			Some(Component::Prefix(p)) => match p.kind() {
				Prefix::Disk(l) | Prefix::VerbatimDisk(l) => l.to_ascii_uppercase(),
				_ => return false,
			},
			_ => return false,
		};
		// SAFETY: no arguments. 0: it failed.
		let drives = unsafe { GetLogicalDrives() };
		drives != 0 && letter.is_ascii_uppercase() && drives & (1 << (letter - b'A')) == 0
	}

	/// The letter goes with the drive here, so a folder never stays behind.
	pub(super) fn unplugged(t: &Target) -> bool {
		gone(&t.folder)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_copy_goes_on_only_on_its_drive() {
		let here = std::env::temp_dir();
		let t = begin(here.clone()).unwrap();
		assert_eq!(t.folder, here);
		assert!(!t.note.is_empty());
		assert_eq!(go_on(&t), Ok(t.clone()));
		assert_eq!(before_write(&t), Ok(()));
		// Another drive is there now, or none.
		let note = if cfg!(windows) { "not-a-serial".into() } else { here.join("empty mount point").to_str().unwrap().into() };
		let other = Target { note, ..t.clone() };
		assert_eq!(go_on(&other), Err(Reason::NoDrive));
		// Not known when it began: nothing to compare with.
		assert!(go_on(&Target { note: String::new(), ..t }).is_ok());
		assert_eq!(begin(here.join("no such folder")), Err(Reason::NoFolder));
	}

	#[cfg(unix)]
	#[test]
	fn an_empty_mount_point_is_not_the_drive() {
		let dir = std::env::temp_dir().join(format!("pulsar-mount-{}", std::process::id()));
		std::fs::create_dir_all(&dir).unwrap();
		let real = std::fs::canonicalize(&dir).unwrap();
		// It has a folder of that name, and nothing is mounted there.
		let t = Target { folder: real.clone(), note: real.to_str().unwrap().into() };
		assert_eq!((go_on(&t), before_write(&t)), (Err(Reason::NoDrive), Err(Reason::NoDrive)));
		let root = Target { folder: real, note: "/".into() };
		assert_eq!(before_write(&root), Ok(()));
		let _ = std::fs::remove_dir_all(&dir);
	}

	#[cfg(windows)]
	#[test]
	fn a_letter_without_a_drive_is_noticed() {
		// SAFETY: no arguments.
		let drives = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
		let free = (0..26u8).rev().find(|i| drives & (1 << i) == 0).unwrap();
		let folder = PathBuf::from(format!(r"{}:\Games", (b'A' + free) as char));
		assert_eq!(begin(folder.clone()), Err(Reason::NoDrive));
		assert_eq!(before_write(&Target::from(folder)), Err(Reason::NoDrive));
	}
}
