//! Windows native renderer backend — the Win32 analogue of `linux.rs`.
//!
//! Moonlight-style, zero-copy: a CHILD HWND of the Tauri window (`--wid <hwnd>`, like Linux's
//! X11 `--wid`), a D3D11 device + DXGI swapchain on it, the host's RTP stream HW-decoded by
//! Media Foundation (DXVA → `ID3D11Texture2D`, no ffmpeg), colour-converted NV12→RGB by an
//! `ID3D11VideoProcessor`, and presented on the swapchain. The SAME `overlay.rs` egui UI is
//! composited on top. NO webview, NO GPU→CPU download.
//!
//! Build order (this file grows in layers, each compile-clean):
//!   1. [DONE] child window + D3D11 swapchain + clear-color present + geometry tracking + IPC.
//!   2. Media Foundation decode (`decode.rs`) → present the decoded texture.
//!   3. egui overlay on the swapchain.
//!
//! Usage: pulsar-render <stream.sdp> --wid <hwnd-decimal-or-0xhex> [--mode game|remote] [--pace on|off]
//! IPC (identical to linux.rs / desktop.rs so `play.rs` wiring is unchanged):
//!   stdin:  `open` / `close` (overlay), `stat <fps> <lat> <dec> <mbps>`, `pace 0|1`
//!   stdout: `vidsink-fps <fps> <w>x<h>` (HUD), `ov set <field> <val>` / `ov end` / `ov close`,
//!           `vidsink-nodec <codec>` (nothing here decodes the stream: the app restarts it in
//!           another codec), `vidsink-decsw <codec>` (it decodes, but on the CPU)

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

mod adapter; // which GPU decodes (and presents) the stream
pub mod decode; // Media Foundation DXVA decode (Annex-B AU → NV12 ID3D11Texture2D)
pub mod egui_paint; // minimal D3D11 painter for the egui overlay
mod health; // when a decoder without output is replaced (GPU → CPU → another codec)
mod menu; // the Pulsar menu in its own window next to a picture-in-picture session
pub mod present; // NV12 → swapchain RGB via ID3D11VideoProcessor (letterbox)
mod fsr; // FSR 1 upscale (EASU + RCAS) after the VideoProcessor (present.rs)
pub mod hdr; // HDR10 (P010) present: PQ pass-through on an HDR monitor, else tone-mapped (present.rs)
mod pointer; // pen + touch (WM_POINTER) → `pen` / `touch` stdout lines while engaged
#[cfg(test)]
mod colour_bars; // decode + present colour-bar harness (testdata/colour-*.h264)

// Shared (cross-backend) streaming types + RTP depacketizer.
use crate::stream::{self, parse_sdp, AccessUnit, Codec};

use windows::core::{w, Interface, Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{
	ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
	IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_SWAP_CHAIN_DESC1,
	DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
	CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, PeekMessageW, RegisterClassW,
	SetWindowPos, ShowWindow, TranslateMessage, CW_USEDEFAULT, HWND_TOP, MSG, PM_REMOVE,
	SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNA, WNDCLASSW, WS_CHILD,
};

// ---- shared control state (host → renderer over stdin) ---------------------------------
static OPEN: AtomicBool = AtomicBool::new(false);
/// The open menu is drawn in its own window (a PiP too small for it, menu.rs): the video window
/// then leaves the pointer alone.
static MENU_POPUP: AtomicBool = AtomicBool::new(false);
// Frame pacing default OFF (lowest latency); the app pushes the user's setting on start.
static PACE: AtomicBool = AtomicBool::new(false);
/// Set by a `rotate` stdin line that changed the rotation: the next presented frame
/// re-reports `vidsink-dims` (displayed dims) and re-sizes the processor.
static ROT_DIRTY: AtomicBool = AtomicBool::new(false);
static STATS: Mutex<[f32; 4]> = Mutex::new([0.0; 4]); // fps, latency_ms, decode_ms, mbps
/// Parent (Tauri) HWND passed via `--wid`; the child window is created under it.
static PARENT: AtomicU64 = AtomicU64::new(0);
/// A new parent window to move into (stdin `reparent 0x<hwnd>`: the session tab was dragged
/// into another Pulsar window). 0 = none pending. Applied on the render thread.
static NEW_PARENT: AtomicU64 = AtomicU64::new(0);
/// In-app embed rect (stdin `viewrect <x> <y> <w> <h>`, PHYSICAL px in the parent's
/// client space): the frontend reports the session tab's content area so the video
/// renders INSIDE the app — chrome/tabs stay visible, like the Linux native container.
/// None = no report yet → fill the whole parent client area. A 0×0 rect hides the
/// child (tab inactive / session screen unmounted).
static VIEW_RECT: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);

// ---- Win32 → egui input plumbing -------------------------------------------------------
// `wndproc` (a free fn) collects input into these statics; `paint_overlay` drains them into a
// `egui::RawInput` each frame. Only active while the overlay is OPEN (we SetCapture then).
static EGUI_EVENTS: Mutex<Vec<egui::Event>> = Mutex::new(Vec::new());
static POINTER: Mutex<(f32, f32)> = Mutex::new((0.0, 0.0));
/// Chat log fed over stdin (`chat in|out <text>`, same protocol as linux.rs) —
/// shown in the overlay's Chat view while it is open.
static CHAT_LOG: Mutex<Vec<(bool, String)>> = Mutex::new(Vec::new());
/// Host messages not yet seen in the overlay Chat view — badge on the open button.
static CHAT_UNREAD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Recent host messages + arrival, for the closed-state bubbles (overlay::draw_chat_bubbles).
static CHAT_TOASTS: Mutex<Vec<(String, std::time::Instant)>> = Mutex::new(Vec::new());

/// The live closed-state chat bubbles as (text, age s), expiring old ones.
fn chat_toasts() -> Vec<(String, f32)> {
	let mut t = CHAT_TOASTS.lock().unwrap();
	t.retain(|(_, at)| at.elapsed().as_secs_f32() < crate::overlay::BUBBLE_SECS);
	t.iter().map(|(m, at)| (m.clone(), at.elapsed().as_secs_f32())).collect()
}
/// Files view, REMOTE pane: (HOME-relative path, rows) from `fsjson …` (same
/// one-line JSON as linux.rs) — copied into the overlay state each frame.
static FS_REMOTE: Mutex<(String, Vec<crate::overlay::FsRow>)> =
	Mutex::new((String::new(), Vec::new()));
/// Relayed Enter (`kin k enter`) — consumed by the Chat composer as "send".
static ENTER_IN: AtomicBool = AtomicBool::new(false);
/// Network RTT in tenths of ms (app stdin `rtt <ms>`, from the keepalive ping/pong) —
/// the overlay's "Gecikme" tile (same as linux.rs RTT_DMS).
static RTT_DMS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// That RTT's jitter in tenths of ms (the second number of the `rtt` line).
static JITTER_DMS: std::sync::atomic::AtomicU32 =
	std::sync::atomic::AtomicU32::new(crate::overlay::JITTER_UNKNOWN);
// ---- closed-state chrome (Linux parity: linux.rs statics of the same names) ----
/// Always-on mini stats HUD while the overlay is closed (`statshud 0|1` / caps seed).
static STATS_HUD: AtomicBool = AtomicBool::new(false);
/// "Show my pointer with my name on the host" (remote mode; synced via stdin `curlabel 0|1`
/// and the caps line, flippable from the Streaming row). Default ON, like the app's config.
static CUR_LABEL: AtomicBool = AtomicBool::new(true);
/// "Only watch": this session sends the host no input (stdin `watch 0|1`, the caps line, the Streaming row).
static WATCH: AtomicBool = AtomicBool::new(false);
/// Parsec-style overlay-open button while closed (`ovbtn 0|1` / caps seed). Default ON
/// like linux.rs — the frontend only sends `ovbtn` when the user turned it OFF.
static OVERLAY_BTN: AtomicBool = AtomicBool::new(true);
/// Overlay-open button top-left in egui POINTS (`ovbtnpos x y` / caps `btnpos=`).
static OVBTN_POS: Mutex<(f32, f32)> = Mutex::new(crate::overlay::BTN_POS_DEFAULT);
/// Live engage state from the app (`engaged 0|1`) — drives cursor visibility.
static ENGAGED_R: AtomicBool = AtomicBool::new(false);
/// "Show local cursor" (app stdin `localcursor 0|1`, already 0 when the capture keeps the
/// cursor still): in remote mode the local cursor stays visible while engaged, unless the
/// host holds a pointer lock (`ptrlock 0|1`). linux.rs parity.
static LOCAL_CURSOR_R: AtomicBool = AtomicBool::new(false);
static PTR_LOCK_R: AtomicBool = AtomicBool::new(false);
/// Picture-in-picture: the press on the video not yet decided (drag vs click), in points.
static PIP_PRESS: Mutex<Option<(f32, f32)>> = Mutex::new(None);
/// `--mode remote` (the host-pointer marker and its cursor un-hide are remote-only).
static REMOTE_MODE: AtomicBool = AtomicBool::new(false);

/// The local cursor stays hidden while engaged, except while the person at the host is on
/// their own mouse (issue #7): then both pointers must be visible.
fn hide_local_cursor() -> bool {
	let mode = if REMOTE_MODE.load(Ordering::SeqCst) { crate::overlay::Mode::Remote } else { crate::overlay::Mode::Game };
	let local = LOCAL_CURSOR_R.load(Ordering::SeqCst)
		&& REMOTE_MODE.load(Ordering::SeqCst)
		&& !PTR_LOCK_R.load(Ordering::SeqCst);
	ENGAGED_R.load(Ordering::SeqCst) && !OPEN.load(Ordering::SeqCst) && !crate::overlay::host_ptr_active(mode) && !local
}
/// Session audio truth (app stdin `audio tx=1 mute=0 mic=0`) for the overlay's Ses
/// section — same statics + defaults as linux.rs; synced into `ostate` each frame so
/// the Ses toggles highlight the real state (the app re-seeds these on respawn).
static AUDIO_TX: AtomicBool = AtomicBool::new(true);
static AUDIO_MUTE: AtomicBool = AtomicBool::new(false);
static MIC_ON: AtomicBool = AtomicBool::new(false);
/// Transient helper tooltip / toast: (text, armed-at, visible-secs).
static HINT: Mutex<Option<(String, std::time::Instant, f32)>> = Mutex::new(None);
/// Host's active encode summary (`hostenc <label>` stdin) — the overlay's per-field
/// host stats ("kodlama ms", target Mbit) parse out of this (overlay::host_parts).
static HOST_ENC: Mutex<String> = Mutex::new(String::new());
/// Caps line payload (codecs, encoders, active codec, active encoder, conn label) —
/// applied to the overlay state on the next paint.
#[allow(clippy::type_complexity)]
static CAPS_SEED: Mutex<Option<(Vec<String>, Vec<String>, String, String, String)>> =
	Mutex::new(None);
/// Host monitors `(idx, label)` from the caps line `displays=` field — the overlay's
/// Display-section screen picker (mirrors linux.rs / desktop.rs DISPLAYS). Empty / single =
/// no picker. Copied into `ostate.displays` each frame (apply_caps_seed).
static DISPLAYS: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());
/// Stream-selection respawn seeds (C14): pushed by the app over stdin after a codec/monitor
/// switch respawn so the fresh renderer's overlay shows the user's last picks, not defaults.
/// Take-once (Option/sentinel) so the overlay can update them live after the initial seed.
static RES_SEED: Mutex<Option<String>> = Mutex::new(None);
static FPS_SEL_SEED: Mutex<Option<String>> = Mutex::new(None);
static BITRATE_SEED: Mutex<Option<String>> = Mutex::new(None);
static QUALITY_SEED: Mutex<Option<String>> = Mutex::new(None);
/// `u32::MAX` = not set (sentinel); any real display index is < MAX.
static DISPLAY_IDX_SEED: std::sync::atomic::AtomicU32 =
	std::sync::atomic::AtomicU32::new(u32::MAX);
// Cursor side-channel state (Moonlight model, mirrors linux.rs): the host captured
// WITHOUT a hardware cursor (KMS zero-copy) and streams the pointer out-of-band; WE
// draw it over the video. Fed over stdin: `cursor <x> <y>` (normalized 0..1),
// `cursorimg w h hx hy <b64png>`, `cursorhide`.
static CURSOR_POS: Mutex<Option<(f32, f32)>> = Mutex::new(None);
static CURSOR_IMG: Mutex<Option<CursorImg>> = Mutex::new(None);
static CURSOR_IMG_GEN: AtomicU64 = AtomicU64::new(0);
/// True while the stream is really stopped: the app said so (stdin `stopped 1`) or its stdin
/// closed (the app is gone). It used to be set by 3 s without a decodable AU, which on a lossy
/// link (a keyframe that never arrives whole) released the input capture and showed "stream
/// stopped" over a session that was still alive — ending a session is the app's call. Cleared
/// by `stopped 0` or as soon as AUs arrive again. Mirrors video::STALLED on Linux — kept
/// separate because video.rs is unix-only.
static STALLED: AtomicBool = AtomicBool::new(false);
/// No decodable AU for a while although the session lives: the depacketizer waits for a
/// keyframe / RFI recovery frame (`stream::rtp::WAITING`, after `RECOVER_AFTER`), or nothing at
/// all arrived for `STALL_SECS` while the app's keepalive went quiet too. Shows the
/// non-blocking "recovering connection" pill; input capture stays as it is.
static RECOVERING: AtomicBool = AtomicBool::new(false);
/// When the last `rtt` stdin line arrived (the app's keepalive pong, ~every 2 s while the peer
/// answers). A static host screen can legitimately send no video for seconds; a fresh pong then
/// means the session is fine and no "recovering" pill is due (linux.rs RTT_AT_MS parity).
static RTT_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
/// Connected controllers pushed by the app over stdin (`ctrls slot:kind:name[:uuid:target],...`).
/// Game mode only; empty list in remote mode or when no pads are connected. Copied
/// into `ostate.controllers` each frame (paint_overlay + paint_closed parity).
/// Tuple: (slot, kind_label, device_name, uuid, target, rumble, disabled). Legacy short lines
/// default the missing tail. `rumble` = per-pad vibration level; `disabled` = pad toggled off.
static CONTROLLERS: Mutex<Vec<(u8, String, String, String, String, String, bool)>> = Mutex::new(Vec::new());
/// SPLIT MODE: pad uuids LOCKED to THIS session (this renderer == one pane), parsed from the
/// `ctrls` line's 8th per-pad field. Copied into `ostate.controllers_locked` each frame. Stored
/// as a Vec (const-constructible — `HashSet::new()` is not const) and collected on read. Empty
/// when split mode is off. Mirrors linux.rs's CONTROLLERS_LOCKED.
static CONTROLLERS_LOCKED: Mutex<Vec<String>> = Mutex::new(Vec::new());

#[derive(Clone)]
struct CursorImg {
	w: usize,
	h: usize,
	hot_x: f32,
	hot_y: f32,
	rgba: Vec<u8>,
}

/// Decode the side-channel cursor PNG (RGBA, ≤256², dims must match) — same
/// validation as linux.rs::decode_cursor_png.
fn decode_cursor_png(b64: &str, w: usize, h: usize) -> Option<Vec<u8>> {
	if w == 0 || h == 0 || w > 256 || h > 256 {
		return None;
	}
	let bytes = base64_decode(b64)?;
	let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
	let mut reader = decoder.read_info().ok()?;
	// Reject a PNG whose HEADER dimensions don't match the announced (already ≤256²)
	// w×h BEFORE allocating — `output_buffer_size()` is derived from the header's own
	// dimensions, so a tiny PNG declaring e.g. 40000×40000 would otherwise allocate
	// multiple GB and OOM/crash the renderer.
	let (hw, hh) = reader.info().size();
	if hw as usize != w || hh as usize != h {
		return None;
	}
	let mut buf = vec![0u8; reader.output_buffer_size()?];
	let info = reader.next_frame(&mut buf).ok()?;
	if info.color_type != png::ColorType::Rgba
		|| info.width as usize != w
		|| info.height as usize != h
	{
		return None;
	}
	buf.truncate(info.buffer_size());
	Some(buf)
}

/// Minimal standard-base64 decoder (same as linux.rs — no base64 crate for one payload).
fn base64_decode(s: &str) -> Option<Vec<u8>> {
	fn val(c: u8) -> Option<u8> {
		match c {
			b'A'..=b'Z' => Some(c - b'A'),
			b'a'..=b'z' => Some(c - b'a' + 26),
			b'0'..=b'9' => Some(c - b'0' + 52),
			b'+' => Some(62),
			b'/' => Some(63),
			_ => None,
		}
	}
	let mut out = Vec::with_capacity(s.len() * 3 / 4);
	let (mut acc, mut bits) = (0u32, 0u32);
	for &c in s.as_bytes() {
		if c == b'=' || c == b'\r' || c == b'\n' || c == b' ' {
			continue;
		}
		acc = (acc << 6) | val(c)? as u32;
		bits += 6;
		if bits >= 8 {
			bits -= 8;
			out.push((acc >> bits) as u8);
		}
	}
	Some(out)
}

/// Live overlay-button drag (closed state): (down.x, down.y, btn0.x, btn0.y, moved) in
/// egui points. The webview drag hotspot is buried under this child on Windows, so the
/// renderer owns the drag: ≤3 pt = click (toggle), more = move + persist via
/// `ov set btnpos x,y`.
static BTN_DRAG: Mutex<Option<(f32, f32, f32, f32, bool)>> = Mutex::new(None);
const HINT_SECS: f32 = 3.0;
const HINT_FADE: f32 = 0.5;
const TOAST_SECS: f32 = 6.0;
/// "banner" text never expires on its own — the app clears it explicitly.
const BANNER_SECS: f32 = 1.0e9;

fn arm_hint(kind: &str) {
	let text = crate::i18n::t(if kind == "engage" {
		"hint.engage"
	} else {
		"hint.click"
	});
	*HINT.lock().unwrap() = Some((text.to_string(), std::time::Instant::now(), HINT_SECS));
}

/// Overlay scale at 100 % display scaling (96 DPI): the Linux backend's ppp, so a standard
/// display looks the same on both platforms.
const OVERLAY_PPP_BASE: f32 = 1.25;
/// Live overlay scale (egui pixels per point) as f32 bits = BASE x the window's DPI / 96. A
/// fixed 1.25 drew the menu button + menu at the same PHYSICAL size on every display, so on
/// a 200 % laptop panel (and 4K/8K screens) they came out half the size of the app UI.
static OVERLAY_PPP_BITS: AtomicU32 = AtomicU32::new(0x3FA0_0000); // 1.25f32

/// The closed-state overlay-open button as client fractions (same clamp as the click
/// hit-test in the window proc); None while it is hidden or the overlay is open.
fn ovbtn_frac(hwnd: HWND) -> Option<(f32, f32, f32, f32)> {
	if !OVERLAY_BTN.load(Ordering::SeqCst) || OPEN.load(Ordering::SeqCst) {
		return None;
	}
	let mut rc = RECT::default();
	let _ = unsafe { GetClientRect(hwnd, &mut rc) };
	let ppp = overlay_ppp();
	let (sw, sh) = ((rc.right - rc.left) as f32 / ppp, (rc.bottom - rc.top) as f32 / ppp);
	if sw <= 0.0 || sh <= 0.0 {
		return None;
	}
	let bs = crate::overlay::BTN_SIZE;
	let (bx, by) = *OVBTN_POS.lock().unwrap();
	let bx = bx.clamp(0.0, (sw - bs).max(0.0));
	let by = by.clamp(0.0, (sh - bs).max(0.0));
	Some((bx / sw, by / sh, ((bx + bs) / sw).min(1.0), ((by + bs) / sh).min(1.0)))
}

