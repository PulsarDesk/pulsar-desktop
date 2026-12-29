//! Linux/X11 single-surface renderer: rkmpp video + egui overlay in ONE GL context, in a CHILD
//! window of the Tauri window (`--wid`). Because it's a child window the overlay moves/clips/
//! stacks WITH the app automatically (the override-redirect-top-level approach desynced on move
//! and floated above other apps). Video is drawn every frame; egui is composited on top of it in
//! the same framebuffer while the overlay is open — no compositor transparency needed.

use crate::overlay::{self, Mode, OverlayCmd, OverlayState};
use crate::video;
use std::ffi::c_void;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use x11::xlib;

use khronos_egl as egl;

static OPEN: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);
/// Set by a `hide` line on stdin (sent by the app when a session ends). While idle the render
/// UNMAPS its video window — revealing the WebKitGTK webview underneath — but keeps the process
/// + EGL context ALIVE. Destroying this GL context (process exit) corrupts WebKit's shared Mali
/// GL on RK3588 and wedges the webview; staying resident-but-hidden avoids that. `show` re-maps.
static IDLE: AtomicBool = AtomicBool::new(false);
/// Stream-selection seeds pushed by the app after a renderer respawn (`res <val>`,
/// `fps <val>`, `bitrate <val>`, `quality <val>`, `display <idx>` stdin lines).
/// Stored as `Option` so we only overwrite the OverlayState on the first frame after
/// a respawn seed — not on every frame — leaving the overlay free to update them live
/// thereafter (via emit_cmd). Uses take-once semantics like `CAPS`.
static RES_SEED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
static FPS_SEL_SEED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
static BITRATE_SEED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
static QUALITY_SEED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
/// `u32::MAX` = not set (sentinel); any real display index is < MAX.
static DISPLAY_IDX_SEED: std::sync::atomic::AtomicU32 =
	std::sync::atomic::AtomicU32::new(u32::MAX);
/// The app window's display scale pushed live over stdin (`uiscale <f>`, sent when the app
/// window's scale factor changes — a monitor's scale setting changed, or the window moved to
/// another monitor). f32 bits; 0 = none yet (the spawn-time `PULSAR_UI_SCALE` stays).
static UI_SCALE_LIVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// `uiscale` stdin value → the scale to apply (`None` = ignore: unparsable / not positive).
fn parse_ui_scale(v: &str) -> Option<f32> {
	v.parse::<f32>().ok().filter(|s| s.is_finite() && *s > 0.0).map(|s| s.clamp(0.5, 4.0))
}
/// Host caps + active selections pushed by the app over stdin (`caps …` line):
/// (host_codecs, host_encoders, active codec, active encoder). The render loop
/// copies them into the OverlayState each frame.
static CAPS: std::sync::Mutex<Option<(Vec<String>, Vec<String>, String, String)>> =
	std::sync::Mutex::new(None);
/// Host monitors `(idx, label)` from the caps line `displays=` field — the overlay's
/// Display-section screen picker. Empty / single = no picker. Copied into OverlayState.
static DISPLAYS: std::sync::Mutex<Vec<(u32, String)>> = std::sync::Mutex::new(Vec::new());
/// The host's ACTIVE encode summary ("H.265 · Rockchip MPP · 1080p · 60fps"),
/// pushed by the app over stdin (`hostenc <label>`); shown faintly under the
/// overlay's selectors so the user sees what is REALLY in use.
static HOST_ENC: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// Always-on mini stats HUD while the overlay is closed (frontend-persisted toggle;
/// synced via stdin `statshud 0|1` and flippable from the overlay row).
static STATS_HUD: AtomicBool = AtomicBool::new(false);
/// "Show my pointer with my name on the host" (remote mode; synced via stdin `curlabel 0|1`
/// and the caps line, flippable from the Streaming row). Default ON, like the app's config.
static CUR_LABEL: AtomicBool = AtomicBool::new(true);
/// "Only watch": this session sends the host no input (stdin `watch 0|1`, the caps line, the Streaming row).
static WATCH: AtomicBool = AtomicBool::new(false);
/// Parsec-style overlay-open button while the overlay is closed (default ON;
/// frontend-persisted, synced via stdin `ovbtn 0|1`).
static OVERLAY_BTN: AtomicBool = AtomicBool::new(true);
/// Overlay-open button top-left in egui points (frontend-persisted; drag-movable —
/// synced via stdin `ovbtnpos <x> <y>` and the caps line's `btnpos=x,y`).
static OVBTN_POS: std::sync::Mutex<(f32, f32)> =
	std::sync::Mutex::new(crate::overlay::BTN_POS_DEFAULT);
/// Transport label for the overlay header ("P2P"/"Relay"), from the caps line.
static CONN_LABEL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// Transient bottom-center helper tooltip (text + when it was armed; drawn for ~3 s
/// while the overlay is closed). Set locally on overlay close ("click to control")
/// and by the app over stdin (`hint engage|click`) on engage/release transitions.
static HINT: std::sync::Mutex<Option<(String, std::time::Instant, f32)>> =
	std::sync::Mutex::new(None);
/// Visible window (helper hints) + fade-out tail of the tooltip (seconds). Chat
/// toasts pass their own longer duration.
const HINT_SECS: f32 = 3.0;
const TOAST_SECS: f32 = 6.0;
/// "banner" text never expires on its own — the app clears it explicitly.
const BANNER_SECS: f32 = 1.0e9;
const HINT_FADE: f32 = 0.5;
/// Network RTT in tenths of ms (app stdin `rtt <ms>` from the keepalive ping/pong) —
/// the overlay's "Gecikme" tile shows THIS, not the local present-gap.
static RTT_DMS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// That RTT's jitter in tenths of ms (the second number of the `rtt` line).
static JITTER_DMS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(overlay::JITTER_UNKNOWN);
/// When the last `rtt` stdin line arrived (video::mono_ms clock; 0 = never). The session
/// keepalive delivers one every ~2 s while the peer is alive, so this doubles as a
/// session-liveness signal: a STATIC host screen legitimately produces no video frames
/// (mobile encoders stop on unchanged content), and the stall card must not fire then.
static RTT_AT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Whether the evdev capture is ENGAGED (app stdin `engaged 0|1`). The local cursor
/// hides over the video ONLY while engaged — after Ctrl+Alt+Z the user has their
/// mouse back, so it must be visible again.
static ENGAGED_R: AtomicBool = AtomicBool::new(false);
/// Local OS cursor mode (app stdin `localcursor 0|1`): in Remote Desktop mode keep the
/// local X11 cursor visible while engaged (0 ms pointer feedback) unless `PTR_LOCK_R` is on.
static LOCAL_CURSOR_R: AtomicBool = AtomicBool::new(false);
/// Host pointer lock state (app stdin `ptrlock 0|1`): a game grabbed/hid the host cursor.
static PTR_LOCK_R: AtomicBool = AtomicBool::new(false);
/// The Rust RTP path's depacketizer has dropped access units for ≥ 400 ms waiting for a
/// keyframe / RFI recovery frame (`stream::rtp::WAITING`) while the session lives: the
/// non-blocking "recovering connection" pill (overlay::draw_recovering). Set by the stall
/// detection block of the render loop.
static RECOVERING: AtomicBool = AtomicBool::new(false);
/// Session audio truth (app stdin `audio tx=1 mute=0 mic=0`) for the Ses section.
static AUDIO_TX: AtomicBool = AtomicBool::new(true);
static AUDIO_MUTE: AtomicBool = AtomicBool::new(false);
static MIC_ON: AtomicBool = AtomicBool::new(false);
/// Native Chat view state: the conversation (me, text) fed over stdin
/// (`chat in|out <text>` — the app echoes BOTH directions, single source of truth).
static CHAT_LOG: std::sync::Mutex<Vec<(bool, String)>> = std::sync::Mutex::new(Vec::new());
/// Host messages not yet seen in the overlay Chat view — badge on the open button.
static CHAT_UNREAD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Recent host messages + arrival, for the closed-state bubbles (overlay::draw_chat_bubbles).
static CHAT_TOASTS: std::sync::Mutex<Vec<(String, std::time::Instant)>> = std::sync::Mutex::new(Vec::new());
/// Native Files view, REMOTE pane: (HOME-relative path, rows) from `fsjson …`.
static FS_REMOTE: std::sync::Mutex<(String, Vec<crate::overlay::FsRow>)> =
	std::sync::Mutex::new((String::new(), Vec::new()));
/// Key input relayed by the webview while the overlay is open (`kin t <text>` /
/// `kin k <name>`): this child window can't take X focus (it would kill the
/// focus-gated combos), so typing for the Chat composer arrives here.
static KEY_IN: std::sync::Mutex<Vec<egui::Event>> = std::sync::Mutex::new(Vec::new());
/// Relayed Enter — consumed by the Chat composer as "send".
static ENTER_IN: AtomicBool = AtomicBool::new(false);

/// Controller overlay-nav tokens (top-level `k <dir>` stdin lines) awaiting translation to egui
/// arrow keys in the draw loop, where they merge into the frame's input events.
static NAV_IN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Translate one controller-nav token into egui key events (press+release). Everything is plain
/// arrows + Enter/Escape: the overlay drives both the Root grid and the sub-view rows by an
/// explicit selection index that reads arrow keys (egui's own Tab focus proved unreliable —
/// it swallowed Tab before a view could read it). Accepts the legacy `shifttab`/`tab` aliases
/// an older app build emits, mapping them to ArrowUp/ArrowDown, so the renderer can update
/// without a lock-step app rebuild.
fn nav_events(tok: &str) -> Vec<egui::Event> {
	let key = match tok {
		"left" => egui::Key::ArrowLeft,
		"right" => egui::Key::ArrowRight,
		"go" => egui::Key::Enter,
		"escape" => egui::Key::Escape,
		"up" | "shifttab" => egui::Key::ArrowUp,
		"down" | "tab" => egui::Key::ArrowDown,
		_ => return Vec::new(),
	};
	let mut out = Vec::new();
	for pressed in [true, false] {
		out.push(egui::Event::Key {
			key,
			physical_key: None,
			pressed,
			repeat: false,
			modifiers: egui::Modifiers::default(),
		});
	}
	out
}

/// Map a relayed key NAME to an egui key event and queue it (press+release) into `KEY_IN`,
/// so the next overlay frame sees it. Used both for the controller overlay-nav (`k <key>`
/// from play.rs while the overlay is open) and the Chat composer's special keys
/// (`kin k <key>` relayed by the webview). `enter` is special-cased to the composer's
/// send latch (`ENTER_IN`); `go` is the nav "activate" and maps to a real Enter key event.
fn queue_relayed_key(name: Option<&str>) {
	let mut shift_mod = false;
	let key = match name {
		Some("backspace") => Some(egui::Key::Backspace),
		Some("enter") => {
			ENTER_IN.store(true, Ordering::SeqCst);
			None
		}
		Some("left") => Some(egui::Key::ArrowLeft),
		Some("right") => Some(egui::Key::ArrowRight),
		// Controller overlay-nav (G6): cursor move + activate/back.
		Some("up") => Some(egui::Key::ArrowUp),
		Some("down") => Some(egui::Key::ArrowDown),
		Some("tab") => Some(egui::Key::Tab),
		Some("shifttab") => {
			shift_mod = true;
			Some(egui::Key::Tab)
		}
		Some("escape") => Some(egui::Key::Escape),
		Some("go") => Some(egui::Key::Enter),
		_ => None,
	};
	let mut mods = egui::Modifiers { shift: shift_mod, ..Default::default() };
	// Chat composer word editing (`kin k ctrl+backspace`, `home`, …): overlay::relayed_edit_key.
	let key = key.or_else(|| {
		let (k, m) = crate::overlay::relayed_edit_key(name?)?;
		mods = m;
		Some(k)
	});
	if let Some(key) = key {
		let mut q = KEY_IN.lock().unwrap();
		for pressed in [true, false] {
			q.push(egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: mods });
		}
	}
}

/// Cursor side-channel state (Moonlight model): the host captured WITHOUT a hardware cursor
/// (KMS zero-copy), so it streams the pointer out-of-band and WE draw it over the video. Fed by
/// the app over stdin (`cursor <x> <y>` normalized 0..1, `cursorimg w h hx hy <b64png>`,
/// `cursorhide`). `None` position = nothing to draw (no side-channel cursor this session).
static CURSOR_POS: std::sync::Mutex<Option<(f32, f32)>> = std::sync::Mutex::new(None);
/// The latest cursor SHAPE: decoded RGBA + dims + hotspot, replaced on each `cursorimg` line.
/// `egui::TextureHandle` can't be a static (needs the ctx), so we keep raw pixels here and the
/// render loop (re)uploads them to a texture when the generation counter changes.
static CURSOR_IMG: std::sync::Mutex<Option<CursorImg>> = std::sync::Mutex::new(None);
/// Bumped on every new `cursorimg` so the render loop knows to re-upload the egui texture.
static CURSOR_IMG_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Session mode set at spawn via `--mode` and live-updatable via the `mode game|remote` stdin
/// command. The render loop reads this each frame so a cross-session mode change (game→remote
/// or vice-versa) takes effect without a renderer restart. `false` = Game, `true` = Remote.
static MODE_REMOTE: AtomicBool = AtomicBool::new(false);
/// Connected controllers pushed by the app over stdin (`ctrls slot:kind:name:uuid:target,...`).
/// Game mode only; empty list in remote mode or when no pads are connected. Copied
/// into `state.controllers` each frame in the render loop.
/// Tuple: (slot, kind_label, device_name, uuid, target, rumble, disabled). Legacy short lines
/// default the missing tail. `rumble` = per-pad vibration level; `disabled` = pad toggled off.
static CONTROLLERS: std::sync::Mutex<Vec<(u8, String, String, String, String, String, bool)>> =
	std::sync::Mutex::new(Vec::new());
/// SPLIT MODE: pad uuids LOCKED to THIS session (this renderer == one pane), parsed from the
/// `ctrls` line's 8th per-pad field. Copied into `state.controllers_locked` each frame. Stored
/// as a Vec (const-constructible — `HashSet::new()` is not const) and collected on read. Empty
/// when split mode is off.
static CONTROLLERS_LOCKED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[derive(Clone)]
struct CursorImg {
	w: usize,
	h: usize,
	hot_x: f32,
	hot_y: f32,
	rgba: Vec<u8>,
}

/// Decode a base64'd RGBA PNG (the cursor side-channel shape) to raw RGBA8 bytes, verifying it
/// matches the announced `w`x`h`. Returns `None` on any malformed input — a bad cursor frame must
/// never panic the renderer (it just keeps the previous shape / no shape).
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

/// Minimal standard-base64 decoder (no padding-strictness, ignores whitespace). Kept inline so
/// the renderer doesn't pull a base64 crate just for the tiny cursor-shape payload.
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
	let mut out = Vec::with_capacity(s.len() / 4 * 3);
	let mut acc = 0u32;
	let mut bits = 0u32;
	for &c in s.as_bytes() {
		if c == b'=' || c.is_ascii_whitespace() {
			continue;
		}
		let v = val(c)?;
		acc = (acc << 6) | v as u32;
		bits += 6;
		if bits >= 8 {
			bits -= 8;
			out.push((acc >> bits) as u8);
		}
	}
	Some(out)
}

fn arm_hint(kind: &str) {
	let text = crate::i18n::t(if kind == "engage" {
		"hint.engage"
	} else {
		"hint.click"
	});
	*HINT.lock().unwrap() = Some((text.to_string(), std::time::Instant::now(), HINT_SECS));
}

extern "C" fn on_usr(sig: libc::c_int) {
	OPEN.store(sig == libc::SIGUSR1, Ordering::SeqCst);
}
extern "C" fn on_stop(_: libc::c_int) {
	STOP.store(true, Ordering::SeqCst);
	// Async-signal-safe: only set atomics here. The decode loop checks video::STOP and exits;
	// the actual drain+free (video::stop_decode) is done from the main thread after the render
	// loop ends (see real_run) — calling it here can deadlock on the MBX mutex the main thread
	// holds every frame in Presenter::draw.
	video::signal_stop();
}

