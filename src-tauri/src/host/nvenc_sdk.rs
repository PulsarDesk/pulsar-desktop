//! The NVENC SDK encoder helpers shared by the Linux host paths that run it: the Wayland
//! raw-frame encoder (`nvenc_frames.rs`, always built) and the X11 in-process libav engine
//! (`libav.rs`, the `libav` cargo feature). Pure — no libav, no CUDA.

#![cfg(target_os = "linux")]

use pulsar_core::pipeline::VCodec;
use pulsar_core::service::LossRecovery;

/// How a built NVENC SDK encoder (`pulsar_capture::NvencCuda`) heals a loss by itself — what it
/// really runs, not what the client asked for: NVENC turns RFI off under intra refresh, for
/// AV1 and on a GPU without `NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION`. Shared by the X11
/// (`libav::recovery_cadence`) and the Wayland (`nvenc_frames::short_gop`) paths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct EncoderHeals {
	/// Reference-frame invalidation answers the client's hole reports.
	pub rfi: bool,
	/// The session rolls an intra-refresh wave (built that way; it cannot start one live).
	pub intra_refresh: bool,
}

impl EncoderHeals {
	pub fn of(e: &pulsar_capture::NvencCuda) -> Self {
		Self { rfi: e.rfi_enabled(), intra_refresh: e.intra_refresh_enabled() }
	}

	/// Whether this encoder absorbs the client's loss-recovery flip to `recovery`, so the
	/// host's forced-keyframe cadence must not run on top (a keyframe every 0.5 s on a lossy
	/// link is the flood RFI and intra refresh avoid). Per mode:
	/// - `ShortGop`: the client keeps reporting holes (RFI), or the wave heals them.
	/// - `IntraRefresh`: only the wave. The client turns RFI off under intra refresh (`rfi 0`:
	///   no hole reports, no keyframe request), so an RFI-only encoder would leave every loss
	///   smeared until its long-GOP IDR — the cadence must run there.
	pub fn absorbs(self, recovery: LossRecovery) -> bool {
		match recovery {
			LossRecovery::Normal => true,
			LossRecovery::ShortGop => self.rfi || self.intra_refresh,
			LossRecovery::IntraRefresh => self.intra_refresh,
		}
	}
}

/// `PULSAR_NVENC_SDK` = `0` / `false` / `off` keeps NVENC off the SDK encoder (also read by the
/// host's FEAT_RFI probe, `host.rs` `linux_nvenc_sdk`).
pub(super) fn sdk_enabled(env: Option<&str>) -> bool {
	!matches!(env.map(str::trim), Some("0") | Some("false") | Some("off"))
}

pub(super) fn sdk_codec(c: VCodec) -> pulsar_capture::Codec {
	match c {
		VCodec::H264 => pulsar_capture::Codec::H264,
		VCodec::H265 => pulsar_capture::Codec::H265,
		VCodec::Av1 => pulsar_capture::Codec::Av1,
	}
}

/// A capture instant as an RTP 90 kHz timestamp (wrapping), counted from the stream's start.
pub(super) fn rtp_ts_90k(since_start: std::time::Duration) -> u32 {
	(since_start.as_micros() * 9 / 100) as u64 as u32
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::time::Duration;

	#[test]
	fn nvenc_sdk_switch_and_helpers() {
		assert!(sdk_enabled(None));
		assert!(sdk_enabled(Some("1")));
		assert!(!sdk_enabled(Some("0")));
		assert!(!sdk_enabled(Some(" off ")));
		assert_eq!(sdk_codec(VCodec::H265), pulsar_capture::Codec::H265);
		assert_eq!(rtp_ts_90k(Duration::from_secs(1)), 90_000);
		assert_eq!(rtp_ts_90k(Duration::from_micros(100)), 9);
	}

	#[test]
	fn heals_absorb_per_recovery_mode() {
		use LossRecovery::*;
		let rfi = EncoderHeals { rfi: true, intra_refresh: false };
		let wave = EncoderHeals { rfi: false, intra_refresh: true };
		assert!(rfi.absorbs(ShortGop) && !rfi.absorbs(IntraRefresh));
		assert!(wave.absorbs(ShortGop) && wave.absorbs(IntraRefresh));
		assert!(EncoderHeals::default().absorbs(Normal) && !EncoderHeals::default().absorbs(ShortGop));
	}
}
