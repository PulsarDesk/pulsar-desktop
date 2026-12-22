//! Windows: decode the units with Media Foundation. They are written as a temporary MP4
//! (`mp4mux`) and read back through an `IMFSourceReader`, which loads whichever decoder MFT the
//! system has for the codec (H.264 built in; HEVC / AV1 from the Store extensions) and returns
//! NV12 / P010 in system memory. Only the last picture is converted.

use windows::core::{Interface, HSTRING};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use super::{Matrix, Picture, Transfer, Yuv};
use crate::replay::{Stored, VCodec};

/// Balances a successful `CoInitializeEx` / `MFStartup` on drop.
struct ComMf {
	com: bool,
	mf: bool,
}

impl Drop for ComMf {
	fn drop(&mut self) {
		// SAFETY: each call balances one that succeeded on this thread.
		unsafe {
			if self.mf {
				let _ = MFShutdown();
			}
			if self.com {
				CoUninitialize();
			}
		}
	}
}

struct TempFile(std::path::PathBuf);

impl Drop for TempFile {
	fn drop(&mut self) {
		let _ = std::fs::remove_file(&self.0);
	}
}

pub fn last_picture(codec: VCodec, aus: &[Stored]) -> Result<Picture, String> {
	let info = crate::mp4mux::stream_info(codec, aus).ok_or("no parameter sets in the stream")?;
	let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
	let tmp = TempFile(std::env::temp_dir().join(format!("pulsar-shot-{}-{n}.mp4", std::process::id())));
	crate::mp4mux::write(&tmp.0, codec, aus)?;
	// SAFETY: plain COM / Media Foundation calls on this thread; every pointer handed out below
	// is used only while its buffer is locked.
	unsafe {
		let mut guard = ComMf { com: false, mf: false };
		guard.com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
		MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| format!("Media Foundation: {e}"))?;
		guard.mf = true;

		let mut attrs: Option<IMFAttributes> = None;
		MFCreateAttributes(&mut attrs, 2).map_err(|e| e.to_string())?;
		let attrs = attrs.ok_or("MFCreateAttributes")?;
		// Hardware decoders where the system has them (HEVC / AV1 extensions may be hardware-only).
		let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
		let reader = MFCreateSourceReaderFromURL(&HSTRING::from(tmp.0.as_os_str()), &attrs)
			.map_err(|e| format!("Media Foundation cannot open the stream: {e}"))?;
		let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
		let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
		reader.SetStreamSelection(stream, true).map_err(|e| e.to_string())?;

		let order = if info.bit_depth > 8 { [MFVideoFormat_P010, MFVideoFormat_NV12] } else { [MFVideoFormat_NV12, MFVideoFormat_P010] };
		let mut chosen = None;
		let mut last_err = String::new();
		for sub in order {
			let mt = MFCreateMediaType().map_err(|e| e.to_string())?;
			mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
			mt.SetGUID(&MF_MT_SUBTYPE, &sub).map_err(|e| e.to_string())?;
			match reader.SetCurrentMediaType(stream, None, &mt) {
				Ok(()) => {
					chosen = Some(sub);
					break;
				}
				Err(e) => last_err = e.to_string(),
			}
		}
		let Some(sub) = chosen else {
			let what = match codec {
				VCodec::H264 => "H.264",
				VCodec::Hevc => "HEVC (needs the HEVC Video Extensions)",
				VCodec::Av1 => "AV1 (needs the AV1 Video Extension)",
			};
			return Err(format!("no Windows decoder for {what}: {last_err}"));
		};

		// Read every picture; keep the last one.
		let mut last: Option<IMFSample> = None;
		for _ in 0..aus.len() + 64 {
			let mut flags = 0u32;
			let mut sample: Option<IMFSample> = None;
			reader
				.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))
				.map_err(|e| format!("decode: {e}"))?;
			if let Some(s) = sample {
				last = Some(s);
			}
			if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
				break;
			}
		}
		let sample = last.ok_or("the decoder returned no picture")?;
		// The output type as negotiated (after any stream change).
		let cur = reader.GetCurrentMediaType(stream).map_err(|e| e.to_string())?;
		let size = cur.GetUINT64(&MF_MT_FRAME_SIZE).map_err(|e| e.to_string())?;
		let (fw, fh) = ((size >> 32) as u32, size as u32);
		let matrix = match cur.GetUINT32(&MF_MT_YUV_MATRIX).map(|v| v as i32) {
			Ok(v) if v == MFVideoTransferMatrix_BT601.0 || v == MFVideoTransferMatrix_SMPTE240M.0 => Matrix::Bt601,
			Ok(v) if v == MFVideoTransferMatrix_BT2020_10.0 || v == MFVideoTransferMatrix_BT2020_12.0 => Matrix::Bt2020,
			_ => {
				if info.bit_depth > 8 && sub == MFVideoFormat_P010 {
					Matrix::Bt2020
				} else {
					Matrix::Bt709
				}
			}
		};
		let transfer = match cur.GetUINT32(&MF_MT_TRANSFER_FUNCTION).map(|v| v as i32) {
			Ok(v) if v == MFVideoTransFunc_2084.0 => Transfer::Pq,
			Ok(v) if v == MFVideoTransFunc_HLG.0 => Transfer::Hlg,
			_ => Transfer::Sdr,
		};
		let full_range = cur.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).is_ok_and(|v| v as i32 == MFNominalRange_0_255.0);
		// The stream's own description wins: not every decoder passes it on in its output type.
		let (matrix, transfer, full_range) = super::signalled(&info).unwrap_or((matrix, transfer, full_range));
		let (w, h) = (info.width.min(fw), info.height.min(fh));
		let p010 = sub == MFVideoFormat_P010;

		let buf = sample.ConvertToContiguousBuffer().map_err(|e| e.to_string())?;
		let mut ptr: *mut u8 = std::ptr::null_mut();
		let (pitch, len, two_d) = if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
			let mut pitch = 0i32;
			b2.Lock2D(&mut ptr, &mut pitch).map_err(|e| e.to_string())?;
			(pitch, 0usize, Some(b2))
		} else {
			let mut len = 0u32;
			buf.Lock(&mut ptr, None, Some(&mut len)).map_err(|e| e.to_string())?;
			let bpp = if p010 { 2 } else { 1 };
			(fw as i32 * bpp, len as usize, None)
		};
		let r = (|| {
			if ptr.is_null() || pitch <= 0 {
				return Err("bottom-up or empty picture buffer".to_string());
			}
			let stride = pitch as usize;
			let y_len = stride * fh as usize;
			let uv_len = stride * (fh as usize).div_ceil(2);
			if two_d.is_none() && len < y_len + uv_len {
				return Err(format!("short picture buffer ({len} < {})", y_len + uv_len));
			}
			let all = std::slice::from_raw_parts(ptr, y_len + uv_len);
			let f = Yuv {
				y: &all[..y_len],
				y_stride: stride,
				uv: &all[y_len..],
				uv_stride: stride,
				width: w & !1,
				height: h & !1,
				p010,
				matrix,
				full_range,
				transfer,
			};
			let (rgb, tone_mapped) = super::to_rgb(&f);
			Ok(Picture { width: f.width, height: f.height, rgb, tone_mapped })
		})();
		match &two_d {
			Some(b2) => {
				let _ = b2.Unlock2D();
			}
			None => {
				let _ = buf.Unlock();
			}
		}
		r
	}
}
