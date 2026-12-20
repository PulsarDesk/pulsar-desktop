//! Client remote-play lifecycle: `start_remote_play` opens a session, brings up the
//! local video viewer (embedded WebCodecs or a native renderer), holds the control
//! session open full-duplex, and registers the `PlaySession`. `stop_stream` tears it
//! all down.

use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use pulsar_core::input::EmulationTarget;
use pulsar_core::service::{
	request_launch, request_stream, DataMsg, InputEvent, QualityPref, StreamReq,
};
use pulsar_core::Transport;
use tauri::{AppHandle, Emitter, State};

use crate::events::{ConnPhase, ConnProbe, PlayInfo};
use crate::native_view;
use crate::process;
use crate::state::{AppState, PlaySession, RenderSeed, Restream};
use crate::util::{client_auto_fps, connect_target};
use crate::viewer;

mod hold;

/// Linux-only: the ONE resident `pulsar-render` child kept alive across session boundaries
/// to avoid EGL context destruction on the shared RK3588 Mali display (see
/// `AppState::resident_render`).
pub(crate) struct ResidentRender {
	/// The live renderer process (kept alive; stdin/stdout already taken).
	pub(crate) child: Child,
	/// The renderer's stdin (shared Arc so callers can write lines without holding the lock).
	pub(crate) stdin: Arc<Mutex<Option<std::process::ChildStdin>>>,
	/// The GDK container (child GdkWindow) session id under which this renderer lives.
	/// On next connect we re-register it under the new session id so
	/// `create_native_container` is skipped and the existing X window is reused.
	pub(crate) container_id: u64,
	/// Shared session id for the renderer's stdout reader thread (see `start_render_reader`).
	/// The reader uses this to tag `play-vstats`/`play-ready` events with the CURRENT session
	/// id â€” so when the renderer is reused for a new session, updating this Arc redirects all
	/// events to the new session without restarting the reader thread.
	pub(crate) live_id: std::sync::Arc<std::sync::atomic::AtomicU64>,
	/// The session mode (`game_mode=true` â†’ game, `false` â†’ remote) the renderer was originally
	/// spawned with. Tracked so the resident-reuse path can detect a cross-session mode change
	/// and send a `mode game|remote` command to apply the correct overlay/pace-ceiling on reconnect.
	pub(crate) game_mode: bool,
}

/// "Otomatik" audio quality: the highest the path carries. Raw (~1.6 Mbit/s, no concealment to
/// speak of) only on a LAN the probe measured with plenty of room and a host that can send it;
/// High Opus (320 kb/s) once the probe saw a few Mbit/s â€” or on a LAN without a probe (older
/// host); Standard (128 kb/s) otherwise.
///
/// Never Raw when this client reaches the host over Wi-Fi (`wifi`): L16 has no codec
/// concealment, and Wi-Fi loses and reorders in bursts (hidden-gaps 1.11a). The user can still
/// pick "raw" by hand.
pub(crate) fn auto_audio_quality(
	probe_kbps: Option<u32>,
	path: crate::adapt_memory::PathClass,
	host_raw: bool,
	wifi: bool,
) -> pulsar_core::audio::AudioQuality {
	use crate::adapt_memory::PathClass;
	use pulsar_core::audio::AudioQuality;
	match probe_kbps {
		Some(k) if host_raw && !wifi && path == PathClass::Lan && k >= 15_000 => AudioQuality::Raw,
		Some(k) if k >= 3_000 => AudioQuality::High,
		None if path == PathClass::Lan => AudioQuality::High,
		_ => AudioQuality::Standard,
	}
}

/// A Settings / session-menu preference â†’ what to ask the host for. `raw` falls back to High on
/// a host that can't send it; anything else (incl. `auto`) takes the [`auto_audio_quality`] pick.
pub(crate) fn audio_quality_for(
	pref: &str,
	auto: pulsar_core::audio::AudioQuality,
	host_raw: bool,
) -> pulsar_core::audio::AudioQuality {
	use pulsar_core::audio::AudioQuality;
	match pref {
		"standard" => AudioQuality::Standard,
		"high" => AudioQuality::High,
		"raw" if host_raw => AudioQuality::Raw,
		"raw" => AudioQuality::High,
		_ => auto,
	}
}

/// Whether this client advertises the cursor side-channel ([`StreamReq::cursor_external`]):
/// it tells the host the client can draw the host pointer itself, so the host may use the
/// cursorless KMS zero-copy capture and stream the pointer out-of-band. Opt-in behind
/// `PULSAR_CURSOR_SC=1` while it's being proven on the Pi; default OFF preserves the
/// embedded-cursor behavior. Only meaningful with the native renderer (the only client
/// that can draw a side-channel cursor over the video).
/// A saved resolution pick as the overlay's row key (`res_opts`: "720p" … "4K", else "WxH");
/// None = automatic.
fn overlay_res_key(w: Option<u32>, h: Option<u32>) -> Option<String> {
	match (w?, h?) {
		(0, _) | (_, 0) => None,
		(1280, 720) => Some("720p".into()),
		(1920, 1080) => Some("1080p".into()),
		(2560, 1440) => Some("1440p".into()),
		(3840, 2160) => Some("4K".into()),
		(w, h) => Some(format!("{w}x{h}")),
	}
}

fn cursor_external_enabled() -> bool {
	matches!(
		std::env::var("PULSAR_CURSOR_SC").as_deref(),
		Ok("1") | Ok("on") | Ok("true")
	)
}

/// Ask the host for 4:4:4 chroma in `codec`? Opt-in (`PULSAR_YUV444`; 4:2:0 stays the default)
/// and only for a codec this client's renderer really decodes and presents in 4:4:4
/// (`decode_yuv444`, from its startup probe) — asking regardless was a black screen on every
/// client whose decoder is 4:2:0-only (the Windows one before the AYUV path).
pub(crate) fn yuv444_request(codec: &str, decode_yuv444: &[String]) -> bool {
	yuv444_for(std::env::var_os("PULSAR_YUV444").is_some(), codec, decode_yuv444)
}

fn yuv444_for(wanted: bool, codec: &str, decode_yuv444: &[String]) -> bool {
	wanted && decode_yuv444.iter().any(|c| c == codec)
}

/// Does a 4:4:4 decode limited to `max_px_s` (0 = no known limit) keep up with a session whose
/// top point is `(w, h, fps)`? An unknown size (0: the host's default) counts as too much for
/// a limited decoder; an unknown fps as 60.
fn yuv444_fits(max_px_s: u64, (w, h, fps): (u32, u32, u32)) -> bool {
	if max_px_s == 0 {
		return true;
	}
	let fps = if fps == 0 { 60 } else { fps };
	w > 0 && h > 0 && u64::from(w) * u64::from(h) * u64::from(fps) <= max_px_s
}

/// The session codec: `resolve_codec`, except that with 4:4:4 wanted an "auto" pick is made
/// among the codecs the renderer shows in 4:4:4 first — "auto" goes best-first (AV1 > HEVC >
/// H.264), and an AV1 pick would stream 4:2:0 although HEVC 4:4:4 was there.
fn pick_codec(
	requested: &str,
	allowed: &[String],
	hw: &[String],
	decode_yuv444: &[String],
	yuv444_wanted: bool,
) -> String {
	if yuv444_wanted && (requested.is_empty() || requested == "auto") {
		let both: Vec<String> = allowed.iter().filter(|c| decode_yuv444.contains(c)).cloned().collect();
		if !both.is_empty() {
			return resolve_codec("auto", &both, hw);
		}
	}
	resolve_codec(requested, allowed, hw)
}

/// Format the host's monitors for the renderer's `caps` line `displays=` field, as
/// `idx:name:w:h:primary` comma-joined â€” NO spaces (the caps line is whitespace-tokenized,
/// and session_cmds patches it token-wise, so a spaced value would corrupt both). The
/// egui overlay parses this back into its Display-section monitor picker.
pub(super) fn fmt_displays(displays: &[pulsar_core::service::DisplayInfo]) -> String {
	displays
		.iter()
		.map(|d| {
			format!(
				"{}:{}:{}:{}:{}",
				d.idx,
				d.name,
				d.width,
				d.height,
				if d.primary { 1 } else { 0 }
			)
		})
		.collect::<Vec<_>>()
		.join(",")
}

/// Tear down the viewer relay + any native renderer child spawned before the play
/// session was registered. Called on the `request_launch`/`request_stream` early
/// returns so a connect that fails after auth (but before `state.plays` insert)
/// doesn't orphan the viewer's UDP/WS tasks or the native renderer process â€” the
/// same orphaned-renderer class that causes the Pi input-stutter (see MEMORY).
/// Children go through `stop_render_child` (SIGTERM + grace), never a bare kill:
/// SIGKILLing a renderer mid-EGL-bind wedges WebKitGTK's shared Mali GL input on
/// RK3588 (see `stop_render_child`). Also drops the per-id GTK state created
/// earlier (in-app container / single-surface GL renderer) â€” ids are never
/// reused, so skipping that leaks a hidden child window per failed connect.
///
/// `preserve_native_container`: when `true` (Linux only, resident renderer re-parked)
/// the GDK container for `id` is NOT destroyed â€” the resident renderer's `--wid`
/// X parent window must remain valid for the next reconnect.
async fn teardown_partial(
	app: &AppHandle,
	id: u64,
	single_surface: bool,
	preserve_native_container: bool,
	view: viewer::Viewer,
	children: Vec<Option<Child>>,
) {
	view.stop();
	// Offload SIGTERM-grace polls to blocking threads so this async fn never parks a
	// Tokio worker for up to ~600 ms Ã— N children (matches the discipline in stop_stream
	// and session_cmds; see `stop_render_child_blocking`).
	let handles: Vec<_> = children
		.into_iter()
		.flatten()
		.map(stop_render_child_blocking)
		.collect();
	for h in handles {
		let _ = h.await;
	}
	#[cfg(all(unix, not(target_os = "macos")))]
	{
		if single_surface {
			crate::render::teardown_single_surface(app, id).await;
		}
		if !preserve_native_container {
			crate::render::destroy_native_container(app, id);
		}
	}
	#[cfg(not(all(unix, not(target_os = "macos"))))]
	let _ = (app, id, single_surface, preserve_native_container);
}

