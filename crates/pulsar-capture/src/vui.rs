//! Completes the colour description of an SDR H.264 / HEVC stream: BT.709, limited range.
//!
//! Some hardware encoders take Pulsar's colour attributes and leave them out of the bitstream:
//! AMD's Media Foundation encoder writes the range but no matrix (and the reserved 0 for primaries
//! and transfer), Microsoft's software encoder writes nothing. Pulsar's own renderer and the PS5 app take BT.709 anyway; a phone's decoder
//! may guess, and for a small picture the usual guess is BT.601, which shifts every colour. So
//! the host writes the missing fields into the SPS (its VUI, H.264 E.1.1 / HEVC E.2.1) on
//! keyframes, the only place parameter sets are sent.
//!
//! Pure bitstream work, no codec: the SPS is read up to its colour fields, those bits are
//! replaced or inserted and the rest is copied as it is. An SPS comes back untouched (the same
//! bytes) when it is complete, names anything but BT.709 / "unspecified", or does not parse.
//! Only for SDR: an HDR10 stream must not come here (a missing description there is not BT.709).

use crate::Codec;

/// "Unspecified" for each of primaries / transfer / matrix.
const UNSPECIFIED: u32 = 2;
/// BT.709 for each of them.
const BT709: u32 = 1;
/// Reserved for primaries and transfer; AMD's encoder writes it there. (As a matrix it means RGB.)
const RESERVED: u32 = 0;
/// SMPTE 170M and sRGB: transfers an SDR BT.709 stream may name instead.
const SDR_TRANSFERS: [u32; 2] = [6, 13];

/// A keyframe access unit (Annex B) of an SDR stream whose pixels are BT.709 limited range, with
/// that written into every SPS that leaves it out.
pub fn complete_sdr_colour(codec: Codec, au: Vec<u8>) -> Vec<u8> {
	if codec == Codec::Av1 {
		return au;
	}
	let mut edits: Vec<(std::ops::Range<usize>, Vec<u8>)> = Vec::new();
	for r in nal_ranges(codec, &au) {
		let nal = &au[r.clone()];
		if is_sps(codec, nal[0]) {
			if let Some(new) = complete_sps(codec, nal) {
				edits.push((r, new));
			}
		}
	}
	let mut out = au;
	for (r, new) in edits.into_iter().rev() {
		out.splice(r, new);
	}
	out
}

fn is_sps(codec: Codec, first: u8) -> bool {
	match codec {
		Codec::H264 => first & 0x1f == 7,
		_ => (first >> 1) & 0x3f == 33,
	}
}

fn is_slice(codec: Codec, first: u8) -> bool {
	match codec {
		Codec::H264 => (1..=5).contains(&(first & 0x1f)),
		_ => (first >> 1) & 0x3f < 32,
	}
}

/// The NAL units ahead of the first slice (without start codes and the zero bytes that belong to
/// the next one): parameter sets come before it, and the slices are the bulk of the data.
fn nal_ranges(codec: Codec, au: &[u8]) -> Vec<std::ops::Range<usize>> {
	let next_code = |from: usize| au[from..].windows(3).position(|w| w == [0, 0, 1]).map(|p| from + p);
	let mut out = Vec::new();
	let mut at = next_code(0);
	while let Some(code) = at {
		let start = code + 3;
		if start >= au.len() || is_slice(codec, au[start]) {
			break;
		}
		at = next_code(start);
		let mut end = at.unwrap_or(au.len());
		while end > start && au[end - 1] == 0 {
			end -= 1;
		}
		if end > start {
			out.push(start..end);
		}
	}
	out
}

/// What the SPS says about colour, and where (bit offsets into the unescaped NAL).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Colour {
	/// `None` = no VUI: the bit of its flag.
	no_vui: Option<usize>,
	/// First bit of the video signal type (its `present` flag) and the bit after it.
	signal: std::ops::Range<usize>,
	video_format: u32,
	/// `None` = no video signal type.
	full_range: Option<bool>,
	/// Primaries, transfer, matrix.
	description: Option<[u32; 3]>,
}

