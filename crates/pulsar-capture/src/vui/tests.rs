//! SPSs are written here field by field after the standards' syntax tables, with the colour part
//! apart: the expected result is the same fields around a complete one, compared byte for byte.
//! Plus the real streams pulsar-render keeps for its own tests.

use super::*;

/// A syntax element.
#[derive(Clone, Copy)]
enum F {
	/// u(n)
	U(u32, u32),
	/// ue(v)
	Ue(u32),
	/// se(v)
	Se(i32),
}
use F::{Se, Ue, U};

fn bits(fields: &[F]) -> String {
	let ue = |v: u32| {
		let b = format!("{:b}", v + 1);
		"0".repeat(b.len() - 1) + &b
	};
	fields
		.iter()
		.map(|f| match *f {
			U(_, 0) => String::new(),
			U(v, n) => format!("{v:0n$b}", n = n as usize),
			Ue(v) => ue(v),
			Se(v) => ue(if v > 0 { v as u32 * 2 - 1 } else { v.unsigned_abs() * 2 }),
		})
		.collect()
}

/// The NAL of these fields: stop bit, alignment, emulation prevention.
fn nal(parts: &[&[F]]) -> Vec<u8> {
	let mut s: String = parts.iter().map(|p| bits(p)).collect();
	s.push('1');
	while s.len() % 8 != 0 {
		s.push('0');
	}
	let raw: Vec<u8> = s.as_bytes().chunks(8).map(|b| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 2).unwrap()).collect();
	let mut out: Vec<u8> = Vec::new();
	for b in raw {
		if b <= 3 && out.ends_with(&[0, 0]) {
			out.push(3);
		}
		out.push(b);
	}
	out
}

fn au(codec: Codec, sps: &[u8]) -> Vec<u8> {
	let (pps, idr): (&[u8], &[u8]) = match codec {
		Codec::H264 => (&[0x68, 0xeb, 0xe3, 0xcb], &[0x65, 0x88, 0, 0, 3, 1, 0x67, 9]),
		_ => (&[0x44, 0x01, 0xc1, 0x72], &[0x26, 0x01, 0xaf, 0, 0, 3, 1, 0x42]),
	};
	[&[0, 0, 0, 1], sps, &[0, 0, 0, 1], pps, &[0, 0, 1], idr].concat()
}

/// H.264 up to `vui_parameters_present_flag`: Main (77), or High with these scaling matrices.
fn h264(profile: u32, scaling: &[F], poc: &[F], crop: bool) -> Vec<F> {
	let mut f = vec![U(0x67, 8), U(profile, 8), U(0, 8), U(40, 8), Ue(0)];
	if profile == 100 {
		f.extend([Ue(1), Ue(0), Ue(0), U(0, 1)]);
		f.extend(if scaling.is_empty() { &[U(0, 1)][..] } else { scaling });
	}
	f.push(Ue(4));
	f.extend(poc);
	f.extend([Ue(2), U(0, 1), Ue(119), Ue(67), U(1, 1), U(1, 1)]);
	f.extend(if crop { &[U(1, 1), Ue(0), Ue(0), Ue(0), Ue(4)][..] } else { &[U(0, 1)] });
	f
}

fn h264_shapes() -> Vec<Vec<F>> {
	let mut scaling = vec![U(1, 1)];
	for i in 0..8 {
		// The first list ends early (next scale 0), one 8x8 list is written in full.
		scaling.extend(match i {
			0 => vec![U(1, 1), Se(2), Se(-10)],
			6 => [vec![U(1, 1)], vec![Se(1); 64]].concat(),
			_ => vec![U(0, 1)],
		});
	}
	vec![
		h264(77, &[], &[Ue(2)], true),
		h264(66, &[], &[Ue(0), Ue(4)], false),
		h264(100, &[], &[Ue(0), Ue(2)], true),
		h264(100, &scaling, &[Ue(1), U(0, 1), Se(-3), Se(5), Ue(3), Se(1), Se(-1), Se(4)], true),
	]
}