/// Client: connect to a host, start receiving its video (embedded WebCodecs
/// viewer, no separate window), and (optionally) stream our controller input â€”
/// all over a single session held open until `stop_stream`. Asks the host to
/// launch `game_id` (if any) and stream RTP/H.264 to our local viewer.
#[tauri::command]
pub(crate) async fn start_remote_play(
	app: AppHandle,
	state: State<'_, AppState>,
	target: String,
	game_id: String,
	_port: u16,
	codec: String,
	encoder: String,
	gamepad: bool,
	game_mode: bool,
	quality: Option<String>,
	touchpad_as_mouse: bool,
	// Initial host monitor to capture (0 = primary; back-compat default when None). The
	// client picks a FREE display when a second pane connects to a host that already has a
	// live session, so two same-host panes capture DIFFERENT monitors and dodge the DXGI
	// Desktop-Duplication single-owner collision. The session menu still switches it live.
	display_idx: Option<u32>,
	// Initial per-WINDOW capture target (Phase 2b co-op). `Some(hwnd)` makes the host
	// capture that single window via WGC (a raw Win32 HWND as i64, from the host's
	// `host_window_list` reply) instead of the whole monitor â€” so two panes can share one
	// monitor / target two app windows. `None` (default) = the `display_idx` monitor path.
	// Wins over `display_idx` on the host when set. The session menu changes it live via
	// `Restream::Window`. The launched-game (game-mode) case is resolved host-side, not here.
	window_hwnd: Option<i64>,
	// The user's saved stream picks (session menu, persisted by the UI): a resolution, an fps
	// and a bitrate limit in kbit/s. 0/None = automatic. Applied to the controller before the
	// first request, so every connect path (incl. the CLI auto-connect) starts on them.
	init_width: Option<u32>,
	init_height: Option<u32>,
	init_fps: Option<u32>,
	init_bitrate_kbps: Option<u32>,
	// The audio-quality preference (`auto`/`standard`/`high`/`raw`, Settings / session menu);
	// None = auto. Resolved after the bandwidth probe (`audio_quality_for`).
	audio_quality: Option<String>,
	// "Automatic adjustment" (Settings → Display / the session menu): false = no adaptive bitrate /
	// resolution / fps — the picks (or the measured good rate for an automatic bitrate) stay
	// fixed, Moonlight-like. None = on.
	auto_adjust: Option<bool>,
) -> Result<PlayInfo, String> {
	let auto_adjust = auto_adjust.unwrap_or(true);
	let aq_pref = match audio_quality.as_deref() {
		Some(v @ ("standard" | "high" | "raw")) => v.to_string(),
		_ => "auto".to_string(),
	};
	let node = state
		.node
		.lock()
		.unwrap()
		.clone()
		.ok_or(crate::i18n::t("err.online"))?;
	let (pw_pending, next_auth) = (state.pw_pending.clone(), state.next_auth.clone());

	// Testing override: `PULSAR_FORCE_CODEC=h265|av1|h264` forces the requested codec without
	// the session-menu UI (the host still validates + degrades if it can't encode it).
	let codec = std::env::var("PULSAR_FORCE_CODEC").unwrap_or(codec);

	let disc = state.discovery.lock().unwrap().clone();
	// "Show my pointer with my name on the host" (Pulsar menu â†’ YayÄ±n; seeds the overlay row).
	let cur_label = state.config.lock().unwrap().share_cursor_label;
	// "Only watch" (Settings → Security; Pulsar menu → Streaming during a session): this device sends the host no
	// input while it is on.
	let watch_init = state.config.lock().unwrap().watch_only;
	let watch_only = Arc::new(AtomicBool::new(watch_init));
	let (net_mode, relay) = {
		let cfg = state.config.lock().unwrap();
		(cfg.network_mode, cfg.relay.clone())
	};
	// A PlayStation host that sent its wake details (wake_store.rs): wake it first; a console in rest mode needs
	// about 20 s to come up and register, so a failed connect is tried again until then.
	let woke = crate::wake_store::wake(&app, &target);
	let wake_until = std::time::Instant::now() + std::time::Duration::from_secs(45);
	let (mut sess, peer_label) = loop {
		match connect_target(&app, &node, disc.clone(), &target, net_mode, &relay).await {
			Ok(c) => break c,
			Err(e) if woke && std::time::Instant::now() < wake_until => {
				tracing::info!(%target, error = %e, "wake: the host is not up yet; trying again");
				tokio::time::sleep(std::time::Duration::from_secs(3)).await;
				let _ = crate::wake_store::wake(&app, &target);
			}
			Err(e) => return Err(e),
		}
	};
	// The host's E2E-verified key â€” "reverse direction" lets exactly this host back in.
	let host_pubkey: Option<[u8; 32]> = sess.peer_pubkey().await.map(Into::into);
	// Real connection phase: the transport is now actually established (direct P2P or
	// relay). Tell the Connecting screen so it reflects the truth instead of guessing.
	let transport = match sess.transport() {
		Transport::Direct => "direct",
		Transport::Relay => "relay",
	}
	.to_string();
	let _ = app.emit(
		"conn-phase",
		ConnPhase {
			target: target.clone(),
			transport: transport.clone(),
		},
	);
	// Timeout on the auth handshake: if the host never answers (e.g. it opened the
	// session but its Allow/Deny popup was dismissed, or the link silently dropped
	// mid-handshake after connect), the recv_host_auth loop inside client_authenticate
	// has no deadline and would park forever. 40 s < the 45 s JS UI timeout so the
	// Rust future fails first and the JS catch sees a real error (not the JS timer's
	// synthetic CONNECT_TIMEOUT string). When the timeout fires the future is
	// cancelled; `sess` then falls out of scope when we return Err, which drops the
	// Session and closes the connection â€” the host's recv_client_auth sees Gone and
	// tears down its Allow/Deny state cleanly.
	const AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(40);
	let auth_result = tokio::time::timeout(
		AUTH_TIMEOUT,
		crate::auth::client_authenticate(
			&mut sess,
			&app,
			&pw_pending,
			&next_auth,
			&peer_label,
			crate::device_creds::saved_password(&app, &relay, &target).as_deref(),
		),
	)
	.await
	// The JS friendlyConnectError checks for the literal substring "connect-timed-out"
	// (the same sentinel the UI-side CONNECT_TIMEOUT constant uses) â€” returning it here
	// lets the JS route both the Rust-side and JS-side timeouts to the same friendly
	// connErr.timeout translation instead of showing the raw English string.
	.map_err(|_| "connect-timed-out".to_string())?;
	if !auth_result? {
		return Err(crate::i18n::t("err.denied").into());
	}
	// Default codec ("auto"): prefer H.265, but only when the HOST can actually encode
	// it â€” asked over the session (validated, hardware-only caps) BEFORE this client
	// writes its decoder SDP, so the SDP and the stream the host starts can never
	// disagree. Timeout/old host/empty caps â†’ H.264 (universally encodable).
	// SECURITY: no answer is NOT "empty caps". Defaulting used to drop the session to plain
	// (unencrypted) RTP whenever the caps exchange went missing for 2 s — which an on-path
	// attacker can force by dropping a few packets. Ask until the core gives up (~3 s of
	// resends) and fail the connect instead.
	let host_caps = match tokio::time::timeout(
		std::time::Duration::from_secs(5),
		pulsar_core::service::query_stream_caps(&mut sess),
	)
	.await
	{
		Ok(Ok(caps)) => caps,
		Ok(Err(e)) => {
			tracing::warn!(%e, "host caps query failed — refusing to stream without them");
			return Err(crate::i18n::t("err.hostCaps").into());
		}
		Err(_) => {
			tracing::warn!("host caps query timed out — refusing to stream without them");
			return Err(crate::i18n::t("err.hostCaps").into());
		}
	};
	tracing::info!(codecs = ?host_caps.codecs, encoders = ?host_caps.encoders, features = ?host_caps.features, "host caps received");
	// Touchpad pinch: real gesture to hosts that inject it, Ctrl + wheel to the rest.
	crate::kbdhook::set_host_pinch(
		host_caps.features.iter().any(|f| f == pulsar_core::service::media::FEAT_PINCH),
	);
	// 3 / 4-finger touchpad gestures: only to hosts that perform them (none to the rest).
	crate::gesture::set_host_gesture(
		host_caps.features.iter().any(|f| f == pulsar_core::service::media::FEAT_GESTURE),
	);
	// Pen / multi-touch: real events to hosts that inject them, mouse events to the rest
	// (hold.rs, pulsar-core `pen_touch::client`).
	let host_pen = host_caps.features.iter().any(|f| f == pulsar_core::service::media::FEAT_PEN);
	let host_touch = host_caps.features.iter().any(|f| f == pulsar_core::service::media::FEAT_TOUCH);
	// Windows: the renderer forwards WM_POINTER pen / touch itself, so the mouse hook must
	// not also forward the mouse Windows synthesizes from them.
	crate::kbdhook::set_host_pen_touch(host_pen, host_touch);
	// Media-over-session: carry the RTP inside the encrypted session (ONE external
	// socket: the same hole the control channel punched; symmetric NAT then works
	// via the relay). It is the only ENCRYPTED media path, so a host without it gets no
	// stream at all (never the old plaintext direct RTP).
	if !pulsar_core::service::media::encrypted_media(&host_caps.features) {
		tracing::warn!(features = ?host_caps.features, "host does not offer encrypted media (mos) — refusing a plaintext stream");
		return Err(crate::i18n::t("err.hostNoEncryptedMedia").into());
	}
	let mos = true;
	let host_nack = host_caps
		.features
		.iter()
		.any(|f| f == pulsar_core::service::media::FEAT_NACK);
	// Reference-frame invalidation: the host can do it (its renderer side is checked once the
	// renderer is up, see `host_rfi` below). Needs the media-over-session NACK path.
	let host_rfi_cap = mos && host_nack && host_caps.features.iter().any(|f| f == pulsar_core::service::media::FEAT_RFI);
	// This client's DECODE caps (startup probe). Unknown (probe still running /
	// macOS stub failure) â†’ assume the universal software pair. `incompat` maps a codec
	// to the host encoder families whose REAL bitstream this client can't decode even
	// though the codec validated against a conformant sample (the diagnosed rkmpp-HEVC Ã—
	// native-NVENC case) â€” used to prune the negotiated set below.
	let probed_decoders = state
		.local_caps
		.lock()
		.unwrap()
		.clone()
		.map(|lc| lc.decoders)
		.unwrap_or_default();
	let client_codecs: Vec<String> = if !probed_decoders.is_empty() {
		probed_decoders
			.iter()
			.filter(|d| d.ok)
			.map(|d| d.codec.clone())
			.collect()
	} else {
		vec!["h264".to_string(), "h265".to_string()]
	};
	let incompat = |codec: &str| -> Vec<String> {
		probed_decoders
			.iter()
			.find(|d| d.ok && d.codec == codec)
			.map(|d| d.incompatible_with.clone())
			.unwrap_or_default()
	};
	// Negotiated set = host-encodable âˆ© client-decodable, MINUS any codec whose client
	// decoder is known-incompatible with an encoder family the host actually has (it WILL
	// use its HW encoder for that codec â€” e.g. host nvenc â†’ HEVC over native NVENC, which
	// the Pi's rkmpp can't decode, so HEVC is dropped and "auto" lands on h264). "auto"
	// picks by quality (av1 > h265 > h264). The SDP is written from this AFTER the pick,
	// so the codec on the wire and the client's decoder can never disagree.
	let allowed: Vec<String> = host_caps
		.codecs
		.iter()
		.filter(|c| client_codecs.iter().any(|d| d == *c))
		.filter(|c| {
			let bad = incompat(c);
			let blocked = bad.iter().any(|f| host_caps.encoders.iter().any(|e| e == f));
			if blocked {
				tracing::info!(codec = %c, ?bad, "codec dropped: client decoder incompatible with host encoder family");
			}
			!blocked
		})
		.cloned()
		.collect();
	// Codecs this renderer decodes AND presents in 4:4:4 (startup probe), within the negotiated
	// set; travels in every request so the host encodes 4:4:4 only in one of them. Narrowed to
	// the session's pixel rate below (`yuv444_fits`) once that is known.
	let mut decode_yuv444: Vec<String> = probed_decoders
		.iter()
		.filter(|d| d.ok && d.yuv444 && allowed.contains(&d.codec))
		.map(|d| d.codec.clone())
		.collect();
	let yuv444_wanted = std::env::var_os("PULSAR_YUV444").is_some();
	// Codecs this client decodes in HARDWARE (probe `hw`): "auto" prefers them, so a box
	// with a software-only AV1 decoder (the MF AV1 extension on a GPU without the DXVA
	// profile) streams hardware HEVC instead of AV1 on the CPU — lower decode latency.
	let hw_codecs = hw_decoded_codecs(&probed_decoders);
	// The user's pick ("auto" or a codec) for the overlay's Codec row, not the resolved codec.
	let codec_pick = if codec.is_empty() { "auto".to_string() } else { codec.clone() };
	let codec = pick_codec(&codec, &allowed, &hw_codecs, &decode_yuv444, yuv444_wanted);
	tracing::info!(%codec, ?allowed, ?hw_codecs, "stream codec resolved");

	// Same machine? (loopback P2P) â†’ control would feed back, so flag it.
	let local = matches!(sess.transport(), Transport::Direct)
		&& sess
			.peer_addr()
			.await
			.map(|a| a.ip().is_loopback())
			.unwrap_or(false);

	// Start the local media intake only after auth (don't bind ports for a rejected
	// connection). The host streams to the viewer's ephemeral UDP ports.
	let view = viewer::start(mos)
		.await
		.map_err(|e| format!("{}: {e}", crate::i18n::t("err.videoRecv")))?;
	let ws_port = view.ws_port;
	let media_port = view.media_port;
	// Audio flows as a second RTP stream to its own port; the host streams to it
	// only when its audio policy says transmit (game mode always does).
	let audio_port = view.audio_port;

	// Native external player (opt-in): a hardware-decoded fullscreen player (ffplay on
	// Windows, mpv on Linux/macOS) fed by its own RTP port + SDP, instead of the in-webview
	// WebCodecs canvas; the host then streams video to that port. The DEFAULT is the
	// embedded webview canvas â€” on Windows WebView2 WebCodecs is GPU-accelerated, and on
	// Linux WebKitGTK's WebCodecs hardware-decodes via the installed GStreamer decoder
	// (Rockchip `mppvideodec` on RK3588), so the video stays embedded + controllable.
	// Falls back to the webview on any spawn failure.
	// Allocate the play id early â€” the Linux single-surface renderer keys its GL state by it.
	let id = state.next_play.fetch_add(1, Ordering::SeqCst);
	// An older Pulsar on the host skips the post-quantum upgrade: say so in-session
	// (drained on the play loop's 2 s tick).
	if !sess.is_pq().await {
		tracing::warn!("session is not post-quantum: the host runs an older Pulsar");
		crate::play_notice::push(id, crate::i18n::t("warn.notPqHost"));
	}
	// Settings â†’ "Optimize the stream before showing it" (Windows native renderer).
	let pre_optimize = cfg!(windows) && state.config.lock().unwrap().pre_optimize_stream;
	let mut native_child: Option<Child> = None;
	let mut video_port = media_port;
	#[allow(unused_mut)]
	let mut single_surface = false;
	// JSON-IPC socket for the embedded `--wid` mpv child (Faz 3 pause + Faz 4 stats share
	// ONE deterministic per-id path). Set only when that mpv child is actually spawned;
	// stays None for Windows ffplay and the single-surface renderer.
	#[allow(unused_mut)]
	let mut mpv_ipc_sock: Option<PathBuf> = None;
	// Faz 3 overlay: SDP + window id so set_overlay can kill+respawn the `--wid` mpv child
	// (revealing the webview menu). Set only by the default Linux `--wid` path below.
	#[allow(unused_mut, unused_assignments)]
	let mut mpv_sdp: Option<PathBuf> = None;
	#[allow(unused_mut, unused_assignments)]
	let mut mpv_wid: Option<u64> = None;
	// The `pulsar-vidsink` binary path when the native zero-copy renderer (not mpv) is in use.
	#[allow(unused_mut, unused_assignments)]
	let mut vidsink_bin_path: Option<String> = None;
	// Current vidsink display-rotation (degrees CW); refined by the host's DisplayRotation.
	#[allow(unused_mut, unused_assignments)]
	let mut vidsink_rotate_init: u32 = 0;
	// Native overlay renderer (`pulsar-render`) child + its stdin (shared with the stats thread
	// which feeds live `stat â€¦` lines). Spawned alongside the vidsink on the Linux native path.
	#[allow(unused_mut, unused_assignments)]
	let mut render_child: Option<Child> = None;
	// True when `render_child` is a REUSED resident renderer (Linux only).  On a failed
	// reconnect teardown_partial must NOT call stop_render_child on it â€” doing so destroys
	// the EGL context on the shared RK3588 Mali display and wedges WebKitGTK input (the
	// very wedge the resident model exists to prevent).  Instead we re-park it.
	#[allow(unused_mut, unused_assignments, unused_variables)]
	let mut render_child_is_resident: bool = false;
	// Shared live session id for the resident renderer's stdout reader (Linux only; None on
	// other platforms where the reader uses a fixed id for the renderer's single lifetime).
	#[allow(unused_mut, unused_assignments)]
	let mut render_live_id: Option<std::sync::Arc<std::sync::atomic::AtomicU64>> = None;
	let overlay_stdin: Arc<Mutex<Option<std::process::ChildStdin>>> = Arc::new(Mutex::new(None));
	let caps_line: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
	// Stdin-only renderer state remembered for a codec-switch respawn re-push.
	let render_seed: Arc<Mutex<RenderSeed>> = Arc::new(Mutex::new(RenderSeed::default()));
	// Every SDP temp file written for this session â€” tracked so stop_stream can delete
	// them (they're never overwritten because the port-based name is effectively unique
	// per session, and codec/monitor switches write a fresh one each time).
	let sdp_files: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
	// Linux/X11: the embedded webview (WebKitGTK WebCodecs) can't hardware-decode here â€” it
	// would software-decode + glitch AND add a webview hop to the video path. So the native
	// mpv renderer (rkmpp) is the DEFAULT. We first try the moonlight-style SINGLE SURFACE
	// (libmpv render API â†’ a GtkGLArea with the webview composited transparently on top, in
	// one window); on any failure we fall back to an embedded `--wid` mpv child. Elsewhere
	// (Windows WebView2 / macOS WKWebView hardware-decode fine in-webview) it stays opt-in.
	// All platforms render natively now (Moonlight-style, NO webview video â€” it was too slow).
	// Linux: pulsar-render (rkmpp). Windows: pulsar-render (Media Foundation + D3D11, embedded).
	// macOS: pulsar-render too (VideoToolbox decode + Metal, in a panel kept over the window;
	// mpv / ffplay only when it fails to start).
	let use_native = true;
	if use_native {
		// TODO(port-toctou): free_udp_port() binds an ephemeral UDP port, reads it, and
		// drops the socket â€” the renderer child below re-binds it moments later, so a
		// racing process can grab the port in the gap. A clean fix can't live here (the
		// CHILD owns the bind, not us, so we can't hold the socket open across the spawn
		// without blocking the child's bind); it belongs in native_view/spawn.rs (out of
		// scope), e.g. passing the bound socket fd to the child or retrying on bind failure.
		if let Some(vport) = native_view::free_udp_port() {
			match native_view::write_sdp(vport, &codec) {
				Ok(sdp) => {
					// Track for teardown on every platform (Windows ffplay/render path
					// below never stores `mpv_sdp`, so this is the only handle to it).
					sdp_files.lock().unwrap().push(sdp.clone());
					#[cfg(any(windows, target_os = "macos"))]
					{
						// macOS uses the same path: `pulsar-render` decodes with VideoToolbox and
						// presents with Metal in a panel it keeps over this window (`--wid` = the
						// window's windowNumber, see process::window_hwnd). mpv / ffplay are only
						// the fallback when it can't start.
						// DEFAULT Windows renderer: `pulsar-render` â€” Media Foundation HW decode +
						// D3D11 present in a CHILD HWND of the app window (`--wid`), replacing the
						// webview WebCodecs path (too slow). stdout: `vidsink-fps â€¦`/`ov â€¦`; stdin:
						// `stat â€¦`/`pace 0|1`. Falls back to ffplay (separate window) if the binary
						// is missing. Embedding needs the Tauri window's HWND.
						let hwnd = process::window_hwnd(&app);
						let pace_default = std::env::var("PULSAR_PACE")
							.map(|v| v == "1" || v == "on" || v == "true")
							.unwrap_or(false);
						// The preparing screen stays up until the adaptive bitrate has settled
						// (play::hold reveals the renderer + emits play-ready then).
						crate::render_stats::HOLD_REVEAL_ID.store(
							if pre_optimize { id } else { u64::MAX },
							std::sync::atomic::Ordering::SeqCst,
						);
						let mut rc = match hwnd {
							Some(h) => native_view::spawn_render_win(
								&process::render_bin(&app),
								&sdp,
								h,
								game_mode,
								pace_default,
								crate::i18n::lang(),
								pre_optimize,
							),
							None => {
								tracing::warn!("native render skipped: main window HWND unavailable");
								None
							}
						};
						if let Some(c) = rc.as_mut() {
							if let Some(out) = c.stdout.take() {
								crate::render_stats::start_render_reader(&app, id, out, None);
							}
							if let Some(si) = c.stdin.take() {
								*overlay_stdin.lock().unwrap() = Some(si);
							}
						}
						if let Some(c) = rc {
							tracing::info!(pid = c.id(), port = vport, "native renderer (pulsar-render) spawned");
							render_child = Some(c);
							video_port = vport;
							// Seed the egui overlay (same as the Linux branch): host caps filter
							// the codec/encoder rows; the audio line seeds the Ses toggles.
							{
								use std::io::Write as _;
								let enc = if encoder.is_empty() { "auto" } else { &encoder };
								let line = format!(
									"caps codecs={} encoders={} codec={} encoder={} conn={} displays={} curlabel={} watch={}",
									allowed.join(","),
									host_caps.encoders.join(","),
									codec,
									enc,
									if transport == "relay" { "Relay" } else { "P2P" },
									fmt_displays(&host_caps.displays),
									u8::from(cur_label),
									u8::from(watch_init)
								);
								if let Some(si) = overlay_stdin.lock().unwrap().as_mut() {
									let _ = writeln!(si, "{line}");
									let _ = writeln!(
										si,
										"audio tx=1 mute={} mic=0 q={}",
										if game_mode { 1 } else { 0 },
										aq_pref
									);
									let _ = writeln!(si, "{}", crate::master_volume::render_line());
									let _ = writeln!(si, "msens {}", crate::kbdhook::mouse_sensitivity());
									let _ = writeln!(si, "ptrfree {}", if crate::kbdhook::pointer_free() { 1 } else { 0 });
									let _ = writeln!(si, "{}", crate::kbdhook::local_cursor_line());
									let _ = writeln!(si, "{}", crate::kbdhook::ptrlock_line(id));
									let _ = writeln!(si, "{}", crate::winpin::render_line(id));
									let _ = writeln!(si, "{}", crate::pip::render_line(id));
									let _ = writeln!(si, "{}", crate::winalpha::render_line(id));
									let _ = writeln!(si, "{}", crate::kbdhook::pen_touch_line(host_pen, host_touch));
									let _ = writeln!(si, "{}", crate::native_view::upscalers_line());
									let _ = writeln!(si, "upscale {}", crate::native_view::upscale_mode());
									let _ = writeln!(si, "hostptrshow {}", if crate::kbdhook::host_cursor() { 1 } else { 0 });
									for l in crate::audio_devices::seed_lines() {
										let _ = writeln!(si, "{l}");
									}
									let _ = writeln!(si, "{}", crate::call::seed_line(id));
									if let Some(l) = crate::audio_apps::seed_line(id) {
										let _ = writeln!(si, "{l}");
									}
									// The saved picks already drive the controller: show them on the
									// overlay's rows too (they read "Auto" while a saved 10 Mbit limit
									// capped the stream, and "Auto" could not be picked back).
									let mut seed = render_seed.lock().unwrap();
									if let Some(res) = overlay_res_key(init_width, init_height) {
										let _ = writeln!(si, "res {res}");
										seed.res = Some(res);
									}
									if let Some(fps) = init_fps.filter(|&f| f > 0) {
										let _ = writeln!(si, "fps {fps}");
										seed.fps_sel = Some(fps.to_string());
									}
									if let Some(mbit) = init_bitrate_kbps.filter(|&k| k > 0).map(|k| k / 1000) {
										let _ = writeln!(si, "bitrate {mbit}");
										seed.bitrate = Some(mbit.to_string());
									}
								}
								*caps_line.lock().unwrap() = line;
								render_seed.lock().unwrap().audio = Some((true, game_mode, false));
							}
						} else {
							#[cfg(windows)]
							{
								if let Some(c) = native_view::spawn_ffplay(&process::ffplay_bin(&app), &sdp) {
									// Fallback: separate fullscreen ffplay window.
									tracing::warn!(pid = c.id(), port = vport, "pulsar-render failed, ffplay fallback window");
									native_child = Some(c);
									video_port = vport;
								} else {
									tracing::error!("both pulsar-render and ffplay failed to spawn - no video renderer");
								}
							}
							#[cfg(target_os = "macos")]
							{
								// Fallback: the mpv child (VideoToolbox, its own window), else the
								// bundled ffplay (software decode).
								tracing::warn!(port = vport, "macOS: pulsar-render failed, mpv / ffplay fallback window");
								let ipc = std::env::temp_dir().join(format!("pulsar-mpv-{id}.sock"));
								match native_view::spawn_mpv(&sdp, None, &ipc) {
									Some(c) => {
										tracing::info!(pid = c.id(), port = vport, "macOS mpv video renderer spawned");
										native_child = Some(c);
										video_port = vport;
										mpv_ipc_sock = Some(ipc);
									}
									// mpv missing/unrunnable used to be SILENTLY swallowed (the old
									// `Err(_) => {}`), leaving the user on a black session with no idea why.
									// Surface it now: a clear `tracing::error` AND a translated video error on
									// `host-stats` (below). The session still proceeds — the overlay below +
									// the control channel come up; only the video is missing — so this is a
									// degraded-not-fatal notice, NOT a `play-ended` teardown.
									None => {
										// No mpv: fall back to the BUNDLED ffplay (software decode, its own
										// window) so a fresh Mac shows video with nothing installed. mpv stays
										// the preferred player (VideoToolbox zero-copy) whenever it is present.
										let ffplay = process::ffplay_bin(&app);
										match native_view::spawn_ffplay(&ffplay, &sdp) {
											Some(c) => {
												tracing::warn!(
													pid = c.id(),
													port = vport,
													"macOS: mpv unavailable — bundled ffplay renders the video (software decode)"
												);
												native_child = Some(c);
												video_port = vport;
											}
											None => {
												// pulsar-render, mpv and the bundled ffplay all failed. Say so as the
												// session's video error ("!" on `host-stats`; "!@<key>" = an i18n key
												// the UI translates, see media.svelte.ts) rather than leaving a
												// silent black session; the overlay + control channel still come up,
												// so this is degraded-not-fatal.
												tracing::error!(
													"macOS: the built-in renderer (pulsar-render) failed to start and neither mpv nor the bundled ffplay could be spawned — video unavailable"
												);
												let _ = app.emit(
													"host-stats",
													crate::events::PlayStats {
														id,
														label: "!@session.rendererFailed".to_string(),
													},
												);
											}
										}
									}
								}
							}
						}
					}
					#[cfg(all(unix, not(target_os = "macos")))]
					{
						// The moonlight-style SINGLE SURFACE (libmpvâ†’GtkGLArea + webview overlay)
						// is OPT-IN (`PULSAR_SINGLE_SURFACE=1`) while the final webview-over-GLArea
						// transparency compositing is sorted; it renders rkmpp video + control
						// already, but the webview composites opaque over the GLArea on this GTK3
						// stack. The DEFAULT Linux path is the proven embedded `--wid` mpv child.
						let installed = if std::env::var_os("PULSAR_SINGLE_SURFACE").is_some() {
							let sdp_s = sdp.to_string_lossy().into_owned();
							let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
							let app2 = app.clone();
							let posted = app
								.run_on_main_thread(move || {
									let _ = tx.send(crate::render::install_single_surface(
										&app2, id, sdp_s,
									));
								})
								.is_ok();
							match (posted, rx.await) {
								(true, Ok(Ok(()))) => true,
								(true, Ok(Err(_))) => false,
								_ => false,
							}
						} else {
							false
						};
						if installed {
							single_surface = true;
							video_port = vport;
						} else {
							// Resident renderer: if a previous session's `pulsar-render` is parked
							// (hidden but EGL-context alive), reuse it instead of spawning a new
							// child. Spawning a new one would destroy-and-recreate the EGL context
							// (the old child's eglDestroyContext fires when the process exits), which
							// on RK3588 corrupts WebKitGTK's shared Mali GL (wedges click input).
							// Reuse: take one child from the pool, re-register its GDK container
							// under the new session id, send `show` + `reopen <new-sdp>` + new caps.
							// The pool may hold several parked renderers when multiple concurrent tabs
							// ended â€” pop the first entry (LIFO is fine; all are equivalent).
							let resident = state.resident_render.lock().unwrap().pop();
							// Shared session id for the reader thread: when reusing the resident,
							// update this Arc so the existing reader tags events with the new id;
							// when spawning fresh, pass it to start_render_reader so the new reader
							// uses it (allowing future reuse on the NEXT reconnect).
							let cur_live_id = {
								use std::sync::atomic::AtomicU64;
								resident
									.as_ref()
									.map(|r| {
										// Update in-place so the RUNNING reader picks up the new id.
										r.live_id.store(id, std::sync::atomic::Ordering::Relaxed);
										r.live_id.clone()
									})
									.unwrap_or_else(|| std::sync::Arc::new(AtomicU64::new(id)))
							};
							render_live_id = Some(cur_live_id.clone());
							let toplevel = crate::render::window_xid(&app).await;
							// In-app container: a pass-through child GdkWindow the renderer embeds
							// into. The frontend positions it over the session tab's content area
							// (`native_view_rect`), so the video renders INSIDE the app â€” tabs and
							// chrome stay visible/clickable â€” instead of covering the whole window.
							// Falls back to the toplevel XID (old full-window embed) and then to a
							// standalone renderer window if there's no XID at all.
							// When reusing the resident, the existing container (kept alive at session
							// end) is re-registered under the new id â€” no new X window is created.
							let wid: Option<u64> = if let Some(ref res) = resident {
								// Re-register the kept container under the new session id.
								crate::render::rename_native_container(
									&app,
									res.container_id,
									id,
								);
								// The renderer is still embedded in that container (it has been
								// idle-looping with the window unmapped). The wid for reconnect
								// re-use is whatever the container's X11 XID already is â€” the
								// renderer's `--wid` arg was set at spawn and doesn't change; we
								// just need `mpv_wid` bookkeeping for any future codec-switch respawn.
								// Re-read it so codec-switch respawn uses the correct XID.
								crate::render::container_xid(&app, id).await
							} else {
								let container = match toplevel {
									Some(_) => crate::render::create_native_container(&app, id).await,
									None => None,
								};
								container.or(toplevel)
							};
							// DEFAULT Linux renderer: `pulsar-render` â€” a SINGLE-SURFACE native
							// renderer doing rkmpp video + the egui overlay in ONE child window of the
							// app (`--wid`). The overlay is a child of the app window, so it moves/
							// clips/stacks WITH it (the earlier separate vidsink + override-redirect
							// overlay desynced on move and floated above other apps). stdout carries
							// `vidsink-fps â€¦` (HUD) + `ov â€¦` (interaction). Falls back to the old
							// vidsink/mpv if the binary is missing or PULSAR_USE_MPV=1.
							let rbin = process::render_bin(&app);
							// Frame-pacing startup default (env; the frontend re-applies the
							// persisted ui.framePacing live once the session is up).
							let pace_default = std::env::var("PULSAR_PACE")
								.map(|v| v == "1" || v == "on" || v == "true")
								.unwrap_or(false);
							// Try the resident renderer first; fall back to a fresh spawn.
							// Belt-and-suspenders liveness check: even if stop_stream's guard
							// should have caught a dead renderer at park time, probe again here
							// so a race (child dies between stop_stream's try_wait and now) or
							// an unexpected code path cannot poison this session with a dead
							// process. If the child has exited, drop the resident and fall
							// through to the fresh-spawn path.
							let resident = resident.and_then(|mut res| {
								match res.child.try_wait() {
									Ok(None) => Some(res), // still running â€” safe to reuse
									Ok(Some(status)) => {
										tracing::warn!(
											pid = res.child.id(),
											?status,
											"parked pulsar-render already exited â€” dropping dead resident, spawning fresh"
										);
										let _ = res.child.wait();
										None
									}
									Err(e) => {
										tracing::warn!(
											pid = res.child.id(),
											err = %e,
											"try_wait on parked pulsar-render failed â€” treating as dead, spawning fresh"
										);
										None
									}
								}
							});
							let mut rc = if let Some(res) = resident {
								use std::io::Write as _;
								// Activate the resident: show the window + switch to the new SDP.
								// If the session mode changed (gameâ†’remote or remoteâ†’game) send a
								// `mode` command so the renderer updates its overlay personality and
								// pace ceiling â€” the `--mode` arg was set at original spawn and never
								// changes otherwise, causing the wrong menu/look/ceiling on reconnect.
								if let Some(si) = res.stdin.lock().unwrap().as_mut() {
									if res.game_mode != game_mode {
										let _ = writeln!(
											si,
											"mode {}",
											if game_mode { "game" } else { "remote" }
										);
									}
									let _ = writeln!(si, "reopen {}", sdp.display());
									let _ = writeln!(si, "show");
									let _ = si.flush();
								}
								tracing::info!(
									pid = res.child.id(),
									resident_game_mode = res.game_mode,
									new_game_mode = game_mode,
									"reusing resident pulsar-render for reconnect"
								);
								// Reconstitute as a Child for the session bookkeeping path below.
								// The stdin was already taken into render_stdin at the previous spawn;
								// here we restore the shared Arc so the session's stat/pace writers
								// find it in the same Arc they already hold.
								*overlay_stdin.lock().unwrap() = res.stdin.lock().unwrap().take();
								// Mark as reused resident so teardown_partial re-parks instead of
								// killing if request_launch / request_stream fails below.
								render_child_is_resident = true;
								Some(res.child)
							} else if std::env::var_os("PULSAR_USE_MPV").is_some() {
								None
							} else {
								native_view::spawn_render(
									&rbin,
									&sdp,
									wid,
									game_mode,
									pace_default,
									crate::i18n::lang(),
								)
							};
							if let Some(c) = rc.as_mut() {
								// Only take stdout/stdin for a freshly-spawned renderer
								// (resident had them taken at the original spawn).
								if c.stdout.is_some() {
									if let Some(out) = c.stdout.take() {
										// Pass the live_id Arc so the reader can have its id
										// updated on the next reconnect (resident model).
										crate::render_stats::start_render_reader(
											&app,
											id,
											out,
											Some(cur_live_id.clone()),
										);
									}
								}
								// Capture the renderer's stdin so set_frame_pacing (and the HUD
								// stat writer) can push `pace 0|1` / `stat â€¦` lines to it live.
								// (Resident path: stdin was already placed in overlay_stdin above.)
								if c.stdin.is_some() {
									if let Some(si) = c.stdin.take() {
										*overlay_stdin.lock().unwrap() = Some(si);
									}
								}
							}
							if let Some(c) = rc {
								render_child = Some(c);
								video_port = vport;
								mpv_sdp = Some(sdp.clone());
								mpv_wid = wid;
								// Seed the egui overlay: host caps (filters its codec/encoder
								// rows) + the active request (so it doesn't show "Otomatik"
								// while an explicit codec/encoder is live).
								{
									use std::io::Write as _;
									let enc = if encoder.is_empty() { "auto" } else { &encoder };
									let line = format!(
										"caps codecs={} encoders={} codec={} encoder={} conn={} displays={} curlabel={} watch={}",
										allowed.join(","),
										host_caps.encoders.join(","),
										codec_pick,
										enc,
										if transport == "relay" { "Relay" } else { "P2P" },
										fmt_displays(&host_caps.displays),
										u8::from(cur_label),
										u8::from(watch_init)
									);
									if let Some(si) = overlay_stdin.lock().unwrap().as_mut() {
										let _ = writeln!(si, "{line}");
										// Seed the overlay's Ses section with the session's
										// starting audio policy (game mode mutes the host).
										let _ = writeln!(
											si,
											"audio tx=1 mute={} mic=0 q={}",
											if game_mode { 1 } else { 0 },
											aq_pref
										);
										let _ = writeln!(si, "{}", crate::master_volume::render_line());
										let _ = writeln!(si, "msens {}", crate::kbdhook::mouse_sensitivity());
										let _ = writeln!(si, "ptrfree {}", if crate::kbdhook::pointer_free() { 1 } else { 0 });
										let _ = writeln!(si, "{}", crate::kbdhook::local_cursor_line());
										let _ = writeln!(si, "{}", crate::kbdhook::ptrlock_line(id));
										let _ = writeln!(si, "{}", crate::winpin::render_line(id));
										let _ = writeln!(si, "{}", crate::pip::render_line(id));
										let _ = writeln!(si, "{}", crate::winalpha::render_line(id));
										let _ = writeln!(si, "{}", crate::kbdhook::pen_touch_line(host_pen, host_touch));
										let _ = writeln!(si, "{}", crate::native_view::upscalers_line());
										let _ = writeln!(si, "upscale {}", crate::native_view::upscale_mode());
										let _ = writeln!(si, "hostptrshow {}", if crate::kbdhook::host_cursor() { 1 } else { 0 });
										for l in crate::audio_devices::seed_lines() {
											let _ = writeln!(si, "{l}");
										}
										let _ = writeln!(si, "{}", crate::call::seed_line(id));
										if let Some(l) = crate::audio_apps::seed_line(id) {
											let _ = writeln!(si, "{l}");
										}
									}
									*caps_line.lock().unwrap() = line;
									render_seed.lock().unwrap().audio =
										Some((true, game_mode, false));
								}
							} else {
								// mpv fallback (no overlay). Deterministic per-id IPC socket.
								let ipc =
									std::env::temp_dir().join(format!("pulsar-mpv-{id}.sock"));
								if let Some(c) = native_view::spawn_mpv(&sdp, wid, &ipc) {
									native_child = Some(c);
									video_port = vport;
									mpv_ipc_sock = Some(ipc.clone());
									mpv_sdp = Some(sdp.clone());
									mpv_wid = wid;
									crate::render::start_mpv_ipc_stats(
										&app,
										id,
										ipc,
										wid.is_none(),
									);
								}
							}
						}
					}
				}
				Err(_) => {}
			}
		}
	}
	let native = native_child.is_some() || single_surface || render_child.is_some();
	// Reference-frame invalidation: pulsar-render reports a lost frame's packets and resumes at
	// the host's tagged recovery frame instead of waiting for a keyframe (H.264 / HEVC; the tag
	// is an SEI; `stream/rtp.rs` RFI_MODE) — on Windows, macOS and Linux alike.
	let host_rfi = rfi_client(
		host_rfi_cap,
		render_child.is_some(),
		cfg!(target_os = "linux"),
		native_view::video_unix_name(video_port).is_some(),
		std::env::var("PULSAR_RFI").ok().as_deref(),
	);

	if !game_id.is_empty() {
		if let Err(e) = request_launch(&mut sess, &game_id).await {
			// Park ANY live pulsar-render child instead of killing it â€” regardless of whether
			// it was a reused resident or a freshly-spawned one. On RK3588 the EGL context is
			// shared with WebKitGTK's Mali display: destroying it (even via clean SIGTERM) wedges
			// WebKit click input with no in-session recovery. The reuse guard previously checked
			// `render_child_is_resident` but a fresh renderer on an empty pool carries the same
			// risk â€” it is live and rendering into the same shared Mali EGL surface.
			#[cfg(all(unix, not(target_os = "macos")))]
			let render_child_parked = if let Some(child) = render_child.take() {
				use std::io::Write as _;
				if let Some(si) = overlay_stdin.lock().unwrap().as_mut() {
					let _ = writeln!(si, "hide");
					let _ = si.flush();
				}
				let live_id = render_live_id.clone().unwrap_or_else(|| {
					std::sync::Arc::new(std::sync::atomic::AtomicU64::new(id))
				});
				state.resident_render.lock().unwrap().push(ResidentRender {
					child,
					stdin: overlay_stdin.clone(),
					container_id: id,
					live_id,
					game_mode,
				});
				// Reap idle residents beyond the live pane count (split_pane_count, min 1) now that we pushed.
				reap_excess_resident_pool(&app, &*state, state.split_pane_count.load(Ordering::SeqCst).max(1));
				tracing::info!(
					session_id = id,
					was_resident = render_child_is_resident,
					"request_launch failed: parked renderer (EGL context preserved)",
				);
				true
			} else {
				false
			};
			#[cfg(not(all(unix, not(target_os = "macos"))))]
			let render_child_parked = false;
			// Clean up the viewer + native renderer we already brought up before bailing.
			// preserve_native_container: if we parked the render child above, its GDK container
			// must stay alive so the renderer's --wid X parent remains valid for the next connect.
			teardown_partial(
				&app,
				id,
				single_surface,
				render_child_parked,
				view,
				vec![native_child, render_child],
			)
			.await;
			return Err(e.to_string());
		}
	}
	// Held copies so the session menu can re-request the stream at a new resolution.
	let codec_h = codec.clone();
	let encoder_h = encoder.clone();
	// HDR: the UI setting persisted in stream_cfg (Settings → Display). It is only ASKED for
	// when it can work end to end (`hdr_possible`): the host streams real HDR10 (FEAT_HDR —
	// a Windows NVENC host; it still sends SDR when its monitor is not in HDR mode), the codec
	// has a 10-bit profile (HEVC / AV1) and this client's renderer decodes it (`ten_bit`) and
	// can show it (HDR10 output on an HDR monitor, tone-mapped to SDR otherwise). The PULSAR_HDR
	// env var is a debug override that asks regardless.
	// The same decision is re-made in hold.rs whenever the codec changes (HdrNeg::want).
	let (hdr_pref, hdr_suggest) = {
		let c = state.stream_cfg.lock().unwrap();
		(c.hdr, c.hdr_suggest)
	};
	let hdr_neg = HdrNeg {
		pref: hdr_pref,
		host: host_caps.features.iter().any(|f| f == pulsar_core::service::media::FEAT_HDR),
		ten_bit: probed_decoders.iter().filter(|d| d.ok && d.ten_bit).map(|d| d.codec.clone()).collect(),
		force: std::env::var_os("PULSAR_HDR").is_some(),
		suggest: hdr_suggest,
		mon_hdr: host_caps.displays.iter().map(|d| (d.idx, d.hdr)).collect(),
	};
	if hdr_neg.pref && !hdr_neg.want(&codec) {
		tracing::info!(%codec, features = ?host_caps.features, ten_bit = ?hdr_neg.ten_bit, "HDR asked in Settings but not possible end to end — SDR stream");
	}
	let req_hdr = hdr_neg.want(&codec);
	// Quality bias from the Settings â†’ Display 'VarsayÄ±lan kalite' control (ui.quality).
	// "hq" â†’ Quality, "fast" â†’ Latency; "auto" (or absent) defers to the mode-natural default
	// (game=Latency, remote=Quality). Also seeded into hold_session so re-requests (adaptive
	// bitrate steps + session-menu changes) preserve the user's chosen bias.
	let req_quality = match quality.as_deref() {
		Some("hq") => QualityPref::Quality,
		Some("fast") => QualityPref::Latency,
		_ => if game_mode { QualityPref::Latency } else { QualityPref::Quality },
	};
	// Linux/Pi native renderer caps. mpv 0.34 here decodes with rkmpp but the gpu VO has
	// no DRM_PRIMEâ†’EGL interop on this build, so every frame is HW-DOWNLOADED (GPUâ†’CPU)
	// and re-uploaded for Panfrost GL â€” far too slow to drain a 1440p60 high-bitrate
	// stream. The UDP socket then overflows (measured ~1.7k dropped pkt/s â†’ ~90% loss â†’
	// ~3 fps + seconds of latency). So the Linux native path asks the host for a stream
	// it can actually keep up with (720p60 @ 10 Mbit default), instead of deferring to the
	// host's heavy native resolution. Webview clients (Win/macOS WebCodecs) and the menu's
	// own resolution selector are unaffected (0 = host default). Env-overridable for tuning:
	// PULSAR_W / PULSAR_H / PULSAR_FPS / PULSAR_KBPS.
	// mpv 0.34 on the Pi sustains only ~25 Mpx/s through its rkmppâ†’HW-downloadâ†’Panfrost-GL
	// path, so a 960x540@30 (â‰ˆ16 Mpx/s) default stays inside that envelope: mpv keeps up, the
	// socket buffer doesn't fill, latency stays low. (720p60 = 55 Mpx/s overran it â†’ the
	// 3 fps + multi-second lag.) Bump via the in-app resolution menu or PULSAR_W/H/FPS/KBPS
	// once the Pi runs a zero-copy mpv build. Webview clients defer to the host (0).
	// "Auto" fps targets the client's display refresh (nearest of 30/60/120).
	let auto_fps = client_auto_fps(&app).await;
	let client_fps = auto_fps;
	// The monitor this session starts on (the picker's choice, else the primary): its size and
	// refresh rate bound the stream (a second monitor at 144 Hz / 1440p is not the primary).
	let start_disp = host_caps
		.displays
		.iter()
		.find(|d| Some(d.idx) == display_idx)
		.or_else(|| host_caps.displays.iter().find(|d| d.primary))
		.or(host_caps.displays.first());
	// The host can't capture new frames faster than its own panel refreshes: cap the target.
	let host_hz = start_disp.map(|d| d.refresh_hz).unwrap_or(0);
	let auto_fps = if host_hz > 1 { auto_fps.min(crate::util::nearest_fps(host_hz)) } else { auto_fps };
	tracing::info!(auto_fps, host_hz, "stream fps target (client display refresh, capped by the host's)");
	// A host with no hardware encoder (x264 on the CPU) can't encode a high-refresh stream in
	// real time: its frames queue up and the picture stutters at any bitrate. Start such a
	// host at â‰¤ 60 fps; the adaptive ladder goes lower if it still can't keep up.
	let host_sw_only = !host_caps.encoders.is_empty() && host_caps.encoders.iter().all(|e| e == "software");
	let auto_fps = if host_sw_only { auto_fps.min(60) } else { auto_fps };
	let client_fps = if host_sw_only { client_fps.min(60) } else { client_fps };
	// Every host monitor (idx, w, h, Hz) â€” a monitor switch mid-session rebuilds the ladder.
	let host_displays: Vec<(u32, u32, u32, u32)> =
		host_caps.displays.iter().map(|d| (d.idx, d.width, d.height, d.refresh_hz)).collect();
	let (req_w, req_h, req_fps, req_kbps) = if native && cfg!(target_os = "linux") {
		let g = |k: &str, d: u32| {
			std::env::var(k)
				.ok()
				.and_then(|v| v.parse().ok())
				.unwrap_or(d)
		};
		if render_child.is_some() {
			// Native zero-copy single-surface renderer (rkmppâ†’DRM_PRIMEâ†’EGL): sustains a full
			// stream easily. Default 1080p; fps follows the client's display refresh (auto).
			(
				g("PULSAR_W", 1920),
				g("PULSAR_H", 1080),
				g("PULSAR_FPS", auto_fps),
				g("PULSAR_KBPS", 15_000),
			)
		} else if vidsink_bin_path.is_some() {
			// Native zero-copy vidsink (rkmppâ†’DRM_PRIMEâ†’EGL): proven 468 fps @1080p / 264 @1440p
			// on this Pi, so it easily sustains a full stream. Default 1080p; auto fps.
			(
				g("PULSAR_W", 1920),
				g("PULSAR_H", 1080),
				g("PULSAR_FPS", auto_fps),
				g("PULSAR_KBPS", 15_000),
			)
		} else {
			// mpv fallback (no DRM_PRIMEâ†’EGL interop â†’ HW-downloads every frame): keep the light
			// 540p30 cap so it can keep up / not overflow the socket.
			(
				g("PULSAR_W", 960),
				g("PULSAR_H", 540),
				g("PULSAR_FPS", 30),
				g("PULSAR_KBPS", 6_000),
			)
		}
	} else {
		// Size + bitrate: the host's defaults. Frame rate: this display's refresh (capped by the
		// host's) â€” the ladder then steps it down through the common rates when it can't hold.
		(0, 0, auto_fps, 0)
	};
	// Relay per-session rate cap (kbit/s, 0 = uncapped): when this session is RELAYED the relay
	// forwards the media, so its per-session forwarding cap (advertised in PeerFound) applies.
	// Clamp the requested bitrate to ~90% of it (headroom for audio + RTP/IP overhead) so the
	// encoder STARTS within the pipe instead of overshooting and waiting for the loss-driven ABR
	// to ramp down (the bad first ~20 s the maintainer flagged). Direct/P2P sessions (cap 0 or
	// non-relay transport) are untouched â€” full quality immediately. `0` requested = host default,
	// which under a cap would overshoot, so we pin it to the cap instead.
	let cap_kbps = if matches!(sess.transport(), Transport::Relay) && sess.rate_cap_kbps() > 0 {
		(sess.rate_cap_kbps() * 9 / 10).max(2_000)
	} else {
		0
	};
	// The rate asked for before any relay clamp: a mid-session upgrade to a direct path goes
	// back to it (hold.rs `direct_cap_kbps`).
	let req_kbps_unclamped = req_kbps;
	let req_kbps = if cap_kbps > 0 {
		if req_kbps == 0 { cap_kbps } else { req_kbps.min(cap_kbps) }
	} else {
		req_kbps
	};
	if cap_kbps > 0 {
		tracing::info!(cap_kbps, req_kbps, "relayed session: clamped stream bitrate to per-session cap");
	}
	// â”€â”€ The shared adaptive controller (`pulsar_core::adapt`, Phases 0â€“3) â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
	// Built here so the FIRST request already carries its start point and rate; hold.rs
	// feeds it (loss / RTT / frame arrivals) and actuates its decisions.
	let native_dims = {
		// The client's configured maximum bounds the ladder (a deliberate 1080p default must
		// not become 1440p because the host's monitor is); otherwise the host's primary display.
		let (w, h) = if req_w > 0 && req_h > 0 {
			(req_w, req_h)
		} else {
			start_disp.map(|d| (d.width, d.height)).unwrap_or((0, 0))
		};
		(w, h, req_fps)
	};
	let peer_key = target.clone();
	// 0 (host default) means the cap is unknown: allow what a crystal-clear picture of the
	// native point needs (scaled by pixels, fps and codec â€” see `auto_cap_kbps`) and let the
	// controller find the path's real budget under it. (Was a flat 15 Mbit: a 1200p120 game
	// stream on a fast LAN never got past it.)
	let cap_for_ctl = if req_kbps > 0 { req_kbps } else { auto_cap_kbps(&codec_h, native_dims, game_mode) };
	let direct_cap_kbps = if req_kbps_unclamped > 0 {
		req_kbps_unclamped
	} else {
		auto_cap_kbps(&codec_h, native_dims, game_mode)
	};
	// The memory is per peer AND per kind of path (LAN / internet / relay): the same host over
	// the home LAN and over a tethered phone are different paths, and a LAN rate seeding a
	// mobile session started it far above the link (the 2026-11-09 field collapse).
	// Overlay VPNs (ZeroTier / WireGuard / Tailscale) are classified `Wan` even with a
	// private address (interface check + the measured round trip when the path choice ran).
	let class_rtt = match sess.path_latency().await {
		Some((d, r)) => match sess.transport() {
			Transport::Direct => d,
			Transport::Relay => r,
		},
		None => None,
	};
	let path_class = crate::adapt_memory::classify(
		sess.transport(),
		sess.peer_addr().await.map(|a| a.ip()),
		class_rtt,
	);
	// The memory seeds 60 % of the last clean rate, but never under ~2 Mbit: one bad session
	// (e.g. a host that couldn't keep up) must not start every later one at the floor.
	// (Pre-optimized sessions used to start at 6 Mbit or more â€” on a ~10 Mbit mobile link
	// that opened with 40 % loss; they now start like any other session.)
	let hint = crate::adapt_memory::hint(&app, &peer_key, path_class)
		.map(|k| (k * 3 / 5).max(2_000).clamp(pulsar_core::adapt::FLOOR_KBPS, cap_for_ctl));
	// Does this client's route run over a phone (USB / Wi-Fi tether, a cellular modem)? Such a
	// link reads its burst in the 1 s probe and stalls on handovers: the controller starts it
	// lower and climbs gently. `PULSAR_MOBILE=0|1` overrides the detection (A/B, field tests).
	let link = {
		let peer_ip = sess.peer_addr().await.map(|a| a.ip());
		match std::env::var("PULSAR_MOBILE").as_deref() {
			Ok("1") => crate::mobile_link::LinkKind::Mobile("PULSAR_MOBILE=1".into()),
			Ok("0") => crate::mobile_link::LinkKind::Fixed,
			_ => tokio::task::spawn_blocking(move || crate::mobile_link::detect(peer_ip))
				.await
				.unwrap_or(crate::mobile_link::LinkKind::Unknown),
		}
	};
	// Session-start bandwidth probe (pulsar-core `adapt::probe`): ~1 s of packet trains at
	// rising rates, measured before the stream starts, so the first picture already comes at
	// the rate the path holds instead of after an 8-10 s climb from a cautious 4 Mbit (which
	// the preparing screen's 8 s limit cut short, and which on a thin mobile link ran into the
	// policer before it settled). It picks the START only; the controller adapts as before.
	// The measured rate replaces the per-path memory, which may describe an older link.
	let probe_cap = match init_bitrate_kbps.filter(|&k| k > 0) {
		Some(user) => user.min(cap_for_ctl),
		None => cap_for_ctl,
	};
	let probe = if mos
		&& host_caps.features.iter().any(|f| f == pulsar_core::service::media::FEAT_PROBE)
		&& std::env::var("PULSAR_PROBE").map(|v| v != "0").unwrap_or(true)
	{
		let rtt = match sess.path_latency().await {
			Some((d, r)) => match sess.transport() {
				Transport::Direct => d.or(r),
				Transport::Relay => r.or(d),
			},
			None => None,
		}
		.unwrap_or(100.0);
		let rates = pulsar_core::adapt::probe::plan_rates(probe_cap);
		let started = std::time::Instant::now();
		match pulsar_core::service::run_probe(&mut sess, rates, pulsar_core::adapt::probe::TRAIN_MS, rtt).await {
			Ok(Some(e)) => {
				let trains: Vec<String> = e
					.trains
					.iter()
					.map(|t| {
						format!(
							"{}k:{}k/{:.0}%/{:+.0}ms{}",
							t.rate_kbps,
							t.delivered_kbps,
							t.loss * 100.0,
							t.delay_growth_ms,
							if t.clean { "" } else { "!" }
						)
					})
					.collect();
				tracing::info!(
					kbps = e.kbps,
					at_least = e.at_least,
					ms = started.elapsed().as_millis() as u64,
					?trains,
					"bandwidth probe"
				);
				let _ = app.emit(
					"conn-probe",
					ConnProbe { target: target.clone(), kbps: e.kbps, at_least: e.at_least },
				);
				Some(e)
			}
			Ok(None) => {
				tracing::info!(ms = started.elapsed().as_millis() as u64, "bandwidth probe: nothing came back");
				None
			}
			Err(e) => {
				tracing::warn!(%e, "bandwidth probe failed");
				None
			}
		}
	} else {
		None
	};
	// Audio quality: the user's pick, or for "auto" the highest this path carries.
	let host_audio_raw =
		host_caps.features.iter().any(|f| f == pulsar_core::service::media::FEAT_AUDIO_RAW);
	// Asked on every LAN path (off the session loop: it spawns `networksetup` on macOS): it
	// picks the Raw audio quality AND the native player's jitter ceiling (a Wi-Fi client keeps
	// the full one for its power-save / scan stalls).
	let client_wifi = if path_class == crate::adapt_memory::PathClass::Lan {
		let peer_ip = sess.peer_addr().await.map(|a| a.ip());
		tokio::task::spawn_blocking(move || crate::mobile_link::wifi(peer_ip)).await.ok().flatten() == Some(true)
	} else {
		false
	};
	let auto_audio =
		auto_audio_quality(probe.as_ref().map(|e| e.kbps), path_class, host_audio_raw, client_wifi);
	let audio_quality = audio_quality_for(&aq_pref, auto_audio, host_audio_raw);
	tracing::info!(pref = %aq_pref, auto = ?auto_audio, quality = ?audio_quality, client_wifi, "audio quality");
	let mut acfg = pulsar_core::adapt::Config::new(pulsar_core::adapt::codec_from_wire(&codec_h), cap_for_ctl);
	acfg.native = native_dims;
	// No memory of this path â†’ 0: the controller starts cautiously (min(cap, ~4 Mbit)) and
	// probes up, instead of opening at the cap.
	acfg.start_kbps = hint.unwrap_or(0);
	if let Some(e) = &probe {
		// 80 % of the measured rate: room for parity, retransmits and the measurement's own
		// error (a policer's bucket can read a little high). No startup ramp on top â€” the
		// probe already did that job; later climbs follow the controller's normal probing.
		acfg.start_kbps = (e.kbps as u64 * 4 / 5).clamp(pulsar_core::adapt::FLOOR_KBPS as u64, cap_for_ctl as u64) as u32;
		acfg.startup_windows = 0;
	}
	// Only the Linux libav renderer resumes on a partially intra-refreshed picture (libav
	// conceals the lost reference). Windows and macOS heal a loss by reference-frame
	// invalidation instead (`host_rfi`, with pulsar-render; the 2026-11-08 IR attempt on Windows
	// overflowed the AU queue — see stream/rtp.rs IR_MODE); their flip is the short GOP, which an
	// RFI host absorbs, and only the mpv / ffplay fallback (no RFI) really gets one. On Linux the
	// controller's intra-refresh flip becomes the short GOP while RFI reaches the current codec
	// (`hold.rs` `flip_recovery`, re-derived on a codec switch): a flip to intra refresh turns
	// RFI off (`rfi 0`) while a host that cannot start a rolling intra wave mid-session keeps its
	// long GOP — every loss then smeared until the next safety IDR. On AV1 (no recovery tag) the
	// flip stays intra refresh.
	let rfi_req = host_rfi && codec != "av1";
	acfg.ir_capable = cfg!(target_os = "linux");
	// A game session over a WAN / phone link: loss there is a given, and on Windows each one the
	// host's RFI can't reach (a handover stall is seconds long) became a keyframe — 5-10× a frame,
	// re-flooding the weak link (2026-11-15 tether). An intra-refresh stream heals within its
	// wave instead, with no keyframe at all; the renderer drops a hole fast in game mode on a
	// high-RTT path (hold.rs `fast_drop`), so the burst that overflowed its AU queue in the
	// 2026-11-08 IR attempt (stream/rtp.rs IR_MODE) no longer happens. Only from hosts whose
	// encoder really refreshes (`FEAT_IR`), and the session STARTS in it (no mid-session encoder
	// rebuild for the flip). LAN keeps RFI. `PULSAR_IR=0` keeps RFI everywhere, `=1` forces IR.
	let host_ir = host_caps.features.iter().any(|f| f == pulsar_core::service::media::FEAT_IR);
	let start_rtt_ms = match sess.path_latency().await {
		Some((d, r)) => d.or(r).unwrap_or(0.0),
		None => 0.0,
	};
	let wan_like = link.is_mobile() || path_class != crate::adapt_memory::PathClass::Lan || start_rtt_ms >= 30.0;
	// OFF by default (opt-in PULSAR_IR=1) since its first real tether session (2026-11-15): the
	// picture froze for good after the first unrepaired hole. Cause (reproduced headless the
	// same day): the Media Foundation HEVC decoder outputs nothing once a reference is missing,
	// and an intra-refreshed stream never sends the IDR that would restart it. The renderer now
	// feeds it stand-ins for the skipped pictures (pulsar-render stream/hevc.rs) and asks for a
	// keyframe if it stalls anyway; measured headless on the tether pattern IR then beats RFI
	// (4 % vs 12 % of the time in >100 ms gaps). Back on by default once a PULSAR_IR=1 session
	// over the real link (NVENC HEVC) confirms it.
	let ir_bad_link = match std::env::var("PULSAR_IR").as_deref() {
		Ok("1") => cfg!(windows) && game_mode && mos && host_ir && wan_like && codec_h != "av1",
		_ => false,
	};
	if ir_bad_link {
		acfg.ir_capable = true;
		acfg.initial_recovery = pulsar_core::service::LossRecovery::IntraRefresh;
	}
	acfg.mobile = link.is_mobile();
	// The resolution/fps ladder is ON: when the budget (or a host that can't keep up) no
	// longer buys a clean picture at the current point, the controller steps to a lighter
	// one instead of starving the encoder. A resolution or fps picked in the session menu
	// still pins that dimension (hold.rs â†’ `set_manual_point`).
	acfg.ladder = true;
	// Remote desktop: hold full HD (or the configured/native size if smaller) and adapt only
	// fps + bitrate â€” readable text matters more than motion, and desktop content needs far
	// fewer bits than the game-content ladder assumes. Game mode keeps the full ladder.
	if !game_mode {
		acfg.min_height = 1080;
		acfg.min_kbps_scale = 0.5;
	} else {
		// Game mode: keep 60 fps and give up resolution on a thin path (a 3 Mbit mobile link
		// landed on 720p30), but never below 720p (maintainer decision, 2026-11-09). 720p60 is
		// the bottom rung: under its minimum only the bitrate drops.
		acfg.min_fps = 60;
		acfg.min_height = 720;
		// An explicit FSR / AI pick (every desktop renderer + mpv): a lower resolution comes back
		// sharp, so each rung needs a quarter more bitrate before it is kept â€” the ladder gives
		// up resolution before blockiness sets in, and the upscaler covers the difference.
		// 'auto' (the default) keeps the normal thresholds: it only adds the upscaler once the
		// ladder has dropped below the screen's size, it doesn't drop earlier.
		if matches!(crate::native_view::upscale_mode().as_str(), "fsr" | "ai" | "sgsr") {
			acfg.min_kbps_scale = 1.25;
		}
	}
	// Both modes: a last-resort 720p30 rung under the floors â€” a path that can't carry the
	// floor rung (remote 1080p30, game 720p60) steps there instead of starving the encoder at
	// the floor; Auto upscaling puts the picture back on screen sharp (2026-11-13 hotspot).
	acfg.last_resort = Some((720, 30));
	let mut ctl = pulsar_core::adapt::Controller::new(acfg);
	// The user's saved picks: a bitrate limit is the controller's ceiling (it still adapts under
	// it), a resolution/fps pins that dimension â€” same as picking them in the session menu.
	let pin_res = match (init_width, init_height) {
		(Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
		_ => None,
	};
	let pin_fps = init_fps.filter(|&f| f > 0);
	if let Some(kbps) = init_bitrate_kbps.filter(|&k| k > 0) {
		ctl.set_user_cap(kbps);
	}
	if pin_res.is_some() || pin_fps.is_some() {
		ctl.set_pins(pin_res, pin_fps);
	}
	// "Otomatik ayar" off: a fixed stream (Moonlight-like). The picked bitrate — or, on
	// "Otomatik", the controller's start estimate (the probe / per-path memory) — at the top
	// rung (the picks, else the native size); the controller only measures from here on.
	let fixed_kbps = (!auto_adjust).then(|| {
		ctl.set_adaptive(false);
		init_bitrate_kbps.filter(|&k| k > 0).map_or_else(|| ctl.fixed_rate_kbps(), |k| k.min(ctl.cap()))
	});
	// A low start rate (the per-peer hint, or the cautious no-memory start) starts on a lower
	// rung: request that point, not the native size the rate can't buy. The top rung keeps the
	// original request (0 = host default). The saved picks are a preferred MAXIMUM: the
	// controller's point already honours them, and a lighter one means the start rate can't
	// carry the pick yet (it climbs back when the link allows).
	let (req_w, req_h, req_fps) = match ctl.points().first() {
		// Fixed: the top rung — the picks (fitted to the monitor) or the configured / native size.
		Some(top) if fixed_kbps.is_some() && (pin_res.is_some() || pin_fps.is_some()) => (top.width, top.height, top.fps),
		Some(top) if fixed_kbps.is_none() && *top != ctl.point() => {
			let p = ctl.point();
			(p.width, p.height, p.fps)
		}
		// A pinned dimension is always requested explicitly (never "host default") — as the
		// controller fitted it to this monitor (a 2560x1440 pick on a 1920x1200 monitor asks for
		// 1920x1200; the raw pick made the ffmpeg path stretch the picture to 16:9).
		_ => {
			let (w, h) = if pin_res.is_some() { (ctl.point().width, ctl.point().height) } else { (req_w, req_h) };
			(w, h, pin_fps.unwrap_or(req_fps))
		}
	};
	if pin_res.is_some() || pin_fps.is_some() || init_bitrate_kbps.unwrap_or(0) > 0 {
		tracing::info!(?pin_res, ?pin_fps, limit_kbps = init_bitrate_kbps.unwrap_or(0), "saved stream picks applied");
	}
	// Media-over-session carries the per-packet measurements the controller runs on; the
	// first request already uses its start rate (the per-peer memory hint, or the cap).
	let req_kbps = match fixed_kbps {
		Some(k) => k,
		None if mos => ctl.encoder_kbps(),
		None => req_kbps,
	};
	// The path class, plus "/mobile" when the route runs over a phone (see `link`).
	let path_label = if link.is_mobile() { format!("{}/mobile", path_class.as_str()) } else { path_class.as_str().to_string() };
	tracing::info!(
		native = ?native_dims,
		cap = cap_for_ctl,
		start = ctl.target_kbps(),
		hint = ?hint,
		path = %path_label,
		link = link.label(),
		link_why = link.why(),
		recovery = ?ctl.recovery(),
		auto_adjust,
		fixed_kbps = ?fixed_kbps,
		point = %ctl.point().label(),
		ladder = ?ctl.points().iter().map(|p| format!("{}:{}", p.label(), p.min_kbps)).collect::<Vec<_>>(),
		req_w, req_h, req_fps, req_kbps,
		"adaptive controller seeded"
	);
	// The host's per-monitor HDR state (`DisplayInfo::hdr`) is logged, not used as a gate: it
	// is a caps-time snapshot (the user can turn HDR on after connecting), and a host asked for
	// HDR10 from an SDR monitor streams SDR on its own, so asking costs nothing.
	if req_hdr {
		let mon_hdr = host_caps.displays.iter().find(|d| d.idx == display_idx.unwrap_or(0)).map(|d| d.hdr);
		tracing::info!(%codec, ?mon_hdr, "asking the host for HDR10");
	}
	// 4:4:4 only where the decode keeps up with the session's top pixel rate (Linux decodes it
	// in software on one thread and measured how fast — `DecoderCap::yuv444_max_px_s`).
	decode_yuv444.retain(|c| {
		let max = probed_decoders.iter().find(|d| &d.codec == c).map_or(0, |d| d.yuv444_max_px_s);
		yuv444_fits(max, native_dims)
	});
	let req_yuv444 = yuv444_request(&codec, &decode_yuv444);
	if yuv444_wanted && !req_yuv444 {
		tracing::info!(%codec, ?decode_yuv444, ?native_dims, "4:4:4 asked for (PULSAR_YUV444) but this client cannot show it in this codec at this size/fps — 4:2:0");
	}
	let req = StreamReq {
		port: video_port,
		codec,
		encoder,
		width: req_w,
		height: req_h,
		fps: req_fps,
		audio_port,
		// Session-menu audio defaults: transmit on; request host-silent in GAME mode (the
		// Moonlight/Sunshine default â€” "play on host" is OFF). The host satisfies host-silent by
		// REDIRECTING its default render endpoint to a sinkless virtual sink and capturing that â€”
		// NOT by muting the captured endpoint (muting taps post-mute on common codecs and would
		// stream pure silence; that was the dead-silent bug). Because the host now uses redirect,
		// requesting host-silent in game mode is safe again. Desktop mode leaves the host playing;
		// a future play-on-host toggle flips this off in game mode. The menu mirrors these live.
		transmit_audio: true,
		mute_host: game_mode,
		game_mode,
		// 0 = host default; quality: "hq"â†’Quality, "fast"â†’Latency, "auto"/missingâ†’mode-derived default.
		bitrate_kbps: req_kbps,
		quality: req_quality,
		// Never the legacy bit (an old host could tag an 8-bit capture as PQ on it); real HDR10
		// only through hdr10, which only hosts with FEAT_HDR read.
		hdr: false,
		hdr10: req_hdr,
		yuv444: req_yuv444,
		decode_yuv444: decode_yuv444.clone(),
		// PRUNED set (host-encoder-aware), not raw `client_codecs`: the host clamps its
		// auto-degraded codec to this, so it can never land on a codec the client dropped
		// because its decoder is incompatible with the host's encoder family (e.g. the Pi's
		// rkmpp can't decode native-NVENC HEVC â€” HEVC is in `client_codecs` but not `allowed`).
		decode_codecs: allowed.clone(),
		media_over_session: mos,
		// Cursor side-channel: the native renderer can draw the host pointer itself
		// (so the host may use the cursorless KMS zero-copy capture and stream the
		// pointer out-of-band). Opt-in behind PULSAR_CURSOR_SC=1 while it's proven on
		// the Pi; default OFF keeps the embedded-cursor behavior. The webview client
		// never sets it (no native overlay to draw the pointer into).
		cursor_external: cursor_external_enabled(),
		// The initial monitor to capture: the client passes the FREE host display when a
		// second same-host pane connects (so two panes capture DIFFERENT monitors and dodge
		// the DXGI same-monitor collision); a lone pane gets 0 (primary). The session menu's
		// monitor picker changes it live via Restream::Display (see hold.rs).
		display_idx: display_idx.unwrap_or(0),
		// Per-window capture target (Phase 2b co-op). When the client picked a host window
		// (or, in a future flow, a launched game it resolved client-side), the host captures
		// that single window via WGC instead of the monitor â€” letting two panes share one
		// monitor. `None` (the common case) = the `display_idx` monitor path, unchanged. The
		// game-mode launched-app window is resolved on the HOST (it owns the PID), not here.
		window_hwnd,
		// Screen adaptation starts OFF (None) â€” the overlay's "Ekran uyarlama" toggle turns it on
		// live (Restream::Adapt), and hold.rs preserves it across re-requests.
		adapt: None,
		// Requested audio channel layout. Default Stereo â€” the universally-decodable
		// layout the native/webview audio paths expect (the client's SDP is opus/48000/2
		// per RFC 7587 and ffmpeg auto-detects multichannel from the bitstream). The host
		// negotiates this down against its own captured endpoint. A surround picker can
		// raise it later; carried across re-requests in hold.rs.
		audio_layout: pulsar_core::audio::ChannelLayout::Stereo,
		// Every session starts with the normal GOP; the hold-loop's controller flips this
		// on the first sustained loss (adaptive streaming Phase 0).
		// Normal (flipped on the first sustained loss), or intra refresh from the start on a game
		// session over a bad link (see `ir_bad_link`).
		loss_recovery: ctl.recovery(),
		// Ask for FEC parity (Phase 2.1) â€” the host sends it only once we report loss;
		// Reed-Solomon (several losses per frame) preferred, XOR for older hosts.
		fec: mos,
		fec_rs: mos,
		rfi: rfi_req,
		audio_quality,
		// Audio parity rides the session too; a host without it ignores the field.
		audio_fec: mos,
	};
	if let Err(e) = request_stream(&mut sess, &req).await {
		// Park ANY live pulsar-render child instead of killing it â€” regardless of whether
		// it was a reused resident or a freshly-spawned one. Same rationale as the
		// request_launch guard above: destroying the EGL context on the shared RK3588 Mali
		// display (even via clean SIGTERM) wedges WebKitGTK click input. A fresh renderer
		// on an empty pool carries the same risk as a reused one.
		#[cfg(all(unix, not(target_os = "macos")))]
		let render_child_parked = if let Some(child) = render_child.take() {
			use std::io::Write as _;
			if let Some(si) = overlay_stdin.lock().unwrap().as_mut() {
				let _ = writeln!(si, "hide");
				let _ = si.flush();
			}
			let live_id = render_live_id.clone().unwrap_or_else(|| {
				std::sync::Arc::new(std::sync::atomic::AtomicU64::new(id))
			});
			state.resident_render.lock().unwrap().push(ResidentRender {
				child,
				stdin: overlay_stdin.clone(),
				container_id: id,
				live_id,
				game_mode,
			});
			// Reap idle residents beyond the live pane count (split_pane_count, min 1) now that we pushed.
			reap_excess_resident_pool(&app, &*state, state.split_pane_count.load(Ordering::SeqCst).max(1));
			tracing::info!(
				session_id = id,
				was_resident = render_child_is_resident,
				"request_stream failed: parked renderer (EGL context preserved)",
			);
			true
		} else {
			false
		};
		#[cfg(not(all(unix, not(target_os = "macos"))))]
		let render_child_parked = false;
		// Clean up the viewer + native renderer we already brought up before bailing.
		// preserve_native_container: if we parked the render child above, its GDK container
		// must stay alive so the renderer's --wid X parent remains valid for the next connect.
		teardown_partial(
			&app,
			id,
			single_surface,
			render_child_parked,
			view,
			vec![native_child, render_child],
		)
		.await;
		return Err(e.to_string());
	}

	// The host's Opus/RTP audio plays natively on every platform (libopus + SDL3,
	// Moonlight's model â€” see native_audio.rs). Started even when transmit is off, so a live
	// toggle on just works; the SDL device only opens when the first packet arrives.
	let audio_native = (audio_port > 0).then(|| crate::native_audio::start(
		view.audio_packets(),
		id,
		path_class == crate::adapt_memory::PathClass::Lan && !client_wifi,
	));

	// Register this play session (one per connected-host tab). `id` was allocated above.
	let running = Arc::new(AtomicBool::new(true));
	let (input_tx, input_rx) = tokio::sync::mpsc::channel::<InputEvent>(256);
	// Host â†’ client rumble: the session hold loop forwards DataMsg::Rumble onto this
	// channel; the gilrs reader thread drains it and replays the force-feedback on the
	// physical pad. Unused (sender drops) when controllers aren't being forwarded.
	let (rumble_tx, mut rumble_rx) = tokio::sync::mpsc::channel::<(u8, u8, u8)>(64);

	if gamepad {
		// Read controllers on a blocking thread (gilrs isn't async/Send-friendly).
		// Clones the live controller_order Arc so slot reorders apply each tick without
		// requiring a reconnect (the UI writes via set_controller_order â†’ AppState).
		let reader_flag = running.clone();
		let gtx = input_tx.clone();
		let order_arc = state.controller_order.clone();
		let emul_arc = state.controller_emulation.clone();
		// Clone the overlay stdin so the reader can emit `ctrls` lines (game mode only).
		let ctrls_stdin = overlay_stdin.clone();
		let _ctrls_game_mode = game_mode;
		// While the overlay is OPEN the pad drives the menu (not the host): clone the
		// overlay-open set + this play id so the reader can detect it (G6).
		let ov_open = state.overlay_open.clone();
		let play_id = id;
		// Pad routing (tabs / split panes / locks / "press to join"): the live focused id, the
		// session map and the pane count, read per pad at the forward gate below. The same
		// rule routes the touchpad-as-mouse readers, so a pad's buttons and touchpad go to
		// one host.
		let pad_routing = crate::focus_gate::PadRouting::from_state(&state);
		// Whether split mode is active (>1 pane). When it isn't, the focused-session forward gate
		// is bypassed so single-session behavior is byte-for-byte unchanged (the frontend never
		// calls set_active_session in the non-split flow, so focused_session would be 0).
		let split_pane_count = state.split_pane_count.clone();
		// App handle so the reader can OPEN/close the overlay from a controller button
		// (the GUIDE/PS button â€” pad equivalent of the keyboard Ctrl+Shift+M).
		let ov_app = app.clone();
		// DualSense passthrough: a host advertising FEAT_DS5 gets raw DualSense reports
		// (ds5/client.rs) instead of GamepadSlot for every forwarded DualSense.
		// Settings â†’ Kontroller â†’ DualSense ("DualSense Ã¶zelliklerini kullan") or
		// `PULSAR_DS5=0` turns it off.
		let ds5_prefs = crate::ds5::client::prefs();
		let ds5_client = (host_caps
			.features
			.iter()
			.any(|f| f == pulsar_core::input::ds5::wire::FEAT_DS5)
			&& ds5_prefs.enabled)
		.then(|| crate::ds5::client::Ds5Client::register(id, input_tx.clone(), ds5_prefs));
		// One-time hint: Wi-Fi 2.4 GHz / WLAN power saving on battery (Windows).
		crate::link_hint::check_once(id);
		tokio::task::spawn_blocking(move || {
			let Some(mgr) = crate::controllers::manager() else {
				return;
			};
			// Subscribe to pad-change wakeups so this reader is event-driven (wakes per
				// controller event = native rate up to 1000Hz, 0 CPU idle) instead of polling.
				let wake = mgr.subscribe();
				// Track which uuids were connected last tick so we can detect disconnects.
			let mut prev_uuids: std::collections::HashSet<String> =
				std::collections::HashSet::new();
			// Remember each uuid â†’ slot mapping from last tick for disconnect events.
			let mut prev_slot: std::collections::HashMap<String, u8> =
				std::collections::HashMap::new();
			// Sticky uuidâ†’slot assignment for pads not covered by `controller_order`.
			// Allocated once per pad-lifetime (lowest free slot in 0..MAX_PADS), freed on
			// disconnect.  This prevents survivor pads from shifting slots when another pad
			// disconnects â€” the bug where player-2 (slot 1) would remap to slot 0 after
			// player-1 (slot 0) disconnected, leaving the host's original slot-1 virtual pad
			// stuck in its last state indefinitely.
			const MAX_PADS: u8 = 4;
			let mut sticky_slots: std::collections::HashMap<String, u8> =
				std::collections::HashMap::new();
			// Set of uuids that have been live at least once THIS SESSION.
			// Used for order-based slot ranking so that stale (never-live) UUIDs
			// persisted in `controller_order` from a previous session don't push
			// live pads to index >= MAX_PADS, WITHOUT demoting a surviving pad
			// when an earlier-order pad disconnects (the R16 regression).
			// Never cleared on disconnect â€” only populated on first live appearance.
			let mut ever_live: std::collections::HashSet<String> =
				std::collections::HashSet::new();
			// Last-emitted `ctrls` payload â€” only re-send when it changes (hotplug /
			// order change). Also throttled to ~1 Hz (every 60 ticks Ã— 16 ms) so a
			// stale renderer that missed the initial line eventually gets it.
			let mut prev_ctrls_line = String::new();
			// Last `hpvol` line (DualSense headphone volume bars, ds5/headset.rs).
			let mut prev_hp_line: Option<String> = None;
			// ~1 Hz WALL-CLOCK keepalive. The loop is now event-driven (iterates at the pad's
				// event rate, not a fixed tick), so a tick-modulo cadence would swing from ~0.25 Hz
				// idle to >4 Hz at 1000 Hz â€” wrong for both the GamepadSlot resync (host holds the
				// last state stickily, so a dropped UDP packet needs a steady ~1 s refresh) and the
				// ctrls overlay line. Seeded 1 s in the past so the first pass sends a keepalive.
				let mut last_keepalive = std::time::Instant::now() - std::time::Duration::from_secs(1);
				// Previous overlay-nav button state (up,down,left,right,a,b) for rising-edge
				// detection while the overlay is open (one menu step per press).
				let mut prev_nav = [false; 6];
					// Previous overlay-combo (Select+L1+R1+X) state for rising-edge toggling.
					let mut prev_overlay_combo = false;
					// Previous quit-combo (Start+Select+L1+R1) state for rising-edge detection.
					let mut prev_quit_combo = false;
				// Last GamepadState forwarded per pad (uuid) â€” send-on-change so the 250 Hz
				// poll doesn't flood the session while a pad sits idle.
				let mut last_sent: std::collections::HashMap<String, pulsar_core::input::GamepadState> =
					std::collections::HashMap::new();
				// DualSenses the passthrough drove last tick: one that leaves it (its emulation
				// switched to Xbox/DS4) gets its virtual DualSense unplugged before its first
				// GamepadSlot.
				let mut prev_ds5_driven: std::collections::HashSet<String> =
					std::collections::HashSet::new();
				// Client-side rumble engine (SDL3 HID drivers â€” actuates force-feedback
				// where gilrs/evdev can't, e.g. a Bluetooth DualSense / the RK3588 kernel).
				// None if SDL is unavailable; then host rumble is dropped (never fatal). It
				// The manager is process-global (one SDL owner of the pads).
				// rumble + input both flow through `mgr` (the shared SDL controller manager).
			// Per-pad forward record built in pass 1 of the controller-forward loop and consumed
			// in pass 2 (slot renumber). `orig_slot` is the GLOBAL rank; pass 2 maps it to the
			// per-session host-emulated slot (split-mode determinism). `route_here` = this session
			// forwards this pad (owns/focuses it). See the loop below.
			struct FwdRec {
				uuid: String,
				orig_slot: u8,
				kind: pulsar_core::input::GamepadKind,
				target: EmulationTarget,
				eff_state: pulsar_core::input::GamepadState,
				route_here: bool,
			}
			while reader_flag.load(Ordering::SeqCst) {
				let pads = mgr.snapshot();
					// Is this pass a ~1 Hz keepalive cycle? (Resets the timer once per cycle.)
					let keepalive = last_keepalive.elapsed() >= std::time::Duration::from_secs(1);
					if keepalive {
						last_keepalive = std::time::Instant::now();
					}
				// Snapshot the current order Vec (cheap clone of the Vec).
				let order: Vec<String> = order_arc.lock().unwrap().clone();
					// Resolve player-1 pad: first entry in the user-reordered `order` list,
					// falling back to pads.first() when order is empty (default / single pad).
					// The first ORDER entry that is connected (stale entries of pads not plugged in are
					// skipped, as the slot ranking below skips them).
					let p1 = order.iter().find_map(|u| pads.iter().find(|p| &p.uuid == u)).or_else(|| pads.first());
					let overlay_open = ov_open.lock().unwrap().contains(&play_id);
					// Focus gate (focus_gate.rs): another app focused â†’ the pad UI below (combos,
					// overlay nav) ignores the pad, and the host gets a released state unless
					// background controller input is on. Rumble/haptics to the pad keep playing.
					let app_focused = crate::focus_gate::app_focused();
					let forward_ok = app_focused || crate::focus_gate::background_input();
						// Controller overlay toggle: Moonlight's Select+L1+R1+X combo (all four held)
						// opens/closes the overlay â€” the pad equivalent of the keyboard Ctrl+Shift+M
						// (Moonlight uses this exact combo for its stats overlay). Rising edge of the
						// full combo; the frontend's `overlay-toggle` handler does the open/close.
						let ov_combo = p1
							.map(|p| {
								use pulsar_core::input::button as bt;
								let s = &p.state;
								s.is_pressed(bt::BACK)
									&& s.is_pressed(bt::LB)
									&& s.is_pressed(bt::RB)
									&& s.is_pressed(bt::X)
							})
							.unwrap_or(false);
						// Unfocused: track the combo without firing, so one still held when Pulsar
						// regains focus doesn't fire either.
						if ov_combo && !prev_overlay_combo && app_focused {
							let _ = ov_app.emit("overlay-toggle", ());
						}
						prev_overlay_combo = ov_combo;
						// Controller quit: Moonlight's Start+Select+L1+R1 combo ENDS the session â€”
						// the pad equivalent of the keyboard Ctrl+Shift+Q (emits the same `kbd-leave`,
						// which the frontend turns into an end-session). Distinct from the overlay
						// combo by START-vs-X, so only one fires. Rising edge.
						let quit_combo = p1
							.map(|p| {
								use pulsar_core::input::button as bt;
								let s = &p.state;
								s.is_pressed(bt::START)
									&& s.is_pressed(bt::BACK)
									&& s.is_pressed(bt::LB)
									&& s.is_pressed(bt::RB)
							})
							.unwrap_or(false);
						if quit_combo && !prev_quit_combo && app_focused {
							let _ = ov_app.emit("kbd-leave", ());
						}
						prev_quit_combo = quit_combo;
					// G6: while the overlay is OPEN the pad drives the native egui menu (the host
					// gets NO pad input meanwhile). Emit a key line on each rising edge (one menu
					// step per press): upâ†’prev widget, downâ†’next, left/rightâ†’within, Aâ†’activate,
					// Bâ†’back/close. The renderer's `k` handler turns these into egui key events.
					if overlay_open {
						use pulsar_core::input::button as b;
						const NAVT: i16 = 16000;
						let nav = p1
							.map(|p| {
								let st = &p.state;
								[
									st.is_pressed(b::DPAD_UP) || st.left_y > NAVT,
									st.is_pressed(b::DPAD_DOWN) || st.left_y < -NAVT,
									st.is_pressed(b::DPAD_LEFT) || st.left_x < -NAVT,
									st.is_pressed(b::DPAD_RIGHT) || st.left_x > NAVT,
									st.is_pressed(b::A),
									st.is_pressed(b::B),
								]
							})
							.unwrap_or([false; 6]);
						// Directions relayed raw; the renderer translates view-aware (Root menu
						// selection vs sub-view widget focus). A â†’ activate (Enter), B â†’ back (Esc).
						let keys = ["up", "down", "left", "right", "go", "escape"];
						if let Some(si) = ctrls_stdin.lock().unwrap().as_mut() {
							use std::io::Write as _;
							for i in 0..6 {
								if nav[i] && !prev_nav[i] && app_focused {
									// `k <key>` = a relayed nav keypress for the overlay (renderer
									// top-level arm). One egui key event per pad rising edge.
									let _ = writeln!(si, "k {}", keys[i]);
								}
							}
							let _ = si.flush();
						}
													prev_nav = nav;
					} else {
						prev_nav = [false; 6];
					}
				// Snapshot the per-uuid emulation target map (cheap clone each tick).
				let emul: std::collections::HashMap<String, String> =
					emul_arc.lock().unwrap().clone();
				let mut cur_uuids: std::collections::HashSet<String> =
					std::collections::HashSet::new();
				// Build the ctrls payload while computing slots (avoids a second pass).
				// Each entry: (slot, kind, uuid, target_str, locked) -- target_str is 'auto'/'xbox360'/'ds4';
				// `locked` is 1 when the pad is locked to THIS session (split-mode overlay toggle).
				let mut ctrls_entries: Vec<(u8, pulsar_core::input::GamepadKind, String, String, u8)> =
					Vec::new();
				// Collect the set of uuids present this tick (used for free-slot search below).
				let live_uuids: std::collections::HashSet<&String> = pads.iter().map(|p| &p.uuid).collect();
				// Mark every currently-live uuid as ever_live (grows monotonically; never shrinks).
				for p in &pads {
					ever_live.insert(p.uuid.clone());
				}
				// Authoritative slotâ†’uuid map built by the forward loop below.
				// Used for rumble routing (replaces the pre-loop duplicate that caused
				// first-tick slot collisions when sticky_slots was not yet populated).
				let mut slot_to_uuid: std::collections::HashMap<u8, String> = std::collections::HashMap::new();
				// Per-tick forward records: pass 1 (the loop) computes each pad's GLOBAL-rank slot +
				// routing decision and pushes a record; pass 2 (after the loop) renumbers the forwarded
				// slots per-session (split mode) and emits the actual GamepadSlot frames. Outside split
				// mode this is the identity remap, so single-session behavior is unchanged.
				let mut fwd_records: Vec<FwdRec> = Vec::with_capacity(pads.len());
				for p in &pads {
						let uuid = &p.uuid;
						let kind = &p.kind;
						let state = &p.state;
					// Compute slot:
					//   1. If controller_order is non-empty and contains this uuid â†’ use its
					//      position (unchanged from original behavior).
					//   2. Otherwise use the sticky map (allocated on first appearance as the
					//      lowest free slot in 0..MAX_PADS not currently held by any live uuid,
					//      kept for the pad's lifetime, freed on disconnect).
					let slot = if !order.is_empty() {
						// Rank this uuid among ORDER entries that have been live at least
						// once this session (ever_live). This filters out stale UUIDs
						// persisted from a previous session (they're never in ever_live,
						// so they don't consume rank slots and push live pads beyond
						// MAX_PADS). Crucially, disconnected-but-previously-live pads
						// REMAIN in ever_live, so a surviving pad's rank (= its slot)
						// never changes when an earlier pad disconnects â€” the R16 regression
						// where p2 shifted from slot 1 to slot 0 on p1's disconnect is fixed.
						if let Some(rank) = order.iter().filter(|k| ever_live.contains(k.as_str())).position(|k| k == uuid) {
							(rank as u8).min(MAX_PADS - 1)
						} else {
							// uuid not in order list â€” fall through to sticky path.
							// (Rare: a pad connected after the order was set.)
							if !sticky_slots.contains_key(uuid) {
								// Pre-compute used set before mutably borrowing sticky_slots.
								let used: std::collections::HashSet<u8> = sticky_slots
									.iter()
									.filter(|(u, _)| live_uuids.contains(*u))
									.map(|(_, &s)| s)
									.chain(order.iter().enumerate().map(|(i, _)| i as u8))
									.collect();
								let free = (0..MAX_PADS).find(|s| !used.contains(s)).unwrap_or(MAX_PADS - 1);
								sticky_slots.insert(uuid.clone(), free);
							}
							sticky_slots[uuid]
						}
					} else {
						if !sticky_slots.contains_key(uuid) {
							// Pre-compute used set before mutably borrowing sticky_slots.
							let used: std::collections::HashSet<u8> = sticky_slots
								.iter()
								.filter(|(u, _)| live_uuids.contains(*u))
								.map(|(_, &s)| s)
								.collect();
							let free = (0..MAX_PADS).find(|s| !used.contains(s)).unwrap_or(MAX_PADS - 1);
							sticky_slots.insert(uuid.clone(), free);
						}
						sticky_slots[uuid]
					};
					// Resolve emulation target from the per-uuid map ("xbox"/"ds4"/absentâ†’Auto).
					let target = match emul.get(uuid).map(|s| s.as_str()) {
						Some("xbox") => EmulationTarget::Xbox360,
						Some("ds4") => EmulationTarget::Ds4,
						_ => EmulationTarget::Auto,
					};
					// Keep the token as-is for the ctrls line (auto/xbox360/ds4 = serde lowercase).
					let target_str = match target {
						EmulationTarget::Xbox360 => "xbox360",
						EmulationTarget::Ds4 => "ds4",
						EmulationTarget::Auto => "auto",
					};
					cur_uuids.insert(uuid.clone());
						// SPLIT MODE forward gate. Decide whether THIS session forwards this pad:
						//   * split off (<=1 pane): always (single-session behavior, unchanged).
						//   * pad LOCKED to a session: only its owner forwards it.
						//   * pad UNLOCKED: only the FOCUSED session forwards it.
						// `lock_owner` is reused for the ctrls line's lock field below.
						let lock_owner = crate::controllers::controller_lock_owner(uuid);
						// Tabs: only the focused tab (or every tab while no live tab is focused).
						// Split: lock owner, else no pane during "press to join", else the focused
						// pane. Shared with the touchpad-as-mouse readers
						// (focus_gate::PadRouting -> pulsar_core::input::pad_route).
						let route_here = pad_routing.routes(play_id, lock_owner);
						// 1 if this pad is locked specifically to THIS session (overlay toggle
						// checked-state -- appended to the ctrls line below).
						let locked_here = lock_owner == Some(play_id);
						// DISABLED pad (user toggled it off): forward a NEUTRAL state instead of the
						// real input so held buttons/sticks reach the host as released; the
						// send-on-change gate then suppresses further sends until re-enabled.
						// Same for every pad while Pulsar isn't focused (focus gate above): one released
						// state reaches the host, then the keepalive repeats it until focus returns.
						let eff_state = if crate::controllers::is_controller_disabled(uuid) || !forward_ok {
							pulsar_core::input::GamepadState::default()
						} else {
							*state
						};
						// Defer the host-facing forward to a SECOND pass so SPLIT mode can renumber the
						// forwarded slots to a per-session 0-based sequence (see `fwd_records` below).
						// `slot` here is the GLOBAL rank (overlay display); the host emulates the REMAPPED
						// slot so each pane's first forwarded pad is that game's "player 1". We record the
						// routing decision now and emit GamepadSlot/Disconnect + populate slot_to_uuid after
						// the loop, once the per-session renumber is known.
						fwd_records.push(FwdRec {
							uuid: uuid.clone(),
							orig_slot: slot,
							kind: *kind,
							target,
							eff_state,
							route_here,
						});
						ctrls_entries.push((slot, *kind, uuid.clone(), target_str.to_string(), if locked_here { 1u8 } else { 0u8 }));
				}
				// SPLIT-MODE SLOT RENUMBER (Phase 3A -- per-app controller determinism).
				// In split mode each pane forwards only the pads it owns/focuses (`route_here`); two
				// co-op games each expect THEIR pane's pad to be the first XInput pad ("player 1" =
				// slot 0). So renumber the pads THIS session forwards to a per-session 0-based
				// sequence, ordered by global rank so it is stable tick-to-tick (a held pad keeps its
				// forwarded slot). With split OFF there is exactly one session, every live pad is
				// route_here, and the renumber is the IDENTITY map (global rank == forwarded slot) --
				// single-session behavior is byte-for-byte unchanged. Controllers are already device-
				// isolated host-side (each session opens its own ViGEm/uinput pad); this only fixes
				// the slot NUMBER each session's host emulates so games assign players correctly.
				// NOTE: robust pinning for ARBITRARY titles (those that bind a SPECIFIC XInput user
				// index, not "first available") needs HidHide to hide the other pane's pad from that
				// process -- out of scope here (future). This MVP works for co-op titles that take the
				// first free pad or let the player pick a controller.
				let split_renumber = split_pane_count.load(Ordering::SeqCst) > 1;
				// uuid -> forwarded (host-emulated) slot. Built only over route_here pads.
				let mut fwd_slot_of: std::collections::HashMap<String, u8> =
					std::collections::HashMap::new();
				if split_renumber {
					// Stable 0-based renumber: order this session's forwarded pads by global rank,
					// then assign 0,1,2,... Capped at MAX_PADS-1 so we never emit an OOB slot.
					let mut owned: Vec<(&String, u8)> = fwd_records
						.iter()
						.filter(|r| r.route_here)
						.map(|r| (&r.uuid, r.orig_slot))
						.collect();
					owned.sort_by_key(|(_, s)| *s);
					for (i, (uuid, _)) in owned.iter().enumerate() {
						fwd_slot_of.insert((*uuid).clone(), (i as u8).min(MAX_PADS - 1));
					}
				} else {
					// Identity: forwarded slot == global rank (single-session, unchanged).
					for r in &fwd_records {
						fwd_slot_of.insert(r.uuid.clone(), r.orig_slot);
					}
				}
				// DualSense passthrough: hand forwarded DualSenses to their raw-HID threads;
				// those skip GamepadSlot below (their input goes as Ds5Input).
				let ds5_driven: Vec<String> = match &ds5_client {
					Some(c) => {
						let list: Vec<_> = fwd_records
							.iter()
							// Only an `Auto` target means passthrough: an explicit Xbox/DS4 choice
							// is forwarded as that virtual pad (GamepadSlot below).
							.filter(|r| {
								r.route_here
									&& r.kind == pulsar_core::input::GamepadKind::Ds5
									&& r.target == EmulationTarget::Auto
							})
							.map(|r| {
								let slot = fwd_slot_of.get(&r.uuid).copied().unwrap_or(r.orig_slot);
								let path = pads.iter().find(|p| p.uuid == r.uuid).and_then(|p| p.path.clone());
								(r.uuid.clone(), slot, path)
							})
							.collect();
						c.sync(&list)
					}
					None => Vec::new(),
				};
				// Host-facing slots forwarded by this session this tick (a slot a pad left is
				// unplugged only when no other pad took it over).
				let fwd_slots_now: std::collections::HashSet<u8> = fwd_records
					.iter()
					.filter(|r| r.route_here)
					.filter_map(|r| fwd_slot_of.get(&r.uuid).copied())
					.collect();
				// Second pass: forward each pad at its (possibly remapped) host-facing slot.
				for r in &fwd_records {
					let uuid = &r.uuid;
					// The slot this pad was ACTUALLY forwarded under last tick â€” read BEFORE we
					// overwrite prev_slot below. In split mode that is the per-session RENUMBERED slot
					// (e.g. 0), which differs from the pad's global rank; when routing moves away this
					// tick the neutral frame must target THAT slot, not the global rank, or the held
					// state sticks on the real host slot while a phantom pad is plugged at the rank
					// slot (Bug 1).
					let last_fwd_slot = prev_slot.get(uuid).copied();
					// Host-facing slot: remapped in split mode, global rank otherwise. A non-route_here
					// pad has no fwd_slot_of entry under split; fall back to the slot it was last
					// forwarded under (so its neutral/disconnect targets that slot), and only to its
					// global rank if it was never forwarded here at all. route_here pads always have a
					// fwd_slot_of entry, so this fallback never changes their slot.
					let fwd_slot = fwd_slot_of
						.get(uuid)
						.copied()
						.or(last_fwd_slot)
						.unwrap_or(r.orig_slot);
					prev_slot.insert(uuid.clone(), fwd_slot);
					if r.route_here {
						// The pad moved to another host slot (reordered): the old slot's virtual pad
						// would keep this pad's last state (a held button stuck on a phantom player),
						// so unplug it unless another pad uses it now, and send the new slot at once.
						if let Some(old) = last_fwd_slot.filter(|&o| o != fwd_slot) {
							last_sent.remove(uuid);
							if !fwd_slots_now.contains(&old) {
								let _ = gtx.blocking_send(InputEvent::GamepadDisconnect { slot: old });
							}
						}
						// Left the passthrough (emulation switched to Xbox/DS4): the host still has a
						// virtual DualSense at this slot; unplug it before the first GamepadSlot.
						if prev_ds5_driven.contains(uuid) && !ds5_driven.contains(uuid) {
							last_sent.remove(uuid);
							let _ = gtx.blocking_send(InputEvent::GamepadDisconnect { slot: fwd_slot });
						}
					}
					// Authoritative reverse map for rumble routing: keyed by the HOST-EMULATED
					// (forwarded) slot, since host rumble comes back tagged with that slot.
					if r.route_here {
						slot_to_uuid.insert(fwd_slot, uuid.clone());
					}
					// Send-on-change (+ ~1 Hz keepalive): 250 Hz poll, instant on movement, no flood idle.
					// Gated by `route_here` (split mode): a pad not owned by / focused on this session
					// isn't forwarded here, so its input reaches only the pane it belongs to.
					if r.route_here
						&& !overlay_open
						&& !ds5_driven.contains(uuid)
						&& (last_sent.get(uuid) != Some(&r.eff_state) || keepalive)
					{
						let _ = gtx.blocking_send(InputEvent::GamepadSlot {
							slot: fwd_slot,
							kind: r.kind,
							target: r.target,
							state: r.eff_state,
						});
						last_sent.insert(uuid.clone(), r.eff_state);
					}
					// Routing moved AWAY from this session mid-hold (focus/lock changed): re-send a
					// NEUTRAL frame once so a button held while this pane was focused doesn't stick on
					// the host this session forwards to. (The owning pane forwards the real state.)
					if !r.route_here {
						if let Some(prev) = last_sent.get(uuid).copied() {
							if prev != pulsar_core::input::GamepadState::default() {
								let _ = gtx.blocking_send(InputEvent::GamepadSlot {
									slot: fwd_slot,
									kind: r.kind,
									target: r.target,
									state: pulsar_core::input::GamepadState::default(),
								});
								last_sent.insert(uuid.clone(), pulsar_core::input::GamepadState::default());
							}
						}
					}
				}
				// Emit GamepadDisconnect for any uuid that was present last tick but is gone now.
				for uuid in &prev_uuids {
					if !cur_uuids.contains(uuid) {
						if let Some(&slot) = prev_slot.get(uuid) {
							let _ = gtx.blocking_send(InputEvent::GamepadDisconnect { slot });
						}
						prev_slot.remove(uuid);
						// Free the sticky slot so a future pad can reuse it.
						sticky_slots.remove(uuid);
					}
				}
				prev_uuids = cur_uuids;
				prev_ds5_driven = ds5_driven.iter().cloned().collect();
				// Replay any pending host rumble on the physical pads (force-feedback).
				// Runs AFTER the forward loop so slot_to_uuid is fully and correctly
				// populated â€” avoids first-tick collisions from the old pre-loop approach.
				while let Ok((slot, large, small)) = rumble_rx.try_recv() {
					mgr.rumble(slot_to_uuid.get(&slot).cloned(), slot, large, small);
				}
				// Build `ctrls slot:kind:name,...` line and push it to the overlay whenever
				// the set changes or every ~1 Hz (so a late-spawned renderer gets the list).
				// Format: NO spaces in the payload; name spaces become underscores. Kind is
				// the GamepadKind label() string with spaces replaced by underscores.
				// (keepalive cadence is wall-clock now â€” see `keepalive` above; no tick counter)
				// Names come straight from the SDL snapshot (PadView carries each pad's name).
				// beyond the list itself; called ~1Hz or on change, not every 16 ms tick).
				let name_map: std::collections::HashMap<String, String> = if !ctrls_entries.is_empty() {
					pads.iter().map(|p| pulsar_core::input::ControllerInfo { index: 0, uuid: p.uuid.clone(), name: p.name.clone(), kind: p.kind, connected: true }).collect::<Vec<_>>()
						.into_iter()
						.filter(|c| c.connected)
						.map(|c| (c.uuid, c.name))
						.collect()
				} else {
					std::collections::HashMap::new()
				};
				// Whether split mode is active â€” gates the 8th `:locked` ctrls field (below) so the
				// 7-field line stays identical when split mode is off (unchanged platform parsing).
				let split_on = split_pane_count.load(Ordering::SeqCst) > 1;
				let ctrls_payload: String = {
					let mut entries = ctrls_entries.clone();
					entries.sort_by_key(|(s, _, _, _, _)| *s);
					entries
						.iter()
						.map(|(slot, kind, uuid, target_str, locked)| {
							let kind_tag = kind.label().replace(' ', "_");
							let name = name_map
								.get(uuid)
								.map(|n| n.replace(' ', "_"))
								.unwrap_or_else(|| uuid.clone());
							// 7-field form (split OFF): slot:kind_tag:name:uuid:target:rumble:disabled â€” byte-for-byte
							// the established protocol, so the platform `splitn(7)` parsers are unaffected when split
							// mode is off. With split mode ON we append an 8th field `:locked` (1 = locked to THIS
							// session) for the overlay's "Bu oturuma kilitle" toggle; the platform parsers must then
							// bump to splitn(8) (see the reviewer note). Same ':' delimiter as the existing fields.
							let rumble = crate::controllers::rumble_token_for(uuid);
							let dis = if crate::controllers::is_controller_disabled(uuid) { 1 } else { 0 };
							if split_on {
								format!("{slot}:{kind_tag}:{name}:{uuid}:{target_str}:{rumble}:{dis}:{locked}")
							} else {
								format!("{slot}:{kind_tag}:{name}:{uuid}:{target_str}:{rumble}:{dis}")
							}
						})
						.collect::<Vec<_>>()
						.join(",")
				};
				// Emit `ctrls` in BOTH modes â€” the controller overlay view (ðŸŽ® Kollar)
				// is available in remote mode too, so it needs the live list there.
				let changed = ctrls_payload != prev_ctrls_line;
				let periodic = keepalive;
				if changed || periodic {
					use std::io::Write as _;
					if let Some(si) = ctrls_stdin.lock().unwrap().as_mut() {
						let _ = writeln!(si, "ctrls {ctrls_payload}");
						let _ = si.flush();
					}
					if changed {
						prev_ctrls_line = ctrls_payload;
					}
				}
				// DualSense headphone volume bars for the in-session menu: one per pad whose
				// headphones carry this session's audio (`hpvol uuid:volume:rrggbb,...`).
				let hp_line = crate::ds5::headset::overlay_line(&crate::ds5::headset::routed_pads(play_id));
				if prev_hp_line.as_deref() != Some(hp_line.as_str()) || keepalive {
					use std::io::Write as _;
					if let Some(si) = ctrls_stdin.lock().unwrap().as_mut() {
						let _ = writeln!(si, "hpvol {hp_line}");
						let _ = si.flush();
					}
					prev_hp_line = Some(hp_line);
				}
				// Event-driven: block until the SDL manager signals a pad change (wakes at the
					// pad's native rate, up to 1000Hz â€” no fixed cap), else every 16 ms to
					// service the rumble channel. 0 CPU while the pad is idle.
					match wake.rx.recv_timeout(std::time::Duration::from_millis(16)) {
						// Pad change (native rate) or idle timeout (service rumble) â€” keep looping.
						Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
						// Our single-slot wake was replaced by a newer gamepad session â†’ this
						// reader is superseded. STOP, don't hot-loop: recv_timeout on a
						// disconnected channel returns Err immediately (not after 16 ms), so
						// discarding it would spin this whole loop at 100% CPU. Safe to break â€”
						// WakeSub::drop is generation-guarded and won't clear the newer sub.
						Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
					}
			}
			// Flush all rumble motors to neutral on a genuine session teardown
			// (reader_flag==false). The Disconnected break path means a newer gamepad
			// session superseded this one â€” that session owns the pads and will
			// re-actuate as needed, so we must NOT zero it out there.
			if !reader_flag.load(Ordering::SeqCst) {
				// Build a teardown slotâ†’uuid map so stop commands route to the
				// correct physical pad (mirrors the per-tick map above).
				let teardown_order: Vec<String> = order_arc.lock().unwrap().clone();
				crate::ds5::client::Ds5Client::unregister(play_id);
				let teardown_pads = mgr.snapshot();
				let teardown_slot_to_uuid: std::collections::HashMap<u8, String> = {
					let teardown_live: std::collections::HashSet<&String> =
						teardown_pads.iter().map(|p| &p.uuid).collect();
					let mut map = std::collections::HashMap::new();
					for p in &teardown_pads {
						let uuid = &p.uuid;
						// Mirror the forward-loop rank-among-live-pads logic so teardown
						// slots match what the host was told during the session.
						let slot: u8 = if !teardown_order.is_empty() {
							if let Some(rank) = teardown_order.iter().filter(|k| teardown_live.contains(*k)).position(|k| k == uuid) {
								(rank as u8).min(MAX_PADS - 1)
							} else {
								sticky_slots.get(uuid).copied().unwrap_or(MAX_PADS - 1)
							}
						} else {
							sticky_slots.get(uuid).copied().unwrap_or(MAX_PADS - 1)
						};
						map.insert(slot, uuid.clone());
					}
					map
				};
				for slot in 0..MAX_PADS {
					mgr.rumble(teardown_slot_to_uuid.get(&slot).cloned(), slot, 0, 0);
				}
			}
		});
	}

	// DS4/DS5 touchpad-as-mouse: one finger = pointer, two = scroll, press = click (the
	// shared `pulsar_core::input::touchpad_mouse` gestures). Sent through the SAME input
	// channel as the gamepad and keyboard readers. Linux reads the pad's evdev touchpad
	// node; Windows / macOS read the contacts SDL3 (or the DualSense passthrough) already
	// parses (`touchpad_mouse.rs`). No-ops silently when no device is accessible.
	#[cfg(target_os = "linux")]
	if touchpad_as_mouse {
		pulsar_core::input::touchpad_linux::spawn_touchpad_reader(
			input_tx.clone(),
			running.clone(),
			None,
			// Same capture gate as the evdev keyboard/mouse: only forward touchpad-mouse
			// while the session is engaged + focused + not overlay-suspended. Plus the pad
			// routing (several tabs / split panes: only where an unlocked pad's buttons go;
			// the evdev node is not tied to an SDL pad uuid, so a pad lock is not seen here).
			{
				let routing = crate::focus_gate::PadRouting::from_state(&state);
				std::sync::Arc::new(move || crate::kbdhook::input_active() && routing.routes(id, None))
			},
		);
	}
	#[cfg(not(target_os = "linux"))]
	if touchpad_as_mouse {
		crate::touchpad_mouse::spawn(
			id,
			input_tx.clone(),
			running.clone(),
			crate::focus_gate::PadRouting::from_state(&state),
		);
	}

	// Side-channel queue (clipboard / chat / file / mic audio â†’ host).
	let (data_tx, data_rx) = tokio::sync::mpsc::channel::<DataMsg>(512);
	crate::ds5::client::Ds5Client::set_data_tx(id, data_tx.clone());
	// Push our identity image to the host (client â†’ host direction; the host's
	// connections list shows it next to our id). Queued here and drained by
	// hold_session's data_rx â†’ send_data like any side-channel message, so it goes
	// out right after the session is up. On a blocking thread â€” resolving the
	// avatar may decode a full-size wallpaper, too slow for this async fn. Honors
	// the avatar_mode setting (anonymous = nothing sent); best-effort, no error path.
	// Our own relay device ID (if registered) â€” pushed to the host so its
	// connections list can show OUR id even on a direct / same-LAN fast-path
	// connect, where the host only observed our ip:port. Cloned out of the node
	// mutex so the std guard is never held across the await.
	let self_dev_id = {
		let node = state.node.lock().unwrap().clone();
		match node {
			Some(n) => n.self_id().await,
			None => None,
		}
	};
	{
		let tx = data_tx.clone();
		let app_av = app.clone();
		let (mode, name) = {
			let cfg = state.config.lock().unwrap();
			let name = crate::util::announce_name(&cfg.device_name);
			(cfg.avatar_mode.clone(), name)
		};
		// Name first (tiny, instant); the avatar may take a blocking decode.
		let _ = tx.try_send(DataMsg::PeerName(name));
		let _ = tx.try_send(DataMsg::CursorLabel(cur_label));
		// Voice calls: say we take them (the host's menu offers calling only then).
		crate::call::session_up(&app, crate::call::CallKey::Client(id));
		// Then our device ID, so a direct-connect host shows "641 724 395", not ip:port.
		if let Some(id) = self_dev_id {
			let _ = tx.try_send(DataMsg::PeerId(id.grouped()));
		}
		tokio::task::spawn_blocking(move || {
			if let Some(png) = crate::avatar::avatar_png(&app_av, &mode) {
				let _ = tx.try_send(DataMsg::Avatar(png));
			}
		});
	}
	// Live stream changes from the session menu (resolution / encoder) â†’ re-request.
	let (restream_tx, restream_rx) = tokio::sync::mpsc::channel::<Restream>(8);
	// On-demand host-window-list queries (Phase 2b co-op "window" capture picker): the
	// `host_window_list` command sends a oneshot reply-sender here; the hold loop (which owns
	// the control session) services it with a `query_windows` round-trip.
	let (windows_query_tx, windows_query_rx) = tokio::sync::mpsc::channel::<
		tokio::sync::oneshot::Sender<Vec<pulsar_core::service::WindowInfo>>,
	>(4);
	let mic = Arc::new(Mutex::new(None));

	// Hold the control session open full-duplex: forward input + side-channel data,
	// keepalive every ~2s (UDP has no disconnect signal), and receive the host's
	// chat/clipboard pushes â€” surfacing them to the UI.
	let send_flag = running.clone();
	tokio::spawn(hold::hold_session(
		sess,
		app.clone(),
		send_flag,
		input_rx,
		data_rx,
		restream_rx,
		id,
		video_port,
		audio_port,
		encoder_h,
		codec_h,
		game_mode,
		// PRUNED set: the hold-loop re-requests (adaptive bitrate / menu restream) carry this
		// as `decode_codecs`, so the host's clamp keeps excluding host-encoder-incompatible
		// codecs across the whole session, not just the first request (see `allowed` above).
		allowed.clone(),
		decode_yuv444,
		overlay_stdin.clone(),
		mos,
		host_nack,
		host_rfi,
		req_w,
		req_h,
		req_fps,
		req_kbps,
		cap_kbps,
		ctl,
		peer_key,
		path_class,
		req.cursor_external,
		hdr_neg,
		req_quality,
		req.audio_quality,
		auto_audio,
		host_audio_raw,
		req.display_idx,
		req.window_hwnd,
		windows_query_rx,
		rumble_tx,
		host_displays,
		client_fps,
		direct_cap_kbps,
		host_pen,
		host_touch,
		fixed_kbps,
		host_caps.features.iter().any(|f| f == pulsar_core::service::media::FEAT_MOUSE_X),
		watch_only.clone(),
	));

	state.plays.lock().unwrap().insert(
		id,
		PlaySession {
			viewer: view,
			input_tx,
			data_tx,
			mic,
			running,
			restream_tx,
			codecs: allowed.clone(),
			ffplay: native_child,
			audio_native,
			mpv_ipc: mpv_ipc_sock,
			sdp_files,
			mpv_sdp,
			mpv_wid,
			vidsink_bin: vidsink_bin_path,
			vidsink_rotate: vidsink_rotate_init,
			render_child,
			render_stdin: overlay_stdin,
			video_port,
			game_mode,
			caps_line,
			render_seed,
			render_live_id,
			respawn_lock: Arc::new(tokio::sync::Mutex::new(())),
			windows_query_tx,
			host_pubkey,
			host_pen_touch: (host_pen, host_touch),
			watch_only,
		},
	);
	Ok(PlayInfo {
		id,
		transport,
		ws_port,
		local,
		native,
		embedded: single_surface,
		// The UI gates codec options on the NEGOTIATED set (host âˆ© client).
		host_codecs: allowed,
		host_displays: host_caps.displays,
		host_encoders: host_caps.encoders,
		client_codecs,
	})
}

/// Drain excess entries from `AppState::resident_render` so the pool never exceeds `cap`
/// entries. Called immediately after every `.push()` at the three park sites.
///
/// # Why this is safe
/// Only idle (hidden) renderers are ever in the pool â€” each was sent `hide\n` before being
/// parked, so its X window is already unmapped and its EGL surface is dormant. A SIGTERM
/// causes the renderer to run its full clean teardown sequence (eglDestroyContext â†’
/// XDestroyWindow â†’ XCloseDisplay) and then exit. This is the SAME sequence as a normal
/// session end and does NOT corrupt WebKitGTK's shared Mali GL state. The wedge only occurs
/// when a SIGKILL abandons an active EGL context mid-frame; an idle renderer hit with SIGTERM
/// exits cleanly.
///
/// Excess entries are drained from the FRONT of the Vec (oldest entries first); the most
/// recently parked entry (at the back, which `.pop()` will take on the next connect) is kept.
#[cfg(all(unix, not(target_os = "macos")))]
fn reap_excess_resident_pool(app: &AppHandle, state: &AppState, cap: usize) {
	let excess: Vec<ResidentRender> = {
		let mut pool = state.resident_render.lock().unwrap();
		if pool.len() > cap {
			let n_excess = pool.len() - cap;
			pool.drain(..n_excess).collect()
		} else {
			return;
		}
	};
	for excess_r in excess {
		tracing::info!(
			pid = excess_r.child.id(),
			container_id = excess_r.container_id,
			"resident_render pool over cap â€” reaping excess idle renderer (SIGTERM, EGL-safe)"
		);
		// SIGTERM the idle renderer: clean EGL teardown, no Mali wedge.
		stop_render_child_blocking(excess_r.child);
		// The renderer's X window is destroyed by its own teardown, but the GDK container
		// (the parent GdkWindow we created for `--wid` embedding) is owned by this process
		// and must be explicitly released so it doesn't leak in the GTK widget tree.
		crate::render::destroy_native_container(app, excess_r.container_id);
	}
}

/// Gracefully stop a native renderer child that owns a GL/EGL context + an X window sharing
/// the display with WebKitGTK (Linux `pulsar-render` / vidsink / mpv). A hard SIGKILL abandons
/// the EGL context mid-bind and WEDGES the webview's input on RK3588 â€” after the session ends the
/// home screen renders but stops processing clicks (you can hover but nothing is clickable). A
/// SIGTERM lets the renderer run its clean teardown (release the EGL context, XDestroyWindow,
/// XCloseDisplay) so WebKit's shared GL/input state stays healthy; SIGKILL is the fallback only
/// if it doesn't exit promptly. No-op-different on non-unix (plain kill â€” Windows has no shared-GL
/// wedge and the renderer there is a separate top-level).
#[cfg(unix)]
pub(crate) fn stop_render_child(child: &mut std::process::Child) {
	unsafe {
		libc::kill(child.id() as i32, libc::SIGTERM);
	}
	// Poll up to ~600 ms for a clean exit before forcing it.
	for _ in 0..60 {
		match child.try_wait() {
			Ok(Some(_)) => return,
			Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
			Err(_) => break,
		}
	}
	let _ = child.kill();
	let _ = child.wait();
}
#[cfg(not(unix))]
pub(crate) fn stop_render_child(child: &mut std::process::Child) {
	let _ = child.kill();
	let _ = child.wait();
}

/// Async wrapper: runs `stop_render_child` on a blocking thread so the SIGTERM-grace
/// poll (up to ~600 ms on unix) never occupies a tokio worker thread.  Takes ownership
/// of the `Child` so the closure is `'static`.  Callers that must wait for the port to
/// be released (e.g. respawn_render_for_codec) should `.await` the returned handle;
/// callers that are fire-and-forget (e.g. session teardown) may drop it.
pub(crate) fn stop_render_child_blocking(
	mut child: std::process::Child,
) -> tokio::task::JoinHandle<()> {
	tokio::task::spawn_blocking(move || stop_render_child(&mut child))
}

/// Stop one remote-play session (tab): closes its control session (the host sees a
/// disconnect) and tears down its video relay.
#[tauri::command]
pub(crate) async fn stop_stream(
	app: AppHandle,
	state: State<'_, AppState>,
	id: u64,
) -> Result<(), String> {
	// Remove from the map and DROP the guard before the blocking kill()/wait() below â€”
	// otherwise every other state.plays user (forward() on each mouse-move/keystroke,
	// the setters, mic/kbd commands) stalls until the closed session's children exit.
	// Shown in a detached tab window: its video goes back under the main window first (a
	// Linux resident container must outlive that window).
	crate::tabwin::play_stopped(&app, id);
	crate::call::session_gone(&app, crate::call::CallKey::Client(id));
	crate::audio_apps::forget(id);
	let play = state.plays.lock().unwrap().remove(&id);
	// Drop this session's per-id monitor-picker debounce entry so the map doesn't
	// accumulate stale entries across reconnects.
	crate::session_cmds::forget_monitor_debounce(id);
	// SPLIT MODE: release every controller this session had locked (so a torn-down pane never
	// leaves a pad orphaned â€” locked to a dead session, forwarded by no one). And if this was the
	// focused pane, clear the focus (compare_exchange so we don't stomp a focus that already
	// moved to a surviving pane). With split mode off these are no-ops on empty/0 state.
	crate::controllers::clear_session_locks(id);
	let _ = state.focused_session.compare_exchange(
		id,
		0,
		Ordering::SeqCst,
		Ordering::SeqCst,
	);
	// A session torn down with its overlay still open must release the global
	// SUSPENDED latch (see AppState::overlay_open) â€” otherwise the next session
	// starts permanently un-engageable.
	// `overlay_was_open` is used below (Linux resident path) to send SIGUSR2 so
	// the parked renderer's OPEN flag is reset before it is reused.
	#[allow(unused_variables)]
	let overlay_was_open;
	{
		let mut set = state.overlay_open.lock().unwrap();
		overlay_was_open = set.remove(&id);
		crate::focus_gate::set_overlay_open(id, false);
		if overlay_was_open {
			crate::kbdhook::overlay_suspend(!set.is_empty());
		}
	}
	// Set to true when the Linux `pulsar-render` child is parked as a resident (kept alive)
	// rather than killed â€” in that case the GDK container must NOT be destroyed here.
	#[allow(unused_mut, unused_assignments, unused_variables)]
	let mut resident_container_kept = false;
	if let Some(mut play) = play {
		play.running.store(false, Ordering::SeqCst);
		play.viewer.stop();
		// Stops the capture thread (and a fallback recorder process) and waits for it.
		drop(play.mic.lock().unwrap().take());
		// Close the ffplay fallback renderer (Windows/Linux mpv-fallback), if any. GRACEFUL
		// (SIGTERM-first, see stop_render_child) â€” kills a separate window process cleanly.
		// The pulsar-render child is handled separately below (Linux: kept resident).
		// Fire-and-forget: teardown does not need to complete before stop_stream returns.
		if let Some(child) = play.ffplay.take() {
			stop_render_child_blocking(child);
		}
		// Linux `pulsar-render` (embedded `--wid` renderer): keep it RESIDENT between sessions
		// to avoid destroying its EGL context. On RK3588 destroying the EGL context of an
		// embedded renderer that shares the Mali display with WebKitGTK corrupts WebKit's shared
		// Mali GL state â€” the webview stops processing clicks (hover works, nothing is clickable)
		// with no in-session recovery short of a reboot. A clean SIGTERM teardown runs the same
		// EGL context destruction (XDestroyWindow + eglDestroyContext + XCloseDisplay) as a
		// SIGKILL, so it carries the same risk. The safe model: send `hide\n` (the renderer
		// unmaps its window, revealing the WebKitGTK webview underneath, but keeps its EGL
		// context alive and idle-loops), park the child in AppState::resident_render, and on the
		// next connect reuse it by sending `show\n` + `reopen <new-sdp>\n` + new caps lines.
		// The GDK container (child GdkWindow) is ALSO kept alive (skipping destroy_native_container
		// below) so the renderer's `--wid` X parent window remains valid; the container is
		// re-registered under the new session id on reconnect.
		// Non-Linux / mpv-fallback: fall through to stop_render_child as before (Windows/macOS
		// have no shared-Mali-GL issue).
		#[cfg(all(unix, not(target_os = "macos")))]
		if let Some(mut child) = play.render_child.take() {
			use std::io::Write as _;
			// If the overlay was open when the session ended, force-close it before parking:
			// send SIGUSR2 so the renderer's OPEN AtomicBool is reset to false and it stops
			// drawing the egui menu. Without this the renderer parks with OPEN=true and
			// the next reused session immediately renders the overlay over the fresh video
			// (the frontend's overlayOpen is false for the new session, so nothing re-closes it).
			// Also restore the container's input pass-through so the new session's video
			// window receives pointer events by default (not blocked by the stale egui overlay).
			if overlay_was_open {
				unsafe {
					libc::kill(child.id() as i32, libc::SIGUSR2);
				}
				crate::render::set_container_pass_through(&app, id, true);
			}
			// Before parking, verify the child is still alive. If it exited during the session
			// (crash, OOM-kill, external signal), parking a dead Child would poison the next
			// reconnect (the reuse path would write to a broken stdin and produce a black
			// screen with no recovery). Reap it instead and leave resident_render empty so the
			// next connect falls through to a fresh spawn.
			let child_alive = match child.try_wait() {
				Ok(None) => true,        // still running â€” safe to park
				Ok(Some(status)) => {
					tracing::warn!(pid = child.id(), ?status, "pulsar-render exited mid-session â€” dropping dead resident, will spawn fresh on next connect");
					let _ = child.wait(); // reap the zombie
					false
				}
				Err(e) => {
					tracing::warn!(pid = child.id(), err = %e, "try_wait failed on pulsar-render â€” treating as dead, will spawn fresh on next connect");
					false
				}
			};
			if child_alive {
				// Signal the renderer to hide (unmap video window, idle-loop, keep EGL alive).
				if let Some(si) = play.render_stdin.lock().unwrap().as_mut() {
					let _ = writeln!(si, "hide");
					let _ = si.flush();
				}
				// Park in AppState pool. Cap the pool at 1 after pushing: excess idle
				// parked renderers (e.g. from a prior multi-tab session) are drained from
				// the front and SIGTERM'd. SIGTERM is safe for idle (hidden-window)
				// renderers â€” they run their own EGL teardown cleanly. Only SIGKILL of an
				// active renderer corrupts the shared Mali GL; idle renderers are not
				// actively rendering and exit cleanly on SIGTERM (see
				// `reap_excess_resident_pool` for the full rationale). Capping at 1
				// prevents the pool from growing to the multi-tab high-water mark and
				// leaking CPU/GPU/socket resources indefinitely (the orphan-pile-up fix).
				let live_id = play
					.render_live_id
					.clone()
					.unwrap_or_else(|| std::sync::Arc::new(std::sync::atomic::AtomicU64::new(id)));
				state.resident_render.lock().unwrap().push(ResidentRender {
					child,
					stdin: play.render_stdin.clone(),
					container_id: id,
					live_id,
					game_mode: play.game_mode,
				});
				// Reap idle residents beyond the live pane count (split_pane_count, min 1).
				reap_excess_resident_pool(&app, &*state, state.split_pane_count.load(Ordering::SeqCst).max(1));
				resident_container_kept = true; // container must NOT be destroyed â€” kept for next session
			}
			// If the child was dead, resident_container_kept stays false â†’ the container is
			// destroyed below (it will be re-created on the next fresh spawn).
		}
		// Non-Linux (Windows/macOS) or mpv/ffplay fallback on Linux (render_child is None
		// there; the ffplay child is handled via play.ffplay above):
		// Fire-and-forget: teardown does not need to complete before stop_stream returns.
		#[cfg(not(all(unix, not(target_os = "macos"))))]
		if let Some(child) = play.render_child.take() {
			stop_render_child_blocking(child);
		}
		// Stop the native audio player (dropping it ends its thread and closes the device).
		drop(play.audio_native.take());
		// Remove the embedded mpv's IPC socket file (deterministic per-id path â†’ at most
		// one stale file, overwritten on reuse anyway).
		#[cfg(unix)]
		if let Some(sock) = play.mpv_ipc.take() {
			let _ = std::fs::remove_file(&sock);
		}
		// Remove every SDP temp file this session wrote (video, plus one per
		// codec/monitor switch). Their port-based names are effectively unique per session,
		// so without this they accumulate in temp_dir for the life of the machine.
		for sdp in play.sdp_files.lock().unwrap().drain(..) {
			let _ = std::fs::remove_file(&sdp);
		}
	}
	// Tear down the Linux single-surface renderer (libmpvâ†’GLArea), if this session used it.
	#[cfg(all(unix, not(target_os = "macos")))]
	crate::render::teardown_single_surface(&app, id).await;
	// Drop the in-app video container â€” UNLESS the renderer was kept resident (the container
	// is still the renderer's valid `--wid` parent and will be re-registered on reconnect).
	#[cfg(all(unix, not(target_os = "macos")))]
	if !resident_container_kept {
		crate::render::destroy_native_container(&app, id);
	}
	let _ = &app; // used by teardown on Linux; silence unused elsewhere
	Ok(())
}

/// The codecs a decoder probe reports as usable (`ok`) AND decoded in hardware (`hw`).
pub(crate) fn hw_decoded_codecs(decoders: &[crate::caps::DecoderCap]) -> Vec<String> {
	decoders
		.iter()
		.filter(|d| d.ok && d.hw)
		.map(|d| d.codec.clone())
		.collect()
}

/// The codec to actually stream for a requested one against the negotiated set. "auto" (or
/// empty) picks by quality (av1 > h265 > h264) among the codecs this client decodes in
/// hardware (`hw`) first, then among the whole set: a software decode of a "better" codec
/// costs more decode latency (and drops frames at high fps) than a hardware decode of an
/// older one. An empty `hw` (software-only box, no probe) leaves the plain order. An explicit codec outside the set (the host
/// can't encode it, or this client can't decode the host's bitstream for it) degrades to that
/// pick: honoring it verbatim puts one codec in the renderer's SDP and another on the wire â†’
/// the decoder consumes AUs forever without a frame (permanent black). `PULSAR_FORCE_CODEC`
/// bypasses the clamp for testing. An EMPTY set means we learned nothing (caps timed out / old
/// host), not "nothing is supported" â€” the request is honored and the host degrades it.
pub(crate) fn resolve_codec(requested: &str, allowed: &[String], hw: &[String]) -> String {
	let auto_pick = || {
		const ORDER: [&str; 3] = ["av1", "h265", "h264"];
		let in_set = |c: &&str| allowed.iter().any(|a| a == *c);
		ORDER
			.iter()
			.find(|c| in_set(c) && hw.iter().any(|h| h == **c))
			.or_else(|| ORDER.iter().find(|c| in_set(c)))
			.map(|c| c.to_string())
			.unwrap_or_else(|| "h264".to_string())
	};
	let forced = std::env::var("PULSAR_FORCE_CODEC").is_ok();
	if requested.is_empty() || requested == "auto" {
		auto_pick()
	} else if !forced && !allowed.is_empty() && !allowed.iter().any(|a| a == requested) {
		let picked = auto_pick();
		tracing::warn!(requested, ?allowed, %picked, "requested codec not in negotiated set â€” degraded");
		picked
	} else {
		requested.to_string()
	}
}

/// Can this session be HDR10 end to end? The host says it streams HDR (`FEAT_HDR`), the
/// codec has a 10-bit profile the host encodes (HEVC Main10 / AV1 10-bit; NVENC has no H.264
/// High 10) and this client's renderer decodes + shows that codec's 10-bit stream.
pub(crate) fn hdr_possible(host_hdr: bool, codec: &str, client_ten_bit: bool) -> bool {
	host_hdr && matches!(codec, "h265" | "av1") && client_ten_bit
}
/// What decides StreamReq::hdr10 for a session: the Settings preference, the host's
/// FEAT_HDR, the codecs this client's renderer really decodes + shows at 10 bits, and the
/// PULSAR_HDR debug override. Kept for the whole session so a codec change (session menu,
/// fallback) re-decides HDR for the NEW codec instead of keeping the first codec's answer.
#[derive(Clone, Debug, Default)]
pub(crate) struct HdrNeg {
	/// "Otomatik HDR" (Settings): ask for HDR10 whenever it is possible.
	pub pref: bool,
	pub host: bool,
	pub ten_bit: Vec<String>,
	pub force: bool,
	/// "HDR öner" (Settings): with `pref` off, offer the switch while the host monitor is HDR.
	pub suggest: bool,
	/// Each host monitor's HDR mode when the caps were taken `(idx, hdr)`; the hold loop
	/// follows `DataMsg::Displays` from there.
	pub mon_hdr: Vec<(u32, bool)>,
}

impl HdrNeg {
	/// Ask the host for HDR10 on codec?
	pub(crate) fn want(&self, codec: &str) -> bool {
		self.force || (self.pref && self.possible(codec))
	}

	/// HDR10 can be carried end to end on codec (whatever the Settings say).
	pub(crate) fn possible(&self, codec: &str) -> bool {
		hdr_possible(self.host, codec, self.ten_bit.iter().any(|c| c == codec))
	}
}

/// The lowest encoder rate the "HDR öner" card offers HDR at: 10-bit HDR asks a little more
/// of the bitrate than 8-bit SDR at the same quality, and on a starved link the SDR picture
/// is the better one.
pub(crate) const HDR_SUGGEST_MIN_KBPS: u32 = 10_000;
/// The loss the link may show (after repair) for the card to offer HDR.
pub(crate) const HDR_SUGGEST_MAX_LOSS: f32 = 0.02;

/// The "HDR öner" card's state for one session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HdrSuggest {
	/// The card is on screen.
	pub shown: bool,
	/// ✗ was pressed: not again until the host monitor leaves HDR mode.
	pub dismissed: bool,
}

