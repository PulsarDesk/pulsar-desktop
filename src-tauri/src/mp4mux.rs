//! A minimal MP4 (ISO-BMFF) writer for the replay clip (`replay.rs`): the buffered access units
//! go into the file as they are (no re-encode, no ffmpeg CLI).
//!
//! One video track, one chunk, `ftyp` + `moov` + `mdat` in that order (the index first, like
//! ffmpeg's `+faststart`, so a player starts at once). Time scale 90 kHz: every sample keeps its
//! RTP time, variable frame rate included. Pulsar streams carry no B-frames, so decode order =
//! presentation order (no `ctts`).
//!
//! * H.264 → `avc1` + `avcC`, HEVC → `hvc1` + `hvcC` (plays in QuickTime too). Annex-B start
//!   codes become 4-byte lengths; access unit delimiters and filler data are dropped. Every
//!   parameter set of the clip goes into the sample entry and out of the samples, as those two
//!   entry types ask. Only when a set changes under the same id (a resolution change inside the
//!   clip) do all of them stay in the samples too, so the second half still decodes.
//! * AV1 → `av01` + `av1C` (the sequence header OBU); temporal delimiters, tile lists and
//!   padding are dropped, as the AV1-in-ISOBMFF binding asks.
//!
//! The picture size (cropped) and the colour description (`colr`) come from the sequence
//! parameter set / sequence header ([`stream_info`]); HDR10 static metadata (`mdcv`, `clli`) from
//! the SEI messages / metadata OBUs.

use std::path::Path;

use crate::replay::{Stored, VCodec};

/// The sample entry clock: RTP video time.
const TIMESCALE: u32 = 90_000;
/// The movie header clock: the media's own, so the track is exactly as long as its samples.
const MOVIE_TIMESCALE: u32 = TIMESCALE;
/// The last sample has no successor to time it: it repeats the gap before it, up to this (a
/// stall just before the end must not freeze the last picture for as long again).
const MAX_LAST: u32 = TIMESCALE;
/// Sizes above this are a misparsed header.
const MAX_SIDE: u64 = 16_384;

// ---- Bitstream parsing ---------------------------------------------------------------------

/// What the sample entry needs from the stream's parameter sets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamInfo {
	pub width: u32,
	pub height: u32,
	pub bit_depth: u8,
	/// The colour description, when the stream carries one.
	pub color: Option<Color>,
	/// HDR10 mastering display metadata, as the `mdcv` box body.
	mdcv: Option<[u8; 24]>,
	/// HDR10 content light level, as the `clli` box body.
	clli: Option<[u8; 4]>,
	/// H.264 / HEVC: a parameter set changes inside the clip, so the samples keep theirs.
	inband_sets: bool,
	/// The decoder configuration record (`avcC` / `hvcC` / `av1C` payload).
	config: Vec<u8>,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl StreamInfo {
	/// The decoder configuration record, as the sample entry carries it.
	pub fn config(&self) -> &[u8] {
		&self.config
	}
}

/// The colour description of a stream (ITU-T H.273 code points; 2 = unspecified).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
	pub primaries: u8,
	pub transfer: u8,
	pub matrix: u8,
	pub full_range: bool,
}

/// MSB-first bit reader over an RBSP (emulation prevention already removed).
struct Bits<'a> {
	d: &'a [u8],
	pos: usize,
}

impl<'a> Bits<'a> {
	fn new(d: &'a [u8]) -> Self {
		Bits { d, pos: 0 }
	}

	fn bit(&mut self) -> Option<u32> {
		let b = *self.d.get(self.pos / 8)?;
		let v = (b >> (7 - self.pos % 8)) & 1;
		self.pos += 1;
		Some(v as u32)
	}

	fn u(&mut self, n: u32) -> Option<u32> {
		let mut v = 0u32;
		for _ in 0..n {
			v = (v << 1) | self.bit()?;
		}
		Some(v)
	}

	fn skip(&mut self, n: usize) -> Option<()> {
		self.pos += n;
		(self.pos <= self.d.len() * 8).then_some(())
	}

	/// Exp-Golomb unsigned.
	fn ue(&mut self) -> Option<u32> {
		let mut zeros = 0;
		while self.bit()? == 0 {
			zeros += 1;
			if zeros > 31 {
				return None;
			}
		}
		Some(((1u64 << zeros) - 1 + self.u(zeros)? as u64) as u32)
	}

	/// Exp-Golomb signed.
	fn se(&mut self) -> Option<i32> {
		let k = self.ue()? as i64;
		Some(if k % 2 == 1 { ((k + 1) / 2) as i32 } else { -(k / 2) as i32 })
	}

	/// AV1 `uvlc()`.
	fn uvlc(&mut self) -> Option<u32> {
		let mut zeros = 0;
		while self.bit()? == 0 {
			zeros += 1;
		}
		if zeros >= 32 {
			return Some(u32::MAX);
		}
		Some(self.u(zeros)? + ((1u64 << zeros) - 1) as u32)
	}
}

/// NAL payload → RBSP (drops the emulation-prevention `03` of every `00 00 03`).
fn rbsp(nal: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(nal.len());
	let mut zeros = 0;
	for &b in nal {
		if zeros >= 2 && b == 3 {
			zeros = 0;
			continue;
		}
		zeros = if b == 0 { zeros + 1 } else { 0 };
		out.push(b);
	}
	out
}

/// Coded size minus the crop (in `unit`s of luma samples), when it is a sane picture size.
fn cropped(coded: (u64, u64), unit: (u64, u64), crop: [u32; 4]) -> Option<(u32, u32)> {
	let [l, r, t, b] = crop.map(u64::from);
	let w = coded.0.checked_sub(unit.0 * (l + r))?;
	let h = coded.1.checked_sub(unit.1 * (t + b))?;
	((1..=MAX_SIDE).contains(&w) && (1..=MAX_SIDE).contains(&h)).then_some((w as u32, h as u32))
}

/// The start of the H.264 / HEVC VUI, which both codecs share, up to the colour description.
fn vui_color(b: &mut Bits) -> Option<Option<Color>> {
	if b.bit()? == 1 && b.u(8)? == 255 {
		b.skip(32)?; // sar_width, sar_height
	}
	if b.bit()? == 1 {
		b.skip(1)?; // overscan_appropriate_flag
	}
	if b.bit()? == 0 {
		return Some(None); // no video_signal_type
	}
	b.skip(3)?; // video_format
	let full_range = b.bit()? == 1;
	let mut c = Color { primaries: 2, transfer: 2, matrix: 2, full_range };
	if b.bit()? == 1 {
		c.primaries = b.u(8)? as u8;
		c.transfer = b.u(8)? as u8;
		c.matrix = b.u(8)? as u8;
	}
	Some(Some(c))
}

/// H.264 SPS facts.
struct H264Sps {
	width: u32,
	height: u32,
	chroma: u32,
	depth_y: u32,
	depth_c: u32,
	color: Option<Color>,
}

