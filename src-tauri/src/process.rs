//! Media/process layer: resolve an installed ffmpeg, detect encoders, map UI strings
//! to pipeline enums, and spawn host processes (ffmpeg capture, shell commands,
//! launched games) without flashing a console window. Extracted from `lib.rs`
//! (see PENDING-WORK #9).

use std::process::Child;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use tauri::{AppHandle, Manager};

use pulsar_core::pipeline::{self, CaptureMethod, HwEncoder, VCodec};

/// A host monitor with its capture geometry: `(name, x, y, w, h, primary)`. The
/// X/Y origin is in the virtual-desktop / X11 root space — what x11grab's
/// `-i :0.0+x,y` and gst `ximagesrc startx/starty` need to capture that monitor.
#[cfg(target_os = "linux")]
pub type LinuxDisplay = (String, i32, i32, u32, u32, bool);

/// Enumerate connected X11 outputs via `xrandr --query`, in xrandr order, returning
/// each monitor's name + geometry. Empty on Wayland / when xrandr is missing (the
/// caller then advertises no picker and captures the whole root as before).
#[cfg(target_os = "linux")]
pub fn linux_displays() -> Vec<LinuxDisplay> {
	if pulsar_core::capture::is_wayland() {
		// The XDG ScreenCast portal owns monitor choice via its own dialog; we don't
		// enumerate Wayland outputs here.
		return Vec::new();
	}
	// `--current`: the state X already knows. A plain query makes the server re-probe every
	// output and re-read the EDIDs, stalling X (its Present events with it) each time.
	let mut cmd = std::process::Command::new("xrandr");
	cmd.arg("--current");
	no_window(&mut cmd);
	let Ok(out) = cmd.output() else {
		return Vec::new();
	};
	let text = String::from_utf8_lossy(&out.stdout);
	let mut displays = Vec::new();
	for line in text.lines() {
		// Connected-output lines look like:
		//   HDMI-1 connected primary 1920x1080+0+0 (normal ...) 520mm x 290mm
		//   DP-2 connected 2560x1440+1920+0 (normal ...) ...
		if !line.contains(" connected") {
			continue;
		}
		let mut it = line.split_whitespace();
		let Some(name) = it.next() else { continue };
		let primary = line.contains(" primary ");
		// The geometry token is the first `WxH+X+Y`.
		let geom = line
			.split_whitespace()
			.find(|t| t.contains('x') && t.contains('+'));
		let Some(geom) = geom else { continue };
		// Parse WxH+X+Y.
		let parse = || -> Option<(u32, u32, i32, i32)> {
			let (wh, rest) = geom.split_once('+')?;
			let (w, h) = wh.split_once('x')?;
			let (x, y) = rest.split_once('+')?;
			Some((w.parse().ok()?, h.parse().ok()?, x.parse().ok()?, y.parse().ok()?))
		};
		if let Some((w, h, x, y)) = parse() {
			displays.push((name.to_string(), x, y, w, h, primary));
		}
	}
	// Primary first so it lands at idx 0 (the client's default), then the rest in
	// xrandr order. A stable order matters: the idx is what travels in display_idx.
	displays.sort_by_key(|d| !d.5);
	displays
}

/// Host monitors to advertise in `StreamCaps::displays`, primary at idx 0. Windows
/// uses the DXGI output list (same index the native capture takes); Linux/X11 uses
/// xrandr; macOS and Linux Wayland use `pulsar_core::displays` (macOS: the
/// `CGGetActiveDisplayList` order, main first = avfoundation's `Capture screen N` and the
/// index the native ScreenCaptureKit capture takes; Wayland: the output layout — the portal
/// dialog still decides what is captured, see `wayland_wants_repick`).
pub fn host_displays() -> Vec<pulsar_core::service::DisplayInfo> {
	use pulsar_core::service::DisplayInfo;
	#[cfg(windows)]
	{
		let raw = pulsar_capture::list_displays();
		// Which of them are in HDR mode now (same DXGI order); the HDR10 stream needs one.
		let hdr = pulsar_capture::displays_hdr();
		tracing::info!(count = raw.len(), ?raw, ?hdr, "host_displays (DXGI)");
		return raw
			.into_iter()
			.map(|(idx, name, width, height, primary)| DisplayInfo {
				hdr: hdr.get(idx as usize).copied().unwrap_or(false),
				// `name` is the DXGI `DeviceName` (the GDI `\\.\DISPLAYn` trimmed of the
				// `\\.\` prefix), so it doubles as the EnumDisplaySettings device name — and
				// the iteration order matches `display_idx`. Advertise this monitor's available
				// resolutions for the session menu + the screen-adaptation best-fit picker.
				modes: enum_display_modes(&name),
				refresh_hz: display_refresh_hz(&name),
				idx,
				name,
				width,
				height,
				primary,
			})
			.collect();
	}
	#[cfg(target_os = "linux")]
	if pulsar_core::capture::is_wayland() {
		return core_displays();
	}
	#[cfg(target_os = "linux")]
	{
		return linux_displays()
			.into_iter()
			.enumerate()
			.map(|(i, (name, _x, _y, w, h, primary))| DisplayInfo {
				idx: i as u32,
				name,
				width: w,
				height: h,
				primary,
				// X11 mode enumeration is not wired here; the client falls back to its fixed
				// resolution presets (and screen adaptation is Windows-only anyway).
				modes: Vec::new(),
				refresh_hz: if primary { crate::util::host_panel_hz().unwrap_or(0) } else { 0 },
				// No Linux host path captures HDR (x11grab / PipeWire are 8-bit).
				hdr: false,
			})
			.collect();
	}
	#[cfg(target_os = "macos")]
	{
		return core_displays();
	}
	#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
	{
		Vec::new()
	}
}

/// `pulsar_core::displays::list()` as wire `DisplayInfo`s (index = list position).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn core_displays() -> Vec<pulsar_core::service::DisplayInfo> {
	let list = pulsar_core::displays::list();
	tracing::debug!(count = list.len(), ?list, "host_displays (core)");
	list.into_iter()
		.enumerate()
		.map(|(i, m)| pulsar_core::service::DisplayInfo {
			idx: i as u32,
			name: display_label(&m.name, m.builtin, i, crate::i18n::t("display.builtin"), crate::i18n::t("display.numbered")),
			width: m.width,
			height: m.height,
			primary: m.primary,
			modes: m.modes,
			refresh_hz: m.refresh_hz,
			// No macOS / Wayland host path captures HDR yet (docs/agents/host-encode.md).
			hdr: false,
		})
		.collect()
}

/// The monitor's label in the picker: the platform's name, or — when it gave none — the
/// localized "built-in display" / "Display {n}" (`n` = 1-based list position).
#[cfg(any(target_os = "linux", target_os = "macos", test))]
pub(crate) fn display_label(name: &str, builtin: bool, idx: usize, builtin_label: &str, numbered: &str) -> String {
	let name = name.trim();
	if !name.is_empty() {
		name.to_string()
	} else if builtin {
		builtin_label.to_string()
	} else {
		numbered.replace("{n}", &(idx + 1).to_string())
	}
}

/// The ffmpeg avfoundation video input for host monitor `idx` (the `CGGetActiveDisplayList`
/// index `host_displays` advertised): `Capture screen N` — ffmpeg numbers its screen devices
/// in that same list order and accepts the device by this name, independent of how many
/// cameras precede the screens in its device list. Clamped to the screens present.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn avfoundation_screen(idx: u32, screens: usize) -> String {
	let i = if screens == 0 { 0 } else { idx.min(screens as u32 - 1) };
	format!("Capture screen {i}")
}

/// Wayland, per session (it lives next to that session's portal restore token): the client's
/// requested monitor the portal picker was last shown for, and the monitor that pick actually
/// streams (`pulsar_core::displays::list` index from the portal's stream geometry; `None` =
/// unknown — a window cast or no geometry).
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WaylandPick {
	pub(crate) requested: Option<u32>,
	pub(crate) picked: Option<u32>,
}

/// Wayland: should this (re-)stream re-open the portal picker instead of restoring the last
/// choice? The portal can't be told which monitor to share — its restore token silently
/// brings back the previous pick. The picker opens again only for a NEW monitor request: one
/// that differs from the request the person at the host last answered AND from the monitor
/// that answer streams. Re-streams of the same request (reconnects, codec / resolution / ABR
/// restarts) keep restoring silently even when the host person chose another monitor.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn wayland_wants_repick(requested: u32, last: WaylandPick, monitors: usize) -> bool {
	monitors > 1
		&& last.requested.is_some_and(|r| r != requested)
		&& last.picked.is_some_and(|p| p != requested)
}

/// Wayland: the client asks for the monitor that streams, so it followed the pick
/// (`DataMsg::StreamedDisplay`): from here on, asking for another one is a new request, also for
/// the one it first asked for. Not before: its requests on the way still name the old monitor.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn wayland_followed(requested: u32, pick: &mut WaylandPick) -> bool {
	let followed = pick.picked == Some(requested);
	if followed {
		pick.requested = pick.picked;
	}
	followed
}

/// Current refresh rate (Hz) of the GDI display `dev_name` ("DISPLAY1"); 0 = unknown.
#[cfg(windows)]
fn display_refresh_hz(dev_name: &str) -> u32 {
	use windows_sys::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
	let wide: Vec<u16> = format!(r"\\.\{dev_name}").encode_utf16().chain(std::iter::once(0u16)).collect();
	unsafe {
		let mut dm: DEVMODEW = std::mem::zeroed();
		dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
		if EnumDisplaySettingsW(wide.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm) != 0 && dm.dmDisplayFrequency > 1 {
			return dm.dmDisplayFrequency;
		}
	}
	0
}

/// Enumerate a monitor's available resolutions via `EnumDisplaySettingsW` on its GDI device
/// name, returning distinct `(width, height)` pairs, largest-area first, capped to a sane count.
///
/// `dev_name` is the trimmed DXGI/GDI name (`DISPLAY1`); we re-prepend `\\.\` to form the full
/// `\\.\DISPLAYn` the API wants (same convention as `util::display_rotation_detect`). Only modes
/// at the monitor's CURRENT color depth are kept (so the same physical resolution doesn't appear
/// once per bit-depth), then deduped on `(w, h)` and sorted by descending area. The cap (24)
/// keeps the advertised list — which travels in `StreamCaps::displays[..].modes` — small on the
/// wire; a 4K panel typically exposes well under that anyway. Empty on any failure (the client
/// then shows only its fixed presets and screen adaptation simply has no candidates to pick).
#[cfg(windows)]
fn enum_display_modes(dev_name: &str) -> Vec<(u32, u32)> {
	use windows_sys::Win32::Graphics::Gdi::{
		EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS,
	};
	let wide: Vec<u16> = format!(r"\\.\{dev_name}")
		.encode_utf16()
		.chain(std::iter::once(0u16))
		.collect();
	let mut modes: Vec<(u32, u32)> = Vec::new();
	unsafe {
		// Current color depth: only enumerate modes matching it, so a single resolution isn't
		// listed once per supported bit depth (8/16/32-bit). Fall back to 0 (= "any") if the
		// current-settings query fails, which keeps the loop inclusive rather than empty.
		let cur_bpp = {
			let mut dm: DEVMODEW = std::mem::zeroed();
			dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
			if EnumDisplaySettingsW(wide.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm) != 0 {
				dm.dmBitsPerPel
			} else {
				0
			}
		};
		let mut i = 0u32;
		loop {
			let mut dm: DEVMODEW = std::mem::zeroed();
			dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
			if EnumDisplaySettingsW(wide.as_ptr(), i, &mut dm) == 0 {
				break; // exhausted the driver's mode list
			}
			i += 1;
			if cur_bpp != 0 && dm.dmBitsPerPel != cur_bpp {
				continue;
			}
			let wh = (dm.dmPelsWidth, dm.dmPelsHeight);
			if wh.0 == 0 || wh.1 == 0 {
				continue;
			}
			if !modes.contains(&wh) {
				modes.push(wh);
			}
		}
	}
	// Largest area first (the UI shows the biggest resolutions on top, and the adaptation
	// best-fit's native-area bias assumes the list reflects real geometry, not driver order).
	modes.sort_by(|a, b| (b.0 as u64 * b.1 as u64).cmp(&(a.0 as u64 * a.1 as u64)));
	modes.truncate(24);
	modes
}

pub fn capture_from_str(s: &str) -> CaptureMethod {
	match CaptureMethod::from_wire(s) {
		// "kmsgrab" is intentionally NOT accepted here: it produces DRM_PRIME
		// hwframes and the encode_command pipeline has no hwdownload/hwmap stage
		// to bring those frames into a usable pixel format.  Every encoder would
		// receive an incompatible hwframe and the stream would be dead.  Fall
		// through to default_for_os() (x11grab on Linux) until a real
		// encoder-aware KMS filter chain exists.
		Some(CaptureMethod::Kmsgrab) | None => CaptureMethod::default_for_os(),
		Some(m) => m,
	}
}

/// The encoder of a settings / wire id (`HwEncoder::from_wire`, which still takes the legacy
/// "quicksync" and "mf" ids of persisted configs); anything else is Auto.
pub fn encoder_from_str(s: &str) -> HwEncoder {
	HwEncoder::from_wire(s).unwrap_or(HwEncoder::Auto)
}

/// The codec of an exact wire id (`VCodec::from_wire`); anything else is H.264.
pub fn codec_from_str(s: &str) -> VCodec {
	VCodec::from_wire(s).unwrap_or(VCodec::H264)
}

/// Probe whether the fully zero-copy ddagrab→CUDA→NVENC path works on THIS box —
/// it only does when the display adapter IS the NVIDIA GPU. On a hybrid box (iGPU
/// display + dGPU encode) `hwmap=derive_device=cuda` fails, and we must use the
/// GPU-scale-with-CPU-bounce path instead. Runs ffmpeg for one frame to null.
pub fn probe_ddagrab_zerocopy(ffmpeg: &str) -> bool {
	let mut cmd = std::process::Command::new(ffmpeg);
	cmd.args([
		"-hide_banner",
		"-loglevel",
		"error",
		"-filter_complex",
		"ddagrab=output_idx=0:framerate=30,hwmap=derive_device=cuda,scale_cuda=64:64:format=nv12",
		"-frames:v",
		"1",
		"-f",
		"null",
		"-",
	]);
	no_window(&mut cmd);
	cmd.stdout(std::process::Stdio::null());
	cmd.stderr(std::process::Stdio::null());
	probe_ok(cmd)
}

/// The ffmpeg CLI as the hardware report names it: Pulsar brings none, so it is the user's own.
const FFMPEG_BACKEND: &str = "installed ffmpeg";

/// Why the hardware report has no result for a Media Foundation AV1 encoder that is off.
const MF_AV1_NOT_TESTED: &str = "Pulsar does not use it, and testing it can crash some PCs";

/// Run a one-frame probe command, treating "still running after 15s" as a failure:
/// a probe ffmpeg that crashed into a (suppressed) WER report or wedged a broken
/// driver would otherwise block startup caps probing forever.
fn probe_ok(cmd: std::process::Command) -> bool {
	probe_run(cmd, Some(std::time::Duration::from_secs(15))).is_ok()
}

/// [`probe_ok`] with the reason of a failure, for the hardware report: the first line the
/// probe wrote to stderr (when `cmd` pipes it), else how it ended. `limit: None` = wait as long
/// as the probe runs.
fn probe_run(mut cmd: std::process::Command, limit: Option<std::time::Duration>) -> Result<(), String> {
	let mut child = cmd.spawn().map_err(|e| format!("did not start: {}", e.kind()))?;
	// Read on its own thread, so a talkative probe never blocks on a full pipe. Never joined: a
	// child stuck in a driver (or a helper it left behind) can hold the pipe open.
	let (tx, rx) = std::sync::mpsc::channel();
	if let Some(mut pipe) = child.stderr.take() {
		std::thread::spawn(move || {
			let mut text = Vec::new();
			let _ = std::io::Read::read_to_end(&mut pipe, &mut text);
			let _ = tx.send(String::from_utf8_lossy(&text).into_owned());
		});
	}
	// Assign the probe child to the Windows Job Object so it dies with Pulsar on
	// abnormal exit (crash / taskkill), honouring job.rs's "assign every spawned
	// child" invariant.  spawn_tracked / spawn_encode_with_fallback already do this;
	// probes previously did not, leaving an orphaned ffmpeg.exe on abnormal exit.
	#[cfg(windows)]
	crate::job::assign(&child);
	let started = std::time::Instant::now();
	loop {
		match child.try_wait() {
			Ok(Some(st)) if st.success() => return Ok(()),
			Ok(Some(st)) => {
				let text = rx.recv_timeout(std::time::Duration::from_millis(500)).unwrap_or_default();
				return Err(crate::hw_report::journal::why(&text).unwrap_or_else(|| format!("ended with {st}")));
			}
			Ok(None) => {
				if let Some(limit) = limit.filter(|l| started.elapsed() >= *l) {
					let _ = child.kill();
					// Reap it elsewhere: a probe stuck in a driver can't die until the call
					// returns, and waiting here would hold the whole caps probe again.
					std::thread::spawn(move || {
						let _ = child.wait();
					});
					return Err(format!("no answer within {} s (GPU driver busy?)", limit.as_secs()));
				}
				std::thread::sleep(std::time::Duration::from_millis(50));
			}
			Err(e) => return Err(format!("could not be watched: {}", e.kind())),
		}
	}
}

