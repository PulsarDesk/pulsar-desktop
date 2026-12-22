//! The NVENC SDK encoder (`pulsar_capture::NvencCuda`) as the raw-frame encoder
//! (`pulsar_core::capture::FrameEncoder`) of a Wayland or X11 capture: the portal's or
//! `ximagesrc`'s frames, converted to NV12 by GStreamer, are encoded here and sent as RTP to the
//! session's video port — so a Linux host on an NVIDIA GPU heals a client-reported loss with
//! reference-frame invalidation, like the Windows host. When the encoder cannot be built, the gst
//! encoder pipeline runs instead (Wayland: on the same portal session). Untested on Linux
//! hardware.

#![cfg(target_os = "linux")]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Instant;

use pulsar_capture::{Codec, Nv12Frame, NvencCuda, NvencCudaParams};
use pulsar_core::capture::{FrameEncoder, FrameEncoderFactory, RawFrame};
use pulsar_core::pipeline::gst::GstEncoder;
use pulsar_core::service::{QualityPref, StreamReq};

use super::nvenc_sdk::EncoderHeals;

/// Use the SDK encoder for this stream? The pick is the NVIDIA family (`process::linux_encoders`
/// lists what the SDK encodes under it, also where the gst NVENC plugin cannot open the driver —
/// the AppImage's 1.20 one on a 5xx driver). `sdk_ready` = the NVENC SDK probe found NVENC on
/// CUDA; `codecs` = what it encodes; `env` = `PULSAR_NVENC_SDK`.
pub(super) fn wanted(sdk_ready: bool, codecs: &[Codec], genc: GstEncoder, codec: Codec, env: Option<&str>) -> bool {
	super::nvenc_sdk::sdk_enabled(env) && sdk_ready && genc == GstEncoder::Nv && codecs.contains(&codec)
}

/// The SDK encoder of the stream `req` (its size comes with the first frame), when it is
/// [`wanted`]: the factory, and what the encoder it builds really does.
pub(super) fn for_stream(
	req: &StreamReq,
	genc: GstEncoder,
	codec: pulsar_core::pipeline::VCodec,
	fps: u32,
	bitrate_kbps: u32,
	dest: SocketAddr,
) -> Option<(FrameEncoderFactory, Arc<BuiltHeals>)> {
	let codec = super::nvenc_sdk::sdk_codec(codec);
	// The codec list is only read once the background probe answered (it is cached then) —
	// never a driver call here.
	let ready = super::linux_nvenc_sdk();
	let codecs = if ready { pulsar_capture::nvenc_codecs() } else { &[] };
	if !wanted(ready, codecs, genc, codec, std::env::var("PULSAR_NVENC_SDK").ok().as_deref()) {
		return None;
	}
	let heals = Arc::<BuiltHeals>::default();
	let params = NvencCudaParams {
		width: 0,
		height: 0,
		fps,
		bitrate_kbps,
		dest: dest.to_string(),
		codec,
		low_latency: match req.quality {
			QualityPref::Quality => false,
			QualityPref::Latency => true,
			QualityPref::Balanced => req.game_mode,
		},
		intra_refresh: req.loss_recovery == pulsar_core::service::LossRecovery::IntraRefresh,
		rfi: req.rfi,
		device: std::env::var("PULSAR_CUDA_DEVICE").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
	};
	Some((factory(params, heals.clone()), heals))
}

/// The capture's short-GOP timer (a keyframe every 0.5 s, `WaylandCapture::set_short_gop`) for
/// the client's loss-recovery mode. Off when this SDK encoder runs the stream (`sdk`: what the
/// encoder the factory built really does, `None` = a gst encoder or none built) and absorbs
/// that mode itself (`EncoderHeals::absorbs`) — as on the Windows native path and the X11 SDK
/// path (`libav::recovery_cadence`). Decided from the built encoder, not from the client's
/// request: NVENC turns RFI off on a GPU without the caps, for AV1 and under intra refresh. A
/// keyframe every 0.5 s on a lossy link is the flood RFI exists to avoid; an intra-refresh flip
/// on an encoder built without the wave keeps the timer (it cannot start one live, and the
/// client stops reporting holes under intra refresh).
pub(super) fn short_gop(recovery: pulsar_core::service::LossRecovery, sdk: Option<EncoderHeals>) -> bool {
	recovery.is_active() && !sdk.is_some_and(|h| h.absorbs(recovery))
}

/// What the raw-frame encoder the factory built last really does (`EncoderHeals`), shared with
/// the host's restream fast path (`short_gop`). Empty until an encoder was built, and again
/// after a rebuild failed (pulsar-core then runs the gst encoder).
#[derive(Default)]
pub(super) struct BuiltHeals(AtomicU8);

const BUILT: u8 = 1;
const RFI: u8 = 2;
const WAVE: u8 = 4;

impl BuiltHeals {
	fn set(&self, h: Option<EncoderHeals>) {
		let v = h.map_or(0, |h| BUILT | (RFI * u8::from(h.rfi)) | (WAVE * u8::from(h.intra_refresh)));
		self.0.store(v, Ordering::Relaxed);
	}