/// Parse an H.264 SPS (NAL incl. its 1-byte header).
fn h264_sps(nal: &[u8]) -> Option<H264Sps> {
	let r = rbsp(nal.get(1..)?);
	let mut b = Bits::new(&r);
	let profile = b.u(8)?;
	b.skip(16)?; // constraint flags + level
	b.ue()?; // seq_parameter_set_id
	let (mut chroma, mut depth_y, mut depth_c) = (1, 8, 8);
	if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
		chroma = b.ue()?;
		if chroma == 3 {
			b.skip(1)?; // separate_colour_plane_flag
		}
		if chroma > 3 {
			return None;
		}
		depth_y = b.ue()?.checked_add(8).filter(|d| *d <= 14)?;
		depth_c = b.ue()?.checked_add(8).filter(|d| *d <= 14)?;
		b.skip(1)?; // qpprime_y_zero_transform_bypass_flag
		if b.bit()? == 1 {
			for i in 0..if chroma == 3 { 12 } else { 8 } {
				if b.bit()? == 1 {
					let size = if i < 6 { 16 } else { 64 };
					let (mut last, mut next) = (8i32, 8i32);
					for _ in 0..size {
						if next != 0 {
							next = (last + b.se()? + 256) % 256;
						}
						if next != 0 {
							last = next;
						}
					}
				}
			}
		}
	}
	b.ue()?; // log2_max_frame_num_minus4
	match b.ue()? {
		0 => {
			b.ue()?;
		}
		1 => {
			b.skip(1)?;
			b.se()?;
			b.se()?;
			for _ in 0..b.ue()? {
				b.se()?;
			}
		}
		_ => {}
	}
	b.ue()?; // max_num_ref_frames
	b.skip(1)?; // gaps_in_frame_num_value_allowed_flag
	let w_mbs = b.ue()? as u64 + 1;
	let h_units = b.ue()? as u64 + 1;
	let field = 2 - b.bit()? as u64; // 2 = frame_mbs_only_flag off
	if field == 2 {
		b.skip(1)?; // mb_adaptive_frame_field_flag
	}
	b.skip(1)?; // direct_8x8_inference_flag
	let crop = if b.bit()? == 1 { [b.ue()?, b.ue()?, b.ue()?, b.ue()?] } else { [0; 4] };
	let (sub_w, sub_h) = match chroma {
		1 => (2, 2),
		2 => (2, 1),
		_ => (1, 1),
	};
	let (width, height) = cropped((w_mbs * 16, field * h_units * 16), (sub_w, sub_h * field), crop)?;
	// The colour description is optional: a VUI that does not parse leaves it out.
	let color = if b.bit() == Some(1) { vui_color(&mut b).flatten() } else { None };
	Some(H264Sps { width, height, chroma, depth_y, depth_c, color })
}

/// HEVC SPS facts for the `hvcC` record.
struct HevcSps {
	width: u32,
	height: u32,
	chroma: u32,
	depth_y: u32,
	depth_c: u32,
	/// general_profile_space .. general_level_idc (12 bytes).
	ptl: [u8; 12],
	sub_layers: u32,
	temporal_nesting: u32,
	color: Option<Color>,
}

/// Read an HEVC SPS up to its id: (sps_max_sub_layers_minus1, temporal nesting, id).
fn hevc_sps_head(b: &mut Bits) -> Option<(u32, u32, u32)> {
	b.skip(4)?; // sps_video_parameter_set_id
	let max_sub_layers_minus1 = b.u(3)?;
	let temporal_nesting = b.u(1)?;
	b.skip(96)?; // general profile_tier_level
	let mut prof = [false; 8];
	let mut lvl = [false; 8];
	for i in 0..max_sub_layers_minus1 as usize {
		prof[i] = b.bit()? == 1;
		lvl[i] = b.bit()? == 1;
	}
	if max_sub_layers_minus1 > 0 {
		for _ in max_sub_layers_minus1..8 {
			b.skip(2)?;
		}
	}
	for i in 0..max_sub_layers_minus1 as usize {
		if prof[i] {
			b.skip(88)?;
		}
		if lvl[i] {
			b.skip(8)?;
		}
	}
	Some((max_sub_layers_minus1, temporal_nesting, b.ue()?))
}

/// Skip `scaling_list_data()`.
fn hevc_scaling_lists(b: &mut Bits) -> Option<()> {
	for size in 0..4u32 {
		for _ in (0..6).step_by(if size == 3 { 3 } else { 1 }) {
			if b.bit()? == 0 {
				b.ue()?; // scaling_list_pred_matrix_id_delta
			} else {
				if size > 1 {
					b.se()?; // scaling_list_dc_coef_minus8
				}
				for _ in 0..64.min(1u32 << (4 + (size << 1))) {
					b.se()?;
				}
			}
		}
	}
	Some(())
}

/// Read an HEVC SPS from after its bit depths to the VUI's colour description.
fn hevc_sps_color(b: &mut Bits, max_sub_layers_minus1: u32) -> Option<Option<Color>> {
	let poc_bits = b.ue()? + 4;
	if poc_bits > 16 {
		return None;
	}
	let first = if b.bit()? == 1 { 0 } else { max_sub_layers_minus1 };
	for _ in first..=max_sub_layers_minus1 {
		for _ in 0..3 {
			b.ue()?; // max_dec_pic_buffering, max_num_reorder, max_latency_increase
		}
	}
	for _ in 0..6 {
		b.ue()?; // coding / transform block sizes, transform hierarchy depths
	}
	if b.bit()? == 1 && b.bit()? == 1 {
		hevc_scaling_lists(b)?;
	}
	b.skip(2)?; // amp_enabled_flag, sample_adaptive_offset_enabled_flag
	if b.bit()? == 1 {
		b.skip(8)?; // pcm sample bit depths
		b.ue()?;
		b.ue()?;
		b.skip(1)?; // pcm_loop_filter_disabled_flag
	}
	// st_ref_pic_set(): a predicted set is as long as its reference says.
	let sets = b.ue()?;
	if sets > 64 {
		return None;
	}
	let mut deltas = 0u32; // NumDeltaPocs of the previous set
	for i in 0..sets {
		if i > 0 && b.bit()? == 1 {
			b.skip(1)?; // delta_rps_sign
			b.ue()?; // abs_delta_rps_minus1
			let mut n = 0;
			for _ in 0..=deltas {
				let used = b.bit()? == 1;
				if used || b.bit()? == 1 {
					n += 1;
				}
			}
			deltas = n;
		} else {
			let (neg, pos) = (b.ue()?, b.ue()?);
			if neg > 16 || pos > 16 {
				return None;
			}
			for _ in 0..neg + pos {
				b.ue()?;
				b.skip(1)?;
			}
			deltas = neg + pos;
		}
	}
	if b.bit()? == 1 {
		let n = b.ue()?;
		if n > 32 {
			return None;
		}
		b.skip(n as usize * (poc_bits as usize + 1))?;
	}
	b.skip(2)?; // sps_temporal_mvp_enabled_flag, strong_intra_smoothing_enabled_flag
	if b.bit()? == 0 {
		return Some(None);
	}
	vui_color(b)
}

fn hevc_sps(nal: &[u8]) -> Option<HevcSps> {
	let r = rbsp(nal.get(2..)?);
	let mut b = Bits::new(&r);
	let ptl: [u8; 12] = r.get(1..13)?.try_into().ok()?;
	let (max_sub_layers_minus1, temporal_nesting, _) = hevc_sps_head(&mut b)?;
	let chroma = b.ue()?;
	if chroma > 3 {
		return None;
	}
	if chroma == 3 {
		b.skip(1)?; // separate_colour_plane_flag
	}
	let coded = (b.ue()? as u64, b.ue()? as u64);
	let crop = if b.bit()? == 1 { [b.ue()?, b.ue()?, b.ue()?, b.ue()?] } else { [0; 4] };
	let unit = match chroma {
		1 => (2, 2),
		2 => (2, 1),
		_ => (1, 1),
	};
	let (width, height) = cropped(coded, unit, crop)?;
	let depth_y = b.ue()?.checked_add(8).filter(|d| *d <= 16)?;
	let depth_c = b.ue()?.checked_add(8).filter(|d| *d <= 16)?;
	Some(HevcSps {
		width,
		height,
		chroma,
		depth_y,
		depth_c,
		ptl,
		sub_layers: max_sub_layers_minus1 + 1,
		temporal_nesting,
		// Optional, like H.264's.
		color: hevc_sps_color(&mut b, max_sub_layers_minus1).flatten(),
	})
}

/// AV1 sequence header facts.
struct Av1Seq {
	width: u32,
	height: u32,
	/// `av1C` bytes 1..=3.
	config: [u8; 3],
	depth: u8,
	color: Option<Color>,
}

/// What follows the header (and size field) of an OBU.
pub(crate) fn obu_payload(obu: &[u8]) -> Option<&[u8]> {
	let h = *obu.first()?;
	let mut p = 1 + usize::from(h & 0x04 != 0);
	if h & 0x02 != 0 {
		p += crate::replay::read_leb128(obu, p).1;
	}
	obu.get(p..)
}

