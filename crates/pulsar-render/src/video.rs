//! Linux rkmpp video decode + zero-copy GL present, ported from `pulsar-vidsink.c`. Runs in the
//! SAME process/GL context as the egui overlay so the overlay is a child of the app window
//! (moves/clips/stacks with it — no separate top-level, no compositor desync). Decode on a
//! worker thread → DRM_PRIME mailbox; the main thread imports the newest frame as an
//! `EGL_LINUX_DMA_BUF_EXT` EGLImage → `GL_TEXTURE_EXTERNAL_OES` → draws a letterboxed quad.
//! Desktop GPUs take the same road when the decoder sits on the display GPU: VAAPI's
//! two-layer NV12 dmabuf as two TEXTURE_2D EGLImages, CUDA frames via CUDA↔GL interop.

// The decode backend (Cargo features): `libav` = libavcodec in this file (+ decode.rs), else
// GStreamer (`video_gst.rs`, a child module so it shares the mailbox / flags below). Both hand
// the presenter the same frame shapes; without libav `avshim` provides them.
#[cfg(feature = "libav")]
use ffmpeg_sys_next as ff;
#[cfg(not(feature = "libav"))]
use crate::avshim as ff;
#[cfg(not(feature = "libav"))]
#[path = "video_gst.rs"]
mod gst_backend;
#[cfg(not(feature = "libav"))]
use gst_backend::decode_once;
use std::collections::VecDeque;
use std::ffi::{c_void, CString};
use std::os::raw::c_int;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

// --- EGL/GL extension constants (not in khronos-egl's typed API) ---
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const FD_EXT: [i32; 3] = [0x3272, 0x3275, 0x3278];
const OFFSET_EXT: [i32; 3] = [0x3273, 0x3276, 0x3279];
const PITCH_EXT: [i32; 3] = [0x3274, 0x3277, 0x327A];
const MOD_LO_EXT: [i32; 3] = [0x3443, 0x3445, 0x3447];
const MOD_HI_EXT: [i32; 3] = [0x3444, 0x3446, 0x3448];
const EGL_NONE_I: i32 = 0x3038;
// EGL_EXT_image_dma_buf_import colour hints (values in `colour::egl_hints`).
const EGL_YUV_COLOR_SPACE_HINT_EXT: i32 = 0x327B;
const EGL_SAMPLE_RANGE_HINT_EXT: i32 = 0x327C;
pub const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
// DRM fourccs of the per-plane layers VAAPI exports for NV12 / P010 (separate layers).
const DRM_FORMAT_R8: u32 = 0x2020_3852; // 'R8  '
const DRM_FORMAT_GR88: u32 = 0x3838_5247; // 'GR88'
const DRM_FORMAT_R16: u32 = 0x2036_3152; // 'R16 '
const DRM_FORMAT_GR1616: u32 = 0x3233_5247; // 'GR32'

// --- DRM_PRIME frame queue (decode thread → render thread) ---
struct FramePtr(*mut ff::AVFrame);
unsafe impl Send for FramePtr {}

/// Max frames buffered between decode and present (env `PULSAR_QCAP`, default 3, min 2). With
/// pacing ON the present side drains this FIFO one frame per vsync, so a clumped/bursty arrival
/// (network/receive jitter, a periodic delivery gap) is spread smoothly over the next vsyncs
/// instead of collapsing to one update — Moonlight-style frame pacing. Costs ≤ QCAP-1 frames of
/// latency (~16 ms @120 fps at the default 3); raise it to absorb a larger arrival gap at a
/// proportional latency cost. Pacing OFF keeps only the newest frame each present (lowest latency).
static QCAP: AtomicUsize = AtomicUsize::new(3);

static MBX: Mutex<VecDeque<FramePtr>> = Mutex::new(VecDeque::new());
static STOP: AtomicBool = AtomicBool::new(false);
/// Live demuxer/decoder reopen (codec switch). On RK3588 the renderer PROCESS must survive a
/// codec change (killing it corrupts WebKit's shared Mali GL state — the desktop/Windows
/// backends respawn instead), so the app rewrites the SDP and sends `reopen <path>` over stdin:
/// the decode loop tears the old demuxer+decoder down and reopens in place.
static REOPEN: AtomicBool = AtomicBool::new(false);
static REOPEN_SDP: Mutex<Option<String>> = Mutex::new(None);
/// Set by the presenter side after a GL context loss (GPU reset, NVIDIA suspend/resume purge):
/// the decode thread reopens its hardware decoder in place on a fresh hw device context. A
/// VAAPI/CUDA decoder whose device died with the GPU keeps "decoding" into dead surfaces —
/// errors or garbage, never a picture — and the zero-output fallback does not catch it (it
/// only watches a decoder that never produced a frame since it was opened).
static DECODER_RESET: AtomicBool = AtomicBool::new(false);

/// Ask the decode thread to reopen its hardware decoder (see [`DECODER_RESET`]); a no-op for a
/// software decoder.
pub fn request_decoder_reset() {
	DECODER_RESET.store(true, Ordering::Relaxed);
}
/// True from the moment a reopen is requested (monitor/codec switch) until the new
/// stream's first keyframe decodes — the overlay draws a "switching…" indicator over
/// the held last frame so the user sees the change is in progress, not a hang. Only set
/// on a REOPEN (not the initial connect, which has its own connecting screen).
pub static SWITCHING: AtomicBool = AtomicBool::new(false);
/// Monotonic-millis deadline by which the switch (reopen) must produce its first keyframe,
/// or 0 = no switch in progress. If a monitor/codec switch fails silently (the host can't
/// capture the new output, or its restarted encoder never sends a keyframe on the same UDP
/// port), nothing else would ever clear SWITCHING or unblock `av_read_frame` — the overlay
/// would spin forever over the held frame. Past the deadline the interrupt callback aborts
/// the blocked read and the decode loop retries the open, so a silent switch self-recovers.
static SWITCH_DEADLINE_MS: AtomicU64 = AtomicU64::new(0);
/// How long a switch may take to produce its first keyframe before we give up waiting on the
/// (possibly silent) new stream, clear the spinner and retry the reopen. Covers the host's
/// restream gap + a couple of GOPs of slack.
const SWITCH_TIMEOUT_MS: u64 = 6_000;
/// RTP reorder wait (`AVFormatContext.max_delay`, µs) the app derives from the measured
/// keepalive RTT (stdin `maxdelay <us>`, adaptive streaming Phase 0.5): a NACK retransmit
/// needs ~1 RTT to land, so on a sequence gap the demuxer must wait at least that long before
/// flushing past the hole — a fixed 100 ms made every repair "too late" on slower routes.
/// libav reads the field on every fetch, so the decode loop applies changes live. 0 = not
/// received yet → the open-time default. `PULSAR_MAXDELAY` (env) pins it for diagnosis.
static MAX_DELAY_US: AtomicU64 = AtomicU64::new(0);
/// Loss hold: decoded frames are decoded but NOT presented for a bounded moment (stdin
/// `hold <ms>`, sent by the app the moment a NACK repair is written off): the presenter keeps
/// the last good frame while the requested keyframe is on its way, instead of showing the
/// reference-less smear. A keyframe packet ends it early; an active hold is never extended, and
/// only the first request of a loss episode arms one (`stream::recovery::LossHold`), so
/// back-to-back losses can't chain into a long freeze. Never on an intra-refreshed stream
/// (no keyframe comes; the rolling wave heals the concealed picture). Shared by the stdin
/// thread (requests) and the decode thread (frames, keyframes).
static LOSS_HOLD: Mutex<crate::stream::recovery::LossHold> = Mutex::new(crate::stream::recovery::LossHold::new());

/// App → renderer: the RTT-derived RTP reorder wait (see `MAX_DELAY_US`).
pub fn set_max_delay_us(us: u64) {
	// Same ceiling as the Rust RTP path (`rtp::MAX_DELAY_CAP_US`): a longer wait only holds
	// every frame behind a hole and releases them as one burst.
	MAX_DELAY_US.store(us.min(crate::stream::rtp::MAX_DELAY_CAP_US), Ordering::Relaxed);
	// The Rust RTP path's reorder buffer takes the same wait.
	crate::stream::rtp::set_max_delay_us(us);
}

/// App → renderer (`ir 0|1`): the stream is intra-refreshed — after a gap the Rust RTP path
/// resumes at the next whole access unit instead of waiting for a keyframe (`rtp::IR_MODE`).
pub fn set_ir_mode(on: bool) {
	crate::stream::rtp::IR_MODE.store(on, Ordering::SeqCst);
}

/// App → renderer (`rfi 0|1`): the host heals losses by reference-frame invalidation — report
/// holes (`vidsink-rfi`) and resume at the recovery tag (`rtp::RFI_MODE`). Rust RTP path only.
pub fn set_rfi_mode(on: bool) {
	crate::stream::rtp::RFI_MODE.store(on, Ordering::SeqCst);
}

/// Report the end of a loss hold on stdout (`vidsink-hold <how> <frames> <ms>`) — the app
/// logs it, the validation script counts freezes from it — and on stderr for a terminal.
/// `ms` = how long presentation was held (arming → keyframe / deadline).
fn report_hold_end(e: crate::stream::recovery::HoldEnd) {
	let (how, frames, ms) = (e.how, e.frames, e.ms);
	println!("vidsink-hold {how} {frames} {ms}");
	{
		use std::io::Write;
		let _ = std::io::stdout().flush();
	}
	eprintln!("pulsar-render: loss hold ended by {how} ({frames} frames, {ms} ms)");
}

/// App → renderer: an unrepaired loss happened — hold the last good frame for up to `ms`
/// (or until the next keyframe), if this starts a loss episode. See `LOSS_HOLD`.
/// Not on an intra-refresh stream (nothing ends the hold early, the wave heals the concealed
/// picture) nor on an RFI one: the depacketizer already withholds every access unit until the
/// recovery frame or a keyframe (`rtp::RFI_MODE`), so nothing smeared reaches the decoder — and
/// the recovery frame is no keyframe, so a hold would freeze the clean picture after it until
/// the deadline. (The app sends no `hold` then either, `hold.rs`; this covers a late one.)
pub fn hold_for_ms(ms: u64) {
	let ir = crate::stream::rtp::IR_MODE.load(Ordering::Relaxed) || crate::stream::rtp::RFI_MODE.load(Ordering::Relaxed);
	// Take the result out first: the report writes to stdout, not under the decode thread's lock.
	let ended = LOSS_HOLD.lock().unwrap().request(mono_ms(), ms, ir);
	if let Some(e) = ended {
		report_hold_end(e);
	}
}

#[cfg(feature = "libav")]
/// `max_delay` to open the demuxer with: the env pin, else the app-derived value if it
/// already arrived, else 100 ms (the pre-Phase-0 default; LAN-sized).
fn open_max_delay_us() -> u64 {
	std::env::var("PULSAR_MAXDELAY")
		.ok()
		.and_then(|v| v.parse::<u64>().ok())
		.or_else(|| Some(MAX_DELAY_US.load(Ordering::Relaxed)).filter(|&v| v > 0))
		.unwrap_or(100_000)
}

/// No decoder on this computer shows the current stream (`report_no_decoder`): the codec, for the
/// message the render loop puts on screen in place of the picture. Cleared by the first picture
/// and by a reopen.
pub static NO_DECODER: Mutex<Option<&'static str>> = Mutex::new(None);

/// Say that nothing decodes this stream: on stdout for the app (`vidsink-nodec <codec>`), on
/// stderr, and on screen (`NO_DECODER`). Once per stream.
fn report_no_decoder(codec: crate::stream::Codec) {
	let (id, label) = match codec {
		crate::stream::Codec::H264 => ("h264", "H.264"),
		crate::stream::Codec::H265 => ("h265", "HEVC (H.265)"),
		crate::stream::Codec::Av1 => ("av1", "AV1"),
	};
	if NO_DECODER.lock().unwrap().replace(label).is_some() {
		return;
	}
	eprintln!("pulsar-render: no working {label} decoder on this computer");
	println!("vidsink-nodec {id}");
	use std::io::Write as _;
	let _ = std::io::stdout().flush();
	notify_frame();
}

/// Say that only the CPU decodes this stream (`vidsink-decsw <codec>`): the app may move it to a
/// codec the GPU decodes. Not for a session that may be 4:4:4, where the CPU is the intended path.
fn report_cpu_decoding(codec: crate::stream::Codec) {
	if std::env::var_os("PULSAR_YUV444").is_some() {
		return;
	}
	println!("vidsink-decsw {}", codec.id());
	use std::io::Write as _;
	let _ = std::io::stdout().flush();
}

/// Forget it: a picture came, another stream is opened, or the session ended.
pub fn clear_no_decoder() {
	*NO_DECODER.lock().unwrap() = None;
}

#[cfg(feature = "libav")]
fn stream_codec(id: ff::AVCodecID) -> crate::stream::Codec {
	match id {
		ff::AVCodecID::AV_CODEC_ID_HEVC => crate::stream::Codec::H265,
		ff::AVCodecID::AV_CODEC_ID_AV1 => crate::stream::Codec::Av1,
		_ => crate::stream::Codec::H264,
	}
}

/// Monotonic milliseconds since first use (for the switch deadline; no wall-clock jumps).
fn mono_ms() -> u64 {
	use std::sync::OnceLock;
	use std::time::Instant;
	static E: OnceLock<Instant> = OnceLock::new();
	E.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Public alias for linux.rs stall detection (linux.rs cannot call the private `mono_ms`).
pub fn mono_ms_pub() -> u64 {
	mono_ms()
}

/// True once a switch (reopen) has been waiting past `SWITCH_TIMEOUT_MS` without a keyframe.
fn switch_timed_out() -> bool {
	let d = SWITCH_DEADLINE_MS.load(Ordering::Relaxed);
	d != 0 && mono_ms() >= d
}

/// Queue a live reopen on `sdp_path` (called from the stdin reader on a `reopen` line).
pub fn request_reopen(sdp_path: &str) {
	// Set REOPEN_SDP and REOPEN under the SAME lock the decode loop uses to take()+clear them,
	// so a second reopen arriving between the loop's take() and store(false) can't be clobbered
	// back to REOPEN=false (a TOCTOU that dropped the second switch — the new SDP would sit in
	// REOPEN_SDP with REOPEN=false until the next EOF). With both atomics flipped inside the
	// mutex, the decode loop either sees the new SDP on its take() or re-breaks immediately on
	// the still-set REOPEN flag and picks it up on the next pass.
	{
		let mut sdp = REOPEN_SDP.lock().unwrap();
		*sdp = Some(sdp_path.to_string());
		REOPEN.store(true, Ordering::Relaxed);
	}
	clear_no_decoder();
	SWITCHING.store(true, Ordering::Relaxed);
	// Arm the switch deadline so a silent new stream can't hang the spinner forever.
	SWITCH_DEADLINE_MS.store(mono_ms() + SWITCH_TIMEOUT_MS, Ordering::Relaxed);
}

#[cfg(feature = "libav")]
/// libav interrupt callback: abort a blocked demuxer read on stop/reopen, or once a switch
/// has waited past its deadline, so the decode loop can't hang waiting for packets that will
/// never come (e.g. the host already switched codecs / monitors and the new RTP flow stayed
/// silent on the same port).
unsafe extern "C" fn intr_cb(_: *mut c_void) -> c_int {
	(STOP.load(Ordering::Relaxed) || REOPEN.load(Ordering::Relaxed) || switch_timed_out()) as c_int
}
/// Frame pacing toggle. false = newest-wins (drain all-but-newest each present); true =
/// Moonlight per-vblank metering (present exactly ONE oldest frame per draw/vblank, hold the
/// last frame on underflow, adaptive depth ≤ PACE_CEIL). The startup default is ON (set via
/// `video::set_pace(true)` from linux.rs; `PULSAR_PACE=0` forces off). Flipped live by linux.rs's
/// stdin reader on a `pace 0|1` line.
static PACE: AtomicBool = AtomicBool::new(false);
/// Estimated source frame interval in microseconds (EMA over decoded-frame arrivals). DIAGNOSTIC
/// ONLY now — the Moonlight pacer drives cadence off the real vblank (one frame per draw), NOT
/// this timer (the old EMA-cadence pacer beat-drifted vs the panel). Kept for future HUD use.
static SRC_US: AtomicU64 = AtomicU64::new(16_666);

/// Decoded frames published so far, and a wakeup for a render loop that has no vblank wait to
/// block on (swap interval 0 under a compositor): it sleeps until the next frame instead of
/// redrawing in a tight loop.
static FRAME_SEQ: AtomicU64 = AtomicU64::new(0);
static FRAME_WAKE: std::sync::Condvar = std::sync::Condvar::new();
static FRAME_WAKE_M: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn notify_frame() {
	FRAME_SEQ.fetch_add(1, Ordering::Release);
	FRAME_WAKE.notify_all();
}

/// Block until a frame newer than `seen` is published, or `timeout` passes; returns the latest
/// frame number. With pacing on, the wait is also capped at the source frame period so the
/// pacer still gets its ticks.
pub fn wait_frame(seen: u64, timeout: std::time::Duration) -> u64 {
	let timeout = if pace_on() {
		timeout.min(std::time::Duration::from_micros(SRC_US.load(Ordering::Relaxed).max(1_000)))
	} else {
		timeout
	};
	let g = FRAME_WAKE_M.lock().unwrap();
	let _ = FRAME_WAKE.wait_timeout_while(g, timeout, |_| FRAME_SEQ.load(Ordering::Acquire) == seen);
	FRAME_SEQ.load(Ordering::Acquire)
}
/// Demuxed video bytes received since the presenter last sampled it (received-stream bitrate,
/// matching mpv's `video-bitrate` notion). The decode thread adds each packet's size; the
/// presenter swaps it to 0 once a second and turns it into Mbit/s for the HUD. Atomic, so the
/// decode thread can poke it without taking the FPS lock the presenter owns.
static VBYTES: AtomicU64 = AtomicU64::new(0);
/// EMA of per-frame decode time in microseconds — how long `avcodec_receive_frame` takes to
/// hand us a decoded frame. Drives the overlay's "Decode ms" tile (was hardcoded 0 before).
pub static DEC_US: AtomicU64 = AtomicU64::new(0);
pub static FPS: Mutex<[f32; 3]> = Mutex::new([0.0; 3]); // fps, mbit, ms (filled by main on present)
/// True while the stream is stalled (no fresh frame for ≥ STALL_SECS) and video was
/// previously live. Cleared the moment a fresh frame arrives again. The render loop
/// drives this on Windows (per-AU queue); linux.rs drives it from LAST_FRAME_MS.
pub static STALLED: AtomicBool = AtomicBool::new(false);
/// Set when the app reuses the resident renderer for a DIFFERENT host (it sends `show`
/// before `reopen`). The render loop then drops the previous host's held frame so its last
/// view isn't shown while the new stream spins up — Chrome-tab semantics (each connect is a
/// fresh view), not the codec-switch "hold the frame" path (which sends `reopen` alone).
pub static RESET_VIEW: AtomicBool = AtomicBool::new(false);
/// Monotonic-millis timestamp of the LAST fresh decoded frame handed to the GL
/// presenter (updated on every `Presenter::draw()` with a non-empty MBX pop).
/// Used by the Linux render loop to detect a stall without a separate timer thread.
/// 0 = no frame presented yet.
pub static LAST_FRAME_MS: AtomicU64 = AtomicU64::new(0);
/// Live STREAM pixel dimensions (0 = no video yet) — mirrors the `vidsink-dims` stdout
/// report. The ~1 Hz `vidsink-fps` stats line embeds THESE (not the window size!): the app
/// re-emits them as `play-dims`, and the webview's input letterbox mapping uses them — the
/// window size there made the mapping compute a no-op rect and the remote cursor drifted.
pub static VID_W: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
pub static VID_H: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// Human label of the ACTUAL decoder in use (e.g. "h264_rkmpp (HW)") — the egui
/// overlay displays it read-only; selection is always automatic.
pub static DEC_LABEL: Mutex<String> = Mutex::new(String::new());
/// Presenter → decode thread: the decoder GENERATION whose zero-copy frame (DRM_PRIME
/// import or CUDA↔GL interop) could not be shown on this GL; 0 = none. The decode loop
/// reads that decoder's frames back to system memory for the rest of its life. Tagged by
/// generation (each frame carries its decoder's in `AVFrame.opaque`) so a queued frame of
/// the PREVIOUS decoder failing after a switch can't disable zero-copy for the new one.
static ZC_FAILED_GEN: AtomicU64 = AtomicU64::new(0);
/// Generation counter, bumped every time the decode loop opens a decoder.
static DEC_GEN: AtomicU64 = AtomicU64::new(0);

/// The video's on-screen letterbox rectangle in framebuffer PIXELS — `[x, y, w, h]`, updated
/// every `draw()`. The cursor side-channel overlay (linux.rs) reads it to map a normalized host
/// pointer position (0..1 in the streamed screen) to a screen point: the video may be
/// letterboxed/cropped, so the cursor must follow the SAME rect the frame is drawn into. `w==0`
/// means "no frame presented yet" (don't draw the cursor).
pub static VIDEO_RECT: Mutex<[i32; 4]> = Mutex::new([0; 4]);

/// The source frame dimensions in HOST pixels — `[w, h]`, updated every `draw()`. The cursor
/// side-channel overlay (linux.rs) divides the displayed rect (`VIDEO_RECT`) by this to get the
/// host-pixel → displayed-pixel scale, so the cursor bitmap/hotspot (which arrive in raw host
/// pixels) are drawn at the right size and the tip stays aligned when the video isn't shown 1:1.
/// `[0, 0]` means "no frame presented yet".
pub static VIDEO_SRC: Mutex<[i32; 2]> = Mutex::new([0; 2]);

/// View-fit mode for presenting the video in the window (AnyDesk-style): 0 = FIT
/// (letterbox, keep aspect — default), 1 = STRETCH (fill the window, may distort),
/// 2 = ORIGINAL (1:1 source pixels, centered; larger streams crop). Set by the
/// overlay's Display section / the frontend over stdin (`fit fit|stretch|original`).
static FIT_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub fn set_fit(mode: &str) {
	let v = match mode {
		"stretch" => 1,
		"original" => 2,
		_ => 0,
	};
	FIT_MODE.store(v, Ordering::Relaxed);
}

pub fn fit_label() -> &'static str {
	match FIT_MODE.load(Ordering::Relaxed) {
		1 => "stretch",
		2 => "original",
		_ => "fit",
	}
}

