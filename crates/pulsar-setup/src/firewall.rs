//! Windows Firewall rules for the installed programs, through ONE UAC prompt.
//!
//! The app itself does the work (`pulsar.exe --firewall-setup` / `--firewall-remove`, see the
//! app's firewall.rs): one inbound allow rule per shipped program (pulsar, pulsar-render, and
//! ffmpeg when one is bundled), named "Pulsar (<file>)". The installer only checks whether they are already
//! there (reading rules needs no elevation) and runs the app elevated when they are not, so a
//! fresh install asks once instead of Windows asking once per program on first use.
//! Never fatal: declined → Windows asks per program as before.

use std::path::Path;

/// True when the app's own rule exists and points at `dir\pulsar.exe`.
pub fn rules_present(dir: &Path) -> bool {
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const CREATE_NO_WINDOW: u32 = 0x0800_0000;
		let exe = dir.join("pulsar.exe").display().to_string().to_lowercase();
		let Ok(out) = std::process::Command::new(crate::install::system_program("netsh.exe"))
			.args(["advfirewall", "firewall", "show", "rule", "name=Pulsar (pulsar.exe)", "verbose"])
			.creation_flags(CREATE_NO_WINDOW)
			.output()
		else {
			return false;
		};
		out.status.success() && String::from_utf8_lossy(&out.stdout).to_lowercase().contains(&exe)
	}
	#[cfg(not(windows))]
	{
		let _ = dir;
		true
	}
}

/// Run `dir\pulsar.exe <flags>` elevated (one UAC prompt) and wait. Its exit code; 1223 when the
/// prompt was declined, -1 when it could not be started or never ended. Several flags = one
/// prompt for all.
pub fn run_elevated(dir: &Path, flags: &[&str]) -> i32 {
	let exe = dir.join("pulsar.exe");
	if !exe.is_file() {
		return -1;
	}
	#[cfg(windows)]
	{
		shell_run("runas", &exe, &flags.join(" "))
	}
	#[cfg(not(windows))]
	{
		let _ = flags;
		0
	}
}

/// ShellExecuteEx, hidden, and the exit code. Windows gets the path as it is: put into a
/// PowerShell command it breaks at a ’ in a folder name (PowerShell reads that as a quote too),
/// and `powershell` itself is looked up next to this installer first.
#[cfg(windows)]
fn shell_run(verb: &str, exe: &Path, args: &str) -> i32 {
	use std::os::windows::ffi::OsStrExt;
	use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, WAIT_OBJECT_0};
	use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
	use windows_sys::Win32::UI::Shell::{
		ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
	};
	use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
	/// The setup of each of the two drivers in pulsar.exe gives up after 6 minutes by itself.
	const LIMIT_MS: u32 = 13 * 60 * 1000;

	let wide = |s: &std::ffi::OsStr| s.encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
	let (verb, file, args) = (wide(verb.as_ref()), wide(exe.as_os_str()), wide(args.as_ref()));
	unsafe {
		let mut i: SHELLEXECUTEINFOW = std::mem::zeroed();
		i.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
		i.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
		i.lpVerb = verb.as_ptr();
		i.lpFile = file.as_ptr();
		i.lpParameters = args.as_ptr();
		i.nShow = SW_HIDE;
		if ShellExecuteExW(&mut i) == 0 {
			// 1223 ERROR_CANCELLED = the prompt was declined.
			return if GetLastError() == 1223 { 1223 } else { -1 };
		}
		if i.hProcess.is_null() {
			return -1;
		}
		let mut code = 0u32;
		let ended = WaitForSingleObject(i.hProcess, LIMIT_MS) == WAIT_OBJECT_0
			&& GetExitCodeProcess(i.hProcess, &mut code) != 0;
		CloseHandle(i.hProcess);
		if ended {
			code as i32
		} else {
			-1
		}
	}
}

#[cfg(all(test, windows))]
mod tests {
	use super::*;

	/// Without elevation (`open`), in a folder whose name has every kind of quote.
	#[test]
	fn a_program_in_an_odd_folder_runs_and_its_exit_code_comes_back() {
		let dir = std::env::temp_dir().join(format!("pulsar O\u{2019}Brien 'a' [b] & %c% {}", std::process::id()));
		std::fs::create_dir_all(&dir).unwrap();
		let exe = dir.join("pulsar.exe");
		let cmd = Path::new(&std::env::var_os("SystemRoot").unwrap()).join(r"System32\cmd.exe");
		std::fs::write(&exe, std::fs::read(cmd).unwrap()).unwrap();
		assert_eq!(shell_run("open", &exe, "/d /c exit 100"), 100);
		assert_eq!(shell_run("open", &exe, "/d /c exit 3010"), 3010);
		std::fs::remove_dir_all(&dir).unwrap();
		assert_eq!(shell_run("open", &exe, ""), -1);
		assert_eq!(run_elevated(&dir, &["--usbip-setup"]), -1);
	}
}
