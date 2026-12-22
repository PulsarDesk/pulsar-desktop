//! Decoder selection on GStreamer (Linux, the default build — see Cargo.toml `gst`), the
//! twin of `decode.rs` (libavcodec, the `libav` feature). Compiled as `crate::decode`, so
//! main.rs's `--probe` / `--probe-444` / `--list-zerocopy` and the decode thread
//! (`video_gst.rs`) call the same names.
//!
//! Moonlight-style, like `decode.rs`: the candidates per codec are found in the GStreamer
//! registry and each is VALIDATED by really decoding the canned keyframe (`testdata/`). First
//! success wins. Order:
//!
//! 1. VA (`va{codec}dec`, gst-plugins-bad) on the DISPLAY GPU's render node (`gpu.rs`): its
//!    dmabuf output goes to GL with no copy (the presenter's two-layer R8 + GR88 import, the
//!    same as libav's VA-API map). Covers AMD / Intel, nouveau, NVIDIA with nvidia-vaapi-driver.
//! 2. `vaapi{codec}dec` (gstreamer-vaapi, the GStreamer 1.20 era plugin), zero-copy when the
//!    display GPU is not NVIDIA (it opens the display's VA device).
//! 3. NVDEC (`nv{codec}dec`, nvcodec): CUDA memory, which the presenter copies into GL textures on
//!    the GPU (`gst_cuda.rs`, `video.rs` `cuda_copy`), when the display GPU is NVIDIA; it is then
//!    the first candidate. System-memory output elsewhere.
//! 4. VA on any other node (system-memory output), V4L2 (stateless / stateful: Raspberry Pi,
//!    Snapdragon, Rockchip with a mainline kernel), whose dmabufs a SoC GPU imports with no copy.
//! 5. Software: gst-libav (`avdec_*`, the system's libavcodec behind GStreamer's stable ABI),
//!    openh264 / libde265, dav1d (`dav1ddec`) and libaom for AV1 (gst-libav has no AV1).
//!
//! `PULSAR_HW_DECODE=0` keeps only the software ones (and never asks EGL for the display GPU).
//!
//! The decoder's output is `video/x-raw(memory:DMABuf)` or `(memory:CUDAMemory)` (zero-copy
//! candidates only, see [`zero_copy_caps`]) or system-memory NV12 / I420 / Y42B / Y444 / P010 /
//! 10-bit I420, turned into the presenter's frame shapes by [`frame_from_sample`] (`avshim.rs`).

#![allow(dead_code)]

#[path = "gst_cuda.rs"]
mod cuda;

use crate::avshim as ff;
use crate::stream::Codec;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use std::os::raw::c_int;
use std::sync::Arc;
use std::time::{Duration, Instant};

const TEST_H264: &[u8] = include_bytes!("../testdata/test.h264");
const TEST_H265: &[u8] = include_bytes!("../testdata/test.h265");
const TEST_AV1: &[u8] = include_bytes!("../testdata/test.av1.ivf");
const TEST_NVENC_H264: &[u8] = include_bytes!("../testdata/test-nvenc.h264");
const TEST_NVENC_H265: &[u8] = include_bytes!("../testdata/test-nvenc.h265");
const TEST_NVENC_AV1: &[u8] = include_bytes!("../testdata/test-nvenc.av1.ivf");
const TEST_444_H264: &[u8] = include_bytes!("../testdata/test-444.h264");
const TEST_444_H265: &[u8] = include_bytes!("../testdata/test-444.h265");

// DRM fourccs of the per-plane layers the presenter imports (as VA-API exports them).
const DRM_FORMAT_R8: u32 = 0x2020_3852;
const DRM_FORMAT_GR88: u32 = 0x3838_5247;
const DRM_FORMAT_R16: u32 = 0x2036_3152;
const DRM_FORMAT_GR1616: u32 = 0x3233_5247;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
// Whole pictures, for the formats that only the GL driver's own YUV sampler reads.
const DRM_FORMAT_NV12: u32 = 0x3231_564e;
const DRM_FORMAT_NV15: u32 = 0x3531_564e;
const DRM_FORMAT_YUV420: u32 = 0x3231_5559;
/// `DRM_FORMAT_MOD_BROADCOM_SAND128`: the 128-byte columns of the Raspberry Pi HEVC decoder. The
/// bits above the low 8 may carry the column height (drm_fourcc.h).
const DRM_FORMAT_MOD_BROADCOM_SAND128: u64 = 0x0700_0000_0000_0004;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
	/// SoC decoder with zero-copy output (named for parity with `decode.rs`; the GStreamer
	/// walk files every hardware decoder under `HwAccel`).
	ZeroCopyHw,
	/// A GPU / SoC hardware decoder.
	HwAccel,
	/// Plain software decode.
	Software,
}

impl Tier {
	pub fn as_str(self) -> &'static str {
		match self {
			Tier::ZeroCopyHw => "hw-zerocopy",
			Tier::HwAccel => "hwaccel",
			Tier::Software => "software",
		}
	}
}

/// A validated decoder: a GStreamer element factory name.
#[derive(Clone, Debug)]
pub struct Selected {
	pub name: String,
	pub tier: Tier,
	/// The DRM render node a VA decoder runs on (`None`: not VA, or unknown).
	pub node: Option<String>,
	/// The decoder may hand dmabufs or CUDA memory to the presenter (it sits on the display GPU).
	/// Only an attempt: the presenter reports a failed import (`ZC_FAILED_GEN`) and the decode thread
	/// rebuilds the pipeline with system-memory output.
	pub zero_copy: bool,
}

impl Selected {
	/// Identity for the runtime skip list.
	pub fn key(&self) -> String {
		self.name.clone()
	}
}

/// The outcome of selecting (and family-probing) a decoder for one codec (as `decode.rs`).
pub struct Probed {
	pub sel: Selected,
	pub incompatible_with: Vec<String>,
}

/// `gst::init` once per process; false = no usable GStreamer (logged once).
pub fn init() -> bool {
	static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
	*OK.get_or_init(|| match gst::init() {
		Ok(()) => {
			load_private_plugins();
			true
		}
		Err(e) => {
			eprintln!("pulsar-render: GStreamer init failed: {e}");
			false
		}
	})
}

/// The .deb / .rpm carry our small libav plugin (`avdec_h264`, `avdec_h265`; see
/// scripts/gst/build-gst-libav.sh) in `gst-plugins` next to this program, a folder GStreamer does
/// not search. Load it where the system's own gst-libav is absent or lacks one of the two (stock
/// Fedora / openSUSE). The AppImage has it among its bundled plugins, so nothing is missing there.
fn load_private_plugins() {
	if has("avdec_h264") && has("avdec_h265") {
		return;
	}
	let Some(dir) = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("gst-plugins"))) else { return };
	if !dir.is_dir() {
		return;
	}
	gst::Registry::get().scan_path(&dir);
	eprintln!(
		"pulsar-render: own decoder plugins from {} (avdec_h264={} avdec_h265={})",
		dir.display(),
		has("avdec_h264"),
		has("avdec_h265")
	);
}

fn token(codec: Codec) -> &'static str {
	match codec {
		Codec::H264 => "h264",
		Codec::H265 => "h265",
		Codec::Av1 => "av1",
	}
}

/// Input caps of a codec, as the Rust RTP depacketizer hands access units over (Annex-B AUs,
/// AV1 low-overhead OBUs per temporal unit).
pub fn input_caps(codec: Codec) -> gst::Caps {
	let s = match codec {
		Codec::H264 => "video/x-h264,stream-format=byte-stream,alignment=au",
		Codec::H265 => "video/x-h265,stream-format=byte-stream,alignment=au",
		Codec::Av1 => "video/x-av1,stream-format=obu-stream,alignment=tu",
	};
	s.parse().expect("static caps")
}

fn parser(codec: Codec) -> &'static str {
	match codec {
		Codec::H264 => "h264parse",
		Codec::H265 => "h265parse",
		Codec::Av1 => "av1parse",
	}
}

/// System-memory formats [`frame_from_sample`] turns into presenter frames.
const SYSMEM_CAPS: &str = "video/x-raw,format=(string){NV12,I420,Y42B,Y444,P010_10LE,I420_10LE}";
/// Zero-copy output the presenter imports (NV12 / P010 as two layers). `DMA_DRM` is the
/// GStreamer ≥ 1.24 spelling (format in `drm-format`, with its modifier).
const DMABUF_CAPS: &str = "video/x-raw(memory:DMABuf),format=(string)DMA_DRM; \
	video/x-raw(memory:DMABuf),format=(string){NV12,P010_10LE}";
/// The same for V4L2 decoders (stateless ones from GStreamer 1.24, stateful ones from 1.26): only
/// the layouts [`drm_layout`] knows, because these decoders pick from everything the driver has,
/// tiled formats included. Plain linear 4:2:0 in three planes is left to the system-memory caps,
/// where the dmabuf behind the buffer is imported too ([`frame_from_sample`]). Snapdragon (venus,
/// iris) gives linear NV12 / P010 here: GStreamer has no name for its compressed formats.
const V4L2_DMABUF_CAPS: &str = "video/x-raw(memory:DMABuf),format=(string)DMA_DRM,\
	drm-format=(string){\"NV12\",\"P010\",\"NV15\",\"NV12:0x0700000000000004\"}";