/// Raw `ffmpeg -encoders` stdout of `ffmpeg`, memoised per binary (the list cannot change while
/// Pulsar runs). Empty when no ffmpeg CLI runs here — Pulsar no longer bundles one, so every
/// ffmpeg probe below then has nothing to probe and only the native encoders remain.
pub fn ffmpeg_encoders_text(ffmpeg: &str) -> String {
	use std::collections::HashMap;
	use std::sync::OnceLock;
	static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
	let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
	if let Some(t) = cache.lock().unwrap().get(ffmpeg) {
		return t.clone();
	}
	let mut probe = std::process::Command::new(ffmpeg);
	probe.args(["-hide_banner", "-encoders"]);
	probe.stdin(std::process::Stdio::null());
	probe.stderr(std::process::Stdio::null());
	no_window(&mut probe);
	let text = match probe.output() {
		Ok(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
		Err(_) => String::new(),
	};
	cache.lock().unwrap().insert(ffmpeg.to_string(), text.clone());
	text
}

/// Whether the ffmpeg CLI `ffmpeg` runs here (it answered `-encoders`). Memoised with the
/// listing; every ffmpeg spawn of the host asks this (or [`ffmpeg_available`]) first.
pub fn ffmpeg_runs(ffmpeg: &str) -> bool {
	!ffmpeg.is_empty() && !ffmpeg_encoders_text(ffmpeg).is_empty()
}

/// The encoder listing every stream-time decision reads (`pipeline::detect` /
/// `HwEncoder::available_codecs` / `pipeline::resolve_codec`): the ffmpeg CLI's own
/// `-encoders` output (when there is one), plus one line per (family, codec) a NATIVE
/// in-process encoder serves here — Windows NVENC SDK / Media Foundation, macOS VideoToolbox
/// ([`native_listing`]). So a host with no ffmpeg still resolves `nvenc` / `amf` / `qsv` /
/// `mediafoundation` / `videotoolbox` / `software` and takes its native path. Whether a listed
/// pair really works stays [`validated_codecs`]'s call; what the ffmpeg CLI itself can be asked
/// to run is [`ffmpeg_encoders_text`].
pub fn encoders_text(ffmpeg: &str) -> String {
	#[allow(unused_mut)]
	let mut text = ffmpeg_encoders_text(ffmpeg);
	#[cfg(any(windows, target_os = "macos"))]
	text.push_str(&native_listing(&native_families_listed()));
	text
}

/// The hardware encoder families named in [`encoders_text`] (ffmpeg CLI + native).
pub fn detect_encoders(ffmpeg: &str) -> Vec<HwEncoder> {
	pipeline::detect(&encoders_text(ffmpeg))
}

/// `pipeline::detect`'s family order (the caps list keeps it).
const FAMILY_ORDER: [HwEncoder; 9] = [
	HwEncoder::Nvenc,
	HwEncoder::Amf,
	HwEncoder::Vaapi,
	HwEncoder::Qsv,
	HwEncoder::Vulkan,
	HwEncoder::VideoToolbox,
	HwEncoder::MediaFoundation,
	HwEncoder::Rkmpp,
	HwEncoder::Software,
];

/// Families a native in-process encoder can serve on this OS (probed by [`native_codecs`]).
#[cfg(windows)]
const NATIVE_FAMILIES: &[HwEncoder] =
	&[HwEncoder::Nvenc, HwEncoder::Amf, HwEncoder::Qsv, HwEncoder::MediaFoundation, HwEncoder::Software];
#[cfg(target_os = "macos")]
const NATIVE_FAMILIES: &[HwEncoder] = &[HwEncoder::VideoToolbox, HwEncoder::Software];
#[cfg(not(any(windows, target_os = "macos")))]
const NATIVE_FAMILIES: &[HwEncoder] = &[];

/// Synthetic `ffmpeg -encoders`-style lines naming the ffmpeg encoder of every (family, codec)
/// pair in `families`, so `pipeline::detect` / `available_codecs` see the native encoders
/// exactly as they see ffmpeg's.
#[cfg(any(windows, target_os = "macos", test))]
fn native_listing(families: &[(HwEncoder, Vec<VCodec>)]) -> String {
	let mut s = String::new();
	for (e, codecs) in families {
		for &c in codecs {
			if let Some(name) = e.ffmpeg_name(c) {
				s.push_str(&format!(" V....D {name:<20} Pulsar native encoder\n"));
			}
		}
	}
	s
}

/// The native (family, codecs) pairs for the listing — never blocking: NVENC from its last
/// answer ([`nvenc_codecs_to_advertise`]), so a stream start never waits on the NVIDIA driver
/// here ([`validated_codecs`] has the deadline-bounded check).
#[cfg(any(windows, target_os = "macos"))]
fn native_families_listed() -> Vec<(HwEncoder, Vec<VCodec>)> {
	NATIVE_FAMILIES
		.iter()
		.map(|&e| {
			#[cfg(windows)]
			if e == HwEncoder::Nvenc {
				let c = if native_capture_on() { nvenc_codecs_to_advertise().iter().map(|&c| vcodec_of(c)).collect() } else { Vec::new() };
				return (e, c);
			}
			(e, native_codecs(e).unwrap_or_default())
		})
		.filter(|(_, c)| !c.is_empty())
		.collect()
}

/// `pulsar_capture::Codec` → the pipeline codec.
pub fn vcodec_of(c: pulsar_capture::Codec) -> VCodec {
	match c {
		pulsar_capture::Codec::H264 => VCodec::H264,
		pulsar_capture::Codec::H265 => VCodec::H265,
		pulsar_capture::Codec::Av1 => VCodec::Av1,
	}
}

/// The native capture + encode paths may run (`PULSAR_FFMPEG_CAPTURE` turns them all off).
#[cfg(any(windows, target_os = "macos"))]
pub fn native_capture_on() -> bool {
	std::env::var_os("PULSAR_FFMPEG_CAPTURE").is_none()
}

/// PCI vendor id of AMD GPUs (AMF family).
#[cfg(any(windows, test))]
const VENDOR_AMD: u32 = 0x1002;
/// PCI vendor id of Intel GPUs (the only ones Quick Sync runs on).
#[cfg(any(windows, test))]
const VENDOR_INTEL: u32 = 0x8086;

/// The codecs a Media Foundation family streams natively, from the per-vendor MFT probe
/// (`pulsar_capture::mf_vendor_codecs`): `amf` = the AMD GPU's MFT, `qsv` = the Intel GPU's,
/// `mediafoundation` = any non-NVIDIA GPU's (the native path drives the capture GPU's MFT,
/// whatever its vendor — a Qualcomm / ARM host is only this one). The native path is the same
/// for all three (`host/handlers.rs` `native_mf_wanted`). Which vendors get AV1 is the probe's
/// policy (`pulsar_capture` `mf_probe.rs`: AMD / Intel, Qualcomm only with `PULSAR_MF_AV1=1`).
/// H.264 → HEVC → AV1 order.
#[cfg(any(windows, test))]
fn mf_family_codecs(encoder: HwEncoder, vendors: &[(u32, Vec<pulsar_capture::Codec>)]) -> Vec<VCodec> {
	let wanted = |ven: u32| match encoder {
		HwEncoder::Amf => ven == VENDOR_AMD,
		HwEncoder::Qsv => ven == VENDOR_INTEL,
		HwEncoder::MediaFoundation => true,
		_ => false,
	};
	[VCodec::H264, VCodec::H265, VCodec::Av1]
		.into_iter()
		.filter(|&c| vendors.iter().any(|(ven, cs)| wanted(*ven) && cs.iter().any(|&x| vcodec_of(x) == c)))
		.collect()
}

/// The Media Foundation probe for the hardware report: family, backend, codec, outcome. A GPU's
/// encoder serves its vendor's family and `mediafoundation`, so it is under both. `gpus` = every GPU
/// but the NVIDIA ones (`pulsar_capture::mf_probe_results`); `None` = the probe could not run.
#[cfg(any(windows, test))]
fn mf_report_lines(
	gpus: Option<&[(u32, Vec<(pulsar_capture::Codec, pulsar_capture::MfProbe)>)]>,
) -> Vec<(&'static str, String, VCodec, crate::hw_report::Outcome)> {
	use crate::hw_report::Outcome;
	use pulsar_capture::MfProbe;
	const FAMILIES: [(HwEncoder, u32, &str); 2] =
		[(HwEncoder::Amf, VENDOR_AMD, "no AMD GPU"), (HwEncoder::Qsv, VENDOR_INTEL, "no Intel GPU")];
	let mf = encoder_wire_id(HwEncoder::MediaFoundation);
	let all = |family, backend: &str, outcome: Outcome| {
		[VCodec::H264, VCodec::H265, VCodec::Av1].map(|c| (family, backend.to_string(), c, outcome.clone()))
	};
	let Some(gpus) = gpus else {
		return all(mf, "native", Outcome::Failed("Media Foundation did not start".into())).into();
	};
	let mut out = Vec::new();
	for (i, (vendor, codecs)) in gpus.iter().enumerate() {
		let name = match *vendor {
			VENDOR_AMD => "AMD",
			VENDOR_INTEL => "Intel",
			0x4D4F_4351 => "Qualcomm",
			_ => "other",
		};
		// Two cards of one vendor are two lines.
		let nth = gpus[..i].iter().filter(|(v, _)| v == vendor).count() + 1;
		let backend = if nth == 1 { format!("native, {name} GPU") } else { format!("native, {name} GPU {nth}") };
		let own = FAMILIES.iter().find(|f| f.1 == *vendor).map(|f| encoder_wire_id(f.0));
		for family in own.into_iter().chain([mf]) {
			out.extend(codecs.iter().map(|(c, res)| {
				let outcome = match res {
					MfProbe::Ok => Outcome::Ok,
					MfProbe::NoEncoder => Outcome::Failed("the GPU driver offers no encoder".into()),
					MfProbe::Refused(why) => Outcome::Failed(why.clone()),
					MfProbe::Off => Outcome::Skipped(MF_AV1_NOT_TESTED.into()),
				};
				(family, backend.clone(), vcodec_of(*c), outcome)
			}));
		}
	}
	for (e, vendor, why) in FAMILIES {
		if !gpus.iter().any(|g| g.0 == vendor) {
			out.extend(all(encoder_wire_id(e), "native", Outcome::Skipped(why.into())));
		}
	}
	if gpus.is_empty() {
		out.extend(all(mf, "native", Outcome::Skipped("no GPU for it (NVENC serves NVIDIA)".into())));
	}
	out
}

/// The codecs a NATIVE in-process encoder of `encoder`'s family streams on this host, or `None`
/// when no native path serves that family here (Linux, a family with no native encoder, or a
/// knob that turns the native path off: `PULSAR_FFMPEG_CAPTURE`, `PULSAR_NATIVE_MF=0`).
///
/// - Windows NVENC: the NVENC SDK's own codec list (a child process with a deadline,
///   [`nvenc_codecs_isolated`]).
/// - Windows AMF / QSV / Media Foundation: the per-vendor MFT probe ([`mf_family_codecs`]).
/// - Windows software: Microsoft's software H.264 MFT (`pulsar_capture::mf_software_h264`).
/// - macOS VideoToolbox: a real `VTCompressionSession` per codec (`pulsar_capture::vt_codecs`).
///   Software is the same path there: VideoToolbox falls back to its own software encoder.
#[cfg(windows)]
pub fn native_codecs(encoder: HwEncoder) -> Option<Vec<VCodec>> {
	if !native_capture_on() {
		return None;
	}
	match encoder {
		HwEncoder::Nvenc => Some(nvenc_codecs_isolated().iter().map(|&c| vcodec_of(c)).collect()),
		HwEncoder::Amf | HwEncoder::Qsv | HwEncoder::MediaFoundation => {
			if std::env::var("PULSAR_NATIVE_MF").is_ok_and(|v| v == "0") {
				return None;
			}
			let codecs = mf_family_codecs(encoder, pulsar_capture::mf_vendor_codecs());
			static NOTED: std::sync::Once = std::sync::Once::new();
			NOTED.call_once(|| {
				for (family, backend, codec, outcome) in mf_report_lines(pulsar_capture::mf_probe_results()) {
					crate::hw_report::journal::note(family, &backend, codec.wire_id(), outcome);
				}
			});
			Some(codecs)
		}
		HwEncoder::Software => pulsar_capture::mf_software_h264().then(|| vec![VCodec::H264]),
		_ => None,
	}
}

/// macOS: see the Windows doc above.
#[cfg(target_os = "macos")]
pub fn native_codecs(encoder: HwEncoder) -> Option<Vec<VCodec>> {
	if !native_capture_on() || !matches!(encoder, HwEncoder::VideoToolbox | HwEncoder::Software) {
		return None;
	}
	let codecs: Vec<VCodec> = pulsar_capture::vt_codecs().iter().map(|&c| vcodec_of(c)).collect();
	static NOTED: std::sync::Once = std::sync::Once::new();
	NOTED.call_once(|| {
		for c in [VCodec::H264, VCodec::H265] {
			let res = if codecs.contains(&c) { Ok(()) } else { Err("VideoToolbox opened no session for it".to_string()) };
			crate::hw_report::journal::note_result(encoder_wire_id(HwEncoder::VideoToolbox), "native", c.wire_id(), &res);
		}
	});
	Some(codecs)
}

/// Linux: no native encoder family here (the X11 / Wayland hosts have their own paths).
#[cfg(not(any(windows, target_os = "macos")))]
pub fn native_codecs(_encoder: HwEncoder) -> Option<Vec<VCodec>> {
	None
}

/// Whether a native in-process encoder (not the ffmpeg CLI) streams `encoder`'s family here —
/// the caps' `backend: "native"` label. Never blocks: NVENC by its last answer.
pub fn native_serves(encoder: HwEncoder) -> bool {
	#[cfg(windows)]
	if encoder == HwEncoder::Nvenc {
		return native_capture_on() && !nvenc_codecs_to_advertise().is_empty();
	}
	native_codecs(encoder).is_some_and(|c| !c.is_empty())
}

/// UI/wire id for an encoder backend (the `StreamCaps.encoders` / settings vocabulary).
pub fn encoder_wire_id(e: HwEncoder) -> &'static str {
	e.wire_id()
}

/// Encoder backends that ACTUALLY work on this machine, preference-ordered. Every candidate must
/// have at least one codec that passes `validated_codecs` — a native probe (Windows NVENC SDK /
/// Media Foundation MFTs, macOS VideoToolbox) or, for what no native path serves, the cached
/// one-frame ffmpeg probe (a generic ffmpeg build LISTS h264_nvenc on a GPU-less SBC). Software
/// ends the list where it can run ([`software_codecs`]). This is the ONE source of
/// "which families work here": the startup caps, the host's QueryStreamCaps reply and the
/// stream-time degrade all read it, so a dead family can never be advertised to a client and
/// then die at spawn.
pub fn validated_encoders(ffmpeg: &str, vaapi_device: &str) -> Vec<HwEncoder> {
	let mut candidates = detect_encoders(ffmpeg);
	// The native families are probed even when nothing lists them yet (NVENC's first answer).
	for &e in NATIVE_FAMILIES {
		if !candidates.contains(&e) {
			candidates.push(e);
		}
	}
	candidates.sort_by_key(|e| FAMILY_ORDER.iter().position(|x| x == e).unwrap_or(usize::MAX));
	let mut out: Vec<HwEncoder> = candidates
		.into_iter()
		.filter(|&e| e != HwEncoder::Software)
		.filter(|&e| {
			// Each step timed in the log, so a probe that hangs shows WHERE.
			let t0 = std::time::Instant::now();
			tracing::debug!(encoder = encoder_wire_id(e), "encoder probe started");
			let ok = !validated_codecs(ffmpeg, e, vaapi_device).is_empty();
			let ms = t0.elapsed().as_millis() as u64;
			if ms > 2000 {
				tracing::warn!(encoder = encoder_wire_id(e), ms, ok, "encoder probe slow");
			} else {
				tracing::debug!(encoder = encoder_wire_id(e), ms, ok, "encoder probe done");
			}
			ok
		})
		.collect();
	if !software_codecs(ffmpeg).is_empty() {
		out.push(HwEncoder::Software);
	}
	out
}

/// The codecs this host encodes on the CPU, empty when it cannot: the native software encoder
/// ([`native_codecs`]: Microsoft's H.264 MFT, VideoToolbox's own fallback), GStreamer's x264enc
/// on Linux (or the in-process libav engine of a `libav` build), and whatever software encoders
/// an installed ffmpeg CLI lists (libx264 / libx265 / SVT-AV1 need no probe).
pub fn software_codecs(ffmpeg: &str) -> Vec<VCodec> {
	let mut have = native_codecs(HwEncoder::Software).unwrap_or_default();
	have.extend(HwEncoder::Software.available_codecs(&ffmpeg_encoders_text(ffmpeg)));
	#[cfg(target_os = "linux")]
	{
		if gst_available() && gst_probe(pipeline::gst::GstEncoder::X264, VCodec::H264).is_some() {
			have.push(VCodec::H264);
		}
		if cfg!(feature = "libav") {
			have.extend(HwEncoder::Software.all_codecs());
		}
	}
	HwEncoder::Software.all_codecs().iter().copied().filter(|c| have.contains(c)).collect()
}

/// The family to encode `want` with: `encoder` when it can, else the best other family here that
/// can (`skip` left out). The client's decoder is set up for `want` before the stream starts and
/// cannot follow another codec, so its codec outranks its encoder pick. `encoder` again when
/// nothing here encodes it.
#[cfg(any(windows, target_os = "macos"))]
pub fn encoder_for_codec(ffmpeg: &str, encoder: HwEncoder, want: VCodec, vaapi_device: &str, skip: &[HwEncoder]) -> HwEncoder {
	let can = |e: HwEncoder| validated_codecs(ffmpeg, e, vaapi_device).contains(&want);
	if can(encoder) {
		return encoder;
	}
	validated_encoders(ffmpeg, vaapi_device).into_iter().find(|&e| !skip.contains(&e) && can(e)).unwrap_or(encoder)
}

/// `PULSAR_MF_AV1=1`: the Media Foundation AV1 encoder counts like any other. Otherwise the one
/// of an AMD / Intel GPU, which never ran on that hardware, only carries AV1 picked by name.
#[cfg(windows)]
fn mf_av1_opted_in() -> bool {
	std::env::var("PULSAR_MF_AV1").is_ok_and(|v| v == "1")
}

/// Whether an AV1 stream on this AMD / Intel family goes to an installed ffmpeg (a working
/// `av1_amf` / `av1_qsv`) ahead of the Media Foundation encoder.
#[cfg(windows)]
pub fn av1_prefers_ffmpeg(ffmpeg: &str, encoder: HwEncoder) -> bool {
	!mf_av1_opted_in()
		&& matches!(encoder, HwEncoder::Amf | HwEncoder::Qsv)
		&& ffmpeg_codecs(ffmpeg, encoder, "", |c| c == VCodec::Av1).contains(&VCodec::Av1)
}

/// Whether `encoder`'s AV1 may be listed for a client's automatic codec pick, which takes AV1
/// first: any but the untested Media Foundation one.
#[cfg(windows)]
pub fn av1_auto_ok(ffmpeg: &str, encoder: HwEncoder) -> bool {
	match encoder {
		HwEncoder::Amf | HwEncoder::Qsv | HwEncoder::MediaFoundation => {
			mf_av1_opted_in() || av1_prefers_ffmpeg(ffmpeg, encoder)
		}
		_ => true,
	}
}

/// GStreamer encode support (Linux): which gst encoder families ACTUALLY work here,
/// each validated by launching a one-frame `videotestsrc → fragment → fakesink`
/// pipeline (the gst analog of `probe_encoder_codec`). A codec gets in when one of the family's
/// elements (`GstEncoder::elements`: Intel low-power first, NVENC by GStreamer version, …)
/// exists, is new enough and encodes; [`gst_fragment`] then streams with that element. Cached
/// per (family, codec) for the process lifetime. Empty when gst-launch isn't installed.
///
/// Inside an AppImage the bundled gst is probed first (the pipeline runs on it in-process); a
/// pair that fails there is retried on the SYSTEM gst, and if that works the stream runs under
/// the system `gst-launch-1.0` ([`gst_on_system`]). That's how an AppImage reaches `vah264enc`
/// (gst ≥1.22 only) or a NVENC plugin new enough for the installed driver (the bundled 1.20
/// `nvh264enc` fails on 5xx+ drivers). AV1 only counts in-process: the app packetizes it.
///
/// Families sharing a wire id (`Va`/`Vaapi`) appear once: see [`gst_twin_wins`].
#[cfg(target_os = "linux")]
pub fn validated_gst_encoders() -> Vec<GstFamily> {
	use pipeline::gst::GstEncoder;
	if !gst_available() {
		return Vec::new();
	}
	let mut out: Vec<(GstEncoder, Vec<(VCodec, GstStack)>)> = Vec::new();
	for enc in GstEncoder::PRIORITY {
		let twin = out.iter().position(|(e, _)| e.wire_id() == enc.wire_id());
		if twin.is_some_and(|i| [VCodec::H264, VCodec::H265].iter().all(|c| out[i].1.contains(&(*c, GstStack::Default)))) {
			continue;
		}
		let codecs: Vec<_> = enc
			.all_codecs()
			.iter()
			.filter_map(|&codec| gst_probe(enc, codec).map(|(_, stack)| (codec, stack)))
			.collect();
		match twin {
			Some(i) if gst_twin_wins(&out[i].1, &codecs) => out[i] = (enc, codecs),
			None if !codecs.is_empty() => out.push((enc, codecs)),
			_ => {}
		}
	}
	out.into_iter().map(|(e, c)| (e, c.into_iter().map(|(c, _)| c).collect())).collect()
}

/// A gst encoder family and the codecs it (or, for NVIDIA, the NVENC SDK) encodes here.
#[cfg(target_os = "linux")]
pub type GstFamily = (pipeline::gst::GstEncoder, Vec<VCodec>);

