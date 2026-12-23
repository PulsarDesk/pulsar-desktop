//! The install/uninstall engine — everything except the UI. Runs on a worker
//! thread and reports progress over an mpsc channel.
//!
//! Windows specifics (registry uninstall entry, .lnk shortcuts, WebView2 probe)
//! are `#[cfg(windows)]`; on other OSes they're no-ops so the crate compiles and
//! the extract path stays locally testable.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use crate::payload::{self, Payload};

pub const APP_NAME: &str = "Pulsar";
pub const UNINSTALL_EXE: &str = "pulsar-setup.exe";

/// Progress events streamed to the UI.
pub enum Msg {
	/// Extraction started; total entry count.
	Total(usize),
	/// Entry `i` (0-based) extracted (name shown in the progress line).
	Entry(usize, String),
	/// Post-extract bookkeeping stage (shortcuts / registry / uninstaller copy).
	Finishing,
	/// The virtual controllers' drivers are being installed (behind the UAC prompt), with what
	/// to tell the user meanwhile (`drivers::hint`).
	Driver(&'static str),
	/// What to tell the user about those that are not (fully) there.
	DriverNotes(Vec<crate::drivers::Note>),
	Done,
	Err(String),
}

pub fn have_payload() -> bool {
	!payload::embedded().is_empty()
}

pub fn version() -> &'static str {
	env!("CARGO_PKG_VERSION")
}

/// `dir` can be created and written by this (non-elevated) user: a probe file is written and
/// removed. A folder created only for the probe is removed again.
#[cfg_attr(not(windows), allow(dead_code))] // the picker is Windows-only, like the installer
pub fn writable(dir: &Path) -> Result<(), String> {
	let existed = dir.exists();
	std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
	let probe = dir.join(".pulsar-write-test");
	let res = std::fs::write(&probe, b"ok").map_err(|e| e.to_string());
	let _ = std::fs::remove_file(&probe);
	if !existed {
		let _ = std::fs::remove_dir(dir);
	}
	res
}

