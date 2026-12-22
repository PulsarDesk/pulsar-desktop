//! What this machine's Media Foundation encoders can do: which codecs the display GPU encodes
//! in hardware (`mf_codecs`, `mf_codecs_for_output`, for the host's native-path decision),
//! whether Microsoft's software H.264 encoder is installed (`mf_software_h264`) and, for
//! diagnosis, which `ICodecAPI` knobs each MFT takes (`mf_report`, printed by
//! `examples/mfprobe.rs`).
//!
//! A GPU's encoder is found by its adapter LUID (`MFTEnum2`), so a PC with two GPUs never
//! reports or opens the other one's MFT; without `MFTEnum2` by the MFT's vendor attribute.
#![cfg(windows)]

use std::ffi::c_void;

use windows::core::{Interface, GUID, HRESULT};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Variant::VARIANT;

use crate::{Codec, MfProbe};

/// PCI / ACPI vendor ids (DXGI `VendorId`).
const VENDOR_NVIDIA: u32 = 0x10DE;
const VENDOR_AMD: u32 = 0x1002;
const VENDOR_INTEL: u32 = 0x8086;
pub(crate) const VENDOR_QUALCOMM: u32 = 0x4D4F_4351;

/// Intel's hybrid AV1 encoder MFT (partly shader / CPU work, no real-time encoder). Chromium
/// skips it too.
const CLSID_INTEL_HYBRID_AV1: GUID = GUID::from_u128(0x62c053ce_5357_4794_8c5a_fbeffeffb82d);

/// One encoder MFT: its activation object, friendly name and
/// `MFT_ENUM_HARDWARE_VENDOR_ID_Attribute` (`VEN_1002`, `VEN_QCOM`, …; empty for a software one).
pub(crate) struct HwMft {
	pub(crate) activate: IMFActivate,
	pub(crate) name: String,
	pub(crate) vendor: String,
	clsid: Option<GUID>,
}

/// One hardware GPU (DXGI adapter).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Gpu {
	pub(crate) vendor: u32,
	pub(crate) device: u32,
	/// The adapter LUID as DXGI and Media Foundation lay it out (low part first).
	pub(crate) luid: i64,
	/// It drives at least one monitor.
	pub(crate) display: bool,
}

/// Whether AV1 may be encoded through Media Foundation on a GPU of `vendor`.
/// `PULSAR_MF_AV1=1` allows every vendor, `=0` none. By default only AMD and Intel (UNTESTED on
/// their hardware): Qualcomm stays off because two machine crashes followed AV1 encoding on a
/// Snapdragon X Elite, and its AV1 MFT is not even opened by the probes.
pub(crate) fn av1_allowed(vendor: u32) -> bool {
	av1_policy(vendor, std::env::var("PULSAR_MF_AV1").ok().as_deref())
}

fn av1_policy(vendor: u32, setting: Option<&str>) -> bool {
	match setting.map(str::trim) {
		Some("1") => true,
		Some("0") => false,
		_ => matches!(vendor, VENDOR_AMD | VENDOR_INTEL),
	}
}

pub(crate) fn subtype(codec: Codec) -> windows::core::GUID {
	match codec {
		Codec::H264 => MFVideoFormat_H264,
		Codec::H265 => MFVideoFormat_HEVC,
		Codec::Av1 => MFVideoFormat_AV1,
	}
}

/// `MFTEnum2` (Windows 10 1703+), looked up at run time so an older Windows still starts the app.
type MftEnum2 = unsafe extern "system" fn(
	GUID,
	u32,
	*const MFT_REGISTER_TYPE_INFO,
	*const MFT_REGISTER_TYPE_INFO,
	*mut c_void,
	*mut *mut Option<IMFActivate>,
	*mut u32,
) -> HRESULT;

fn mft_enum2() -> Option<MftEnum2> {
	use std::sync::OnceLock;
	static F: OnceLock<Option<MftEnum2>> = OnceLock::new();
	*F.get_or_init(|| unsafe {
		let lib = libloading::Library::new("mfplat.dll").ok()?;
		let f = *lib.get::<MftEnum2>(b"MFTEnum2\0").ok()?;
		std::mem::forget(lib); // the function pointer outlives this call
		Some(f)
	})
}

/// The MFTs of an `MFTEnumEx` / `MFTEnum2` result; frees the array.
unsafe fn take_list(list: *mut Option<IMFActivate>, count: u32) -> Vec<HwMft> {
	if list.is_null() {
		return Vec::new();
	}
	let mut v = Vec::new();
	for act in std::slice::from_raw_parts(list, count as usize).iter().flatten() {
		v.push(HwMft {
			activate: act.clone(),
			name: attr_string(act, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_default(),
			vendor: attr_string(act, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute).unwrap_or_default(),
			clsid: act.GetGUID(&MFT_TRANSFORM_CLSID_Attribute).ok(),
		});
	}
	// The array's own references are released with it (the clones above keep theirs).
	for i in 0..count as usize {
		std::ptr::drop_in_place(list.add(i));
	}
	windows::Win32::System::Com::CoTaskMemFree(Some(list as *const c_void));
	v
}

/// Encoder MFTs from NV12 to `codec`, in MF's preferred order. Reads the registrations only;
/// no MFT is created.
unsafe fn encoders(codec: Codec, flags: MFT_ENUM_FLAG) -> Vec<HwMft> {
	let out_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype(codec) };
	let in_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
	let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
	let mut count = 0u32;
	match MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&in_info), Some(&out_info), &mut list, &mut count) {
		Ok(()) => take_list(list, count),
		Err(_) => Vec::new(),
	}
}

