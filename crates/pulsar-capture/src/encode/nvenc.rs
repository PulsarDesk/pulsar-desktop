#![allow(non_snake_case, non_camel_case_types, non_upper_case_globals)]
#![allow(clippy::missing_safety_doc)]

// ===========================================================================
// NVENC FFI — hand-rolled bindings for nvEncodeAPI v12.x (API 12.2).
//
// Everything here is taken from the public NVENC headers (`nvEncodeAPI.h`,
// ffnvcodec is BSD). The struct `version` words are computed with the same macros
// the header uses; a wrong word ⇒ NV_ENC_ERR_INVALID_VERSION. The reserved pads
// are kept GENEROUS (oversized reserved is harmless; undersized risks the driver
// writing past [out] fields). Bitfields are modeled as plain u32 `flags` words
// with named setter helpers so we never hand-build reserved bits.
// ===========================================================================

use std::ffi::c_void;
#[cfg(windows)]
pub use windows_core::GUID;
#[cfg(not(windows))]
pub use self::guid::GUID;

/// The C `GUID` (nvEncodeAPI.h takes it by value) off Windows: the same 16-byte layout and the
/// two constructors the bindings use from `windows_core::GUID`.
#[cfg(not(windows))]
mod guid {
	#[repr(C)]
	#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
	pub struct GUID {
		pub data1: u32,
		pub data2: u16,
		pub data3: u16,
		pub data4: [u8; 8],
	}
	impl GUID {
		pub const fn from_values(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Self {
			Self { data1, data2, data3, data4 }
		}
		pub const fn zeroed() -> Self {
			Self { data1: 0, data2: 0, data3: 0, data4: [0; 8] }
		}
	}
	const _: () = assert!(core::mem::size_of::<GUID>() == 16);
}

pub type NVENCSTATUS = u32;
pub const NV_ENC_SUCCESS: NVENCSTATUS = 0;

// --- API + struct version macros --------------------------------------------
// NVENCAPI_VERSION = (NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24)).
// SDK 12.2 ⇒ major 12, minor 2.
pub const NVENCAPI_MAJOR_VERSION: u32 = 12;
pub const NVENCAPI_MINOR_VERSION: u32 = 2;
pub const NVENCAPI_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);

// NVENCAPI_STRUCT_VERSION(ver) = NVENCAPI_VERSION | ((ver)<<16) | (0x7<<28)
pub const fn struct_version(ver: u32) -> u32 {
	NVENCAPI_VERSION | (ver << 16) | (0x7 << 28)
}
// The big [in/out] structs OR the high bit (the SDK's `| (1<<31)`).
pub const fn struct_version_ex(ver: u32) -> u32 {
	struct_version(ver) | (1u32 << 31)
}

pub const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = struct_version(2);
pub const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = struct_version(1);
pub const NV_ENC_INITIALIZE_PARAMS_VER: u32 = struct_version_ex(5);
pub const NV_ENC_CONFIG_VER: u32 = struct_version_ex(8);
pub const NV_ENC_PRESET_CONFIG_VER: u32 = struct_version_ex(5);
pub const NV_ENC_REGISTER_RESOURCE_VER: u32 = struct_version(4);
pub const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = struct_version(4);
pub const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = struct_version(1);
pub const NV_ENC_PIC_PARAMS_VER: u32 = struct_version_ex(7);
pub const NV_ENC_LOCK_BITSTREAM_VER: u32 = struct_version(2);
pub const NV_ENC_RECONFIGURE_PARAMS_VER: u32 = struct_version_ex(1);

/// `NV_ENC_RECONFIGURE_PARAMS` (nvEncodeAPI.h) — LIVE encoder reconfigure (Stage-3 adaptive
/// bitrate: change bitrate without a full session re-init). Embeds the FULL
/// `NV_ENC_INITIALIZE_PARAMS` by value, whose `encodeConfig` must point at a STABLE, updated
/// `NV_ENC_CONFIG` (we keep both Boxed on the `Encoder`). `flags` packs the C bitfield
/// `resetEncoder:1`(bit0) + `forceIDR:1`(bit1) + `reserved:30`.
#[repr(C)]
pub struct NV_ENC_RECONFIGURE_PARAMS {
	pub version: u32,
	pub reInitEncodeParams: NV_ENC_INITIALIZE_PARAMS,
	pub flags: u32,
}
impl NV_ENC_RECONFIGURE_PARAMS {
	pub fn set_reset_encoder(&mut self, v: bool) {
		if v {
			self.flags |= 1;
		} else {
			self.flags &= !1;
		}
	}
	pub fn set_force_idr(&mut self, v: bool) {
		if v {
			self.flags |= 1 << 1;
		} else {
			self.flags &= !(1 << 1);
		}
	}
}

pub type PFN_ReconfigureEncoder =
	unsafe extern "C" fn(*mut c_void, *mut NV_ENC_RECONFIGURE_PARAMS) -> NVENCSTATUS;

// --- enums (passed as u32) ---------------------------------------------------
// NVENC NV_ENC_DEVICE_TYPE: DIRECTX=0x0, CUDA=0x1, OPENGL=0x2. (Was wrongly 1 → that's CUDA,
// so OpenSessionEx got a D3D11 device tagged as a CUDA context → NV_ENC_ERR_UNSUPPORTED_DEVICE.)
pub const NV_ENC_DEVICE_TYPE_DIRECTX: u32 = 0;
pub const NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX: u32 = 0;
// Linux: the encode session runs on a CUDA context, the input is CUDA device memory.
pub const NV_ENC_DEVICE_TYPE_CUDA: u32 = 1;
pub const NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR: u32 = 1;
pub const NV_ENC_INPUT_IMAGE: u32 = 0; // NV_ENC_INPUT_RESOURCE_USAGE
pub const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x00000001;
/// 10-bit 4:2:0 semi-planar, MSB-aligned in 16 bits (= DXGI P010) — the HDR encode surface.
pub const NV_ENC_BUFFER_FORMAT_YUV420_10BIT: u32 = 0x00010000;
/// `NV_ENC_BIT_DEPTH_10` (SDK 12.1+ `inputBitDepth` / `outputBitDepth`).
pub const NV_ENC_BIT_DEPTH_10: u32 = 10;
/// `NV_ENC_CAPS_SUPPORT_10BIT_ENCODE` (nvEncodeAPI.h 12.2 enum ordinal).
pub const NV_ENC_CAPS_SUPPORT_10BIT_ENCODE: u32 = 39;
/// H.273 code points for HDR10 (VUI / AV1 colour config): BT.2020 primaries, SMPTE ST 2084
/// transfer, BT.2020 non-constant-luminance matrix.
pub const VUI_PRIMARIES_BT2020: u32 = 9;
pub const VUI_TRANSFER_SMPTE2084: u32 = 16;
pub const VUI_MATRIX_BT2020_NCL: u32 = 9;
/// 8-bit packed A8R8G8B8 (word order: B lowest = DXGI B8G8R8A8): NVENC converts the RGB to YUV
/// itself — the 4:4:4 input (`d3d::InputFormat::Argb`).
pub const NV_ENC_BUFFER_FORMAT_ARGB: u32 = 0x01000000;
/// H.273 code points for SDR (VUI / AV1 colour config): BT.709 primaries, transfer and matrix.
/// Pulsar's SDR rule: every encoder signals BT.709 limited range, every client decodes it so
/// (docs/agents/host-encode.md, "Colour space").
pub const VUI_PRIMARIES_BT709: u32 = 1;
pub const VUI_TRANSFER_BT709: u32 = 1;
pub const VUI_MATRIX_BT709: u32 = 1;
pub const NV_ENC_PIC_STRUCT_FRAME: u32 = 0x01;
pub const NV_ENC_PARAMS_RC_CBR: u32 = 0x2; // NV_ENC_PARAMS_RC_MODE
										   // NV_ENC_TUNING_INFO: 1=HIGH_QUALITY, 2=LOW_LATENCY, 3=ULTRA_LOW_LATENCY, 4=LOSSLESS