/// The SPS with a complete BT.709 description; `None` = leave it as it is.
fn complete_sps(codec: Codec, nal: &[u8]) -> Option<Vec<u8>> {
	let rbsp = unescape(nal);
	let c = parse(codec, &rbsp)?;
	let [mut primaries, mut transfer, matrix] = c.description.unwrap_or([UNSPECIFIED; 3]);
	for v in [&mut primaries, &mut transfer] {
		if *v == RESERVED {
			*v = UNSPECIFIED;
		}
	}
	let sdr = [primaries, matrix].iter().all(|v| [BT709, UNSPECIFIED].contains(v))
		&& ([BT709, UNSPECIFIED].contains(&transfer) || SDR_TRANSFERS.contains(&transfer));
	let complete = ![primaries, transfer, matrix].contains(&UNSPECIFIED);
	if !sdr || complete {
		return None;
	}
	let fill = |v: u32| if v == UNSPECIFIED { BT709 } else { v };
	let mut w = BitWriter::default();
	w.copy(&rbsp, 0..c.no_vui.unwrap_or(c.signal.start));
	if c.no_vui.is_some() {
		w.put(1, 1); // vui_parameters_present_flag
		w.put(0, 1); // aspect_ratio_info_present_flag
		w.put(0, 1); // overscan_info_present_flag
	}
	w.put(1, 1); // video_signal_type_present_flag
	w.put(c.video_format, 3);
	w.put(u32::from(c.full_range.unwrap_or(false)), 1);
	w.put(1, 1); // colour_description_present_flag
	for v in [primaries, transfer, matrix] {
		w.put(fill(v), 8);
	}
	if c.no_vui.is_some() {
		// Every other part of the VUI is absent, which means what no VUI at all means.
		// H.264: chroma location, timing, NAL HRD, VCL HRD, pic_struct, bitstream restriction.
		// HEVC: chroma location, neutral chroma, field_seq, frame_field_info, default display
		// window, timing, bitstream restriction.
		w.put(0, if codec == Codec::H264 { 6 } else { 7 });
	}
	// Up to and with the stop bit, then new alignment zeros.
	w.copy(&rbsp, c.signal.end..stop_bit(&rbsp)? + 1);
	let new = w.bytes;
	// The edit must read back as meant: anything else leaves the encoder's own SPS.
	let check = parse(codec, &new)?;
	let want = [fill(primaries), fill(transfer), fill(matrix)];
	(check.description == Some(want) && check.full_range == Some(c.full_range.unwrap_or(false))).then(|| escape(&new))
}

/// The last 1 bit: `rbsp_stop_one_bit`.
fn stop_bit(rbsp: &[u8]) -> Option<usize> {
	let last = rbsp.iter().rposition(|b| *b != 0)?;
	Some(last * 8 + 7 - rbsp[last].trailing_zeros() as usize)
}

fn parse(codec: Codec, rbsp: &[u8]) -> Option<Colour> {
	let mut r = BitReader { data: rbsp, at: 0, end: stop_bit(rbsp)? };
	match codec {
		Codec::H264 => h264_to_vui(&mut r)?,
		_ => hevc_to_vui(&mut r)?,
	}
	let flag = r.at;
	if !r.flag()? {
		return Some(Colour { no_vui: Some(flag), signal: r.at..r.at, video_format: 5, full_range: None, description: None });
	}
	// aspect_ratio_info: 255 = Extended_SAR with its two 16-bit numbers.
	if r.flag()? && r.bits(8)? == 255 {
		r.bits(32)?;
	}
	if r.flag()? {
		r.flag()?; // overscan_appropriate_flag
	}
	let start = r.at;
	let (mut video_format, mut full_range, mut description) = (5, None, None);
	if r.flag()? {
		video_format = r.bits(3)?;
		full_range = Some(r.flag()?);
		if r.flag()? {
			description = Some([r.bits(8)?, r.bits(8)?, r.bits(8)?]);
		}
	}
	Some(Colour { no_vui: None, signal: start..r.at, video_format, full_range, description })
}

