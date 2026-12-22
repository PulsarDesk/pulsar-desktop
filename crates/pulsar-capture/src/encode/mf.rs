//! The display GPU's own hardware encoder through Media Foundation (Qualcomm Adreno, AMD VCN,
//! Intel Quick Sync, …) — the in-process counterpart of the NVENC [`Encoder`](super::Encoder).
//! It serves every host without NVENC (the native path's encoder there, see `lib.rs`
//! `NativeEncoder::MediaFoundation`) and is the third measured candidate on a hybrid NVIDIA
//! laptop (`path.rs`). Zero-copy on the capture device:
//!
//! ```text
//!   capture BGRA (DXGI / WGC texture, display GPU)
//!     │ ID3D11VideoProcessorBlt (BGRA → NV12, scale, rotation) on the capture context
//!     ▼
//!   NV12 surface (ring of 3) → MFCreateDXGISurfaceBuffer      (system-memory copy when the
//!     │ async hardware encoder MFT (DXGI device manager)        MFT is not D3D11-aware)
//!     │   CBR, low-latency mode, no B-frames, keyframe on demand, live bitrate
//!     │   (MeanBitRate), long-term references for loss recovery
//!     ▼
//!   output thread: ProcessOutput the moment the MFT has one → Annex-B (+ parameter sets on
//!   keyframes, + recovery tag) → RtpEgress (the NVENC path's RTP)
//! ```
//!
//! The async MFT contract: `METransformNeedInput` grants one `ProcessInput`,
//! `METransformHaveOutput` one `ProcessOutput`. An output thread blocks on the MFT's event
//! queue: it counts the input grants for the capture thread and takes every output as soon as
//! it is announced, so an access unit leaves the moment it is encoded (emit-on-arrival), and
//! the capture thread goes back to the next frame right after `ProcessInput`. A frame never
//! waits for the previous frame's encode unless all surfaces are in flight — an encode that
//! takes longer than a frame interval (the Qualcomm X Elite MFT at 1440p: p50 8-14 ms, p90
//! up to 30 ms, measured) then costs latency, not frame rate.
//!
//! Loss recovery: when the client asked for RFI and the MFT has long-term references
//! (`CODECAPI_AVEncVideoLTRBufferControl`), frames are marked as LTR periodically and a
//! client-reported loss is healed by predicting the next frame only from an intact LTR
//! (`UseLTRFrame`), tagged with the same recovery SEI as NVENC's RFI frame (`ltr.rs`).
//! Verified on the Qualcomm MFT (H.264 + HEVC): a stream with the lost frames and everything
//! up to the tag removed decodes bit-identical to the full stream from the tag on.
//!
//! AV1: Qualcomm's MFT is used only with `PULSAR_MF_AV1=1` (two machine crashes followed AV1
//! encoding on a Snapdragon X Elite). AMD's and Intel's AV1 MFTs are used when they accept the
//! stream's types; that path is **UNTESTED on AMD and Intel hardware**. The encoder MFT is the
//! one of the capture adapter's LUID (`mf_probe::mft_for_gpu`).
//!
//! Another GPU: when the monitor's GPU does not encode the codec, the encoder runs on a D3D11 device
//! of its own on the GPU that does (`new_other_gpu`), and every frame crosses over system memory
//! (`d3d::CrossAdapterBridge`, as NVENC's hybrid path). SDR only. **UNTESTED on hardware.**
//!
//! Knobs: `PULSAR_MF_LTR=0` (no LTR recovery), `=1` (H.264 LTR recovery on AMD / Intel too, untested), `PULSAR_MF_QVS=0..100` (QualityVsSpeed),
//! `PULSAR_MF_FLUSH=0` (no flush after the colour conversion), `PULSAR_MF_AV1=1|0` (see above),
//! `PULSAR_MF_SYSMEM=1` (force the system-memory input), `PULSAR_MF_SURFACES=1..8`,
//! `PULSAR_MF_RC=n` (rate-control mode, default CBR), `PULSAR_MF_VBV_FRAMES=n`,
//! `PULSAR_MF_SCENARIO=n`, `PULSAR_IDR_SEC`, `PULSAR_DUMP_BITSTREAM`, `PULSAR_MF_TRACE=1`.
#![cfg(windows)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::{
	ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoProcessorOutputView,
	D3D11_BIND_RENDER_TARGET, D3D11_BIND_VIDEO_ENCODER, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE,
	D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};

use super::cap_dbg;
use super::ltr::LtrPlanner;
use super::mf_probe;
use super::nv12_conv::Nv12Converter;
use crate::rtp::RtpEgress;
use crate::{Codec, Frame};

/// How long one frame may wait for the encoder's input slot / a free surface before it fails
/// (the host's stall watchdogs take it from there).
const INPUT_WAIT: Duration = Duration::from_millis(250);
/// NV12 surfaces in rotation: a surface is reused only after the encoder gave its output, so
/// this bounds the frames in flight.
const SURFACES: usize = 3;
/// LTR slots used (the Qualcomm MFT has 4; 2 keep the DPB small).
const LTR_SLOTS: u32 = 2;
/// PCI vendor id of NVIDIA: its GPUs encode through NVENC, never this path.
const VENDOR_NVIDIA: u32 = 0x10DE;

/// Qualcomm's AV1 encoder (opt-in, `PULSAR_MF_AV1=1`) failed once: it is not opened again in this
/// process. Two machine crashes followed AV1 encoding on a Snapdragon X Elite.
static QUALCOMM_AV1_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// An AV1 encoder failed to open or while encoding. Only Qualcomm's is kept off by it.
pub(crate) fn av1_failed() {
	QUALCOMM_AV1_FAILED.store(true, Ordering::Relaxed);
}

/// A frame inside the encoder.
struct Inflight {
	sample_time: i64,
	rtp_ts: u32,
	frame_no: u64,
	/// A recovery frame: the LTR slot bitmap it predicts from (`UseLTRFrame`).
	recovery: Option<u32>,
	t_in: Instant,
}

/// What the capture thread and the output thread share.
#[derive(Default)]
struct State {
	/// `METransformNeedInput` grants not used yet.
	need_input: u32,
	inflight: VecDeque<Inflight>,
	ltr: Option<LtrPlanner>,
	/// The output thread failed (or the MFT reported an error): every later submit fails.
	error: Option<String>,
	/// Input → output time of each frame since the last log line (µs).
	lat_us: Vec<u32>,
	lat_logged: Option<Instant>,
	/// EWMA of the input → output time (µs), for the host's encode stat.
	lat_ewma_us: u32,
	/// Set when the output thread has left.
	done: bool,
	/// Tests: every access unit sent, concatenated (Annex-B).
	#[cfg(test)]
	tap: Vec<u8>,
}

struct Shared {
	state: Mutex<State>,
	cv: Condvar,
}

/// The output side, owned by the output thread.
struct OutputSide {
	transform: IMFTransform,
	events: IMFMediaEventGenerator,
	rtp: Arc<RtpEgress>,
	codec: Codec,
	provides_samples: bool,
	out_size: u32,
	/// The parameter sets (Annex-B), prepended to a keyframe that comes without them.
	seq_header: Vec<u8>,
	trace: bool,
	/// HDR10 stream: its mastering data, sent with every keyframe (as the NVENC path does).
	hdr: Option<crate::hdr::HdrMeta>,
}

// The MFT is an async MFT: free-threaded by contract (its events arrive on MF work queues and
// the client calls ProcessOutput from whichever thread took the event).
unsafe impl Send for OutputSide {}