/// Whether a family later in the priority order replaces the one before it with the same wire
/// id: it runs a codec in-process that the first one lacks or only has on the system's GStreamer
/// (in an AppImage: a child that takes no live bitrate or keyframe request). The later one has to
/// cover every codec of the first except AV1, which no automatic pick uses.
#[cfg(target_os = "linux")]
fn gst_twin_wins(first: &[(VCodec, GstStack)], later: &[(VCodec, GstStack)]) -> bool {
	let covers = first.iter().all(|(c, _)| *c == VCodec::Av1 || later.contains(&(*c, GstStack::Default)));
	covers && later.iter().any(|l| l.1 == GstStack::Default && !first.contains(l))
}

/// Families whose AV1 encoder failed to start a stream in this process: AV1 is no longer offered
/// from them ([`linux_encoders`]), so the client's next pick is a codec that works.
#[cfg(target_os = "linux")]
static AV1_OFF: std::sync::Mutex<Vec<pipeline::gst::GstEncoder>> = std::sync::Mutex::new(Vec::new());

#[cfg(target_os = "linux")]
pub fn av1_failed(enc: pipeline::gst::GstEncoder) {
	let mut off = AV1_OFF.lock().unwrap();
	if !off.contains(&enc) {
		off.push(enc);
	}
}

/// Everything a Linux host streams with, best first: the validated gst families plus what the
/// NVENC SDK encodes (`sdk`, listed under the NVIDIA family; it also covers a driver the gst
/// plugin cannot open). `nvidia_first`: that family leads the list when the SDK runs (it heals a
/// loss without a keyframe); see `host::linux_encoders` for when.
#[cfg(target_os = "linux")]
pub fn linux_encoders(gst: Vec<GstFamily>, sdk: &[VCodec], nvidia_first: bool) -> Vec<GstFamily> {
	let off = AV1_OFF.lock().unwrap().clone();
	merge_nvenc_sdk(gst, sdk, nvidia_first, &off)
}

#[cfg(target_os = "linux")]
fn merge_nvenc_sdk(
	mut list: Vec<GstFamily>,
	sdk: &[VCodec],
	nvidia_first: bool,
	av1_off: &[pipeline::gst::GstEncoder],
) -> Vec<GstFamily> {
	use pipeline::gst::GstEncoder;
	if !sdk.is_empty() {
		let (at, had) = match list.iter().position(|(e, _)| *e == GstEncoder::Nv) {
			Some(i) => (i, list.remove(i).1),
			None => (list.iter().position(|(e, _)| *e == GstEncoder::X264).unwrap_or(list.len()), Vec::new()),
		};
		let codecs = GstEncoder::Nv.all_codecs().iter().copied().filter(|c| sdk.contains(c) || had.contains(c)).collect();
		list.insert(if nvidia_first { 0 } else { at }, (GstEncoder::Nv, codecs));
	}
	for (e, codecs) in &mut list {
		codecs.retain(|c| *c != VCodec::Av1 || !av1_off.contains(e));
	}
	list.retain(|(_, codecs)| !codecs.is_empty());
	list
}

/// Whether an X11 stream in the negotiated codec `want` goes to the in-process path (`pick` from
/// [`pick_gst`]) rather than to an installed ffmpeg, whose hardware encoder for this request has
/// the codecs `ff_hw` says (none: no ffmpeg, only CPU encoding, or the user asked for software).
/// x264 never beats hardware, and a pick in another codec than the client decodes loses to one
/// that has it.
#[cfg(target_os = "linux")]
pub fn x11_takes_gst(pick: (pipeline::gst::GstEncoder, VCodec), want: VCodec, ff_hw: impl Fn(VCodec) -> bool) -> bool {
	let (enc, codec) = pick;
	if codec != want && ff_hw(want) {
		return false;
	}
	!(enc == pipeline::gst::GstEncoder::X264 && ff_hw(codec))
}

/// Whether a validated (family, codec) only works on the SYSTEM gst (see
/// [`validated_gst_encoders`]) — the capture must then run as a system child.
#[cfg(target_os = "linux")]
pub fn gst_on_system(enc: pipeline::gst::GstEncoder, codec: VCodec) -> bool {
	gst_probe(enc, codec).is_some_and(|(_, stack)| stack == GstStack::System)
}

/// The encoder → RTP fragment of the element that validated for (family, codec); `None` when no
/// gst element encodes it here (AV1 / HEVC that only the NVENC SDK has).
#[cfg(target_os = "linux")]
pub fn gst_fragment(
	enc: pipeline::gst::GstEncoder,
	codec: VCodec,
	bitrate_kbps: u32,
	fps: u32,
	recovery: pulsar_core::service::LossRecovery,
) -> Option<String> {
	gst_probe(enc, codec).map(|(el, _)| el.fragment(bitrate_kbps, fps, recovery))
}

/// The gst encoder of a stream whose first choice is (`enc`, `codec`): that family's own element,
/// or, when only the NVENC SDK has the codec in it, the next family that encodes it (hardware
/// first). `None`: the SDK is the only encoder for it.
#[cfg(target_os = "linux")]
pub fn gst_encoder_for(
	list: &[GstFamily],
	enc: pipeline::gst::GstEncoder,
	codec: VCodec,
	fragment: impl Fn(pipeline::gst::GstEncoder) -> Option<String>,
) -> Option<(pipeline::gst::GstEncoder, String)> {
	std::iter::once(enc)
		.chain(list.iter().filter(|(e, c)| *e != enc && c.contains(&codec)).map(|(e, _)| *e))
		.find_map(|e| fragment(e).map(|f| (e, f)))
}

/// Which GStreamer a validated encoder runs on.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GstStack {
	/// The in-process one: the AppImage's bundled gst, or the system's elsewhere.
	Default,
	/// The system gst, run as a `gst-launch-1.0` child (AppImage only).
	System,
}

/// The cached one-frame probe of one (family, codec): the element to stream with and the
/// GStreamer it runs on. `None` = doesn't work anywhere.
#[cfg(target_os = "linux")]
fn gst_probe(enc: pipeline::gst::GstEncoder, codec: VCodec) -> Option<(pipeline::gst::GstElement, GstStack)> {
	use pipeline::gst::{self, GstElement, GstEncoder};
	use std::collections::HashMap;
	use std::sync::{Mutex, OnceLock};
	type Hit = Option<(GstElement, GstStack)>;
	static CACHE: OnceLock<Mutex<HashMap<(GstEncoder, VCodec), Hit>>> = OnceLock::new();
	let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
	if let Some(&hit) = cache.lock().unwrap().get(&(enc, codec)) {
		return hit;
	}
	// Each stack's result goes to the hardware report too, with the reason of a failure.
	let first = |stack: &str, inspect: &dyn Fn() -> std::process::Command, launch: &dyn Fn() -> std::process::Command| {
		let (mut failed, mut too_old) = (Vec::new(), false);
		let hit = enc.elements(codec).iter().copied().find(|el| {
			let Some(version) = gst_plugin_version(inspect(), el.name()) else { return false };
			if !el.fits_version(version) {
				too_old = true;
				return false;
			}
			let frag = el.fragment(4000, 30, pulsar_core::service::LossRecovery::Normal);
			let res = probe_gst_pipeline(launch(), &gst::probe_pipeline(&frag));
			tracing::debug!(element = el.name(), ?res, "gst element probe");
			if let Err(why) = &res {
				failed.push(format!("{}: {why}", el.name()));
			}
			res.is_ok()
		});
		let outcome = gst_outcome(hit.is_some(), &failed, too_old);
		crate::hw_report::journal::note(gst_report_family(enc), &format!("GStreamer {stack}"), codec.wire_id(), outcome);
		hit
	};
	let bundled = |name: &'static str| move || gst_tool(name);
	let system = || {
		first("system", &|| system_gst_tool("gst-inspect-1.0"), &|| system_gst_tool(gst_launch_bin()))
	};
	let in_appimage = bundled_gst_tool("gst-inspect-1.0").is_some() && bundled_gst_tool("gst-launch-1.0").is_some();
	let res: Hit = if !in_appimage {
		system().map(|el| (el, GstStack::Default))
	} else {
		first("bundled", &bundled("gst-inspect-1.0"), &bundled("gst-launch-1.0"))
			.map(|el| (el, GstStack::Default))
			// Nothing would packetize a system child's AV1.
			.or_else(|| (codec != VCodec::Av1).then(system).flatten().map(|el| (el, GstStack::System)))
	};
	tracing::info!(?enc, ?codec, element = res.map(|(el, _)| el.name()), stack = ?res.map(|(_, s)| s), "gst encoder probe");
	cache.lock().unwrap().insert((enc, codec), res);
	res
}

/// One (family, codec) on one GStreamer for the hardware report. `failed` = the elements that ran
/// and why each failed; `too_old` = one is there in a version Pulsar cannot use.
#[cfg(any(target_os = "linux", test))]
fn gst_outcome(ok: bool, failed: &[String], too_old: bool) -> crate::hw_report::Outcome {
	use crate::hw_report::Outcome;
	if ok {
		Outcome::Ok
	} else if !failed.is_empty() {
		Outcome::Failed(failed.join("; "))
	} else if too_old {
		Outcome::Skipped("the GStreamer plugin is too old".into())
	} else {
		Outcome::Skipped("GStreamer element not installed".into())
	}
}

/// The family as the hardware report names it: the wire id, and for VA-API which of the two
/// plugins (they share the id but fail for different reasons).
#[cfg(target_os = "linux")]
fn gst_report_family(enc: pipeline::gst::GstEncoder) -> &'static str {
	use pipeline::gst::GstEncoder;
	match enc {
		GstEncoder::Va => "vaapi, va plugin",
		GstEncoder::Vaapi => "vaapi, vaapi plugin",
		other => other.wire_id(),
	}
}

/// Pick a (family, codec) from the validated gst set: an explicit wire-id request
/// ("rkmpp"/"vaapi"/"nvenc"/"software") binds the family; "auto"/unknown takes the
/// first validated (PRIORITY order = hardware first). A family that lacks the requested codec
/// gives way to one that has it (the client's decoder is set up for that codec and cannot
/// follow another); only then the codec degrades requested → H.264 → first available,
/// mirroring `resolve_codec`.
#[cfg(target_os = "linux")]
pub fn pick_gst(
	validated: &[(pipeline::gst::GstEncoder, Vec<VCodec>)],
	enc_pref: &str,
	codec_pref: &str,
) -> Option<(pipeline::gst::GstEncoder, VCodec)> {
	let want = codec_from_str(codec_pref);
	let pick_codec = |codecs: &[VCodec]| -> Option<VCodec> {
		if codecs.contains(&want) {
			Some(want)
		} else if codecs.contains(&VCodec::H264) {
			Some(VCodec::H264)
		} else {
			codecs.first().copied()
		}
	};
	let explicit = pipeline::gst::from_wire_id(enc_pref)
		.and_then(|x| validated.iter().find(|(e, _)| e.wire_id() == x.wire_id()));
	explicit
		.filter(|(_, codecs)| codecs.contains(&want))
		.or_else(|| validated.iter().find(|(_, codecs)| codecs.contains(&want)))
		.or(explicit)
		.or(validated.first())
		.and_then(|(enc, codecs)| pick_codec(codecs).map(|c| (*enc, c)))
}

/// The `gst-launch-1.0` an X11 stream's child runs on: the system's for KMS and for an encoder
/// that only validated there ([`gst_on_system`]), else the GStreamer the encoder was probed
/// with (the AppImage's bundled one, which may be the only one on the machine).
#[cfg(target_os = "linux")]
pub fn gst_launch_child(system: bool) -> std::process::Command {
	if system {
		return system_gst_tool(gst_launch_bin());
	}
	bundled_gst_tool("gst-launch-1.0").unwrap_or_else(|| system_gst_tool(gst_launch_bin()))
}

/// The gst-launch binary all SYSTEM gst pipelines (probe AND runtime) spawn through.
/// `~/pulsar-gst-launch` — a user-made copy of gst-launch-1.0 carrying
/// `CAP_SYS_ADMIN` (file capability, granted once via `sudo setcap`) — is
/// preferred when present: DRM `GETFB2` only hands FB handles to privileged
/// callers, so the zero-copy `kmssrc` path needs it (ffmpeg's `kmsgrab` has the
/// same requirement). Plain `gst-launch-1.0` otherwise; every non-KMS pipeline
/// behaves identically under both.
#[cfg(target_os = "linux")]
pub fn gst_launch_bin() -> std::path::PathBuf {
	if let Some(home) = std::env::var_os("HOME") {
		let cap = std::path::Path::new(&home).join("pulsar-gst-launch");
		if cap.is_file() {
			return cap;
		}
	}
	std::path::PathBuf::from("gst-launch-1.0")
}

/// Whether the zero-copy KMS capture→encode path works for this (family, codec):
/// runs `kms_probe_pipeline` (2 real scanout frames through the encoder) via
/// `gst_launch_bin`. Cached per pair — the stack (plugins, capability, DRM)
/// doesn't change within a process lifetime.
#[cfg(target_os = "linux")]
pub fn kms_encode_ok(enc: pipeline::gst::GstEncoder, codec: VCodec) -> bool {
	use std::collections::HashMap;
	use std::sync::{Mutex, OnceLock};
	static CACHE: OnceLock<Mutex<HashMap<(pipeline::gst::GstEncoder, VCodec), bool>>> =
		OnceLock::new();
	let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
	if let Some(&hit) = cache.lock().unwrap().get(&(enc, codec)) {
		return hit;
	}
	let res = pipeline::gst::encoder_fragment(enc, codec, 4000, 30)
		.ok_or_else(|| "no pipeline for this codec".to_string())
		.and_then(|frag| {
			probe_gst_pipeline(
				system_gst_tool(gst_launch_bin()),
				&pipeline::gst::kms_probe_pipeline(&frag),
			)
		});
	crate::hw_report::journal::note_result(gst_report_family(enc), "GStreamer KMS zero-copy", codec.wire_id(), &res);
	let ok = res.is_ok();
	tracing::info!(?enc, ?codec, ok, "kms zero-copy probe");
	cache.lock().unwrap().insert((enc, codec), ok);
	ok
}

/// The AppImage's own `gst-*-1.0` tool, inside an AppImage that bundles GStreamer (the CI
/// release build, `release.yml`). The Wayland and X11 pipelines then run IN-PROCESS on the
/// bundled 1.20 core + plugins, so their encoders must be probed with that same stack — the
/// system tools would vouch for plugins the app can't load (an AMD host's AppImage advertised
/// x264 from the distro's gst, then streamed nothing: black screen), and a machine without
/// GStreamer has no system tools at all. `None` elsewhere (KMS always runs under the system's).
#[cfg(target_os = "linux")]
fn bundled_gst_tool(name: &str) -> Option<std::process::Command> {
	let appdir = std::path::PathBuf::from(std::env::var_os("APPDIR").filter(|d| !d.is_empty())?);
	let bin = appdir.join("usr/bin").join(name);
	if !bin.is_file() || !appdir.join("usr/lib/gstreamer-1.0").is_dir() {
		return None;
	}
	// The tools carry no RUNPATH into the AppImage: hand them its libs explicitly.
	let lib = appdir.join("usr/lib");
	let ld_path = match std::env::var_os("LD_LIBRARY_PATH").filter(|v| !v.is_empty()) {
		Some(cur) => {
			let mut v = lib.into_os_string();
			v.push(":");
			v.push(cur);
			v
		}
		None => lib.into_os_string(),
	};
	let mut cmd = std::process::Command::new(bin);
	cmd.env("LD_LIBRARY_PATH", ld_path);
	Some(cmd)
}

/// A SYSTEM GStreamer tool, with the AppImage's bundled-GStreamer env stripped.
#[cfg(target_os = "linux")]
fn system_gst_tool(bin: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
	let mut cmd = std::process::Command::new(bin);
	pulsar_core::capture::use_system_gst_env(&mut cmd);
	cmd
}

#[cfg(target_os = "linux")]
fn gst_tool(name: &str) -> std::process::Command {
	bundled_gst_tool(name).unwrap_or_else(|| system_gst_tool(name))
}

#[cfg(target_os = "linux")]
fn gst_available() -> bool {
	// A yes is remembered: this runs on every stream start.
	static YES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
	if YES.load(std::sync::atomic::Ordering::Relaxed) {
		return true;
	}
	let version = gst_tool("gst-launch-1.0")
		.arg("--version")
		.stderr(std::process::Stdio::null())
		.output()
		.ok()
		.filter(|o| o.status.success())
		.map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
	crate::hw_report::journal::note_gstreamer(version.as_deref(), bundled_gst_tool("gst-launch-1.0").is_some());
	let ok = version.is_some();
	YES.store(ok, std::sync::atomic::Ordering::Relaxed);
	ok
}

/// Asks `gst-inspect-1.0` for an element: `None` = not there, else its plugin's version (`None`
/// inside = not readable).
#[cfg(target_os = "linux")]
fn gst_plugin_version(mut inspect: std::process::Command, element: &str) -> Option<Option<(u32, u32)>> {
	// Plain inspect, NOT `--exists`: on Ubuntu 22.04's gst 1.20 `--exists` exits 1
	// even for elements that ARE present (verified live on the Orange Pi — mpph264enc
	// and x264enc both "missing" per --exists, both exit 0 via plain inspect).
	inspect
		.arg(element)
		.env("LC_ALL", "C")
		.stderr(std::process::Stdio::null())
		.output()
		.ok()
		.filter(|o| o.status.success())
		.map(|o| pipeline::gst::plugin_version(&String::from_utf8_lossy(&o.stdout)))
}

/// Whether the GStreamer this app runs on has `el` in a version that takes its properties.
#[cfg(target_os = "linux")]
pub(crate) fn gst_has(el: &pipeline::gst::GstElement) -> bool {
	gst_plugin_version(gst_tool("gst-inspect-1.0"), el.name()).is_some_and(|v| el.fits_version(v))
}

#[cfg(target_os = "linux")]
fn probe_gst_pipeline(mut cmd: std::process::Command, pipeline: &str) -> Result<(), String> {
	cmd.arg("-q").args(pipeline.split_whitespace());
	cmd.stdout(std::process::Stdio::null());
	cmd.stderr(std::process::Stdio::piped());
	// gst-launch translates its messages; the hardware report (`journal::why`) reads English.
	cmd.env("LANGUAGE", "en");
	probe_run(cmd, None)
}

/// Sunshine-style runtime VALIDATION of one encoder+codec: actually encode a single
/// synthetic frame and check ffmpeg exits 0. Catches the cases name-presence detection
/// misses — encoder listed but the GPU/driver can't init it (e.g. `av1_nvenc` on an Ampere
/// card, `h264_qsv` with no Intel GPU). Results are cached per (encoder, codec) — and per
/// render node for VA-API, whose probe runs on `vaapi_device` (the startup node check probes
/// several) — for the process lifetime so we probe at most once each.
fn probe_encoder_codec(
	ffmpeg: &str,
	encoder: HwEncoder,
	codec: VCodec,
	vaapi_device: &str,
) -> bool {
	use std::collections::HashMap;
	use std::sync::{Mutex, OnceLock};
	static CACHE: OnceLock<Mutex<HashMap<(HwEncoder, VCodec, String), bool>>> = OnceLock::new();
	let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
	let node = if encoder == HwEncoder::Vaapi { vaapi_device.to_string() } else { String::new() };
	let key = (encoder, codec, node);
	if let Some(&hit) = cache.lock().unwrap().get(&key) {
		return hit;
	}
	let res = match pipeline::probe_command(encoder, codec, vaapi_device) {
		Some((_, args)) => {
			let mut cmd = std::process::Command::new(ffmpeg);
			cmd.args(&args);
			no_window(&mut cmd);
			cmd.stdout(std::process::Stdio::null());
			cmd.stderr(std::process::Stdio::piped());
			probe_run(cmd, Some(std::time::Duration::from_secs(15)))
		}
		None => Err("no encoder for this codec".into()),
	};
	let backend = match key.2.rsplit('/').next() {
		Some(node) if !node.is_empty() => format!("{FFMPEG_BACKEND}, {node}"),
		_ => FFMPEG_BACKEND.to_string(),
	};
	crate::hw_report::journal::note_result(encoder_wire_id(encoder), &backend, codec.wire_id(), &res);
	let ok = res.is_ok();
	cache.lock().unwrap().insert(key, ok);
	ok
}

