//! Checking driver files against their pinned hashes ([`Driver::files`]).
//!
//! The files are upstream's own, byte for byte: their Microsoft signature covers each of them.
//! `scripts/fetch-drivers.mjs` checks the same hashes at build time
//! (`the_build_scripts_pin_the_same_files` compares the lists).
#![cfg_attr(not(windows), allow(dead_code))]

use std::path::Path;

use super::catalog::Driver;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
	X64,
	Arm64,
}

pub fn sha256(data: &[u8]) -> String {
	use sha2::{Digest, Sha256};
	Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// What a folder holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileSet {
	/// All files, unchanged, for this architecture.
	Complete(Arch),
	/// None of them (a build without the driver).
	Missing,
	/// Some are missing, changed, or of different architectures.
	Damaged,
}

/// Check a folder against the pinned hashes of a driver.
pub fn identify(driver: &Driver, dir: &Path) -> FileSet {
	let hashes: Vec<Option<String>> = driver
		.files
		.iter()
		.map(|f| std::fs::read(dir.join(f.0)).ok().map(|d| sha256(&d)))
		.collect();
	if hashes.iter().all(Option::is_none) {
		return FileSet::Missing;
	}
	for arch in [Arch::X64, Arch::Arm64] {
		if driver
			.files
			.iter()
			.zip(&hashes)
			.all(|(f, h)| h.as_deref() == driver.pinned(f.0, arch))
		{
			return FileSet::Complete(arch);
		}
	}
	FileSet::Damaged
}

#[cfg(test)]
mod tests {
	use super::super::catalog::{ALL, USBIP, VIGEM};
	use super::*;

	#[test]
	fn the_build_scripts_pin_the_same_files() {
		for (d, pins) in [
			(&USBIP, include_str!("../../../scripts/usbip-win2.json")),
			(&VIGEM, include_str!("../../../scripts/vigembus.json")),
		] {
			let pins: serde_json::Value = serde_json::from_str(pins).unwrap();
			assert_eq!(pins["version"], d.version);
			for (arch, key) in [(Arch::X64, "x64"), (Arch::Arm64, "arm64")] {
				let files = pins[key]["files"].as_object().unwrap();
				assert_eq!(files.len(), d.files.len());
				for (name, ..) in d.files {
					assert_eq!(files[*name].as_str(), d.pinned(name, arch), "{key} {name}");
				}
			}
		}
	}

	#[test]
	fn the_layout_in_the_engine_is_of_the_same_version() {
		assert_eq!(USBIP.version, pulsar_core::input::ds5::vhci_win::KNOWN_VERSION);
	}

	#[test]
	fn both_windows_bundles_list_every_file_and_the_licence() {
		for conf in [
			include_str!("../../tauri.windows.conf.json"),
			include_str!("../../tauri.windows-arm64.conf.json"),
		] {
			let conf: serde_json::Value = serde_json::from_str(conf).unwrap();
			for d in ALL {
				let folder = format!("resources/{}/", d.id);
				let (licences, listed): (Vec<&str>, Vec<&str>) = conf["bundle"]["resources"]
					.as_array()
					.unwrap()
					.iter()
					.filter_map(|r| r.as_str()?.strip_prefix(&*folder))
					.partition(|f| f.starts_with("LICENSE-"));
				assert_eq!(listed, d.files.iter().map(|f| f.0).collect::<Vec<_>>());
				assert_eq!(licences.len(), 1, "{}", d.id);
			}
		}
	}

	#[test]
	fn the_arm64_bundle_is_the_x64_one_without_the_x64_only_files() {
		let list = |s: &str| -> Vec<String> {
			let v: serde_json::Value = serde_json::from_str(s).unwrap();
			serde_json::from_value(v["bundle"]["resources"].clone()).unwrap()
		};
		let mut x64 = list(include_str!("../../tauri.windows.conf.json"));
		x64.retain(|f| {
			!["interception/", "virtual-audio-driver/", "nefcon/"].iter().any(|d| f.contains(d))
		});
		assert_eq!(list(include_str!("../../tauri.windows-arm64.conf.json")), x64);
	}

	#[test]
	fn a_changed_or_missing_file_is_noticed() {
		for d in ALL {
			let dir = std::env::temp_dir().join(format!("pulsar-{}-files-{}", d.id, std::process::id()));
			std::fs::create_dir_all(&dir).unwrap();
			assert_eq!(identify(d, &dir), FileSet::Missing);
			std::fs::write(dir.join(d.device), b"not a driver").unwrap();
			assert_eq!(identify(d, &dir), FileSet::Damaged);
			std::fs::remove_dir_all(&dir).unwrap();
			assert_eq!(identify(d, &dir), FileSet::Missing);
		}
	}

	#[test]
	fn the_committed_vigem_files_are_the_pinned_ones() {
		let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../drivers/vigembus");
		assert_eq!(identify(&VIGEM, &root.join("x64")), FileSet::Complete(Arch::X64));
		assert_eq!(identify(&VIGEM, &root.join("arm64")), FileSet::Complete(Arch::Arm64));
	}

	/// With `PULSAR_USBIP_FILES=<folder with x64 and arm64>`: the real files.
	#[test]
	fn the_real_files_are_recognised() {
		let Some(root) = std::env::var_os("PULSAR_USBIP_FILES") else { return };
		let root = Path::new(&root);
		assert_eq!(identify(&USBIP, &root.join("x64")), FileSet::Complete(Arch::X64));
		assert_eq!(identify(&USBIP, &root.join("arm64")), FileSet::Complete(Arch::Arm64));
	}

	#[test]
	fn hashes() {
		assert_eq!(
			sha256(b"abc"),
			"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
		);
		for d in ALL {
			assert!(d.files.iter().all(|f| f.1.len() == 64 && f.2.len() == 64));
			// The program files tell the architectures apart.
			assert!(d.files.iter().filter(|f| f.0.ends_with(".sys")).all(|f| f.1 != f.2));
			let named = |n: &str| d.files.iter().any(|f| f.0 == n);
			assert!(d.packages().chain(d.catalogs.iter().copied()).all(named));
		}
	}
}
