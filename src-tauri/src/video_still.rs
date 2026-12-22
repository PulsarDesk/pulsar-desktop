//! One decoded picture of a streamed session, for the replay screenshot (`replay.rs`): the
//! units from the newest keyframe to the newest frame go through the OS video decoder and the
//! LAST picture comes back as 8-bit RGB (an HDR10 / HLG stream tone-mapped to SDR here).
//!
//! * Windows: Media Foundation (a Source Reader over the units written as MP4 by `mp4mux`) —
//!   the Microsoft H.264 decoder always; HEVC / AV1 when their Store extensions are installed.
//! * macOS: VideoToolbox (H.264 / HEVC, AV1 where the Mac decodes it), `video_still/mac.rs`.
//! * Linux: GStreamer, through a `gst-launch-1.0` child, `video_still/linux.rs`.
//!
//! No decoder for the codec is an `Err`; the caller then tries the ffmpeg CLI when the user has
//! one.
//!
//! The decoders hand back NV12 / P010; [`to_rgb`] converts (BT.601 / 709 / 2020, limited or
//! full range) and tone-maps PQ / HLG with the same curve the old ffmpeg path used (linear at
//! 203 nits = SDR white, Hable, BT.2020 → BT.709 primaries).

use crate::replay::{Stored, VCodec};

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod win;

/// A decoded picture, 8-bit RGB, rows packed.
pub struct Picture {
	pub width: u32,
	pub height: u32,
	pub rgb: Vec<u8>,
	/// Converted from HDR (PQ / HLG) to SDR.
	pub tone_mapped: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Matrix {
	Bt601,
	Bt709,
	Bt2020,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
	Sdr,
	Pq,
	Hlg,
}

/// A 4:2:0 semi-planar picture as a decoder returns it: NV12 (8-bit) or P010 (10 bits in the
/// high bits of 16-bit little-endian words).
pub struct Yuv<'a> {
	pub y: &'a [u8],
	pub y_stride: usize,
	pub uv: &'a [u8],
	pub uv_stride: usize,
	pub width: u32,
	pub height: u32,
	pub p010: bool,
	pub matrix: Matrix,
	pub full_range: bool,
	pub transfer: Transfer,
}

/// Decode `aus` (a keyframe first) and return the last picture.
pub fn last_picture(codec: VCodec, aus: &[Stored]) -> Result<Picture, String> {
	if aus.is_empty() {
		return Err("no picture buffered yet".into());
	}
	#[cfg(windows)]
	{
		win::last_picture(codec, aus)
	}
	#[cfg(target_os = "macos")]
	{
		mac::last_picture(codec, aus)
	}
	#[cfg(not(any(windows, target_os = "macos")))]
	{
		linux::last_picture(codec, aus)
	}
}

/// How the stream itself says its pictures are coded: (matrix, transfer, full range). `None`
/// when it does not; a field it leaves unspecified follows Pulsar's convention (BT.709 for SDR,
/// BT.2020 for HDR).
fn signalled(info: &crate::mp4mux::StreamInfo) -> Option<(Matrix, Transfer, bool)> {
	let c = info.color?;
	let transfer = match c.transfer {
		16 => Transfer::Pq,
		18 => Transfer::Hlg,
		_ => Transfer::Sdr,
	};
	let matrix = match c.matrix {
		1 => Matrix::Bt709,
		4..=7 => Matrix::Bt601,
		9 | 10 => Matrix::Bt2020,
		_ if transfer != Transfer::Sdr => Matrix::Bt2020,
		_ => Matrix::Bt709,
	};
	Some((matrix, transfer, c.full_range))
}

/// Write `pic` as PNG.
pub fn save_png(pic: &Picture, out: &std::path::Path) -> Result<(), String> {
	let img = image::RgbImage::from_raw(pic.width, pic.height, pic.rgb.clone()).ok_or("bad picture size")?;
	img.save_with_format(out, image::ImageFormat::Png).map_err(|e| {
		let _ = std::fs::remove_file(out);
		format!("{}: {e}", out.display())
	})
}

