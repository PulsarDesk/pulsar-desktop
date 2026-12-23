//! The drivers Pulsar can install: one description each. Everything else in this module works
//! from it.
#![cfg_attr(not(windows), allow(dead_code))]

use super::files::Arch;

/// Which program answers "is it there, does it work" for a driver (`win.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
	Usbip,
	Vigem,
}

pub struct Driver {
	pub kind: Kind,
	/// The name in the flags (`--usbip-setup`), in `resources/`, in the texts (`usbip.title`)
	/// and in the log.
	pub id: &'static str,
	/// The upstream release of [`files`](Self::files).
	pub version: &'static str,
	/// `(name, sha256 x64, sha256 arm64)`. The names matter: the signed catalogs list them.
	pub files: &'static [(&'static str, &'static str, &'static str)],
	pub catalogs: &'static [&'static str],
	/// A package for devices that are there already: every USB 3 hub. Such a filter is the last
	/// thing a Windows on a USB disk needs, so that one is refused (upstream issue #201).
	pub usb_filter: Option<&'static str>,
	/// The package of the device itself.
	pub device: &'static str,
	/// Hardware ids of its device; the first is the one we create.
	pub hardware_ids: &'static [&'static str],
	/// Setup class of that device, from the INF.
	pub class: u128,
	/// The device id Pulsar gives its device: `ROOT\<name>\0000`. Official installers, and
	/// programs that copy them, use the class name, and Windows gives a freed number to the
	/// next one. With a name of our own, somebody else's device can never be taken for ours.
	pub node_name: &'static str,
	/// Where the record of what Pulsar installed is (below HKLM).
	pub record: &'static str,
	/// The oldest Windows build that takes it, x64 and arm64.
	pub min_build: (u32, u32),
	/// The official tool refuses to work with two devices, so ours goes when the official one
	/// is installed next to it.
	pub alone: bool,
	/// What its lines in Windows' device install log contain.
	pub log_words: &'static [&'static str],
}

impl std::fmt::Debug for Driver {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{} {}", self.id, self.version)
	}
}

impl PartialEq for Driver {
	fn eq(&self, other: &Self) -> bool {
		self.kind == other.kind
	}
}

impl Driver {
	/// Whether Pulsar created this device.
	pub fn is_ours(&self, node: &str) -> bool {
		let mut parts = node.split('\\');
		parts.next().is_some_and(|p| p.eq_ignore_ascii_case("ROOT"))
			&& parts.next().is_some_and(|p| p.eq_ignore_ascii_case(self.node_name))
	}

	/// The packages, in the order they are handed to Windows.
	pub fn packages(&self) -> impl Iterator<Item = &'static str> {
		self.usb_filter.into_iter().chain([self.device])
	}

	/// The pinned hash of one file.
	pub fn pinned(&self, name: &str, arch: Arch) -> Option<&'static str> {
		self.files
			.iter()
			.find(|f| f.0 == name)
			.map(|f| if arch == Arch::X64 { f.1 } else { f.2 })
	}

	pub fn min_build(&self, arch: Option<Arch>) -> u32 {
		if arch == Some(Arch::Arm64) {
			self.min_build.1
		} else {
			self.min_build.0
		}
	}
}

/// usbip-win2: the virtual USB host controller for the host's virtual wired DualSense. A new
/// release needs new hashes here and in `scripts/usbip-win2.json`, and new structure layouts in
/// pulsar-core (`vhci_win.rs`).
pub static USBIP: Driver = Driver {
	kind: Kind::Usbip,
	id: "usbip",
	version: "0.9.8.1",
	files: &[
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
	],
	catalogs: &["usbip2_filter.cat", "usbip2_ude.cat"],
	usb_filter: Some("usbip2_filter.inf"),
	device: "usbip2_ude.inf",
	hardware_ids: &[r"ROOT\USBIP_WIN2\UDE"],
	// "USB" (host controllers and hubs).
	class: 0x36FC9E60_C465_11CF_8056_444553540000,
	node_name: "PULSAR_USBIP",
	record: r"SOFTWARE\Pulsar\UsbipDriver",
	// Version 1903, from the filter's INF (`10.0...18362`).
	min_build: (18362, 18362),
	alone: true,
	log_words: &["usbip2_", "USBIP_WIN2"],
};

/// ViGEmBus: virtual Xbox 360 and DualShock 4 pads. Upstream is archived, so this is the last
/// release; the package's own version is 1.21.442.0. `scripts/vigembus.json` has the same
/// hashes.
pub static VIGEM: Driver = Driver {
	kind: Kind::Vigem,
	id: "vigem",
	version: "1.22.0",
	files: &[
		// One INF for all architectures.
		(
			"ViGEmBus.inf",
			"4231781a6db9ccf89987839a7b1ea5eed590b70190ad43cb1c7e03a1fb280bf8",
			"4231781a6db9ccf89987839a7b1ea5eed590b70190ad43cb1c7e03a1fb280bf8",
		),
		(
			"ViGEmBus.sys",
			"b6d6fa5ca8334368fc366a3e78552efb74eef657061371b2de407aa158b0a11c",
			"25050043af90a0a8d2a20b47352e17df357a125b24092d49a0333c4ad9d28582",
		),
		(
			"vigembus.cat",
			"44f7eacb1fc7f61276d508890d9115fca12fe3424afef56d6f975849d7158ff6",
			"d0554e1f4758e82b41719dcf3d7adbcb7ef3c2b8798e1af2a9504727a6239731",
		),
	],
	catalogs: &["vigembus.cat"],
	usb_filter: None,
	device: "ViGEmBus.inf",
	// The second one is that of releases before 1.17.
	hardware_ids: &[r"Nefarius\ViGEmBus\Gen1", r"Root\ViGEmBus"],
	// "System".
	class: 0x4D36E97D_E325_11CE_BFC1_08002BE10318,
	node_name: "PULSAR_VIGEM",
	record: r"SOFTWARE\Pulsar\VigemDriver",
	// Version 1607, the first whose pnputil knows /add-driver; 1709 on ARM64, from the catalog.
	min_build: (14393, 16299),
	alone: false,
	log_words: &["vigembus", "ViGEmBus"],
};

/// In the order they are set up.
pub static ALL: &[&Driver] = &[&VIGEM, &USBIP];

/// The driver with this [`Driver::id`].
pub fn by_id(id: &str) -> Option<&'static Driver> {
	ALL.iter().copied().find(|d| d.id == id)
}
