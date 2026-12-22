//! Multichannel capture PCM (any width, speaker mask, rate; f32 or s16) into the interleaved
//! 48 kHz f32 the encoder takes, in the layout the client asked for: FL FR FC LFE BL BR [SL SR],
//! the order of WASAPI, SDL and the `parec` channel map used here. Pure.
//!
//! The client gets exactly the channel count it asked for (or plain stereo when the PC has
//! no more, see [`send_layout`]), never a third one: nothing in the stream says which it is, and
//! a released client asked for 7.1 decodes a 5.1 packet as noise.

use std::io::{self, Write};

use pulsar_core::audio::{ChannelLayout, GainSmoother};

const RATE: u32 = pulsar_core::audio::SAMPLE_RATE;

// Speaker bits (`dwChannelMask`), in the order their channels are interleaved.
const FL: u32 = 0x1;
const FR: u32 = 0x2;
const FC: u32 = 0x4;
const LFE: u32 = 0x8;
const BL: u32 = 0x10;
const BR: u32 = 0x20;
const FLC: u32 = 0x40;
const FRC: u32 = 0x80;
const BC: u32 = 0x100;
const SL: u32 = 0x200;
const SR: u32 = 0x400;
const TC: u32 = 0x800;
const TFL: u32 = 0x1000;
const TFC: u32 = 0x2000;
const TFR: u32 = 0x4000;
const TBL: u32 = 0x8000;
const TBC: u32 = 0x1_0000;
const TBR: u32 = 0x2_0000;

/// What a capture delivers: channel count and speaker mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Speakers {
	pub channels: u16,
	pub mask: u32,
}

impl Speakers {
	/// A capture whose device names no speakers for all its channels gets the usual ones.
	pub(super) fn new(channels: u16, mask: u32) -> Self {
		let named = mask.count_ones() == u32::from(channels);
		Self { channels, mask: if named { mask } else { usual_mask(channels) } }
	}
}

/// The speakers a device with this many channels usually has (0 = unknown: only its first two
/// channels are used, as front left and right).
fn usual_mask(channels: u16) -> u32 {
	match channels {
		3 => FL | FR | LFE,
		4 => FL | FR | BL | BR,
		5 => FL | FR | FC | BL | BR,
		6 => FL | FR | FC | LFE | BL | BR,
		7 => FL | FR | FC | LFE | BC | SL | SR,
		8 => FL | FR | FC | LFE | BL | BR | SL | SR,
		12 => FL | FR | FC | LFE | BL | BR | SL | SR | TFL | TFR | TBL | TBR,
		_ => 0,
	}
}

/// The order SDL3 delivers a capture device's channels in (its "channel layouts").
pub(super) fn sdl_speakers(channels: u16) -> Speakers {
	let mask = if channels == 5 { FL | FR | LFE | BL | BR } else { usual_mask(channels) };
	Speakers { channels, mask }
}

/// What goes to a client that asked for `asked`, from a source with `channels`: its layout once
/// the source has more than two channels, stereo otherwise.
pub(super) fn send_layout(asked: ChannelLayout, channels: u16) -> ChannelLayout {
	if channels > 2 {
		asked
	} else {
		ChannelLayout::Stereo
	}
}

/// One stream's channels: what is captured and what is sent. `source` is `None` for the stereo
/// captures (pulsar-core's own stereo format).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Shape {
	pub layout: ChannelLayout,
	pub source: Option<Speakers>,
}

impl Shape {
	pub(super) const STEREO: Shape = Shape { layout: ChannelLayout::Stereo, source: None };

	/// The shape for a client that asked for `asked` on an output with `speakers`.
	pub(super) fn of(asked: ChannelLayout, speakers: Speakers) -> Shape {
		match send_layout(asked, speakers.channels) {
			ChannelLayout::Stereo => Shape::STEREO,
			layout => Shape { layout, source: Some(speakers) },
		}
	}

	pub(super) fn channels(&self) -> usize {
		usize::from(self.layout.channels())
	}
}

/// Where each source channel goes in a 5.1 / 7.1 frame, and how loud.
pub(super) struct Remix {
	/// (source channel, target channel, gain)
	routes: Vec<(usize, usize, f32)>,
}