impl OutputSide {
	/// Until the MFT shuts down: count input grants, send every output.
	unsafe fn run(mut self, shared: Arc<Shared>) {
		let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
		// Its wake-ups are the access units' send times.
		{
			use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
			let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
		}
		loop {
			let ev = match self.events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) {
				Ok(ev) => ev,
				// MF_E_SHUTDOWN after `flush_and_close`, or a dead MFT.
				Err(_) => break,
			};
			let r = match MF_EVENT_TYPE(ev.GetType().unwrap_or(0) as i32) {
				METransformNeedInput => {
					shared.state.lock().unwrap().need_input += 1;
					Ok(())
				}
				METransformHaveOutput => self.output(&shared),
				MEError => Err(format!("mf: encoder error event ({:?})", ev.GetStatus().err())),
				_ => Ok(()),
			};
			if let Err(e) = r {
				let mut st = shared.state.lock().unwrap();
				if st.error.is_none() {
					cap_dbg(&e);
					st.error = Some(e);
				}
			}
			shared.cv.notify_all();
		}
		shared.state.lock().unwrap().done = true;
		shared.cv.notify_all();
	}

	/// One announced output → RTP.
	unsafe fn output(&mut self, shared: &Shared) -> Result<(), String> {
		let Some((mut au, key, time)) = take_output(&self.transform, self.provides_samples, self.out_size, &mut self.seq_header)? else { return Ok(()) };
		// Its frame (outputs come in input order; an entry before it was dropped inside).
		let meta = {
			let mut st = shared.state.lock().unwrap();
			let found = st.inflight.iter().position(|f| f.sample_time == time);
			if self.trace {
				eprintln!("mf out: time={time} key={key} len={} match={found:?} inflight={}", au.len(), st.inflight.len());
			}
			if st.inflight.is_empty() {
				return Ok(());
			}
			let meta = st.inflight.drain(..=found.unwrap_or(0)).last();
			let Some(meta) = meta else { return Ok(()) };
			if au.is_empty() {
				// Skipped by the rate control (after a big keyframe): no reference, no tag.
				if let Some(ltr) = st.ltr.as_mut() {
					ltr.skipped(meta.frame_no, meta.recovery);
				}
				return Ok(());
			}
			meta
		};
		if key {
			au = with_parameter_sets(&self.transform, self.codec, au, &mut self.seq_header);
		}
		if let (true, Some(m)) = (key, self.hdr.as_ref()) {
			au = crate::hdr::with_hdr_metadata(self.codec, &au, m);
		}
		if meta.recovery.is_some() && !key {
			// The client resumes decoding at this tag (same as NVENC's RFI frame).
			let mut v = super::recovery_sei(self.codec);
			v.extend_from_slice(&au);
			au = v;
		}
		super::submit::dump_bitstream(&au);
		#[cfg(test)]
		shared.state.lock().unwrap().tap.extend_from_slice(&au);
		self.rtp.send_access_unit(&au, meta.rtp_ts);
		let us = meta.t_in.elapsed().as_micros().min(u32::MAX as u128) as u32;
		let mut st = shared.state.lock().unwrap();
		if let Some(ltr) = st.ltr.as_mut() {
			ltr.sent(meta.frame_no, meta.rtp_ts);
		}
		st.lat_ewma_us = if st.lat_ewma_us == 0 { us } else { st.lat_ewma_us / 8 * 7 + us / 8 };
		st.lat_us.push(us);
		let due = st.lat_logged.is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
		if due {
			let inflight = st.inflight.len();
			let mut v = std::mem::take(&mut st.lat_us);
			st.lat_logged = Some(Instant::now());
			drop(st);
			v.sort_unstable();
			let p = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
			cap_dbg(&format!(
				"mf: encode latency p50 {} us p90 {} us max {} us over {} frames, in flight {inflight}",
				p(0.5),
				p(0.9),
				p(1.0),
				v.len()
			));
		}
		Ok(())
	}
}

/// `ProcessOutput` → (Annex-B bytes, keyframe, sample time); `None` = the encoder needs input.
/// A new output type (stream change) clears the cached `seq_header`.
pub(super) unsafe fn take_output(
	transform: &IMFTransform,
	provides_samples: bool,
	out_size: u32,
	seq_header: &mut Vec<u8>,
) -> Result<Option<(Vec<u8>, bool, i64)>, String> {
	loop {
		let mut data = [MFT_OUTPUT_DATA_BUFFER::default(); 1];
		if !provides_samples {
			let s = MFCreateSample().map_err(|e| e.to_string())?;
			let b = MFCreateMemoryBuffer(out_size).map_err(|e| e.to_string())?;
			s.AddBuffer(&b).map_err(|e| e.to_string())?;
			data[0].pSample = std::mem::ManuallyDrop::new(Some(s));
		}
		let mut status = 0u32;
		let r = transform.ProcessOutput(0, &mut data, &mut status);
		let sample = std::mem::ManuallyDrop::take(&mut data[0].pSample);
		std::mem::ManuallyDrop::drop(&mut data[0].pEvents);
		match r {
			Ok(()) => {}
			Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
				// Renegotiate the output type the encoder now proposes, then retry.
				let t = transform.GetOutputAvailableType(0, 0).map_err(|e| e.to_string())?;
				transform.SetOutputType(0, &t, 0).map_err(|e| e.to_string())?;
				seq_header.clear();
				continue;
			}
			Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
			Err(e) => return Err(format!("ProcessOutput: {e}")),
		}
		let Some(sample) = sample else { return Ok(None) };
		let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).map(|v| v != 0).unwrap_or(false);
		let time = sample.GetSampleTime().unwrap_or(i64::MIN);
		let buf = sample.ConvertToContiguousBuffer().map_err(|e| e.to_string())?;
		let mut ptr: *mut u8 = std::ptr::null_mut();
		let mut len = 0u32;
		buf.Lock(&mut ptr, None, Some(&mut len)).map_err(|e| e.to_string())?;
		let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
		let _ = buf.Unlock();
		return Ok(Some((bytes, key, time)));
	}
}

/// The encoder's parameter sets (Annex-B) from its current output type.
unsafe fn sequence_header(transform: &IMFTransform) -> Vec<u8> {
	let Ok(t) = transform.GetOutputCurrentType(0) else { return Vec::new() };
	let mut p: *mut u8 = std::ptr::null_mut();
	let mut n = 0u32;
	if t.GetAllocatedBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut p, &mut n).is_err() || p.is_null() {
		return Vec::new();
	}
	let v = std::slice::from_raw_parts(p, n as usize).to_vec();
	windows::Win32::System::Com::CoTaskMemFree(Some(p as *const c_void));
	v
}

/// A keyframe that comes without its parameter sets gets them from the encoder's output type
/// (`seq_header` caches them). AV1 keyframes are left as they are.
pub(super) unsafe fn with_parameter_sets(transform: &IMFTransform, codec: Codec, au: Vec<u8>, seq_header: &mut Vec<u8>) -> Vec<u8> {
	if codec == Codec::Av1 || has_parameter_sets(&au, codec) {
		return au;
	}
	if seq_header.is_empty() {
		*seq_header = sequence_header(transform);
	}
	if seq_header.is_empty() {
		return au;
	}
	let mut v = seq_header.clone();
	v.extend_from_slice(&au);
	v
}

/// How frames reach the MFT.
enum InputMode {
	/// The NV12 texture itself (`MFCreateDXGISurfaceBuffer`).
	Dxgi,
	/// Read back into system memory (an MFT that is not D3D11-aware).
	SysMem(ID3D11Texture2D),
}