/// Default per-user install dir: `%LOCALAPPDATA%\Programs\Pulsar` (the Discord /
/// VS Code user-install convention — no UAC needed).
pub fn default_install_dir() -> PathBuf {
	#[cfg(windows)]
	{
		let base = std::env::var_os("LOCALAPPDATA")
			.map(PathBuf::from)
			.unwrap_or_else(|| PathBuf::from(r"C:\"));
		base.join("Programs").join(APP_NAME)
	}
	#[cfg(not(windows))]
	{
		std::env::temp_dir().join("pulsar-setup-test").join(APP_NAME)
	}
}

/// The full install: stop a running Pulsar, extract the payload, copy this exe in
/// as the uninstaller, write shortcuts + the uninstall registry entry. With `drivers`
/// (the interactive install only), also set up the virtual controllers' drivers when there are
/// none (never fatal, see drivers.rs) and the firewall rules (firewall.rs), both behind one UAC
/// prompt. Blocking — run on a worker thread.
pub fn install(dir: &Path, desktop_shortcut: bool, drivers: bool, tx: &Sender<Msg>) {
	let r = (|| -> Result<(), String> {
		if !have_payload() {
			return Err("this installer has no app package (development build)".into());
		}
		// Checked as a whole before anything on the PC changes: a damaged download must not leave
		// a half-installed Pulsar behind.
		let package = Payload::open(payload::embedded())?;
		kill_running();
		std::fs::create_dir_all(dir).map_err(|e| format!("could not create the folder: {e}"))?;
		let _ = tx.send(Msg::Total(package.files.len()));
		package.unpack(Some(dir), |i, name| {
			let _ = tx.send(Msg::Entry(i, name.to_string()));
		})?;

		let _ = tx.send(Msg::Finishing);
		// Copy THIS exe into the install dir as the uninstaller (registry points at it).
		if let Ok(me) = std::env::current_exe() {
			let dst = dir.join(UNINSTALL_EXE);
			if me != dst {
				let _ = std::fs::copy(&me, &dst);
			}
		}
		write_shortcuts(dir, desktop_shortcut);
		write_uninstall_registry(dir);
		crate::drivers::delete_old_files(dir);
		if drivers {
			// One UAC prompt for the drivers and the firewall rules together (the rules save one
			// Windows prompt per program on first use). Interactive install only: a silent
			// update must not prompt, and it keeps the rules (same paths).
			let mut flags = Vec::new();
			if !crate::firewall::rules_present(dir) {
				flags.push("--firewall-setup".to_string());
			}
			let (needed, mut notes) = crate::drivers::setup_needed(dir);
			if !needed.is_empty() {
				let _ = tx.send(Msg::Driver(crate::drivers::hint(&needed)));
			}
			notes.extend(crate::drivers::run(dir, flags, &needed, false));
			let _ = tx.send(Msg::DriverNotes(notes));
		}
		Ok(())
	})();
	let _ = tx.send(match r {
		Ok(()) => Msg::Done,
		Err(e) => Msg::Err(e),
	});
}

/// Headless install for `/S` / `--silent` (updater / scripted): reuse the
/// registered InstallLocation when present, else the default dir. Keeps existing
/// shortcut choices (registry entry rewrite only refreshes metadata). Never installs
/// drivers: a headless run must not raise a UAC prompt.
pub fn silent_install() -> Result<(), String> {
	let dir = registered_install_dir().unwrap_or_else(default_install_dir);
	let (tx, rx) = std::sync::mpsc::channel();
	install(&dir, false, false, &tx);
	// install() is synchronous — drain the channel for the outcome.
	let mut err = None;
	while let Ok(m) = rx.try_recv() {
		if let Msg::Err(e) = m {
			err = Some(e);
		}
	}
	match err {
		None => {
			launch_app(&dir);
			Ok(())
		}
		Some(e) => Err(e),
	}
}

/// Remove the app: kill it, delete shortcuts + the registry entry, then the files it
/// installed (remove.rs; this exe itself goes after its window closed). `drivers`: those
/// the user ticked, installed by Pulsar. Blocking; what to tell about them.
pub fn uninstall(drivers: &[crate::drivers::Driver]) -> Vec<crate::drivers::Note> {
	let dir = installed_dir();
	kill_running();
	// Our firewall rules go with the app (elevated; declined → they stay, harmless).
	let mut flags = Vec::new();
	if crate::firewall::rules_present(&dir) {
		flags.push("--firewall-remove".to_string());
	}
	let notes = crate::drivers::run(&dir, flags, drivers, true);
	remove_app(&dir);
	notes
}

/// `--uninstall /S`: no window and no UAC prompt, so the drivers and our firewall rules stay
/// (harmless).
pub fn silent_uninstall() {
	kill_running();
	remove_app(&installed_dir());
}

/// Shortcuts, registry entry and files, for a Pulsar that no longer runs.
fn remove_app(dir: &Path) {
	remove_shortcuts(dir);
	remove_uninstall_registry();
	// The list of what was installed: this uninstaller is the installer, package included.
	let package = Payload::open(payload::embedded()).map(|p| p.files).unwrap_or_default();
	crate::remove::delete_files(dir, package.iter().map(|f| f.path.as_str()));
}

/// The install an uninstall removes: the registered one, else the folder of this exe.
pub fn installed_dir() -> PathBuf {
	registered_install_dir()
		.or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)))
		.unwrap_or_else(default_install_dir)
}

/// `dir` in at most `max` characters: `%LOCALAPPDATA%` for that folder, else the end of the path.
pub fn short_dir(dir: &Path, max: usize) -> String {
	let local = std::env::var_os("LOCALAPPDATA").filter(|l| !l.is_empty()).map(PathBuf::from);
	let text = match local.and_then(|l| dir.strip_prefix(l).ok().map(Path::to_path_buf)) {
		Some(rest) => format!(r"%LOCALAPPDATA%\{}", rest.display()),
		None => dir.display().to_string(),
	};
	let len = text.chars().count();
	if len <= max {
		return text;
	}
	std::iter::once('\u{2026}').chain(text.chars().skip(len + 1 - max)).collect()
}

