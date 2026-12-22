//! Microsoft's software H.264 encoder MFT ("H264 Encoder MFT"): the encoder of last resort
//! (`NativeEncoder::MfSoftware`) for a host whose GPUs encode nothing — a virtual machine, a
//! GeForce without NVENC silicon, a GPU driver that failed. H.264 Main, 8-bit 4:2:0, on the CPU.
//!
//! ```text
//!   capture BGRA (DXGI / WGC texture)
//!     │ capture thread: VideoProcessor → NV12 → read back    (no video device: BGRA read back
//!     ▼                                                        and converted on the CPU)
//!   NV12 in system memory
//!     │ worker thread: ProcessInput → ProcessOutput (synchronous MFT, low-latency mode, CBR)
//!     ▼
//!   Annex-B (+ parameter sets on keyframes) → RtpEgress
//! ```
//!
//! The encode runs on its own thread, a little above normal priority, not on the capture thread:
//! that one is TIME_CRITICAL, and a CPU encoder there would starve the host's desktop. One frame
//! is in the encoder at a time. A tick that finds it busy waits up to a frame interval, then is
//! skipped: a slow CPU costs frame rate, not a growing delay. A static screen is encoded again
//! every tick, so the newest picture always gets through.
//!
//! Live bitrate (`AVEncCommonMeanBitRate`) and keyframes on request (`AVEncVideoForceKeyFrame`)
//! work as in `mf.rs`. No reference invalidation: the client asks for a keyframe when its repair
//! fails. [`limits`] bounds size and frame rate to what a CPU can keep up with.
//!
//! Run on Windows 11 x64 (Ryzen with Vega, 2026-12-22): 1080p30 and 762p60 hold their frame rate at
//! 6-9 ms and 70-80 % of one core. The encoder writes no colour description and no range flag;
//! `vui.rs` adds them (BT.709 limited) to the SPS of every keyframe.
//!
//! Knobs: `PULSAR_MF_SOFTWARE=0` (not offered), `PULSAR_MF_SW_CPU_CONVERT=1` (convert on the
//! CPU), `PULSAR_MF_VBV_FRAMES`, `PULSAR_MF_RC`, `PULSAR_MF_QVS`, `PULSAR_IDR_SEC`.
#![cfg(windows)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::*;

use super::mf::{
	nv12_texture, pack, set_rate_control, set_type_with_colour, staging_texture, take_output, var_u32, vbv_bits,
	with_parameter_sets, SDR_COLOUR,
};
use super::nv12_conv::{bgra_to_nv12, Bgra, Nv12Converter};
use super::{cap_dbg, mf_probe};
use crate::rtp::RtpEgress;
use crate::{Codec, Frame};

/// The encoder's start (MFT activation + type negotiation) must fit the capture's 3 s handshake.
const START_WAIT: Duration = Duration::from_secs(2);
/// A frame inside the encoder for this long = the encoder hangs: submits fail from then on.
const STUCK: Duration = Duration::from_secs(2);
/// Largest picture (long side x short side) and pixel rate (1080p30; 720p60 is just below).
const MAX_LONG: u32 = 1920;
const MAX_SHORT: u32 = 1080;
const MAX_PIXEL_RATE: u64 = 1920 * 1080 * 30;
const MAX_FPS: u32 = 60;
/// Below this frame rate the picture shrinks instead.
const MIN_FPS: u32 = 30;