fn overlay_ppp() -> f32 {
	f32::from_bits(OVERLAY_PPP_BITS.load(Ordering::Relaxed))
}

/// Re-read the window's DPI and update the overlay scale; true when it changed (the window
/// moved to a monitor with another scale, or the user changed Windows' scaling).
fn refresh_overlay_ppp(hwnd: HWND) -> bool {
	use windows::Win32::UI::HiDpi::GetDpiForWindow;
	let dpi = unsafe { GetDpiForWindow(hwnd) };
	let ppp = if dpi == 0 { OVERLAY_PPP_BASE } else { OVERLAY_PPP_BASE * dpi as f32 / 96.0 };
	OVERLAY_PPP_BITS.swap(ppp.to_bits(), Ordering::Relaxed) != ppp.to_bits()
}

/// Mouse position from an `LPARAM`, in egui POINTS (physical px ÷ ppp), matching linux.rs.
fn lparam_xy(lp: LPARAM) -> egui::Pos2 {
	let x = (lp.0 & 0xffff) as i16 as f32 / overlay_ppp();
	let y = ((lp.0 >> 16) & 0xffff) as i16 as f32 / overlay_ppp();
	egui::pos2(x, y)
}

/// Pacing queue: hard cap, whatever the adaptive depth says.
const PACE_QCAP: usize = 4;

/// The most pictures the pacer keeps while the queue keeps running dry: game 2 (latency),
/// remote 3 (smoothness) — the Linux pacer's ceilings.
fn pace_ceiling(mode: crate::overlay::Mode) -> usize {
	match mode {
		crate::overlay::Mode::Game => 2,
		crate::overlay::Mode::Remote => 3,
	}
}

/// The queue depth at each of the last 32 refreshes; [`PaceDepths::push`] returns their
/// minimum. A recent minimum of 0 or 1 = the queue keeps running dry (jitter), so the pacer may
/// hold up to the ceiling to bridge the next gap; above 1 = a standing backlog, trim to one.
#[derive(Default)]
struct PaceDepths {
	hist: [u16; 32],
	idx: usize,
}

impl PaceDepths {
	fn push(&mut self, depth: usize) -> usize {
		let n = self.hist.len();
		self.hist[self.idx % n] = depth.min(u16::MAX as usize) as u16;
		self.idx = self.idx.wrapping_add(1);
		self.hist.iter().copied().min().unwrap_or(0) as usize
	}
}

/// The compositor's refresh counter (it moves once per display refresh), `None` when DWM can't
/// tell. Cheap enough for every pass of the render loop.
fn compositor_refresh() -> Option<u64> {
	use windows::Win32::Graphics::Dwm::{DwmGetCompositionTimingInfo, DWM_TIMING_INFO};
	let mut info = DWM_TIMING_INFO { cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32, ..Default::default() };
	// SAFETY: a correctly sized out struct; a null window = the whole desktop (required on 8.1+).
	unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut info) }.ok()?;
	Some(info.cRefresh)
}

#[cfg(test)]
mod pace_tests {
	use super::*;

	#[test]
	fn the_depth_signal_is_the_recent_minimum() {
		let mut d = PaceDepths::default();
		// A queue that ran dry a moment ago keeps the minimum at 0 for the window.
		assert_eq!(d.push(0), 0);
		for _ in 0..31 {
			assert_eq!(d.push(2), 0);
		}
		// 32 refreshes with two waiting: a standing backlog → trim.
		assert_eq!(d.push(2), 2);
		assert_eq!(pace_ceiling(crate::overlay::Mode::Game), 2);
		assert_eq!(pace_ceiling(crate::overlay::Mode::Remote), 3);
	}

	#[test]
	fn the_compositor_counter_moves() {
		// On a machine with a desktop the counter answers and advances with the refreshes.
		let Some(a) = compositor_refresh() else { return };
		std::thread::sleep(std::time::Duration::from_millis(60));
		let b = compositor_refresh().unwrap();
		assert!(b > a, "{a} → {b}");
	}
}

/// stdin reader (same protocol as linux.rs/desktop.rs): `open`/`close` toggle the overlay,
/// `stat …` feeds the HUD, `pace 0|1` toggles frame pacing, `chat`/`fsjson`/`kin` feed the
/// overlay's Chat + Files views (the app sends these platform-agnostically).
fn stdin_control() {
	use std::io::BufRead;
	let stdin = std::io::stdin();
	for line in stdin.lock().lines() {
		let Ok(l) = line else { break };
		// Composer text is taken verbatim, BEFORE the trim below: a typed space arrives as
		// `kin t ` and trimming it away made the space key do nothing (2026-11-15).
		if let Some(text) = l.strip_prefix("kin t ") {
			if !text.is_empty() {
				EGUI_EVENTS.lock().unwrap().push(egui::Event::Text(text.to_string()));
			}
			continue;
		}
		let l = l.trim();
		if l == "open" {
			OPEN.store(true, Ordering::SeqCst);
			pointer::release(); // the overlay takes the pointer: lift pen / fingers on the host
		} else if l == "close" {
			OPEN.store(false, Ordering::SeqCst);
		} else if let Some(rest) = l.strip_prefix("stat ") {
			let v: Vec<f32> = rest
				.split_whitespace()
				.filter_map(|x| x.parse().ok())
				.collect();
			if v.len() >= 4 {
				*STATS.lock().unwrap() = [v[0], v[1], v[2], v[3]];
			}
		} else if let Some(rest) = l.strip_prefix("pace ") {
			PACE.store(rest.trim() != "0", Ordering::SeqCst);
		} else if let Some(rest) = l.strip_prefix("rfi ") {
			// The host heals losses by reference-frame invalidation (stream/rtp.rs `RFI_MODE`).
			crate::stream::rtp::RFI_MODE.store(rest.trim() != "0", Ordering::SeqCst);
		} else if let Some(rest) = l.strip_prefix("ir ") {
			// The host now streams with a rolling intra refresh (no IDRs): resume after a gap
			// instead of waiting for a keyframe (stream/rtp.rs `IR_MODE`).
			crate::stream::rtp::IR_MODE.store(rest.trim() != "0", Ordering::SeqCst);
		} else if let Some(rest) = l.strip_prefix("cursor ") {
			// Side-channel cursor position (normalized 0..1 over the host frame).
			let v: Vec<f32> = rest
				.split_whitespace()
				.filter_map(|x| x.parse().ok())
				.collect();
			if v.len() >= 2 {
				*CURSOR_POS.lock().unwrap() = Some((v[0].clamp(0.0, 1.0), v[1].clamp(0.0, 1.0)));
			}
		} else if let Some(rest) = l.strip_prefix("cursorimg ") {
			let mut it = rest.split_whitespace();
			let w = it.next().and_then(|v| v.parse::<usize>().ok());
			let h = it.next().and_then(|v| v.parse::<usize>().ok());
			let hx = it.next().and_then(|v| v.parse::<f32>().ok());
			let hy = it.next().and_then(|v| v.parse::<f32>().ok());
			let b64 = it.next().unwrap_or("");
			if let (Some(w), Some(h), Some(hx), Some(hy)) = (w, h, hx, hy) {
				if let Some(rgba) = decode_cursor_png(b64, w, h) {
					*CURSOR_IMG.lock().unwrap() = Some(CursorImg {
						w,
						h,
						hot_x: hx,
						hot_y: hy,
						rgba,
					});
					CURSOR_IMG_GEN.fetch_add(1, Ordering::SeqCst);
				}
			}
		} else if l.trim() == "reveal" {
			REVEAL.store(true, Ordering::SeqCst);
		} else if l == "cursorhide" {
			*CURSOR_POS.lock().unwrap() = None;
		} else if let Some(rest) = l.strip_prefix("engaged ") {
			// Live engage state (cursor visibility) — app-side edges, like linux.rs.
			let v = rest.trim();
			let on = v == "1" || v == "on" || v == "true";
			ENGAGED_R.store(on, Ordering::SeqCst);
			if !on {
				pointer::release();
			}
		} else if let Some(rest) = l.strip_prefix("kbroute ") {
			// Split screen per-device keyboard routing (see KB_ROUTE).
			KB_ROUTE.store(rest.trim() == "1", Ordering::Relaxed);
		} else if let Some(rest) = l.strip_prefix("pentouch ") {
			// Which of pen / touch the host injects (app side: FEAT_PEN / FEAT_TOUCH).
			pointer::configure(rest);
		} else if let Some(rest) = l.strip_prefix("audio ") {
			// Session audio truth from the app (`audio tx=1 mute=0 mic=0`) so the
			// overlay's Ses toggles highlight the real state — same key=value parse
			// as linux.rs (the app sends this platform-agnostically + on respawn).
			for kv in rest.split_whitespace() {
				if let Some((k, v)) = kv.split_once('=') {
					let on = v == "1" || v == "on";
					match k {
						"tx" => AUDIO_TX.store(on, Ordering::SeqCst),
						"mute" => AUDIO_MUTE.store(on, Ordering::SeqCst),
						"q" => crate::overlay::set_audio_quality(v),
						"vol" => crate::overlay::set_master_volume(v),
						"clip" => crate::overlay::set_clip_sync(on),
						"mic" => MIC_ON.store(on, Ordering::SeqCst),
						_ => {}
					}
				}
			}
		} else if let Some(rest) = l.strip_prefix("hint ") {
			arm_hint(rest.trim());
		} else if let Some(rest) = l.strip_prefix("toast ") {
			let rest = rest.trim();
			if !rest.is_empty() {
				*HINT.lock().unwrap() =
					Some((rest.to_string(), std::time::Instant::now(), TOAST_SECS));
			}
		} else if l.trim() == "banner" {
			*HINT.lock().unwrap() = None;
		} else if let Some(rest) = l.strip_prefix("banner ") {
			// Persistent status banner (empty text clears it): the app's no-video /
			// decode-failed diagnostics — the only text the viewer can see over the video.
			let rest = rest.trim();
			*HINT.lock().unwrap() = if rest.is_empty() {
				None
			} else {
				Some((rest.to_string(), std::time::Instant::now(), BANNER_SECS))
			};
		} else if let Some(rest) = l.strip_prefix("rotate ") {
			// Host display rotation (deg CW) the stream still carries — the Blt rotates it
			// upright (present::ROTATION). Flag the displayed dims for a re-report: a 90/270
			// change swaps the aspect the app letterboxes input over.
			if let Ok(d) = rest.trim().parse::<u32>() {
				if present::rotation() != d % 360 {
					present::set_rotation(d);
					ROT_DIRTY.store(true, Ordering::SeqCst);
				}
			}
		} else if let Some(rest) = l.strip_prefix("msens ") {
			crate::overlay::set_mouse_sens(rest);
		} else if let Some(rest) = l.strip_prefix("autoadj ") {
			// "Otomatik ayar" state from the app (every stats window + on a change).
			crate::overlay::set_auto_adj(rest.trim() == "1");
		} else if let Some(rest) = l.strip_prefix("ptrfree ") {
			crate::overlay::set_ptr_free(rest.trim() == "1");
		} else if let Some(rest) = l.strip_prefix("localcursor ") {
			LOCAL_CURSOR_R.store(rest.trim() == "1", Ordering::SeqCst);
		} else if let Some(rest) = l.strip_prefix("ptrlock ") {
			PTR_LOCK_R.store(rest.trim() == "1", Ordering::SeqCst);
		} else if let Some(rest) = l.strip_prefix("pin ") {
			// "Keep on top" (issue #18): `pin <available> <on>`.
			crate::overlay::pin_line(rest);
		} else if let Some(rest) = l.strip_prefix("opacity ") {
			// Window opacity (issue #18): `opacity <available> <pct>` (the Tools row).
			crate::overlay::alpha_line(rest);
		} else if let Some(rest) = l.strip_prefix("pipwin ") {
			// "Small window" (issue #18): `pipwin <available> <on>`.
			crate::overlay::pip_line(rest);
		} else if let Some(rest) = l.strip_prefix("hostptr ") {
			crate::overlay::host_ptr_line(rest);
		} else if let Some(rest) = l.strip_prefix("hostptrshow ") {
			crate::overlay::set_host_ptr_show(rest.trim() == "1");
		} else if let Some(rest) = l.strip_prefix("hostname ") {
			crate::overlay::set_host_name(rest);
		} else if let Some(rest) = l.strip_prefix("hdrref ") {
			// HDR10 tone-map reference from the host (SDR white, peak nits) — hdr_ref.rs.
			crate::hdr_ref::set_from_args(rest.split_whitespace());
		} else if let Some(rest) = l.strip_prefix("fit ") {
			// View-fit mode pushed by the frontend (persisted value / respawn re-seed).
			present::set_fit(rest.trim());
		} else if let Some(rest) = l.strip_prefix("hostenc ") {
			*HOST_ENC.lock().unwrap() = rest.trim().to_string();
		} else if let Some(rest) = l.strip_prefix("statshud ") {
			let v = rest.trim();
			STATS_HUD.store(v == "1" || v == "on" || v == "true", Ordering::SeqCst);
		} else if let Some(rest) = l.strip_prefix("curlabel ") {
			let v = rest.trim();
			CUR_LABEL.store(v == "1" || v == "on" || v == "true", Ordering::SeqCst);
		} else if let Some(rest) = l.strip_prefix("watch ") {
			let v = rest.trim();
			WATCH.store(v == "1" || v == "on" || v == "true", Ordering::SeqCst);
		} else if let Some(rest) = l.strip_prefix("ovbtn ") {
			let v = rest.trim();
			OVERLAY_BTN.store(v == "1" || v == "on" || v == "true", Ordering::SeqCst);
		} else if let Some(rest) = l.strip_prefix("ovbtnpos ") {
			let v: Vec<f32> = rest
				.split_whitespace()
				.filter_map(|x| x.parse().ok())
				.collect();
			if v.len() >= 2 {
				*OVBTN_POS.lock().unwrap() = (v[0], v[1]);
			}
		} else if let Some(rest) = l.strip_prefix("caps ") {
			// Host caps + active request + persisted chrome seeds — same fields as
			// linux.rs: codecs/encoders filter the overlay menu rows, codec/encoder
			// preselect, conn labels the transport, statshud/ovbtn/btnpos re-seed
			// the closed-state chrome after a respawn.
			let (mut codecs, mut encoders) = (Vec::new(), Vec::new());
			let (mut codec, mut encoder, mut conn) = (String::new(), String::new(), String::new());
			for kv in rest.split_whitespace() {
				if let Some((k, v)) = kv.split_once('=') {
					let on = v == "1" || v == "on" || v == "true";
					match k {
						"codecs" => codecs = v.split(',').map(str::to_string).collect(),
						"encoders" => encoders = v.split(',').map(str::to_string).collect(),
						"codec" => codec = v.to_string(),
						"encoder" => encoder = v.to_string(),
						"conn" => conn = v.to_string(),
						"displays" => *DISPLAYS.lock().unwrap() = crate::overlay::parse_displays(v),
						"statshud" => STATS_HUD.store(on, Ordering::SeqCst),
						"curlabel" => CUR_LABEL.store(on, Ordering::SeqCst),
						"watch" => WATCH.store(on, Ordering::SeqCst),
						"ovbtn" => OVERLAY_BTN.store(on, Ordering::SeqCst),
						"btnpos" => {
							if let Some((x, y)) = v.split_once(',') {
								if let (Ok(x), Ok(y)) = (x.parse::<f32>(), y.parse::<f32>()) {
									*OVBTN_POS.lock().unwrap() = (x, y);
								}
							}
						}
						_ => {}
					}
				}
			}
			*CAPS_SEED.lock().unwrap() = Some((codecs, encoders, codec, encoder, conn));
		} else if let Some(rest) = l.strip_prefix("maxdelay ") {
			// Adaptive streaming Phase 0.5: the app's RTT-derived RTP reorder wait (µs) for
			// the depacketizer's jitter buffer. (`hold` is not needed here: the depacketizer
			// already withholds everything after a gap until the next keyframe.)
			if let Ok(us) = rest.trim().parse::<u64>() {
				crate::stream::rtp::set_max_delay_us(us);
			}
		} else if let Some(rest) = l.strip_prefix("rtt ") {
			// Keepalive RTT from the app — overrides the latency tile (linux.rs parity), sizes
			// the reorder buffer's early give-up on an unrepairable hole, and proves the
			// session is alive (RTT_AT).
			// `rtt <ms> [<jitter ms>]`.
			let mut it = rest.split_whitespace();
			if let Some(ms) = it.next().and_then(|v| v.parse::<f32>().ok()) {
				RTT_DMS.store((ms * 10.0) as u32, Ordering::Relaxed);
				crate::stream::rtp::set_rtt_ms(ms);
				*RTT_AT.lock().unwrap() = Some(std::time::Instant::now());
				if let Some(j) = it.next().and_then(|v| v.parse::<f32>().ok()) {
					JITTER_DMS.store((j.max(0.0) * 10.0) as u32, Ordering::Relaxed);
				}
			}
		} else if let Some(rest) = l.strip_prefix("stopped ") {
			// The app's verdict that the stream really stopped (`stopped 1`) or is back
			// (`stopped 0`): the "stream stopped" card + input-capture release (see STALLED).
			STALLED.store(rest.trim() == "1", Ordering::SeqCst);
		} else if let Some(rest) = l.strip_prefix("upscalers ") {
			// What this machine runs (the app decides per OS / GPU): the menu row offers only these.
			crate::overlay::set_upscale_modes(rest);
		} else if let Some(rest) = l.strip_prefix("upscale ") {
			// Picture upscaling mode (off|auto|fsr|ai) — see present::set_upscale.
			present::set_upscale(rest);
			crate::overlay::set_upscale_mode(rest);
		} else if let Some(rest) = l.strip_prefix("reparent ") {
			// The session moved to another app window: hide until its screen reports a rect.
			let h = parse_handle(rest);
			if h != 0 {
				*VIEW_RECT.lock().unwrap() = Some((0, 0, 0, 0));
				NEW_PARENT.store(h, Ordering::SeqCst);
			}
		} else if let Some(rest) = l.strip_prefix("viewrect ") {
			// In-app embed rect (physical px) — see VIEW_RECT above.
			let v: Vec<i32> = rest
				.split_whitespace()
				.filter_map(|x| x.parse().ok())
				.collect();
			if v.len() >= 4 {
				*VIEW_RECT.lock().unwrap() = Some((v[0], v[1], v[2], v[3]));
			}
		} else if let Some(rest) = l.strip_prefix("chat ") {
			// `chat in <text>` (host) / `chat out <text>` (our own, echoed by the app).
			let mut it = rest.splitn(2, ' ');
			let dir = it.next().unwrap_or("in");
			let text = it.next().unwrap_or("").trim().to_string();
			if !text.is_empty() {
				let mut log = CHAT_LOG.lock().unwrap();
				log.push((dir == "out", text));
				if log.len() > 200 {
					log.remove(0);
				}
				if dir != "out" {
					CHAT_UNREAD.fetch_add(1, Ordering::SeqCst);
					let mut t = CHAT_TOASTS.lock().unwrap();
					t.push((log.last().map(|m| m.1.clone()).unwrap_or_default(), std::time::Instant::now()));
					let over = t.len().saturating_sub(crate::overlay::BUBBLE_MAX);
					t.drain(..over);
				}
			}
		} else if let Some(json) = l.strip_prefix("fsjson ") {
			// Remote file listing for the Files view (same one-line JSON as linux.rs):
			// {"path":"…","entries":[{"name":…,"dir":…,"size":…},…]}.
			if let Ok(v) = serde_json::from_str::<serde_json::Value>(json) {
				let path = v["path"].as_str().unwrap_or("").to_string();
				let rows = v["entries"]
					.as_array()
					.map(|a| {
						a.iter()
							.filter_map(|e| {
								Some(crate::overlay::FsRow {
									name: e["name"].as_str()?.to_string(),
									dir: e["dir"].as_bool().unwrap_or(false),
									size: e["size"].as_u64().unwrap_or(0),
								})
							})
							.collect()
					})
					.unwrap_or_default();
				*FS_REMOTE.lock().unwrap() = (path, rows);
			}
		} else if let Some(rest) = l.strip_prefix("kin ") {
			// Relayed keyboard for the Chat composer (`kin t <text>` / `kin k <name>`,
			// same protocol as linux.rs) — wndproc translates no WM_CHAR/WM_KEYDOWN.
			let mut it = rest.splitn(2, ' ');
			match it.next() {
				Some("t") => {
					let text = it.next().unwrap_or("").to_string();
					if !text.is_empty() {
						EGUI_EVENTS.lock().unwrap().push(egui::Event::Text(text));
					}
				}
				Some("k") => {
					let key = match it.next().map(str::trim) {
						Some("enter") => {
							ENTER_IN.store(true, Ordering::SeqCst);
							None
						}
						// backspace / arrows / Ctrl+… word editing (overlay::relayed_edit_key).
						Some(name) => crate::overlay::relayed_edit_key(name),
						None => None,
					};
					if let Some((key, modifiers)) = key {
						let mut q = EGUI_EVENTS.lock().unwrap();
						for pressed in [true, false] {
							q.push(egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers });
						}
					}
				}
				_ => {}
			}
		// Stream-selection respawn seeds (C14 — mirrors linux.rs): the app pushes these
		// after a codec/monitor-switch respawn so the fresh renderer's Stream/Display views
		// show the user's last picks instead of falling back to built-in defaults.
		} else if let Some(rest) = l.strip_prefix("res ") {
			*RES_SEED.lock().unwrap() = Some(rest.trim().to_string());
		} else if let Some(rest) = l.strip_prefix("fps ") {
			*FPS_SEL_SEED.lock().unwrap() = Some(rest.trim().to_string());
		} else if let Some(rest) = l.strip_prefix("bitrate ") {
			*BITRATE_SEED.lock().unwrap() = Some(rest.trim().to_string());
		} else if let Some(rest) = l.strip_prefix("quality ") {
			*QUALITY_SEED.lock().unwrap() = Some(rest.trim().to_string());
		} else if let Some(rest) = l.strip_prefix("display ") {
			if let Ok(idx) = rest.trim().parse::<u32>() {
				DISPLAY_IDX_SEED.store(idx, Ordering::SeqCst);
			}
		} else if let Some(tok) = l.strip_prefix("k ") {
			// Controller overlay-nav (`k up|down|left|right|go|escape`, emitted by play.rs
			// while the overlay is open; same protocol as linux.rs). Windows never handled
			// it, so a pad could not drive the menu here at all (2026-11-11).
			let key = match tok.trim() {
				"left" => Some(egui::Key::ArrowLeft),
				"right" => Some(egui::Key::ArrowRight),
				"up" | "shifttab" => Some(egui::Key::ArrowUp),
				"down" | "tab" => Some(egui::Key::ArrowDown),
				"go" => Some(egui::Key::Enter),
				"escape" => Some(egui::Key::Escape),
				_ => None,
			};
			if let Some(key) = key {
				let mut q = EGUI_EVENTS.lock().unwrap();
				for pressed in [true, false] {
					q.push(egui::Event::Key {
						key,
						physical_key: None,
						pressed,
						repeat: false,
						modifiers: egui::Modifiers::default(),
					});
				}
			}
		} else if crate::overlay::audio_apps_line(l) {
			// The host's apps playing sound (`audioapps …`) for Audio → App sounds.
		} else if crate::overlay::call_line(l) {
			// The session's voice call (`callstate <phase> <since_ms> <name>`) for the Audio rows.
		} else if crate::overlay::audio_devices_line(l) {
			// This computer's mic / output devices for the Ses pickers: `micdevs <cur> <dev>…`,
			// `spkdevs …` (percent-encoded names, `*` = system default; overlay.rs).
		} else if l.trim_end() == "hpvol" || l.starts_with("hpvol ") {
			// DualSense headphone volume bars: `hpvol uuid:volume:rrggbb,...` (overlay.rs).
			crate::overlay::set_headsets(l.trim_end().strip_prefix("hpvol").unwrap_or(""));
		} else if let Some(rest) = l.strip_prefix("ctrls ") {
			// Connected controller list (game mode only):
			// `ctrls slot:kind:name:uuid:target:rumble,...`. 6-field (per-pad vibration);
			// 5/3-field legacy forms default the missing tail (rumble="medium", etc).
			// Underscores for spaces in kind/name; uuid/target/rumble are never underscored.
			// Mirrors linux.rs's CONTROLLERS static + parse (same protocol).
			let rest = rest.trim();
			let mut locked: Vec<String> = Vec::new();
			let list: Vec<(u8, String, String, String, String, String, bool)> = if rest.is_empty() {
				Vec::new()
			} else {
				rest.split(',')
					.filter_map(|e| {
						let mut p = e.splitn(8, ':');
						let slot: u8 = p.next()?.parse().ok()?;
						let kind = p.next()?.replace('_', " ");
						let name = p.next()?.replace('_', " ");
						let uuid = p.next().unwrap_or("").to_string();
						let target = p.next().unwrap_or("auto").to_string();
						let rumble = p.next().unwrap_or("medium").to_string();
						let disabled = p.next() == Some("1");
						// SPLIT MODE: 8th field = locked-to-this-session (1). Absent on
						// 7-field (split-off) lines → defaults unlocked.
						if p.next() == Some("1") {
							locked.push(uuid.clone());
						}
						Some((slot, kind, name, uuid, target, rumble, disabled))
					})
					.collect()
			};
			*CONTROLLERS.lock().unwrap() = list;
			*CONTROLLERS_LOCKED.lock().unwrap() = locked;
		}
		// `toast <text>` (and `hint …`) are drawn by the closed-state paint pass
		// (`paint_closed` via `draw_hint`), alongside the mini stats HUD and the
		// overlay-open button — see paint_closed below.
	}
	// stdin closed: the app is gone (or dropped us) — nothing will feed this stream again.
	STALLED.store(true, Ordering::SeqCst);
}