/// HEVC up to `vui_parameters_present_flag`, with everything optional used when `rich`.
fn hevc(rich: bool) -> Vec<F> {
	let max_sub = if rich { 2 } else { 0 };
	let mut f = vec![U(0x4201, 16), U(0, 4), U(max_sub, 3), U(1, 1)];
	// Main, compatible with Main and Main 10, progressive, frame only; level 4.
	f.extend([U(1, 8), U(0x6000_0000, 32), U(0x9000, 16), U(0, 32), U(120, 8)]);
	if rich {
		f.extend([U(0b11, 2), U(0b01, 2), U(0, 12)]);
		f.extend([U(1, 8), U(0, 32), U(0, 32), U(0, 16), U(90, 8), U(93, 8)]);
	}
	f.extend([Ue(0), Ue(1), Ue(1920), Ue(1088), U(1, 1), Ue(0), Ue(0), Ue(0), Ue(4), Ue(0), Ue(0), Ue(4)]);
	f.push(U(u32::from(rich), 1));
	for _ in 0..=max_sub {
		f.extend([Ue(3), Ue(0), Ue(0)]);
	}
	f.extend([Ue(0), Ue(3), Ue(0), Ue(3), Ue(1), Ue(1)]);
	if !rich {
		// No scaling lists, AMP, SAO, no PCM, one set (-1), no long-term pictures.
		f.extend([U(0, 1), U(1, 1), U(1, 1), U(0, 1), Ue(1), Ue(1), Ue(0), Ue(0), U(1, 1), U(0, 1), U(1, 1), U(1, 1)]);
		return f;
	}
	f.extend([U(1, 1), U(1, 1)]);
	for size in 0..4 {
		for matrix in 0..if size == 3 { 2 } else { 6 } {
			if matrix == 1 {
				f.extend([U(1, 1)]);
				f.extend(if size > 1 { vec![Se(-4)] } else { vec![] });
				f.extend(vec![Se(1); if size == 0 { 16 } else { 64 }]);
			} else {
				f.extend([U(0, 1), Ue(0)]);
			}
		}
	}
	f.extend([U(0, 1), U(1, 1), U(1, 1), U(0x77, 8), Ue(0), Ue(2), U(1, 1)]);
	// Four reference sets: {-1, -3, +2}; from it by -1; from that by +2; an explicit one.
	f.push(Ue(4));
	f.extend([Ue(2), Ue(1), Ue(0), U(1, 1), Ue(1), U(1, 1), Ue(1), U(1, 1)]);
	// By -1: -2, -4, +1 and -1 itself; the second is dropped.
	f.extend([U(1, 1), U(1, 1), Ue(0), U(1, 1), U(0, 1), U(0, 1), U(0, 1), U(1, 1), U(1, 1)]);
	// That set is {-1, -2, +1}. By +2: +1, 0 (never kept), +3 and +2.
	f.extend([U(1, 1), U(0, 1), Ue(1), U(1, 1), U(1, 1), U(1, 1), U(1, 1)]);
	// Which leaves {+1, +2, +3}: three flags and one for the picture itself, then an explicit set.
	f.extend([U(1, 1), U(1, 1), Ue(3), U(1, 1), U(1, 1), U(1, 1), U(1, 1)]);
	f.extend([U(1, 1), Ue(2), U(5, 8), U(1, 1), U(9, 8), U(0, 1), U(1, 1), U(0, 1)]);
	f
}

/// Every form the VUI's parts around the colour take: (before, after).
fn around(codec: Codec) -> Vec<(Vec<F>, Vec<F>)> {
	// Timing with its long runs of zeros: emulation prevention on both sides of the edit.
	let timing = [U(1, 1), U(1, 32), U(120, 32)];
	let after = match codec {
		Codec::H264 => [&[U(0, 1)][..], &timing, &[U(1, 1), U(0, 2), U(0, 1), U(1, 1)], &[U(1, 1), Ue(0), Ue(0), Ue(10), Ue(10), Ue(1), Ue(1)]].concat(),
		_ => [&[U(0, 1), U(0, 3), U(0, 1)][..], &timing, &[U(0, 1), U(0, 1), U(0, 1), U(0, 1)]].concat(),
	};
	let none = vec![U(0, if codec == Codec::H264 { 6 } else { 7 })];
	vec![
		(vec![U(1, 1), U(0, 1), U(0, 1)], after.clone()),
		(vec![U(1, 1), U(1, 1), U(1, 8), U(1, 1), U(0, 1)], none),
		(vec![U(1, 1), U(1, 1), U(255, 8), U(0, 16), U(0, 16), U(0, 1)], after),
	]
}

fn shapes(codec: Codec) -> Vec<Vec<F>> {
	match codec {
		Codec::H264 => h264_shapes(),
		// The SPS extension flag is after the VUI.
		_ => vec![hevc(false), hevc(true)],
	}
}

fn tail(codec: Codec) -> Vec<F> {
	if codec == Codec::H265 { vec![U(0, 1)] } else { vec![] }
}