impl Remix {
	pub(super) fn new(from: Speakers, to: ChannelLayout) -> Self {
		let wide = to == ChannelLayout::Surround71;
		let mask = from.mask;
		if mask == 0 {
			let n = usize::from(from.channels.min(2));
			return Self { routes: (0..n).map(|c| (c, c, 1.0)).collect() };
		}
		// 5.1 has one surround pair (4, 5). 7.1 has the back pair there and the side pair at 6, 7;
		// a source with a single pair goes to the sides of 7.1, where a 5.1 set stands too (and
		// where the PS5 app plays 5.1's pair).
		let two_pairs = mask & (SL | SR) != 0 && mask & (BL | BR) != 0;
		let side = if wide { 6 } else { 4 };
		let (back, back_gain) = match (wide, two_pairs) {
			(true, true) => (4, 1.0),
			(true, false) => (6, 1.0),
			(false, true) => (4, H),
			(false, false) => (4, 1.0),
		};
		const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
		let mut routes = Vec::new();
		let bits = (0..32).map(|b| 1u32 << b).filter(|b| mask & b != 0);
		for (c, bit) in bits.enumerate().take(usize::from(from.channels)) {
			let mut to = |targets: &[(usize, f32)]| routes.extend(targets.iter().map(|&(t, g)| (c, t, g)));
			match bit {
				FL => to(&[(0, 1.0)]),
				FR => to(&[(1, 1.0)]),
				FC => to(&[(2, 1.0)]),
				LFE => to(&[(3, 1.0)]),
				BL => to(&[(back, back_gain)]),
				BR => to(&[(back + 1, back_gain)]),
				SL => to(&[(side, 1.0)]),
				SR => to(&[(side + 1, 1.0)]),
				FLC => to(&[(0, H), (2, H)]),
				FRC => to(&[(1, H), (2, H)]),
				BC => to(&[(4, H), (5, H)]),
				TC => to(&[(0, 0.5), (1, 0.5), (4, 0.5), (5, 0.5)]),
				TFL => to(&[(0, H)]),
				TFC => to(&[(2, H)]),
				TFR => to(&[(1, H)]),
				TBL => to(&[(4, H)]),
				TBC => to(&[(4, 0.5), (5, 0.5)]),
				TBR => to(&[(5, H)]),
				_ => {}
			}
		}
		Self { routes }
	}

	/// One frame; `out` has the target's channels.
	pub(super) fn frame(&self, src: &[f32], out: &mut [f32]) {
		out.fill(0.0);
		for &(from, to, gain) in &self.routes {
			out[to] += src[from] * gain;
		}
	}
}

/// Linear-interpolating resampler to 48 kHz for interleaved frames of any width. It has no
/// low-pass, so a 96 / 192 kHz endpoint folds what lies above 24 kHz: inaudible sources in practice.
pub(super) struct To48k {
	/// Input frames per output frame.
	step: f64,
	/// Position of the next output frame, counted from `prev`.
	pos: f64,
	/// Empty before the first frame.
	prev: Vec<f32>,
}

impl To48k {
	pub(super) fn new(rate: u32) -> Self {
		Self { step: f64::from(rate.max(1)) / f64::from(RATE), pos: 0.0, prev: Vec::new() }
	}

	pub(super) fn push(&mut self, cur: &[f32], out: &mut Vec<u8>) {
		if self.prev.len() == cur.len() {
			while self.pos < 1.0 {
				let t = self.pos as f32;
				for (a, b) in self.prev.iter().zip(cur) {
					out.extend_from_slice(&(a + (b - a) * t).to_le_bytes());
				}
				self.pos += self.step;
			}
			self.pos -= 1.0;
		}
		self.prev.clear();
		self.prev.extend_from_slice(cur);
	}
}

/// Capture bytes to 48 kHz f32le in a 5.1 / 7.1 layout, with the volume-compensation gain of the
/// endpoint loopback (1 when none is set). The surround counterpart of
/// `pulsar_core::audio::StereoConverter`; a write may end anywhere in a frame.
pub(super) struct SurroundConverter {
	channels: usize,
	float: bool,
	remix: Remix,
	gain: GainSmoother,
	resample: Option<To48k>,
	pending: Vec<u8>,
	src: Vec<f32>,
	dst: Vec<f32>,
}