/// Linux: settle the VA-API render node before the encoder probes read it — the sysfs pick,
/// or on a multi-GPU box the first candidate a VA-API encode probe passes on
/// (`drm_node::verify_encode_node`) — and store it in `StreamCfg::vaapi_device`, so the caps,
/// the CLI and the in-process engine all use the GPU that encodes. Memoised; cheap after the
/// first call. Returns the node.
#[cfg(target_os = "linux")]
pub(crate) fn settle_vaapi_node(ffmpeg: &str, stream_cfg: &std::sync::Mutex<crate::state::StreamCfg>) -> String {
	let node = crate::drm_node::verify_encode_node(|n| !validated_codecs(ffmpeg, HwEncoder::Vaapi, n).is_empty());
	let mut cfg = stream_cfg.lock().unwrap();
	if cfg.vaapi_device != node {
		tracing::info!(from = %cfg.vaapi_device, to = %node, "VA-API render node updated after the encode probe");
		cfg.vaapi_device = node.clone();
	}
	node
}

/// Whether an encoder family can exist on `os` at all. The Windows ffmpeg lists the VA-API
/// encoders, but its probe opens a Linux render node.
fn exists_on(encoder: HwEncoder, os: &str) -> bool {
	match encoder {
		HwEncoder::Vaapi | HwEncoder::Rkmpp => os == "linux",
		HwEncoder::VideoToolbox => os == "macos",
		HwEncoder::MediaFoundation => os == "windows",
		_ => true,
	}
}

/// Which codecs an encoder can ACTUALLY encode on this machine, VALIDATED by a native probe or a
/// real one-frame ffmpeg encode (not just ffmpeg's `-encoders` listing).
///
/// Native first ([`native_codecs`]): Windows NVENC asks the NVENC SDK itself (open a session,
/// enumerate its encode GUIDs — per codec, so a Kepler card is never offered HEVC; the ffmpeg
/// probe was the wrong oracle there: it targets the display GPU, so on a hybrid laptop
/// `h264_nvenc` failed while the native SDK path works, and it passed on GP108 MX cards with no
/// NVENC silicon at all), Windows AMF / QSV / Media Foundation ask the GPU's MFT, macOS asks
/// VideoToolbox. The one-frame ffmpeg probe only runs for a family no native path serves here
/// (or whose native probe found nothing), and only when an ffmpeg CLI exists. An AMD / Intel
/// family adds what only ffmpeg encodes on that GPU (AV1 the MFT does not offer).
pub fn validated_codecs(ffmpeg: &str, encoder: HwEncoder, vaapi_device: &str) -> Vec<VCodec> {
	// No probe and no line in the hardware report.
	if !exists_on(encoder, std::env::consts::OS) {
		return Vec::new();
	}
	#[cfg(windows)]
	if encoder == HwEncoder::Nvenc {
		let _ = vaapi_device;
		return nvenc_wire_codecs(ffmpeg, &nvenc_codecs_isolated());
	}
	if encoder == HwEncoder::Software {
		return software_codecs(ffmpeg);
	}
	#[cfg(any(windows, target_os = "macos"))]
	if let Some(mut codecs) = native_codecs(encoder).filter(|c| !c.is_empty()) {
		if matches!(encoder, HwEncoder::Amf | HwEncoder::Qsv) {
			let extra = ffmpeg_codecs(ffmpeg, encoder, vaapi_device, |c| !codecs.contains(&c));
			codecs.extend(extra);
		}
		return codecs;
	}
	ffmpeg_codecs(ffmpeg, encoder, vaapi_device, |_| true)
}

/// The codecs (of those `wanted` takes) the ffmpeg CLI lists for `encoder` AND encodes one frame
/// with here. Empty without an ffmpeg.
fn ffmpeg_codecs(ffmpeg: &str, encoder: HwEncoder, vaapi_device: &str, wanted: impl Fn(VCodec) -> bool) -> Vec<VCodec> {
	// The ffmpeg CLI's OWN listing: the native lines of `encoders_text` are not ffmpeg's to probe.
	let mut listed = encoder.available_codecs(&ffmpeg_encoders_text(ffmpeg));
	listed.retain(|&c| wanted(c));
	if listed.is_empty() {
		return listed;
	}
	// Windows QSV needs an Intel GPU. Without one the probe can only fail, and on its way it
	// opens a D3D11 device on whatever GPU is there: on a host whose NVIDIA driver was not
	// answering (2026-11-13) each of these ffmpegs hung in it, unkillable, and the caps probe
	// took 55 s for three encoders that could never work.
	#[cfg(windows)]
	if encoder == HwEncoder::Qsv && !pulsar_capture::gpu_vendors().contains(&VENDOR_INTEL) {
		tracing::debug!("encoder probe: qsv skipped — no Intel GPU");
		for c in encoder.all_codecs() {
			let why = crate::hw_report::Outcome::Skipped("no Intel GPU".into());
			crate::hw_report::journal::note(encoder_wire_id(encoder), FFMPEG_BACKEND, c.wire_id(), why);
		}
		return Vec::new();
	}
	listed
		.into_iter()
		// Windows Media Foundation AV1 (the Qualcomm X Elite MFT validates since the probe feeds
		// it NV12) is not offered: its access units came out in pairs (12 % of the frame
		// intervals < 4 ms, 18 % > 29 ms at 1080p60, measured 2026-11-15) and no AV1 session
		// ran on it yet. H.264 / HEVC are. `PULSAR_MF_AV1=1` offers it.
		.filter(|&c| {
			let off = cfg!(windows)
				&& encoder == HwEncoder::MediaFoundation
				&& c == VCodec::Av1
				&& std::env::var("PULSAR_MF_AV1").map(|v| v != "1").unwrap_or(true);
			if off {
				let why = crate::hw_report::Outcome::Skipped(MF_AV1_NOT_TESTED.into());
				crate::hw_report::journal::note(encoder_wire_id(encoder), FFMPEG_BACKEND, c.wire_id(), why);
			}
			!off
		})
		.filter(|&c| probe_encoder_codec(ffmpeg, encoder, c, vaapi_device))
		.collect()
}

/// NVENC SDK codecs as pipeline codecs. The native path streams them; only with the native
/// paths off (`PULSAR_FFMPEG_CAPTURE`) must the ffmpeg CLI also have the encoder compiled in.
#[cfg(windows)]
pub fn nvenc_wire_codecs(ffmpeg: &str, sdk: &[pulsar_capture::Codec]) -> Vec<VCodec> {
	let codecs = sdk.iter().map(|&c| vcodec_of(c));
	if native_capture_on() {
		return codecs.collect();
	}
	let listed = HwEncoder::Nvenc.available_codecs(&ffmpeg_encoders_text(ffmpeg));
	codecs.filter(|c| listed.contains(c)).collect()
}

/// The NVENC SDK's answer for the hardware report: a codec that is not in `codecs` failed, for
/// `error` or because this GPU does not have it. Without an NVIDIA GPU or driver nothing was probed.
#[cfg(any(windows, target_os = "linux"))]
fn nvenc_outcome(c: pulsar_capture::Codec, codecs: &[pulsar_capture::Codec], error: Option<&str>) -> crate::hw_report::Outcome {
	use crate::hw_report::Outcome;
	match error {
		_ if codecs.contains(&c) => Outcome::Ok,
		Some(e) if e.starts_with("no NVIDIA adapter") || e == "no CUDA device" => Outcome::Skipped("no NVIDIA GPU".into()),
		Some(e) if e.starts_with("libcuda.so.1: ") => Outcome::Skipped("no NVIDIA driver (libcuda)".into()),
		Some(e) => Outcome::Failed(e.into()),
		None if codecs.is_empty() => Outcome::Failed("NVENC reported no codec".into()),
		None => Outcome::Failed("not supported by this GPU".into()),
	}
}

#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn nvenc_report(codecs: &[pulsar_capture::Codec], error: Option<&str>) {
	use pulsar_capture::Codec::{Av1, H264, H265};
	for c in [H264, H265, Av1] {
		crate::hw_report::journal::note("nvenc", "NVENC SDK", vcodec_of(c).wire_id(), nvenc_outcome(c, codecs, error));
	}
}

/// NVENC availability on Windows, as the probe child (`pulsar --probe-nvenc`) and the running
/// streams report it.
///
/// Opening an NVENC session needs a D3D device on the NVIDIA GPU, and the driver can hold that
/// call for hours — uninterruptibly, the process cannot even be killed meanwhile. Measured on
/// the home PC (2026-11-13, stacks read from the stuck processes): `D3D11CreateDevice` on the
/// NVIDIA adapter sat in `D3DKMTDestroyHwQueue` for 75 min and for 5 h 50 min, each time for
/// exactly as long as another program's process hung in the same driver. So nothing ever waits
/// on NVENC here:
///
/// * the codec list is asked in a child with a deadline ([`nvenc_codecs_isolated`]); a child
///   that answers late still counts — its answer makes NVENC available again;
/// * a stream whose native NVENC path stalls reports it ([`nvenc_report_stall`]): NVENC is off
///   from that moment, until the probe child sent then answers. An answer that took long says
///   the driver was stuck and is back; one that came at once says the driver was never the
///   reason — NVENC is simply on again, and only the stream that stalled stays off it;
/// * [`on_nvenc_back`] runs when the driver is back after having been stuck, so the caps are
///   refreshed and the streams that fell back to another encoder return
///   ([`nvenc_back_epoch`] counts these returns).
#[cfg(windows)]
mod nv {
	use std::sync::{Mutex, OnceLock};
	use std::time::Duration;

	/// How long a caller waits for the probe child before NVENC counts as unavailable for now.
	pub(super) const DEADLINE: Duration = Duration::from_secs(8);
	/// A probe sent after a stall that takes longer than this sat in the driver (a healthy one
	/// answers in about half a second): the driver was the reason, and it is back.
	pub(super) const STUCK_ANSWER: Duration = Duration::from_secs(3);

	#[derive(Default)]
	pub(super) struct State {
		/// The last probe answer (`None` = never answered).
		pub known: Option<Vec<pulsar_capture::Codec>>,
		/// A probe child is out there (maybe stuck in the driver).
		pub probing: bool,
		/// A stream's native path stalled and no probe has answered since.
		pub stalled: bool,
	}

	impl State {
		/// The codecs NVENC can be used for right now; `None` = not known yet.
		pub fn usable(&self) -> Option<Vec<pulsar_capture::Codec>> {
			if self.stalled {
				return Some(Vec::new());
			}
			self.known.clone()
		}

		/// A probe child answered `codecs` after `took`. Returns whether the driver is back
		/// after having been stuck (→ run the [`super::on_nvenc_back`] hook): a caller gave up
		/// on this probe ([`DEADLINE`]), or it was sent for a stall and sat in the driver
		/// ([`STUCK_ANSWER`]). A stall the driver had no part in is no return: NVENC is usable
		/// again, and the stream that stalled keeps off it by itself.
		pub fn on_answer(&mut self, codecs: Vec<pulsar_capture::Codec>, took: Duration) -> bool {
			let was_stalled = std::mem::take(&mut self.stalled);
			self.probing = false;
			let any = !codecs.is_empty();
			self.known = Some(codecs);
			any && (took > DEADLINE || (was_stalled && took > STUCK_ANSWER))
		}
	}

	/// How many times the driver came back after having been stuck.
	pub(super) static BACK_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

	pub(super) fn state() -> &'static Mutex<State> {
		static S: OnceLock<Mutex<State>> = OnceLock::new();
		S.get_or_init(|| Mutex::new(State::default()))
	}

	pub(super) static BACK: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

	/// The last probe answer, kept across runs (`%LOCALAPPDATA%\dev.pulsar.app\nvenc-codecs.txt`,
	/// one line like `h264,h265`; empty = no NVENC). A host that starts while the driver is not
	/// answering lists NVENC from it ([`super::nvenc_codecs_to_advertise`]): a client is told
	/// the encoder families BEFORE the stream, and one that was not told about NVENC is never
	/// moved onto it later (its decoder may not take that bitstream).
	fn memory_path() -> Option<std::path::PathBuf> {
		std::env::var_os("LOCALAPPDATA").map(|d| std::path::PathBuf::from(d).join("dev.pulsar.app").join("nvenc-codecs.txt"))
	}

	pub(super) fn remember(codecs: &[pulsar_capture::Codec]) {
		let Some(path) = memory_path() else { return };
		let line = codecs.iter().map(|c| name(*c)).collect::<Vec<_>>().join(",");
		if let Some(dir) = path.parent() {
			let _ = std::fs::create_dir_all(dir);
		}
		let _ = std::fs::write(path, line);
	}

	pub(super) fn remembered() -> Vec<pulsar_capture::Codec> {
		memory_path().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| parse(&t)).unwrap_or_default()
	}

	pub(super) fn name(c: pulsar_capture::Codec) -> &'static str {
		match c {
			pulsar_capture::Codec::H264 => "h264",
			pulsar_capture::Codec::H265 => "h265",
			pulsar_capture::Codec::Av1 => "av1",
		}
	}

	/// The probe child's output: the codecs and why there are none.
	pub(super) fn parse_child(out: &str) -> (Vec<pulsar_capture::Codec>, Option<String>) {
		let Some(list) = out.lines().find_map(|l| l.strip_prefix("nvenc ")) else {
			return (Vec::new(), Some("the NVENC probe ended without an answer".into()));
		};
		(parse(list), out.lines().find_map(|l| l.strip_prefix("nvenc-error ")).map(str::to_string))
	}

	/// `h264,h265` → codecs (unknown names dropped).
	pub(super) fn parse(list: &str) -> Vec<pulsar_capture::Codec> {
		list.split(',')
			.filter_map(|c| match c.trim() {
				"h264" => Some(pulsar_capture::Codec::H264),
				"h265" => Some(pulsar_capture::Codec::H265),
				"av1" => Some(pulsar_capture::Codec::Av1),
				_ => None,
			})
			.collect()
	}
}

/// Register what runs when NVENC is available again after having been unavailable (a probe
/// child that was stuck in the driver answered). One hook per process; later calls are ignored.
#[cfg(windows)]
pub fn on_nvenc_back(f: impl Fn() + Send + Sync + 'static) {
	let _ = nv::BACK.set(Box::new(f));
}

/// The codecs NVENC can encode right now without asking anything: empty while it is
/// unavailable (probe not answered yet, a stall reported, see [`nv`]).
#[cfg(windows)]
pub fn nvenc_codecs_now() -> Vec<pulsar_capture::Codec> {
	nv::state().lock().unwrap().usable().unwrap_or_default()
}

/// Whether a stream's native NVENC path stalled and the driver has not answered since.
#[cfg(windows)]
pub fn nvenc_stalled() -> bool {
	nv::state().lock().unwrap().stalled
}

/// How many times the NVIDIA driver came back after having been stuck. A stream whose native
/// path stalled notes it and keeps off NVENC until it has moved on: stalling again right away
/// is the one thing a restart must not do, and a later value is the sign that it will not.
#[cfg(windows)]
pub fn nvenc_back_epoch() -> u64 {
	nv::BACK_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
}

/// The NVENC codecs to LIST for clients: the last probe answer — also while NVENC is off after
/// a stall — or, before this run's probe has answered at all (it sits in the driver), the
/// answer of an earlier run. NVENC stays listed while it is merely not answering so that a
/// client picks a codec its decoder takes from NVENC too, and its stream can return to NVENC.
#[cfg(windows)]
pub fn nvenc_codecs_to_advertise() -> Vec<pulsar_capture::Codec> {
	let known = nv::state().lock().unwrap().known.clone();
	known.unwrap_or_else(nv::remembered)
}

/// A stream's native NVENC path stalled (no frame from a fresh capture, a capture thread stuck
/// in a GPU call, an init that never finished). NVENC is unavailable from now on, and a probe
/// child is sent to find out when the driver answers again. Returns `false` when a stall was
/// already on record.
#[cfg(windows)]
pub fn nvenc_report_stall(why: &str) -> bool {
	let spawn = {
		let mut g = nv::state().lock().unwrap();
		if g.stalled {
			return false;
		}
		g.stalled = true;
		// Under the lock, so the answer of a probe always comes after it.
		nvenc_report(&[], Some("it stopped answering during a stream"));
		!std::mem::replace(&mut g.probing, true)
	};
	tracing::error!(why, "NVENC path stalled — using the next encoder until the NVIDIA driver answers a probe again");
	if spawn {
		let _ = spawn_nvenc_probe(std::time::Instant::now(), 0);
	}
	true
}

/// Send one probe child and record its answer whenever it comes (`nv::State::on_answer`). The
/// caller must have set `probing`. The returned channel gets the answer too.
#[cfg(windows)]
fn spawn_nvenc_probe(t0: std::time::Instant, retry: u32) -> std::sync::mpsc::Receiver<Vec<pulsar_capture::Codec>> {
	tracing::info!("encoder probe: nvenc (child process) started");
	let (tx, rx) = std::sync::mpsc::channel();
	let spawned = std::env::current_exe().and_then(|exe| {
		let mut cmd = std::process::Command::new(exe);
		cmd.arg("--probe-nvenc");
		no_window(&mut cmd);
		cmd.stdin(std::process::Stdio::null());
		cmd.stdout(std::process::Stdio::piped());
		cmd.stderr(std::process::Stdio::null());
		cmd.spawn()
	});
	let child = match spawned {
		Ok(c) => Some(c),
		Err(e) => {
			tracing::warn!(%e, "encoder probe: nvenc child failed to start — probing in-process");
			None
		}
	};
	if let Some(c) = child.as_ref() {
		crate::job::assign(c);
	}
	std::thread::spawn(move || {
		let (codecs, error) = match child {
			Some(c) => nv::parse_child(&c.wait_with_output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()),
			None => (pulsar_capture::nvenc_codecs().to_vec(), pulsar_capture::nvenc_error().map(str::to_string)),
		};
		let took = t0.elapsed();
		let late = took > nv::DEADLINE;
		tracing::info!(ms = took.as_millis() as u64, ?codecs, late, "encoder probe: nvenc done");
		// A call that sat in the driver and then FAILED says nothing about the GPU (2026-11-13:
		// `codecs=[]` after 5 h 50 min, and a fresh probe half an hour later listed both
		// codecs): ask once more now that the driver answers.
		if late && codecs.is_empty() && retry == 0 {
			let _ = tx.send(Vec::new());
			let _ = spawn_nvenc_probe(std::time::Instant::now(), 1);
			return;
		}
		// The retry's own time says nothing about how long NVENC was away: it counts as the
		// late answer it follows.
		let took = if retry > 0 { took.max(nv::DEADLINE + std::time::Duration::from_millis(1)) } else { took };
		let back = {
			let mut g = nv::state().lock().unwrap();
			nvenc_report(&codecs, error.as_deref());
			g.on_answer(codecs.clone(), took)
		};
		nv::remember(&codecs);
		let _ = tx.send(codecs);
		if back {
			nv::BACK_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			tracing::info!("NVENC is available again");
			if let Some(f) = nv::BACK.get() {
				f();
			}
		}
	});
	rx
}

