//! Couch library import: find the games installed by the usual launchers on THIS machine —
//! Steam (every library folder), Epic Games, GOG — so game mode lists them without the user
//! adding each by hand. Read-only: it reads the launchers' own manifests, never runs them.
//!
//! - Steam: `libraryfolders.vdf` → `steamapps/appmanifest_*.acf` (Windows, macOS, Linux incl.
//!   Flatpak). Started with `steam://rungameid/<id>`; art = Steam's public `library_hero.jpg`.
//! - Epic: the launcher's `Manifests/*.item` (Windows, macOS); Heroic / legendary on Linux.
//! - GOG: the `GOG.com\Games` registry keys (Windows, the game's own exe); Heroic on Linux.
//! - Xbox / Microsoft Store (Windows): every installed package with a `MicrosoftGame.config`
//!   (the GDK game marker), started by its app id (`shell:AppsFolder\<family>!<app>`).
//! - Ubisoft Connect (`uplay://launch/<id>/0`), EA app and Battle.net (their games' uninstall
//!   entries → the game exe, which hands over to the launcher), Riot (`RiotClientServices
//!   --launch-product`): Windows. Lutris (`lutris -lo -j`): Linux.
//!
//! Art (`art::resolve`): Steam's public `library_hero.jpg`; Xbox from the Microsoft Store
//! product API by `StoreId`; GOG from `api.gog.com`; Epic from the launcher's offline catalog
//! cache (`catcache.bin`) or legendary's `metadata/` (Heroic). Only https URLs.
//!
//! Progress goes to the UI as `library-scan` events (`{ phase, done, total }`; phase
//! `art` while pictures are fetched).

use serde::Serialize;
use std::path::PathBuf;
use tauri::{AppHandle, Emitter};

/// One installed game. `key` is stable per store + game (`steam:570`), the UI's dedupe key.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub(crate) struct FoundGame {
	pub key: String,
	pub store: &'static str,
	pub title: String,
	/// 'program' (path + args) — every entry starts a program directly.
	#[serde(rename = "type")]
	pub kind: &'static str,
	pub path: String,
	pub args: String,
	/// Cover / backdrop URL ('' = none).
	pub image: String,
}

#[derive(Clone, Serialize)]
struct Progress {
	phase: &'static str,
	done: usize,
	total: usize,
}

/// Scan every launcher. Never fails: a launcher that is missing or unreadable adds nothing.
#[tauri::command]
pub(crate) async fn scan_libraries(app: AppHandle) -> Result<Vec<FoundGame>, String> {
	tokio::task::spawn_blocking(move || {
		let emit = |phase: &'static str, done: usize, total: usize| {
			let _ = app.emit("library-scan", Progress { phase, done, total });
		};
		let mut out = Vec::new();
		emit("steam", 0, 0);
		out.extend(steam::scan(&mut |d, t| emit("steam", d, t)));
		emit("epic", 0, 0);
		out.extend(epic::scan());
		emit("gog", 0, 0);
		out.extend(gog::scan());
		emit("xbox", 0, 0);
		out.extend(xbox::scan());
		emit("other", 0, 0);
		out.extend(other::scan());
		emit("art", 0, 0);
		art::resolve(&mut out, &mut |d, t| emit("art", d, t));
		emit("done", out.len(), out.len());
		// One entry per key (a game in two Steam libraries, a Heroic + launcher install).
		let mut seen = std::collections::HashSet::new();
		out.retain(|g| seen.insert(g.key.clone()));
		out.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
		tracing::info!(found = out.len(), "library scan done");
		out
	})
	.await
	.map_err(|e| e.to_string())
}

/// Open a launcher URI (`steam://…`, `com.epicgames.launcher://…`, `heroic://…`) as a
/// program + args, with no shell in between (the URIs hold `&` and `%`).
pub(crate) fn uri_launch(uri: &str) -> (String, String) {
	if cfg!(windows) {
		("explorer.exe".into(), uri.into())
	} else if cfg!(target_os = "macos") {
		("open".into(), uri.into())
	} else {
		("xdg-open".into(), uri.into())
	}
}

fn home() -> Option<PathBuf> {
	std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

/// The value of `"key"  "value"` on one VDF / ACF line, unescaped.
fn vdf_value<'a>(line: &'a str, key: &str) -> Option<String> {
	let rest = line.trim().strip_prefix(&format!("\"{key}\""))?;
	let rest = rest.trim();
	let v = rest.strip_prefix('"')?.strip_suffix('"')?;
	Some(v.replace("\\\\", "\\"))
}

fn first_value(text: &str, key: &str) -> Option<String> {
	text.lines().find_map(|l| vdf_value(l, key))
}

pub(crate) mod steam {
	use super::*;

	/// Tools Steam installs next to games (runtimes, redistributables): never listed.
	fn is_tool(id: &str, name: &str) -> bool {
		const IDS: &[&str] = &["228980", "1070560", "1391110", "1628350", "1493710", "2180100", "250820"];
		const PREFIX: &[&str] =
			&["Proton", "Steam Linux Runtime", "Steamworks Common", "SteamVR", "Steam Audio", "Steamworks SDK"];
		IDS.contains(&id) || PREFIX.iter().any(|p| name.starts_with(p))
	}