fn av1_seq(obu: &[u8]) -> Option<Av1Seq> {
	let mut b = Bits::new(obu_payload(obu)?);
	let profile = b.u(3)?;
	b.skip(1)?; // still_picture
	let reduced = b.u(1)?;
	let (mut level, mut tier0) = (0u32, 0u32);
	if reduced == 1 {
		level = b.u(5)?;
	} else {
		let timing = b.u(1)?;
		let mut decoder_model = 0;
		let mut buf_delay_len = 0;
		if timing == 1 {
			b.skip(64)?;
			if b.u(1)? == 1 {
				b.uvlc()?;
			}
			decoder_model = b.u(1)?;
			if decoder_model == 1 {
				buf_delay_len = b.u(5)? + 1;
				b.skip(32)?;
				b.skip(10)?;
			}
		}
		let initial_display_delay = b.u(1)?;
		let ops = b.u(5)? + 1;
		for i in 0..ops {
			b.skip(12)?; // operating_point_idc
			let l = b.u(5)?;
			let t = if l > 7 { b.u(1)? } else { 0 };
			if i == 0 {
				level = l;
				tier0 = t;
			}
			if decoder_model == 1 && b.u(1)? == 1 {
				b.skip(2 * buf_delay_len as usize + 1)?;
			}
			if initial_display_delay == 1 && b.u(1)? == 1 {
				b.skip(4)?;
			}
		}
	}
	let wb = b.u(4)? + 1;
	let hb = b.u(4)? + 1;
	let w = b.u(wb)? + 1;
	let hh = b.u(hb)? + 1;
	if reduced == 0 && b.u(1)? == 1 {
		b.skip(7)?; // delta_frame_id_length_minus_2 + additional_frame_id_length_minus_1
	}
	b.skip(3)?; // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
	if reduced == 0 {
		b.skip(4)?; // interintra, masked, warped, dual_filter
		let order_hint = b.u(1)?;
		if order_hint == 1 {
			b.skip(2)?; // jnt_comp, ref_frame_mvs
		}
		let force_sct = if b.u(1)? == 1 { 2 } else { b.u(1)? };
		if force_sct > 0 && b.u(1)? == 0 {
			b.skip(1)?; // seq_force_integer_mv
		}
		if order_hint == 1 {
			b.skip(3)?;
		}
	}
	b.skip(3)?; // superres, cdef, restoration
	// color_config()
	let high = b.u(1)?;
	let twelve = if profile == 2 && high == 1 { b.u(1)? } else { 0 };
	let depth: u8 = if twelve == 1 { 12 } else if high == 1 { 10 } else { 8 };
	let mono = if profile == 1 { 0 } else { b.u(1)? };
	let described = b.u(1)? == 1;
	let (cp, tc, mc) = if described { (b.u(8)?, b.u(8)?, b.u(8)?) } else { (2, 2, 2) };
	let srgb = mono == 0 && (cp, tc, mc) == (1, 13, 0);
	let full_range = srgb || b.u(1)? == 1;
	let (sx, sy) = if mono == 1 {
		(1, 1)
	} else if srgb {
		(0, 0)
	} else {
		match profile {
			0 => (1, 1),
			1 => (0, 0),
			_ if depth == 12 => {
				let sx = b.u(1)?;
				(sx, if sx == 1 { b.u(1)? } else { 0 })
			}
			_ => (1, 0),
		}
	};
	let csp = if mono == 0 && sx == 1 && sy == 1 { b.u(2)? } else { 0 };
	Some(Av1Seq {
		width: w,
		height: hh,
		config: [
			((profile << 5) | level) as u8,
			((tier0 << 7) | (high << 6) | (twelve << 5) | (mono << 4) | (sx << 3) | (sy << 2) | csp) as u8,
			0,
		],
		depth,
		color: (described || full_range).then_some(Color { primaries: cp as u8, transfer: tc as u8, matrix: mc as u8, full_range }),
	})
}

fn h264_t(n: &[u8]) -> u8 {
	n.first().map_or(0, |b| b & 0x1f)
}

fn hevc_t(n: &[u8]) -> u8 {
	n.first().map_or(0, |b| (b >> 1) & 0x3f)
}

/// Is this an access unit delimiter or filler data (neither belongs in a sample)?
fn nal_dropped(codec: VCodec, n: &[u8]) -> bool {
	match codec {
		VCodec::H264 => n.is_empty() || matches!(h264_t(n), 9 | 12),
		VCodec::Hevc => n.len() < 2 || matches!(hevc_t(n), 35 | 38),
		VCodec::Av1 => false,
	}
}

/// A parameter set's place in the configuration record: (0 VPS / 1 SPS / 2 PPS, its id).
fn param_key(codec: VCodec, n: &[u8]) -> Option<(u8, u32)> {
	// The ids sit at the start: no need to unescape a whole NAL.
	let head = &n[..n.len().min(200)];
	match (codec, if codec == VCodec::H264 { h264_t(n) } else { hevc_t(n) }) {
		(VCodec::H264, 7) => Some((1, Bits::new(&rbsp(head.get(4..)?)).ue()?)),
		(VCodec::H264, 8) => Some((2, Bits::new(&rbsp(head.get(1..)?)).ue()?)),
		(VCodec::Hevc, 32) => Some((0, Bits::new(&rbsp(head.get(2..)?)).u(4)?)),
		(VCodec::Hevc, 33) => Some((1, hevc_sps_head(&mut Bits::new(&rbsp(head.get(2..)?)))?.2)),
		(VCodec::Hevc, 34) => Some((2, Bits::new(&rbsp(head.get(2..)?)).ue()?)),
		_ => None,
	}
}

/// Every parameter set of the clip, one per kind and id (the first content seen), and whether
/// one of them changes later on.
fn collect_sets(codec: VCodec, aus: &[Stored]) -> (Vec<((u8, u32), &[u8])>, bool) {
	let mut sets: Vec<((u8, u32), &[u8])> = Vec::new();
	let mut changes = false;
	for a in aus {
		for n in crate::replay::split_annexb(&a.data) {
			let Some(k) = param_key(codec, n) else { continue };
			match sets.iter().find(|(x, _)| *x == k) {
				Some((_, have)) => changes |= *have != n,
				None => sets.push((k, n)),
			}
		}
	}
	(sets, changes)
}

/// HDR10 static metadata as the `mdcv` / `clli` box bodies.
type HdrMeta = (Option<[u8; 24]>, Option<[u8; 4]>);

/// From the SEI messages of an H.264 / HEVC stream: the boxes hold the payloads as they are.
fn sei_hdr(codec: VCodec, aus: &[Stored]) -> HdrMeta {
	let (mut mdcv, mut clli) = (None, None);
	// The encoders send them with the keyframes.
	for a in aus.iter().enumerate().filter(|(i, a)| *i == 0 || a.key).map(|(_, a)| a) {
		for n in crate::replay::split_annexb(&a.data) {
			let hdr = match codec {
				VCodec::H264 if h264_t(n) == 6 => 1,
				VCodec::Hevc if hevc_t(n) == 39 && n.len() > 2 => 2,
				_ => continue,
			};
			let r = rbsp(&n[hdr..]);
			let mut p = 0;
			// sei_message(): ff-extended type and size, until the trailing bits.
			while p + 2 < r.len() {
				let mut v = [0usize; 2];
				for x in &mut v {
					while r.get(p) == Some(&0xff) {
						*x += 255;
						p += 1;
					}
					*x += r.get(p).copied().unwrap_or(0) as usize;
					p += 1;
				}
				let [kind, size] = v;
				let Some(body) = r.get(p..p + size) else { break };
				match kind {
					137 => mdcv = body.get(..24).and_then(|b| b.try_into().ok()),
					144 => clli = body.get(..4).and_then(|b| b.try_into().ok()),
					_ => {}
				}
				p += size;
			}
		}
		if mdcv.is_some() && clli.is_some() {
			break;
		}
	}
	(mdcv, clli)
}