/// Live-toggle frame pacing (called from the stdin reader and the startup default).
pub fn set_pace(on: bool) {
	PACE.store(on, Ordering::Relaxed);
}

/// Current pacing state — the overlay reads this each frame so its toggle highlight tracks
/// whatever set it last (the egui click OR a `pace 0|1` line pushed from the frontend).
pub fn pace_on() -> bool {
	PACE.load(Ordering::Relaxed)
}

/// Soft adaptive pacing ceiling: the MOST frames the Moonlight pacer will buffer when the
/// queue has recently drained (so it can absorb the next burst). Within the QCAP hard cap.
/// Set from `--mode` at startup — game=2 (min latency), remote=3 (smoother). The pacer trims
/// toward 1 frame at steady state and only fills toward this ceiling after a recent drain.
static PACE_CEIL: AtomicUsize = AtomicUsize::new(3);

/// Set the adaptive pacing ceiling (clamped ≥1). Called from linux.rs once `--mode` is known.
pub fn set_pace_ceiling(n: usize) {
	PACE_CEIL.store(n.max(1), Ordering::Relaxed);
}

/// Software formats the presenter can display: 3-plane 8-bit YUV (any subsampling)
/// or 2-plane NV12 (what `av_hwframe_transfer_data` readback typically yields).
/// A 10-bit 4:2:0 frame (a host's HDR10 stream: software decode = yuv420p10le, a hwaccel
/// readback that refused NV12 = p010le) → the same picture in 8 bits (yuv420p / nv12), props
/// (incl. the PQ transfer tag) kept, so the presenter's tone-mapping programs take it. The
/// code values stay PQ; only the precision drops (the GL upload path is 8-bit). Null when the
/// format is neither or allocation fails.
#[cfg(feature = "libav")]
pub(crate) unsafe fn ten_bit_to_8(src: *const ff::AVFrame) -> *mut ff::AVFrame {
	use ff::AVPixelFormat::*;
	let f = (*src).format;
	let (out_fmt, planes, shift): (ff::AVPixelFormat, usize, u32) = if f == AV_PIX_FMT_YUV420P10LE as c_int {
		(AV_PIX_FMT_YUV420P, 3, 2)
	} else if f == AV_PIX_FMT_P010LE as c_int {
		(AV_PIX_FMT_NV12, 2, 8)
	} else {
		return ptr::null_mut();
	};
	let mut dst = ff::av_frame_alloc();
	if dst.is_null() {
		return dst;
	}
	(*dst).format = out_fmt as c_int;
	(*dst).width = (*src).width;
	(*dst).height = (*src).height;
	if ff::av_frame_get_buffer(dst, 0) < 0 || ff::av_frame_copy_props(dst, src) < 0 {
		ff::av_frame_free(&mut dst);
		return ptr::null_mut();
	}
	let (w, h) = ((*src).width.max(0) as usize, (*src).height.max(0) as usize);
	for p in 0..planes {
		// Samples per row / rows of this plane: luma full size; chroma half height, and half
		// width per plane (planar) or full width of interleaved Cb,Cr pairs (P010).
		let (sw, sh) = match (p, planes) {
			(0, _) => (w, h),
			(_, 3) => ((w + 1) / 2, (h + 1) / 2),
			_ => (((w + 1) / 2) * 2, (h + 1) / 2),
		};
		let (sl, dl) = ((*src).linesize[p] as isize, (*dst).linesize[p] as isize);
		for y in 0..sh {
			let s = ((*src).data[p] as *const u8).offset(y as isize * sl) as *const u16;
			let d = (*dst).data[p].offset(y as isize * dl);
			for x in 0..sw {
				*d.add(x) = (u16::from_le(std::ptr::read_unaligned(s.add(x))) >> shift).min(255) as u8;
			}
		}
	}
	dst
}

#[cfg(feature = "libav")]
pub fn is_displayable_sw(f: c_int) -> bool {
	is_planar_yuv(f) || f == ff::AVPixelFormat::AV_PIX_FMT_NV12 as c_int
}

#[cfg(feature = "libav")]
/// Planar 8-bit YUV formats the software presenter can upload (3 separate planes; the
/// chroma plane size is derived per format in `Presenter::draw`). A High-4:4:4 stream
/// (e.g. a host that forgot to pin 4:2:0) offers ONLY yuv444p here — rejecting it is a
/// guaranteed black screen, so all common subsamplings are accepted.
fn is_planar_yuv(f: c_int) -> bool {
	use ff::AVPixelFormat::*;
	f == AV_PIX_FMT_YUV420P as c_int
		|| f == AV_PIX_FMT_YUVJ420P as c_int
		|| f == AV_PIX_FMT_YUV422P as c_int
		|| f == AV_PIX_FMT_YUVJ422P as c_int
		|| f == AV_PIX_FMT_YUV444P as c_int
		|| f == AV_PIX_FMT_YUVJ444P as c_int
}

/// Chroma plane dimensions for a planar 8-bit YUV format (Y is full `w`×`h`).
fn chroma_dims(f: c_int, w: i32, h: i32) -> (i32, i32) {
	use ff::AVPixelFormat::*;
	if f == AV_PIX_FMT_YUV444P as c_int || f == AV_PIX_FMT_YUVJ444P as c_int {
		(w, h)
	} else if f == AV_PIX_FMT_YUV422P as c_int || f == AV_PIX_FMT_YUVJ422P as c_int {
		((w + 1) / 2, h)
	} else {
		((w + 1) / 2, (h + 1) / 2) // 4:2:0
	}
}

/// Open the SDP (RTP/H.264, H.265 or AV1 — codec read from the SDP), decode with the matching
/// rkmpp HW decoder (or a software fallback for AV1) into DRM_PRIME, publish newest to the mailbox.
pub fn start_decode(sdp_path: &str) {
	if let Some(n) = std::env::var("PULSAR_QCAP")
		.ok()
		.and_then(|v| v.parse::<usize>().ok())
	{
		QCAP.store(n.max(2), Ordering::Relaxed);
	}
	let sdp = CString::new(sdp_path).unwrap();
	std::thread::spawn(move || {
		// The decode thread at nice -5 (usually inherited from the render main thread already):
		// libavcodec opens one slice thread per core for software HEVC / AV1 and they inherit
		// it, so -10 here would let a decode burst crowd out the compositor (see main.rs
		// boost_process). The RTP thread it starts raises itself to -10.
		let _prio = pulsar_prio::boost_current_thread(pulsar_prio::Role::Decode);
		let mut sdp = sdp;
		loop {
			unsafe { decode_once(&sdp) };
			if STOP.load(Ordering::Relaxed) {
				return;
			}
			// A pending reopen (live codec switch): drop the stale old-codec frames and
			// run another decode pass on the rewritten SDP. No pending path → the demuxer
			// hit EOF / a fatal open error: keep the old end-of-thread behavior.
			// Take the pending SDP and clear REOPEN under the SAME lock request_reopen sets
			// them under, so a concurrent reopen can't land between take() and store(false)
			// and have its REOPEN=true clobbered to false (the dropped-second-switch TOCTOU).
			let mut next = {
				let mut sdp = REOPEN_SDP.lock().unwrap();
				let n = sdp.take();
				REOPEN.store(false, Ordering::Relaxed);
				n
			};
			// A switch was still in progress when this pass ended without a pending reopen —
			// i.e. the reopen's open/decoder validation failed (`break 'decode`) before any
			// keyframe. Clear the spinner and fall through to the park loop below so the
			// thread stays alive waiting for the next `request_reopen` (e.g. the user
			// switches back to H.264/H.265 after an AV1 failure). The renderer process MUST
			// survive on RK3588 — killing it corrupts the shared Mali GL state.
			if next.is_none() && SWITCHING.load(Ordering::Relaxed) {
				SWITCHING.store(false, Ordering::Relaxed);
				SWITCH_DEADLINE_MS.store(0, Ordering::Relaxed);
			}
			match next {
				Some(p) => {
					let mut q = MBX.lock().unwrap();
					while let Some(f) = q.pop_front() {
						let mut o = f.0;
						unsafe { ff::av_frame_free(&mut o) };
					}
					drop(q);
					match CString::new(p) {
						Ok(c) => sdp = c,
						Err(_) => return,
					}
				}
				None => {
					// No pending SDP and not a reopen — this was a plain EOF or a fatal open
					// error on a non-switch path. Return and let the caller decide (STOP
					// → process exit; otherwise the session is over).
					// Exception: if STOP is NOT set, we may be on RK3588 where the process
					// must persist. Park here waiting for the next request_reopen() instead
					// of exiting, so a subsequent codec/monitor switch can revive video
					// without a full disconnect/reconnect.
					loop {
						if STOP.load(Ordering::Relaxed) {
							return;
						}
						std::thread::sleep(std::time::Duration::from_millis(200));
						let mut pending = REOPEN_SDP.lock().unwrap();
						if pending.is_some() {
							// A new reopen arrived while we were parked — take it and
							// re-enter the decode loop, exactly as the normal reopen path.
							let p = pending.take().unwrap();
							REOPEN.store(false, Ordering::Relaxed);
							drop(pending);
							eprintln!("pulsar-render: decode thread revived by new reopen request");
							match CString::new(p) {
								Ok(c) => {
									sdp = c;
									break; // back to the outer `loop { decode_once … }`
								}
								Err(_) => return,
							}
						}
					}
				}
			}
		}
	});
}

#[cfg(feature = "libav")]
/// Where a decode pass gets its compressed video from.
enum Source {
	/// libavformat's RTP/SDP demux on the loopback UDP port (`PULSAR_LINUX_DEMUX=ffmpeg`, or
	/// an SDP without `a=x-pulsar-unix:`). `vs` = the video stream index.
	Demux { fmt: *mut ff::AVFormatContext, vs: c_int },
	/// The Rust RTP path (`stream::rtp`, shared with Windows/macOS): reorder + depacketize on a
	/// receive thread fed over a Unix datagram socket; access units go straight into
	/// `avcodec_send_packet`.
	Rtp(RtpFeed),
}

#[cfg(feature = "libav")]
/// Outcome of one [`Source::read`].
enum Read {
	/// `pkt` holds a video packet.
	Video,
	/// `pkt` holds a packet of another stream (demux only).
	Other,
	/// Nothing this time (a timeout or a recoverable read error); `pkt` is empty.
	Again,
	/// The demuxer ended.
	Eof,
}

/// Access units handed from the receive thread to the decode thread.
struct AuQueue {
	q: Mutex<VecDeque<crate::stream::AccessUnit>>,
	cv: std::sync::Condvar,
}

/// Backlog bound of [`AuQueue`]. Larger than the Windows renderer's 8: decoded frames are
/// bounded downstream (`QCAP`; dropping a decoded frame never breaks a reference chain), so a
/// burst released by the reorder buffer is better decoded than shed. Only a decoder that
/// falls behind for ~1/4 s reaches it. Past it the stale lead-in up to the newest queued
/// keyframe is dropped; a keyframe-less chain may grow to `AU_HARD_CAP`.
const AU_QCAP: usize = 32;
/// Hard bound of a keyframe-less [`AuQueue`] backlog (the Windows renderer's): ~0.5 s at
/// 120 fps. A 250 ms reorder release at 120 fps (~30 AUs) sat right at `AU_QCAP`, and shedding
/// from it there asked an intra-refreshed stream for a keyframe it otherwise never needs.
const AU_HARD_CAP: usize = 64;

#[cfg(feature = "libav")]
struct RtpFeed {
	par: *mut ff::AVCodecParameters,
	q: std::sync::Arc<AuQueue>,
	stop: std::sync::Arc<AtomicBool>,
	thread: Option<std::thread::JoinHandle<()>>,
	/// 90 kHz RTP timestamp unwrapped to 64 bits (packet pts).
	pts: i64,
	last_ts: Option<u32>,
}

#[cfg(feature = "libav")]
impl Source {
	unsafe fn par(&self) -> *const ff::AVCodecParameters {
		match self {
			Source::Demux { fmt, vs } => (**(**fmt).streams.add(*vs as usize)).codecpar,
			Source::Rtp(f) => f.par,
		}
	}

	/// Fetch the next packet into `pkt` (the caller unreferences it after use).
	unsafe fn read(&mut self, pkt: *mut ff::AVPacket, maxdelay_pinned: bool) -> Read {
		match self {
			Source::Demux { fmt, vs } => {
				let fmt = *fmt;
				// Apply the app's RTT-derived reorder wait live (libav reads max_delay per fetch).
				if !maxdelay_pinned {
					let want = MAX_DELAY_US.load(Ordering::Relaxed);
					if want > 0 && (*fmt).max_delay as i64 != want as i64 {
						(*fmt).max_delay = want.min(c_int::MAX as u64) as c_int;
					}
				}
				let r = ff::av_read_frame(fmt, pkt);
				if r == ff::AVERROR_EOF {
					ff::av_packet_unref(pkt);
					return Read::Eof;
				}
				if r < 0 {
					ff::av_packet_unref(pkt);
					return Read::Again;
				}
				if (*pkt).stream_index == *vs {
					Read::Video
				} else {
					Read::Other
				}
			}
			Source::Rtp(f) => {
				let au = {
					let mut g = f.q.q.lock().unwrap();
					if g.is_empty() {
						g = f.q.cv.wait_timeout(g, std::time::Duration::from_millis(20)).unwrap().0;
					}
					g.pop_front()
				};
				let Some(au) = au else { return Read::Again };
				if ff::av_new_packet(pkt, au.data.len() as c_int) < 0 {
					return Read::Again;
				}
				ptr::copy_nonoverlapping(au.data.as_ptr(), (*pkt).data, au.data.len());
				if au.key {
					(*pkt).flags |= ff::AV_PKT_FLAG_KEY;
				}
				if let Some(prev) = f.last_ts {
					f.pts += au.pts_90k.wrapping_sub(prev) as i32 as i64;
				}
				f.last_ts = Some(au.pts_90k);
				(*pkt).pts = f.pts;
				(*pkt).dts = f.pts;
				(*pkt).stream_index = 0;
				Read::Video
			}
		}
	}