	fn roots() -> Vec<PathBuf> {
		let mut r = Vec::new();
		#[cfg(windows)]
		if let Some(p) = super::winreg::string(super::winreg::Hive::User, r"Software\Valve\Steam", "SteamPath") {
			r.push(PathBuf::from(p.replace('/', "\\")));
		}
		if cfg!(windows) {
			r.push(r"C:\Program Files (x86)\Steam".into());
			r.push(r"C:\Program Files\Steam".into());
		}
		if let Some(h) = home() {
			if cfg!(target_os = "macos") {
				r.push(h.join("Library/Application Support/Steam"));
			} else if !cfg!(windows) {
				r.push(h.join(".local/share/Steam"));
				r.push(h.join(".steam/steam"));
				r.push(h.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"));
			}
		}
		r
	}

	/// Every `steamapps` folder: each root's own, plus the libraries `libraryfolders.vdf` lists.
	pub(crate) fn library_dirs(roots: &[PathBuf]) -> Vec<PathBuf> {
		let mut dirs: Vec<PathBuf> = Vec::new();
		let mut push = |p: PathBuf| {
			let p = p.canonicalize().unwrap_or(p);
			if p.is_dir() && !dirs.contains(&p) {
				dirs.push(p);
			}
		};
		for root in roots {
			let apps = root.join("steamapps");
			if let Ok(text) = std::fs::read_to_string(apps.join("libraryfolders.vdf")) {
				for l in text.lines() {
					if let Some(p) = vdf_value(l, "path") {
						push(PathBuf::from(p).join("steamapps"));
					}
				}
			}
			push(apps);
		}
		dirs
	}

	/// One `appmanifest_*.acf`: a fully installed game, or None.
	pub(crate) fn parse_manifest(text: &str) -> Option<(String, String)> {
		let id = first_value(text, "appid")?;
		let name = first_value(text, "name").filter(|n| !n.trim().is_empty())?;
		// StateFlags bit 4 = fully installed (an update in progress keeps it).
		let flags: u32 = first_value(text, "StateFlags").and_then(|f| f.parse().ok()).unwrap_or(0);
		if flags & 4 == 0 || is_tool(&id, &name) {
			return None;
		}
		Some((id, name))
	}

	pub(crate) fn scan(progress: &mut dyn FnMut(usize, usize)) -> Vec<FoundGame> {
		let files: Vec<PathBuf> = library_dirs(&roots())
			.iter()
			.filter_map(|d| std::fs::read_dir(d).ok())
			.flat_map(|rd| rd.flatten().map(|e| e.path()))
			.filter(|p| {
				p.file_name()
					.and_then(|n| n.to_str())
					.is_some_and(|n| n.starts_with("appmanifest_") && n.ends_with(".acf"))
			})
			.collect();
		let total = files.len();
		let mut out = Vec::new();
		for (i, f) in files.iter().enumerate() {
			if let Some((id, title)) = std::fs::read_to_string(f).ok().as_deref().and_then(parse_manifest) {
				let (path, args) = uri_launch(&format!("steam://rungameid/{id}"));
				out.push(FoundGame {
					key: format!("steam:{id}"),
					store: "steam",
					title,
					kind: "program",
					path,
					args,
					image: format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{id}/library_hero.jpg"),
				});
			}
			if i % 8 == 0 || i + 1 == total {
				progress(i + 1, total);
			}
		}
		out
	}
}

pub(crate) mod epic {
	use super::*;

	/// One launcher manifest (`*.item`, JSON): an installed game, or None.
	pub(crate) fn parse_item(text: &str) -> Option<FoundGame> {
		let v: serde_json::Value = serde_json::from_str(text).ok()?;
		let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
		if v.get("bIsIncompleteInstall").and_then(|x| x.as_bool()) == Some(true) {
			return None;
		}
		// Unreal Engine and other tools carry no "games" category.
		if let Some(cats) = v.get("AppCategories").and_then(|c| c.as_array()) {
			if !cats.iter().any(|c| c.as_str() == Some("games")) {
				return None;
			}
		}
		let (title, app, ns, item) = (s("DisplayName"), s("AppName"), s("CatalogNamespace"), s("CatalogItemId"));
		if title.is_empty() || app.is_empty() {
			return None;
		}
		let uri = if ns.is_empty() || item.is_empty() {
			format!("com.epicgames.launcher://apps/{app}?action=launch&silent=true")
		} else {
			format!("com.epicgames.launcher://apps/{ns}%3A{item}%3A{app}?action=launch&silent=true")
		};
		let (path, args) = uri_launch(&uri);
		// The picture comes from the launcher's catalog cache (`art::resolve`).
		let image = if item.is_empty() { String::new() } else { format!("epic-item:{item}") };
		Some(FoundGame { key: format!("epic:{app}"), store: "epic", title, kind: "program", path, args, image })
	}

	fn manifest_dir() -> Option<PathBuf> {
		if cfg!(windows) {
			let pd = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| r"C:\ProgramData".into());
			Some(pd.join(r"Epic\EpicGamesLauncher\Data\Manifests"))
		} else if cfg!(target_os = "macos") {
			home().map(|h| h.join("Library/Application Support/Epic/EpicGamesLauncher/Data/Manifests"))
		} else {
			None
		}
	}

	pub(crate) fn scan() -> Vec<FoundGame> {
		let mut out: Vec<FoundGame> = manifest_dir()
			.and_then(|d| std::fs::read_dir(d).ok())
			.into_iter()
			.flat_map(|rd| rd.flatten().map(|e| e.path()))
			.filter(|p| p.extension().is_some_and(|e| e == "item"))
			.filter_map(|p| std::fs::read_to_string(p).ok())
			.filter_map(|t| parse_item(&t))
			.collect();
		out.extend(super::heroic::legendary());
		out
	}
}

pub(crate) mod gog {
	use super::*;