/// H.264 7.3.2.1.1, from the NAL header up to `vui_parameters_present_flag`.
fn h264_to_vui(r: &mut BitReader) -> Option<()> {
	r.bits(8)?; // NAL header
	let profile = r.bits(8)?;
	r.bits(16)?; // constraint flags, level
	r.ue()?; // seq_parameter_set_id
	if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
		let chroma = r.ue()?;
		if chroma == 3 {
			r.flag()?;
		}
		r.ue()?;
		r.ue()?; // bit depths
		r.flag()?;
		if r.flag()? {
			for i in 0..if chroma == 3 { 12 } else { 8 } {
				if r.flag()? {
					h264_scaling_list(r, if i < 6 { 16 } else { 64 })?;
				}
			}
		}
	}
	r.ue()?; // log2_max_frame_num
	match r.ue()? {
		0 => {
			r.ue()?;
		}
		1 => {
			r.flag()?;
			r.ue()?;
			r.ue()?;
			for _ in 0..r.count(255)? {
				r.ue()?;
			}
		}
		2 => {}
		_ => return None,
	}
	r.ue()?; // max_num_ref_frames
	r.flag()?;
	r.ue()?;
	r.ue()?; // size in macroblocks
	if !r.flag()? {
		r.flag()?; // mb_adaptive_frame_field_flag
	}
	r.flag()?; // direct_8x8_inference_flag
	r.window()
}

fn h264_scaling_list(r: &mut BitReader, size: usize) -> Option<()> {
	let (mut last, mut next) = (8i64, 8i64);
	for _ in 0..size {
		if next != 0 {
			next = (last + r.se()? + 256) % 256;
		}
		if next != 0 {
			last = next;
		}
	}
	Some(())
}

/// HEVC 7.3.2.2.1, from the NAL header up to `vui_parameters_present_flag`.
fn hevc_to_vui(r: &mut BitReader) -> Option<()> {
	r.bits(16)?; // NAL header
	r.bits(4)?; // VPS id
	let max_sub = r.bits(3)?;
	r.flag()?;
	hevc_profile_tier_level(r, max_sub)?;
	r.ue()?; // SPS id
	if r.ue()? == 3 {
		r.flag()?; // separate_colour_plane_flag
	}
	r.ue()?;
	r.ue()?; // size
	r.window()?;
	r.ue()?;
	r.ue()?; // bit depths
	let poc_bits = r.count(12)? + 4;
	let from = if r.flag()? { 0 } else { max_sub };
	for _ in from..=max_sub {
		r.ue()?;
		r.ue()?;
		r.ue()?;
	}
	for _ in 0..6 {
		r.ue()?; // block sizes and transform depths
	}
	if r.flag()? && r.flag()? {
		hevc_scaling_lists(r)?;
	}
	r.flag()?;
	r.flag()?; // AMP, SAO
	if r.flag()? {
		r.bits(8)?; // PCM bit depths
		r.ue()?;
		r.ue()?;
		r.flag()?;
	}
	let sets = r.count(64)?;
	let mut before: Option<RefSet> = None;
	for _ in 0..sets {
		before = Some(hevc_ref_set(r, before.as_ref())?);
	}
	if r.flag()? {
		for _ in 0..r.count(32)? {
			r.bits(poc_bits)?;
			r.flag()?;
		}
	}
	r.flag()?;
	r.flag()?; // temporal MVP, strong intra smoothing
	Some(())
}

fn hevc_profile_tier_level(r: &mut BitReader, max_sub: u32) -> Option<()> {
	r.skip(96)?; // the general profile and level
	let mut present = Vec::new();
	for _ in 0..max_sub {
		present.push((r.flag()?, r.flag()?));
	}
	if max_sub > 0 {
		r.skip(2 * (8 - max_sub as usize))?;
	}
	for (profile, level) in present {
		r.skip(if profile { 88 } else { 0 } + if level { 8 } else { 0 })?;
	}
	Some(())
}

fn hevc_scaling_lists(r: &mut BitReader) -> Option<()> {
	for size in 0..4u32 {
		for _ in (0..6).step_by(if size == 3 { 3 } else { 1 }) {
			if !r.flag()? {
				r.ue()?;
				continue;
			}
			if size > 1 {
				r.se()?;
			}
			for _ in 0..64.min(1 << (4 + (size << 1))) {
				r.se()?;
			}
		}
	}
	Some(())
}

/// A short-term reference picture set: its negative and positive POC distances.
struct RefSet {
	neg: Vec<i64>,
	pos: Vec<i64>,
}