/// Launch an app exe (detached), from its own directory.
pub fn launch_exe(exe: &Path, args: &[&str]) {
	let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const DETACHED_PROCESS: u32 = 0x0000_0008;
		let _ = std::process::Command::new(exe).args(args).current_dir(&dir).creation_flags(DETACHED_PROCESS).spawn();
	}
	#[cfg(not(windows))]
	{
		let _ = std::process::Command::new(exe).args(args).current_dir(&dir).spawn();
	}
}

/// Outcome of an in-app update, as seen by the `--updating` window.
pub enum UpdMsg {
	/// The new build is running.
	Done,
	/// The installer never ran (UAC declined) or the app did not come back.
	Failed(String),
}

/// Watch the quiet NSIS update the app just started (`Pulsar-<ver>-installer.exe` in %TEMP%)
/// until the new Pulsar runs in THIS session. Blocking — run it on a worker thread.
pub fn watch_update(old_pid: u32, tx: &Sender<UpdMsg>) {
	use std::time::{Duration, Instant};
	let start = Instant::now();
	let mut saw_installer = false;
	let mut gone_at: Option<Instant> = None;
	loop {
		std::thread::sleep(Duration::from_millis(400));
		let procs = processes();
		let me = std::process::id();
		let my_session = procs.iter().find(|p| p.pid == me).map(|p| p.session);
		let old_alive = procs.iter().any(|p| p.pid == old_pid);
		let installer = procs.iter().any(|p| {
			let n = p.name.to_ascii_lowercase();
			n.starts_with("pulsar") && (n.ends_with("-installer.exe") || n.contains("setup"))
				&& p.pid != me
		});
		let new_app = procs.iter().any(|p| {
			p.name.eq_ignore_ascii_case("pulsar.exe") && p.pid != old_pid && Some(p.session) == my_session
		});
		if installer {
			saw_installer = true;
			gone_at = None;
		}
		if new_app && !old_alive {
			let _ = tx.send(UpdMsg::Done);
			return;
		}
		// install() failed before the installer started: the app is still running and
		// handles it itself — nothing to show.
		if !saw_installer && old_alive && start.elapsed() > Duration::from_secs(15) {
			let _ = tx.send(UpdMsg::Done);
			return;
		}
		if !saw_installer && !old_alive && start.elapsed() > Duration::from_secs(40) {
			let _ = tx.send(UpdMsg::Failed(
				crate::i18n::t("update.notStarted").into(),
			));
			return;
		}
		if saw_installer && !installer {
			let at = *gone_at.get_or_insert_with(Instant::now);
			if at.elapsed() > Duration::from_secs(20) {
				let _ = tx.send(UpdMsg::Failed(crate::i18n::t("update.notOpened").into()));
				return;
			}
		}
		if start.elapsed() > Duration::from_secs(300) {
			let _ = tx.send(UpdMsg::Failed(crate::i18n::t("update.tooLong").into()));
			return;
		}
	}
}

/// A program of Windows by its full path. A bare name is looked up next to this installer first,
/// which is the Downloads folder: anything could lie there under that name.
#[cfg(windows)]
pub fn system_program(name: &str) -> PathBuf {
	use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
	let mut b = [0u16; 260];
	// SAFETY: writes at most `b.len()` characters.
	let n = unsafe { GetSystemDirectoryW(b.as_mut_ptr(), b.len() as u32) } as usize;
	let dir = match b.get(..n) {
		Some(d) if n > 0 => PathBuf::from(String::from_utf16_lossy(d)),
		_ => PathBuf::from(r"C:\Windows\System32"),
	};
	match name {
		"powershell.exe" => dir.join(r"WindowsPowerShell\v1.0").join(name),
		_ => dir.join(name),
	}
}

struct Proc {
	name: String,
	pid: u32,
	session: u32,
}