/// Draw the side-channel cursor with egui's painter (own foreground layer, over the
/// video and under nothing) — same shape as linux.rs's paint_cursor closure.
fn paint_side_cursor(ctx: &egui::Context, draw: Option<(egui::Pos2, egui::TextureId, egui::Vec2)>) {
	if let Some((pos, id, size)) = draw {
		let painter = ctx.layer_painter(egui::LayerId::new(
			egui::Order::Foreground,
			egui::Id::unique("pulsar-cursor-layer"),
		));
		painter.image(
			id,
			egui::Rect::from_min_size(pos, size),
			egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
			egui::Color32::WHITE,
		);
	}
}

// ---- System-shortcut capture owned by the renderer process --------------------------------
// While the user has taken control of the remote session AND this child holds the keyboard
// focus, Pulsar sends every key (Alt+Tab, Win, ...) to the remote instead of the local shell,
// like Moonlight's "capture system keyboard shortcuts". The app process' own hook is not
// called on some machines while Pulsar's window is in front, so the renderer runs one too.
// Gate: `SHORTCUT_CAPTURE` (engaged + focused, set by the event loop); otherwise every key
// passes straight through. The callback only queues; a writer thread prints `hkey` lines.
static SHORTCUT_CAPTURE: AtomicBool = AtomicBool::new(false);
/// `kbroute 1` (the app, Windows LL-hook capture): split screen with a keyboard locked to a
/// pane. The app tells keyboards apart through Raw Input, which never sees a key a hook
/// swallowed — so the hook lets ordinary keys through (the window drops them while engaged,
/// see the key handler) and swallows only the keys the OS acts on before any window
/// (`os_handled_key`).
static KB_ROUTE: AtomicBool = AtomicBool::new(false);

/// Win, Alt+Tab / Esc / F4 / Space, Ctrl+Esc: handled by the OS before any window gets them.
/// Same rule as the app's `kbdhook::devkeys::routed_system_key` (VKs here, evdev there).
fn os_handled_key(vk: u32, alt: bool, ctrl: bool) -> bool {
	matches!(vk, 0x5B | 0x5C) || (alt && matches!(vk, 0x09 | 0x1B | 0x73 | 0x20)) || (ctrl && vk == 0x1B)
}
/// `--hold-reveal`: stay hidden past the first frame until the app's `reveal` line (it waits
/// for the adaptive bitrate to settle, behind its "preparing" screen). `REVEAL` = that line.
static HOLD_REVEAL: AtomicBool = AtomicBool::new(false);
static REVEAL: AtomicBool = AtomicBool::new(false);
/// Safety net: show anyway this long after the first drawn frame if `reveal` never comes.
const REVEAL_FALLBACK: std::time::Duration = std::time::Duration::from_secs(10);
/// Ctrl key messages the system SYNTHESIZED (touchpad pinch = Ctrl + wheel) that the focused
/// child will receive next: they must not reach the remote as a held Ctrl — the app turns the
/// pinch into a real pinch (or a Ctrl-wrapped wheel step) itself.
static SKIP_CTRL_MSGS: AtomicU32 = AtomicU32::new(0);
static HKEY_TX: std::sync::OnceLock<Mutex<std::sync::mpsc::Sender<(u16, bool)>>> =
	std::sync::OnceLock::new();

unsafe extern "system" fn shortcut_hook_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
	use windows::Win32::UI::WindowsAndMessaging::{
		CallNextHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED, WM_KEYDOWN, WM_SYSKEYDOWN,
	};
	if code >= 0 && SHORTCUT_CAPTURE.load(Ordering::Relaxed) {
		let kb = &*(lp.0 as *const KBDLLHOOKSTRUCT);
		// Browser / volume / media / app-launch keys (VK 0xA6-0xB7) keep working on THIS
		// machine (local volume, play/pause): the remote has no use for them and swallowing
		// them left the laptop's volume keys dead while in control.
		let local_key = (0xA6..=0xB7).contains(&kb.vkCode);
		if kb.flags.0 & LLKHF_INJECTED.0 != 0 && matches!(kb.vkCode, 0x11 | 0xA2 | 0xA3) {
			SKIP_CTRL_MSGS.fetch_add(1, Ordering::Relaxed);
		}
		// Per-device routing: an ordinary key goes on to Raw Input (and this window).
		// LLKHF_ALTDOWN = 0x20.
		let ctrl = windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x11) as u16 & 0x8000 != 0;
		if KB_ROUTE.load(Ordering::Relaxed) && !os_handled_key(kb.vkCode, kb.flags.0 & 0x20 != 0, ctrl) {
			return CallNextHookEx(None, code, wp, lp);
		}
		if kb.flags.0 & LLKHF_INJECTED.0 == 0 && !local_key {
			let down = matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
			if let Some(tx) = HKEY_TX.get() {
				if let Ok(tx) = tx.try_lock() {
					let _ = tx.send((kb.vkCode as u16, down));
				}
			}
			return LRESULT(1); // acts on the remote only
		}
	}
	CallNextHookEx(None, code, wp, lp)
}

/// Start the `hkey` writer thread (once per renderer process). The hook itself is installed
/// by the event loop, see `set_shortcut_hook`.
fn start_shortcut_capture() {
	let (tx, rx) = std::sync::mpsc::channel::<(u16, bool)>();
	if HKEY_TX.set(Mutex::new(tx)).is_err() {
		return;
	}
	std::thread::spawn(move || {
		use std::io::Write as _;
		for (vk, down) in rx {
			println!("hkey {vk} {}", down as u8);
			let _ = std::io::stdout().flush();
		}
	});
}

/// Install / remove the shortcut hook the way SDL's keyboard grab does (Moonlight's "capture
/// system keyboard shortcuts"): on the thread that owns the focused window (this render
/// thread, which pumps its messages every frame) and at the moment control + focus are
/// taken, so it is the newest hook in the chain; removed again when control is released.
unsafe fn set_shortcut_hook(
	hook: &mut Option<windows::Win32::UI::WindowsAndMessaging::HHOOK>,
	on: bool,
) {
	use windows::Win32::UI::WindowsAndMessaging::{SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL};
	if on && hook.is_none() {
		let hmod = GetModuleHandleW(None).ok().map(|h| h.into());
		match SetWindowsHookExW(WH_KEYBOARD_LL, Some(shortcut_hook_proc), hmod, 0) {
			Ok(h) => *hook = Some(h),
			Err(e) => eprintln!("pulsar-render(win): shortcut hook install failed: {e}"),
		}
	} else if !on {
		if let Some(h) = hook.take() {
			let _ = UnhookWindowsHookEx(h);
		}
	}
}

const WM_HOOK_ON: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 0x31;
const WM_HOOK_OFF: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 0x32;

/// The thread that owns the shortcut hook: it does nothing but pump messages, so Windows always
/// gets the hook's answer at once. On the render thread a frame busy in decode / present could
/// let the first key after taking control slip past the hook (2026-11-15: the first Win press
/// opened the Start menu locally AND reached the host). 0 = could not be started.
fn shortcut_hook_thread() -> u32 {
	static TID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
	*TID.get_or_init(|| {
		let (tx, rx) = std::sync::mpsc::channel::<u32>();
		let spawned = std::thread::Builder::new().name("pulsar-kbd-hook".into()).spawn(move || unsafe {
			#[link(name = "kernel32")]
			extern "system" {
				fn GetCurrentThreadId() -> u32;
			}
			use windows::Win32::UI::WindowsAndMessaging::{
				DispatchMessageW, GetMessageW, PeekMessageW, TranslateMessage, MSG, PM_NOREMOVE,
			};
			let mut m = MSG::default();
			// Create this thread's message queue before anyone posts to it.
			let _ = PeekMessageW(&mut m, None, 0, 0, PM_NOREMOVE);
			let _ = tx.send(GetCurrentThreadId());
			let mut hook = None;
			while GetMessageW(&mut m, None, 0, 0).as_bool() {
				match m.message {
					// Re-installed on every take of control: the newest hook in the chain runs first.
					WM_HOOK_ON => {
						set_shortcut_hook(&mut hook, false);
						set_shortcut_hook(&mut hook, true);
					}
					WM_HOOK_OFF => set_shortcut_hook(&mut hook, false),
					_ => {
						let _ = TranslateMessage(&m);
						DispatchMessageW(&m);
					}
				}
			}
		});
		if spawned.is_err() {
			return 0;
		}
		rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap_or(0)
	})
}

/// Install (control taken + focus) / remove (released) the shortcut hook on its own thread.
fn post_shortcut_hook(on: bool) {
	use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;
	let tid = shortcut_hook_thread();
	if tid != 0 {
		// SAFETY: posting a plain message to our own thread's queue.
		let _ = unsafe { PostThreadMessageW(tid, if on { WM_HOOK_ON } else { WM_HOOK_OFF }, WPARAM(0), LPARAM(0)) };
	}
}

/// A Win key press reached the window itself while in control: the hook did not swallow it, so
/// Windows will open the Start menu when it is released. Tap an unassigned key (0xE8, the key
/// AutoHotkey's menu mask uses) while Win is held — Windows opens the Start menu only for a Win
/// press with no other key in between. The tap is injected: the hook lets it through and the
/// window drops it (see the key handler).
fn mask_start_menu() {
	use windows::Win32::UI::Input::KeyboardAndMouse::{
		SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
	};
	let key = |up: bool| INPUT {
		r#type: INPUT_KEYBOARD,
		Anonymous: INPUT_0 {
			ki: KEYBDINPUT {
				wVk: VIRTUAL_KEY(0xE8),
				wScan: 0,
				dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
				time: 0,
				dwExtraInfo: 0,
			},
		},
	};
	// SAFETY: two well-formed keyboard INPUTs.
	unsafe { SendInput(&[key(false), key(true)], std::mem::size_of::<INPUT>() as i32) };
}