pub struct MfEncoder {
	transform: IMFTransform,
	codec_api: ICodecAPI,
	_manager: Option<IMFDXGIDeviceManager>,
	shared: Arc<Shared>,
	out_thread: Option<std::thread::JoinHandle<()>>,
	device: ID3D11Device,
	context: ID3D11DeviceContext,
	/// BGRA → NV12 (`None` for an HDR10 build, which has `hdr_conv`).
	nv12_conv: Option<Nv12Converter>,
	/// The capture runs on another GPU: its frames come over this copy (+ the captured size).
	bridge: Option<(super::d3d::CrossAdapterBridge, u32, u32)>,
	/// Flush the capture context after the conversion (`PULSAR_MF_FLUSH=0` = off).
	flush: bool,
	surfaces: Vec<(ID3D11Texture2D, Option<ID3D11VideoProcessorOutputView>)>,
	/// HDR10 (`EncParams::hdr`, HEVC): FP16 scRGB frames → P010 BT.2020 PQ surfaces by the shader
	/// passes of `hdr_conv.rs`, one converter per surface; the stream is HEVC Main10.
	hdr_conv: Vec<super::hdr_conv::HdrConverter>,
	next_surface: usize,
	input: InputMode,
	width: u32,
	height: u32,
	rtp: Arc<RtpEgress>,
	bitrate_kbps: Arc<AtomicU32>,
	fps: u32,
	vbv_frames: u32,
	force_idr: bool,
	frame_idx: u64,
	idr_interval: u64,
	name: String,
	closed: bool,
}

// Lives on the capture thread only (like the NVENC encoder).
unsafe impl Send for MfEncoder {}

impl MfEncoder {
	/// Open the capture adapter's hardware encoder MFT for `p.codec`. Err when the adapter has
	/// none (or no async hardware one), or is NVIDIA's (NVENC's job) — the caller tries another
	/// path.
	pub unsafe fn new(
		device: &ID3D11Device,
		context: &ID3D11DeviceContext,
		p: &super::EncParams,
	) -> Result<Self, String> {
		let built = Self::tagged(device, context, p);
		if p.codec == Codec::Av1 && built.is_err() {
			av1_failed();
		}
		let first = match built {
			Err(e) if e.contains("SetOutputType") || e.contains("SetInputType") || e.contains("STREAM") => e,
			r => return r,
		};
		// The encoder refused the stream's types: perhaps only its size (there is no query for the
		// largest one). The conversion scales.
		for (width, height) in super::limits::smaller_sizes(p.width, p.height) {
			cap_dbg(&format!("mf: {}x{} refused ({first}); trying {width}x{height}", p.width, p.height));
			if let Ok(enc) = Self::tagged(device, context, &super::EncParams { width, height, ..p.clone() }) {
				return Ok(enc);
			}
		}
		Err(first)
	}

	/// The same on another GPU than the capture's (`device`): the first one that opens an encoder
	/// for `p.codec`. SDR only: the copy between the GPUs is 8-bit.
	pub unsafe fn new_other_gpu(
		device: &ID3D11Device,
		context: &ID3D11DeviceContext,
		p: &super::EncParams,
	) -> Result<Self, String> {
		if p.hdr.is_some() {
			return Err("mf: HDR — the capture is on another GPU (the copy is 8-bit)".into());
		}
		let mut last = format!("mf: no other GPU here encodes {:?}", p.codec);
		for gpu in mf_probe::other_gpus(p.codec, mf_probe::device_gpu(device)) {
			let built = (|| -> Result<Self, String> {
				let (dev, ctx) = super::d3d::create_device_on(gpu.luid)?;
				let (w, h) = if p.capture_width >= 2 && p.capture_height >= 2 {
					(p.capture_width & !1, p.capture_height & !1)
				} else {
					(p.width.max(2) & !1, p.height.max(2) & !1)
				};
				let bridge = super::d3d::CrossAdapterBridge::create(device, context, &dev, w, h)?;
				let mut enc = Self::new(&dev, &ctx, p)?;
				enc.bridge = Some((bridge, w, h));
				Ok(enc)
			})();
			match built {
				Ok(enc) => {
					cap_dbg(&format!("mf: encoding on another GPU (vendor 0x{:04X}), frames copied over system memory", gpu.vendor));
					return Ok(enc);
				}
				Err(e) => {
					cap_dbg(&format!("mf: other GPU vendor 0x{:04X}: {e}", gpu.vendor));
					last = e;
				}
			}
		}
		Err(last)
	}

	unsafe fn tagged(
		device: &ID3D11Device,
		context: &ID3D11DeviceContext,
		p: &super::EncParams,
	) -> Result<Self, String> {
		match Self::build(device, context, p, true) {
			// HDR10 with the BT.2020 / PQ media-type tags first; an encoder that takes the types
			// but refuses to start with them (the Qualcomm HEVC MFT: START_OF_STREAM
			// E_INVALIDARG, measured 2026-11-29) is built again untagged. Its stream then carries
			// no colour description in the VUI; the HDR10 SEI (mastering display, light level)
			// on every keyframe and the 10-bit stream the client asked for say what it is.
			Err(e) if p.hdr.is_some() && e.contains("STREAM") => {
				cap_dbg(&format!("mf: HDR10 with colour tags refused ({e}); again without them"));
				Self::build(device, context, p, false)
			}
			r => r,
		}
	}

	unsafe fn build(
		device: &ID3D11Device,
		context: &ID3D11DeviceContext,
		p: &super::EncParams,
		hdr_tags: bool,
	) -> Result<Self, String> {
		// 1. The encoder MFT of THIS adapter (a hybrid host lists NVIDIA's too).
		let gpu = mf_probe::device_gpu(device).ok_or("mf: capture adapter unknown")?;
		let vendor = gpu.vendor;
		if vendor == VENDOR_NVIDIA {
			// A wedged NVIDIA driver hangs its MFT exactly like NVENC (2026-11-13), and NVENC is
			// the better encoder there anyway.
			return Err("mf: the capture GPU is NVIDIA's (NVENC path)".into());
		}
		if p.codec == Codec::Av1 && !mf_probe::av1_allowed(vendor) {
			return Err(format!("mf: AV1 is off on adapter vendor 0x{vendor:04X} (PULSAR_MF_AV1=1 turns it on)"));
		}
		if p.codec == Codec::Av1 && vendor == mf_probe::VENDOR_QUALCOMM && QUALCOMM_AV1_FAILED.load(Ordering::Relaxed) {
			return Err("mf: Qualcomm's AV1 encoder failed before; it is not opened again".into());
		}
		let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
		MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| format!("MFStartup: {e}"))?;
		// Undo the startup on any error below (MFStartup / MFShutdown are counted).
		struct StartGuard(bool);
		impl Drop for StartGuard {
			fn drop(&mut self) {
				if self.0 {
					unsafe {
						let _ = MFShutdown();
					}
				}
			}
		}
		let mut started = StartGuard(true);

		let (pw, ph) = (p.width.max(2) & !1, p.height.max(2) & !1);
		let (w, h) = if p.rotation == 90 || p.rotation == 270 { (ph, pw) } else { (pw, ph) };
		let cap_w = if p.capture_width >= 2 { p.capture_width & !1 } else { w };
		let cap_h = if p.capture_height >= 2 { p.capture_height & !1 } else { h };
		let fps = p.fps.max(1);
		let subtype = mf_probe::subtype(p.codec);
		// HDR10: HEVC Main10 from P010 (AV1 / H.264 have no 10-bit path here). An HDR build that
		// cannot be made fails, and the caller rebuilds this output in SDR.
		let hdr = p.hdr.is_some();
		if hdr && p.codec != Codec::H265 {
			return Err(format!("mf: HDR10 only with HEVC here (asked {:?})", p.codec));
		}
		if hdr && !super::hdr_conv::p010_render_supported(device) {
			return Err("mf: HDR — this GPU cannot render into P010".into());
		}