/// Running processes (image name, pid, session number) via `tasklist /FO CSV`.
fn processes() -> Vec<Proc> {
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const CREATE_NO_WINDOW: u32 = 0x0800_0000;
		let Ok(out) = std::process::Command::new(system_program("tasklist.exe"))
			.args(["/FO", "CSV", "/NH"])
			.creation_flags(CREATE_NO_WINDOW)
			.output()
		else {
			return Vec::new();
		};
		String::from_utf8_lossy(&out.stdout)
			.lines()
			.filter_map(|l| {
				// "name","pid","session name","session#","mem"
				let f: Vec<&str> = l.split("\",\"").map(|s| s.trim_matches('"')).collect();
				Some(Proc { name: f.first()?.to_string(), pid: f.get(1)?.parse().ok()?, session: f.get(3)?.parse().ok()? })
			})
			.collect()
	}
	#[cfg(not(windows))]
	{
		Vec::new()
	}
}

/// Launch the installed app (detached).
pub fn launch_app(dir: &Path) {
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const DETACHED_PROCESS: u32 = 0x0000_0008;
		let _ = std::process::Command::new(dir.join("pulsar.exe"))
			.current_dir(dir)
			.creation_flags(DETACHED_PROCESS)
			.spawn();
	}
	#[cfg(not(windows))]
	{
		let _ = std::process::Command::new(dir.join("pulsar")).current_dir(dir).spawn();
	}
}

/// Whether the WebView2 runtime is present (the app's UI needs it). Probed so the
/// done-screen can warn + offer the Microsoft bootstrapper when it's missing —
/// on Win10 it usually IS present (ships with Edge), Win11 always.
pub fn webview2_present() -> bool {
	#[cfg(windows)]
	{
		// Evergreen runtime registers this client GUID under HKLM (per-machine) or
		// HKCU (per-user); either counts.
		const KEY: &str = r"Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
		reg_key_exists(windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE, KEY)
			|| reg_key_exists(windows_sys::Win32::System::Registry::HKEY_CURRENT_USER, KEY)
			|| reg_key_exists(
				windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE,
				r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
			)
	}
	#[cfg(not(windows))]
	{
		true
	}
}

/// Download + run Microsoft's Evergreen WebView2 bootstrapper (needs network; the payload
/// itself stays fully offline-installable). Blocking — run it on a worker thread. `Err` carries
/// a short code for the UI (the bootstrapper's exit code, or why the download failed).
pub fn install_webview2() -> Result<(), String> {
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const CREATE_NO_WINDOW: u32 = 0x0800_0000;
		let tmp = std::env::temp_dir().join("MicrosoftEdgeWebview2Setup.exe");
		// The path goes in as a variable: a quote in it (a user named O'Brien) would end the text.
		let script = "$ErrorActionPreference='Stop'; try { Invoke-WebRequest -UseBasicParsing -Uri 'https://go.microsoft.com/fwlink/p/?LinkId=2124703' -OutFile $env:PULSAR_WV2 } catch { exit 1001 }; $p = Start-Process -Wait -PassThru $env:PULSAR_WV2 -ArgumentList '/silent','/install'; exit $p.ExitCode";
		let status = std::process::Command::new(system_program("powershell.exe"))
			.args(["-NoProfile", "-NonInteractive", "-Command", script])
			.env("PULSAR_WV2", &tmp)
			.creation_flags(CREATE_NO_WINDOW)
			.status()
			.map_err(|e| e.to_string())?;
		if webview2_present() {
			return Ok(());
		}
		match status.code() {
			Some(1001) => Err("download failed".to_string()),
			Some(c) => Err(format!("0x{:08X}", c as u32)),
			None => Err("unknown error".to_string()),
		}
	}
	#[cfg(not(windows))]
	{
		Ok(())
	}
}

/// Whether Pulsar is running right now (an update closes it first — the welcome screen says so).
pub fn pulsar_running() -> bool {
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const CREATE_NO_WINDOW: u32 = 0x0800_0000;
		std::process::Command::new(system_program("tasklist.exe"))
			.args(["/FI", "IMAGENAME eq pulsar.exe", "/NH"])
			.creation_flags(CREATE_NO_WINDOW)
			.output()
			.map(|o| String::from_utf8_lossy(&o.stdout).to_ascii_lowercase().contains("pulsar.exe"))
			.unwrap_or(false)
	}
	#[cfg(not(windows))]
	{
		false
	}
}

