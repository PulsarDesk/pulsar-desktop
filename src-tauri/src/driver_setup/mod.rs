//! The signed drivers a Windows host needs for its virtual controllers: install, repair and
//! remove them, without their official installers.
//!
//! Pulsar ships only the signed driver packages (`resources/<driver>/`) and talks to the
//! drivers itself (`pulsar_core::input`).
//!
//! - [`catalog`]: the drivers, one description each with their pinned hashes.
//! - [`files`]: checking files against the hashes.
//! - [`plan`]: every decision, pure and tested on all platforms.
//! - `win`: the Windows calls.
//!
//! Flags, for each driver in [`catalog::ALL`] (`usbip`, …):
//!
//! - `--<driver>-setup [--repair]`, `--<driver>-remove`: do the work (elevated).
//! - with `--check`: only say whether there is something to do (no elevation), so an installer
//!   asks for admin rights only when it needs them.
//! - `--<driver>-status`: print what is found.
//! - `--<driver>-remove --ignore-other-installs` (by hand): also remove a driver that another
//!   Pulsar on this PC could still use.
//! - `--run-id=<number>`: write each driver's code to `HKLM\SOFTWARE\Pulsar\DriverSetup` as
//!   `<number>:<code>`, for a caller that set up several behind one prompt.
//!
//! Both installers call them, like `--firewall-setup`. The exit codes are [`Outcome::code`].
//!
//! Rules: an official installation is never changed or removed. What Pulsar installed is written
//! down ([`catalog::Driver::record`]); only that can be removed again. Pulsar never restarts the
//! PC, it says when a restart is needed.

pub mod catalog;
pub mod files;
pub mod plan;
#[cfg(windows)]
mod win;

use catalog::Driver;
use plan::Outcome;

/// Handle the `--<driver>-*` flags; the process exit code, or `None` when there is none of them.
pub fn cli(args: &[String]) -> Option<i32> {
	let has = |f: &str| args.iter().any(|a| a == f);
	let run_id = args.iter().find_map(|a| a.strip_prefix("--run-id=")?.parse().ok());
	let codes: Vec<i32> = catalog::ALL
		.iter()
		.filter_map(|d| {
			let flag = |what: &str| has(&format!("--{}-{what}", d.id));
			let (setup, remove, status) = (flag("setup"), flag("remove"), flag("status"));
			(setup || remove || status).then(|| {
				let request = Request {
					remove,
					check_only: has("--check"),
					repair: has("--repair"),
					ignore_installs: has("--ignore-other-installs"),
				};
				one(d, status, request, run_id)
			})
		})
		.collect();
	combined(&codes)
}

/// One exit code for several drivers: a problem, else "restart", else 0.
fn combined(codes: &[i32]) -> Option<i32> {
	let restart = Outcome::RestartNeeded.code();
	let rank = |c: &&i32| match **c {
		0 => 0,
		c if c == restart => 1,
		_ => 2,
	};
	// `max_by_key` takes the last of equals; the first problem is the one to report.
	codes.iter().rev().max_by_key(rank).copied()
}

/// What an installer or the user asked for.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy)]
struct Request {
	remove: bool,
	check_only: bool,
	repair: bool,
	ignore_installs: bool,
}

#[cfg(windows)]
fn one(d: &'static Driver, status: bool, request: Request, run_id: Option<u32>) -> i32 {
	if status {
		win::print_status(d);
		return 0;
	}
	win::cli(d, request, run_id)
}

#[cfg(not(windows))]
fn one(_: &'static Driver, _: bool, _: Request, _: Option<u32>) -> i32 {
	Outcome::Nothing.code()
}

/// At start, elevated: take our device away when an official product that works only alone was
/// installed next to it, and log what the last setup did.
#[cfg(windows)]
pub fn startup() {
	if crate::shared_mode::is_elevated() {
		std::thread::spawn(win::startup);
	}
}

/// What the settings show about a driver.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DriverStatus {
	/// `ok`: works (or this platform needs none). `repair`: "Repair driver" can fix it.
	/// `blocked`: it can't, `reason` says why.
	pub state: &'static str,
	/// An [`Outcome::text_key`], for `blocked`.
	pub reason: Option<String>,
}

impl DriverStatus {
	const OK: Self = Self { state: "ok", reason: None };
}

/// Settings › Controllers: does this driver work here?
#[tauri::command]
pub async fn driver_status(driver: String) -> DriverStatus {
	#[cfg(windows)]
	if let Some(d) = catalog::by_id(&driver) {
		return tauri::async_runtime::spawn_blocking(|| win::status(d))
			.await
			.unwrap_or(DriverStatus::OK);
	}
	let _ = driver;
	DriverStatus::OK
}

/// "Repair driver": run the setup, through a UAC prompt when Pulsar is not elevated. An
/// [`Outcome::text_key`].
#[tauri::command]
pub async fn driver_repair(driver: String) -> Option<String> {
	let d = catalog::by_id(&driver)?;
	#[cfg(windows)]
	let o = tauri::async_runtime::spawn_blocking(|| win::repair_elevated(d))
		.await
		.unwrap_or(Outcome::Failed);
	#[cfg(not(windows))]
	let o = Outcome::Nothing;
	Some(o.text_key(d))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn one_code_for_several_drivers() {
		assert_eq!(combined(&[]), None);
		assert_eq!(combined(&[0, 0]), Some(0));
		assert_eq!(combined(&[0, 3010]), Some(3010));
		assert_eq!(combined(&[3010, 30]), Some(30));
		assert_eq!(combined(&[26, 30, 0]), Some(26));
	}

	#[test]
	fn other_flags_are_not_ours() {
		assert_eq!(cli(&["--firewall-setup".into(), "--repair".into()]), None);
		assert_eq!(cli(&["--nothing-setup".into()]), None);
	}
}