		let mft = mf_probe::mft_for_gpu(p.codec, &gpu, &mf_probe::hardware_gpus())
			.ok_or_else(|| format!("mf: no hardware {:?} encoder for adapter vendor 0x{vendor:04X}", p.codec))?;
		let transform: IMFTransform = mft.activate.ActivateObject().map_err(|e| format!("mf activate: {e}"))?;
		let name = mft.name.clone();
		let attrs = transform.GetAttributes().ok();
		let d3d11_aware = attrs.as_ref().and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).ok()).unwrap_or(0) != 0;
		if let Some(a) = attrs.as_ref() {
			let _ = a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
			let _ = a.SetUINT32(&MF_LOW_LATENCY, 1);
		}
		let sysmem = !d3d11_aware || env_flag("PULSAR_MF_SYSMEM");
		if hdr && sysmem {
			return Err("mf: HDR needs an encoder that takes D3D11 surfaces".into());
		}

		// 2. Share the capture device with it (multithread-protected: the MFT works on it from
		//    its own threads while the capture context records the colour conversion).
		if let Ok(mt) = context.cast::<ID3D11Multithread>() {
			let _ = mt.SetMultithreadProtected(true);
		}
		let manager = if sysmem {
			None
		} else {
			let mut token = 0u32;
			let mut manager: Option<IMFDXGIDeviceManager> = None;
			MFCreateDXGIDeviceManager(&mut token, &mut manager).map_err(|e| format!("MFCreateDXGIDeviceManager: {e}"))?;
			let manager = manager.ok_or("mf: no device manager")?;
			manager.ResetDevice(device, token).map_err(|e| format!("ResetDevice: {e}"))?;
			transform
				.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
				.map_err(|e| format!("SET_D3D_MANAGER: {e}"))?;
			Some(manager)
		};

		// 3. Rate control + latency knobs before the types (some encoders fix them at
		//    SetOutputType), long-term references for loss recovery.
		let codec_api: ICodecAPI = transform.cast().map_err(|e| format!("ICodecAPI: {e}"))?;
		let bps = p.bitrate_kbps.max(300) * 1000;
		let idr_sec = std::env::var("PULSAR_IDR_SEC").ok().and_then(|s| s.parse::<u32>().ok()).filter(|&v| v > 0).unwrap_or(10);
		let gop = (fps * idr_sec).max(1);
		let vbv_frames = std::env::var("PULSAR_MF_VBV_FRAMES").ok().and_then(|s| s.parse::<u32>().ok()).filter(|&v| v > 0).unwrap_or(1);
		set_rate_control(&codec_api, bps, fps, gop, vbv_frames, p.low_latency);
		// (Not for HDR10: an LTR-buffer setting with a Main10 type is refused at BEGIN_STREAMING
		// on the Qualcomm MFT; the client asks for a keyframe when its repair fails.)
		let ltr_wanted = p.rfi
			&& !hdr
			&& mf_probe::mf_ltr_allowed(vendor, p.codec);
		let ltr_ok = ltr_wanted
			&& codec_api.IsSupported(&CODECAPI_AVEncVideoLTRBufferControl).is_ok()
			&& codec_api.IsSupported(&CODECAPI_AVEncVideoUseLTRFrame).is_ok()
			&& codec_api.SetValue(&CODECAPI_AVEncVideoLTRBufferControl, &var_u32((1 << 16) | LTR_SLOTS)).is_ok();

		// 4. Output (codec) then input (NV12) type.
		let out = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {e}"))?;
		out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
		out.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(|e| e.to_string())?;
		out.SetUINT32(&MF_MT_AVG_BITRATE, bps).map_err(|e| e.to_string())?;
		out.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(|e| e.to_string())?;
		out.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).map_err(|e| e.to_string())?;
		out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).map_err(|e| e.to_string())?;
		out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(|e| e.to_string())?;
		// H.264 Main / HEVC Main (8-bit 4:2:0) — what every client decodes. AV1: the MFT's
		// default (Main).
		match p.codec {
			Codec::H264 => {
				let _ = out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);
			}
			Codec::H265 if hdr => {
				out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_10.0 as u32).map_err(|e| e.to_string())?;
			}
			Codec::H265 => {
				let _ = out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32);
			}
			Codec::Av1 => {}
		}
		let colour = if hdr { &HDR_COLOUR } else { &SDR_COLOUR };
		let out_tagged = if hdr && !hdr_tags {
			transform.SetOutputType(0, &out, 0).map_err(|e| format!("SetOutputType: {e}"))?;
			false
		} else {
			set_type_with_colour(&out, "SetOutputType", colour, |t| transform.SetOutputType(0, t, 0))?
		};
		let inp = MFCreateMediaType().map_err(|e| e.to_string())?;
		inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
		inp.SetGUID(&MF_MT_SUBTYPE, if hdr { &MFVideoFormat_P010 } else { &MFVideoFormat_NV12 }).map_err(|e| e.to_string())?;
		inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(|e| e.to_string())?;
		inp.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).map_err(|e| e.to_string())?;
		inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(|e| e.to_string())?;
		let in_tagged = if hdr && !hdr_tags {
			transform.SetInputType(0, &inp, 0).map_err(|e| format!("SetInputType: {e}"))?;
			false
		} else {
			set_type_with_colour(&inp, "SetInputType", colour, |t| transform.SetInputType(0, t, 0))?
		};
		cap_dbg(&format!(
			"mf: {} colour attributes: output {out_tagged}, input {in_tagged}",
			if hdr { "BT.2020 PQ limited (HDR10, Main10)" } else { "BT.709 limited" }
		));
		// Again with the types set: some encoders (AMD's HEVC one) reset the rate control when
		// the output type lands and otherwise run at their own default rate (measured: 60 Mbit
		// for a 20 Mbit request).
		set_rate_control(&codec_api, bps, fps, gop, vbv_frames, p.low_latency);

		// 5. BGRA → NV12 on the capture device.
		let nv12_conv = if hdr { None } else { Some(Nv12Converter::new(device, context, (cap_w, cap_h), (w, h), p.rotation)?) };
		let nsurf = std::env::var("PULSAR_MF_SURFACES").ok().and_then(|s| s.parse::<usize>().ok()).filter(|n| (1..=8).contains(n)).unwrap_or(SURFACES);
		let mut surfaces = Vec::with_capacity(nsurf);
		let mut hdr_conv = Vec::new();
		for _ in 0..if sysmem { 1 } else { nsurf } {
			if hdr {
				let t = p010_texture(device, w, h)?;
				hdr_conv.push(super::hdr_conv::HdrConverter::new(device, &t, w, h, p.rotation)?);
				surfaces.push((t, None));
			} else {
				surfaces.push((nv12_texture(device, w, h)?, None));
			}
		}
		let input = if sysmem { InputMode::SysMem(staging_texture(device, w, h)?) } else { InputMode::Dxgi };

		let bitrate_kbps = Arc::new(AtomicU32::new(p.bitrate_kbps.max(1)));
		let dest = super::d3d::parse_rtp_dest(&p.dest)?;
		let rtp = Arc::new(RtpEgress::spawn(dest, p.codec, fps, bitrate_kbps.clone()).map_err(|e| format!("rtp: {e}"))?);

		// Long-term references: mark one every ~quarter second (a recovery frame then
		// predicts from at most that far back).
		let ltr = ltr_ok.then(|| LtrPlanner::new(LTR_SLOTS as usize, (fps / 4).max(2) as u64));
		let ltr_on = ltr.is_some();
		let shared = Arc::new(Shared { state: Mutex::new(State { ltr, ..Default::default() }), cv: Condvar::new() });

		// 6. The output thread, then start streaming.
		let info = transform.GetOutputStreamInfo(0).map_err(|e| format!("GetOutputStreamInfo: {e}"))?;
		let side = OutputSide {
			transform: transform.clone(),
			events: transform.cast().map_err(|e| format!("event generator: {e}"))?,
			rtp: rtp.clone(),
			codec: p.codec,
			provides_samples: info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0,
			out_size: info.cbSize.max(1 << 20),
			seq_header: Vec::new(),
			trace: std::env::var_os("PULSAR_MF_TRACE").is_some(),
			hdr: p.hdr,
		};
		let sh = shared.clone();
		let out_thread = std::thread::Builder::new()
			.name("pulsar-mf-output".into())
			.spawn(move || unsafe { side.run(sh) })
			.map_err(|e| format!("mf output thread: {e}"))?;
		let enc = MfEncoder {
			transform,
			codec_api,
			_manager: manager,
			shared,
			out_thread: Some(out_thread),
			device: device.clone(),
			context: context.clone(),
			nv12_conv,
			bridge: None,
			flush: std::env::var("PULSAR_MF_FLUSH").map(|v| v != "0").unwrap_or(true),
			surfaces,
			hdr_conv,
			next_surface: 0,
			input,
			width: w,
			height: h,
			rtp,
			bitrate_kbps,
			fps,
			vbv_frames,
			force_idr: true,
			frame_idx: 0,
			idr_interval: gop as u64,
			name,
			closed: false,
		};
		// From here `enc`'s Drop shuts the MFT down (and joins the thread) on an error.
		started.0 = false;
		enc.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(|e| format!("mf: BEGIN_STREAMING: {e}"))?;
		enc.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(|e| format!("mf: START_OF_STREAM: {e}"))?;
		cap_dbg(&format!(
			"mf: encoder \"{}\" vendor=0x{vendor:04X} {w}x{h}@{fps} {:?}{} {} kbps input={} ltr={ltr_on} (asked rfi={})",
			enc.name,
			p.codec,
			if hdr { " HDR10 Main10" } else { "" },
			bps / 1000,
			if sysmem { "sysmem" } else { "dxgi" },
			p.rfi
		));
		Ok(enc)
	}

	/// The MFT's friendly name (e.g. "QCOM Hardware Encoder - H264").
	/// An HDR10 build (FP16 scRGB in, P010 PQ HEVC Main10 out).
	pub fn is_hdr(&self) -> bool {
		!self.hdr_conv.is_empty()
	}

	/// The picture size in the stream.
	pub(crate) fn size(&self) -> (u32, u32) {
		(self.width, self.height)
	}

	/// The capture runs on another GPU: every frame crosses over system memory.
	pub(crate) fn other_gpu(&self) -> bool {
		self.bridge.is_some()
	}

	pub fn name(&self) -> &str {
		&self.name
	}

	/// The RTP sequence numbers frame `ts` went out on (benchmarks).
	pub(crate) fn rtp_seq_range_of(&self, ts: u32) -> Option<(u16, u16)> {
		self.rtp.seq_range_of(ts)
	}

	/// Smoothed input → output time of the encoder (µs), 0 before the first output. `submit`
	/// returns right after handing the frame over, so its own duration is not the encode time.
	pub fn encode_latency_us(&self) -> u32 {
		self.shared.state.lock().unwrap().lat_ewma_us
	}

	pub fn request_idr(&mut self) {
		self.force_idr = true;
	}

	/// Live bitrate change: mean (= peak in CBR) and the VBV; the MFT applies it from the next
	/// frame — no restart, no keyframe (measured on the Qualcomm MFT: the new rate holds within
	/// the next 500 ms window).
	pub unsafe fn reconfigure_bitrate(&mut self, kbps: u32) -> Result<(), String> {
		let bps = kbps.max(300) * 1000;
		self.codec_api
			.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(bps))
			.map_err(|e| format!("mf bitrate {kbps}: {e}"))?;
		let _ = self.codec_api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &var_u32(bps));
		let _ = self.codec_api.SetValue(&CODECAPI_AVEncCommonBufferSize, &var_u32(vbv_bits(bps, self.fps, self.vbv_frames)));
		self.bitrate_kbps.store(kbps, Ordering::Relaxed);
		Ok(())
	}

	/// One tick: convert and hand the frame to the encoder. Its access unit leaves from the
	/// output thread as soon as it is encoded. Waits only for an input grant and a free surface.
	pub unsafe fn submit(&mut self, frame: &Frame, pts: i64, rtp_ts_90k: u32) -> Result<(), String> {
		if self.closed {
			return Err("submit after close".into());
		}
		// Keyframes: on request, every GOP, and one more half a second in (a client that missed
		// the first one catches it without asking). NVENC sends four in the first second; an MF
		// encoder's keyframe is ~13 frames' budget at 1080p (215 KB at 8 Mbit/s, Qualcomm HEVC)
		// and its CBR then skipped every other frame for most of a second (measured) — the
		// client's keyframe request answers on the very next frame here anyway.
		let n = self.frame_idx;
		let fast = n == (self.fps / 2).max(1) as u64;
		let key = self.force_idr || fast || n % self.idr_interval.max(1) == 0;

		// An input grant and a free surface (all in flight = the encoder is behind).
		let cap = self.surfaces.len();
		let ltr_ops = {
			let deadline = Instant::now() + INPUT_WAIT;
			let mut st = self.shared.state.lock().unwrap();
			loop {
				if let Some(e) = st.error.as_ref() {
					return Err(e.clone());
				}
				if st.done {
					return Err("mf: encoder output thread ended".into());
				}
				if st.need_input > 0 && st.inflight.len() < cap {
					break;
				}
				let left = deadline.saturating_duration_since(Instant::now());
				if left.is_zero() {
					return Err(format!(
						"mf: no encoder input slot for {} ms ({} frames in flight)",
						INPUT_WAIT.as_millis(),
						st.inflight.len()
					));
				}
				st = self.shared.cv.wait_timeout(st, left).unwrap().0;
			}
			st.need_input -= 1;
			st.ltr.as_mut().map(|l| l.before_encode(n, key)).unwrap_or_default()
		};

		// The frame must be what this build converts (FP16 for HDR10, BGRA for SDR); lib.rs
		// rebuilds on a mismatch before calling here.
		let fp16 = frame.format == windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;
		if fp16 != self.is_hdr() {
			return Err(format!("mf: frame format {:?} does not match the encoder (hdr={})", frame.format, self.is_hdr()));
		}
		let t_blt = Instant::now();
		let surface = self.next_surface;
		self.next_surface = (self.next_surface + 1) % self.surfaces.len();
		if self.is_hdr() {
			let ctx = self.context.clone();
			self.hdr_conv[surface].run(&ctx, frame.texture)?;
		} else {
			let src = match self.bridge.as_ref() {
				Some((b, w, h)) => b.hop(frame.texture, &self.context, *w, *h)?,
				None => frame.texture,
			};
			let conv = self.nv12_conv.as_mut().ok_or("mf: no NV12 converter")?;
			let (dst, view) = &mut self.surfaces[surface];
			conv.blt(src, dst, view)?;
		}
		// Send the conversion to the GPU now: recorded commands otherwise wait in this context's
		// buffer until something else flushes it, and the encoder reads the surface from its own
		// thread (Chromium flushes here too). The system-memory path flushes with its `Map`.
		if self.flush && matches!(self.input, InputMode::Dxgi) {
			self.context.Flush();
		}
		let buffer = self.input_buffer(surface)?;
		let blt_ms = t_blt.elapsed().as_millis();

		if key {
			let _ = self.codec_api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &var_u32(1));
			self.force_idr = false;
		}
		if let Some(slot) = ltr_ops.mark {
			let _ = self.codec_api.SetValue(&CODECAPI_AVEncVideoMarkLTRFrame, &var_u32(slot));
		}
		let mut recovery = None;
		if let Some(bitmap) = ltr_ops.use_bitmap {
			// Mode 1: predict this frame only from these LTR frames (later frames do not reach
			// back past it).
			if self.codec_api.SetValue(&CODECAPI_AVEncVideoUseLTRFrame, &var_u32((1 << 16) | bitmap)).is_ok() {
				recovery = Some(bitmap);
			}
		}
		self.frame_idx += 1;

		let sample = MFCreateSample().map_err(|e| e.to_string())?;
		sample.AddBuffer(&buffer).map_err(|e| e.to_string())?;
		let dur = 10_000_000i64 / self.fps as i64;
		let time = pts * dur;
		let _ = sample.SetSampleTime(time);
		let _ = sample.SetSampleDuration(dur);
		// In flight before ProcessInput: the output can be announced before it returns.
		self.shared.state.lock().unwrap().inflight.push_back(Inflight {
			sample_time: time,
			rtp_ts: rtp_ts_90k,
			frame_no: n,
			recovery,
			t_in: Instant::now(),
		});
		let t_in = Instant::now();
		if let Err(e) = self.transform.ProcessInput(0, &sample, 0) {
			let mut st = self.shared.state.lock().unwrap();
			if let Some(i) = st.inflight.iter().position(|f| f.frame_no == n) {
				st.inflight.remove(i);
			}
			return Err(format!("ProcessInput: {e}"));
		}
		let in_ms = t_in.elapsed().as_millis();
		if blt_ms + in_ms >= 100 {
			cap_dbg(&format!("mf: slow call — convert+input buffer {blt_ms} ms, ProcessInput {in_ms} ms"));
		}
		Ok(())
	}

	/// The client lost the packets `first..=last` (reported at once, while its NACK repair may
	/// still fill the hole). With long-term references the next frame predicts only from an
	/// intact LTR older than the loss and carries the recovery tag; without (or when no LTR is
	/// intact) nothing is forced — the client asks for a keyframe if its repair fails, as with
	/// NVENC (`policy::RfiPlan`). `Ok(1)` = a recovery frame is planned.
	pub unsafe fn invalidate_lost(&mut self, first: u16, last: u16) -> Result<usize, &'static str> {
		let lost = self.rtp.frames_in_seq_range(first, last);
		let mut st = self.shared.state.lock().unwrap();
		let Some(ltr) = st.ltr.as_mut() else {
			return Err("rfi off (media foundation encoder without long-term references; the client asks for a keyframe if its repair fails)");
		};
		ltr.on_loss(&lost).map(|_| 1)
	}

	pub unsafe fn flush_and_close(&mut self) {
		if self.closed {
			return;
		}
		self.closed = true;
		let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
		let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
		if let Ok(sd) = self.transform.cast::<IMFShutdown>() {
			let _ = sd.Shutdown();
		}
		// The output thread leaves on the shutdown (GetEvent fails). Bounded: one stuck in the
		// driver is detached rather than holding the capture thread.
		if let Some(t) = self.out_thread.take() {
			let t0 = Instant::now();
			while !t.is_finished() && t0.elapsed() < Duration::from_millis(500) {
				std::thread::sleep(Duration::from_millis(2));
			}
			if t.is_finished() {
				let _ = t.join();
				let _ = MFShutdown();
			}
			// else: its MFT reference keeps Media Foundation up until it returns.
		}
	}

	// ---- internals ---------------------------------------------------------------------

	/// The input buffer for surface `i`: the texture itself, or its system-memory copy.
	unsafe fn input_buffer(&mut self, i: usize) -> Result<IMFMediaBuffer, String> {
		let tex = &self.surfaces[i].0;
		match &self.input {
			InputMode::Dxgi => {
				let b = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)
					.map_err(|e| format!("MFCreateDXGISurfaceBuffer: {e}"))?;
				// A new surface buffer says it holds 0 bytes; some encoder MFTs go by that length
				// (Chromium sets it for the same reason). Best effort.
				if let Ok(max) = b.GetMaxLength() {
					let _ = b.SetCurrentLength(max);
				}
				Ok(b)
			}
			InputMode::SysMem(staging) => {
				self.context.CopyResource(staging, tex);
				let mut m = D3D11_MAPPED_SUBRESOURCE::default();
				self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut m)).map_err(|e| format!("Map: {e}"))?;
				let (w, h) = (self.width as usize, self.height as usize);
				let size = w * h * 3 / 2;
				let r = (|| -> Result<IMFMediaBuffer, String> {
					let b = MFCreateMemoryBuffer(size as u32).map_err(|e| e.to_string())?;
					let mut dst: *mut u8 = std::ptr::null_mut();
					b.Lock(&mut dst, None, None).map_err(|e| e.to_string())?;
					let src = m.pData as *const u8;
					let pitch = m.RowPitch as usize;
					// Y plane, then the interleaved UV plane (it starts `h` rows down).
					for row in 0..h + h / 2 {
						std::ptr::copy_nonoverlapping(src.add(row * pitch), dst.add(row * w), w);
					}
					let _ = b.Unlock();
					b.SetCurrentLength(size as u32).map_err(|e| e.to_string())?;
					Ok(b)
				})();
				self.context.Unmap(staging, 0);
				r
			}
		}
	}
}