/// NVDEC's GPU memory (`gst_cuda.rs`). The element takes CUDA memory whenever the caps name it, so
/// they must hold every format it can give here.
const CUDA_CAPS: &str = "video/x-raw(memory:CUDAMemory),format=(string){NV12,P010_10LE}";

/// Zero-copy output caps for a decoder.
fn zero_copy_caps(name: &str) -> &'static str {
	if name.starts_with("nv") {
		CUDA_CAPS
	} else if name.starts_with("v4l2") {
		V4L2_DMABUF_CAPS
	} else {
		DMABUF_CAPS
	}
}

fn has(name: &str) -> bool {
	gst::ElementFactory::find(name).is_some()
}

/// The render node of a VA decoder factory: `varenderD129h264dec` names it; the plain
/// `vah264dec` runs on the first VA device — its `device-path` property says which (≥ 1.22),
/// else renderD128.
fn va_node(name: &str) -> Option<String> {
	if let Some(rest) = name.strip_prefix("varenderD") {
		// `129h264dec` → "129"
		let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
		return (!digits.is_empty()).then(|| format!("/dev/dri/renderD{digits}"));
	}
	let e = gst::ElementFactory::make(name).build().ok()?;
	if e.find_property("device-path").is_some() {
		let p: Option<String> = e.property("device-path");
		if p.as_deref().is_some_and(|p| !p.is_empty()) {
			return p;
		}
	}
	Some("/dev/dri/renderD128".into())
}

/// Every decoder factory of the registry whose name matches `va[renderDNNN]{codec}dec`.
fn va_factories(codec: Codec) -> Vec<String> {
	let t = token(codec);
	let suffix = format!("{t}dec");
	let mut out: Vec<String> = gst::ElementFactory::factories_with_type(gst::ElementFactoryType::DECODER, gst::Rank::NONE)
		.into_iter()
		.map(|f| f.name().to_string())
		.filter(|n| {
			n.starts_with("va")
				&& !n.starts_with("vaapi")
				&& n.ends_with(&suffix)
				&& (n == &format!("va{t}dec") || n.starts_with("varenderD"))
		})
		.collect();
	out.sort();
	out
}

/// Every V4L2 decoder of the registry: stateless (`v4l2sl{codec}dec`), stateful
/// (`v4l2{codec}dec`), then those of further devices (`v4l2slvideo3h264dec`, `v4l2video12h264dec`:
/// an RK3588 has more than one H.264 decoder, and the plain name is only the first one found).
fn v4l2_factories(codec: Codec) -> Vec<String> {
	let names = gst::ElementFactory::factories_with_type(gst::ElementFactoryType::DECODER, gst::Rank::NONE)
		.into_iter()
		.map(|f| f.name().to_string())
		.collect();
	v4l2_order(names, token(codec))
}

fn v4l2_order(names: Vec<String>, t: &str) -> Vec<String> {
	let suffix = format!("{t}dec");
	let mut out: Vec<String> = names.into_iter().filter(|n| n.starts_with("v4l2") && n.ends_with(&suffix)).collect();
	out.sort_by_key(|n| {
		let rank = if *n == format!("v4l2sl{t}dec") {
			0
		} else if *n == format!("v4l2{t}dec") {
			1
		} else {
			2
		};
		(rank, n.clone())
	});
	out
}

/// The candidates for `codec`, best first (see the module doc).
fn candidates(codec: Codec) -> Vec<Selected> {
	if std::env::var("PULSAR_HW_DECODE").is_ok_and(|v| v == "0") {
		return software_candidates(codec);
	}
	let t = token(codec);
	let mut out: Vec<Selected> = Vec::new();
	let zc_allowed = std::env::var("PULSAR_ZEROCOPY").map_or(true, |v| v != "0");
	let disp = crate::gpu::display_gpu();
	let hw = |name: String, node: Option<String>, zero_copy: bool| Selected {
		name,
		tier: Tier::HwAccel,
		node,
		zero_copy: zero_copy && zc_allowed,
	};
	let va: Vec<(String, Option<String>)> = va_factories(codec).into_iter().map(|n| {
		let node = va_node(&n);
		(n, node)
	}).collect();
	// 0. NVDEC on an NVIDIA display: the GPU's own decoder, shown through the CUDA-GL interop.
	let nvdec = |out: &mut Vec<Selected>, zero_copy: bool| {
		for n in [format!("nv{t}dec"), format!("nv{t}sldec")] {
			if has(&n) && !out.iter().any(|s| s.name == n) {
				out.push(hw(n, None, zero_copy));
			}
		}
	};
	if disp.is_nvidia() {
		nvdec(&mut out, true);
	}
	// 1. VA on the display GPU.
	if let Some(dn) = &disp.render_node {
		for (n, node) in va.iter().filter(|(_, node)| node.as_deref() == Some(dn.as_str())) {
			out.push(hw(n.clone(), node.clone(), true));
		}
	}
	// 2. gstreamer-vaapi (the display's VA device).
	let vaapi = format!("vaapi{t}dec");
	if has(&vaapi) {
		out.push(hw(vaapi, None, disp.render_node.is_some() && !disp.is_nvidia()));
	}
	// 3. NVDEC on another GPU than the display's.
	nvdec(&mut out, false);
	// 4. VA elsewhere, V4L2.
	for (n, node) in &va {
		if !out.iter().any(|s| &s.name == n) {
			out.push(hw(n.clone(), node.clone(), false));
		}
	}
	// A SoC's GPU is not a PCI device and samples the decoder's dmabufs; a PCI card has no V4L2
	// decoder of its own, so its memory would be foreign.
	for n in v4l2_factories(codec) {
		out.push(hw(n, None, disp.vendor.is_none()));
	}
	// 5. Software.
	out.extend(software_candidates(codec));
	out
}

/// The software decoders of `codec` this system has, best first.
fn software_candidates(codec: Codec) -> Vec<Selected> {
	let names: &[&str] = match codec {
		Codec::H264 => &["avdec_h264", "openh264dec"],
		Codec::H265 => &["avdec_h265", "libde265dec"],
		Codec::Av1 => &["dav1ddec", "av1dec"],
	};
	names
		.iter()
		.filter(|n| has(n))
		.map(|n| Selected { name: n.to_string(), tier: Tier::Software, node: None, zero_copy: false })
		.collect()
}

/// The access units of a canned fixture: an Annex-B keyframe is one AU; an IVF file is split
/// into its frames. Empty = no fixture.
fn fixture_aus(codec: Codec, bytes: &[u8]) -> Vec<Vec<u8>> {
	if bytes.is_empty() {
		return Vec::new();
	}
	match codec {
		Codec::Av1 if bytes.starts_with(b"DKIF") => {
			let hdr = u16::from_le_bytes([bytes[6], bytes[7]]) as usize;
			let mut out = Vec::new();
			let mut i = hdr;
			while i + 12 <= bytes.len() {
				let n = u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]) as usize;
				i += 12;
				if i + n > bytes.len() {
					break;
				}
				out.push(bytes[i..i + n].to_vec());
				i += n;
			}
			out
		}
		_ => vec![bytes.to_vec()],
	}
}

fn fixtures(codec: Codec) -> [(&'static str, &'static [u8]); 2] {
	match codec {
		Codec::H264 => [("", TEST_H264), ("nvenc", TEST_NVENC_H264)],
		Codec::H265 => [("", TEST_H265), ("nvenc", TEST_NVENC_H265)],
		Codec::Av1 => [("", TEST_AV1), ("nvenc", TEST_NVENC_AV1)],
	}
}

/// A running appsrc → [parser] → decoder → appsink pipeline. Dropping it stops it.
pub struct Pipe {
	pub pipeline: gst::Pipeline,
	pub src: gst_app::AppSrc,
	pub sink: gst_app::AppSink,
	pub dec: gst::Element,
}

impl Drop for Pipe {
	fn drop(&mut self) {
		let _ = self.pipeline.set_state(gst::State::Null);
	}
}

impl Pipe {
	/// The first error on the bus since the last call (None = healthy).
	pub fn error(&self) -> Option<String> {
		let bus = self.pipeline.bus()?;
		while let Some(m) = bus.pop_filtered(&[gst::MessageType::Error]) {
			if let gst::MessageView::Error(e) = m.view() {
				return Some(format!("{} ({:?})", e.error(), e.debug()));
			}
		}
		None
	}

