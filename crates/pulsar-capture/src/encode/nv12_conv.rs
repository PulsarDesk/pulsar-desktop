//! BGRA capture → NV12 (BT.709 limited) for the Media Foundation encoders: on the GPU through
//! the VideoProcessor ([`Nv12Converter`], scale + rotation in one blit), or on the CPU
//! ([`bgra_to_nv12`]) for an adapter without a video device (the Microsoft Basic Render Driver
//! of a virtual machine, a GPU driver without video support) in front of the software encoder.
#![cfg(windows)]

use std::ffi::c_void;

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::*;

/// The VideoProcessor of one encoder: capture size → encode size, rotation, BT.709 limited.
pub(super) struct Nv12Converter {
	vdevice: ID3D11VideoDevice,
	vctx: ID3D11VideoContext,
	vproc: ID3D11VideoProcessor,
	vp_enum: ID3D11VideoProcessorEnumerator,
	/// The input view of the last source texture (keyed by its COM pointer).
	in_view: Option<(*mut c_void, ID3D11VideoProcessorInputView)>,
	rotation: u32,
	rotation_set: bool,
}

impl Nv12Converter {
	pub(super) unsafe fn new(
		device: &ID3D11Device,
		context: &ID3D11DeviceContext,
		(cap_w, cap_h): (u32, u32),
		(w, h): (u32, u32),
		rotation: u32,
	) -> Result<Self, String> {
		let vdevice: ID3D11VideoDevice = device
			.cast()
			.map_err(|e| format!("mf: no video device ({e}) — capture device lacks VIDEO_SUPPORT"))?;
		let vctx: ID3D11VideoContext = context.cast().map_err(|e| format!("mf: no video context: {e}"))?;
		let (vp_enum, vproc) = super::d3d::build_video_processor(&vdevice, cap_w, cap_h, w, h)?;
		super::d3d::set_sdr_colour_spaces(&vctx, &vproc); // BT.709 limited, as the media type says
		Ok(Nv12Converter { vdevice, vctx, vproc, vp_enum, in_view: None, rotation, rotation_set: false })
	}

	/// Convert `src` into the NV12 texture `dst`; `out_view` caches its output view.
	pub(super) unsafe fn blt(
		&mut self,
		src: &ID3D11Texture2D,
		dst: &ID3D11Texture2D,
		out_view: &mut Option<ID3D11VideoProcessorOutputView>,
	) -> Result<(), String> {
		if out_view.is_none() {
			let d = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
				ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
				Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
			};
			let mut v = None;
			self.vdevice
				.CreateVideoProcessorOutputView(dst, &self.vp_enum, &d, Some(&mut v))
				.map_err(|e| format!("CreateVideoProcessorOutputView: {e}"))?;
			*out_view = v;
		}
		let raw = src.as_raw();
		if self.in_view.as_ref().map(|(k, _)| *k) != Some(raw) {
			let d = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
				FourCC: 0,
				ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
				Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
			};
			let mut v = None;
			self.vdevice
				.CreateVideoProcessorInputView(src, &self.vp_enum, &d, Some(&mut v))
				.map_err(|e| format!("CreateVideoProcessorInputView: {e}"))?;
			self.in_view = v.map(|v| (raw, v));
		}
		if !self.rotation_set {
			let rot = match self.rotation {
				90 => D3D11_VIDEO_PROCESSOR_ROTATION_90,
				180 => D3D11_VIDEO_PROCESSOR_ROTATION_180,
				270 => D3D11_VIDEO_PROCESSOR_ROTATION_270,
				_ => D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
			};
			self.vctx.VideoProcessorSetStreamRotation(&self.vproc, 0, true, rot);
			self.rotation_set = true;
		}
		let out_view = out_view.clone().ok_or("no output view")?;
		let in_view = self.in_view.as_ref().map(|(_, v)| v.clone()).ok_or("no input view")?;
		let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
			Enable: true.into(),
			pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
			..Default::default()
		};
		let r = self.vctx.VideoProcessorBlt(&self.vproc, &out_view, 0, std::slice::from_ref(&stream));
		std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
		r.map_err(|e| format!("VideoProcessorBlt: {e}"))
	}
}

