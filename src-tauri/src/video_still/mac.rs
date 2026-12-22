//! macOS: decode the units with VideoToolbox (H.264 / HEVC in hardware or Apple's software
//! decoder; AV1 only where the hardware has it, M3 and later) into NV12 / P010-style
//! `CVPixelBuffer`s and convert the last one.
//!
//! Raw C FFI against CoreFoundation / CoreMedia / CoreVideo / VideoToolbox, the same calls
//! `crates/pulsar-render/src/mac/decode.rs` drives for live video.

use std::ffi::c_void;
use std::sync::Mutex;

use super::{Matrix, Picture, Transfer, Yuv};
use crate::replay::{Stored, VCodec};

type OSStatus = i32;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CMFormatDescriptionRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type VTDecompressionSessionRef = *mut c_void;
type CVPixelBufferRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
	value: i64,
	timescale: i32,
	flags: u32,
	epoch: i64,
}

#[repr(C)]
struct CMSampleTimingInfo {
	duration: CMTime,
	pts: CMTime,
	dts: CMTime,
}

type OutputCallback =
	unsafe extern "C" fn(refcon: *mut c_void, frame: *mut c_void, status: OSStatus, flags: u32, image: CVPixelBufferRef, pts: CMTime, dur: CMTime);

#[repr(C)]
struct OutputCallbackRecord {
	callback: OutputCallback,
	refcon: *mut c_void,
}

#[repr(C)]
struct CFDictionaryKeyCallBacks {
	_private: [u8; 0],
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
	static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
	static kCFTypeDictionaryValueCallBacks: CFDictionaryKeyCallBacks;
	fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
	fn CFRelease(cf: CFTypeRef);
	fn CFEqual(a: CFTypeRef, b: CFTypeRef) -> u8;
	fn CFDataCreate(alloc: CFAllocatorRef, bytes: *const u8, len: isize) -> CFTypeRef;
	fn CFStringCreateWithBytes(alloc: CFAllocatorRef, bytes: *const u8, len: isize, encoding: u32, external: u8) -> CFStringRef;
	fn CFNumberCreate(alloc: CFAllocatorRef, kind: isize, value: *const c_void) -> CFTypeRef;
	fn CFDictionaryCreate(
		alloc: CFAllocatorRef,
		keys: *const *const c_void,
		values: *const *const c_void,
		n: isize,
		kcb: *const CFDictionaryKeyCallBacks,
		vcb: *const CFDictionaryKeyCallBacks,
	) -> CFDictionaryRef;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
	static kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms: CFStringRef;
	fn CMVideoFormatDescriptionCreate(
		alloc: CFAllocatorRef,
		codec: u32,
		width: i32,
		height: i32,
		extensions: CFDictionaryRef,
		out: *mut CMFormatDescriptionRef,
	) -> OSStatus;
	fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
		alloc: CFAllocatorRef,
		count: usize,
		ptrs: *const *const u8,
		sizes: *const usize,
		nal_len: i32,
		out: *mut CMFormatDescriptionRef,
	) -> OSStatus;
	fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
		alloc: CFAllocatorRef,
		count: usize,
		ptrs: *const *const u8,
		sizes: *const usize,
		nal_len: i32,
		extensions: CFDictionaryRef,
		out: *mut CMFormatDescriptionRef,
	) -> OSStatus;
	fn CMBlockBufferCreateWithMemoryBlock(
		alloc: CFAllocatorRef,
		block: *mut c_void,
		block_len: usize,
		block_alloc: CFAllocatorRef,
		source: *const c_void,
		offset: usize,
		data_len: usize,
		flags: u32,
		out: *mut CMBlockBufferRef,
	) -> OSStatus;
	fn CMBlockBufferReplaceDataBytes(src: *const c_void, dest: CMBlockBufferRef, offset: usize, len: usize) -> OSStatus;
	fn CMSampleBufferCreateReady(
		alloc: CFAllocatorRef,
		data: CMBlockBufferRef,
		fmt: CMFormatDescriptionRef,
		num_samples: isize,
		num_timing: isize,
		timing: *const CMSampleTimingInfo,
		num_sizes: isize,
		sizes: *const usize,
		out: *mut CMSampleBufferRef,
	) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
	fn VTDecompressionSessionCreate(
		alloc: CFAllocatorRef,
		fmt: CMFormatDescriptionRef,
		decoder_spec: CFDictionaryRef,
		image_attrs: CFDictionaryRef,
		cb: *const OutputCallbackRecord,
		out: *mut VTDecompressionSessionRef,
	) -> OSStatus;
	fn VTDecompressionSessionDecodeFrame(
		s: VTDecompressionSessionRef,
		sample: CMSampleBufferRef,
		flags: u32,
		refcon: *mut c_void,
		info_out: *mut u32,
	) -> OSStatus;
	fn VTDecompressionSessionWaitForAsynchronousFrames(s: VTDecompressionSessionRef) -> OSStatus;
	fn VTDecompressionSessionInvalidate(s: VTDecompressionSessionRef);
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
	static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
	static kCVImageBufferTransferFunctionKey: CFStringRef;
	static kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ: CFStringRef;
	static kCVImageBufferTransferFunction_ITU_R_2100_HLG: CFStringRef;
	static kCVImageBufferYCbCrMatrixKey: CFStringRef;
	static kCVImageBufferYCbCrMatrix_ITU_R_601_4: CFStringRef;
	static kCVImageBufferYCbCrMatrix_ITU_R_2020: CFStringRef;
	fn CVPixelBufferLockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> i32;
	fn CVPixelBufferUnlockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> i32;
	fn CVPixelBufferGetBaseAddressOfPlane(pb: CVPixelBufferRef, plane: usize) -> *mut c_void;
	fn CVPixelBufferGetBytesPerRowOfPlane(pb: CVPixelBufferRef, plane: usize) -> usize;
	fn CVPixelBufferGetHeightOfPlane(pb: CVPixelBufferRef, plane: usize) -> usize;
	fn CVPixelBufferGetWidth(pb: CVPixelBufferRef) -> usize;
	fn CVPixelBufferGetHeight(pb: CVPixelBufferRef) -> usize;
	fn CVPixelBufferGetPixelFormatType(pb: CVPixelBufferRef) -> u32;
	fn CVBufferGetAttachment(b: CVPixelBufferRef, key: CFStringRef, mode: *mut u32) -> CFTypeRef;
}