	/// Push one access unit. `pts_ns` = presentation time, `key` = a random-access point.
	pub fn push(&self, data: Vec<u8>, pts_ns: u64, key: bool) -> bool {
		let mut b = gst::Buffer::from_mut_slice(data);
		{
			let b = b.get_mut().expect("fresh buffer");
			b.set_pts(gst::ClockTime::from_nseconds(pts_ns));
			b.set_dts(gst::ClockTime::from_nseconds(pts_ns));
			if !key {
				b.set_flags(gst::BufferFlags::DELTA_UNIT);
			}
		}
		self.src.push_buffer(b).is_ok()
	}

	/// True while an access unit pushed earlier still waits in front of the decoder. `appsrc`
	/// queues without a bound, so a decoder slower than the stream would pile up latency there,
	/// out of reach of the backlog rule of the decode loop's own queue.
	pub fn busy(&self) -> bool {
		self.src.current_level_bytes() > 0
	}

	/// Stop the pipeline, waiting at most `limit`: `set_state(Null)` joins the streaming thread,
	/// which a hung driver never leaves. False = it hangs; the caller must not drop the pipe on a
	/// thread it needs.
	pub fn stop_within(&self, limit: Duration) -> bool {
		let (tx, rx) = std::sync::mpsc::channel();
		let p = self.pipeline.clone();
		let started = std::thread::Builder::new().name("pulsar-dec-stop".into()).spawn(move || {
			let _ = p.set_state(gst::State::Null);
			let _ = tx.send(());
		});
		started.is_ok() && rx.recv_timeout(limit).is_ok()
	}
}

/// Buffers the presenter side can hold at once (its queue, the frame on screen, the one being
/// queued): a decoder with a fixed-size pool must allocate that many on top of its own.
const HELD_BUFFERS: u32 = 6;

/// Answer the decoder's ALLOCATION query for the appsink. `GstVideoMeta` is what
/// [`frame_from_sample`] reads strides and offsets from: without it in the answer the VA
/// decoders refuse to negotiate dmabufs at all, and the others copy each picture into tightly
/// packed planes first.
fn answer_allocation(sink: &gst_app::AppSink) {
	let Some(pad) = sink.static_pad("sink") else { return };
	pad.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, |_, info| {
		if let Some(q) = info.query_mut() {
			if let gst::QueryViewMut::Allocation(a) = q.view_mut() {
				a.add_allocation_meta::<gst_video::VideoMeta>(None);
				let size = a.get().0.and_then(|c| gst_video::VideoInfo::from_caps(c).ok()).map_or(0, |i| i.size());
				a.add_allocation_pool(None::<&gst::BufferPool>, size as u32, HELD_BUFFERS, 0);
				return gst::PadProbeReturn::Handled;
			}
		}
		gst::PadProbeReturn::Ok
	});
}

/// A decoder that lost its reference asks upstream for a key unit (openh264, the VA / V4L2 base
/// classes); `appsrc` ignores that. Hand it to the host through the renderer's IDR request.
fn forward_key_unit_requests(src: &gst_app::AppSrc) {
	let Some(pad) = src.static_pad("src") else { return };
	pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, |_, info| {
		if let Some(gst::PadProbeData::Event(e)) = &info.data {
			if gst_video::UpstreamForceKeyUnitEvent::parse(e).is_ok() {
				crate::stream::rtp::NEED_IDR.store(true, std::sync::atomic::Ordering::Relaxed);
			}
		}
		gst::PadProbeReturn::Ok
	});
}

/// Build and start a pipeline for `sel`. `dmabuf` = offer zero-copy output caps first (dmabuf, or
/// CUDA memory for NVDEC);
/// `threads` = a software decoder's thread cap (`None` = its default).
pub fn build(codec: Codec, sel: &Selected, dmabuf: bool, threads: Option<u32>) -> Result<Pipe, String> {
	if !init() {
		return Err("no GStreamer".into());
	}
	let pipeline = gst::Pipeline::new();
	let src = gst_app::AppSrc::builder()
		.caps(&input_caps(codec))
		.is_live(true)
		.format(gst::Format::Time)
		.max_bytes(32 << 20)
		.build();
	let dec = gst::ElementFactory::make(&sel.name).build().map_err(|e| format!("{}: {e}", sel.name))?;
	tune_decoder(&dec, sel, threads);
	let caps: gst::Caps = if dmabuf {
		format!("{}; {SYSMEM_CAPS}", zero_copy_caps(&sel.name)).parse().map_err(|e| format!("caps: {e}"))?
	} else {
		SYSMEM_CAPS.parse().map_err(|e| format!("caps: {e}"))?
	};
	// No `last-sample`: it would keep one more decoder surface away from the decoder's pool.
	let sink = gst_app::AppSink::builder()
		.caps(&caps)
		.sync(false)
		.enable_last_sample(false)
		.max_buffers(4)
		.drop(false)
		.build();
	answer_allocation(&sink);
	forward_key_unit_requests(&src);
	let parse = gst::ElementFactory::make(parser(codec)).build().ok();
	// libde265dec feeds a byte stream to the library without marking where an access unit ends, so
	// each picture waits for the next one's start code; length-prefixed NAL units go in whole.
	let whole_nals = (sel.name == "libde265dec" && parse.is_some())
		.then(|| gst::ElementFactory::make("capsfilter").build().ok())
		.flatten();
	if let Some(f) = &whole_nals {
		f.set_property_from_str("caps", "video/x-h265,stream-format=hvc1,alignment=au");
	}
	let mut chain: Vec<&gst::Element> = vec![src.upcast_ref()];
	if let Some(p) = &parse {
		chain.push(p);
	}
	if let Some(f) = &whole_nals {
		chain.push(f);
	}
	chain.push(&dec);
	chain.push(sink.upcast_ref());
	pipeline.add_many(chain.iter().copied()).map_err(|e| e.to_string())?;
	gst::Element::link_many(chain.iter().copied()).map_err(|e| format!("link {}: {e}", sel.name))?;
	let p = Pipe { pipeline, src, sink, dec };
	p.pipeline
		.set_state(gst::State::Playing)
		.map_err(|e| format!("{} does not start: {e}", sel.name))?;
	Ok(p)
}

/// Low-latency settings per decoder family: slice threads only for libavcodec (frame
/// threading adds a frame of delay per thread — `video.rs` `open_decoder` does the same),
/// dav1d without frame delay and with its in-loop filters, libde265 without its worker threads,
/// gstreamer-vaapi and NVDEC without holding finished pictures back for reordering (no Pulsar host
/// sends B-frames). `set_str` skips a property the installed version does not have.
fn tune_decoder(dec: &gst::Element, sel: &Selected, threads: Option<u32>) {
	let set_str = |k: &str, v: &str| {
		if dec.find_property(k).is_some() {
			dec.set_property_from_str(k, v);
		}
	};
	if sel.name.starts_with("avdec_") {
		set_str("thread-type", "slice");
		if let Some(n) = threads {
			set_str("max-threads", &n.to_string());
		}
	}
	if sel.name == "vaapih264dec" {
		// Off by default: it then outputs only once its picture buffer is full, several frames late
		// on a stream whose SPS does not limit the reordering.
		set_str("low-latency", "true");
	}
	if sel.name.starts_with("nv") {
		set_str("max-display-delay", "0");
	}
	if sel.name == "libde265dec" {
		// Its worker threads corrupt the heap on a stream with wavefront rows (libde265 1.0.16:
		// about one run in five aborted, 2026-12-22), and add nothing on one without.
		set_str("max-threads", "1");
	}
	if sel.name == "dav1ddec" {
		set_str("max-frame-delay", "1");
		// Off by default in the element (gst-plugins-rs 0.15), yet part of AV1 decoding: without
		// them every picture is slightly wrong and the error grows until the next keyframe.
		set_str("inloop-filters", "deblock+cdef+restoration");
		set_str("apply-grain", "true");
		if let Some(n) = threads {
			set_str("n-threads", &n.to_string());
		}
	}
}

// ---------------------------------------------------------------------------------------------
// Decoded sample → presenter frame
// ---------------------------------------------------------------------------------------------

/// What a frame keeps alive: the GStreamer buffer (the dmabufs) or mapping, and the DRM
/// descriptor / repacked planes its pointers point into.
struct Hold<T>(T);
// SAFETY: only dropped (on whichever thread frees the last frame reference); the GStreamer
// buffer and mapping are thread-safe refcounted objects, the rest plain memory.
unsafe impl<T> Send for Hold<T> {}
unsafe impl<T> Sync for Hold<T> {}

