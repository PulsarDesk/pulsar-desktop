//! What to do about the usbip-win2 driver, decided from facts alone.
#![cfg_attr(not(windows), allow(dead_code))]

use super::files::{Arch, FileSet, VERSION};

/// The oldest Windows the filter's INF accepts (`10.0...18362`, version 1903).
pub const MIN_BUILD: u32 = 18362;

/// The device id Pulsar gives its controller: `ROOT\PULSAR_USBIP\0000`. The official installer,
/// and programs that copy it, make `ROOT\USB\nnnn`, and Windows gives a freed number to the next
/// one. With a name of our own, somebody else's controller can never be taken for ours.
pub const NODE_NAME: &str = "PULSAR_USBIP";

/// Whether this controller is one Pulsar created.
pub fn is_ours(node: &str) -> bool {
	let mut parts = node.split('\\');
	parts.next().is_some_and(|p| p.eq_ignore_ascii_case("ROOT"))
		&& parts.next().is_some_and(|p| p.eq_ignore_ascii_case(NODE_NAME))
}

/// How a setup or removal ended. The installers get [`code`](Self::code), the settings
/// [`name`](Self::name).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
	/// Done.
	Done,
	/// Nothing had to be done.
	Nothing,
	/// Done, but the PC must be restarted before it works.
	RestartNeeded,
	/// `--check`: there is something to do.
	WouldAct,
	/// Admin rights are missing or were refused.
	NotElevated,
	/// Windows itself runs from a USB disk: the driver could keep it from starting.
	UsbBoot,
	/// Windows is too old.
	OldWindows,
	/// The files in this Pulsar are for another processor.
	WrongArch,
	/// The driver files are missing from this install.
	NoFiles,
	/// The driver files were changed, or their signature is not Microsoft's.
	BadFiles,
	/// The official usbip-win2 is installed, but does not answer; its own installer repairs it.
	Official,
	/// Another program installed the driver, or needs it.
	OtherProgram,
	/// A device is attached right now.
	InUse,
	/// Another setup is running.
	Busy,
	/// It took too long.
	Timeout,
	/// Windows refused; the log has the details.
	Failed,
}

impl Outcome {
	pub const ALL: [Self; 16] = [
		Self::Done,
		Self::Nothing,
		Self::RestartNeeded,
		Self::WouldAct,
		Self::NotElevated,
		Self::UsbBoot,
		Self::OldWindows,
		Self::WrongArch,
		Self::NoFiles,
		Self::BadFiles,
		Self::Official,
		Self::OtherProgram,
		Self::InUse,
		Self::Busy,
		Self::Timeout,
		Self::Failed,
	];

	/// The process exit code. `installer-hooks.nsh` and `pulsar-setup` know these numbers.
	pub fn code(self) -> i32 {
		match self {
			Self::Done | Self::Nothing => 0,
			Self::RestartNeeded => 3010, // ERROR_SUCCESS_REBOOT_REQUIRED
			Self::WouldAct => 100,
			Self::NotElevated => 5, // ERROR_ACCESS_DENIED
			Self::UsbBoot => 20,
			Self::OldWindows => 21,
			Self::WrongArch => 22,
			Self::NoFiles => 23,
			Self::BadFiles => 24,
			Self::Official => 25,
			Self::OtherProgram => 26,
			Self::InUse => 27,
			Self::Busy => 28,
			Self::Timeout => 29,
			Self::Failed => 30,
		}
	}

	/// The outcome behind an exit code of our own process.
	pub fn from_code(code: i32) -> Self {
		Self::ALL.into_iter().find(|o| o.code() == code).unwrap_or(Self::Failed)
	}

	/// The key the UI texts use (`usbip.out.<name>`).
	pub fn name(self) -> &'static str {
		match self {
			Self::Done | Self::Nothing | Self::WouldAct => "done",
			Self::RestartNeeded => "restart",
			Self::NotElevated => "declined",
			Self::UsbBoot => "usbBoot",
			Self::OldWindows => "oldWindows",
			Self::WrongArch => "wrongArch",
			Self::NoFiles => "noFiles",
			Self::BadFiles => "badFiles",
			Self::Official => "official",
			Self::OtherProgram => "otherProgram",
			Self::InUse => "inUse",
			Self::Busy => "busy",
			Self::Timeout | Self::Failed => "failed",
		}
	}
}