/// A BGRA picture in system memory (`pitch` bytes per row).
#[derive(Clone, Copy)]
pub(super) struct Bgra<'a> {
	pub data: &'a [u8],
	pub pitch: usize,
	pub width: usize,
	pub height: usize,
}

/// BGRA → tightly packed NV12 of `dw` x `dh` (both even), BT.709 limited range, scaled
/// bilinearly and rotated clockwise by `rotation` degrees (0 / 90 / 180 / 270): the same
/// picture the VideoProcessor makes. Chroma is the average of each 2x2 block.
pub(super) fn bgra_to_nv12(src: Bgra, rotation: u32, dst: &mut Vec<u8>, dw: usize, dh: usize) {
	dst.resize(dw * dh * 3 / 2, 0);
	let turned = matches!(rotation, 90 | 270);
	// The upright (rotated) source size.
	let (rw, rh) = if turned { (src.height, src.width) } else { (src.width, src.height) };
	if rw == 0 || rh == 0 || dw < 2 || dh < 2 {
		return;
	}
	let px = |sx: usize, sy: usize| -> [i32; 3] {
		let o = sy * src.pitch + sx * 4;
		[src.data[o] as i32, src.data[o + 1] as i32, src.data[o + 2] as i32]
	};
	// The source pixel at (u, v) of the upright picture.
	let at = |u: usize, v: usize| match rotation {
		90 => px(v, src.height - 1 - u),
		180 => px(src.width - 1 - u, src.height - 1 - v),
		270 => px(src.width - 1 - v, u),
		_ => px(u, v),
	};
	// Output pixel centre → (source pixel, its neighbour, 8-bit weight of the neighbour).
	let map = |i: usize, out: usize, inp: usize| {
		let p = (((2 * i + 1) * inp * 256) / (2 * out)).saturating_sub(128).min((inp - 1) * 256);
		(p >> 8, ((p >> 8) + 1).min(inp - 1), (p & 255) as i32)
	};
	let cols: Vec<_> = (0..dw).map(|x| map(x, dw, rw)).collect();
	let straight = !turned && rotation != 180 && rw == dw && rh == dh;
	let row = |y: usize, out: &mut [[i32; 3]]| {
		if straight {
			let line = &src.data[y * src.pitch..][..dw * 4];
			for (o, p) in out.iter_mut().zip(line.chunks_exact(4)) {
				*o = [p[0] as i32, p[1] as i32, p[2] as i32];
			}
			return;
		}
		let (v0, v1, fy) = map(y, dh, rh);
		for (o, &(u0, u1, fx)) in out.iter_mut().zip(&cols) {
			let (a, b, c, d) = (at(u0, v0), at(u1, v0), at(u0, v1), at(u1, v1));
			for i in 0..3 {
				let top = a[i] * (256 - fx) + b[i] * fx;
				let bottom = c[i] * (256 - fx) + d[i] * fx;
				o[i] = (top * (256 - fy) + bottom * fy + (1 << 15)) >> 16;
			}
		}
	};
	let (luma, chroma) = dst.split_at_mut(dw * dh);
	let mut r0 = vec![[0i32; 3]; dw];
	let mut r1 = r0.clone();
	for (pair, uv) in luma.chunks_exact_mut(dw * 2).zip(chroma.chunks_exact_mut(dw)).enumerate().map(|(i, (l, c))| ((i, l), c)) {
		let (i, lines) = pair;
		row(i * 2, &mut r0);
		row(i * 2 + 1, &mut r1);
		let (l0, l1) = lines.split_at_mut(dw);
		for (l, r) in [(l0, &r0), (l1, &r1)] {
			for (o, p) in l.iter_mut().zip(r) {
				*o = luma709(*p);
			}
		}
		for ((o, a), b) in uv.chunks_exact_mut(2).zip(r0.chunks_exact(2)).zip(r1.chunks_exact(2)) {
			let sum = [0, 1, 2].map(|c| a[0][c] + a[1][c] + b[0][c] + b[1][c]);
			[o[0], o[1]] = chroma709(sum);
		}
	}
}