/// From AV1's metadata OBUs: other fixed-point units, and the primaries as R, G, B.
fn av1_hdr(aus: &[Stored]) -> HdrMeta {
	const OBU_METADATA: u8 = 5;
	let (mut mdcv, mut clli) = (None, None);
	for a in aus.iter().enumerate().filter(|(i, a)| *i == 0 || a.key).map(|(_, a)| a) {
		for (_, o) in crate::replay::av1_obus(&a.data).into_iter().filter(|(t, _)| *t == OBU_METADATA) {
			let Some(p) = obu_payload(o) else { continue };
			let (kind, n) = crate::replay::read_leb128(p, 0);
			let b = &p[n..];
			match kind {
				1 if b.len() >= 4 => clli = b[..4].try_into().ok(),
				2 if b.len() >= 24 => {
					let be = |i: usize, len: usize| b[i..i + len].iter().fold(0u64, |v, &x| (v << 8) | x as u64);
					let mut m = [0u8; 24];
					// Chromaticities 0.16 → 1/50000, reordered to G, B, R, white point.
					for (to, from) in [1usize, 2, 0, 3].into_iter().enumerate() {
						for c in 0..2 {
							let v = ((be(from * 4 + c * 2, 2) * 50_000 + 32_768) >> 16) as u16;
							m[to * 4 + c * 2..][..2].copy_from_slice(&v.to_be_bytes());
						}
					}
					// Luminances 24.8 and 18.14 → 1/10000 nit.
					let hi = ((be(16, 4) * 10_000 + 128) >> 8).min(u32::MAX as u64) as u32;
					let lo = ((be(20, 4) * 10_000 + 8_192) >> 14).min(u32::MAX as u64) as u32;
					m[16..20].copy_from_slice(&hi.to_be_bytes());
					m[20..].copy_from_slice(&lo.to_be_bytes());
					mdcv = Some(m);
				}
				_ => {}
			}
		}
		if mdcv.is_some() && clli.is_some() {
			break;
		}
	}
	(mdcv, clli)
}

/// A configuration record's length-prefixed NAL; `None` when it cannot hold it.
fn push_set(c: &mut Vec<u8>, n: &[u8]) -> Option<()> {
	c.extend_from_slice(&u16::try_from(n.len()).ok()?.to_be_bytes());
	c.extend_from_slice(n);
	Some(())
}

/// The sample entry facts from the parameter sets in `aus`.
pub fn stream_info(codec: VCodec, aus: &[Stored]) -> Option<StreamInfo> {
	if codec == VCodec::Av1 {
		let seq = aus.iter().find_map(|a| {
			crate::replay::av1_obus(&a.data).into_iter().find(|(t, _)| *t == crate::replay::OBU_SEQ).map(|(_, o)| o)
		})?;
		let s = av1_seq(seq)?;
		let mut config = vec![0x81]; // marker, version 1
		config.extend_from_slice(&s.config);
		config.extend_from_slice(seq);
		let (mdcv, clli) = av1_hdr(aus);
		return Some(StreamInfo {
			width: s.width,
			height: s.height,
			bit_depth: s.depth,
			color: s.color,
			mdcv,
			clli,
			inband_sets: false,
			config,
		});
	}
	let (sets, inband_sets) = collect_sets(codec, aus);
	let of = |kind: u8| sets.iter().filter(|((k, _), _)| *k == kind).map(|(_, n)| *n).collect::<Vec<_>>();
	let (vps, sps, pps) = (of(0), of(1), of(2));
	let first = *sps.first()?;
	if pps.is_empty() {
		return None;
	}
	let (mdcv, clli) = sei_hdr(codec, aus);
	if codec == VCodec::H264 {
		let s = h264_sps(first)?;
		let mut c = vec![1, first[1], first[2], first[3], 0xff];
		let (n_sps, n_pps) = (sps.len().min(31), pps.len().min(255));
		c.push(0xe0 | n_sps as u8);
		for n in &sps[..n_sps] {
			push_set(&mut c, n)?;
		}
		c.push(n_pps as u8);
		for n in &pps[..n_pps] {
			push_set(&mut c, n)?;
		}
		// Chroma / bit-depth extension: every profile above Main / Extended (as ffmpeg writes it).
		if !matches!(first[1], 66 | 77 | 88) {
			c.extend_from_slice(&[0xfc | s.chroma as u8, 0xf8 | (s.depth_y - 8) as u8, 0xf8 | (s.depth_c - 8) as u8, 0]);
		}
		return Some(StreamInfo {
			width: s.width,
			height: s.height,
			bit_depth: s.depth_y as u8,
			color: s.color,
			mdcv,
			clli,
			inband_sets,
			config: c,
		});
	}
	if vps.is_empty() {
		return None;
	}
	let s = hevc_sps(first)?;
	let mut c = vec![1];
	c.extend_from_slice(&s.ptl);
	c.extend_from_slice(&[0xf0, 0x00, 0xfc]);
	c.push(0xfc | s.chroma as u8);
	c.push(0xf8 | (s.depth_y - 8) as u8);
	c.push(0xf8 | (s.depth_c - 8) as u8);
	c.extend_from_slice(&[0, 0]);
	c.push(((s.sub_layers.min(7) << 3) | (s.temporal_nesting << 2) | 3) as u8);
	c.push(3);
	// array_completeness: no further sets of this kind in the samples.
	let complete = if inband_sets { 0 } else { 0x80 };
	for (t, sets) in [(32u8, &vps), (33, &sps), (34, &pps)] {
		c.push(complete | t);
		c.extend_from_slice(&(sets.len() as u16).to_be_bytes());
		for n in sets {
			push_set(&mut c, n)?;
		}
	}
	Some(StreamInfo {
		width: s.width,
		height: s.height,
		bit_depth: s.depth_y as u8,
		color: s.color,
		mdcv,
		clli,
		inband_sets,
		config: c,
	})
}

/// The first parameter-set NALs (no start codes) of an H.264 (SPS, PPS) / HEVC (VPS, SPS, PPS)
/// stream, in that order — what a decoder's format description is built from. `None` for AV1
/// or when one is missing.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn parameter_sets(codec: VCodec, aus: &[Stored]) -> Option<Vec<Vec<u8>>> {
	let types: &[u8] = match codec {
		VCodec::H264 => &[7, 8],
		VCodec::Hevc => &[32, 33, 34],
		VCodec::Av1 => return None,
	};
	let mut found: Vec<Option<Vec<u8>>> = vec![None; types.len()];
	for a in aus {
		for n in crate::replay::split_annexb(&a.data) {
			let t = if codec == VCodec::H264 { h264_t(n) } else { hevc_t(n) };
			if let Some(i) = types.iter().position(|&x| x == t) {
				if found[i].is_none() {
					found[i] = Some(n.to_vec());
				}
			}
		}
		if found.iter().all(Option::is_some) {
			break;
		}
	}
	found.into_iter().collect()
}

/// One access unit as an MP4 sample (4-byte NAL lengths / AV1 OBUs without the temporal
/// delimiter) — also what VideoToolbox takes.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn sample_bytes(codec: VCodec, au: &[u8]) -> Vec<u8> {
	let parts = sample_parts(codec, au, true);
	let mut v = Vec::with_capacity(sample_size(&parts));
	for (len, b) in parts {
		if len {
			v.extend_from_slice(&(b.len() as u32).to_be_bytes());
		}
		v.extend_from_slice(b);
	}
	v
}

// ---- Samples -------------------------------------------------------------------------------

/// The pieces of one sample: (4-byte length prefix wanted, bytes). `sets` = keep in-band
/// parameter sets.
fn sample_parts(codec: VCodec, au: &[u8], sets: bool) -> Vec<(bool, &[u8])> {
	match codec {
		VCodec::H264 | VCodec::Hevc => crate::replay::split_annexb(au)
			.into_iter()
			.filter(|n| !nal_dropped(codec, n) && (sets || param_key(codec, n).is_none()))
			.map(|n| (true, n))
			.collect(),
		VCodec::Av1 => crate::replay::av1_obus(au)
			.into_iter()
			// Temporal delimiter, tile list, padding.
			.filter(|(t, _)| !matches!(*t, crate::replay::OBU_TD | 8 | 15))
			.map(|(_, o)| (false, o))
			.collect(),
	}
}

/// One MP4 sample.
struct Sample<'a> {
	pts: u64,
	key: bool,
	size: u32,
	parts: Vec<(bool, &'a [u8])>,
}

fn sample_size(parts: &[(bool, &[u8])]) -> usize {
	parts.iter().map(|(len, b)| b.len() + if *len { 4 } else { 0 }).sum()
}

// ---- Boxes ---------------------------------------------------------------------------------

fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
	let mut v = Vec::with_capacity(body.len() + 8);
	v.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
	v.extend_from_slice(kind);
	v.extend_from_slice(body);
	v
}

fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
	let mut b = Vec::with_capacity(body.len() + 4);
	b.push(version);
	b.extend_from_slice(&flags.to_be_bytes()[1..]);
	b.extend_from_slice(body);
	bx(kind, &b)
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn be32(v: &mut Vec<u8>, x: u32) {
	v.extend_from_slice(&x.to_be_bytes());
}

fn be16(v: &mut Vec<u8>, x: u16) {
	v.extend_from_slice(&x.to_be_bytes());
}

/// Durations (90 kHz) of every sample: the gap to the next one, at least 1 (a repeated time is
/// made up for by the next gap, so the clip does not drift); the last repeats the one before.
fn durations(pts: &[u64]) -> Vec<u32> {
	let mut d: Vec<u32> = Vec::with_capacity(pts.len());
	let mut at = pts.first().copied().unwrap_or(0);
	for &next in pts.iter().skip(1) {
		let gap = next.saturating_sub(at).clamp(1, u32::MAX as u64);
		at += gap;
		d.push(gap as u32);
	}
	d.push(d.last().map_or(TIMESCALE / 60, |&l| l.min(MAX_LAST)));
	d
}

/// Everything before the samples: `ftyp` + `moov` + the `mdat` header.
fn header(codec: VCodec, info: &StreamInfo, samples: &[Sample]) -> Vec<u8> {
	let n = samples.len() as u32;
	let durs = durations(&samples.iter().map(|s| s.pts).collect::<Vec<_>>());
	let total: u64 = durs.iter().map(|&d| d as u64).sum();
	let movie_dur = (total * MOVIE_TIMESCALE as u64 / TIMESCALE as u64).min(u32::MAX as u64) as u32;
	let media_dur = total.min(u32::MAX as u64) as u32;
	let mdat_body: u64 = samples.iter().map(|s| s.size as u64).sum();

	// ftyp
	let mut f = Vec::new();
	f.extend_from_slice(b"isom");
	be32(&mut f, 0x200);
	f.extend_from_slice(b"isomiso2");
	f.extend_from_slice(match codec {
		VCodec::H264 => b"avc1",
		VCodec::Hevc => b"hvc1",
		VCodec::Av1 => b"av01",
	});
	f.extend_from_slice(b"mp41");
	let ftyp = bx(b"ftyp", &f);

	// mvhd
	let mut m = Vec::new();
	be32(&mut m, 0);
	be32(&mut m, 0);
	be32(&mut m, MOVIE_TIMESCALE);
	be32(&mut m, movie_dur);
	be32(&mut m, 0x0001_0000); // rate 1.0
	be16(&mut m, 0x0100); // volume 1.0
	m.extend_from_slice(&[0; 10]);
	for x in MATRIX {
		be32(&mut m, x);
	}
	m.extend_from_slice(&[0; 24]);
	be32(&mut m, 2); // next_track_ID
	let mvhd = full(b"mvhd", 0, 0, &m);

	// tkhd (enabled | in movie)
	let mut t = Vec::new();
	be32(&mut t, 0);
	be32(&mut t, 0);
	be32(&mut t, 1); // track_ID
	be32(&mut t, 0);
	be32(&mut t, movie_dur);
	t.extend_from_slice(&[0; 8]);
	be16(&mut t, 0); // layer
	be16(&mut t, 0); // alternate_group
	be16(&mut t, 0); // volume (video)
	be16(&mut t, 0);
	for x in MATRIX {
		be32(&mut t, x);
	}
	be32(&mut t, info.width << 16);
	be32(&mut t, info.height << 16);
	let tkhd = full(b"tkhd", 0, 3, &t);

	// mdhd
	let mut md = Vec::new();
	be32(&mut md, 0);
	be32(&mut md, 0);
	be32(&mut md, TIMESCALE);
	be32(&mut md, media_dur);
	be16(&mut md, 0x55c4); // "und"
	be16(&mut md, 0);
	let mdhd = full(b"mdhd", 0, 0, &md);

	let mut h = Vec::new();
	be32(&mut h, 0);
	h.extend_from_slice(b"vide");
	h.extend_from_slice(&[0; 12]);
	h.extend_from_slice(b"VideoHandler\0");
	let hdlr = full(b"hdlr", 0, 0, &h);

	let vmhd = full(b"vmhd", 0, 1, &[0; 8]);
	let mut dr = Vec::new();
	be32(&mut dr, 1);
	dr.extend(full(b"url ", 0, 1, &[]));
	let dinf = bx(b"dinf", &full(b"dref", 0, 0, &dr));

	// stsd → visual sample entry
	let mut e = Vec::new();
	e.extend_from_slice(&[0; 6]);
	be16(&mut e, 1); // data_reference_index
	e.extend_from_slice(&[0; 16]);
	be16(&mut e, info.width.min(u16::MAX as u32) as u16);
	be16(&mut e, info.height.min(u16::MAX as u32) as u16);
	be32(&mut e, 0x0048_0000);
	be32(&mut e, 0x0048_0000);
	be32(&mut e, 0);
	be16(&mut e, 1); // frame_count
	let mut name = [0u8; 32];
	let label = b"Pulsar";
	name[0] = label.len() as u8;
	name[1..1 + label.len()].copy_from_slice(label);
	e.extend_from_slice(&name);
	be16(&mut e, 0x0018);
	be16(&mut e, 0xffff);
	let (entry_kind, cfg_kind): (&[u8; 4], &[u8; 4]) = match codec {
		VCodec::H264 => (b"avc1", b"avcC"),
		VCodec::Hevc => (b"hvc1", b"hvcC"),
		VCodec::Av1 => (b"av01", b"av1C"),
	};
	e.extend(bx(cfg_kind, &info.config));
	if let Some(c) = info.color {
		let mut v = b"nclx".to_vec();
		for x in [c.primaries, c.transfer, c.matrix] {
			be16(&mut v, x as u16);
		}
		v.push(u8::from(c.full_range) << 7);
		e.extend(bx(b"colr", &v));
	}
	if let Some(m) = &info.mdcv {
		e.extend(bx(b"mdcv", m));
	}
	if let Some(c) = &info.clli {
		e.extend(bx(b"clli", c));
	}
	let entry = bx(entry_kind, &e);
	let mut sd = Vec::new();
	be32(&mut sd, 1);
	sd.extend(entry);
	let stsd = full(b"stsd", 0, 0, &sd);

	// stts (run-length)
	let mut runs: Vec<(u32, u32)> = Vec::new();
	for &d in &durs {
		match runs.last_mut() {
			Some((c, v)) if *v == d => *c += 1,
			_ => runs.push((1, d)),
		}
	}
	let mut st = Vec::new();
	be32(&mut st, runs.len() as u32);
	for (c, v) in runs {
		be32(&mut st, c);
		be32(&mut st, v);
	}
	let stts = full(b"stts", 0, 0, &st);

	// stss: the keyframes (1-based), and always the first sample: a clip that opens without one
	// (an intra-refresh stream) must start playing there; it is clean after one refresh period.
	let keys: Vec<u32> = (1..=n).filter(|&i| i == 1 || samples[i as usize - 1].key).collect();
	let stss = if keys.len() == samples.len() {
		Vec::new() // every sample is a sync sample: no stss
	} else {
		let mut ss = Vec::new();
		be32(&mut ss, keys.len() as u32);
		for k in keys {
			be32(&mut ss, k);
		}
		full(b"stss", 0, 0, &ss)
	};

	let mut sz = Vec::new();
	be32(&mut sz, 0);
	be32(&mut sz, n);
	for s in samples {
		be32(&mut sz, s.size);
	}
	let stsz = full(b"stsz", 0, 0, &sz);

	let mut sc = Vec::new();
	be32(&mut sc, 1);
	be32(&mut sc, 1);
	be32(&mut sc, n);
	be32(&mut sc, 1);
	let stsc = full(b"stsc", 0, 0, &sc);

	// The chunk offset depends on the moov size, which depends on stco vs co64: build with a
	// placeholder, then patch.
	let big_mdat = mdat_body + 8 > u32::MAX as u64;
	let mdat_hdr_len: u64 = if big_mdat { 16 } else { 8 };
	let build = |off: u64| -> Vec<u8> {
		let co = if off > u32::MAX as u64 {
			let mut c = Vec::new();
			be32(&mut c, 1);
			c.extend_from_slice(&off.to_be_bytes());
			full(b"co64", 0, 0, &c)
		} else {
			let mut c = Vec::new();
			be32(&mut c, 1);
			be32(&mut c, off as u32);
			full(b"stco", 0, 0, &c)
		};
		let stbl = bx(b"stbl", &[stsd.as_slice(), &stts, &stss, &stsz, &stsc, &co].concat());
		let minf = bx(b"minf", &[vmhd.as_slice(), &dinf, &stbl].concat());
		let mdia = bx(b"mdia", &[mdhd.as_slice(), &hdlr, &minf].concat());
		let trak = bx(b"trak", &[tkhd.as_slice(), &mdia].concat());
		bx(b"moov", &[mvhd.as_slice(), &trak].concat())
	};
	let mut moov = build(0);
	let off = ftyp.len() as u64 + moov.len() as u64 + mdat_hdr_len;
	if off > u32::MAX as u64 {
		moov = build(u64::MAX); // co64: 4 bytes longer
		moov = build(ftyp.len() as u64 + moov.len() as u64 + mdat_hdr_len);
	} else {
		moov = build(off);
	}
	let mut out = ftyp;
	out.extend(moov);
	if big_mdat {
		be32(&mut out, 1);
		out.extend_from_slice(b"mdat");
		out.extend_from_slice(&(mdat_body + 16).to_be_bytes());
	} else {
		be32(&mut out, (mdat_body + 8) as u32);
		out.extend_from_slice(b"mdat");
	}
	out
}