pub fn run() {
	let args: Vec<String> = std::env::args().collect();
	let mut wid: u64 = 0;
	let mut mode = Mode::Game;
	let mut sdp = String::new();
	// Frame-pacing startup default: ON (Moonlight per-vblank metering — kills the gap→teleport
	// and beats the old EMA pacer). `PULSAR_PACE=0` forces newest-wins for A/B; the `--pace`
	// flag and the live `pace 0|1` stdin toggle still override. The frontend persists the choice.
	let mut pace = std::env::var("PULSAR_PACE")
		.map(|v| v == "1" || v == "on" || v == "true")
		.unwrap_or(false);
	let mut i = 1;
	while i < args.len() {
		match args[i].as_str() {
			"--wid" => {
				if let Some(s) = args.get(i + 1) {
					let s = s.trim_start_matches("0x");
					wid = u64::from_str_radix(s, 16)
						.or_else(|_| s.parse())
						.unwrap_or(0);
					i += 1;
				}
			}
			"--mode" => {
				if let Some(s) = args.get(i + 1) {
					mode = if s == "remote" {
						Mode::Remote
					} else {
						Mode::Game
					};
					i += 1;
				}
			}
			"--pace" => {
				if let Some(s) = args.get(i + 1) {
					pace = s == "on" || s == "1" || s == "true";
					i += 1;
				}
			}
			a if !a.starts_with("--") && sdp.is_empty() => sdp = a.to_string(),
			_ => {}
		}
		i += 1;
	}

	unsafe {
		libc::signal(libc::SIGUSR1, on_usr as *const () as usize);
		libc::signal(libc::SIGUSR2, on_usr as *const () as usize);
		libc::signal(libc::SIGINT, on_stop as *const () as usize);
		libc::signal(libc::SIGTERM, on_stop as *const () as usize);
	}
	crate::kms_lease::debug_signals(); // KMS-LEASE (PULSAR_KMS_DEBUG=1 only)

	video::set_pace(pace);
	// Seed the MODE_REMOTE atomic so the render loop and the live `mode` command see the
	// correct initial mode parsed from `--mode`.
	MODE_REMOTE.store(mode == Mode::Remote, Ordering::SeqCst);
	// Adaptive pacing ceiling by mode: game prizes min latency (buffer ≤2), remote tolerates one
	// more frame for smoothness (≤3). Within the QCAP hard cap; the pacer trims toward 1 at rest.
	video::set_pace_ceiling(match mode {
		Mode::Game => 2,
		Mode::Remote => 3,
	});
	// Live pacing toggles arrive as `pace 0|1` lines on stdin (the same stdin the HUD `stat …`
	// lines use); read them on a side thread so the frontend Settings/overlay can flip pacing
	// with no respawn. Non-`pace` lines (HUD stat, etc.) are tolerated and ignored.
	std::thread::spawn(|| {
		use std::io::BufRead;
		let stdin = std::io::stdin();
		for line in stdin.lock().lines() {
			let line = match line {
				Ok(l) => l,
				Err(_) => break,
			};
			let mut it = line.split_whitespace();
			match it.next() {
				Some("pace") => {
					if let Some(v) = it.next() {
						video::set_pace(v == "1" || v == "on" || v == "true");
					}
				}
				// Session ended: hide the video window (reveal the webview) + idle, WITHOUT
				// exiting — keeps our EGL context alive so WebKit's shared Mali GL isn't corrupted.
				Some("hide") => {
					IDLE.store(true, Ordering::SeqCst);
					// (The "no decoder" message would bring the window back at the next `show`.)
					video::clear_no_decoder();
				}
				// Live display-scale change of the app window → the overlay follows.
				Some("uiscale") => {
					if let Some(s) = it.next().and_then(parse_ui_scale) {
						UI_SCALE_LIVE.store(s.to_bits(), Ordering::SeqCst);
					}
				}
				// Overlay open/close, the race-free twin of SIGUSR1/SIGUSR2 — used right after a
				// respawn, when a signal could arrive before the handler above is installed.
				Some("open") => OPEN.store(true, Ordering::SeqCst),
				// A chat bubble's webview hotspot was clicked: the next open lands on the Chat
				// (the app sends this right before `open`).
				Some("chatopen") => overlay::open_to_chat(),
				Some("close") => OPEN.store(false, Ordering::SeqCst),
				Some("show") => {
					IDLE.store(false, Ordering::SeqCst);
					// `show` is sent only when the resident renderer is reused for a NEW host
					// (before its `reopen`) — reset the view so the previous host's frame isn't
					// shown under the new session.
					video::RESET_VIEW.store(true, Ordering::SeqCst);
				}
				// Transient helper tooltip ("hint engage|click") — engage/release edges
				// are app-side knowledge (evdev capture), so the app pushes them here.
				Some("hint") => arm_hint(it.next().unwrap_or("click")),
				// Chat line for the native Chat view: `chat in <text>` (from the host)
				// or `chat out <text>` (our own, echoed by the app after sending).
				Some("chat") => {
					let dir = it.next().unwrap_or("in");
					let text = line.splitn(3, ' ').nth(2).unwrap_or("").trim().to_string();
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
				}
				// Remote file listing for the Files view: one-line JSON
				// {"path":"…","entries":[{"name":…,"dir":…,"size":…},…]}.
				Some("fsjson") => {
					let json = line.splitn(2, ' ').nth(1).unwrap_or("");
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
				}
				// Controller overlay-nav: a relayed direction (`k up|down|left|right|go|escape`)
				// emitted by play.rs while the overlay is open. Queued RAW for view-aware
				// translation in the draw loop (see NAV_IN / nav_events).
				Some("k") => {
					if let Some(tok) = it.next() {
						NAV_IN.lock().unwrap().push(tok.to_string());
					}
				}
				// Relayed keyboard for the Chat composer (`kin t <text>` / `kin k <name>`).
				Some("kin") => match it.next() {
					Some("t") => {
						let text = line.splitn(3, ' ').nth(2).unwrap_or("").to_string();
						if !text.is_empty() {
							KEY_IN.lock().unwrap().push(egui::Event::Text(text));
						}
					}
					Some("k") => queue_relayed_key(it.next()),
					_ => {}
				},
				// Free-text toast (rest of the line verbatim): inbound chat etc — the
				// webview is occluded by the video, so this is the visible channel.
				Some("toast") => {
					let rest = line.splitn(2, ' ').nth(1).unwrap_or("").trim();
					if !rest.is_empty() {
						*HINT.lock().unwrap() =
							Some((rest.to_string(), std::time::Instant::now(), TOAST_SECS));
					}
				}
				// Persistent status banner ("banner <text>"; empty text clears it): the app's
				// no-video / decode-failed diagnostics. The webview sits UNDER the video
				// surface, so this is the only place the viewer can read them.
				Some("banner") => {
					let rest = line.splitn(2, ' ').nth(1).unwrap_or("").trim();
					*HINT.lock().unwrap() = if rest.is_empty() {
						None
					} else {
						Some((rest.to_string(), std::time::Instant::now(), BANNER_SECS))
					};
				}
				// Live engage state (cursor visibility) — same app-side edges.
				Some("engaged") => {
					if let Some(v) = it.next() {
						let on = v == "1" || v == "on" || v == "true";
						if ENGAGED_R.swap(on, Ordering::SeqCst) != on {
							eprintln!("pulsar-render: engaged={on} (app)");
						}
					}
				}
				// Local OS cursor toggle (Settings → Display → Local cursor, remote mode only).
				Some("localcursor") => {
					if let Some(v) = it.next() {
						let on = v == "1" || v == "on" || v == "true";
						LOCAL_CURSOR_R.store(on, Ordering::SeqCst);
					}
				}
				// Host pointer lock (a game hid/grabbed the cursor): always hide local cursor.
				Some("ptrlock") => {
					if let Some(v) = it.next() {
						let on = v == "1" || v == "on" || v == "true";
						PTR_LOCK_R.store(on, Ordering::SeqCst);
					}
				}
				// Cursor side-channel position (normalized 0..1 in the streamed screen). The
				// host captured without a hardware cursor (KMS), so we draw it over the video.
				Some("cursor") => {
					if let (Some(x), Some(y)) = (
						it.next().and_then(|v| v.parse::<f32>().ok()),
						it.next().and_then(|v| v.parse::<f32>().ok()),
					) {
						*CURSOR_POS.lock().unwrap() = Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)));
					}
				}
				// Cursor side-channel shape: `cursorimg w h hot_x hot_y <base64 png>`. Decode
				// to RGBA + stash; the render loop re-uploads it to an egui texture on change.
				Some("cursorimg") => {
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
				}
				// The host pointer is hidden / left the screen — stop drawing the side cursor.
				Some("cursorhide") => *CURSOR_POS.lock().unwrap() = None,
				// Network RTT from the keepalive ping/pong (ms, the "Gecikme" tile).
				Some("linkcause") => crate::overlay::set_link_cause(it.next().unwrap_or("")),
				Some("rtt") => {
					if let Some(ms) = it.next().and_then(|v| v.parse::<f32>().ok()) {
						RTT_DMS.store((ms * 10.0) as u32, Ordering::Relaxed);
						RTT_AT_MS.store(video::mono_ms_pub(), Ordering::Relaxed);
						// Sizes the reorder buffer's early give-up on an unrepairable hole.
						crate::stream::rtp::set_rtt_ms(ms);
						if let Some(j) = it.next().and_then(|v| v.parse::<f32>().ok()) {
							JITTER_DMS.store((j.max(0.0) * 10.0) as u32, Ordering::Relaxed);
						}
					}
				}
				// Adaptive streaming Phase 0.5: the RTT-derived RTP reorder wait (µs) and a
				// bounded "hold the last good frame" after an unrepaired loss (ms).
				Some("maxdelay") => {
					if let Some(us) = it.next().and_then(|v| v.parse::<u64>().ok()) {
						video::set_max_delay_us(us);
					}
				}
				Some("hold") => {
					if let Some(ms) = it.next().and_then(|v| v.parse::<u64>().ok()) {
						video::hold_for_ms(ms);
					}
				}
				// Loss-recovery mode of the stream (Rust RTP path, see video::set_ir_mode/set_rfi_mode).
				Some("ir") => video::set_ir_mode(it.next() == Some("1")),
				Some("rfi") => video::set_rfi_mode(it.next() == Some("1")),
				// Live mode switch for cross-session reconnects (game→remote or remote→game).
				// Updates the MODE_REMOTE atomic; the render loop re-reads it each frame so
				// OverlayState.mode and the pace ceiling update on the very next frame paint
				// without a renderer restart.
				Some("mode") => {
					if let Some(v) = it.next() {
						let remote = v == "remote";
						MODE_REMOTE.store(remote, Ordering::SeqCst);
						video::set_pace_ceiling(if remote { 3 } else { 2 });
					}
				}
				// Live codec switch / resident-reuse: reopen the demuxer+decoder on a
				// rewritten SDP IN PLACE — this process must survive (killing it corrupts
				// WebKit's shared Mali GL). When we are REUSED for a brand-new session we
				// must also discard the PREVIOUS session's overlay state — chat log, unread
				// badge, remote file listing, and the side-channel cursor — so the new
				// session starts clean and host-A's private data is never shown to host-B.
				Some("reopen") => {
					if let Some(p) = it.next() {
						// Reset per-session overlay statics before the new session begins.
						CHAT_LOG.lock().unwrap().clear();
						CHAT_UNREAD.store(0, Ordering::SeqCst);
						CHAT_TOASTS.lock().unwrap().clear();
						// A new session starts DISENGAGED: the previous one may have ended while
						// captured (no release edge ever came), which left the local cursor
						// hidden over the next session's video.
						ENGAGED_R.store(false, Ordering::SeqCst);
						PTR_LOCK_R.store(false, Ordering::SeqCst);
						*FS_REMOTE.lock().unwrap() = (String::new(), Vec::new());
						*CURSOR_POS.lock().unwrap() = None;
						*CURSOR_IMG.lock().unwrap() = None;
						// Bump the generation so the render loop detects the clear and drops
						// the stale GPU texture — otherwise host-A's pointer bitmap stays
						// uploaded and is drawn over host-B's video on the resident-reuse path.
						CURSOR_IMG_GEN.fetch_add(1, Ordering::SeqCst);
						// The reopened stream starts in the safe wait-for-keyframe mode, like a
						// fresh renderer (Windows / macOS respawn one): the app sends its `ir` /
						// `rfi` with the next stats window. A resident renderer reused for another
						// host (no RFI) or a codec switch to AV1 (no recovery tag) must not keep
						// waiting for a recovery tag that never comes.
						video::set_ir_mode(false);
						video::set_rfi_mode(false);
						video::request_reopen(p);
					}
				}
				// View-fit mode (overlay Display section / frontend persisted value).
				Some("fit") => {
					if let Some(v) = it.next() {
						video::set_fit(v);
					}
				}
				Some("msens") => {
					if let Some(v) = it.next() {
						crate::overlay::set_mouse_sens(v);
					}
				}
				Some("ptrfree") => crate::overlay::set_ptr_free(it.next() == Some("1")),
				// "Keep on top" (issue #18): `pin <available> <on>`.
				Some("pin") => crate::overlay::pin_line(&it.collect::<Vec<_>>().join(" ")),
				// "Small window" (issue #18): `pipwin <available> <on>`.
				// Window opacity (issue #18): `opacity <available> <pct>`.
				Some("opacity") => crate::overlay::alpha_line(&it.collect::<Vec<_>>().join(" ")),
				Some("pipwin") => crate::overlay::pip_line(&it.collect::<Vec<_>>().join(" ")),
				// "Otomatik ayar" state from the app (every stats window + on a change).
				Some("autoadj") => crate::overlay::set_auto_adj(it.next() == Some("1")),
				// Host pointer marker (issue #7): `hostptr 1 x y` / `hostptr 0`, the label name,
				// and the user's switch.
				Some("hostptr") => crate::overlay::host_ptr_line(&it.collect::<Vec<_>>().join(" ")),
				Some("hostptrshow") => crate::overlay::set_host_ptr_show(it.next() == Some("1")),
				// Picture upscaling (Settings → Display): FSR in the GL presenter (gl_fsr.rs).
				// What this machine runs (the app decides per OS / GPU): the menu row offers only these.
				Some("upscalers") => crate::overlay::set_upscale_modes(it.next().unwrap_or("")),
				Some("upscale") => {
					let m = it.next().unwrap_or("off");
					crate::gl_fsr::set_upscale(m);
					crate::overlay::set_upscale_mode(m);
				}
				Some("hostname") => crate::overlay::set_host_name(&it.collect::<Vec<_>>().join(" ")),
				// HDR10 tone-map reference from the host (SDR white, peak nits) — hdr_ref.rs.
				Some("hdrref") => crate::hdr_ref::set_from_args(it),
				// Session audio truth from the app (atx/amute/mic 0|1) so the overlay's
				// Ses toggles highlight the real state.
				Some("audio") => {
					for kv in it {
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
				}
				// Overlay-open button toggle (frontend setting / overlay row).
				Some("ovbtn") => {
					if let Some(v) = it.next() {
						OVERLAY_BTN.store(v == "1" || v == "on" || v == "true", Ordering::SeqCst);
					}
				}
				// Overlay-open button position in egui points (webview hotspot drag).
				Some("ovbtnpos") => {
					if let (Some(x), Some(y)) = (
						it.next().and_then(|v| v.parse::<f32>().ok()),
						it.next().and_then(|v| v.parse::<f32>().ok()),
					) {
						*OVBTN_POS.lock().unwrap() = (x, y);
					}
				}
				// Always-on stats HUD toggle (frontend setting / overlay row).
				Some("statshud") => {
					if let Some(v) = it.next() {
						STATS_HUD.store(v == "1" || v == "on" || v == "true", Ordering::SeqCst);
					}
				}
				Some("curlabel") => {
					if let Some(v) = it.next() {
						CUR_LABEL.store(v == "1" || v == "on" || v == "true", Ordering::SeqCst);
					}
				}
				Some("watch") => {
					if let Some(v) = it.next() {
						WATCH.store(v == "1" || v == "on" || v == "true", Ordering::SeqCst);
					}
				}
				// The host's active encode summary (rest of the line, verbatim).
				Some("hostenc") => {
					let rest = line.splitn(2, ' ').nth(1).unwrap_or("").to_string();
					*HOST_ENC.lock().unwrap() = rest;
				}
				// Host caps + active request from the app:
				// `caps codecs=h264,h265 encoders=auto,software codec=h264 encoder=auto`
				Some("caps") => {
					let (mut codecs, mut encoders) = (Vec::new(), Vec::new());
					let (mut codec, mut encoder) = (String::new(), String::new());
					for kv in it {
						if let Some((k, v)) = kv.split_once('=') {
							match k {
								"codecs" => codecs = v.split(',').map(str::to_string).collect(),
								"encoders" => encoders = v.split(',').map(str::to_string).collect(),
								"codec" => codec = v.to_string(),
								"encoder" => encoder = v.to_string(),
								"conn" => *CONN_LABEL.lock().unwrap() = v.to_string(),
								"displays" => {
									*DISPLAYS.lock().unwrap() = crate::overlay::parse_displays(v)
								}
								"statshud" => STATS_HUD
									.store(v == "1" || v == "on" || v == "true", Ordering::SeqCst),
								"curlabel" => CUR_LABEL
									.store(v == "1" || v == "on" || v == "true", Ordering::SeqCst),
								"watch" => WATCH.store(v == "1" || v == "on" || v == "true", Ordering::SeqCst),
								// Persisted overlay-button state rides the caps line so a
								// respawn (live codec switch) re-seeds it with everything else.
								"ovbtn" => OVERLAY_BTN
									.store(v == "1" || v == "on" || v == "true", Ordering::SeqCst),
								"btnpos" => {
									if let Some((x, y)) = v.split_once(',') {
										if let (Ok(x), Ok(y)) = (x.parse::<f32>(), y.parse::<f32>())
										{
											*OVBTN_POS.lock().unwrap() = (x, y);
										}
									}
								}
								_ => {}
							}
						}
					}
					*CAPS.lock().unwrap() = Some((codecs, encoders, codec, encoder));
				}
				// Stream-selection seeds pushed by the app after a respawn (C14): the
				// renderer starts with OverlayState::default, so the app re-sends the
				// user's last picks over these verbs so the overlay shows the live state.
				// Take-once: stored in Option statics; the render loop drains them once.
				Some("res") => {
					if let Some(v) = it.next() {
						*RES_SEED.lock().unwrap() = Some(v.to_string());
					}
				}
				Some("fps") => {
					if let Some(v) = it.next() {
						*FPS_SEL_SEED.lock().unwrap() = Some(v.to_string());
					}
				}
				Some("bitrate") => {
					if let Some(v) = it.next() {
						*BITRATE_SEED.lock().unwrap() = Some(v.to_string());
					}
				}
				Some("quality") => {
					if let Some(v) = it.next() {
						*QUALITY_SEED.lock().unwrap() = Some(v.to_string());
					}
				}
				Some("display") => {
					if let Some(v) = it.next() {
						if let Ok(idx) = v.parse::<u32>() {
							DISPLAY_IDX_SEED.store(idx, Ordering::SeqCst);
						}
					}
				}
				// DualSense headphone volume bars: `hpvol uuid:volume:rrggbb,...` (overlay.rs).
				Some("hpvol") => crate::overlay::set_headsets(it.next().unwrap_or("")),
				// This computer's mic / output devices for the Ses pickers: `micdevs <cur> <dev>…`,
				// `spkdevs …` (percent-encoded names, `*` = system default; overlay.rs).
				Some("micdevs" | "spkdevs") => {
					crate::overlay::audio_devices_line(&line);
				}
				// The session's voice call (`callstate <phase> <since_ms> <name>`) for the Audio rows.
				// …and the "HDR öner" card (`hdrcard 0|1`), drawn with it.
				Some("callstate") | Some("hdrcard") => {
					crate::overlay::call_line(&line);
				}
				// The host's apps playing sound (`audioapps …`) for Audio → App sounds.
				Some("audioapps") => {
					crate::overlay::audio_apps_line(&line);
				}
				// Connected controller list (game mode only): `ctrls slot:kind:name[:uuid:target],...`
				// 5-field form (T11+): slot:kind_tag:name:uuid:target
				// 3-field form (legacy): slot:kind_tag:name  → uuid="" target="auto"
				// Underscores for spaces in kind/name; uuid/target are never underscored.
				// Mirrors win/mod.rs's CONTROLLERS static + parse (same protocol).
				Some("ctrls") => {
					let payload = it.next().unwrap_or("").trim();
					let mut locked: Vec<String> = Vec::new();
					let list: Vec<(u8, String, String, String, String, String, bool)> = if payload.is_empty() {
						Vec::new()
					} else {
						payload
							.split(',')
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
				_ => {}
			}
		}
	});
	if !sdp.is_empty() {
		video::start_decode(&sdp);
	}
	unsafe { real_run(wid, mode) };
}