/// The NVENC SDK's codec list (`pulsar_capture::nvenc_codecs`), asked in a CHILD process
/// (`pulsar --probe-nvenc`) with a deadline — see [`nv`]. Past the deadline NVENC counts as
/// unavailable FOR NOW and nothing waits on the child: when it does answer, its result is
/// recorded and the streams return to NVENC ([`on_nvenc_back`]).
#[cfg(windows)]
pub fn nvenc_codecs_isolated() -> Vec<pulsar_capture::Codec> {
	let t0 = std::time::Instant::now();
	{
		let mut g = nv::state().lock().unwrap();
		if let Some(v) = g.usable() {
			return v;
		}
		// A probe still out there (stuck in the driver): unavailable until it answers.
		if std::mem::replace(&mut g.probing, true) {
			return Vec::new();
		}
	}
	match spawn_nvenc_probe(t0, 0).recv_timeout(nv::DEADLINE) {
		Ok(c) => c,
		Err(_) => {
			tracing::error!(
				ms = nv::DEADLINE.as_millis() as u64,
				"encoder probe: nvenc did not answer in time (driver busy?) — unavailable until it does"
			);
			// Unless the answer came in this very moment.
			let g = nv::state().lock().unwrap();
			if g.probing {
				nvenc_report(&[], Some(&format!("the NVIDIA driver did not answer within {} s", nv::DEADLINE.as_secs())));
			}
			Vec::new()
		}
	}
}

#[cfg(all(test, windows))]
mod nv_tests {
	use super::nv::{parse_child, State, DEADLINE, STUCK_ANSWER};
	use super::nvenc_outcome as outcome;
	use crate::hw_report::Outcome;
	use pulsar_capture::Codec::{H264, H265};
	use std::time::Duration;

	const FAST: Duration = Duration::from_millis(500);

	#[test]
	fn the_report_tells_a_failure_from_a_probe_that_never_ran() {
		assert_eq!(parse_child("nvenc h264,h265\n"), (vec![H264, H265], None));
		let (codecs, error) = parse_child("nvenc \nnvenc-error no NVIDIA adapter found for NVENC\n");
		assert_eq!(outcome(H264, &codecs, error.as_deref()), Outcome::Skipped("no NVIDIA GPU".into()));
		let (codecs, error) = parse_child("nvenc \r\nnvenc-error nvEncOpenEncodeSessionEx: 15\r\n");
		assert_eq!(outcome(H264, &codecs, error.as_deref()), Outcome::Failed("nvEncOpenEncodeSessionEx: 15".into()));
		// A crashed child says nothing about the GPU's codecs.
		let (codecs, error) = parse_child("");
		assert_eq!(outcome(H264, &codecs, error.as_deref()), Outcome::Failed("the NVENC probe ended without an answer".into()));
		assert_eq!(outcome(H264, &[H264], None), Outcome::Ok);
		assert_eq!(outcome(H265, &[H264], None), Outcome::Failed("not supported by this GPU".into()));
	}

	#[test]
	fn a_first_answer_in_time_is_available_at_once() {
		let mut s = State { probing: true, ..State::default() };
		assert_eq!(s.usable(), None, "not known yet");
		assert!(!s.on_answer(vec![H264, H265], FAST), "nobody was told otherwise meanwhile");
		assert_eq!(s.usable(), Some(vec![H264, H265]));
		assert!(!s.probing);
	}

	#[test]
	fn a_late_first_answer_brings_nvenc_back() {
		// The startup probe sat in the driver: the caps were built without NVENC.
		let mut s = State { probing: true, ..State::default() };
		assert!(s.on_answer(vec![H264], DEADLINE + Duration::from_secs(4000)));
		assert_eq!(s.usable(), Some(vec![H264]));
	}

	#[test]
	fn an_answer_while_nvenc_is_in_use_is_not_a_return() {
		let mut s = State { known: Some(vec![H264]), ..State::default() };
		assert!(!s.on_answer(vec![H264, H265], FAST));
		assert_eq!(s.usable(), Some(vec![H264, H265]));
	}

	#[test]
	fn a_stall_turns_nvenc_off_until_the_stuck_probe_answers() {
		let mut s = State { known: Some(vec![H264, H265]), stalled: true, probing: true };
		assert_eq!(s.usable(), Some(vec![]), "off while stalled");
		// The driver was wedged: the probe answers 75 min later → back.
		assert!(s.on_answer(vec![H264, H265], Duration::from_secs(4500)));
		assert_eq!(s.usable(), Some(vec![H264, H265]));
		// A short freeze counts too: the probe sat in the driver for a few seconds.
		let mut s = State { known: Some(vec![H264]), stalled: true, probing: true };
		assert!(s.on_answer(vec![H264], STUCK_ANSWER + Duration::from_millis(1)));
	}

	#[test]
	fn a_stall_the_driver_had_no_part_in_is_not_a_return() {
		let mut s = State { known: Some(vec![H264]), stalled: true, probing: true };
		// The probe answers at once: the capture stalled for another reason. NVENC is usable
		// again — for other streams; nothing is told to go back to the path that just failed.
		assert!(!s.on_answer(vec![H264], FAST));
		assert_eq!(s.usable(), Some(vec![H264]));
	}

	#[test]
	fn the_codec_list_round_trips() {
		use pulsar_capture::Codec::Av1;
		let line = [H264, H265, Av1].iter().map(|c| super::nv::name(*c)).collect::<Vec<_>>().join(",");
		assert_eq!(line, "h264,h265,av1");
		assert_eq!(super::nv::parse(&line), vec![H264, H265, Av1]);
		assert_eq!(super::nv::parse(" h265 , vp9,\n"), vec![H265]);
		assert!(super::nv::parse("").is_empty());
	}

	#[test]
	fn an_answer_without_codecs_is_never_a_return() {
		let mut s = State { stalled: true, probing: true, ..State::default() };
		assert!(!s.on_answer(vec![], DEADLINE + Duration::from_secs(60)));
		assert_eq!(s.usable(), Some(vec![]));
	}
}

/// Resolve the requested codec against the VALIDATED codec set for `encoder` (probe-backed):
/// honor the request if it truly works, else prefer H.264, else the first validated codec,
/// else fall back to the name-presence resolution.
pub fn resolve_codec_validated(
	ffmpeg: &str,
	encoder: HwEncoder,
	requested: VCodec,
	vaapi_device: &str,
) -> VCodec {
	let text = encoders_text(ffmpeg);
	let avail = validated_codecs(ffmpeg, encoder, vaapi_device);
	// (The former "unreliable-probe guard" — trust the name listing when H.264 fails to
	// validate — existed for Windows hybrid laptops, where the ffmpeg nvenc probe targets
	// the wrong GPU. `validated_codecs` now asks the NVENC SDK there, so a failed probe
	// is authoritative on every platform and the guard would only re-admit dead codecs.)
	if avail.contains(&requested) {
		requested
	} else if avail.contains(&VCodec::H264) {
		VCodec::H264
	} else if let Some(&c) = avail.first() {
		c
	} else {
		// Nothing validated (probe failed across the board) — fall back to the listing.
		pipeline::resolve_codec(encoder, requested, &text)
	}
}

/// Validate that `chosen` (already name-resolved by `pipeline::resolve`) can ACTUALLY initialize
/// an encode on this host (Sunshine-style one-frame probe), degrading to the next available
/// encoder if it can't — ending at `Software`, which the stream start checks itself. ffmpeg merely
/// *lists* an encoder if it's compiled in (a generic build lists `h264_nvenc` even with no
/// NVIDIA GPU), so name detection alone picks unusable encoders on machines like an ARM SBC host
/// (`h264_nvenc` → "Cannot load libcuda.so.1" → no video). On Windows the nvenc verdict comes
/// from the NVENC SDK (see `validated_codecs`), so the same degrade is correct there too: a
/// GP108 box goes nvenc → amf/qsv/mf → software here, BEFORE the first spawn, and the runtime
/// fallback chain (`spawn_encode_with_fallback`) stays the second safety net.
pub fn resolve_encoder_validated(
	ffmpeg: &str,
	chosen: HwEncoder,
	enc_text: &str,
	vaapi_device: &str,
) -> HwEncoder {
	let mut available = pipeline::detect(enc_text);
	let mut cur = chosen;
	loop {
		// The terminal fallback: accepted here, the stream start reports it when nothing encodes.
		if cur == HwEncoder::Software {
			return cur;
		}
		if !validated_codecs(ffmpeg, cur, vaapi_device).is_empty() {
			return cur;
		}
		available.retain(|&e| e != cur);
		let next = pipeline::resolve(HwEncoder::Auto, &available);
		if next == cur {
			return HwEncoder::Software;
		}
		cur = next;
	}
}

/// On Windows, stop a spawned child (ffmpeg etc.) from flashing up a console window
/// — the user must never see it, and closing it would kill the stream. No-op
/// elsewhere.
#[cfg(windows)]
pub fn no_window(cmd: &mut std::process::Command) {
	use std::os::windows::process::CommandExt;
	const CREATE_NO_WINDOW: u32 = 0x0800_0000;
	cmd.creation_flags(CREATE_NO_WINDOW);
}
#[cfg(not(windows))]
pub fn no_window(_cmd: &mut std::process::Command) {}

/// Linux: tie a child to Pulsar's lifetime via `PR_SET_PDEATHSIG` (mirrors the gst
/// spawns in host/handlers.rs) — a Pulsar crash/SIGKILL must never leave an ffmpeg
/// capturing and streaming the host's screen/audio to the last client. Windows gets
/// the equivalent through job.rs; macOS has no prctl (accepted gap).
#[cfg(target_os = "linux")]
pub(crate) fn die_with_parent(cmd: &mut std::process::Command) {
	use std::os::unix::process::CommandExt;
	unsafe {
		cmd.pre_exec(|| {
			// SAFETY: async-signal-safe libc calls only.
			libc::prctl(
				libc::PR_SET_PDEATHSIG,
				libc::SIGKILL as libc::c_ulong,
				0,
				0,
				0,
			);
			// Parent died before the prctl took effect — don't outlive it.
			if libc::getppid() == 1 {
				libc::_exit(0);
			}
			Ok(())
		});
	}
}

/// Spawn a process and remember it (in `procs`) so it can be stopped later.
pub fn spawn_tracked(
	procs: &Arc<Mutex<Vec<Child>>>,
	program: &str,
	args: &[String],
) -> Result<(), String> {
	let mut cmd = std::process::Command::new(program);
	cmd.args(args);
	no_window(&mut cmd); // never pop up a console window for ffmpeg
	#[cfg(target_os = "linux")]
	die_with_parent(&mut cmd);
	match cmd.spawn() {
		Ok(child) => {
			// Tie it to Pulsar's lifetime so a crash/taskkill/tray-quit can't leave the
			// encoder running and pegging NVENC (see job.rs).
			#[cfg(windows)]
			crate::job::assign(&child);
			// Session media child: above the NORMAL-class game, no EcoQoS (pulsar-prio).
			pulsar_prio::boost_child(&child);
			procs.lock().unwrap().push(child);
			Ok(())
		}
		Err(e) => Err(format!("{program} {}: {e}", crate::i18n::t("err.spawn"))),
	}
}

/// [`spawn_tracked`] for a child started later from another thread (a capture's own fallback):
/// spawned and registered under the `procs` lock, and only while `epoch` still is
/// `epoch_at_spawn`. A teardown / re-stream drains `procs` and bumps the epoch under that same
/// lock, so it can never be followed by an orphan streaming into the dead session.
/// `Ok(false)`: the stream generation moved on, nothing was spawned.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn spawn_tracked_current(
	procs: &Arc<Mutex<Vec<Child>>>,
	epoch: &ProcEpoch,
	epoch_at_spawn: u64,
	program: &str,
	args: &[String],
) -> Result<bool, String> {
	let mut g = procs.lock().unwrap();
	if epoch.load(std::sync::atomic::Ordering::SeqCst) != epoch_at_spawn {
		return Ok(false);
	}
	let mut cmd = std::process::Command::new(program);
	cmd.args(args);
	no_window(&mut cmd);
	#[cfg(target_os = "linux")]
	die_with_parent(&mut cmd);
	match cmd.spawn() {
		Ok(child) => {
			#[cfg(windows)]
			crate::job::assign(&child);
			g.push(child);
			Ok(true)
		}
		Err(e) => Err(format!("{program} {}: {e}", crate::i18n::t("err.spawn"))),
	}
}

/// How long a freshly spawned encode ffmpeg gets to produce its first `-progress` tick
/// before the fallback chain declares it dead. Generous on purpose: a cold HW-encoder
/// init (QSV driver load, VAAPI on a busy GPU) can take a couple of seconds, while the
/// failure mode this guards against — encoder listed but can't init (GP108 `h264_nvenc`)
/// — exits within ~100 ms and is caught by the child-exit poll long before the deadline.
const ENC_HEALTH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(4);

/// Generation counter for one session's `procs` vec, bumped by EVERY drain site
/// (`drain_procs`). An encode fallback chain captures the generation it was started for
/// and re-checks it under the `procs` lock before adopting/registering anything — so a
/// teardown or re-stream that lands mid-chain can never leave an orphan ffmpeg streaming
/// the host's screen into a dead session, and a recycled OS pid can never make a stale
/// chain adopt (and kill) the NEXT stream's healthy encoder.
pub type ProcEpoch = Arc<std::sync::atomic::AtomicU64>;

/// Kill + reap every tracked child of this session and invalidate any in-flight encode
/// fallback chain. The epoch bump happens UNDER the `procs` lock, which is the same lock
/// the chain takes to register a child — that ordering is what makes "drain, then the
/// chain spawns one more" impossible.
pub fn drain_procs(procs: &Arc<Mutex<Vec<Child>>>, epoch: &ProcEpoch) {
	let mut g = procs.lock().unwrap();
	epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
	for mut child in g.drain(..) {
		let _ = child.kill();
		// wait() right after kill reaps the zombie (Unix does not auto-reap).
		let _ = child.wait();
	}
}

/// Spawn the stream-encode ffmpeg with a runtime HEALTH WATCHDOG and automatic encoder
/// fallback. `candidates` is the ordered (encoder, capture) preference list; each is
/// spawned via `mk_args` and watched: a child that exits, or produces no ENCODED FRAME
/// within `ENC_HEALTH_DEADLINE`, is killed and the next candidate tried. Name/probe
/// detection can never be fully trusted (an encoder can be listed yet unable to init on
/// THIS GPU, and a probe can false-fail on a hybrid box) — watching the real encode
/// child is the only signal that is authoritative on every machine. Runs on its own
/// thread so StartStream returns immediately and the stream self-heals in the
/// background. `on_settled(encoder, capture)` fires once a candidate proves healthy; `on_failed()`
/// fires when every candidate died.
///
/// `epoch`/`epoch_at_spawn` bind the chain to ONE stream generation: every candidate is
/// registered under the `procs` lock only while the epoch still matches, and the watchdog
/// bails the moment it doesn't. Without that, a teardown/re-stream landing between two
/// candidates would leave a screen-capturing ffmpeg alive with nobody tracking it.
pub fn spawn_encode_with_fallback(
	procs: &Arc<Mutex<Vec<Child>>>,
	epoch: &ProcEpoch,
	epoch_at_spawn: u64,
	program: &str,
	candidates: Vec<(HwEncoder, CaptureMethod)>,
	mk_args: impl Fn(HwEncoder, CaptureMethod) -> Vec<String> + Send + 'static,
	on_ms: impl Fn(f32) + Send + Sync + Clone + 'static,
	on_settled: impl Fn(HwEncoder, CaptureMethod) + Send + 'static,
	on_failed: impl FnOnce() + Send + 'static,
) {
	use std::sync::atomic::Ordering;
	let procs = procs.clone();
	let epoch = epoch.clone();
	let program = program.to_string();
	std::thread::spawn(move || {
		let total = candidates.len();
		for (i, (enc, cap)) in candidates.into_iter().enumerate() {
			// Cheap pre-check; the authoritative one is under the lock after the spawn.
			if epoch.load(Ordering::SeqCst) != epoch_at_spawn {
				return;
			}
			let args = mk_args(enc, cap);
			let mut cmd = std::process::Command::new(&program);
			// Global options — must precede everything else on the command line.
			cmd.args(["-nostats", "-progress", "pipe:2"]);
			cmd.args(&args);
			cmd.stderr(std::process::Stdio::piped());
			no_window(&mut cmd);
			#[cfg(target_os = "linux")]
			die_with_parent(&mut cmd);
			let mut child = match cmd.spawn() {
				Ok(c) => c,
				Err(e) => {
					tracing::warn!(encoder = ?enc, capture = ?cap, error = %e, "encode ffmpeg failed to spawn — trying next candidate");
					continue;
				}
			};
			#[cfg(windows)]
			crate::job::assign(&child);
			// The encoder child: ABOVE_NORMAL class + no EcoQoS on Windows (it ran at NORMAL next
			// to the game it streams), best-effort nice -5 on Unix (pulsar-prio::boost_child).
			pulsar_prio::boost_child(&child);
			// First `-progress` tick with frame >= 1 = the encoder initialized AND is
			// emitting frames. `frame=0` ticks are NOT proof of life: ffmpeg's progress
			// blocks are wall-clock-paced off the transcode loop, so an encoder that
			// accepts input but never outputs (wedged HW session) prints frame=0 forever.
			let ticked = Arc::new(std::sync::atomic::AtomicBool::new(false));
			// Rolling tail of NON-progress stderr lines: this is exactly the ffmpeg error
			// text that was silently discarded before (the "dead stream with no trace" bug).
			let errtail = Arc::new(Mutex::new(std::collections::VecDeque::<String>::new()));
			if let Some(stderr) = child.stderr.take() {
				let ticked = ticked.clone();
				let errtail = errtail.clone();
				let on_ms = on_ms.clone();
				std::thread::spawn(move || {
					use std::io::BufRead;
					let reader = std::io::BufReader::new(stderr);
					let mut last: Option<(u64, std::time::Instant)> = None;
					for line in reader.lines() {
						let Ok(line) = line else { break };
						if let Some(v) = line.strip_prefix("frame=") {
							let Ok(frame) = v.trim().parse::<u64>() else {
								continue;
							};
							if frame >= 1 {
								ticked.store(true, std::sync::atomic::Ordering::Relaxed);
							}
							let now = std::time::Instant::now();
							if let Some((f0, t0)) = last {
								let df = frame.saturating_sub(f0);
								if df > 0 {
									let ms =
										now.duration_since(t0).as_secs_f32() * 1000.0 / df as f32;
									on_ms(ms);
								}
							}
							last = Some((frame, now));
						} else if !line.contains('=') || line.contains("rror") {
							// Progress blocks are `key=value` lines; keep everything else
							// (banner-suppressed builds only emit real diagnostics here).
							let mut t = errtail.lock().unwrap();
							if t.len() >= 14 {
								t.pop_front();
							}
							t.push_back(line);
						}
					}
				});
			}
			let pid = child.id();
			// REGISTER under the lock, but only if this stream generation is still the live
			// one: a teardown/re-stream that drained `procs` bumped the epoch under this same
			// lock, so either we see it here and kill our own child, or the drain sees our
			// child in the vec and kills it. There is no window in between.
			{
				let mut ps = procs.lock().unwrap();
				if epoch.load(Ordering::SeqCst) != epoch_at_spawn {
					drop(ps);
					let _ = child.kill();
					let _ = child.wait();
					return;
				}
				ps.push(child);
			}
			// Watchdog: poll for the first encoded frame / an early exit / session teardown.
			let deadline = std::time::Instant::now() + ENC_HEALTH_DEADLINE;
			let mut exited = false;
			let healthy = loop {
				if ticked.load(std::sync::atomic::Ordering::Relaxed) {
					break true;
				}
				{
					let mut ps = procs.lock().unwrap();
					// Epoch first: a recycled OS pid could otherwise make us adopt (and later
					// kill) the NEXT stream's healthy child.
					if epoch.load(Ordering::SeqCst) != epoch_at_spawn {
						return;
					}
					match ps.iter_mut().find(|c| c.id() == pid) {
						// Our child is gone but the epoch stands: someone else killed it.
						None => return,
						Some(c) => {
							if matches!(c.try_wait(), Ok(Some(_))) {
								exited = true;
							}
						}
					}
				}
				if exited || std::time::Instant::now() >= deadline {
					break false;
				}
				std::thread::sleep(std::time::Duration::from_millis(100));
			};
			if healthy {
				if i > 0 {
					tracing::info!(encoder = ?enc, capture = ?cap, attempt = i + 1, "encode fallback settled on a working encoder");
				}
				on_settled(enc, cap);
				return;
			}
			// Dead candidate: kill it (if it hasn't exited already), drop it from `procs`,
			// and surface the stderr it died with.
			{
				let mut ps = procs.lock().unwrap();
				if epoch.load(Ordering::SeqCst) != epoch_at_spawn {
					return;
				}
				if let Some(pos) = ps.iter().position(|c| c.id() == pid) {
					let mut c = ps.remove(pos);
					let _ = c.kill();
					let _ = c.wait();
				} else {
					// Someone else killed it — stop quietly.
					return;
				}
			}
			let tail: Vec<String> = errtail.lock().unwrap().iter().cloned().collect();
			tracing::warn!(
				encoder = ?enc,
				capture = ?cap,
				attempt = i + 1,
				total,
				exited,
				stderr = %tail.join(" | "),
				"encode ffmpeg produced no frames — trying next candidate"
			);
		}
		tracing::error!("all encode candidates failed — no video stream for this session");
		on_failed();
	});
}