/// Write `aus` (from a keyframe, as the ring's snapshot gives them) to `w` as MP4.
pub fn mux(w: &mut impl std::io::Write, codec: VCodec, aus: &[Stored]) -> Result<(), String> {
	if aus.is_empty() {
		return Err("nothing buffered yet".into());
	}
	let info = stream_info(codec, aus).ok_or("the clip has no parameter sets")?;
	let mut samples: Vec<Sample> = Vec::with_capacity(aus.len());
	for a in aus {
		let parts = sample_parts(codec, &a.data, info.inband_sets);
		let size = u32::try_from(sample_size(&parts)).map_err(|_| "sample too large")?;
		// A unit of nothing but parameter sets / delimiters is not a picture.
		if size > 0 {
			samples.push(Sample { pts: a.pts, key: a.key, size, parts });
		}
	}
	if samples.is_empty() {
		return Err("the clip has no pictures".into());
	}
	let r = (|| -> std::io::Result<()> {
		w.write_all(&header(codec, &info, &samples))?;
		for (len, b) in samples.iter().flat_map(|s| &s.parts) {
			if *len {
				w.write_all(&(b.len() as u32).to_be_bytes())?;
			}
			w.write_all(b)?;
		}
		w.flush()
	})();
	r.map_err(|e| e.to_string())
}

/// [`mux`] into the file `out`. `Err` when the clip has no usable parameter sets / sequence
/// header (the caller may fall back to the ffmpeg CLI) or the file cannot be written; nothing is
/// left behind then.
pub fn write(out: &Path, codec: VCodec, aus: &[Stored]) -> Result<(), String> {
	let f = std::fs::File::create(out).map_err(|e| format!("{}: {e}", out.display()))?;
	let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
	let r = mux(&mut w, codec, aus);
	drop(w); // Windows cannot delete an open file
	r.map_err(|e| {
		let _ = std::fs::remove_file(out);
		format!("{}: {e}", out.display())
	})
}

#[cfg(test)]
pub(crate) mod tests {
	use super::*;
	use std::sync::Arc;

	/// Top-level boxes of an MP4: (kind, offset, size).
	pub(crate) fn boxes(d: &[u8], from: usize, to: usize) -> Vec<([u8; 4], usize, usize)> {
		let mut out = Vec::new();
		let mut p = from;
		while p + 8 <= to {
			let mut size = u32::from_be_bytes(d[p..p + 4].try_into().unwrap()) as usize;
			let kind: [u8; 4] = d[p + 4..p + 8].try_into().unwrap();
			if size == 1 {
				size = u64::from_be_bytes(d[p + 8..p + 16].try_into().unwrap()) as usize;
			}
			assert!(size >= 8 && p + size <= to, "box {:?} overflows", String::from_utf8_lossy(&kind));
			out.push((kind, p, size));
			p += size;
		}
		assert_eq!(p, to, "boxes tile their parent");
		out
	}

	pub(crate) fn find(d: &[u8], path: &[&[u8; 4]]) -> (usize, usize) {
		let (mut from, mut to) = (0, d.len());
		for (i, k) in path.iter().enumerate() {
			let (_, p, s) = *boxes(d, from, to).iter().find(|(kk, _, _)| kk == *k).unwrap_or_else(|| panic!("no {:?}", String::from_utf8_lossy(*k)));
			// Containers: children start after the 8-byte header; stsd has 8 more bytes.
			if i + 1 < path.len() {
				from = p + if **k == *b"stsd" { 16 } else { 8 };
				to = p + s;
			} else {
				return (p, s);
			}
		}
		unreachable!()
	}

	fn u32_at(d: &[u8], p: usize) -> u32 {
		u32::from_be_bytes(d[p..p + 4].try_into().unwrap())
	}

	/// An H.264 SPS of 1920x1080 High (x264, 1088 coded + 8 lines cropped), PPS, and a
	/// non-IDR slice stand-in.
	const SPS_1080: &[u8] = &[
		0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00,
		0x03, 0x00, 0xf0, 0x3c, 0x60, 0xc6, 0x58,
	];
	const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

	fn annexb(nals: &[&[u8]]) -> Arc<[u8]> {
		let mut v = Vec::new();
		for n in nals {
			v.extend_from_slice(&[0, 0, 0, 1]);
			v.extend_from_slice(n);
		}
		v.into()
	}

	#[test]
	fn h264_sps_gives_the_cropped_size() {
		let s = h264_sps(SPS_1080).unwrap();
		assert_eq!((s.width, s.height, s.chroma, s.depth_y), (1920, 1080, 1, 8));
	}

	#[test]
	fn emulation_prevention_is_removed() {
		assert_eq!(rbsp(&[0, 0, 3, 1, 0, 0, 3, 0, 3]), vec![0, 0, 1, 0, 0, 0, 3]);
	}

