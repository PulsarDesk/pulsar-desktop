//! The few libav frame types the Linux presenter (`video.rs`) and the DRM-lease scan-out
//! (`kms_lease.rs`) read, for the GStreamer build (no `libav` feature: nothing links FFmpeg).
//!
//! The presenter was written against `AVFrame`: a DRM_PRIME frame carries an
//! `AVDRMFrameDescriptor` in `data[0]` (imported as EGLImages, or put on a KMS plane), a
//! software frame its planes in `data` / `linesize`. The GStreamer decoder (`video_gst.rs`)
//! fills the SAME shapes from a decoded `GstBuffer`, so the presenter, the KMS lease and the
//! HDR / colour handling run unchanged on both backends: `use crate::avshim as ff` stands in
//! for `use ffmpeg_sys_next as ff` there. Field names, enum names and values follow FFmpeg's
//! (the colour fields are H.273 numbers, as `colour.rs` expects).
//!
//! A frame owns what its pointers point into (the GStreamer buffer / mapping / descriptor)
//! through `keep`, shared by its clones (`av_frame_clone` = the KMS lease's extra reference
//! while a frame is scanned out). Only the functions those two modules call exist here.

#![allow(non_camel_case_types, dead_code, clippy::upper_case_acronyms)]

use std::any::Any;
use std::ffi::c_void;
use std::os::raw::c_int;
use std::ptr;
use std::sync::Arc;