/// The size and frame rate the software encoder streams for a `width` x `height` @ `fps`
/// request: within 1920x1080 (either orientation), 60 fps, and the pixel rate of 1080p30. Over
/// that rate, `low_latency` (game mode) keeps the frame rate and shrinks the picture; otherwise
/// the frame rate drops, down to 30, and the text stays sharp. Aspect kept, sizes even.
pub fn limits(width: u32, height: u32, fps: u32, low_latency: bool) -> (u32, u32, u32) {
	let (w, h) = (width.max(2) as f64, height.max(2) as f64);
	let mut fps = fps.clamp(1, MAX_FPS);
	let mut scale = (MAX_LONG as f64 / w.max(h)).min(MAX_SHORT as f64 / w.min(h)).min(1.0);
	let pixels = w * h * scale * scale;
	if !low_latency && pixels * fps as f64 > MAX_PIXEL_RATE as f64 {
		fps = ((MAX_PIXEL_RATE as f64 / pixels) as u32).clamp(MIN_FPS.min(fps), fps);
	}
	let rate = pixels * fps as f64;
	if rate > MAX_PIXEL_RATE as f64 {
		scale *= (MAX_PIXEL_RATE as f64 / rate).sqrt();
	}
	let even = |v: f64| ((v * scale + 1e-6) as u32 & !1).max(2);
	(even(w), even(h), fps)
}

/// One NV12 picture for the worker.
struct Job {
	nv12: Vec<u8>,
	key: bool,
	time: i64,
	rtp_ts: u32,
	handed: Instant,
}

#[derive(Default)]
struct State {
	job: Option<Job>,
	/// Since when a frame is with the worker (queued or being encoded).
	busy: Option<Instant>,
	/// A bitrate to apply before the next frame (kbps).
	kbps: Option<u32>,
	close: bool,
	/// The encoder failed: every later submit fails with this.
	error: Option<String>,
	/// The last job's buffer, to fill again.
	spare: Vec<u8>,
	/// EWMA of the hand-over → sent time (µs).
	lat_ewma_us: u32,
	/// Tests: every access unit, concatenated.
	#[cfg(test)]
	tap: Vec<u8>,
}

struct Shared {
	state: Mutex<State>,
	cv: Condvar,
}

impl Shared {
	fn lock(&self) -> MutexGuard<'_, State> {
		self.state.lock().unwrap_or_else(|e| e.into_inner())
	}
}

/// What the worker needs to start.
struct WorkerConfig {
	width: u32,
	height: u32,
	fps: u32,
	kbps: u32,
	gop: u32,
	/// `None` in the encoder's own test (the access units go to `State::tap` only).
	rtp: Option<Arc<RtpEgress>>,
}

/// The encoding thread; every Media Foundation call of this encoder happens on it.
struct Worker {
	shared: Arc<Shared>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl Worker {
	fn start(cfg: WorkerConfig) -> Result<Self, String> {
		let shared = Arc::new(Shared { state: Mutex::new(State::default()), cv: Condvar::new() });
		let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
		let sh = shared.clone();
		let thread = std::thread::Builder::new()
			.name("pulsar-mf-software".into())
			.spawn(move || unsafe {
				use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
				use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
				let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
				let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
				if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
					let _ = tx.send(Err(format!("MFStartup: {e}")));
					return;
				}
				match Mft::open(&cfg) {
					Ok(mft) => {
						let _ = tx.send(Ok(()));
						mft.run(&sh);
					}
					Err(e) => {
						let _ = tx.send(Err(e));
					}
				}
				let _ = MFShutdown();
			})
			.map_err(|e| format!("software encoder thread: {e}"))?;
		let w = Worker { shared, thread: Some(thread) };
		match rx.recv_timeout(START_WAIT) {
			Ok(Ok(())) => Ok(w),
			Ok(Err(e)) => Err(e),
			Err(_) => Err("software encoder did not start in time".into()),
		}
	}