	#[test]
	fn mp4_boxes_and_sample_tables() {
		let aud: &[u8] = &[0x09, 0xf0];
		let idr: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
		let p: &[u8] = &[0x41, 0x9a, 0x02, 0x03];
		let aus = vec![
			Stored { pts: 1000, key: true, data: annexb(&[aud, SPS_1080, PPS, idr]) },
			Stored { pts: 1000 + 1500, key: false, data: annexb(&[aud, p]) },
			Stored { pts: 1000 + 3000, key: false, data: annexb(&[aud, p]) },
			Stored { pts: 1000 + 6000, key: false, data: annexb(&[aud, p]) },
		];
		let dir = std::env::temp_dir().join(format!("pulsar-mp4mux-{}", std::process::id()));
		std::fs::create_dir_all(&dir).unwrap();
		let f = dir.join("t.mp4");
		write(&f, VCodec::H264, &aus).unwrap();
		let d = std::fs::read(&f).unwrap();
		let _ = std::fs::remove_dir_all(&dir);

		let top: Vec<[u8; 4]> = boxes(&d, 0, d.len()).iter().map(|b| b.0).collect();
		assert_eq!(top, [*b"ftyp", *b"moov", *b"mdat"]);
		// tkhd size 1920x1080 (16.16).
		let (tk, _) = find(&d, &[b"moov", b"trak", b"tkhd"]);
		assert_eq!(u32_at(&d, tk + 84), 1920 << 16);
		assert_eq!(u32_at(&d, tk + 88), 1080 << 16);
		// stts: 1500 ×2, 3000 ×2 (the last repeats the one before).
		let (st, _) = find(&d, &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stts"]);
		assert_eq!(u32_at(&d, st + 12), 2);
		assert_eq!((u32_at(&d, st + 16), u32_at(&d, st + 20)), (2, 1500));
		assert_eq!((u32_at(&d, st + 24), u32_at(&d, st + 28)), (2, 3000));
		// stss: only sample 1.
		let (ss, _) = find(&d, &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stss"]);
		assert_eq!((u32_at(&d, ss + 12), u32_at(&d, ss + 16)), (1, 1));
		// stsz: AUDs dropped, 4-byte lengths instead of start codes; the SPS / PPS moved to the
		// sample entry.
		let (sz, _) = find(&d, &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsz"]);
		assert_eq!(u32_at(&d, sz + 16), 4);
		let first = (4 + idr.len()) as u32;
		assert_eq!(u32_at(&d, sz + 20), first);
		assert_eq!(u32_at(&d, sz + 24), 8);
		// stco points at the first sample: the IDR, length-prefixed.
		let (co, _) = find(&d, &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stco"]);
		let off = u32_at(&d, co + 16) as usize;
		assert_eq!(u32_at(&d, off) as usize, idr.len());
		assert_eq!(&d[off + 4..off + 4 + idr.len()], idr);
		// mdat holds exactly the samples.
		let (md, ms) = find(&d, &[b"mdat"]);
		assert_eq!(off, md + 8);
		assert_eq!(ms - 8, (first + 8 * 3) as usize);
		// avcC carries the SPS / PPS.
		let (ac, asz) = find(&d, &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd", b"avc1"]);
		let entry = &d[ac..ac + asz];
		let at = entry.windows(4).position(|w| w == b"avcC").unwrap();
		assert_eq!(&entry[at + 4..at + 8], &[1, 0x64, 0x00, 0x28]);
		assert_eq!(&entry[at + 10..at + 12], &(SPS_1080.len() as u16).to_be_bytes());
	}

	/// Tiny software-encoded clips (15 pictures, 182x102: cropped in H.264 / HEVC): 6 red, 6
	/// green, then 3 blue ones. HDR10 = BT.2020 PQ, 10-bit, with mastering display + CLL SEI.
	pub(crate) const SDR_H264: &[u8] = include_bytes!("video_still/fixtures/sdr.h264");
	pub(crate) const SDR_HEVC: &[u8] = include_bytes!("video_still/fixtures/sdr.hevc");
	pub(crate) const HDR10_HEVC: &[u8] = include_bytes!("video_still/fixtures/hdr10.hevc");
	pub(crate) const SDR_AV1: &[u8] = include_bytes!("video_still/fixtures/sdr.obu");

	/// An elementary stream cut into access units at 30 fps.
	pub(crate) fn clip(codec: VCodec, es: &[u8]) -> Vec<Stored> {
		let mut units: Vec<Vec<u8>> = Vec::new();
		if codec == VCodec::Av1 {
			for (t, o) in crate::replay::av1_obus(es) {
				if t == crate::replay::OBU_TD {
					units.push(Vec::new());
				}
				units.last_mut().unwrap().extend_from_slice(o);
			}
		} else {
			for n in crate::replay::split_annexb(es) {
				if (codec == VCodec::H264 && h264_t(n) == 9) || (codec == VCodec::Hevc && hevc_t(n) == 35) {
					units.push(Vec::new());
				}
				let u = units.last_mut().unwrap();
				u.extend_from_slice(&[0, 0, 0, 1]);
				u.extend_from_slice(n);
			}
		}
		units.into_iter().enumerate().map(|(i, d)| Stored { pts: 500 + i as u64 * 3000, key: i == 0, data: d.into() }).collect()
	}

	fn muxed(codec: VCodec, aus: &[Stored]) -> Vec<u8> {
		let mut d = Vec::new();
		mux(&mut d, codec, aus).unwrap();
		d
	}

	const STBL: [&[u8; 4]; 5] = [b"moov", b"trak", b"mdia", b"minf", b"stbl"];

	fn table(d: &[u8], kind: &'static [u8; 4]) -> usize {
		find(d, &[STBL[0], STBL[1], STBL[2], STBL[3], STBL[4], kind]).0
	}

	/// The samples as a player finds them: through stsc / stco / stsz.
	fn samples(d: &[u8]) -> Vec<&[u8]> {
		let (sz, co) = (table(d, b"stsz"), table(d, b"stco"));
		let mut at = u32_at(d, co + 16) as usize;
		let n = u32_at(d, sz + 16) as usize;
		let v = (0..n)
			.map(|i| {
				let len = u32_at(d, sz + 20 + i * 4) as usize;
				at += len;
				&d[at - len..at]
			})
			.collect();
		assert_eq!(at, d.len(), "the samples fill the mdat");
		v
	}

	/// The boxes inside the sample entry: (kind, body).
	fn entry_boxes<'a>(d: &'a [u8], entry: &'static [u8; 4]) -> Vec<([u8; 4], &'a [u8])> {
		let (p, s) = find(d, &[STBL[0], STBL[1], STBL[2], STBL[3], STBL[4], b"stsd", entry]);
		boxes(d, p + 86, p + s).into_iter().map(|(k, p, s)| (k, &d[p + 8..p + s])).collect()
	}

	/// The NAL types of a length-prefixed sample; the lengths must fill it exactly.
	fn nal_types(codec: VCodec, mut s: &[u8]) -> Vec<u8> {
		let mut v = Vec::new();
		while !s.is_empty() {
			let n = u32_at(s, 0) as usize;
			v.push(if codec == VCodec::H264 { h264_t(&s[4..]) } else { hevc_t(&s[4..]) });
			s = &s[4 + n..];
		}
		v
	}

	const BT709: Color = Color { primaries: 1, transfer: 1, matrix: 1, full_range: false };

	#[test]
	fn encoder_streams_give_size_depth_and_colour() {
		for (codec, es, depth, color) in [
			(VCodec::H264, SDR_H264, 8, BT709),
			(VCodec::Hevc, SDR_HEVC, 8, BT709),
			(VCodec::Hevc, HDR10_HEVC, 10, Color { primaries: 9, transfer: 16, matrix: 9, full_range: false }),
			(VCodec::Av1, SDR_AV1, 8, BT709),
		] {
			let aus = clip(codec, es);
			assert_eq!(aus.len(), 15, "{codec:?}");
			let i = stream_info(codec, &aus).unwrap();
			assert_eq!((i.width, i.height, i.bit_depth), (182, 102, depth), "{codec:?}");
			assert_eq!(i.color, Some(color), "{codec:?}");
			assert_eq!(i.mdcv.is_some() && i.clli.is_some(), depth == 10, "{codec:?}");
		}
	}

	#[test]
	fn hevc_hdr10_boxes() {
		let d = muxed(VCodec::Hevc, &clip(VCodec::Hevc, HDR10_HEVC));
		let b = entry_boxes(&d, b"hvc1");
		assert_eq!(b.iter().map(|x| x.0).collect::<Vec<_>>(), [*b"hvcC", *b"colr", *b"mdcv", *b"clli"]);
		// Main 10 (profile 2), 4:2:0, 10-bit; VPS / SPS / PPS arrays, each complete.
		let c = b[0].1;
		assert_eq!((c[0], c[1] & 0x1f, c[16] & 3, c[17] & 7, c[18] & 7), (1, 2, 1, 2, 2));
		assert_eq!((c[21] & 3, c[22], c[23]), (3, 3, 0x80 | 32));
		assert_eq!(b[1].1, [b"nclx".as_slice(), &[0, 9, 0, 16, 0, 9, 0]].concat());
		// G, B, R, white point, max / min luminance: as given to the encoder.
		let want: Vec<u8> = [13_250u16, 34_500, 7_500, 3_000, 34_000, 16_000, 15_635, 16_450].iter().flat_map(|v| v.to_be_bytes()).collect();
		assert_eq!(&b[2].1[..16], &want[..]);
		assert_eq!((u32_at(b[2].1, 16), u32_at(b[2].1, 20)), (10_000_000, 50));
		assert_eq!(b[3].1, [0x03, 0xe8, 0x01, 0x90]);
	}

	#[test]
	fn samples_hold_only_pictures_and_sei() {
		for (codec, es) in [(VCodec::H264, SDR_H264), (VCodec::Hevc, HDR10_HEVC)] {
			let d = muxed(codec, &clip(codec, es));
			let s = samples(&d);
			assert_eq!(s.len(), 15);
			for x in &s {
				for t in nal_types(codec, x) {
					let ok = if codec == VCodec::H264 { matches!(t, 1 | 5 | 6) } else { t < 32 || matches!(t, 39 | 40) };
					assert!(ok, "{codec:?}: NAL type {t} in a sample");
				}
			}
		}
	}

	#[test]
	fn av1_entry_and_samples() {
		let d = muxed(VCodec::Av1, &clip(VCodec::Av1, SDR_AV1));
		let c = entry_boxes(&d, b"av01")[0];
		assert_eq!(&c.0, b"av1C");
		// Version 1, Main profile, 4:2:0 8-bit, then the sequence header OBU (with a size).
		assert_eq!((c.1[0], c.1[1] >> 5, c.1[2] & 0x7c, c.1[4]), (0x81, 0, 0x0c, 0x0a));
		for s in samples(&d) {
			let obus = crate::replay::av1_obus(s);
			assert_eq!(obus.iter().map(|o| o.1.len()).sum::<usize>(), s.len());
			assert!(obus.iter().all(|(t, _)| *t != crate::replay::OBU_TD));
		}
	}

	#[test]
	fn av1_hdr_metadata_is_converted_to_the_box_units() {
		// Mastering display: R (0.708, 0.292), G (0.170, 0.797), B (0.131, 0.046), D65,
		// 1000 / 0.005 nits; content light 1000 / 400.
		let mut m = vec![2u8];
		for v in [0.708f64, 0.292, 0.170, 0.797, 0.131, 0.046, 0.3127, 0.3290] {
			m.extend_from_slice(&((v * 65_536.0).round() as u16).to_be_bytes());
		}
		m.extend_from_slice(&(1000u32 << 8).to_be_bytes());
		m.extend_from_slice(&((0.005f64 * 16_384.0).round() as u32).to_be_bytes());
		m.push(0x80);
		let mut tu = vec![0x12, 0x00, 0x2a, m.len() as u8];
		tu.extend(m);
		tu.extend([0x2a, 6, 1, 0x03, 0xe8, 0x01, 0x90, 0x80]);
		let (mdcv, clli) = av1_hdr(&[Stored { pts: 0, key: true, data: tu.into() }]);
		assert_eq!(clli, Some([0x03, 0xe8, 0x01, 0x90]));
		let m = mdcv.unwrap();
		let got: Vec<i32> = m[..16].chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]]) as i32).collect();
		for (g, w) in got.iter().zip([8_500, 39_850, 6_550, 2_300, 35_400, 14_600, 15_635, 16_450]) {
			assert!((g - w).abs() <= 1, "{got:?}");
		}
		assert_eq!(u32_at(&m, 16), 10_000_000);
		assert!((49..=51).contains(&u32_at(&m, 20)));
	}