/// Left/right-resolved virtual key for a WM_(SYS)KEY* message, matching what WH_KEYBOARD_LL
/// reports (VK_LCONTROL / VK_RMENU / VK_RSHIFT ...), so the app maps both sources the same way.
fn resolve_vk(wp: WPARAM, lp: LPARAM) -> u16 {
	use windows::Win32::UI::Input::KeyboardAndMouse::{MapVirtualKeyW, MAPVK_VSC_TO_VK_EX};
	let vk = wp.0 as u16;
	let extended = (lp.0 >> 24) & 1 == 1;
	match vk {
		0x10 => {
			let sc = ((lp.0 >> 16) & 0xff) as u32;
			match unsafe { MapVirtualKeyW(sc, MAPVK_VSC_TO_VK_EX) } as u16 {
				0 => 0xA0,
				v => v,
			}
		}
		0x11 => {
			if extended {
				0xA3
			} else {
				0xA2
			}
		}
		0x12 => {
			if extended {
				0xA5
			} else {
				0xA4
			}
		}
		v => v,
	}
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
	use windows::Win32::UI::WindowsAndMessaging::{
		WM_CAPTURECHANGED, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
		WM_SETFOCUS, WM_SYSKEYDOWN, WM_SYSKEYUP,
	};
	// ---- Keyboard (system-key capture) ---------------------------------------------
	// While control is engaged this child holds the keyboard focus (see event_loop), so the
	// app's WH_KEYBOARD_LL hook sees and swallows every key incl. Alt+Tab / Win (on some
	// machines the hook is never called while the WebView2 window has focus). Whatever still
	// reaches us here (the hook isn't running / didn't suppress it) goes to the app as a
	// `key <vk> <0|1>` line, into the same key handler. Engaged: never let DefWindowProc act
	// on it (Alt opening a menu, Alt+F4 closing Pulsar, F10).
	// A display change: the HDR output check walks the outputs again (`display_is_hdr`). Only
	// top-level windows get this broadcast; as a child window the stale-factory check
	// (IDXGIFactory1::IsCurrent) is what catches an HDR toggle.
	if msg == windows::Win32::UI::WindowsAndMessaging::WM_DISPLAYCHANGE {
		DISPLAY_CHANGED.store(true, Ordering::Relaxed);
	}
	// ---- Pen / touch (WM_POINTER) while engaged: reported to the app, no mouse made of it.
	if ENGAGED_R.load(Ordering::SeqCst) && !OPEN.load(Ordering::SeqCst) && pointer::on_pointer(hwnd, msg, wp) {
		return LRESULT(0);
	}
	if matches!(msg, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP) {
		use std::io::Write as _;
		let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
		let vk = resolve_vk(wp, lp);
		if matches!(vk, 0xA2 | 0xA3)
			&& SKIP_CTRL_MSGS
				.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
				.is_ok()
		{
			// The touchpad pinch's synthesized Ctrl: stays local (see SKIP_CTRL_MSGS).
			return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
		}
		// Our own Start-menu mask tap (mask_start_menu): nothing for the remote.
		if vk == 0xE8 {
			return LRESULT(0);
		}
		if down && matches!(vk, 0x5B | 0x5C) && ENGAGED_R.load(Ordering::SeqCst) {
			eprintln!("pulsar-render(win): Win key reached the window (hook missed it) — masking the Start menu");
			mask_start_menu();
		}
		println!("key {} {}", vk, down as u8);
		let _ = std::io::stdout().flush();
		if ENGAGED_R.load(Ordering::SeqCst) {
			return LRESULT(0);
		}
		return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
	}
	// Focus that lands here while NOT engaged (Windows restoring the last-focused child after
	// an Alt+Tab back) belongs to the app UI: hand it straight back to the parent (WebView2).
	if msg == WM_SETFOCUS && !ENGAGED_R.load(Ordering::SeqCst) {
		use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
		use windows::Win32::UI::WindowsAndMessaging::GetParent;
		if let Ok(p) = unsafe { GetParent(hwnd) } {
			let _ = unsafe { SetFocus(Some(p)) };
		}
		return LRESULT(0);
	}
	// ---- Capture-leak guard (races the OPEN flag) ----------------------------------
	// If OPEN flips false→true between WM_LBUTTONDOWN (SetCapture in closed state) and
	// the matching WM_LBUTTONUP, the up-edge handler below is skipped (it lives inside
	// the `!OPEN` block), so the mouse capture leaks and BTN_DRAG stays armed.
	// Fix: unconditional handlers placed BEFORE the OPEN gate.
	//
	// WM_CAPTURECHANGED — system or another window stole capture; just disarm.
	// (Do NOT call ReleaseCapture here — we no longer hold capture.)
	if msg == WM_CAPTURECHANGED {
		// Use try_lock so that if the lock is already held (e.g. ReleaseCapture was called
		// from inside the WM_LBUTTONUP handler while the guard was still live) this
		// re-entrant call skips instead of deadlocking the render thread.
		if let Ok(mut g) = BTN_DRAG.try_lock() {
			*g = None;
		}
		return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
	}
	// WM_LBUTTONUP while OPEN is true — release a capture that was set while CLOSED
	// but not yet released (the OPEN gate flipped between DOWN and UP).
	// Drop the event so it is not injected into egui as a phantom click.
	if msg == WM_LBUTTONUP && OPEN.load(Ordering::SeqCst) {
		if BTN_DRAG.lock().unwrap().take().is_some() {
			use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
			unsafe {
				let _ = ReleaseCapture();
			}
			return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
		}
	}
	// ---- end capture-leak guard ----------------------------------------------------

	// Overlay CLOSED: hide the cursor while input is captured (engage state from the
	// app), and treat a left-click as either the overlay-open button (hit-test — the
	// webview hotspot is buried under this child on Windows) or click-to-engage.
	if !OPEN.load(Ordering::SeqCst) {
		use windows::Win32::UI::WindowsAndMessaging::{SetCursor, WM_SETCURSOR};
		if msg == WM_SETCURSOR && hide_local_cursor() {
			unsafe { SetCursor(None) };
			return LRESULT(1);
		}
		if msg == WM_LBUTTONDOWN {
			use std::io::Write as _;
			// Button hit-test in egui POINTS (same clamp as overlay::draw_open_button).
			let p = lparam_xy(lp);
			let mut rc = RECT::default();
			let _ = unsafe { GetClientRect(hwnd, &mut rc) };
			let (sw, sh) = (
				(rc.right - rc.left) as f32 / overlay_ppp(),
				(rc.bottom - rc.top) as f32 / overlay_ppp(),
			);
			let mut hit_btn = false;
			let (mut bx, mut by) = *OVBTN_POS.lock().unwrap();
			if OVERLAY_BTN.load(Ordering::SeqCst) {
				let bs = crate::overlay::BTN_SIZE;
				bx = bx.clamp(0.0, (sw - bs).max(0.0));
				by = by.clamp(0.0, (sh - bs).max(0.0));
				hit_btn = p.x >= bx && p.x <= bx + bs && p.y >= by && p.y <= by + bs;
			}
			if let Some(b) = (!hit_btn).then(|| crate::overlay::call_btn_at(p)).flatten() {
				// The in-call card: its mic switch / hang-up (not click-to-engage).
				let (field, val) = b.command(MIC_ON.load(Ordering::SeqCst));
				if field == "mic" {
					MIC_ON.store(val == "on", Ordering::SeqCst);
				}
				println!("ov set {field} {val}");
				let _ = std::io::stdout().flush();
			} else if !hit_btn && crate::overlay::bubble_at(p) {
				// A chat bubble: open the overlay on the Chat (not click-to-engage).
				crate::overlay::open_to_chat();
				println!("ov toggle");
				let _ = std::io::stdout().flush();
			} else if hit_btn {
				// Click vs drag is decided on the UP edge (≤3 pt = click → toggle).
				use windows::Win32::UI::Input::KeyboardAndMouse::SetCapture;
				unsafe { SetCapture(hwnd) };
				*BTN_DRAG.lock().unwrap() = Some((p.x, p.y, bx, by, false));
			} else if crate::overlay::pip_on() && !ENGAGED_R.load(Ordering::SeqCst) {
				// Picture-in-picture (issue #18): a press is a window drag or a click the app
				// turns into "take control" / "bring back" (double click) — decided below.
				use windows::Win32::UI::Input::KeyboardAndMouse::SetCapture;
				unsafe { SetCapture(hwnd) };
				*PIP_PRESS.lock().unwrap() = Some((p.x, p.y));
			} else if !STALLED.load(Ordering::Relaxed) {
				// Click-to-engage; the engaging click is not forwarded to the host. Not while
				// the stream is stopped: there is no picture to control.
				println!("ov engage");
				let _ = std::io::stdout().flush();
			}
			return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
		}
		// Picture-in-picture press: moved past a few points → the app drags the window (it
		// still holds the button); let go in place → `pipclick`.
		if msg == WM_MOUSEMOVE || msg == WM_LBUTTONUP {
			let press = *PIP_PRESS.lock().unwrap();
			if let Some((x0, y0)) = press {
				use std::io::Write as _;
				use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
				let p = lparam_xy(lp);
				let moved = (p.x - x0).abs() + (p.y - y0).abs() > 5.0;
				if msg == WM_LBUTTONUP || moved {
					*PIP_PRESS.lock().unwrap() = None;
					unsafe {
						let _ = ReleaseCapture();
					}
					println!("{}", if msg == WM_LBUTTONUP { "ov pipclick" } else { "ov pipdrag" });
					let _ = std::io::stdout().flush();
				}
				return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
			}
		}
		if msg == WM_MOUSEMOVE {
			let mut g = BTN_DRAG.lock().unwrap();
			if let Some((dx0, dy0, bx0, by0, moved)) = g.as_mut() {
				let p = lparam_xy(lp);
				let (dx, dy) = (p.x - *dx0, p.y - *dy0);
				if dx.abs() + dy.abs() > 3.0 {
					*moved = true;
				}
				if *moved {
					let mut rc = RECT::default();
					let _ = unsafe { GetClientRect(hwnd, &mut rc) };
					let (sw, sh) = (
						(rc.right - rc.left) as f32 / overlay_ppp(),
						(rc.bottom - rc.top) as f32 / overlay_ppp(),
					);
					let bs = crate::overlay::BTN_SIZE;
					let nx = (*bx0 + dx).clamp(0.0, (sw - bs).max(0.0));
					let ny = (*by0 + dy).clamp(0.0, (sh - bs).max(0.0));
					*OVBTN_POS.lock().unwrap() = (nx, ny); // live visual follow
				}
				return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
			}
		}
		if msg == WM_LBUTTONUP {
			// DEADLOCK FIX: bind-and-drop the MutexGuard in a let-statement so it is
			// released at the trailing ';' BEFORE ReleaseCapture() fires.  If we kept
			// the guard alive inside an `if let` scrutinee the Mutex would still be
			// locked when ReleaseCapture() synchronously sends WM_CAPTURECHANGED back
			// into this same thread, hitting the handler above and trying to re-lock
			// the non-reentrant Mutex → deadlock (render thread frozen permanently).
			let taken = BTN_DRAG.lock().unwrap().take(); // guard dropped here at ';'
			if let Some((_, _, _, _, moved)) = taken {
				use std::io::Write as _;
				use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
				unsafe {
					let _ = ReleaseCapture();
				}
				if moved {
					let (x, y) = *OVBTN_POS.lock().unwrap();
					// Persist through the app (frontend mirrors + re-seeds on respawn).
					println!("ov set btnpos {x:.0},{y:.0}");
				} else {
					println!("ov toggle");
				}
				let _ = std::io::stdout().flush();
				return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
			}
		}
	}
	// Only collect input while the overlay is open (we hold mouse capture then) — and drawn here:
	// a picture-in-picture session's menu lives in its own window (menu.rs), which feeds it.
	if OPEN.load(Ordering::SeqCst) && !MENU_POPUP.load(Ordering::SeqCst) {
		push_pointer(msg, wp, lp);
	}
	unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// Mouse message → egui event for the open overlay (the video window's, or the PiP menu
/// window's). True when it was one.
fn push_pointer(msg: u32, wp: WPARAM, lp: LPARAM) -> bool {
	use windows::Win32::UI::WindowsAndMessaging::{
		WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP,
	};
	let mut ev = EGUI_EVENTS.lock().unwrap();
	let m = egui::Modifiers::default();
	match msg {
		WM_MOUSEMOVE => {
			let p = lparam_xy(lp);
			*POINTER.lock().unwrap() = (p.x, p.y);
			ev.push(egui::Event::PointerMoved(p));
		}
		WM_LBUTTONDOWN | WM_LBUTTONUP => {
			let p = lparam_xy(lp);
			ev.push(egui::Event::PointerButton {
				pos: p,
				button: egui::PointerButton::Primary,
				pressed: msg == WM_LBUTTONDOWN,
				modifiers: m,
			});
		}
		WM_RBUTTONDOWN | WM_RBUTTONUP => {
			let p = lparam_xy(lp);
			ev.push(egui::Event::PointerButton {
				pos: p,
				button: egui::PointerButton::Secondary,
				pressed: msg == WM_RBUTTONDOWN,
				modifiers: m,
			});
		}
		WM_MOUSEWHEEL => {
			let delta = ((wp.0 >> 16) & 0xffff) as i16 as f32 / 120.0;
			ev.push(egui::Event::MouseWheel {
				unit: egui::MouseWheelUnit::Line,
				delta: egui::vec2(0.0, delta),
				phase: egui::TouchPhase::Move,
				source: egui::MouseWheelSource::Wheel,
				modifiers: m,
			});
		}
		_ => return false,
	}
	true
}

/// The D3D11 device + swapchain + child window + the decode→present chain.
struct Renderer {
	hwnd: HWND,
	parent: HWND,
	device: ID3D11Device,
	context: ID3D11DeviceContext,
	swap: IDXGISwapChain1,
	rtv: Option<ID3D11RenderTargetView>,
	width: u32,
	height: u32,
	// Child position within the parent client area (frontend `viewrect`; 0,0 = full fill).
	x: i32,
	y: i32,
	// Video chain (built lazily): MF decoder + NV12→RGB VideoProcessor.
	decoder: Option<decode::Decoder>,
	present: Option<present::Present>,
	codec: Codec,
	// Decoded source size (from the NV12 texture); drives the letterbox + processor rebuild.
	src_w: u32,
	src_h: u32,
	// Last decoded NV12 frame (an owned, single-slice texture from sample_to_texture — NOT a
	// recycled MFT pool surface, so holding it is safe). Re-blt during a video STALL so the
	// overlay/HUD/cursor keep painting over the last frame instead of freezing (Linux-parity:
	// linux.rs re-presents `last` every vsync). Cleared on resolution change so a stale frame
	// is never re-presented through a mismatched VideoProcessor.
	last_nv12: Option<ID3D11Texture2D>,
	// Newest picture of an AU burst decoded without presenting (`on_access_unit(.., false)`);
	// the render loop presents it once the burst is through. Owned texture, like `last_nv12`.
	held_back: Option<ID3D11Texture2D>,
	// Frame pacing (`PACE`, Menu → Streaming → "Frame pacing"): decoded pictures wait here and
	// leave ONE per display refresh, oldest first (see `pace_tick`).
	pace_q: std::collections::VecDeque<ID3D11Texture2D>,
	// The compositor refresh the last paced picture went out on (`DWM_TIMING_INFO::cRefresh`).
	pace_refresh: u64,
	// Queue depth at each of the last refreshes (Moonlight's adaptive-depth signal).
	pace_depths: PaceDepths,
	// The stream's mode: game paces with a shallower queue (latency) than remote.
	mode: crate::overlay::Mode,
	// fps counter for the `vidsink-fps` HUD line + self-measured stream metrics
	// (bytes → mbps, decode wall time → ms) so the overlay shows real numbers
	// without an app-side echo (the stdin `stat` line never arrives on Windows).
	frames: u32,
	last_fps_at: std::time::Instant,
	bytes: u64,
	dec_ms_acc: f32,
	dec_n: u32,
	// ZERO-OUTPUT WATCHDOG of the CURRENT decoder instance: access units in and no picture out
	// (an async-only HW MFT driven synchronously, an MFT wedged on this stream, a driver that
	// fails every frame) replaces it, see `health`.
	health: health::Health,
	// No decoder works for this stream (`give_up`): the app was told, and when to try again in
	// case it had nothing else to switch to (ms on `dec_clock`).
	nodec_told: bool,
	reopen_at: Option<u64>,
	// Mid-stream decoder stall watch (stream::recovery::DecodeStall) and its ms clock.
	dec_stall: crate::stream::recovery::DecodeStall,
	dec_clock: std::time::Instant,
	// The child window is created HIDDEN and shown on the first decoded frame (see
	// `event_loop`): until then the app's connecting/loading screen must stay visible.
	shown: bool,
	// Last `vidsink-vrect` reported to the app (video area as client fractions).
	last_vrect: (f32, f32, f32, f32),
	// Last `vidsink-ovbtn` reported (the closed-state open button, client fractions; None =
	// not on screen). The app's free-cursor handover treats it as outside the video.
	last_ovbtn: Option<(f32, f32, f32, f32)>,
	// When the first frame was drawn (the `--hold-reveal` fallback clock).
	first_drawn: Option<std::time::Instant>,
	// Compositor clock boost state (see `boost_compositor`) + seconds at ≤ 60 fps.
	compositor_boosted: bool,
	low_fps_secs: u32,
	// Side-channel cursor: uploaded egui texture + hotspot/dims (points come from the
	// statics fed over stdin; re-uploaded when CURSOR_IMG_GEN moves).
	cursor_tex: Option<egui::TextureHandle>,
	cursor_gen: u64,
	cursor_hot: (f32, f32),
	cursor_dims: (f32, f32),
	// egui overlay (same overlay.rs UI as Linux), painted on the swapchain after the video.
	egui_ctx: egui::Context,
	painter: Option<egui_paint::EguiPaint>,
	// The Pulsar menu's own window while a picture-in-picture session has it open (menu.rs).
	menu: Option<menu::MenuWin>,
	ostate: crate::overlay::OverlayState,
	// Frame-persistent overlay UI state (current page, chat composer, local file pane).
	ov_ui: crate::overlay::UiState,
	was_open: bool,
	// HDR10 output (win/hdr.rs): the swapchain is R10G10B10A2 + the PQ BT.2020 colour space
	// while an HDR10 stream plays on a monitor in HDR mode; B8G8R8A8 SDR otherwise.
	hdr_swap: bool,
	// Is the monitor this window is on in HDR mode? Cheap re-check at most every 500 ms
	// (`display_is_hdr`): the outputs are walked again only when the window changed monitor or
	// the cached DXGI factory went stale (an HDR toggle / display change).
	display_hdr: bool,
	display_hdr_at: Option<std::time::Instant>,
	display_hdr_mon: windows::Win32::Graphics::Gdi::HMONITOR,
	display_hdr_factory: Option<windows::Win32::Graphics::Dxgi::IDXGIFactory1>,
	// The swapchain refused HDR10 on this monitor: stay SDR (tone-mapped) without retrying
	// every check (each retry is a ResizeBuffers hitch) until the display setup changes.
	hdr_swap_refused: bool,
}

impl Renderer {
	/// Give the window back before a rebuild: release everything that holds the swapchain,
	/// then clear and flush the context. D3D11 destroys a released flip-model swapchain only
	/// at the next flush, and until it is really gone `CreateSwapChainForHwnd` on the same
	/// window fails with "Access is denied" — which is what the rebuild after a device loss
	/// got (2026-11-14), every time. Returns what the next renderer takes over: the overlay
	/// state and the surface size.
	fn retire(self) -> (crate::overlay::OverlayState, crate::overlay::UiState, u32, u32) {
		let Renderer {
			context,
			swap,
			rtv,
			decoder,
			present,
			last_nv12,
			held_back,
			pace_q,
			painter,
			menu,
			cursor_tex,
			ostate,
			ov_ui,
			width,
			height,
			..
		} = self;
		// Views and textures of the back buffer first, the swapchain last.
		drop((menu, painter, cursor_tex, present, decoder, last_nv12, held_back, pace_q, rtv));
		drop(swap);
		// SAFETY: the immediate context of this thread's device; both calls take no arguments.
		unsafe {
			context.ClearState();
			context.Flush();
		}
		(ostate, ov_ui, width.max(1), height.max(1))
	}

	/// Create the D3D11 device (BGRA + VIDEO support for the later VideoProcessor; on the GPU
	/// that decodes `codec`, see `adapter`) and a
	/// flip-model swapchain bound to the child window.
	unsafe fn new(
		hwnd: HWND,
		parent: HWND,
		w: u32,
		h: u32,
		codec: Codec,
		mode: crate::overlay::Mode,
	) -> Result<Self> {
		let (device, context, other_gpu) = adapter::device_for(codec)?;
		if other_gpu {
			eprintln!("pulsar-render(win): the default GPU does not decode {codec:?} — using another one");
		}

		// DXGI factory from the device → CreateSwapChainForHwnd (flip-model, low-latency).
		let dxgi_device: IDXGIDevice = device.cast()?;
		let adapter = dxgi_device.GetAdapter()?;
		let factory: IDXGIFactory2 = adapter.GetParent()?;
		let desc = DXGI_SWAP_CHAIN_DESC1 {
			Width: w.max(1),
			Height: h.max(1),
			Format: DXGI_FORMAT_B8G8R8A8_UNORM,
			SampleDesc: DXGI_SAMPLE_DESC {
				Count: 1,
				Quality: 0,
			},
			BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
			BufferCount: 2,
			SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
			..Default::default()
		};
		let swap = factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)?;

		// egui overlay: same UI as Linux. The painter is created up front (device available);
		// if it fails the overlay is simply unavailable (video unaffected).
		let egui_ctx = egui::Context::default();
		crate::overlay::apply_theme(&egui_ctx);
		// Linux's ppp at 100 % scaling, multiplied by this display's DPI scale.
		refresh_overlay_ppp(hwnd);
		egui_ctx.set_pixels_per_point(overlay_ppp());
		let painter = egui_paint::EguiPaint::new(&device).ok();
		let ostate = crate::overlay::OverlayState {
			mode,
			conn_label: "P2P".into(),
			..Default::default()
		};

		let mut r = Self {
			hwnd,
			parent,
			device,
			context,
			swap,
			rtv: None,
			width: w.max(1),
			height: h.max(1),
			x: 0,
			y: 0,
			decoder: None,
			present: None,
			codec,
			src_w: 0,
			src_h: 0,
			last_nv12: None,
			held_back: None,
			pace_q: std::collections::VecDeque::new(),
			pace_refresh: 0,
			pace_depths: PaceDepths::default(),
			mode,
			frames: 0,
			last_fps_at: std::time::Instant::now(),
			bytes: 0,
			dec_ms_acc: 0.0,
			dec_n: 0,
			health: health::Health::opened(health::Path::Gpu),
			nodec_told: false,
			reopen_at: None,
			dec_stall: Default::default(),
			dec_clock: std::time::Instant::now(),
			shown: false,
			last_vrect: (-1.0, -1.0, -1.0, -1.0),
			last_ovbtn: None,
			first_drawn: None,
			compositor_boosted: false,
			low_fps_secs: 0,
			cursor_tex: None,
			cursor_gen: 0,
			cursor_hot: (0.0, 0.0),
			cursor_dims: (0.0, 0.0),
			egui_ctx,
			painter,
			menu: None,
			ostate,
			ov_ui: Default::default(),
			was_open: false,
			hdr_swap: false,
			display_hdr: false,
			display_hdr_at: None,
			display_hdr_mon: Default::default(),
			display_hdr_factory: None,
			hdr_swap_refused: false,
		};
		r.make_rtv()?;
		Ok(r)
	}

	/// Run egui for one frame and paint the overlay onto the swapchain back buffer (over the
	/// video). Only when OPEN. Selector changes flow OUT as `ov …` stdout lines (same as Linux).
	unsafe fn paint_overlay(&mut self) {
		let open = OPEN.load(Ordering::SeqCst);
		// Open↔close edge bookkeeping. NO SetCapture while open: the child receives its
		// own clicks anyway (it is the window under the cursor), and holding the mouse
		// capture made the FIRST click on another application vanish into this window
		// (the user had to click twice to switch apps).
		if open != self.was_open {
			if open {
				// The Files view re-requests the remote listing once per overlay visit.
				self.ov_ui.remote_requested = false;
			} else {
				EGUI_EVENTS.lock().unwrap().clear();
				ENTER_IN.store(false, Ordering::SeqCst);
				// Stream-restarting choices made in the menu apply now that it's closed.
				for c in crate::overlay::take_deferred(&mut self.ov_ui) {
					apply_ov_cmd(&mut self.ostate, c);
				}
				use std::io::Write;
				let _ = std::io::stdout().flush();
			}
			self.was_open = open;
		}
		// A picture-in-picture session's menu is drawn in its own window beside the PiP (menu.rs);
		// the PiP itself keeps showing the video with the closed-state chrome.
		// Only when the PiP is too small to hold the menu: a big enough one shows it inside.
		let pip_menu = open
			&& crate::overlay::pip_on()
			&& !crate::overlay::menu_fits(self.width as f32 / overlay_ppp(), self.height as f32 / overlay_ppp());
		MENU_POPUP.store(pip_menu, Ordering::SeqCst);
		if !pip_menu {
			if let Some(m) = self.menu.as_mut() {
				m.hide();
			}
		}
		if !open {
			self.paint_closed();
			return;
		}
		if pip_menu {
			// No closed-state chrome on the PiP meanwhile: a second pass of the same egui
			// context without the menu's widgets each frame made egui drop the press, so no click
			// in the menu ever completed.
			// Sized to the panel as last laid out (each page has its own height).
			let sz = crate::overlay::menu_size(&self.egui_ctx) * overlay_ppp();
			let (pw, ph) = (sz.x.ceil() as i32, sz.y.ceil() as i32);
			if self.menu.is_none() {
				match menu::MenuWin::new(&self.device, self.hwnd, pw, ph) {
					Ok(m) => self.menu = Some(m),
					Err(e) => eprintln!("pulsar-render(win): PiP menu window failed: {e}"),
				}
			}
			if let Some(m) = self.menu.as_mut() {
				m.show(&self.device, self.hwnd, pw, ph);
				// A click anywhere else closes it (the in-window menu's click-beside rule).
				if m.clicked_outside(self.hwnd) {
					apply_ov_cmd(&mut self.ostate, crate::overlay::OverlayCmd::Close);
					use std::io::Write as _;
					let _ = std::io::stdout().flush();
				}
			}
		}
		self.apply_caps_seed();
		self.sync_cursor_tex();
		let cursor_draw = self.cursor_draw();
		let Some(painter) = self.painter.as_mut() else {
			return;
		};
		// Where the menu is drawn: the PiP menu window, or this window over the video.
		let (rtv, target_w, target_h) = match self.menu.as_ref().filter(|_| pip_menu) {
			Some(m) => match m.rtv.clone() {
				Some(r) => (r, m.width, m.height),
				None => return,
			},
			None => match self.rtv.clone() {
				Some(r) => (r, self.width, self.height),
				None => return,
			},
		};
		if pip_menu {
			// A fresh surface each frame (flip-model back buffers are undefined after Present);
			// the panel's own colour, so its rounded corners don't show a different one.
			let c = [0.07f32, 0.07, 0.09, 1.0];
			self.context.ClearRenderTargetView(&rtv, &c);
		}

		// Live stats: self-measured by tick_fps (fps/decode/mbps) — or stdin `stat …`
		// if the app ever sends one. The latency tile prefers the keepalive RTT.
		let s = *STATS.lock().unwrap();
		if s[0] > 0.0 {
			self.ostate.fps = s[0];
			self.ostate.latency_ms = s[1];
			self.ostate.decode_ms = s[2];
			self.ostate.mbps = s[3];
		}
		let rtt = RTT_DMS.load(Ordering::Relaxed) as f32 / 10.0;
		if rtt > 0.0 {
			self.ostate.latency_ms = rtt;
		}
		self.ostate.jitter_ms = crate::overlay::jitter_from_dms(JITTER_DMS.load(Ordering::Relaxed));
		self.ostate.host_active = HOST_ENC.lock().unwrap().clone();
		self.ostate.open = true;
		self.ostate.pace = PACE.load(Ordering::SeqCst);
		// Mirror the closed-state chrome toggles every frame (like linux.rs) so the
		// overlay rows show + apply the live values (stdin echoes land here too).
		self.ostate.stats_hud = STATS_HUD.load(Ordering::SeqCst);
		self.ostate.cur_label = CUR_LABEL.load(Ordering::SeqCst);
		self.ostate.watch = WATCH.load(Ordering::SeqCst);
		self.ostate.overlay_btn = OVERLAY_BTN.load(Ordering::SeqCst);
		self.ostate.btn_pos = *OVBTN_POS.lock().unwrap();
		// Session audio truth (linux.rs parity) → the Ses section's live highlight.
		self.ostate.audio_tx = AUDIO_TX.load(Ordering::SeqCst);
		self.ostate.audio_mute = AUDIO_MUTE.load(Ordering::SeqCst);
		self.ostate.mic_on = MIC_ON.load(Ordering::SeqCst);
		// Live fit-mode truth (the Display section's highlight follows whatever set
		// it last — the overlay click or a `fit` stdin line). Linux-parity.
		self.ostate.fit = present::fit_label().to_string();

		// Build RawInput (ppp = 1.0, so points == physical px). Drain the wndproc events.
		let events = std::mem::take(&mut *EGUI_EVENTS.lock().unwrap());
		// screen_rect is in POINTS (physical ÷ ppp), matching linux.rs.
		let raw = egui::RawInput {
			screen_rect: Some(egui::Rect::from_min_size(
				egui::pos2(0.0, 0.0),
				egui::vec2(target_w as f32 / overlay_ppp(), target_h as f32 / overlay_ppp()),
			)),
			events,
			..Default::default()
		};

		// Run the shared overlay UI; collect interaction commands.
		let ostate = &mut self.ostate;
		ostate.chat = CHAT_LOG.lock().unwrap().clone();
		// Reading the chat clears the unread badge; new arrivals while the Chat view
		// is on screen count as read immediately.
		let in_chat = self.ov_ui.view == crate::overlay::View::Chat;
		let seen = if in_chat { CHAT_UNREAD.swap(0, Ordering::SeqCst) } else { 0 };
		if in_chat {
			CHAT_TOASTS.lock().unwrap().clear();
		}
		crate::overlay::mark_new_chat(&mut self.ov_ui, in_chat, ostate.chat.len(), seen);
		ostate.chat_unread = CHAT_UNREAD.load(Ordering::SeqCst);
		{
			let (p, rows) = &*FS_REMOTE.lock().unwrap();
			ostate.fs_remote_path = p.clone();
			ostate.fs_remote = rows.clone();
		}
		ostate.chat_enter = ENTER_IN.swap(false, Ordering::SeqCst);
		// Connected controllers (game mode only — sent by play.rs gilrs reader via `ctrls` line).
		// The per-pad vibration level rides in each entry's 6th field.
		ostate.controllers = CONTROLLERS.lock().unwrap().clone();
		ostate.controllers_locked = CONTROLLERS_LOCKED.lock().unwrap().iter().cloned().collect();
		let ov_ui = &mut self.ov_ui;
		let mut cmds = Vec::new();
		// Alone in its window: no scrim, the panel at the corner (the window is its size).
		ostate.bare = pip_menu;
		let mut out = self.egui_ctx.run_pass(raw, |ctx| {
			cmds = crate::overlay::draw(ctx, ostate, ov_ui);
			// Show the "stream stopped" indicator even while the overlay is open so the
			// user sees the state change regardless of whether the overlay is up.
			// (Windows respawns the renderer on a codec switch, so there is no local
			// SWITCHING state here — only STALLED applies.)
			if STALLED.load(Ordering::Relaxed) {
				crate::overlay::draw_stalled(ctx);
			} else if RECOVERING.load(Ordering::Relaxed) {
				crate::overlay::draw_recovering(ctx);
			}
			paint_side_cursor(ctx, cursor_draw);
		});
		// Apply + emit commands (mirrors desktop.rs / the Linux backend).
		for c in cmds {
			apply_ov_cmd(&mut self.ostate, c);
		}
		use std::io::Write;
		let _ = std::io::stdout().flush();

		// Upload texture deltas, then paint the tessellated primitives over the video.
		let _ = painter.update_textures(&self.device, &self.context, &mut out.textures_delta);
		let prims = self
			.egui_ctx
			.tessellate(out.shapes, self.egui_ctx.pixels_per_point());
		let _ = painter.paint(
			&self.device,
			&self.context,
			&rtv,
			[target_w, target_h],
			self.egui_ctx.pixels_per_point(),
			&prims,
		);
		if pip_menu {
			if let Some(m) = self.menu.as_ref() {
				m.present();
			}
		}
	}

	/// (Re)upload the side-channel cursor texture when a new `cursorimg` arrived.
	fn sync_cursor_tex(&mut self) {
		let gen = CURSOR_IMG_GEN.load(Ordering::SeqCst);
		if gen == self.cursor_gen {
			return;
		}
		self.cursor_gen = gen;
		let img = CURSOR_IMG.lock().unwrap().clone();
		if let Some(c) = img {
			let color = egui::ColorImage::from_rgba_unmultiplied([c.w, c.h], &c.rgba);
			self.cursor_tex = Some(self.egui_ctx.load_texture(
				"pulsar-side-cursor",
				color,
				egui::TextureOptions::NEAREST,
			));
			self.cursor_hot = (c.hot_x, c.hot_y);
			self.cursor_dims = (c.w as f32, c.h as f32);
		}
	}

	/// Side-channel cursor draw data: position in egui POINTS over the video's
	/// aspect-fit letterbox rect (same math as present.rs::dest_rect), or `None`
	/// when there is no side cursor / no video yet.
	/// A host-screen point (normalized 0..1) on this window, in egui points — the same fit-mode
	/// mapping the video Blt and the side cursor use.
	fn video_point(&self, nx: f32, ny: f32) -> Option<egui::Pos2> {
		if self.src_w == 0 || self.src_h == 0 {
			return None;
		}
		let (vw, vh) = present::displayed_dims(self.src_w, self.src_h);
		let (iw, ih) = (vw as f32, vh as f32);
		let ((sx, sy, sw, sh), (dx, dy, dw, dh)) = present::fit_rects(iw, ih, self.width as f32, self.height as f32);
		let (kx, ky) = (dw / sw.max(1.0), dh / sh.max(1.0));
		Some(egui::pos2((dx + (nx * iw - sx) * kx) / overlay_ppp(), (dy + (ny * ih - sy) * ky) / overlay_ppp()))
	}

	fn cursor_draw(&self) -> Option<(egui::Pos2, egui::TextureId, egui::Vec2)> {
		let (nx, ny) = (*CURSOR_POS.lock().unwrap())?;
		let tex = self.cursor_tex.as_ref()?;
		if self.src_w == 0 || self.src_h == 0 {
			return None;
		}
		// Displayed (upright) space — the side cursor is normalized over the host's logical
		// desktop, which is what the rotated Blt shows.
		let (vw, vh) = present::displayed_dims(self.src_w, self.src_h);
		let (iw, ih) = (vw as f32, vh as f32);
		let (ow, oh) = (self.width as f32, self.height as f32);
		// Same fit-mode rects the video Blt uses — the cursor must track the video
		// through fit/stretch/original (original = a center CROP, so the source
		// position maps through the visible source window, not the full frame).
		let ((sx, sy, sw, sh), (dx, dy, dw, dh)) = present::fit_rects(iw, ih, ow, oh);
		// Host-pixel → displayed-pixel scale (the same factor the position uses). The
		// side-channel cursor bitmap/hotspot arrive in raw host pixels, so its drawn
		// size AND hotspot must scale by this too or the tip mis-aligns / shape is the
		// wrong size whenever the video isn't shown at 1:1 host resolution.
		let (kx, ky) = (dw / sw.max(1.0), dh / sh.max(1.0));
		let px = dx + (nx * iw - sx) * kx;
		let py = dy + (ny * ih - sy) * ky;
		let pos = egui::pos2(
			(px - self.cursor_hot.0 * kx) / overlay_ppp(),
			(py - self.cursor_hot.1 * ky) / overlay_ppp(),
		);
		let size = egui::vec2(
			self.cursor_dims.0 * kx / overlay_ppp(),
			self.cursor_dims.1 * ky / overlay_ppp(),
		);
		Some((pos, tex.id(), size))
	}

	/// Apply a pending caps line (host codec/encoder lists + active request + conn
	/// label) to the overlay state — one-shot per received line.
	fn apply_caps_seed(&mut self) {
		if let Some((codecs, encoders, codec, encoder, conn)) = CAPS_SEED.lock().unwrap().take() {
			self.ostate.host_codecs = codecs;
			self.ostate.host_encoders = encoders;
			if !codec.is_empty() {
				self.ostate.codec = codec;
			}
			if !encoder.is_empty() {
				self.ostate.encoder = encoder;
			}
			if !conn.is_empty() {
				self.ostate.conn_label = conn;
			}
		}
		// Stream-selection respawn seeds (C14): apply once per respawn seed, then clear,
		// so the overlay can update them live via emit_cmd thereafter.
		if let Some(v) = RES_SEED.lock().unwrap().take() {
			self.ostate.res = v;
		}
		if let Some(v) = FPS_SEL_SEED.lock().unwrap().take() {
			self.ostate.fps_sel = v;
		}
		if let Some(v) = BITRATE_SEED.lock().unwrap().take() {
			self.ostate.bitrate = v;
		}
		if let Some(v) = QUALITY_SEED.lock().unwrap().take() {
			self.ostate.quality = v;
		}
		{
			let idx = DISPLAY_IDX_SEED.load(Ordering::SeqCst);
			if idx != u32::MAX {
				self.ostate.display_idx = idx;
				DISPLAY_IDX_SEED.store(u32::MAX, Ordering::SeqCst);
			}
		}
		// Host monitor list (persists across frames; cloned each frame so the Display picker
		// stays populated — mirrors linux.rs / desktop.rs). Empty/single = no picker.
		self.ostate.displays = DISPLAYS.lock().unwrap().clone();
	}

	/// Closed-state chrome (Linux-parity with linux.rs's `else` paint branch): the mini
	/// stats HUD, the Parsec-style overlay-open button and the transient helper tooltip,
	/// drawn over the live video while the overlay is CLOSED. Display chrome only — the
	/// open-button CLICK is hit-tested in `wndproc` (this child owns the pointer here).
	unsafe fn paint_closed(&mut self) {
		// Closed: the next Chat visit gets a fresh "— New —" divider.
		crate::overlay::mark_new_chat(&mut self.ov_ui, false, 0, 0);
		self.sync_cursor_tex();
		let cursor_draw = self.cursor_draw();
		let host_draw = crate::overlay::host_ptr_visible(self.ostate.mode)
			.map(|(p, a)| (p.and_then(|(x, y)| self.video_point(x, y)), a));
		// Expire + fade the tooltip (alpha 1→0 over the last HINT_FADE seconds).
		let hint_text: Option<(String, f32)> = {
			let mut g = HINT.lock().unwrap();
			let mut out = None;
			if let Some((text, t0, secs)) = g.as_ref() {
				let el = t0.elapsed().as_secs_f32();
				if el >= *secs {
					*g = None;
				} else {
					let alpha = ((secs - el) / HINT_FADE).min(1.0);
					out = Some((text.clone(), alpha));
				}
			}
			out
		};
		let stats_hud = STATS_HUD.load(Ordering::SeqCst);
		let ovbtn = OVERLAY_BTN.load(Ordering::SeqCst);
		let stalled = STALLED.load(Ordering::Relaxed);
		let recovering = !stalled && RECOVERING.load(Ordering::Relaxed);
		let toasts = chat_toasts();
		let in_call = crate::overlay::card_active();
		if !stats_hud
			&& !ovbtn
			&& hint_text.is_none()
			&& cursor_draw.is_none()
			&& host_draw.is_none()
			&& !stalled
			&& !recovering
			&& toasts.is_empty()
			&& !in_call
		{
			return;
		}
		self.ostate.chat_toasts = toasts;
		self.ostate.mic_on = MIC_ON.load(Ordering::SeqCst);
		// Sync the display state (same sources as the open path).
		let s = *STATS.lock().unwrap();
		if s[0] > 0.0 {
			self.ostate.fps = s[0];
			self.ostate.latency_ms = s[1];
			self.ostate.decode_ms = s[2];
			self.ostate.mbps = s[3];
		}
		let rtt = RTT_DMS.load(Ordering::Relaxed) as f32 / 10.0;
		if rtt > 0.0 {
			self.ostate.latency_ms = rtt;
		}
		self.ostate.jitter_ms = crate::overlay::jitter_from_dms(JITTER_DMS.load(Ordering::Relaxed));
		self.ostate.host_active = HOST_ENC.lock().unwrap().clone();
		self.apply_caps_seed();
		self.ostate.open = false;
		self.ostate.stats_hud = stats_hud;
		self.ostate.overlay_btn = ovbtn;
		self.ostate.btn_pos = *OVBTN_POS.lock().unwrap();
		let Some(painter) = self.painter.as_mut() else {
			return;
		};
		let Some(rtv) = self.rtv.clone() else { return };
		let raw = egui::RawInput {
			screen_rect: Some(egui::Rect::from_min_size(
				egui::pos2(0.0, 0.0),
				egui::vec2(
					self.width as f32 / overlay_ppp(),
					self.height as f32 / overlay_ppp(),
				),
			)),
			events: Vec::new(),
			..Default::default()
		};
		self.ostate.chat_unread = CHAT_UNREAD.load(Ordering::SeqCst);
		let ostate = &self.ostate;
		let mut out = self.egui_ctx.run_pass(raw, |ctx| {
			// Stream-stopped indicator: surfaces the stall state that the webview's .stall
			// div cannot show because the native renderer window occludes it.
			if stalled {
				crate::overlay::draw_stalled(ctx);
			} else if recovering {
				// Non-blocking: a pill at the top, the frozen frame and all input stay usable.
				crate::overlay::draw_recovering(ctx);
			}
			if stats_hud {
				crate::overlay::draw_hud(ctx, ostate);
			}
			if ovbtn {
				let _ = crate::overlay::draw_open_button(ctx, ostate);
			}
			if let Some((text, alpha)) = &hint_text {
				crate::overlay::draw_hint(ctx, text, *alpha);
			}
			crate::overlay::draw_chat_bubbles(ctx, ostate);
			crate::overlay::draw_call_card(ctx, ostate);
			paint_side_cursor(ctx, cursor_draw);
			if let Some((p, a)) = host_draw {
				crate::overlay::draw_host_pointer(ctx, p, a);
			}
		});
		let _ = painter.update_textures(&self.device, &self.context, &mut out.textures_delta);
		let prims = self
			.egui_ctx
			.tessellate(out.shapes, self.egui_ctx.pixels_per_point());
		let _ = painter.paint(
			&self.device,
			&self.context,
			&rtv,
			[self.width, self.height],
			self.egui_ctx.pixels_per_point(),
			&prims,
		);
	}

	/// Open the decoder on `from`, else on what follows it (GPU → CPU). False = none opens.
	unsafe fn open_decoder(&mut self, from: health::Path) -> bool {
		// The old one goes first: some drivers allow few decoder instances.
		self.decoder = None;
		// On a removed device every GPU path fails; the CPU would then look like this
		// computer's best. The event loop rebuilds the renderer instead.
		if self.device.GetDeviceRemovedReason().is_err() {
			return false;
		}
		let mut path = Some(from);
		while let Some(p) = path {
			// Nominal size; the MFT emits MF_E_TRANSFORM_STREAM_CHANGE → real size, and the
			// present path resizes to the decoded texture's actual dims.
			match decode::Decoder::open(&self.device, self.codec, 1920, 1080, 60, p) {
				Ok(d) => {
					let cpu = d.on_cpu();
					// Report the active decoder to the app (read-only UI display; "na" = on the
					// D3D device, whether through DXVA the MFT does not say).
					say(&format!("vidsink-dec mediafoundation {}", if cpu { "sw" } else { "na" }));
					if cpu {
						say(&format!("vidsink-decsw {}", codec_id(self.codec)));
					}
					self.decoder = Some(d);
					self.health = health::Health::opened(if cpu { health::Path::Cpu } else { p });
					return true;
				}
				Err(e) => eprintln!("pulsar-render(win): decoder init failed ({p:?}): {e}"),
			}
			path = p.next();
		}
		false
	}

	/// Nothing here decodes this stream. The app restarts it in another codec (this process is
	/// replaced then); when it has none, the decoder is tried again now and then.
	unsafe fn give_up(&mut self) {
		self.decoder = None;
		// A removed device fails everything: the event loop rebuilds the renderer.
		if self.device.GetDeviceRemovedReason().is_err() {
			return;
		}
		const RETRY_MS: u64 = 5_000;
		self.reopen_at = Some(self.dec_clock.elapsed().as_millis() as u64 + RETRY_MS);
		if !self.nodec_told {
			self.nodec_told = true;
			eprintln!("pulsar-render(win): no working {:?} decoder on this computer", self.codec);
			say(&format!("vidsink-nodec {}", codec_id(self.codec)));
		}
	}

	/// Decode one access unit and present its newest NV12 frame (zero-copy: decoder texture →
	/// VideoProcessor → swapchain). Builds the decoder lazily on the first AU. Per-AU errors are
	/// non-fatal (a bad packet must not kill the renderer).
	/// Decode one AU; `show` = present its picture(s) now. A burst's older AUs are decoded with
	/// `show == false`: their newest picture waits in `held_back` until the caller presents it
	/// (or a newer one replaces it).
	unsafe fn on_access_unit(&mut self, au: &AccessUnit, show: bool) {
		if self.decoder.is_none() {
			let now = self.dec_clock.elapsed().as_millis() as u64;
			if self.reopen_at.is_some_and(|t| now < t) {
				return;
			}
			if !self.open_decoder(health::Path::Gpu) {
				self.give_up();
				return;
			}
			if self.reopen_at.take().is_some() {
				crate::stream::rtp::NEED_IDR.store(true, Ordering::Relaxed);
			}
		}
		self.bytes += au.data.len() as u64;
		let dec_t0 = std::time::Instant::now();
		let texs = match self.decoder.as_mut().unwrap().decode(au) {
			Ok(t) => t,
			Err(e) => {
				eprintln!("pulsar-render(win): decode error: {e}");
				Vec::new()
			}
		};
		self.dec_ms_acc += dec_t0.elapsed().as_secs_f32() * 1000.0;
		self.dec_n += 1;
		crate::stream::framelog(format_args!("d {} {}", au.pts_90k, texs.len()));
		self.note_output(!texs.is_empty());
		match self.health.on_decode(self.dec_clock.elapsed().as_millis() as u64, au.key, texs.len()) {
			health::Step::Keep => {}
			health::Step::Reopen(path) => {
				eprintln!("pulsar-render(win): access units in, no picture out — new decoder ({path:?})");
				if !self.open_decoder(path) {
					self.give_up();
				}
				// The fresh decoder starts at a keyframe — ask for one: an intra-refreshed
				// stream never sends one by itself (the session stayed black).
				crate::stream::rtp::NEED_IDR.store(true, Ordering::Relaxed);
				return;
			}
			health::Step::Dead => {
				self.give_up();
				return;
			}
		}
		if au.conceal {
			return; // a stand-in for a lost picture (stream::hevc): it keeps the references whole
		}
		if !show {
			if let Some(t) = texs.into_iter().last() {
				self.held_back = Some(t);
			}
			return;
		}
		if !texs.is_empty() {
			self.held_back = None; // superseded by a newer picture
		}
		// Present EVERY decoded frame in order: a single decode() drain can yield more than one
		// NV12 texture (multi-frame batch), and dropping all but the last silently loses frames
		// (micro-stutter). In steady state this is exactly one frame, so the loop is a no-op there.
		for nv12 in texs {
			self.deliver(nv12);
		}
	}

	/// One decode call produced a picture (`out`) or not: a decoder that stopped producing them
	/// mid-stream gets a keyframe asked for (see `DecodeStall`).
	fn note_output(&mut self, out: bool) {
		let now = self.dec_clock.elapsed().as_millis() as u64;
		if self.dec_stall.on_decode(now, out) {
			eprintln!("pulsar-render(win): decoder stalled (access units in, no picture out) — asking for a keyframe");
			crate::stream::rtp::NEED_IDR.store(true, Ordering::Relaxed);
		}
	}

	/// A decoded picture to show: at once, or — frame pacing on — into the pacing queue.
	unsafe fn deliver(&mut self, nv12: ID3D11Texture2D) {
		if !PACE.load(Ordering::Relaxed) {
			self.show_frame(&nv12);
			return;
		}
		self.pace_q.push_back(nv12);
		// Hard cap (a decoder far ahead of the display): the oldest goes.
		while self.pace_q.len() > PACE_QCAP {
			self.pace_q.pop_front();
		}
	}

	/// Frame pacing, called every pass of the render loop. Pictures leave the queue ONE per
	/// display refresh, oldest first (Moonlight's per-vblank metering): a clump that arrived
	/// together — jitter on the network — goes out spread over the next refreshes instead of
	/// showing its last picture only (a jump), and a refresh with nothing new keeps the last
	/// picture up (no repeat-then-skip). The queue trims itself toward ONE picture (latency)
	/// and keeps up to [`pace_ceiling`] only while it keeps running dry (a jittery path), the
	/// same rule as the Linux pacer (video.rs `take_frame`). The refresh clock is the
	/// compositor's own counter; without it a picture goes out as soon as it is there.
	///
	/// It was a switch in the menu with no effect on Windows: the renderer presented every
	/// picture the moment it was decoded, whatever the switch said (found 2026-11-14).
	unsafe fn pace_tick(&mut self) {
		if !PACE.load(Ordering::Relaxed) {
			// Turned off with pictures waiting: show the newest, drop the rest.
			if let Some(newest) = self.pace_q.pop_back() {
				self.pace_q.clear();
				self.show_frame(&newest);
			}
			return;
		}
		let refresh = compositor_refresh();
		if let Some(r) = refresh {
			if r == self.pace_refresh {
				return; // this refresh already got its picture (or none was there)
			}
			self.pace_refresh = r;
		} else if self.pace_q.is_empty() {
			return;
		}
		let recent_min = self.pace_depths.push(self.pace_q.len());
		if self.pace_q.is_empty() {
			return; // underflow: the last picture stays up
		}
		let target = if recent_min <= 1 { pace_ceiling(self.mode) } else { 1 };
		while self.pace_q.len() > target {
			self.pace_q.pop_front();
		}
		if let Some(next) = self.pace_q.pop_front() {
			self.show_frame(&next);
		}
	}

	/// Present one decoded NV12 texture onto the swapchain via the VideoProcessor.
	unsafe fn show_frame(&mut self, nv12: &ID3D11Texture2D) {
		crate::stream::framelog(format_args!("s"));
		// Source dims from the decoded texture.
		let mut td = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
		nv12.GetDesc(&mut td);
		// The VISIBLE picture, not the padded surface: a 1080p stream decodes into 1920×1088,
		// and presenting all of it showed 8 rows of padding, squashed the picture to 1.765:1
		// and left it 19 px short of a 1440p screen's width (2026-11-13).
		let (sw, sh) = match self.decoder.as_ref().and_then(|d| d.visible()) {
			Some((w, h)) if w <= td.Width && h <= td.Height => (w, h),
			_ => (td.Width, td.Height),
		};
		let rot_dirty = ROT_DIRTY.swap(false, Ordering::SeqCst);
		if self.present.is_none() || sw != self.src_w || sh != self.src_h || rot_dirty {
			// Resolution changed (or first frame): the held frame is now stale for the
			// resized processor — drop it so repaint_idle can't re-Blt a mismatched texture
			// (it is replaced with this fresh frame at the end of show_frame anyway).
			if sw != self.src_w || sh != self.src_h {
				self.last_nv12 = None;
			}
			self.src_w = sw;
			self.src_h = sh;
			// Report the STREAM pixel size on stdout (first frame + live resolution
			// switch) so the app sizes the windowed session to the host's aspect —
			// render_stats.rs parses this into `play-dims` (linux.rs/video.rs parity).
			if sw > 0 && sh > 0 {
				// DISPLAYED (upright) dims: a 90/270 host rotation swaps the axes.
				let (vw, vh) = present::displayed_dims(sw, sh);
				crate::overlay::set_stream_dims(vw, vh);
				println!("vidsink-dims {vw}x{vh}");
				use std::io::Write as _;
				let _ = std::io::stdout().flush();
			}
			match self.present.as_mut() {
				Some(p) => {
					let _ = p.resize(sw, sh, self.width, self.height);
				}
				None => {
					match present::Present::new(&self.device, sw, sh, self.width, self.height) {
						Ok(p) => self.present = Some(p),
						Err(e) => {
							eprintln!("pulsar-render(win): present init failed: {e}");
							return;
						}
					}
				}
			}
		}
		// HDR10 picture (P010): HDR swapchain on an HDR monitor, else SDR (tone-mapped); an SDR
		// picture always gets the SDR swapchain back.
		// Only a PQ picture is HDR: a P010 picture the decoder did not flag PQ
		// (MF_MT_TRANSFER_FUNCTION) is 10-bit SDR and is drawn as BT.709 (present.rs).
		let p010 = td.Format == windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_P010;
		let pq = p010 && self.decoder.as_ref().is_some_and(|d| d.is_hdr());
		self.update_hdr_swap(pq);
		if let Some(p) = self.present.as_ref() {
			p.set_hdr_output(self.hdr_swap);
			p.set_picture_pq(pq);
		}
		let Some(back) = self.swap.GetBuffer::<ID3D11Texture2D>(0).ok() else {
			return;
		};
		// Scoped borrow: video Blt onto the back buffer, then drop the `present` borrow so
		// `paint_overlay` can take `&mut self`.
		let drawn = match self.present.as_ref() {
			Some(p) => {
				// The stream's colour description (BT.709 limited unless it says otherwise).
				p.set_colour(self.decoder.as_ref().map(|d| d.colour()).unwrap_or_default());
				p.blt(nv12, &back).is_ok()
			}
			None => false,
		};
		if drawn {
			// First real picture: reveal the (hidden-at-birth) child now, right before its
			// first Present, so the loading screen underneath gives way to video — never to a
			// black swapchain. `play-ready` fires off this same first counted frame.
			let first = *self.first_drawn.get_or_insert_with(std::time::Instant::now);
			let held = HOLD_REVEAL.load(Ordering::SeqCst)
				&& !REVEAL.load(Ordering::SeqCst)
				&& first.elapsed() < REVEAL_FALLBACK;
			if !self.shown && !held {
				self.shown = true;
				let _ = ShowWindow(self.hwnd, SW_SHOWNA);
				let _ = SetWindowPos(
					self.hwnd,
					Some(HWND_TOP),
					0,
					0,
					0,
					0,
					SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOMOVE,
				);
			}
			// Tell the app where the picture sits inside this window (changes on resize,
			// fit mode, stream size or rotation): it confines the cursor to that area.
			if let Some(f) = self.present.as_ref().map(|p| p.dest_frac()) {
				if f != self.last_vrect {
					self.last_vrect = f;
					pointer::set_video(f);
					use std::io::Write as _;
					println!("vidsink-vrect {:.5} {:.5} {:.5} {:.5}", f.0, f.1, f.2, f.3);
					let _ = std::io::stdout().flush();
				}
			}
			let b = ovbtn_frac(self.hwnd);
			if b != self.last_ovbtn {
				self.last_ovbtn = b;
				use std::io::Write as _;
				match b {
					Some(b) => println!("vidsink-ovbtn {:.5} {:.5} {:.5} {:.5}", b.0, b.1, b.2, b.3),
					None => println!("vidsink-ovbtn -"),
				}
				let _ = std::io::stdout().flush();
			}
			// Retain this frame so a later video STALL can re-present it under the overlay
			// instead of freezing (see repaint_idle). Cheap COM refcount bump on an owned
			// single-slice texture.
			self.last_nv12 = Some(nv12.clone());
			self.paint_overlay(); // egui over the video (no-op unless OPEN)
			// Never let presentation pace the DECODE: with both flip buffers queued a plain
			// Present waits for the next vsync, so a 90/120 fps stream on a 60 Hz panel (a
			// "Dynamic refresh" laptop idles at 60) throttled this whole loop to 60 fps — the AU
			// backlog overflowed, a reference frame got dropped and the picture froze until the
			// next periodic keyframe. DO_NOT_WAIT: if the swapchain is busy this frame simply
			// isn't shown (the panel couldn't have shown it anyway) and decoding keeps up.
			let _ = self.swap.Present(0, windows::Win32::Graphics::Dxgi::DXGI_PRESENT_DO_NOT_WAIT);
			self.tick_fps();
		}
	}

	/// Idle repaint during a video STALL (no fresh AU this tick): re-Blt the LAST decoded
	/// frame onto the back buffer, paint the overlay/HUD/cursor over it, and Present — so the
	/// egui overlay (and the side-channel cursor / closed-state chrome) stays live and
	/// responsive while the host video is paused/frozen, instead of being painted only on a
	/// freshly-decoded frame. Linux-parity: linux.rs re-presents `last` + overlay every vsync.
	/// The caller rate-caps this (~60 Hz). With FLIP_DISCARD the back buffer is undefined after
	/// Present, so we MUST re-Blt the last frame (not rely on stale content); if there is no
	/// last frame yet, dark-clear so the overlay still has a surface.
	unsafe fn repaint_idle(&mut self) {
		let back = match self.swap.GetBuffer::<ID3D11Texture2D>(0).ok() {
			Some(b) => b,
			None => return,
		};
		// Re-present the last frame if we have one + a live processor; otherwise dark-clear so
		// the overlay still paints (matches clear()'s pre-first-frame background).
		let drawn = match (self.last_nv12.clone(), self.present.as_ref()) {
			(Some(nv12), Some(p)) => {
				// A resize rebuilt the processor: its colour spaces are the defaults again.
				p.set_colour(self.decoder.as_ref().map(|d| d.colour()).unwrap_or_default());
				p.blt(&nv12, &back).is_ok()
			}
			_ => false,
		};
		if !drawn {
			if let Some(rtv) = self.rtv.as_ref() {
				let c = [0.02f32, 0.02, 0.03, 1.0];
				self.context.ClearRenderTargetView(rtv, &c);
			}
		}
		self.paint_overlay(); // egui over the (re-presented) video — no-op unless OPEN or chrome
		let _ = self.swap.Present(0, Default::default());
	}

	/// "Dynamic refresh rate" laptops idle the panel at 60 Hz and only boost to the high rate
	/// for a few system scenarios — a 90/120 fps stream was composed at 60 (measured: DWM 60 Hz
	/// while the stream ran 120). `DCompositionBoostCompositorClock(TRUE)` lifts the compositor
	/// to the panel's top rate (verified on a 120 Hz Dynamic-refresh laptop: 60 → 120 Hz). Held while the
	/// stream runs above 60 fps, released when it drops back (or when the renderer exits).
	/// Windows 11+ export → looked up at runtime so Windows 10 still starts.
	fn boost_compositor(&mut self, on: bool) {
		if self.compositor_boosted == on {
			return;
		}
		type BoostFn = unsafe extern "system" fn(windows::core::BOOL) -> windows::core::HRESULT;
		static BOOST: std::sync::OnceLock<Option<BoostFn>> = std::sync::OnceLock::new();
		let f = BOOST.get_or_init(|| unsafe {
			let lib = windows::Win32::System::LibraryLoader::LoadLibraryW(windows::core::w!("dcomp.dll")).ok()?;
			let p = windows::Win32::System::LibraryLoader::GetProcAddress(
				lib,
				windows::core::s!("DCompositionBoostCompositorClock"),
			)?;
			Some(std::mem::transmute::<_, BoostFn>(p))
		});
		if let Some(f) = f {
			let hr = unsafe { f(on.into()) };
			if hr.is_ok() {
				self.compositor_boosted = on;
				eprintln!("pulsar-render(win): compositor clock boost {}", if on { "ON (panel top rate)" } else { "off" });
			}
		}
	}

	/// Emit a `vidsink-fps <fps> <w>x<h>` HUD line once per second (same as the Linux backend).
	fn tick_fps(&mut self) {
		self.frames += 1;
		let dt = self.last_fps_at.elapsed();
		if dt.as_secs_f32() >= 1.0 {
			let fps = self.frames as f32 / dt.as_secs_f32();
			// > 60 fps arriving: ask for the panel's top refresh rate; ≤ 60 for 3 s: release it.
			if fps > 65.0 {
				self.low_fps_secs = 0;
				self.boost_compositor(true);
			} else {
				self.low_fps_secs = self.low_fps_secs.saturating_add(1);
				if self.low_fps_secs >= 3 {
					self.boost_compositor(false);
				}
			}
			let mbps = (self.bytes as f32 * 8.0) / dt.as_secs_f32() / 1_000_000.0;
			let dec = if self.dec_n > 0 {
				self.dec_ms_acc / self.dec_n as f32
			} else {
				0.0
			};
			// 4-field line like the Linux backends (fps, dims, mbit, decode-ms) so the
			// app's render_stats reader gets real values for the webview HUD too.
			// 5th field: access units decoded per second. Presented fps can be lower (a burst
			// presents only its newest picture); a decoder that really cannot keep up decodes
			// fewer AUs than the stream sends (the backlog overflows and sheds them).
			let decoded = self.dec_n as f32 / dt.as_secs_f32();
			let (vw, vh) = present::displayed_dims(self.src_w, self.src_h);
			println!("vidsink-fps {fps:.0} {vw}x{vh} {mbps:.1} {dec:.1} {decoded:.0}");
			use std::io::Write;
			let _ = std::io::stdout().flush();
			// Feed the overlay directly: no stdin `stat` echo exists on Windows; these
			// self-measured numbers ARE the HUD source (latency comes from `rtt`).
			*STATS.lock().unwrap() = [fps, 0.0, dec, mbps];
			self.frames = 0;
			self.bytes = 0;
			self.dec_ms_acc = 0.0;
			self.dec_n = 0;
			self.last_fps_at = std::time::Instant::now();
		}
	}

	/// (Re)create the render-target view of the swapchain's back buffer.
	unsafe fn make_rtv(&mut self) -> Result<()> {
		let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
		let mut rtv: Option<ID3D11RenderTargetView> = None;
		self.device
			.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
		self.rtv = rtv;
		Ok(())
	}

	/// Match the child window + swapchain to the parent client area (follows resize/fullscreen,
	/// like linux.rs's XGetGeometry/XResizeWindow loop).
	unsafe fn track_parent(&mut self) {
		// Display scale can change under us (monitor switch, Windows scaling setting).
		if refresh_overlay_ppp(self.hwnd) {
			self.egui_ctx.set_pixels_per_point(overlay_ppp());
		}
		// Frontend-driven embed rect (stdin `viewrect`) wins: position over the session
		// tab's CONTENT area so the app chrome/tabs stay visible (Linux-container parity).
		// Before the first report, fill the whole parent client area as before.
		let (x, y, w, h) = match *VIEW_RECT.lock().unwrap() {
			Some((_, _, vw, vh)) if vw <= 0 || vh <= 0 => {
				// Tab inactive / unmounted: park the child as 1×1 offscreen (cheap "hide" —
				// no extra show/hide state to track; the next nonzero rect restores it).
				(-1, -1, 1u32, 1u32)
			}
			Some((vx, vy, vw, vh)) => (vx, vy, vw as u32, vh as u32),
			// No viewrect yet: FILL the parent client area as a safe fallback. Parking the
			// child 1×1 offscreen here meant that if the frontend's first `viewrect` report
			// never arrived (lost/late on some session mounts), the video stayed permanently
			// invisible — the same "connected but nothing renders" failure. Linux fills the
			// parent by default in this situation; match it. A real `viewrect` still wins the
			// instant it lands (it switches this arm to the Some branch above), so the only
			// cost is that the tabs may be briefly covered before that first report — far
			// better than no video at all.
			None => {
				let mut rc = RECT::default();
				let _ = GetClientRect(self.parent, &mut rc);
				let w = (rc.right - rc.left).max(1) as u32;
				let h = (rc.bottom - rc.top).max(1) as u32;
				(0, 0, w, h)
			}
		};
		if x == self.x && y == self.y && w == self.width && h == self.height {
			return;
		}
		self.x = x;
		self.y = y;
		// HWND_TOP (not SWP_NOZORDER): the webview sibling (WRY_WEBVIEW/Chrome_WidgetWin)
		// otherwise sits ABOVE this child and the video is fully hidden behind the session
		// screen — the "connected but nothing renders" Windows bug. No-op when already top.
		let _ = SetWindowPos(
			self.hwnd,
			Some(HWND_TOP),
			x,
			y,
			w as i32,
			h as i32,
			SWP_NOACTIVATE,
		);
		// Resize the swapchain: drop the RTV first, ResizeBuffers, rebuild.
		self.rtv = None;
		if self
			.swap
			.ResizeBuffers(0, w, h, self.swap_format(), Default::default())
			.is_ok()
		{
			self.width = w;
			self.height = h;
			let _ = self.make_rtv();
			// Keep the letterbox correct: rebuild the processor's output size.
			if let Some(p) = self.present.as_mut() {
				let _ = p.resize(self.src_w, self.src_h, w, h);
			}
		}
	}

	/// The swapchain's pixel format for its current mode.
	fn swap_format(&self) -> windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT {
		if self.hdr_swap {
			windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R10G10B10A2_UNORM
		} else {
			DXGI_FORMAT_B8G8R8A8_UNORM
		}
	}

	/// Is the monitor this window is on in HDR mode? This runs on the present path, so it is
	/// kept cheap: at most every 500 ms a `MonitorFromWindow` + `IsCurrent()` check (no
	/// allocation, no enumeration); the adapters / outputs are walked again only when the
	/// window moved to another monitor, the cached factory went stale (DXGI marks it so on an
	/// HDR toggle or any display change) or WM_DISPLAYCHANGE arrived. Such a change also clears
	/// the "swapchain refused HDR10" latch. `PULSAR_HDR_OUT=0` forces SDR output (tone-mapped),
	/// `=1` HDR10 output (read once).
	unsafe fn display_is_hdr(&mut self) -> bool {
		use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
		use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
		static FORCE: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
		match FORCE.get_or_init(|| match std::env::var("PULSAR_HDR_OUT").as_deref() {
			Ok("0") => Some(false),
			Ok("1") => Some(true),
			_ => None,
		}) {
			Some(v) => return *v,
			None => {}
		}
		if self.display_hdr_at.is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(500)) {
			return self.display_hdr && !self.hdr_swap_refused;
		}
		self.display_hdr_at = Some(std::time::Instant::now());
		let mon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
		let display_change = DISPLAY_CHANGED.swap(false, std::sync::atomic::Ordering::Relaxed);
		let stale = display_change || self.display_hdr_factory.as_ref().is_none_or(|f| !f.IsCurrent().as_bool());
		if stale || mon != self.display_hdr_mon {
			if stale {
				self.display_hdr_factory = CreateDXGIFactory1::<IDXGIFactory1>().ok();
			}
			self.display_hdr_mon = mon;
			self.hdr_swap_refused = false;
			self.display_hdr = self.display_hdr_factory.as_ref().is_some_and(|f| output_is_hdr(f, mon));
		}
		self.display_hdr && !self.hdr_swap_refused
	}

	/// Switch the swapchain between SDR and HDR10 for the picture about to be shown.
	unsafe fn update_hdr_swap(&mut self, picture_hdr: bool) {
		use windows::Win32::Graphics::Dxgi::Common::{
			DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
		};
		use windows::Win32::Graphics::Dxgi::{IDXGISwapChain3, DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT};
		let want = picture_hdr && self.display_is_hdr();
		if want == self.hdr_swap {
			return;
		}
		let Ok(s3) = self.swap.cast::<IDXGISwapChain3>() else { return };
		let cs = if want { DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 } else { DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 };
		let prev = self.hdr_swap;
		self.hdr_swap = want;
		self.rtv = None;
		let ok = self.swap.ResizeBuffers(0, self.width, self.height, self.swap_format(), Default::default()).is_ok()
			&& s3.CheckColorSpaceSupport(cs).is_ok_and(|f| f & DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT.0 as u32 != 0)
			&& s3.SetColorSpace1(cs).is_ok();
		if !ok && want {
			// The swapchain refused HDR10: stay SDR (tone-mapped), latched until the display
			// setup changes (`display_is_hdr`) — no ResizeBuffers retry hitch every check.
			self.hdr_swap = false;
			let _ = self.swap.ResizeBuffers(0, self.width, self.height, self.swap_format(), Default::default());
			let _ = s3.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
			self.hdr_swap_refused = true;
			eprintln!("pulsar-render(win): the swapchain refused HDR10 output — SDR (tone-mapped)");
		}
		if self.hdr_swap != prev {
			eprintln!(
				"pulsar-render(win): {} output",
				if self.hdr_swap { "HDR10 (PQ BT.2020)" } else { "SDR" }
			);
		}
		if let Some(p) = self.painter.as_ref() {
			p.set_pq(self.hdr_swap);
		}
		let _ = self.make_rtv();
	}

	/// Idle present: dark clear (shown before the first decoded frame arrives).
	unsafe fn clear(&mut self) {
		if let Some(rtv) = self.rtv.as_ref() {
			let c = [0.02f32, 0.02, 0.03, 1.0];
			self.context.ClearRenderTargetView(rtv, &c);
		}
		self.paint_overlay(); // overlay still shows before the first frame (no-op unless OPEN)
		let _ = self.swap.Present(0, Default::default());
	}
}

