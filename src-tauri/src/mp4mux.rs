//! A minimal MP4 (ISO-BMFF) writer for the replay clip (`replay.rs`): the buffered access units
//! go into the file as they are (no re-encode, no ffmpeg CLI).
//!
//! One video track, one chunk, `ftyp` + `moov` + `mdat` in that order (the index first, like
//! ffmpeg's `+faststart`, so a player starts at once). Time scale 90 kHz: every sample keeps its
//! RTP time, variable frame rate included. Pulsar streams carry no B-frames, so decode order =
//! presentation order (no `ctts`).
//!
//! * H.264 → `avc1` + `avcC`, HEVC → `hvc1` + `hvcC` (plays in QuickTime too), from the first
//!   parameter sets in the clip. Annex-B start codes become 4-byte lengths; access unit
//!   delimiters are dropped. In-band parameter sets stay in the samples (as ffmpeg's `-c copy`
//!   left them), so a resolution change inside the clip still decodes.
//! * AV1 → `av01` + `av1C` (the sequence header OBU); temporal delimiters are dropped, as the
//!   AV1-in-ISOBMFF binding asks.
//!
//! The picture size in the track header comes from the sequence parameter set / sequence
//! header ([`stream_info`]).

use std::io::Write as _;
use std::path::Path;

use crate::replay::{Stored, VCodec};

/// The sample entry clock: RTP video time.
const TIMESCALE: u32 = 90_000;
/// The movie header clock.
const MOVIE_TIMESCALE: u32 = 1_000;

// ---- Bitstream parsing ---------------------------------------------------------------------

/// What the sample entry needs from the stream's parameter sets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamInfo {
	pub width: u32,
	pub height: u32,
	pub bit_depth: u8,
	/// The decoder configuration record (`avcC` / `hvcC` / `av1C` payload).
	config: Vec<u8>,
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

/// H.264 SPS (NAL incl. its 1-byte header) → (width, height, chroma_format_idc, bit depth luma,
/// bit depth chroma).
fn h264_sps(nal: &[u8]) -> Option<(u32, u32, u32, u32, u32)> {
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
		depth_y = b.ue()? + 8;
		depth_c = b.ue()? + 8;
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
	let w_mbs = b.ue()? + 1;
	let h_units = b.ue()? + 1;
	let frame_mbs_only = b.bit()?;
	if frame_mbs_only == 0 {
		b.skip(1)?; // mb_adaptive_frame_field_flag
	}
	b.skip(1)?; // direct_8x8_inference_flag
	let mut w = w_mbs * 16;
	let mut h = (2 - frame_mbs_only) * h_units * 16;
	if b.bit()? == 1 {
		let (l, rr, t, bo) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
		let (sub_w, sub_h) = match chroma {
			1 => (2, 2),
			2 => (2, 1),
			_ => (1, 1),
		};
		let (cx, cy) = if chroma == 0 { (1, 2 - frame_mbs_only) } else { (sub_w, sub_h * (2 - frame_mbs_only)) };
		w = w.checked_sub(cx * (l + rr))?;
		h = h.checked_sub(cy * (t + bo))?;
	}
	(w > 0 && h > 0).then_some((w, h, chroma, depth_y, depth_c))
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
}