	#[cfg(windows)]
	pub(crate) fn scan() -> Vec<FoundGame> {
		use super::winreg::{self, Hive};
		let base = r"SOFTWARE\WOW6432Node\GOG.com\Games";
		let mut out = Vec::new();
		for sub in winreg::subkeys(Hive::Machine, base) {
			let key = format!(r"{base}\{sub}");
			let get = |v: &str| winreg::string(Hive::Machine, &key, v).unwrap_or_default();
			// DLC lists the game it belongs to.
			if !get("dependsOn").trim().is_empty() {
				continue;
			}
			let (title, exe) = (get("gameName"), get("exe"));
			if title.is_empty() || exe.is_empty() || !std::path::Path::new(&exe).is_file() {
				continue;
			}
			let id = Some(get("gameID")).filter(|s| !s.is_empty()).unwrap_or(sub);
			out.push(FoundGame {
				key: format!("gog:{id}"),
				store: "gog",
				title,
				kind: "program",
				path: exe,
				args: get("launchParam"),
				image: String::new(),
			});
		}
		out
	}

	#[cfg(not(windows))]
	pub(crate) fn scan() -> Vec<FoundGame> {
		super::heroic::gog()
	}
}

/// Heroic Games Launcher (Linux; also reads standalone `legendary`): Epic + GOG installs,
/// started through Heroic's `heroic://launch` URI.
pub(crate) mod heroic {
	use super::*;

	fn config_dirs() -> Vec<PathBuf> {
		if cfg!(windows) || cfg!(target_os = "macos") {
			return Vec::new();
		}
		let Some(h) = home() else { return Vec::new() };
		vec![h.join(".config/heroic"), h.join(".var/app/com.heroicgameslauncher.hgl/config/heroic")]
	}

	fn launch(app: &str, runner: &str) -> (String, String) {
		uri_launch(&format!("heroic://launch?appName={app}&runner={runner}"))
	}

	/// legendary's `installed.json`: `{ app_name: { title, is_dlc, … } }`.
	pub(crate) fn parse_legendary(text: &str, standalone: bool) -> Vec<FoundGame> {
		let Ok(serde_json::Value::Object(m)) = serde_json::from_str::<serde_json::Value>(text) else {
			return Vec::new();
		};
		m.iter()
			.filter(|(_, v)| v.get("is_dlc").and_then(|d| d.as_bool()) != Some(true))
			.filter_map(|(app, v)| {
				let title = v.get("title").and_then(|t| t.as_str())?.to_string();
				let (path, args) = if standalone {
					("legendary".to_string(), format!("launch {app}"))
				} else {
					launch(app, "legendary")
				};
				Some(FoundGame { key: format!("epic:{app}"), store: "epic", title, kind: "program", path, args, image: String::new() })
			})
			.collect()
	}

	/// legendary's `metadata/<app>.json`: `{ metadata: { keyImages: [{ type, url }] } }`.
	pub(crate) fn legendary_art(text: &str) -> Option<String> {
		let v: serde_json::Value = serde_json::from_str(text).ok()?;
		super::art::pick_epic(v.get("metadata")?.get("keyImages")?)
	}

	pub(crate) fn legendary() -> Vec<FoundGame> {
		let mut out = Vec::new();
		let mut add = |dir: PathBuf, standalone: bool| {
			let Ok(t) = std::fs::read_to_string(dir.join("installed.json")) else { return };
			for mut g in parse_legendary(&t, standalone) {
				let app = g.key.trim_start_matches("epic:").to_string();
				if let Some(u) = std::fs::read_to_string(dir.join("metadata").join(format!("{app}.json"))).ok().as_deref().and_then(legendary_art) {
					g.image = u;
				}
				out.push(g);
			}
		};
		for d in config_dirs() {
			add(d.join("legendaryConfig/legendary"), false);
		}
		if let Some(h) = home().filter(|_| !cfg!(windows) && !cfg!(target_os = "macos")) {
			add(h.join(".config/legendary"), true);
		}
		out
	}

	/// Heroic's GOG store: `installed.json` (`{ installed: [{ appName, is_dlc }] }`) with the
	/// titles from `library.json` (`{ games: [{ app_name, title }] }`).
	pub(crate) fn parse_gog(installed: &str, library: &str) -> Vec<FoundGame> {
		let inst: serde_json::Value = serde_json::from_str(installed).unwrap_or_default();
		let lib: serde_json::Value = serde_json::from_str(library).unwrap_or_default();
		let title_of = |app: &str| {
			lib.get("games")?.as_array()?.iter().find_map(|g| {
				(g.get("app_name")?.as_str()? == app).then(|| g.get("title")?.as_str().map(str::to_string)).flatten()
			})
		};
		inst.get("installed")
			.and_then(|i| i.as_array())
			.into_iter()
			.flatten()
			.filter(|g| g.get("is_dlc").and_then(|d| d.as_bool()) != Some(true))
			.filter_map(|g| {
				let app = g.get("appName")?.as_str()?;
				let title = title_of(app)?;
				let (path, args) = launch(app, "gog");
				Some(FoundGame { key: format!("gog:{app}"), store: "gog", title, kind: "program", path, args, image: String::new() })
			})
			.collect()
	}

	#[cfg_attr(windows, allow(dead_code))]
	pub(crate) fn gog() -> Vec<FoundGame> {
		let mut out = Vec::new();
		for d in config_dirs() {
			let inst = std::fs::read_to_string(d.join("gog_store/installed.json"));
			let lib = std::fs::read_to_string(d.join("store_cache/gog_library.json"))
				.or_else(|_| std::fs::read_to_string(d.join("gog_store/library.json")));
			if let (Ok(i), Ok(l)) = (inst, lib) {
				out.extend(parse_gog(&i, &l));
			}
		}
		out
	}
}