pub const NV_ENC_TUNING_INFO_LOW_LATENCY: u32 = 2;
pub const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;
pub const NV_ENC_H264_ENTROPY_CODING_MODE_CABAC: u32 = 1;
// NV_ENC_MULTI_PASS (NV_ENC_RC_PARAMS::multiPass).
pub const NV_ENC_MULTI_PASS_DISABLED: u32 = 0x0;
/// Two-pass rate control with a quarter-resolution first pass (Sunshine's default; see
/// `policy::use_two_pass` for when Pulsar uses it).
pub const NV_ENC_TWO_PASS_QUARTER_RESOLUTION: u32 = 0x1;
// NV_ENC_NUM_REF_FRAMES_1: predict from ONE reference (the deep DPB is only the RFI fallback).
pub const NV_ENC_NUM_REF_FRAMES_1: u32 = 0x1;
// NV_ENC_PIC_TYPE (NV_ENC_LOCK_BITSTREAM::pictureType) of an IDR picture.
pub const NV_ENC_PIC_TYPE_IDR: u32 = 0x03;
// NV_ENC_CAPS ordinals (nvEncodeAPI.h 12.2 enum order — implicit values from 0).
pub const NV_ENC_CAPS_WIDTH_MAX: u32 = 16;
pub const NV_ENC_CAPS_HEIGHT_MAX: u32 = 17;
pub const NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION: u32 = 28;
pub const NV_ENC_CAPS_MB_NUM_MAX: u32 = 31;
pub const NV_ENC_CAPS_MB_PER_SEC_MAX: u32 = 32;
pub const NV_ENC_CAPS_SUPPORT_YUV444_ENCODE: u32 = 33;
pub const NV_ENC_CAPS_SUPPORT_MULTIPLE_REF_FRAMES: u32 = 47;
pub const NV_ENC_CAPS_PARAM_VER: u32 = struct_version(1);

/// `NV_ENC_CAPS_PARAM` — one capability to query with `nvEncGetEncodeCaps`.
#[repr(C)]
pub struct NV_ENC_CAPS_PARAM {
	pub version: u32,
	pub capsToQuery: u32,
	pub reserved: [u32; 62],
}

// NV_ENC_RC_FLAGS bit: zero reorder delay.
// zeroReorderDelay is bit 9 of the NV_ENC_RC_PARAMS bitfield word. (0x4 is bit 2 =
// enableInitialRCQP — the old value wrongly armed initial-QP RC; harmless only while the
// config was ignored, but wrong once encodeConfig is honored.)
pub const NV_ENC_RC_FLAG_ZERO_REORDER_DELAY: u32 = 0x200;

// --- GUIDs (stable across NVENC versions — copy the header bytes exactly) -----
// Codec: H.264 = 6BC82762-4E63-4ca4-AA85-1E50F321F6BF
pub const NV_ENC_CODEC_H264_GUID: GUID = GUID::from_values(
	0x6BC82762,
	0x4E63,
	0x4ca4,
	[0xAA, 0x85, 0x1E, 0x50, 0xF3, 0x21, 0xF6, 0xBF],
);
// Profile: H.264 High = E7CBC309-4F7A-4b89-AF2A-D537C92BE310
pub const NV_ENC_H264_PROFILE_HIGH_GUID: GUID = GUID::from_values(
	0xE7CBC309,
	0x4F7A,
	0x4b89,
	[0xAF, 0x2A, 0xD5, 0x37, 0xC9, 0x2B, 0xE3, 0x10],
);
// Profile: H.264 High 4:4:4 (Predictive) = 7AC663CB-A598-4960-B844-339B261A7D52
pub const NV_ENC_H264_PROFILE_HIGH_444_GUID: GUID = GUID::from_values(
	0x7AC663CB,
	0xA598,
	0x4960,
	[0xB8, 0x44, 0x33, 0x9B, 0x26, 0x1A, 0x7D, 0x52],
);
// Codec: HEVC (H.265) = 790CDC88-4522-4d7b-9425-BDA9975F7603
pub const NV_ENC_CODEC_HEVC_GUID: GUID = GUID::from_values(
	0x790CDC88,
	0x4522,
	0x4d7b,
	[0x94, 0x25, 0xBD, 0xA9, 0x97, 0x5F, 0x76, 0x03],
);
// Profile: HEVC Main = B514C39A-B55B-40fa-878F-F1253B4DFDEC
pub const NV_ENC_HEVC_PROFILE_MAIN_GUID: GUID = GUID::from_values(
	0xB514C39A,
	0xB55B,
	0x40fa,
	[0x87, 0x8F, 0xF1, 0x25, 0x3B, 0x4D, 0xFD, 0xEC],
);
// Profile: HEVC Format Range Extensions (RExt: 4:4:4) = 51EC32B5-1B4C-453C-9CBD-B616BD621341
pub const NV_ENC_HEVC_PROFILE_FREXT_GUID: GUID = GUID::from_values(
	0x51EC32B5,
	0x1B4C,
	0x453C,
	[0x9C, 0xBD, 0xB6, 0x16, 0xBD, 0x62, 0x13, 0x41],
);
// Codec: AV1 = 0A352289-0AA7-4759-862D-5D15CD16D254
pub const NV_ENC_CODEC_AV1_GUID: GUID = GUID::from_values(
	0x0A352289,
	0x0AA7,
	0x4759,
	[0x86, 0x2D, 0x5D, 0x15, 0xCD, 0x16, 0xD2, 0x54],
);
// Profile: HEVC Main10 = FA4D2B6C-3A5B-411a-8018-0A3F5E3C9BE5
pub const NV_ENC_HEVC_PROFILE_MAIN10_GUID: GUID = GUID::from_values(
	0xFA4D2B6C,
	0x3A5B,
	0x411a,
	[0x80, 0x18, 0x0A, 0x3F, 0x5E, 0x3C, 0x9B, 0xE5],
);
// Profile: AV1 Main = 5f2a39f5-f14e-4f95-9a9e-b76d568fcf97
pub const NV_ENC_AV1_PROFILE_MAIN_GUID: GUID = GUID::from_values(
	0x5f2a39f5,
	0xf14e,
	0x4f95,
	[0x9a, 0x9e, 0xb7, 0x6d, 0x56, 0x8f, 0xcf, 0x97],
);
// Preset P1 (fastest) = FC0A8D3E-45F8-4CF8-80C7-298871590EBF
pub const NV_ENC_PRESET_P1_GUID: GUID = GUID::from_values(
	0xFC0A8D3E,
	0x45F8,
	0x4CF8,
	[0x80, 0xC7, 0x29, 0x88, 0x71, 0x59, 0x0E, 0xBF],
);
// Preset P2 = F581CFB8-88D6-4381-93F0-DF13F9C27DAB
pub const NV_ENC_PRESET_P2_GUID: GUID = GUID::from_values(
	0xF581CFB8,
	0x88D6,
	0x4381,
	[0x93, 0xF0, 0xDF, 0x13, 0xF9, 0xC2, 0x7D, 0xAB],
);
// Preset P3 = 36850110-3A07-441F-94D5-3670631F91F6
pub const NV_ENC_PRESET_P3_GUID: GUID = GUID::from_values(
	0x36850110,
	0x3A07,
	0x441F,
	[0x94, 0xD5, 0x36, 0x70, 0x63, 0x1F, 0x91, 0xF6],
);
// Preset P4 (balanced) = 90A7B826-DF06-4862-B9D2-CD6D73A08681
pub const NV_ENC_PRESET_P4_GUID: GUID = GUID::from_values(
	0x90A7B826,
	0xDF06,
	0x4862,
	[0xB9, 0xD2, 0xCD, 0x6D, 0x73, 0xA0, 0x86, 0x81],
);