const fn fourcc(s: &[u8; 4]) -> u32 {
	(s[0] as u32) << 24 | (s[1] as u32) << 16 | (s[2] as u32) << 8 | s[3] as u32
}
const NV12_VIDEO: u32 = fourcc(b"420v");
const NV12_FULL: u32 = fourcc(b"420f");
const P010_VIDEO: u32 = fourcc(b"x420");
const P010_FULL: u32 = fourcc(b"xf20");
const AV01: u32 = fourcc(b"av01");
const K_CF_NUMBER_SINT32: isize = 3;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const LOCK_READ_ONLY: u64 = 1;

/// A +1 CoreFoundation reference, released on drop.
struct Cf(CFTypeRef);

impl Drop for Cf {
	fn drop(&mut self) {
		if !self.0.is_null() {
			// SAFETY: we own one reference.
			unsafe { CFRelease(self.0) }
		}
	}
}

/// The newest picture the output callback delivered (+1 retained).
struct Out(Mutex<Option<Cf>>);

unsafe extern "C" fn on_output(
	refcon: *mut c_void,
	_frame: *mut c_void,
	status: OSStatus,
	_flags: u32,
	image: CVPixelBufferRef,
	_pts: CMTime,
	_dur: CMTime,
) {
	if status != 0 || image.is_null() || refcon.is_null() {
		return;
	}
	// SAFETY: refcon is the `Out` that outlives the session; the image is +0, retained here.
	unsafe {
		let out = &*(refcon as *const Out);
		let pb = Cf(CFRetain(image as CFTypeRef));
		*out.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(pb);
	}
}

/// A one-entry CoreFoundation dictionary.
///
/// # Safety
/// `key` and `value` are live CoreFoundation objects (retained by the dictionary).
unsafe fn dict1(key: CFTypeRef, value: CFTypeRef) -> Cf {
	Cf(CFDictionaryCreate(std::ptr::null(), &key, &value, 1, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks))
}

/// `VTRegisterSupplementalVideoDecoderIfAvailable` (macOS 11+) makes the AV1 decoder visible to
/// VideoToolbox. Looked up at run time, so the app still starts on an older macOS.
fn register_av1() {
	static ONCE: std::sync::Once = std::sync::Once::new();
	ONCE.call_once(|| {
		// SAFETY: a NUL-terminated name; the symbol, when present, has this signature.
		unsafe {
			let f = libc::dlsym(libc::RTLD_DEFAULT, c"VTRegisterSupplementalVideoDecoderIfAvailable".as_ptr());
			if !f.is_null() {
				let f: unsafe extern "C" fn(u32) = std::mem::transmute(f);
				f(AV01);
			}
		}
	});
}

