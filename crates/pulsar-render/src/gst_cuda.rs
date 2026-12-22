//! NVDEC pictures in GPU memory (`video/x-raw(memory:CUDAMemory)`, the `nvcodec` elements) as
//! presenter frames: the CUDA device pointers and the CUDA context they live in, which is what the
//! CUDA-GL interop of `video.rs` (`cuda_copy`) needs to copy a picture into GL textures without
//! the CPU.
//!
//! The Rust GStreamer bindings do not cover `GstCudaMemory`, and nothing here may link NVIDIA or
//! `libgstcuda` libraries (machines without them must start). So this file uses only
//!
//! - the generic memory API with the `GST_MAP_CUDA` flag (`GST_MAP_FLAG_LAST << 1`, the same in
//!   1.20 to 1.28), which returns the device pointer;
//! - the first field after `GstMemory` in `GstCudaMemory`, the `GstCudaContext` (public since 1.22,
//!   in the same place in 1.20);
//! - `gst_cuda_context_get_handle` (≥ 1.22) and `gst_cuda_memory_sync` (≥ 1.24), looked up in the
//!   `libgstcuda-1.0` that the plugin has already loaded.
//!
//! GStreamer 1.20 (Ubuntu 22.04, our AppImage) has no such library and its video meta describes the
//! system-memory copy, not the device memory. Its struct is spelled out below ([`CudaMemory120`]),
//! read for that version only and checked against the mapped pointer before use.
//!
//! Sources: gst-plugins-bad `sys/nvcodec/gstcudamemory.{c,h}` + `gstcudabufferpool.c` (1.20 branch),
//! `gst-libs/gst/cuda/gstcudamemory.{cpp,h}` + `gstcudabufferpool.cpp` (1.22, 1.24, 1.26, main).
//!
//! Not run on an NVIDIA GPU yet.

use crate::avshim as ff;
use gstreamer as gst;
use gstreamer::glib::translate::from_glib_none;
use gstreamer_video as gst_video;
use std::ffi::c_void;
use std::os::raw::c_int;
use std::sync::{Arc, OnceLock};

/// Caps feature of NVDEC's GPU output.
pub const FEATURE: &str = "memory:CUDAMemory";

/// `GST_MAP_CUDA`: give the device pointer, not a system-memory copy.
const GST_MAP_CUDA: u32 = gst::ffi::GST_MAP_FLAG_LAST << 1;
/// `CU_POINTER_ATTRIBUTE_CONTEXT` (cuda.h): the CUcontext a device pointer was allocated in.
const CU_POINTER_ATTRIBUTE_CONTEXT: c_int = 1;

/// The start of `GstCudaMemory`, the same in every version.
#[repr(C)]
struct CudaMemoryHead {
	mem: gst::ffi::GstMemory,
	context: *mut gst::ffi::GstObject,
}

/// `GstCudaMemory` of GStreamer 1.20 up to the fields read here.
#[repr(C)]
struct CudaMemory120 {
	head: CudaMemoryHead,
	data: usize,
	alloc_parent: gst::ffi::GstAllocationParams,
	alloc_info: gst_video::ffi::GstVideoInfo,
	offset: [usize; 4],
	stride: c_int,
}

struct Symbols {
	/// `gpointer gst_cuda_context_get_handle (GstCudaContext *)`
	handle: Option<unsafe extern "C" fn(*mut gst::ffi::GstObject) -> *mut c_void>,
	/// `void gst_cuda_memory_sync (GstCudaMemory *)`
	sync: Option<unsafe extern "C" fn(*mut gst::ffi::GstMemory)>,
	/// `CUresult cuPointerGetAttribute (void *, CUpointer_attribute, CUdeviceptr)`
	pointer_attribute: Option<unsafe extern "C" fn(*mut c_void, c_int, u64) -> c_int>,
	/// The nvcodec plugin is a 1.20 one.
	v120: bool,
}

/// Looked up at the first picture, when the plugin has its libraries loaded.
fn symbols() -> &'static Symbols {
	static S: OnceLock<Symbols> = OnceLock::new();
	S.get_or_init(|| unsafe {
		let open = |name: &[u8], flags: c_int| libc::dlopen(name.as_ptr().cast(), libc::RTLD_LAZY | flags);
		let sym = |lib: *mut c_void, name: &[u8]| {
			if lib.is_null() {
				std::ptr::null_mut()
			} else {
				libc::dlsym(lib, name.as_ptr().cast())
			}
		};
		// NOLOAD: only the copy the plugin uses knows its types.
		let gstcuda = open(b"libgstcuda-1.0.so.0\0", libc::RTLD_NOLOAD);
		let cuda = open(b"libcuda.so.1\0", 0);
		Symbols {
			handle: std::mem::transmute::<*mut c_void, Option<_>>(sym(gstcuda, b"gst_cuda_context_get_handle\0")),
			sync: std::mem::transmute::<*mut c_void, Option<_>>(sym(gstcuda, b"gst_cuda_memory_sync\0")),
			pointer_attribute: std::mem::transmute::<*mut c_void, Option<_>>(sym(cuda, b"cuPointerGetAttribute\0")),
			v120: gst::Registry::get().find_plugin("nvcodec").is_some_and(|p| p.version().starts_with("1.20.")),
		}
	})
}