/// The colour fields of a frame from the decoder's INPUT caps (the parser's view of the VUI):
/// no colorimetry there = unspecified, which the presenter reads as BT.709 limited — the same
/// as libav. (The output caps always carry one: decoders fill in a resolution-based default.)
pub fn colour_of(caps: Option<&gst::CapsRef>) -> (ff::AVColorSpace, ff::AVColorRange, ff::AVColorTransferCharacteristic, ff::AVColorPrimaries) {
	use ff::*;
	use gst_video::{VideoColorMatrix as M, VideoColorPrimaries as P, VideoColorRange as R, VideoTransferFunction as T};
	let none = (
		AVColorSpace::AVCOL_SPC_UNSPECIFIED,
		AVColorRange::AVCOL_RANGE_UNSPECIFIED,
		AVColorTransferCharacteristic::AVCOL_TRC_UNSPECIFIED,
		AVColorPrimaries::AVCOL_PRI_UNSPECIFIED,
	);
	let Some(s) = caps.and_then(|c| c.structure(0)) else { return none };
	let Ok(text) = s.get::<String>("colorimetry") else { return none };
	let Ok(c) = text.parse::<gst_video::VideoColorimetry>() else { return none };
	let spc = match c.matrix() {
		M::Bt709 => AVColorSpace::AVCOL_SPC_BT709,
		M::Bt601 => AVColorSpace::AVCOL_SPC_SMPTE170M,
		M::Bt2020 => AVColorSpace::AVCOL_SPC_BT2020_NCL,
		M::Smpte240m => AVColorSpace::AVCOL_SPC_SMPTE240M,
		M::Fcc => AVColorSpace::AVCOL_SPC_FCC,
		M::Rgb => AVColorSpace::AVCOL_SPC_RGB,
		_ => AVColorSpace::AVCOL_SPC_UNSPECIFIED,
	};
	let range = match c.range() {
		R::Range0_255 => AVColorRange::AVCOL_RANGE_JPEG,
		R::Range16_235 => AVColorRange::AVCOL_RANGE_MPEG,
		_ => AVColorRange::AVCOL_RANGE_UNSPECIFIED,
	};
	let trc = match c.transfer() {
		T::Smpte2084 => AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084,
		T::AribStdB67 => AVColorTransferCharacteristic::AVCOL_TRC_ARIB_STD_B67,
		T::Bt709 => AVColorTransferCharacteristic::AVCOL_TRC_BT709,
		_ => AVColorTransferCharacteristic::AVCOL_TRC_UNSPECIFIED,
	};
	let pri = match c.primaries() {
		P::Bt2020 => AVColorPrimaries::AVCOL_PRI_BT2020,
		P::Bt709 => AVColorPrimaries::AVCOL_PRI_BT709,
		_ => AVColorPrimaries::AVCOL_PRI_UNSPECIFIED,
	};
	(spc, range, trc, pri)
}

/// The colour of a decoded sample: the stream's own description from the decoder's input caps
/// ([`colour_of`]). Without a parser element (or with an old one that drops it) those have
/// none; an HDR transfer in the OUTPUT caps then still counts, because no decoder makes one up —
/// an HDR10 picture must not be drawn with the SDR program.
pub fn colour_of_sample(
	input: Option<&gst::CapsRef>,
	output: Option<&gst::CapsRef>,
) -> (ff::AVColorSpace, ff::AVColorRange, ff::AVColorTransferCharacteristic, ff::AVColorPrimaries) {
	use ff::AVColorTransferCharacteristic::*;
	let c = colour_of(input);
	if c.2 == AVCOL_TRC_UNSPECIFIED {
		let o = colour_of(output);
		if matches!(o.2, AVCOL_TRC_SMPTE2084 | AVCOL_TRC_ARIB_STD_B67) {
			return o;
		}
	}
	c
}

/// `NV12:0x0100000000000002` → ("NV12", modifier); no modifier = linear (DMA_DRM rule).
fn parse_drm_format(s: &str) -> (String, u64) {
	match s.split_once(':') {
		Some((f, m)) => (
			f.to_string(),
			u64::from_str_radix(m.trim_start_matches("0x"), 16).unwrap_or(DRM_FORMAT_MOD_INVALID),
		),
		None => (s.to_string(), 0),
	}
}

/// How the presenter imports a dmabuf picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DrmLayout {
	/// One EGLImage per plane, converted by our shader.
	Planes([u32; 2]),
	/// One EGLImage of this fourcc and plane count, converted by the driver's YUV sampler
	/// (`samplerExternalOES`).
	Whole(u32, usize),
}

/// The import of a DRM format + modifier. The Pi's column format and packed 10-bit NV15 exist only
/// as whole pictures: Mesa's v3d takes SAND128 as an external texture only (`v3d_screen.c`), and a
/// 10-bit sample packed over byte borders has no per-plane format.
fn drm_layout(format: &str, modifier: u64) -> Option<DrmLayout> {
	let sand128 = modifier >> 56 == 0x07 && modifier & 0xff == DRM_FORMAT_MOD_BROADCOM_SAND128 & 0xff;
	match format {
		"NV12" if sand128 => Some(DrmLayout::Whole(DRM_FORMAT_NV12, 2)),
		"NV12" => Some(DrmLayout::Planes([DRM_FORMAT_R8, DRM_FORMAT_GR88])),
		"P010" | "P010_10LE" => Some(DrmLayout::Planes([DRM_FORMAT_R16, DRM_FORMAT_GR1616])),
		"NV15" => Some(DrmLayout::Whole(DRM_FORMAT_NV15, 2)),
		"YU12" | "I420" => Some(DrmLayout::Whole(DRM_FORMAT_YUV420, 3)),
		_ => None,
	}
}

fn is_dmabuf(m: &gst::MemoryRef) -> bool {
	m.downcast_memory_ref::<gstreamer_allocators::DmaBufMemory>().is_some()
}

/// The DRM descriptor of a dmabuf picture whose planes the buffer's video meta describes.
fn drm_descriptor(buffer: &gst::BufferRef, layout: DrmLayout, modifier: u64) -> Result<Box<ff::AVDRMFrameDescriptor>, String> {
	let planes = match layout {
		DrmLayout::Planes(_) => 2,
		DrmLayout::Whole(_, n) => n,
	};
	let meta = buffer.meta::<gst_video::VideoMeta>().ok_or("dmabuf without video meta")?;
	if (meta.n_planes() as usize) < planes {
		return Err(format!("dmabuf with fewer than {planes} planes"));
	}
	let mut d = Box::new(ff::AVDRMFrameDescriptor::default());
	for p in 0..planes {
		let off = meta.offset()[p];
		// The memory holding this plane, and the plane's offset inside its dmabuf.
		let mut base = 0usize;
		let mut found = None;
		for i in 0..buffer.n_memory() {
			let m = buffer.peek_memory(i);
			if off < base + m.size() {
				found = Some((m, m.offset() + (off - base)));
				break;
			}
			base += m.size();
		}
		let (m, in_mem) = found.ok_or("plane offset past the buffer")?;
		let fd = m.downcast_memory_ref::<gstreamer_allocators::DmaBufMemory>().ok_or("not a dmabuf memory")?.fd();
		let oi = match (0..d.nb_objects as usize).find(|&i| d.objects[i].fd == fd) {
			Some(i) => i,
			None => {
				let i = d.nb_objects as usize;
				if i >= d.objects.len() {
					return Err("too many dmabuf objects".into());
				}
				d.objects[i] = ff::AVDRMObjectDescriptor { fd, size: m.maxsize(), format_modifier: modifier };
				d.nb_objects += 1;
				i
			}
		};
		let plane = ff::AVDRMPlaneDescriptor {
			object_index: oi as c_int,
			offset: in_mem as isize,
			pitch: meta.stride()[p] as isize,
		};
		match layout {
			DrmLayout::Planes(formats) => {
				d.layers[p].format = formats[p];
				d.layers[p].nb_planes = 1;
				d.layers[p].planes[0] = plane;
				d.nb_layers = p as c_int + 1;
			}
			DrmLayout::Whole(format, n) => {
				d.layers[0].format = format;
				d.layers[0].nb_planes = n as c_int;
				d.layers[0].planes[p] = plane;
				d.nb_layers = 1;
			}
		}
	}
	Ok(d)
}

fn set_dmabuf(f: &mut ff::AVFrame, size: (i32, i32), buffer: gst::Buffer, d: Box<ff::AVDRMFrameDescriptor>) {
	(f.width, f.height) = size;
	f.format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int;
	f.data[0] = (&*d as *const ff::AVDRMFrameDescriptor) as *mut u8;
	f.keep = Some(Arc::new(Hold((buffer, d))));
}