/// Every async hardware encoder MFT that takes NV12 and emits `codec`, of every GPU.
pub(crate) unsafe fn hardware_mfts(codec: Codec) -> Vec<HwMft> {
	let mut v = encoders(codec, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER);
	v.retain(|m| m.clsid != Some(CLSID_INTEL_HYBRID_AV1));
	v
}

/// The hardware encoder MFTs of the adapter `luid`. `None` when this Windows cannot be asked
/// (no `MFTEnum2`, or it failed).
unsafe fn hardware_mfts_of(codec: Codec, luid: i64) -> Option<Vec<HwMft>> {
	let enum2 = mft_enum2()?;
	let mut attrs: Option<IMFAttributes> = None;
	MFCreateAttributes(&mut attrs, 1).ok()?;
	let attrs = attrs?;
	attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid.to_le_bytes()).ok()?;
	let out_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype(codec) };
	let in_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
	let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
	let mut count = 0u32;
	let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
	enum2(MFT_CATEGORY_VIDEO_ENCODER, flags.0 as u32, &in_info, &out_info, attrs.as_raw(), &mut list, &mut count)
		.ok()
		.ok()?;
	let mut v = take_list(list, count);
	v.retain(|m| m.clsid != Some(CLSID_INTEL_HYBRID_AV1));
	Some(v)
}

/// Microsoft's software H.264 encoder ("H264 Encoder MFT"), not activated. Matched by CLSID, so
/// no third-party software encoder is taken for it.
pub(crate) unsafe fn software_h264_mft() -> Option<HwMft> {
	encoders(Codec::H264, MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER)
		.into_iter()
		.find(|m| m.clsid == Some(CLSID_MSH264EncoderMFT))
}

/// Whether the software H.264 encoder of last resort (`NativeEncoder::MfSoftware`,
/// `encode/mf_sw.rs`) can be used here: Microsoft's encoder MFT is registered (Windows N without
/// the Media Feature Pack and some Server installs lack it) and `PULSAR_MF_SOFTWARE` is not `0`.
/// Cheap: reads the MFT registrations, creates no encoder and touches no GPU. Cached.
pub fn mf_software_h264() -> bool {
	use std::sync::OnceLock;
	static CACHE: OnceLock<bool> = OnceLock::new();
	*CACHE.get_or_init(|| unsafe {
		if std::env::var("PULSAR_MF_SOFTWARE").is_ok_and(|v| v == "0") {
			return false;
		}
		let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
		if MFStartup(MF_VERSION, MFSTARTUP_FULL).is_err() {
			return false;
		}
		let ok = software_h264_mft().is_some();
		let _ = MFShutdown();
		super::cap_dbg(&format!("mf_software_h264: {ok}"));
		ok
	})
}

/// Whether an MFT's vendor attribute names the DXGI adapter vendor `vendor`. PCI vendors are
/// `VEN_1002` (AMD) / `VEN_8086` (Intel); an ACPI vendor id (Qualcomm's 0x4D4F4351) is four
/// ASCII letters and the MFT says `VEN_QCOM`.
pub(crate) fn vendor_matches(attr: &str, vendor: u32) -> bool {
	let attr = attr.trim();
	if attr.eq_ignore_ascii_case(&format!("VEN_{vendor:04X}")) {
		return true;
	}
	let b = vendor.to_le_bytes();
	if vendor > 0xFFFF && b.iter().all(|c| c.is_ascii_alphanumeric()) {
		let fourcc: String = b.iter().map(|&c| c as char).collect();
		return attr.eq_ignore_ascii_case(&format!("VEN_{fourcc}"));
	}
	false
}

unsafe fn gpu_of(a: &IDXGIAdapter) -> Option<Gpu> {
	let d = a.GetDesc().ok()?;
	Some(Gpu {
		vendor: d.VendorId,
		device: d.DeviceId,
		luid: ((d.AdapterLuid.HighPart as i64) << 32) | d.AdapterLuid.LowPart as i64,
		display: a.EnumOutputs(0).is_ok(),
	})
}

/// The GPU a D3D11 device runs on.
pub(crate) unsafe fn device_gpu(device: &ID3D11Device) -> Option<Gpu> {
	let d: IDXGIDevice = device.cast().ok()?;
	gpu_of(&d.GetAdapter().ok()?)
}

