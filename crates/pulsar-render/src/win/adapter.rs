//! Which GPU decodes the stream. The default adapter does whenever it can: it is the one the
//! renderer always opened. Only when its driver lists no DXVA profile for the stream's codec is
//! another GPU of the PC taken (a hybrid laptop whose integrated GPU has no AV1 but whose
//! discrete one has). The WHOLE renderer then runs on that GPU, decode and present, and the
//! desktop compositor carries the finished picture over to the display's GPU. That is what
//! moonlight-qt does (`d3d11va.cpp`: the display's adapter first, then every other one).
//!
//! `PULSAR_DECODE_OTHER_GPU=0` keeps everything on the default adapter.

use crate::stream::Codec;
use std::time::Duration;
use windows::core::{Interface, Result, GUID};
use windows::Win32::Foundation::{E_FAIL, HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
	D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11VideoDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
	D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
	D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Graphics::Dxgi::{
	CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
};

/// How long the search for another GPU may take. `D3D11CreateDevice` can block for good on a GPU
/// whose driver another process has wedged (seen on NVIDIA).
pub const OTHER_GPU_TIMEOUT: Duration = Duration::from_millis(2500);

/// The DXVA (D3D11 video) decoder profile of one codec, 8-bit 4:2:0 — what the stream is unless
/// HDR is on.
pub fn profile_of(codec: Codec) -> GUID {
	match codec {
		Codec::H264 => D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
		Codec::H265 => D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
		Codec::Av1 => D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0,
	}
}

/// A hardware D3D11 device with BGRA + video support: on `adapter`, else the default one.
pub fn create_device(adapter: Option<&IDXGIAdapter1>) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
	let adapter: Option<IDXGIAdapter> = adapter.map(|a| a.cast()).transpose()?;
	// An explicit adapter goes with D3D_DRIVER_TYPE_UNKNOWN (D3D11CreateDevice's rule).
	let kind = if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE };
	let (mut device, mut context) = (None, None);
	// SAFETY: plain creation call; the out pointers outlive it.
	unsafe {
		D3D11CreateDevice(
			adapter.as_ref(),
			kind,
			HMODULE::default(),
			D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
			Some(&[D3D_FEATURE_LEVEL_11_0]),
			D3D11_SDK_VERSION,
			Some(&mut device),
			None,
			Some(&mut context),
		)?;
	}
	device.zip(context).ok_or_else(|| E_FAIL.into())
}

/// The DXVA decoder profiles of `device` that can output NV12. Empty without a video device
/// (WARP / basic display driver).
pub fn nv12_profiles(device: &ID3D11Device) -> Vec<GUID> {
	let Ok(video) = device.cast::<ID3D11VideoDevice>() else {
		return Vec::new();
	};
	// SAFETY: read-only queries on a live video device.
	unsafe {
		(0..video.GetVideoDecoderProfileCount())
			.filter_map(|i| video.GetVideoDecoderProfile(i).ok())
			.filter(|p| video.CheckVideoDecoderFormat(p, DXGI_FORMAT_NV12).is_ok_and(|b| b.as_bool()))
			.collect()
	}
}

fn luid_of(device: &ID3D11Device) -> Option<LUID> {
	// SAFETY: plain getters on a live device.
	unsafe { device.cast::<IDXGIDevice>().ok()?.GetAdapter().ok()?.GetDesc().ok().map(|d| d.AdapterLuid) }
}

fn same(a: LUID, b: LUID) -> bool {
	a.LowPart == b.LowPart && a.HighPart == b.HighPart
}

/// The PC's hardware adapters except `skip` (the default one).
fn adapters_except(skip: LUID) -> Vec<(LUID, IDXGIAdapter1)> {
	let mut out = Vec::new();
	// SAFETY: DXGI enumeration; EnumAdapters1 fails past the last adapter.
	unsafe {
		let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() else {
			return out;
		};
		let mut i = 0;
		while let Ok(a) = f.EnumAdapters1(i) {
			i += 1;
			let Ok(d) = a.GetDesc1() else { continue };
			if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 && !same(d.AdapterLuid, skip) {
				out.push((d.AdapterLuid, a));
			}
		}
	}
	out
}

/// Every GPU but the default one, with its NV12 decoder profiles. Runs on its own thread:
/// `None` = a driver did not answer within `timeout` and that thread is still inside it.
pub fn others(default: &ID3D11Device, timeout: Duration) -> Option<Vec<(LUID, Vec<GUID>)>> {
	if std::env::var("PULSAR_DECODE_OTHER_GPU").is_ok_and(|v| v == "0") {
		return Some(Vec::new());
	}
	let Some(skip) = luid_of(default) else {
		return Some(Vec::new());
	};
	let (tx, rx) = std::sync::mpsc::channel();
	let spawned = std::thread::Builder::new().name("other-gpus".into()).spawn(move || {
		let list = adapters_except(skip)
			.into_iter()
			.filter_map(|(luid, a)| create_device(Some(&a)).ok().map(|(d, _)| (luid, nv12_profiles(&d))))
			.collect();
		let _ = tx.send(list);
	});
	match spawned {
		Ok(_) => rx.recv_timeout(timeout).ok(),
		Err(_) => Some(Vec::new()),
	}
}

/// The first GPU of `list` that decodes `profile`.
fn pick(list: &[(LUID, Vec<GUID>)], profile: GUID) -> Option<LUID> {
	list.iter().find(|(_, p)| p.contains(&profile)).map(|(l, _)| *l)
}

/// The device a `codec` stream is decoded and presented on: the default GPU, or another one when
/// only that one decodes the codec (the `bool`). Any doubt keeps the default.
pub fn device_for(codec: Codec) -> Result<(ID3D11Device, ID3D11DeviceContext, bool)> {
	let (device, context) = create_device(None)?;
	let profile = profile_of(codec);
	if nv12_profiles(&device).contains(&profile) {
		return Ok((device, context, false));
	}
	let other = others(&device, OTHER_GPU_TIMEOUT)
		.and_then(|list| pick(&list, profile))
		.zip(luid_of(&device))
		.and_then(|(want, skip)| adapters_except(skip).into_iter().find(|(l, _)| same(*l, want)))
		.and_then(|(_, a)| create_device(Some(&a)).ok());
	Ok(match other {
		Some((d, c)) => (d, c, true),
		None => (device, context, false),
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_first_gpu_with_the_profile_is_picked() {
		let luid = |n| LUID { LowPart: n, HighPart: 0 };
		let (h264, av1) = (profile_of(Codec::H264), profile_of(Codec::Av1));
		let list = [(luid(1), vec![h264]), (luid(2), vec![h264, av1]), (luid(3), vec![av1])];
		assert!(pick(&list, av1).is_some_and(|l| same(l, luid(2))));
		assert!(pick(&list, h264).is_some_and(|l| same(l, luid(1))));
		assert!(pick(&list, profile_of(Codec::H265)).is_none());
		assert!(!same(luid(1), LUID { LowPart: 1, HighPart: 1 }));
	}
}