/// A decoded sample as a presenter frame (`avshim::AVFrame`): a dmabuf sample becomes a
/// DRM_PRIME descriptor ([`drm_layout`]), a CUDA one its device pointers, a system-memory one
/// points at its mapped planes. `colour` = [`colour_of_sample`].
///
/// `import` = zero-copy is wanted: a V4L2 decoder of an older GStreamer (stateless before 1.24,
/// stateful before 1.26) offers system-memory caps only, but its buffers ARE exported dmabufs in a
/// linear layout, so they are imported instead of being read by the CPU.
pub fn frame_from_sample(
	sample: &gst::Sample,
	colour: (ff::AVColorSpace, ff::AVColorRange, ff::AVColorTransferCharacteristic, ff::AVColorPrimaries),
	import: bool,
) -> Result<ff::AVFrame, String> {
	let caps = sample.caps().ok_or("sample without caps")?;
	let buffer = sample.buffer_owned().ok_or("sample without buffer")?;
	let s = caps.structure(0).ok_or("empty caps")?;
	let feature = |name: &str| caps.features(0).is_some_and(|f| f.contains(name));
	let mut f = ff::AVFrame {
		colorspace: colour.0,
		color_range: colour.1,
		color_trc: colour.2,
		color_primaries: colour.3,
		..Default::default()
	};
	if feature("memory:DMABuf") {
		let w: i32 = s.get("width").map_err(|e| e.to_string())?;
		let h: i32 = s.get("height").map_err(|e| e.to_string())?;
		let fmt: String = s.get("format").map_err(|e| e.to_string())?;
		let (format, modifier) = if fmt == "DMA_DRM" {
			parse_drm_format(&s.get::<String>("drm-format").map_err(|e| e.to_string())?)
		} else {
			(fmt, DRM_FORMAT_MOD_INVALID)
		};
		let layout = drm_layout(&format, modifier).ok_or_else(|| format!("dmabuf format {format} has no import path"))?;
		let d = drm_descriptor(&buffer, layout, modifier)?;
		set_dmabuf(&mut f, (w, h), buffer, d);
		return Ok(f);
	}
	let info = gst_video::VideoInfo::from_caps(caps).map_err(|e| e.to_string())?;
	if feature(cuda::FEATURE) {
		let format = match info.format() {
			gst_video::VideoFormat::Nv12 => ff::AVPixelFormat::AV_PIX_FMT_NV12,
			gst_video::VideoFormat::P01010le => ff::AVPixelFormat::AV_PIX_FMT_P010LE,
			other => return Err(format!("CUDA picture in {other:?} has no display path")),
		};
		let (data, stride, picture) = cuda::picture(&buffer, format, info.width() as usize, info.height() as usize)?;
		(f.width, f.height) = (info.width() as c_int, info.height() as c_int);
		f.format = ff::AVPixelFormat::AV_PIX_FMT_CUDA as c_int;
		f.data[..2].copy_from_slice(&data);
		f.linesize[..2].copy_from_slice(&stride);
		f.cuda = Some(picture);
		f.keep = Some(Arc::new(Hold(buffer)));
		return Ok(f);
	}
	if import && buffer.n_memory() > 0 && (0..buffer.n_memory()).all(|i| is_dmabuf(buffer.peek_memory(i))) {
		let descriptor = drm_layout(info.format().to_str(), DRM_FORMAT_MOD_LINEAR)
			.and_then(|l| drm_descriptor(&buffer, l, DRM_FORMAT_MOD_LINEAR).ok());
		if let Some(d) = descriptor {
			set_dmabuf(&mut f, (info.width() as i32, info.height() as i32), buffer, d);
			return Ok(f);
		}
	}
	let frame = gst_video::VideoFrame::from_buffer_readable(buffer, &info).map_err(|_| "map failed")?;
	let (w, h) = (info.width() as usize, info.height() as usize);
	f.width = w as c_int;
	f.height = h as c_int;
	use gst_video::VideoFormat as V;
	use ff::AVPixelFormat::*;
	let (fmt, planes) = match info.format() {
		V::Nv12 => (AV_PIX_FMT_NV12, 2),
		V::I420 => (AV_PIX_FMT_YUV420P, 3),
		V::Y42b => (AV_PIX_FMT_YUV422P, 3),
		V::Y444 => (AV_PIX_FMT_YUV444P, 3),
		// 10-bit (an HDR10 stream): uploaded with all its bits (`video.rs` `FRAG_10BIT`).
		V::P01010le => (AV_PIX_FMT_P010LE, 2),
		V::I42010le => (AV_PIX_FMT_YUV420P10LE, 3),
		other => return Err(format!("decoder output {other:?} is not displayable")),
	};
	for p in 0..planes {
		f.data[p] = frame.plane_data(p as u32).map_err(|e| e.to_string())?.as_ptr() as *mut u8;
		f.linesize[p] = frame.plane_stride()[p];
	}
	f.format = fmt as c_int;
	f.keep = Some(Arc::new(Hold(frame)));
	Ok(f)
}

// ---------------------------------------------------------------------------------------------
// Validation + selection
// ---------------------------------------------------------------------------------------------

/// How long a hardware decoder may take to open, decode the canned keyframe and stop.
const VALIDATE_LIMIT: Duration = Duration::from_secs(10);

/// Decode `aus` with `sel` and wait for one presentable picture. A hardware decoder is tried on a
/// thread of its own: one whose driver hangs in open, decode or stop is given up (the thread stays
/// behind) and the walk goes on, instead of taking the decode loop or `--probe` with it.
fn validate(codec: Codec, sel: &Selected, aus: &[Vec<u8>]) -> bool {
	if sel.tier == Tier::Software {
		return validate_here(codec, sel, aus);
	}
	let (tx, rx) = std::sync::mpsc::channel();
	let (s, a) = (sel.clone(), aus.to_vec());
	let spawned = std::thread::Builder::new().name("pulsar-dec-try".into()).spawn(move || {
		let _ = tx.send(validate_here(codec, &s, &a));
	});
	if spawned.is_err() {
		return false;
	}
	rx.recv_timeout(VALIDATE_LIMIT).unwrap_or_else(|_| {
		eprintln!("pulsar-render: decoder {} hangs", sel.name);
		false
	})
}

fn validate_here(codec: Codec, sel: &Selected, aus: &[Vec<u8>]) -> bool {
	let pipe = match build(codec, sel, sel.zero_copy, None) {
		Ok(p) => p,
		Err(e) => {
			eprintln!("pulsar-render: {e}");
			return false;
		}
	};
	// openh264dec holds each picture of a non-baseline stream until the next one arrives and loses
	// the last one at the end of the stream, so one keyframe alone would give nothing.
	let rounds = if sel.name == "openh264dec" { 2 } else { 1 };
	for (i, au) in std::iter::repeat_n(aus, rounds).flatten().enumerate() {
		if !pipe.push(au.clone(), i as u64 * 33_333_333, i % aus.len() == 0) {
			return false;
		}
	}
	let _ = pipe.src.end_of_stream();
	let deadline = Instant::now() + Duration::from_secs(4);
	while Instant::now() < deadline {
		if let Some(e) = pipe.error() {
			eprintln!("pulsar-render: {} failed: {e}", sel.name);
			return false;
		}
		if let Some(sample) = pipe.sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
			return match frame_from_sample(&sample, colour_of(None), sel.zero_copy) {
				Ok(_) => true,
				Err(e) => {
					eprintln!("pulsar-render: {} output unusable: {e}", sel.name);
					false
				}
			};
		}
		if pipe.sink.is_eos() {
			return false;
		}
	}
	false
}

pub fn select(codec: Codec) -> Option<Probed> {
	select_skipping(codec, &[])
}

/// [`select`] with candidates excluded by name (the runtime fallback walks on with them).
pub fn select_skipping(codec: Codec, skip: &[String]) -> Option<Probed> {
	if !init() {
		return None;
	}
	let [(_, base), family] = fixtures(codec);
	let base = fixture_aus(codec, base);
	for cand in candidates(codec) {
		if skip.contains(&cand.key()) {
			continue;
		}
		let mut cand = cand;
		if !validate(codec, &cand, &base) {
			// A zero-copy candidate gets a second try with system-memory output before the
			// walk leaves its (hardware) decoder.
			let sysmem = Selected { zero_copy: false, ..cand.clone() };
			if !cand.zero_copy || !validate(codec, &sysmem, &base) {
				eprintln!("pulsar-render: decoder {} failed validation", cand.name);
				continue;
			}
			eprintln!("pulsar-render: decoder {} works without zero-copy only", cand.name);
			cand = sysmem;
		}
		eprintln!(
			"pulsar-render: selected decoder {} ({}{}{})",
			cand.name,
			cand.tier.as_str(),
			cand.node.as_deref().map_or(String::new(), |n| format!(", {n}")),
			if cand.zero_copy { ", zero-copy" } else { "" }
		);
		let mut incompatible_with = Vec::new();
		let fam = fixture_aus(codec, family.1);
		if !fam.is_empty() && !validate(codec, &cand, &fam) {
			eprintln!("pulsar-render: decoder {} rejects {} bitstream", cand.name, family.0);
			incompatible_with.push(family.0.to_string());
		}
		return Some(Probed { sel: cand, incompatible_with });
	}
	None
}

fn fixture_444(codec: Codec) -> Option<Vec<Vec<u8>>> {
	match codec {
		Codec::H264 => Some(fixture_aus(codec, TEST_444_H264)),
		Codec::H265 => Some(fixture_aus(codec, TEST_444_H265)),
		Codec::Av1 => None,
	}
}