/// The value of attribute `attr` on the first `<tag …>` of an XML text (comments ignored).
#[cfg_attr(not(windows), allow(dead_code))]
fn xml_attr(xml: &str, tag: &str, attr: &str) -> Option<String> {
	let mut clean = String::with_capacity(xml.len());
	let mut rest = xml;
	while let Some(i) = rest.find("<!--") {
		clean.push_str(&rest[..i]);
		rest = rest[i..].find("-->").map(|j| &rest[i + j + 3..]).unwrap_or("");
	}
	clean.push_str(rest);
	let open = format!("<{tag}");
	let mut from = 0;
	while let Some(i) = clean[from..].find(&open) {
		let start = from + i + open.len();
		// `<Application` must not match `<Applications`.
		if clean[start..].starts_with(|c: char| c.is_whitespace() || c == '>' || c == '/') {
			let end = clean[start..].find('>').map_or(clean.len(), |j| start + j);
			let body = &clean[start..end];
			let key = format!("{attr}=\"");
			let mut k = 0;
			while let Some(j) = body[k..].find(&key) {
				let at = k + j;
				// Whole attribute name (`Name=` must not match `DisplayName=`).
				if at == 0 || body[..at].ends_with(char::is_whitespace) {
					let v = &body[at + key.len()..];
					return v.find('"').map(|e| v[..e].to_string());
				}
				k = at + key.len();
			}
			return None;
		}
		from = start;
	}
	None
}

/// The text of the first `<tag>…</tag>` of an XML text (comments ignored).
#[cfg_attr(not(windows), allow(dead_code))]
fn xml_text(xml: &str, tag: &str) -> Option<String> {
	let mut clean = String::with_capacity(xml.len());
	let mut rest = xml;
	while let Some(i) = rest.find("<!--") {
		clean.push_str(&rest[..i]);
		rest = rest[i..].find("-->").map(|j| &rest[i + j + 3..]).unwrap_or("");
	}
	clean.push_str(rest);
	let open = format!("<{tag}>");
	let i = clean.find(&open)? + open.len();
	let j = clean[i..].find(&format!("</{tag}>"))?;
	Some(clean[i..i + j].trim().to_string()).filter(|t| !t.is_empty())
}

/// Cover / backdrop art for the games a scan found, as https URLs (never data URLs: the list
/// goes to clients in one datagram). Steam's is set by its scan. The others carry a marker in
/// `image` (`msstore:<StoreId>`, `epic-item:<CatalogItemId>`) or are known by their key
/// (`gog:<id>`); this pass swaps those for a URL, or clears them. Public product ids only.
pub(crate) mod art {
	use super::*;
	use std::collections::HashMap;

	const MS: &str = "msstore:";
	const EPIC: &str = "epic-item:";

	/// `//host/…` → `https://host/…`.
	fn https(u: &str) -> String {
		if let Some(rest) = u.strip_prefix("//") {
			format!("https://{rest}")
		} else {
			u.to_string()
		}
	}

	/// Microsoft Store product JSON (`storeedgefd …/v9.0/products/<id>`): the widest landscape
	/// hero art, else the box art / poster.
	pub(crate) fn pick_ms(json: &str) -> Option<String> {
		let v: serde_json::Value = serde_json::from_str(json).ok()?;
		let imgs = v.get("Payload")?.get("Images")?.as_array()?;
		let get = |i: &serde_json::Value, k: &str| i.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
		let dim = |i: &serde_json::Value, k: &str| i.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
		let rank = |t: &str| match t.to_ascii_lowercase().as_str() {
			"superheroart" => 0,
			"titledheroart" => 1,
			"hero" => 2,
			"boxart" => 3,
			"poster" => 4,
			_ => 9,
		};
		imgs.iter()
			.filter(|i| !get(i, "Url").is_empty() && rank(&get(i, "ImageType")) < 9)
			// A landscape picture ≥ 480 px wide fills the backdrop; square / tall only as a fallback.
			.min_by_key(|i| {
				let (w, h) = (dim(i, "Width"), dim(i, "Height"));
				let wide = w >= 480 && w >= h;
				(!wide as u8, rank(&get(i, "ImageType")), u64::MAX - w)
			})
			.map(|i| https(&get(i, "Url")))
	}

	/// GOG product JSON (`api.gog.com/products/<id>?expand=images`): `images.background`.
	pub(crate) fn pick_gog(json: &str) -> Option<String> {
		let v: serde_json::Value = serde_json::from_str(json).ok()?;
		let u = v.get("images")?.get("background")?.as_str()?;
		(!u.is_empty()).then(|| https(u))
	}

	/// The best picture of an Epic catalog item's `keyImages`: wide box art first.
	pub(crate) fn pick_epic(key_images: &serde_json::Value) -> Option<String> {
		let imgs = key_images.as_array()?;
		["DieselGameBox", "OfferImageWide", "DieselStoreFrontWide", "DieselGameBoxTall", "Thumbnail"]
			.iter()
			.find_map(|t| imgs.iter().find(|i| i.get("type").and_then(|x| x.as_str()) == Some(*t)))
			.and_then(|i| i.get("url")?.as_str())
			.map(https)
	}