// --- The NV_ENCODE_API_FUNCTION_LIST fn-pointer table -------------------------
// Field order is FIXED by the header. We only call a subset, but the WHOLE table
// must be present and correctly ordered (the driver fills every slot). Unused
// slots are typed as opaque `*mut c_void` to avoid spelling out every signature;
// the slots we call are typed precisely. Keep the trailing reserved2 pad.
//
// All fns are `extern "C"` and take `*mut c_void` encoder + a `*mut <PARAMS>`.
pub type PFN_OpenSessionEx = unsafe extern "C" fn(
	*mut NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS,
	*mut *mut c_void,
) -> NVENCSTATUS;
pub type PFN_GetPresetConfigEx =
	unsafe extern "C" fn(*mut c_void, GUID, GUID, u32, *mut NV_ENC_PRESET_CONFIG) -> NVENCSTATUS;
pub type PFN_InitializeEncoder =
	unsafe extern "C" fn(*mut c_void, *mut NV_ENC_INITIALIZE_PARAMS) -> NVENCSTATUS;
pub type PFN_RegisterResource =
	unsafe extern "C" fn(*mut c_void, *mut NV_ENC_REGISTER_RESOURCE) -> NVENCSTATUS;
pub type PFN_UnregisterResource = unsafe extern "C" fn(*mut c_void, *mut c_void) -> NVENCSTATUS;
pub type PFN_MapInputResource =
	unsafe extern "C" fn(*mut c_void, *mut NV_ENC_MAP_INPUT_RESOURCE) -> NVENCSTATUS;
pub type PFN_UnmapInputResource = unsafe extern "C" fn(*mut c_void, *mut c_void) -> NVENCSTATUS;
pub type PFN_CreateBitstreamBuffer =
	unsafe extern "C" fn(*mut c_void, *mut NV_ENC_CREATE_BITSTREAM_BUFFER) -> NVENCSTATUS;
pub type PFN_DestroyBitstreamBuffer = unsafe extern "C" fn(*mut c_void, *mut c_void) -> NVENCSTATUS;
pub type PFN_EncodePicture =
	unsafe extern "C" fn(*mut c_void, *mut NV_ENC_PIC_PARAMS) -> NVENCSTATUS;
pub type PFN_LockBitstream =
	unsafe extern "C" fn(*mut c_void, *mut NV_ENC_LOCK_BITSTREAM) -> NVENCSTATUS;
pub type PFN_UnlockBitstream = unsafe extern "C" fn(*mut c_void, *mut c_void) -> NVENCSTATUS;
pub type PFN_DestroyEncoder = unsafe extern "C" fn(*mut c_void) -> NVENCSTATUS;
pub type PFN_GetLastErrorString = unsafe extern "C" fn(*mut c_void) -> *const std::ffi::c_char;
// Which codecs THIS GPU's NVENC can encode: `count` first, then fill an array of that
// size. Kepler/GM107 report H.264 only; HEVC arrives with GM20x, AV1 with Ada.
pub type PFN_GetEncodeGUIDCount = unsafe extern "C" fn(*mut c_void, *mut u32) -> NVENCSTATUS;
pub type PFN_GetEncodeGUIDs =
	unsafe extern "C" fn(*mut c_void, *mut GUID, u32, *mut u32) -> NVENCSTATUS;
pub type PFN_GetEncodeCaps =
	unsafe extern "C" fn(*mut c_void, GUID, *mut NV_ENC_CAPS_PARAM, *mut i32) -> NVENCSTATUS;
/// `nvEncInvalidateRefFrames(encoder, invalidRefFrameTimeStamp)` — the table slot stays an
/// opaque pointer (its place in the struct is what matters); callers transmute it to this.
pub type PFN_InvalidateRefFrames = unsafe extern "C" fn(*mut c_void, u64) -> NVENCSTATUS;

// NV_ENCODE_API_FUNCTION_LIST as laid out in nvEncodeAPI.h (12.x). Slots we don't
// call are opaque pointers so we never mis-spell a signature; ORDER is what matters.
#[repr(C)]
pub struct NV_ENCODE_API_FUNCTION_LIST {
	pub version: u32,
	pub reserved: u32,
	pub nvEncOpenEncodeSession: *mut c_void, // deprecated entrypoint
	pub nvEncGetEncodeGUIDCount: Option<PFN_GetEncodeGUIDCount>,
	pub nvEncGetEncodeProfileGUIDCount: *mut c_void,
	pub nvEncGetEncodeProfileGUIDs: *mut c_void,
	pub nvEncGetEncodeGUIDs: Option<PFN_GetEncodeGUIDs>,
	pub nvEncGetInputFormatCount: *mut c_void,
	pub nvEncGetInputFormats: *mut c_void,
	pub nvEncGetEncodeCaps: Option<PFN_GetEncodeCaps>,
	pub nvEncGetEncodePresetCount: *mut c_void,
	pub nvEncGetEncodePresetGUIDs: *mut c_void,
	pub nvEncGetEncodePresetConfig: *mut c_void,
	pub nvEncInitializeEncoder: Option<PFN_InitializeEncoder>,
	pub nvEncCreateInputBuffer: *mut c_void,
	pub nvEncDestroyInputBuffer: *mut c_void,
	pub nvEncCreateBitstreamBuffer: Option<PFN_CreateBitstreamBuffer>,
	pub nvEncDestroyBitstreamBuffer: Option<PFN_DestroyBitstreamBuffer>,
	pub nvEncEncodePicture: Option<PFN_EncodePicture>,
	pub nvEncLockBitstream: Option<PFN_LockBitstream>,
	pub nvEncUnlockBitstream: Option<PFN_UnlockBitstream>,
	pub nvEncLockInputBuffer: *mut c_void,
	pub nvEncUnlockInputBuffer: *mut c_void,
	pub nvEncGetEncodeStats: *mut c_void,
	pub nvEncGetSequenceParams: *mut c_void,
	pub nvEncRegisterAsyncEvent: *mut c_void,
	pub nvEncUnregisterAsyncEvent: *mut c_void,
	pub nvEncMapInputResource: Option<PFN_MapInputResource>,
	pub nvEncUnmapInputResource: Option<PFN_UnmapInputResource>,
	pub nvEncDestroyEncoder: Option<PFN_DestroyEncoder>,
	pub nvEncInvalidateRefFrames: *mut c_void,
	pub nvEncOpenEncodeSessionEx: Option<PFN_OpenSessionEx>,
	pub nvEncRegisterResource: Option<PFN_RegisterResource>,
	pub nvEncUnregisterResource: Option<PFN_UnregisterResource>,
	pub nvEncReconfigureEncoder: Option<PFN_ReconfigureEncoder>,
	pub reserved1: *mut c_void,
	pub nvEncCreateMVBuffer: *mut c_void,
	pub nvEncDestroyMVBuffer: *mut c_void,
	pub nvEncRunMotionEstimationOnly: *mut c_void,
	pub nvEncGetLastErrorString: Option<PFN_GetLastErrorString>,
	pub nvEncSetIOCudaStreams: *mut c_void,
	pub nvEncGetEncodePresetConfigEx: Option<PFN_GetPresetConfigEx>,
	pub nvEncGetSequenceParamEx: *mut c_void,
	// Trailing reserved fn-pointer pad (the header reserves 277 slots).
	pub reserved2: [*mut c_void; 277],
}