impl HdrSuggest {
	/// One evaluation. `host_hdr`: the streamed host monitor is in HDR mode now. `can`: the
	/// switch is open to this session (suggest on, Otomatik HDR off, not streaming HDR10 already,
	/// possible end to end, a monitor and not a window is streamed). `link_ok`: the link carries
	/// it now. Returns `Some(show)` when the card must appear / go away.
	///
	/// A card on screen stays through a short link dip (it only goes when the offer itself is
	/// gone), so it does not flicker in and out with the ABR.
	pub(crate) fn update(&mut self, host_hdr: bool, can: bool, link_ok: bool) -> Option<bool> {
		if !host_hdr {
			self.dismissed = false;
		}
		let stay = host_hdr && can;
		let want = if self.shown { stay } else { stay && link_ok && !self.dismissed };
		if want == self.shown {
			return None;
		}
		self.shown = want;
		Some(want)
	}

	/// ✗: hide, and stay hidden until the host monitor leaves HDR.
	pub(crate) fn dismiss(&mut self) {
		self.shown = false;
		self.dismissed = true;
	}
}

#[cfg(test)]
mod hdr_suggest_tests {
	use super::HdrSuggest;

	#[test]
	fn the_card_shows_while_the_host_is_hdr_and_the_link_carries_it() {
		let mut s = HdrSuggest::default();
		assert_eq!(s.update(false, true, true), None, "host monitor SDR");
		assert_eq!(s.update(true, true, false), None, "link too weak");
		assert_eq!(s.update(true, true, true), Some(true));
		assert_eq!(s.update(true, true, false), None, "a link dip keeps it");
		assert_eq!(s.update(false, true, true), Some(false), "host left HDR");
	}