fn kill_running() {
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const CREATE_NO_WINDOW: u32 = 0x0800_0000;
		for exe in ["pulsar.exe", "pulsar-render.exe"] {
			let _ = std::process::Command::new(system_program("taskkill.exe"))
				.args(["/F", "/IM", exe])
				.creation_flags(CREATE_NO_WINDOW)
				.status();
		}
	}
}

// ── Shortcuts (Start Menu + optional Desktop) ─────────────────────────────────

/// Where Windows keeps this user's `id` folder. OneDrive and others move the desktop, so
/// `%USERPROFILE%\Desktop` may not even exist.
#[cfg(windows)]
fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
	use std::os::windows::ffi::OsStringExt;
	let mut p: *mut u16 = std::ptr::null_mut();
	// SAFETY: on success `p` is a NUL-terminated text; it is freed in both cases, as documented.
	unsafe {
		let ok = windows_sys::Win32::UI::Shell::SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut p) == 0;
		let dir = ok.then(|| {
			let len = (0..).take_while(|&i| *p.add(i) != 0).count();
			PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(p, len)))
		});
		windows_sys::Win32::System::Com::CoTaskMemFree(p.cast());
		dir
	}
}

#[cfg(windows)]
fn shortcut_paths() -> Vec<(PathBuf, bool)> {
	use windows_sys::Win32::UI::Shell::{FOLDERID_Desktop, FOLDERID_Programs};
	// (lnk path, is_desktop)
	[(FOLDERID_Programs, false), (FOLDERID_Desktop, true)]
		.iter()
		.filter_map(|(id, desktop)| Some((known_folder(id)?.join(format!("{APP_NAME}.lnk")), *desktop)))
		.collect()
}

/// WScript.Shell COM via powershell: no extra COM plumbing in Rust for a two-line shortcut write.
/// The paths go in as variables, not as text: a quote in one (a user named O'Brien) would end it.
#[cfg(windows)]
fn make_shortcut(lnk: &Path, target: &Path, dir: &Path) {
	use std::os::windows::process::CommandExt;
	const CREATE_NO_WINDOW: u32 = 0x0800_0000;
	let script = "$s=(New-Object -ComObject WScript.Shell).CreateShortcut($env:PULSAR_LNK); $s.TargetPath=$env:PULSAR_TARGET; $s.WorkingDirectory=$env:PULSAR_DIR; $s.Description='Pulsar'; $s.Save()";
	let _ = std::process::Command::new(system_program("powershell.exe"))
		.args(["-NoProfile", "-NonInteractive", "-Command", script])
		.env("PULSAR_LNK", lnk)
		.env("PULSAR_TARGET", target)
		.env("PULSAR_DIR", dir)
		.creation_flags(CREATE_NO_WINDOW)
		.status();
}

fn write_shortcuts(dir: &Path, desktop: bool) {
	#[cfg(windows)]
	{
		let target = dir.join("pulsar.exe");
		for (lnk, is_desktop) in shortcut_paths() {
			if is_desktop && !desktop {
				continue;
			}
			make_shortcut(&lnk, &target, dir);
		}
	}
	#[cfg(not(windows))]
	{
		let _ = (dir, desktop);
	}
}

fn remove_shortcuts(dir: &Path) {
	#[cfg(windows)]
	for (lnk, _) in shortcut_paths() {
		remove_shortcut(&lnk, &dir.join("pulsar.exe"));
	}
	#[cfg(not(windows))]
	let _ = dir;
}