/// A host game/app, as sent from the UI's games store.
#[derive(Clone, Deserialize)]
pub struct HostGame {
	pub id: String,
	pub title: String,
	#[serde(rename = "type")]
	pub kind: String,
	#[serde(default)]
	pub path: String,
	#[serde(default)]
	pub args: String,
	#[serde(default)]
	pub command: String,
	/// Optional cover image (data URL or http URL) sent to clients on the game card.
	#[serde(default)]
	pub image: String,
	#[serde(rename = "cmdStart", default)]
	pub cmd_start: String,
	#[allow(dead_code)]
	#[serde(rename = "cmdStop", default)]
	pub cmd_stop: String,
	/// Same-host co-op: named handles (mutex/event/semaphore, comma-separated, substring match)
	/// that keep a second copy from starting; renamed per copy (see coop.rs).
	#[serde(rename = "coopMutexes", default)]
	pub coop_mutexes: String,
	/// Same-host co-op: give every extra copy its own user-profile / AppData folder.
	#[serde(rename = "coopProfile", default)]
	pub coop_profile: bool,
}

/// Grab ONE live frame of the host's screen as a small JPEG `data:` URL — the cover for
/// the built-in "Desktop" game card, so the client shows what it would stream right now.
/// Native first (`desk_thumb`: GDI / XGetImage / screencapture), 480px wide; only if that
/// fails, the ffmpeg CLI's screen-capture input (gdigrab/x11grab/avfoundation), when one is
/// installed ([`ffmpeg_runs`]).
/// Best-effort: returns `None` on any failure (headless/no display/timeout) so the client just
/// falls back to an icon. Bounded to a few seconds so a wedged grab never stalls the
/// games-list reply.
pub fn desktop_thumb_data_url(ffmpeg: &str) -> Option<String> {
	// Wayland: `x11grab` of the rootless Xwayland root only ever captures BLACK, and
	// worse, it blocks up to the deadline below. This runs SYNCHRONOUSLY inside
	// `serve_with`'s message loop (the games() provider), so a blocking grab stalls
	// the whole session — long enough that a client's `request_games` (3 s patience)
	// times out and the games fetch appears to hang. There's no usable Wayland
	// screenshot here anyway, so skip it fast and let the Desktop card show its icon.
	#[cfg(target_os = "linux")]
	if pulsar_core::capture::is_wayland() {
		return None;
	}
	if let Some(jpg) = crate::desk_thumb::grab_jpeg() {
		return Some(crate::avatar::data_url(&jpg));
	}
	if !ffmpeg_runs(ffmpeg) {
		return None;
	}
	let tmp = std::env::temp_dir().join("pulsar-desk-thumb.jpg");
	let mut cmd = std::process::Command::new(ffmpeg);
	cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
	#[cfg(windows)]
	cmd.args(["-f", "gdigrab", "-framerate", "1", "-i", "desktop"]);
	#[cfg(target_os = "linux")]
	{
		let disp = std::env::var("DISPLAY").unwrap_or_else(|_| ":0.0".into());
		cmd.args(["-f", "x11grab", "-framerate", "1", "-i"]).arg(disp);
	}
	#[cfg(target_os = "macos")]
	cmd.args(["-f", "avfoundation", "-framerate", "1", "-i", "1"]);
	cmd.args(["-frames:v", "1", "-vf", "scale=480:-1", "-q:v", "6"])
		.arg(&tmp);
	no_window(&mut cmd);
	cmd.stdout(std::process::Stdio::null());
	cmd.stderr(std::process::Stdio::null());
	let mut child = cmd.spawn().ok()?;
	#[cfg(windows)]
	crate::job::assign(&child);
	// Keep this UNDER the client's `request_games` per-message patience (3 s): the grab
	// runs inside serve_with's message loop, so a longer wait out-stalls the fetch.
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
	let ok = loop {
		match child.try_wait() {
			Ok(Some(st)) => break st.success(),
			Ok(None) => {
				if std::time::Instant::now() >= deadline {
					let _ = child.kill();
					let _ = child.wait();
					break false;
				}
				std::thread::sleep(std::time::Duration::from_millis(40));
			}
			Err(_) => break false,
		}
	};
	let out = if ok {
		std::fs::read(&tmp).ok().map(|jpg| crate::avatar::data_url(&jpg))
	} else {
		None
	};
	let _ = std::fs::remove_file(&tmp);
	out
}

/// Run a command through the platform shell (fire-and-forget), no console window.
pub fn spawn_shell(cmd: &str) {
	let cmd = cmd.trim();
	if cmd.is_empty() {
		return;
	}
	#[cfg(windows)]
	{
		let mut c = std::process::Command::new("cmd");
		c.args(["/C", cmd]);
		no_window(&mut c);
		let _ = c.spawn();
	}
	#[cfg(not(windows))]
	{
		let mut c = std::process::Command::new("sh");
		c.args(["-c", cmd]);
		// Linux: never hand a session-boosted nice value to a user command (pulsar-prio).
		pulsar_prio::unboost_command(&mut c);
		let _ = c.spawn();
	}
}

/// Launch a host game: its start hook, then the program/command itself. Returns the PID of
/// the launched process so the caller can resolve its top-level window for per-window (WGC)
/// capture in game mode (`None` when nothing was launched — e.g. the "Desktop" entry, which
/// streams the whole desktop). The launched process is tracked in the Windows Job Object so
/// it dies with Pulsar, exactly like before; capturing the `Child` (instead of the old
/// fire-and-forget `spawn_shell`) is what lets us read its `id()`.
///
/// For `program` we spawn the executable DIRECTLY (so the returned PID is the game's own,
/// not a `cmd.exe` wrapper's). For `command` we spawn through the shell and return the
/// shell's PID — the real program is a DESCENDANT, which `resolve_launched_window` matches
/// (it walks child PIDs). The launcher case (Steam/Epic) is also covered by that descendant
/// walk + the retry budget, since those re-parent the game into a separate child process.
pub fn launch_host_game(g: &HostGame) -> Option<u32> {
	spawn_shell(&g.cmd_start);
	match g.kind.as_str() {
		"program" if !g.path.is_empty() => spawn_program_pid(&g.path, &g.args),
		"command" if !g.command.is_empty() => spawn_shell_pid(&g.command),
		_ => None,
	}
}

/// Spawn an executable directly (no shell), no console window, tracked in the Job Object.
/// Returns its PID. `args` is a single user-entered argument string, split on whitespace
/// (best-effort — matches the old `spawn_shell(format!("\"{path}\" {args}"))` behavior
/// without a shell in the middle, so the PID we get is the program's). Fire-and-forget: the
/// `Child` handle is dropped (the Job Object owns lifetime).
fn spawn_program_pid(path: &str, args: &str) -> Option<u32> {
	let mut cmd = std::process::Command::new(path);
	for a in args.split_whitespace() {
		cmd.arg(a);
	}
	no_window(&mut cmd);
	// Linux: the game is launched from the session's async code on a boosted worker and would
	// inherit its nice value for its whole life, next to the encoder (pulsar-prio).
	pulsar_prio::unboost_command(&mut cmd);
	cmd.stdout(std::process::Stdio::null());
	cmd.stderr(std::process::Stdio::null());
	let child = cmd.spawn().ok()?;
	#[cfg(windows)]
	crate::job::assign(&child);
	let pid = child.id();
	// Drop the handle but keep the process running (Job Object owns teardown).
	std::mem::forget(child);
	Some(pid)
}

/// Couch library: start one of this machine's own games to play it HERE (no session). Unlike
/// [`launch_host_game`] the game is not put in the Job Object (it must outlive Pulsar) and no
/// session start hook runs. Errors when the entry launches nothing (the "Desktop" entry).
pub fn launch_local_game(g: &HostGame) -> Result<(), String> {
	let mut c = match g.kind.as_str() {
		"program" if !g.path.trim().is_empty() => {
			let mut c = std::process::Command::new(g.path.trim());
			for a in g.args.split_whitespace() {
				c.arg(a);
			}
			// Games often load their data relative to their own folder.
			if let Some(dir) = std::path::Path::new(g.path.trim()).parent().filter(|d| d.is_dir()) {
				c.current_dir(dir);
			}
			c
		}
		"command" if !g.command.trim().is_empty() => {
			#[cfg(windows)]
			let c = {
				let mut c = std::process::Command::new("cmd");
				c.args(["/C", g.command.trim()]);
				c
			};
			#[cfg(not(windows))]
			let c = {
				let mut c = std::process::Command::new("sh");
				c.args(["-c", g.command.trim()]);
				c
			};
			c
		}
		_ => return Err("nothing to launch".into()),
	};
	no_window(&mut c);
	pulsar_prio::unboost_command(&mut c);
	c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
	let child = c.spawn().map_err(|e| e.to_string())?;
	tracing::info!(id = %g.id, pid = child.id(), "couch: launched a local game");
	// Detached: the handle is dropped, the game keeps running.
	drop(child);
	Ok(())
}

/// Like [`spawn_shell`] but returns the shell process's PID (the launched command runs as a
/// descendant). Used for the `command` game kind, where the user's command may be a script /
/// pipeline that needs a shell. The game's window is found via the descendant-PID walk.
fn spawn_shell_pid(cmd_str: &str) -> Option<u32> {
	let cmd_str = cmd_str.trim();
	if cmd_str.is_empty() {
		return None;
	}
	#[cfg(windows)]
	let mut c = {
		let mut c = std::process::Command::new("cmd");
		c.args(["/C", cmd_str]);
		c
	};
	#[cfg(not(windows))]
	let mut c = {
		let mut c = std::process::Command::new("sh");
		c.args(["-c", cmd_str]);
		c
	};
	no_window(&mut c);
	pulsar_prio::unboost_command(&mut c); // see spawn_program_pid
	let child = c.spawn().ok()?;
	#[cfg(windows)]
	crate::job::assign(&child);
	let pid = child.id();
	std::mem::forget(child);
	Some(pid)
}

/// Poll for the top-level window of a launched game/app (Phase 2b game-mode WGC capture).
/// Games create their window asynchronously (and launchers re-parent into a child process),
/// so this retries [`pulsar_capture::find_window_for_launch`] — which matches the launched
/// PID *and its descendants* — for up to ~10 s (250 ms apart). Returns the resolved HWND as
/// an `i64` (wire/`StreamReq::window_hwnd` form) or `None` if no window appeared in time
/// (the caller then falls back to whole-desktop/monitor capture). Blocking — run it off the
/// session task (e.g. in a spawned thread that stashes the result into a per-session slot).
///
/// ## Reliability caveats
/// - Borderless-fullscreen games are found fine; a few anti-cheat / DRM titles create their
///   render window in a protected process whose windows EnumWindows can't see — those fall
///   back to monitor capture.
/// - A launcher that hands off to an ALREADY-RUNNING game instance (e.g. Steam reusing a live
///   client) spawns no new descendant, so the new window isn't tied to our PID tree → not
///   found (fallback). This is the documented honest ceiling; the explicit window-list pick
///   (`host_window_list`) is the robust path for those.
#[cfg(windows)]
pub fn resolve_launched_window(pid: u32) -> Option<i64> {
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
	loop {
		if let Some(hwnd) = pulsar_capture::find_window_for_launch(pid) {
			return Some(hwnd as i64);
		}
		if std::time::Instant::now() >= deadline {
			return None;
		}
		std::thread::sleep(std::time::Duration::from_millis(250));
	}
}

/// Linux X11 / macOS counterpart of the Windows resolver above: the largest window of the
/// launched PID or a descendant (`pulsar_core::window_capture::find_for_launch`, X window id
/// / `CGWindowID`), polled the same ~10 s. Always `None` on Wayland (no program can see
/// other programs' windows there; the client's window pick opens the portal dialog
/// instead) and on hosts without a per-window source. Untested on Linux / macOS hardware.
#[cfg(not(windows))]
pub fn resolve_launched_window(pid: u32) -> Option<i64> {
	use pulsar_core::window_capture::{backend, find_for_launch, Backend};
	if !matches!(backend(), Backend::X11 | Backend::ScreenCaptureKit) {
		return None;
	}
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
	loop {
		if let Some(id) = find_for_launch(pid) {
			return i64::try_from(id).ok();
		}
		if std::time::Instant::now() >= deadline {
			return None;
		}
		std::thread::sleep(std::time::Duration::from_millis(250));
	}
}

/// Resolve a bundled binary by name (`pulsar-render.exe`, `ffmpeg.exe`), preferring the
/// installed app's resource dir, then next to the executable (portable/`tauri dev`),
/// falling back to the bare name on PATH.
pub fn bundled_bin(app: &AppHandle, base: &str) -> String {
	let name = if cfg!(windows) {
		format!("{base}.exe")
	} else {
		base.to_string()
	};
	if let Ok(dir) = app.path().resource_dir() {
		for cand in [dir.join(&name), dir.join("resources").join(&name)] {
			if cand.is_file() {
				return cand.to_string_lossy().into_owned();
			}
		}
	}
	if let Ok(exe) = std::env::current_exe() {
		if let Some(p) = exe.parent().map(|d| d.join(&name)) {
			if p.is_file() {
				return p.to_string_lossy().into_owned();
			}
		}
	}
	base.to_string()
}

/// The ffmpeg CLI: a bundled copy if one sits in resources / next to the exe, else the
/// system's `ffmpeg` on PATH. Pulsar no longer ships one: every feature has its own native
/// path and uses ffmpeg only as a last-resort fallback — check [`ffmpeg_available`] first.
pub fn ffmpeg_bin(app: &AppHandle) -> String {
	bundled_bin(app, "ffmpeg")
}

/// Whether an ffmpeg CLI can run here (bundled or on PATH). Probed once per process
/// (`ffmpeg -version`); callers skip their ffmpeg fallback when it is false.
pub fn ffmpeg_available(app: &AppHandle) -> bool {
	static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
	*AVAILABLE.get_or_init(|| {
		let mut cmd = std::process::Command::new(ffmpeg_bin(app));
		cmd.arg("-version")
			.stdin(std::process::Stdio::null())
			.stdout(std::process::Stdio::null())
			.stderr(std::process::Stdio::null());
		#[cfg(windows)]
		{
			use std::os::windows::process::CommandExt;
			cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
		}
		let ok = cmd.status().map(|s| s.success()).unwrap_or(false);
		tracing::info!(available = ok, "ffmpeg CLI (fallback only)");
		ok
	})
}

/// Pulsar's native zero-copy video sink (Linux/RK3588 client renderer that replaces
/// mpv): rkmpp → DRM_PRIME → EGL, embedded via `--wid`. Built from
/// `scripts/pulsar-vidsink.c`; resolved next to the exe / in resources.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn vidsink_bin(app: &AppHandle) -> String {
	bundled_bin(app, "pulsar-vidsink")
}

/// Pulsar's native renderer (`pulsar-render`). On Linux: rkmpp video + egui overlay in a child
/// X11 window. On Windows: Media Foundation decode + D3D11 present in a child HWND (Moonlight-
/// style, replacing the webview WebCodecs path). On macOS: an OVERLAY-ONLY eframe window (the
/// video is the separate native mpv child until the Metal renderer phase) — same egui overlay.
/// A workspace crate, dropped next to the app exe. Resolution is path-based (bundled resources
/// dir, then next to the exe), so it is platform-agnostic.
/// The main window's display scale factor (f64 bits; 0 = unknown), kept current from the
/// window's ScaleFactorChanged events. The Linux renderer gets it as `PULSAR_UI_SCALE` so its
/// egui overlay grows with the app UI on HiDPI screens (Windows reads the DPI itself; macOS'
/// eframe gets it from winit).
static UI_SCALE_BITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn set_ui_scale(scale: f64) {
	if scale.is_finite() && scale > 0.0 {
		UI_SCALE_BITS.store(scale.to_bits(), std::sync::atomic::Ordering::Relaxed);
	}
}

pub fn ui_scale() -> Option<f64> {
	match UI_SCALE_BITS.load(std::sync::atomic::Ordering::Relaxed) {
		0 => None,
		b => Some(f64::from_bits(b)),
	}
}

#[cfg(any(unix, target_os = "windows"))]
pub fn render_bin(app: &AppHandle) -> String {
	// `PULSAR_RENDER_BIN=<path>` runs another renderer build (testing one without rebuilding
	// the app).
	if let Some(p) = std::env::var_os("PULSAR_RENDER_BIN").filter(|p| !p.is_empty()) {
		return p.to_string_lossy().into_owned();
	}
	// Rockchip boards: the generic linux-arm64 bundle also carries `pulsar-render-rkmpp`,
	// the same renderer linked against a private ffmpeg-rockchip (hardware rkmpp decode).
	#[cfg(target_os = "linux")]
	if let Some(p) = rkmpp_render_bin(app) {
		return p;
	}
	bundled_bin(app, "pulsar-render")
}

/// File name of the Rockchip renderer variant (generic linux-arm64 bundles only).
#[cfg(any(target_os = "linux", test))]
const RKMPP_RENDER: &str = "pulsar-render-rkmpp";
/// Its private library dir, next to the binary: ffmpeg-rockchip's libavcodec/libavformat/
/// libavutil and Rockchip MPP, each under its soname. Built and staged by
/// `scripts/rkmpp/build-rkmpp-render.sh` (release workflow, linux-arm64 job).
#[cfg(any(target_os = "linux", test))]
const RKMPP_LIB_DIR: &str = "pulsar-rkmpp";

/// Kernel device nodes of the Rockchip MPP decoder: `mpp_service` on the vendor kernels
/// (RK3588/RK356x, 4.19 / 5.10 / 6.1), `vpu_service` / `vpu-service` on older vendor kernels
/// (the names MPP's own `osal/mpp_runtime.c` looks for). Mainline kernels have none of them
/// (their hantro/rkvdec drivers are V4L2), and MPP cannot use those.
#[cfg(target_os = "linux")]
const RKMPP_DEVICES: [&str; 3] = ["/dev/mpp_service", "/dev/vpu_service", "/dev/vpu-service"];

