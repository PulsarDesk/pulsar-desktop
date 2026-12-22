//! The default render endpoint's WASAPI loopback into the in-process encoder ([`RtpAudioSink`]):
//! the capture of last resort on a machine without an ffmpeg CLI, when the process loopback
//! cannot run (Windows before 10 2004) or did not start. Whatever the endpoint mixes in becomes
//! 48 kHz stereo here. Like the ffmpeg path it replaces, it sits after the endpoint's volume.
//! Not run on such a machine yet.

use std::io::{self, Write};

use pulsar_core::audio::StereoConverter;

#[cfg(windows)]
use super::opus_rtp::{self, RtpAudioSink};

const RATE: u32 = pulsar_core::audio::SAMPLE_RATE;

/// Linear-interpolating stereo resampler to 48 kHz (interleaved f32). It has no low-pass, so a
/// 96 / 192 kHz endpoint folds what lies above 24 kHz: inaudible sources in practice.
struct To48k {
	/// Input frames per output frame.
	step: f64,
	/// Position of the next output frame, counted from `prev`.
	pos: f64,
	prev: Option<[f32; 2]>,
}

impl To48k {
	fn new(rate: u32) -> Self {
		Self { step: f64::from(rate.max(1)) / f64::from(RATE), pos: 0.0, prev: None }
	}

	fn push(&mut self, cur: [f32; 2], out: &mut Vec<u8>) {
		let Some(prev) = self.prev.replace(cur) else { return };
		while self.pos < 1.0 {
			let t = self.pos as f32;
			for (a, b) in prev.iter().zip(&cur) {
				out.extend_from_slice(&(a + (b - a) * t).to_le_bytes());
			}
			self.pos += self.step;
		}
		self.pos -= 1.0;
	}
}

/// Takes the endpoint's own PCM, hands 48 kHz stereo f32le to `to`.
struct EndpointPcm<W: Write> {
	conv: StereoConverter,
	/// `None` when the endpoint runs at 48 kHz already.
	resample: Option<To48k>,
	stereo: Vec<u8>,
	out: Vec<u8>,
	to: W,
}

impl<W: Write> EndpointPcm<W> {
	fn new(channels: u16, float: bool, rate: u32, to: W) -> Self {
		Self {
			conv: StereoConverter::new(channels, float, rate),
			resample: (rate != RATE).then(|| To48k::new(rate)),
			stereo: Vec::new(),
			out: Vec::new(),
			to,
		}
	}
}

impl<W: Write> Write for EndpointPcm<W> {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		self.stereo.clear();
		self.conv.convert(buf, &mut self.stereo);
		let Some(rs) = self.resample.as_mut() else {
			self.to.write_all(&self.stereo)?;
			return Ok(buf.len());
		};
		self.out.clear();
		let f = |b: &[u8]| f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
		for fr in self.stereo.chunks_exact(8) {
			rs.push([f(&fr[..4]), f(&fr[4..])], &mut self.out);
		}
		self.to.write_all(&self.out)?;
		Ok(buf.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		self.to.flush()
	}
}

/// Start the capture for the stream generation `epoch` is at; it ends with that generation.
/// `pinned` = the host-silent virtual sink to keep as the default endpoint. `false` = no endpoint
/// or no encoder.
#[cfg(windows)]
pub(super) fn start(
	dest: &str,
	pinned: Option<String>,
	quality: pulsar_core::audio::AudioQuality,
	epoch: &crate::process::ProcEpoch,
) -> bool {
	let fmt = match pulsar_core::audio::loopback_format(pinned.as_deref()) {
		Ok(f) => f,
		Err(e) => {
			tracing::warn!("audio: endpoint loopback unavailable: {e}");
			return false;
		}
	};
	let Some(addr) = opus_rtp::rtp_dest(dest) else { return false };
	let mut sink = match RtpAudioSink::new(addr, opus_rtp::Codec::for_quality(quality), epoch.clone()) {
		Ok(s) => s,
		Err(e) => {
			tracing::warn!("audio: in-process encoder unavailable: {e}");
			return false;
		}
	};
	let spawned = std::thread::Builder::new().name("audio-endpoint-pcm".into()).spawn(move || {
		let mut fmt = fmt;
		loop {
			let pcm = EndpointPcm::new(fmt.channels, fmt.float, fmt.rate, &mut sink);
			match pulsar_core::audio::run_loopback_capture_tracking(pcm, pinned.clone(), fmt) {
				// The default endpoint moved to one with another mix format.
				Ok(Some(new)) => fmt = new,
				Ok(None) => return,
				Err(e) => {
					tracing::warn!("audio: endpoint loopback ended: {e}");
					return;
				}
			}
		}
	});
	if let Err(e) = spawned {
		tracing::warn!("audio: endpoint loopback thread failed to start: {e}");
		return false;
	}
	tracing::info!(rate = fmt.rate, channels = fmt.channels, "audio: endpoint loopback, in-process encoder (stereo)");
	true
}

#[cfg(test)]
mod tests {
	use super::*;

	fn run(channels: u16, rate: u32, frames: usize, value: f32) -> Vec<f32> {
		let mut out = Vec::new();
		let mut w = EndpointPcm::new(channels, true, rate, &mut out);
		let pcm: Vec<u8> = (0..frames * channels as usize).flat_map(|_| value.to_le_bytes()).collect();
		// Odd chunk sizes: frames may be split across writes.
		for c in pcm.chunks(1001) {
			w.write_all(c).unwrap();
		}
		drop(w);
		out.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
	}

	#[test]
	fn any_endpoint_rate_becomes_48k_stereo() {
		for rate in [44_100u32, 48_000, 96_000, 192_000] {
			let out = run(2, rate, rate as usize, 0.25);
			let frames = out.len() / 2;
			assert!((47_990..=48_000).contains(&frames), "{rate} Hz: {frames} frames");
			assert!(out.iter().all(|v| (v - 0.25).abs() < 1e-3), "{rate} Hz");
		}
	}

	#[test]
	fn a_ramp_stays_a_ramp() {
		let mut rs = To48k::new(96_000);
		let mut out = Vec::new();
		for i in 0..100 {
			rs.push([i as f32, -(i as f32)], &mut out);
		}
		let v: Vec<f32> = out.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
		for (n, fr) in v.chunks_exact(2).enumerate() {
			assert_eq!(fr, [n as f32 * 2.0, -(n as f32) * 2.0]);
		}
	}
}