	pub(super) fn get(&self) -> Option<EncoderHeals> {
		let v = self.0.load(Ordering::Relaxed);
		(v & BUILT != 0).then_some(EncoderHeals { rfi: v & RFI != 0, intra_refresh: v & WAVE != 0 })
	}
}

/// The factory pulsar-core calls on the first frame (and on a size change) with the cast's size.
/// `base` carries everything but the size; the live bitrate survives a rebuild; the RTP clock
/// runs from the factory's creation so it stays monotonic across rebuilds.
/// `heals` receives what each built encoder really does.
fn factory(base: NvencCudaParams, heals: Arc<BuiltHeals>) -> FrameEncoderFactory {
	let kbps = Arc::new(AtomicU32::new(base.bitrate_kbps));
	let t0 = Instant::now();
	Box::new(move |w, h| {
		let p = NvencCudaParams {
			width: w & !1,
			height: h & !1,
			bitrate_kbps: kbps.load(Ordering::Relaxed),
			..base.clone()
		};
		let enc = NvencCuda::new(&p).inspect_err(|_| heals.set(None))?;
		heals.set(Some(EncoderHeals::of(&enc)));
		Ok(Box::new(SdkFrames { enc, t0, kbps: kbps.clone() }) as Box<dyn FrameEncoder>)
	})
}

struct SdkFrames {
	enc: NvencCuda,
	t0: Instant,
	kbps: Arc<AtomicU32>,
}

impl FrameEncoder for SdkFrames {
	fn encode(&mut self, f: &RawFrame<'_>) -> Result<(), String> {
		let frame = Nv12Frame { y: f.y, y_pitch: f.y_stride, uv: f.uv, uv_pitch: f.uv_stride };
		self.enc.encode(&frame, super::nvenc_sdk::rtp_ts_90k(self.t0.elapsed())).map(|_| ())
	}

	fn set_bitrate(&mut self, kbps: u32) -> bool {
		match self.enc.set_bitrate(kbps) {
			Ok(()) => {
				self.kbps.store(kbps, Ordering::Relaxed);
				true
			}
			Err(e) => {
				tracing::warn!(kbps, "NVENC SDK bitrate change refused: {e}");
				false
			}
		}
	}

	fn request_keyframe(&mut self) {
		self.enc.request_idr();
	}

	fn request_rfi(&mut self, first: u16, last: u16) -> bool {
		match self.enc.invalidate_lost(first, last) {
			Ok(n) => {
				tracing::debug!(first, last, frames = n, "RFI: references invalidated");
				true
			}
			Err(why) => {
				tracing::debug!(first, last, "RFI declined: {why}");
				false
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn short_gop_only_where_the_built_encoder_cannot_heal() {
		use pulsar_core::service::LossRecovery::*;
		let rfi = Some(EncoderHeals { rfi: true, intra_refresh: false });
		let wave = Some(EncoderHeals { rfi: false, intra_refresh: true });
		assert!(!short_gop(Normal, None));
		assert!(!short_gop(Normal, rfi));
		// A gst encoder (no SDK encoder built): the forced key units are its recovery.
		assert!(short_gop(ShortGop, None));
		assert!(short_gop(IntraRefresh, None));
		// The SDK encoder with RFI absorbs the short GOP…
		assert!(!short_gop(ShortGop, rfi));
		// …not an intra-refresh flip (the client stops reporting holes; no wave to heal).
		assert!(short_gop(IntraRefresh, rfi));
		// Built with the wave: both absorbed.
		assert!(!short_gop(IntraRefresh, wave));
		assert!(!short_gop(ShortGop, wave));
		// Built without either (the driver refused RFI, AV1): the timer runs.
		assert!(short_gop(ShortGop, Some(EncoderHeals::default())));
	}

	#[test]
	fn built_heals_round_trip() {
		let b = BuiltHeals::default();
		assert_eq!(b.get(), None, "nothing built yet");
		for h in [
			EncoderHeals::default(),
			EncoderHeals { rfi: true, intra_refresh: false },
			EncoderHeals { rfi: false, intra_refresh: true },
		] {
			b.set(Some(h));
			assert_eq!(b.get(), Some(h));
		}
		b.set(None);
		assert_eq!(b.get(), None, "a failed rebuild clears it");
	}

	#[test]
	fn sdk_only_for_the_nvidia_pick() {
		let all = [Codec::H264, Codec::H265];
		assert!(wanted(true, &all, GstEncoder::Nv, Codec::H265, None));
		// Software or another hardware family was picked: keep it.
		assert!(!wanted(true, &all, GstEncoder::X264, Codec::H264, None));
		assert!(!wanted(true, &all, GstEncoder::Va, Codec::H264, None));
		// No probe answer / the codec is not encodable / disabled.
		assert!(!wanted(false, &all, GstEncoder::Nv, Codec::H264, None));
		assert!(!wanted(true, &all, GstEncoder::Nv, Codec::Av1, None));
		assert!(!wanted(true, &all, GstEncoder::Nv, Codec::H264, Some("0")));
	}
}
