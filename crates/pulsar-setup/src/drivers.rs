//! The drivers the per-user install sets up for a Pulsar host's virtual controllers: ViGEmBus
//! (Xbox 360, DualShock 4) and usbip-win2 (a wired DualSense).
//!
//! `pulsar.exe` decides and does the work (`src-tauri/src/driver_setup`): `--<driver>-setup` and
//! `--<driver>-remove`, and with `--check` it only answers whether there is something to do.
//! That needs no admin rights, so this installer raises a UAC prompt only when it must, and one
//! for everything. A driver that is there already is never changed. A declined prompt or a
//! failure never fails the Pulsar install: the host then just does not offer that controller,
//! and Settings, Controllers can repair it. The headless `/S` install never prompts, so it
//! skips the drivers.

use std::path::Path;

use crate::i18n;

// Exit codes of `pulsar.exe --<driver>-*` (a test in the app compares the numbers).
const WOULD_ACT: i32 = 100;
const RESTART: i32 = 3010;
const NOT_ELEVATED: i32 = 5;
const USB_BOOT: i32 = 20;
const OLD_WINDOWS: i32 = 21;
const WRONG_ARCH: i32 = 22;
const OTHER_PROGRAM: i32 = 26;
const IN_USE: i32 = 27;
/// ShellExecute's code for a declined UAC prompt (`firewall::run_elevated`).
const DECLINED: i32 = 1223;
const FAILED: i32 = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Driver {
	Vigem,
	Usbip,
}

/// The drivers this installer sets up. Without one of them here, the app's settings still
/// offer to install it.
pub const INSTALLED: &[Driver] = &[Driver::Vigem, Driver::Usbip];
/// The drivers an uninstall offers to remove.
pub const ALL: &[Driver] = &[Driver::Vigem, Driver::Usbip];

impl Driver {
	/// As in pulsar.exe's flags.
	pub fn id(self) -> &'static str {
		match self {
			Self::Vigem => "vigem",
			Self::Usbip => "usbip",
		}
	}

	fn setup(self) -> String {
		format!("--{}-setup", self.id())
	}

	fn remove(self) -> String {
		format!("--{}-remove", self.id())
	}

	/// Windows restarts the USB hubs when this one is installed or removed.
	fn pauses_usb(self) -> bool {
		self == Self::Usbip
	}

	/// The label of the uninstall's checkbox.
	pub fn remove_label(self) -> &'static str {
		i18n::t(match self {
			Self::Vigem => "uninstall.vigem",
			Self::Usbip => "uninstall.usbip",
		})
	}
}

/// What to tell the user before the prompt, an i18n key.
pub fn hint(drivers: &[Driver]) -> &'static str {
	if drivers.iter().any(|d| d.pauses_usb()) {
		"driver.usbPause"
	} else {
		"installing.approveAdmin"
	}
}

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

/// A sentence for the user about a driver: an i18n key, and the code for `{code}` in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Note {
	pub driver: Driver,
	key: &'static str,
	code: i32,
}

/// Which drivers must be installed (needs admin rights), and what to say about those this PC
/// does not get.
pub fn setup_needed(dir: &Path) -> (Vec<Driver>, Vec<Note>) {
	needed(INSTALLED.iter().map(|&d| (d, check(dir, &d.setup()))))
}

fn needed(checks: impl Iterator<Item = (Driver, i32)>) -> (Vec<Driver>, Vec<Note>) {
	let (mut install, mut notes) = (Vec::new(), Vec::new());
	for (d, code) in checks {
		match code {
			WOULD_ACT => install.push(d),
			_ => notes.extend(setup_note(d, code)),
		}
	}
	(install, notes)
}

/// The drivers Pulsar installed and nothing else is known to use, so an uninstall can offer to
/// remove them.
pub fn removable(dir: &Path) -> Vec<Driver> {
	ALL.iter().copied().filter(|d| check(dir, &d.remove()) == WOULD_ACT).collect()
}

/// Run pulsar.exe elevated once: with `flags`, and to set up (or remove) `drivers`. What to tell
/// about them.
pub fn run(dir: &Path, mut flags: Vec<String>, drivers: &[Driver], remove: bool) -> Vec<Note> {
	flags.extend(drivers.iter().map(|d| if remove { d.remove() } else { d.setup() }));
	if flags.is_empty() {
		return Vec::new();
	}
	// One exit code can not tell about several drivers, so each one's is written down with this
	// number, which says that it is from this run.
	let run = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map_or(0, |t| t.subsec_nanos() ^ t.as_secs() as u32 ^ std::process::id());
	if !drivers.is_empty() {
		flags.push(format!("--run-id={run}"));
	}
	let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
	if drivers.iter().any(|d| d.pauses_usb()) {
		// Time to read the hint: the prompt dims the window.
		std::thread::sleep(std::time::Duration::from_secs(3));
	}
	let code = crate::firewall::run_elevated(dir, &flags);
	drivers
		.iter()
		.filter_map(|&d| {
			let own = written(d).and_then(|v| of_run(&v, run));
			if remove {
				return remove_note(d, own.unwrap_or(code));
			}
			// Without a written result: the exit code, but do not believe a 0.
			let code = match own {
				Some(c) => c,
				None if code == 0 && check(dir, &d.setup()) == WOULD_ACT => FAILED,
				None => code,
			};
			setup_note(d, code)
		})
		.collect()
}