fn hevc_sps(nal: &[u8]) -> Option<HevcSps> {
	let r = rbsp(nal.get(2..)?);
	let mut b = Bits::new(&r);
	b.skip(4)?; // sps_video_parameter_set_id
	let max_sub_layers_minus1 = b.u(3)?;
	let temporal_nesting = b.u(1)?;
	let ptl: [u8; 12] = r.get(1..13)?.try_into().ok()?;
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
	b.ue()?; // sps_seq_parameter_set_id
	let chroma = b.ue()?;
	if chroma == 3 {
		b.skip(1)?;
	}
	let mut w = b.ue()?;
	let mut h = b.ue()?;
	if b.bit()? == 1 {
		let (l, rr, t, bo) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
		let (sw, sh) = match chroma {
			1 => (2, 2),
			2 => (2, 1),
			_ => (1, 1),
		};
		w = w.checked_sub(sw * (l + rr))?;
		h = h.checked_sub(sh * (t + bo))?;
	}
	let depth_y = b.ue()? + 8;
	let depth_c = b.ue()? + 8;
	(w > 0 && h > 0).then_some(HevcSps {
		width: w,
		height: h,
		chroma,
		depth_y,
		depth_c,
		ptl,
		sub_layers: max_sub_layers_minus1 + 1,
		temporal_nesting,
	})
}

/// AV1 sequence header facts: (width, height, av1C bytes 1..3, bit depth).
fn av1_seq(obu: &[u8]) -> Option<(u32, u32, [u8; 3], u8)> {
	let h = *obu.first()?;
	let mut p = 1 + usize::from(h & 0x04 != 0);
	if h & 0x02 != 0 {
		let (_, n) = crate::replay::read_leb128(obu, p);
		p += n;
	}
	let mut b = Bits::new(obu.get(p..)?);
	let profile = b.u(3)?;
	b.skip(1)?; // still_picture
	let reduced = b.u(1)?;
	let (level0, mut tier0) = (0u32, 0u32);
	let mut level = level0;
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
	let depth = if twelve == 1 { 12 } else if high == 1 { 10 } else { 8 };
	let mono = if profile == 1 { 0 } else { b.u(1)? };
	let (mut cp, mut tc, mut mc) = (2, 2, 2);
	if b.u(1)? == 1 {
		cp = b.u(8)?;
		tc = b.u(8)?;
		mc = b.u(8)?;
	}
	let (sx, sy, mut csp) = if mono == 1 {
		(1, 1, 0)
	} else if cp == 1 && tc == 13 && mc == 0 {
		(0, 0, 0)
	} else {
		b.skip(1)?; // color_range
		match profile {
			0 => (1, 1, 0),
			1 => (0, 0, 0),
			_ if depth == 12 => {
				let sx = b.u(1)?;
				let sy = if sx == 1 { b.u(1)? } else { 0 };
				(sx, sy, 0)
			}
			_ => (1, 0, 0),
		}
	};
	if mono == 0 && sx == 1 && sy == 1 && !(cp == 1 && tc == 13 && mc == 0) {
		csp = b.u(2)?;
	}
	let bytes = [
		((profile << 5) | (level & 0x1f)) as u8,
		((tier0 << 7) | (high << 6) | (twelve << 5) | (mono << 4) | (sx << 3) | (sy << 2) | csp) as u8,
		0,
	];
	Some((w, hh, bytes, depth as u8))
}

fn h264_t(n: &[u8]) -> u8 {
	n.first().map_or(0, |b| b & 0x1f)
}

fn hevc_t(n: &[u8]) -> u8 {
	n.first().map_or(0, |b| (b >> 1) & 0x3f)
}