	/// Wait up to `wait` for the encoder to take a frame. `Ok(None)` = still busy.
	fn slot(&self, wait: Duration) -> Result<Option<MutexGuard<'_, State>>, String> {
		let deadline = Instant::now() + wait;
		let mut st = self.shared.lock();
		loop {
			if let Some(e) = &st.error {
				return Err(e.clone());
			}
			if self.thread.as_ref().is_none_or(|t| t.is_finished()) {
				return Err("software encoder thread ended".into());
			}
			let Some(since) = st.busy else { return Ok(Some(st)) };
			if since.elapsed() > STUCK {
				return Err(format!("software encoder stuck on one frame for {} ms", since.elapsed().as_millis()));
			}
			let left = deadline.saturating_duration_since(Instant::now());
			if left.is_zero() {
				return Ok(None);
			}
			st = self.shared.cv.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
		}
	}

	/// Hand a frame over; only after [`slot`](Self::slot) said the encoder is free.
	fn push(&self, job: Job) {
		let mut st = self.shared.lock();
		st.busy = Some(job.handed);
		st.job = Some(job);
		drop(st);
		self.shared.cv.notify_all();
	}
}

impl Drop for Worker {
	fn drop(&mut self) {
		self.shared.lock().close = true;
		self.shared.cv.notify_all();
		// Bounded: a hung encoder is left behind (it owns everything it uses).
		if let Some(t) = self.thread.take() {
			let t0 = Instant::now();
			while !t.is_finished() && t0.elapsed() < Duration::from_millis(500) {
				std::thread::sleep(Duration::from_millis(2));
			}
			if t.is_finished() {
				let _ = t.join();
			}
		}
	}
}

/// The encoder MFT on the worker thread.
struct Mft {
	transform: IMFTransform,
	api: ICodecAPI,
	provides_samples: bool,
	out_size: u32,
	seq_header: Vec<u8>,
	/// (sample time, RTP timestamp, hand-over) of the frames inside the encoder.
	inflight: VecDeque<(i64, u32, Instant)>,
	fps: u32,
	vbv_frames: u32,
	rtp: Option<Arc<RtpEgress>>,
}