impl Drop for MfEncoder {
	fn drop(&mut self) {
		unsafe { self.flush_and_close() };
		let _ = (&self.device, &self.context);
	}
}

/// Pulsar's SDR colour rule on a media type: BT.709 matrix, primaries and transfer, limited
/// (16–235) range — what the VideoProcessor writes into the NV12 (`d3d::set_sdr_colour_spaces`)
/// and what the encoder then signals in the VUI.
pub(super) const SDR_COLOUR: [(&GUID, i32); 4] = [
	(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0),
	(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0),
	(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0),
	(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0),
];

/// HDR10: BT.2020 non-constant-luminance matrix and primaries, SMPTE ST 2084 (PQ) transfer,
/// limited range — what `hdr_conv.rs` writes into the P010.
const HDR_COLOUR: [(&GUID, i32); 4] = [
	(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT2020_10.0),
	(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0),
	(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT2020.0),
	(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_2084.0),
];

/// Set a media type with the [`SDR_COLOUR`] (or [`HDR_COLOUR`]) attributes. `SetUINT32` never fails, so an MFT that
/// dislikes them rejects the WHOLE type at `set`: then the type goes again without them (the
/// conversion stays BT.709 limited, only the VUI may stay empty, which clients read as BT.709
/// limited too), so the colour tag never costs the native encoder. `Ok(true)` = tagged.
pub(super) unsafe fn set_type_with_colour(
	t: &IMFMediaType,
	what: &str,
	colour: &[(&GUID, i32); 4],
	set: impl Fn(&IMFMediaType) -> windows::core::Result<()>,
) -> Result<bool, String> {
	for (key, v) in colour {
		let _ = t.SetUINT32(*key, *v as u32);
	}
	let Err(e) = set(t) else { return Ok(true) };
	for (key, _) in colour {
		let _ = t.DeleteItem(*key);
	}
	set(t).map_err(|e2| format!("{what}: {e2} (with the colour attributes: {e})"))?;
	cap_dbg(&format!("mf: {what} rejected the colour attributes ({e}); set without them"));
	Ok(false)
}

