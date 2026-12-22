//! AV1 on Linux hosts (Wayland and X11): GStreamer's encoders (`vaav1enc`, `vaav1lpenc`,
//! `nvav1enc`) hand over bare temporal units, which `pulsar_capture::RtpEgress` packetizes the way
//! Pulsar's clients expect (`rtpav1pay` and ffmpeg's muxer strip the OBU size fields they need).
//!
//! It never ran on real hardware, so AV1 is offered only to a client that picks it by name
//! (`FEAT_AV1_BY_REQUEST`), and a start that fails is final for its encoder family
//! (`process::av1_failed`): the stream restarts on another family's AV1, or ends in an error that
//! names the way out. It never becomes H.264 by itself: the client's decoder is set up for AV1.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use pulsar_core::capture::{AccessUnit, AccessUnitFn};
use pulsar_core::pipeline::gst::GstEncoder;
use pulsar_core::service::{DataMsg, StreamReq};

use super::{AppHandle, Emitter, SessionEvent};

/// The handler that sends an encoder's temporal units as RTP to `dest`, paced to the live
/// `kbps`, and the number of units it was given.
pub(super) fn packetizer(dest: SocketAddr, fps: u32, kbps: Arc<AtomicU32>) -> std::io::Result<(AccessUnitFn, Arc<AtomicU64>)> {
	let egress = pulsar_capture::RtpEgress::spawn(dest, pulsar_capture::Codec::Av1, fps, kbps)?;
	let count = Arc::new(AtomicU64::new(0));
	let seen = count.clone();
	let on_au: AccessUnitFn = Arc::new(move |au: &AccessUnit<'_>| {
		seen.fetch_add(1, Ordering::Relaxed);
		egress.send_access_unit(au.data, au.rtp_ts_90k());
	});
	Ok((on_au, count))
}

/// Tell the client (a leading "!" marks a stream error) and the host's activity list why there is
/// no picture.
pub(super) fn report(stats: &tokio::sync::mpsc::Sender<DataMsg>, app_h: &AppHandle, peer: &str, sid: u64, msg: String) {
	let _ = stats.try_send(DataMsg::Stats(format!("!{msg}")));
	let _ = app_h.emit("session", SessionEvent { kind: "stream".into(), peer: peer.to_string(), sid, detail: msg });
}

/// What a failed AV1 start needs to try the next encoder, or to say there is none.
pub(super) struct Av1Start {
	/// The families this start tries.
	pub(super) tried: Vec<GstEncoder>,
	pub(super) req: StreamReq,
	pub(super) retry_tx: tokio::sync::mpsc::Sender<StreamReq>,
	pub(super) host_restart: Arc<AtomicBool>,
	pub(super) stats: tokio::sync::mpsc::Sender<DataMsg>,
	pub(super) app_h: AppHandle,
	pub(super) peer: String,
	pub(super) sid: u64,
}

impl Av1Start {
	/// The start failed: its families offer no AV1 any more (so a client that reconnects gets
	/// H.265 / H.264), and the stream restarts on another family's AV1 if there is one.
	/// The failed capture must already be out of the session's slot.
	pub(super) fn failed(self, why: &str) {
		tracing::error!(tried = ?self.tried, "AV1 did not start: {why}");
		for &e in &self.tried {
			crate::process::av1_failed(e);
		}
		let left = super::linux_encoders(crate::process::validated_gst_encoders());
		if crate::caps::linux_av1(&left)
			&& super::send_host_restart(&self.retry_tx, &self.host_restart, self.req.clone()).is_ok()
		{
			tracing::info!("restarting on another AV1 encoder");
			return;
		}
		report(&self.stats, &self.app_h, &self.peer, self.sid, crate::i18n::wire("host.av1Failed").to_string());
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::time::Duration;

	/// One temporal unit goes out as RTP on the 90 kHz clock of its capture time.
	#[test]
	fn packetizer_sends_rtp() {
		let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
		rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
		let (on_au, count) = packetizer(rx.local_addr().unwrap(), 60, Arc::new(AtomicU32::new(8000))).unwrap();
		// Temporal delimiter, then a frame OBU (type 6, has_size) of 4 bytes.
		on_au(&AccessUnit { data: &[0x12, 0, 0x32, 4, 0x10, 1, 2, 3], pts: Duration::from_secs(1), key: true });
		let mut buf = [0u8; 1500];
		let n = rx.recv(&mut buf).expect("one RTP packet");
		assert!(n > 12 && buf[0] >> 6 == 2, "RTP version 2");
		assert_eq!(u32::from_be_bytes(buf[4..8].try_into().unwrap()), 90_000);
		assert_eq!(count.load(Ordering::Relaxed), 1);
	}
}