	#[test]
	fn times_do_not_drift_and_the_last_picture_does_not_freeze() {
		// A repeated time costs one tick, taken back from the next gap.
		assert_eq!(durations(&[100, 100, 1600, 3100]), [1, 1499, 1500, 1500]);
		assert_eq!(durations(&[7]), [TIMESCALE / 60]);
		assert_eq!(durations(&[0, 900_000]), [900_000, MAX_LAST]);
		// The headers are exactly as long as the samples.
		let d = muxed(VCodec::H264, &clip(VCodec::H264, SDR_H264));
		let mvhd = find(&d, &[b"moov", b"mvhd"]).0;
		let mdhd = find(&d, &[b"moov", b"trak", b"mdia", b"mdhd"]).0;
		let tkhd = find(&d, &[b"moov", b"trak", b"tkhd"]).0;
		assert_eq!((u32_at(&d, mvhd + 20), u32_at(&d, mvhd + 24)), (90_000, 45_000));
		assert_eq!((u32_at(&d, mdhd + 20), u32_at(&d, mdhd + 24)), (90_000, 45_000));
		assert_eq!(u32_at(&d, tkhd + 28), 45_000);
	}

	#[test]
	fn a_changed_parameter_set_keeps_them_in_the_samples() {
		// The same SPS id with other content (the level byte): a restart at another size.
		let mut sps2 = SPS_1080.to_vec();
		sps2[3] = 0x2a;
		let (idr, p): (&[u8], &[u8]) = (&[0x65, 0x88, 0x84], &[0x41, 0x9a, 0x02]);
		let aus = [
			Stored { pts: 0, key: true, data: annexb(&[SPS_1080, PPS, idr]) },
			Stored { pts: 1500, key: false, data: annexb(&[p]) },
			Stored { pts: 3000, key: true, data: annexb(&[&sps2, PPS, idr]) },
		];
		let d = muxed(VCodec::H264, &aus);
		assert_eq!(nal_types(VCodec::H264, samples(&d)[2]), [7, 8, 5]);
		let ss = table(&d, b"stss");
		assert_eq!((u32_at(&d, ss + 12), u32_at(&d, ss + 16), u32_at(&d, ss + 20)), (2, 1, 3));
		// Another PPS id is no change: both go into the sample entry.
		let pps1: &[u8] = &[0x68, 0x5b, 0xe3, 0xcb, 0x22, 0xc0]; // id 1
		let aus = [aus[0].clone(), Stored { pts: 1500, key: false, data: annexb(&[pps1, p]) }];
		let d = muxed(VCodec::H264, &aus);
		assert_eq!(nal_types(VCodec::H264, samples(&d)[1]), [1]);
		let c = entry_boxes(&d, b"avc1")[0].1;
		assert_eq!((c[5], c[8 + SPS_1080.len()]), (0xe1, 2));
	}

	#[test]
	fn units_without_a_picture_are_no_samples() {
		let (idr, p): (&[u8], &[u8]) = (&[0x65, 0x88, 0x84], &[0x41, 0x9a, 0x02]);
		let filler: &[u8] = &[0x0c, 0xff, 0xff, 0x80];
		let aus = [
			Stored { pts: 0, key: false, data: annexb(&[SPS_1080, PPS]) },
			Stored { pts: 10, key: true, data: annexb(&[idr, filler]) },
			Stored { pts: 1510, key: false, data: annexb(&[p]) },
		];
		let d = muxed(VCodec::H264, &aus);
		let s = samples(&d);
		assert_eq!((s.len(), nal_types(VCodec::H264, s[0])), (2, vec![5]));
		assert!(mux(&mut Vec::new(), VCodec::H264, &aus[..1]).is_err());
	}

	#[test]
	fn a_clip_without_a_keyframe_starts_at_its_first_sample() {
		let p: &[u8] = &[0x41, 0x9a, 0x02];
		let mut aus = vec![Stored { pts: 0, key: false, data: annexb(&[SPS_1080, PPS, p]) }];
		aus.extend((1..5).map(|i| Stored { pts: i * 1500, key: i == 3, data: annexb(&[p]) }));
		let d = muxed(VCodec::H264, &aus);
		let ss = table(&d, b"stss");
		assert_eq!((u32_at(&d, ss + 12), u32_at(&d, ss + 16), u32_at(&d, ss + 20)), (2, 1, 4));
	}

	/// Garbage after a parameter set's first bytes must be refused, not panic or overflow.
	#[test]
	fn broken_headers_do_not_panic() {
		let mut seed = 0x2545_f491u32;
		let mut rnd = move || {
			seed ^= seed << 13;
			seed ^= seed >> 17;
			seed ^= seed << 5;
			seed as u8
		};
		for (codec, es) in [(VCodec::H264, SDR_H264), (VCodec::Hevc, HDR10_HEVC), (VCodec::Av1, SDR_AV1)] {
			let first = clip(codec, es)[0].data.to_vec();
			for _ in 0..3000 {
				let mut d = first.clone();
				for _ in 0..1 + rnd() % 6 {
					let i = (rnd() as usize * 256 + rnd() as usize) % d.len().min(240);
					d[i] = rnd();
				}
				if rnd() & 1 == 0 {
					d.truncate(rnd() as usize);
				}
				let aus = [Stored { pts: 0, key: true, data: d.into() }];
				let _ = mux(&mut Vec::new(), codec, &aus);
			}
		}
	}

	#[test]
	fn no_parameter_sets_is_an_error() {
		let aus = vec![Stored { pts: 0, key: false, data: annexb(&[&[0x41, 0x9a, 0x02]]) }];
		let f = std::env::temp_dir().join(format!("pulsar-mp4mux-none-{}.mp4", std::process::id()));
		assert!(write(&f, VCodec::H264, &aus).is_err());
		assert!(!f.exists());
	}
}