impl Mft {
	unsafe fn open(cfg: &WorkerConfig) -> Result<Self, String> {
		let mft = mf_probe::software_h264_mft().ok_or("no Microsoft software H.264 encoder on this Windows")?;
		let transform: IMFTransform = mft.activate.ActivateObject().map_err(|e| format!("software encoder: {e}"))?;
		if let Ok(a) = transform.GetAttributes() {
			let _ = a.SetUINT32(&MF_LOW_LATENCY, 1);
		}
		let api: ICodecAPI = transform.cast().map_err(|e| format!("ICodecAPI: {e}"))?;
		let bps = cfg.kbps.max(300) * 1000;
		// A quarter of a second of buffer: with the hardware path's one-frame VBV a keyframe
		// would be starved or followed by skipped frames. The RTP pacer spreads the burst.
		let vbv_frames = std::env::var("PULSAR_MF_VBV_FRAMES")
			.ok()
			.and_then(|s| s.parse::<u32>().ok())
			.filter(|&v| v > 0)
			.unwrap_or((cfg.fps / 4).max(1));
		// Fastest setting always (QualityVsSpeed 0): the CPU is the bottleneck.
		set_rate_control(&api, bps, cfg.fps, cfg.gop, vbv_frames, true);

		let video_type = |subtype: &windows::core::GUID| -> windows::core::Result<IMFMediaType> {
			let t = MFCreateMediaType()?;
			t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
			t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
			t.SetUINT64(&MF_MT_FRAME_SIZE, pack(cfg.width, cfg.height))?;
			t.SetUINT64(&MF_MT_FRAME_RATE, pack(cfg.fps, 1))?;
			t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
			t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
			Ok(t)
		};
		let out = video_type(&MFVideoFormat_H264).map_err(|e| e.to_string())?;
		out.SetUINT32(&MF_MT_AVG_BITRATE, bps).map_err(|e| e.to_string())?;
		out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32).map_err(|e| e.to_string())?;
		set_type_with_colour(&out, "SetOutputType (software)", &SDR_COLOUR, |t| transform.SetOutputType(0, t, 0))?;
		let inp = video_type(&MFVideoFormat_NV12).map_err(|e| e.to_string())?;
		set_type_with_colour(&inp, "SetInputType (software)", &SDR_COLOUR, |t| transform.SetInputType(0, t, 0))?;
		// Again with the types set (see `mf.rs`).
		set_rate_control(&api, bps, cfg.fps, cfg.gop, vbv_frames, true);
		let info = transform.GetOutputStreamInfo(0).map_err(|e| format!("GetOutputStreamInfo: {e}"))?;
		transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(|e| format!("BEGIN_STREAMING: {e}"))?;
		transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(|e| format!("START_OF_STREAM: {e}"))?;
		Ok(Mft {
			transform,
			api,
			provides_samples: info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0,
			out_size: info.cbSize.max(1 << 20),
			seq_header: Vec::new(),
			inflight: VecDeque::new(),
			fps: cfg.fps,
			vbv_frames,
			rtp: cfg.rtp.clone(),
		})
	}

	/// Encode jobs until the encoder is closed or fails.
	unsafe fn run(mut self, shared: &Shared) {
		loop {
			let (job, kbps) = {
				let mut st = shared.lock();
				loop {
					if st.close {
						drop(st);
						let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
						let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
						return;
					}
					if let Some(j) = st.job.take() {
						break (j, st.kbps.take());
					}
					st = shared.cv.wait(st).unwrap_or_else(|e| e.into_inner());
				}
			};
			if let Some(k) = kbps {
				self.set_bitrate(k);
			}
			let r = self.encode(&job, shared);
			let mut st = shared.lock();
			st.spare = job.nv12;
			st.busy = None;
			let failed = r.is_err();
			if let Err(e) = r {
				cap_dbg(&format!("mf software: {e}"));
				st.error = Some(e);
			}
			drop(st);
			shared.cv.notify_all();
			if failed {
				return;
			}
		}
	}

	unsafe fn set_bitrate(&self, kbps: u32) {
		let bps = kbps.max(300) * 1000;
		if let Err(e) = self.api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(bps)) {
			cap_dbg(&format!("mf software: bitrate {kbps} kbps refused: {e}"));
			return;
		}
		let _ = self.api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &var_u32(bps));
		let _ = self.api.SetValue(&CODECAPI_AVEncCommonBufferSize, &var_u32(vbv_bits(bps, self.fps, self.vbv_frames)));
	}

	unsafe fn encode(&mut self, job: &Job, shared: &Shared) -> Result<(), String> {
		if job.key {
			let _ = self.api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &var_u32(1));
		}
		let size = job.nv12.len();
		let buf = MFCreateMemoryBuffer(size as u32).map_err(|e| e.to_string())?;
		let mut dst: *mut u8 = std::ptr::null_mut();
		buf.Lock(&mut dst, None, None).map_err(|e| e.to_string())?;
		std::ptr::copy_nonoverlapping(job.nv12.as_ptr(), dst, size);
		let _ = buf.Unlock();
		buf.SetCurrentLength(size as u32).map_err(|e| e.to_string())?;
		let sample = MFCreateSample().map_err(|e| e.to_string())?;
		sample.AddBuffer(&buf).map_err(|e| e.to_string())?;
		let _ = sample.SetSampleTime(job.time);
		let _ = sample.SetSampleDuration(10_000_000 / self.fps.max(1) as i64);
		self.inflight.push_back((job.time, job.rtp_ts, job.handed));
		match self.transform.ProcessInput(0, &sample, 0) {
			Ok(()) => {}
			// An output is still waiting: take it, then the input fits.
			Err(e) if e.code() == MF_E_NOTACCEPTING => {
				self.drain(shared)?;
				self.transform.ProcessInput(0, &sample, 0).map_err(|e| format!("ProcessInput: {e}"))?;
			}
			Err(e) => return Err(format!("ProcessInput: {e}")),
		}
		self.drain(shared)
	}

	/// Send every access unit the encoder has ready.
	unsafe fn drain(&mut self, shared: &Shared) -> Result<(), String> {
		while let Some((mut au, key, time)) =
			take_output(&self.transform, self.provides_samples, self.out_size, &mut self.seq_header)?
		{
			let at = self.inflight.iter().position(|f| f.0 == time).unwrap_or(0);
			if self.inflight.is_empty() {
				continue;
			}
			let Some((_, rtp_ts, handed)) = self.inflight.drain(..=at).last() else { continue };
			if au.is_empty() {
				continue; // skipped by the rate control
			}
			if key {
				au = with_parameter_sets(&self.transform, Codec::H264, au, &mut self.seq_header);
				#[cfg(test)]
				crate::vui::tests::keep_keyframe("mf-software", Codec::H264, &au);
				au = crate::vui::complete_sdr_colour(Codec::H264, au);
			}
			super::submit::dump_bitstream(&au);
			if let Some(rtp) = &self.rtp {
				rtp.send_access_unit(&au, rtp_ts);
			}
			let us = handed.elapsed().as_micros().min(u32::MAX as u128) as u32;
			let mut st = shared.lock();
			st.lat_ewma_us = if st.lat_ewma_us == 0 { us } else { st.lat_ewma_us / 8 * 7 + us / 8 };
			#[cfg(test)]
			st.tap.extend_from_slice(&au);
		}
		Ok(())
	}
}

