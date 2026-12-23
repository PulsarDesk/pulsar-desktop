//! What to do about a driver, decided from facts alone.
#![cfg_attr(not(windows), allow(dead_code))]

use super::catalog::Driver;
use super::files::{Arch, FileSet};

/// How a setup or removal ended. The installers get [`code`](Self::code), the settings
/// [`text_key`](Self::text_key).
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
	/// The driver's official product is installed, but does not answer; its own installer
	/// repairs it.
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

	/// The UI text for this outcome. Two of them say something else for each driver.
	pub fn text_key(self, driver: &Driver) -> String {
		let whose = match self {
			Self::OldWindows | Self::Official => driver.id,
			_ => "driver",
		};
		format!("{whose}.out.{}", self.name())
	}

	fn name(self) -> &'static str {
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

/// What Pulsar installed ([`Driver::record`]).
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
	pub driver: &'static Driver,
	pub files: FileSet,
	pub native: Option<Arch>,
	pub build: u32,
	pub boot: BootDisk,
	/// The driver's official product is installed.
	pub official: bool,
	/// Instance ids of this driver's devices on this PC, whoever made them.
	pub nodes: Vec<String>,
	/// Devices without any driver, left behind when an official product was removed next to ours.
	/// Nothing can use them, so they are in the way of nobody but us: not in [`nodes`](Self::nodes),
	/// and [`Setup::Install`] and [`Setup::Again`] take them away first.
	pub leftovers: Vec<String>,
	pub marker: Option<Marker>,
	/// Pads plugged in; `None` when it does not answer.
	pub attached: Option<usize>,
	/// The engine can plug a virtual pad in right now.
	pub works: bool,
	/// Another Pulsar is installed on this PC (another Windows user's, or an all-users one).
	pub other_pulsar: bool,
}