/// The hardware adapters (DXGI order), WARP / Microsoft Basic Render left out.
pub(crate) unsafe fn hardware_gpus() -> Vec<Gpu> {
	let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return Vec::new() };
	let mut v = Vec::new();
	let mut i = 0;
	while let Ok(a) = factory.EnumAdapters1(i) {
		i += 1;
		let Ok(d) = a.GetDesc1() else { continue };
		if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 || d.VendorId == 0x1414 {
			continue;
		}
		v.extend(a.cast::<IDXGIAdapter>().ok().and_then(|a| gpu_of(&a)));
	}
	v
}

/// Where the MFT of a GPU was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
	/// Index into the adapter's own list (`MFTEnum2`).
	Own(usize),
	/// Index into the list of every GPU's MFTs (`MFTEnumEx`).
	Any(usize),
}

/// Choose `gpu`'s MFT by the vendor attributes of its own list (`None` = the system could not be
/// asked per adapter) and of the list of all hardware MFTs:
///
/// 1. the adapter's own list: the entry naming its vendor, else one that names no OTHER GPU of
///    this machine (in case a Windows build ignores the LUID and lists everything);
/// 2. the entry of the full list naming its vendor — but not when the adapter's own list came
///    back without one and a different GPU of the same vendor is present: it is that GPU's;
/// 3. the first entry of the full list, when every GPU here is of this vendor (a driver that
///    names itself differently).
fn pick(own: Option<&[&str]>, all: &[&str], gpu: &Gpu, gpus: &[Gpu]) -> Option<Pick> {
	if let Some(own) = own {
		let foreign = |a: &str| gpus.iter().any(|g| g.vendor != gpu.vendor && vendor_matches(a, g.vendor));
		let i = own
			.iter()
			.position(|a| vendor_matches(a, gpu.vendor))
			.or_else(|| own.iter().position(|a| !foreign(a)));
		if let Some(i) = i {
			return Some(Pick::Own(i));
		}
		// (The same silicon can be listed twice, e.g. for a virtual display: not another GPU.)
		if gpus.iter().any(|g| g.vendor == gpu.vendor && g.device != gpu.device) {
			return None;
		}
	}
	let only = gpus.iter().all(|g| g.vendor == gpu.vendor);
	all.iter()
		.position(|a| vendor_matches(a, gpu.vendor))
		.or_else(|| (only && !all.is_empty()).then_some(0))
		.map(Pick::Any)
}

/// The hardware encoder MFT of `gpu` for `codec` (see [`pick`]); `gpus` = [`hardware_gpus`].
pub(crate) unsafe fn mft_for_gpu(codec: Codec, gpu: &Gpu, gpus: &[Gpu]) -> Option<HwMft> {
	let mut own = hardware_mfts_of(codec, gpu.luid);
	let mut all = hardware_mfts(codec);
	let picked = {
		let names = |v: &[HwMft]| v.iter().map(|m| m.vendor.clone()).collect::<Vec<_>>();
		let own_names = own.as_deref().map(names);
		let all_names = names(&all);
		let own_refs: Option<Vec<&str>> = own_names.as_ref().map(|v| v.iter().map(String::as_str).collect());
		let all_refs: Vec<&str> = all_names.iter().map(String::as_str).collect();
		pick(own_refs.as_deref(), &all_refs, gpu, gpus)
	};
	match picked? {
		Pick::Own(i) => own.as_mut().map(|v| v.swap_remove(i)),
		Pick::Any(i) => Some(all.swap_remove(i)),
	}
}

/// The GPUs whose encoders the host may stream with: the non-NVIDIA ones that drive a monitor
/// (capture runs on the monitor's GPU). When none does (no monitor attached yet, or all of them
/// on the NVIDIA GPU), every non-NVIDIA one.
fn display_gpus(gpus: &[Gpu]) -> Vec<Gpu> {
	let other: Vec<Gpu> = gpus.iter().copied().filter(|g| g.vendor != VENDOR_NVIDIA).collect();
	let shown: Vec<Gpu> = other.iter().copied().filter(|g| g.display).collect();
	if shown.is_empty() {
		other
	} else {
		shown
	}
}

/// [`display_gpus`], or every non-NVIDIA GPU when none of those encodes anything.
fn reported_gpus(all: &[(Gpu, Vec<Codec>)]) -> Vec<Gpu> {
	let gpus: Vec<Gpu> = all.iter().map(|(g, _)| *g).collect();
	let shown = display_gpus(&gpus);
	if all.iter().any(|(g, cs)| !cs.is_empty() && shown.contains(g)) {
		return shown;
	}
	gpus.into_iter().filter(|g| g.vendor != VENDOR_NVIDIA).collect()
}

/// The codecs a non-NVIDIA display GPU of this machine encodes through Media Foundation
/// (H.264 / HEVC / AV1; NVIDIA's own MFT is left to NVENC): the union of [`mf_vendor_codecs`].
/// For one monitor's GPU ask [`mf_codecs_for_output`]. Cached for the process.
pub fn mf_codecs() -> &'static [Codec] {
	use std::sync::OnceLock;
	static CACHE: OnceLock<Vec<Codec>> = OnceLock::new();
	CACHE.get_or_init(|| {
		[Codec::H264, Codec::H265, Codec::Av1]
			.into_iter()
			.filter(|c| mf_vendor_codecs().iter().any(|(_, cs)| cs.contains(c)))
			.collect()
	})
}