	#[test]
	fn a_dismissed_card_returns_only_after_the_host_left_hdr() {
		let mut s = HdrSuggest::default();
		assert_eq!(s.update(true, true, true), Some(true));
		s.dismiss();
		assert_eq!(s.update(true, true, true), None);
		assert_eq!(s.update(false, true, true), None);
		assert_eq!(s.update(true, true, true), Some(true), "a new HDR episode");
	}

	#[test]
	fn accepting_or_turning_hdr_on_takes_the_card_away() {
		let mut s = HdrSuggest::default();
		assert_eq!(s.update(true, true, true), Some(true));
		// Streaming HDR10 now: the offer is gone.
		assert_eq!(s.update(true, false, true), Some(false));
		assert_eq!(s.update(true, false, true), None);
	}
}

#[cfg(test)]
mod hdr_tests {
	use super::hdr_possible;

	#[test]
	fn hdr_is_asked_only_when_every_link_can_carry_it() {
		assert!(hdr_possible(true, "h265", true));
		assert!(hdr_possible(true, "av1", true));
		assert!(!hdr_possible(false, "h265", true), "host without FEAT_HDR");
		assert!(!hdr_possible(true, "h264", true), "no 10-bit H.264 on the host");
		assert!(!hdr_possible(true, "h265", false), "client cannot decode 10-bit");
	}
	#[test]
	fn a_codec_switch_re_decides_hdr() {
		use super::HdrNeg;
		// The client's AV1 decoder failed the 10-bit probe; HEVC passed.
		let n = HdrNeg { pref: true, host: true, ten_bit: vec!["h265".into()], force: false, ..Default::default() };
		assert!(n.want("h265"));
		assert!(!n.want("av1"), "h265 -> av1 must drop HDR (8-bit-only AV1 decoder)");
		assert!(!n.want("h264"));
		// A session that started on h264 asks for HDR after a switch to h265.
		assert!(!n.want("h264") && n.want("h265"));
		// Settings off / host without FEAT_HDR: never, whatever the codec.
		assert!(!HdrNeg { pref: false, ..n.clone() }.want("h265"));
		assert!(!HdrNeg { host: false, ..n.clone() }.want("h265"));
		// The debug override asks regardless.
		assert!(HdrNeg { force: true, pref: false, ..n }.want("h264"));
	}
}