/// The sample entry facts from the first parameter sets in `aus`.
pub fn stream_info(codec: VCodec, aus: &[Stored]) -> Option<StreamInfo> {
	match codec {
		VCodec::H264 => {
			let (mut sps, mut pps): (Option<&[u8]>, Option<&[u8]>) = (None, None);
			'outer: for a in aus {
				for n in crate::replay::split_annexb(&a.data) {
					match h264_t(n) {
						7 if sps.is_none() => sps = Some(n),
						8 if pps.is_none() => pps = Some(n),
						_ => {}
					}
					if sps.is_some() && pps.is_some() {
						break 'outer;
					}
				}
			}
			let (sps, pps) = (sps?, pps?);
			if sps.len() < 4 {
				return None;
			}
			let (w, h, chroma, dy, dc) = h264_sps(sps)?;
			let mut c = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
			c.extend_from_slice(&(sps.len() as u16).to_be_bytes());
			c.extend_from_slice(sps);
			c.push(1);
			c.extend_from_slice(&(pps.len() as u16).to_be_bytes());
			c.extend_from_slice(pps);
			// Chroma / bit-depth extension: every profile above Main / Extended (as ffmpeg writes it).
			if !matches!(sps[1], 66 | 77 | 88) {
				c.extend_from_slice(&[0xfc | chroma as u8, 0xf8 | (dy - 8) as u8, 0xf8 | (dc - 8) as u8, 0]);
			}
			Some(StreamInfo { width: w, height: h, bit_depth: dy as u8, config: c })
		}
		VCodec::Hevc => {
			let mut sets: [Option<&[u8]>; 3] = [None; 3];
			'outer: for a in aus {
				for n in crate::replay::split_annexb(&a.data) {
					let t = hevc_t(n);
					if (32..=34).contains(&t) && sets[(t - 32) as usize].is_none() {
						sets[(t - 32) as usize] = Some(n);
					}
					if sets.iter().all(Option::is_some) {
						break 'outer;
					}
				}
			}
			let [Some(vps), Some(sps), Some(pps)] = sets else { return None };
			let s = hevc_sps(sps)?;
			let mut c = vec![1];
			c.extend_from_slice(&s.ptl);
			c.extend_from_slice(&[0xf0, 0x00, 0xfc]);
			c.push(0xfc | s.chroma as u8);
			c.push(0xf8 | (s.depth_y - 8) as u8);
			c.push(0xf8 | (s.depth_c - 8) as u8);
			c.extend_from_slice(&[0, 0]);
			c.push(((s.sub_layers.min(7) << 3) | (s.temporal_nesting << 2) | 3) as u8);
			c.push(3);
			for (t, n) in [(32u8, vps), (33, sps), (34, pps)] {
				c.push(0x80 | t);
				c.extend_from_slice(&1u16.to_be_bytes());
				c.extend_from_slice(&(n.len() as u16).to_be_bytes());
				c.extend_from_slice(n);
			}
			Some(StreamInfo { width: s.width, height: s.height, bit_depth: s.depth_y as u8, config: c })
		}
		VCodec::Av1 => {
			let seq = aus.iter().find_map(|a| {
				crate::replay::av1_obus(&a.data).into_iter().find(|(t, _)| *t == crate::replay::OBU_SEQ).map(|(_, o)| o.to_vec())
			})?;
			let (w, h, b, depth) = av1_seq(&seq)?;
			let mut c = vec![0x81, b[0], b[1], b[2]];
			c.extend_from_slice(&seq);
			Some(StreamInfo { width: w, height: h, bit_depth: depth, config: c })
		}
	}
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
	let parts = sample_parts(codec, au);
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