fn signal(format: u32, range: u32, colours: Option<[u32; 3]>) -> Vec<F> {
	let mut f = vec![U(1, 1), U(format, 3), U(range, 1), U(u32::from(colours.is_some()), 1)];
	f.extend(colours.into_iter().flatten().map(|c| U(c, 8)));
	f
}

/// `colour` inside every shape of SPS must come out as `want` (`None` = the same bytes).
fn expect(codec: Codec, colour: &[F], want: Option<&[F]>) {
	for (s, head) in shapes(codec).iter().enumerate() {
		for (a, (before, after)) in around(codec).iter().enumerate() {
			let sps = |c: &[F]| au(codec, &nal(&[head, before, c, after, &tail(codec)]));
			let got = complete_sdr_colour(codec, sps(colour));
			assert_eq!(got, sps(want.unwrap_or(colour)), "{codec:?} shape {s} around {a}");
			assert_eq!(complete_sdr_colour(codec, got.clone()), got, "a second pass changes nothing");
		}
	}
}

const BOTH: [Codec; 2] = [Codec::H264, Codec::H265];

#[test]
fn a_missing_description_is_written() {
	for codec in BOTH {
		// No video signal type; the range only; the transfer only; AMD's H.264 (the reserved 0 twice).
		expect(codec, &[U(0, 1)], Some(&signal(5, 0, Some([1, 1, 1]))));
		expect(codec, &signal(5, 0, None), Some(&signal(5, 0, Some([1, 1, 1]))));
		expect(codec, &signal(5, 0, Some([2, 1, 2])), Some(&signal(5, 0, Some([1, 1, 1]))));
		expect(codec, &signal(0, 0, Some([0, 0, 2])), Some(&signal(0, 0, Some([1, 1, 1]))));
		// What is there stays: the format, the range, the transfer.
		expect(codec, &signal(1, 1, Some([1, 13, 2])), Some(&signal(1, 1, Some([1, 13, 1]))));
	}
}

#[test]
fn an_sps_without_vui_gets_one() {
	for codec in BOTH {
		for (s, head) in shapes(codec).iter().enumerate() {
			let before = au(codec, &nal(&[head, &[U(0, 1)], &tail(codec)]));
			let vui = [
				&[U(1, 1), U(0, 1), U(0, 1)][..],
				&signal(5, 0, Some([1, 1, 1])),
				&[U(0, if codec == Codec::H264 { 6 } else { 7 })],
			]
			.concat();
			let want = au(codec, &nal(&[head, &vui, &tail(codec)]));
			assert_eq!(complete_sdr_colour(codec, before), want, "{codec:?} shape {s}");
		}
	}
}

#[test]
fn a_named_colour_stays_byte_identical() {
	for codec in BOTH {
		for colours in [
			[1, 1, 1],    // complete
			[1, 6, 1],    // complete, another SDR transfer
			[9, 16, 9],   // HDR10
			[9, 16, 2],   // HDR10 without its matrix
			[2, 16, 2],   // PQ and nothing else
			[2, 18, 2],   // HLG
			[6, 6, 6],    // BT.601
			[2, 2, 6],    // a BT.601 matrix
			[12, 13, 2],  // Display P3
			[1, 13, 0],   // RGB
			[0, 0, 0],    // RGB
		] {
			expect(codec, &signal(5, 0, Some(colours)), None);
		}
	}
}

#[test]
fn what_does_not_parse_stays_as_it_is() {
	for codec in BOTH {
		for head in shapes(codec) {
			let whole = nal(&[&head, &[U(0, 1)], &tail(codec)]);
			// Cut off anywhere it must not panic, and never grow into something else than an SPS
			// that reads back.
			for n in 1..whole.len() {
				let cut = au(codec, &whole[..n]);
				let out = complete_sdr_colour(codec, cut.clone());
				assert!(out == cut || out.len() > cut.len());
			}
		}
		for junk in [vec![], vec![0], vec![0, 0, 1], vec![0, 0, 0, 1, 0x67], vec![0, 0, 1, 0x42, 1], vec![0xff; 64]] {
			assert_eq!(complete_sdr_colour(codec, junk.clone()), junk);
		}
	}
	let any = vec![0, 0, 0, 1, 0x67, 0x4d, 0, 40];
	assert_eq!(complete_sdr_colour(Codec::Av1, any.clone()), any);
}