/// The software decoder for a 4:4:4 stream (as `decode.rs`: the hardware decoders hand 4:4:4
/// out in layouts no present path takes), validated on the canned 4:4:4 keyframe.
pub fn select_yuv444(codec: Codec) -> Option<Probed> {
	let aus = fixture_444(codec)?;
	if !init() {
		return None;
	}
	for cand in candidates(codec).into_iter().filter(|c| c.tier == Tier::Software) {
		if validate(codec, &cand, &aus) {
			return Some(Probed { sel: cand, incompatible_with: Vec::new() });
		}
		eprintln!("pulsar-render: decoder {} failed the 4:4:4 validation", cand.name);
	}
	None
}

/// [`select_yuv444`], once per process and codec.
pub fn yuv444_decoder(codec: Codec) -> Option<Selected> {
	static H264: std::sync::OnceLock<Option<Selected>> = std::sync::OnceLock::new();
	static HEVC: std::sync::OnceLock<Option<Selected>> = std::sync::OnceLock::new();
	let cell = match codec {
		Codec::H264 => &H264,
		Codec::H265 => &HEVC,
		Codec::Av1 => return None,
	};
	cell.get_or_init(|| select_yuv444(codec).map(|p| p.sel)).clone()
}

const YUV444_DECODE_MARGIN: f64 = 2.0;
const YUV444_MIN_PX_S: u64 = 1280 * 720 * 30;

/// Software decode speed of `sel` on the canned 4:4:4 keyframe, one thread, pixels/s
/// (`decode.rs` `sw_decode_px_per_s`).
fn sw_decode_px_per_s(codec: Codec, sel: &Selected, aus: &[Vec<u8>]) -> Option<f64> {
	let key = aus.first()?.clone();
	let pipe = build(codec, sel, false, Some(1)).ok()?;
	const WARMUP: u32 = 3;
	let (mut pushed, mut got) = (0u64, 0u32);
	let mut t0: Option<Instant> = None;
	let mut px = 0f64;
	let give_up = Instant::now() + Duration::from_secs(5);
	while Instant::now() < give_up {
		while pushed < u64::from(got) + 4 {
			if !pipe.push(key.clone(), pushed * 1_000_000, true) {
				return None;
			}
			pushed += 1;
		}
		let Some(s) = pipe.sink.try_pull_sample(gst::ClockTime::from_mseconds(200)) else {
			if pipe.error().is_some() {
				return None;
			}
			continue;
		};
		got += 1;
		if got == WARMUP {
			t0 = Some(Instant::now());
			px = 0.0;
			continue;
		}
		if let Some(info) = s.caps().and_then(|c| gst_video::VideoInfo::from_caps(c).ok()) {
			px += f64::from(info.width()) * f64::from(info.height());
		}
		if t0.is_some_and(|t| t.elapsed() >= Duration::from_millis(150)) {
			break;
		}
	}
	let s = t0?.elapsed().as_secs_f64();
	(px > 0.0 && s > 0.0).then(|| px / s)
}