impl SurroundConverter {
	pub(super) fn new(from: Speakers, float: bool, rate: u32, to: ChannelLayout) -> Self {
		Self {
			channels: usize::from(from.channels.max(1)),
			float,
			remix: Remix::new(from, to),
			gain: GainSmoother::new(rate, 10.0),
			resample: (rate != RATE).then(|| To48k::new(rate)),
			pending: Vec::new(),
			src: vec![0.0; usize::from(from.channels.max(1))],
			dst: vec![0.0; usize::from(to.channels())],
		}
	}

	pub(super) fn set_gain(&mut self, g: f32) {
		self.gain.set_target(g);
	}

	/// Append every whole frame of `input` (and what was left of the last one) to `out`.
	pub(super) fn convert(&mut self, input: &[u8], out: &mut Vec<u8>) {
		let sample = if self.float { 4 } else { 2 };
		let frame = self.channels * sample;
		self.pending.extend_from_slice(input);
		let whole = self.pending.len() / frame * frame;
		for fr in self.pending[..whole].chunks_exact(frame) {
			for (dst, b) in self.src.iter_mut().zip(fr.chunks_exact(sample)) {
				*dst = if self.float {
					f32::from_le_bytes([b[0], b[1], b[2], b[3]])
				} else {
					f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0
				};
			}
			self.remix.frame(&self.src, &mut self.dst);
			let g = self.gain.next();
			if g != 1.0 {
				// Clamped as in the stereo converter: a volume step that reaches the capture before
				// its gain does must not blast the client.
				self.dst.iter_mut().for_each(|v| *v = (*v * g).clamp(-1.0, 1.0));
			}
			match &mut self.resample {
				Some(rs) => rs.push(&self.dst, out),
				None => out.extend(self.dst.iter().flat_map(|v| v.to_le_bytes())),
			}
		}
		self.pending.drain(..whole);
	}
}

/// A capture's sink that hands [`SurroundConverter`]'s output on.
pub(super) struct Converted<W: Write> {
	conv: SurroundConverter,
	out: Vec<u8>,
	to: W,
}

impl<W: Write> Converted<W> {
	pub(super) fn new(conv: SurroundConverter, to: W) -> Self {
		Self { conv, out: Vec::new(), to }
	}
}