impl Facts {
	/// Our device, when it is there. Its name says so, so a setup that died before it wrote
	/// the record is recognised too.
	pub fn our_node(&self) -> Option<&str> {
		self.nodes.iter().map(String::as_str).find(|n| self.driver.is_ours(n))
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Setup {
	Nothing,
	/// Nothing is installed: both packages and the device.
	Install,
	/// Ours is there: the same steps again on the same device (repair, or a newer driver).
	Again,
	/// The official one was installed next to ours and works only alone ([`Driver::alone`]): take
	/// our device away, keep everything else.
	RemoveOurNode(String),
	Refuse(Outcome),
}

/// `repair`: the user asked for it; otherwise an installer or update runs, which never touches
/// a driver that is there and unchanged.
pub fn setup(f: &Facts, repair: bool) -> Setup {
	let idle = f.attached.unwrap_or(0) == 0;
	if f.official {
		return match f.our_node() {
			Some(n) if f.driver.alone && f.nodes.len() > 1 && idle => Setup::RemoveOurNode(n.to_string()),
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
	// Nobody's but ours: a driver update goes to every such device on the PC, so with another
	// program's next to ours it would change that one as well.
	if f.our_node().is_none() || f.nodes.len() > 1 {
		return if repair && !f.works {
			Setup::Refuse(Outcome::OtherProgram)
		} else {
			Setup::Nothing
		};
	}
	let outdated = f.marker.as_ref().is_some_and(|m| older(&m.version, f.driver.version));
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
	if f.build < f.driver.min_build(f.native) {
		return Err(Outcome::OldWindows);
	}
	if f.driver.usb_filter.is_some() && f.boot != BootDisk::Internal {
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
	/// Only our device: the official product uses the packages.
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

/// A device nothing can use any more: another program's, without a driver. Not while its official
/// product is installed (which can repair it), nor when Windows only waits for a restart.
pub fn leftover(ours: bool, official: bool, has_driver: bool, needs_restart: bool) -> bool {
	!ours && !official && !has_driver && !needs_restart
}

/// Whether an install works only after a restart. `filter`: Windows could not restart every USB
/// hub to put the filter on it, because a program holds a USB device open (seen with ASUS
/// Armoury Crate, 2026-11-11). `controller`: it could not start our host controller. `new`:
/// this setup created that controller; its own hub then starts with the filter, and the filter
/// does nothing on the PC's real hubs, so those can wait for the next start.
pub fn install_needs_restart(filter: bool, controller: bool, new: bool) -> bool {
	controller || (filter && !new)
}

/// The driver is in place but does not answer. `problem`: what Windows says about our device, 0 =
/// nothing. Only a restart that Windows asks for, or a device without a problem, can still turn
/// out well by itself. A driver Windows blocks (39, 48, 52) never will, so do not promise it.
pub fn silent_driver(problem: u32) -> Outcome {
	const CM_PROB_NEED_RESTART: u32 = 14;
	match problem {
		0 | CM_PROB_NEED_RESTART => Outcome::RestartNeeded,
		_ => Outcome::Failed,
	}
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

/// The official ViGEmBus by its name in Windows' list of programs: "ViGEm Bus Driver", before
/// 1.17 "Nefarius Virtual Gamepad Emulation Bus Driver".
pub fn is_official_vigem(display_name: &str) -> bool {
	let n = display_name.to_ascii_lowercase();
	n.contains("vigem") || n.contains("virtual gamepad emulation")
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
	use super::super::catalog::{ALL, USBIP, VIGEM};
	use super::*;

	const VERSION: &str = USBIP.version;

	const OURS: &str = r"ROOT\PULSAR_USBIP\0000";
	const THEIRS: &str = r"ROOT\USB\0002";

	/// A clean PC that can take the driver.
	fn clean() -> Facts {
		Facts {
			driver: &USBIP,
			files: FileSet::Complete(Arch::X64),
			native: Some(Arch::X64),
			build: 26200,
			boot: BootDisk::Internal,
			official: false,
			nodes: vec![],
			leftovers: vec![],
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
		assert!(USBIP.is_ours(OURS) && USBIP.is_ours(&OURS.to_lowercase()));
		for id in [THEIRS, r"ROOT\PULSAR_USBIP2\0000", r"USB\PULSAR_USBIP\0000", "PULSAR_USBIP", ""] {
			assert!(!USBIP.is_ours(id), "{id}");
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

	/// ViGEmBus: other programs use the same driver, so every way it can be there counts.
	mod vigem {
		use super::*;

		const OURS: &str = r"ROOT\PULSAR_VIGEM\0000";
		const OFFICIAL: &str = r"ROOT\SYSTEM\0001";

		fn pc(nodes: &[&str], works: bool) -> Facts {
			Facts {
				driver: &VIGEM,
				nodes: nodes.iter().map(|n| n.to_string()).collect(),
				works,
				attached: Some(0),
				..clean()
			}
		}

		fn with_ours(nodes: &[&str], works: bool) -> Facts {
			let marker = Marker {
				version: VIGEM.version.into(),
				node: Some(OURS.into()),
				packages: vec![],
			};
			Facts { marker: Some(marker), ..pc(nodes, works) }
		}

		#[test]
		fn a_clean_pc_gets_it_even_on_a_usb_disk() {
			assert_eq!(setup(&pc(&[], false), false), Setup::Install);
			let f = Facts { boot: BootDisk::Usb, ..pc(&[], false) };
			assert_eq!(setup(&f, false), Setup::Install);
		}

		#[test]
		fn which_windows() {
			let no = |f: Facts, o| assert_eq!(setup(&f, false), Setup::Refuse(o));
			no(Facts { build: 10586, ..pc(&[], false) }, Outcome::OldWindows);
			assert_eq!(setup(&Facts { build: 14393, ..pc(&[], false) }, false), Setup::Install);
			let arm = Facts {
				files: FileSet::Complete(Arch::Arm64),
				native: Some(Arch::Arm64),
				build: 15063,
				..pc(&[], false)
			};
			no(arm.clone(), Outcome::OldWindows);
			assert_eq!(setup(&Facts { build: 16299, ..arm.clone() }, false), Setup::Install);
			// The x64 Pulsar on an ARM64 PC.
			no(Facts { files: FileSet::Complete(Arch::X64), ..arm }, Outcome::WrongArch);
		}

		#[test]
		fn the_official_one_is_there() {
			let f = Facts { official: true, ..pc(&[OFFICIAL], true) };
			assert_eq!(setup(&f, false), Setup::Nothing);
			assert_eq!(setup(&f, true), Setup::Nothing);
			assert_eq!(remove(&f), Remove::Nothing);
			let dead = Facts { works: false, ..f };
			assert_eq!(setup(&dead, false), Setup::Nothing);
			assert_eq!(setup(&dead, true), Setup::Refuse(Outcome::Official));
		}

		/// HP's changed ViGEmBus, found by the interface it offers.
		#[test]
		fn another_programs_bus() {
			let f = pc(&[r"SWD\DRIVERENUM\HPOMEN"], true);
			assert_eq!(setup(&f, false), Setup::Nothing);
			assert_eq!(setup(&f, true), Setup::Nothing);
			assert_eq!(remove(&f), Remove::Nothing);
			let next_to_ours = with_ours(&[OURS, r"SWD\DRIVERENUM\HPOMEN"], true);
			assert_eq!(setup(&next_to_ours, false), Setup::Nothing);
			assert_eq!(remove(&next_to_ours), Remove::Keep(Outcome::OtherProgram));
		}

		#[test]
		fn the_official_one_was_installed_after_ours() {
			let f = Facts { official: true, ..with_ours(&[OURS, OFFICIAL], true) };
			// Both stay; one of them works.
			assert_eq!(setup(&f, false), Setup::Nothing);
			assert_eq!(setup(&f, true), Setup::Nothing);
			// Only our device goes with Pulsar, never the package they share.
			assert_eq!(remove(&f), Remove::OurNode(OURS.into()));
			let busy = Facts { attached: Some(1), ..f };
			assert_eq!(remove(&busy), Remove::Keep(Outcome::InUse));
		}

		/// Its uninstaller removes the package and one ViGEmBus device: ours, and its own stays
		/// behind without a driver (seen 2026-12-23).
		#[test]
		fn the_official_one_was_removed_later_and_took_ours() {
			let f = Facts { leftovers: vec![OFFICIAL.into()], ..with_ours(&[], false) };
			assert_eq!(setup(&f, false), Setup::Install);
			assert_eq!(setup(&f, true), Setup::Install);
		}

		#[test]
		fn an_update_and_an_uninstall() {
			let f = with_ours(&[OURS], true);
			assert_eq!(setup(&f, false), Setup::Nothing);
			assert_eq!(remove(&f), Remove::All);
			assert_eq!(remove(&Facts { attached: Some(1), ..f.clone() }), Remove::Keep(Outcome::InUse));
			assert_eq!(remove(&Facts { other_pulsar: true, ..f }), Remove::Keep(Outcome::OtherProgram));
		}

		#[test]
		fn names() {
			for n in [
				"ViGEm Bus Driver",
				"Nefarius Virtual Gamepad Emulation Bus Driver",
				"Nefarius ViGEm Bus Driver 1.17.333",
			] {
				assert!(is_official_vigem(n), "{n}");
			}
			for n in ["DS4Windows", "HidHide", "Nefarius DsHidMini", "Pulsar", ""] {
				assert!(!is_official_vigem(n), "{n}");
			}
			assert!(VIGEM.is_ours(OURS) && !VIGEM.is_ours(OFFICIAL));
			assert!(older("1.16.115.0", "1.17") && !older("1.17.333.0", "1.17"));
			assert!(!older("1.21.442.0", "1.17") && !older("10.1.0.0", "1.17"));
		}
	}

	#[test]
	fn only_a_dead_device_of_a_removed_product_is_a_leftover() {
		assert!(leftover(false, false, false, false));
		for (ours, official, has_driver, needs_restart) in
			[(true, false, false, false), (false, true, false, false), (false, false, true, false), (false, false, false, true)]
		{
			assert!(!leftover(ours, official, has_driver, needs_restart));
		}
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
	fn a_driver_windows_blocks_is_not_promised_after_a_restart() {
		assert_eq!(silent_driver(0), Outcome::RestartNeeded);
		assert_eq!(silent_driver(14), Outcome::RestartNeeded);
		for blocked in [10, 28, 39, 48, 52] {
			assert_eq!(silent_driver(blocked), Outcome::Failed);
		}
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
			for d in ALL {
				for o in Outcome::ALL {
					let key = o.text_key(d);
					assert!(v[&key].is_string(), "{key}");
				}
				for k in ["title", "missing", "busy"] {
					assert!(v[format!("{}.{k}", d.id)].is_string(), "{} {k}", d.id);
				}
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
			(Outcome::WrongArch, "WRONG_ARCH"),
			(Outcome::OtherProgram, "OTHER_PROGRAM"),
			(Outcome::InUse, "IN_USE"),
		] {
			assert!(
				setup.contains(&format!("const {name}: i32 = {};", o.code())),
				"pulsar-setup {name}"
			);
			assert!(
				nsh.contains(&format!("!define DRIVER_{name} {}", o.code())),
				"installer-hooks.nsh {name}"
			);
		}
	}

	/// The NSIS installer is elevated and starts from a folder the user can write to.
	#[test]
	fn the_nsis_hooks_start_programs_by_full_path() {
		let nsh = include_str!("../../installer-hooks.nsh");
		let runs: Vec<&str> = nsh
			.lines()
			.map(str::trim)
			.filter_map(|l| l.strip_prefix("ExecWait ").or_else(|| l.strip_prefix("nsExec::ExecToLog ")))
			.collect();
		assert!(runs.len() > 5);
		for r in runs {
			assert!(r.starts_with("'\"$INSTDIR\\") || r.starts_with("'\"$SYSDIR\\"), "{r}");
		}
	}

	#[test]
	fn versions() {
		assert!(older("0.9.7", "0.9.8.1") && older("0.9.8", "0.9.8.1") && older("", "0.1"));
		assert!(!older("0.9.8.1", "0.9.8.1") && !older("0.10", "0.9.8.1"));
		assert!(!older("1.0.0", "1.0") && !older("1.0", "1.0.0"));
	}
}
