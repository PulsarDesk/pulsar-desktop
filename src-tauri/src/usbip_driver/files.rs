//! The usbip-win2 files Pulsar ships, by hash.
//!
//! The files are usbip-win2's own, byte for byte: their Microsoft signature covers each of
//! them. `scripts/fetch-drivers.mjs` takes them out of the official installers and checks the
//! same hashes at build time (`the_build_script_pins_the_same_files` compares the two lists).
#![cfg_attr(not(windows), allow(dead_code))]

use std::path::Path;

/// The usbip-win2 release of [`FILES`]. A new one needs new hashes here and in
/// `scripts/usbip-win2.json`, and new structure layouts in pulsar-core (`vhci_win.rs`).
pub const VERSION: &str = "0.9.8.1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
	X64,
	Arm64,
}

/// `(name, sha256 x64, sha256 arm64)`. The names matter: the signed catalogs list them.
pub const FILES: [(&str, &str, &str); 6] = [
	(
		"usbip2_filter.cat",
		"f259d60bdb5ad9d7a976418bfc9156b788dfcec9b67c8d05d036eb03fb18ffe1",
		"7c7f8d6c10235a9ab907349894297b27ecb32717880390e4f9c2f205a8385117",
	),
	(
		"usbip2_filter.inf",
		"b7fe01b04793d2f83cf3407601f2c835f1a10c2618e32a52c8fdef1da6b79bff",
		"437286c8742e652e414efcef310b866b984dc33d1e94464783f9f9b1dff20c62",
	),
	(
		"usbip2_filter.sys",
		"b93a5fc3c23d56f9b49634742374e32f269e53f764caa2d5fcb43e3259f7eced",
		"29734c76f96a33dcfdfbaf633997deb8af98df5b8f5c11195e5ac955f0a97399",
	),
	(
		"usbip2_ude.cat",
		"84dd6cc5985857adf1514a9ee202210ff3ee1384c9be40fd49d6810e23e25f3a",
		"14c2aa313740e362256d4da721e18751f0ecf0dc19b5c5f3887f084145a6af78",
	),
	(
		"usbip2_ude.inf",
		"1ae9e8dc497929de1a6be1291ae1dca6a19e7fd6c0351e8c266f65dd91f15073",
		"04b6ac34874198fc73b6bb11c003fc89f87df9d504f78109eb2b500d05ef09c1",
	),
	(
		"usbip2_ude.sys",
		"abd4fc43dce40e027e4acc884cbfe92433e026206f6565c5ee5284a39441169a",
		"38c64546938ea99b6c3ec69f3e5169ad79afc47a59faceb51cfb35d038e249a2",
	),
];

pub const FILTER_INF: &str = "usbip2_filter.inf";
pub const UDE_INF: &str = "usbip2_ude.inf";
pub const CATALOGS: [&str; 2] = ["usbip2_filter.cat", "usbip2_ude.cat"];

/// The pinned hash of one file.
pub fn pinned(name: &str, arch: Arch) -> Option<&'static str> {
	FILES
		.iter()
		.find(|f| f.0 == name)
		.map(|f| if arch == Arch::X64 { f.1 } else { f.2 })
}

pub fn sha256(data: &[u8]) -> String {
	use sha2::{Digest, Sha256};
	Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// What a folder holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileSet {
	/// All six files, unchanged, for this architecture.
	Complete(Arch),
	/// None of them (a build without the driver).
	Missing,
	/// Some are missing, changed, or of different architectures.
	Damaged,
}

/// Check a folder against the pinned hashes.
pub fn identify(dir: &Path) -> FileSet {
	let hashes: Vec<Option<String>> = FILES
		.iter()
		.map(|f| std::fs::read(dir.join(f.0)).ok().map(|d| sha256(&d)))
		.collect();
	if hashes.iter().all(Option::is_none) {
		return FileSet::Missing;
	}
	for arch in [Arch::X64, Arch::Arm64] {
		if FILES
			.iter()
			.zip(&hashes)
			.all(|(f, h)| h.as_deref() == pinned(f.0, arch))
		{
			return FileSet::Complete(arch);
		}
	}
	FileSet::Damaged
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_build_script_pins_the_same_files() {
		let pins: serde_json::Value =
			serde_json::from_str(include_str!("../../../scripts/usbip-win2.json")).unwrap();
		assert_eq!(pins["version"], VERSION);
		for (arch, key) in [(Arch::X64, "x64"), (Arch::Arm64, "arm64")] {
			let files = pins[key]["files"].as_object().unwrap();
			assert_eq!(files.len(), FILES.len());
			for (name, ..) in FILES {
				assert_eq!(files[name].as_str(), pinned(name, arch), "{key} {name}");
			}
		}
	}

	#[test]
	fn the_layout_in_the_engine_is_of_the_same_version() {
		assert_eq!(VERSION, pulsar_core::input::ds5::vhci_win::KNOWN_VERSION);
	}

	#[test]
	fn the_windows_bundle_lists_every_file_and_the_licence() {
		let conf: serde_json::Value =
			serde_json::from_str(include_str!("../../tauri.windows.conf.json")).unwrap();
		let listed: Vec<&str> = conf["bundle"]["resources"]
			.as_array()
			.unwrap()
			.iter()
			.filter_map(|r| r.as_str()?.strip_prefix("resources/usbip/"))
			.collect();
		let mut want: Vec<&str> = FILES.iter().map(|f| f.0).collect();
		want.push("LICENSE-usbip-win2.txt");
		assert_eq!(listed, want);
	}

	#[test]
	fn a_changed_or_missing_file_is_noticed() {
		let dir = std::env::temp_dir().join(format!("pulsar-usbip-files-{}", std::process::id()));
		std::fs::create_dir_all(&dir).unwrap();
		assert_eq!(identify(&dir), FileSet::Missing);
		std::fs::write(dir.join(UDE_INF), b"not a driver").unwrap();
		assert_eq!(identify(&dir), FileSet::Damaged);
		std::fs::remove_dir_all(&dir).unwrap();
		assert_eq!(identify(&dir), FileSet::Missing);
	}

	/// With `PULSAR_USBIP_FILES=<folder with x64 and arm64>`: the real files.
	#[test]
	fn the_real_files_are_recognised() {
		let Some(root) = std::env::var_os("PULSAR_USBIP_FILES") else { return };
		let root = Path::new(&root);
		assert_eq!(identify(&root.join("x64")), FileSet::Complete(Arch::X64));
		assert_eq!(identify(&root.join("arm64")), FileSet::Complete(Arch::Arm64));
	}

	#[test]
	fn hashes() {
		assert_eq!(
			sha256(b"abc"),
			"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
		);
		assert!(FILES.iter().all(|f| f.1.len() == 64 && f.2.len() == 64 && f.1 != f.2));
	}
}