fn pq_eotf(e: f32) -> f32 {
	// SMPTE ST 2084 → nits.
	const M1: f32 = 0.159_301_76;
	const M2: f32 = 78.84375;
	const C1: f32 = 0.835_937_5;
	const C2: f32 = 18.851_562;
	const C3: f32 = 18.6875;
	let p = e.clamp(0.0, 1.0).powf(1.0 / M2);
	let n = (p - C1).max(0.0) / (C2 - C3 * p);
	10_000.0 * n.powf(1.0 / M1)
}

fn hlg_inverse_oetf(e: f32) -> f32 {
	const A: f32 = 0.178_832_77;
	const B: f32 = 0.284_668_92;
	const C: f32 = 0.559_910_7;
	let e = e.clamp(0.0, 1.0);
	if e <= 0.5 { e * e / 3.0 } else { (((e - C) / A).exp() + B) / 12.0 }
}

fn hable(x: f32) -> f32 {
	const A: f32 = 0.15;
	const B: f32 = 0.50;
	const C: f32 = 0.10;
	const D: f32 = 0.20;
	const E: f32 = 0.02;
	const F: f32 = 0.30;
	(x * (A * x + C * B) + D * E) / (x * (A * x + B) + D * F) - E / F
}

/// Linear → BT.709 / sRGB-style display code (0..1).
fn oetf_709(l: f32) -> f32 {
	let l = l.clamp(0.0, 1.0);
	if l < 0.018 { 4.5 * l } else { 1.099 * l.powf(0.45) - 0.099 }
}

/// SDR reference white for the HDR → SDR mapping (BT.2408), and the assumed HDR peak.
const REF_NITS: f32 = 203.0;
const PEAK_NITS: f32 = 1000.0;