	/// The Epic launcher's offline catalog (`catcache.bin` = base64 of a JSON array of items):
	/// picture by catalog item id and by app name (`releaseInfo[].appId`).
	pub(crate) fn parse_catcache(b64: &str) -> HashMap<String, String> {
		use base64::Engine as _;
		let mut map = HashMap::new();
		let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else { return map };
		let Ok(serde_json::Value::Array(items)) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return map };
		for it in &items {
			let Some(url) = it.get("keyImages").and_then(pick_epic) else { continue };
			if let Some(id) = it.get("id").and_then(|x| x.as_str()) {
				map.insert(id.to_string(), url.clone());
			}
			for r in it.get("releaseInfo").and_then(|r| r.as_array()).into_iter().flatten() {
				if let Some(app) = r.get("appId").and_then(|x| x.as_str()) {
					map.entry(format!("app:{app}")).or_insert_with(|| url.clone());
				}
			}
		}
		map
	}

	fn catcache() -> HashMap<String, String> {
		let file = if cfg!(windows) {
			std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join(r"EpicGamesLauncher\Saved\Data\Catalog\catcache.bin"))
		} else if cfg!(target_os = "macos") {
			home().map(|h| h.join("Library/Application Support/Epic/EpicGamesLauncher/Saved/Data/Catalog/catcache.bin"))
		} else {
			None
		};
		file.and_then(|f| std::fs::read_to_string(f).ok()).map(|t| parse_catcache(&t)).unwrap_or_default()
	}

	/// GET `url` with the system `curl` (Windows 10+, macOS and Linux ship it): body, or None
	/// on any failure / after 4 s.
	fn get(url: &str) -> Option<String> {
		let mut c = std::process::Command::new("curl");
		c.args(["-s", "-f", "-L", "-m", "4", url])
			.stdin(std::process::Stdio::null())
			.stderr(std::process::Stdio::null());
		#[cfg(windows)]
		{
			use std::os::windows::process::CommandExt as _;
			c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
		}
		let o = c.output().ok()?;
		o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
	}

	/// Fill `image` of every game that has no URL yet. `progress(done, total)` per fetch.
	pub(crate) fn resolve(games: &mut [FoundGame], progress: &mut dyn FnMut(usize, usize)) {
		let epic = if games.iter().any(|g| g.store == "epic") { catcache() } else { HashMap::new() };
		// Network jobs: (index, url, picker).
		let mut jobs: Vec<(usize, String, fn(&str) -> Option<String>)> = Vec::new();
		for (i, g) in games.iter_mut().enumerate() {
			if let Some(id) = g.image.strip_prefix(MS).map(str::to_string) {
				g.image.clear();
				jobs.push((
					i,
					format!("https://storeedgefd.dsx.mp.microsoft.com/v9.0/products/{id}?market=US&locale=en-US&deviceFamily=Windows.Desktop"),
					pick_ms,
				));
			} else if g.store == "epic" && (g.image.is_empty() || g.image.starts_with(EPIC)) {
				let item = g.image.strip_prefix(EPIC).unwrap_or("").to_string();
				let app = g.key.strip_prefix("epic:").unwrap_or("");
				g.image = epic.get(&item).or_else(|| epic.get(&format!("app:{app}"))).cloned().unwrap_or_default();
			} else if g.store == "gog" && g.image.is_empty() {
				if let Some(id) = g.key.strip_prefix("gog:").filter(|id| id.chars().all(|c| c.is_ascii_digit())) {
					jobs.push((i, format!("https://api.gog.com/products/{id}?expand=images"), pick_gog));
				}
			}
		}
		let total = jobs.len();
		if total == 0 {
			return;
		}
		let mut done = 0;
		progress(0, total);
		// At most 8 requests at a time.
		for chunk in jobs.chunks(8) {
			let found: Vec<(usize, Option<String>)> = std::thread::scope(|s| {
				let hs: Vec<_> = chunk.iter().map(|(i, url, pick)| s.spawn(move || (*i, get(url).and_then(|b| pick(&b))))).collect();
				hs.into_iter().filter_map(|h| h.join().ok()).collect()
			});
			for (i, url) in found {
				if let Some(u) = url {
					games[i].image = u;
				}
			}
			done += chunk.len();
			progress(done, total);
		}
	}
}

pub(crate) mod xbox {
	#[allow(unused_imports)]
	use super::*;

	/// A package's game: (title, app id) from its `MicrosoftGame.config` + `AppxManifest.xml`,
	/// or None when it is not a game. `folder` = a readable fallback title.
	#[cfg_attr(not(windows), allow(dead_code))]
	pub(crate) fn parse_package(game_config: &str, manifest: &str, folder: &str) -> Option<(String, String)> {
		let identity = xml_attr(game_config, "Identity", "Name")?;
		let app = xml_attr(manifest, "Application", "Id").unwrap_or_else(|| "Game".into());
		let title = xml_attr(game_config, "ShellVisuals", "DefaultDisplayName")
			.filter(|t| !t.trim().is_empty() && !t.starts_with("ms-resource"))
			.or_else(|| Some(folder.to_string()).filter(|f| !f.is_empty()))
			.unwrap_or(identity);
		Some((title, app))
	}

	#[cfg(windows)]
	pub(crate) fn scan() -> Vec<FoundGame> {
		use super::winreg::{self, Hive};
		let base = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages";
		let mut out: Vec<FoundGame> = Vec::new();
		for full in winreg::subkeys(Hive::User, base) {
			let Some(root) = winreg::string(Hive::User, &format!(r"{base}\{full}"), "PackageRootFolder") else { continue };
			let root = PathBuf::from(root);
			let Ok(cfg) = std::fs::read_to_string(root.join("MicrosoftGame.config")) else { continue };
			let manifest = std::fs::read_to_string(root.join("AppxManifest.xml")).unwrap_or_default();
			// `C:\XboxGames\<Title>\Content`: the folder holds the title.
			let folder = if root.file_name().is_some_and(|n| n.eq_ignore_ascii_case("Content")) {
				root.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("")
			} else {
				""
			};
			let Some((title, app)) = parse_package(&cfg, &manifest, folder) else { continue };
			// Full name = Name_Version_Arch_Resource_PublisherId → family = Name_PublisherId.
			let parts: Vec<&str> = full.split('_').collect();
			if parts.len() < 2 {
				continue;
			}
			let family = format!("{}_{}", parts[0], parts[parts.len() - 1]);
			let key = format!("xbox:{family}");
			if out.iter().any(|g| g.key == key) {
				continue;
			}
			let (path, args) = uri_launch(&format!(r"shell:AppsFolder\{family}!{app}"));
			// The picture comes from the Store by its product id (`art::resolve`).
			let image = xml_text(&cfg, "StoreId").map(|id| format!("msstore:{id}")).unwrap_or_default();
			out.push(FoundGame { key, store: "xbox", title, kind: "program", path, args, image });
		}
		out
	}