	unsafe fn close(self) {
		match self {
			Source::Demux { mut fmt, .. } => ff::avformat_close_input(&mut fmt),
			Source::Rtp(mut f) => {
				f.stop.store(true, Ordering::SeqCst);
				if let Some(t) = f.thread.take() {
					let _ = t.join();
				}
				ff::avcodec_parameters_free(&mut f.par);
			}
		}
	}
}

#[cfg(feature = "libav")]
/// The decode source for `sdp`: the Rust RTP path when the app named a Unix video socket in
/// the SDP (the Linux default), else libavformat's demux. None = could not open (logged).
unsafe fn open_source(sdp: &CString) -> Option<Source> {
	#[cfg(target_os = "linux")]
	if std::env::var("PULSAR_LINUX_DEMUX").map(|v| v != "ffmpeg").unwrap_or(true) {
		if let Ok(path) = sdp.to_str() {
			if let Some(name) = crate::stream::sdp_unix_name(path) {
				return open_rtp(path, &name);
			}
		}
	}
	open_demux(sdp)
}

/// Start the Rust RTP receive thread on the app's Unix video socket `name` (see
/// `stream::rtp::recv_loop_unix`); the codec comes from the SDP's rtpmap.
#[cfg(all(target_os = "linux", feature = "libav"))]
unsafe fn open_rtp(path: &str, name: &str) -> Option<Source> {
	use crate::stream::Codec;
	let codec = match crate::stream::parse_sdp(path) {
		Ok((_, c)) => c,
		Err(e) => {
			eprintln!("pulsar-render: SDP {path} unreadable: {e}");
			return None;
		}
	};
	let par = ff::avcodec_parameters_alloc();
	if par.is_null() {
		return None;
	}
	(*par).codec_type = ff::AVMediaType::AVMEDIA_TYPE_VIDEO;
	(*par).codec_id = match codec {
		Codec::H264 => ff::AVCodecID::AV_CODEC_ID_H264,
		Codec::H265 => ff::AVCodecID::AV_CODEC_ID_HEVC,
		Codec::Av1 => ff::AVCodecID::AV_CODEC_ID_AV1,
	};
	let (q, stop, thread) = spawn_rtp_feed(name, codec);
	Some(Source::Rtp(RtpFeed { par, q, stop, thread, pts: 0, last_ts: None }))
}

/// Start the Rust RTP receive thread on the app's Unix video socket `name` (see
/// `stream::rtp::recv_loop_unix`): access units of `codec` land in the returned queue, bounded
/// by the Windows overflow rule; a lost reference asks the app for an IDR / reports the hole for
/// RFI. Shared by both decode backends (libav `open_rtp`, GStreamer `video_gst.rs`). Set the
/// flag and join the handle to stop it.
#[cfg(target_os = "linux")]
fn spawn_rtp_feed(
	name: &str,
	codec: crate::stream::Codec,
) -> (std::sync::Arc<AuQueue>, std::sync::Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>) {
	use crate::stream::rtp;
	let q = std::sync::Arc::new(AuQueue { q: Mutex::new(VecDeque::new()), cv: std::sync::Condvar::new() });
	let stop = std::sync::Arc::new(AtomicBool::new(false));
	let (q2, stop2, name) = (q.clone(), stop.clone(), name.to_string());
	let thread = std::thread::Builder::new()
		.name("pulsar-rtp".into())
		.spawn(move || {
			// RTP intake at nice -10 (usually inherited already; explicit so it never depends on
			// which thread opened the source).
			let _prio = pulsar_prio::boost_current_thread(pulsar_prio::Role::Network);
			// Rate limit for `vidsink-needidr` (at most 2/s, the Windows renderer's cadence).
			let mut last_needidr = std::time::Instant::now() - std::time::Duration::from_secs(1);
			// Overflow lines at most once per 2 s, with counts (one per AU flooded the log).
			let mut overflow_log = crate::stream::recovery::OverflowLog::new("pulsar-render");
			rtp::recv_loop_unix(
				&name,
				codec,
				|au| {
					let mut g = q2.q.lock().unwrap();
					// Bounded backlog, the Windows overflow rule (win/mod.rs): never cut a delta
					// AU out of the middle of the P-chain. Drop the stale lead-in up to the
					// newest queued keyframe; with no keyframe queued, let an intact chain grow
					// to AU_HARD_CAP (the decode thread decodes all of it, the presenter's
					// bounded mailbox keeps the newest pictures), and only then shed the oldest
					// AU and ask for an IDR at once.
					match crate::stream::recovery::bound_backlog(&mut g, AU_QCAP, AU_HARD_CAP) {
						crate::stream::recovery::Backlog::Kept => {}
						crate::stream::recovery::Backlog::DroppedLeadIn(k) => {
							if let Some(line) = overflow_log.note(k as u32, false, std::time::Instant::now()) {
								eprintln!("{line}");
							}
						}
						crate::stream::recovery::Backlog::ShedOldest => {
							rtp::NEED_IDR.store(true, Ordering::Relaxed);
							if let Some(line) = overflow_log.note(1, true, std::time::Instant::now()) {
								eprintln!("{line}");
							}
						}
					}
					g.push_back(au);
					drop(g);
					q2.cv.notify_one();
				},
				|| {
					use std::io::Write as _;
					// A lost range for the host's reference-frame invalidation: report at once
					// (the host can only reach a recent frame).
					rtp::report_rfi();
					// The depacketizer lost the reference picture: ask the app for an IDR now
					// instead of waiting out the host's periodic keyframe.
					if last_needidr.elapsed() >= std::time::Duration::from_millis(500)
						&& rtp::NEED_IDR.swap(false, Ordering::Relaxed)
					{
						last_needidr = std::time::Instant::now();
						println!("vidsink-needidr");
						let _ = std::io::stdout().flush();
					}
				},
				&stop2,
			);
		})
		.ok();
	(q, stop, thread)
}

#[cfg(feature = "libav")]
/// Open libavformat's RTP/SDP demuxer on `sdp` (the pre-Unix-socket path).
unsafe fn open_demux(sdp: &CString) -> Option<Source> {
	{
		let mut fmt: *mut ff::AVFormatContext = ptr::null_mut();
		let mut opts: *mut ff::AVDictionary = ptr::null_mut();
		let set = |o: &mut *mut ff::AVDictionary, k: &str, v: &str| {
			let k = CString::new(k).unwrap();
			let v = CString::new(v).unwrap();
			ff::av_dict_set(o, k.as_ptr(), v.as_ptr(), 0);
		};
		set(&mut opts, "protocol_whitelist", "file,rtp,udp");
		set(&mut opts, "fflags", "nobuffer+discardcorrupt");
		// RTP reorder window (Moonlight's RtpVideoQueue reassembles fragments in ascending seq
		// before depacketizing). 0 = ZERO tolerance: one reordered UDP fragment corrupts the whole
		// access unit → discardcorrupt drops it → the P-frame reference chain breaks → rkmpp can't
		// decode the next ~10-12 frames until a keyframe → a ~200 ms freeze (the cursor/typing
		// "teleport"). On a 1440p stream each AU spans many fragments, so even a little LAN reorder
		// hits often (measured ~1 lost AU/s). 16 packets covered LAN reorder, but a NACK
		// retransmit re-enters ~1 RTT later — at 15 Mbit/1200 B that's dozens of packets — so the
		// window must hold the in-flight stretch or the retransmit lands "too late" and is dropped.
		// 64 packets ≈ 40 ms of 15 Mbit stream — measured TOO SMALL against a phone host:
		// a single IDR spans ~90 packets at 8 Mbit/1100 B, so any gap inside an IDR burst
		// overflowed the queue ("jitter buffer full") and force-flushed past the hole before
		// the NACK retransmit landed ("RTP: dropping old packet received too late") →
		// mosaic/smear every time. 512 packets (~0.5 s @ 8 Mbit, a few hundred KB) holds the
		// whole burst while a retransmit is in flight; in-order streams are unaffected (the
		// queue drains immediately when there is no gap). (env PULSAR_REORDER overrides.)
		// Envs are parsed as numbers (default on garbage): a non-numeric value on a KNOWN
		// option would fail av_opt_set_dict inside avformat_open_input → permanent black screen.
		let reorder = std::env::var("PULSAR_REORDER")
			.ok()
			.and_then(|v| v.parse::<u64>().ok())
			.unwrap_or(512);
		set(&mut opts, "reorder_queue_size", &reorder.to_string());
		// UDP socket SO_RCVBUF headroom. NOT a latency delay-line: with nobuffer+low_delay the
		// decode thread reads packets immediately, so the socket stays drained at steady state
		// (RecvQ≈0); this only absorbs transient bursts (an IDR spread over many packets).
		// 4 MiB (env PULSAR_BUFSZ); Pi rmem_max is 16 MiB (sysctl).
		let bufsz = std::env::var("PULSAR_BUFSZ")
			.ok()
			.and_then(|v| v.parse::<u64>().ok())
			.unwrap_or(4_194_304);
		set(&mut opts, "buffer_size", &bufsz.to_string());
		// How long the demuxer waits on a SEQ GAP for the missing packet before skipping ahead
		// (µs). 0 made the NACK retransmit path useless: on any loss the queue was flushed
		// instantly ("max delay reached"), and when the host's resend arrived ~1 RTT later the
		// demuxer had moved past it → "RTP: dropping old packet received too late" → broken
		// reference chain → green/mosaic smear until the next keyframe (gop=120 ≈ 2 s). 40 ms
		// covers the LAN-relay/hairpin NACK round-trip; in-order packets are still delivered
		// immediately (this delays ONLY when a gap is being waited out), so steady-state latency
		// is unchanged. Raised 40 → 100 ms: against a phone host over Wi-Fi (+ possibly a
		// remote relay) the detect→NACK→retransmit→arrive loop measured past 40 ms, so every
		// retransmit was already "too late" and the picture stayed corrupt until the next
		// keyframe. 100 ms still only bites while a hole is being waited out.
		// (env PULSAR_MAXDELAY overrides, µs.) Since Phase 0.5 the app re-derives it from the
		// measured RTT (`maxdelay` over stdin) and the decode loop applies it live.
		let maxdelay = open_max_delay_us();
		set(&mut opts, "max_delay", &maxdelay.to_string());
		// Make avformat_find_stream_info (below) return ASAP instead of sitting in libav's
		// default ~5 s analyze window. The codec is ALREADY known from the SDP (the m=video
		// rtpmap sets codec_id) and SPS/PPS arrive in-band on every IDR (host repeatSPSPPS),
		// so there is nothing to probe — without this, every monitor/codec-switch REOPEN
		// blocked here for ~5 s on top of the host's restream gap (the "switch takes 5-8 s"
		// even though the host already resumed). analyzeduration=0 + fpsprobesize=0 (don't
		// burn frames measuring an fps we don't use — the renderer is untimed) collapses the
		// probe; a tiny probesize bounds the byte budget. (envs override for diagnosis.)
		let analyzedur = std::env::var("PULSAR_ANALYZEDUR")
			.ok()
			.and_then(|v| v.parse::<u64>().ok())
			.unwrap_or(0);
		set(&mut opts, "analyzeduration", &analyzedur.to_string());
		let probesize = std::env::var("PULSAR_PROBESIZE")
			.ok()
			.and_then(|v| v.parse::<u64>().ok())
			.unwrap_or(100_000);
		set(&mut opts, "probesize", &probesize.to_string());
		set(&mut opts, "fpsprobesize", "0");
		// Pre-allocate the context to install the interrupt callback (a blocked RTP read
		// must abort on stop/reopen). avformat_open_input frees it on failure as usual.
		//
		// Retry on open failure for up to ~800 ms: on a codec/monitor switch the spawner
		// (respawn_render_for_codec) kills the old renderer via stop_render_child (SIGTERM
		// + up to 600 ms wait, then SIGKILL+wait) before launching this new process, so
		// the UDP port should already be free. But there can be a brief kernel delay
		// between the child's death and the bound UDP socket being released. Retrying
		// here turns that transient race into a non-event instead of a permanent black
		// screen for the rest of the session.
		let opened = {
			let mut ok = false;
			for attempt in 0..8u32 {
				if attempt > 0 {
					std::thread::sleep(std::time::Duration::from_millis(100));
				}
				if STOP.load(Ordering::Relaxed) || REOPEN.load(Ordering::Relaxed) {
					break; // stop/reopen requested — exit the retry loop and let decode_once return
				}
				// avformat_alloc_context returns a context we own; avformat_open_input frees
				// it on failure, so we re-allocate on every retry.
				fmt = ff::avformat_alloc_context();
				(*fmt).interrupt_callback.callback = Some(intr_cb);
				(*fmt).interrupt_callback.opaque = ptr::null_mut();
				// Re-build the dict for each attempt: avformat_open_input consumes and
				// frees consumed entries; calling it again on the same dict after a failure
				// would re-use already-freed memory.
				let mut retry_opts: *mut ff::AVDictionary = ptr::null_mut();
				let set2 = |o: &mut *mut ff::AVDictionary, k: &str, v: &str| {
					let k = CString::new(k).unwrap();
					let v = CString::new(v).unwrap();
					ff::av_dict_set(o, k.as_ptr(), v.as_ptr(), 0);
				};
				set2(&mut retry_opts, "protocol_whitelist", "file,rtp,udp");
				set2(&mut retry_opts, "fflags", "nobuffer+discardcorrupt");
				let reorder2 = std::env::var("PULSAR_REORDER")
					.ok()
					.and_then(|v| v.parse::<u64>().ok())
					.unwrap_or(64);
				set2(&mut retry_opts, "reorder_queue_size", &reorder2.to_string());
				let bufsz2 = std::env::var("PULSAR_BUFSZ")
					.ok()
					.and_then(|v| v.parse::<u64>().ok())
					.unwrap_or(4_194_304);
				set2(&mut retry_opts, "buffer_size", &bufsz2.to_string());
				// Same value as the first attempt (this used to default to a stale 40 ms).
				let maxdelay2 = open_max_delay_us();
				set2(&mut retry_opts, "max_delay", &maxdelay2.to_string());
				let analyzedur2 = std::env::var("PULSAR_ANALYZEDUR")
					.ok()
					.and_then(|v| v.parse::<u64>().ok())
					.unwrap_or(0);
				set2(&mut retry_opts, "analyzeduration", &analyzedur2.to_string());
				let probesize2 = std::env::var("PULSAR_PROBESIZE")
					.ok()
					.and_then(|v| v.parse::<u64>().ok())
					.unwrap_or(100_000);
				set2(&mut retry_opts, "probesize", &probesize2.to_string());
				set2(&mut retry_opts, "fpsprobesize", "0");
				let r =
					ff::avformat_open_input(&mut fmt, sdp.as_ptr(), ptr::null_mut(), &mut retry_opts);
				ff::av_dict_free(&mut retry_opts);
				if r >= 0 {
					ok = true;
					break;
				}
				if attempt > 0 {
					eprintln!(
						"pulsar-render: avformat_open_input failed (attempt {attempt}), retrying…"
					);
				}
			}
			// The original opts dict was already consumed/freed via set() above; free it
			// now in case we break out early (STOP/REOPEN) before reaching avformat_open_input.
			ff::av_dict_free(&mut opts);
			ok
		};
		if !opened {
			eprintln!("pulsar-render: avformat_open_input failed after retries");
			return None;
		}
		ff::avformat_find_stream_info(fmt, ptr::null_mut());
		let vs = ff::av_find_best_stream(fmt, ff::AVMediaType::AVMEDIA_TYPE_VIDEO, -1, -1, ptr::null_mut(), 0);
		if vs < 0 {
			eprintln!("pulsar-render: no video stream");
			ff::avformat_close_input(&mut fmt);
			return None;
		}
		Some(Source::Demux { fmt, vs })
	}
}

