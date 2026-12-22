//! Where received files are saved. The copying itself is `pulsar_core::transfer`, wired up in
//! `transfers.rs`.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use tauri::{AppHandle, Manager};

/// The folder the user picked for received files.
static PICKED: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Per OS user, also in shared mode.
fn choice_file(app: &AppHandle) -> Option<PathBuf> {
	Some(app.path().app_config_dir().ok()?.join("received_folder.json"))
}

/// Read the picked folder at app start.
pub(crate) fn load_received_dir(app: &AppHandle) {
	let picked = choice_file(app)
		.and_then(|f| std::fs::read(f).ok())
		.and_then(|b| serde_json::from_slice::<PathBuf>(&b).ok());
	*PICKED.write().unwrap_or_else(|e| e.into_inner()) = picked;
}

/// `None`: back to the usual folder.
pub(crate) fn set_received_dir(app: &AppHandle, dir: Option<PathBuf>) -> Result<(), String> {
	let failed = || crate::i18n::t("err.folder").to_string();
	let file = choice_file(app).ok_or_else(failed)?;
	match &dir {
		Some(d) => {
			let json = serde_json::to_string(d).map_err(|_| failed())?;
			if let Some(p) = file.parent() {
				let _ = std::fs::create_dir_all(p);
			}
			crate::util::atomic_write_json(&file, &json);
		}
		None => {
			let _ = std::fs::remove_file(&file);
		}
	}
	*PICKED.write().unwrap_or_else(|e| e.into_inner()) = dir;
	Ok(())
}

/// Directory incoming files are written to: the one the user picked, else `~/Pulsar Alınanlar`
/// in Turkish, `~/Pulsar Received` otherwise (the app's language at receive time; created on
/// demand). Resolves the home base the same way as `fs_browse::home_dir` (the file-manager jail
/// root) so the receive dir and the browse/send root can't diverge: `HOME` first, then Windows's
/// `USERPROFILE`, falling back to the system temp dir only if neither is set.
///
/// A picked folder that is gone (a disk that is not plugged in) is not replaced by the usual
/// one: the copy says that it cannot write there.
pub(crate) fn received_dir() -> PathBuf {
	if let Some(d) = PICKED.read().unwrap_or_else(|e| e.into_inner()).clone() {
		return d;
	}
	let base = std::env::var_os("HOME")
		.or_else(|| std::env::var_os("USERPROFILE"))
		.map(PathBuf::from)
		.unwrap_or_else(std::env::temp_dir);
	let dir = base.join(crate::i18n::t("files.receivedDir"));
	let _ = std::fs::create_dir_all(&dir);
	dir
}

/// `\\?\C:\x` (what `canonicalize` gives on Windows) as `C:\x`: Explorer and people do not know
/// the first form. The standard library adds it again for paths over 260 characters.
pub(crate) fn plain(p: PathBuf) -> PathBuf {
	if !cfg!(windows) {
		return p;
	}
	match p.to_str().and_then(plain_text) {
		Some(s) => PathBuf::from(s),
		None => p,
	}
}

fn plain_text(s: &str) -> Option<String> {
	let rest = s.strip_prefix(r"\\?\")?;
	if let Some(share) = rest.strip_prefix(r"UNC\") {
		return Some(format!(r"\\{share}"));
	}
	(rest.as_bytes().get(1) == Some(&b':')).then(|| rest.to_string())
}

/// What Explorer's `/select,` can open: it takes no path of 260 characters or more, and then
/// shows an unrelated folder. The nearest folder above that fits, instead.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn for_explorer(p: &Path) -> String {
	let text = p.to_string_lossy();
	let mut s = plain_text(&text).unwrap_or_else(|| text.into_owned()).replace('/', r"\");
	while s.encode_utf16().count() >= 260 {
		match s.rfind('\\') {
			Some(i) => s.truncate(i),
			None => break,
		}
	}
	s
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn windows_paths_for_people_and_explorer() {
		assert_eq!(plain_text(r"\\?\C:\a b\c").unwrap(), r"C:\a b\c");
		assert_eq!(plain_text(r"\\?\UNC\nas\games\x").unwrap(), r"\\nas\games\x");
		assert_eq!(plain_text(r"\\?\Volume{1}\x"), None);
		assert_eq!(plain_text(r"C:\a"), None);
		assert_eq!(for_explorer(Path::new(r"\\?\C:\a/b")), r"C:\a\b");
		let deep = format!(r"C:\top\{}\{}\f.txt", "d".repeat(200), "e".repeat(100));
		assert_eq!(for_explorer(Path::new(&deep)), format!(r"C:\top\{}", "d".repeat(200)));
	}
}
