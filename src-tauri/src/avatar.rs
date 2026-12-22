//! Self-identity avatar: resolve a small PNG image representing the local user
//! (account photo → desktop wallpaper fallback), shown in the sidebar's "Sen"
//! chip and pushed to the peer over the session side channel
//! ([`pulsar_core::service::DataMsg::Avatar`]) right after a session starts.

use base64::Engine as _;

use crate::state::AppState;

/// Hard cap for the RAW image bytes on the wire. The session sends ONE UDP datagram
/// per message and `DataMsg` is serde_JSON — a `Vec<u8>` serializes as a number
/// array (~3.7× the raw size), so the datagram budget is what binds: 14 000 raw
/// ≈ 52 KB JSON, safely under the 65 507 UDP max. (A 19.6 KB wallpaper PNG → 72 KB
/// JSON → EMSGSIZE → the hold loop treated the failed send as a dead session and
/// tore it down — the "connected but no video" regression.)
const MAX_AVATAR_BYTES: usize = 14_000;

/// Avatar edge in pixels — big enough for the ~32 px UI chips at 2–3× DPI without
/// approaching the datagram budget above.
#[cfg(any(target_os = "linux", target_os = "windows"))]
const AVATAR_EDGE: u32 = 96;

/// Wrap raw image bytes as a `data:` URL the webview can drop straight into an
/// `<img src>`. Mime sniffed from the magic bytes — the encoder degrades PNG→JPEG
/// to fit the wire budget, so both arrive here.
pub(crate) fn data_url(img: &[u8]) -> String {
	let mime = if img.starts_with(&[0xFF, 0xD8]) {
		"image/jpeg"
	} else {
		"image/png"
	};
	format!(
		"data:{mime};base64,{}",
		base64::engine::general_purpose::STANDARD.encode(img)
	)
}

/// The local user's avatar as PNG bytes, honoring the configured identity mode
/// (Settings → Genel, `Config::avatar_mode`): `user` = account photo (with the
/// wallpaper as fallback so the chip is rarely empty), `wallpaper` = wallpaper
/// only, `anonymous` = nothing is resolved or pushed to peers.
pub(crate) fn avatar_png(app: &tauri::AppHandle, mode: &str) -> Option<Vec<u8>> {
	match mode {
		"anonymous" => None,
		// Wallpaper formats neither the `image` crate nor the OS (WIC / gdk-pixbuf) can decode
		// fall through to the ffmpeg CLI, if there is one.
		"wallpaper" => wallpaper_png().or_else(|| wallpaper_via_ffmpeg(app)),
		// "user" (and any unknown value — fail open to the default behavior).
		_ => self_avatar_png().or_else(|| wallpaper_via_ffmpeg(app)),
	}
}

/// Linux: the OS user's image — (a) the AccountsService icon (where GNOME/KDE user
/// managers store the account photo), (b) the classic `~/.face` dotfiles, and if
/// neither exists (c) the main display's wallpaper — center-cropped square and
/// scaled to a 96×96 PNG.
#[cfg(target_os = "linux")]
pub(crate) fn self_avatar_png() -> Option<Vec<u8>> {
	account_image()
		.or_else(wallpaper_image)
		.and_then(encode_avatar)
}

/// Windows: the OS user's account picture — the per-resolution images Windows caches
/// under `C:\Users\Public\AccountPictures\<SID>` (world-readable by design, like the
/// freedesktop AccountsService store) — with the desktop wallpaper as fallback.
#[cfg(target_os = "windows")]
pub(crate) fn self_avatar_png() -> Option<Vec<u8>> {
	account_image()
		.or_else(wallpaper_image)
		.and_then(encode_avatar)
}

/// macOS: no account-image lookup yet (needs a `dscl … JPEGPhoto` decode). Returning
/// `None` keeps the textual chip locally and simply skips the peer push.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub(crate) fn self_avatar_png() -> Option<Vec<u8>> {
	None
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn wallpaper_png() -> Option<Vec<u8>> {
	wallpaper_image().and_then(encode_avatar)
}

