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
//! 3. NVDEC (`nv{codec}dec`, nvcodec): system-memory NV12 (GStreamer offers no CUDA↔GL
//!    interop to an outside GL context; libav's CUDA path stays in the `libav` build).
//! 4. VA on any other node, V4L2 (stateless / stateful, SoC boards with a mainline kernel):
//!    system-memory output.
//! 5. Software: gst-libav (`avdec_*`, the system's libavcodec behind GStreamer's stable ABI),
//!    openh264 / libde265, dav1d (`dav1ddec`) and libaom for AV1.
//!
//! The decoder's output is either `video/x-raw(memory:DMABuf)` (NV12 / P010, zero-copy
//! candidates only) or system-memory NV12 / I420 / Y42B / Y444 (10-bit formats are shifted to
//! 8 bits, as libav's `ten_bit_to_8`), turned into the presenter's frame shapes by
//! [`frame_from_sample`] (`avshim.rs`).

#![allow(dead_code)]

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
	/// The decoder may hand dmabufs to the presenter (it sits on the display GPU). Only an
	/// attempt: the presenter reports a failed import (`ZC_FAILED_GEN`) and the decode thread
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
		Ok(()) => true,
		Err(e) => {
			eprintln!("pulsar-render: GStreamer init failed: {e}");
			false
		}
	})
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

/// The candidates for `codec`, best first (see the module doc).
fn candidates(codec: Codec) -> Vec<Selected> {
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
	// 3. NVDEC.
	for n in [format!("nv{t}dec"), format!("nv{t}sldec")] {
		if has(&n) {
			out.push(hw(n, None, false));
		}
	}
	// 4. VA elsewhere, V4L2.
	for (n, node) in &va {
		if !out.iter().any(|s| &s.name == n) {
			out.push(hw(n.clone(), node.clone(), false));
		}
	}
	for n in [format!("v4l2sl{t}dec"), format!("v4l2{t}dec")] {
		if has(&n) {
			out.push(hw(n, None, false));
		}
	}
	// 5. Software.
	let sw: &[&str] = match codec {
		Codec::H264 => &["avdec_h264", "openh264dec"],
		Codec::H265 => &["avdec_h265", "libde265dec"],
		Codec::Av1 => &["dav1ddec", "avdec_av1", "av1dec"],
	};
	for n in sw {
		if has(n) {
			out.push(Selected { name: n.to_string(), tier: Tier::Software, node: None, zero_copy: false });
		}
	}
	out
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

	/// The caps the decoder takes its input with — the parser's, which carry the stream's
	/// colour description from the VUI / sequence header when it has one.
	pub fn input_caps(&self) -> Option<gst::Caps> {
		self.dec.static_pad("sink")?.current_caps()
	}
}