/// Only one that starts `target`: another Pulsar on this PC can have one of the same name.
#[cfg(windows)]
fn remove_shortcut(lnk: &Path, target: &Path) {
	use std::os::windows::process::CommandExt;
	const CREATE_NO_WINDOW: u32 = 0x0800_0000;
	if !lnk.exists() {
		return;
	}
	let script = "if ((New-Object -ComObject WScript.Shell).CreateShortcut($env:PULSAR_LNK).TargetPath -eq $env:PULSAR_TARGET) { Remove-Item -LiteralPath $env:PULSAR_LNK -Force }";
	let _ = std::process::Command::new(system_program("powershell.exe"))
		.args(["-NoProfile", "-NonInteractive", "-Command", script])
		.env("PULSAR_LNK", lnk)
		.env("PULSAR_TARGET", target)
		.creation_flags(CREATE_NO_WINDOW)
		.status();
}

// ── Registry: HKCU uninstall entry ────────────────────────────────────────────

#[cfg(windows)]
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Pulsar";

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
	s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn reg_key_exists(root: windows_sys::Win32::System::Registry::HKEY, path: &str) -> bool {
	use windows_sys::Win32::System::Registry::*;
	let mut h: HKEY = std::ptr::null_mut();
	let ok = unsafe { RegOpenKeyExW(root, wide(path).as_ptr(), 0, KEY_READ, &mut h) } == 0;
	if ok {
		unsafe { RegCloseKey(h) };
	}
	ok
}

fn write_uninstall_registry(dir: &Path) {
	#[cfg(windows)]
	unsafe {
		use windows_sys::Win32::System::Registry::*;
		let mut h: HKEY = std::ptr::null_mut();
		if RegCreateKeyExW(
			HKEY_CURRENT_USER,
			wide(UNINSTALL_KEY).as_ptr(),
			0,
			std::ptr::null(),
			0,
			KEY_WRITE,
			std::ptr::null(),
			&mut h,
			std::ptr::null_mut(),
		) != 0
		{
			return;
		}
		let set = |name: &str, val: &str| {
			let v = wide(val);
			RegSetValueExW(
				h,
				wide(name).as_ptr(),
				0,
				REG_SZ,
				v.as_ptr() as *const u8,
				(v.len() * 2) as u32,
			);
		};
		let exe = dir.join("pulsar.exe");
		let unins = dir.join(UNINSTALL_EXE);
		set("DisplayName", APP_NAME);
		set("DisplayVersion", version());
		set("Publisher", "Pulsar contributors");
		set("InstallLocation", &dir.display().to_string());
		set("DisplayIcon", &exe.display().to_string());
		set("UninstallString", &format!("\"{}\" --uninstall", unins.display()));
		RegCloseKey(h);
	}
	#[cfg(not(windows))]
	let _ = dir;
}

fn remove_uninstall_registry() {
	#[cfg(windows)]
	unsafe {
		use windows_sys::Win32::System::Registry::*;
		RegDeleteKeyW(HKEY_CURRENT_USER, wide(UNINSTALL_KEY).as_ptr());
	}
}

/// InstallLocation from a previous install's registry entry (silent updates and
/// uninstall reuse it so a custom dir survives).
pub fn registered_install_dir() -> Option<PathBuf> {
	registry_value("InstallLocation").map(PathBuf::from)
}

/// The version a previous install registered (DisplayVersion) — the welcome screen turns into
/// an update screen ("v0.15.2 → v0.16.0") when there is one.
pub fn registered_version() -> Option<String> {
	registry_value("DisplayVersion")
}

/// A string value of this app's uninstall registry entry (None if absent or empty).
fn registry_value(name: &str) -> Option<String> {
	#[cfg(windows)]
	{
		read_value(windows_sys::Win32::System::Registry::HKEY_CURRENT_USER, UNINSTALL_KEY, name)
	}
	#[cfg(not(windows))]
	{
		let _ = name;
		None
	}
}

/// A text value below HKEY_LOCAL_MACHINE.
#[cfg(windows)]
pub fn machine_value(key: &str, name: &str) -> Option<String> {
	read_value(windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE, key, name)
}