// --- param structs -----------------------------------------------------------

#[repr(C)]
pub struct NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
	pub version: u32,
	pub deviceType: u32,
	pub device: *mut c_void,
	pub reserved: *mut c_void,
	pub apiVersion: u32,
	pub reserved1: [u32; 253],
	pub reserved2: [*mut c_void; 64],
}

// NV_ENC_RC_PARAMS — rate control. `flags` is the bitfield word; named setters keep
// reserved bits intact when we start from the preset config. We model the bitfields
// as one u32 `flags` plus the named scalar fields the header lists around it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NV_ENC_RC_PARAMS {
	pub version: u32,
	pub rateControlMode: u32,
	pub constQP: NV_ENC_QP,
	pub averageBitRate: u32,
	pub maxBitRate: u32,
	pub vbvBufferSize: u32,
	pub vbvInitialDelay: u32,
	flags: u32, // bitfield word (enableMinQP, zeroReorderDelay, enableLookahead, …)
	pub minQP: NV_ENC_QP,
	pub maxQP: NV_ENC_QP,
	pub initialRCQP: NV_ENC_QP,
	pub temporallayerIdxMask: u32,
	pub temporalLayerQP: [u8; 8],
	pub targetQuality: u8,
	pub targetQualityLSB: u8,
	pub lookaheadDepth: u16,
	pub lowDelayKeyFrameScale: u8,
	pub yDcQPIndexOffset: i8,
	pub uDcQPIndexOffset: i8,
	pub vDcQPIndexOffset: i8,
	pub qpMapMode: u32,
	pub multiPass: u32,
	pub alphaLayerBitrateRatio: u32,
	pub cbQPIndexOffset: i8,
	pub crQPIndexOffset: i8,
	pub reserved1: u16,
	pub reserved: [u32; 4],
}
impl NV_ENC_RC_PARAMS {
	/// OR named RC flag bits in (preserving the preset's reserved bits).
	pub fn set_flags(&mut self, bits: u32) {
		self.flags |= bits;
	}
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NV_ENC_QP {
	pub qpInterP: u32,
	pub qpInterB: u32,
	pub qpIntra: u32,
}

// NV_ENC_CONFIG_H264 — H.264 codec config. The leading `flags`-style bitfield word
// holds enableTemporalSVC/… and `repeatSPSPPS` (bit 12); the entropy/chroma/refL0
// bitfields are folded into named u32 words with setters. Generous reserved pad.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NV_ENC_CONFIG_H264 {
	flags: u32, // enableTemporalSVC, hierarchicalPFrames, …, repeatSPSPPS(bit12), …
	pub level: u32,
	pub idrPeriod: u32,
	pub separateColourPlaneFlag: u32,
	pub disableDeblockingFilterIDC: u32,
	pub numTemporalLayers: u32,
	pub spsId: u32,
	pub ppsId: u32,
	adaptiveTransformMode: u32,
	fmoMode: u32,
	bdirectMode: u32,
	entropyCodingMode: u32,
	pub stereoMode: u32,
	pub intraRefreshPeriod: u32,
	pub intraRefreshCnt: u32,
	pub maxNumRefFrames: u32,
	sliceMode: u32,
	sliceModeData: u32,
	// h264VUIParameters (NV_ENC_CONFIG_H264_VUI_PARAMETERS) — opaque pad of its size: 16 named
	// u32 fields + reserved[12] = 28 u32 (SDK 12.2). It was declared 30, which shifted every
	// field below by 8 bytes: `set_chromaFormatIDC` wrote the SDK's useBFramesAsRef and
	// `set_numRefL0` its outputBitDepth (= 1, an invalid depth the driver tolerated) — the
	// single-reference pin never reached the encoder. The offset asserts below pin the layout.
	h264VUIParameters: [u32; 28],
	pub ltrNumFrames: u32,
	ltrTrustMode: u32,
	pub chromaFormatIDC: u32, // we keep this nameable too (set_chromaFormatIDC mirrors it)
	pub maxTemporalLayers: u32,
	useBFramesAsRef: u32,
	numRefL0: u32,
	numRefL1: u32,
	outputBitDepth: u32,
	inputBitDepth: u32,
	pub reserved1: [u32; 265],
	pub reserved2: [*mut c_void; 64],
}
impl NV_ENC_CONFIG_H264 {
	pub fn set_flags(&mut self, bits: u32) {
		self.flags |= bits;
	}
	pub fn set_entropyCodingMode(&mut self, v: u32) {
		self.entropyCodingMode = v;
	}
	pub fn set_chromaFormatIDC(&mut self, v: u32) {
		self.chromaFormatIDC = v;
	}
	pub fn set_numRefL0(&mut self, v: u32) {
		self.numRefL0 = v;
	}
	pub fn vui_mut(&mut self) -> &mut [u32; 28] {
		&mut self.h264VUIParameters
	}
	/// SDR colour description in the SPS VUI: BT.709 limited range.
	pub fn set_sdr_bt709(&mut self) {
		set_vui_sdr_bt709(&mut self.h264VUIParameters);
	}
}

/// Write the colour description into an `NV_ENC_CONFIG_{H264,HEVC}_VUI_PARAMETERS` (SDK 12.x:
/// overscanInfoPresentFlag, overscanInfo, videoSignalTypePresentFlag, videoFormat,
/// videoFullRangeFlag, colourDescriptionPresentFlag, colourPrimaries, transferCharacteristics,
/// colourMatrix, …). Codes are the H.273 ones (1 = BT.709); `videoFormat` 5 = unspecified.
pub fn set_vui_colour(vui: &mut [u32; 28], full_range: bool, primaries: u32, transfer: u32, matrix: u32) {
	vui[2] = 1; // videoSignalTypePresentFlag
	vui[3] = 5; // videoFormat: unspecified
	vui[4] = full_range as u32;
	vui[5] = 1; // colourDescriptionPresentFlag
	vui[6] = primaries;
	vui[7] = transfer;
	vui[8] = matrix;
}