/// `PULSAR_RKMPP_RENDER`: `0`/`off`/`false` never uses the Rockchip renderer, `1`/`on`/`true`
/// uses it whenever it is bundled (skips the device check and the probe), anything else
/// (unset) is auto.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum RkmppMode {
	Off,
	Force,
	Auto,
}

#[cfg(any(target_os = "linux", test))]
fn rkmpp_mode(var: Option<&str>) -> RkmppMode {
	match var.map(str::trim) {
		Some("0") | Some("off") | Some("false") => RkmppMode::Off,
		Some("1") | Some("on") | Some("true") => RkmppMode::Force,
		_ => RkmppMode::Auto,
	}
}

/// Did the Rockchip renderer's `--probe` find an MPP decoder that works here? True when at
/// least one codec landed on a zero-copy hardware decoder named `*_rkmpp`. Anything else
/// (no device access, a broken bundle, unparseable output) keeps the generic renderer, so a
/// board where MPP does not work behaves exactly as before.
#[cfg(any(target_os = "linux", test))]
fn rkmpp_probe_ok(probe_stdout: &str) -> bool {
	let Ok(v) = serde_json::from_str::<serde_json::Value>(probe_stdout.trim()) else {
		return false;
	};
	v.as_array().is_some_and(|arr| {
		arr.iter().any(|e| {
			e["ok"].as_bool() == Some(true)
				&& e["tier"].as_str() == Some("hw-zerocopy")
				&& e["decoder"].as_str().is_some_and(|d| d.ends_with("_rkmpp"))
		})
	})
}

/// Parse `PULSAR_PREFER_SYSTEM_FFMPEG`: `Some(true)` for `1`/`on`/`true`, `Some(false)` for
/// `0`/`off`/`false`, `None` (auto) otherwise.
#[cfg(any(target_os = "linux", test))]
fn prefer_system_ffmpeg(var: Option<&str>) -> Option<bool> {
	match var.map(str::trim) {
		Some("0") | Some("off") | Some("false") => Some(false),
		Some("1") | Some("on") | Some("true") => Some(true),
		_ => None,
	}
}

/// The once-per-run renderer decision on Linux (see [`rkmpp_choice`]).
#[cfg(target_os = "linux")]
struct RkmppChoice {
	/// The Rockchip variant to run instead of `pulsar-render`.
	variant: Option<String>,
	/// `(binary, --probe stdout)` of the renderer that WILL run, when the decision already
	/// probed it — `caps::probe_decoders` reuses it instead of spawning the same probe again.
	probe: Option<(String, String)>,
}

/// Run `bin --probe` the way the app runs the renderer (same lib env, 15 s cap). `None` when
/// it could not run or timed out.
#[cfg(target_os = "linux")]
fn run_render_probe(bin: &str) -> Option<String> {
	let mut cmd = std::process::Command::new(bin);
	cmd.arg("--probe").stderr(std::process::Stdio::null());
	apply_render_lib_env(&mut cmd);
	match crate::caps::output_within(cmd, std::time::Duration::from_secs(15)) {
		Ok(o) => Some(String::from_utf8_lossy(&o.stdout).into_owned()),
		Err(e) => {
			tracing::warn!(%bin, err = %e, "renderer: --probe did not complete");
			None
		}
	}
}

/// Which renderer runs on Linux, decided once per app run. The Rockchip variant runs only
/// when ALL of these hold (Auto, the default):
///   1. it is bundled (generic linux-arm64 bundles; not x64, the Orange Pi image's `.deb`,
///      dev builds);
///   2. an MPP device node exists;
///   3. `PULSAR_PREFER_SYSTEM_FFMPEG` is not explicitly on — the user asked for the generic
///      renderer on the board's own ffmpeg;
///   4. the GENERIC renderer's `--probe` (with its usual lib env, so a system libavcodec58
///      with rkmpp counts) puts NO codec on a zero-copy `*_rkmpp` decoder — a setup that
///      already decodes on rkmpp is never switched to the private stack;
///   5. the variant's own `--probe` does (see [`rkmpp_probe_ok`]).
///
/// Whichever probe decided is kept for the caps probe, so startup probes at most twice (the
/// generic renderer, then the variant) — the same as before the variant existed plus one.
/// A transient failure (decoder busy at startup) keeps the generic renderer for this run.
#[cfg(target_os = "linux")]
fn rkmpp_choice(app: &AppHandle) -> &'static RkmppChoice {
	static CHOICE: std::sync::OnceLock<RkmppChoice> = std::sync::OnceLock::new();
	CHOICE.get_or_init(|| {
		let none = RkmppChoice { variant: None, probe: None };
		let mode = rkmpp_mode(std::env::var("PULSAR_RKMPP_RENDER").ok().as_deref());
		if mode == RkmppMode::Off {
			return none;
		}
		let bin = bundled_bin(app, RKMPP_RENDER);
		if !std::path::Path::new(&bin).is_file() {
			return none; // not bundled (x64, opi5 .deb, dev build): `bundled_bin` gave the bare name
		}
		if mode == RkmppMode::Force {
			tracing::info!(%bin, "renderer: Rockchip variant forced (PULSAR_RKMPP_RENDER)");
			return RkmppChoice { variant: Some(bin), probe: None };
		}
		if !RKMPP_DEVICES.iter().any(|d| std::path::Path::new(d).exists()) {
			return none;
		}
		if prefer_system_ffmpeg(std::env::var("PULSAR_PREFER_SYSTEM_FFMPEG").ok().as_deref()) == Some(true) {
			tracing::info!("renderer: PULSAR_PREFER_SYSTEM_FFMPEG set — keeping pulsar-render on the system ffmpeg");
			return none;
		}
		let generic = bundled_bin(app, "pulsar-render");
		let generic_probe = run_render_probe(&generic);
		let keep_generic = |why: &str| {
			tracing::info!(reason = why, "renderer: keeping pulsar-render");
			RkmppChoice {
				variant: None,
				probe: generic_probe.clone().map(|out| (generic.clone(), out)),
			}
		};
		if generic_probe.as_deref().is_some_and(rkmpp_probe_ok) {
			return keep_generic("it already decodes on rkmpp (system ffmpeg)");
		}
		let variant_probe = run_render_probe(&bin).unwrap_or_default();
		if rkmpp_probe_ok(&variant_probe) {
			tracing::info!(%bin, probe = %variant_probe.trim(), "renderer: Rockchip MPP variant selected");
			RkmppChoice { variant: Some(bin.clone()), probe: Some((bin, variant_probe)) }
		} else {
			tracing::warn!(%bin, probe = %variant_probe.trim(), "renderer: MPP device present but the Rockchip variant found no working rkmpp decoder");
			keep_generic("the variant found no working rkmpp decoder")
		}
	})
}

#[cfg(target_os = "linux")]
fn rkmpp_render_bin(app: &AppHandle) -> Option<String> {
	rkmpp_choice(app).variant.clone()
}

/// The `--probe` stdout of `render` (what [`render_bin`] returned) when the renderer choice
/// already ran exactly that probe this run, so the caps probe does not repeat it.
pub fn cached_render_probe(app: &AppHandle, render: &str) -> Option<String> {
	#[cfg(target_os = "linux")]
	{
		let (bin, out) = rkmpp_choice(app).probe.as_ref()?;
		return (bin == render).then(|| out.clone());
	}
	#[cfg(not(target_os = "linux"))]
	{
		let _ = (app, render);
		None
	}
}

/// The private lib dir a Rockchip renderer binary loads its ffmpeg-rockchip + MPP from, when
/// `program` is that variant (by file name, so a `PULSAR_RENDER_BIN` copy works too).
#[cfg(any(target_os = "linux", test))]
fn rkmpp_lib_dir(program: &std::ffi::OsStr) -> Option<std::path::PathBuf> {
	let p = std::path::Path::new(program);
	if p.file_name()? != RKMPP_RENDER {
		return None;
	}
	Some(p.parent()?.join(RKMPP_LIB_DIR))
}

/// Make a `pulsar-render` child resolve the HOST's system ffmpeg instead of the one
/// bundled in the AppImage, when the bundle's ffmpeg lacks the SoC hardware decoder
/// the system has. Apply to EVERY `pulsar-render` invocation on Linux — the real
/// renderer AND the `--probe` (so capability negotiation + the overlay HUD report the
/// decoder that will actually run).
///
/// Why: the Linux AppImage bundles a GENERIC ffmpeg (no `h264_rkmpp`/`hevc_rkmpp`) and
/// `AppRun` puts its libs first on `LD_LIBRARY_PATH`, shadowing the Pi's Rockchip
/// ffmpeg. `pulsar-render`'s tiered decoder selection then finds NO DRM_PRIME hardware
/// decoder among the bundled libs and falls to Tier-2 software decode — the RK3588
/// appliance silently software-decodes H.265 (high CPU, capped fps). Prepending the
/// host's multiarch lib dir makes the loader resolve the system `libav*` (which pull in
/// `librockchip_mpp`/`librga`) ahead of the bundled set, restoring zero-copy `rkmpp`.
///
/// Gated so it can only ever help: auto-on only when running inside an AppImage
/// (`APPDIR` set) AND a Rockchip decode device (`/dev/mpp_service`) is present AND the
/// host actually ships a matching `libavcodec.so.58`. `PULSAR_PREFER_SYSTEM_FFMPEG=1`
/// forces it on (other SoCs); `=0` forces it off. No-op on non-Linux and on x86
/// desktops without the device, so behaviour is unchanged everywhere else.
/// Auto-offload the video renderer to the NVIDIA GPU on Optimus/PRIME laptops — the
/// built-in equivalent of prefixing `prime-run`, so the user never has to. Without it the
/// renderer runs on the integrated GPU, where VAAPI is frequently unavailable AND a
/// CUDA/NVDEC-decoded frame can't be presented on the iGPU's GL context → black video (the
/// exact symptom on a laptop connected to a Windows host). Sets precisely what `prime-run`
/// sets. No-op when: the NVIDIA kernel module isn't loaded (AMD/Intel-only host — setting
/// `__GLX_VENDOR_LIBRARY_NAME=nvidia` there would BREAK GL), or the app was already launched
/// under `prime-run` (respect the explicit choice). On a single-NVIDIA host it's harmless
/// (offload to the only/primary GPU).
#[cfg(target_os = "linux")]
pub fn apply_nvidia_prime_env(cmd: &mut std::process::Command) {
	if std::env::var_os("__NV_PRIME_RENDER_OFFLOAD").is_some() {
		return; // already under prime-run
	}
	if !std::path::Path::new("/proc/driver/nvidia/version").exists() {
		return; // no NVIDIA driver loaded → not a PRIME/NVIDIA host
	}
	cmd.env("__NV_PRIME_RENDER_OFFLOAD", "1");
	cmd.env("__GLX_VENDOR_LIBRARY_NAME", "nvidia");
	cmd.env("__VK_LAYER_NV_optimus", "NVIDIA_only");
}

#[cfg(not(target_os = "linux"))]
#[cfg_attr(windows, allow(dead_code))] // only the Linux/macOS player spawners call it
pub fn apply_nvidia_prime_env(_cmd: &mut std::process::Command) {}

pub fn apply_render_lib_env(cmd: &mut std::process::Command) {
	#[cfg(target_os = "linux")]
	{
		// The Rockchip renderer variant brings its OWN libav* (ffmpeg-rockchip, other sonames
		// than the bundle's) + MPP: its private dir goes first, and neither the host's system
		// ffmpeg nor the AppImage's generic libav must shadow it. Its RUNPATH says the same,
		// but linuxdeploy rewrites RUNPATHs inside the AppImage, so this is what counts.
		if let Some(dir) = rkmpp_lib_dir(cmd.get_program()) {
			let mut dirs = vec![dir.into_os_string()];
			if let Some(cur) = std::env::var_os("LD_LIBRARY_PATH").filter(|v| !v.is_empty()) {
				dirs.push(cur);
			}
			cmd.env("LD_LIBRARY_PATH", dirs.join(std::ffi::OsStr::new(":")));
			return;
		}
		let appdir = std::env::var_os("APPDIR").filter(|d| !d.is_empty());
		let mut dirs: Vec<std::ffi::OsString> = Vec::new();
		let bundled_lib = appdir.as_ref().map(|d| std::path::Path::new(d).join("usr/lib"));
		let bundles = |so: &str| bundled_lib.as_ref().is_some_and(|l| l.join(so).exists());
		let prefer_system = prefer_system_ffmpeg(std::env::var("PULSAR_PREFER_SYSTEM_FFMPEG").ok().as_deref())
			// Auto: the documented RK3588 appliance case — inside an AppImage, on a
			// Rockchip SoC, where the bundled ffmpeg is the rkmpp-less generic build. Not for a
			// renderer built on GStreamer (no libavcodec in the bundle): the system's folder in
			// front would only put its libgstreamer under the bundle's plugins.
			.unwrap_or_else(|| {
				bundles("libavcodec.so.58") && std::path::Path::new("/dev/mpp_service").exists()
			});
		if prefer_system {
			// Debian/Ubuntu multiarch layout. The soname (`.58`) must match the ffmpeg major
			// `pulsar-render` is linked against (ffmpeg-sys-next); if the host has a different
			// major the guard fails and this stays a safe no-op (bundled libs are kept).
			let sysdir = format!("/usr/lib/{}-linux-gnu", std::env::consts::ARCH);
			if std::path::Path::new(&format!("{sysdir}/libavcodec.so.58")).exists() {
				dirs.push(sysdir.into());
			}
		}
		// AppImage: linuxdeploy gives the sidecar (usr/lib/Pulsar/resources/) a bare `$ORIGIN`
		// RUNPATH, so without this its libraries (GStreamer 1.20; libav*.58 in a libav build)
		// resolve from the HOST — another version or none at all, and the renderer dies at load
		// (black viewer).
		if bundles("libgstreamer-1.0.so.0") || bundles("libavcodec.so.58") {
			dirs.extend(bundled_lib.map(|l| l.into_os_string()));
		}
		if dirs.is_empty() {
			return;
		}
		if let Some(cur) = std::env::var_os("LD_LIBRARY_PATH").filter(|v| !v.is_empty()) {
			dirs.push(cur);
		}
		cmd.env("LD_LIBRARY_PATH", dirs.join(std::ffi::OsStr::new(":")));
	}
	#[cfg(not(target_os = "linux"))]
	{
		let _ = cmd;
	}
}

/// The main Tauri window's native HWND (Windows) as a u64, so `pulsar-render` can create its
/// D3D11 child window under it via `--wid` (the Win32 analogue of Linux's `render::window_xid`).
/// None before the window exists.
#[cfg(target_os = "windows")]
pub fn window_hwnd(app: &AppHandle) -> Option<u64> {
	let w = app.get_webview_window("main")?;
	w.hwnd().ok().map(|h| h.0 as u64)
}

/// macOS: the main window's `windowNumber`, which `pulsar-render` keeps its video panel over
/// (`--wid`; macOS has no cross-process child windows — see pulsar-render's `mac/window.rs`).
#[cfg(target_os = "macos")]
pub fn window_hwnd(app: &AppHandle) -> Option<u64> {
	window_number(&app.get_webview_window("main")?)
}

/// The handle `pulsar-render` embeds into for `w`: the HWND on Windows, the `windowNumber` on
/// macOS (`--wid` / `reparent`).
#[cfg(any(windows, target_os = "macos"))]
pub fn render_parent(w: &tauri::WebviewWindow) -> Option<u64> {
	#[cfg(windows)]
	{
		w.hwnd().ok().map(|h| h.0 as u64)
	}
	#[cfg(target_os = "macos")]
	{
		window_number(w)
	}
}

#[cfg(target_os = "macos")]
fn window_number(w: &tauri::WebviewWindow) -> Option<u64> {
	let ptr = w.ns_window().ok()? as usize;
	if ptr == 0 {
		return None;
	}
	let read = move || -> isize {
		// SAFETY: tauri hands out the live NSWindow (kept alive by the window we were given);
		// `windowNumber` is a plain NSInteger getter, called on the main thread.
		unsafe { objc2::msg_send![&*(ptr as *mut objc2::runtime::AnyObject), windowNumber] }
	};
	// AppKit wants the main thread. Sync commands already run there; elsewhere hop over.
	let n = if objc2::MainThreadMarker::new().is_some() {
		read()
	} else {
		let (tx, rx) = std::sync::mpsc::channel();
		w.run_on_main_thread(move || {
			let _ = tx.send(read());
		})
		.ok()?;
		rx.recv_timeout(std::time::Duration::from_secs(2)).ok()?
	};
	(n > 0).then_some(n as u64)
}

/// Probe results as the hardware report gets them. No encoder runs here.
#[cfg(test)]
mod report_line_tests {
	use super::{gst_outcome, mf_report_lines, VENDOR_AMD};
	use crate::hw_report::Outcome;
	use pulsar_capture::{Codec, MfProbe};
	use pulsar_core::pipeline::VCodec;

	fn of<'a>(lines: &'a [(&'static str, String, VCodec, Outcome)], family: &str, c: VCodec) -> Vec<(&'a str, &'a Outcome)> {
		lines.iter().filter(|l| l.0 == family && l.2 == c).map(|l| (l.1.as_str(), &l.3)).collect()
	}

	#[test]
	fn a_media_foundation_gpu_is_under_its_vendor_and_the_generic_family() {
		let gpu = || vec![(Codec::H264, MfProbe::Ok), (Codec::H265, MfProbe::Refused("output type: 0x80070057".into())), (Codec::Av1, MfProbe::NoEncoder)];
		let l = mf_report_lines(Some(&[(VENDOR_AMD, gpu()), (VENDOR_AMD, gpu())]));
		assert_eq!(of(&l, "amf", VCodec::H264), [("native, AMD GPU", &Outcome::Ok), ("native, AMD GPU 2", &Outcome::Ok)]);
		assert_eq!(of(&l, "mediafoundation", VCodec::H265)[0].1, &Outcome::Failed("output type: 0x80070057".into()));
		assert!(matches!(of(&l, "amf", VCodec::Av1)[0].1, Outcome::Failed(_)));
		assert_eq!(of(&l, "qsv", VCodec::H264), [("native", &Outcome::Skipped("no Intel GPU".into()))]);
	}

	#[test]
	fn what_was_not_tested_does_not_count_as_failed() {
		// A Snapdragon: its AV1 encoder is never opened.
		let l = mf_report_lines(Some(&[(0x4D4F_4351, vec![(Codec::H264, MfProbe::Ok), (Codec::Av1, MfProbe::Off)])]));
		assert_eq!(of(&l, "mediafoundation", VCodec::H264), [("native, Qualcomm GPU", &Outcome::Ok)]);
		assert!(matches!(of(&l, "mediafoundation", VCodec::Av1)[0].1, Outcome::Skipped(_)));
		// Only NVIDIA here.
		assert!(mf_report_lines(Some(&[])).iter().all(|l| matches!(l.3, Outcome::Skipped(_))));
		assert!(mf_report_lines(None).iter().all(|l| matches!(l.3, Outcome::Failed(_))));
	}

	#[test]
	fn a_gstreamer_family_names_every_element_that_failed() {
		let failed = ["vah264lpenc: no HuC".to_string(), "vah264enc: No profile.".to_string()];
		assert_eq!(gst_outcome(true, &failed[..1], false), Outcome::Ok);
		assert_eq!(gst_outcome(false, &failed, true), Outcome::Failed("vah264lpenc: no HuC; vah264enc: No profile.".into()));
		assert!(matches!(gst_outcome(false, &[], true), Outcome::Skipped(w) if w.contains("too old")));
		assert!(matches!(gst_outcome(false, &[], false), Outcome::Skipped(w) if w.contains("not installed")));
	}

	#[cfg(any(windows, target_os = "linux"))]
	#[test]
	fn no_nvidia_gpu_or_driver_is_not_a_failure() {
		use super::nvenc_outcome;
		for e in ["no NVIDIA adapter found for NVENC", "no CUDA device", "libcuda.so.1: cannot open shared object file"] {
			assert!(matches!(nvenc_outcome(Codec::H264, &[], Some(e)), Outcome::Skipped(_)), "{e}");
		}
		assert_eq!(nvenc_outcome(Codec::H264, &[], Some("cuInit: CUDA error 999")), Outcome::Failed("cuInit: CUDA error 999".into()));
	}
}

/// Shell one-liners stand in for ffmpeg / gst-launch: no encoder runs here.
#[cfg(test)]
mod probe_run_tests {
	#[test]
	fn no_family_is_probed_on_an_os_it_cannot_exist_on() {
		use super::{exists_on, HwEncoder as E};
		let on = |os| {
			[E::Nvenc, E::Amf, E::Qsv, E::Vulkan, E::Software, E::Vaapi, E::Rkmpp, E::VideoToolbox, E::MediaFoundation]
				.map(|e| exists_on(e, os))
		};
		assert_eq!(on("windows"), [true, true, true, true, true, false, false, false, true]);
		assert_eq!(on("linux"), [true, true, true, true, true, true, true, false, false]);
		assert_eq!(on("macos"), [true, true, true, true, true, false, false, true, false]);
	}