/// Whether this client streams with reference-frame invalidation: the host can do it
/// (`host_cap`: FEAT_RFI over the media-over-session NACK path) and the session's renderer takes
/// part — pulsar-render (`pulsar_render`; its `stream/rtp.rs` reports a hole as `vidsink-rfi` and
/// resumes at the recovery tag), on Linux only through its Rust RTP path (`rust_rtp`: the app's
/// Unix video socket; `PULSAR_LINUX_DEMUX=ffmpeg` = libavformat's demux, which does neither). An
/// mpv / ffplay fallback never reports a hole, and the app skips the keyframe request on an
/// unrepaired loss when RFI is on (`hold.rs` `rfi_reach`) — such a session must not ask for RFI.
/// `env` = `PULSAR_RFI` (`0` keeps the keyframe recovery, A/B).
fn rfi_client(host_cap: bool, pulsar_render: bool, linux: bool, rust_rtp: bool, env: Option<&str>) -> bool {
	host_cap && pulsar_render && (!linux || rust_rtp) && env != Some("0")
}

#[cfg(test)]
mod rfi_tests {
	use super::rfi_client;

	#[test]
	fn rfi_on_every_os_with_pulsar_render() {
		// Windows / macOS (`linux` false: the UDP path always runs stream/rtp.rs).
		assert!(rfi_client(true, true, false, false, None));
		// Linux on the Rust RTP path.
		assert!(rfi_client(true, true, true, true, None));
	}

