//! Taking the install folder away again: only what the installer put there. The user picks the
//! folder, so files that are not ours can lie in it; they stay, and the folder with them.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::install::UNINSTALL_EXE;

/// Files older releases put into the folder and this one does not (besides
/// `drivers::delete_old_files`); an update can leave them behind.
const OLD_FILES: &[&str] = &[
	"resources/ffmpeg.exe",
	"resources/ffplay.exe",
	"resources/interception/interception.dll",
];

/// How long a program that was just ended may keep its file locked, for all files together.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// The install folder this running uninstaller lies in: [`finish`] deletes both.
static OWN_FOLDER: OnceLock<PathBuf> = OnceLock::new();

/// Delete the `installed` files (paths with `/`), those of older releases, and every folder that
/// is empty afterwards. The uninstaller itself goes in [`finish`], when it runs from `dir`.
pub fn delete_files<'a>(dir: &Path, installed: impl Iterator<Item = &'a str>) {
	let path = |f: &str| dir.join(f.split('/').collect::<PathBuf>());
	let mut files: Vec<PathBuf> = installed.chain(OLD_FILES.iter().copied()).map(path).collect();
	// An exe an update renamed aside (`pulsar.old-<n>.exe`).
	files.extend(std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| {
		let n = p.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
		n.starts_with("pulsar.old-") && n.ends_with(".exe")
	}));
	let own = dir.join(UNINSTALL_EXE);
	let same = |a: &Path, b: &Path| std::fs::canonicalize(a).is_ok_and(|a| std::fs::canonicalize(b).is_ok_and(|b| a == b));
	if std::env::current_exe().is_ok_and(|me| same(&me, &own)) {
		let _ = OWN_FOLDER.set(dir.to_path_buf());
	} else {
		files.push(own);
	}

	let end = Instant::now() + LOCK_WAIT;
	let mut folders = Vec::new();
	for f in &files {
		while std::fs::remove_file(f).is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound) && Instant::now() < end {
			std::thread::sleep(Duration::from_millis(100));
		}
		folders.extend(f.ancestors().skip(1).take_while(|p| p.starts_with(dir)).map(Path::to_path_buf));
	}
	crate::drivers::delete_old_files(dir);
	folders.push(dir.join("resources"));
	// The deepest first. A folder that still holds something refuses to go.
	folders.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
	folders.dedup();
	for f in &folders {
		let _ = std::fs::remove_dir(f);
	}
}

/// The last thing the uninstaller does, after its window closed: a hidden `cmd` deletes the exe
/// (Windows locks it while it runs) and then the folder, if that is empty.
pub fn finish() {
	if let Some(dir) = OWN_FOLDER.get() {
		#[cfg(windows)]
		delete_when_ended(dir);
		#[cfg(not(windows))]
		let _ = std::fs::remove_file(dir.join(UNINSTALL_EXE)).and_then(|()| std::fs::remove_dir(dir));
	}
}

#[cfg(windows)]
fn delete_when_ended(dir: &Path) {
	use std::os::windows::process::CommandExt;
	const CREATE_NO_WINDOW: u32 = 0x0800_0000;
	let cmd = crate::install::system_program("cmd.exe");
	// The paths go in as variables: `cmd` does not look for `&` or `%` in a value it put in. And
	// as one raw text: `args` would write a quote as `\"`, which `cmd` takes as part of the path.
	const SCRIPT: &str = r#"/d /v:off /s /c "for /l %i in (1,1,60) do @(del /f /q "%PULSAR_EXE%" & if not exist "%PULSAR_EXE%" (rmdir "%PULSAR_DIR%" & exit) else "%SystemRoot%\System32\ping.exe" -n 2 127.0.0.1)""#;
	let _ = std::process::Command::new(&cmd)
		.raw_arg(SCRIPT)
		.env("PULSAR_EXE", dir.join(UNINSTALL_EXE))
		.env("PULSAR_DIR", dir)
		// Not in the folder that has to go.
		.current_dir(cmd.parent().unwrap_or(Path::new(r"C:\")))
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::null())
		.creation_flags(CREATE_NO_WINDOW)
		.spawn();
}

#[cfg(test)]
mod tests {
	use super::*;

	const INSTALLED: [&str; 3] = ["pulsar.exe", "resources/pulsar-render.exe", "resources/usbip/usbip2_ude.sys"];

	fn folder(name: &str, files: &[&str]) -> PathBuf {
		let root = std::env::temp_dir().join(format!("pulsar-remove-{name}-{}", std::process::id()));
		let dir = root.join("O'Brien \u{2019}x\u{2019} & (co) 100% %TEMP% ^a").join("Pulsar");
		for f in files {
			let p = dir.join(f);
			std::fs::create_dir_all(p.parent().unwrap()).unwrap();
			std::fs::write(p, b"x").unwrap();
		}
		dir
	}

	fn clean(dir: &Path) {
		let _ = std::fs::remove_dir_all(dir.parent().unwrap().parent().unwrap());
	}

	#[test]
	fn nothing_of_ours_is_left() {
		let old = ["resources/ffmpeg.exe", "resources/ffplay.exe", "resources/nefcon/x64/nefconw.exe", "pulsar.old-12.exe"];
		let files: Vec<&str> = INSTALLED.into_iter().chain(old).chain([UNINSTALL_EXE]).collect();
		let dir = folder("all", &files);
		delete_files(&dir, INSTALLED.into_iter());
		assert!(!dir.exists());
		assert!(dir.parent().unwrap().exists(), "the folder around it is not ours");
		clean(&dir);
	}

	#[test]
	fn files_that_are_not_ours_stay() {
		let others = ["notes.txt", "resources/usbip/mine.txt", "games/save.dat", "ffmpeg.exe", "pulsar.old-notes.txt"];
		let files: Vec<&str> = INSTALLED.into_iter().chain(others).collect();
		let dir = folder("others", &files);
		delete_files(&dir, INSTALLED.into_iter());
		assert!(others.iter().all(|f| dir.join(f).exists()));
		assert!(INSTALLED.iter().all(|f| !dir.join(f).exists()));
		clean(&dir);
	}

	/// The uninstaller's own exe, which Windows keeps locked until it ended: here a `ping` that
	/// runs for about two seconds.
	#[cfg(windows)]
	#[test]
	fn the_running_exe_and_its_folder_go_when_it_ends() {
		for (name, other) in [("alone", false), ("with-a-file", true)] {
			let dir = folder(name, &[]);
			std::fs::create_dir_all(&dir).unwrap();
			let exe = dir.join(UNINSTALL_EXE);
			std::fs::write(&exe, std::fs::read(crate::install::system_program("ping.exe")).unwrap()).unwrap();
			if other {
				std::fs::write(dir.join("notes.txt"), b"x").unwrap();
			}
			let mut running = std::process::Command::new(&exe).args(["-n", "3", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
			assert!(std::fs::remove_file(&exe).is_err(), "it runs");
			delete_when_ended(&dir);
			running.wait().unwrap();
			let end = Instant::now() + Duration::from_secs(20);
			while (exe.exists() || dir.exists() != other) && Instant::now() < end {
				std::thread::sleep(Duration::from_millis(100));
			}
			assert!(!exe.exists());
			assert_eq!(dir.exists(), other);
			assert_eq!(dir.join("notes.txt").exists(), other);
			clean(&dir);
		}
	}
}