/// HEVC 7.3.7 (as it stands in an SPS), with the derivation of 7.4.8 for a set predicted from
/// `before`: its length decides how many flags the next one has.
fn hevc_ref_set(r: &mut BitReader, before: Option<&RefSet>) -> Option<RefSet> {
	if let Some(before) = before {
		if r.flag()? {
			let minus = r.flag()?;
			let abs = i64::from(r.count(0x7fff)?) + 1;
			let delta = if minus { -abs } else { abs };
			// The distances of the set it is predicted from (negative, positive), then 0 for that
			// picture itself: each has its flags.
			let from: Vec<i64> = before.neg.iter().chain(&before.pos).copied().chain([0]).collect();
			let mut kept = Vec::new();
			for d in from {
				let used = r.flag()?;
				if used || r.flag()? {
					kept.push(d + delta);
				}
			}
			let mut neg: Vec<i64> = kept.iter().copied().filter(|d| *d < 0).collect();
			let mut pos: Vec<i64> = kept.into_iter().filter(|d| *d > 0).collect();
			neg.sort_unstable_by(|a, b| b.cmp(a));
			pos.sort_unstable();
			return (neg.len() + pos.len() <= 16).then_some(RefSet { neg, pos });
		}
	}
	let (n, p) = (r.count(16)?, r.count(16)?);
	let mut side = |count: u32, sign: i64| {
		let mut at = 0;
		(0..count)
			.map(|_| {
				at += sign * (i64::from(r.count(0x7fff)?) + 1);
				r.flag()?;
				Some(at)
			})
			.collect::<Option<Vec<i64>>>()
	};
	Some(RefSet { neg: side(n, -1)?, pos: side(p, 1)? })
}

struct BitReader<'a> {
	data: &'a [u8],
	at: usize,
	/// The stop bit: nothing is read from there on.
	end: usize,
}

impl BitReader<'_> {
	fn skip(&mut self, n: usize) -> Option<()> {
		self.at = self.at.checked_add(n).filter(|a| *a <= self.end)?;
		Some(())
	}
	fn bits(&mut self, n: u32) -> Option<u32> {
		let from = self.at;
		self.skip(n as usize)?;
		Some((from..self.at).fold(0, |v, i| v << 1 | u32::from(self.data[i / 8] >> (7 - i % 8) & 1)))
	}
	fn flag(&mut self) -> Option<bool> {
		self.bits(1).map(|b| b == 1)
	}
	fn ue(&mut self) -> Option<u32> {
		let mut zeros = 0;
		while !self.flag()? {
			zeros += 1;
			if zeros > 31 {
				return None;
			}
		}
		Some((1u32 << zeros) - 1 + self.bits(zeros)?)
	}
	fn se(&mut self) -> Option<i64> {
		let k = i64::from(self.ue()?);
		Some(if k % 2 == 1 { (k + 1) / 2 } else { -k / 2 })
	}
	/// A ue(v) the standard bounds by `max`: more means the parse went wrong.
	fn count(&mut self, max: u32) -> Option<u32> {
		self.ue().filter(|v| *v <= max)
	}
	/// The cropping / conformance window.
	fn window(&mut self) -> Option<()> {
		if self.flag()? {
			for _ in 0..4 {
				self.ue()?;
			}
		}
		Some(())
	}
}

#[derive(Default)]
struct BitWriter {
	bytes: Vec<u8>,
	bits: usize,
}

impl BitWriter {
	fn put(&mut self, v: u32, n: u32) {
		for i in (0..n).rev() {
			if self.bits % 8 == 0 {
				self.bytes.push(0);
			}
			*self.bytes.last_mut().expect("pushed above") |= ((v >> i & 1) as u8) << (7 - self.bits % 8);
			self.bits += 1;
		}
	}
	fn copy(&mut self, from: &[u8], bits: std::ops::Range<usize>) {
		for i in bits {
			self.put(u32::from(from[i / 8] >> (7 - i % 8) & 1), 1);
		}
	}
}

/// Remove the emulation prevention bytes (00 00 03).
fn unescape(nal: &[u8]) -> Vec<u8> {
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

/// Put them where the content needs them.
fn escape(rbsp: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(rbsp.len() + 8);
	let mut zeros = 0;
	for &b in rbsp {
		if zeros >= 2 && b <= 3 {
			out.push(3);
			zeros = 0;
		}
		zeros = if b == 0 { zeros + 1 } else { 0 };
		out.push(b);
	}
	out
}

#[cfg(test)]
pub(crate) mod tests;