/// macOS: no wallpaper lookup either (see `self_avatar_png` stub above).
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn wallpaper_png() -> Option<Vec<u8>> {
	None
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn load_image(path: &std::path::Path) -> Option<image::DynamicImage> {
	// AccountsService icons carry no extension, so sniff the format from the bytes
	// instead of trusting the path.
	let bytes = std::fs::read(path).ok()?;
	let img = image::load_from_memory(&bytes).ok();
	// Windows: WIC reads what `image` can't (HEIC / AVIF with the Store extensions, JPEG XR,
	// TIFF, GIF, ICO, …) — the formats Windows lets a user set as a wallpaper.
	#[cfg(target_os = "windows")]
	let img = img.or_else(|| wic::decode(path));
	// Linux: the desktop's own image loaders (AVIF / JPEG XL wallpapers).
	#[cfg(target_os = "linux")]
	let img = img.or_else(|| pixbuf_decode(path));
	img
}

/// Linux: decode through `gdk-pixbuf-thumbnailer` (part of gdk-pixbuf, which the webview pulls
/// in; some distros split the tool off), so every format the desktop has a loader for works.
#[cfg(target_os = "linux")]
fn pixbuf_decode(path: &std::path::Path) -> Option<image::DynamicImage> {
	static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
	let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
	let tmp = std::env::temp_dir().join(format!("pulsar-pixbuf-{}-{n}.png", std::process::id()));
	let mut cmd = std::process::Command::new("gdk-pixbuf-thumbnailer");
	cmd.args(["-s", "1024"]).arg(path).arg(&tmp);
	// A system tool: not with an AppImage's bundled libraries.
	pulsar_core::capture::use_system_gst_env(&mut cmd);
	let ok = crate::replay::output_within(&mut cmd, std::time::Duration::from_secs(10)).is_ok_and(|o| o.status.success());
	let img = if ok { std::fs::read(&tmp).ok().and_then(|b| image::load_from_memory(&b).ok()) } else { None };
	let _ = std::fs::remove_file(&tmp);
	img
}

/// Windows Imaging Component decode, downscaled on the way (an avatar is 96 px; a 6K
/// wallpaper need not be expanded at full size).
#[cfg(target_os = "windows")]
mod wic {
	use windows::core::HSTRING;
	use windows::Win32::Foundation::GENERIC_READ;
	use windows::Win32::Graphics::Imaging::*;
	use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

	/// Longest edge kept from the source.
	const MAX_EDGE: u32 = 1024;

	pub fn decode(path: &std::path::Path) -> Option<image::DynamicImage> {
		// SAFETY: plain COM calls; the pixel buffer outlives CopyPixels; a successful
		// CoInitializeEx is balanced below.
		unsafe {
			let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
			let r = (|| -> windows::core::Result<image::DynamicImage> {
				let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
				let decoder = factory.CreateDecoderFromFilename(
					&HSTRING::from(path.as_os_str()),
					None,
					GENERIC_READ,
					WICDecodeMetadataCacheOnDemand,
				)?;
				let frame = decoder.GetFrame(0)?;
				let (mut w, mut h) = (0u32, 0u32);
				frame.GetSize(&mut w, &mut h)?;
				if w == 0 || h == 0 {
					return Err(windows::core::Error::empty());
				}
				let k = (MAX_EDGE as f64 / w.max(h) as f64).min(1.0);
				let (nw, nh) = (((w as f64 * k) as u32).max(1), ((h as f64 * k) as u32).max(1));
				let scaler = factory.CreateBitmapScaler()?;
				scaler.Initialize(&frame, nw, nh, WICBitmapInterpolationModeFant)?;
				let conv = factory.CreateFormatConverter()?;
				conv.Initialize(&scaler, &GUID_WICPixelFormat32bppRGBA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
				let mut px = vec![0u8; nw as usize * nh as usize * 4];
				conv.CopyPixels(std::ptr::null(), nw * 4, &mut px)?;
				image::RgbaImage::from_raw(nw, nh, px).map(image::DynamicImage::ImageRgba8).ok_or_else(windows::core::Error::empty)
			})();
			if com {
				CoUninitialize();
			}
			match r {
				Ok(img) => Some(img),
				Err(e) => {
					tracing::debug!(path = %path.display(), "avatar: WIC cannot decode: {e}");
					None
				}
			}
		}
	}
}

/// The OS account photo, if the user has one set.
#[cfg(target_os = "linux")]
fn account_image() -> Option<image::DynamicImage> {
	// (a) AccountsService — the freedesktop store GNOME/KDE user settings write to
	// (a raw image file named exactly after the user). World-readable by design.
	if let Ok(user) = std::env::var("USER").or_else(|_| std::env::var("LOGNAME")) {
		let p = std::path::Path::new("/var/lib/AccountsService/icons").join(user);
		if let Some(img) = load_image(&p) {
			return Some(img);
		}
	}
	// (b) the classic home-dir dotfiles (SDDM/KDM and older setups).
	let home = std::env::var("HOME").ok()?;
	for name in [".face", ".face.icon"] {
		if let Some(img) = load_image(&std::path::Path::new(&home).join(name)) {
			return Some(img);
		}
	}
	None
}

/// Windows: the current user's account picture. Windows caches it per-resolution as
/// plain image files in `%PUBLIC%\AccountPictures\<SID>\` (e.g. `…-Image192.jpg`);
/// the largest file is the highest-res variant. The SID comes from `whoami /user`
/// (ASCII, so no console-codepage decoding hazards).
#[cfg(target_os = "windows")]
fn account_image() -> Option<image::DynamicImage> {
	let mut c = std::process::Command::new("whoami");
	c.arg("/user");
	crate::process::no_window(&mut c);
	let out = c.output().ok()?;
	let text = String::from_utf8_lossy(&out.stdout);
	let sid = text
		.split_whitespace()
		.find(|w| w.starts_with("S-1-") && w.len() > 8)?
		.to_string();
	let public = std::env::var("PUBLIC").unwrap_or_else(|_| r"C:\Users\Public".into());
	let dir = std::path::Path::new(&public)
		.join("AccountPictures")
		.join(sid);
	// Largest file = highest-resolution cached variant (Image32…Image1080).
	let mut best: Option<(u64, std::path::PathBuf)> = None;
	for e in std::fs::read_dir(dir).ok()?.flatten() {
		let p = e.path();
		if !p.is_file() {
			continue;
		}
		let len = e.metadata().map(|m| m.len()).unwrap_or(0);
		if best.as_ref().is_none_or(|(l, _)| len > *l) {
			best = Some((len, p));
		}
	}
	load_image(&best?.1)
}

/// Windows wallpaper candidates: the live path from
/// `SystemParametersInfoW(SPI_GETDESKWALLPAPER)` (UTF-16 → no codepage issues with
/// non-ASCII paths), then the slideshow/transcode cache under the Themes dir.
#[cfg(target_os = "windows")]
fn wallpaper_candidates() -> Vec<std::path::PathBuf> {
	use windows_sys::Win32::UI::WindowsAndMessaging::{
		SystemParametersInfoW, SPI_GETDESKWALLPAPER,
	};
	let mut out = Vec::new();
	let mut buf = [0u16; 512];
	// SAFETY: buf outlives the call; the API writes a NUL-terminated path into it.
	let ok = unsafe {
		SystemParametersInfoW(SPI_GETDESKWALLPAPER, buf.len() as u32, buf.as_mut_ptr().cast(), 0)
	};
	if ok != 0 {
		let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
		if len > 0 {
			out.push(std::path::PathBuf::from(String::from_utf16_lossy(
				&buf[..len],
			)));
		}
	}
	if let Ok(appdata) = std::env::var("APPDATA") {
		let themes = std::path::Path::new(&appdata).join(r"Microsoft\Windows\Themes");
		out.push(themes.join("TranscodedWallpaper"));
		// Slideshow mode keeps the current image only under CachedFiles.
		if let Ok(rd) = std::fs::read_dir(themes.join("CachedFiles")) {
			out.extend(rd.flatten().map(|e| e.path()));
		}
	}
	out.retain(|p| p.is_file());
	out
}

/// The main display's wallpaper: KDE Plasma's appletsrc first (the desktop this
/// project is developed on), then gsettings (GNOME and schema-followers). A
/// candidate neither the `image` crate nor gdk-pixbuf can decode
/// falls through to the ffmpeg CLI fallback in `wallpaper_via_ffmpeg` (when there is one).
#[cfg(target_os = "linux")]
fn wallpaper_candidates() -> Vec<std::path::PathBuf> {
	let mut out = Vec::new();
	// KDE Plasma: ~/.config/plasma-org.kde.plasma.desktop-appletsrc holds the per-
	// containment wallpaper as `Image=file:///…` lines; the LAST one is the most
	// recently configured screen. Plain INI grep — no KDE libs needed.
	if let Ok(home) = std::env::var("HOME") {
		let rc =
			std::path::Path::new(&home).join(".config/plasma-org.kde.plasma.desktop-appletsrc");
		if let Ok(text) = std::fs::read_to_string(rc) {
			for line in text.lines().rev() {
				if let Some(v) = line.trim().strip_prefix("Image=") {
					let p = percent_decode(v.strip_prefix("file://").unwrap_or(v));
					out.push(std::path::PathBuf::from(p));
					break;
				}
			}
		}
	}
	// GNOME (light key first, then the dark variant).
	for key in ["picture-uri", "picture-uri-dark"] {
		let Ok(o) = std::process::Command::new("gsettings")
			.args(["get", "org.gnome.desktop.background", key])
			.output()
		else {
			break; // gsettings missing entirely → no GNOME candidates
		};
		if !o.status.success() {
			continue;
		}
		// Output is a quoted GVariant string like 'file:///usr/share/…/bg.png'.
		let raw = String::from_utf8_lossy(&o.stdout);
		let uri = raw.trim().trim_matches('\'');
		out.push(std::path::PathBuf::from(percent_decode(
			uri.strip_prefix("file://").unwrap_or(uri),
		)));
	}
	out.retain(|p| p.is_file());
	out
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn wallpaper_image() -> Option<image::DynamicImage> {
	wallpaper_candidates()
		.into_iter()
		.find_map(|p| load_image(&p))
}

/// Last resort: decode + square-crop a wallpaper neither `image` nor the OS (WIC / gdk-pixbuf) can
/// read with the ffmpeg CLI — only when the user has one (nothing is bundled any more);
/// otherwise no avatar. Produces the final small JPEG directly (scale+crop in-filter).
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn wallpaper_via_ffmpeg(app: &tauri::AppHandle) -> Option<Vec<u8>> {
	// Unique scratch file per call so concurrent callers (self_avatar UI, host
	// per-peer push, client connect push) don't collide on the same path.
	static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
	let tmp = std::env::temp_dir().join(format!(
		"pulsar-avatar-{}-{}.jpg",
		std::process::id(),
		N.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
	));

	if !crate::process::ffmpeg_available(app) {
		return None;
	}
	let ffmpeg = crate::process::ffmpeg_bin(app);
	for p in wallpaper_candidates() {
		// JPEG output (mjpeg) so a photographic wallpaper fits the wire budget; try
		// two quality steps (lower q number = higher quality in mjpeg's 2–31 scale).
		for q in ["6", "14"] {
			let mut cmd = std::process::Command::new(&ffmpeg);
			cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
				.arg(&p)
				.args([
					"-vf",
					&format!(
						"scale={AVATAR_EDGE}:{AVATAR_EDGE}:force_original_aspect_ratio=increase,crop={AVATAR_EDGE}:{AVATAR_EDGE}"
					),
					"-frames:v",
					"1",
					"-q:v",
					q,
				])
				.arg(&tmp);
			crate::process::no_window(&mut cmd);
			let ok = crate::replay::output_within(&mut cmd, std::time::Duration::from_secs(10)).is_ok_and(|o| o.status.success());
			if ok {
				if let Ok(jpg) = std::fs::read(&tmp) {
					if jpg.len() <= MAX_AVATAR_BYTES {
						let _ = std::fs::remove_file(&tmp);
						return Some(jpg);
					}
					// Oversize — try the next quality step; ffmpeg will overwrite
					// with -y, so no removal needed here.
				}
			}
		}
	}
	// No candidate produced a small-enough result; clean up any leftover scratch file.
	let _ = std::fs::remove_file(&tmp);
	None
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn wallpaper_via_ffmpeg(_app: &tauri::AppHandle) -> Option<Vec<u8>> {
	None
}

/// Minimal %XX decoding for file URIs — gsettings percent-encodes spaces and
/// non-ASCII (e.g. `duvar%20ka%C4%9F%C4%B1d%C4%B1.jpg`); a URL crate isn't
/// warranted for this one call site. Byte-wise so malformed input can't panic.
#[cfg(target_os = "linux")]
fn percent_decode(s: &str) -> String {
	fn hex(b: u8) -> Option<u8> {
		match b {
			b'0'..=b'9' => Some(b - b'0'),
			b'a'..=b'f' => Some(b - b'a' + 10),
			b'A'..=b'F' => Some(b - b'A' + 10),
			_ => None,
		}
	}
	let bytes = s.as_bytes();
	let mut out = Vec::with_capacity(bytes.len());
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b'%' && i + 2 < bytes.len() {
			if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
				out.push(hi << 4 | lo);
				i += 3;
				continue;
			}
		}
		out.push(bytes[i]);
		i += 1;
	}
	String::from_utf8_lossy(&out).into_owned()
}

/// Center-crop square + scale to [`AVATAR_EDGE`]² and encode WITHIN the wire budget:
/// PNG first (crisp for flat account icons); photographic wallpapers blow the budget
/// there, so degrade to JPEG at falling quality until it fits.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn encode_avatar(img: image::DynamicImage) -> Option<Vec<u8>> {
	// resize_to_fill = scale preserving aspect + center-crop the overflow, i.e.
	// exactly the square chip crop in one pass.
	let img = img.resize_to_fill(
		AVATAR_EDGE,
		AVATAR_EDGE,
		image::imageops::FilterType::Lanczos3,
	);
	let mut buf = std::io::Cursor::new(Vec::new());
	if img.write_to(&mut buf, image::ImageFormat::Png).is_ok()
		&& buf.get_ref().len() <= MAX_AVATAR_BYTES
	{
		return Some(buf.into_inner());
	}
	let rgb = img.to_rgb8();
	for q in [80u8, 60, 40] {
		let mut jbuf = Vec::new();
		let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jbuf, q);
		if rgb.write_with_encoder(enc).is_ok() && jbuf.len() <= MAX_AVATAR_BYTES {
			return Some(jbuf);
		}
	}
	None
}