/// The pieces of one sample: (4-byte length prefix wanted, bytes).
fn sample_parts(codec: VCodec, au: &[u8]) -> Vec<(bool, &[u8])> {
	match codec {
		VCodec::H264 => {
			crate::replay::split_annexb(au).into_iter().filter(|n| !n.is_empty() && h264_t(n) != 9).map(|n| (true, n)).collect()
		}
		VCodec::Hevc => {
			crate::replay::split_annexb(au).into_iter().filter(|n| !n.is_empty() && hevc_t(n) != 35).map(|n| (true, n)).collect()
		}
		VCodec::Av1 => crate::replay::av1_obus(au)
			.into_iter()
			.filter(|(t, _)| *t != crate::replay::OBU_TD)
			.map(|(_, o)| (false, o))
			.collect(),
	}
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

/// Durations (90 kHz) of every sample: the gap to the next one; the last repeats the one before.
fn durations(aus: &[Stored]) -> Vec<u32> {
	let mut d: Vec<u32> = aus.windows(2).map(|w| w[1].pts.saturating_sub(w[0].pts).clamp(1, u32::MAX as u64) as u32).collect();
	d.push(d.last().copied().unwrap_or(TIMESCALE / 60));
	d
}

/// Everything before the samples: `ftyp` + `moov` + the `mdat` header. `sizes` = every sample's
/// byte size.
fn header(codec: VCodec, info: &StreamInfo, aus: &[Stored], sizes: &[u32]) -> Vec<u8> {
	let n = aus.len() as u32;
	let durs = durations(aus);
	let total: u64 = durs.iter().map(|&d| d as u64).sum();
	let movie_dur = (total * MOVIE_TIMESCALE as u64 / TIMESCALE as u64).min(u32::MAX as u64) as u32;
	let media_dur = total.min(u32::MAX as u64) as u32;
	let mdat_body: u64 = sizes.iter().map(|&s| s as u64).sum();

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

	// stss: the keyframes (1-based). With none at all (an intra-refresh stream) the first sample
	// is marked, so a player starts there — it decodes clean after one refresh period.
	let mut keys: Vec<u32> = aus.iter().enumerate().filter(|(_, a)| a.key).map(|(i, _)| i as u32 + 1).collect();
	if keys.is_empty() {
		keys.push(1);
	}
	let stss = if keys.len() == aus.len() {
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
	for &s in sizes {
		be32(&mut sz, s);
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

/// Write `aus` (from a keyframe, as the ring's snapshot gives them) to `out` as MP4. `Err` when
/// the clip has no usable parameter sets / sequence header (the caller may fall back to the
/// ffmpeg CLI).
pub fn write(out: &Path, codec: VCodec, aus: &[Stored]) -> Result<(), String> {
	if aus.is_empty() {
		return Err("nothing buffered yet".into());
	}
	let info = stream_info(codec, aus).ok_or("the clip has no parameter sets")?;
	let sizes: Vec<u32> = aus
		.iter()
		.map(|a| u32::try_from(sample_size(&sample_parts(codec, &a.data))).map_err(|_| "sample too large".to_string()))
		.collect::<Result<_, _>>()?;
	let head = header(codec, &info, aus, &sizes);
	let r = (|| -> std::io::Result<()> {
		let f = std::fs::File::create(out)?;
		let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
		w.write_all(&head)?;
		for a in aus {
			for (len, b) in sample_parts(codec, &a.data) {
				if len {
					w.write_all(&(b.len() as u32).to_be_bytes())?;
				}
				w.write_all(b)?;
			}
		}
		w.flush()
	})();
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
		let (w, h, chroma, dy, _) = h264_sps(SPS_1080).unwrap();
		assert_eq!((w, h, chroma, dy), (1920, 1080, 1, 8));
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
		// stsz: AUDs dropped, 4-byte lengths instead of start codes.
		let (sz, _) = find(&d, &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsz"]);
		assert_eq!(u32_at(&d, sz + 16), 4);
		let first = (4 + SPS_1080.len() + 4 + PPS.len() + 4 + idr.len()) as u32;
		assert_eq!(u32_at(&d, sz + 20), first);
		assert_eq!(u32_at(&d, sz + 24), 8);
		// stco points at the first sample: its first NAL is the SPS, length-prefixed.
		let (co, _) = find(&d, &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stco"]);
		let off = u32_at(&d, co + 16) as usize;
		assert_eq!(u32_at(&d, off) as usize, SPS_1080.len());
		assert_eq!(&d[off + 4..off + 4 + SPS_1080.len()], SPS_1080);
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

	#[test]
	fn no_parameter_sets_is_an_error() {
		let aus = vec![Stored { pts: 0, key: false, data: annexb(&[&[0x41, 0x9a, 0x02]]) }];
		let f = std::env::temp_dir().join(format!("pulsar-mp4mux-none-{}.mp4", std::process::id()));
		assert!(write(&f, VCodec::H264, &aus).is_err());
		assert!(!f.exists());
	}
}