	#[test]
	fn no_rfi_without_the_renderer_side_or_the_host() {
		assert!(!rfi_client(false, true, false, false, None), "host without FEAT_RFI");
		assert!(!rfi_client(true, false, false, false, None), "mpv / ffplay fallback");
		assert!(!rfi_client(true, true, true, false, None), "Linux libavformat demux");
		assert!(!rfi_client(true, true, false, false, Some("0")), "PULSAR_RFI=0");
		assert!(rfi_client(true, true, false, false, Some("1")));
	}
}

#[cfg(test)]
mod tests {
	use super::resolve_codec;

	fn set(v: &[&str]) -> Vec<String> {
		v.iter().map(|s| s.to_string()).collect()
	}

	#[test]
	fn yuv444_auto_prefers_a_444_codec() {
		use super::pick_codec;
		let all = set(&["h264", "h265", "av1"]);
		// Not wanted: the normal best-first pick.
		assert_eq!(pick_codec("auto", &all, &[], &set(&["h265"]), false), "av1");
		// Wanted: HEVC 4:4:4 beats AV1 4:2:0.
		assert_eq!(pick_codec("auto", &all, &[], &set(&["h265"]), true), "h265");
		assert_eq!(pick_codec("", &all, &[], &set(&["h264", "h265"]), true), "h265");
		// Nothing decodes 4:4:4: the normal order.
		assert_eq!(pick_codec("auto", &all, &[], &[], true), "av1");
		// A codec picked by name stays.
		assert_eq!(pick_codec("h264", &all, &[], &set(&["h265"]), true), "h264");
	}