/// The SDR colour description (Pulsar's SDR rule): BT.709 primaries / transfer / matrix,
/// limited range. Without it the stream says nothing and each client guesses (Windows'
/// decoder BT.601, Linux/macOS BT.709).
fn set_vui_sdr_bt709(vui: &mut [u32; 28]) {
	set_vui_colour(vui, false, VUI_PRIMARIES_BT709, VUI_TRANSFER_BT709, VUI_MATRIX_BT709);
}

// NV_ENC_CONFIG_HEVC — HEVC (H.265) codec config (nvEncodeAPI.h, 12.x). Layout:
//   level, tier, minCUSize, maxCUSize  (4 × u32; the two CU sizes are NV_ENC_HEVC_CUSIZE
//     enums = u32), then ONE bitfield word `flags` that packs (LSB→MSB):
//     useConstrainedIntraPred:1, disableDeblockAcrossSliceBoundary:1,
//     outputBufferingPeriodSEI:1, outputPictureTimingSEI:1, outputAUD:1, enableLTR:1,
//     disableSPSPPS:1, repeatSPSPPS:1, enableIntraRefresh:1, chromaFormatIDC:2,
//     pixelBitDepthMinus8:2, enableFillerDataInsertion:1, enableConstrainedEncoding:1,
//     enableAlphaLayerEncoding:1, singleSliceIntraRefresh:1, outputRecoveryPointSEI:1,
//     outputTimeCodeSEI:1, reserved:11.
//   → bit positions we use: repeatSPSPPS = bit 7, outputAUD = bit 4, chromaFormatIDC at
//     bits 9..10 (value 1 = 4:2:0 ⇒ 1<<9). Then the scalar fields begin at idrPeriod.
// Reserved pad is GENEROUS (the header reserves reserved1[218] + reserved2[64]).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NV_ENC_CONFIG_HEVC {
	pub level: u32,
	pub tier: u32,
	pub minCUSize: u32, // NV_ENC_HEVC_CUSIZE (0 = AUTOSELECT)
	pub maxCUSize: u32, // NV_ENC_HEVC_CUSIZE (0 = AUTOSELECT)
	flags: u32,         // packed bitfields (see comment above)
	pub idrPeriod: u32,
	pub intraRefreshPeriod: u32,
	pub intraRefreshCnt: u32,
	pub maxNumRefFramesInDPB: u32,
	pub ltrNumFrames: u32,
	pub vpsId: u32,
	pub spsId: u32,
	pub ppsId: u32,
	pub sliceMode: u32,
	pub sliceModeData: u32,
	pub maxTemporalLayersMinus1: u32,
	// hevcVUIParameters (NV_ENC_CONFIG_HEVC_VUI_PARAMETERS) — a typedef of the H.264 VUI
	// struct: opaque pad of its size (28 u32s; was 30, which put `numRefL0` on the SDK's
	// tfLevel — see the H.264 note).
	hevcVUIParameters: [u32; 28],
	pub ltrTrustMode: u32,
	pub useBFramesAsRef: u32,
	pub numRefL0: u32, // NV_ENC_NUM_REF_FRAMES
	pub numRefL1: u32,
	pub tfLevel: u32,
	pub disableDeblockingFilterIDC: u32,
	pub outputBitDepth: u32,
	pub inputBitDepth: u32,
	pub reserved1: [u32; 210],
	pub reserved2: [*mut c_void; 64],
}
impl NV_ENC_CONFIG_HEVC {
	/// OR named HEVC bitfield bits in (preserving the preset's reserved bits).
	pub fn set_flags(&mut self, bits: u32) {
		self.flags |= bits;
	}
	pub fn vui_mut(&mut self) -> &mut [u32; 28] {
		&mut self.hevcVUIParameters
	}
	/// SDR colour description in the SPS VUI: BT.709 limited range.
	pub fn set_sdr_bt709(&mut self) {
		set_vui_sdr_bt709(&mut self.hevcVUIParameters);
	}
	/// HDR10: 10-bit in and out (`pixelBitDepthMinus8` = 2 for drivers that still read it,
	/// plus the SDK 12.1+ `inputBitDepth` / `outputBitDepth`) and the VUI colour description
	/// (limited range, BT.2020 / PQ / BT.2020 NCL). Overrides an earlier `set_sdr_bt709`.
	pub fn set_hdr10(&mut self) {
		self.flags = (self.flags & !NV_ENC_HEVC_PIXEL_BIT_DEPTH_MASK) | (2 << 11);
		self.inputBitDepth = NV_ENC_BIT_DEPTH_10;
		self.outputBitDepth = NV_ENC_BIT_DEPTH_10;
		set_vui_hdr10(&mut self.hevcVUIParameters);
	}
}
/// HEVC `pixelBitDepthMinus8` (bits 11..12 of the HEVC bitfield word, see the layout comment).
pub const NV_ENC_HEVC_PIXEL_BIT_DEPTH_MASK: u32 = 0b11 << 11;

/// The HDR10 colour description: limited range, BT.2020 / SMPTE ST 2084 (PQ) / BT.2020 NCL.
fn set_vui_hdr10(vui: &mut [u32; 28]) {
	set_vui_colour(vui, false, VUI_PRIMARIES_BT2020, VUI_TRANSFER_SMPTE2084, VUI_MATRIX_BT2020_NCL);
}
/// HEVC `repeatSPSPPS` bit (bit 7 of the HEVC bitfield word) — re-emit VPS/SPS/PPS in-band
/// on each IDR so a late-joining RTP client (no out-of-band SDP) always has parameter sets.
pub const NV_ENC_HEVC_FLAG_REPEAT_SPSPPS: u32 = 1 << 7;
/// HEVC `enableIntraRefresh` (bit 8 of the HEVC bitfield word, see the layout comment).
pub const NV_ENC_HEVC_FLAG_INTRA_REFRESH: u32 = 1 << 8;
/// H.264 `enableIntraRefresh` (bit 10 of the H.264 bitfield word: …outputFramePackingSEI:8,
/// outputRecoveryPointSEI:9, enableIntraRefresh:10, enableConstrainedEncoding:11,
/// repeatSPSPPS:12 — consistent with the `1 << 12` the code already uses for repeatSPSPPS).
pub const NV_ENC_H264_FLAG_INTRA_REFRESH: u32 = 1 << 10;
/// AV1 `enableIntraRefresh` (bit 6 of the AV1 bitfield word, see the layout comment).
pub const NV_ENC_AV1_FLAG_INTRA_REFRESH: u32 = 1 << 6;
/// `NVENC_INFINITE_GOPLENGTH`: intra refresh requires an infinite GOP (no scheduled IDRs —
/// recovery is the rolling wave, plus the on-demand forced IDR).
pub const NVENC_INFINITE_GOPLENGTH: u32 = 0xFFFF_FFFF;
/// HEVC `chromaFormatIDC` = 1 (4:2:0) packed at bits 9..10.
pub const NV_ENC_HEVC_CHROMA_420: u32 = 1 << 9;
/// HEVC `chromaFormatIDC` = 3 (4:4:4) packed at bits 9..10.
pub const NV_ENC_HEVC_CHROMA_444: u32 = 3 << 9;