impl<W: Write> Write for Converted<W> {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		self.out.clear();
		self.conv.convert(buf, &mut self.out);
		self.to.write_all(&self.out)?;
		Ok(buf.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		self.to.flush()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use ChannelLayout::{Stereo, Surround51, Surround71};

	const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
	const SIDE_51: u32 = FL | FR | FC | LFE | SL | SR;

	/// One frame with `1, 2, 3…` in the source's channels.
	fn mix(from: Speakers, to: ChannelLayout) -> Vec<f32> {
		let src: Vec<f32> = (1..=from.channels).map(f32::from).collect();
		let mut out = vec![9.0; usize::from(to.channels())];
		Remix::new(from, to).frame(&src, &mut out);
		out
	}

	#[test]
	fn the_same_layout_passes_unchanged() {
		assert_eq!(mix(Speakers::new(6, 0x3f), Surround51), [1., 2., 3., 4., 5., 6.]);
		assert_eq!(mix(Speakers::new(6, SIDE_51), Surround51), [1., 2., 3., 4., 5., 6.]);
		assert_eq!(mix(Speakers::new(8, 0x63f), Surround71), [1., 2., 3., 4., 5., 6., 7., 8.]);
		assert_eq!(mix(Speakers::new(6, 0), Surround51), [1., 2., 3., 4., 5., 6.], "no mask: the usual speakers");
	}

	#[test]
	fn one_layout_becomes_the_other() {
		// The one surround pair of 5.1 plays at the sides of 7.1, whichever name it has.
		for mask in [0x3f, SIDE_51] {
			assert_eq!(mix(Speakers::new(6, mask), Surround71), [1., 2., 3., 4., 0., 0., 5., 6.]);
		}
		// 7.1 into 5.1: both pairs into the one, the back 3 dB down.
		let got = mix(Speakers::new(8, 0x63f), Surround51);
		assert_eq!(got[..4], [1., 2., 3., 4.]);
		assert!((got[4] - (7. + 5. * H)).abs() < 1e-5 && (got[5] - (8. + 6. * H)).abs() < 1e-5, "{got:?}");
	}

	#[test]
	fn other_outputs_keep_their_speakers() {
		assert_eq!(mix(Speakers::new(4, 0), Surround51), [1., 2., 0., 0., 3., 4.], "quad");
		assert_eq!(mix(Speakers::new(4, 0), Surround71), [1., 2., 0., 0., 0., 0., 3., 4.]);
		assert_eq!(mix(Speakers::new(3, 0), Surround51), [1., 2., 0., 3., 0., 0.], "2.1");
		assert_eq!(mix(sdl_speakers(5), Surround51), [1., 2., 0., 3., 4., 5.], "SDL's fifth layout is 4.1");
		assert_eq!(mix(Speakers::new(16, 0), Surround51), [1., 2., 0., 0., 0., 0.], "unknown: the first two");
		// 7.1.4: the heights go down to the speakers below them.
		let got = mix(Speakers::new(12, 0), Surround71);
		assert!((got[0] - (1. + 9. * H)).abs() < 1e-5 && (got[4] - (5. + 11. * H)).abs() < 1e-5, "{got:?}");
	}

	#[test]
	fn the_client_gets_what_it_asked_for_or_stereo() {
		for asked in [Surround51, Surround71] {
			for channels in [0, 1, 2] {
				assert_eq!(Shape::of(asked, Speakers::new(channels, 0)), Shape::STEREO);
			}
			for channels in [4, 6, 8, 12] {
				assert_eq!(Shape::of(asked, Speakers::new(channels, 0)).layout, asked);
			}
		}
		assert_eq!(Shape::of(Stereo, Speakers::new(8, 0)), Shape::STEREO);
	}

	fn floats(b: &[u8]) -> Vec<f32> {
		b.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
	}

	#[test]
	fn writes_may_end_anywhere_and_16_bit_is_read() {
		let frames = 200;
		let pcm: Vec<u8> = (0..frames).flat_map(|i| (0..6).flat_map(move |c| ((i * 6 + c) as i16).to_le_bytes())).collect();
		let mut conv = SurroundConverter::new(Speakers::new(6, 0x3f), false, 48_000, Surround71);
		let mut out = Vec::new();
		for chunk in pcm.chunks(7) {
			conv.convert(chunk, &mut out);
		}
		let out = floats(&out);
		assert_eq!(out.len(), frames * 8);
		for (i, f) in out.chunks_exact(8).enumerate() {
			let at = |c: usize| (i * 6 + c) as f32 / 32768.0;
			assert_eq!(f, [at(0), at(1), at(2), at(3), 0., 0., at(4), at(5)]);
		}
	}

	#[test]
	fn another_rate_becomes_48k_in_every_channel() {
		for rate in [44_100u32, 96_000, 192_000] {
			let mut conv = SurroundConverter::new(Speakers::new(8, 0x63f), true, rate, Surround71);
			// A ramp per channel: linear interpolation keeps it exact.
			let pcm: Vec<u8> = (0..rate)
				.flat_map(|i| (0..8).flat_map(move |c| ((i as f64 / f64::from(rate)) as f32 * 0.1 * (c + 1) as f32).to_le_bytes()))
				.collect();
			let mut out = Vec::new();
			conv.convert(&pcm, &mut out);
			let out = floats(&out);
			assert!((out.len() / 8).abs_diff(48_000) <= 2, "{rate}: {} frames", out.len() / 8);
			for (i, f) in out.chunks_exact(8).enumerate().step_by(997) {
				for (c, v) in f.iter().enumerate() {
					let want = i as f32 / 48_000.0 * 0.1 * (c + 1) as f32;
					assert!((v - want).abs() < 1e-4, "{rate}: frame {i} channel {c}: {v} for {want}");
				}
			}
		}
	}

	#[test]
	fn the_volume_gain_applies_to_every_channel_and_is_clamped() {
		let mut conv = SurroundConverter::new(Speakers::new(6, 0x3f), true, 48_000, Surround51);
		conv.set_gain(4.0);
		let pcm: Vec<u8> =
			(0..48_000).flat_map(|_| [0.1f32, 0.05, 0.02, 0.01, 0.2, 0.5].into_iter().flat_map(f32::to_le_bytes)).collect();
		let mut out = Vec::new();
		conv.convert(&pcm, &mut out);
		let out = floats(&out);
		let last = &out[out.len() - 6..];
		for (got, want) in last.iter().zip([0.4, 0.2, 0.08, 0.04, 0.8, 1.0]) {
			assert!((got - want).abs() < 1e-3, "{last:?}");
		}
	}
}