/// How a captured frame becomes NV12 in system memory.
enum Convert {
	/// VideoProcessor into `nv12`, read back through `staging`.
	Gpu { conv: Nv12Converter, nv12: ID3D11Texture2D, view: Option<ID3D11VideoProcessorOutputView>, staging: ID3D11Texture2D },
	/// BGRA read back through `staging` (made for the first frame: texture, width, height),
	/// converted by `bgra_to_nv12`.
	Cpu { staging: Option<(ID3D11Texture2D, u32, u32)> },
}

/// The software encoder of one capture; lives on the capture thread.
pub struct SwEncoder {
	worker: Option<Worker>,
	device: ID3D11Device,
	context: ID3D11DeviceContext,
	convert: Convert,
	width: u32,
	height: u32,
	rotation: u32,
	fps: u32,
	bitrate_kbps: Arc<AtomicU32>,
	force_idr: bool,
	frame_idx: u64,
	idr_interval: u64,
	skipped: u64,
	logged: Instant,
}

impl SwEncoder {
	/// `p` should already be within [`limits`] (the capture thread applies them).
	pub unsafe fn new(device: &ID3D11Device, context: &ID3D11DeviceContext, p: &super::EncParams) -> Result<Self, String> {
		if p.codec != Codec::H264 {
			return Err(format!("mf software: H.264 only (asked {:?})", p.codec));
		}
		if p.hdr.is_some() {
			return Err("mf software: no HDR".into());
		}
		let (pw, ph) = (p.width.max(2) & !1, p.height.max(2) & !1);
		let (w, h) = if p.rotation == 90 || p.rotation == 270 { (ph, pw) } else { (pw, ph) };
		let cap_w = if p.capture_width >= 2 { p.capture_width & !1 } else { w };
		let cap_h = if p.capture_height >= 2 { p.capture_height & !1 } else { h };
		let fps = p.fps.max(1);
		let idr_sec = std::env::var("PULSAR_IDR_SEC").ok().and_then(|s| s.parse::<u32>().ok()).filter(|&v| v > 0).unwrap_or(10);
		let gop = fps.saturating_mul(idr_sec).max(1);

		let gpu = || -> Result<Convert, String> {
			if std::env::var("PULSAR_MF_SW_CPU_CONVERT").is_ok_and(|v| v == "1") {
				return Err("PULSAR_MF_SW_CPU_CONVERT=1".into());
			}
			Ok(Convert::Gpu {
				conv: Nv12Converter::new(device, context, (cap_w, cap_h), (w, h), p.rotation)?,
				nv12: nv12_texture(device, w, h)?,
				view: None,
				staging: staging_texture(device, w, h)?,
			})
		};
		let convert = gpu().unwrap_or_else(|e| {
			cap_dbg(&format!("mf software: colour conversion on the CPU ({e})"));
			Convert::Cpu { staging: None }
		});

		let bitrate_kbps = Arc::new(AtomicU32::new(p.bitrate_kbps.max(1)));
		let dest = super::d3d::parse_rtp_dest(&p.dest)?;
		let rtp = Arc::new(RtpEgress::spawn(dest, p.codec, fps, bitrate_kbps.clone()).map_err(|e| format!("rtp: {e}"))?);
		let worker =
			Worker::start(WorkerConfig { width: w, height: h, fps, kbps: p.bitrate_kbps, gop, rtp: Some(rtp) })?;
		cap_dbg(&format!(
			"mf software: H.264 {w}x{h}@{fps} {} kbps, conversion on the {}",
			p.bitrate_kbps,
			if matches!(convert, Convert::Gpu { .. }) { "GPU" } else { "CPU" }
		));
		Ok(SwEncoder {
			worker: Some(worker),
			device: device.clone(),
			context: context.clone(),
			convert,
			width: w,
			height: h,
			rotation: p.rotation,
			fps,
			bitrate_kbps,
			force_idr: true,
			frame_idx: 0,
			idr_interval: gop as u64,
			skipped: 0,
			logged: Instant::now(),
		})
	}