/// Walk up the X window tree to the WM-level toplevel (the child of root) that contains
/// `w`. With the in-app container the `--wid` parent is a mid-tree child window — focusing
/// IT would yank X input focus off the GTK toplevel and kill the app's focus-gated combos,
/// so overlay clicks must refocus the real toplevel instead.
unsafe fn toplevel_of(xd: *mut xlib::Display, mut w: u64) -> u64 {
	loop {
		let (mut root, mut parent) = (0u64, 0u64);
		let mut children: *mut u64 = std::ptr::null_mut();
		let mut n: u32 = 0;
		if xlib::XQueryTree(xd, w, &mut root, &mut parent, &mut children, &mut n) == 0 {
			return w;
		}
		if !children.is_null() {
			xlib::XFree(children as *mut c_void);
		}
		if parent == 0 || parent == root {
			return w;
		}
		w = parent;
	}
}

/// A compositing manager owns the `_NET_WM_CM_S<screen>` selection (EWMH) while it runs.
unsafe fn compositor_running(xd: *mut xlib::Display) -> bool {
	let name = format!("_NET_WM_CM_S{}\0", xlib::XDefaultScreen(xd));
	let atom = xlib::XInternAtom(xd, name.as_ptr().cast(), xlib::False);
	atom != 0 && xlib::XGetSelectionOwner(xd, atom) != 0
}

unsafe fn win_size(xd: *mut xlib::Display, win: u64) -> (u32, u32) {
	let mut root = 0u64;
	let (mut x, mut y, mut bw, mut depth) = (0i32, 0i32, 0u32, 0u32);
	let (mut w, mut h) = (0u32, 0u32);
	if xlib::XGetGeometry(
		xd, win, &mut root, &mut x, &mut y, &mut w, &mut h, &mut bw, &mut depth,
	) != 0
	{
		(w.max(1), h.max(1))
	} else {
		(1, 1)
	}
}

/// Non-fatal Xlib error handler. Xlib's DEFAULT handler prints "X Error of failed
/// request" and EXITS the process — which killed the renderer mid-session whenever
/// an async X call hit a stale window id (proven live: `XSetInputFocus` on the
/// embedding toplevel after a fullscreen toggle re-created it → BadWindow → the
/// video froze and the overlay stopped taking clicks; only Ctrl+Shift+Q worked).
/// Every XID we touch (parent, focus_top) is owned by ANOTHER process (the Tauri
/// GTK window) and can die/respawn at any time, so a stale-id race is unavoidable —
/// log and carry on; the per-frame geometry/focus logic self-heals next frame.
unsafe extern "C" fn x_error_ignore(
	_xd: *mut xlib::Display,
	ev: *mut xlib::XErrorEvent,
) -> std::os::raw::c_int {
	let (code, req) = if ev.is_null() {
		(0, 0)
	} else {
		((*ev).error_code, (*ev).request_code)
	};
	eprintln!("pulsar-render: X error ignored (code={code} request={req})");
	0
}

// --- GL context loss (GPU reset, driver update, NVIDIA suspend/resume) ---
// EGL_EXT_create_context_robustness: ask for reset notifications, so a GPU reset is reported
// through glGetGraphicsResetStatus instead of a context that silently draws nothing. Only the
// reset-notification strategy is set: robust BUFFER ACCESS (EGL_CONTEXT_OPENGL_ROBUST_ACCESS_EXT)
// is not needed for detection, adds bounds checks and can move a driver off its fast paths
// (dmabuf / EGLImage zero-copy), so it stays off.
const EGL_CONTEXT_OPENGL_RESET_NOTIFICATION_STRATEGY_EXT: egl::Int = 0x3138;
const EGL_LOSE_CONTEXT_ON_RESET_EXT: egl::Int = 0x31BF;
// EGL_NV_robustness_video_memory_purge: the NVIDIA driver drops video memory on suspend /
// resume and VT switches; with this it reports that as a reset (GL_PURGED_CONTEXT_RESET_NV)
// instead of leaving the textures garbage.
const EGL_GENERATE_RESET_ON_VIDEO_MEMORY_PURGE_NV: egl::Int = 0x334C;
const GL_GUILTY_CONTEXT_RESET: u32 = 0x8253;
const GL_INNOCENT_CONTEXT_RESET: u32 = 0x8254;
const GL_UNKNOWN_CONTEXT_RESET: u32 = 0x8255;
const GL_PURGED_CONTEXT_RESET_NV: u32 = 0x92BB;
type GlGetGraphicsResetStatus = unsafe extern "C" fn() -> u32;

/// The context attribute lists to try, most robust first: lose-on-reset notification
/// (+ the NVIDIA purge report when offered), then the plain ES2 context the renderer always
/// used. A driver that lists the extension but refuses an attribute falls through to the next.
/// Whether the robust lists are tried at all is `robust_wanted`.
fn context_attrib_lists(robustness: bool, nv_purge: bool) -> Vec<Vec<egl::Int>> {
	let mut out = Vec::new();
	if robustness {
		let robust = vec![
			egl::CONTEXT_CLIENT_VERSION,
			2,
			EGL_CONTEXT_OPENGL_RESET_NOTIFICATION_STRATEGY_EXT,
			EGL_LOSE_CONTEXT_ON_RESET_EXT,
		];
		if nv_purge {
			let mut l = robust.clone();
			l.extend([EGL_GENERATE_RESET_ON_VIDEO_MEMORY_PURGE_NV, egl::TRUE as egl::Int]);
			out.push(l);
		}
		out.push(robust);
	}
	out.push(vec![egl::CONTEXT_CLIENT_VERSION, 2]);
	for l in &mut out {
		l.push(egl::NONE);
	}
	out
}

/// Whether to ask for a reset-notification context. `PULSAR_GL_ROBUST=1|0` forces it on/off;
/// by default it is on, except on the Mali blob driver: the Orange Pi 5B (RK3588) client is the
/// one Linux box in daily use and a context-attribute change there is untested on its hardware.
fn robust_wanted(env: Option<&str>, mali: bool) -> bool {
	match env.map(str::trim) {
		Some("0") => false,
		Some("1") => true,
		_ => !mali,
	}
}

/// Whether the EGL implementation is ARM's Mali driver (libmali), from EGL_VENDOR /
/// EGL_VERSION: known before any context exists, so the build path can avoid destroying a
/// Mali context (see `retire_context`). Panfrost (Mesa) is not the blob and returns false.
fn egl_is_mali(vendor: &str, version: &str) -> bool {
	let v = vendor.trim().to_ascii_lowercase();
	let ver = version.to_ascii_lowercase();
	v == "arm"
		|| v.starts_with("arm ")
		|| v.contains("mali")
		|| ["mali", "valhall", "bifrost", "midgard"].iter().any(|k| ver.contains(k))
}

/// The (major, minor) of an OpenGL ES GL_VERSION string ("OpenGL ES 3.2 Mesa 24.0"), or None
/// for a desktop GL / unparsable string.
fn gles_version(s: &str) -> Option<(u32, u32)> {
	let num = s.strip_prefix("OpenGL ES ")?.split_whitespace().next()?;
	let mut it = num.split('.');
	let major = it.next()?.parse().ok()?;
	let minor = it
		.next()
		.and_then(|m| m.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok())
		.unwrap_or(0);
	Some((major, minor))
}

/// Which glGetGraphicsResetStatus entry points may be used, in order. eglGetProcAddress
/// (glvnd) returns a dispatch stub for ANY gl* name, so a name is only trusted when the context
/// really has it: the EXT/KHR names with their extension, the core name only on ES 3.2+.
fn reset_status_names(gl_version: &str, has_ext: bool, has_khr: bool) -> Vec<&'static str> {
	let mut out = Vec::new();
	if has_ext {
		out.push("glGetGraphicsResetStatusEXT");
	}
	if has_khr {
		out.push("glGetGraphicsResetStatusKHR");
	}
	if gles_version(gl_version).is_some_and(|v| v >= (3, 2)) {
		out.push("glGetGraphicsResetStatus");
	}
	out
}

/// What a non-zero glGetGraphicsResetStatus means, for the log.
fn reset_kind(status: u32) -> &'static str {
	match status {
		GL_GUILTY_CONTEXT_RESET => "GPU reset caused by this context",
		GL_INNOCENT_CONTEXT_RESET => "GPU reset (another process)",
		GL_UNKNOWN_CONTEXT_RESET => "GPU reset (cause unknown)",
		GL_PURGED_CONTEXT_RESET_NV => "video memory purged (suspend/resume or VT switch)",
		_ => "GPU reset",
	}
}

/// Whether an eglSwapBuffers failure means the context / surface is gone (rebuild) rather than
/// a one-off.
fn swap_error_is_loss(e: egl::Error) -> bool {
	matches!(
		e,
		egl::Error::ContextLost | egl::Error::BadContext | egl::Error::BadSurface | egl::Error::BadNativeWindow
	)
}

/// Everything that lives on the renderer's GL context. Built once at start and again after a
/// context loss (`real_run`), on the same X window; the overlay state lives outside it.
struct GlStack {
	context: egl::Context,
	surface: egl::Surface,
	gl: Arc<glow::Context>,
	painter: egui_glow::Painter,
	presenter: video::Presenter,
	/// A fresh egui context per GL context: egui re-sends a texture (the font atlas, the cursor)
	/// only to a context that never had it, and the old painter's textures died with the old GL.
	egui_ctx: egui::Context,
	/// glGetGraphicsResetStatus, when the context was made with reset notification.
	reset_status: Option<GlGetGraphicsResetStatus>,
	/// The driver is Mali (EGL vendor or GL_RENDERER): its context is never destroyed, see
	/// `retire_context`.
	mali: bool,
}

/// Create the GL context (robust when wanted and offered), make it current on the window
/// surface in `surface` — the one of the previous context when there is one (it outlives a
/// context loss on every driver we know; a second window surface on the same X window would be
/// refused with EGL_BAD_ALLOC), else a new one — and build the painter + presenter on it.
/// `surface` is the caller's slot: it is set to None as soon as the old surface is destroyed
/// and to the new one once created, so a failed attempt never leaves a dangling handle behind.
/// `mali` (from `egl_is_mali`) keeps the error paths from destroying a Mali context.
#[allow(clippy::too_many_arguments)]
unsafe fn build_gl(
	egl: &egl::Instance<egl::Static>,
	display: egl::Display,
	config: egl::Config,
	win: u64,
	surface: &mut Option<egl::Surface>,
	mali: bool,
	vsync: i32,
	ppp: f32,
) -> Result<GlStack, String> {
	let exts = egl
		.query_string(Some(display), egl::EXTENSIONS)
		.map(|s| s.to_string_lossy().into_owned())
		.unwrap_or_default();
	let has = |e: &str| exts.split_whitespace().any(|x| x == e);
	let robust_allowed = robust_wanted(std::env::var("PULSAR_GL_ROBUST").ok().as_deref(), mali);
	// Drop a context made by a failed attempt, but never a Mali one (see `retire_context`).
	let drop_context = |c: egl::Context, mali: bool| {
		let _ = egl.make_current(display, None, None, None);
		if !mali {
			let _ = egl.destroy_context(display, c);
		}
	};
	egl.bind_api(egl::OPENGL_ES_API).ok();
	let mut context = None;
	let mut robust = false;
	let mut last_err = None;
	for attribs in context_attrib_lists(robust_allowed && has("EGL_EXT_create_context_robustness"), has("EGL_NV_robustness_video_memory_purge")) {
		match egl.create_context(display, config, None, &attribs) {
			Ok(c) => {
				robust = attribs.contains(&EGL_LOSE_CONTEXT_ON_RESET_EXT);
				context = Some(c);
				break;
			}
			Err(e) => last_err = Some(e),
		}
	}
	let Some(context) = context else {
		return Err(format!("eglCreateContext: {last_err:?}"));
	};
	// Reuse the old surface when it still binds; else replace it.
	let reused = match *surface {
		Some(s) if egl.make_current(display, Some(s), Some(s), Some(context)).is_ok() => Some(s),
		_ => None,
	};
	let surf = match reused {
		Some(s) => s,
		None => {
			// The slot is cleared BEFORE the destroy: a later failure must not leave the dead
			// handle behind for the next attempt.
			if let Some(s) = surface.take() {
				let _ = egl.destroy_surface(display, s);
			}
			let s = match egl.create_window_surface(display, config, win as egl::NativeWindowType, None) {
				Ok(s) => s,
				Err(e) => {
					drop_context(context, mali);
					return Err(format!("eglCreateWindowSurface: {e}"));
				}
			};
			if let Err(e) = egl.make_current(display, Some(s), Some(s), Some(context)) {
				drop_context(context, mali);
				// Keep no half-made surface: the next attempt creates it again.
				let _ = egl.destroy_surface(display, s);
				return Err(format!("eglMakeCurrent: {e}"));
			}
			*surface = Some(s);
			s
		}
	};
	egl.swap_interval(display, vsync).ok();
	let get_proc = |s: &str| -> *const c_void {
		match egl.get_proc_address(s) {
			Some(p) => p as *const c_void,
			None => std::ptr::null(),
		}
	};
	let gl = Arc::new(glow::Context::from_loader_function(|s| get_proc(s)));
	use glow::HasContext;
	let renderer = gl.get_parameter_string(glow::RENDERER);
	let mali = mali || renderer.contains("Mali");
	let reset_status = if robust {
		let gl_exts = gl.supported_extensions();
		let gl_version = gl.get_parameter_string(glow::VERSION);
		reset_status_names(
			&gl_version,
			gl_exts.contains("GL_EXT_robustness"),
			gl_exts.contains("GL_KHR_robustness"),
		)
		.into_iter()
		.map(get_proc)
		.find(|p| !p.is_null())
		.map(|p| std::mem::transmute::<*const c_void, GlGetGraphicsResetStatus>(p))
	} else {
		None
	};
	eprintln!(
		"pulsar-render: GL context on {renderer:?} (reset notification {})",
		if reset_status.is_some() { "on" } else { "off" }
	);
	let painter = match egui_glow::Painter::new(gl.clone(), "", None, false) {
		Ok(p) => p,
		Err(e) => {
			drop_context(context, mali);
			return Err(format!("egui painter: {e}"));
		}
	};
	let presenter = video::Presenter::new(&gl, display.as_ptr(), &get_proc);
	let egui_ctx = egui::Context::default();
	overlay::apply_theme(&egui_ctx);
	egui_ctx.set_pixels_per_point(ppp);
	Ok(GlStack { context, surface: surf, gl, painter, presenter, egui_ctx, reset_status, mali })
}