/// Set by the window procedure on WM_DISPLAYCHANGE: `display_is_hdr` walks the outputs again.
static DISPLAY_CHANGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The monitor `mon` is in HDR mode (its colour space is BT.2020 / PQ), looked up through `f`
/// (current while `IsCurrent()`).
unsafe fn output_is_hdr(f: &windows::Win32::Graphics::Dxgi::IDXGIFactory1, mon: windows::Win32::Graphics::Gdi::HMONITOR) -> bool {
	use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
	use windows::Win32::Graphics::Dxgi::IDXGIOutput6;
	let mut a = 0;
	while let Ok(ad) = f.EnumAdapters1(a) {
		let mut o = 0;
		while let Ok(out) = ad.EnumOutputs(o) {
			if out.GetDesc().is_ok_and(|d| d.Monitor == mon) {
				return out
					.cast::<IDXGIOutput6>()
					.and_then(|o6| o6.GetDesc1())
					.is_ok_and(|d| d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020);
			}
			o += 1;
		}
		a += 1;
	}
	false
}

pub fn run() {
	// ---- args: <sdp> --wid <hwnd> [--mode m] [--pace on|off] -------------------------------
	let args: Vec<String> = std::env::args().collect();
	let mut wid: u64 = 0;
	let mut sdp: Option<String> = None;
	let mut mode = crate::overlay::Mode::Game;
	let mut i = 1;
	while i < args.len() {
		match args[i].as_str() {
			"--wid" => {
				if let Some(s) = args.get(i + 1) {
					wid = parse_handle(s);
					i += 1;
				}
			}
			"--pace" => {
				if let Some(s) = args.get(i + 1) {
					PACE.store(s != "off", Ordering::SeqCst);
					i += 1;
				}
			}
			"--hold-reveal" => HOLD_REVEAL.store(true, Ordering::SeqCst),
			"--mode" => {
				if let Some(s) = args.get(i + 1) {
					mode = if s == "remote" {
						crate::overlay::Mode::Remote
					} else {
						crate::overlay::Mode::Game
					};
					REMOTE_MODE.store(s == "remote", Ordering::SeqCst);
					i += 1;
				}
			}
			// First non-flag positional arg = the SDP path.
			a if !a.starts_with("--") && sdp.is_none() => sdp = Some(a.to_string()),
			_ => {}
		}
		i += 1;
	}
	if wid == 0 {
		eprintln!("pulsar-render(win): --wid <parent-hwnd> required");
		std::process::exit(2);
	}
	let Some(sdp) = sdp else {
		eprintln!("pulsar-render(win): <stream.sdp> required");
		std::process::exit(2);
	};
	let (port, codec) = match parse_sdp(&sdp) {
		Ok(v) => v,
		Err(e) => {
			eprintln!("pulsar-render(win): SDP parse failed: {e}");
			std::process::exit(2);
		}
	};
	PARENT.store(wid, Ordering::SeqCst);

	std::thread::spawn(stdin_control);

	if let Err(e) = unsafe { event_loop(HWND(wid as *mut _), port, codec, mode) } {
		eprintln!("pulsar-render(win): fatal: {e}");
		std::process::exit(1);
	}
}

