//! Power actions for THIS machine from the couch interface's quick menu (a TV box, a
//! handheld, an Orange Pi under the TV): sleep, restart, shut down. The UI asks for a second
//! press before any of them.
//!
//! - Windows: `SetSuspendState` (sleep), `shutdown.exe /r|/s /t 0`.
//! - Linux: `systemctl suspend|reboot|poweroff` (logind allows these to the active local
//!   session without root on desktop and kiosk setups).
//! - macOS: `pmset sleepnow` (sleep); restart / shut down via System Events, the way the Apple
//!   menu does it (macOS may ask once for the Automation permission).

/// Run `action` (`sleep` / `restart` / `shutdown`). Err = the OS refused or the tool is missing.
#[tauri::command]
pub(crate) fn system_power(action: String) -> Result<(), String> {
	let act = Action::parse(&action).ok_or_else(|| format!("unknown power action: {action}"))?;
	tracing::info!(?act, "couch: system power action");
	run(act)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
	Sleep,
	Restart,
	Shutdown,
}

impl Action {
	fn parse(s: &str) -> Option<Action> {
		Some(match s {
			"sleep" => Action::Sleep,
			"restart" => Action::Restart,
			"shutdown" => Action::Shutdown,
			_ => return None,
		})
	}
}

/// Run a helper tool and map a non-zero exit to an error with its stderr.
#[allow(dead_code)]
fn tool(cmd: &str, args: &[&str]) -> Result<(), String> {
	let mut c = std::process::Command::new(cmd);
	c.args(args);
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const CREATE_NO_WINDOW: u32 = 0x0800_0000;
		c.creation_flags(CREATE_NO_WINDOW);
	}
	let out = c.output().map_err(|e| format!("{cmd}: {e}"))?;
	if out.status.success() {
		Ok(())
	} else {
		let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
		Err(if err.is_empty() { format!("{cmd} exited with {}", out.status) } else { err })
	}
}

#[cfg(windows)]
fn run(act: Action) -> Result<(), String> {
	match act {
		Action::Sleep => {
			// SAFETY: plain Win32 call; false/false/false = sleep (not hibernate), wake events allowed.
			let ok = unsafe { windows_sys::Win32::System::Power::SetSuspendState(false, false, false) };
			if ok { Ok(()) } else { Err(std::io::Error::last_os_error().to_string()) }
		}
		Action::Restart => tool("shutdown.exe", &["/r", "/t", "0"]),
		Action::Shutdown => tool("shutdown.exe", &["/s", "/t", "0"]),
	}
}

#[cfg(target_os = "linux")]
fn run(act: Action) -> Result<(), String> {
	let verb = match act {
		Action::Sleep => "suspend",
		Action::Restart => "reboot",
		Action::Shutdown => "poweroff",
	};
	tool("systemctl", &[verb])
}

#[cfg(target_os = "macos")]
fn run(act: Action) -> Result<(), String> {
	match act {
		Action::Sleep => tool("/usr/bin/pmset", &["sleepnow"]),
		Action::Restart => tool("/usr/bin/osascript", &["-e", "tell application \"System Events\" to restart"]),
		Action::Shutdown => tool("/usr/bin/osascript", &["-e", "tell application \"System Events\" to shut down"]),
	}
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn run(_act: Action) -> Result<(), String> {
	Err("not supported on this OS".into())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_only_known_actions() {
		assert_eq!(Action::parse("sleep"), Some(Action::Sleep));
		assert_eq!(Action::parse("restart"), Some(Action::Restart));
		assert_eq!(Action::parse("shutdown"), Some(Action::Shutdown));
		assert_eq!(Action::parse("rm -rf"), None);
	}

	#[test]
	fn unknown_action_is_refused_without_running_anything() {
		assert!(system_power("hibernate".into()).is_err());
	}
}