	use super::probe_run;
	use std::process::{Command, Stdio};
	use std::time::{Duration, Instant};

	fn shell(windows: &str, unix: &str) -> Command {
		let mut c = if cfg!(windows) { Command::new("cmd") } else { Command::new("sh") };
		c.args(if cfg!(windows) { ["/C", windows] } else { ["-c", unix] });
		c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
		c
	}

	#[test]
	fn a_failed_probe_gives_its_first_error_line() {
		let c = shell("echo no such encoder 1>&2 & echo more 1>&2 & exit 1", "echo no such encoder >&2; echo more >&2; exit 1");
		assert_eq!(probe_run(c, Some(Duration::from_secs(15))).unwrap_err().trim(), "no such encoder");
	}

	#[test]
	fn a_working_probe_and_a_silent_failure() {
		// Warnings do not make a probe fail.
		assert_eq!(probe_run(shell("echo hm 1>&2 & exit 0", "echo hm >&2"), None), Ok(()));
		assert!(probe_run(shell("exit 3", "exit 3"), None).unwrap_err().contains('3'));
		assert!(probe_run(Command::new("pulsar-no-such-tool"), None).unwrap_err().starts_with("did not start"));
	}

	#[test]
	fn a_stuck_probe_is_left_after_the_limit() {
		let started = Instant::now();
		let c = shell("ping -n 6 127.0.0.1", "sleep 5");
		assert!(probe_run(c, Some(Duration::from_secs(1))).unwrap_err().starts_with("no answer within 1 s"));
		assert!(started.elapsed() < Duration::from_secs(4));
	}
}

#[cfg(test)]
mod display_pick_tests {
	use super::{avfoundation_screen, display_label, wayland_followed, wayland_wants_repick, WaylandPick};

	#[test]
	fn avfoundation_screen_names_and_clamps() {
		assert_eq!(avfoundation_screen(0, 2), "Capture screen 0");
		assert_eq!(avfoundation_screen(1, 2), "Capture screen 1");
		// A monitor that went away since the client picked it: the last one present.
		assert_eq!(avfoundation_screen(5, 2), "Capture screen 1");
		assert_eq!(avfoundation_screen(3, 0), "Capture screen 0");
	}

	#[test]
	fn wayland_repicks_only_for_a_new_request() {
		let pick = |requested, picked| WaylandPick { requested: Some(requested), picked };
		// Asked for 0, streams 0; now 1 is asked for: ask the host person again.
		assert!(wayland_wants_repick(1, pick(0, Some(0)), 2));
		// Same monitor again: restore silently.
		assert!(!wayland_wants_repick(0, pick(0, Some(0)), 2));
		// Asked for 1, the host person picked 0: re-streams of the same request (reconnect,
		// codec / ABR restart) must NOT re-open the dialog.
		assert!(!wayland_wants_repick(1, pick(1, Some(0)), 2));
		// ... nor a request that follows the client to what is streamed.
		assert!(!wayland_wants_repick(0, pick(1, Some(0)), 3));
		// A really new request does.
		assert!(wayland_wants_repick(2, pick(1, Some(0)), 3));
		// Nothing answered yet, unknown streamed monitor or a single monitor: keep the token.
		assert!(!wayland_wants_repick(1, WaylandPick::default(), 2));
		assert!(!wayland_wants_repick(1, pick(0, None), 2));
		assert!(!wayland_wants_repick(1, pick(0, Some(0)), 1));
		// A remembered share streams 1 although the client asked for 0. Its requests on the way
		// change nothing; once it followed, 0 is a new request and opens the picker.
		let mut p = pick(0, Some(1));
		assert!(!wayland_followed(0, &mut p));
		assert!(!wayland_wants_repick(0, p, 2));
		assert!(wayland_followed(1, &mut p));
		assert!(!wayland_wants_repick(1, p, 2));
		assert!(wayland_wants_repick(0, p, 2));
		assert!(!wayland_followed(1, &mut pick(1, None)));
	}

	#[test]
	fn nameless_monitors_get_localized_labels() {
		assert_eq!(display_label(" DELL U2720Q ", false, 0, "Dahili ekran", "Ekran {n}"), "DELL U2720Q");
		assert_eq!(display_label("", true, 0, "Dahili ekran", "Ekran {n}"), "Dahili ekran");
		assert_eq!(display_label("", false, 1, "Dahili ekran", "Ekran {n}"), "Ekran 2");
	}
}

#[cfg(test)]
mod rkmpp_render_tests {
	use super::{prefer_system_ffmpeg, rkmpp_lib_dir, rkmpp_mode, rkmpp_probe_ok, RkmppMode};

	#[test]
	fn prefer_system_parses_the_override() {
		assert_eq!(prefer_system_ffmpeg(None), None);
		assert_eq!(prefer_system_ffmpeg(Some("")), None);
		assert_eq!(prefer_system_ffmpeg(Some("auto")), None);
		for on in ["1", "on", "true", " 1 "] {
			assert_eq!(prefer_system_ffmpeg(Some(on)), Some(true), "{on:?}");
		}
		for off in ["0", "off", "false"] {
			assert_eq!(prefer_system_ffmpeg(Some(off)), Some(false), "{off:?}");
		}
	}

	#[test]
	fn mode_parses_the_override() {
		assert_eq!(rkmpp_mode(None), RkmppMode::Auto);
		assert_eq!(rkmpp_mode(Some("")), RkmppMode::Auto);
		assert_eq!(rkmpp_mode(Some("auto")), RkmppMode::Auto);
		for off in ["0", "off", "false", " 0 "] {
			assert_eq!(rkmpp_mode(Some(off)), RkmppMode::Off, "{off:?}");
		}
		for on in ["1", "on", "true"] {
			assert_eq!(rkmpp_mode(Some(on)), RkmppMode::Force, "{on:?}");
		}
	}

	#[test]
	fn probe_needs_a_working_rkmpp_zero_copy_decoder() {
		// RK3588 with MPP access: HEVC/H.264/AV1 on rkmpp.
		let board = r#"[{"codec":"h264","ok":true,"decoder":"h264_rkmpp","tier":"hw-zerocopy","hw":true,"zero_copy":true,"incompatible_with":[]},{"codec":"h265","ok":true,"decoder":"hevc_rkmpp","tier":"hw-zerocopy","hw":true,"zero_copy":true,"incompatible_with":["nvenc"]},{"codec":"av1","ok":true,"decoder":"av1_rkmpp","tier":"hw-zerocopy","hw":true,"zero_copy":true,"incompatible_with":[]}]"#;
		assert!(rkmpp_probe_ok(board));
		// One codec is enough (RK356x: no AV1 block).
		let rk3566 = r#"[{"codec":"h264","ok":true,"decoder":"h264_rkmpp","tier":"hw-zerocopy","hw":true,"zero_copy":true,"incompatible_with":[]},{"codec":"av1","ok":false}]"#;
		assert!(rkmpp_probe_ok(rk3566));
		// MPP device present but unusable (no permission, mainline kernel): software only.
		let sw = r#"[{"codec":"h264","ok":true,"decoder":"h264","tier":"software","hw":false,"zero_copy":false,"incompatible_with":[]},{"codec":"h265","ok":true,"decoder":"hevc","tier":"software","hw":false,"zero_copy":false,"incompatible_with":[]},{"codec":"av1","ok":false}]"#;
		assert!(!rkmpp_probe_ok(sw));
		// Another zero-copy SoC decoder is not a reason to swap renderers.
		let v4l2 = r#"[{"codec":"h264","ok":true,"decoder":"h264_v4l2m2m","tier":"hw-zerocopy","hw":true,"zero_copy":true}]"#;
		assert!(!rkmpp_probe_ok(v4l2));
		// Broken bundle / crash: empty or garbage stdout.
		assert!(!rkmpp_probe_ok(""));
		assert!(!rkmpp_probe_ok("pulsar-render-rkmpp: error while loading shared libraries"));
		assert!(!rkmpp_probe_ok(r#"{"codec":"h264"}"#));
	}

	#[test]
	fn lib_dir_only_for_the_rkmpp_binary() {
		let dir = rkmpp_lib_dir(std::ffi::OsStr::new("/usr/lib/Pulsar/resources/pulsar-render-rkmpp"));
		assert_eq!(dir, Some(std::path::PathBuf::from("/usr/lib/Pulsar/resources/pulsar-rkmpp")));
		assert_eq!(rkmpp_lib_dir(std::ffi::OsStr::new("/usr/lib/Pulsar/resources/pulsar-render")), None);
		assert_eq!(rkmpp_lib_dir(std::ffi::OsStr::new("pulsar-render")), None);
	}
}

#[cfg(test)]
mod native_caps_tests {
	use super::{mf_family_codecs, native_listing, VENDOR_AMD, VENDOR_INTEL};
	use pulsar_capture::Codec;
	use pulsar_core::pipeline::{self, HwEncoder, VCodec};

	const QCOM: u32 = 0x4D4F_4351;

	#[test]
	fn mf_families_map_vendors_to_wire_families() {
		let v = vec![(VENDOR_AMD, vec![Codec::H264, Codec::H265, Codec::Av1]), (VENDOR_INTEL, vec![Codec::H264])];
		assert_eq!(mf_family_codecs(HwEncoder::Amf, &v), vec![VCodec::H264, VCodec::H265, VCodec::Av1]);
		assert_eq!(mf_family_codecs(HwEncoder::Qsv, &v), vec![VCodec::H264]);
		// Media Foundation = any non-NVIDIA GPU's MFT (the union).
		assert_eq!(mf_family_codecs(HwEncoder::MediaFoundation, &v), vec![VCodec::H264, VCodec::H265, VCodec::Av1]);
		// A Qualcomm host is Media Foundation only.
		let q = vec![(QCOM, vec![Codec::H265, Codec::H264])];
		assert!(mf_family_codecs(HwEncoder::Amf, &q).is_empty());
		assert!(mf_family_codecs(HwEncoder::Qsv, &q).is_empty());
		assert_eq!(mf_family_codecs(HwEncoder::MediaFoundation, &q), vec![VCodec::H264, VCodec::H265]);
		assert!(mf_family_codecs(HwEncoder::Nvenc, &v).is_empty());
		assert!(mf_family_codecs(HwEncoder::MediaFoundation, &[]).is_empty());
	}

	#[test]
	fn native_listing_is_read_like_ffmpeg_encoders() {
		let text = native_listing(&[
			(HwEncoder::Nvenc, vec![VCodec::H264, VCodec::H265]),
			(HwEncoder::Amf, vec![VCodec::H264]),
			(HwEncoder::MediaFoundation, vec![VCodec::H264, VCodec::Av1]),
			(HwEncoder::VideoToolbox, vec![VCodec::H265, VCodec::Av1]),
		]);
		assert_eq!(
			pipeline::detect(&text),
			vec![HwEncoder::Nvenc, HwEncoder::Amf, HwEncoder::VideoToolbox, HwEncoder::MediaFoundation]
		);
		assert_eq!(HwEncoder::Nvenc.available_codecs(&text), vec![VCodec::H264, VCodec::H265]);
		assert_eq!(HwEncoder::MediaFoundation.available_codecs(&text), vec![VCodec::H264, VCodec::Av1]);
		// VideoToolbox has no AV1 encoder name: never listed.
		assert_eq!(HwEncoder::VideoToolbox.available_codecs(&text), vec![VCodec::H265]);
		assert!(HwEncoder::Software.available_codecs(&text).is_empty());
		// The native software encoder is H.264 only.
		let sw = native_listing(&[(HwEncoder::Software, vec![VCodec::H264])]);
		assert_eq!(pipeline::detect(&sw), vec![HwEncoder::Software]);
		assert_eq!(HwEncoder::Software.available_codecs(&sw), vec![VCodec::H264]);
		// Quality-order resolution sees the native families like ffmpeg's.
		assert_eq!(pipeline::resolve(HwEncoder::Auto, &pipeline::detect(&text)), HwEncoder::Nvenc);
		assert_eq!(pipeline::resolve(HwEncoder::MediaFoundation, &pipeline::detect(&text)), HwEncoder::MediaFoundation);
		assert_eq!(pipeline::resolve_codec(HwEncoder::Amf, VCodec::H265, &text), VCodec::H264);
		assert!(native_listing(&[]).is_empty());
	}
}

#[cfg(all(test, target_os = "linux"))]
mod pick_gst_tests {
	use super::{gst_encoder_for, gst_twin_wins, merge_nvenc_sdk, pick_gst, x11_takes_gst, GstStack};
	use pulsar_core::pipeline::gst::GstEncoder as G;
	use pulsar_core::pipeline::VCodec as C;

	#[test]
	fn the_negotiated_codec_outranks_the_encoder_pick() {
		let v = [(G::Vaapi, vec![C::H264, C::H265]), (G::Nv, vec![C::H264]), (G::X264, vec![C::H264])];
		assert_eq!(pick_gst(&v, "auto", "h265"), Some((G::Vaapi, C::H265)));
		assert_eq!(pick_gst(&v, "nvenc", "h264"), Some((G::Nv, C::H264)));
		assert_eq!(pick_gst(&v, "software", "h264"), Some((G::X264, C::H264)));
		// Only another family encodes it.
		assert_eq!(pick_gst(&v, "software", "h265"), Some((G::Vaapi, C::H265)));
		// Nobody does: the picked family, in H.264.
		assert_eq!(pick_gst(&v, "nvenc", "av1"), Some((G::Nv, C::H264)));
		assert_eq!(pick_gst(&[], "auto", "h264"), None);
	}

	#[test]
	fn the_nvenc_sdk_joins_the_nvidia_family() {
		let all = [C::H264, C::H265, C::Av1];
		let hybrid = || vec![(G::Va, vec![C::H264, C::H265]), (G::X264, vec![C::H264])];
		// The gst plugin cannot open the driver, the SDK can: listed before x264, or first.
		let w = merge_nvenc_sdk(hybrid(), &all, false, &[]);
		assert_eq!(w.iter().map(|(e, _)| *e).collect::<Vec<_>>(), [G::Va, G::Nv, G::X264]);
		assert_eq!(w[1].1, all);
		assert_eq!(pick_gst(&w, "auto", "h265"), Some((G::Va, C::H265)));
		let x = merge_nvenc_sdk(hybrid(), &all, true, &[]);
		assert_eq!(pick_gst(&x, "auto", "h265"), Some((G::Nv, C::H265)));
		assert_eq!(pick_gst(&x, "vaapi", "h265"), Some((G::Va, C::H265)));
		// Its gst element's codecs stay.
		let l = merge_nvenc_sdk(vec![(G::Nv, vec![C::H264, C::Av1])], &[C::H265], false, &[]);
		assert_eq!(l, [(G::Nv, all.to_vec())]);
		// No SDK: untouched.
		assert_eq!(merge_nvenc_sdk(hybrid(), &[], true, &[]), hybrid());
	}

	#[test]
	fn a_failed_av1_encoder_is_not_offered_again() {
		let l = vec![(G::Va, vec![C::H264, C::Av1]), (G::Nv, vec![C::Av1])];
		let l = merge_nvenc_sdk(l, &[], false, &[G::Nv]);
		assert_eq!(l, [(G::Va, vec![C::H264, C::Av1])]);
		assert_eq!(pick_gst(&l, "nvenc", "av1"), Some((G::Va, C::Av1)));
		assert_eq!(merge_nvenc_sdk(l, &[], false, &[G::Nv, G::Va]), [(G::Va, vec![C::H264])]);
	}

	#[test]
	fn x264_never_beats_the_hardware_of_an_installed_ffmpeg() {
		let hw = |_: C| true;
		assert!(!x11_takes_gst((G::X264, C::H264), C::H264, hw));
		assert!(x11_takes_gst((G::X264, C::H264), C::H264, |_| false));
		assert!(x11_takes_gst((G::Va, C::H264), C::H264, hw));
		// HEVC was negotiated and only ffmpeg has it: H.264 would be black on that client.
		assert!(!x11_takes_gst((G::Va, C::H264), C::H265, hw));
		assert!(x11_takes_gst((G::Va, C::H264), C::H265, |c| c == C::H264));
	}

	#[test]
	fn an_in_process_twin_beats_a_system_child() {
		use GstStack::{Default as In, System as Sys};
		let va = [(C::H264, Sys), (C::H265, Sys)];
		assert!(gst_twin_wins(&va, &[(C::H264, In), (C::H265, In)]));
		assert!(!gst_twin_wins(&va, &[(C::H264, In)]), "HEVC would be lost");
		assert!(!gst_twin_wins(&va, &[(C::H264, In), (C::H265, Sys)]));
		assert!(!gst_twin_wins(&[(C::H264, In)], &[(C::H264, In)]));
		// `va` encodes H.264 only, `vaapi` HEVC too: hardware HEVC stays.
		assert!(gst_twin_wins(&[(C::H264, In)], &[(C::H264, In), (C::H265, In)]));
		assert!(gst_twin_wins(&[(C::H264, In), (C::Av1, In)], &[(C::H264, In), (C::H265, In)]));
		assert!(!gst_twin_wins(&[(C::H264, In), (C::H265, In)], &[(C::H265, In)]));
	}

	#[test]
	fn an_sdk_only_codec_falls_back_to_the_next_family() {
		let l = [(G::Nv, vec![C::H264, C::H265]), (G::Va, vec![C::H265]), (G::X264, vec![C::H264])];
		let has = |only: &'static [G]| move |e: G| only.contains(&e).then(|| format!("{e:?}"));
		assert_eq!(gst_encoder_for(&l, G::Nv, C::H265, has(&[G::Nv, G::Va])), Some((G::Nv, "Nv".into())));
		assert_eq!(gst_encoder_for(&l, G::Nv, C::H265, has(&[G::Va, G::X264])), Some((G::Va, "Va".into())));
		assert_eq!(gst_encoder_for(&l, G::Nv, C::H264, has(&[G::Va, G::X264])), Some((G::X264, "X264".into())));
		assert_eq!(gst_encoder_for(&l, G::Nv, C::Av1, has(&[G::Va, G::X264])), None);
	}
}