/// Where Windows started from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootDisk {
	Internal,
	Usb,
	/// Could not be read. Treated like USB: a PC that no longer starts is worse than a missing
	/// controller feature.
	Unknown,
}

/// A driver package Pulsar added to Windows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Package {
	/// Its name there, `oem12.inf`.
	pub oem: String,
	/// The hash of the INF, checked before deleting: Windows can give the name to another one.
	pub sha256: String,
}

/// What Pulsar installed (`HKLM\SOFTWARE\Pulsar\UsbipDriver`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marker {
	pub version: String,
	/// Instance id of the device we created.
	pub node: Option<String>,
	/// Only packages that were not there before.
	pub packages: Vec<Package>,
}

#[derive(Clone, Debug)]
pub struct Facts {
	pub files: FileSet,
	pub native: Option<Arch>,
	pub build: u32,
	pub boot: BootDisk,
	/// The official usbip-win2 is installed.
	pub official: bool,
	/// Instance ids of the usbip-win2 host controllers on this PC.
	pub nodes: Vec<String>,
	pub marker: Option<Marker>,
	/// Devices attached to our controller; `None` when it does not answer.
	pub attached: Option<usize>,
	/// The engine can plug a virtual pad in right now.
	pub works: bool,
	/// Another Pulsar is installed on this PC (another Windows user's, or an all-users one).
	pub other_pulsar: bool,
}