/// The GPU that drives monitor `output_idx`.
fn output_gpu(output_idx: u32) -> Option<Gpu> {
	unsafe {
		CreateDXGIFactory1::<IDXGIFactory1>()
			.ok()
			.and_then(|f| crate::dxgi::CaptureDevice::find_output(&f, output_idx).ok())
			.and_then(|(a, _, _)| a.cast::<IDXGIAdapter>().ok())
			.and_then(|a| gpu_of(&a))
	}
}

/// The GPUs of `all` that encode `codec` and are other silicon than `capture` (the monitor's GPU;
/// `None` = unknown). The same silicon listed twice (a virtual display) is not another GPU.
fn others<'a>(all: &'a [(Gpu, Vec<Codec>)], capture: Option<Gpu>, codec: Codec) -> impl Iterator<Item = &'a Gpu> {
	all.iter()
		.filter(move |(g, cs)| cs.contains(&codec) && capture.is_none_or(|c| (c.vendor, c.device) != (g.vendor, g.device)))
		.map(|(g, _)| g)
}

/// The codecs a `NativeEncoder::MediaFoundationOther` capture of monitor `output_idx` can stream:
/// those of the PC's other non-NVIDIA GPUs, whether they drive a monitor or not. `None` = a window
/// (its capture GPU is known only once it runs): what any GPU encodes, on a PC with two or more.
/// Empty on a PC with one GPU.
pub fn mf_codecs_other_gpu(output_idx: Option<u32>) -> Vec<Codec> {
	let all = gpu_codecs();
	let capture = output_idx.and_then(output_gpu);
	if capture.is_none() && all.len() < 2 {
		return Vec::new();
	}
	[Codec::H264, Codec::H265, Codec::Av1].into_iter().filter(|c| others(all, capture, *c).next().is_some()).collect()
}

/// The GPUs to try for `codec` when `capture` cannot encode it, with their present LUIDs.
pub(crate) unsafe fn other_gpus(codec: Codec, capture: Option<Gpu>) -> Vec<Gpu> {
	let now = hardware_gpus();
	others(gpu_codecs(), capture, codec)
		.filter_map(|g| now.iter().find(|n| (n.vendor, n.device) == (g.vendor, g.device)).copied())
		.collect()
}

/// Whether the Media Foundation encoder of a GPU of `vendor` heals a reported loss with long-term
/// references in this build and with this `PULSAR_MF_LTR` setting (`ltr::allowed`).
pub fn mf_ltr_allowed(vendor: u32, codec: Codec) -> bool {
	super::ltr::allowed(vendor, codec, std::env::var("PULSAR_MF_LTR").ok().as_deref())
}

/// The codecs the GPU that drives monitor `output_idx` (`list_displays` order) encodes through
/// Media Foundation: exactly what a `NativeEncoder::MediaFoundation` capture of that monitor can
/// stream. Empty for a monitor on an NVIDIA GPU or on no GPU (Microsoft Basic Render); an index
/// out of range answers for the first monitor, as the capture does. The GPUs are probed once
/// per process, the monitor is looked up on every call (no device is created).
pub fn mf_codecs_for_output(output_idx: u32) -> Vec<Codec> {
	let Some(gpu) = output_gpu(output_idx) else { return Vec::new() };
	let all = gpu_codecs();
	all.iter()
		.find(|(g, _)| g.luid == gpu.luid)
		// A LUID changes when the driver restarts: the same silicon then.
		.or_else(|| all.iter().find(|(g, _)| (g.vendor, g.device) == (gpu.vendor, gpu.device)))
		.map(|(_, cs)| cs.clone())
		.unwrap_or_default()
}

/// Per vendor of a display GPU (DXGI vendor id: `0x1002` AMD, `0x8086` Intel, `0x4D4F4351`
/// Qualcomm, …; NVIDIA left out — NVENC serves it), the codecs its Media Foundation encoder
/// takes. A GPU without a monitor is left out when another non-NVIDIA one has one, so a hybrid
/// PC does not report codecs its capture GPU lacks — unless the GPUs with a monitor encode nothing:
/// then the others do it over a copy (`NativeEncoder::MediaFoundationOther`). AV1 follows [`av1_allowed`].
/// This is the host's encode-caps probe for the MF family (it replaced the ffmpeg one-frame
/// `h264_mf` / `*_amf` / `*_qsv` probes). Cached for the process.
pub fn mf_vendor_codecs() -> &'static [(u32, Vec<Codec>)] {
	use std::sync::OnceLock;
	static CACHE: OnceLock<Vec<(u32, Vec<Codec>)>> = OnceLock::new();
	CACHE.get_or_init(|| {
		let all = gpu_codecs();
		let mut out: Vec<(u32, Vec<Codec>)> = Vec::new();
		for gpu in reported_gpus(all) {
			let codecs = all.iter().find(|(g, _)| g.luid == gpu.luid).map(|(_, c)| c.as_slice()).unwrap_or(&[]);
			match out.iter_mut().find(|(v, _)| *v == gpu.vendor) {
				Some((_, have)) => {
					for c in codecs {
						if !have.contains(c) {
							have.push(*c);
						}
					}
				}
				None => out.push((gpu.vendor, codecs.to_vec())),
			}
		}
		super::cap_dbg(&format!("mf_vendor_codecs: {out:04X?}"));
		out
	})
}