	#[test]
	fn yuv444_within_the_decoders_pixel_rate() {
		use super::yuv444_fits;
		// No limit (hardware decode).
		assert!(yuv444_fits(0, (3840, 2160, 120)));
		assert!(yuv444_fits(0, (0, 0, 0)));
		let max = 1920 * 1080 * 60;
		assert!(yuv444_fits(max, (1920, 1080, 60)));
		assert!(!yuv444_fits(max, (1920, 1080, 120)));
		assert!(!yuv444_fits(max, (2560, 1440, 60)));
		// Unknown size with a limit: 4:2:0. Unknown fps = 60.
		assert!(!yuv444_fits(max, (0, 0, 60)));
		assert!(yuv444_fits(max, (1920, 1080, 0)));
	}

	#[test]
	fn yuv444_only_in_a_codec_the_renderer_shows_in_444() {
		use super::yuv444_for;
		// Not opted in: never (4:2:0 stays the default).
		assert!(!yuv444_for(false, "h265", &set(&["h265"])));
		assert!(yuv444_for(true, "h265", &set(&["h265"])));
		// The renderer cannot show 4:4:4 at all (e.g. a Windows GPU without HEVC RExt decode).
		assert!(!yuv444_for(true, "h265", &[]));
		// Another codec than the one it decodes in 4:4:4.
		assert!(!yuv444_for(true, "h264", &set(&["h265"])));
	}