/// Keeps the decoder's CUDA context alive for as long as GL textures are registered in it.
struct ContextRef(#[allow(dead_code)] gst::Object);

/// Where the two planes start in the device memory, and their pitch.
type Layout = ([usize; 2], [i32; 2]);

/// The pitch must hold a row and the planes must not overlap: a guard against a struct that is not
/// what this file thinks it is, because a wrong copy would read foreign GPU memory.
fn layout_ok(l: &Layout, row_bytes: usize, height: usize) -> bool {
	let ([y, uv], [sy, suv]) = *l;
	let (Ok(sy), Ok(suv)) = (usize::try_from(sy), usize::try_from(suv)) else { return false };
	sy >= row_bytes && suv >= row_bytes && sy < 1 << 20 && suv < 1 << 20 && y == 0 && uv >= sy * height && uv <= sy * (height + 512)
}

/// The two planes of a CUDA NV12 / P010 buffer (device pointers + pitches) and where they live.
pub fn picture(
	buffer: &gst::BufferRef,
	sw_format: ff::AVPixelFormat,
	width: usize,
	height: usize,
) -> Result<([*mut u8; 2], [c_int; 2], ff::CudaPicture), String> {
	if buffer.n_memory() != 1 {
		return Err(format!("CUDA picture in {} memories", buffer.n_memory()));
	}
	let mem = buffer.peek_memory(0);
	if !mem.is_type("gst.cuda.memory") {
		return Err("CUDA caps on a buffer without CUDA memory".into());
	}
	let s = symbols();
	let raw = mem.as_mut_ptr();
	let row = width * if sw_format == ff::AVPixelFormat::AV_PIX_FMT_P010LE { 2 } else { 1 };
	// SAFETY: a `gst.cuda.memory` is a GstCudaMemory, whose first fields are `CudaMemoryHead` in
	// every version; the longer 1.20 layout is read only for the 1.20 plugin. The device pointer
	// stays valid while the memory lives (the frame holds the buffer), mapped or not.
	unsafe {
		// ≥ 1.24 hands pictures over while the GPU still writes them.
		if let Some(sync) = s.sync {
			sync(raw);
		}
		let mut info = std::mem::MaybeUninit::<gst::ffi::GstMapInfo>::zeroed();
		if gst::ffi::gst_memory_map(raw, info.as_mut_ptr(), gst::ffi::GST_MAP_READ | GST_MAP_CUDA) == gst::glib::ffi::GFALSE {
			return Err("CUDA memory does not map".into());
		}
		let base = info.assume_init_ref().data as usize;
		gst::ffi::gst_memory_unmap(raw, info.as_mut_ptr());
		let layout: Layout = if s.v120 {
			let m = raw as *const CudaMemory120;
			if (*m).data != base {
				return Err("unknown GstCudaMemory layout".into());
			}
			([(*m).offset[0], (*m).offset[1]], [(*m).stride; 2])
		} else {
			let v = buffer.meta::<gst_video::VideoMeta>().ok_or("CUDA picture without video meta")?;
			if v.n_planes() < 2 {
				return Err("CUDA picture with fewer than 2 planes".into());
			}
			([v.offset()[0], v.offset()[1]], [v.stride()[0], v.stride()[1]])
		};
		if base == 0 || !layout_ok(&layout, row, height) {
			return Err(format!("CUDA picture with an unexpected layout {layout:?}"));
		}
		let context = (*(raw as *const CudaMemoryHead)).context;
		if context.is_null() {
			return Err("CUDA memory without a context".into());
		}
		let ctx = match (s.handle, s.pointer_attribute) {
			(Some(handle), _) => handle(context),
			(None, Some(attribute)) => {
				let mut c: *mut c_void = std::ptr::null_mut();
				let r = attribute((&mut c as *mut *mut c_void).cast(), CU_POINTER_ATTRIBUTE_CONTEXT, base as u64);
				if r != 0 {
					return Err(format!("cuPointerGetAttribute failed ({r})"));
				}
				c
			}
			(None, None) => std::ptr::null_mut(),
		};
		if ctx.is_null() {
			return Err("the picture's CUDA context is unknown".into());
		}
		let owner: gst::Object = from_glib_none(context);
		let (offset, stride) = layout;
		Ok((
			offset.map(|o| (base + o) as *mut u8),
			stride,
			ff::CudaPicture { ctx, sw_format, owner: Arc::new(ContextRef(owner)) },
		))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Field offsets on 64-bit, as a C compiler gives them for the 1.20 header.
	#[test]
	#[cfg(target_pointer_width = "64")]
	fn struct_offsets() {
		use std::mem::{offset_of, size_of};
		assert_eq!(offset_of!(CudaMemoryHead, context), size_of::<gst::ffi::GstMemory>());
		assert_eq!(offset_of!(CudaMemory120, data), 120);
		assert_eq!(offset_of!(CudaMemory120, offset), OFFSET_120);
		assert_eq!(offset_of!(CudaMemory120, stride), OFFSET_120 + 32);
	}
	/// `offsetof (GstCudaMemory, offset)`, printed by a C program over the 1.20 struct.
	const OFFSET_120: usize = 344;

	#[test]
	fn only_a_plausible_layout_is_copied() {
		let ok = |l: Layout| layout_ok(&l, 1920, 1080);
		assert!(ok(([0, 2048 * 1080], [2048; 2])));
		assert!(ok(([0, 2048 * 1088], [2048; 2])), "NVDEC surface with an aligned height");
		assert!(!ok(([0, 1024 * 1080], [1024; 2])), "pitch below a row");
		assert!(!ok(([0, 2048 * 540], [2048; 2])), "planes overlap");
		assert!(!ok(([0, usize::MAX / 2], [2048; 2])));
		assert!(!ok(([0, 2048 * 1080], [-2048; 2])));
		assert!(!layout_ok(&([0, 2048 * 1080], [2048; 2]), 3840, 1080), "P010 needs twice the bytes");
	}

	#[test]
	fn system_memory_is_refused() {
		gst::init().unwrap();
		let b = gst::Buffer::with_size(64 * 64 * 3 / 2).unwrap();
		assert!(picture(&b, ff::AVPixelFormat::AV_PIX_FMT_NV12, 64, 64).is_err());
	}
}