/// `<run>:<code>`, when it is from this run.
fn of_run(value: &str, run: u32) -> Option<i32> {
	let (id, code) = value.split_once(':')?;
	(id.parse() == Ok(run)).then(|| code.parse().ok())?
}

/// What the elevated pulsar.exe wrote down for this driver last.
fn written(d: Driver) -> Option<String> {
	#[cfg(windows)]
	{
		crate::install::machine_value(r"SOFTWARE\Pulsar\DriverSetup", d.id())
	}
	#[cfg(not(windows))]
	{
		let _ = d;
		None
	}
}

/// What to tell after a setup ended with `code`; `None` when all is well.
pub fn setup_note(driver: Driver, code: i32) -> Option<Note> {
	let key = match code {
		0 => return None,
		RESTART => "driver.restart",
		NOT_ELEVATED | DECLINED => "driver.declined",
		USB_BOOT => "driver.usbBoot",
		OLD_WINDOWS => "driver.oldWindows",
		WRONG_ARCH => "driver.wrongArch",
		_ => "driver.failed",
	};
	Some(Note { driver, key, code })
}

/// The same for a removal.
pub fn remove_note(driver: Driver, code: i32) -> Option<Note> {
	let key = match code {
		0 => return None,
		RESTART => "driver.removeRestart",
		OTHER_PROGRAM | IN_USE => "driver.kept",
		NOT_ELEVATED | DECLINED => "driver.removeDeclined",
		_ => "driver.removeFailed",
	};
	Some(Note { driver, key, code })
}

/// All notes as one text, a line each; `None` when there is nothing to tell. Drivers that ended
/// the same way share a line.
pub fn text(notes: &[Note]) -> Option<String> {
	let line = |name: &str, n: &Note| {
		i18n::t(n.key)
			.replace("{driver}", i18n::t(name))
			.replace("{code}", &n.code.to_string())
			.replace(
				"{windows}",
				i18n::t(match n.driver {
					Driver::Vigem => "driver.windows.vigem",
					Driver::Usbip => "driver.windows.usbip",
				}),
			)
	};
	match notes {
		[] => None,
		[a, b] if a.key != "driver.oldWindows" && (a.key, a.code) == (b.key, b.code) => {
			Some(line("driver.name.both", a))
		}
		_ => Some(
			notes
				.iter()
				.map(|n| {
					line(
						match n.driver {
							Driver::Vigem => "driver.name.vigem",
							Driver::Usbip => "driver.name.usbip",
						},
						n,
					)
				})
				.collect::<Vec<_>>()
				.join("\n"),
		),
	}
}

/// Files older releases shipped and this one does not; the extract does not delete them.
pub fn delete_old_files(dir: &Path) {
	let res = dir.join("resources");
	for f in ["usbip/USBip-x64.exe", "usbip/USBip-arm64.exe"] {
		let _ = std::fs::remove_file(res.join(f));
	}
	// The audio driver (Windows never loaded it) and nefconw.exe, which only installed it.
	for d in ["virtual-audio-driver", "nefcon"] {
		let _ = std::fs::remove_dir_all(res.join(d));
	}
	if cfg!(target_arch = "aarch64") {
		// x64 only: it never worked on ARM64.
		let _ = std::fs::remove_dir_all(res.join("interception"));
	}
}

#[cfg(test)]
mod tests {
	use super::Driver::*;
	use super::*;

	const CODES: [i32; 10] =
		[RESTART, NOT_ELEVATED, DECLINED, USB_BOOT, OLD_WINDOWS, WRONG_ARCH, OTHER_PROGRAM, IN_USE, FAILED, -1];

	#[test]
	fn a_prompt_is_raised_only_when_there_is_something_to_do() {
		let n = |a, b| needed([(Vigem, a), (Usbip, b)].into_iter());
		assert_eq!(n(WOULD_ACT, WOULD_ACT), (vec![Vigem, Usbip], vec![]));
		assert_eq!(n(0, 0), (vec![], vec![]));
		assert_eq!(n(WOULD_ACT, USB_BOOT), (vec![Vigem], vec![setup_note(Usbip, USB_BOOT).unwrap()]));
		assert_eq!(n(-1, WOULD_ACT), (vec![Usbip], vec![setup_note(Vigem, -1).unwrap()]));
	}