#[cfg(feature = "libav")]
/// One decode pass over `sdp` — runs until stop, reopen, EOF or a fatal error. (The body of
/// the old inline decode thread; extracted so a live reopen can run it again on a new SDP.)
unsafe fn decode_once(sdp: &CString) {
	{
		let Some(mut src) = open_source(sdp) else { return };
		// Every exit from here on funnels through the cleanup tail below the labeled block
		// (this renderer stays resident after session end — the `hide` idle path — so an
		// early-return leak of the source/codec contexts would persist).
		let mut dc: *mut ff::AVCodecContext = ptr::null_mut();
		'decode: {
			// Moonlight-style tiered selection (decode.rs): candidates per codec, each
			// VALIDATED by really decoding a canned keyframe — zero-copy SoC decoders
			// (DRM_PRIME by capability, e.g. rkmpp on RK3588) → generic hwaccels
			// (VAAPI/CUDA/Vulkan, zero-copy map or readback) → software. The SDP (written
			// by spawn.rs::write_sdp from the negotiated codec) sets codec_id.
			let par = src.par();
			let codec_id = (*par).codec_id;
			// Decoders already tried on THIS stream (by name) — the zero-output fallback
			// below re-runs the tier walk with them excluded.
			let mut skip: Vec<String> = Vec::new();
			// 4:4:4 wanted: validate the software 4:4:4 decoder now (cached per process), while
			// no stream packet waits, so a 4:4:4 keyframe below only opens it.
			if std::env::var_os("PULSAR_YUV444").is_some() {
				let _ = crate::decode::yuv444_decoder(codec_id);
			}
			// The hardware decoder a 4:4:4 stream replaced with software (see the keyframe check).
			let mut hw_before_444: Option<crate::decode::Selected> = None;
			let mut sel = match crate::decode::select_skipping(codec_id, &skip) {
				Some(s) => s.sel,
				None => {
					report_no_decoder(stream_codec(codec_id));
					break 'decode;
				}
			};
			dc = open_decoder(par, codec_id, &sel);
			if dc.is_null() {
				break 'decode;
			}
			announce_decoder(&sel, stream_codec(codec_id));
			// Tier-1 zero-copy, only when the decoder sits on the DISPLAY GPU (decode.rs):
			// VAAPI frames are av_hwframe_map'ped to DRM_PRIME (the presenter imports
			// Mesa's multi-layer R8 + GR88 descriptor as two EGLImages), CUDA frames go to
			// the presenter as-is for CUDA↔GL interop. A decoder on another GPU — or a
			// failed map/import (`ZC_FAILED_GEN`, set by the presenter) — reads back instead
			// (av_hwframe_transfer_data → NV12 upload), permanently for this decoder.
			let mut gen = DEC_GEN.fetch_add(1, Ordering::Relaxed) + 1;
			let mut force_readback = !sel.zero_copy;
			let mut map_failed = false;
			let mut readback_warned = false;
			let pkt = ff::av_packet_alloc();
			let frame = ff::av_frame_alloc();
			let mut last_pub_pace = std::time::Instant::now();
			// Wait for the first KEYFRAME before feeding the decoder. A fresh pass (initial start
			// OR a reopen after a monitor/codec switch) joins the stream at an arbitrary point;
			// decoding P-frames with no reference yet makes rkmpp emit GREEN/mosaic frames until
			// the next IDR (GOP≈2 s). Dropping pre-keyframe packets makes the presenter HOLD the
			// last good frame across the switch instead of flashing green.
			let mut seen_key = false;
			// Zero-output fallback bookkeeping for the CURRENT decoder instance: video AUs
			// fed since it was opened vs frames it produced.
			let mut au_since_open: u32 = 0;
			let mut frames_since_open: u64 = 0;
			let mut fallback_exhausted = false;
			// Decoder-output gap diagnostics: when the decoder last gave a picture, and the AUs
			// fed to it since. Field log 2026-11-09 (Orange Pi, intra refresh, lossy link) had a
			// ~3 s stretch with AUs flowing but not one frame out (no loss hold counted any)
			// until a keyframe — the decoder swallowing pictures predicted from a lost one would
			// look exactly like that. One stderr line per such gap tells it from a network gap.
			let mut last_out_ms: u64 = 0;
			let mut fed_since_out: u32 = 0;
			// …and the safety net for such a gap, as on Windows / macOS (`recovery::DecodeStall`):
			// a keyframe is asked for (`vidsink-needidr`, Rust RTP path) once the decoder took
			// `STALL_AUS` access units over `STALL_MS` without a picture. On an RFI or intra-
			// refresh stream no IDR comes by itself; libavcodec's software / VA-API / CUDA
			// decoders conceal a missing reference, a hardware one (rkmpp) may not.
			let mut dec_stall = crate::stream::recovery::DecodeStall::default();
			// The env pin wins over the app-derived reorder wait for the whole session.
			let maxdelay_pinned = std::env::var_os("PULSAR_MAXDELAY").is_some();
			while !STOP.load(Ordering::Relaxed) && !REOPEN.load(Ordering::Relaxed) {
				// GL context loss on the presenter side: reopen a hardware decoder on a fresh
				// device context (its old one may have died with the GPU) and re-sync on the next
				// keyframe (the renderer asked the host for one). When it no longer opens, the
				// zero-output fallback below walks on to the next candidate.
				if DECODER_RESET.swap(false, Ordering::Relaxed) && sel.hwdev.is_some() {
					eprintln!("pulsar-render: reopening decoder {} after GL context loss", sel.name);
					ff::avcodec_free_context(&mut dc);
					dc = open_decoder(par, codec_id, &sel);
					if dc.is_null() {
						eprintln!("pulsar-render: decoder {} did not reopen", sel.name);
						skip.push(sel.key());
						let mut reopened = false;
						while let Some(p) = crate::decode::select_skipping(codec_id, &skip) {
							dc = open_decoder(par, codec_id, &p.sel);
							if dc.is_null() {
								skip.push(p.sel.key());
								continue;
							}
							sel = p.sel;
							announce_decoder(&sel, stream_codec(codec_id));
							force_readback = !sel.zero_copy;
							reopened = true;
							break;
						}
						if !reopened {
							eprintln!("pulsar-render: every decoder candidate failed after GL context loss");
							break 'decode;
						}
					}
					gen = DEC_GEN.fetch_add(1, Ordering::Relaxed) + 1;
					map_failed = false;
					seen_key = false;
					au_since_open = 0;
					frames_since_open = 0;
					fallback_exhausted = false;
				}
				let r = src.read(pkt, maxdelay_pinned);
				// A switch that never produced its first keyframe within SWITCH_TIMEOUT_MS:
				// intr_cb has aborted the (otherwise indefinite) demux read, or the RTP feed
				// stayed silent. Stop spinning, clear the "switching…" veil and requeue THIS sdp
				// so start_decode's loop reopens it from scratch instead of letting the decode
				// thread die — a silent host that later resumes is then picked up on the retry.
				// (When the host is gone for good this just retries every ~SWITCH_TIMEOUT_MS,
				// which is recoverable, not a hard hang.)
				if matches!(r, Read::Again | Read::Eof) && !seen_key && switch_timed_out() {
					SWITCHING.store(false, Ordering::Relaxed);
					SWITCH_DEADLINE_MS.store(0, Ordering::Relaxed);
					if let Ok(s) = sdp.to_str() {
						*REOPEN_SDP.lock().unwrap() = Some(s.to_string());
					}
					break;
				}
				let is_video = match r {
					Read::Eof => break,
					Read::Again => continue,
					Read::Video => true,
					Read::Other => false,
				};
				// Gate on the first keyframe (video stream only) — kills the pre-IDR green smear.
				if is_video && !seen_key {
					if (*pkt).flags & ff::AV_PKT_FLAG_KEY != 0 {
						seen_key = true;
						SWITCHING.store(false, Ordering::Relaxed); // new stream live
						SWITCH_DEADLINE_MS.store(0, Ordering::Relaxed); // switch completed
					} else {
						ff::av_packet_unref(pkt);
						continue;
					}
				}
				// Chroma of every keyframe (its SPS rides in-band): a 4:4:4 stream only the software
				// decoder shows (`decode::yuv444_decoder`, validated once per process) — switch to it
				// before the picture instead of letting a hardware decoder produce frames nothing
				// can present until the zero-output fallback gives up on it. When the host's
				// encoder later rebuilds in 4:2:0 (its 4:4:4 downgrade), go back to the hardware
				// decoder this replaced. A keyframe without an SPS (`None`) changes nothing.
				if is_video && (*pkt).flags & ff::AV_PKT_FLAG_KEY != 0 {
					let chroma = keyframe_chroma(codec_id, pkt);
					let next = if chroma == Some(3) && sel.tier != crate::decode::Tier::Software {
						crate::decode::yuv444_decoder(codec_id).map(|s| (s, Some(sel.clone()), "4:4:4 stream — decoding in software"))
					} else if chroma.is_some_and(|c| c != 3) && hw_before_444.is_some() {
						hw_before_444.clone().map(|s| (s, None, "4:2:0 stream again — back to the hardware decoder"))
					} else {
						None
					};
					if let Some((nsel, before, why)) = next {
						let ndc = open_decoder(par, codec_id, &nsel);
						if !ndc.is_null() {
							eprintln!("pulsar-render: {why} ({})", nsel.name);
							ff::avcodec_free_context(&mut dc);
							dc = ndc;
							sel = nsel;
							hw_before_444 = before;
							announce_decoder(&sel, stream_codec(codec_id));
							force_readback = !sel.zero_copy;
							gen = DEC_GEN.fetch_add(1, Ordering::Relaxed) + 1;
							map_failed = false;
							au_since_open = 0;
							frames_since_open = 0;
						} else {
							// The way back failed: stay on the decoder that works.
							hw_before_444 = None;
						}
					}
				}
				// Time the decode work for this packet (send + frame drain), EMA'd per frame into the
				// overlay's "Decode ms" tile. rkmpp is async HW: timing avcodec_receive_frame alone
				// reads ~0 (the frame is already decoded), so span the whole send→drain instead.
				let dec_t0 = if is_video {
					// Tally received video bytes for the HUD bitrate (presenter reads this 1×/s).
					VBYTES.fetch_add((*pkt).size.max(0) as u64, Ordering::Relaxed);
					// A keyframe ends a loss hold early: everything decoded from here is clean.
					if (*pkt).flags & ff::AV_PKT_FLAG_KEY != 0 {
						let ended = LOSS_HOLD.lock().unwrap().on_keyframe(mono_ms());
						if let Some(e) = ended {
							report_hold_end(e);
						}
					}
					let t0 = std::time::Instant::now();
					au_since_open = au_since_open.saturating_add(1);
					fed_since_out = fed_since_out.saturating_add(1);
					Some(t0)
				} else {
					None
				};
				// A decoder whose input is full (EAGAIN, e.g. rkmpp's queue under a burst) gets
				// its frames drained below, then the packet again: dropping it would cut the
				// reference chain.
				let mut unsent = dec_t0.is_some();
				let mut send_tries = 0u32;
				let mut got_frames: u64 = 0;
				'drain: loop {
					if unsent {
						unsent = ff::avcodec_send_packet(dc, pkt) == ff::AVERROR(libc::EAGAIN);
					}
					while ff::avcodec_receive_frame(dc, frame) == 0 {
						got_frames += 1;
						if frames_since_open == 0 {
							clear_no_decoder();
						}
						frames_since_open += 1;
						{
							let now = mono_ms();
							// Fed a few AUs (not just one slow frame) and nothing came out for 0.5 s.
							if last_out_ms > 0 && fed_since_out > 4 && now.saturating_sub(last_out_ms) >= 500 {
								eprintln!(
									"pulsar-render: decoder gave no picture for {} ms while fed {fed_since_out} AU(s)",
									now - last_out_ms
								);
							}
							last_out_ms = now;
							fed_since_out = 0;
						}
						// Route by output class: DRM_PRIME → zero-copy present; tier-1 hwaccel
						// frames → map to DRM_PRIME (zero-copy) or read back to NV12; software
						// planar/NV12 → GL upload. Anything else is undisplayable → skip.
						let f = (*frame).format;
						let nf: *mut ff::AVFrame;
						let ten = ten_bit_to_8(frame);
						if !ten.is_null() {
							// 10-bit software decode (HDR10 stream): shifted to 8 bits, PQ kept.
							ff::av_frame_unref(frame);
							nf = ten;
						} else if f == ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int || is_displayable_sw(f)
						{
							nf = ff::av_frame_alloc();
							ff::av_frame_move_ref(nf, frame);
						} else if sel.tier == crate::decode::Tier::HwAccel
							&& f == sel.hw_fmt as c_int
							&& f == ff::AVPixelFormat::AV_PIX_FMT_CUDA as c_int
							&& !force_readback
							&& ZC_FAILED_GEN.load(Ordering::Relaxed) != gen
							// Interop copies 8-bit NV12 only; a 10-bit (P010) stream reads back.
							&& cuda_frame_ctx(frame)
								.is_some_and(|c| c.sw_format == ff::AVPixelFormat::AV_PIX_FMT_NV12)
						{
							// CUDA on an NVIDIA display: hand the device frame to the presenter, which
							// copies it GPU-side into the GL textures (CUDA↔GL interop).
							nf = ff::av_frame_alloc();
							ff::av_frame_move_ref(nf, frame);
						} else if sel.tier == crate::decode::Tier::HwAccel && f == sel.hw_fmt as c_int {
							// Zero-copy first: a VAAPI/DRM frame usually maps straight to a
							// DRM_PRIME dmabuf the EGL path imports with no copy. (CUDA has no DRM
							// mapping — it is either the interop branch above or a readback.)
							let mut mapped: *mut ff::AVFrame = ptr::null_mut();
							if !map_failed
								&& !force_readback
								&& ZC_FAILED_GEN.load(Ordering::Relaxed) != gen
								&& f != ff::AVPixelFormat::AV_PIX_FMT_CUDA as c_int
							{
								let mf = ff::av_frame_alloc();
								(*mf).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int;
								if ff::av_hwframe_map(mf, frame, ff::AV_HWFRAME_MAP_READ as c_int) == 0
								{
									mapped = mf;
								} else {
									let mut mf = mf;
									ff::av_frame_free(&mut mf);
									map_failed = true;
									eprintln!(
	                                "pulsar-render: hwframe map to DRM_PRIME unavailable — using readback"
	                            );
								}
							}
							if mapped.is_null() {
								// Readback (the GenericHwAccel analog): GPU→CPU transfer, NV12 upload.
								// NV12 is REQUESTED explicitly: a 10-bit stream (host HDR → P010)
								// would otherwise read back in a format the presenter routes to its
								// 3-plane branch, dereferencing P010's NULL data[2] → segfault. If
								// the hwaccel refuses NV12, retry letting libav pick — and only
								// queue the frame when the result is really displayable.
								let mut sw = ff::av_frame_alloc();
								(*sw).format = ff::AVPixelFormat::AV_PIX_FMT_NV12 as c_int;
								let mut ok = ff::av_hwframe_transfer_data(sw, frame, 0) >= 0;
								if !ok {
									ff::av_frame_unref(sw); // resets format to NONE → libav picks
									ok = ff::av_hwframe_transfer_data(sw, frame, 0) >= 0;
								}
								// av_hwframe_transfer_data copies pixels only (FFmpeg's own
								// ffmpeg_hw.c follows it with av_frame_copy_props): without this the
								// readback loses color_trc / primaries / range, and an HDR10 (PQ)
								// picture would be drawn with the BT.709 SDR program (washed out).
								if ok {
									ff::av_frame_copy_props(sw, frame);
								}
								// A P010 readback (the hwaccel refused NV12): shift it down here.
								if ok && !is_displayable_sw((*sw).format) {
									let ten = ten_bit_to_8(sw);
									if !ten.is_null() {
										let mut old = sw;
										ff::av_frame_free(&mut old);
										sw = ten;
									}
								}
								if !ok || !is_displayable_sw((*sw).format) {
									if ok && !readback_warned {
										readback_warned = true;
										eprintln!(
	                                    "pulsar-render: readback format {} not displayable — skipping frames",
	                                    (*sw).format
	                                );
									}
									let mut sw = sw;
									ff::av_frame_free(&mut sw);
									ff::av_frame_unref(frame);
									continue;
								}
								mapped = sw;
							}
							// Neither av_hwframe_map nor av_hwframe_transfer_data copies the frame
							// properties (ffmpeg's hwmap / hwdownload filters call
							// av_frame_copy_props themselves): without it the presented frame says
							// colorspace / range UNSPECIFIED and `frame_colour` falls back to BT.709
							// limited whatever the stream's VUI says. (Idempotent: feat/hdr copies
							// them on the readback too.)
							ff::av_frame_copy_props(mapped, frame);
							ff::av_frame_unref(frame);
							nf = mapped;
						} else {
							ff::av_frame_unref(frame);
							continue;
						}
						// Loss hold (Phase 0.5): the app wrote a NACK repair off — this frame (and the
						// next ones, until a keyframe or the deadline) decoded against a missing
						// reference. Keep the decoder fed (state stays continuous) but don't present.
						{
							let (show, ended) = LOSS_HOLD.lock().unwrap().on_frame(mono_ms());
							if let Some(e) = ended {
								report_hold_end(e);
							}
							if !show {
								let mut nf = nf;
								ff::av_frame_free(&mut nf);
								continue;
							}
						}
						{
							let mut q = MBX.lock().unwrap();
							// Tag with the decoder generation (see ZC_FAILED_GEN).
							(*nf).opaque = gen as usize as *mut c_void;
							q.push_back(FramePtr(nf));
							// Bound the queue: if the consumer falls behind, drop the OLDEST frame so
							// latency stays capped (pacing ON) and newest-wins still works (pacing OFF).
							while q.len() > QCAP.load(Ordering::Relaxed) {
								if let Some(old) = q.pop_front() {
									let mut o = old.0;
									ff::av_frame_free(&mut o);
								}
							}
						}
						notify_frame();
						// Update the source-rate estimate (EMA) so the pacer presents at the host's
						// frame rate, not the display refresh rate.
						{
							let pubt = std::time::Instant::now();
							let dt = pubt.duration_since(last_pub_pace).as_micros() as u64;
							if (1_000..1_000_000).contains(&dt) {
								let prev = SRC_US.load(Ordering::Relaxed);
								SRC_US.store((prev * 7 + dt) / 8, Ordering::Relaxed);
							}
							last_pub_pace = pubt;
						}
					}
					send_tries += 1;
					if !unsent || send_tries > 20 {
						break 'drain;
					}
					std::thread::sleep(std::time::Duration::from_millis(1));
				}
				ff::av_packet_unref(pkt);
				// ZERO-OUTPUT FALLBACK: ~2 s of video AUs in (120 at 60 fps), not one frame
				// out = this decoder validated on the canned keyframe but cannot decode THIS
				// stream (a profile/level the hwaccel rejects, a driver that wedges). Walk the
				// tier chain again with it excluded and re-sync on the next keyframe. Without
				// this the session stayed black forever while the bitrate tile said video
				// was flowing — the Linux twin of the Windows renderer's sync-MFT rebuild.
				if au_since_open >= 120 && frames_since_open == 0 && !fallback_exhausted {
					skip.push(sel.key());
					eprintln!(
						"pulsar-render: decoder {} consumed {au_since_open} AUs with zero output — trying the next candidate",
						sel.name
					);
					let mut reopened = false;
					while !reopened {
						match crate::decode::select_skipping(codec_id, &skip) {
							Some(p) => {
								ff::avcodec_free_context(&mut dc);
								dc = open_decoder(par, codec_id, &p.sel);
								if dc.is_null() {
									skip.push(p.sel.key());
									continue;
								}
								sel = p.sel;
								announce_decoder(&sel, stream_codec(codec_id));
								force_readback = !sel.zero_copy;
								gen = DEC_GEN.fetch_add(1, Ordering::Relaxed) + 1;
								map_failed = false;
								seen_key = false;
								au_since_open = 0;
								frames_since_open = 0;
								reopened = true;
							}
							None => break,
						}
					}
					if !reopened {
						eprintln!("pulsar-render: every decoder candidate failed on this stream");
						report_no_decoder(stream_codec(codec_id));
						fallback_exhausted = true;
						if dc.is_null() {
							break 'decode;
						}
					}
				}
				if let Some(t0) = dec_t0 {
					if dec_stall.on_decode(mono_ms(), got_frames > 0) {
						eprintln!("pulsar-render: decoder stalled (access units in, no picture out) — asking for a keyframe");
						crate::stream::rtp::NEED_IDR.store(true, Ordering::Relaxed);
					}
					if got_frames > 0 {
						let us = t0.elapsed().as_micros() as u64 / got_frames;
						let prev = DEC_US.load(Ordering::Relaxed);
						DEC_US.store(
							if prev == 0 { us } else { (prev * 7 + us) / 8 },
							Ordering::Relaxed,
						);
					}
				}
			}
			let mut pkt = pkt;
			let mut frame = frame;
			ff::av_packet_free(&mut pkt);
			ff::av_frame_free(&mut frame);
		}
		// Cleanup tail for EVERY exit: the codec context (frees hw_device_ctx with it; a
		// no-op on a still-null pointer) and the source (demuxer, or RTP thread + params).
		ff::avcodec_free_context(&mut dc);
		src.close();
	}
}