	#[cfg(not(windows))]
	pub(crate) fn scan() -> Vec<FoundGame> {
		Vec::new()
	}
}

/// Smaller launchers: Ubisoft Connect, EA app, Battle.net, Riot (Windows); Lutris (Linux).
pub(crate) mod other {
	#[allow(unused_imports)]
	use super::*;

	/// Riot products by their metadata folder name (`league_of_legends.live`).
	#[cfg_attr(not(windows), allow(dead_code))]
	pub(crate) fn riot_title(product: &str) -> Option<&'static str> {
		Some(match product {
			"league_of_legends" => "League of Legends",
			"valorant" => "VALORANT",
			"bacon" => "Legends of Runeterra",
			"lion" => "2XKO",
			_ => return None,
		})
	}

	/// The exe of an uninstall entry's `DisplayIcon` (`"C:\…\game.exe",0` → the path).
	#[cfg_attr(not(windows), allow(dead_code))]
	pub(crate) fn icon_exe(icon: &str) -> Option<String> {
		let s = icon.trim();
		let s = s.rsplit_once(',').filter(|(_, n)| n.trim().parse::<i32>().is_ok()).map_or(s, |(p, _)| p);
		let s = s.trim().trim_matches('"');
		let lower = s.to_ascii_lowercase();
		(lower.ends_with(".exe") && !lower.contains("unins") && !lower.contains("cleanup") && !lower.contains("touchup"))
			.then(|| s.to_string())
	}

	#[cfg(windows)]
	pub(crate) fn scan() -> Vec<FoundGame> {
		use super::winreg::{self, Hive};
		let mut out = Vec::new();

		// Ubisoft Connect.
		let ubi = r"SOFTWARE\WOW6432Node\Ubisoft\Launcher\Installs";
		for id in winreg::subkeys(Hive::Machine, ubi) {
			let Some(dir) = winreg::string(Hive::Machine, &format!(r"{ubi}\{id}"), "InstallDir") else { continue };
			let dir = dir.trim_end_matches(['/', '\\']);
			let title = dir.rsplit(['/', '\\']).next().unwrap_or("").to_string();
			if title.is_empty() || !std::path::Path::new(dir).is_dir() {
				continue;
			}
			let (path, args) = uri_launch(&format!("uplay://launch/{id}/0"));
			out.push(FoundGame { key: format!("ubisoft:{id}"), store: "ubisoft", title, kind: "program", path, args, image: String::new() });
		}

		// EA app / Battle.net games: their uninstall entries, by publisher.
		let views = [
			(Hive::Machine, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall"),
			(Hive::Machine, r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall"),
			(Hive::User, r"Software\Microsoft\Windows\CurrentVersion\Uninstall"),
		];
		for (hive, base) in views {
			for sub in winreg::subkeys(hive.clone(), base) {
				let key = format!(r"{base}\{sub}");
				let get = |v: &str| winreg::string(hive.clone(), &key, v).unwrap_or_default();
				let publisher = get("Publisher");
				let store = if publisher.contains("Electronic Arts") {
					"ea"
				} else if publisher.contains("Blizzard") {
					"battlenet"
				} else {
					continue;
				};
				let title = get("DisplayName");
				const LAUNCHERS: &[&str] = &["EA app", "EA Desktop", "Origin", "Battle.net"];
				if title.is_empty() || LAUNCHERS.iter().any(|l| title.eq_ignore_ascii_case(l)) {
					continue;
				}
				let Some(exe) = icon_exe(&get("DisplayIcon")).filter(|e| std::path::Path::new(e).is_file()) else { continue };
				out.push(FoundGame {
					key: format!("{store}:{sub}"),
					store,
					title,
					kind: "program",
					path: exe,
					args: String::new(),
					image: String::new(),
				});
			}
		}

		// Riot: the client + one metadata folder per installed product.
		let riot = PathBuf::from(std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into())).join("Riot Games");
		let client = std::fs::read_to_string(riot.join("RiotClientInstalls.json"))
			.ok()
			.and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
			.and_then(|v| v.get("rc_default").and_then(|p| p.as_str()).map(str::to_string))
			.filter(|p| std::path::Path::new(p).is_file());
		if let (Some(client), Ok(rd)) = (client, std::fs::read_dir(riot.join("Metadata"))) {
			for e in rd.flatten() {
				let name = e.file_name().to_string_lossy().to_string();
				let Some((product, line)) = name.split_once('.') else { continue };
				let Some(title) = riot_title(product) else { continue };
				out.push(FoundGame {
					key: format!("riot:{product}"),
					store: "riot",
					title: title.to_string(),
					kind: "program",
					path: client.clone(),
					args: format!("--launch-product={product} --launch-patchline={line}"),
					image: String::new(),
				});
			}
		}
		out
	}

	/// `lutris -lo -j`: `[{ id, slug, name, runner, … }]`.
	#[cfg_attr(windows, allow(dead_code))]
	pub(crate) fn parse_lutris(json: &str) -> Vec<FoundGame> {
		let Ok(serde_json::Value::Array(a)) = serde_json::from_str::<serde_json::Value>(json) else {
			return Vec::new();
		};
		a.iter()
			.filter_map(|g| {
				let id = g.get("id")?.as_i64()?;
				let title = g.get("name")?.as_str()?.to_string();
				let slug = g.get("slug").and_then(|s| s.as_str()).unwrap_or("").to_string();
				let (path, args) = uri_launch(&format!("lutris:rungameid/{id}"));
				Some(FoundGame {
					key: format!("lutris:{}", if slug.is_empty() { id.to_string() } else { slug }),
					store: "lutris",
					title,
					kind: "program",
					path,
					args,
					image: String::new(),
				})
			})
			.collect()
	}

	#[cfg(not(windows))]
	pub(crate) fn scan() -> Vec<FoundGame> {
		if cfg!(target_os = "macos") {
			return Vec::new();
		}
		// Lutris prints its library as JSON (a log line or two may come first).
		let Ok(o) = std::process::Command::new("lutris")
			.args(["-lo", "-j"])
			.stdin(std::process::Stdio::null())
			.stderr(std::process::Stdio::null())
			.output()
		else {
			return Vec::new();
		};
		let text = String::from_utf8_lossy(&o.stdout);
		text.find('[').map(|i| parse_lutris(&text[i..])).unwrap_or_default()
	}
}