pub fn last_picture(codec: VCodec, aus: &[Stored]) -> Result<Picture, String> {
	let info = crate::mp4mux::stream_info(codec, aus).ok_or("no parameter sets in the stream")?;
	let sets = match codec {
		VCodec::Av1 => Vec::new(), // in `info.config`
		_ => crate::mp4mux::parameter_sets(codec, aus).ok_or("no parameter sets in the stream")?,
	};
	let ptrs: Vec<*const u8> = sets.iter().map(|s| s.as_ptr()).collect();
	let sizes: Vec<usize> = sets.iter().map(|s| s.len()).collect();
	// SAFETY: CoreMedia / VideoToolbox C calls; every +1 object is wrapped in `Cf` (released on
	// drop, after the session is invalidated); pixel planes are read only while locked.
	unsafe {
		let mut fmt: CMFormatDescriptionRef = std::ptr::null_mut();
		let st = match codec {
			VCodec::H264 => CMVideoFormatDescriptionCreateFromH264ParameterSets(
				std::ptr::null(),
				ptrs.len(),
				ptrs.as_ptr(),
				sizes.as_ptr(),
				4,
				&mut fmt,
			),
			VCodec::Av1 => {
				register_av1();
				let config = Cf(CFDataCreate(std::ptr::null(), info.config().as_ptr(), info.config().len() as isize));
				let name = Cf(CFStringCreateWithBytes(std::ptr::null(), b"av1C".as_ptr(), 4, K_CF_STRING_ENCODING_UTF8, 0));
				if config.0.is_null() || name.0.is_null() {
					return Err("out of memory".into());
				}
				let atoms = dict1(name.0, config.0);
				let ext = dict1(kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms, atoms.0);
				CMVideoFormatDescriptionCreate(std::ptr::null(), AV01, info.width as i32, info.height as i32, ext.0, &mut fmt)
			}
			VCodec::Hevc => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
				std::ptr::null(),
				ptrs.len(),
				ptrs.as_ptr(),
				sizes.as_ptr(),
				4,
				std::ptr::null(),
				&mut fmt,
			),
		};
		if st != 0 || fmt.is_null() {
			return Err(format!("VideoToolbox format description failed ({st})"));
		}
		let fmt = Cf(fmt as CFTypeRef);

		let pix: i32 = if info.bit_depth > 8 { P010_VIDEO as i32 } else { NV12_VIDEO as i32 };
		let num = Cf(CFNumberCreate(std::ptr::null(), K_CF_NUMBER_SINT32, &pix as *const i32 as *const c_void));
		let keys = [kCVPixelBufferPixelFormatTypeKey as *const c_void];
		let vals = [num.0];
		let attrs = Cf(CFDictionaryCreate(
			std::ptr::null(),
			keys.as_ptr(),
			vals.as_ptr(),
			1,
			&kCFTypeDictionaryKeyCallBacks,
			&kCFTypeDictionaryValueCallBacks,
		));

		let out = Box::new(Out(Mutex::new(None)));
		let rec = OutputCallbackRecord { callback: on_output, refcon: &*out as *const Out as *mut c_void };
		let mut session: VTDecompressionSessionRef = std::ptr::null_mut();
		let st = VTDecompressionSessionCreate(std::ptr::null(), fmt.0 as CMFormatDescriptionRef, std::ptr::null(), attrs.0, &rec, &mut session);
		if st != 0 || session.is_null() {
			return Err(match codec {
				VCodec::Av1 => format!("this Mac has no AV1 decoder ({st})"),
				_ => format!("VideoToolbox cannot decode this stream ({st})"),
			});
		}
		let session_cf = Cf(session as CFTypeRef);

		for a in aus {
			let data = crate::mp4mux::sample_bytes(codec, &a.data);
			if data.is_empty() {
				continue;
			}
			let mut block: CMBlockBufferRef = std::ptr::null_mut();
			if CMBlockBufferCreateWithMemoryBlock(
				std::ptr::null(),
				std::ptr::null_mut(),
				data.len(),
				std::ptr::null(),
				std::ptr::null(),
				0,
				data.len(),
				0,
				&mut block,
			) != 0 || block.is_null()
			{
				continue;
			}
			let block = Cf(block as CFTypeRef);
			if CMBlockBufferReplaceDataBytes(data.as_ptr() as *const c_void, block.0 as CMBlockBufferRef, 0, data.len()) != 0 {
				continue;
			}
			let t = CMTime { value: a.pts as i64, timescale: 90_000, flags: 1, epoch: 0 };
			let invalid = CMTime { value: 0, timescale: 0, flags: 0, epoch: 0 };
			let timing = CMSampleTimingInfo { duration: invalid, pts: t, dts: t };
			let size = data.len();
			let mut sample: CMSampleBufferRef = std::ptr::null_mut();
			if CMSampleBufferCreateReady(
				std::ptr::null(),
				block.0 as CMBlockBufferRef,
				fmt.0 as CMFormatDescriptionRef,
				1,
				1,
				&timing,
				1,
				&size,
				&mut sample,
			) != 0 || sample.is_null()
			{
				continue;
			}
			let sample = Cf(sample as CFTypeRef);
			let mut info_flags = 0u32;
			let _ = VTDecompressionSessionDecodeFrame(session, sample.0 as CMSampleBufferRef, 0, std::ptr::null_mut(), &mut info_flags);
			let _ = VTDecompressionSessionWaitForAsynchronousFrames(session);
		}
		let _ = VTDecompressionSessionWaitForAsynchronousFrames(session);
		VTDecompressionSessionInvalidate(session);
		drop(session_cf);
		let pb = out.0.lock().unwrap_or_else(|e| e.into_inner()).take().ok_or("VideoToolbox returned no picture")?;
		let pbr = pb.0 as CVPixelBufferRef;

		let fmt_type = CVPixelBufferGetPixelFormatType(pbr);
		let p010 = match fmt_type {
			NV12_VIDEO | NV12_FULL => false,
			P010_VIDEO | P010_FULL => true,
			other => return Err(format!("unexpected pixel format {other:#x}")),
		};
		let full_range = fmt_type == NV12_FULL || fmt_type == P010_FULL;
		let attach = |k: CFStringRef| CVBufferGetAttachment(pbr, k, std::ptr::null_mut());
		let tf = attach(kCVImageBufferTransferFunctionKey);
		let transfer = if !tf.is_null() && CFEqual(tf, kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ) != 0 {
			Transfer::Pq
		} else if !tf.is_null() && CFEqual(tf, kCVImageBufferTransferFunction_ITU_R_2100_HLG) != 0 {
			Transfer::Hlg
		} else {
			Transfer::Sdr
		};
		let m = attach(kCVImageBufferYCbCrMatrixKey);
		let matrix = if !m.is_null() && CFEqual(m, kCVImageBufferYCbCrMatrix_ITU_R_601_4) != 0 {
			Matrix::Bt601
		} else if !m.is_null() && CFEqual(m, kCVImageBufferYCbCrMatrix_ITU_R_2020) != 0 {
			Matrix::Bt2020
		} else {
			Matrix::Bt709
		};

		// The stream's own description wins, as on Windows; the pixel format says the range.
		let (matrix, transfer) = super::signalled(&info).map_or((matrix, transfer), |(m, t, _)| (m, t));

		if CVPixelBufferLockBaseAddress(pbr, LOCK_READ_ONLY) != 0 {
			return Err("cannot lock the picture".into());
		}
		let r = (|| {
			let (y, uv) = (CVPixelBufferGetBaseAddressOfPlane(pbr, 0), CVPixelBufferGetBaseAddressOfPlane(pbr, 1));
			if y.is_null() || uv.is_null() {
				return Err("picture planes not addressable".to_string());
			}
			let (ys, uvs) = (CVPixelBufferGetBytesPerRowOfPlane(pbr, 0), CVPixelBufferGetBytesPerRowOfPlane(pbr, 1));
			let (yh, uvh) = (CVPixelBufferGetHeightOfPlane(pbr, 0), CVPixelBufferGetHeightOfPlane(pbr, 1));
			let w = (CVPixelBufferGetWidth(pbr) as u32).min(info.width);
			let h = (CVPixelBufferGetHeight(pbr) as u32).min(info.height);
			let f = Yuv {
				y: std::slice::from_raw_parts(y as *const u8, ys * yh),
				y_stride: ys,
				uv: std::slice::from_raw_parts(uv as *const u8, uvs * uvh),
				uv_stride: uvs,
				width: w,
				height: h,
				p010,
				matrix,
				full_range,
				transfer,
			};
			let (rgb, tone_mapped) = super::to_rgb(&f);
			Ok(Picture { width: w, height: h, rgb, tone_mapped })
		})();
		CVPixelBufferUnlockBaseAddress(pbr, LOCK_READ_ONLY);
		drop(pb);
		drop(out);
		r
	}
}