#[cfg(feature = "libav")]
/// `chroma_format_idc` of the SPS the keyframe in `pkt` carries (H.264 / HEVC Annex-B; 3 =
/// 4:4:4). `None`: no in-band SPS (e.g. `PULSAR_LINUX_DEMUX=ffmpeg` keeps it in the SDP), AV1.
unsafe fn keyframe_chroma(codec_id: ff::AVCodecID, pkt: *const ff::AVPacket) -> Option<u32> {
	let codec = match codec_id {
		ff::AVCodecID::AV_CODEC_ID_H264 => crate::stream::Codec::H264,
		ff::AVCodecID::AV_CODEC_ID_HEVC => crate::stream::Codec::H265,
		_ => return None,
	};
	if (*pkt).data.is_null() || (*pkt).size <= 0 {
		return None;
	}
	let data = std::slice::from_raw_parts((*pkt).data, (*pkt).size as usize);
	crate::stream::chroma::au_chroma_format(codec, data)
}

#[cfg(feature = "libav")]
/// Allocate + open a codec context for `sel` on the stream parameters `par` (the decoder the
/// tier walk picked). Null on failure (the failure is already logged). Shared by the initial
/// open and the runtime zero-output fallback so both configure the context identically.
unsafe fn open_decoder(
	par: *const ff::AVCodecParameters,
	codec_id: ff::AVCodecID,
	sel: &crate::decode::Selected,
) -> *mut ff::AVCodecContext {
	let dec = crate::decode::find_decoder(sel, codec_id);
	if dec.is_null() {
		eprintln!("pulsar-render: selected decoder {} disappeared", sel.name);
		return ptr::null_mut();
	}
	let mut dc = ff::avcodec_alloc_context3(dec);
	ff::avcodec_parameters_to_context(dc, par);
	// Decoder low-delay: emit frames without reorder buffering when the SPS lacks
	// bitstream_restriction. This is a codec-context flag — an AVFormatContext has
	// no "flags" AVOption, so it can't ride the demuxer dict.
	(*dc).flags |= ff::AV_CODEC_FLAG_LOW_DELAY as c_int;
	crate::decode::set_wanted_hw_fmt(if sel.tier == crate::decode::Tier::HwAccel {
		sel.hw_fmt
	} else {
		ff::AVPixelFormat::AV_PIX_FMT_NONE
	});
	(*dc).get_format = Some(crate::decode::get_format);
	(*dc).extra_hw_frames = 8;
	if let Some(dev) = sel.hwdev {
		let hwctx = crate::decode::create_hwdevice(dev, sel.node.as_deref());
		if hwctx.is_null() {
			eprintln!("pulsar-render: hw device ctx failed at stream open ({})", sel.name);
			ff::avcodec_free_context(&mut dc);
			return ptr::null_mut();
		}
		(*dc).hw_device_ctx = hwctx;
	}
	// Software decoders (desktop x86, AV1): slice threading only — frame threading would
	// add a frame of latency per extra thread. No-op for HW decoders.
	(*dc).thread_count = 0;
	(*dc).thread_type = ff::FF_THREAD_SLICE as c_int;
	if ff::avcodec_open2(dc, dec, ptr::null_mut()) < 0 {
		eprintln!("pulsar-render: avcodec_open2 failed ({})", sel.name);
		ff::avcodec_free_context(&mut dc);
		return ptr::null_mut();
	}
	dc
}

#[cfg(feature = "libav")]
/// Tell the app (stdout) and the HUD which decoder is REALLY in use — the UI shows it
/// read-only; there is no decoder picker, selection is always automatic.
fn announce_decoder(sel: &crate::decode::Selected, codec: crate::stream::Codec) {
	use std::io::Write;
	let hw = if sel.tier == crate::decode::Tier::Software {
		"sw"
	} else {
		"hw"
	};
	eprintln!(
		"pulsar-render: decoder={} tier={} node={} zero_copy={}",
		sel.name,
		sel.tier.as_str(),
		sel.node.as_deref().unwrap_or("-"),
		sel.zero_copy
	);
	println!("vidsink-dec {} {hw} {}", sel.name, sel.tier.as_str());
	let _ = std::io::stdout().flush();
	*DEC_LABEL.lock().unwrap() =
		format!("{} ({})", sel.name, if hw == "hw" { "HW" } else { "SW" });
	if hw == "sw" {
		report_cpu_decoding(codec);
	}
}

/// Async-signal-safe stop request: ONLY stores the STOP atomic (no lock, no libav free), so it
/// can be called from a SIGINT/SIGTERM handler. The decode loop checks STOP and exits; the actual
/// drain+free (`stop_decode`) must be done from the main thread after the render loop ends, where
/// MBX is not held — calling stop_decode() from the signal handler can deadlock on the MBX mutex
/// the main thread holds every frame in `Presenter::draw`.
pub fn signal_stop() {
	STOP.store(true, Ordering::Relaxed);
}

/// Free every decoded frame waiting for the presenter (the decode thread keeps going): used
/// while the GL context is lost, so nothing piles up and the first frame after the rebuild
/// is a fresh one.
pub fn drop_frames() {
	let mut q = MBX.lock().unwrap();
	while let Some(f) = q.pop_front() {
		let mut o = f.0;
		unsafe { ff::av_frame_free(&mut o) };
	}
}

pub fn stop_decode() {
	STOP.store(true, Ordering::Relaxed);
	// Drain + free any queued frames so none leak on teardown.
	let mut q = MBX.lock().unwrap();
	while let Some(f) = q.pop_front() {
		let mut o = f.0;
		unsafe { ff::av_frame_free(&mut o) };
	}
}

// --- GL video presenter (runs on the main/GL thread) ---
type EglCreateImage =
	unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void, *const i32) -> *mut c_void;
type EglDestroyImage = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
type GlEglImageTargetTexture2DOES = unsafe extern "C" fn(u32, *mut c_void);

// --- CUDA↔GL interop (NVIDIA display + CUDA decode) ---
// libcuda is dlopen'ed (never linked): machines without the NVIDIA driver must still run.
type CuResult = c_int;
#[repr(C)]
struct CudaMemcpy2D {
	src_x_in_bytes: usize,
	src_y: usize,
	src_memory_type: u32,
	src_host: *const c_void,
	src_device: u64,
	src_array: *mut c_void,
	src_pitch: usize,
	dst_x_in_bytes: usize,
	dst_y: usize,
	dst_memory_type: u32,
	dst_host: *mut c_void,
	dst_device: u64,
	dst_array: *mut c_void,
	dst_pitch: usize,
	width_in_bytes: usize,
	height: usize,
}
const CU_MEMORYTYPE_DEVICE: u32 = 2;
const CU_MEMORYTYPE_ARRAY: u32 = 3;
const CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD: u32 = 2;

/// The libcuda entry points the interop needs, plus the two registered GL textures
/// (the same texture formats the NV12 / P010 upload paths use).
struct CudaGl {
	push: unsafe extern "C" fn(*mut c_void) -> CuResult,
	pop: unsafe extern "C" fn(*mut *mut c_void) -> CuResult,
	register: unsafe extern "C" fn(*mut *mut c_void, u32, u32, u32) -> CuResult,
	unregister: unsafe extern "C" fn(*mut c_void) -> CuResult,
	map: unsafe extern "C" fn(u32, *mut *mut c_void, *mut c_void) -> CuResult,
	unmap: unsafe extern "C" fn(u32, *mut *mut c_void, *mut c_void) -> CuResult,
	array: unsafe extern "C" fn(*mut *mut c_void, *mut c_void, u32, u32) -> CuResult,
	copy: unsafe extern "C" fn(*const CudaMemcpy2D) -> CuResult,
	/// Registered resources for the current texture allocation (null = not registered).
	res: [*mut c_void; 2],
	/// The CUDA context `res` were registered under, a reference on the device that owns
	/// it (so a decoder switch can't free the context under live registrations), and the
	/// Y size the textures were allocated at.
	ctx: *mut c_void,
	dev: Option<CudaOwner>,
	dims: (i32, i32),
	/// The textures are the 10-bit pair (see `cuda_copy`).
	deep: bool,
}

impl CudaGl {
	unsafe fn load() -> Option<CudaGl> {
		let h = libc::dlopen(b"libcuda.so.1\0".as_ptr().cast(), libc::RTLD_NOW | libc::RTLD_LOCAL);
		if h.is_null() {
			return None;
		}
		let sym = |n: &[u8]| {
			let p = libc::dlsym(h, n.as_ptr().cast());
			(!p.is_null()).then_some(p)
		};
		Some(CudaGl {
			push: std::mem::transmute(sym(b"cuCtxPushCurrent_v2\0")?),
			pop: std::mem::transmute(sym(b"cuCtxPopCurrent_v2\0")?),
			register: std::mem::transmute(sym(b"cuGraphicsGLRegisterImage\0")?),
			unregister: std::mem::transmute(sym(b"cuGraphicsUnregisterResource\0")?),
			map: std::mem::transmute(sym(b"cuGraphicsMapResources\0")?),
			unmap: std::mem::transmute(sym(b"cuGraphicsUnmapResources\0")?),
			array: std::mem::transmute(sym(b"cuGraphicsSubResourceGetMappedArray\0")?),
			copy: std::mem::transmute(sym(b"cuMemcpy2D_v2\0")?),
			res: [ptr::null_mut(); 2],
			ctx: ptr::null_mut(),
			dev: None,
			dims: (0, 0),
			deep: false,
		})
	}

	/// Drop the current registrations under the context they were made in, then let that
	/// context go. Leaves no CUDA context pushed.
	unsafe fn release(&mut self) {
		if !self.ctx.is_null() && (self.push)(self.ctx) == 0 {
			for r in self.res {
				if !r.is_null() {
					(self.unregister)(r);
				}
			}
			let mut popped: *mut c_void = ptr::null_mut();
			(self.pop)(&mut popped);
		}
		self.res = [ptr::null_mut(); 2];
		self.ctx = ptr::null_mut();
		self.dev = None;
	}
}

/// A reference that keeps a decoder's CUDA context alive (libav: on the device buffer; GStreamer:
/// on the `GstCudaContext`, `gst_cuda.rs`).
#[cfg(not(feature = "libav"))]
type CudaOwner = std::sync::Arc<dyn std::any::Any + Send + Sync>;
#[cfg(feature = "libav")]
struct CudaOwner(*mut ff::AVBufferRef);
#[cfg(feature = "libav")]
impl Drop for CudaOwner {
	fn drop(&mut self) {
		unsafe { ff::av_buffer_unref(&mut self.0) };
	}
}

/// Where an AV_PIX_FMT_CUDA frame lives: its CUDA context (AVCUDADeviceContext's first
/// field), the device buffer that owns that context, and the frames' software layout.
#[cfg(feature = "libav")]
struct CudaFrameCtx {
	ctx: *mut c_void,
	device_ref: *mut ff::AVBufferRef,
	sw_format: ff::AVPixelFormat,
}

#[cfg(feature = "libav")]
impl CudaFrameCtx {
	unsafe fn own(&self) -> CudaOwner {
		CudaOwner(ff::av_buffer_ref(self.device_ref))
	}
}

/// None for a frame without a CUDA frames context.
#[cfg(feature = "libav")]
unsafe fn cuda_frame_ctx(f: *const ff::AVFrame) -> Option<CudaFrameCtx> {
	let fr = (*f).hw_frames_ctx;
	if fr.is_null() {
		return None;
	}
	let fctx = (*fr).data as *const ff::AVHWFramesContext;
	let dctx = (*fctx).device_ctx;
	if dctx.is_null() || (*dctx).hwctx.is_null() {
		return None;
	}
	Some(CudaFrameCtx {
		ctx: *((*dctx).hwctx as *const *mut c_void),
		device_ref: (*fctx).device_ref,
		sw_format: (*fctx).sw_format,
	})
}

#[cfg(not(feature = "libav"))]
impl ff::CudaPicture {
	fn own(&self) -> CudaOwner {
		self.owner.clone()
	}
}

#[cfg(not(feature = "libav"))]
unsafe fn cuda_frame_ctx(f: *const ff::AVFrame) -> Option<ff::CudaPicture> {
	(*f).cuda.clone()
}

/// How the current frame reaches GL — logged on change, so a session log shows whether
/// it really runs without a copy.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PresentPath {
	DmabufComposed,
	DmabufLayers,
	CudaInterop,
	Nv12Upload,
	YuvUpload,
	TenBitUpload,
}

pub struct Presenter {
	dpy: *mut c_void,
	create_image: EglCreateImage,
	destroy_image: EglDestroyImage,
	image_target: GlEglImageTargetTexture2DOES,
	prog: glow::Program,
	vbo: glow::Buffer,
	tex: glow::Texture,
	// Software present path (non-DRM_PRIME frames: desktop decoders, AV1 fallback):
	// planar YUV 4:2:0 uploaded as three LUMINANCE textures + a YUV→RGB shader.
	sw_prog: glow::Program,
	nv_prog: glow::Program,
	sw_tex: [glow::Texture; 3],
	sw_dims: (i32, i32, c_int), // allocated Y-plane size + pixel format; (0,0,-1) = unallocated
	vid_dims: (i32, i32), // last STREAM size reported on stdout (`vidsink-dims`); (0,0) = none yet
	sw_scratch: Vec<u8>,  // row-repack buffer when an AVFrame linesize is padded
	// Zero-copy multi-layer dmabuf (VAAPI NV12/P010: R8|R16 luma + GR88|GR1616 chroma
	// layers, each its own EGLImage on a TEXTURE_2D) → NV12 shader reading UV from .rg.
	rg_prog: glow::Program,
	/// HDR10 twins of `prog` / `sw_prog` / `nv_prog` / `rg_prog` (same order): a frame tagged
	/// SMPTE ST 2084 (a host's HDR stream) is BT.2020 PQ, so these decode it with the BT.2020
	/// matrix and tone-map it to SDR sRGB (`FRAG_TONEMAP`) instead of showing PQ code values as
	/// BT.709 gamma (washed out). See `pq_fragment` / docs/agents/client-video.md.
	pq_progs: [glow::Program; 4],
	/// 10-bit uploads (software HEVC Main10 / AV1 10-bit, a decoder's P010): `[planar, P010]`,
	/// each `[SDR, HDR10]`. See `deep_fragment`.
	deep_progs: [[glow::Program; 2]; 2],
	/// The `hdr_ref` uniform value the `pq_progs` hold now (hdr_ref.rs; re-set on a change).
	pq_ref: (f32, f32),
	colour_u: ColourUniforms,
	zc_tex: [glow::Texture; 2],
	// CUDA↔GL interop targets (LUMINANCE + LUMINANCE_ALPHA, the NV12 shader; for P010
	// LUMINANCE_ALPHA + RGBA, the 10-bit one).
	cuda_tex: [glow::Texture; 2],
	cuda: Option<CudaGl>,
	cuda_load_tried: bool,
	path: Option<PresentPath>,
	last: *mut ff::AVFrame, // most-recent frame, RE-PRESENTED every vsync (no flicker on empty)
	last_t: f64,
	frames: u64,
	last_frames: u64,
	last_fresh_t: f64, // time of last FRESH-frame take (present-side cadence probe)
	max_gap_ms: f64,   // worst gap between fresh presents in the current window
	// Moonlight-style adaptive pacer: a rolling window of recent MBX depth samples (one per
	// draw/vblank). The pacer trims the backlog toward 1 frame but tolerates up to PACE_CEIL
	// when the recent min depth shows the queue keeps draining (so it can absorb the next burst).
	depth_hist: [u16; 32],
	depth_idx: usize,
	/// Picture upscaling (`gl_fsr`), built on first use; `fsr_failed` = it can't run here.
	fsr: Option<crate::gl_fsr::GlFsr>,
	fsr_failed: bool,
}

const VERT: &str = "attribute vec2 pos;\nattribute vec2 uvin;\nvarying vec2 uv;\nvoid main(){ uv=uvin; gl_Position=vec4(pos,0.0,1.0); }\n";
const FRAG: &str = "#extension GL_OES_EGL_image_external : require\nprecision mediump float;\nvarying vec2 uv;\nuniform samplerExternalOES tex;\nvoid main(){ gl_FragColor=vec4(texture2D(tex,uv).rgb,1.0); }\n";
// YUV → RGB with the picture's own matrix and range (`colour.rs`: BT.709 limited unless the
// stream says otherwise): `yr` = (luma scale, luma offset, chroma scale, chroma offset) turns a
// sampled value into Y' 0..1 / C −0.5..0.5, `ym` = the matrix (R = Y + ym.x·Cr,
// G = Y − ym.y·Cb − ym.z·Cr, B = Y + ym.w·Cb). Set by `ColourUniforms::apply`. (The constants
// used to be fixed BT.709 with full-range chroma gains: limited-range chroma came out ~12 %
// desaturated, and a BT.601 / full-range stream was drawn wrong.)
const FRAG_YUV: &str = "precision mediump float;
varying vec2 uv;
uniform sampler2D ty;
uniform sampler2D tu;
uniform sampler2D tv;
uniform vec4 yr;
uniform vec4 ym;
void main(){
  float y = texture2D(ty, uv).r * yr.x + yr.y;
  float u = texture2D(tu, uv).r * yr.z + yr.w;
  float v = texture2D(tv, uv).r * yr.z + yr.w;
  gl_FragColor = vec4(y + ym.x*v, y - ym.y*u - ym.z*v, y + ym.w*u, 1.0);
}
";
// NV12 (2-plane, interleaved UV) → RGB. The UV plane uploads as
// LUMINANCE_ALPHA: U lands in .r (=L), V in .a.
// The same for a dmabuf chroma layer imported as GR88/GR1616: U in .r, V in .g.
const FRAG_NV12_RG: &str = "precision mediump float;
varying vec2 uv;
uniform sampler2D ty;
uniform sampler2D tuv;
uniform vec4 yr;
uniform vec4 ym;
void main(){
  float y = texture2D(ty, uv).r * yr.x + yr.y;
  float u = texture2D(tuv, uv).r * yr.z + yr.w;
  float v = texture2D(tuv, uv).g * yr.z + yr.w;
  gl_FragColor = vec4(y + ym.x*v, y - ym.y*u - ym.z*v, y + ym.w*u, 1.0);
}
";
const FRAG_NV12: &str = "precision mediump float;
varying vec2 uv;
uniform sampler2D ty;
uniform sampler2D tuv;
uniform vec4 yr;
uniform vec4 ym;
void main(){
  float y = texture2D(ty, uv).r * yr.x + yr.y;
  float u = texture2D(tuv, uv).r * yr.z + yr.w;
  float v = texture2D(tuv, uv).a * yr.z + yr.w;
  gl_FragColor = vec4(y + ym.x*v, y - ym.y*u - ym.z*v, y + ym.w*u, 1.0);
}
";

