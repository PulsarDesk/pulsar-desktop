//! Games → Add game: read a dropped / picked file into a game entry.
//!
//! - `.exe`: the program itself; the title is its product name (version info), else the
//!   file name; the cover is its icon.
//! - `.lnk` (Windows shortcut): its target + arguments, then as above for the target.
//! - `.url` (internet shortcut, what Steam / Epic put on the desktop): its URI, started
//!   with no shell in between (`library_scan::uri_launch`); a Steam game gets its art.
//! - anything else (Linux binaries / scripts, macOS apps): the file, titled by its name.
//!
//! The shortcut and version-info reads use PowerShell (WScript.Shell / FileVersionInfo /
//! System.Drawing): no COM bindings to maintain for a one-off read.

use serde::Serialize;
use std::path::Path;

#[derive(Debug, Default, Serialize, PartialEq)]
pub(crate) struct GameDraft {
	pub title: String,
	/// 'program' (path + args).
	#[serde(rename = "type")]
	pub kind: &'static str,
	pub path: String,
	pub args: String,
	/// Cover picture: a URL or a `data:` PNG ('' = none).
	pub image: String,
}

fn stem(p: &Path) -> String {
	p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The `URL=` of an internet shortcut.
pub(crate) fn url_of(ini: &str) -> Option<String> {
	ini.lines()
		.find_map(|l| l.trim().strip_prefix("URL=").map(|u| u.trim().to_string()))
		.filter(|u| !u.is_empty())
}

/// The Steam app id a `steam://rungameid/<id>` / `steam://run/<id>` URI starts.
pub(crate) fn steam_id(uri: &str) -> Option<String> {
	let rest = uri.strip_prefix("steam://rungameid/").or_else(|| uri.strip_prefix("steam://run/"))?;
	let id: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
	(!id.is_empty()).then_some(id)
}

fn from_url(p: &Path) -> Option<GameDraft> {
	let uri = url_of(&std::fs::read_to_string(p).ok()?)?;
	let (path, args) = crate::library_scan::uri_launch(&uri);
	let image = steam_id(&uri)
		.map(|id| format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{id}/library_hero.jpg"))
		.unwrap_or_default();
	Some(GameDraft { title: stem(p), kind: "program", path, args, image })
}

/// Shortcut target / arguments, product name and icon (PNG base64) via PowerShell.
#[cfg(windows)]
fn windows_info(p: &Path) -> Option<serde_json::Value> {
	use std::os::windows::process::CommandExt as _;
	const SCRIPT: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
$p = $env:PULSAR_GAME_FILE
$o = @{ target = $p; args = ''; product = ''; icon = '' }
if ($p -like '*.lnk') {
  $s = (New-Object -ComObject WScript.Shell).CreateShortcut($p)
  if ($s.TargetPath) { $o.target = $s.TargetPath }
  $o.args = $s.Arguments
}
if (Test-Path -LiteralPath $o.target -PathType Leaf) {
  $v = (Get-Item -LiteralPath $o.target).VersionInfo
  if ($v.ProductName) { $o.product = $v.ProductName.Trim() } elseif ($v.FileDescription) { $o.product = $v.FileDescription.Trim() }
  Add-Type -AssemblyName System.Drawing
  $ic = [System.Drawing.Icon]::ExtractAssociatedIcon($o.target)
  if ($ic) {
    $ms = New-Object System.IO.MemoryStream
    $ic.ToBitmap().Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $o.icon = [Convert]::ToBase64String($ms.ToArray())
  }
}
$o | ConvertTo-Json -Compress
"#;
	let out = std::process::Command::new("powershell")
		.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", SCRIPT])
		.env("PULSAR_GAME_FILE", p)
		.stdin(std::process::Stdio::null())
		.stderr(std::process::Stdio::null())
		.creation_flags(0x0800_0000) // CREATE_NO_WINDOW
		.output()
		.ok()?;
	serde_json::from_slice(&out.stdout).ok()
}

/// Product names that are a vendor's engine, not the game ("Unity", …): use the file name.
#[cfg_attr(not(windows), allow(dead_code))]
fn generic_product(s: &str) -> bool {
	let l = s.to_ascii_lowercase();
	["unity", "unreal engine", "godot engine", "microsoft® windows® operating system", "java", "electron"]
		.iter()
		.any(|g| l == *g || l.starts_with(&format!("{g} ")))
}

fn read(p: &Path) -> Option<GameDraft> {
	let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
	if ext == "url" {
		return from_url(p);
	}
	#[cfg_attr(not(windows), allow(unused_mut))]
	let mut d = GameDraft { title: stem(p), kind: "program", path: p.to_string_lossy().into_owned(), ..Default::default() };
	#[cfg(windows)]
	if let Some(v) = windows_info(p) {
		let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
		let target = s("target");
		if ext == "lnk" && !target.is_empty() {
			// A shortcut to an internet shortcut / launcher URI keeps the launch as given.
			d.path = target.clone();
			d.args = s("args");
		}
		let product = s("product");
		if ext != "lnk" && !product.is_empty() && !generic_product(&product) {
			d.title = product;
		}
		let icon = s("icon");
		if !icon.is_empty() {
			d.image = format!("data:image/png;base64,{icon}");
		}
	}
	Some(d)
}

/// Read a dropped / picked file into a game (`None` = not a file we can start).
#[tauri::command]
pub(crate) async fn inspect_game_file(path: String) -> Option<GameDraft> {
	tokio::task::spawn_blocking(move || {
		let p = Path::new(&path);
		if !p.exists() {
			return None;
		}
		read(p)
	})
	.await
	.ok()
	.flatten()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn internet_shortcut_url() {
		let ini = "[{000214A0-0000-0000-C000-000000000046}]\r\nProp3=19,0\r\n[InternetShortcut]\r\nIDList=\r\nIconIndex=0\r\nURL=steam://rungameid/1942280\r\nIconFile=C:\\x.ico\r\n";
		assert_eq!(url_of(ini).as_deref(), Some("steam://rungameid/1942280"));
		assert_eq!(url_of("[InternetShortcut]\nURL=\n"), None);
	}

	#[test]
	fn steam_ids() {
		assert_eq!(steam_id("steam://rungameid/1942280").as_deref(), Some("1942280"));
		assert_eq!(steam_id("steam://run/570//-novid").as_deref(), Some("570"));
		assert_eq!(steam_id("com.epicgames.launcher://apps/Min?action=launch"), None);
	}

	#[test]
	fn engine_names_are_not_titles() {
		assert!(generic_product("Unity"));
		assert!(generic_product("Godot Engine"));
		assert!(!generic_product("Brotato"));
	}
}