/// The local user's avatar as a `data:image/png;base64,…` URL for the UI's "Sen"
/// chip; `None` when nothing resolves (or mode is `anonymous`) — the UI keeps its
/// textual fallback then. Async + spawn_blocking because resolving may decode a
/// full-size wallpaper (hundreds of ms), which must not block the main thread.
#[tauri::command]
pub(crate) async fn self_avatar(
	app: tauri::AppHandle,
	state: tauri::State<'_, AppState>,
) -> Result<Option<String>, String> {
	let mode = state.config.lock().unwrap().avatar_mode.clone();
	Ok(
		tokio::task::spawn_blocking(move || avatar_png(&app, &mode).map(|png| data_url(&png)))
			.await
			.unwrap_or(None),
	)
}

/// Settings preview: exactly the image peers receive for identity mode `mode` (the same
/// `avatar_png` the session push uses), so the picker can show it before/after saving.
/// `None` = nothing is sent (anonymous, or nothing resolves on this OS).
#[tauri::command]
pub(crate) async fn avatar_preview(app: tauri::AppHandle, mode: String) -> Option<String> {
	tokio::task::spawn_blocking(move || avatar_png(&app, &mode).map(|png| data_url(&png)))
		.await
		.unwrap_or(None)
}

/// The desktop wallpaper as a 16:9 JPEG `data:` URL (cover-cropped to 960×540), the art of
/// the built-in Desktop entry on the Games screen. `None` when it can't be read (or macOS).
#[tauri::command]
pub(crate) async fn desktop_wallpaper() -> Option<String> {
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	{
		tokio::task::spawn_blocking(|| {
			let img = wallpaper_image()?.resize_to_fill(960, 540, image::imageops::FilterType::Triangle);
			let mut out = std::io::Cursor::new(Vec::new());
			image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82)
				.encode_image(&img.to_rgb8())
				.ok()?;
			Some(data_url(&out.into_inner()))
		})
		.await
		.unwrap_or(None)
	}
	#[cfg(not(any(target_os = "linux", target_os = "windows")))]
	None
}