/// The GL context was lost: free what can be freed while it is still current, then let it go.
/// The surface is kept for the rebuild (`build_gl`). A Mali context is left alive (leaked):
/// destroying this process's context corrupted WebKit's shared Mali GL on the RK3588 (see
/// `IDLE`), and one dead context per GPU reset is a small price.
unsafe fn retire_context(egl: &egl::Instance<egl::Static>, display: egl::Display, g: &mut GlStack) {
	g.presenter.destroy_gl(&g.gl);
	g.painter.destroy();
	let _ = egl.make_current(display, None, None, None);
	if !g.mali {
		let _ = egl.destroy_context(display, g.context);
	}
}

/// Whether X window `w` still exists (XGetWindowAttributes fails with BadWindow, which
/// `x_error_ignore` swallows, once it is destroyed).
unsafe fn window_alive(xd: *mut xlib::Display, w: u64) -> bool {
	let mut a: xlib::XWindowAttributes = std::mem::zeroed();
	xlib::XGetWindowAttributes(xd, w, &mut a) != 0
}

unsafe fn real_run(wid: u64, mode: Mode) {
	let xd = xlib::XOpenDisplay(std::ptr::null());
	if xd.is_null() {
		eprintln!("pulsar-render: XOpenDisplay failed");
		return;
	}
	// Survive stale-XID races instead of dying with Xlib's exit-on-error default.
	xlib::XSetErrorHandler(Some(x_error_ignore));
	// No `--wid` = STANDALONE: the X11 embed into the app window failed (e.g. the client
	// runs native Wayland, so the Tauri toplevel has no XID). Then this is its own normal,
	// WM-managed window — WINDOWED by default (the user maximizes/fullscreens it themself),
	// NOT a root-sized surface covering the whole desktop. It also reports its focus and
	// video clicks on stdout (`ov focus 0|1` / `ov engage`) so the app's evdev capture can
	// gate on them (focusing this toplevel unfocuses the Tauri window).
	let standalone = wid == 0;
	let parent = if wid != 0 {
		wid
	} else {
		xlib::XDefaultRootWindow(xd)
	};
	// Embedded: the GTK toplevel that ultimately owns us (see toplevel_of) — the refocus
	// target for overlay clicks. The container parent itself must NOT take input focus.
	let (mut w, mut h) = if standalone {
		(1280u32, 720u32)
	} else {
		win_size(xd, parent)
	};

	let egl = egl::Instance::new(egl::Static);
	let display = egl
		.get_display(xd as egl::NativeDisplayType)
		.expect("egl display");
	egl.initialize(display).expect("egl init");

	let attribs = [
		egl::SURFACE_TYPE,
		egl::WINDOW_BIT,
		egl::RENDERABLE_TYPE,
		egl::OPENGL_ES2_BIT,
		egl::RED_SIZE,
		8,
		egl::GREEN_SIZE,
		8,
		egl::BLUE_SIZE,
		8,
		egl::NONE,
	];
	let config = egl
		.choose_first_config(display, &attribs)
		.expect("choose")
		.expect("no config");

	// Child window uses the EGL config's native (opaque) visual — like the vidsink. Opaque is
	// correct here: video + egui share THIS framebuffer, there's no sibling to composite against.
	let vid = egl
		.get_config_attrib(display, config, egl::NATIVE_VISUAL_ID)
		.unwrap_or(0) as u64;
	let mut tmpl: xlib::XVisualInfo = std::mem::zeroed();
	tmpl.visualid = vid;
	let mut nret = 0i32;
	let vinfo = xlib::XGetVisualInfo(xd, xlib::VisualIDMask, &mut tmpl, &mut nret);
	let (visual, depth) = if !vinfo.is_null() && nret > 0 {
		((*vinfo).visual, (*vinfo).depth)
	} else {
		let s = xlib::XDefaultScreen(xd);
		(xlib::XDefaultVisual(xd, s), xlib::XDefaultDepth(xd, s))
	};
	let cmap = xlib::XCreateColormap(xd, parent, visual, xlib::AllocNone);
	if !vinfo.is_null() {
		xlib::XFree(vinfo as *mut c_void);
	}

	let mut swa: xlib::XSetWindowAttributes = std::mem::zeroed();
	swa.colormap = cmap;
	swa.background_pixel = 0;
	swa.border_pixel = 0;
	// EMBEDDED: start with NO pointer events (overlay closed) — a click on the video then
	// propagates to GTK → Pulsar refocuses → the evdev grab re-engages. Pointer events are
	// added when the overlay opens (egui needs them) and removed again on close.
	// STANDALONE: there is no parent to propagate to, so always select buttons (clicks =
	// engage) + focus changes (reported to the app, which can't see this window's focus).
	let base_mask = xlib::ExposureMask
		| xlib::StructureNotifyMask
		| if standalone {
			xlib::FocusChangeMask | xlib::ButtonPressMask | xlib::ButtonReleaseMask
		} else {
			0
		};
	swa.event_mask = base_mask;
	let valuemask = xlib::CWColormap | xlib::CWEventMask | xlib::CWBackPixel | xlib::CWBorderPixel;
	let win = xlib::XCreateWindow(
		xd,
		parent,
		0,
		0,
		w,
		h,
		0,
		depth,
		xlib::InputOutput as u32,
		visual,
		valuemask,
		&mut swa,
	);
	// Standalone: behave like a regular application window — title + close-button support
	// (WM_DELETE_WINDOW → clean stop instead of an X connection kill).
	let mut wm_delete: xlib::Atom = 0;
	if standalone {
		let title = std::ffi::CString::new("Pulsar").unwrap();
		xlib::XStoreName(xd, win, title.as_ptr());
		// WM_CLASS: without it taskbars fall back to the process name
		// ("pulsar-render"); match the app's class so the window groups as Pulsar.
		let mut class = xlib::XClassHint {
			res_name: b"pulsar\0".as_ptr() as *mut _,
			res_class: b"Pulsar\0".as_ptr() as *mut _,
		};
		xlib::XSetClassHint(xd, win, &mut class);
		wm_delete = xlib::XInternAtom(xd, b"WM_DELETE_WINDOW\0".as_ptr() as *const _, xlib::False);
		if wm_delete != 0 {
			xlib::XSetWMProtocols(xd, win, &mut wm_delete, 1);
		}
	}
	// Embedded (--wid): do NOT map yet. The window stays UNMAPPED — revealing the
	// WebKitGTK webview + its "waiting for the host" loader underneath — until the FIRST
	// decoded frame (mapped on first `have_video` in the draw loop below). So a host that
	// hasn't started sharing yet (choosing a screen / granting the Wayland/macOS/Android
	// screen-share permission) shows the waiting UI, not a black window. Standalone has no
	// webview underneath, so it maps immediately.
	if standalone {
		xlib::XMapWindow(xd, win);
	}

	// Invisible cursor for the video window. While the overlay is CLOSED (gameplay) the local
	// pointer must not show over the video (input is forwarded to the host); while OPEN we restore
	// the default arrow so the user can click the egui overlay. STANDALONE keeps the normal
	// cursor: capture is click-to-engage there, and while disengaged the user is just hovering
	// a regular window — a vanishing pointer would read as broken.
	let mut blank: xlib::XColor = std::mem::zeroed();
	let zero = [0u8];
	// `.cast()`: c_char is u8 on aarch64 but i8 on x86_64 — keep both building.
	let pix = xlib::XCreateBitmapFromData(xd, win, zero.as_ptr().cast(), 1, 1);
	let invisible = xlib::XCreatePixmapCursor(xd, pix, pix, &mut blank, &mut blank, 0, 0);
	xlib::XFreePixmap(xd, pix);
	// The cursor starts VISIBLE: it only hides while input is ENGAGED (forwarded to the
	// host) with the overlay closed — see the per-frame cursor sync in the loop.
	xlib::XSync(xd, xlib::False);

	// VSync. Under a compositing manager (GNOME/mutter on X11) the COMPOSITOR is what syncs
	// to vblank: it copies our buffer into its scene and presents that on vblank, so our
	// frames never tear. Waiting for vblank ourselves as well (interval 1) only makes every
	// eglSwapBuffers block on the X Present completion event relayed through the compositor —
	// and on the Orange Pi 5B under mutter that event was occasionally never delivered: the
	// render thread sat in xcb_wait_for_special_event forever and the picture froze while
	// decode and audio carried on (gdb, 2026-11-09). It also beat against the compositor's
	// redraw (periodic judder). So: interval 0 with a compositor, 1 without one (bare X, e.g.
	// the Orange Pi image's openbox: there our swap IS the presentation and would tear).
	// PULSAR_VSYNC=0|1 overrides. (Applied by build_gl to every context it makes current.)
	let compositor = compositor_running(xd);
	let vsync: i32 = std::env::var("PULSAR_VSYNC")
		.ok()
		.and_then(|s| s.parse().ok())
		.unwrap_or(if compositor { 0 } else { 1 });
	eprintln!("pulsar-render: compositor={compositor} → swap interval {vsync}");

	let get_proc = |s: &str| -> *const c_void {
		match egl.get_proc_address(s) {
			Some(p) => p as *const c_void,
			None => std::ptr::null(),
		}
	};

	// 1.25 at 100 % scaling (same look as Windows at 96 DPI), times the app window's display
	// scale (`PULSAR_UI_SCALE`, from Tauri's scale factor): a fixed 1.25 left the overlay at
	// half the app UI's size on a 2x HiDPI screen.
	let ui_scale = std::env::var("PULSAR_UI_SCALE")
		.ok()
		.and_then(|v| v.parse::<f32>().ok())
		.filter(|s| s.is_finite() && *s > 0.0)
		.unwrap_or(1.0)
		.clamp(0.5, 4.0);
	let mut ppp = 1.25_f32 * ui_scale;
	// The last live `uiscale` applied (see the loop); 0 = only the spawn-time scale so far.
	let mut ui_scale_seen = 0u32;
	// The GL context + everything on it (rebuilt in place after a context loss, see the top of
	// the loop).
	// Known before the first context: Mali contexts are never destroyed (`retire_context`).
	let egl_str = |name| {
		egl.query_string(Some(display), name)
			.map(|s| s.to_string_lossy().into_owned())
			.unwrap_or_default()
	};
	let mali = egl_is_mali(&egl_str(egl::VENDOR), &egl_str(egl::VERSION));
	// The window surface, owned outside the GL stack so a failed rebuild that destroyed it
	// leaves None here, never a dangling handle (see `build_gl`).
	let mut surface: Option<egl::Surface> = None;
	let mut g = match build_gl(&egl, display, config, win, &mut surface, mali, vsync, ppp) {
		Ok(g) => g,
		Err(e) => panic!("pulsar-render: GL setup failed: {e}"),
	};
	// The Pulsar menu's own window while a picture-in-picture session has it open.
	let mut pip_menu_win: Option<PipMenuWin> = None;

	let dpy_ptr = display.as_ptr();
	// KMS-LEASE: fullscreen DRM-lease presenter (kms_lease.rs). While it holds a lease, video
	// goes straight to a KMS plane and the egui chrome to another; otherwise the EGL/X path runs.
	let mut kms = crate::kms_lease::Ctl::new();

	let mut state = OverlayState {
		mode,
		open: false,
		id: "—".into(),
		conn_label: "P2P".into(),
		..Default::default()
	};

	let mut pointer = egui::pos2(0.0, 0.0);
	// Cursor side-channel egui texture: (re)uploaded from CURSOR_IMG when the generation moves.
	let mut cursor_tex: Option<egui::TextureHandle> = None;
	let mut cursor_tex_gen = 0u64;
	let mut cursor_hot = (0.0f32, 0.0f32);
	let mut cursor_dims = (0.0f32, 0.0f32);
	let mut geom_tick = 0u32;
	let mut last_stat = std::time::Instant::now();
	let mut prev_open = false;
	let mut prev_idle = false;
	// Whether the video window is currently mapped. Embedded starts HIDDEN (webview loader
	// shows) until the first frame; standalone is mapped from the start.
	let mut win_visible = standalone;
	let mut cursor_hidden = false;
	// KMS-LEASE: an embedded `ov engage` was sent while leased (see the button handling).
	let mut sent_engage = false;
	// KMS-LEASE debug (PULSAR_KMS_DEBUG=1): treat input as disengaged regardless of the app.
	let mut dbg_disengaged = false;
	// Overlay UI state (page, chat composer, local file pane) — page resets to the
	// hub each time the overlay opens; the rest persists across opens.
	let mut ov_ui = overlay::UiState::default();

	let mut frame_seen: u64 = 0;
	// GL context loss (see the top of the loop): why it was lost (set by a swap failure, read
	// at the next pass), whether there is no context right now, when the last rebuild was
	// tried and how many failed.
	let mut loss: Option<String> = None;
	let mut gl_lost = false;
	let mut rebuild_at: Option<std::time::Instant> = None;
	let mut rebuild_fails: u32 = 0;
	use crate::stream::recovery::{held_suffix, rebuild_fail_logged, RateLog, REBUILD_EVERY};
	// Test hook `PULSAR_TEST_DEVICE_LOSS=<after_s>,<failed_attempts>` (the Windows renderer's
	// knob): once, `<after_s>` s in, the context is dropped as if the GPU was reset, and the
	// first `<failed_attempts>` rebuilds fail like they do while the GPU is still resetting.
	let mut test_loss: Option<(std::time::Instant, u32)> = std::env::var("PULSAR_TEST_DEVICE_LOSS")
		.ok()
		.and_then(|v| crate::stream::recovery::parse_device_loss_test(&v))
		.map(|(after, fails)| (std::time::Instant::now() + after, fails));
	let mut test_fails_left: u32 = 0;
	// Per-frame failure lines, rate-limited (a stalling or failing present repeats every frame).
	let mut swap_stall_log = RateLog::new(std::time::Duration::from_secs(5));
	let mut swap_err_log = RateLog::new(std::time::Duration::from_secs(5));
	while !STOP.load(Ordering::SeqCst) {
		// GL context loss — a GPU reset (amdgpu/i915 hang recovery, a driver update), NVIDIA's
		// video-memory purge on suspend/resume or a VT switch: every draw on the old context
		// fails or draws nothing, and the picture froze for good (the Linux twin of the Windows
		// renderer's lost D3D device, 2026-11-14). Detected by the robust context's reset status
		// (cheap, once per pass), by a swap that reports the context or surface gone, or by the
		// test hook. The whole GL side is rebuilt IN PLACE on the same X window (the app does
		// not respawn the renderer); the overlay state lives outside it and survives.
		if !gl_lost {
			if test_loss.is_some_and(|(at, _)| std::time::Instant::now() >= at) {
				test_fails_left = test_loss.take().map_or(0, |(_, fails)| fails);
				loss = Some("simulated (PULSAR_TEST_DEVICE_LOSS)".into());
			}
			if loss.is_none() {
				if let Some(f) = g.reset_status {
					let st = f();
					if st != 0 {
						loss = Some(format!("{} (0x{st:04X})", reset_kind(st)));
					}
				}
			}
			if let Some(why) = loss.take() {
				eprintln!("pulsar-render: GL context lost: {why} — rebuilding renderer");
				kms.release(&g.gl, "GL context lost"); // KMS-LEASE (its GL objects die with the context)
				retire_context(&egl, display, &mut g);
				gl_lost = true;
				rebuild_at = None;
				rebuild_fails = 0;
				std::thread::sleep(std::time::Duration::from_millis(200)); // let the driver settle
			}
		}
		// The rebuild, tried every REBUILD_EVERY until it works (a reset can take seconds; a
		// suspended GPU refuses until resume). The Windows renderer's first version tried
		// once and stayed dead after one failure — never again.
		if gl_lost && rebuild_at.is_none_or(|t| t.elapsed() >= REBUILD_EVERY) {
			rebuild_at = Some(std::time::Instant::now());
			let built = if test_fails_left > 0 {
				test_fails_left -= 1;
				Err("simulated failure (PULSAR_TEST_DEVICE_LOSS)".to_string())
			} else {
				build_gl(&egl, display, config, win, &mut surface, mali, vsync, ppp)
			};
			match built {
				Ok(fresh) => {
					if rebuild_fails > 0 {
						eprintln!("pulsar-render: renderer rebuilt after {rebuild_fails} failed attempt(s)");
					} else {
						eprintln!("pulsar-render: renderer rebuilt");
					}
					g = fresh;
					gl_lost = false;
					rebuild_fails = 0;
					// The new egui context has none of the old textures: upload the host cursor
					// again on this pass.
					cursor_tex = None;
					cursor_tex_gen = CURSOR_IMG_GEN.load(Ordering::SeqCst).wrapping_add(1);
					// Everything decoded meanwhile was dropped, and a CUDA decoder may have died
					// with the GPU: restart the picture from a keyframe.
					crate::stream::rtp::NEED_IDR.store(true, Ordering::Relaxed);
					// The GPU reset may have taken the hardware decoder's
					// device with it: reopen it on a fresh one (the test hook exercises this too).
					video::request_decoder_reset();
				}
				Err(e) => {
					rebuild_fails += 1;
					if !window_alive(xd, win) || (!standalone && !window_alive(xd, parent)) {
						// The window (or the app window it lives in) is gone: there is nothing
						// to rebuild on, so stop instead of retrying forever.
						eprintln!("pulsar-render: renderer rebuild failed: {e} — video window gone, stopping");
						STOP.store(true, Ordering::SeqCst);
						video::signal_stop();
						continue;
					}
					if rebuild_fail_logged(rebuild_fails) {
						eprintln!("pulsar-render: renderer rebuild failed: {e} — retrying (attempt {rebuild_fails})");
					}
				}
			}
		}
		if gl_lost {
			// No context for now. Keep the X side alive meanwhile — answer the connection (an
			// unread queue only grows), follow the parent's size, honour the WM close button —
			// and drop the decoded frames (nothing can show them; the first one after the
			// rebuild must be fresh). X has no shared input queue, so unlike the Windows child
			// window this one cannot hang the app's UI; it must still not stop answering.
			while xlib::XPending(xd) > 0 {
				let mut ev: xlib::XEvent = std::mem::zeroed();
				xlib::XNextEvent(xd, &mut ev);
				match ev.get_type() {
					xlib::ConfigureNotify if standalone => {
						let c = ev.configure;
						(w, h) = (c.width.max(1) as u32, c.height.max(1) as u32);
					}
					xlib::ClientMessage
						if standalone
							&& wm_delete != 0 && ev.client_message.data.get_long(0) as xlib::Atom == wm_delete =>
					{
						STOP.store(true, Ordering::SeqCst);
						video::signal_stop();
					}
					_ => {}
				}
			}
			if !standalone {
				let (nw, nh) = win_size(xd, parent);
				if (nw, nh) != (w, h) {
					(w, h) = (nw, nh);
					xlib::XResizeWindow(xd, win, w, h);
				}
			}
			// A session that ends meanwhile must still reveal the app UI underneath: unmap on
			// IDLE like the normal path does (RESET_VIEW stays latched for after the rebuild).
			let idle = IDLE.load(Ordering::SeqCst);
			if idle != prev_idle {
				if idle {
					xlib::XUnmapWindow(xd, win);
					win_visible = false;
				}
				xlib::XSync(xd, xlib::False);
				prev_idle = idle;
			}
			video::drop_frames();
			std::thread::sleep(std::time::Duration::from_millis(40));
			continue;
		}
		// Idle (post-disconnect): unmap the video window so the WebKitGTK webview underneath is
		// revealed + interactive, but keep this process + its EGL context resident (exiting would
		// destroy the GL context and corrupt WebKit's shared Mali GL → the webview wedges with no
		// way back short of a reboot). Drain X events + sleep a frame; never draw/swap while idle.
		let idle = IDLE.load(Ordering::SeqCst);
		if idle != prev_idle {
			if idle {
				kms.release(&g.gl, "session idle"); // KMS-LEASE
				xlib::XUnmapWindow(xd, win);
				win_visible = false; // re-hide until the NEXT stream's first frame
			}
			// Un-idle (reconnect): do NOT map here — stay hidden (the webview "waiting for
			// the host" loader shows) until the first frame of the new stream is drawn.
			xlib::XSync(xd, xlib::False);
			prev_idle = idle;
		}
		kms.refit_tick(); // KMS-LEASE: re-fit the toplevel after a release
		if idle {
			while xlib::XPending(xd) > 0 {
				let mut ev: xlib::XEvent = std::mem::zeroed();
				xlib::XNextEvent(xd, &mut ev);
			}
			std::thread::sleep(std::time::Duration::from_millis(16));
			continue;
		}
		// A live `uiscale` from the app: re-scale the overlay (same 1.25 base as at spawn).
		let live = UI_SCALE_LIVE.load(Ordering::SeqCst);
		if live != 0 && live != ui_scale_seen {
			ui_scale_seen = live;
			let next = 1.25_f32 * f32::from_bits(live);
			if (next - ppp).abs() > 0.001 {
				eprintln!("pulsar-render: ui scale {} → {}", ppp / 1.25, next / 1.25);
				ppp = next;
				// The GL stack's context; a later rebuild (`build_gl`) starts at this `ppp` too.
				g.egui_ctx.set_pixels_per_point(ppp);
			}
		}
		let open = OPEN.load(Ordering::SeqCst);
		state.open = open;
		// Reflect the live pacing state (set by the egui toggle OR a `pace 0|1` from the
		// frontend) so the overlay's segmented control highlights the real value.
		state.pace = video::pace_on();
		// Sync host caps + active selections (stdin `caps` line) and the ACTUAL decoder
		// (read-only) into the overlay state.
		if let Some((codecs, encoders, codec, encoder)) = CAPS.lock().unwrap().take() {
			state.host_codecs = codecs;
			state.host_encoders = encoders;
			if !codec.is_empty() {
				state.codec = codec;
			}
			if !encoder.is_empty() {
				state.encoder = encoder;
			}
		}
		// Host monitor list (persists; cloned each frame so the Display picker stays populated).
		state.displays = DISPLAYS.lock().unwrap().clone();
		// Stream-selection respawn seeds (C14): apply once when the app seeds a fresh
		// renderer; cleared after the first apply so the overlay can update them live.
		if let Some(v) = RES_SEED.lock().unwrap().take() {
			state.res = v;
		}
		if let Some(v) = FPS_SEL_SEED.lock().unwrap().take() {
			state.fps_sel = v;
		}
		if let Some(v) = BITRATE_SEED.lock().unwrap().take() {
			state.bitrate = v;
		}
		if let Some(v) = QUALITY_SEED.lock().unwrap().take() {
			state.quality = v;
		}
		{
			let idx = DISPLAY_IDX_SEED.load(Ordering::SeqCst);
			if idx != u32::MAX {
				state.display_idx = idx;
				DISPLAY_IDX_SEED.store(u32::MAX, Ordering::SeqCst);
			}
		}
		{
			let dec = video::DEC_LABEL.lock().unwrap();
			if !dec.is_empty() && state.decoder != *dec {
				state.decoder = dec.clone();
			}
		}
		{
			let he = HOST_ENC.lock().unwrap();
			if state.host_active != *he {
				state.host_active = he.clone();
			}
		}
		// Live mode switch: `mode game|remote` on stdin flips MODE_REMOTE; we mirror it
		// into state.mode each frame so the overlay menu boxes + look update immediately.
		state.mode = if MODE_REMOTE.load(Ordering::SeqCst) {
			Mode::Remote
		} else {
			Mode::Game
		};
		state.stats_hud = STATS_HUD.load(Ordering::SeqCst);
		state.cur_label = CUR_LABEL.load(Ordering::SeqCst);
		state.watch = WATCH.load(Ordering::SeqCst);
		state.overlay_btn = OVERLAY_BTN.load(Ordering::SeqCst);
		state.btn_pos = *OVBTN_POS.lock().unwrap();
		state.fit = video::fit_label().to_string();
		state.audio_tx = AUDIO_TX.load(Ordering::SeqCst);
		state.audio_mute = AUDIO_MUTE.load(Ordering::SeqCst);
		state.mic_on = MIC_ON.load(Ordering::SeqCst);
		state.chat = CHAT_LOG.lock().unwrap().clone();
		// Reading the chat clears the unread badge; new arrivals while the Chat view
		// is on screen count as read immediately.
		let in_chat = open && ov_ui.view == overlay::View::Chat;
		let seen = if in_chat { CHAT_UNREAD.swap(0, Ordering::SeqCst) } else { 0 };
		if in_chat {
			CHAT_TOASTS.lock().unwrap().clear();
		}
		overlay::mark_new_chat(&mut ov_ui, in_chat, state.chat.len(), seen);
		state.chat_unread = CHAT_UNREAD.load(Ordering::SeqCst);
		state.chat_toasts = {
			let mut t = CHAT_TOASTS.lock().unwrap();
			t.retain(|(_, at)| at.elapsed().as_secs_f32() < overlay::BUBBLE_SECS);
			t.iter().map(|(m, at)| (m.clone(), at.elapsed().as_secs_f32())).collect()
		};
		{
			let (p, rows) = &*FS_REMOTE.lock().unwrap();
			state.fs_remote_path = p.clone();
			state.fs_remote = rows.clone();
		}
		state.chat_enter = ENTER_IN.swap(false, Ordering::SeqCst);
		// Connected controllers (game mode only — sent by play.rs gilrs reader via `ctrls` line).
		// The per-pad vibration level rides in each entry's 6th field.
		state.controllers = CONTROLLERS.lock().unwrap().clone();
		state.controllers_locked = CONTROLLERS_LOCKED.lock().unwrap().iter().cloned().collect();
		{
			let cl = CONN_LABEL.lock().unwrap();
			if !cl.is_empty() && state.conn_label != *cl {
				state.conn_label = cl.clone();
			}
		}
		if open != prev_open {
			// Drop keystrokes relayed across the edge (e.g. racing the close combo) so
			// they can't replay into the chat composer on the next open — the win
			// backend clears its EGUI_EVENTS the same way.
			KEY_IN.lock().unwrap().clear();
			ENTER_IN.store(false, Ordering::SeqCst);
			if open {
				// Fresh open always lands on the hub, not a stale section; the Files
				// view re-requests the remote listing once per visit.
				ov_ui.view = overlay::View::Root;
				ov_ui.remote_requested = false;
				// Select pointer events so egui gets clicks/motion while the overlay is
				// open. KEYBOARD stays with the GTK toplevel (focusing this child would
				// kill the focus-gated combos): the webview captures keydowns while the
				// overlay is open and relays them over stdin (`kin …`) for the Chat
				// composer — see Session.svelte.
				xlib::XSelectInput(
					xd,
					win,
					base_mask
						| xlib::ButtonPressMask
						| xlib::ButtonReleaseMask
						| xlib::PointerMotionMask,
				);
			} else {
				// Closing leaves the user DISENGAGED (the app released the grab when the
				// overlay opened) — prompt the click-to-control step.
				arm_hint("click");
				// Stream-restarting choices made in the menu apply now that it's closed.
				for c in overlay::take_deferred(&mut ov_ui) {
					emit_cmd(&mut state, c);
				}
				// Overlay CLOSED: back to the base mask. Embedded: no pointer events, so a click
				// on the video PROPAGATES to the GTK window → Pulsar refocuses → the evdev grab
				// re-engages (click-to-capture) — otherwise this opaque child window ate the
				// click and the user, once unfocused, could never click back into the session.
				// Standalone: buttons/focus stay selected (clicks engage via `ov engage`).
				xlib::XSelectInput(xd, win, base_mask);
			}
			prev_open = open;
		}
		// Cursor visibility tracks ENGAGE state, not the overlay: hidden only while input
		// is captured + forwarded (no local cursor over the video) — after a release
		// (Ctrl+Alt+Z / 3×RightCtrl) the user has their mouse back and must SEE it.
		// KMS-LEASE debug hooks (PULSAR_KMS_DEBUG=1): toggle engaged / end the session.
		if crate::kms_lease::DBG_ENGAGE.swap(false, Ordering::SeqCst) {
			// Sticky: a kiosk app re-asserts `engaged 1` within a fraction of a second.
			dbg_disengaged = !dbg_disengaged;
			eprintln!("pulsar-render: debug: forced disengaged={dbg_disengaged}");
		}
		if crate::kms_lease::DBG_RELEASE.swap(false, Ordering::SeqCst) {
			kms.debug_release(&g.gl);
		}
		if crate::kms_lease::DBG_END.swap(false, Ordering::SeqCst) {
			println!("ov end");
			let _ = std::io::stdout().flush();
		}
		// While the person at the host is on their own mouse both pointers must show (issue #7).
		let host_busy = crate::overlay::host_ptr_active(if MODE_REMOTE.load(Ordering::SeqCst) {
			crate::overlay::Mode::Remote
		} else {
			crate::overlay::Mode::Game
		});
		let local_cur = LOCAL_CURSOR_R.load(Ordering::SeqCst)
			&& MODE_REMOTE.load(Ordering::SeqCst)
			&& !PTR_LOCK_R.load(Ordering::SeqCst);
		let want_hidden = !standalone
			&& !open
			&& ENGAGED_R.load(Ordering::SeqCst)
			&& !dbg_disengaged
			&& !host_busy
			&& !local_cur;
		if want_hidden != cursor_hidden {
			if want_hidden {
				xlib::XDefineCursor(xd, win, invisible);
			} else {
				xlib::XUndefineCursor(xd, win);
			}
			cursor_hidden = want_hidden;
		}

		// EMBEDDED: track the parent size EVERY frame (XGetGeometry is ~µs) so the video follows
		// a fullscreen toggle INSTANTLY — the old 30-frame poll left the child the windowed size
		// for ~0.3 s after going fullscreen (visible glitch / wrong-size video). Moonlight-style:
		// the renderer fills whatever the app window currently is, with no lag.
		// STANDALONE: the WM resizes this window directly; size updates arrive as
		// ConfigureNotify events in the loop below (the "parent" is the root window — following
		// it would snap back to a desktop-sized surface).
		let _ = geom_tick;
		if !standalone {
			let (nw, nh) = win_size(xd, parent);
			if nw != w || nh != h {
				w = nw;
				h = nh;
				xlib::XResizeWindow(xd, win, w, h);
			}
		}
		geom_tick = geom_tick.wrapping_add(1);

		// X events → egui input.
		let mut events: Vec<egui::Event> = Vec::new();
		// Button edges of this batch: (X button, pressed, position in egui points).
		let mut btns: Vec<(u32, bool, egui::Pos2)> = Vec::new();
		// Pointer input of the PiP menu window (its own coordinates).
		let mut menu_events: Vec<egui::Event> = Vec::new();
		while xlib::XPending(xd) > 0 {
			let mut ev: xlib::XEvent = std::mem::zeroed();
			xlib::XNextEvent(xd, &mut ev);
			if pip_menu_win.as_ref().is_some_and(|m| m.win == ev.any.window) {
				match ev.get_type() {
					xlib::MotionNotify => {
						let m = ev.motion;
						menu_events.push(egui::Event::PointerMoved(egui::pos2(m.x as f32 / ppp, m.y as f32 / ppp)));
					}
					xlib::ButtonPress | xlib::ButtonRelease => {
						let b = ev.button;
						let pos = egui::pos2(b.x as f32 / ppp, b.y as f32 / ppp);
						let pressed = ev.get_type() == xlib::ButtonPress;
						match b.button {
							1 | 3 => menu_events.push(egui::Event::PointerButton {
								pos,
								button: if b.button == 1 { egui::PointerButton::Primary } else { egui::PointerButton::Secondary },
								pressed,
								modifiers: Default::default(),
							}),
							4 | 5 if pressed => menu_events.push(egui::Event::MouseWheel {
								unit: egui::MouseWheelUnit::Line,
								delta: egui::vec2(0.0, if b.button == 4 { 1.0 } else { -1.0 }),
								phase: egui::TouchPhase::Move,
								source: egui::MouseWheelSource::Wheel,
								modifiers: Default::default(),
							}),
							_ => {}
						}
					}
					_ => {}
				}
				continue;
			}
			match ev.get_type() {
				// KMS-LEASE: XI2 raw input drives the renderer-owned pointer while leased (X's
				// pointer coordinates no longer match the screen). Buttons 1-3 come from here,
				// the wheel from the core events of our pointer grab (always emulated there).
				xlib::GenericEvent => match kms.raw_event(&mut ev) {
					Some(crate::kms_lease::RawEv::Motion(..)) => {
						if let Some((x, y)) = kms.pointer_px() {
							pointer = egui::pos2(x / ppp, y / ppp);
							events.push(egui::Event::PointerMoved(pointer));
						}
					}
					Some(crate::kms_lease::RawEv::Button(b @ 1..=3, pressed)) => btns.push((b, pressed, pointer)),
					_ => {}
				},
				xlib::MotionNotify if kms.raw_input() => {}
				xlib::MotionNotify => {
					let m = ev.motion;
					pointer = egui::pos2(m.x as f32 / ppp, m.y as f32 / ppp);
					events.push(egui::Event::PointerMoved(pointer));
				}
				// Standalone window resized/moved by the WM — adopt the new size (the EGL
				// surface tracks the X window automatically; w/h drive the GL viewport).
				xlib::ConfigureNotify => {
					let c = ev.configure;
					let (nw, nh) = ((c.width.max(1)) as u32, (c.height.max(1)) as u32);
					if standalone && (nw != w || nh != h) {
						w = nw;
						h = nh;
					}
				}
				// Standalone: report focus to the app — this toplevel's focus is invisible to
				// Tauri, and the evdev capture gates on "app OR render window focused".
				xlib::FocusIn | xlib::FocusOut if standalone => {
					println!(
						"ov focus {}",
						if ev.get_type() == xlib::FocusIn { 1 } else { 0 }
					);
					let _ = std::io::stdout().flush();
				}
				// Standalone: the WM close button → clean stop (same as SIGTERM).
				xlib::ClientMessage => {
					if standalone
						&& wm_delete != 0 && ev.client_message.data.get_long(0) as xlib::Atom
						== wm_delete
					{
						STOP.store(true, Ordering::SeqCst);
						video::signal_stop();
					}
				}
				xlib::ButtonPress | xlib::ButtonRelease => {
					let b = ev.button;
					let pressed = ev.get_type() == xlib::ButtonPress;
					// KMS-LEASE: under raw input buttons 1-3 arrive as raw events (above) and the
					// core event's coordinates are meaningless; the wheel still comes from here.
					if kms.raw_input() {
						if (4..=7).contains(&b.button) {
							btns.push((b.button, pressed, pointer));
						}
					} else {
						btns.push((b.button, pressed, egui::pos2(b.x as f32 / ppp, b.y as f32 / ppp)));
					}
				}
				_ => {}
			}
		}
		for (bn, pressed, pos) in btns {
			// Overlay CLOSED: a left-click on the video is the click-to-engage trigger. Tell the
			// app so the evdev capture takes the devices; the click itself stays local. EXCEPT
			// on the drawn overlay-open button: the renderer hit-tests the click itself and asks
			// the app to open the overlay instead of grabbing input. Standalone always (there is
			// no webview hotspot over a separate toplevel); embedded only while KMS-leased (our
			// pointer grab keeps the click from reaching the webview, whose window the WM has
			// shrunk meanwhile anyway). Embedded without a lease selects no buttons while closed.
			if !open {
				if (standalone || kms.active()) && pressed && bn == 1 {
					let (dw, dh) = kms.draw_size().unwrap_or((w, h));
					let on_btn = OVERLAY_BTN.load(Ordering::SeqCst)
						&& overlay::btn_rect(
							*OVBTN_POS.lock().unwrap(),
							egui::Rect::from_min_size(
								egui::pos2(0.0, 0.0),
								egui::vec2(dw as f32 / ppp, dh as f32 / ppp),
							),
						)
						.contains(pos);
					// The in-call card's mic switch / hang-up: acted on here, no engage.
					if let Some(b) = (!on_btn).then(|| overlay::call_btn_at(pos)).flatten() {
						let (field, val) = b.command(MIC_ON.load(Ordering::SeqCst));
						if field == "mic" {
							MIC_ON.store(val == "on", Ordering::SeqCst);
						}
						println!("ov set {field} {val}");
						let _ = std::io::stdout().flush();
						continue;
					}
					// A chat bubble opens the overlay on the Chat (like the button, no engage).
					let on_btn = on_btn || {
						let b = overlay::bubble_at(pos);
						if b {
							overlay::open_to_chat();
						}
						b
					};
					// Looked up per click: the container may have moved to another app window
					// (a session tab dragged out), so the toplevel can change.
					let focus_top = if standalone { 0 } else { toplevel_of(xd, parent) };
					if focus_top != 0 {
						// The Tauri toplevel must hold focus for the capture's focus gate.
						xlib::XSetInputFocus(xd, focus_top, xlib::RevertToParent, xlib::CurrentTime);
					}
					println!("{}", if on_btn { "ov toggle" } else { "ov engage" });
					let _ = std::io::stdout().flush();
					if kms.active() {
						eprintln!(
							"pulsar-render: kms click at {:.0},{:.0} → {}",
							pos.x * ppp,
							pos.y * ppp,
							if on_btn { "ov toggle" } else { "ov engage" }
						);
					}
					if !standalone && !on_btn {
						// `ov engage` also marks the "render window" focused app-side; undone
						// with `ov focus 0` once the lease ends (see below).
						sent_engage = true;
					}
				}
				continue;
			}
			// A click into the overlay reaches THIS child window (it grabs pointer events
			// while open), so it never propagates to GTK → the app stays unfocused if it
			// was (e.g. the user alt-tabbed away). Without focus, FOCUSED stays false: the
			// close combo (Ctrl+Shift+M, focus-gated) can't fire and, on close, the evdev
			// grab never re-engages → the session is stranded with no input. Refocus the
			// parent (Tauri GTK toplevel) on press so Focused(true) fires; SUSPENDED keeps
			// the grab released while the overlay is open, so this is safe. Embedded only —
			// standalone has no embedding parent (root), and IS the focused window already.
			if pressed && wid != 0 {
				let focus_top = toplevel_of(xd, parent);
				if focus_top != 0 {
					xlib::XSetInputFocus(xd, focus_top, xlib::RevertToParent, xlib::CurrentTime);
				}
			}
			pointer = pos;
			let button = match bn {
				1 => Some(egui::PointerButton::Primary),
				2 => Some(egui::PointerButton::Middle),
				3 => Some(egui::PointerButton::Secondary),
				// X11 wheel "buttons" 4-7: translate the press edge to an egui
				// scroll line so the overlay's ScrollAreas (chat log, file panes)
				// wheel-scroll — like the win backend's WM_MOUSEWHEEL arm.
				4..=7 if pressed => {
					events.push(egui::Event::MouseWheel {
						unit: egui::MouseWheelUnit::Line,
						delta: match bn {
							4 => egui::vec2(0.0, 1.0),
							5 => egui::vec2(0.0, -1.0),
							6 => egui::vec2(1.0, 0.0),
							_ => egui::vec2(-1.0, 0.0),
						},
						phase: egui::TouchPhase::Move,
						source: egui::MouseWheelSource::Wheel,
						modifiers: egui::Modifiers::default(),
					});
					None
				}
				_ => None,
			};
			if let Some(button) = button {
				events.push(egui::Event::PointerButton {
					pos: pointer,
					button,
					pressed,
					modifiers: egui::Modifiers::default(),
				});
			}
		}
		if sent_engage && !kms.active() {
			println!("ov focus 0");
			let _ = std::io::stdout().flush();
			sent_engage = false;
		}

		// Live stats from the video presenter ([fps, mbit, max_gap_ms]). Previously only fps +
		// mbps were fed, so the overlay's "Latency ms" + "Decode ms" tiles were stuck at 0.
		{
			let s = *video::FPS.lock().unwrap();
			if s[0] > 0.0 {
				state.fps = s[0];
			}
			// Bitrate: measured received-stream Mbit/s.
			state.mbps = s[1];
			// Latency: the NETWORK RTT from the keepalive ping/pong when the app feeds
			// it (stdin `rtt`); the local present-gap only as a fallback before the
			// first pong (it used to show render jitter and read as fake "lag").
			let rtt = RTT_DMS.load(Ordering::Relaxed) as f32 / 10.0;
			state.latency_ms = if rtt > 0.0 { rtt } else { s[2] };
			state.jitter_ms = overlay::jitter_from_dms(JITTER_DMS.load(Ordering::Relaxed));
			// Decode: measured per-frame decode time (µs → ms).
			state.decode_ms = video::DEC_US.load(Ordering::Relaxed) as f32 / 1000.0;
		}

		// Stall detection: if a fresh frame was delivered before (LAST_FRAME_MS ≠ 0) but
		// none has arrived for ≥ 3 s (and we're not mid-switch), set STALLED so the
		// closed-state chrome draws the "stream stopped" indicator over the frozen frame.
		// STALLED is cleared automatically by Presenter::draw() when a fresh frame arrives.
		//
		// Session-aware: while keepalive `rtt` lines keep arriving (~2 s cadence) the PEER is
		// alive — a frame gap then usually just means the host screen is STATIC (mobile
		// surface encoders emit nothing on unchanged content; repeat-frame is capped/ignored
		// per vendor), and the card would spam a healthy idle session. Only fire when the
		// keepalive is ALSO stale (≥ 6 s → the session itself is dying) or was never fed
		// (standalone/kiosk without the stdin rtt feed — old behavior preserved).
		{
			const STALL_MS: u64 = 3_000;
			const RTT_STALE_MS: u64 = 6_000;
			let last = video::LAST_FRAME_MS.load(Ordering::Relaxed);
			if last != 0 && !video::SWITCHING.load(Ordering::Relaxed) {
				let now = video::mono_ms_pub();
				let rtt_at = RTT_AT_MS.load(Ordering::Relaxed);
				let session_alive = rtt_at != 0 && now.saturating_sub(rtt_at) < RTT_STALE_MS;
				if now.saturating_sub(last) >= STALL_MS && !session_alive {
					video::STALLED.store(true, Ordering::Relaxed);
				}
			}
			// A keyframe / recovery wait on a lossy link: say so instead of an unexplained
			// frozen picture (the session is alive; frames resume under the pill).
			const RECOVER_AFTER_MS: u64 = 400;
			let waiting = last != 0
				&& !video::SWITCHING.load(Ordering::Relaxed)
				&& crate::stream::rtp::WAITING.load(Ordering::Relaxed)
				&& video::mono_ms_pub().saturating_sub(last) >= RECOVER_AFTER_MS;
			RECOVERING.store(waiting, Ordering::Relaxed);
		}

		// ---- Render: video first (opaque), then egui overlay on top (blended) ----
		use glow::HasContext;
		// KMS-LEASE: hold the output for the whole fullscreen game session — overlay open or closed,
		// input engaged or not (every release is a modeset + a WM-shrunk toplevel for seconds).
		// X can't draw its cursor on a leased output, so while leased the renderer draws the local
		// cursor itself whenever X would show it (`local_ptr`). No GL video draw while leased.
		// Game mode only: remote-desktop sessions keep the X path (separate windows such as the
		// file manager stay visible, and the session is not a fullscreen game). `update` itself
		// also requires the window to be fullscreen.
		let game = !MODE_REMOTE.load(Ordering::SeqCst);
		kms.update(win_visible && game, xd, win, w, h, &g.gl, dpy_ptr, &get_proc);
		// KMS-LEASE: the renderer-drawn local cursor (egui points), when X would show one.
		let local_ptr = if want_hidden {
			None
		} else {
			kms.pointer_px().map(|(x, y)| egui::pos2(x / ppp, y / ppp))
		};
		if let Some(p) = local_ptr {
			if open {
				// egui hover state follows our pointer, not X's.
				events.insert(0, egui::Event::PointerMoved(p));
			}
		}
		// While leased the WM may shrink the X window (the output reads as disconnected): lay the
		// chrome out at the leased mode for the rest of this iteration.
		let (w, h) = kms.draw_size().unwrap_or((w, h));
		if !kms.active() {
			g.gl.disable(glow::BLEND);
			g.gl.viewport(0, 0, w as i32, h as i32);
			g.gl.clear_color(0.0, 0.0, 0.0, 1.0);
			g.gl.clear(glow::COLOR_BUFFER_BIT);
		}
		// New-host reuse (app sent `show`): drop the previous host's held frame + hide the
		// window so its last view isn't shown while the new stream spins up (the webview
		// "waiting" loader shows until the new first frame maps below). Chrome-tab reset.
		if video::RESET_VIEW.swap(false, Ordering::SeqCst) {
			kms.release(&g.gl, "new host"); // KMS-LEASE
			g.presenter.reset();
			if win_visible {
				xlib::XUnmapWindow(xd, win);
				xlib::XSync(xd, xlib::False);
				win_visible = false;
			}
		}
		// KMS-LEASE: while leased only pick the frame here; `kms.present` below puts it on a plane.
		let mut kms_frame = (std::ptr::null_mut(), false);
		let have_video = if kms.active() {
			kms_frame = g.presenter.take_frame();
			g.presenter.stats_tick();
			!kms_frame.0.is_null()
		} else {
			g.presenter.draw(&g.gl, w as i32, h as i32)
		};
		kms.frame_ok = crate::kms_lease::frame_ok(g.presenter.current_frame());
		let mut kms_ov = crate::kms_lease::Overlay::Empty;
		let mut kms_hash = 0u64;

		// Reveal the video window the moment the first frame lands. Embedded starts hidden
		// (the webview "waiting for the host" loader shows) until here, so a not-yet-sharing
		// host never leaves a black window. A stream nothing here can decode shows it too, with the
		// reason in place of the picture: no first frame will ever come.
		let no_decoder = *video::NO_DECODER.lock().unwrap();
		if (have_video || no_decoder.is_some()) && !win_visible {
			xlib::XMapWindow(xd, win);
			xlib::XSync(xd, xlib::False);
			win_visible = true;
		}

		// Cursor side-channel: (re)upload the host pointer shape to an egui texture when it
		// changed, and resolve the screen-point to draw at from the video's letterbox rect.
		let cur_gen = CURSOR_IMG_GEN.load(Ordering::SeqCst);
		if cur_gen != cursor_tex_gen {
			cursor_tex_gen = cur_gen;
			if let Some(img) = CURSOR_IMG.lock().unwrap().clone() {
				let ci = egui::ColorImage::from_rgba_unmultiplied([img.w, img.h], &img.rgba);
				cursor_tex = Some(g.egui_ctx.load_texture("pulsar-cursor", ci, egui::TextureOptions::LINEAR));
				cursor_hot = (img.hot_x, img.hot_y);
				cursor_dims = (img.w as f32, img.h as f32);
			} else {
				// CURSOR_IMG was cleared (e.g. reopen for a new host): drop the stale
				// GPU texture so we cannot paint the previous host's pointer shape.
				cursor_tex = None;
			}
		}
		// Where to draw it (egui points, top-left origin): map the normalized host pointer into
		// the video's letterbox rect. VIDEO_RECT is in framebuffer pixels with a BOTTOM-left GL
		// origin → flip Y. `None`/no-video/empty-rect = nothing to draw this frame.
		// Host pointer marker (issue #7): the host-screen point on the video's letterbox rect.
		let host_draw = crate::overlay::host_ptr_visible(state.mode).map(|(p, a)| {
			let at = p.and_then(|(nx, ny)| {
				let r = *video::VIDEO_RECT.lock().unwrap();
				let (vx, vyb, vw, vh) = (r[0] as f32, r[1] as f32, r[2] as f32, r[3] as f32);
				if vw < 1.0 || vh < 1.0 || !have_video {
					return None;
				}
				let vy_top = h as f32 - (vyb + vh);
				Some(egui::pos2((vx + nx * vw) / ppp, (vy_top + ny * vh) / ppp))
			});
			(at, a)
		});
		let cursor_draw: Option<(egui::Pos2, egui::TextureId, egui::Vec2)> = (|| {
			let (nx, ny) = (*CURSOR_POS.lock().unwrap())?;
			let tex = cursor_tex.as_ref()?;
			let r = *video::VIDEO_RECT.lock().unwrap();
			let (vx, vyb, vw, vh) = (r[0] as f32, r[1] as f32, r[2] as f32, r[3] as f32);
			if vw < 1.0 || vh < 1.0 || !have_video {
				return None;
			}
			// Host-pixel → displayed-pixel scale: the side-channel cursor bitmap/hotspot arrive
			// in raw host pixels, so its drawn size AND hotspot must scale by the same factor the
			// video is shown at, or the tip mis-aligns / the shape is the wrong size whenever the
			// stream isn't presented 1:1 (downscale = too big, upscale = too small).
			let src = *video::VIDEO_SRC.lock().unwrap();
			let (sw, sh) = (src[0] as f32, src[1] as f32);
			let (kx, ky) = (vw / sw.max(1.0), vh / sh.max(1.0));
			// GL bottom-left rect → top-left pixel rect, then px → egui points (÷ ppp).
			let vy_top = h as f32 - (vyb + vh);
			let px = vx + nx * vw;
			let py = vy_top + ny * vh;
			let pos = egui::pos2(
				(px - cursor_hot.0 * kx) / ppp,
				(py - cursor_hot.1 * ky) / ppp,
			);
			let size = egui::vec2(cursor_dims.0 * kx / ppp, cursor_dims.1 * ky / ppp);
			Some((pos, tex.id(), size))
		})();

		// Draw the side-channel cursor with egui's painter (its own layer, on top of the video).
		let paint_cursor = |ctx: &egui::Context| {
			if let Some((pos, id, size)) = cursor_draw {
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
		};

		// A picture-in-picture session's menu is drawn in its own window (below); the PiP keeps
		// the video with the closed-state chrome.
		let pip_menu = open
			&& overlay::pip_on()
			&& !kms.active()
			&& !standalone
			&& !overlay::menu_fits(w as f32 / ppp, h as f32 / ppp);
		if pip_menu {
			// No closed-state chrome on the PiP while its menu is in its own window: a second
			// pass of the same egui context without the menu's widgets made egui drop the press.
		} else if open {
			// Controller nav tokens → egui arrow/Enter/Escape keys for this frame. The overlay
			// reads them via its own selection index (Root grid + sub-view rows).
			{
				let toks: Vec<String> = NAV_IN.lock().unwrap().drain(..).collect();
				for tok in toks {
					events.extend(nav_events(&tok));
				}
			}
			// Merge the webview-relayed keyboard (the Chat composer's only input
			// channel — see the `kin` stdin arm) into this frame's events.
			events.append(&mut KEY_IN.lock().unwrap());
			let raw_input = egui::RawInput {
				screen_rect: Some(egui::Rect::from_min_size(
					egui::pos2(0.0, 0.0),
					egui::vec2(w as f32 / ppp, h as f32 / ppp),
				)),
				events,
				// Overlay window never holds X keyboard focus, but egui must believe it's
				// focused or it drops widget focus each frame — the pad-nav Tab focus then
				// snapped back to the first box and could never advance.
				focused: true,
				..Default::default()
			};
			let mut cmds: Vec<OverlayCmd> = Vec::new();
			let mut full = g.egui_ctx.run_pass(raw_input, |ctx| {
				cmds = overlay::draw(ctx, &state, &mut ov_ui);
				// "Switching screen…" or "stream stopped" indicator over the held last frame.
				if let Some(codec) = no_decoder {
					overlay::draw_no_decoder(ctx, codec);
				} else if video::SWITCHING.load(Ordering::Relaxed) {
					overlay::draw_switching(ctx);
				} else if video::STALLED.load(Ordering::Relaxed) {
					overlay::draw_stalled(ctx);
				} else if RECOVERING.load(Ordering::Relaxed) {
					overlay::draw_recovering(ctx);
				}
				paint_cursor(ctx);
				if let Some(p) = local_ptr {
					paint_local_cursor(ctx, p);
				}
			});
			for c in cmds {
				emit_cmd(&mut state, c);
			}
			let prims = g.egui_ctx.tessellate(full.shapes, full.pixels_per_point);
			paint_egui(
				&g.gl,
				&mut g.painter,
				&mut kms,
				[w, h],
				full.pixels_per_point,
				&prims,
				&mut full.textures_delta,
				&mut kms_ov,
				&mut kms_hash,
			);
		} else {
			// Expire the transient helper hint after its window; fade it out smoothly
			// over the final HINT_FADE seconds (alpha 1→0).
			let hint: Option<(String, f32)> = {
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
			let hint_text = hint;
			let switching = video::SWITCHING.load(Ordering::Relaxed);
			let stalled = video::STALLED.load(Ordering::Relaxed);
			let recovering = RECOVERING.load(Ordering::Relaxed);
			if state.stats_hud
				|| state.overlay_btn
				|| hint_text.is_some()
				|| cursor_draw.is_some()
				|| host_draw.is_some()
				|| local_ptr.is_some()
				|| no_decoder.is_some()
				|| switching
				|| stalled
				|| recovering
				|| !state.chat_toasts.is_empty()
				|| overlay::card_active()
			{
				// Closed-state chrome: the mini stats HUD, the Parsec-style open button
				// and/or the helper tooltip. Display-only on Linux (the container is input
				// pass-through — the matching CLICK hotspot lives in the webview).
				// Also paints the "Switching screen…" spinner or "stream stopped" indicator
				// when needed, regardless of whether any other chrome is active.
				let raw_input = egui::RawInput {
					screen_rect: Some(egui::Rect::from_min_size(
						egui::pos2(0.0, 0.0),
						egui::vec2(w as f32 / ppp, h as f32 / ppp),
					)),
					events: Vec::new(),
					..Default::default()
				};
				let mut full = g.egui_ctx.run_pass(raw_input, |ctx| {
					if let Some(codec) = no_decoder {
						overlay::draw_no_decoder(ctx, codec);
					} else if switching {
						overlay::draw_switching(ctx);
					} else if stalled {
						// Stream-stopped indicator: surfaces the stall state that the webview's
						// .stall div cannot show because the mpv --wid surface composites on top.
						overlay::draw_stalled(ctx);
					} else if recovering {
						overlay::draw_recovering(ctx);
					}
					if state.stats_hud {
						overlay::draw_hud(ctx, &state);
					}
					if state.overlay_btn {
						let _ = overlay::draw_open_button(ctx, &state);
					}
					overlay::draw_chat_bubbles(ctx, &state);
					overlay::draw_call_card(ctx, &state);
					if let Some((text, alpha)) = &hint_text {
						overlay::draw_hint(ctx, text, *alpha);
					}
					paint_cursor(ctx);
					if let Some(p) = local_ptr {
						paint_local_cursor(ctx, p);
					}
					if let Some((p, a)) = host_draw {
						overlay::draw_host_pointer(ctx, p, a);
					}
				});
				let prims = g.egui_ctx.tessellate(full.shapes, full.pixels_per_point);
				paint_egui(
					&g.gl,
					&mut g.painter,
					&mut kms,
					[w, h],
					full.pixels_per_point,
					&prims,
					&mut full.textures_delta,
					&mut kms_ov,
					&mut kms_hash,
				);
			}
		}

		// Embedded, the closed container is input pass-through: tell the app where the chat
		// bubbles are (client fractions, `-` = none) so the webview puts click hotspots there.
		{
			static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
			let (sw, sh) = (w as f32 / ppp, h as f32 / ppp);
			let rects = if open || sw <= 0.0 || sh <= 0.0 { Vec::new() } else { overlay::bubble_rects() };
			let line = if rects.is_empty() {
				"vidsink-bubbles -".to_string()
			} else {
				let mut s = String::from("vidsink-bubbles");
				for r in &rects {
					use std::fmt::Write as _;
					let _ = write!(
						s,
						" {:.4} {:.4} {:.4} {:.4}",
						r.min.x / sw,
						r.min.y / sh,
						r.width() / sw,
						r.height() / sh
					);
				}
				s
			};
			let mut last = LAST.lock().unwrap();
			if *last != line {
				println!("{line}");
				let _ = std::io::stdout().flush();
				*last = line;
			}
		}
		// The same for the in-call card's buttons: `vidsink-callbtns <kind> x y w h …`
		// (`mic` / `hangup`, client fractions; `-` = none).
		{
			static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
			let (sw, sh) = (w as f32 / ppp, h as f32 / ppp);
			let btns = if open || sw <= 0.0 || sh <= 0.0 { Vec::new() } else { overlay::call_btn_rects() };
			let mut line = String::from("vidsink-callbtns");
			if btns.is_empty() {
				line.push_str(" -");
			}
			for (r, b) in &btns {
				use std::fmt::Write as _;
				let _ = write!(
					line,
					" {} {:.4} {:.4} {:.4} {:.4}",
					b.token(),
					r.min.x / sw,
					r.min.y / sh,
					r.width() / sw,
					r.height() / sh
				);
			}
			let mut last = LAST.lock().unwrap();
			if *last != line {
				println!("{line}");
				let _ = std::io::stdout().flush();
				*last = line;
			}
		}
		// The PiP menu window: shown, placed beside the PiP and drawn while a picture-in-picture
		// session has the menu open; hidden otherwise. Drawn on its own surface, then the video
		// window's surface is made current again for its swap below.
		if pip_menu {
			// Sized to the panel as last laid out (each page has its own height).
			let sz = overlay::menu_size(&g.egui_ctx) * ppp;
			let want = (sz.x.ceil().max(1.0) as u32, sz.y.ceil().max(1.0) as u32);
			if pip_menu_win.is_none() {
				pip_menu_win = PipMenuWin::new(xd, &egl, display, config, visual, depth, cmap, want.0, want.1);
			}
			if let Some(m) = pip_menu_win.as_mut() {
				let top = toplevel_of(xd, parent);
				m.show(xd, if top != 0 { top } else { win }, want);
				// A click anywhere else closes it (the in-window menu's click-beside rule).
				if m.clicked_outside(xd, top, win) {
					emit_cmd(&mut state, OverlayCmd::Close);
					let _ = std::io::stdout().flush();
				}
				if egl.make_current(display, Some(m.surface), Some(m.surface), Some(g.context)).is_ok() {
					// Never wait on this window's vsync too: the video window paces the loop.
					egl.swap_interval(display, 0).ok();
					g.gl.disable(glow::SCISSOR_TEST);
					g.gl.viewport(0, 0, m.w as i32, m.h as i32);
					g.gl.clear_color(0.07, 0.07, 0.09, 1.0);
					g.gl.clear(glow::COLOR_BUFFER_BIT);
					let mut events = std::mem::take(&mut menu_events);
					for tok in NAV_IN.lock().unwrap().drain(..).collect::<Vec<String>>() {
						events.extend(nav_events(&tok));
					}
					events.append(&mut KEY_IN.lock().unwrap());
					let raw_input = egui::RawInput {
						screen_rect: Some(egui::Rect::from_min_size(
							egui::pos2(0.0, 0.0),
							egui::vec2(m.w as f32 / ppp, m.h as f32 / ppp),
						)),
						events,
						focused: true,
						..Default::default()
					};
					let mut cmds: Vec<OverlayCmd> = Vec::new();
					// Alone in its window: no scrim, the panel at the corner.
					state.bare = true;
					let mut full = g.egui_ctx.run_pass(raw_input, |ctx| {
						cmds = overlay::draw(ctx, &state, &mut ov_ui);
					});
					state.bare = false;
					for c in cmds {
						emit_cmd(&mut state, c);
					}
					let prims = g.egui_ctx.tessellate(full.shapes, full.pixels_per_point);
					g.painter.paint_and_update_textures([m.w, m.h], full.pixels_per_point, &prims, &mut full.textures_delta);
					let _ = egl.swap_buffers(display, m.surface);
					if egl.make_current(display, Some(g.surface), Some(g.surface), Some(g.context)).is_err() {
						loss = Some("eglMakeCurrent (back from the PiP menu)".into());
					}
				}
			}
		} else if let Some(m) = pip_menu_win.as_mut() {
			m.hide(xd);
		}
		if kms.active() {
			// KMS-LEASE: atomic commit to the planes; paces the loop on the page flip (any
			// failure hands the output back and the next iteration draws through X again).
			kms.present(&g.gl, kms_frame.0, kms_frame.1, kms_ov, kms_hash, &mut frame_seen);
			if crate::kms_lease::DBG_DUMP.swap(false, Ordering::SeqCst) {
				kms.debug_dump(&g.gl);
			}
		} else {
			let swap_t0 = std::time::Instant::now();
			if let Err(e) = egl.swap_buffers(display, g.surface) {
				if matches!(e, egl::Error::BadNativeWindow | egl::Error::BadSurface)
					&& (!window_alive(xd, win) || (!standalone && !window_alive(xd, parent)))
				{
					// The X window itself is gone (app teardown, parent destroyed): there is
					// nothing to rebuild on.
					eprintln!("pulsar-render: eglSwapBuffers: {e:?} — video window gone, stopping");
					STOP.store(true, Ordering::SeqCst);
					video::signal_stop();
				} else if swap_error_is_loss(e) {
					// Rebuilt at the top of the next pass.
					loss = Some(format!("eglSwapBuffers: {e:?}"));
				} else if let Some(n) = swap_err_log.hit(std::time::Instant::now()) {
					eprintln!("pulsar-render: eglSwapBuffers failed: {e:?}{}", held_suffix(n));
				}
			}
			let swap_ms = swap_t0.elapsed().as_millis();
			if swap_ms >= 250 {
				// A present that blocks this long is a stall, not pacing (the freeze above).
				// Rate-limited: a display that stays off can make every swap block.
				if let Some(n) = swap_stall_log.hit(std::time::Instant::now()) {
					eprintln!("pulsar-render: present stalled {swap_ms} ms in eglSwapBuffers{}", held_suffix(n));
				}
			}
			// Without a vblank wait (swap interval 0) nothing else paces this loop: after presenting, sleep
			// until the decoder publishes a new frame, redrawing at least ~60×/s so the overlay, hints and
			// cursor stay live. (Measured: the busy loop took the render thread to 41 % CPU.)
			if vsync == 0 {
				frame_seen = video::wait_frame(frame_seen, std::time::Duration::from_millis(16));
			}
		}
		let _ = have_video;

		// Emit a stats line for the host (~1 Hz): same format the lib.rs parser reads.
		// The dims field is the STREAM size (video::VID_W/H), NOT the window size — the app
		// re-emits it as play-dims and the webview maps input over the video letterbox rect
		// computed from it; feeding the window size there zeroed the correction and the
		// remote cursor drifted off the video.
		if last_stat.elapsed().as_millis() >= 1000 {
			let s = *video::FPS.lock().unwrap();
			let vw = video::VID_W.load(Ordering::Relaxed);
			let vh = video::VID_H.load(Ordering::Relaxed);
			println!(
				"vidsink-fps {:.1} {}x{} {:.1} {:.0}",
				s[0], vw, vh, s[1], s[2]
			);
			let _ = std::io::stdout().flush();
			last_stat = std::time::Instant::now();
		}
	}

	// The render loop has exited, so the main thread no longer holds MBX: do the real
	// drain+free here (the SIGINT/SIGTERM handler only set the atomic — see on_stop).
	video::stop_decode();
	kms.release(&g.gl, "exit"); // KMS-LEASE
	if !gl_lost {
		g.presenter.release();
		g.painter.destroy();
	}
	egl.make_current(display, None, None, None).ok();
	if let Some(m) = pip_menu_win.take() {
		let _ = egl.destroy_surface(display, m.surface);
		xlib::XDestroyWindow(xd, m.win);
	}
	xlib::XDestroyWindow(xd, win);
	xlib::XCloseDisplay(xd);
}

/// The Pulsar menu in a window of its own, for a session shown in a picture-in-picture window
/// too small to hold it (issue #18; a big enough PiP shows it inside): the egui panel is drawn
/// alone into this undecorated window, sized to the panel and centred on the PiP (on screen), on
/// a second EGL surface of the same GL context; the video keeps playing in the PiP. Override-redirect: the
/// window manager never gives it the focus (keys keep arriving over stdin, `kin …`) nor frames it.
struct PipMenuWin {
	win: u64,
	surface: egl::Surface,
	w: u32,
	h: u32,
	mapped: bool,
	/// Where it is (root px).
	x: i32,
	y: i32,
	/// A mouse button was down at the last check (`clicked_outside` acts on the press edge).
	was_down: bool,
}

/// The pointer (root px) and whether button 1 or 3 is down.
unsafe fn pointer_and_buttons(xd: *mut xlib::Display) -> (i32, i32, bool) {
	let (mut rr, mut cr) = (0, 0);
	let (mut rx, mut ry, mut wx, mut wy) = (0, 0, 0, 0);
	let mut mask = 0u32;
	xlib::XQueryPointer(xd, xlib::XDefaultRootWindow(xd), &mut rr, &mut cr, &mut rx, &mut ry, &mut wx, &mut wy, &mut mask);
	(rx, ry, mask & (xlib::Button1Mask | xlib::Button3Mask) != 0)
}

/// Window `w`'s rect in root px.
unsafe fn root_rect(xd: *mut xlib::Display, w: u64) -> (i32, i32, i32, i32) {
	let mut a: xlib::XWindowAttributes = std::mem::zeroed();
	xlib::XGetWindowAttributes(xd, w, &mut a);
	let (mut x, mut y) = (0i32, 0i32);
	let mut child: xlib::Window = 0;
	xlib::XTranslateCoordinates(xd, w, xlib::XDefaultRootWindow(xd), 0, 0, &mut x, &mut y, &mut child);
	(x, y, a.width, a.height)
}

/// Where the menu goes (root px): centred on the PiP's toplevel, on the screen.
unsafe fn pip_menu_place(xd: *mut xlib::Display, top: u64, w: u32, h: u32) -> (i32, i32, u32, u32) {
	let scr = xlib::XDefaultScreen(xd);
	let (sw, sh) = (xlib::XDisplayWidth(xd, scr), xlib::XDisplayHeight(xd, scr));
	let mut a: xlib::XWindowAttributes = std::mem::zeroed();
	xlib::XGetWindowAttributes(xd, top, &mut a);
	let (mut px, mut py) = (0i32, 0i32);
	let mut child: xlib::Window = 0;
	xlib::XTranslateCoordinates(xd, top, xlib::XDefaultRootWindow(xd), 0, 0, &mut px, &mut py, &mut child);
	let (w, h) = ((w as i32).min(sw), (h as i32).min(sh));
	let (x, y) = (px + a.width / 2 - w / 2, py + a.height / 2 - h / 2);
	(x.clamp(0, (sw - w).max(0)), y.clamp(0, (sh - h).max(0)), w as u32, h as u32)
}

impl PipMenuWin {
	#[allow(clippy::too_many_arguments)]
	unsafe fn new(
		xd: *mut xlib::Display,
		egl: &egl::Instance<egl::Static>,
		display: egl::Display,
		config: egl::Config,
		visual: *mut xlib::Visual,
		depth: i32,
		cmap: xlib::Colormap,
		w: u32,
		h: u32,
	) -> Option<Self> {
		let mut swa: xlib::XSetWindowAttributes = std::mem::zeroed();
		swa.colormap = cmap;
		swa.background_pixel = 0;
		swa.border_pixel = 0;
		swa.override_redirect = xlib::True;
		swa.event_mask = xlib::ExposureMask | xlib::ButtonPressMask | xlib::ButtonReleaseMask | xlib::PointerMotionMask;
		let valuemask =
			xlib::CWColormap | xlib::CWEventMask | xlib::CWBackPixel | xlib::CWBorderPixel | xlib::CWOverrideRedirect;
		let win = xlib::XCreateWindow(
			xd,
			xlib::XDefaultRootWindow(xd),
			0,
			0,
			w,
			h,
			0,
			depth,
			xlib::InputOutput as u32,
			visual,
			valuemask,
			&mut swa,
		);
		if win == 0 {
			return None;
		}
		match egl.create_window_surface(display, config, win as egl::NativeWindowType, None) {
			Ok(surface) => Some(Self { win, surface, w, h, mapped: false, x: 0, y: 0, was_down: false }),
			Err(e) => {
				eprintln!("pulsar-render: PiP menu surface: {e}");
				xlib::XDestroyWindow(xd, win);
				None
			}
		}
	}

	/// Put it on the PiP's centre, `want` px (the panel's size), and show it.
	unsafe fn show(&mut self, xd: *mut xlib::Display, top: u64, want: (u32, u32)) {
		let (x, y, w, h) = pip_menu_place(xd, top, want.0, want.1);
		if !self.mapped || (w, h) != (self.w, self.h) || (x, y) != (self.x, self.y) {
			xlib::XMoveResizeWindow(xd, self.win, x, y, w, h);
			self.w = w;
			self.h = h;
			self.x = x;
			self.y = y;
		}
		if !self.mapped {
			xlib::XMapRaised(xd, self.win);
			self.mapped = true;
			// A button still down from the click that opened it is not a click outside.
			self.was_down = pointer_and_buttons(xd).2;
		}
	}

	/// A mouse button went down outside the menu since the last check: the menu closes, like a
	/// click beside the in-window menu. Not on the PiP's control bar (the PiP toplevel `top`
	/// outside its video window `video`): its menu button opens and closes the menu itself.
	unsafe fn clicked_outside(&mut self, xd: *mut xlib::Display, top: u64, video: u64) -> bool {
		let (px, py, down) = pointer_and_buttons(xd);
		let edge = down && !self.was_down;
		self.was_down = down;
		if !edge || !self.mapped {
			return false;
		}
		let inside = |(x, y, w, h): (i32, i32, i32, i32)| px >= x && py >= y && px < x + w && py < y + h;
		if inside((self.x, self.y, self.w as i32, self.h as i32)) {
			return false;
		}
		!(top != 0 && inside(root_rect(xd, top)) && !inside(root_rect(xd, video)))
	}

	unsafe fn hide(&mut self, xd: *mut xlib::Display) {
		if self.mapped {
			xlib::XUnmapWindow(xd, self.win);
			self.mapped = false;
		}
	}
}

/// KMS-LEASE: put one egui frame on screen — into the overlay-plane buffer while leased (only
/// when its output changed), else into the X window's framebuffer.
#[allow(clippy::too_many_arguments)]
unsafe fn paint_egui(
	gl: &glow::Context,
	painter: &mut egui_glow::Painter,
	kms: &mut crate::kms_lease::Ctl,
	size: [u32; 2],
	ppp: f32,
	prims: &[egui::ClippedPrimitive],
	delta: &mut egui::TexturesDelta,
	kms_ov: &mut crate::kms_lease::Overlay,
	kms_hash: &mut u64,
) {
	use glow::HasContext;
	if let Some(k) = kms.lease.as_mut() {
		*kms_hash = crate::kms_lease::prims_hash(prims, delta);
		*kms_ov = crate::kms_lease::Overlay::Keep;
		if *kms_hash != k.ov_hash && k.begin_overlay(gl) {
			painter.paint_and_update_textures(size, ppp, prims, delta);
			*kms_ov = crate::kms_lease::Overlay::Drawn;
		} else if !delta.is_empty() {
			// Not painted this frame: still apply the texture delta.
			painter.paint_and_update_textures(size, ppp, &[], delta);
			k.ov_hash = 0; // repaint next frame
		}
	} else {
		gl.viewport(0, 0, size[0] as i32, size[1] as i32);
		painter.paint_and_update_textures(size, ppp, prims, delta);
	}
}

/// KMS-LEASE: the local pointer drawn by the renderer (X can't draw its cursor on a leased
/// output): a classic white arrow with a black outline, tip at `p` (egui points).
fn paint_local_cursor(ctx: &egui::Context, p: egui::Pos2) {
	// Arrow outline (points, tip at 0,0) and its triangulation (the shape is concave).
	const PTS: [(f32, f32); 7] = [(0.0, 0.0), (0.0, 17.0), (4.5, 13.0), (7.5, 19.5), (10.0, 18.5), (7.0, 12.0), (12.0, 12.0)];
	const TRIS: [[u32; 3]; 5] = [[0, 1, 2], [0, 2, 5], [0, 5, 6], [2, 3, 4], [2, 4, 5]];
	let at = |i: usize| egui::pos2(p.x + PTS[i].0, p.y + PTS[i].1);
	let mut mesh = egui::Mesh::default();
	for i in 0..PTS.len() {
		mesh.colored_vertex(at(i), egui::Color32::WHITE);
	}
	for t in TRIS {
		mesh.add_triangle(t[0], t[1], t[2]);
	}
	let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("pulsar-local-cursor")));
	painter.add(egui::Shape::mesh(mesh));
	painter.add(egui::Shape::closed_line(
		(0..PTS.len()).map(at).collect(),
		egui::Stroke::new(1.0, egui::Color32::BLACK),
	));
}