#[cfg(windows)]
fn read_value(root: windows_sys::Win32::System::Registry::HKEY, key: &str, name: &str) -> Option<String> {
	use windows_sys::Win32::System::Registry::*;
	unsafe {
		let mut h: HKEY = std::ptr::null_mut();
		if RegOpenKeyExW(root, wide(key).as_ptr(), 0, KEY_READ, &mut h) != 0 {
			return None;
		}
		let mut buf = [0u16; 1024];
		let mut len = (buf.len() * 2) as u32;
		let mut ty = 0u32;
		let ok = RegQueryValueExW(
			h,
			wide(name).as_ptr(),
			std::ptr::null_mut(),
			&mut ty,
			buf.as_mut_ptr() as *mut u8,
			&mut len,
		) == 0;
		RegCloseKey(h);
		if !ok || ty != REG_SZ {
			return None;
		}
		let n = (len as usize / 2).saturating_sub(1);
		let s = String::from_utf16_lossy(&buf[..n]);
		(!s.is_empty()).then_some(s)
	}
}

#[cfg(test)]
mod writable_tests {
	#[test]
	fn a_fresh_folder_is_probed_and_left_as_it_was() {
		let dir = std::env::temp_dir().join(format!("pulsar-writable-{}", std::process::id())).join("Pulsar");
		assert!(super::writable(&dir).is_ok());
		assert!(!dir.exists(), "a folder created only for the probe is removed again");
	}
}

#[cfg(all(test, windows))]
mod tests {
	use super::*;

	#[test]
	fn a_shortcut_in_a_folder_with_quotes() {
		let dir = std::env::temp_dir().join(format!("pulsar O'Brien \u{2019}x\u{2019} {}", std::process::id()));
		std::fs::create_dir_all(&dir).unwrap();
		let target = dir.join("pulsar.exe");
		std::fs::write(&target, b"x").unwrap();
		let lnk = dir.join("Pulsar.lnk");
		make_shortcut(&lnk, &target, &dir);
		assert!(std::fs::metadata(&lnk).is_ok_and(|m| m.len() > 0));
		remove_shortcut(&lnk, &dir.join("another.exe"));
		assert!(lnk.exists(), "it starts another program");
		remove_shortcut(&lnk, &target);
		assert!(!lnk.exists());
		std::fs::remove_dir_all(&dir).unwrap();
	}

	#[test]
	fn shortcuts_go_where_windows_keeps_the_desktop() {
		let paths = shortcut_paths();
		assert_eq!(paths.len(), 2);
		assert!(paths.iter().all(|(p, _)| p.parent().is_some_and(Path::is_dir)), "{paths:?}");
		assert!(paths[0].0.ends_with(r"Start Menu\Programs\Pulsar.lnk"), "{paths:?}");
	}

	#[test]
	fn the_folder_is_named_in_one_line() {
		assert_eq!(short_dir(&default_install_dir(), 44), r"%LOCALAPPDATA%\Programs\Pulsar");
		assert_eq!(short_dir(Path::new(r"D:\Apps\Pulsar"), 44), r"D:\Apps\Pulsar");
		let long = short_dir(Path::new(r"D:\a\very\long\path\that\does\not\fit\the\window\Pulsar"), 20);
		assert_eq!((long.chars().count(), long.starts_with('\u{2026}'), long.ends_with(r"\Pulsar")), (20, true, true));
	}

	#[test]
	fn programs_of_windows_are_started_by_full_path() {
		for p in ["cmd.exe", "tasklist.exe", "taskkill.exe", "netsh.exe", "powershell.exe"] {
			let full = system_program(p);
			assert!(full.is_absolute() && full.is_file(), "{}", full.display());
		}
		for (file, src) in [
			("install.rs", include_str!("install.rs")),
			("firewall.rs", include_str!("firewall.rs")),
			("drivers.rs", include_str!("drivers.rs")),
			("main.rs", include_str!("main.rs")),
			("remove.rs", include_str!("remove.rs")),
		] {
			// In two parts, so that this line is not found.
			assert!(!src.contains(concat!("Command::", "new(\"")), "{file}: a bare program name");
		}
	}
}