static RESULTS: std::sync::OnceLock<Vec<(u32, Vec<(Codec, MfProbe)>)>> = std::sync::OnceLock::new();

/// The same probe as [`mf_vendor_codecs`] with the outcome per codec, for the hardware report: one
/// entry (DXGI vendor id) per GPU that is not NVIDIA's. `None` = Media Foundation did not start.
pub fn mf_probe_results() -> Option<&'static [(u32, Vec<(Codec, MfProbe)>)]> {
	gpu_codecs();
	RESULTS.get().map(Vec::as_slice)
}

/// Every hardware GPU with the codecs its Media Foundation encoder takes (NVIDIA: none): the MFT
/// the native path would pick for it ([`mft_for_gpu`]) is activated and must accept an 8-bit
/// output type and an NV12 input type, as `MfEncoder::new` sets them. Nothing is encoded.
/// Cached for the process.
fn gpu_codecs() -> &'static [(Gpu, Vec<Codec>)] {
	use std::sync::OnceLock;
	static CACHE: OnceLock<Vec<(Gpu, Vec<Codec>)>> = OnceLock::new();
	CACHE.get_or_init(|| unsafe {
		let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
		if MFStartup(MF_VERSION, MFSTARTUP_FULL).is_err() {
			return Vec::new();
		}
		let gpus = hardware_gpus();
		let mut out: Vec<(Gpu, Vec<Codec>)> = Vec::new();
		let mut results = Vec::new();
		for gpu in &gpus {
			// The same silicon listed twice is probed once.
			if let Some(i) = out.iter().position(|(g, _)| (g.vendor, g.device) == (gpu.vendor, gpu.device)) {
				let codecs = out[i].1.clone();
				out.push((*gpu, codecs));
				continue;
			}
			let mut codecs = Vec::new();
			let mut found = Vec::new();
			for codec in [Codec::H264, Codec::H265, Codec::Av1] {
				if gpu.vendor == VENDOR_NVIDIA {
					continue;
				}
				if codec == Codec::Av1 && !av1_allowed(gpu.vendor) {
					found.push((codec, MfProbe::Off));
					continue;
				}
				let Some(m) = mft_for_gpu(codec, gpu, &gpus) else {
					found.push((codec, MfProbe::NoEncoder));
					continue;
				};
				match sdr_types(&m, codec) {
					Ok(()) => {
						codecs.push(codec);
						found.push((codec, MfProbe::Ok));
					}
					Err(e) => {
						super::cap_dbg(&format!("mf: {codec:?} on {:04X} refused ({}: {e})", gpu.vendor, m.name));
						found.push((codec, MfProbe::Refused(e)));
					}
				}
				let _ = m.activate.ShutdownObject();
			}
			if gpu.vendor != VENDOR_NVIDIA {
				results.push((gpu.vendor, found));
			}
			out.push((*gpu, codecs));
		}
		let _ = RESULTS.set(results);
		let _ = MFShutdown();
		out
	})
}

/// An 8-bit 4:2:0 output type of `codec` + an NV12 input type on a fresh instance of `m` (shut
/// down after): the type negotiation `MfEncoder::new` does, without a device or a frame.
unsafe fn sdr_types(m: &HwMft, codec: Codec) -> Result<(), String> {
	let t: IMFTransform = m.activate.ActivateObject().map_err(|e| format!("activate: {e}"))?;
	if let Ok(a) = t.GetAttributes() {
		let _ = a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
	}
	let r = (|| -> Result<(), String> {
		let (w, h, fps) = (1920u32, 1080u32, 60u32);
		let pack = |hi: u32, lo: u32| ((hi as u64) << 32) | lo as u64;
		let out = MFCreateMediaType().map_err(|e| e.to_string())?;
		out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
		out.SetGUID(&MF_MT_SUBTYPE, &subtype(codec)).map_err(|e| e.to_string())?;
		out.SetUINT32(&MF_MT_AVG_BITRATE, 10_000_000).map_err(|e| e.to_string())?;
		out.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(|e| e.to_string())?;
		out.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).map_err(|e| e.to_string())?;
		out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).map_err(|e| e.to_string())?;
		out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(|e| e.to_string())?;
		match codec {
			Codec::H264 => {
				let _ = out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);
			}
			Codec::H265 => {
				let _ = out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32);
			}
			Codec::Av1 => {}
		}
		t.SetOutputType(0, &out, 0).map_err(|e| format!("output type: {e}"))?;
		let inp = MFCreateMediaType().map_err(|e| e.to_string())?;
		inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
		inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(|e| e.to_string())?;
		inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(|e| e.to_string())?;
		inp.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).map_err(|e| e.to_string())?;
		inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(|e| e.to_string())?;
		t.SetInputType(0, &inp, 0).map_err(|e| format!("NV12 input type: {e}"))?;
		Ok(())
	})();
	if let Ok(s) = t.cast::<IMFShutdown>() {
		let _ = s.Shutdown();
	}
	r
}