/// VBV size in bits: `frames` frames of the mean rate.
pub(super) fn vbv_bits(bps: u32, fps: u32, frames: u32) -> u32 {
	(bps / fps.max(1)).saturating_mul(frames.max(1))
}

/// Low-latency CBR: mean = peak = `bps`, a `vbv_frames`-frame buffer (no frame may burst past
/// the link's per-frame budget), no B-frames, `gop`-frame keyframe period, low-latency mode.
pub(super) unsafe fn set_rate_control(api: &ICodecAPI, bps: u32, fps: u32, gop: u32, vbv_frames: u32, low_latency: bool) {
	let rc = std::env::var("PULSAR_MF_RC").ok().and_then(|s| s.parse::<u32>().ok()).unwrap_or(eAVEncCommonRateControlMode_CBR.0 as u32);
	let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &var_u32(rc));
	let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(bps));
	let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &var_u32(bps));
	let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &var_u32(vbv_bits(bps, fps, vbv_frames)));
	let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &var_bool(true));
	let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &var_u32(0));
	let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &var_u32(gop));
	// Speed over quality only where it is asked for (game mode); the remote desktop keeps the
	// encoder's own balance. PULSAR_MF_QVS overrides.
	let qvs = std::env::var("PULSAR_MF_QVS").ok().and_then(|s| s.parse::<u32>().ok()).map(|v| v.min(100));
	if let Some(q) = qvs.or(low_latency.then_some(0)) {
		let _ = api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &var_u32(q));
	}
	if let Some(sc) = std::env::var("PULSAR_MF_SCENARIO").ok().and_then(|s| s.parse::<u32>().ok()) {
		let _ = api.SetValue(&CODECAPI_AVScenarioInfo, &var_u32(sc));
	}
}