/// `--probe-444`: same JSON as the libav build.
pub fn probe_444_json() -> String {
	let mut entries = Vec::new();
	for (label, codec) in [("h264", Codec::H264), ("h265", Codec::H265)] {
		let Some(p) = select_yuv444(codec) else { continue };
		let Some(aus) = fixture_444(codec) else { continue };
		let measured = sw_decode_px_per_s(codec, &p.sel, &aus).unwrap_or(0.0);
		let max_px_s = (measured / YUV444_DECODE_MARGIN) as u64;
		eprintln!(
			"pulsar-render: 4:4:4 {label} in software ({}): {:.0} Mpx/s on one thread, offered up to {:.0} Mpx/s",
			p.sel.name,
			measured / 1e6,
			max_px_s as f64 / 1e6
		);
		if max_px_s < YUV444_MIN_PX_S {
			continue;
		}
		entries.push(format!(r#"{{"codec":"{label}","max_px_s":{max_px_s}}}"#));
	}
	format!("[{}]", entries.join(","))
}

/// `--list-zerocopy`: the zero-copy candidates per codec (nothing opened beyond the registry).
pub fn list_zero_copy_json() -> String {
	if !init() {
		return "{}".into();
	}
	let parts: Vec<String> = [("h264", Codec::H264), ("h265", Codec::H265), ("av1", Codec::Av1)]
		.into_iter()
		.map(|(label, c)| {
			let names: Vec<String> =
				candidates(c).into_iter().filter(|s| s.zero_copy).map(|s| format!(r#""{}""#, s.name)).collect();
			format!(r#""{label}":[{}]"#, names.join(","))
		})
		.collect();
	format!("{{{}}}", parts.join(","))
}

/// `--probe`: the same JSON as `decode.rs` (consumed by the app's `caps.rs`).
pub fn probe_json() -> String {
	let mut entries = Vec::new();
	for (label, codec) in [("h264", Codec::H264), ("h265", Codec::H265), ("av1", Codec::Av1)] {
		match select(codec) {
			Some(p) => {
				let incompat =
					p.incompatible_with.iter().map(|f| format!(r#""{f}""#)).collect::<Vec<_>>().join(",");
				entries.push(format!(
					r#"{{"codec":"{label}","ok":true,"decoder":"{}","tier":"{}","hw":{},"zero_copy":{},"incompatible_with":[{}],"ten_bit":{}}}"#,
					p.sel.name,
					p.sel.tier.as_str(),
					p.sel.tier != Tier::Software,
					p.sel.zero_copy,
					incompat,
					// Not advertised on Linux, as in the libav build (see decode.rs).
					label != "h264" && std::env::var("PULSAR_LINUX_TEN_BIT").is_ok_and(|v| v == "1")
				));
			}
			None => entries.push(format!(r#"{{"codec":"{label}","ok":false}}"#)),
		}
	}
	format!("[{}]", entries.join(","))
}

#[cfg(test)]
pub mod tests {
	use super::*;

	#[test]
	fn drm_format_and_va_node_names() {
		assert_eq!(parse_drm_format("NV12:0x0100000000000002"), ("NV12".into(), 0x0100_0000_0000_0002));
		assert_eq!(parse_drm_format("NV12"), ("NV12".into(), 0));
		assert_eq!(va_node("varenderD129h264dec").as_deref(), Some("/dev/dri/renderD129"));
		assert_eq!(va_node("varenderD130av1dec").as_deref(), Some("/dev/dri/renderD130"));
	}

	#[test]
	fn drm_layouts() {
		use DrmLayout::*;
		assert_eq!(drm_layout("NV12", 0), Some(Planes([DRM_FORMAT_R8, DRM_FORMAT_GR88])));
		assert_eq!(drm_layout("NV12", 0x0100_0000_0000_0002), Some(Planes([DRM_FORMAT_R8, DRM_FORMAT_GR88])));
		// Raspberry Pi HEVC, without and with the column height in the modifier.
		let pi = Some(Whole(u32::from_le_bytes(*b"NV12"), 2));
		assert_eq!(drm_layout("NV12", DRM_FORMAT_MOD_BROADCOM_SAND128), pi);
		assert_eq!(drm_layout("NV12", DRM_FORMAT_MOD_BROADCOM_SAND128 | 1632 << 8), pi);
		assert_eq!(drm_layout("P010_10LE", 0), Some(Planes([DRM_FORMAT_R16, DRM_FORMAT_GR1616])));
		assert_eq!(drm_layout("NV15", 0), Some(Whole(u32::from_le_bytes(*b"NV15"), 2)));
		assert_eq!(drm_layout("I420", 0), Some(Whole(u32::from_le_bytes(*b"YU12"), 3)));
		assert_eq!(drm_layout("YUY2", 0), None);
	}

	#[test]
	fn zero_copy_caps_per_family() {
		assert!(init());
		let takes = |decoder: &str, out: &str| {
			let caps: gst::Caps = format!("{}; {SYSMEM_CAPS}", zero_copy_caps(decoder)).parse().unwrap();
			caps.can_intersect(&out.parse::<gst::Caps>().unwrap())
		};
		let drm = |f: &str| format!("video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=(string)\"{f}\"");
		for f in ["NV12", "P010", "NV15", "NV12:0x0700000000000004"] {
			assert!(takes("v4l2slh265dec", &drm(f)), "{f}");
		}
		// A tiled layout without an import path must not be picked over a linear one.
		assert!(!takes("v4l2slh264dec", &drm("NV12:0x0900000000000001")));
		assert!(takes("vah264dec", &drm("NV12:0x0100000000000002")));
		for f in ["NV12", "P010_10LE"] {
			assert!(takes("nvh265dec", &format!("video/x-raw(memory:CUDAMemory),format={f}")), "{f}");
			assert!(!takes("vah265dec", &format!("video/x-raw(memory:CUDAMemory),format={f}")), "{f}");
		}
		for d in ["nvh264dec", "v4l2h264dec", "vah264dec"] {
			assert!(takes(d, "video/x-raw,format=NV12"), "{d}: system memory is the fallback");
		}
	}

	#[test]
	fn v4l2_decoders_in_order() {
		let names = ["v4l2video12h264dec", "vah264dec", "v4l2h264dec", "v4l2slvideo3h264dec", "v4l2slh265dec", "v4l2slh264dec", "v4l2h264enc"];
		let got = v4l2_order(names.map(String::from).to_vec(), "h264");
		assert_eq!(got, ["v4l2slh264dec", "v4l2h264dec", "v4l2slvideo3h264dec", "v4l2video12h264dec"]);
	}

	/// A buffer over real file descriptors (memfds stand in for dmabufs: nothing maps or imports
	/// them), as a V4L2 decoder hands it out.
	fn v4l2_sample(caps: &str, format: gst_video::VideoFormat, sizes: &[usize], offsets: &[usize], strides: &[i32]) -> gst::Sample {
		use gstreamer_allocators::prelude::*;
		use std::os::fd::{FromRawFd, OwnedFd};
		let alloc = gstreamer_allocators::DmaBufAllocator::new();
		let mut b = gst::Buffer::new();
		{
			let b = b.get_mut().unwrap();
			for &n in sizes {
				let fd = unsafe { libc::memfd_create(c"pulsar-test".as_ptr(), 0) };
				assert!(fd >= 0);
				assert_eq!(unsafe { libc::ftruncate(fd, n as libc::off_t) }, 0);
				let fd = unsafe { OwnedFd::from_raw_fd(fd) };
				b.append_memory(unsafe { alloc.alloc_dmabuf(fd, n) }.unwrap());
			}
			gst_video::VideoMeta::add_full(b, gst_video::VideoFrameFlags::empty(), format, 1920, 1080, offsets, strides).unwrap();
		}
		gst::Sample::builder().caps(&caps.parse().unwrap()).buffer(&b).build()
	}

	fn descriptor(f: &ff::AVFrame) -> ff::AVDRMFrameDescriptor {
		assert_eq!(f.format, ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int);
		unsafe { *(f.data[0] as *const ff::AVDRMFrameDescriptor) }
	}

	#[test]
	fn v4l2_dmabufs_become_drm_frames() {
		assert!(init());
		let none = colour_of(None);
		let (y, uv) = (1920 * 1088, 1920 * 544);
		// An older GStreamer: system-memory caps over one dmabuf, coded height 1088.
		let sys = "video/x-raw,format=NV12,width=1920,height=1080,framerate=0/1";
		let s = v4l2_sample(sys, gst_video::VideoFormat::Nv12, &[y + uv], &[0, y], &[1920, 1920]);
		let f = frame_from_sample(&s, none, true).unwrap();
		let d = descriptor(&f);
		assert_eq!((f.width, f.height, d.nb_objects, d.nb_layers), (1920, 1080, 1, 2));
		assert_eq!((d.layers[1].format, d.layers[1].planes[0].offset), (DRM_FORMAT_GR88, y as isize));
		assert_eq!(d.objects[0].format_modifier, DRM_FORMAT_MOD_LINEAR);
		// Without zero-copy (a failed import) the same sample is read by the CPU.
		let f = frame_from_sample(&s, none, false).unwrap();
		assert_eq!(f.format, ff::AVPixelFormat::AV_PIX_FMT_NV12 as c_int);
		// One dmabuf per plane.
		let s = v4l2_sample(sys, gst_video::VideoFormat::Nv12, &[y, uv], &[0, y], &[1920, 1920]);
		let d = descriptor(&frame_from_sample(&s, none, true).unwrap());
		assert_eq!((d.nb_objects, d.layers[1].planes[0].object_index, d.layers[1].planes[0].offset), (2, 1, 0));
		// Three planes: one picture for the driver's sampler.
		let sys = "video/x-raw,format=I420,width=1920,height=1080,framerate=0/1";
		let s = v4l2_sample(sys, gst_video::VideoFormat::I420, &[y + uv], &[0, y, y + uv / 2], &[1920, 960, 960]);
		let d = descriptor(&frame_from_sample(&s, none, true).unwrap());
		assert_eq!((d.nb_layers, d.layers[0].nb_planes, d.layers[0].format), (1, 3, DRM_FORMAT_YUV420));
		assert_eq!(d.layers[0].planes[2].offset, (y + uv / 2) as isize);
	}

	/// The Raspberry Pi's HEVC output as GStreamer describes it (`gstv4l2format.c`): both strides
	/// are the column stride, the chroma starts `height * 128` in.
	#[test]
	fn pi_column_format_becomes_one_picture() {
		assert!(init());
		let caps = "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=(string)\"NV12:0x0700000000000004\",width=1920,height=1080,framerate=0/1";
		let s = v4l2_sample(caps, gst_video::VideoFormat::Nv12, &[1920 * 1632], &[0, 1088 * 128], &[1632, 1632]);
		let d = descriptor(&frame_from_sample(&s, colour_of(None), true).unwrap());
		assert_eq!((d.nb_layers, d.layers[0].format, d.layers[0].nb_planes), (1, DRM_FORMAT_NV12, 2));
		assert_eq!(d.objects[0].format_modifier, DRM_FORMAT_MOD_BROADCOM_SAND128);
		assert_eq!((d.layers[0].planes[1].offset, d.layers[0].planes[1].pitch), (1088 * 128, 1632));
	}

	#[test]
	fn ivf_fixture_splits_into_frames() {
		let aus = fixture_aus(Codec::Av1, TEST_AV1);
		assert!(!aus.is_empty());
		assert_eq!(fixture_aus(Codec::H264, TEST_H264), vec![TEST_H264.to_vec()]);
		assert!(fixture_aus(Codec::H264, &[]).is_empty());
	}

	fn sample_of(desc: &str) -> gst::Sample {
		assert!(init());
		let pipe = gst::parse::launch(&format!("videotestsrc num-buffers=1 ! {desc} ! appsink name=s"))
			.unwrap()
			.downcast::<gst::Pipeline>()
			.unwrap();
		let sink = pipe.by_name("s").unwrap().downcast::<gst_app::AppSink>().unwrap();
		pipe.set_state(gst::State::Playing).unwrap();
		let s = sink.pull_sample().unwrap();
		pipe.set_state(gst::State::Null).unwrap();
		s
	}

	/// System-memory decoder output maps to the presenter's planar / NV12 shapes; a 10-bit one
	/// keeps its depth and the PQ tag (the HDR10 tone-map path).
	#[test]
	fn sysmem_samples_become_presenter_frames() {
		if !init() || gst::ElementFactory::find("videotestsrc").is_none() {
			eprintln!("skipped: no videotestsrc");
			return;
		}
		let pq = (
			ff::AVColorSpace::AVCOL_SPC_BT2020_NCL,
			ff::AVColorRange::AVCOL_RANGE_MPEG,
			ff::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084,
			ff::AVColorPrimaries::AVCOL_PRI_BT2020,
		);
		for (fmt, want, planes) in [
			("NV12", ff::AVPixelFormat::AV_PIX_FMT_NV12, 2),
			("I420", ff::AVPixelFormat::AV_PIX_FMT_YUV420P, 3),
			("Y444", ff::AVPixelFormat::AV_PIX_FMT_YUV444P, 3),
			("P010_10LE", ff::AVPixelFormat::AV_PIX_FMT_P010LE, 2),
			("I420_10LE", ff::AVPixelFormat::AV_PIX_FMT_YUV420P10LE, 3),
		] {
			if fmt.contains("10") && gst::ElementFactory::find("videoconvert").is_none() {
				continue;
			}
			let s = sample_of(&format!("video/x-raw,format={fmt},width=64,height=36"));
			let f = frame_from_sample(&s, pq, false).unwrap_or_else(|e| panic!("{fmt}: {e}"));
			assert_eq!(f.format, want as c_int, "{fmt}");
			assert_eq!((f.width, f.height), (64, 36));
			for p in 0..planes {
				assert!(!f.data[p].is_null() && f.linesize[p] > 0, "{fmt} plane {p}");
			}
			assert_eq!(f.color_trc, ff::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084);
			// The frame owns its pixels: read a byte of every row after the sample is gone.
			drop(s);
			unsafe {
				let _ = *f.data[0].add((f.linesize[0] as usize) * 35 + 63);
			}
		}
	}

	#[test]
	fn hdr_survives_a_parser_that_reports_no_colour() {
		use ff::AVColorTransferCharacteristic::*;
		assert!(init());
		let none: gst::Caps = "video/x-h265".parse().unwrap();
		let pq: gst::Caps = "video/x-raw,format=I420_10LE,colorimetry=bt2100-pq".parse().unwrap();
		let sdr: gst::Caps = "video/x-raw,format=I420,colorimetry=bt709".parse().unwrap();
		assert_eq!(colour_of_sample(Some(&none), Some(&pq)).2, AVCOL_TRC_SMPTE2084);
		// An SDR guess in the output caps does not count as the stream's own description.
		assert_eq!(colour_of_sample(Some(&none), Some(&sdr)).2, AVCOL_TRC_UNSPECIFIED);
	}

	#[test]
	fn colour_from_input_caps() {
		assert!(init());
		let c: gst::Caps = "video/x-h264,colorimetry=bt601".parse().unwrap();
		assert_eq!(colour_of(Some(&c)).0, ff::AVColorSpace::AVCOL_SPC_SMPTE170M);
		let c: gst::Caps = "video/x-h265,colorimetry=bt2100-pq".parse().unwrap();
		let (spc, _, trc, pri) = colour_of(Some(&c));
		assert_eq!(spc, ff::AVColorSpace::AVCOL_SPC_BT2020_NCL);
		assert_eq!(trc, ff::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084);
		assert_eq!(pri, ff::AVColorPrimaries::AVCOL_PRI_BT2020);
		let c: gst::Caps = "video/x-h264".parse().unwrap();
		assert_eq!(colour_of(Some(&c)).0, ff::AVColorSpace::AVCOL_SPC_UNSPECIFIED);
	}

	/// A real decode of the canned keyframes through the selection — needs a parser + decoder
	/// plugin (gst-plugins-bad + gst-libav / dav1d); skipped when the machine has none.
	#[test]
	fn canned_keyframes_decode_when_plugins_exist() {
		if !init() {
			return;
		}
		for codec in [Codec::H264, Codec::H265, Codec::Av1] {
			if candidates(codec).is_empty() {
				eprintln!("skipped {codec:?}: no decoder plugin");
				continue;
			}
			let p = select(codec);
			eprintln!("{codec:?}: {:?}", p.as_ref().map(|p| &p.sel.name));
			assert!(p.is_some(), "{codec:?}: a decoder exists but none validated");
		}
	}

	/// FNV-1a over the visible pixels of a system-memory frame, so decoders can be compared.
	fn picture_hash(f: &ff::AVFrame, mut h: u64) -> u64 {
		use ff::AVPixelFormat::*;
		let (w, hgt) = (f.width as usize, f.height as usize);
		let (cw, ch) = ((w + 1) / 2, (hgt + 1) / 2);
		let is = |x: ff::AVPixelFormat| f.format == x as c_int;
		let planes: Vec<(usize, usize)> = if is(AV_PIX_FMT_YUV444P) {
			vec![(w, hgt); 3]
		} else if is(AV_PIX_FMT_YUV420P10LE) {
			vec![(w * 2, hgt), (cw * 2, ch), (cw * 2, ch)]
		} else if is(AV_PIX_FMT_YUV420P) {
			vec![(w, hgt), (cw, ch), (cw, ch)]
		} else {
			return h;
		};
		for (p, (bytes, rows)) in planes.into_iter().enumerate() {
			for y in 0..rows {
				let row = unsafe { std::slice::from_raw_parts(f.data[p].add(y * f.linesize[p] as usize), bytes) };
				for c in row.chunks(8) {
					let mut b = [0u8; 8];
					b[..c.len()].copy_from_slice(c);
					h = (h ^ u64::from_le_bytes(b)).wrapping_mul(0x0000_0100_0000_01b3);
				}
			}
		}
		h
	}

	/// The access units of a bench stream (see `bench_software_decoders`): (keyframe, bytes).
	pub fn bench_stream(path: &std::path::Path) -> Vec<(bool, Vec<u8>)> {
		let bytes = std::fs::read(path).unwrap();
		let (mut i, mut aus) = (32usize, Vec::new());
		while i + 12 <= bytes.len() {
			let n = u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
			aus.push((bytes[i + 4] == 1, bytes[i + 12..i + 12 + n].to_vec()));
			i += 12 + n;
		}
		aus
	}

	pub fn bench_codec(file_name: &str) -> Codec {
		match file_name.split('-').next().unwrap() {
			"h264" => Codec::H264,
			"h265" => Codec::H265,
			_ => Codec::Av1,
		}
	}

	/// Compare the software decoders on longer streams: `PULSAR_DECODE_BENCH=<dir>` with files
	/// `<h264|h265|av1>-<name>.ivf` (one access unit per IVF frame, pts 1 = keyframe). Prints per
	/// stream and decoder: the output format, a hash of all pictures, how many pictures the output
	/// lags behind the input, the speed, and what a loss of 3 access units does. Never touches a
	/// GPU (only the software candidates); does nothing without the variable.
	#[test]
	fn bench_software_decoders() {
		let Some(dir) = std::env::var_os("PULSAR_DECODE_BENCH") else { return };
		if !init() {
			return;
		}
		let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
		files.sort();
		for path in files.iter().filter(|p| p.extension().is_some_and(|e| e == "ivf")) {
			let name = path.file_stem().unwrap().to_string_lossy().into_owned();
			let codec = bench_codec(&name);
			let aus = bench_stream(path);
			let only = std::env::var("PULSAR_DECODE_ONLY").ok();
			for sel in software_candidates(codec) {
				if only.as_ref().is_some_and(|o| *o != sel.name) {
					continue;
				}
				let head = format!("{name:<22} {:<12}", sel.name);
				// 1. One access unit at a time: the lag, the pixels.
				let pipe = match build(codec, &sel, false, None) {
					Ok(p) => p,
					Err(e) => {
						println!("{head} NO: {e}");
						continue;
					}
				};
				let (mut got, mut hash, mut lag, mut what) = (0usize, 0xcbf2_9ce4_8422_2325u64, 0usize, String::new());
				for (k, (key, au)) in aus.iter().enumerate().take(120) {
					pipe.push(au.clone(), k as u64 * 16_666_667, *key);
					let wait = if got == k { 500 } else { 30 };
					while let Some(s) = pipe.sink.try_pull_sample(gst::ClockTime::from_mseconds(if got > k { 0 } else { wait })) {
						let incaps = pipe.dec.static_pad("sink").and_then(|p| p.current_caps());
						match frame_from_sample(&s, colour_of_sample(incaps.as_deref(), s.caps()), false) {
							Ok(f) => {
								hash = picture_hash(&f, hash);
								what = format!("{}x{} fmt {} trc {:?} spc {:?} {:?}", f.width, f.height, f.format, f.color_trc as i32, f.colorspace as i32, f.color_range as i32);
							}
							Err(e) => what = e,
						}
						got += 1;
						if got > k {
							break;
						}
					}
					lag = lag.max(k + 1 - got.min(k + 1));
					if got == 0 && k >= 20 {
						break;
					}
				}
				let err = pipe.error();
				if got == 0 {
					println!("{head} NO PICTURE {}", err.unwrap_or_default());
					continue;
				}
				// (`lag` counts pictures; a decoder may also hand out old ones one for one.)
				println!("{head} {got}/{} pictures, lag {lag}, {what}, hash {hash:016x} {}", aus.len().min(120), err.unwrap_or_default());
				drop(pipe);
				// 2. Speed: as fast as it takes them.
				let pipe = build(codec, &sel, false, None).unwrap();
				let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
				let n2 = n.clone();
				pipe.sink.set_callbacks(
					gst_app::AppSinkCallbacks::builder()
						.new_sample(move |s| {
							let _ = s.pull_sample();
							n2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
							Ok(gst::FlowSuccess::Ok)
						})
						.build(),
				);
				let t0 = Instant::now();
				for (k, (key, au)) in aus.iter().enumerate() {
					while pipe.busy() && t0.elapsed() < Duration::from_secs(60) {
						std::thread::sleep(Duration::from_micros(200));
					}
					pipe.push(au.clone(), k as u64 * 16_666_667, *key);
				}
				let _ = pipe.src.end_of_stream();
				while !pipe.sink.is_eos() && t0.elapsed() < Duration::from_secs(60) && pipe.error().is_none() {
					std::thread::sleep(Duration::from_millis(1));
				}
				let done = n.load(std::sync::atomic::Ordering::Relaxed);
				println!("{head} {done} pictures, {:.0} fps", done as f64 / t0.elapsed().as_secs_f64());
				drop(pipe);
				// 3. Three access units lost in the middle.
				let pipe = build(codec, &sel, false, None).unwrap();
				crate::stream::rtp::NEED_IDR.store(false, std::sync::atomic::Ordering::Relaxed);
				let (mut after, mut trail, mut last) = (0usize, String::new(), 0u64);
				for (k, (key, au)) in aus.iter().enumerate().take(90) {
					if (30..33).contains(&k) {
						continue;
					}
					pipe.push(au.clone(), k as u64 * 16_666_667, *key);
					let mut n = 0;
					while let Some(s) = pipe.sink.try_pull_sample(gst::ClockTime::from_mseconds(if n == 0 { 60 } else { 0 })) {
						n += 1;
						last = s.buffer().and_then(|b| b.pts()).map_or(0, |t| (t.nseconds() + 1000) / 16_666_667);
					}
					if k >= 33 {
						after += n;
						trail.push(char::from_digit(n as u32, 36).unwrap_or('+'));
					}
				}
				println!(
					"{head} loss: {after}/57 pictures after it ({trail}), picture {last} last of 89, key unit asked: {}, {}",
					crate::stream::rtp::NEED_IDR.load(std::sync::atomic::Ordering::Relaxed),
					pipe.error().map_or("no error".into(), |e| format!("ERROR {e}"))
				);
			}
		}
	}
}