// NV_ENC_CONFIG_AV1 — AV1 codec config (nvEncodeAPI.h, 12.2). Layout:
//   level, tier, minPartSize, maxPartSize (4 × u32), then ONE bitfield word `flags`
//   packing (LSB→MSB): outputAnnexBFormat:1, enableTimingInfo:1, enableDecoderModelInfo:1,
//   enableFrameIdNumbers:1, disableSeqHdr:1, repeatSeqHdr:1, enableIntraRefresh:1,
//   chromaFormatIDC:2, enableBitstreamPadding:1, enableCustomTileConfig:1,
//   enableFilmGrainParams:1, reserved4:6, reserved:14.
//   → repeatSeqHdr = bit 5, enableIntraRefresh = bit 6, chromaFormatIDC at bits 7..8
//   (1 = 4:2:0 ⇒ 1<<7). (The old comment missed enableFrameIdNumbers + disableSeqHdr, so the
//   "repeatSeqHdr" bit we set was disableSeqHdr and the "4:2:0" bit enableIntraRefresh.) NVENC
//   AV1 emits OBUs; we leave outputAnnexBFormat (bit 0) clear (default low-overhead OBU stream).
//   Then scalar fields: idrPeriod, intraRefreshPeriod, intraRefreshCnt, maxNumRefFramesInDPB,
//   numTileColumns, numTileRows, reserved2, tileWidths*, tileHeights*, … reserved.
// Reserved pad matches the header's reserved1/reserved3 tails (size assert below).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NV_ENC_CONFIG_AV1 {
	pub level: u32,
	pub tier: u32,
	pub minPartSize: u32, // NV_ENC_AV1_PART_SIZE (0 = AUTOSELECT)
	pub maxPartSize: u32, // NV_ENC_AV1_PART_SIZE (0 = AUTOSELECT)
	flags: u32,           // packed bitfields (see comment above)
	pub idrPeriod: u32,
	pub intraRefreshPeriod: u32,
	pub intraRefreshCnt: u32,
	pub maxNumRefFramesInDPB: u32,
	pub numTileColumns: u32,
	pub numTileRows: u32,
	pub reserved2Field: u32,
	pub tileWidths: *mut u32,
	pub tileHeights: *mut u32,
	pub maxTemporalLayersMinus1: u32,
	pub colorPrimaries: u32,
	pub transferCharacteristics: u32,
	pub matrixCoefficients: u32,
	pub colorRange: u32,
	pub chromaSamplePosition: u32,
	pub useBFramesAsRef: u32,
	pub filmGrainParams: *mut c_void,
	pub numFwdRefs: u32,
	pub numBwdRefs: u32,
	pub outputBitDepth: u32,
	pub inputBitDepth: u32,
	pub reserved1: [u32; 233],
	pub reserved3: [*mut c_void; 62],
}
impl NV_ENC_CONFIG_AV1 {
	/// OR named AV1 bitfield bits in (preserving the preset's reserved bits).
	pub fn set_flags(&mut self, bits: u32) {
		self.flags |= bits;
	}
	/// HDR10: 10-bit in and out and the sequence header colour config (studio range,
	/// BT.2020 / PQ / BT.2020 NCL). AV1 Main covers 10-bit 4:2:0.
	pub fn set_hdr10(&mut self) {
		self.inputBitDepth = NV_ENC_BIT_DEPTH_10;
		self.outputBitDepth = NV_ENC_BIT_DEPTH_10;
		self.colorPrimaries = VUI_PRIMARIES_BT2020;
		self.transferCharacteristics = VUI_TRANSFER_SMPTE2084;
		self.matrixCoefficients = VUI_MATRIX_BT2020_NCL;
		self.colorRange = 0;
	}
	/// SDR colour config in the sequence header: BT.709, studio (limited) range.
	pub fn set_sdr_bt709(&mut self) {
		self.colorPrimaries = VUI_PRIMARIES_BT709;
		self.transferCharacteristics = VUI_TRANSFER_BT709;
		self.matrixCoefficients = VUI_MATRIX_BT709;
		self.colorRange = 0;
	}
}
/// AV1 `repeatSeqHdr` bit (bit 5 of the AV1 bitfield word) — re-emit the sequence header
/// OBU on each key frame so a late-joining client always has it (HEVC repeatSPSPPS analog).
pub const NV_ENC_AV1_FLAG_REPEAT_SEQ_HDR: u32 = 1 << 5;
/// AV1 `chromaFormatIDC` = 1 (4:2:0) packed at bits 7..8.
pub const NV_ENC_AV1_CHROMA_420: u32 = 1 << 7;