/// The colour description libav put on a decoded frame (from the stream's VUI / AV1 colour
/// config; rkmpp and VA-API frames carry it too). Unspecified = BT.709 limited. (A full-range
/// stream also sets `color_range` = JPEG when an old libavcodec picks a `yuvj*` format.)
pub(crate) unsafe fn frame_colour(f: *const ff::AVFrame) -> crate::colour::Colour {
	crate::colour::Colour::from_av((*f).colorspace as i32, (*f).color_range as i32, false)
}

/// The `yr` / `ym` uniforms of the YUV programs: locations looked up once per program, and
/// the colour last uploaded into each (program uniforms persist), so a draw touches the
/// driver only when a frame's colour description changes (it almost never does: the Pi /
/// Mali GL path draws every vsync).
#[derive(Default)]
struct ColourUniforms {
	progs: Vec<ColourProg>,
}

struct ColourProg {
	prog: glow::Program,
	yr: Option<glow::UniformLocation>,
	ym: Option<glow::UniformLocation>,
	last: Option<(crate::colour::Colour, u32, bool)>,
}

impl ColourUniforms {
	/// Point `prog` (the program in use) at the frame's matrix + range (`bits` per sample;
	/// `msb16` = 10-bit samples in the top bits of 16-bit texels, the P010 dmabuf layers).
	unsafe fn apply(&mut self, gl: &glow::Context, prog: glow::Program, c: crate::colour::Colour, bits: u32, msb16: bool) {
		use glow::HasContext;
		let i = match self.progs.iter().position(|p| p.prog == prog) {
			Some(i) => i,
			None => {
				self.progs.push(ColourProg {
					prog,
					yr: gl.get_uniform_location(prog, "yr"),
					ym: gl.get_uniform_location(prog, "ym"),
					last: None,
				});
				self.progs.len() - 1
			}
		};
		let p = &mut self.progs[i];
		if p.last == Some((c, bits, msb16)) {
			return;
		}
		p.last = Some((c, bits, msb16));
		let (r, m) = crate::colour::yuv_consts(c.matrix, bits, c.full_range, msb16);
		if let Some(loc) = &p.yr {
			gl.uniform_4_f32(Some(loc), r[0], r[1], r[2], r[3]);
		}
		if let Some(loc) = &p.ym {
			gl.uniform_4_f32(Some(loc), m[0], m[1], m[2], m[3]);
		}
	}
}

/// DRM fourccs of the YUV layouts a decoder exports as ONE composed dmabuf layer (rkmpp NV12 /
/// NV15 / NV16, a P010 or planar 4:2:0 export): those take the EGL colour hints.
fn is_yuv_fourcc(f: u32) -> bool {
	const fn cc(s: &[u8; 4]) -> u32 {
		(s[0] as u32) | (s[1] as u32) << 8 | (s[2] as u32) << 16 | (s[3] as u32) << 24
	}
	[cc(b"NV12"), cc(b"NV21"), cc(b"NV15"), cc(b"NV16"), cc(b"NV20"), cc(b"NV24"), cc(b"P010"), cc(b"YU12"), cc(b"YV12")]
		.contains(&f)
}

// HDR10 → SDR on the GL path (the Linux renderer outputs to an 8-bit SDR GL surface: X11 / EGL
// has no HDR output; a Wayland compositor with the colour-management protocol could take PQ
// directly — not wired, see client-video.md). Same maths as the Windows renderer's `ps_sdr`
// (win/hdr.rs): PQ → nits → BT.709 → identity up to 80 % of the host's SDR reference white,
// roll-off so the host monitor's peak lands on 1.0 → sRGB (hdr_ref.rs). highp where the GPU has it: PQ needs more than mediump.
const FRAG_PQ_HEAD: &str = "#ifdef GL_FRAGMENT_PRECISION_HIGH\nprecision highp float;\n#else\nprecision mediump float;\n#endif\nvarying vec2 uv;\n";
// `hdr_ref` = (SDR white, peak) in nits: the host's SDR content brightness and monitor peak
// (hdr_ref.rs; 203 / 1000 until the host sends them), set by `Presenter::sync_hdr_ref`.
const FRAG_TONEMAP: &str = "uniform vec2 hdr_ref;\n\
uniform vec4 yr;\n\
vec3 pq_eotf(vec3 e){ vec3 p = pow(clamp(e, 0.0, 1.0), vec3(1.0/78.84375)); return 10000.0*pow(max(p-0.8359375, 0.0)/(18.8515625-18.6875*p), vec3(1.0/0.1593017578125)); }\n\
vec3 tonemap(vec3 e){\n\
  vec3 n = pq_eotf(e);\n\
  vec3 l = vec3(dot(vec3(1.6604910,-0.5876411,-0.0728499), n), dot(vec3(-0.1245505,1.1328999,-0.0083494), n), dot(vec3(-0.0181508,-0.1005789,1.1187297), n));\n\
  l = max(l, 0.0) / hdr_ref.x;\n\
  float m = max(max(l.r, l.g), l.b);\n\
  float ks = 0.8;\n\
  if (m > ks) { float x = (m-ks)/(1.0-ks); float xw = max((hdr_ref.y/hdr_ref.x-ks)/(1.0-ks), 1.0); float mt = min(ks+(1.0-ks)*x*(1.0+x/(xw*xw))/(1.0+x), 1.0); l *= mt/m; }\n\
  l = clamp(l, 0.0, 1.0);\n\
  return mix(l*12.92, 1.055*pow(l, vec3(1.0/2.4))-0.055, step(vec3(0.0031308), l));\n\
}\n\
vec3 yuv2020(float ys, float us, float vs){\n\
  float y = ys*yr.x + yr.y;\n\
  float cb = us*yr.z + yr.w;\n\
  float cr = vs*yr.z + yr.w;\n\
  float r = y + 1.4746*cr;\n\
  float b = y + 1.8814*cb;\n\
  return vec3(r, (y - 0.2627*r - 0.0593*b)/0.6780, b);\n\
}\n";

/// The HDR10 twin of one of the four video fragment shaders (`kind`: 0 = external OES, 1 =
/// planar, 2 = NV12 LUMINANCE_ALPHA, 3 = dmabuf RG layers). Planar / NV12 / RG sample the
/// code values themselves (`yr`, set per frame like for the SDR programs: 8-bit and P010 texels
/// normalise to slightly different scales); the external sampler has already converted to RGB with the driver's
/// matrix, so only the transfer is fixed there (a small hue error on saturated colours).
fn pq_fragment(kind: usize) -> String {
	let body = match kind {
		0 => "uniform samplerExternalOES tex;\nvoid main(){ gl_FragColor = vec4(tonemap(texture2D(tex, uv).rgb), 1.0); }\n",
		1 => "uniform sampler2D ty;\nuniform sampler2D tu;\nuniform sampler2D tv;\nvoid main(){ gl_FragColor = vec4(tonemap(yuv2020(texture2D(ty, uv).r, texture2D(tu, uv).r, texture2D(tv, uv).r)), 1.0); }\n",
		2 => "uniform sampler2D ty;\nuniform sampler2D tuv;\nvoid main(){ vec4 c = texture2D(tuv, uv); gl_FragColor = vec4(tonemap(yuv2020(texture2D(ty, uv).r, c.r, c.a)), 1.0); }\n",
		_ => "uniform sampler2D ty;\nuniform sampler2D tuv;\nvoid main(){ vec4 c = texture2D(tuv, uv); gl_FragColor = vec4(tonemap(yuv2020(texture2D(ty, uv).r, c.r, c.g)), 1.0); }\n",
	};
	let ext = if kind == 0 { "#extension GL_OES_EGL_image_external : require\n" } else { "" };
	format!("{ext}{FRAG_PQ_HEAD}{FRAG_TONEMAP}{body}")
}

/// A 10-bit picture uploaded as it is: every 16-bit little-endian sample sits in two 8-bit
/// channels (low byte, high byte), which any GLES 2 context takes — 16-bit normalised textures
/// need an extension the older drivers lack. The two channels are filtered with the same weights,
/// so recombining them after the filter gives the interpolated sample. `planar` = I420 with the
/// samples in the low 10 bits (three LUMINANCE_ALPHA planes), else P010 with them in the high ones
/// (LUMINANCE_ALPHA luma, RGBA chroma pairs). `pq` = tone-map HDR10 to SDR.
fn deep_fragment(planar: bool, pq: bool) -> String {
	// lo · 255 + hi · 255 · 256 = the 16-bit value, over what `colour::yuv_consts` normalises by.
	let max = if planar { 1023.0 } else { 65535.0 };
	let (lo, hi) = (255.0 / max, 65280.0 / max);
	let (samplers, sample) = if planar {
		(
			"uniform sampler2D ty;\nuniform sampler2D tu;\nuniform sampler2D tv;\n",
			"vec3 p = vec3(s16(texture2D(ty, uv).ra), s16(texture2D(tu, uv).ra), s16(texture2D(tv, uv).ra));",
		)
	} else {
		(
			"uniform sampler2D ty;\nuniform sampler2D tuv;\n",
			"vec4 c = texture2D(tuv, uv); vec3 p = vec3(s16(texture2D(ty, uv).ra), s16(c.rg), s16(c.ba));",
		)
	};
	let (decl, out) = if pq {
		(FRAG_TONEMAP, "gl_FragColor = vec4(tonemap(yuv2020(p.x, p.y, p.z)), 1.0);")
	} else {
		(
			"uniform vec4 yr;\nuniform vec4 ym;\n",
			"float y = p.x*yr.x + yr.y; float u = p.y*yr.z + yr.w; float v = p.z*yr.z + yr.w;\n  \
			gl_FragColor = vec4(y + ym.x*v, y - ym.y*u - ym.z*v, y + ym.w*u, 1.0);",
		)
	};
	format!(
		"{FRAG_PQ_HEAD}{samplers}{decl}float s16(vec2 b){{ return dot(b, vec2({lo:.10}, {hi:.10})); }}\nvoid main(){{\n  {sample}\n  {out}\n}}\n"
	)
}

/// Is this decoded frame HDR10 (SMPTE ST 2084 transfer from the bitstream's colour
/// description; libav carries it through readback / DRM mapping / our 10→8-bit shift)?
pub(crate) unsafe fn frame_is_pq(f: *const ff::AVFrame) -> bool {
	(*f).color_trc == ff::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084
}

impl Presenter {
	/// Push the HDR10 tone-map reference (host SDR white, peak — hdr_ref.rs) into the four
	/// tone-mapping programs when it changed. Called before a PQ frame's program is bound.
	unsafe fn sync_hdr_ref(&mut self, gl: &glow::Context) {
		use glow::HasContext;
		let r = crate::hdr_ref::get();
		if r == self.pq_ref {
			return;
		}
		self.pq_ref = r;
		for p in self.pq_progs.into_iter().chain(self.deep_progs.map(|d| d[1])) {
			gl.use_program(Some(p));
			if let Some(loc) = gl.get_uniform_location(p, "hdr_ref") {
				gl.uniform_2_f32(Some(&loc), r.0, r.1);
			}
		}
	}

	/// `get_proc` resolves EGL/GL functions (egl.get_proc_address). `dpy` = raw EGLDisplay.
	pub unsafe fn new(
		gl: &glow::Context,
		dpy: *mut c_void,
		get_proc: &dyn Fn(&str) -> *const c_void,
	) -> Self {
		use glow::HasContext;
		let create_image: EglCreateImage = std::mem::transmute(get_proc("eglCreateImageKHR"));
		let destroy_image: EglDestroyImage = std::mem::transmute(get_proc("eglDestroyImageKHR"));
		let image_target: GlEglImageTargetTexture2DOES =
			std::mem::transmute(get_proc("glEGLImageTargetTexture2DOES"));

		let build = |vert: &str, frag: &str| -> glow::Program {
			let prog = gl.create_program().unwrap();
			for (ty, src) in [(glow::VERTEX_SHADER, vert), (glow::FRAGMENT_SHADER, frag)] {
				let s = gl.create_shader(ty).unwrap();
				gl.shader_source(s, src);
				gl.compile_shader(s);
				if !gl.get_shader_compile_status(s) {
					eprintln!("pulsar-render: video shader: {}", gl.get_shader_info_log(s));
				}
				gl.attach_shader(prog, s);
			}
			gl.bind_attrib_location(prog, 0, "pos");
			gl.bind_attrib_location(prog, 1, "uvin");
			gl.link_program(prog);
			prog
		};
		let prog = build(VERT, FRAG);
		let sw_prog = build(VERT, FRAG_YUV);
		let nv_prog = build(VERT, FRAG_NV12);
		let rg_prog = build(VERT, FRAG_NV12_RG);
		let pq_progs = [0, 1, 2, 3].map(|k| build(VERT, &pq_fragment(k)));
		let deep_progs = [true, false].map(|planar| [false, true].map(|pq| build(VERT, &deep_fragment(planar, pq))));
		// Bind the samplers to fixed texture units once — program state persists.
		for sp in [sw_prog, pq_progs[1], deep_progs[0][0], deep_progs[0][1]] {
			gl.use_program(Some(sp));
			for (i, name) in ["ty", "tu", "tv"].iter().enumerate() {
				if let Some(loc) = gl.get_uniform_location(sp, name) {
					gl.uniform_1_i32(Some(&loc), i as i32);
				}
			}
		}
		let mut colour_u = ColourUniforms::default();
		// `apply` writes into the program in use and remembers the value: with another one bound
		// here `sw_prog` kept all-zero constants for the default colour, a black picture.
		gl.use_program(Some(sw_prog));
		colour_u.apply(gl, sw_prog, crate::colour::Colour::default(), 8, false);
		for p in [nv_prog, rg_prog, pq_progs[2], pq_progs[3], deep_progs[1][0], deep_progs[1][1]] {
			gl.use_program(Some(p));
			for (i, name) in ["ty", "tuv"].iter().enumerate() {
				if let Some(loc) = gl.get_uniform_location(p, name) {
					gl.uniform_1_i32(Some(&loc), i as i32);
				}
			}
			colour_u.apply(gl, p, crate::colour::Colour::default(), 8, false);
		}
		gl.use_program(None);

		let vbo = gl.create_buffer().unwrap();
		let tex = gl.create_texture().unwrap();
		gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(tex));
		gl.tex_parameter_i32(
			GL_TEXTURE_EXTERNAL_OES,
			glow::TEXTURE_MIN_FILTER,
			glow::LINEAR as i32,
		);
		gl.tex_parameter_i32(
			GL_TEXTURE_EXTERNAL_OES,
			glow::TEXTURE_MAG_FILTER,
			glow::LINEAR as i32,
		);
		gl.tex_parameter_i32(
			GL_TEXTURE_EXTERNAL_OES,
			glow::TEXTURE_WRAP_S,
			glow::CLAMP_TO_EDGE as i32,
		);
		gl.tex_parameter_i32(
			GL_TEXTURE_EXTERNAL_OES,
			glow::TEXTURE_WRAP_T,
			glow::CLAMP_TO_EDGE as i32,
		);
		let tex2d = || {
			let t = gl.create_texture().unwrap();
			gl.bind_texture(glow::TEXTURE_2D, Some(t));
			gl.tex_parameter_i32(
				glow::TEXTURE_2D,
				glow::TEXTURE_MIN_FILTER,
				glow::LINEAR as i32,
			);
			gl.tex_parameter_i32(
				glow::TEXTURE_2D,
				glow::TEXTURE_MAG_FILTER,
				glow::LINEAR as i32,
			);
			gl.tex_parameter_i32(
				glow::TEXTURE_2D,
				glow::TEXTURE_WRAP_S,
				glow::CLAMP_TO_EDGE as i32,
			);
			gl.tex_parameter_i32(
				glow::TEXTURE_2D,
				glow::TEXTURE_WRAP_T,
				glow::CLAMP_TO_EDGE as i32,
			);
			t
		};
		let sw_tex = [(); 3].map(|_| tex2d());
		let zc_tex = [(); 2].map(|_| tex2d());
		let cuda_tex = [(); 2].map(|_| tex2d());