#[test]
fn a_frame_without_parameter_sets_is_not_searched() {
	// An SPS header's bytes inside slice data are no SPS.
	let sps = nal(&[&h264_shapes()[0], &[U(0, 1)]]);
	let slice = [&[0, 0, 0, 1, 0x65, 0x88][..], &[0, 0, 1], &sps].concat();
	assert_eq!(complete_sdr_colour(Codec::H264, slice.clone()), slice);
}

/// `PULSAR_TEST_KEEP=<folder>`: the encoder tests put a keyframe there as the encoder made it, before
/// the colour is completed. `amd-mf.*` and `ms-software.h264` of pulsar-render's testdata were made so.
pub(crate) fn keep_keyframe(encoder: &str, codec: Codec, au: &[u8]) {
	let Ok(dir) = std::env::var("PULSAR_TEST_KEEP") else { return };
	let ext = if codec == Codec::H264 { "h264" } else { "h265" };
	std::fs::write(std::path::Path::new(&dir).join(format!("{encoder}.{ext}")), au).unwrap();
}

/// Real encoders' SPSs: read to the end, completed once, nothing else moved.
#[test]
fn real_streams_are_completed() {
	// x264, 1080p High, no colour in its VUI.
	let x264: &[u8] = &[
		0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00,
		0x00, 0x03, 0x00, 0xf0, 0x3c, 0x60, 0xc6, 0x58,
	];
	for (codec, stream) in [
		(Codec::H264, x264),
		(Codec::H264, &include_bytes!("../../../pulsar-render/testdata/test.h264")[..]),
		(Codec::H264, &include_bytes!("../../../pulsar-render/testdata/test-444.h264")[..]),
		(Codec::H265, &include_bytes!("../../../pulsar-render/testdata/test.h265")[..]),
		(Codec::H265, &include_bytes!("../../../pulsar-render/testdata/test-444.h265")[..]),
		// Keyframes of real Media Foundation encoders: AMD's hardware one, Microsoft's software one.
		(Codec::H264, &include_bytes!("../../../pulsar-render/testdata/amd-mf.h264")[..]),
		(Codec::H265, &include_bytes!("../../../pulsar-render/testdata/amd-mf.h265")[..]),
		(Codec::H264, &include_bytes!("../../../pulsar-render/testdata/ms-software.h264")[..]),
		// The clips of the still-picture tests.
		(Codec::H264, &include_bytes!("../../../../src-tauri/src/video_still/fixtures/sdr.h264")[..]),
		(Codec::H265, &include_bytes!("../../../../src-tauri/src/video_still/fixtures/sdr.hevc")[..]),
	] {
		let colour = |au: &[u8]| {
			let r = nal_ranges(codec, au).into_iter().find(|r| is_sps(codec, au[r.start])).expect("an SPS");
			let rbsp = unescape(&au[r.clone()]);
			(parse(codec, &rbsp).expect("it parses"), rbsp, r)
		};
		let (was, old, at) = colour(stream);
		println!("{codec:?}: {was:?}");
		let out = complete_sdr_colour(codec, stream.to_vec());
		let (is, new, to) = colour(&out);
		assert!(is.description.is_some_and(|d| d[0] == BT709 && !d.contains(&UNSPECIFIED) && d[2] == BT709), "{is:?}");
		assert_eq!(out[..at.start], stream[..at.start]);
		assert_eq!(out[to.end..], stream[at.end..], "the rest of the stream");
		if was.no_vui.is_none() {
			let after = |rbsp: &[u8], c: &Colour| {
				let mut r = BitReader { data: rbsp, at: c.signal.end, end: stop_bit(rbsp).unwrap() };
				std::iter::from_fn(|| r.flag()).collect::<Vec<_>>()
			};
			assert_eq!(after(&new, &is), after(&old, &was), "the rest of the VUI");
		}
	}
}

/// Streams that name their colours, BT.709, BT.601 or HDR10, leave as they came.
#[test]
fn real_streams_with_a_colour_stay_byte_identical() {
	macro_rules! stream {
		($f:literal) => {
			($f, &include_bytes!(concat!("../../../pulsar-render/testdata/", $f))[..])
		};
	}
	for (codec, (name, s)) in [
		(Codec::H264, stream!("colour-bt709.h264")),
		(Codec::H264, stream!("colour-bt601.h264")),
		(Codec::H265, stream!("test-hdr10.h265")),
	] {
		assert!(complete_sdr_colour(codec, s.to_vec()) == s, "{name} changed");
	}
	let (_, untagged) = stream!("colour-untagged.h264");
	assert_ne!(complete_sdr_colour(Codec::H264, untagged.to_vec()), untagged);
}