// The codec-config union (H264 / HEVC / AV1). NV_ENC_CONFIG_H264 with its generous
// reserved pad is the largest member, so the union is correctly sized for all three.
#[repr(C)]
#[derive(Clone, Copy)]
pub union NV_ENC_CODEC_CONFIG {
	pub h264Config: NV_ENC_CONFIG_H264,
	pub hevcConfig: NV_ENC_CONFIG_HEVC,
	pub av1Config: NV_ENC_CONFIG_AV1,
	// reserved pad guaranteeing the union is large enough for any codec config.
	pub reserved: [u32; 320],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NV_ENC_CONFIG {
	pub version: u32,
	pub profileGUID: GUID,
	pub gopLength: u32,
	pub frameIntervalP: i32,
	pub monoChromeEncoding: u32,
	pub frameFieldMode: u32,
	pub mvPrecision: u32,
	pub rcParams: NV_ENC_RC_PARAMS,
	pub encodeCodecConfig: NV_ENC_CODEC_CONFIG,
	pub reserved: [u32; 278],
	pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
pub struct NV_ENC_PRESET_CONFIG {
	pub version: u32,
	pub reserved: u32,
	pub presetCfg: NV_ENC_CONFIG,
	pub reserved1: [u32; 256],
	pub reserved2: [*mut c_void; 64],
}

// NV_ENC_INITIALIZE_PARAMS — the `flags`-bitfield word holds enableEncodeAsync(bit0),
// enablePTD(bit1), …; we expose named setters for the two we toggle.
#[repr(C)]
pub struct NV_ENC_INITIALIZE_PARAMS {
	pub version: u32,
	pub encodeGUID: GUID,
	pub presetGUID: GUID,
	pub encodeWidth: u32,
	pub encodeHeight: u32,
	pub darWidth: u32,
	pub darHeight: u32,
	pub frameRateNum: u32,
	pub frameRateDen: u32,
	pub enableEncodeAsync: u32,
	ptd_flags: u32, // enablePTD lives at bit 0 of this word (set via set_enablePTD)
	// reportSliceOffsets:1, enableSubFrameWrite:1, enableExternalMEHints:1, enableMEOnlyMode:1,
	// enableWeightedPrediction:1, enableOutputInVidmem:1, reservedBitFields:26 — ONE packed u32
	// in nvEncodeAPI.h. Declaring them as SEVEN separate words (the old bug) pushed `encodeConfig`
	// 24 bytes past the driver-expected offset 88 → the driver read `encodeConfig` as NULL → the
	// ENTIRE NV_ENC_CONFIG (CBR / averageBitRate / VBV) was silently dropped at init AND at every
	// nvEncReconfigureEncoder, so the encoder ran NVENC's default RC and ignored all bitrate
	// requests (no init cap, no adaptive-bitrate). Keep this ONE word; the offset assert below pins it.
	pub bitfields: u32,
	pub privDataSize: u32,
	pub privData: *mut c_void,
	pub encodeConfig: *mut NV_ENC_CONFIG,
	pub maxEncodeWidth: u32,
	pub maxEncodeHeight: u32,
	// NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE[2]: each element is ONE packed bitfield word
	// + reserved1[3] = 16 bytes. Declaring it as [u32; 2] (8 bytes) put `tuningInfo` 24 bytes
	// early: the driver read tuningInfo = 0 → every init failed with "Presets P1-P7 are only
	// supported with valid NV_ENC_INITIALIZE_PARAMS::tuningInfo" (status 8) and the host fell
	// back to the ffmpeg chain on every stream (re)start. The asserts below pin the layout.
	pub maxMEHintCountsPerBlock: [[u32; 4]; 2],
	pub tuningInfo: u32,
	pub bufferFormat: u32,
	pub numStateBuffers: u32,
	pub outputStatsLevel: u32,
	pub reserved: [u32; 284],
	pub reserved2: [*mut c_void; 64],
}
impl NV_ENC_INITIALIZE_PARAMS {
	/// enablePTD lives at bit 0 of the bitfield word following enableEncodeAsync.
	pub fn set_enablePTD(&mut self, on: u32) {
		if on != 0 {
			self.ptd_flags |= 1;
		} else {
			self.ptd_flags &= !1;
		}
	}
}

// Pin the ABI: on x64 the driver reads `encodeConfig` at offset 88. If a field width above is
// wrong, encodeConfig moves and the driver reads it as garbage/NULL → it silently ignores the
// whole NV_ENC_CONFIG (the bitrate bug this fixed). A compile error here means the layout drifted.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_INITIALIZE_PARAMS, encodeConfig) == 88);
// SDK 12.2 nvEncodeAPI.h (x64): tuningInfo at 136, whole struct 1800 bytes; the reconfigure
// struct embeds it at 8 and its resetEncoder/forceIDR word follows at 1808.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_INITIALIZE_PARAMS, tuningInfo) == 136);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<NV_ENC_INITIALIZE_PARAMS>() == 1800);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_RECONFIGURE_PARAMS, flags) == 1808);
// SDK 12.2 (x64) codec-config layout: the fields we write after the VUI block must sit where the
// driver reads them (the 30-u32 VUI pad had shifted them 8 bytes), and NV_ENC_CONFIG must have
// the SDK size (union = the H.264 member, 1792 bytes; whole config 3584).
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_CONFIG_H264, maxNumRefFrames) == 60);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_CONFIG_H264, chromaFormatIDC) == 192);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_CONFIG_H264, numRefL0) == 204);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<NV_ENC_CONFIG_H264>() == 1792);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_CONFIG_HEVC, maxNumRefFramesInDPB) == 32);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_CONFIG_HEVC, numRefL0) == 184);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<NV_ENC_CONFIG_HEVC>() == 1560);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_CONFIG_AV1, maxNumRefFramesInDPB) == 32);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<NV_ENC_CONFIG_AV1>() == 1552);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<NV_ENC_CODEC_CONFIG>() == 1792);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_CONFIG, rcParams) == 40);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_CONFIG, encodeCodecConfig) == 168);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<NV_ENC_CONFIG>() == 3584);
// NV_ENC_RC_PARAMS: 128 bytes; the scalars we set at their SDK offsets.
const _: () = assert!(core::mem::size_of::<NV_ENC_RC_PARAMS>() == 128);
const _: () = assert!(core::mem::offset_of!(NV_ENC_RC_PARAMS, lowDelayKeyFrameScale) == 92);
const _: () = assert!(core::mem::offset_of!(NV_ENC_RC_PARAMS, multiPass) == 100);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_PRESET_CONFIG, presetCfg) == 8);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<NV_ENC_PRESET_CONFIG>() == 5128);
// The lock-bitstream [out] fields we read (pictureType tells an IDR apart).
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_LOCK_BITSTREAM, bitstreamSizeInBytes) == 36);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(NV_ENC_LOCK_BITSTREAM, pictureType) == 64);

#[repr(C)]
pub struct NV_ENC_REGISTER_RESOURCE {
	pub version: u32,
	pub resourceType: u32,
	pub width: u32,
	pub height: u32,
	pub pitch: u32,
	pub subResourceIndex: u32,
	pub resourceToRegister: *mut c_void,
	pub registeredResource: *mut c_void,
	pub bufferFormat: u32,
	pub bufferUsage: u32,
	pub pInputFencePoint: *mut c_void,
	pub chromaOffset: [u32; 2],
	pub reserved1: [u32; 244],
	pub reserved2: [*mut c_void; 60],
}

#[repr(C)]
pub struct NV_ENC_MAP_INPUT_RESOURCE {
	pub version: u32,
	pub subResourceIndex: u32,
	pub inputResource: *mut c_void,
	pub registeredResource: *mut c_void,
	pub mappedResource: *mut c_void,
	pub mappedBufferFmt: u32,
	pub pInputFencePoint: *mut c_void,
	pub reserved1: [u32; 251],
	pub reserved2: [*mut c_void; 63],
}

#[repr(C)]
pub struct NV_ENC_CREATE_BITSTREAM_BUFFER {
	pub version: u32,
	pub size: u32,
	pub memoryHeap: u32,
	pub reserved: u32,
	pub bitstreamBuffer: *mut c_void,
	pub bitstreamBufferPtr: *mut c_void,
	pub reserved1: [u32; 58],
	pub reserved2: [*mut c_void; 64],
}

// NV_ENC_PIC_FLAGS (encodePicFlags bits).
pub const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
pub const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;

// NV_ENC_PIC_PARAMS — per-frame. `encodePicFlags` is a plain word (NV_ENC_PIC_FLAGS),
// so we set it directly. The codec-specific picparams union is opaque-padded.
#[repr(C)]
pub struct NV_ENC_PIC_PARAMS {
	pub version: u32,
	pub inputWidth: u32,
	pub inputHeight: u32,
	pub inputPitch: u32,
	pub encodePicFlags: u32,
	pub frameIdx: u32,
	pub inputTimeStamp: u64,
	pub inputDuration: u64,
	pub inputBuffer: *mut c_void,
	pub outputBitstream: *mut c_void,
	pub completionEvent: *mut c_void,
	pub bufferFmt: u32,
	pub pictureStruct: u32,
	pub pictureType: u32,
	// codecPicParams union (NV_ENC_CODEC_PIC_PARAMS) — opaque pad of its size.
	codecPicParams: [u32; 256],
	pub meHintCountsPerBlock: [u32; 8],
	pub meExternalHints: *mut c_void,
	pub reserved1: [u32; 6],
	pub reserved2: [*mut c_void; 2],
	pub qpDeltaMap: *mut i8,
	pub qpDeltaMapSize: u32,
	pub reservedBitFields: u32,
	pub meHintRefPicDist: [u16; 2],
	pub alphaBuffer: *mut c_void,
	pub meExternalSbHints: *mut c_void,
	pub meSbHintsCount: u32,
	pub stateBufferIdx: u32,
	pub outputReconBuffer: *mut c_void,
	pub reserved3: [u32; 284],
	pub reserved4: [*mut c_void; 57],
}