		Presenter {
			dpy,
			create_image,
			destroy_image,
			image_target,
			prog,
			vbo,
			tex,
			sw_prog,
			nv_prog,
			sw_tex,
			sw_dims: (0, 0, -1),
			vid_dims: (0, 0),
			sw_scratch: Vec::new(),
			rg_prog,
			pq_progs,
			deep_progs,
			pq_ref: (0.0, 0.0),
			colour_u,
			zc_tex,
			cuda_tex,
			cuda: None,
			cuda_load_tried: false,
			path: None,
			last: ptr::null_mut(),
			last_t: now_s(),
			frames: 0,
			last_frames: 0,
			last_fresh_t: now_s(),
			max_gap_ms: 0.0,
			depth_hist: [0; 32],
			depth_idx: 0,
			fsr: None,
			fsr_failed: false,
		}
	}

	/// Upload one packed-tight plane (repacking padded `linesize` rows first).
	/// `channels` (bytes per texel) = 1 → LUMINANCE (Y/U/V planes), 2 → LUMINANCE_ALPHA (NV12's
	/// UV, a 10-bit plane), 4 → RGBA (P010's UV).
	unsafe fn upload_plane(
		&mut self,
		gl: &glow::Context,
		idx: usize,
		w: i32,
		h: i32,
		channels: i32,
		data: *const u8,
		stride: i32,
		alloc: bool,
	) {
		use glow::HasContext;
		gl.bind_texture(glow::TEXTURE_2D, Some(self.sw_tex[idx]));
		let fmt = match channels {
			4 => glow::RGBA,
			2 => glow::LUMINANCE_ALPHA,
			_ => glow::LUMINANCE,
		};
		let row_bytes = (w * channels) as usize;
		let tight: &[u8] = if stride as usize == row_bytes {
			std::slice::from_raw_parts(data, row_bytes * (h as usize))
		} else {
			self.sw_scratch.resize(row_bytes * (h as usize), 0);
			for row in 0..h as usize {
				let src = data.add(row * stride as usize);
				let dst = self.sw_scratch.as_mut_ptr().add(row * row_bytes);
				std::ptr::copy_nonoverlapping(src, dst, row_bytes);
			}
			&self.sw_scratch
		};
		if alloc {
			gl.tex_image_2d(
				glow::TEXTURE_2D,
				0,
				fmt as i32,
				w,
				h,
				0,
				fmt,
				glow::UNSIGNED_BYTE,
				glow::PixelUnpackData::Slice(Some(tight)),
			);
		} else {
			gl.tex_sub_image_2d(
				glow::TEXTURE_2D,
				0,
				0,
				0,
				w,
				h,
				fmt,
				glow::UNSIGNED_BYTE,
				glow::PixelUnpackData::Slice(Some(tight)),
			);
		}
	}

	/// Push one MBX-depth sample (one per vblank) into the rolling window and return the MIN
	/// depth over the window — the Moonlight adaptive-drop signal (pacer.cpp:210-242). A recent
	/// min ≤ 1 means the queue keeps draining (jitter / source ≈ display), so the pacer may
	/// buffer up to PACE_CEIL to absorb the next burst; a recent min > 1 means a sustained
	/// backlog (source faster than present), so it trims hard toward 1 frame. The 32-element
	/// scan is O(1)-bounded and runs while the MBX lock is held — kept trivial on purpose.
	fn push_depth(&mut self, depth: usize) -> usize {
		let n = self.depth_hist.len();
		self.depth_hist[self.depth_idx % n] = depth.min(u16::MAX as usize) as u16;
		self.depth_idx = self.depth_idx.wrapping_add(1);
		self.depth_hist.iter().copied().min().unwrap_or(0) as usize
	}

	/// Draw the newest decoded frame letterboxed into a `w`x`h` viewport. Returns true if a frame
	/// was present (so the caller knows video is live).
	/// Drop the held last frame + any queued frames so the next `draw()` reports NO video
	/// until the NEW stream delivers one. Used on a new-host switch so the previous host's
	/// last frame is never shown under the new session.
	pub unsafe fn reset(&mut self) {
		if !self.last.is_null() {
			let mut old = self.last;
			ff::av_frame_free(&mut old);
			self.last = ptr::null_mut();
		}
		let mut q = MBX.lock().unwrap();
		while let Some(f) = q.pop_front() {
			let mut o = f.0;
			ff::av_frame_free(&mut o);
		}
		drop(q);
		self.vid_dims = (0, 0);
		VID_W.store(0, Ordering::Relaxed);
		VID_H.store(0, Ordering::Relaxed);
	}

	/// Unregister the CUDA↔GL interop textures while the GL context is still current: a
	/// registration outliving its context invalidates the CUDA context the decode thread
	/// is still using ("cuCtxPushCurrent failed" spam during shutdown).
	pub unsafe fn release(&mut self) {
		if let Some(cu) = self.cuda.as_mut() {
			cu.release();
		}
	}

	/// The GL context this presenter was built on is lost (or about to be replaced): unregister
	/// the CUDA interop, free the held + queued frames, delete every GL object (no-ops on a
	/// context that is really gone). The presenter is not drawn with afterwards — linux.rs
	/// builds a fresh one on the new context.
	pub unsafe fn destroy_gl(&mut self, gl: &glow::Context) {
		use glow::HasContext;
		self.release();
		self.cuda = None;
		self.reset();
		let progs = [self.prog, self.sw_prog, self.nv_prog, self.rg_prog].into_iter();
		for p in progs.chain(self.pq_progs).chain(self.deep_progs.into_iter().flatten()) {
			gl.delete_program(p);
		}
		gl.delete_buffer(self.vbo);
		for t in [self.tex].iter().chain(&self.sw_tex).chain(&self.zc_tex).chain(&self.cuda_tex) {
			gl.delete_texture(*t);
		}
		if let Some(f) = self.fsr.take() {
			f.destroy(gl);
		}
		crate::overlay::set_upscaler_active("");
		// A zero-copy import that failed against the dying context must not pin the decoder to
		// readback for good: the new context gets another try.
		ZC_FAILED_GEN.store(0, Ordering::Relaxed);
	}

	/// EGLImage for layer `li` of a DRM_PRIME descriptor at `w`×`h` (null on failure).
	/// `colour` = the frame's colour description, passed to EGL as the YUV conversion hints
	/// for a composed YUV layer (the external sampler converts it; without the hints Mesa and
	/// the Mali blob use BT.601 — the rkmpp / Pi picture was drawn with the wrong matrix).
	unsafe fn dmabuf_image(
		&self,
		d: *const ff::AVDRMFrameDescriptor,
		li: usize,
		w: i32,
		h: i32,
		colour: Option<crate::colour::Colour>,
	) -> *mut c_void {
		let layer = &(*d).layers[li];
		let mut a: Vec<i32> = Vec::with_capacity(64);
		a.push(EGL_LINUX_DRM_FOURCC_EXT);
		a.push(layer.format as i32);
		a.push(EGL_WIDTH);
		a.push(w);
		a.push(EGL_HEIGHT);
		a.push(h);
		// Crash hardening: the EXT attribute tables are fixed [i32; 3] and the
		// descriptor's object array is fixed-capacity, so a malformed/exotic DRM
		// descriptor (>3 planes, or a plane whose object_index points past the
		// reported objects) would index out of bounds and PANIC. Clamp the plane
		// count to the 3 attribute slots we have, and skip any plane with a bad
		// object_index instead of dereferencing it. Log once if we ever clamp so a
		// real multi-plane format isn't silently truncated unnoticed.
		let nb_planes = layer.nb_planes as usize;
		if nb_planes > FD_EXT.len() {
			static WARNED: AtomicBool = AtomicBool::new(false);
			if !WARNED.swap(true, Ordering::Relaxed) {
				eprintln!(
					"pulsar-render: DRM descriptor has {nb_planes} planes; clamping to {} (rest ignored)",
					FD_EXT.len()
				);
			}
		}
		let nb_objects = (*d).nb_objects as usize;
		for i in 0..nb_planes.min(FD_EXT.len()) {
			let p = &layer.planes[i];
			let oi = p.object_index as usize;
			if oi >= nb_objects || oi >= (*d).objects.len() {
				// Bad object_index → skip this plane rather than OOB-deref.
				continue;
			}
			let o = &(*d).objects[oi];
			a.push(FD_EXT[i]);
			a.push(o.fd);
			a.push(OFFSET_EXT[i]);
			a.push(p.offset as i32);
			a.push(PITCH_EXT[i]);
			a.push(p.pitch as i32);
			if o.format_modifier != DRM_FORMAT_MOD_INVALID {
				a.push(MOD_LO_EXT[i]);
				a.push((o.format_modifier & 0xFFFF_FFFF) as i32);
				a.push(MOD_HI_EXT[i]);
				a.push((o.format_modifier >> 32) as i32);
			}
		}
		if let Some(c) = colour.filter(|_| is_yuv_fourcc(layer.format)) {
			let (space, range) = crate::colour::egl_hints(c);
			a.extend([EGL_YUV_COLOR_SPACE_HINT_EXT, space, EGL_SAMPLE_RANGE_HINT_EXT, range]);
		}
		a.push(EGL_NONE_I);
		(self.create_image)(
			self.dpy,
			ptr::null_mut(),
			EGL_LINUX_DMA_BUF_EXT,
			ptr::null_mut(),
			a.as_ptr(),
		)
	}

	/// A zero-copy frame could not be shown on this GL: drop it (and any half-made images),
	/// tell the decode thread to read back from now on, and report "no frame" for this draw.
	unsafe fn zero_copy_failed(&mut self, imgs: &[*mut c_void], what: &str) -> bool {
		for &img in imgs {
			if !img.is_null() {
				(self.destroy_image)(self.dpy, img);
			}
		}
		let gen = (*self.last).opaque as usize as u64;
		if ZC_FAILED_GEN.swap(gen, Ordering::Relaxed) != gen {
			// hwaccel decoders read back from here on; a SoC decoder (rkmpp) has no
			// readback — its frames keep being dropped, as before.
			eprintln!("pulsar-render: {what} failed — hwaccel decode switches to readback");
		}
		let mut cur = self.last;
		ff::av_frame_free(&mut cur);
		self.last = ptr::null_mut(); // critical: drop the dangling pointer so it can't be re-freed/derefed next frame
		false
	}

	/// Copy an NV12 or P010 CUDA frame into `cuda_tex` without leaving the GPU (CUDA↔GL interop).
	/// P010 goes over as byte pairs, the texels of the 10-bit upload (`deep_fragment`), because
	/// GLES has no 16-bit normalised textures without an extension. Returns whether it is the
	/// 10-bit pair; None when this GL isn't the CUDA device's (e.g. a Mesa context on a hybrid
	/// laptop), libcuda is missing, or the frames have another layout — the caller falls back.
	unsafe fn cuda_copy(&mut self, gl: &glow::Context, f: *mut ff::AVFrame, w: i32, h: i32) -> Option<bool> {
		use glow::HasContext;
		if !self.cuda_load_tried {
			self.cuda_load_tried = true;
			self.cuda = CudaGl::load();
		}
		let fc = cuda_frame_ctx(f)?;
		let deep = match fc.sw_format {
			ff::AVPixelFormat::AV_PIX_FMT_NV12 => false,
			ff::AVPixelFormat::AV_PIX_FMT_P010LE => true,
			_ => return None,
		};
		let ctx = fc.ctx;
		let (cw, ch) = ((w + 1) / 2, (h + 1) / 2);
		let tex = self.cuda_tex;
		let cu = self.cuda.as_mut()?;
		// (Re)allocate + register the targets on a size or context change; the old
		// registrations go first, under their own (still referenced) context.
		let fresh = cu.dims != (w, h) || cu.deep != deep || cu.ctx != ctx || cu.res[0].is_null();
		if fresh {
			cu.release();
		}
		if (cu.push)(ctx) != 0 {
			return None;
		}
		let ok = 'copy: {
			if fresh {
				let planes = if deep {
					[(w, h, glow::LUMINANCE_ALPHA), (cw, ch, glow::RGBA)]
				} else {
					[(w, h, glow::LUMINANCE), (cw, ch, glow::LUMINANCE_ALPHA)]
				};
				for (i, (pw, ph, fmt)) in planes.into_iter().enumerate() {
					gl.bind_texture(glow::TEXTURE_2D, Some(tex[i]));
					gl.tex_image_2d(
						glow::TEXTURE_2D,
						0,
						fmt as i32,
						pw,
						ph,
						0,
						fmt,
						glow::UNSIGNED_BYTE,
						glow::PixelUnpackData::Slice(None),
					);
					let r = (cu.register)(
						&mut cu.res[i],
						tex[i].0.get(),
						glow::TEXTURE_2D,
						CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD,
					);
					if r != 0 {
						eprintln!("pulsar-render: cuGraphicsGLRegisterImage failed ({r})");
						if i == 1 {
							(cu.unregister)(cu.res[0]);
						}
						cu.res = [ptr::null_mut(); 2];
						break 'copy false;
					}
				}
				cu.dims = (w, h);
				cu.deep = deep;
				cu.ctx = ctx;
				cu.dev = Some(fc.own());
			}
			if (cu.map)(2, cu.res.as_mut_ptr(), ptr::null_mut()) != 0 {
				break 'copy false;
			}
			let mut ok = true;
			let sample = if deep { 2 } else { 1 };
			for (i, (bytes, rows)) in [(w * sample, h), (cw * 2 * sample, ch)].into_iter().enumerate() {
				let mut arr: *mut c_void = ptr::null_mut();
				if (cu.array)(&mut arr, cu.res[i], 0, 0) != 0 {
					ok = false;
					break;
				}
				let m = CudaMemcpy2D {
					src_x_in_bytes: 0,
					src_y: 0,
					src_memory_type: CU_MEMORYTYPE_DEVICE,
					src_host: ptr::null(),
					src_device: (*f).data[i] as u64,
					src_array: ptr::null_mut(),
					src_pitch: (*f).linesize[i] as usize,
					dst_x_in_bytes: 0,
					dst_y: 0,
					dst_memory_type: CU_MEMORYTYPE_ARRAY,
					dst_host: ptr::null_mut(),
					dst_device: 0,
					dst_array: arr,
					dst_pitch: 0,
					width_in_bytes: bytes as usize,
					height: rows as usize,
				};
				let r = (cu.copy)(&m);
				if r != 0 {
					eprintln!("pulsar-render: CUDA→GL copy failed ({r})");
					ok = false;
					break;
				}
			}
			(cu.unmap)(2, cu.res.as_mut_ptr(), ptr::null_mut());
			ok
		};
		let mut popped: *mut c_void = ptr::null_mut();
		(cu.pop)(&mut popped);
		ok.then_some(deep)
	}

	/// Frame-selection half of `draw()`: take the next decoded frame per the pacing policy (or
	/// keep re-presenting the last one) and report a stream-size change. Returns the current
	/// frame (null = none yet; owned by the presenter) and whether it is fresh. The DRM-lease
	/// presenter (`kms_lease.rs`) calls this directly instead of `draw()` — it puts the frame on
	/// a KMS plane rather than drawing it with GL.
	pub unsafe fn take_frame(&mut self) -> (*mut ff::AVFrame, bool) {
		// Take the newest decoded frame if there is one; else RE-PRESENT the last frame. The
		// render loop runs at vsync (~display rate) but video arrives slower (e.g. 30 fps), so most
		// presents have no new frame — without re-presenting the last one those frames would clear
		// to black → flicker. A new frame bumps the fps counter; a re-present does not.
		let fresh = {
			let mut q = MBX.lock().unwrap();
			if PACE.load(Ordering::Relaxed) {
				// Pacing ON — Moonlight per-vblank metering (pacer.cpp:201-260). draw() IS the
				// per-vblank tick (egl.swap_buffers + swap_interval=1 in linux.rs blocks to
				// vblank), so present EXACTLY ONE frame per call: a clumped/bursty arrival is
				// metered out one step per refresh instead of collapsing to a single update (the
				// "teleport"). An empty queue returns None → the re-present path below HOLDS the
				// last frame (no black, no jump), bridging a delivery gap smoothly.
				//
				// Cadence is the REAL vblank, not an SRC_US wall-clock timer (the old pacer beat-
				// drifted against the panel and paid a fixed multi-frame prebuffer). Adaptive
				// depth: trim the backlog toward 1 frame (low latency) but tolerate up to
				// PACE_CEIL when the recent min depth shows the queue keeps draining, so the next
				// burst is absorbed without dropping mid-burst.
				let recent_min = self.push_depth(q.len());
				let target = if recent_min <= 1 {
					PACE_CEIL.load(Ordering::Relaxed).max(1)
				} else {
					1
				};
				// Catch-up: shed the OLDEST down to `target` BEFORE presenting (free each shed
				// frame) so steady-state latency self-corrects to ~1 frame.
				while q.len() > target {
					if let Some(old) = q.pop_front() {
						let mut o = old.0;
						ff::av_frame_free(&mut o);
					}
				}
				q.pop_front() // exactly one (oldest) frame this vblank; None ⇒ underflow HOLD
			} else {
				// Pacing OFF: newest-wins — keep only the most recent frame, free the skipped.
				let mut newest = None;
				while let Some(f) = q.pop_front() {
					if let Some(old) = newest.replace(f) {
						let mut o = old.0;
						ff::av_frame_free(&mut o);
					}
				}
				newest
			}
		};
		let is_fresh = fresh.is_some();
		if let Some(FramePtr(nf)) = fresh {
			if !self.last.is_null() {
				let mut old = self.last;
				ff::av_frame_free(&mut old);
			}
			self.last = nf;
			self.frames += 1;
			let t = now_s();
			let gap = (t - self.last_fresh_t) * 1000.0;
			if gap > self.max_gap_ms {
				self.max_gap_ms = gap;
			}
			self.last_fresh_t = t;
			// Record the wall-clock of this fresh frame so linux.rs can detect a stall
			// (no frame for ≥ STALL_SECS) and clear STALLED as soon as frames resume.
			LAST_FRAME_MS.store(mono_ms(), Ordering::Relaxed);
			STALLED.store(false, Ordering::Relaxed);
		}
		let cur = self.last;
		if cur.is_null() {
			return (cur, false);
		}

		let vw = (*cur).width;
		let vh = (*cur).height;
		// First frame (or a live resolution switch): report the STREAM size on stdout so
		// the app can size the session window to the host's aspect ratio.
		if (vw, vh) != self.vid_dims && vw > 0 && vh > 0 {
			self.vid_dims = (vw, vh);
			VID_W.store(vw, Ordering::Relaxed);
			VID_H.store(vh, Ordering::Relaxed);
			crate::overlay::set_stream_dims(vw as u32, vh as u32);
			println!("vidsink-dims {vw}x{vh}");
			use std::io::Write as _;
			let _ = std::io::stdout().flush();
		}
		(cur, is_fresh)
	}

	pub unsafe fn draw(&mut self, gl: &glow::Context, w: i32, h: i32) -> bool {
		use glow::HasContext;
		let cur = self.take_frame().0;
		if cur.is_null() {
			return false;
		}
		let vw = (*cur).width;
		let vh = (*cur).height;
		let is_prime = (*cur).format == ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int;
		let is_cuda = (*cur).format == ff::AVPixelFormat::AV_PIX_FMT_CUDA as c_int;
		// HDR10 frame: each path below takes its tone-mapping twin program.
		let pq = frame_is_pq(cur);
		if pq {
			self.sync_hdr_ref(gl);
		}
		let pq_progs = self.pq_progs;
		let pick = move |sdr: glow::Program, kind: usize| if pq { pq_progs[kind] } else { sdr };

		// Bind the right source: DRM_PRIME → zero-copy EGLImage(s); CUDA → interop copy into
		// GL textures on the GPU; anything else → plane upload (readback, software decode).
		// EGLImages created for this draw, destroyed after it.
		let mut imgs: [*mut c_void; 2] = [ptr::null_mut(); 2];
		let path;
		if is_prime {
			let d = (*cur).data[0] as *const ff::AVDRMFrameDescriptor;
			if (*d).nb_layers >= 2 {
				// Separate layers (VAAPI): luma + interleaved-chroma as two TEXTURE_2D images.
				let (l0, l1) = (&(*d).layers[0], &(*d).layers[1]);
				let pair_ok = matches!(
					(l0.format, l1.format),
					(DRM_FORMAT_R8, DRM_FORMAT_GR88) | (DRM_FORMAT_R16, DRM_FORMAT_GR1616)
				);
				let dims = [(vw, vh), ((vw + 1) / 2, (vh + 1) / 2)];
				if pair_ok {
					for i in 0..2 {
						imgs[i] = self.dmabuf_image(d, i, dims[i].0, dims[i].1, None);
					}
				}
				if imgs.iter().any(|i| i.is_null()) {
					return self.zero_copy_failed(&imgs, "multi-layer dmabuf import");
				}
				let prog = pick(self.rg_prog, 3);
				gl.use_program(Some(prog));
				// R16 / GR1616 = P010: 10-bit samples in the top bits. (A PQ program has no `ym`:
				// its matrix is always BT.2020.)
				let p010 = l0.format == DRM_FORMAT_R16;
				self.colour_u.apply(gl, prog, frame_colour(cur), if p010 { 10 } else { 8 }, p010);
				for i in 0..2 {
					gl.active_texture(glow::TEXTURE0 + i as u32);
					gl.bind_texture(glow::TEXTURE_2D, Some(self.zc_tex[i]));
					(self.image_target)(glow::TEXTURE_2D, imgs[i]);
				}
				path = PresentPath::DmabufLayers;
			} else {
				// One composed layer (rkmpp NV12, single-plane RGB): the external sampler
				// does the YUV→RGB conversion.
				imgs[0] = self.dmabuf_image(d, 0, vw, vh, Some(frame_colour(cur)));
				if imgs[0].is_null() {
					return self.zero_copy_failed(&imgs, "dmabuf import");
				}
				gl.use_program(Some(pick(self.prog, 0)));
				gl.active_texture(glow::TEXTURE0);
				gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(self.tex));
				(self.image_target)(GL_TEXTURE_EXTERNAL_OES, imgs[0]);
				path = PresentPath::DmabufComposed;
			}
		} else if is_cuda {
			let Some(deep) = self.cuda_copy(gl, cur, vw, vh) else {
				return self.zero_copy_failed(&imgs, "CUDA-GL interop");
			};
			let prog = if deep { self.deep_progs[1][usize::from(pq)] } else { pick(self.nv_prog, 2) };
			gl.use_program(Some(prog));
			self.colour_u.apply(gl, prog, frame_colour(cur), if deep { 10 } else { 8 }, deep);
			for i in 0..2 {
				gl.active_texture(glow::TEXTURE0 + i as u32);
				gl.bind_texture(glow::TEXTURE_2D, Some(self.cuda_tex[i]));
			}
			path = PresentPath::CudaInterop;
		} else if (*cur).format == ff::AVPixelFormat::AV_PIX_FMT_P010LE as c_int
			|| (*cur).format == ff::AVPixelFormat::AV_PIX_FMT_YUV420P10LE as c_int
		{
			// 10-bit 4:2:0 in system memory: the 16-bit samples go up as byte pairs.
			let fmt = (*cur).format;
			let planar = fmt == ff::AVPixelFormat::AV_PIX_FMT_YUV420P10LE as c_int;
			let (cw, ch) = ((vw + 1) / 2, (vh + 1) / 2);
			gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
			let alloc = self.sw_dims != (vw, vh, fmt);
			let planes: &[(i32, i32, i32)] =
				if planar { &[(vw, vh, 2), (cw, ch, 2), (cw, ch, 2)] } else { &[(vw, vh, 2), (cw, ch, 4)] };
			for (i, &(pw, ph, bytes)) in planes.iter().enumerate() {
				gl.active_texture(glow::TEXTURE0 + i as u32);
				let (data, stride) = ((*cur).data[i] as *const u8, (*cur).linesize[i]);
				self.upload_plane(gl, i, pw, ph, bytes, data, stride, alloc);
			}
			if alloc {
				self.sw_dims = (vw, vh, fmt);
			}
			let prog = self.deep_progs[usize::from(!planar)][usize::from(pq)];
			gl.use_program(Some(prog));
			self.colour_u.apply(gl, prog, frame_colour(cur), 10, !planar);
			path = PresentPath::TenBitUpload;
		} else if (*cur).format == ff::AVPixelFormat::AV_PIX_FMT_NV12 as c_int {
			// NV12 (hwaccel readback): full-res Y + half-res interleaved UV.
			let fmt = (*cur).format;
			let (cw, ch) = ((vw + 1) / 2, (vh + 1) / 2);
			gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
			let alloc = self.sw_dims != (vw, vh, fmt);
			gl.active_texture(glow::TEXTURE0);
			self.upload_plane(
				gl,
				0,
				vw,
				vh,
				1,
				(*cur).data[0] as *const u8,
				(*cur).linesize[0],
				alloc,
			);
			gl.active_texture(glow::TEXTURE0 + 1);
			self.upload_plane(
				gl,
				1,
				cw,
				ch,
				2,
				(*cur).data[1] as *const u8,
				(*cur).linesize[1],
				alloc,
			);
			if alloc {
				self.sw_dims = (vw, vh, fmt);
			}
			let prog = pick(self.nv_prog, 2);
			gl.use_program(Some(prog));
			self.colour_u.apply(gl, prog, frame_colour(cur), 8, false);
			path = PresentPath::Nv12Upload;
		} else {
			// Planar YUV: full-res Y + per-format chroma planes (half for 4:2:0, full for
			// 4:4:4 …). (Re)allocate on size/format change, then per-frame tex_sub uploads.
			let fmt = (*cur).format;
			let (cw, ch) = chroma_dims(fmt, vw, vh);
			gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
			let alloc = self.sw_dims != (vw, vh, fmt);
			let planes = [
				((*cur).data[0] as *const u8, (*cur).linesize[0], vw, vh),
				((*cur).data[1] as *const u8, (*cur).linesize[1], cw, ch),
				((*cur).data[2] as *const u8, (*cur).linesize[2], cw, ch),
			];
			for (i, (data, stride, pw, ph)) in planes.into_iter().enumerate() {
				gl.active_texture(glow::TEXTURE0 + i as u32);
				self.upload_plane(gl, i, pw, ph, 1, data, stride, alloc);
			}
			if alloc {
				self.sw_dims = (vw, vh, fmt);
			}
			let prog = pick(self.sw_prog, 1);
			gl.use_program(Some(prog));
			self.colour_u.apply(gl, prog, frame_colour(cur), 8, false);
			// upload_plane left each plane bound on its unit (0/1/2), matching the sampler
			// uniforms set at init.
			path = PresentPath::YuvUpload;
		}
		if self.path != Some(path) {
			eprintln!("pulsar-render: present path {path:?}");
			self.path = Some(path);
		}

		// View fit (AnyDesk-style): FIT letterboxes (keep aspect), STRETCH fills the
		// window (distorts), ORIGINAL presents 1:1 source pixels centered (crops when
		// the stream is larger than the window — GL clips negative-origin viewports).
		let (rw, rh) = match FIT_MODE.load(Ordering::Relaxed) {
			1 => (w, h),
			2 => (vw, vh),
			_ => {
				let r2 = (w as i64 * vh as i64 / vw as i64) as i32;
				if r2 > h {
					((h as i64 * vw as i64 / vh as i64) as i32, h)
				} else {
					(w, r2)
				}
			}
		};
		let (vx, vy) = ((w - rw) / 2, (h - rh) / 2);
		// Publish the letterbox rect so the cursor side-channel overlay maps the host pointer
		// into the SAME rect the frame fills. Note the GL viewport origin is BOTTOM-left; the
		// overlay (egui) is TOP-left, so it flips Y itself from `[x, y_bottom, w, h]`.
		*VIDEO_RECT.lock().unwrap() = [vx, vy, rw, rh];
		// Source (host-pixel) dims alongside the rect — the cursor overlay needs both to derive
		// the host→displayed scale for sizing the side-channel pointer (see VIDEO_SRC).
		*VIDEO_SRC.lock().unwrap() = [vw, vh];
		// Picture upscaling: when the frame is scaled UP, draw it into a stream-sized texture
		// first and let the upscaler (FSR = EASU + RCAS, or SGSR) put it on screen — see
		// gl_fsr.rs. Never for the 1:1
		// ORIGINAL fit.
		let mut fsr_prev: Option<Option<glow::Framebuffer>> = None;
		if crate::gl_fsr::enabled()
			&& !self.fsr_failed
			&& FIT_MODE.load(Ordering::Relaxed) != 2
			&& (rw > vw || rh > vh)
		{
			if self.fsr.is_none() {
				self.fsr = crate::gl_fsr::GlFsr::new(gl);
				self.fsr_failed = self.fsr.is_none();
			}
			let fps = FPS.lock().unwrap()[0];
			if let Some(f) = self.fsr.as_mut() {
				if f.affordable(rw as i64 * rh as i64, fps) {
					fsr_prev = f.begin(gl, vw, vh);
					if fsr_prev.is_none() {
						self.fsr_failed = true;
					}
				}
			}
		}
		if fsr_prev.is_none() {
			gl.viewport(vx, vy, rw, rh);
		}
		// The menu's stream line names the upscaler only while it really runs.
		crate::overlay::set_upscaler_active(match (&fsr_prev, self.fsr.as_ref()) {
			(Some(_), Some(f)) => f.active_name(),
			_ => "",
		});
		let quad: [f32; 24] = [
			-1.0, -1.0, 0.0, 1.0, 1.0, -1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.0, -1.0, -1.0, 0.0, 1.0,
			1.0, 1.0, 1.0, 0.0, -1.0, 1.0, 0.0, 0.0,
		];
		gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
		gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytemuck_cast(&quad), glow::STREAM_DRAW);
		gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 16, 0);
		gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, 16, 8);
		gl.enable_vertex_attrib_array(0);
		gl.enable_vertex_attrib_array(1);
		gl.draw_arrays(glow::TRIANGLES, 0, 6);
		if let (Some(prev), Some(f)) = (fsr_prev, self.fsr.as_mut()) {
			if !f.finish(gl, prev, vx, vy, rw, rh) {
				eprintln!("pulsar-render: upscaler off (no render target) — plain scaling");
				self.fsr_failed = true;
			}
		}

		for img in imgs {
			if !img.is_null() {
				(self.destroy_image)(self.dpy, img);
			}
		}
		// Restore the egui-expected active unit (it manages TEXTURE0 itself, but be tidy).
		gl.active_texture(glow::TEXTURE0);

		self.stats_tick();
		true
	}

	/// ~1 Hz fps / bitrate / worst-gap sample for the HUD (also called by the DRM-lease path).
	pub fn stats_tick(&mut self) {
		let t = now_s();
		if t - self.last_t >= 1.0 {
			let win = t - self.last_t;
			let f = (self.frames - self.last_frames) as f32 / win as f32;
			// Received-stream bitrate: drain the decode thread's byte tally over this window.
			let bytes = VBYTES.swap(0, Ordering::Relaxed);
			let mbit = (bytes as f64 * 8.0 / win / 1e6) as f32;
			*FPS.lock().unwrap() = [f, mbit, self.max_gap_ms as f32];
			self.last_t = t;
			self.last_frames = self.frames;
			self.max_gap_ms = 0.0;
		}
	}

	/// The frame currently presented (null = none yet). Read-only; owned by the presenter.
	pub fn current_frame(&self) -> *const ff::AVFrame {
		self.last
	}
}

