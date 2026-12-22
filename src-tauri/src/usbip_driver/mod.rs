//! The virtual USB driver (usbip-win2) a Windows host plugs its virtual DualSense into:
//! install, repair and remove it, without usbip-win2's own 26 MB installer.
//!
//! Pulsar ships the two signed driver packages only (`resources/usbip/`, 0.25 MB): the host
//! controller `usbip2_ude` and its filter `usbip2_filter` (needed: without it the pad's
//! sound device does not work). `pulsar_core::input::ds5::vhci_win` talks to them directly.
//!
//! - [`files`]: which files, their pinned hashes.
//! - [`plan`]: every decision, pure and tested on all platforms.
//! - `win`: the Windows calls.
//!
//! `pulsar.exe --usbip-setup [--repair]` / `--usbip-remove` do the work (elevated); with
//! `--check` they only say whether there is something to do (no elevation), so an installer
//! asks for admin rights only when it needs them. `--usbip-status` prints what is found.
//! `--usbip-remove --ignore-other-installs` (by hand) also removes a driver that another
//! Pulsar on this PC could still use. Both
//! installers call them, like `--firewall-setup`. The exit codes are [`Outcome::code`].
//!
//! Rules: an official usbip-win2 is never changed or removed. What Pulsar installed is written
//! down in `HKLM\SOFTWARE\Pulsar\UsbipDriver`; only that can be removed again. Pulsar never
//! restarts the PC, it says when a restart is needed.

pub mod files;
pub mod plan;
#[cfg(windows)]
mod win;

pub use plan::Outcome;

/// Handle the `--usbip-*` flags; the process exit code, or `None` when there is none of them.
pub fn cli(args: &[String]) -> Option<i32> {
	let has = |f: &str| args.iter().any(|a| a == f);
	let (setup, remove, status) = (has("--usbip-setup"), has("--usbip-remove"), has("--usbip-status"));
	if !setup && !remove && !status {
		return None;
	}
	#[cfg(windows)]
	{
		Some(if status {
			win::print_status();
			0
		} else {
			win::cli(win::Request {
				remove,
				check_only: has("--check"),
				repair: has("--repair"),
				ignore_installs: has("--ignore-other-installs"),
			})
		})
	}
	#[cfg(not(windows))]
	{
		Some(Outcome::Nothing.code())
	}
}

/// At start, elevated: take our device away when the official usbip-win2 was installed next
/// to it (its own tool refuses to work with two), and log what the last setup did.
#[cfg(windows)]
pub fn startup() {
	if crate::shared_mode::is_elevated() {
		std::thread::spawn(win::startup);
	}
}

/// What the settings show about the driver.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DriverStatus {
	/// `ok`: works (or this platform needs none). `repair`: "Repair driver" can fix it.
	/// `blocked`: it can't, `reason` says why.
	pub state: &'static str,
	/// An [`Outcome::name`], for `blocked`.
	pub reason: Option<&'static str>,
}

/// Settings › Controllers: does the virtual DualSense driver work here?
#[tauri::command]
pub async fn usbip_driver_status() -> DriverStatus {
	#[cfg(windows)]
	{
		tauri::async_runtime::spawn_blocking(win::status)
			.await
			.unwrap_or(DriverStatus { state: "ok", reason: None })
	}
	#[cfg(not(windows))]
	{
		DriverStatus { state: "ok", reason: None }
	}
}

/// "Repair driver": run the setup, through a UAC prompt when Pulsar is not elevated. An
/// [`Outcome::name`].
#[tauri::command]
pub async fn usbip_driver_repair() -> &'static str {
	#[cfg(windows)]
	{
		tauri::async_runtime::spawn_blocking(win::repair_elevated)
			.await
			.unwrap_or(Outcome::Failed)
			.name()
	}
	#[cfg(not(windows))]
	{
		Outcome::Nothing.name()
	}
}