// NV_ENC_LOCK_BITSTREAM — `flags` word holds doNotWait(bit0)+ltrFrame(bit1)+reserved.
#[repr(C)]
pub struct NV_ENC_LOCK_BITSTREAM {
	pub version: u32,
	flags: u32, // doNotWait (bit0), ltrFrame (bit1), getRCStats (bit2), reservedBitFields
	pub outputBitstream: *mut c_void,
	pub sliceOffsets: *mut u32,
	pub frameIdx: u32,
	pub hwEncodeStatus: u32,
	pub numSlices: u32,
	pub bitstreamSizeInBytes: u32,
	pub outputTimeStamp: u64,
	pub outputDuration: u64,
	pub bitstreamBufferPtr: *mut c_void,
	pub pictureType: u32,
	pub pictureStruct: u32,
	pub frameAvgQP: u32,
	pub frameSatd: u32,
	pub ltrFrameIdx: u32,
	pub ltrFrameBitmap: u32,
	pub temporalId: u32,
	pub reserved: [u32; 12],
	pub intraMBCount: u32,
	pub interMBCount: u32,
	pub averageMVX: i32,
	pub averageMVY: i32,
	pub alphaLayerSizeInBytes: u32,
	pub outputStatsPtr: *mut c_void,
	pub reserved1: [u32; 218],
	pub reserved2: [*mut c_void; 64],
}
impl NV_ENC_LOCK_BITSTREAM {
	/// Set the raw flags word (0 = blocking lock, no special behaviour).
	pub fn set_flags(&mut self, v: u32) {
		self.flags = v;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	// The codecConfig union (and thus NV_ENC_CONFIG) must be sized to its LARGEST member,
	// and we must not have made any per-codec struct larger than the union's reserved pad
	// — an undersized union would let the driver write past our buffer (silent corruption).
	#[test]
	fn codec_config_union_is_large_enough() {
		let union_sz = std::mem::size_of::<NV_ENC_CODEC_CONFIG>();
		assert!(union_sz >= std::mem::size_of::<NV_ENC_CONFIG_H264>());
		assert!(union_sz >= std::mem::size_of::<NV_ENC_CONFIG_HEVC>());
		assert!(union_sz >= std::mem::size_of::<NV_ENC_CONFIG_AV1>());
	}

	// Each codec-config bitfield word matches the nvEncodeAPI.h bit positions we rely on.
	#[test]
	fn codec_flag_bit_positions() {
		let mut h = unsafe { std::mem::zeroed::<NV_ENC_CONFIG_HEVC>() };
		h.set_flags(NV_ENC_HEVC_FLAG_REPEAT_SPSPPS | NV_ENC_HEVC_CHROMA_420);
		assert_eq!(h.flags, (1 << 7) | (1 << 9)); // repeatSPSPPS(7) + chromaFormatIDC=1(9)
		// 4:4:4 over a preset that already said 4:2:0: chromaFormatIDC = 3, and never the
		// pixelBitDepthMinus8 field above it (bits 11..12 — that would make it 10-bit).
		let mut h = unsafe { std::mem::zeroed::<NV_ENC_CONFIG_HEVC>() };
		h.set_flags(NV_ENC_HEVC_CHROMA_420);
		h.set_flags(NV_ENC_HEVC_CHROMA_444);
		assert_eq!((h.flags >> 9) & 0b11, 3);
		assert_eq!(h.flags & (0b11 << 11), 0);
		// The VUI colour description lands on videoSignalTypePresentFlag .. colourMatrix.
		let mut v = [0u32; 28];
		set_vui_colour(&mut v, true, 1, 1, 1);
		assert_eq!(&v[..10], &[0, 0, 1, 5, 1, 1, 1, 1, 1, 0]);
		let mut a = unsafe { std::mem::zeroed::<NV_ENC_CONFIG_AV1>() };
		a.set_flags(NV_ENC_AV1_FLAG_REPEAT_SEQ_HDR | NV_ENC_AV1_CHROMA_420);
		assert_eq!(a.flags, (1 << 5) | (1 << 7)); // repeatSeqHdr(5) + chromaFormatIDC=1(7)
		// …and never disableSeqHdr (bit 4) or enableIntraRefresh (bit 6) by accident.
		assert_eq!(a.flags & ((1 << 4) | (1 << 6)), 0);
		assert_eq!(NV_ENC_AV1_FLAG_INTRA_REFRESH, 1 << 6);
	}

	// HDR10 writes the bit depth and the VUI colour description where SDK 12.2 has them, and
	// leaves the SDR flags alone.
	#[test]
	fn hevc_and_av1_hdr10_fields() {
		let mut h = unsafe { std::mem::zeroed::<NV_ENC_CONFIG_HEVC>() };
		h.set_flags(NV_ENC_HEVC_FLAG_REPEAT_SPSPPS | NV_ENC_HEVC_CHROMA_420);
		h.set_hdr10();
		assert_eq!(h.flags, (1 << 7) | (1 << 9) | (2 << 11));
		assert_eq!((h.inputBitDepth, h.outputBitDepth), (10, 10));
		assert_eq!(&h.hevcVUIParameters[2..9], &[1, 5, 0, 1, 9, 16, 9]);
		assert_eq!(core::mem::offset_of!(NV_ENC_CONFIG_HEVC, hevcVUIParameters), 64);
		assert_eq!(core::mem::offset_of!(NV_ENC_CONFIG_HEVC, outputBitDepth), 200);
		let mut a = unsafe { std::mem::zeroed::<NV_ENC_CONFIG_AV1>() };
		a.set_hdr10();
		assert_eq!((a.colorPrimaries, a.transferCharacteristics, a.matrixCoefficients), (9, 16, 9));
		assert_eq!((a.inputBitDepth, a.outputBitDepth), (10, 10));
	}

	// SDR writes the BT.709 limited-range colour description where SDK 12.2 has it: the VUI
	// slots of H.264 / HEVC (byte offset 72 / 64 into the codec config) and the AV1 fields.
	#[test]
	fn sdr_bt709_colour_description() {
		let mut c = unsafe { std::mem::zeroed::<NV_ENC_CONFIG_H264>() };
		c.set_sdr_bt709();
		assert_eq!(&c.h264VUIParameters[2..9], &[1, 5, 0, 1, 1, 1, 1]);
		assert_eq!(core::mem::offset_of!(NV_ENC_CONFIG_H264, h264VUIParameters), 72);
		let mut h = unsafe { std::mem::zeroed::<NV_ENC_CONFIG_HEVC>() };
		h.set_sdr_bt709();
		assert_eq!(&h.hevcVUIParameters[2..9], &[1, 5, 0, 1, 1, 1, 1]);
		assert_eq!(core::mem::offset_of!(NV_ENC_CONFIG_HEVC, hevcVUIParameters), 64);
		assert_eq!(h.flags, 0);
		let mut a = unsafe { std::mem::zeroed::<NV_ENC_CONFIG_AV1>() };
		a.set_sdr_bt709();
		assert_eq!((a.colorPrimaries, a.transferCharacteristics, a.matrixCoefficients, a.colorRange), (1, 1, 1, 0));
	}
}