/// Whether a non-NVIDIA display GPU of this machine encodes HEVC Main10 from P010 through Media
/// Foundation (the HDR10 stream of the `dxgi-mf` path, `encode/mf.rs`): its HEVC MFT takes a Main10
/// output type with the BT.2020 / PQ tags and a P010 input type. Cached for the process.
pub fn mf_hevc_main10() -> bool {
	use std::sync::OnceLock;
	static CACHE: OnceLock<bool> = OnceLock::new();
	*CACHE.get_or_init(|| unsafe {
		let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
		if MFStartup(MF_VERSION, MFSTARTUP_FULL).is_err() {
			return false;
		}
		let gpus = hardware_gpus();
		let mut ok = false;
		let mut why = String::new();
		for gpu in display_gpus(&gpus) {
			let Some(m) = mft_for_gpu(Codec::H265, &gpu, &gpus) else { continue };
			match main10_types(&m) {
				Ok(()) => {
					ok = true;
					why = m.name.clone();
					break;
				}
				Err(e) => why = format!("{}: {e}", m.name),
			}
		}
		let _ = MFShutdown();
		super::cap_dbg(&format!("mf_hevc_main10: {ok} ({why})"));
		ok
	})
}

/// Main10 out + P010 in on a fresh instance of `m` (shut down after).
unsafe fn main10_types(m: &HwMft) -> Result<(), String> {
	let t: IMFTransform = m.activate.ActivateObject().map_err(|e| format!("activate: {e}"))?;
	if let Ok(a) = t.GetAttributes() {
		let _ = a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
	}
	let r = (|| -> Result<(), String> {
		let (w, h, fps) = (1920u32, 1080u32, 60u32);
		let pack = |hi: u32, lo: u32| ((hi as u64) << 32) | lo as u64;
		let out = MFCreateMediaType().map_err(|e| e.to_string())?;
		out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
		out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_HEVC).map_err(|e| e.to_string())?;
		out.SetUINT32(&MF_MT_AVG_BITRATE, 20_000_000).map_err(|e| e.to_string())?;
		out.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(|e| e.to_string())?;
		out.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).map_err(|e| e.to_string())?;
		out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(|e| e.to_string())?;
		out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_10.0 as u32).map_err(|e| e.to_string())?;
		t.SetOutputType(0, &out, 0).map_err(|e| format!("Main10 output type: {e}"))?;
		let inp = MFCreateMediaType().map_err(|e| e.to_string())?;
		inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
		inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_P010).map_err(|e| e.to_string())?;
		inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(|e| e.to_string())?;
		inp.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).map_err(|e| e.to_string())?;
		inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(|e| e.to_string())?;
		t.SetInputType(0, &inp, 0).map_err(|e| format!("P010 input type: {e}"))?;
		Ok(())
	})();
	if let Ok(s) = t.cast::<IMFShutdown>() {
		let _ = s.Shutdown();
	}
	r
}

/// The `ICodecAPI` knobs the encoder questions turn on, with their names.
fn knobs() -> Vec<(&'static str, windows::core::GUID)> {
	vec![
		("RateControlMode", CODECAPI_AVEncCommonRateControlMode),
		("MeanBitRate", CODECAPI_AVEncCommonMeanBitRate),
		("MaxBitRate", CODECAPI_AVEncCommonMaxBitRate),
		("BufferSize", CODECAPI_AVEncCommonBufferSize),
		("QualityVsSpeed", CODECAPI_AVEncCommonQualityVsSpeed),
		("LowLatencyMode", CODECAPI_AVLowLatencyMode),
		("ScenarioInfo", CODECAPI_AVScenarioInfo),
		("ContentType", CODECAPI_AVEncVideoContentType),
		("BPictureCount", CODECAPI_AVEncMPVDefaultBPictureCount),
		("GOPSize", CODECAPI_AVEncMPVGOPSize),
		("ForceKeyFrame", CODECAPI_AVEncVideoForceKeyFrame),
		("MaxNumRefFrame", CODECAPI_AVEncVideoMaxNumRefFrame),
		("LTRBufferControl", CODECAPI_AVEncVideoLTRBufferControl),
		("MarkLTRFrame", CODECAPI_AVEncVideoMarkLTRFrame),
		("UseLTRFrame", CODECAPI_AVEncVideoUseLTRFrame),
		("GradualIntraRefresh", CODECAPI_AVEncVideoGradualIntraRefresh),
		("TemporalLayerCount", CODECAPI_AVEncVideoTemporalLayerCount),
		("MaxTemporalLayers", CODECAPI_AVEncVideoMaxTemporalLayers),
		("SliceControlMode", CODECAPI_AVEncSliceControlMode),
		("EncodeQP", CODECAPI_AVEncVideoEncodeQP),
		("MinQP", CODECAPI_AVEncVideoMinQP),
		("MaxQP", CODECAPI_AVEncVideoMaxQP),
		("NumWorkerThreads", CODECAPI_AVEncNumWorkerThreads),
	]
}