	#[test]
	fn the_usb_pause_is_told_only_when_there_is_one() {
		assert_eq!(hint(&[Vigem, Usbip]), "driver.usbPause");
		assert_eq!(hint(&[Vigem]), "installing.approveAdmin");
		assert_eq!(hint(&[]), "installing.approveAdmin");
		for s in i18n::all("driver.usbPause") {
			assert!(s.contains("USB") && s.contains("10"), "{s}");
		}
	}

	#[test]
	fn a_result_counts_only_for_its_own_run() {
		assert_eq!(of_run("7:3010", 7), Some(3010));
		assert_eq!(of_run("7:0", 7), Some(0));
		assert_eq!(of_run("7:3010", 8), None);
		assert_eq!(of_run("7:", 7), None);
		assert_eq!(of_run("junk", 7), None);
	}

	#[test]
	fn every_outcome_has_a_text() {
		assert_eq!(setup_note(Vigem, 0), None);
		assert_eq!(remove_note(Usbip, 0), None);
		assert_eq!(text(&[]), None);
		for &d in ALL {
			assert!(!d.remove_label().contains('.'));
			for c in CODES {
				for n in [setup_note(d, c).unwrap(), remove_note(d, c).unwrap()] {
					let s = text(&[n]).unwrap();
					assert!(!s.contains('{') && !s.starts_with("driver."), "{s}");
				}
			}
		}
		assert_eq!(setup_note(Vigem, DECLINED).unwrap().key, setup_note(Vigem, NOT_ELEVATED).unwrap().key);
	}

	/// The longest texts fit where the window draws them (laid out without a window), in the
	/// language this run speaks and in the others.
	#[test]
	fn the_texts_fit_the_window() {
		let ctx = eframe::egui::Context::default();
		ctx.set_fonts(crate::ui::fonts());
		let mut heights = Vec::new();
		let mut out = ctx.run_ui(Default::default(), |ui| {
			let p = ui.painter();
			for l in 0..2 {
				for d in ["uninstall.vigem", "uninstall.usbip"] {
					let w = crate::ui::text_width(p, i18n::all(d)[l], crate::ui::regular(13.0));
					assert!(26.0 + w <= 464.0, "{d} {l}: {w}");
				}
				// As `ui::banner` lays a text out, for two drivers that ended differently.
				let longest = CODES
					.iter()
					.flat_map(|&c| [setup_note(Usbip, c).unwrap(), remove_note(Usbip, c).unwrap()])
					.map(|n| {
						let s = i18n::all(n.key)[l]
							.replace("{driver}", i18n::all("driver.name.usbip")[l])
							.replace("{windows}", i18n::all("driver.windows.vigem")[l])
							.replace("{code}", "-1");
						let job = crate::ui::text_job(&s, crate::ui::regular(12.5), Default::default(), 18.0, 414.0, 0, false);
						p.layout_job(job).size().y
					})
					.fold(0.0, f32::max);
				heights.push(longest);
			}
		});
		out.textures_delta.clear(); // nothing draws them
		// Below the three rows of the "done" screen (from y 205) to the footer at y 316.
		assert!(heights.iter().all(|h| 2.0 * h + 20.0 <= 111.0), "{heights:?}");
	}

	#[test]
	fn drivers_that_ended_the_same_way_share_a_line() {
		let lines = |a, b| text(&[setup_note(Vigem, a).unwrap(), setup_note(Usbip, b).unwrap()]).unwrap().lines().count();
		assert_eq!(lines(DECLINED, DECLINED), 1);
		assert_eq!(lines(RESTART, FAILED), 2);
		// Each driver needs another Windows.
		assert_eq!(lines(OLD_WINDOWS, OLD_WINDOWS), 2);
	}

	#[test]
	fn files_of_older_releases_are_deleted_and_nothing_else() {
		let dir = std::env::temp_dir().join(format!("pulsar-setup-drivers-{}", std::process::id()));
		let old = [
			"usbip/USBip-x64.exe",
			"usbip/USBip-arm64.exe",
			"nefcon/arm64/nefconw.exe",
			"nefcon/x64/nefconw.exe",
			"virtual-audio-driver/VirtualAudioDriver.inf",
		];
		let x64_only = ["interception/interception.dll"];
		let kept = ["usbip/usbip2_ude.sys", "vigem/ViGEmBus.sys", "pulsar-render.exe"];
		let path = |f: &str| dir.join("resources").join(f);
		for f in old.iter().chain(&x64_only).chain(&kept) {
			std::fs::create_dir_all(path(f).parent().unwrap()).unwrap();
			std::fs::write(path(f), b"x").unwrap();
		}
		delete_old_files(&dir);
		assert!(old.iter().all(|f| !path(f).exists()));
		assert!(kept.iter().all(|f| path(f).exists()));
		assert!(x64_only.iter().all(|f| path(f).exists() != cfg!(target_arch = "aarch64")));
		std::fs::remove_dir_all(&dir).unwrap();
	}
}