#[cfg(windows)]
pub(crate) mod winreg {
	use windows_sys::Win32::Foundation::ERROR_SUCCESS;
	use windows_sys::Win32::System::Registry::{
		RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
		KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
	};

	#[derive(Clone)]
	pub(crate) enum Hive {
		User,
		Machine,
	}
	fn root(h: Hive) -> HKEY {
		match h {
			Hive::User => HKEY_CURRENT_USER,
			Hive::Machine => HKEY_LOCAL_MACHINE,
		}
	}
	fn wide(s: &str) -> Vec<u16> {
		s.encode_utf16().chain(std::iter::once(0)).collect()
	}

	/// A REG_SZ value, or None.
	pub(crate) fn string(h: Hive, key: &str, value: &str) -> Option<String> {
		let (k, v) = (wide(key), wide(value));
		let mut buf = vec![0u16; 1024];
		let mut len = (buf.len() * 2) as u32;
		// SAFETY: valid NUL-terminated strings; `buf` holds `len` bytes.
		let r = unsafe {
			RegGetValueW(root(h), k.as_ptr(), v.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len)
		};
		if r != ERROR_SUCCESS {
			return None;
		}
		let n = (len as usize / 2).saturating_sub(1).min(buf.len());
		Some(String::from_utf16_lossy(&buf[..n]).trim_end_matches('\0').to_string())
	}