pub(crate) fn variant_u64(v: &VARIANT) -> Option<u64> {
	use windows::Win32::System::Variant::*;
	unsafe {
		let inner = &v.Anonymous.Anonymous;
		Some(match inner.vt {
			VT_UI4 => inner.Anonymous.ulVal as u64,
			VT_UI8 => inner.Anonymous.ullVal,
			VT_I4 => inner.Anonymous.lVal as u64,
			VT_UI2 => inner.Anonymous.uiVal as u64,
			VT_BOOL => (inner.Anonymous.boolVal.0 != 0) as u64,
			_ => return None,
		})
	}
}

/// A human-readable list of every hardware encoder MFT and the knobs it supports.
pub fn mf_report() -> String {
	use std::fmt::Write;
	let mut s = String::new();
	unsafe {
		let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
		if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
			return format!("MFStartup: {e}");
		}
		for g in hardware_gpus() {
			let _ = writeln!(
				s,
				"adapter vendor=0x{:04X} device=0x{:04X} luid={:016X} monitor={} AV1 allowed={}",
				g.vendor,
				g.device,
				g.luid,
				g.display,
				av1_allowed(g.vendor)
			);
			for codec in [Codec::H264, Codec::H265, Codec::Av1] {
				let own = hardware_mfts_of(codec, g.luid).map(|v| v.into_iter().map(|m| m.name).collect::<Vec<_>>());
				let _ = writeln!(s, "  {codec:?} by LUID: {own:?}");
			}
		}
		let _ = writeln!(s, "software H.264: {:?}", software_h264_mft().map(|m| m.name));
		for codec in [Codec::H264, Codec::H265, Codec::Av1] {
			let mfts = hardware_mfts(codec);
			let _ = writeln!(s, "{codec:?}: {} hardware MFT(s)", mfts.len());
			for m in mfts {
				let _ = writeln!(s, "  \"{}\" vendor={}", m.name, m.vendor);
				let t: IMFTransform = match m.activate.ActivateObject() {
					Ok(t) => t,
					Err(e) => {
						let _ = writeln!(s, "    activate failed: {e}");
						continue;
					}
				};
				if let Ok(a) = t.GetAttributes() {
					let d3d11 = a.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0);
					let _ = writeln!(s, "    D3D11 aware: {d3d11}");
				}
				match windows::core::Interface::cast::<ICodecAPI>(&t) {
					Ok(api) => {
						for (name, g) in knobs() {
							if api.IsSupported(&g).is_err() {
								continue;
							}
							let modifiable = api.IsModifiable(&g).is_ok();
							let cur = api.GetValue(&g).ok().and_then(|v| variant_u64(&v));
							let (mut lo, mut hi, mut st) = (VARIANT::default(), VARIANT::default(), VARIANT::default());
							let range = api
								.GetParameterRange(&g, &mut lo, &mut hi, &mut st)
								.ok()
								.map(|_| (variant_u64(&lo), variant_u64(&hi), variant_u64(&st)));
							let _ = writeln!(
								s,
								"    {name:<20} modifiable={modifiable} value={cur:?}{}",
								range.map(|r| format!(" range={r:?}")).unwrap_or_default()
							);
						}
					}
					Err(e) => {
						let _ = writeln!(s, "    no ICodecAPI: {e}");
					}
				}
				if let Ok(sd) = windows::core::Interface::cast::<IMFShutdown>(&t) {
					let _ = sd.Shutdown();
				}
				let _ = m.activate.ShutdownObject();
			}
		}
		let _ = MFShutdown();
	}
	s
}

unsafe fn attr_string(a: &IMFActivate, key: &windows::core::GUID) -> Option<String> {
	let mut p = windows::core::PWSTR::null();
	let mut n = 0u32;
	a.GetAllocatedString(key, &mut p, &mut n).ok()?;
	let s = p.to_string().ok();
	windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const c_void));
	s
}

#[cfg(test)]
mod tests {
	use super::*;

	/// This machine's MF encode caps (printed): every vendor's codecs, and `mf_codecs` = their union.
	#[test]
	fn vendor_codecs_report() {
		let v = super::mf_vendor_codecs();
		eprintln!("mf_vendor_codecs: {v:04X?}");
		for c in super::mf_codecs() {
			assert!(v.iter().any(|(_, cs)| cs.contains(c)));
		}
		for (_, cs) in v {
			assert!(cs.iter().all(|c| super::mf_codecs().contains(c)));
		}
	}

	#[test]
	fn vendor_attribute_matching() {
		assert!(vendor_matches("VEN_1002", 0x1002));
		assert!(vendor_matches("ven_8086", 0x8086));
		assert!(vendor_matches("VEN_QCOM", 0x4D4F_4351));
		assert!(!vendor_matches("VEN_10DE", 0x1002));
		assert!(!vendor_matches("VEN_QCOM", 0x1002));
	}