#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AVPixelFormat {
	AV_PIX_FMT_NONE = -1,
	AV_PIX_FMT_YUV420P = 0,
	AV_PIX_FMT_YUV422P = 4,
	AV_PIX_FMT_YUV444P = 5,
	AV_PIX_FMT_YUVJ420P = 12,
	AV_PIX_FMT_YUVJ422P = 13,
	AV_PIX_FMT_YUVJ444P = 14,
	AV_PIX_FMT_NV12 = 23,
	AV_PIX_FMT_YUV420P10LE = 62,
	AV_PIX_FMT_CUDA = 117,
	AV_PIX_FMT_P010LE = 159,
	AV_PIX_FMT_DRM_PRIME = 179,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AVColorSpace {
	AVCOL_SPC_RGB = 0,
	AVCOL_SPC_BT709 = 1,
	AVCOL_SPC_UNSPECIFIED = 2,
	AVCOL_SPC_FCC = 4,
	AVCOL_SPC_BT470BG = 5,
	AVCOL_SPC_SMPTE170M = 6,
	AVCOL_SPC_SMPTE240M = 7,
	AVCOL_SPC_BT2020_NCL = 9,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AVColorRange {
	AVCOL_RANGE_UNSPECIFIED = 0,
	AVCOL_RANGE_MPEG = 1,
	AVCOL_RANGE_JPEG = 2,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AVColorTransferCharacteristic {
	AVCOL_TRC_BT709 = 1,
	AVCOL_TRC_UNSPECIFIED = 2,
	AVCOL_TRC_SMPTE2084 = 16,
	AVCOL_TRC_ARIB_STD_B67 = 18,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AVColorPrimaries {
	AVCOL_PRI_BT709 = 1,
	AVCOL_PRI_UNSPECIFIED = 2,
	AVCOL_PRI_BT2020 = 9,
}

/// A decoded picture. `data` / `linesize` point into what `keep` holds.
pub struct AVFrame {
	pub data: [*mut u8; 8],
	pub linesize: [c_int; 8],
	pub width: c_int,
	pub height: c_int,
	/// An [`AVPixelFormat`] as `c_int` (FFmpeg's type for this field).
	pub format: c_int,
	pub colorspace: AVColorSpace,
	pub color_range: AVColorRange,
	pub color_trc: AVColorTransferCharacteristic,
	pub color_primaries: AVColorPrimaries,
	/// The decoder generation (`video.rs` `ZC_FAILED_GEN`), as with libav.
	pub opaque: *mut c_void,
	/// Never set here (no CUDA frames in the GStreamer build); read by the CUDA interop.
	pub hw_frames_ctx: *mut AVBufferRef,
	pub keep: Option<Arc<dyn Any + Send + Sync>>,
}

impl Default for AVFrame {
	fn default() -> Self {
		AVFrame {
			data: [ptr::null_mut(); 8],
			linesize: [0; 8],
			width: 0,
			height: 0,
			format: AVPixelFormat::AV_PIX_FMT_NONE as c_int,
			colorspace: AVColorSpace::AVCOL_SPC_UNSPECIFIED,
			color_range: AVColorRange::AVCOL_RANGE_UNSPECIFIED,
			color_trc: AVColorTransferCharacteristic::AVCOL_TRC_UNSPECIFIED,
			color_primaries: AVColorPrimaries::AVCOL_PRI_UNSPECIFIED,
			opaque: ptr::null_mut(),
			hw_frames_ctx: ptr::null_mut(),
			keep: None,
		}
	}
}

// FFmpeg's hwcontext_drm.h layout (`AV_DRM_MAX_PLANES` = 4).
#[derive(Clone, Copy, Debug, Default)]
pub struct AVDRMObjectDescriptor {
	pub fd: c_int,
	pub size: usize,
	pub format_modifier: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AVDRMPlaneDescriptor {
	pub object_index: c_int,
	pub offset: isize,
	pub pitch: isize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AVDRMLayerDescriptor {
	pub format: u32,
	pub nb_planes: c_int,
	pub planes: [AVDRMPlaneDescriptor; 4],
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AVDRMFrameDescriptor {
	pub nb_objects: c_int,
	pub objects: [AVDRMObjectDescriptor; 4],
	pub nb_layers: c_int,
	pub layers: [AVDRMLayerDescriptor; 4],
}

// The CUDA interop's frame-context walk (`video.rs` `cuda_frame_ctx`) compiles against these;
// `hw_frames_ctx` is always null in this build, so they are never reached.
pub struct AVBufferRef {
	pub data: *mut u8,
}

pub struct AVHWDeviceContext {
	pub hwctx: *mut c_void,
}

pub struct AVHWFramesContext {
	pub device_ctx: *mut AVHWDeviceContext,
	pub device_ref: *mut AVBufferRef,
	pub sw_format: AVPixelFormat,
}

/// A new frame on the heap (what every `*mut AVFrame` here points to).
pub fn frame_into_raw(f: AVFrame) -> *mut AVFrame {
	Box::into_raw(Box::new(f))
}

/// Free `*f` (and what it alone keeps alive) and null the pointer; a null `*f` is a no-op.
///
/// # Safety
/// `*f` is null or came from [`frame_into_raw`] / [`av_frame_clone`] and is not used after.
pub unsafe fn av_frame_free(f: *mut *mut AVFrame) {
	if f.is_null() || (*f).is_null() {
		return;
	}
	drop(Box::from_raw(*f));
	*f = ptr::null_mut();
}

/// Another reference to the same picture (shares `keep`). Null for a null `f`.
///
/// # Safety
/// `f` is null or a live frame of this module.
pub unsafe fn av_frame_clone(f: *const AVFrame) -> *mut AVFrame {
	if f.is_null() {
		return ptr::null_mut();
	}
	let s = &*f;
	frame_into_raw(AVFrame {
		data: s.data,
		linesize: s.linesize,
		width: s.width,
		height: s.height,
		format: s.format,
		colorspace: s.colorspace,
		color_range: s.color_range,
		color_trc: s.color_trc,
		color_primaries: s.color_primaries,
		opaque: s.opaque,
		hw_frames_ctx: ptr::null_mut(),
		keep: s.keep.clone(),
	})
}

/// No buffer references exist in this build (see [`AVBufferRef`]).
pub unsafe fn av_buffer_ref(_b: *mut AVBufferRef) -> *mut AVBufferRef {
	ptr::null_mut()
}

pub unsafe fn av_buffer_unref(b: *mut *mut AVBufferRef) {
	if !b.is_null() {
		*b = ptr::null_mut();
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn clones_share_keep_and_free_nulls() {
		let keep: Arc<dyn Any + Send + Sync> = Arc::new(vec![1u8, 2, 3]);
		let mut a = frame_into_raw(AVFrame { width: 4, keep: Some(keep.clone()), ..Default::default() });
		unsafe {
			let mut b = av_frame_clone(a);
			assert_eq!((*b).width, 4);
			assert_eq!(Arc::strong_count(&keep), 3);
			av_frame_free(&mut a);
			assert!(a.is_null());
			assert_eq!(Arc::strong_count(&keep), 2);
			av_frame_free(&mut b);
			av_frame_free(&mut b); // null: no-op
		}
		assert_eq!(Arc::strong_count(&keep), 1);
	}
}