	/// Smoothed hand-over → sent time (µs), 0 before the first output.
	pub fn encode_latency_us(&self) -> u32 {
		self.worker.as_ref().map(|w| w.shared.lock().lat_ewma_us).unwrap_or(0)
	}

	pub fn request_idr(&mut self) {
		self.force_idr = true;
	}

	/// Live bitrate change, applied before the next frame.
	pub fn reconfigure_bitrate(&mut self, kbps: u32) -> Result<(), String> {
		let w = self.worker.as_ref().ok_or("mf software: closed")?;
		w.shared.lock().kbps = Some(kbps);
		self.bitrate_kbps.store(kbps.max(1), Ordering::Relaxed);
		Ok(())
	}

	/// One tick: convert the frame and hand it to the encoding thread. A tick the encoder is too
	/// busy for is skipped (`Ok`); a keyframe due on it goes on the next one.
	pub unsafe fn submit(&mut self, frame: &Frame, pts: i64, rtp_ts_90k: u32) -> Result<(), String> {
		if frame.format != DXGI_FORMAT_B8G8R8A8_UNORM {
			return Err(format!("mf software: frame format {:?} (BGRA only)", frame.format));
		}
		let worker = self.worker.as_ref().ok_or("submit after close")?;
		let interval = Duration::from_nanos(1_000_000_000 / self.fps as u64);
		let mut nv12 = match worker.slot(interval)? {
			Some(mut st) => std::mem::take(&mut st.spare),
			None => {
				self.skipped += 1;
				return Ok(());
			}
		};
		if let Err(e) = self.read_nv12(frame.texture, &mut nv12) {
			if !matches!(self.convert, Convert::Gpu { .. }) {
				return Err(e);
			}
			cap_dbg(&format!("mf software: GPU conversion failed ({e}), on the CPU from now on"));
			self.convert = Convert::Cpu { staging: None };
			self.read_nv12(frame.texture, &mut nv12)?;
		}
		// Keyframes: on request, every GOP, and one half a second in (as `mf.rs`).
		let n = self.frame_idx;
		let key = self.force_idr || n == (self.fps / 2).max(1) as u64 || n % self.idr_interval == 0;
		self.force_idr = false;
		self.frame_idx += 1;
		let time = pts * (10_000_000 / self.fps as i64);
		if let Some(w) = &self.worker {
			w.push(Job { nv12, key, time, rtp_ts: rtp_ts_90k, handed: Instant::now() });
		}
		if self.logged.elapsed() >= Duration::from_secs(5) {
			self.logged = Instant::now();
			cap_dbg(&format!(
				"mf software: encode ~{} us, {} frames sent to the encoder, {} ticks skipped",
				self.encode_latency_us(),
				self.frame_idx,
				self.skipped
			));
		}
		Ok(())
	}