/// The OS user's display name (e.g. "Jane Doe") for the sidebar identity
/// chip — replaces the generic "Bu cihaz" label with who is actually here.
#[tauri::command]
pub(crate) fn device_user_name() -> String {
	pulsar_core::discovery::os_display_name()
}

/// The machine's hostname (empty if unknown). A saved display name equal to it is NOT
/// sent to peers (`util::announce_name` replaces it with the OS user's name), so the
/// Settings field must treat it as "no custom name" too.
#[tauri::command]
pub(crate) fn device_host_name() -> String {
	crate::util::machine_hostname().unwrap_or_default()
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
	/// WIC decodes (and downscales) the stock Windows wallpaper; the avatar pipeline fits it in
	/// the wire budget. Skipped when the file is missing.
	#[test]
	fn wic_decodes_the_stock_wallpaper() {
		let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
		let p = std::path::Path::new(&windir).join(r"Web\Wallpaper\Windows\img0.jpg");
		if !p.is_file() {
			eprintln!("SKIPPED: no {}", p.display());
			return;
		}
		let img = super::wic::decode(&p).expect("WIC decode");
		assert!(img.width().max(img.height()) <= 1024 && img.width() > 0);
		let out = super::encode_avatar(img).expect("encoded");
		assert!(out.len() <= super::MAX_AVATAR_BYTES);
	}

	#[test]
	fn wic_rejects_garbage() {
		let p = std::env::temp_dir().join(format!("pulsar-avatar-bad-{}.heic", std::process::id()));
		std::fs::write(&p, b"definitely not an image").unwrap();
		assert!(super::wic::decode(&p).is_none());
		let _ = std::fs::remove_file(&p);
	}
}