/// One line for the app on stdout, at once.
fn say(line: &str) {
	use std::io::Write as _;
	println!("{line}");
	let _ = std::io::stdout().flush();
}

/// The codec's id in the stdout protocol (the app's wire ids).
fn codec_id(c: Codec) -> &'static str {
	match c {
		Codec::H264 => "h264",
		Codec::H265 => "h265",
		Codec::Av1 => "av1",
	}
}

/// Parse a window handle written as decimal or `0x`-hex.
fn parse_handle(s: &str) -> u64 {
	let s = s.trim();
	if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
		u64::from_str_radix(hex, 16).unwrap_or(0)
	} else {
		s.parse().unwrap_or(0)
	}
}

unsafe fn event_loop(
	parent: HWND,
	port: u16,
	codec: Codec,
	mode: crate::overlay::Mode,
) -> Result<()> {
	// Changes when the session tab moves to another app window (`reparent`).
	let mut parent = parent;
	let hinstance = GetModuleHandleW(None)?;
	let class_name = w!("PulsarRenderChild");
	let wc = WNDCLASSW {
		lpfnWndProc: Some(wndproc),
		hInstance: hinstance.into(),
		lpszClassName: class_name,
		..Default::default()
	};
	RegisterClassW(&wc);

	// Initial size from the parent client area.
	let mut rc = RECT::default();
	let _ = GetClientRect(parent, &mut rc);
	let w0 = (rc.right - rc.left).max(1) as u32;
	let h0 = (rc.bottom - rc.top).max(1) as u32;

	let hwnd = CreateWindowExW(
		Default::default(),
		class_name,
		PCWSTR::null(),
		// NOT WS_VISIBLE: a visible child at birth covered the app's connecting/loading screen
		// with a black swapchain until the first frame decoded. `Renderer` shows it on the
		// first drawn frame.
		WS_CHILD,
		0,
		0,
		w0 as i32,
		h0 as i32,
		Some(parent),
		None,
		Some(hinstance.into()),
		None,
	)?;
	let _ = CW_USEDEFAULT; // (kept for reference; child uses explicit geometry)
	// Raise above the webview sibling NOW — track_parent only re-asserts on resize, and a
	// child left below WRY_WEBVIEW renders invisibly behind the session screen.
	let _ = SetWindowPos(
		hwnd,
		Some(HWND_TOP),
		0,
		0,
		0,
		0,
		SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOMOVE,
	);

	// `Option` so a GPU device-loss (below) can drop the whole renderer — releasing its
	// swapchain from the HWND — and rebuild a fresh one in place.
	let mut renderer: Option<Renderer> = Some(Renderer::new(hwnd, parent, w0, h0, codec, mode)?);

	// RTP receive runs on its own thread (blocking UDP); completed access units land in a
	// shared bounded queue. The render thread drains + decodes + presents — keeping decode on
	// the render thread means one D3D11 device, zero-copy into the swapchain.
	let queue: std::sync::Arc<Mutex<std::collections::VecDeque<AccessUnit>>> =
		std::sync::Arc::new(Mutex::new(std::collections::VecDeque::new()));
	// Backlog bounds (see the overflow rule in the sink below): past `AU_SOFT_CAP` the stale
	// lead-in up to the newest keyframe is dropped; an intact keyframe-less chain may grow to
	// `AU_HARD_CAP` (~0.5 s at 120 fps) and is caught up by decoding without presenting.
	const AU_SOFT_CAP: usize = 8;
	const AU_HARD_CAP: usize = 64;
	let mut overflow_log = stream::recovery::OverflowLog::new("pulsar-render(win)");
	let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	// The Media Foundation HEVC decoder stops at a missing reference: an intra-refresh resume
	// feeds it stand-ins for the skipped pictures (stream::hevc).
	stream::rtp::HEVC_CONCEAL.store(true, Ordering::Relaxed);
	{
		let q = queue.clone();
		let stop2 = stop.clone();
		std::thread::spawn(move || {
			// RTP intake at THREAD_PRIORITY_HIGHEST: a late wake here is added straight to the
			// glass-to-glass delay and lets the socket buffer fill on an IDR burst.
			let _prio = pulsar_prio::boost_current_thread(pulsar_prio::Role::Network);
			stream::rtp::recv_loop(
				port,
				codec,
				|au| {
					let mut g = q.lock().unwrap();
					// Bound the backlog (low latency): keep at most a few AUs. On overflow we must
					// NOT remove a delta AU from the MIDDLE of the backlog — the host encodes a
					// single-reference sequential P-chain (bframes=0), so every P-frame after the
					// removed one references it (directly or transitively) and the decoder would
					// smear/mosaic for the rest of the GOP. Instead drop from the FRONT up to (and
					// preserving) the NEWEST keyframe in the backlog: that discards the stale
					// lead-in while keeping an intact, self-contained GOP tail. If the backlog holds
					// no keyframe at all we can't drop without breaking the chain, so shed only the
					// single oldest AU as a last resort. Either way log the count — never sever
					// references silently (Moonlight-style overflow handling).
					//
					// Without a keyframe to skip to, an INTACT chain is no longer cut at 8: the
					// reorder buffer releases everything that waited behind a repaired hole at
					// once (~24 AUs per 200 ms at 120 fps), and shedding the oldest of that burst
					// broke the chain into a keyframe wait — on a lossy link a keyframe that
					// never arrived whole (field log: 15 stalls in one session). The render loop
					// instead decodes the whole backlog and presents only its newest frame
					// (`AU_BURST`), so latency snaps back without a freeze. An RFI recovery frame
					// is no drop point: it references a frame from before the hole, which may be
					// exactly one of the queued AUs ahead of it. Only `AU_HARD_CAP` (a decoder
					// that can't keep up at all) still sheds + asks for an IDR.
					if g.len() >= AU_SOFT_CAP {
						match g.iter().rposition(|au| au.key) {
							Some(k) if k > 0 => {
								g.drain(..k);
								if let Some(line) = overflow_log.note(k as u32, false, std::time::Instant::now()) {
									eprintln!("{line}");
								}
							}
							_ if g.len() < AU_HARD_CAP => {}
							_ => {
								// No keyframe to skip to: shedding the oldest delta AU breaks the
								// reference chain, so ask for a fresh IDR right away (else the
								// picture stays broken until the host's periodic keyframe).
								g.pop_front();
								stream::rtp::NEED_IDR.store(true, Ordering::Relaxed);
								if let Some(line) = overflow_log.note(1, true, std::time::Instant::now()) {
									eprintln!("{line}");
								}
							}
						}
					}
					stream::framelog(format_args!("a {} {}", au.pts_90k, au.key as u8));
					g.push_back(au);
				},
				// A lost range for the host's reference-frame invalidation, from this thread the
				// moment the reorder buffer raises it (the host can only reach a recent frame).
				stream::rtp::report_rfi,
				&stop2,
			);
		});
	}

	// Pump Win32 messages + drain decode + present.
	let mut msg = MSG::default();
	let mut cursor_hidden = false;
	// Keyboard focus follows the engage state (see wndproc's keyboard block).
	let mut kbd_focus = false;
	// Rate limit for `vidsink-needidr` (see stream::rtp::NEED_IDR).
	let mut last_needidr = std::time::Instant::now() - std::time::Duration::from_secs(1);
	start_shortcut_capture();
	// Rate-cap the idle (video-stall) overlay repaint to ~60 Hz so a frozen/paused host
	// doesn't pin the CPU re-presenting the same frame every 2 ms loop tick.
	let mut last_idle_paint = std::time::Instant::now();
	// Stall detection: track when the last AU arrived so we can surface the "recovering"
	// pill after a keyframe wait / STALL_SECS of silence (video was live = decoder exists).
	// This mirrors the webview media.svelte stall detector but lives inside the renderer
	// so it is visible on native paths where the webview is occluded.
	const STALL_SECS: u64 = 3;
	// A keyframe / recovery wait shows "recovering" after this long without a decodable AU
	// (shorter waits — a recovery frame ~1 RTT after the report — would only flash it).
	const RECOVER_AFTER: std::time::Duration = std::time::Duration::from_millis(400);
	// The app's keepalive pong counts as "session fine" for this long (2 s cadence + slack).
	const RTT_FRESH: std::time::Duration = std::time::Duration::from_secs(4);
	// A drained batch of at least this many AUs is a backlog (a burst released by the reorder
	// buffer): decode all of it, present only the newest frame.
	const AU_BURST: usize = 3;
	let mut last_au_at = std::time::Instant::now();
	// Edges already printed to the app: `ov stalled` (input capture lock) / `ov recovering`.
	let mut stalled_sent = false;
	let mut recovering_sent = false;
	// The first AU of this renderer announces a live stream too: a renderer respawned while
	// the old one was stalled (codec switch) must lift the app's stopped-stream lock.
	let mut live_announced = false;
	// A lost D3D device (see the top of the loop): the overlay state of the renderer that was
	// dropped, kept until a rebuild succeeds; when the last rebuild was tried; how many failed.
	let mut lost: Option<(crate::overlay::OverlayState, crate::overlay::UiState, u32, u32)> = None;
	let mut rebuild_at: Option<std::time::Instant> = None;
	let mut rebuild_fails: u32 = 0;
	// Pause between two rebuild attempts; a failing rebuild is logged once, then once a minute.
	use stream::recovery::{rebuild_fail_logged, REBUILD_EVERY};
	// Test hook `PULSAR_TEST_DEVICE_LOSS=<after_s>,<failed_attempts>`: once, `<after_s>` s in,
	// the renderer is dropped as if its D3D device was removed, and the first
	// `<failed_attempts>` rebuilds fail like they do while the display is off.
	let mut test_loss: Option<(std::time::Instant, u32)> = std::env::var("PULSAR_TEST_DEVICE_LOSS")
		.ok()
		.and_then(|v| stream::recovery::parse_device_loss_test(&v))
		.map(|(after, fails)| (std::time::Instant::now() + after, fails));
	let mut test_fails_left: u32 = 0;
	loop {
		// GPU device-loss recovery (driver TDR / reset / update mid-session — common while
		// gaming): a removed D3D11 device makes every VideoProcessorBlt / Present / decode fail
		// forever, so the video freezes black while the session stays "connected". The app does
		// NOT respawn this child on an unexpected exit (render_stats.rs only READS its stdout),
		// so exiting is not a recovery — rebuild the whole D3D stack in place instead.
		// GetDeviceRemovedReason is the authoritative, cheap check and catches every device-loss
		// source (blt/present/decode/resize) at a single point.
		let test_loss_now = test_loss.is_some_and(|(at, _)| std::time::Instant::now() >= at);
		if renderer
			.as_ref()
			.is_some_and(|r| test_loss_now || unsafe { r.device.GetDeviceRemovedReason() }.is_err())
		{
			if test_loss_now {
				test_fails_left = test_loss.take().map_or(0, |(_, fails)| fails);
			}
			eprintln!("pulsar-render(win): D3D device removed — rebuilding renderer");
			std::thread::sleep(std::time::Duration::from_millis(200)); // let the driver settle
			// Drop the old renderer FIRST (its swapchain must release the HWND — DXGI permits
			// only one flip-model swapchain per HWND), keeping the overlay UI state for the
			// fresh one so the user's selections / conn label survive — through every attempt.
			if let Some(r) = renderer.take() {
				lost = Some(r.retire());
			}
			rebuild_at = None;
			rebuild_fails = 0;
		}
		// The rebuild, tried until it works. It can fail for hours: while the display is off
		// (the laptop's screen-off / Modern Standby) creating the swapchain is refused with
		// "Access is denied". The first version tried ONCE — a failed attempt left `renderer`
		// at None, which the check above never saw again, so the renderer stayed dead for good:
		// a frozen picture after wake-up, and the app hung with it (below). 2026-11-14.
		if renderer.is_none() && rebuild_at.is_none_or(|t| t.elapsed() >= REBUILD_EVERY) {
			rebuild_at = Some(std::time::Instant::now());
			let (cw, ch) = lost.as_ref().map_or((w0, h0), |l| (l.2, l.3));
			let built = if test_fails_left > 0 {
				test_fails_left -= 1;
				Err(windows::core::Error::from(windows::Win32::Foundation::E_ACCESSDENIED))
			} else {
				Renderer::new(hwnd, parent, cw, ch, codec, mode)
			};
			match built {
				Ok(mut fresh) => {
					if let Some((o, u, _, _)) = lost.take() {
						fresh.ostate = o;
						fresh.ov_ui = u;
					}
					if rebuild_fails > 0 {
						eprintln!("pulsar-render(win): renderer rebuilt after {rebuild_fails} failed attempt(s)");
					}
					rebuild_fails = 0;
					// The decoder + VideoProcessor rebuild lazily on the next AU / frame against
					// the fresh device (decoder=None, src_w/h=0). Everything that arrived
					// meanwhile was dropped, so the picture restarts from a keyframe: ask for one.
					stream::rtp::NEED_IDR.store(true, Ordering::Relaxed);
					renderer = Some(fresh);
					last_au_at = std::time::Instant::now();
				}
				Err(e) => {
					rebuild_fails += 1;
					if rebuild_fail_logged(rebuild_fails) {
						eprintln!(
							"pulsar-render(win): renderer rebuild failed: {e} — retrying (attempt {rebuild_fails})"
						);
					}
				}
			}
		}
		let Some(r) = renderer.as_mut() else {
			// No device for now. The window must stay alive meanwhile: it is a child in the
			// app's window tree (shared input queue), so a message it does not answer hangs the
			// APP's UI thread — Windows reported "pulsar.exe stopped interacting" on
			// pulsar-render.exe and the user had to kill it. And nothing can decode: drop what
			// arrives (it used to pile up to the cap and overflow once per frame, all night).
			while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
				let _ = TranslateMessage(&msg);
				DispatchMessageW(&msg);
			}
			queue.lock().unwrap().clear();
			std::thread::sleep(std::time::Duration::from_millis(40));
			continue;
		};
		while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
			let _ = TranslateMessage(&msg);
			DispatchMessageW(&msg);
		}
		// (A lost packet range for the host's reference-frame invalidation is reported from the
		// RTP receive thread, `stream::rtp::report_rfi`.)
		// The depacketizer lost the reference picture mid-stream: ask the app for an IDR now
		// (≤ 2/s) instead of waiting out the host's periodic keyframe.
		if last_needidr.elapsed() >= std::time::Duration::from_millis(500)
			&& crate::stream::rtp::NEED_IDR.swap(false, Ordering::Relaxed)
		{
			last_needidr = std::time::Instant::now();
			use std::io::Write as _;
			println!("vidsink-needidr");
			let _ = std::io::stdout().flush();
		}
		// Engaged: this child takes the keyboard focus (Moonlight-style "capture system
		// keyboard shortcuts": the LL hook then sees every key, Alt+Tab / Win included).
		// Released: give it back to the app UI. Our input queue is attached to the parent's
		// (cross-process child), so SetFocus across it is allowed.
		{
			use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
			let want = ENGAGED_R.load(Ordering::SeqCst) && !OPEN.load(Ordering::SeqCst);
			if want != kbd_focus {
				kbd_focus = want;
				if want {
					let _ = SetFocus(Some(hwnd));
				} else if GetFocus() == hwnd {
					let _ = SetFocus(Some(parent));
				}
				SHORTCUT_CAPTURE.store(want, Ordering::Relaxed);
				SKIP_CTRL_MSGS.store(0, Ordering::Relaxed);
				post_shortcut_hook(want);
				use std::io::Write as _;
				println!("ov kfocus {}", want as u8);
				let _ = std::io::stdout().flush();
			}
		}
		// Cursor visibility tracks the ENGAGE state (linux.rs parity). While engaged the
		// Interception capture suppresses mouse messages entirely, so WM_SETCURSOR never
		// fires — assert it from the render loop (this thread owns the window under the
		// frozen cursor; SetCursor from here is honored).
		{
			use windows::Win32::UI::WindowsAndMessaging::{LoadCursorW, SetCursor, IDC_ARROW};
			let hide = hide_local_cursor();
			if hide {
				SetCursor(None);
				cursor_hidden = true;
			} else if cursor_hidden {
				if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
					SetCursor(Some(arrow));
				}
				cursor_hidden = false;
			}
		}
		let np = NEW_PARENT.swap(0, Ordering::SeqCst);
		if np != 0 {
			use windows::Win32::UI::WindowsAndMessaging::SetParent;
			let to = HWND(np as *mut _);
			match SetParent(hwnd, Some(to)) {
				Ok(_) => {
					parent = to;
					r.parent = to;
					PARENT.store(np, Ordering::SeqCst);
					// Force the next track_parent to re-apply position + z-order in the new window.
					r.x = i32::MIN;
					eprintln!("pulsar-render(win): moved to window 0x{np:x}");
				}
				Err(e) => eprintln!("pulsar-render(win): reparent to 0x{np:x} failed: {e}"),
			}
		}
		r.track_parent();
		// Drain all queued AUs this tick (decode is fast; present shows the newest frame).
		let aus: Vec<AccessUnit> = {
			let mut g = queue.lock().unwrap();
			g.drain(..).collect()
		};
		if aus.is_empty() {
			if r.decoder.is_none() {
				r.clear(); // nothing decoded yet → dark background
			} else {
				// Video has stalled (host paused — e.g. for the overlay — minimized, or a
				// network/encode hiccup). Keep the overlay/HUD/side-cursor LIVE and
				// responsive instead of freezing on the last frame: drain the queued wndproc
				// input and re-present the last frame + overlay, capped at ~60 Hz. Only when
				// there is actually chrome to draw (overlay open OR any closed-state HUD /
				// open-button / hint / side-cursor) so a plain frozen frame stays idle.
				//
				// paint_closed / repaint_idle surface the state the webview's .stall div cannot
				// show (it is occluded by this window). Windows respawns the renderer on a
				// codec switch, so there is no local SWITCHING state to suppress here (a respawn
				// resets last_au_at).
				// A long gap is NOT "stream stopped" any more (see STALLED): the session may be
				// alive on a lossy link (keyframe wait) or the host screen static. Show the
				// non-blocking "recovering" pill while the depacketizer drops AUs waiting for
				// an entry point, or after STALL_SECS of total silence when the app's keepalive
				// went quiet as well; the capture stays engaged and the app decides the end.
				let gap = last_au_at.elapsed();
				let rtt_fresh = RTT_AT.lock().unwrap().is_some_and(|t| t.elapsed() < RTT_FRESH);
				let recovering = (crate::stream::rtp::WAITING.load(Ordering::Relaxed) && gap >= RECOVER_AFTER)
					|| (gap.as_secs() >= STALL_SECS && !rtt_fresh);
				RECOVERING.store(recovering, Ordering::Relaxed);
				let stalled = STALLED.load(Ordering::Relaxed);
				let chrome = OPEN.load(Ordering::SeqCst)
					|| STATS_HUD.load(Ordering::SeqCst)
					|| OVERLAY_BTN.load(Ordering::SeqCst)
					|| HINT.lock().unwrap().is_some()
					|| CURSOR_POS.lock().unwrap().is_some()
					|| stalled
					|| recovering;
				if chrome && last_idle_paint.elapsed() >= std::time::Duration::from_millis(16) {
					r.repaint_idle();
					last_idle_paint = std::time::Instant::now();
				}
			}
			std::thread::sleep(std::time::Duration::from_millis(2));
		} else {
			// AUs are arriving — clear any stall / recovering indicator and reset the timer.
			STALLED.store(false, Ordering::Relaxed);
			RECOVERING.store(false, Ordering::Relaxed);
			if !live_announced {
				live_announced = true;
				use std::io::Write as _;
				println!("ov stalled 0");
				let _ = std::io::stdout().flush();
				stalled_sent = false;
			}
			last_au_at = std::time::Instant::now();
			// A backlog (the reorder buffer released what waited behind a hole): decode every
			// AU — the P-chain needs them all — but present only the newest picture, so the
			// latency snaps back at once instead of replaying the stale frames.
			let burst = aus.len() >= AU_BURST;
			if burst && aus.len() >= AU_SOFT_CAP {
				eprintln!("pulsar-render(win): AU burst of {} — decoded, presenting the newest only", aus.len());
			}
			let n = aus.len();
			for (i, au) in aus.iter().enumerate() {
				r.on_access_unit(au, !burst || i + 1 == n);
			}
			// The newest AU produced no picture yet (decoder latency): show the newest one the
			// burst did produce rather than nothing.
			if let Some(t) = r.held_back.take() {
				if burst && PACE.load(Ordering::Relaxed) {
					// A burst is stale by definition: nothing queued before it is worth pacing out.
					r.pace_q.clear();
				}
				r.deliver(t);
			}
		}
		r.pace_tick();
		// Edges to the app. `ov stalled 1|0` keeps its meaning (release / allow the input
		// capture) but only follows a real stop (STALLED); `ov recovering 1|0` is informational
		// (render_stats.rs ignores unknown `ov` lines). `writeln!` rather than `println!`: after
		// stdin closed stdout may be a broken pipe, and println! would panic this thread.
		{
			use std::io::Write as _;
			let stalled = STALLED.load(Ordering::Relaxed);
			if stalled != stalled_sent {
				stalled_sent = stalled;
				let mut o = std::io::stdout();
				let _ = writeln!(o, "ov stalled {}", stalled as u8);
				let _ = o.flush();
			}
			let recovering = RECOVERING.load(Ordering::Relaxed) && !stalled;
			if recovering != recovering_sent {
				recovering_sent = recovering;
				let mut o = std::io::stdout();
				let _ = writeln!(o, "ov recovering {}", recovering as u8);
				let _ = o.flush();
			}
		}
	}
}