	pub fn flush_and_close(&mut self) {
		self.worker = None;
	}

	/// The captured texture as tightly packed NV12 of the encode size.
	unsafe fn read_nv12(&mut self, src: &ID3D11Texture2D, out: &mut Vec<u8>) -> Result<(), String> {
		let (w, h) = (self.width as usize, self.height as usize);
		match &mut self.convert {
			Convert::Gpu { conv, nv12, view, staging } => {
				conv.blt(src, nv12, view)?;
				self.context.CopyResource(&*staging, &*nv12);
				out.resize(w * h * 3 / 2, 0);
				with_mapped(&self.context, staging, |data, pitch| {
					// Y plane, then the interleaved UV plane (it starts `h` rows down).
					for (row, line) in out.chunks_exact_mut(w).enumerate() {
						std::ptr::copy_nonoverlapping(data.add(row * pitch), line.as_mut_ptr(), w);
					}
				})
			}
			Convert::Cpu { staging } => {
				let mut d = D3D11_TEXTURE2D_DESC::default();
				src.GetDesc(&mut d);
				if staging.as_ref().is_none_or(|(_, sw, sh)| (*sw, *sh) != (d.Width, d.Height)) {
					*staging = Some((bgra_staging(&self.device, d.Width, d.Height)?, d.Width, d.Height));
				}
				let Some((tex, _, _)) = staging.as_ref() else { return Err("no BGRA staging texture".into()) };
				self.context.CopyResource(tex, src);
				let (sw, sh, rotation) = (d.Width as usize, d.Height as usize, self.rotation);
				with_mapped(&self.context, tex, |data, pitch| {
					let data = std::slice::from_raw_parts(data, pitch * (sh - 1) + sw * 4);
					bgra_to_nv12(Bgra { data, pitch, width: sw, height: sh }, rotation, out, w, h);
				})
			}
		}
	}
}

/// Run `f(data, row pitch)` on a mapped staging texture (waits for the GPU's copy into it).
unsafe fn with_mapped(context: &ID3D11DeviceContext, tex: &ID3D11Texture2D, f: impl FnOnce(*const u8, usize)) -> Result<(), String> {
	let mut m = D3D11_MAPPED_SUBRESOURCE::default();
	context.Map(tex, 0, D3D11_MAP_READ, 0, Some(&mut m)).map_err(|e| format!("Map: {e}"))?;
	f(m.pData as *const u8, m.RowPitch as usize);
	context.Unmap(tex, 0);
	Ok(())
}