fn now_s() -> f64 {
	let t = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap_or_default();
	t.as_secs_f64()
}

fn bytemuck_cast(f: &[f32]) -> &[u8] {
	unsafe { std::slice::from_raw_parts(f.as_ptr() as *const u8, f.len() * 4) }
}

#[cfg(test)]
mod shader_tests {
	use super::*;

	/// The sample arithmetic of `deep_fragment` + `yuv_consts`: 10-bit black, white and grey come
	/// out as 0, 1 and the exact fraction from both layouts (the shader's own constants).
	#[test]
	fn ten_bit_samples_recombine() {
		let consts = |src: &str| -> (f32, f32) {
			let a = src.split("dot(b, vec2(").nth(1).unwrap().split(')').next().unwrap().to_string();
			let v: Vec<f32> = a.split(',').map(|x| x.trim().parse().unwrap()).collect();
			(v[0], v[1])
		};
		for (planar, shift) in [(true, 0u32), (false, 6)] {
			let (lo, hi) = consts(&deep_fragment(planar, false));
			assert_eq!((lo, hi), consts(&deep_fragment(planar, true)));
			let (yr, _) = crate::colour::yuv_consts(crate::colour::Matrix::Bt2020, 10, false, !planar);
			for code in [64u32, 65, 300, 502, 940] {
				let raw = code << shift;
				let (l, h) = ((raw & 0xff) as f32 / 255.0, (raw >> 8) as f32 / 255.0);
				let y = (l * lo + h * hi) * yr[0] + yr[1];
				let want = (code as f32 - 64.0) / 876.0;
				assert!((y - want).abs() < 2e-4, "planar={planar} code={code}: {y} want {want}");
			}
			let mid = 512u32 << shift;
			let c = ((mid & 0xff) as f32 / 255.0 * lo + (mid >> 8) as f32 / 255.0 * hi) * yr[2] + yr[3];
			assert!(c.abs() < 2e-4, "neutral chroma: {c}");
		}
	}

	/// Writes every fragment shader to `PULSAR_SHADER_DUMP` for an offline GLSL ES compiler
	/// (`glslangValidator`); does nothing without the variable.
	#[test]
	fn dump_shaders() {
		let Some(dir) = std::env::var_os("PULSAR_SHADER_DUMP") else { return };
		let dir = std::path::PathBuf::from(dir);
		let mut all: Vec<(String, String)> = [("ext", FRAG), ("yuv", FRAG_YUV), ("nv12", FRAG_NV12), ("rg", FRAG_NV12_RG)]
			.map(|(n, s)| (n.to_string(), s.to_string()))
			.into();
		all.extend((0..4).map(|k| (format!("pq{k}"), pq_fragment(k))));
		for (planar, pq) in [(true, false), (true, true), (false, false), (false, true)] {
			all.push((format!("deep-{}-{}", if planar { "planar" } else { "p010" }, if pq { "pq" } else { "sdr" }), deep_fragment(planar, pq)));
		}
		for (n, s) in all {
			std::fs::write(dir.join(format!("{n}.frag")), s).unwrap();
		}
	}
}

#[cfg(all(test, feature = "libav"))]
mod hdr_tests {
	use super::*;

	/// A P010 frame tagged SMPTE ST 2084 (what a hwaccel readback of a host's HDR10 stream gives
	/// once its props are copied) keeps the PQ tag through the 10 → 8-bit shift, so the
	/// presenter picks the tone-mapping program, and the code values are the top 8 bits.
	#[test]
	fn ten_bit_to_8_keeps_the_pq_tag() {
		unsafe {
			let mut src = ff::av_frame_alloc();
			assert!(!src.is_null());
			(*src).format = ff::AVPixelFormat::AV_PIX_FMT_P010LE as c_int;
			(*src).width = 4;
			(*src).height = 2;
			assert!(ff::av_frame_get_buffer(src, 0) >= 0);
			(*src).color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084;
			(*src).color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT2020;
			// Luma code 940 (10-bit) everywhere, chroma 512: P010 is MSB-aligned (code << 6).
			for y in 0..2isize {
				let row = (*src).data[0].offset(y * (*src).linesize[0] as isize) as *mut u16;
				for x in 0..4 {
					*row.add(x) = (940u16 << 6).to_le();
				}
			}
			let crow = (*src).data[1] as *mut u16;
			for x in 0..4 {
				*crow.add(x) = (512u16 << 6).to_le();
			}
			// The readback branch: props copied from the hw frame onto the transferred one.
			let mut sw = ff::av_frame_alloc();
			(*sw).format = (*src).format;
			(*sw).width = 4;
			(*sw).height = 2;
			assert!(ff::av_frame_get_buffer(sw, 0) >= 0);
			assert!(ff::av_frame_copy(sw, src) >= 0);
			assert!(ff::av_frame_copy_props(sw, src) >= 0);
			let mut out = ten_bit_to_8(sw);
			assert!(!out.is_null());
			assert_eq!((*out).format, ff::AVPixelFormat::AV_PIX_FMT_NV12 as c_int);
			assert!(frame_is_pq(out), "PQ tag lost in the 10 -> 8-bit shift");
			assert_eq!((*out).color_primaries, ff::AVColorPrimaries::AVCOL_PRI_BT2020);
			assert_eq!(*(*out).data[0], (940u16 >> 2) as u8);
			assert_eq!(*(*out).data[1], (512u16 >> 2) as u8);
			ff::av_frame_free(&mut out);
			ff::av_frame_free(&mut sw);
			ff::av_frame_free(&mut src);
		}
	}
}