/// BT.709 limited-range luma of a [B, G, R] pixel (16.16 fixed point).
fn luma709([b, g, r]: [i32; 3]) -> u8 {
	((11966 * r + 40254 * g + 4064 * b + (16 << 16) + (1 << 15)) >> 16) as u8
}

/// BT.709 limited-range [Cb, Cr] of the sum of four [B, G, R] pixels (16.18 fixed point).
fn chroma709([b, g, r]: [i32; 3]) -> [u8; 2] {
	let round = (128 << 18) + (1 << 17);
	let cb = (28784 * b - 22188 * g - 6596 * r + round) >> 18;
	let cr = (28784 * r - 26145 * g - 2639 * b + round) >> 18;
	[cb.clamp(0, 255) as u8, cr.clamp(0, 255) as u8]
}

#[cfg(test)]
mod tests {
	use super::*;

	fn picture(w: usize, h: usize, pitch: usize, f: impl Fn(usize, usize) -> [u8; 3]) -> Vec<u8> {
		let mut v = vec![0xEE; pitch * h];
		for y in 0..h {
			for x in 0..w {
				let [r, g, b] = f(x, y);
				v[y * pitch + x * 4..][..4].copy_from_slice(&[b, g, r, 255]);
			}
		}
		v
	}

	#[test]
	fn cpu_nv12_bars_are_bt709_limited() {
		let bars: [([u8; 3], [u8; 3]); 5] = [
			([255, 0, 0], [63, 102, 240]),
			([0, 255, 0], [173, 42, 26]),
			([0, 0, 255], [32, 240, 118]),
			([255, 255, 255], [235, 128, 128]),
			([0, 0, 0], [16, 128, 128]),
		];
		let (w, h, pitch) = (80, 16, 80 * 4 + 32);
		let data = picture(w, h, pitch, |x, _| bars[x / 16].0);
		// Unscaled, and scaled down to half the size.
		for (dw, dh) in [(80, 16), (40, 8)] {
			let mut out = Vec::new();
			bgra_to_nv12(Bgra { data: &data, pitch, width: w, height: h }, 0, &mut out, dw, dh);
			assert_eq!(out.len(), dw * dh * 3 / 2);
			for (i, (_, want)) in bars.iter().enumerate() {
				let x = i * dw / 5 + dw / 10;
				let y = dh / 2;
				let uv = dw * dh + (y / 2) * dw + (x & !1);
				let got = [out[y * dw + x], out[uv], out[uv + 1]];
				assert!(got.iter().zip(want).all(|(a, b)| a.abs_diff(*b) <= 1), "bar {i}: {got:?} vs {want:?}");
			}
		}
	}

	#[test]
	fn cpu_nv12_rotates_clockwise() {
		// White top-left quarter, black elsewhere, on a 32x16 picture.
		let (w, h) = (32, 16);
		let data = picture(w, h, w * 4, |x, y| if x < 16 && y < 8 { [255; 3] } else { [0; 3] });
		// Rotation → the corner the white quarter lands in (right, bottom).
		for (rot, right, bottom) in [(0, false, false), (90, true, false), (180, true, true), (270, false, true)] {
			let (dw, dh) = if rot % 180 == 90 { (h, w) } else { (w, h) };
			let mut out = Vec::new();
			bgra_to_nv12(Bgra { data: &data, pitch: w * 4, width: w, height: h }, rot, &mut out, dw, dh);
			for (r, b) in [(false, false), (true, false), (false, true), (true, true)] {
				let x = if r { dw - 2 } else { 1 };
				let y = if b { dh - 2 } else { 1 };
				let want = if (r, b) == (right, bottom) { 235 } else { 16 };
				assert_eq!(out[y * dw + x], want, "rotation {rot}, corner right={r} bottom={b}");
			}
		}
	}
}