/// NV12 / P010 → packed RGB8, tone-mapping HDR. Returns (rgb, tone_mapped).
pub fn to_rgb(f: &Yuv) -> (Vec<u8>, bool) {
	let (w, h) = (f.width as usize, f.height as usize);
	let (kr, kb) = match f.matrix {
		Matrix::Bt601 => (0.299f32, 0.114f32),
		Matrix::Bt709 => (0.2126, 0.0722),
		Matrix::Bt2020 => (0.2627, 0.0593),
	};
	let kg = 1.0 - kr - kb;
	let max = if f.p010 { 1023.0 } else { 255.0 };
	let s = if f.p010 { 4.0 } else { 1.0 };
	let (y_off, y_rng, c_rng) = if f.full_range { (0.0, max, max) } else { (16.0 * s, 219.0 * s, 224.0 * s) };
	let c_mid = 128.0 * s;
	let sample = |plane: &[u8], stride: usize, x: usize, yy: usize| -> f32 {
		if f.p010 {
			let i = yy * stride + x * 2;
			(u16::from_le_bytes([plane[i], plane[i + 1]]) >> 6) as f32
		} else {
			plane[yy * stride + x] as f32
		}
	};
	let hdr = f.transfer != Transfer::Sdr;
	let peak = PEAK_NITS / REF_NITS;
	let white = hable(peak);
	let mut out = Vec::with_capacity(w * h * 3);
	for yy in 0..h {
		for x in 0..w {
			let yv = (sample(f.y, f.y_stride, x, yy) - y_off) / y_rng;
			let cx = x / 2;
			let cb = (sample(f.uv, f.uv_stride, cx * 2, yy / 2) - c_mid) / c_rng;
			let cr = (sample(f.uv, f.uv_stride, cx * 2 + 1, yy / 2) - c_mid) / c_rng;
			let r = yv + 2.0 * (1.0 - kr) * cr;
			let b = yv + 2.0 * (1.0 - kb) * cb;
			let g = (yv - kr * r - kb * b) / kg;
			let rgb = if hdr {
				// Display-linear, relative to SDR white.
				let lin = |v: f32| match f.transfer {
					Transfer::Pq => pq_eotf(v) / REF_NITS,
					// HLG: scene light → a 1000-nit display (system gamma 1.2 on each channel,
					// close enough for a still).
					_ => hlg_inverse_oetf(v).powf(1.2) * PEAK_NITS / REF_NITS,
				};
				let (r, g, b) = (lin(r), lin(g), lin(b));
				// BT.2020 → BT.709 primaries.
				let r2 = 1.6605 * r - 0.5876 * g - 0.0728 * b;
				let g2 = -0.1246 * r + 1.1329 * g - 0.0083 * b;
				let b2 = -0.0182 * r - 0.1006 * g + 1.1187 * b;
				let (r2, g2, b2) = (r2.max(0.0), g2.max(0.0), b2.max(0.0));
				// Hable on the brightest channel (keeps the hue, no desaturation).
				let sig = r2.max(g2).max(b2);
				let k = if sig > 1e-6 { (hable(sig) / white) / sig } else { 0.0 };
				[oetf_709(r2 * k), oetf_709(g2 * k), oetf_709(b2 * k)]
			} else {
				[r, g, b]
			};
			for v in rgb {
				out.push((v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
			}
		}
	}
	(out, hdr)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn nv12(yv: u8, u: u8, v: u8, w: usize, h: usize) -> (Vec<u8>, Vec<u8>) {
		(vec![yv; w * h], [u, v].repeat(w / 2 * h / 2))
	}

	#[test]
	fn limited_range_bt709_primaries() {
		// BT.709 limited: white, black, and pure red (Y 63, Cb 102, Cr 240).
		for ((yv, u, v), want) in [((235, 128, 128), [255, 255, 255]), ((16, 128, 128), [0, 0, 0]), ((63, 102, 240), [255, 0, 0])] {
			let (y, uv) = nv12(yv, u, v, 4, 2);
			let f = Yuv {
				y: &y,
				y_stride: 4,
				uv: &uv,
				uv_stride: 4,
				width: 4,
				height: 2,
				p010: false,
				matrix: Matrix::Bt709,
				full_range: false,
				transfer: Transfer::Sdr,
			};
			let (rgb, mapped) = to_rgb(&f);
			assert!(!mapped);
			assert_eq!(rgb.len(), 4 * 2 * 3);
			for (c, w) in rgb[..3].iter().zip(want) {
				assert!((*c as i32 - w).abs() <= 2, "{yv},{u},{v} → {:?} want {want:?}", &rgb[..3]);
			}
		}
	}

	#[test]
	fn p010_pq_reference_white_maps_near_sdr_white_and_highlights_do_not_clip_hard() {
		// PQ code for 203 nits ≈ 0.58 → 10-bit limited ≈ 64 + 0.58 * 876.
		let code = |n: f32| {
			let mut lo = 0.0f32;
			let mut hi = 1.0f32;
			for _ in 0..40 {
				let m = (lo + hi) / 2.0;
				if pq_eotf(m) < n { lo = m } else { hi = m }
			}
			((64.0 + lo * 876.0).round() as u16) << 6
		};
		let px = |n: f32| {
			let yv = code(n).to_le_bytes();
			let c = (512u16 << 6).to_le_bytes();
			let y: Vec<u8> = yv.repeat(4);
			let uv: Vec<u8> = [c, c].concat().repeat(1);
			let f = Yuv {
				y: &y,
				y_stride: 4,
				uv: &uv,
				uv_stride: 4,
				width: 2,
				height: 2,
				p010: true,
				matrix: Matrix::Bt2020,
				full_range: false,
				transfer: Transfer::Pq,
			};
			let (rgb, mapped) = to_rgb(&f);
			assert!(mapped);
			rgb[0]
		};
		let white = px(203.0);
		let bright = px(1000.0);
		let black = px(0.0);
		assert!(black < 5, "black {black}");
		assert!(white > 120 && white < 250, "SDR white {white}");
		assert!(bright > white, "highlights above white ({bright} vs {white})");
	}
}