	fn gpu(vendor: u32, device: u32, display: bool) -> Gpu {
		Gpu { vendor, device, luid: ((vendor as i64) << 16) | device as i64, display }
	}

	#[test]
	fn av1_is_off_on_qualcomm_unless_asked_for() {
		assert!(!av1_policy(VENDOR_QUALCOMM, None));
		assert!(!av1_policy(VENDOR_QUALCOMM, Some("")));
		assert!(av1_policy(VENDOR_QUALCOMM, Some("1")));
		assert!(av1_policy(VENDOR_AMD, None) && av1_policy(VENDOR_INTEL, None));
		assert!(!av1_policy(VENDOR_AMD, Some("0")));
		assert!(!av1_policy(0x1AF4, None)); // an unknown vendor
	}

	#[test]
	fn the_adapters_own_mft_is_picked() {
		let (intel, nv) = (gpu(VENDOR_INTEL, 1, true), gpu(VENDOR_NVIDIA, 2, false));
		let gpus = [intel, nv];
		assert_eq!(pick(Some(&["VEN_8086"]), &["VEN_10DE", "VEN_8086"], &intel, &gpus), Some(Pick::Own(0)));
		// A Windows build that ignores the LUID and lists every MFT.
		assert_eq!(pick(Some(&["VEN_10DE", "VEN_8086"]), &["VEN_10DE"], &intel, &gpus), Some(Pick::Own(1)));
		assert_eq!(pick(Some(&["VEN_10DE"]), &["VEN_10DE"], &intel, &gpus), None);
		// A driver that names itself differently.
		assert_eq!(pick(Some(&["VEN_XYZ"]), &[], &intel, &gpus), Some(Pick::Own(0)));
	}

	#[test]
	fn without_the_luid_the_vendor_decides() {
		let (intel, nv) = (gpu(VENDOR_INTEL, 1, true), gpu(VENDOR_NVIDIA, 2, false));
		assert_eq!(pick(None, &["VEN_10DE", "VEN_8086"], &intel, &[intel, nv]), Some(Pick::Any(1)));
		assert_eq!(pick(Some(&[]), &["VEN_10DE", "VEN_8086"], &intel, &[intel, nv]), Some(Pick::Any(1)));
		assert_eq!(pick(None, &["VEN_10DE"], &intel, &[intel, nv]), None);
		assert_eq!(pick(None, &["VEN_XYZ"], &intel, &[intel]), Some(Pick::Any(0)));
		assert_eq!(pick(None, &[], &intel, &[intel]), None);
	}

	#[test]
	fn a_second_gpu_of_the_same_vendor_does_not_lend_its_codec() {
		let (igpu, dgpu) = (gpu(VENDOR_AMD, 1, true), gpu(VENDOR_AMD, 2, false));
		assert_eq!(pick(Some(&[]), &["VEN_1002"], &igpu, &[igpu, dgpu]), None);
		// The same silicon listed twice is no second GPU.
		let twin = Gpu { luid: 99, ..igpu };
		assert_eq!(pick(Some(&[]), &["VEN_1002"], &igpu, &[igpu, twin]), Some(Pick::Any(0)));
	}

	#[test]
	fn another_gpu_encodes_when_the_monitors_gpu_cannot() {
		let hevc = vec![Codec::H264, Codec::H265];
		let (rx, igpu, nv) = (gpu(VENDOR_AMD, 1, true), gpu(VENDOR_INTEL, 2, false), gpu(VENDOR_NVIDIA, 3, true));
		// A display GPU without an encoder: the iGPU is reported and used.
		let all = [(rx, vec![]), (igpu, hevc.clone())];
		assert_eq!(reported_gpus(&all), vec![rx, igpu]);
		assert_eq!(others(&all, Some(rx), Codec::H265).collect::<Vec<_>>(), vec![&igpu]);
		assert_eq!(others(&all, Some(rx), Codec::Av1).count(), 0);
		assert_eq!(others(&all, Some(igpu), Codec::H265).count(), 0);
		// It encodes something itself: the iGPU's codecs are not reported.
		let all = [(rx, vec![Codec::H264]), (igpu, hevc.clone())];
		assert_eq!(reported_gpus(&all), vec![rx]);
		// A monitor on an NVIDIA GPU, or on none (Basic Render).
		let all = [(nv, vec![]), (igpu, hevc)];
		assert_eq!(others(&all, Some(nv), Codec::H264).collect::<Vec<_>>(), vec![&igpu]);
		assert_eq!(others(&all, None, Codec::H264).collect::<Vec<_>>(), vec![&igpu]);
	}

	#[test]
	fn only_gpus_with_a_monitor_count() {
		let (intel, amd, nv) = (gpu(VENDOR_INTEL, 1, true), gpu(VENDOR_AMD, 2, false), gpu(VENDOR_NVIDIA, 3, true));
		assert_eq!(display_gpus(&[intel, amd, nv]), vec![intel]);
		// None of them has a monitor: all of them.
		assert_eq!(display_gpus(&[amd, nv]), vec![amd]);
		assert!(display_gpus(&[nv]).is_empty());
	}
}