fn emit_cmd(state: &mut OverlayState, c: OverlayCmd) {
	match c {
		OverlayCmd::Set(field, val) => {
			match field {
				"codec" => state.codec = val.clone(),
				"encoder" => state.encoder = val.clone(),
				"decoder" => state.decoder = val.clone(),
				"res" => state.res = val.clone(),
				"fps" => state.fps_sel = val.clone(),
				"bitrate" => state.bitrate = val.clone(),
				"quality" => state.quality = val.clone(),
				// Host monitor pick: update the selection optimistically; the emitted
				// `ov set display <idx>` drives the app's set_play_monitor (host restream).
				"display" => {
					if let Ok(idx) = val.parse::<u32>() {
						state.display_idx = idx;
					}
				}
				// Pacing flips the renderer locally AT ONCE (instant feel) and is also emitted
				// so the frontend persists it as the default for next session.
				"pace" => {
					state.pace = val == "on";
					video::set_pace(val == "on");
				}
				// Local-immediate like pacing; the frontend persists it and re-syncs
				// over stdin on later sessions.
				"statshud" => {
					state.stats_hud = val == "on";
					STATS_HUD.store(val == "on", Ordering::SeqCst);
				}
				"curlabel" => {
					state.cur_label = val == "on";
					CUR_LABEL.store(val == "on", Ordering::SeqCst);
				}
				"watch" => {
					state.watch = val == "on";
					WATCH.store(val == "on", Ordering::SeqCst);
				}
				"ovbtn" => {
					state.overlay_btn = val == "on";
					OVERLAY_BTN.store(val == "on", Ordering::SeqCst);
				}
				// View fit is renderer-local (instant) + forwarded so the frontend
				// mirrors it (its own canvas path / persistence).
				"fit" => video::set_fit(&val),
				"msens" => crate::overlay::set_mouse_sens(&val),
				"ptrfree" => crate::overlay::set_ptr_free(val == "on"),
				"pin" => crate::overlay::set_pin_on(val == "on"),
				"autoadj" => crate::overlay::set_auto_adj(val == "on"),
				"hostptr" => crate::overlay::set_host_ptr_show(val == "on"),
				"upscale" => crate::gl_fsr::set_upscale(&val),
				// Audio toggles apply optimistically; the app's `audio …` line
				// re-syncs the truth after the host acknowledges.
				"atx" => AUDIO_TX.store(val == "on", Ordering::SeqCst),
				"amute" => AUDIO_MUTE.store(val == "on", Ordering::SeqCst),
				"aquality" => crate::overlay::set_audio_quality(&val),
				"mic" => MIC_ON.store(val == "on", Ordering::SeqCst),
				// Optimistic controller swap: the overlay row ▲/▼ was clicked.
				// Swap the two entries in CONTROLLERS immediately so the list
				// re-renders at the next frame without waiting for the gilrs
				// reader's next `ctrls` line (~16 ms later).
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
				// Optimistic enable/disable SET: `val` = "uuid,state" (1 = disabled, 0 = enabled).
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
				// session, 0 = unlock). Reflect locally so the row's Kilitli/Serbest updates
				// immediately; play.rs confirms via the ctrls line's 8th field. The lock is
				// applied app-side (set_controller_lock, via the `ov set ctrllock` below).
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
		OverlayCmd::End => println!("ov end"),
		OverlayCmd::Close => {
			OPEN.store(false, Ordering::SeqCst);
			println!("ov close");
		}
		// The click that closed the menu takes control too (follows `ov close`).
		OverlayCmd::TakeControl => println!("ov control"),
		// Native Chat / Files traffic — rest-of-line payloads the app parses
		// (`render_stats`): chat line out, remote ls/download, local upload.
		OverlayCmd::Chat(text) => println!("ov chat {}", text.replace('\n', " ")),
		OverlayCmd::FsLs(p) => println!("ov fsls {p}"),
		OverlayCmd::FsGet(p) => println!("ov fsget {p}"),
		OverlayCmd::FsSend(p) => println!("ov fssend {p}"),
		OverlayCmd::OpenFiles => println!("ov files"),
	}
	let _ = std::io::stdout().flush();
}

#[cfg(test)]
mod ui_scale_tests {
	use super::parse_ui_scale;

	#[test]
	fn parses_and_clamps_the_live_scale() {
		assert_eq!(parse_ui_scale("2"), Some(2.0));
		assert_eq!(parse_ui_scale("1.5"), Some(1.5));
		assert_eq!(parse_ui_scale("9"), Some(4.0));
		assert_eq!(parse_ui_scale("0.1"), Some(0.5));
		assert_eq!(parse_ui_scale("0"), None);
		assert_eq!(parse_ui_scale("-1"), None);
		assert_eq!(parse_ui_scale("NaN"), None);
		assert_eq!(parse_ui_scale("x"), None);
	}
}

#[cfg(test)]
mod gl_loss_tests {
	use super::*;

	#[test]
	fn context_attribs_most_robust_first_plain_last() {
		let plain = vec![egl::CONTEXT_CLIENT_VERSION, 2, egl::NONE];
		assert_eq!(context_attrib_lists(false, true), vec![plain.clone()]);
		let lists = context_attrib_lists(true, true);
		assert_eq!(lists.len(), 3);
		assert!(lists[0].contains(&EGL_GENERATE_RESET_ON_VIDEO_MEMORY_PURGE_NV));
		assert!(!lists[1].contains(&EGL_GENERATE_RESET_ON_VIDEO_MEMORY_PURGE_NV));
		assert!(lists[1].contains(&EGL_LOSE_CONTEXT_ON_RESET_EXT));
		assert_eq!(lists[2], plain);
		assert_eq!(context_attrib_lists(true, false).len(), 2);
		// Every list is EGL_NONE-terminated, with an even number of key/value entries before it.
		for l in lists {
			assert_eq!(*l.last().unwrap(), egl::NONE);
			assert_eq!(l.len() % 2, 1);
		}
	}

	#[test]
	fn reset_kinds_and_swap_losses() {
		assert_eq!(reset_kind(GL_PURGED_CONTEXT_RESET_NV), "video memory purged (suspend/resume or VT switch)");
		assert_eq!(reset_kind(GL_INNOCENT_CONTEXT_RESET), "GPU reset (another process)");
		assert_eq!(reset_kind(0x1234), "GPU reset");
		assert!(swap_error_is_loss(egl::Error::ContextLost));
		assert!(swap_error_is_loss(egl::Error::BadSurface));
		assert!(!swap_error_is_loss(egl::Error::BadAlloc));
	}

	#[test]
	fn robust_lists_never_ask_for_robust_access() {
		const EGL_CONTEXT_OPENGL_ROBUST_ACCESS_EXT: egl::Int = 0x30BF;
		for l in context_attrib_lists(true, true) {
			assert!(!l.contains(&EGL_CONTEXT_OPENGL_ROBUST_ACCESS_EXT));
		}
	}

	#[test]
	fn robust_default_off_on_mali_env_overrides() {
		assert!(robust_wanted(None, false));
		assert!(!robust_wanted(None, true));
		assert!(robust_wanted(Some("1"), true));
		assert!(!robust_wanted(Some("0"), false));
		assert!(robust_wanted(Some("yes"), false));
	}

	#[test]
	fn mali_detection() {
		assert!(egl_is_mali("ARM", "1.4 Valhall-\"g13p0-01eac0\""));
		assert!(egl_is_mali("Rockchip", "1.4 Midgard-\"r18p0\""));
		assert!(!egl_is_mali("Mesa Project", "1.5"));
		assert!(!egl_is_mali("NVIDIA", "1.5"));
		assert!(!egl_is_mali("Armada", "1.5"));
	}

	#[test]
	fn reset_status_core_name_only_on_es32() {
		assert_eq!(gles_version("OpenGL ES 3.2 Mesa 24.0.5"), Some((3, 2)));
		assert_eq!(gles_version("OpenGL ES 2.0 build 1.13"), Some((2, 0)));
		assert_eq!(gles_version("4.6.0 NVIDIA 550"), None);
		assert!(reset_status_names("OpenGL ES 2.0", false, false).is_empty());
		assert_eq!(reset_status_names("OpenGL ES 3.1 Mesa", true, false), vec!["glGetGraphicsResetStatusEXT"]);
		assert_eq!(
			reset_status_names("OpenGL ES 3.2 NVIDIA", false, true),
			vec!["glGetGraphicsResetStatusKHR", "glGetGraphicsResetStatus"]
		);
	}
}