unsafe fn bgra_staging(device: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D, String> {
	let desc = D3D11_TEXTURE2D_DESC {
		Width: w,
		Height: h,
		MipLevels: 1,
		ArraySize: 1,
		Format: DXGI_FORMAT_B8G8R8A8_UNORM,
		SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
		Usage: D3D11_USAGE_STAGING,
		BindFlags: 0,
		CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
		MiscFlags: 0,
	};
	let mut t = None;
	device.CreateTexture2D(&desc, None, Some(&mut t)).map_err(|e| format!("mf software: BGRA staging: {e}"))?;
	t.ok_or_else(|| "mf software: BGRA staging".into())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn limits_bound_a_cpu_encoder() {
		// Within the budget: untouched.
		assert_eq!(limits(1920, 1080, 30, false), (1920, 1080, 30));
		assert_eq!(limits(1280, 720, 60, true), (1280, 720, 60));
		// Remote desktop: the picture stays, the frame rate drops.
		assert_eq!(limits(1920, 1080, 120, false), (1920, 1080, 30));
		assert_eq!(limits(1280, 720, 144, false), (1280, 720, 60));
		// Game mode: the frame rate stays, the picture shrinks.
		let (w, h, fps) = limits(1920, 1080, 60, true);
		assert_eq!(fps, 60);
		assert!((1340..=1360).contains(&w) && (750..=766).contains(&h), "{w}x{h}");
		// Too large, both orientations; aspect kept.
		assert_eq!(limits(3840, 2160, 60, false), (1920, 1080, 30));
		assert_eq!(limits(2160, 3840, 60, false), (1080, 1920, 30));
		assert_eq!(limits(3440, 1440, 30, false), (1920, 802, 30));
		// A rate below 30 is never raised; odd and zero sizes give even ones.
		assert_eq!(limits(1920, 1080, 15, true), (1920, 1080, 15));
		assert_eq!(limits(1367, 769, 30, false), (1366, 768, 30));
		assert_eq!(limits(0, 0, 0, false), (2, 2, 1));
		for (w, h) in [(5120, 1440), (1920, 1200), (2560, 1600), (800, 600)] {
			for fps in [30, 60, 240] {
				for ll in [false, true] {
					let (w, h, f) = limits(w, h, fps, ll);
					assert!(w as u64 * h as u64 * f as u64 <= MAX_PIXEL_RATE);
					assert!(w % 2 == 0 && h % 2 == 0 && f <= MAX_FPS);
				}
			}
		}
	}

	/// The real encoder on synthetic NV12: parameter sets, a keyframe on request, a live bitrate
	/// change. No GPU, no capture, but it creates the encoder MFT, so it only runs when asked:
	/// `cargo test -p pulsar-capture software_encoder_streams -- --ignored`.
	#[test]
	#[ignore = "creates the software encoder MFT"]
	fn software_encoder_streams() {
		let (w, h, fps) = (640usize, 360usize, 30u32);
		let cfg = WorkerConfig { width: w as u32, height: h as u32, fps, kbps: 2000, gop: 300, rtp: None };
		let worker = Worker::start(cfg).expect("software encoder");
		for n in 0..30i64 {
			let mut st = loop {
				if let Some(st) = worker.slot(Duration::from_millis(500)).expect("slot") {
					break st;
				}
			};
			let mut nv12 = std::mem::take(&mut st.spare);
			if n == 15 {
				st.kbps = Some(1000);
			}
			drop(st);
			nv12.clear();
			nv12.resize(w * h * 3 / 2, 128);
			for (i, p) in nv12[..w * h].iter_mut().enumerate() {
				*p = 16 + ((i % w + i / w + n as usize * 4) % 200) as u8;
			}
			if n == 20 {
				// The keyframe that `PULSAR_TEST_KEEP` keeps: BT.709 red, green, blue, white, black.
				let bars = [[63, 102, 240], [173, 42, 26], [32, 240, 118], [235, 128, 128], [16, 128, 128]];
				let (luma, chroma) = nv12.split_at_mut(w * h);
				luma.iter_mut().enumerate().for_each(|(i, p)| *p = bars[i % w * 5 / w][0]);
				chroma.iter_mut().enumerate().for_each(|(i, p)| *p = bars[i % w * 5 / w][1 + i % 2]);
			}
			let job = Job { nv12, key: n == 0 || n == 20, time: n * 333_333, rtp_ts: n as u32 * 3000, handed: Instant::now() };
			worker.push(job);
		}
		drop(worker.slot(Duration::from_secs(1)).expect("last frame"));
		let au = std::mem::take(&mut worker.shared.lock().tap);
		let nals = |t: u8| au.windows(4).filter(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == t).count();
		assert!(nals(7) >= 2 && nals(8) >= 2, "SPS {} PPS {}", nals(7), nals(8));
		assert!(nals(5) >= 2, "keyframe on request: {} IDR slices", nals(5));
		assert!(nals(1) >= 20, "{} P slices", nals(1));
	}
}