fn env_flag(name: &str) -> bool {
	std::env::var(name).map(|v| v == "1").unwrap_or(false)
}

pub(super) fn pack(hi: u32, lo: u32) -> u64 {
	((hi as u64) << 32) | lo as u64
}

pub(super) fn var_u32(v: u32) -> VARIANT {
	let mut var = VARIANT::default();
	unsafe {
		let inner = &mut *var.Anonymous.Anonymous;
		inner.vt = VT_UI4;
		inner.Anonymous.ulVal = v;
	}
	var
}

fn var_bool(v: bool) -> VARIANT {
	let mut var = VARIANT::default();
	unsafe {
		let inner = &mut *var.Anonymous.Anonymous;
		inner.vt = VT_BOOL;
		inner.Anonymous.boolVal = windows::Win32::Foundation::VARIANT_BOOL(if v { -1 } else { 0 });
	}
	var
}

/// The encoder's NV12 input: a render target for the VideoProcessor, and (when the driver allows
/// it) an encoder input.
pub(super) unsafe fn nv12_texture(device: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D, String> {
	for bind in [D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0, D3D11_BIND_RENDER_TARGET.0] {
		let desc = D3D11_TEXTURE2D_DESC {
			Width: w,
			Height: h,
			MipLevels: 1,
			ArraySize: 1,
			Format: DXGI_FORMAT_NV12,
			SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
			Usage: D3D11_USAGE_DEFAULT,
			BindFlags: bind as u32,
			CPUAccessFlags: 0,
			MiscFlags: 0,
		};
		let mut t = None;
		if device.CreateTexture2D(&desc, None, Some(&mut t)).is_ok() {
			if let Some(t) = t {
				return Ok(t);
			}
		}
	}
	Err("mf: NV12 texture".into())
}

/// The encoder's P010 input (HDR10): a render target for the scRGB → PQ shader passes, and
/// (when the driver allows it) an encoder input.
unsafe fn p010_texture(device: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D, String> {
	for bind in [D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0, D3D11_BIND_RENDER_TARGET.0] {
		let desc = D3D11_TEXTURE2D_DESC {
			Width: w,
			Height: h,
			MipLevels: 1,
			ArraySize: 1,
			Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_P010,
			SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
			Usage: D3D11_USAGE_DEFAULT,
			BindFlags: bind as u32,
			CPUAccessFlags: 0,
			MiscFlags: 0,
		};
		let mut t = None;
		if device.CreateTexture2D(&desc, None, Some(&mut t)).is_ok() {
			if let Some(t) = t {
				return Ok(t);
			}
		}
	}
	Err("mf: P010 texture".into())
}

/// CPU-readable NV12 copy for an MFT that only takes system memory.
pub(super) unsafe fn staging_texture(device: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D, String> {
	let desc = D3D11_TEXTURE2D_DESC {
		Width: w,
		Height: h,
		MipLevels: 1,
		ArraySize: 1,
		Format: DXGI_FORMAT_NV12,
		SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
		Usage: D3D11_USAGE_STAGING,
		BindFlags: 0,
		CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
		MiscFlags: 0,
	};
	let mut t = None;
	device.CreateTexture2D(&desc, None, Some(&mut t)).map_err(|e| format!("mf: NV12 staging: {e}"))?;
	t.ok_or_else(|| "mf: NV12 staging".into())
}

/// The access unit already carries its parameter sets (H.264 SPS / HEVC VPS or SPS).
fn has_parameter_sets(au: &[u8], codec: Codec) -> bool {
	let mut i = 0;
	while i + 3 < au.len() {
		if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
			let b = au[i + 3];
			let hit = match codec {
				Codec::H264 => b & 0x1f == 7,
				_ => matches!((b >> 1) & 0x3f, 32 | 33),
			};
			if hit {
				return true;
			}
			i += 3;
		} else {
			i += 1;
		}
	}
	false
}

#[cfg(test)]
mod tests {
	use super::*;
	use windows::Win32::Foundation::HMODULE;
	use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
	use windows::Win32::Graphics::Direct3D11::{
		D3D11CreateDevice, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
		D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
	};
	use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

	/// Colour bars through the display GPU's real MF encoder (the Snapdragon / ARM64 host's
	/// native path): the media type must take the BT.709 colour attributes or fall back
	/// without them (never fail the encoder), and with `PULSAR_TEST_FFMPEG=<ffmpeg>` the
	/// encoded bars are decoded and must be BT.709 limited (red Y 63, not BT.601's 81), the
	/// VUI must not name another matrix. Skips without a hardware encoder MFT.
	/// Measured 2026-11-15 on the Snapdragon laptop's "QCOM Hardware Encoder" (H.264 + HEVC):
	/// attributes taken, VUI `tv, bt709`, bars within 4 codes; 2026-12-22 on AMD Vega (H.264 +
	/// HEVC): attributes taken, no matrix in the VUI, bars within 4 codes. The access units are read from
	/// the output thread's test tap (`State::tap`).
	#[test]
	fn mf_encoder_bars_are_bt709_limited() {
		let bars: [([u8; 3], [u8; 3]); 5] = [
			([255, 0, 0], [63, 102, 240]),
			([0, 255, 0], [173, 42, 26]),
			([0, 0, 255], [32, 240, 118]),
			([255, 255, 255], [235, 128, 128]),
			([0, 0, 0], [16, 128, 128]),
		];
		let (bw, h) = (64u32, 128u32);
		let w = bw * bars.len() as u32;
		// SAFETY: D3D11 / MF calls on a device and encoder owned by this test; buffers outlive
		// the calls.
		unsafe {
			let (mut dev, mut ctx) = (None, None);
			if D3D11CreateDevice(
				None,
				D3D_DRIVER_TYPE_HARDWARE,
				HMODULE::default(),
				D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
				Some(&[D3D_FEATURE_LEVEL_11_0]),
				D3D11_SDK_VERSION,
				Some(&mut dev),
				None,
				Some(&mut ctx),
			)
			.is_err()
			{
				eprintln!("no D3D11 video device: skipped");
				return;
			}
			let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
			for codec in [Codec::H264, Codec::H265] {
				bars_through(&dev, &ctx, codec, &bars, bw, h, w);
			}
		}
	}

	/// HDR10 (Main10 from P010) builds on this machine's MF HEVC encoder, or says why not.
	#[test]
	fn mf_hdr10_encoder_builds() {
		// SAFETY: D3D11 / MF calls on a device and encoder owned by this test.
		unsafe {
			let (mut dev, mut ctx) = (None, None);
			if D3D11CreateDevice(
				None,
				D3D_DRIVER_TYPE_HARDWARE,
				HMODULE::default(),
				D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
				Some(&[D3D_FEATURE_LEVEL_11_0]),
				D3D11_SDK_VERSION,
				Some(&mut dev),
				None,
				Some(&mut ctx),
			)
			.is_err()
			{
				eprintln!("no D3D11 video device: skipped");
				return;
			}
			let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
			for (fps, hdr) in [(120u32, false), (120, true), (60, true)] {
				let p = super::super::EncParams {
					width: 1920,
					height: 1080,
					capture_width: 1920,
					capture_height: 1080,
					fps,
					bitrate_kbps: 25000,
					dest: "rtp://127.0.0.1:9".into(),
					codec: Codec::H265,
					low_latency: true,
					intra_refresh: false,
					rotation: 0,
					rfi: true,
					hdr: hdr.then(crate::hdr::HdrMeta::default),
					yuv444: false,
				};
				match MfEncoder::new(&dev, &ctx, &p) {
					Ok(e) => eprintln!("fps {fps} hdr {hdr}: built {} (hdr {})", e.name(), e.is_hdr()),
					Err(e) => eprintln!("fps {fps} hdr {hdr}: {e}"),
				}
			}
		}
	}

	unsafe fn bars_through(
		dev: &ID3D11Device,
		ctx: &ID3D11DeviceContext,
		codec: Codec,
		bars: &[([u8; 3], [u8; 3]); 5],
		bw: u32,
		h: u32,
		w: u32,
	) {
		{
			let p = super::super::EncParams {
				width: w,
				height: h,
				capture_width: w,
				capture_height: h,
				fps: 30,
				bitrate_kbps: 8000,
				dest: "rtp://127.0.0.1:9".into(),
				codec,
				low_latency: true,
				intra_refresh: false,
				rotation: 0,
				rfi: false,
				hdr: None,
				yuv444: false,
			};
			let mut enc = match MfEncoder::new(dev, ctx, &p) {
				Ok(e) => e,
				Err(e) => {
					eprintln!("no MF hardware {codec:?} encoder here: {e}: skipped");
					return;
				}
			};
			let tagged = enc
				.transform
				.GetOutputCurrentType(0)
				.and_then(|t| t.GetUINT32(&MF_MT_YUV_MATRIX))
				.map(|m| m == MFVideoTransferMatrix_BT709.0 as u32)
				.unwrap_or(false);
			eprintln!("{codec:?}: MF output type keeps MF_MT_YUV_MATRIX BT.709: {tagged}");
			let mut px = Vec::with_capacity((w * h * 4) as usize);
			for _ in 0..h {
				for (rgb, _) in bars.iter() {
					for _ in 0..bw {
						px.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
					}
				}
			}
			let desc = D3D11_TEXTURE2D_DESC {
				Width: w,
				Height: h,
				MipLevels: 1,
				ArraySize: 1,
				Format: DXGI_FORMAT_B8G8R8A8_UNORM,
				SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
				Usage: D3D11_USAGE_DEFAULT,
				BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
				CPUAccessFlags: 0,
				MiscFlags: 0,
			};
			let init = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr().cast(), SysMemPitch: w * 4, SysMemSlicePitch: 0 };
			let mut src = None;
			dev.CreateTexture2D(&desc, Some(&init), Some(&mut src)).unwrap();
			let src = src.unwrap();
			for pts in 0..10 {
				let frame = crate::Frame {
					texture: &src,
					format: DXGI_FORMAT_B8G8R8A8_UNORM,
					width: w,
					height: h,
					is_new: true,
					force_idr: false,
					present_ns: 0,
				};
				enc.submit(&frame, pts, (pts as u32) * 3000).unwrap();
			}
			// Every frame out of the encoder (bounded), then close.
			let t0 = Instant::now();
			while !enc.shared.state.lock().unwrap().inflight.is_empty() && t0.elapsed() < Duration::from_secs(5) {
				std::thread::sleep(Duration::from_millis(5));
			}
			let stream = std::mem::take(&mut enc.shared.state.lock().unwrap().tap);
			enc.flush_and_close();
			assert!(has_parameter_sets(&stream, codec), "{codec:?}: no parameter sets in {} bytes", stream.len());
			let Ok(ffmpeg) = std::env::var("PULSAR_TEST_FFMPEG") else {
				eprintln!("PULSAR_TEST_FFMPEG not set: decode check skipped");
				return;
			};
			let dir = std::env::temp_dir().join(format!("pulsar-mf-colour-{}-{codec:?}", std::process::id()));
			std::fs::create_dir_all(&dir).unwrap();
			let file = dir.join(if codec == Codec::H264 { "bars.h264" } else { "bars.hevc" });
			std::fs::write(&file, &stream).unwrap();
			let dec = std::process::Command::new(&ffmpeg)
				.args(["-hide_banner", "-loglevel", "error", "-i"])
				.arg(&file)
				.args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "yuv420p", "-"])
				.output()
				.unwrap();
			assert!(dec.status.success(), "decode: {}", String::from_utf8_lossy(&dec.stderr));
			let info = std::process::Command::new(&ffmpeg).args(["-hide_banner", "-i"]).arg(&file).output().unwrap();
			let info = String::from_utf8_lossy(&info.stderr).into_owned();
			let _ = std::fs::remove_dir_all(&dir);
			let px = &dec.stdout;
			let (w, h) = (w as usize, h as usize);
			assert_eq!(px.len(), w * h * 3 / 2);
			for (i, (_, want)) in bars.iter().enumerate() {
				let x = i * bw as usize + bw as usize / 2;
				let y = h / 2;
				let got = [px[y * w + x], px[w * h + (y / 2) * (w / 2) + x / 2], px[w * h * 5 / 4 + (y / 2) * (w / 2) + x / 2]];
				let near = got.iter().zip(want).all(|(a, b)| a.abs_diff(*b) <= 4);
				assert!(near, "{codec:?} bar {i}: got {got:?}, BT.709 limited {want:?}");
			}
			eprintln!("{}", info.lines().find(|l| l.contains("Video:")).unwrap_or(""));
			// AMD's encoder takes the attributes but writes no colour description: limited range and
			// nothing else in the VUI (H.264), or only the transfer (HEVC). Decoders read an HD
			// picture without one as BT.709. Another matrix would be wrong.
			if tagged {
				assert!(info.contains("(tv"), "{codec:?}: VUI not limited range: {info}");
				for other in ["smpte170m", "bt470bg", "fcc", "bt2020"] {
					assert!(!info.contains(other), "{codec:?}: VUI names {other}: {info}");
				}
			}
		}
	}
}