	/// A REG_DWORD value, or None.
	pub(crate) fn dword(h: Hive, key: &str, value: &str) -> Option<u32> {
		let (k, v) = (wide(key), wide(value));
		let (mut n, mut len) = (0u32, 4u32);
		// SAFETY: valid NUL-terminated strings; `n` holds `len` bytes.
		let r = unsafe {
			RegGetValueW(root(h), k.as_ptr(), v.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), (&mut n as *mut u32).cast(), &mut len)
		};
		(r == ERROR_SUCCESS).then_some(n)
	}

	/// The names of a key's subkeys.
	pub(crate) fn subkeys(h: Hive, key: &str) -> Vec<String> {
		let k = wide(key);
		let mut hk: HKEY = std::ptr::null_mut();
		// SAFETY: valid NUL-terminated path; `hk` is closed below.
		if unsafe { RegOpenKeyExW(root(h), k.as_ptr(), 0, KEY_READ, &mut hk) } != ERROR_SUCCESS {
			return Vec::new();
		}
		let mut out = Vec::new();
		for i in 0.. {
			let mut name = [0u16; 256];
			let mut len = name.len() as u32;
			// SAFETY: `hk` is open; `name` holds `len` UTF-16 units.
			let r = unsafe {
				RegEnumKeyExW(
					hk,
					i,
					name.as_mut_ptr(),
					&mut len,
					std::ptr::null(),
					std::ptr::null_mut(),
					std::ptr::null_mut(),
					std::ptr::null_mut(),
				)
			};
			if r != ERROR_SUCCESS {
				break;
			}
			out.push(String::from_utf16_lossy(&name[..len as usize]));
		}
		// SAFETY: opened above.
		unsafe { RegCloseKey(hk) };
		out
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// `cargo test -p pulsar-tauri --lib library_scan::tests::real -- --ignored --nocapture`
	#[test]
	#[ignore]
	fn real() {
		let mut g = steam::scan(&mut |_, _| {});
		g.extend(epic::scan());
		g.extend(gog::scan());
		g.extend(xbox::scan());
		g.extend(other::scan());
		art::resolve(&mut g, &mut |_, _| {});
		for x in &g {
			println!("{} | {} | {} {} | {}", x.key, x.title, x.path, x.args, x.image);
		}
	}

	#[test]
	fn steam_manifest() {
		let acf = "\"AppState\"\n{\n\t\"appid\"\t\t\"1245620\"\n\t\"name\"\t\t\"ELDEN RING\"\n\t\"StateFlags\"\t\t\"4\"\n}";
		assert_eq!(steam::parse_manifest(acf), Some(("1245620".into(), "ELDEN RING".into())));
		// Not fully installed, and a runtime tool.
		assert_eq!(steam::parse_manifest(&acf.replace("\"4\"", "\"1026\"")), None);
		let tool = "\"appid\"\t\"1493710\"\n\"name\"\t\"Proton Experimental\"\n\"StateFlags\"\t\"4\"";
		assert_eq!(steam::parse_manifest(tool), None);
	}

	#[test]
	fn vdf_paths_unescape() {
		assert_eq!(vdf_value("\t\t\"path\"\t\t\"D:\\\\SteamLibrary\"", "path").as_deref(), Some("D:\\SteamLibrary"));
		assert_eq!(vdf_value("\t\"label\"\t\"\"", "path"), None);
	}

	#[test]
	fn epic_item() {
		let j = r#"{"DisplayName":"Hades","AppName":"Min","CatalogNamespace":"ns","CatalogItemId":"it","AppCategories":["public","games","applications"],"bIsIncompleteInstall":false}"#;
		let g = epic::parse_item(j).unwrap();
		assert_eq!(g.key, "epic:Min");
		assert!(g.args.contains("ns%3Ait%3AMin?action=launch"));
		let ue = r#"{"DisplayName":"Unreal Engine","AppName":"UE_5","AppCategories":["engines"]}"#;
		assert!(epic::parse_item(ue).is_none());
		assert!(epic::parse_item(&j.replace("\"bIsIncompleteInstall\":false", "\"bIsIncompleteInstall\":true")).is_none());
	}

	#[test]
	fn xbox_package() {
		let cfg = r#"<Game><!-- <Identity Name="x"/> --><Identity Name="Microsoft.MinecraftUWP" Version="1"/>
			<ShellVisuals DefaultDisplayName="Minecraft for Windows" PublisherDisplayName="Mojang"/></Game>"#;
		let man = r#"<Package><Applications><Application Id="App" Executable="Minecraft.Windows.exe"></Application></Applications></Package>"#;
		assert_eq!(xbox::parse_package(cfg, man, ""), Some(("Minecraft for Windows".into(), "App".into())));
		let res = cfg.replace("Minecraft for Windows", "ms-resource:Title");
		assert_eq!(xbox::parse_package(&res, man, "Forza Horizon 5").unwrap().0, "Forza Horizon 5");
		assert_eq!(xbox::parse_package("<Package/>", man, ""), None);
	}

	#[test]
	fn other_launchers() {
		assert_eq!(other::icon_exe(r#""C:\Games\Apex\r5apex.exe",0"#).as_deref(), Some(r"C:\Games\Apex\r5apex.exe"));
		assert_eq!(other::icon_exe(r"C:\Games\x\unins000.exe"), None);
		assert_eq!(other::riot_title("valorant"), Some("VALORANT"));
		let l = other::parse_lutris(r#"[{"id":7,"slug":"osu","name":"osu!","runner":"wine"}]"#);
		assert_eq!(l[0].key, "lutris:osu");
		assert!(l[0].args.contains("lutris:rungameid/7"));
	}

	#[test]
	fn art_pickers() {
		let ms = r#"{"Payload":{"Images":[
			{"ImageType":"logo","Width":300,"Height":300,"Url":"https://x/logo"},
			{"ImageType":"BoxArt","Width":1080,"Height":1080,"Url":"https://x/box"},
			{"ImageType":"hero","Width":558,"Height":756,"Url":"https://x/tall"},
			{"ImageType":"hero","Width":1920,"Height":1080,"Url":"//x/wide"},
			{"ImageType":"screenshot","Width":3840,"Height":2160,"Url":"https://x/shot"}]}}"#;
		assert_eq!(art::pick_ms(ms).as_deref(), Some("https://x/wide"));
		let only_box = r#"{"Payload":{"Images":[{"ImageType":"BoxArt","Width":1080,"Height":1080,"Url":"https://x/box"}]}}"#;
		assert_eq!(art::pick_ms(only_box).as_deref(), Some("https://x/box"));
		assert_eq!(art::pick_gog(r#"{"images":{"background":"//images-2.gog-statics.com/a.jpg"}}"#).as_deref(), Some("https://images-2.gog-statics.com/a.jpg"));
		assert_eq!(art::pick_gog(r#"{"images":{}}"#), None);
	}

	#[test]
	fn epic_catcache() {
		use base64::Engine as _;
		let json = r#"[{"id":"7eb5","keyImages":[{"type":"Thumbnail","url":"https://e/t"},{"type":"DieselGameBox","url":"https://e/wide"}],
			"releaseInfo":[{"appId":"Buffalo"}]}]"#;
		let m = art::parse_catcache(&base64::engine::general_purpose::STANDARD.encode(json));
		assert_eq!(m.get("7eb5").map(String::as_str), Some("https://e/wide"));
		assert_eq!(m.get("app:Buffalo").map(String::as_str), Some("https://e/wide"));
		assert!(art::parse_catcache("not base64!").is_empty());
	}

	#[test]
	fn xbox_store_id() {
		let cfg = "<Game><Identity Name=\"A\"/><StoreId>9NBLGGH2JHXJ</StoreId></Game>";
		assert_eq!(xml_text(cfg, "StoreId").as_deref(), Some("9NBLGGH2JHXJ"));
		assert_eq!(xml_text("<!-- <StoreId>X</StoreId> --><Game/>", "StoreId"), None);
	}

	#[test]
	fn heroic_lists() {
		let leg = r#"{"Fortnite":{"title":"Fortnite","is_dlc":false},"DLC1":{"title":"x","is_dlc":true}}"#;
		let g = heroic::parse_legendary(leg, false);
		assert_eq!(g.len(), 1);
		assert!(g[0].args.contains("appName=Fortnite&runner=legendary"));
		let inst = r#"{"installed":[{"appName":"1207658924","is_dlc":false}]}"#;
		let lib = r#"{"games":[{"app_name":"1207658924","title":"Unreal Tournament 2004"}]}"#;
		let g = heroic::parse_gog(inst, lib);
		assert_eq!(g[0].title, "Unreal Tournament 2004");
		assert_eq!(g[0].key, "gog:1207658924");
	}
}