impl Facts {
	/// Our controller, when it is there. Its name says so, so a setup that died before it wrote
	/// the record is recognised too.
	pub fn our_node(&self) -> Option<&str> {
		self.nodes.iter().map(String::as_str).find(|n| is_ours(n))
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Setup {
	Nothing,
	/// Nothing is installed: both packages and the device.
	Install,
	/// Ours is there: the same steps again on the same device (repair, or a newer driver).
	Again,
	/// The official one was installed next to ours: take our device away, keep everything else.
	RemoveOurNode(String),
	Refuse(Outcome),
}

/// `repair`: the user asked for it; otherwise an installer or update runs, which never touches
/// a driver that is there and unchanged.
pub fn setup(f: &Facts, repair: bool) -> Setup {
	let idle = f.attached.unwrap_or(0) == 0;
	if f.official {
		return match f.our_node() {
			Some(n) if f.nodes.len() > 1 && idle => Setup::RemoveOurNode(n.to_string()),
			_ if repair && !f.works => Setup::Refuse(Outcome::Official),
			_ => Setup::Nothing,
		};
	}
	if f.nodes.is_empty() {
		return match possible(f) {
			Ok(()) => Setup::Install,
			Err(o) => Setup::Refuse(o),
		};
	}
	// Nobody's but ours: a driver update goes to every controller on the PC, so with another
	// program's next to ours it would change that one as well.
	if f.our_node().is_none() || f.nodes.len() > 1 {
		return if repair && !f.works {
			Setup::Refuse(Outcome::OtherProgram)
		} else {
			Setup::Nothing
		};
	}
	let outdated = f.marker.as_ref().is_some_and(|m| older(&m.version, VERSION));
	if !outdated && (f.works || !repair) {
		return Setup::Nothing;
	}
	if !idle {
		return Setup::Refuse(Outcome::InUse);
	}
	match possible(f) {
		Ok(()) => Setup::Again,
		Err(o) => Setup::Refuse(o),
	}
}

/// Whether this PC may get the driver at all.
fn possible(f: &Facts) -> Result<(), Outcome> {
	match (f.files, f.native) {
		(FileSet::Missing, _) => return Err(Outcome::NoFiles),
		(FileSet::Damaged, _) => return Err(Outcome::BadFiles),
		(FileSet::Complete(a), n) if Some(a) != n => return Err(Outcome::WrongArch),
		_ => {}
	}
	if f.build < MIN_BUILD {
		return Err(Outcome::OldWindows);
	}
	if f.boot != BootDisk::Internal {
		return Err(Outcome::UsbBoot);
	}
	Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Remove {
	/// Pulsar installed nothing (or it is gone).
	Nothing,
	/// Our device and our packages.
	All,
	/// Only our device: the official usbip-win2 uses the packages.
	OurNode(String),
	Keep(Outcome),
}

/// When Pulsar is uninstalled and the user asked for the driver to go too.
pub fn remove(f: &Facts) -> Remove {
	if f.marker.is_none() && f.our_node().is_none() {
		return Remove::Nothing;
	}
	if f.attached.unwrap_or(0) > 0 {
		return Remove::Keep(Outcome::InUse);
	}
	let ours = f.our_node();
	if f.official {
		return match ours {
			Some(n) if f.nodes.len() > 1 => Remove::OurNode(n.to_string()),
			_ => Remove::Keep(Outcome::Official),
		};
	}
	if f.other_pulsar || f.nodes.len() > usize::from(ours.is_some()) {
		return Remove::Keep(Outcome::OtherProgram);
	}
	Remove::All
}

/// Whether an install works only after a restart. `filter`: Windows could not restart every USB
/// hub to put the filter on it, because a program holds a USB device open (seen with ASUS
/// Armoury Crate, 2026-11-11). `controller`: it could not start our host controller. `new`:
/// this setup created that controller; its own hub then starts with the filter, and the filter
/// does nothing on the PC's real hubs, so those can wait for the next start.
pub fn install_needs_restart(filter: bool, controller: bool, new: bool) -> bool {
	controller || (filter && !new)
}

/// How a removal ended. `left`: packages of ours are still in Windows; `refused`: Windows
/// rejected deleting one. It finishes a removal it accepted at the next start, but nothing
/// tries a refused one again, so that is never "after a restart".
pub fn removed(left: bool, refused: bool, restart: bool) -> Outcome {
	if left && (refused || !restart) {
		Outcome::Failed
	} else if restart {
		Outcome::RestartNeeded
	} else {
		Outcome::Done
	}
}

/// `a < b` for dotted versions; a missing or odd part counts as 0.
pub fn older(a: &str, b: &str) -> bool {
	let parse = |s: &str| -> Vec<u64> {
		let mut v: Vec<u64> = s.trim().split('.').map(|p| p.trim().parse().unwrap_or(0)).collect();
		while v.last() == Some(&0) {
			v.pop();
		}
		v
	};
	parse(a) < parse(b)
}

#[cfg(test)]
mod tests {
	use super::*;

	const OURS: &str = r"ROOT\PULSAR_USBIP\0000";
	const THEIRS: &str = r"ROOT\USB\0002";

	/// A clean PC that can take the driver.
	fn clean() -> Facts {
		Facts {
			files: FileSet::Complete(Arch::X64),
			native: Some(Arch::X64),
			build: 26200,
			boot: BootDisk::Internal,
			official: false,
			nodes: vec![],
			marker: None,
			attached: None,
			works: false,
			other_pulsar: false,
		}
	}

	fn installed(version: &str) -> Facts {
		Facts {
			nodes: vec![OURS.into()],
			marker: Some(Marker {
				version: version.into(),
				node: Some(OURS.to_lowercase()),
				packages: vec![],
			}),
			attached: Some(0),
			works: true,
			..clean()
		}
	}

	#[test]
	fn a_clean_pc_gets_it() {
		assert_eq!(setup(&clean(), false), Setup::Install);
		assert_eq!(setup(&clean(), true), Setup::Install);
	}

	#[test]
	fn an_update_leaves_an_installed_driver_alone() {
		assert_eq!(setup(&installed(VERSION), false), Setup::Nothing);
		assert_eq!(setup(&installed(VERSION), true), Setup::Nothing);
		// Not even when it does not answer (a restart may be pending); a repair does something.
		let f = Facts { works: false, attached: None, ..installed(VERSION) };
		assert_eq!(setup(&f, false), Setup::Nothing);
		assert_eq!(setup(&f, true), Setup::Again);
		// An older Pulsar over a newer driver.
		assert_eq!(setup(&installed("9.0"), false), Setup::Nothing);
	}

	#[test]
	fn a_newer_driver_replaces_only_ours_and_only_when_idle() {
		let f = installed("0.9.7.9");
		assert_eq!(setup(&f, false), Setup::Again);
		let busy = Facts { attached: Some(1), ..f };
		assert_eq!(setup(&busy, false), Setup::Refuse(Outcome::InUse));
	}

	#[test]
	fn the_official_one_is_never_touched() {
		let f = Facts { official: true, ..clean() };
		assert_eq!(setup(&f, false), Setup::Nothing);
		assert_eq!(setup(&f, true), Setup::Refuse(Outcome::Official));
		let f = Facts { nodes: vec![THEIRS.into()], works: true, ..f };
		assert_eq!(setup(&f, false), Setup::Nothing);
		assert_eq!(setup(&f, true), Setup::Nothing);
	}

	#[test]
	fn the_official_one_installed_next_to_ours() {
		let f = Facts {
			official: true,
			nodes: vec![OURS.into(), THEIRS.into()],
			..installed(VERSION)
		};
		assert_eq!(setup(&f, false), Setup::RemoveOurNode(OURS.into()));
		assert_eq!(remove(&f), Remove::OurNode(OURS.into()));
		// Not while a pad is plugged into it.
		let busy = Facts { attached: Some(1), ..f.clone() };
		assert_eq!(setup(&busy, false), Setup::Nothing);
		assert_eq!(remove(&busy), Remove::Keep(Outcome::InUse));
		// Two devices, none of them ours; or ours is the only one: hands off.
		let f2 = Facts { nodes: vec![r"ROOT\USB\0000".into(), THEIRS.into()], ..f.clone() };
		assert_eq!(setup(&f2, false), Setup::Nothing);
		let f3 = Facts { nodes: vec![OURS.into()], ..f };
		assert_eq!(setup(&f3, false), Setup::Nothing);
		assert_eq!(remove(&f3), Remove::Keep(Outcome::Official));
	}

	#[test]
	fn another_programs_driver_is_left_alone() {
		let f = Facts { nodes: vec![THEIRS.into()], ..clean() };
		assert_eq!(setup(&f, false), Setup::Nothing);
		assert_eq!(setup(&f, true), Setup::Refuse(Outcome::OtherProgram));
		assert_eq!(remove(&f), Remove::Nothing);
		let both = Facts { nodes: vec![OURS.into(), THEIRS.into()], ..installed(VERSION) };
		assert_eq!(remove(&both), Remove::Keep(Outcome::OtherProgram));
	}

	#[test]
	fn another_programs_controller_next_to_ours_is_never_updated() {
		let f = Facts { nodes: vec![OURS.into(), THEIRS.into()], ..installed("0.9.7.9") };
		assert_eq!(setup(&f, false), Setup::Nothing);
		assert_eq!(setup(&f, true), Setup::Nothing);
		let dead = Facts { works: false, attached: None, ..f };
		assert_eq!(setup(&dead, false), Setup::Nothing);
		assert_eq!(setup(&dead, true), Setup::Refuse(Outcome::OtherProgram));
	}

	/// Ours was removed (by the official uninstaller, say) and another program's controller got
	/// the id the record still names.
	#[test]
	fn an_id_in_an_old_record_does_not_make_a_controller_ours() {
		let mut f = Facts { nodes: vec![THEIRS.into()], ..installed("0.9.7.9") };
		f.marker.as_mut().unwrap().node = Some(THEIRS.into());
		assert_eq!(f.our_node(), None);
		assert_eq!(setup(&f, false), Setup::Nothing);
		assert_eq!(remove(&f), Remove::Keep(Outcome::OtherProgram));
	}

	#[test]
	fn a_setup_that_died_before_its_record_is_still_ours() {
		let f = Facts { marker: None, works: false, attached: None, ..installed(VERSION) };
		assert_eq!(setup(&f, false), Setup::Nothing);
		assert_eq!(setup(&f, true), Setup::Again);
		assert_eq!(remove(&f), Remove::All);
	}

	#[test]
	fn names_of_our_controller() {
		assert!(is_ours(OURS) && is_ours(&OURS.to_lowercase()));
		for id in [THEIRS, r"ROOT\PULSAR_USBIP2\0000", r"USB\PULSAR_USBIP\0000", "PULSAR_USBIP", ""] {
			assert!(!is_ours(id), "{id}");
		}
	}

	#[test]
	fn pcs_that_must_not_get_it() {
		let no = |f: Facts, o| assert_eq!(setup(&f, true), Setup::Refuse(o));
		no(Facts { boot: BootDisk::Usb, ..clean() }, Outcome::UsbBoot);
		no(Facts { boot: BootDisk::Unknown, ..clean() }, Outcome::UsbBoot);
		no(Facts { build: 17763, ..clean() }, Outcome::OldWindows);
		no(Facts { native: Some(Arch::Arm64), ..clean() }, Outcome::WrongArch);
		no(Facts { native: None, ..clean() }, Outcome::WrongArch);
		no(Facts { files: FileSet::Missing, ..clean() }, Outcome::NoFiles);
		no(Facts { files: FileSet::Damaged, ..clean() }, Outcome::BadFiles);
		// The same for a repair of ours.
		no(
			Facts { boot: BootDisk::Usb, works: false, attached: None, ..installed(VERSION) },
			Outcome::UsbBoot,
		);
	}

	#[test]
	fn removing_takes_only_what_pulsar_installed() {
		assert_eq!(remove(&clean()), Remove::Nothing);
		assert_eq!(remove(&installed(VERSION)), Remove::All);
		assert_eq!(
			remove(&Facts { attached: Some(2), ..installed(VERSION) }),
			Remove::Keep(Outcome::InUse)
		);
		// Another user's Pulsar still needs it.
		assert_eq!(
			remove(&Facts { other_pulsar: true, ..installed(VERSION) }),
			Remove::Keep(Outcome::OtherProgram)
		);
		// A setup that got only as far as the packages, or a device someone else removed.
		let f = Facts { nodes: vec![], attached: None, ..installed(VERSION) };
		assert_eq!(remove(&f), Remove::All);
		// Our device is gone and another one is there.
		let f = Facts { nodes: vec![THEIRS.into()], attached: None, ..installed(VERSION) };
		assert_eq!(remove(&f), Remove::Keep(Outcome::OtherProgram));
	}

	#[test]
	fn a_real_hub_in_use_asks_for_no_restart() {
		// (filter, controller, new)
		assert!(!install_needs_restart(false, false, true));
		assert!(!install_needs_restart(true, false, true), "only the PC's own hubs wait");
		// A repair keeps the controller: its hub may be the one that still lacks the filter.
		assert!(install_needs_restart(true, false, false));
		assert!(install_needs_restart(false, true, true));
	}

	#[test]
	fn a_package_windows_refused_to_delete_is_not_gone_after_a_restart() {
		assert_eq!(removed(false, false, false), Outcome::Done);
		assert_eq!(removed(false, false, true), Outcome::RestartNeeded);
		assert_eq!(removed(true, false, true), Outcome::RestartNeeded);
		assert_eq!(removed(true, true, true), Outcome::Failed);
		assert_eq!(removed(true, false, false), Outcome::Failed);
	}

	#[test]
	fn exit_codes_are_distinct_and_come_back() {
		for o in Outcome::ALL {
			let back = Outcome::from_code(o.code());
			assert_eq!(back.name(), o.name());
			if o != Outcome::Nothing {
				assert_eq!(back, o);
			}
		}
		assert_eq!(Outcome::from_code(-1), Outcome::Failed);
	}

	#[test]
	fn every_outcome_has_a_text_in_the_settings() {
		for json in [
			include_str!("../../../src/lib/i18n/en.json"),
			include_str!("../../../src/lib/i18n/tr.json"),
			include_str!("../../../src/lib/i18n/ru.json"),
			include_str!("../../../src/lib/i18n/kk.json"),
			include_str!("../../../src/lib/i18n/zh.json"),
		] {
			let v: serde_json::Value = serde_json::from_str(json).unwrap();
			for o in Outcome::ALL {
				let key = format!("usbip.out.{}", o.name());
				assert!(v[&key].is_string(), "{key}");
			}
		}
	}

	/// The installers carry the numbers as text.
	#[test]
	fn the_installers_know_the_codes() {
		let nsh = include_str!("../../installer-hooks.nsh");
		let setup = include_str!("../../../crates/pulsar-setup/src/drivers.rs");
		for (o, name) in [
			(Outcome::WouldAct, "WOULD_ACT"),
			(Outcome::RestartNeeded, "RESTART"),
			(Outcome::NotElevated, "NOT_ELEVATED"),
			(Outcome::UsbBoot, "USB_BOOT"),
			(Outcome::OldWindows, "OLD_WINDOWS"),
			(Outcome::OtherProgram, "OTHER_PROGRAM"),
			(Outcome::InUse, "IN_USE"),
		] {
			assert!(
				setup.contains(&format!("const {name}: i32 = {};", o.code())),
				"pulsar-setup {name}"
			);
			assert!(
				nsh.contains(&format!("!define USBIP_{name} {}", o.code())),
				"installer-hooks.nsh {name}"
			);
		}
	}

	#[test]
	fn versions() {
		assert!(older("0.9.7", "0.9.8.1") && older("0.9.8", "0.9.8.1") && older("", "0.1"));
		assert!(!older("0.9.8.1", "0.9.8.1") && !older("0.10", "0.9.8.1"));
		assert!(!older("1.0.0", "1.0") && !older("1.0", "1.0.0"));
	}
}