/// Build and start a pipeline for `sel`. `dmabuf` = offer zero-copy output caps first;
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
		format!("{DMABUF_CAPS}; {SYSMEM_CAPS}").parse().map_err(|e| format!("caps: {e}"))?
	} else {
		SYSMEM_CAPS.parse().map_err(|e| format!("caps: {e}"))?
	};
	let sink = gst_app::AppSink::builder().caps(&caps).sync(false).max_buffers(4).drop(false).build();
	let parse = gst::ElementFactory::make(parser(codec)).build().ok();
	let mut chain: Vec<&gst::Element> = vec![src.upcast_ref()];
	if let Some(p) = &parse {
		chain.push(p);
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
/// dav1d without frame delay.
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
	if sel.name == "dav1ddec" {
		set_str("max-frame-delay", "1");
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

/// A decoded sample as a presenter frame (`avshim::AVFrame`): a dmabuf sample becomes a
/// two-layer DRM_PRIME descriptor (R8 + GR88, or R16 + GR1616 for P010), a system-memory
/// one points at its mapped planes (10-bit repacked to 8). `colour` = [`colour_of`].
pub fn frame_from_sample(
	sample: &gst::Sample,
	colour: (ff::AVColorSpace, ff::AVColorRange, ff::AVColorTransferCharacteristic, ff::AVColorPrimaries),
) -> Result<ff::AVFrame, String> {
	let caps = sample.caps().ok_or("sample without caps")?;
	let buffer = sample.buffer_owned().ok_or("sample without buffer")?;
	let s = caps.structure(0).ok_or("empty caps")?;
	let dmabuf = caps.features(0).is_some_and(|f| f.contains("memory:DMABuf"));
	let mut f = ff::AVFrame {
		colorspace: colour.0,
		color_range: colour.1,
		color_trc: colour.2,
		color_primaries: colour.3,
		..Default::default()
	};
	if dmabuf {
		let w: i32 = s.get("width").map_err(|e| e.to_string())?;
		let h: i32 = s.get("height").map_err(|e| e.to_string())?;
		let fmt: String = s.get("format").map_err(|e| e.to_string())?;
		let (fourcc, modifier) = if fmt == "DMA_DRM" {
			parse_drm_format(&s.get::<String>("drm-format").map_err(|e| e.to_string())?)
		} else {
			(fmt, DRM_FORMAT_MOD_INVALID)
		};
		let layers = match fourcc.as_str() {
			"NV12" => [DRM_FORMAT_R8, DRM_FORMAT_GR88],
			"P010" | "P010_10LE" => [DRM_FORMAT_R16, DRM_FORMAT_GR1616],
			other => return Err(format!("dmabuf format {other} has no import path")),
		};
		let meta = buffer.meta::<gst_video::VideoMeta>().ok_or("dmabuf without video meta")?;
		if meta.n_planes() < 2 {
			return Err("dmabuf with fewer than 2 planes".into());
		}
		let mut d = Box::new(ff::AVDRMFrameDescriptor::default());
		for p in 0..2usize {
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
			let fd = m
				.downcast_memory_ref::<gstreamer_allocators::DmaBufMemory>()
				.ok_or("not a dmabuf memory")?
				.fd();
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
			d.layers[p].format = layers[p];
			d.layers[p].nb_planes = 1;
			d.layers[p].planes[0] = ff::AVDRMPlaneDescriptor {
				object_index: oi as c_int,
				offset: in_mem as isize,
				pitch: meta.stride()[p] as isize,
			};
		}
		d.nb_layers = 2;
		f.width = w;
		f.height = h;
		f.format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int;
		f.data[0] = (&*d as *const ff::AVDRMFrameDescriptor) as *mut u8;
		f.keep = Some(Arc::new(Hold((buffer, d))));
		return Ok(f);
	}
	let info = gst_video::VideoInfo::from_caps(caps).map_err(|e| e.to_string())?;
	let frame = gst_video::VideoFrame::from_buffer_readable(buffer, &info).map_err(|_| "map failed")?;
	let (w, h) = (info.width() as usize, info.height() as usize);
	f.width = w as c_int;
	f.height = h as c_int;
	use gst_video::VideoFormat as V;
	use ff::AVPixelFormat::*;
	let direct = match info.format() {
		V::Nv12 => Some((AV_PIX_FMT_NV12, 2)),
		V::I420 => Some((AV_PIX_FMT_YUV420P, 3)),
		V::Y42b => Some((AV_PIX_FMT_YUV422P, 3)),
		V::Y444 => Some((AV_PIX_FMT_YUV444P, 3)),
		_ => None,
	};
	if let Some((fmt, planes)) = direct {
		for p in 0..planes {
			f.data[p] = frame.plane_data(p as u32).map_err(|e| e.to_string())?.as_ptr() as *mut u8;
			f.linesize[p] = frame.plane_stride()[p];
		}
		f.format = fmt as c_int;
		f.keep = Some(Arc::new(Hold(frame)));
		return Ok(f);
	}
	// 10-bit (an HDR10 stream): the top 8 bits, the PQ tag kept — what libav's `ten_bit_to_8`
	// does for the GL upload path.
	let (out_fmt, planes, shift) = match info.format() {
		V::P01010le => (AV_PIX_FMT_NV12, 2usize, 8u32),
		V::I42010le => (AV_PIX_FMT_YUV420P, 3, 2),
		other => return Err(format!("decoder output {other:?} is not displayable")),
	};
	let (cw, ch) = ((w + 1) / 2, (h + 1) / 2);
	let mut out: Vec<Vec<u8>> = Vec::with_capacity(planes);
	for p in 0..planes {
		let (sw, sh) = match (p, planes) {
			(0, _) => (w, h),
			(_, 3) => (cw, ch),
			_ => (cw * 2, ch),
		};
		let src = frame.plane_data(p as u32).map_err(|e| e.to_string())?;
		let stride = frame.plane_stride()[p] as usize;
		let mut dst = vec![0u8; sw * sh];
		for y in 0..sh {
			let row = &src[y * stride..];
			for x in 0..sw {
				let v = u16::from_le_bytes([row[2 * x], row[2 * x + 1]]);
				dst[y * sw + x] = (v >> shift).min(255) as u8;
			}
		}
		f.linesize[p] = sw as c_int;
		out.push(dst);
	}
	for (p, plane) in out.iter_mut().enumerate() {
		f.data[p] = plane.as_mut_ptr();
	}
	f.format = out_fmt as c_int;
	f.keep = Some(Arc::new(Hold(out)));
	Ok(f)
}

// ---------------------------------------------------------------------------------------------
// Validation + selection
// ---------------------------------------------------------------------------------------------

/// Decode `aus` with `sel` and wait for one presentable picture.
fn validate(codec: Codec, sel: &Selected, aus: &[Vec<u8>]) -> bool {
	let pipe = match build(codec, sel, sel.zero_copy, None) {
		Ok(p) => p,
		Err(e) => {
			eprintln!("pulsar-render: {e}");
			return false;
		}
	};
	for (i, au) in aus.iter().enumerate() {
		if !pipe.push(au.clone(), i as u64 * 33_333_333, i == 0) {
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
			return match frame_from_sample(&sample, colour_of(None)) {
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
		if !validate(codec, &cand, &base) {
			eprintln!("pulsar-render: decoder {} failed validation", cand.name);
			continue;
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
mod tests {
	use super::*;

	#[test]
	fn drm_format_and_va_node_names() {
		assert_eq!(parse_drm_format("NV12:0x0100000000000002"), ("NV12".into(), 0x0100_0000_0000_0002));
		assert_eq!(parse_drm_format("NV12"), ("NV12".into(), 0));
		assert_eq!(va_node("varenderD129h264dec").as_deref(), Some("/dev/dri/renderD129"));
		assert_eq!(va_node("varenderD130av1dec").as_deref(), Some("/dev/dri/renderD130"));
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
	/// is shifted to 8 bits with the PQ tag kept (the HDR10 tone-map path).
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
			("P010_10LE", ff::AVPixelFormat::AV_PIX_FMT_NV12, 2),
			("I420_10LE", ff::AVPixelFormat::AV_PIX_FMT_YUV420P, 3),
		] {
			if fmt.contains("10") && gst::ElementFactory::find("videoconvert").is_none() {
				continue;
			}
			let s = sample_of(&format!("video/x-raw,format={fmt},width=64,height=36"));
			let f = frame_from_sample(&s, pq).unwrap_or_else(|e| panic!("{fmt}: {e}"));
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
}