/// Apply one overlay command to the local overlay state and emit its `ov …` stdout line
/// (render_stats.rs parses them) — the Windows counterpart of linux.rs/desktop.rs `emit_cmd`.
fn apply_ov_cmd(ostate: &mut crate::overlay::OverlayState, c: crate::overlay::OverlayCmd) {
	match c {
		crate::overlay::OverlayCmd::Set(field, val) => {
			match field {
				"codec" => ostate.codec = val.clone(),
				"encoder" => ostate.encoder = val.clone(),
				"decoder" => ostate.decoder = val.clone(),
				"res" => ostate.res = val.clone(),
				"fps" => ostate.fps_sel = val.clone(),
				"bitrate" => ostate.bitrate = val.clone(),
				"quality" => ostate.quality = val.clone(),
				"pace" => {
					ostate.pace = val == "on";
					// Takes effect now (the app's `pace 0|1` echo only confirms it).
					PACE.store(ostate.pace, Ordering::SeqCst);
				}
				// Local echo for the closed-state chrome toggles: flip the statics
				// NOW so the row + HUD react instantly; the frontend's stdin echo
				// (`statshud`/`ovbtn`) just confirms the same value later.
				"statshud" => STATS_HUD.store(val == "on", Ordering::SeqCst),
				"curlabel" => CUR_LABEL.store(val == "on", Ordering::SeqCst),
				"watch" => WATCH.store(val == "on", Ordering::SeqCst),
				"ovbtn" => OVERLAY_BTN.store(val == "on", Ordering::SeqCst),
				// Audio toggles apply optimistically (linux.rs parity); the app's
				// `audio …` line re-syncs the truth after the host acknowledges.
				"atx" => AUDIO_TX.store(val == "on", Ordering::SeqCst),
				"amute" => AUDIO_MUTE.store(val == "on", Ordering::SeqCst),
				"aquality" => crate::overlay::set_audio_quality(&val),
				"mic" => MIC_ON.store(val == "on", Ordering::SeqCst),
				// View fit is renderer-local (instant Blt rect change) + forwarded
				// so the frontend mirrors/persists it — Linux-parity (linux.rs).
				"fit" => present::set_fit(&val),
				"msens" => crate::overlay::set_mouse_sens(&val),
				"ptrfree" => crate::overlay::set_ptr_free(val == "on"),
				"pin" => crate::overlay::set_pin_on(val == "on"),
				"autoadj" => crate::overlay::set_auto_adj(val == "on"),
				"hostptr" => crate::overlay::set_host_ptr_show(val == "on"),
				// Upscaling picked in the menu: applied now, forwarded for the app to save.
				"upscale" => present::set_upscale(&val),
				// Optimistic controller swap: the overlay row ▲/▼ was clicked.
				// Swap the two entries in CONTROLLERS immediately so the list
				// re-renders at the next frame without waiting for the gilrs
				// reader's next `ctrls` line (~16 ms later). The frontend will
				// re-emit the canonical ctrls line via set_controller_order, which
				// confirms the same state.
				"ctrlswap" => {
					if let Some((ai, bi)) = val.split_once(',') {
						if let (Ok(ai), Ok(bi)) = (ai.parse::<usize>(), bi.parse::<usize>()) {
							let mut ctrls = CONTROLLERS.lock().unwrap();
							let len = ctrls.len();
							if ai < len && bi < len {
								ctrls.swap(ai, bi);
							}
						}
					}
				}
				// Optimistic emulation-target update: the overlay picker was clicked.
				// Update the matching row's target in CONTROLLERS by uuid so the
				// row re-renders immediately without waiting for the next ctrls line.
				"ctrlemu" => {
					if let Some((uuid, target)) = val.split_once(',') {
						let mut ctrls = CONTROLLERS.lock().unwrap();
						for row in ctrls.iter_mut() {
							if row.3 == uuid {
								row.4 = target.to_string();
								break;
							}
						}
					}
				}
				// Optimistic PER-PAD vibration update: `val` = "uuid,level". Reflect it
				// locally (the matching pad row's 6th field) so the highlight moves
				// immediately; the frontend confirms via set_controller_rumble → ctrls.
				"ctrlrumble" => {
					if let Some((uuid, level)) = val.split_once(',') {
						let mut ctrls = CONTROLLERS.lock().unwrap();
						for row in ctrls.iter_mut() {
							if row.3 == uuid {
								row.5 = level.to_string();
								break;
							}
						}
					}
				}
				// Optimistic enable/disable SET: `val` = "uuid,state" (1 = disabled,
				// 0 = enabled). Apply to the matching pad so the row updates immediately.
				"ctrldisable" => {
					if let Some((uuid, state)) = val.split_once(',') {
						let mut ctrls = CONTROLLERS.lock().unwrap();
						for row in ctrls.iter_mut() {
							if row.3 == uuid {
								row.6 = state == "1";
								break;
							}
						}
					}
				}
				// Optimistic SPLIT-MODE lock SET: `val` = "uuid,state" (1 = lock to this
				// session, 0 = unlock). Reflect locally so the row's Kilitli/Serbest
				// updates immediately; play.rs confirms via the ctrls line's 8th field.
				// The lock is applied app-side (set_controller_lock, via `ov set ctrllock`).
				"ctrllock" => {
					if let Some((uuid, state)) = val.split_once(',') {
						let mut locked = CONTROLLERS_LOCKED.lock().unwrap();
						locked.retain(|u| u != uuid);
						if state == "1" {
							locked.push(uuid.to_string());
						}
					}
				}
				_ => {}
			}
			println!("ov set {field} {val}");
		}
		crate::overlay::OverlayCmd::End => println!("ov end"),
		crate::overlay::OverlayCmd::Close => {
			OPEN.store(false, Ordering::SeqCst);
			println!("ov close");
		}
		// The click that closed the menu takes control too (follows `ov close`).
		crate::overlay::OverlayCmd::TakeControl => println!("ov control"),
		// Same wire lines as the Linux backend (render_stats.rs parses them).
		crate::overlay::OverlayCmd::Chat(t) => println!("ov chat {t}"),
		crate::overlay::OverlayCmd::FsLs(p) => println!("ov fsls {p}"),
		crate::overlay::OverlayCmd::FsGet(p) => println!("ov fsget {p}"),
		crate::overlay::OverlayCmd::FsSend(p) => println!("ov fssend {p}"),
		crate::overlay::OverlayCmd::OpenFiles => println!("ov files"),
	}
}