	#[test]
	fn auto_picks_the_best_negotiated_codec() {
		let none = set(&[]);
		assert_eq!(resolve_codec("auto", &set(&["h264", "h265"]), &none), "h265");
		assert_eq!(resolve_codec("", &set(&["h264"]), &none), "h264");
		assert_eq!(resolve_codec("auto", &set(&[]), &none), "h264");
	}

	#[test]
	fn auto_prefers_a_hardware_decoded_codec() {
		// The gaming PC as client: AV1 decodes in software, H.264/HEVC in hardware.
		let all = set(&["av1", "h265", "h264"]);
		assert_eq!(resolve_codec("auto", &all, &set(&["h264", "h265"])), "h265");
		assert_eq!(resolve_codec("auto", &all, &set(&["h264"])), "h264");
		assert_eq!(resolve_codec("auto", &all, &set(&["av1", "h265", "h264"])), "av1");
		// A hw codec the host cannot send does not count: the plain order applies.
		assert_eq!(resolve_codec("auto", &set(&["h265", "h264"]), &set(&["av1"])), "h265");
		// No hardware decoder at all: the plain quality order.
		assert_eq!(resolve_codec("auto", &all, &set(&[])), "av1");
		// An explicit pick in the set still wins over the hardware preference.
		assert_eq!(resolve_codec("av1", &all, &set(&["h264", "h265"])), "av1");
		// An explicit pick outside the set degrades to the hw-aware pick.
		assert_eq!(resolve_codec("av1", &set(&["h265", "h264"]), &set(&["h264"])), "h264");
	}

	#[test]
	fn a_codec_the_host_cannot_send_degrades_instead_of_going_black() {
		let none = set(&[]);
		// The 2026-10-29 session: an h264-only software host, h265 picked in the menu.
		assert_eq!(resolve_codec("h265", &set(&["h264"]), &none), "h264");
		assert_eq!(resolve_codec("h264", &set(&["h264", "h265"]), &none), "h264");
		// Nothing learned (old host / caps timeout): honored, the host degrades it.
		assert_eq!(resolve_codec("av1", &set(&[]), &none), "av1");
	}
}

/// The adaptive controller's ceiling when neither the user nor the transport set one (shared
/// with the mobile client; see `pulsar_core::adapt::caps`).
pub(crate) use pulsar_core::adapt::caps::auto_cap_kbps;

#[cfg(test)]
mod audio_quality_tests {
	use super::{audio_quality_for, auto_audio_quality};
	use crate::adapt_memory::PathClass;
	use pulsar_core::audio::AudioQuality::{High, Raw, Standard};

	#[test]
	fn auto_takes_the_highest_the_path_carries() {
		assert_eq!(auto_audio_quality(Some(18_920), PathClass::Lan, true, false), Raw);
		// The same LAN over this client's Wi-Fi: High Opus, never L16.
		assert_eq!(auto_audio_quality(Some(18_920), PathClass::Lan, true, true), High);
		// No raw-capable host, or not a LAN, or a thin LAN: Opus.
		assert_eq!(auto_audio_quality(Some(18_920), PathClass::Lan, false, false), High);
		assert_eq!(auto_audio_quality(Some(18_920), PathClass::Wan, true, false), High);
		assert_eq!(auto_audio_quality(Some(9_000), PathClass::Lan, true, false), High);
		assert_eq!(auto_audio_quality(Some(2_000), PathClass::Relay, true, false), Standard);
		// An older host has no probe: a LAN still gets High, anything else Standard.
		assert_eq!(auto_audio_quality(None, PathClass::Lan, false, false), High);
		assert_eq!(auto_audio_quality(None, PathClass::Relay, false, false), Standard);
	}

	#[test]
	fn a_pick_wins_over_auto_and_raw_needs_the_host() {
		assert_eq!(audio_quality_for("auto", Raw, true), Raw);
		assert_eq!(audio_quality_for("standard", Raw, true), Standard);
		assert_eq!(audio_quality_for("high", Standard, true), High);
		assert_eq!(audio_quality_for("raw", Standard, true), Raw);
		assert_eq!(audio_quality_for("raw", Standard, false), High);
		assert_eq!(audio_quality_for("???", High, true), High);
	}
}
