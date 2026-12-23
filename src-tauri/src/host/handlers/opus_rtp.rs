//! In-process audio encoder for the host's capture: Opus/RTP (stereo, 5.1, 7.1), or uncompressed
//! stereo L16/RTP.
//!
//! The capture used to pipe raw PCM into an ffmpeg (`-f f32le -i pipe:0 … -c:a libopus -f rtp`).
//! ffmpeg's raw-PCM demuxer reads 4096-sample packets (~85 ms at 48 kHz, its
//! `PCM_DEMUX_TARGET_FPS`), so the encoder only saw audio in 85 ms lumps: every packet
//! waited up to 85 ms on the host and they left in bursts of eight or nine. The client then had
//! to buffer ~100 ms to ride the bursts. Measured: max packet gap 86–92 ms on every session;
//! `-avioflags direct`, `-blocksize` and a WAV header (same demuxer packet size) change nothing.
//! With this encoder: 14–23 ms, and the client queue went from 34–134 ms to 12–34 ms.
//!
//! [`RtpAudioSink`] takes the capture's PCM as a [`Write`] sink and sends each packet the moment
//! its samples are in:
//! - [`Codec::Opus`]: libopus with the settings ffmpeg used (restricted-lowdelay, VBR,
//!   complexity 10, 10 ms frames), RFC 7587 RTP on payload type 97 — every receiver unchanged.
//!   5.1 / 7.1: the same settings as a multistream packet (`opus_ms.rs`), kept within one
//!   datagram ([`MAX_SURROUND_PAYLOAD`]).
//! - [`Codec::L16`]: 16-bit big-endian PCM (RFC 3551 L16) on payload type 98, 5 ms packets
//!   (960 B: under the 1200 B the video packets use) — `AudioQuality::Raw`.
//!
//! Lifetime: the sink belongs to one stream generation (`ProcEpoch`). A re-stream or teardown
//! drains the session's processes and bumps the epoch; the next write then fails, which ends
//! the capture thread exactly as ffmpeg's broken pipe used to.
//!
//! One stream can change its channels while it runs (the host's output went from stereo to 5.1):
//! the sinks of one [`StreamLink`] follow each other. A new one ends the one before and jumps the
//! sequence number, which every client takes as a new stream (pulsar-core `AudioRepair`: more than
//! 64 ahead), so a client that had settled on stereo looks at the channels again.

use pulsar_core::audio::{AudioQuality, ChannelLayout, L16_PAYLOAD_TYPE, OPUS_PAYLOAD_TYPE};
use std::io::{self, Write};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};

use super::opus_ms::MsEncoder;

/// Sample rate (`pulsar_core::audio::SAMPLE_RATE`).
const RATE: u32 = 48_000;
#[cfg(test)]
const CHANNELS: usize = 2;
const RTP_HEADER: usize = 12;
/// Largest payload we build (an L16 packet is 960 B; Opus at 320 kb/s × 10 ms ≈ 400 B).
const MAX_PAYLOAD: usize = 1500;
/// Largest multistream payload: the packet stays within the size every media datagram has, on any
/// path (7.1 at 640 kb/s averages 800 B, but the bitrate varies).
const MAX_SURROUND_PAYLOAD: usize = pulsar_core::service::media::RTP_MAX_PACKET - RTP_HEADER;
/// How far the sequence number jumps when a stream changes its channels (see the module docs).
const NEW_STREAM_JUMP: u16 = 0x4000;

/// What the sink sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Codec {
	/// Opus at this bitrate (bits/s), 10 ms frames.
	Opus { bitrate: u32 },
	/// Uncompressed 16-bit PCM, 5 ms packets.
	L16,
}

impl Codec {
	/// The stereo codec for a requested quality.
	pub(super) fn for_quality(q: AudioQuality) -> Self {
		Self::for_layout(q, ChannelLayout::Stereo)
	}

	/// The codec for a requested quality in `layout`: uncompressed is stereo only, past that it is
	/// the best Opus (what the clients ask for then, `raw_guard`).
	pub(super) fn for_layout(q: AudioQuality, layout: ChannelLayout) -> Self {
		match q {
			AudioQuality::Raw if layout == ChannelLayout::Stereo => Codec::L16,
			q => Codec::Opus { bitrate: pulsar_core::audio::opus_bitrate_for(layout, q) },
		}
	}

	/// For the log.
	pub(super) fn name(self) -> &'static str {
		match self {
			Codec::Opus { .. } => "in-process Opus",
			Codec::L16 => "in-process raw PCM (L16)",
		}
	}

	/// Frames (per channel) in one packet.
	fn frame(self) -> usize {
		match self {
			Codec::Opus { .. } => RATE as usize / 100,
			Codec::L16 => RATE as usize / 200,
		}
	}
}

/// Ten unpredictable bytes from std (`RandomState` is seeded per process + instance).
fn random_bytes() -> [u8; 10] {
	use std::hash::{BuildHasher, Hasher};
	let word = || {
		let mut h = std::collections::hash_map::RandomState::new().build_hasher();
		h.write_u128(
			std::time::SystemTime::now()
				.duration_since(std::time::UNIX_EPOCH)
				.map(|d| d.as_nanos())
				.unwrap_or(0),
		);
		h.finish().to_le_bytes()
	};
	let (a, b) = (word(), word());
	let mut out = [0u8; 10];
	out[..8].copy_from_slice(&a);
	out[8..].copy_from_slice(&b[..2]);
	out
}

/// Where an `rtp://host:port` destination (the form the ffmpeg path takes) points.
pub(super) fn rtp_dest(dest: &str) -> Option<SocketAddr> {
	dest.strip_prefix("rtp://")?.split('?').next()?.parse().ok()
}

/// Where a stream's RTP numbering stands, and which of its sinks may send.
struct LinkState {
	/// Counts the stream's sinks; only the newest sends.
	sink: u64,
	/// Packets left since the last jump: a sink that never sent needs none after it.
	sent: bool,
	seq: u16,
	ts: u32,
}

/// The one RTP stream that sinks with different channels follow each other on.
#[derive(Clone)]
pub(super) struct StreamLink(Arc<Mutex<LinkState>>);

impl StreamLink {
	/// Random starting sequence and timestamp, as RFC 3550 asks (and ffmpeg did).
	pub(super) fn new() -> Self {
		let r = random_bytes();
		Self(Arc::new(Mutex::new(LinkState {
			sink: 0,
			sent: false,
			seq: u16::from_be_bytes([r[0], r[1]]),
			ts: u32::from_be_bytes([r[2], r[3], r[4], r[5]]),
		})))
	}

	fn lock(&self) -> MutexGuard<'_, LinkState> {
		self.0.lock().unwrap_or_else(|e| e.into_inner())
	}

	/// End the stream's sink: its next write fails, which ends its captures.
	pub(super) fn end(&self) {
		self.take_over();
	}

	/// The next sink's number; the one before it cannot send any more.
	fn take_over(&self) -> u64 {
		let mut st = self.lock();
		st.sink += 1;
		// Once per change, however many captures were tried for it: four jumps are a full circle.
		if std::mem::take(&mut st.sent) {
			st.seq = st.seq.wrapping_add(NEW_STREAM_JUMP);
		}
		st.sink
	}
}

enum Encoder {
	Stereo(opus::Encoder),
	Surround(MsEncoder),
	L16,
}

/// 48 kHz interleaved f32le PCM in (FL FR [FC LFE BL BR [SL SR]]), one RTP datagram per packet out.
pub(super) struct RtpAudioSink {
	enc: Encoder,
	payload_type: u8,
	/// Interleaved samples per packet, all channels.
	block: usize,
	/// Frames per packet.
	frame: usize,
	sock: UdpSocket,
	dest: SocketAddr,
	/// PCM bytes not yet making up a whole packet.
	pending: Vec<u8>,
	samples: Vec<f32>,
	packet: Vec<u8>,
	link: StreamLink,
	/// Our number on `link`.
	number: u64,
	ssrc: u32,
	marker: bool,
	epoch: crate::process::ProcEpoch,
	born: u64,
	pub(super) packets: u64,
	/// Keeps the captured mix under full scale (see pulsar_core::audio::Limiter).
	limiter: pulsar_core::audio::Limiter,
}

impl RtpAudioSink {
	/// A stereo sink for the stream generation `epoch` is at right now.
	pub(super) fn new(dest: SocketAddr, codec: Codec, epoch: crate::process::ProcEpoch) -> Result<Self, String> {
		Self::on_link(dest, codec, ChannelLayout::Stereo, epoch, &StreamLink::new())
	}

	/// A sink for `layout` that goes on with `link`'s stream (and ends the sink before it).
	pub(super) fn on_link(
		dest: SocketAddr,
		codec: Codec,
		layout: ChannelLayout,
		epoch: crate::process::ProcEpoch,
		link: &StreamLink,
	) -> Result<Self, String> {
		let channels = usize::from(layout.channels());
		let enc = match codec {
			Codec::Opus { bitrate } if layout == ChannelLayout::Stereo => {
				let mut enc = opus::Encoder::new(RATE, opus::Channels::Stereo, opus::Application::LowDelay)
					.map_err(|e| format!("opus encoder: {e}"))?;
				enc.set_bitrate(opus::Bitrate::Bits(bitrate as i32))
					.map_err(|e| format!("opus bitrate: {e}"))?;
				let _ = enc.set_vbr(true);
				let _ = enc.set_complexity(10);
				Encoder::Stereo(enc)
			}
			Codec::Opus { bitrate } => Encoder::Surround(MsEncoder::new(layout, bitrate)?),
			Codec::L16 if layout != ChannelLayout::Stereo => return Err("uncompressed audio is stereo only".into()),
			Codec::L16 => Encoder::L16,
		};
		let bind: SocketAddr = if dest.is_ipv6() {
			"[::]:0".parse().unwrap()
		} else {
			"0.0.0.0:0".parse().unwrap()
		};
		let sock = UdpSocket::bind(bind).map_err(|e| format!("audio rtp socket: {e}"))?;
		let r = random_bytes();
		let born = epoch.load(Ordering::SeqCst);
		let frame = codec.frame();
		let block = frame * channels;
		let max_payload = if matches!(enc, Encoder::Surround(_)) { MAX_SURROUND_PAYLOAD } else { MAX_PAYLOAD };
		Ok(Self {
			payload_type: if matches!(enc, Encoder::L16) { L16_PAYLOAD_TYPE } else { OPUS_PAYLOAD_TYPE },
			enc,
			block,
			frame,
			sock,
			dest,
			pending: Vec::with_capacity(block * 4 * 2),
			samples: vec![0.0; block],
			packet: vec![0; RTP_HEADER + max_payload],
			number: link.take_over(),
			link: link.clone(),
			ssrc: u32::from_be_bytes([r[6], r[7], r[8], r[9]]),
			marker: true,
			epoch,
			born,
			packets: 0,
			limiter: pulsar_core::audio::Limiter::new(channels, RATE),
		})
	}

	/// The sink belongs to the generation `born`, which its maker has worked for all along: one
	/// that ended while the capture was being set up must not leave a sink in the next.
	#[cfg_attr(not(windows), allow(dead_code))]
	pub(super) fn of_generation(mut self, born: u64) -> Self {
		self.born = born;
		self
	}

	/// The stream generation moved on (re-stream / teardown), or another sink took this stream
	/// over: every capture feeding this sink must stop.
	pub(super) fn retired(&self) -> bool {
		self.epoch.load(Ordering::SeqCst) != self.born || self.link.lock().sink != self.number
	}

	fn send_packet(&mut self) -> io::Result<()> {
		let n = match &mut self.enc {
			Encoder::Stereo(enc) => enc
				.encode_float(&self.samples, &mut self.packet[RTP_HEADER..])
				.map_err(|e| io::Error::other(format!("opus encode: {e}")))?,
			Encoder::Surround(enc) => {
				enc.encode(&self.samples, &mut self.packet[RTP_HEADER..]).map_err(io::Error::other)?
			}
			Encoder::L16 => {
				for (out, &x) in self.packet[RTP_HEADER..].chunks_exact_mut(2).zip(&self.samples) {
					let v = (x.clamp(-1.0, 1.0) * 32767.0).round() as i16;
					out.copy_from_slice(&v.to_be_bytes());
				}
				self.samples.len() * 2
			}
		};
		// Held across the send: a sink that is taken over sends nothing after its successor.
		let mut link = self.link.lock();
		if link.sink != self.number {
			return Err(io::Error::new(io::ErrorKind::BrokenPipe, "audio stream taken over"));
		}
		let h = &mut self.packet[..RTP_HEADER];
		h[0] = 0x80; // V=2, no padding / extension / CSRCs
		h[1] = self.payload_type | if self.marker { 0x80 } else { 0 };
		h[2..4].copy_from_slice(&link.seq.to_be_bytes());
		h[4..8].copy_from_slice(&link.ts.to_be_bytes());
		h[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
		// A send error (nobody listening yet, a transient ICMP) costs one packet; the stream
		// goes on, as it did with ffmpeg.
		let _ = self.sock.send_to(&self.packet[..RTP_HEADER + n], self.dest);
		link.sent = true;
		link.seq = link.seq.wrapping_add(1);
		link.ts = link.ts.wrapping_add(self.frame as u32);
		drop(link);
		self.marker = false;
		self.packets += 1;
		Ok(())
	}
}

impl Write for RtpAudioSink {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		if self.retired() {
			// The session re-streamed or ended: stop the capture (its next write fails).
			return Err(io::Error::new(io::ErrorKind::BrokenPipe, "audio stream retired"));
		}
		self.pending.extend_from_slice(buf);
		let packet_bytes = self.block * 4;
		let mut off = 0;
		while self.pending.len() - off >= packet_bytes {
			for (dst, b) in self
				.samples
				.iter_mut()
				.zip(self.pending[off..off + packet_bytes].chunks_exact(4))
			{
				*dst = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
			}
			self.limiter.process(&mut self.samples);
			off += packet_bytes;
			self.send_packet()?;
		}
		self.pending.drain(..off);
		Ok(buf.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

#[cfg(test)]
pub(super) mod tests {
	use super::super::remix::{Converted, Speakers, SurroundConverter};
	use super::*;
	use std::sync::atomic::AtomicU64;
	use std::sync::Arc;

	fn tone(frames: usize) -> Vec<u8> {
		let mut out = Vec::with_capacity(frames * CHANNELS * 4);
		for i in 0..frames {
			let v = (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / RATE as f32).sin() * 0.5;
			for _ in 0..CHANNELS {
				out.extend_from_slice(&v.to_le_bytes());
			}
		}
		out
	}

	fn receiver() -> UdpSocket {
		let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
		rx.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
		rx
	}

	#[test]
	fn rtp_dest_parses_the_ffmpeg_form() {
		assert_eq!(rtp_dest("rtp://127.0.0.1:5004"), Some("127.0.0.1:5004".parse().unwrap()));
		assert_eq!(rtp_dest("rtp://10.0.0.2:6000?pkt_size=1200"), Some("10.0.0.2:6000".parse().unwrap()));
		assert_eq!(rtp_dest("udp://127.0.0.1:5004"), None);
	}

	#[test]
	fn quality_picks_the_codec() {
		assert_eq!(Codec::for_quality(AudioQuality::Standard), Codec::Opus { bitrate: 128_000 });
		assert_eq!(Codec::for_quality(AudioQuality::High), Codec::Opus { bitrate: 320_000 });
		assert_eq!(Codec::for_quality(AudioQuality::Raw), Codec::L16);
	}

	#[test]
	fn every_10ms_of_pcm_leaves_as_one_rtp_opus_packet() {
		let rx = receiver();
		let epoch: crate::process::ProcEpoch = Arc::new(AtomicU64::new(7));
		let mut sink =
			RtpAudioSink::new(rx.local_addr().unwrap(), Codec::Opus { bitrate: 128_000 }, epoch.clone()).unwrap();
		// Odd-sized writes, like WASAPI packets that don't line up with 10 ms.
		let frame = RATE as usize / 100;
		let pcm = tone(frame * 5);
		for chunk in pcm.chunks(1000) {
			sink.write_all(chunk).unwrap();
		}
		assert_eq!(sink.packets, 5);
		let mut dec = opus::Decoder::new(RATE, opus::Channels::Stereo).unwrap();
		let mut buf = [0u8; 2048];
		let mut pcm_out = vec![0f32; frame * CHANNELS];
		let mut last: Option<(u16, u32)> = None;
		for i in 0..5 {
			let n = rx.recv(&mut buf).unwrap();
			let (seq, payload) = crate::native_audio::rtp_opus(&buf[..n]).expect("valid RTP/Opus");
			assert_eq!(buf[1] & 0x7f, OPUS_PAYLOAD_TYPE);
			assert_eq!(buf[1] & 0x80 != 0, i == 0, "marker on the first packet only");
			let ts = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
			if let Some((s, t)) = last {
				assert_eq!(seq, s.wrapping_add(1));
				assert_eq!(ts, t.wrapping_add(frame as u32));
			}
			last = Some((seq, ts));
			assert_eq!(dec.decode_float(payload, &mut pcm_out, false).unwrap(), frame);
		}
		// A re-stream / teardown (epoch bump) stops the capture through its next write.
		epoch.fetch_add(1, Ordering::SeqCst);
		assert_eq!(sink.write(&pcm[..64]).unwrap_err().kind(), io::ErrorKind::BrokenPipe);
	}

	#[test]
	fn raw_sends_5ms_l16_packets_that_carry_the_samples() {
		let rx = receiver();
		let epoch: crate::process::ProcEpoch = Arc::new(AtomicU64::new(0));
		let mut sink = RtpAudioSink::new(rx.local_addr().unwrap(), Codec::L16, epoch).unwrap();
		let frame = RATE as usize / 200;
		let pcm = tone(frame * 3);
		sink.write_all(&pcm).unwrap();
		assert_eq!(sink.packets, 3);
		let mut buf = [0u8; 2048];
		let n = rx.recv(&mut buf).unwrap();
		assert_eq!(n, RTP_HEADER + frame * CHANNELS * 2, "960 B of PCM per packet");
		assert_eq!(buf[1] & 0x7f, L16_PAYLOAD_TYPE);
		// The limiter delays the audio by its look-ahead: sample 10 of the SECOND packet
		// (left) is input frame `frame + 10 - delay`, within one 16-bit step (the tone is
		// under the limiter's ceiling).
		let delay = pulsar_core::audio::Limiter::new(CHANNELS, RATE).latency_frames();
		let n = rx.recv(&mut buf).unwrap();
		assert_eq!(n, RTP_HEADER + frame * CHANNELS * 2);
		let src = (frame + 10 - delay) * CHANNELS * 4;
		let want = f32::from_le_bytes(pcm[src..src + 4].try_into().unwrap());
		let off = RTP_HEADER + 10 * CHANNELS * 2;
		let got = i16::from_be_bytes([buf[off], buf[off + 1]]) as f32 / 32767.0;
		assert!((got - want).abs() < 1.0 / 32767.0 + 1e-6, "{got} vs {want}");
	}

	/// 100 Hz steps: each tone fits a 10 ms frame a whole number of times. In the capture's order
	/// (FL FR FC LFE BL BR SL SR), every channel its own level too.
	pub const TONES: [(f32, f32); 8] = [
		(400.0, 0.50),
		(700.0, 0.40),
		(1100.0, 0.32),
		(100.0, 0.45),
		(1700.0, 0.25),
		(2300.0, 0.20),
		(3100.0, 0.16),
		(4300.0, 0.12),
	];
	/// Where each of them comes out of the PS5's sound port (L R C LFE Ls Rs Lb Rb).
	const PORT_51: [usize; 6] = [0, 1, 2, 3, 4, 5];
	const PORT_71: [usize; 8] = [0, 1, 2, 3, 6, 7, 4, 5];

	/// `frames` frames of [`TONES`] from frame `at` on, in `channels` channels.
	pub fn tones(at: usize, frames: usize, channels: usize) -> Vec<u8> {
		(at..at + frames)
			.flat_map(|i| {
				TONES[..channels].iter().flat_map(move |(f, level)| {
					let phase = (i as f64 * f64::from(*f) / f64::from(RATE)).fract();
					((phase * std::f64::consts::TAU).sin() as f32 * level).to_le_bytes()
				})
			})
			.collect()
	}

	/// Amplitude of `freq` in channel `c` of interleaved 16-bit frames.
	pub fn level(pcm: &[i16], channels: usize, c: usize, freq: f32) -> f32 {
		let x: Vec<f64> = pcm.iter().skip(c).step_by(channels).map(|v| f64::from(*v) / 32768.0).collect();
		let w = std::f64::consts::TAU * f64::from(freq) / f64::from(RATE);
		let (re, im) = x.iter().enumerate().fold((0.0, 0.0), |(re, im), (i, v)| {
			(re + v * (w * i as f64).cos(), im + v * (w * i as f64).sin())
		});
		(2.0 * (re * re + im * im).sqrt() / x.len() as f64) as f32
	}

	pub fn db(a: f32, b: f32) -> f32 {
		20.0 * (a.max(1e-9) / b).log10()
	}

	fn epoch() -> crate::process::ProcEpoch {
		Arc::new(AtomicU64::new(0))
	}

	fn received(rx: &UdpSocket, packets: u64) -> Vec<Vec<u8>> {
		(0..packets)
			.map(|_| {
				let mut buf = [0u8; 4096];
				let n = rx.recv(&mut buf).unwrap();
				buf[..n].to_vec()
			})
			.collect()
	}

	/// Every tone at its own place and level, nothing of the others there.
	fn check_port(port: &[i16], places: &[usize], what: &str) {
		assert!(port.len() >= 8 * 4800, "{what}: too short");
		for (c, &at) in places.iter().enumerate() {
			let (freq, want) = TONES[c];
			let got = level(port, 8, at, freq);
			let off = if c == 3 { 1.0 } else { 0.5 };
			assert!(db(got, want).abs() < off, "{what}: channel {c} is {:.2} dB off", db(got, want));
			if c == 3 {
				// The LFE stream codes only its lowest band, coarsely: its own tone leaves -25 dB
				// above it. `a_single_channel_reaches_no_other` shows that nothing comes in.
				continue;
			}
			for (o, &(other, loud)) in TONES[..places.len()].iter().enumerate().filter(|(o, _)| *o != c) {
				let leak = db(level(port, 8, at, other), loud);
				assert!(leak < -35.0, "{what}: channel {o} is in channel {c} at {leak:.1} dB");
			}
		}
		for at in (0..8).filter(|at| !places.contains(at)) {
			assert!(port.iter().skip(at).step_by(8).all(|v| *v == 0), "{what}: slot {at} is not silent");
		}
	}

	#[test]
	fn surround_reaches_the_ps5_decoder_channel_by_channel() {
		for (layout, places) in [(ChannelLayout::Surround51, &PORT_51[..]), (ChannelLayout::Surround71, &PORT_71[..])] {
			for quality in [AudioQuality::Standard, AudioQuality::High, AudioQuality::Raw] {
				let what = format!("{layout:?} {quality:?}");
				let channels = usize::from(layout.channels());
				let rx = receiver();
				let codec = Codec::for_layout(quality, layout);
				let mut sink =
					RtpAudioSink::on_link(rx.local_addr().unwrap(), codec, layout, epoch(), &StreamLink::new()).unwrap();
				let mut dec = super::super::opus_ms::ps5::Surround::new(channels);
				let mut port = Vec::new();
				let mut last: Option<(u16, u32)> = None;
				let mut bytes = 0;
				for block in 0..100 {
					// Not in step with the 10 ms packets, and ending inside a sample.
					let pcm = tones(block * 480, 480, channels);
					let (a, b) = pcm.split_at(1001);
					sink.write_all(a).unwrap();
					sink.write_all(b).unwrap();
					let pkt = received(&rx, 1).remove(0);
					let (seq, payload) = crate::native_audio::rtp_opus(&pkt).expect("valid RTP/Opus");
					assert_eq!(pkt[1] & 0x7f, OPUS_PAYLOAD_TYPE, "{what}: Opus even when uncompressed was asked");
					let ts = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
					if let Some((s, t)) = last {
						assert_eq!((seq, ts), (s.wrapping_add(1), t.wrapping_add(480)));
					}
					last = Some((seq, ts));
					bytes += payload.len();
					let had = port.len();
					let kind = dec.decode(payload, false, &mut port);
					assert_eq!(kind, super::super::opus_ms::ps5::Decoded::Port);
					assert_eq!(port.len() - had, 480 * 8, "{what}: 10 ms");
				}
				assert_eq!((sink.packets, dec.multistream), (100, 100), "{what}");
				let bitrate = match codec {
					Codec::Opus { bitrate } => bitrate as usize,
					Codec::L16 => unreachable!(),
				};
				assert!(bytes * 8 < bitrate * 5 / 4, "{what}: {} kb/s", bytes * 8 / 1000);
				check_port(&port[port.len() / 2..], places, &what);
			}
		}
	}

	#[test]
	fn stereo_comes_out_in_order_and_at_level() {
		for quality in [AudioQuality::Standard, AudioQuality::High] {
			let rx = receiver();
			let mut sink = RtpAudioSink::new(rx.local_addr().unwrap(), Codec::for_quality(quality), epoch()).unwrap();
			// The decoder of the desktop app and the PS5; the phones' MediaCodec takes the same stream.
			let mut dec = opus::Decoder::new(RATE, opus::Channels::Stereo).unwrap();
			let mut pcm = Vec::new();
			for block in 0..100 {
				sink.write_all(&tones(block * 480, 480, 2)).unwrap();
				let pkt = received(&rx, 1).remove(0);
				let mut out = [0i16; 960];
				let (_, payload) = crate::native_audio::rtp_opus(&pkt).unwrap();
				assert_eq!(dec.decode(payload, &mut out, false).unwrap(), 480);
				pcm.extend_from_slice(&out);
			}
			let late = &pcm[pcm.len() / 2..];
			for c in 0..2 {
				assert!(db(level(late, 2, c, TONES[c].0), TONES[c].1).abs() < 0.5);
				assert!(db(level(late, 2, c, TONES[1 - c].0), TONES[1 - c].1) < -35.0);
			}
		}
	}

	/// One channel at a time: it comes out in its place alone.
	#[test]
	fn a_single_channel_reaches_no_other() {
		for (layout, places) in [(ChannelLayout::Surround51, &PORT_51[..]), (ChannelLayout::Surround71, &PORT_71[..])] {
			let channels = usize::from(layout.channels());
			for (c, &at) in places.iter().enumerate() {
				let rx = receiver();
				let codec = Codec::for_layout(AudioQuality::Standard, layout);
				let mut sink =
					RtpAudioSink::on_link(rx.local_addr().unwrap(), codec, layout, epoch(), &StreamLink::new()).unwrap();
				let mut dec = super::super::opus_ms::ps5::Surround::new(channels);
				let mut port = Vec::new();
				for block in 0..60 {
					let mut pcm = tones(block * 480, 480, channels);
					for (i, s) in pcm.chunks_exact_mut(4).enumerate() {
						if i % channels != c {
							s.fill(0);
						}
					}
					sink.write_all(&pcm).unwrap();
					let pkt = received(&rx, 1).remove(0);
					dec.decode(crate::native_audio::rtp_opus(&pkt).unwrap().1, false, &mut port);
				}
				let peak = |slot: usize| {
					port[port.len() / 2..].iter().skip(slot).step_by(8).map(|v| f32::from(v.unsigned_abs()) / 32768.0).fold(0.0, f32::max)
				};
				for slot in 0..8 {
					let d = db(peak(slot), TONES[c].1);
					assert!(if slot == at { d.abs() < 2.0 } else { d < -90.0 }, "{layout:?}: channel {c} in slot {slot} at {d:.1} dB");
				}
			}
		}
	}

	/// Every channel full of loud noise, the most the encoder can want: still one datagram of the
	/// size every media packet has.
	#[test]
	fn the_loudest_surround_packet_fits_a_datagram() {
		for layout in [ChannelLayout::Surround51, ChannelLayout::Surround71] {
			let channels = usize::from(layout.channels());
			let rx = receiver();
			let codec = Codec::for_layout(AudioQuality::High, layout);
			let mut sink =
				RtpAudioSink::on_link(rx.local_addr().unwrap(), codec, layout, epoch(), &StreamLink::new()).unwrap();
			let mut dec = super::super::opus_ms::ps5::Surround::new(channels);
			let mut seed = 0x1234_5678u32;
			let mut biggest = 0;
			for block in 0..200 {
				// Bursts: silence every now and then makes the next packet a big one.
				let loud = block % 20 != 0;
				let pcm: Vec<u8> = (0..480 * channels)
					.flat_map(|_| {
						seed ^= seed << 13;
						seed ^= seed >> 17;
						seed ^= seed << 5;
						let v = if loud { seed as f32 / u32::MAX as f32 * 1.8 - 0.9 } else { 0.0 };
						v.to_le_bytes()
					})
					.collect();
				sink.write_all(&pcm).unwrap();
				let pkt = received(&rx, 1).remove(0);
				biggest = biggest.max(pkt.len());
				let mut out = Vec::new();
				let (_, payload) = crate::native_audio::rtp_opus(&pkt).unwrap();
				dec.decode(payload, false, &mut out);
				assert_eq!(out.len(), 480 * 8);
			}
			println!("{layout:?}: biggest packet {biggest} B");
			assert!(biggest <= pulsar_core::service::media::RTP_MAX_PACKET, "{layout:?}: {biggest} B");
			assert_eq!(dec.multistream, 200);
		}
	}

	/// The host's output goes from stereo to surround and back in one stream, through the client's
	/// real repair stage and the PS5's decoder, which has settled on stereo by then.
	#[test]
	fn a_running_stream_changes_its_channels() {
		use super::super::opus_ms::ps5::{Decoded, Surround};
		use pulsar_core::audio::{AudioRepair, Repaired};
		for (layout, places) in [(ChannelLayout::Surround51, &PORT_51[..]), (ChannelLayout::Surround71, &PORT_71[..])] {
			let channels = usize::from(layout.channels());
			let rx = receiver();
			let link = StreamLink::new();
			let ep = epoch();
			let open = |l: ChannelLayout| {
				let codec = Codec::for_layout(AudioQuality::High, l);
				RtpAudioSink::on_link(rx.local_addr().unwrap(), codec, l, ep.clone(), &link).unwrap()
			};
			let mut repair = AudioRepair::new();
			let mut dec = Surround::new(channels);
			let mut old: Option<RtpAudioSink> = None;
			for (part, l) in [ChannelLayout::Stereo, layout, ChannelLayout::Stereo, layout].into_iter().enumerate() {
				let mut sink = open(l);
				if let Some(mut old) = old.take() {
					assert!(old.retired());
					assert!(old.write_all(&tones(0, 480, 2)).is_err(), "the sink before must not send");
				}
				let n = usize::from(l.channels());
				let (mut kinds, mut port, mut restarts, mut restart) = (Vec::new(), Vec::new(), 0, false);
				for block in 0..60 {
					sink.write_all(&tones(block * 480, 480, n)).unwrap();
					let now = std::time::Instant::now();
					repair.push(received(&rx, 1).remove(0), now);
					while let Some(r) = repair.pop(now, std::time::Duration::from_millis(20)) {
						let pkt = match r {
							Repaired::Packet(rtp) => rtp,
							Repaired::Restart => {
								(restart, restarts) = (true, restarts + 1);
								continue;
							}
							Repaired::Lost(n) => panic!("{n} packets lost"),
						};
						let restart = std::mem::take(&mut restart);
						let (_, payload) = crate::native_audio::rtp_opus(&pkt).unwrap();
						kinds.push(dec.decode(payload, restart, &mut port));
					}
				}
				assert_eq!(kinds.len(), 60);
				assert_eq!(restarts, u32::from(part > 0), "part {part}: each change is a new stream for the client");
				if l == ChannelLayout::Stereo {
					assert_eq!(kinds.last(), Some(&Decoded::Stereo), "part {part}: settled on stereo");
				} else {
					assert!(kinds.iter().all(|k| *k == Decoded::Port), "part {part}: surround from the first packet");
					check_port(&port[port.len() / 2..], places, &format!("part {part}"));
				}
				old = Some(sink);
			}
			link.end();
			assert!(old.unwrap().write_all(&tones(0, 480, channels)).is_err(), "an ended stream sends nothing");
		}
	}

	/// However many captures fail before one runs, the client sees one new stream.
	#[test]
	fn failed_captures_do_not_undo_the_jump() {
		use pulsar_core::audio::{AudioRepair, Repaired};
		for failed in 0..9 {
			let rx = receiver();
			let link = StreamLink::new();
			let ep = epoch();
			let open = || {
				let codec = Codec::for_quality(AudioQuality::High);
				RtpAudioSink::on_link(rx.local_addr().unwrap(), codec, ChannelLayout::Stereo, ep.clone(), &link).unwrap()
			};
			let mut repair = AudioRepair::new();
			let mut restarts = 0;
			let mut play = |sink: &mut RtpAudioSink| {
				for block in 0..5 {
					sink.write_all(&tones(block * 480, 480, 2)).unwrap();
					let now = std::time::Instant::now();
					repair.push(received(&rx, 1).remove(0), now);
					while let Some(r) = repair.pop(now, std::time::Duration::from_millis(20)) {
						restarts += u32::from(r == Repaired::Restart);
					}
				}
			};
			play(&mut open());
			for _ in 0..failed {
				let _ = open();
			}
			play(&mut open());
			assert_eq!(restarts, 1, "{failed} failed captures in between");
		}
	}

	/// A capture set up for a stream that ended meanwhile sends nothing into the next one.
	#[test]
	fn a_sink_of_an_ended_generation_is_retired() {
		let rx = receiver();
		let ep = epoch();
		let born = ep.load(Ordering::SeqCst);
		ep.fetch_add(1, Ordering::SeqCst);
		let sink = |ep: &crate::process::ProcEpoch| {
			RtpAudioSink::new(rx.local_addr().unwrap(), Codec::for_quality(AudioQuality::High), ep.clone()).unwrap()
		};
		assert!(!sink(&ep).retired());
		let mut late = sink(&ep).of_generation(born);
		assert!(late.retired() && late.write_all(&tones(0, 480, 2)).is_err());
		assert_eq!(late.packets, 0);
	}

	/// What the PS5 plays without the tone that went in: not louder where packets meet (a click).
	#[test]
	fn packets_join_without_a_click() {
		for (layout, places) in [(ChannelLayout::Surround51, &PORT_51[..]), (ChannelLayout::Surround71, &PORT_71[..])] {
			let channels = usize::from(layout.channels());
			let rx = receiver();
			let codec = Codec::for_layout(AudioQuality::High, layout);
			let mut sink =
				RtpAudioSink::on_link(rx.local_addr().unwrap(), codec, layout, epoch(), &StreamLink::new()).unwrap();
			let mut dec = super::super::opus_ms::ps5::Surround::new(channels);
			let mut port = Vec::new();
			for block in 0..100 {
				sink.write_all(&tones(block * 480, 480, channels)).unwrap();
				dec.decode(crate::native_audio::rtp_opus(&received(&rx, 1).remove(0)).unwrap().1, false, &mut port);
			}
			let late = &port[port.len() / 2..];
			for (c, &at) in places.iter().enumerate().filter(|(c, _)| *c != 3) {
				let (freq, loud) = TONES[c];
				let x: Vec<f64> = late.iter().skip(at).step_by(8).map(|v| f64::from(*v) / 32768.0).collect();
				let w = std::f64::consts::TAU * f64::from(freq) / f64::from(RATE);
				let sum = |f: fn(f64) -> f64| x.iter().enumerate().map(|(i, v)| v * f(w * i as f64)).sum::<f64>();
				let (re, im) = (2.0 * sum(f64::cos) / x.len() as f64, 2.0 * sum(f64::sin) / x.len() as f64);
				// What is not the tone, by its place in the packet (24 parts of 20 samples).
				let mut parts = [0f64; 24];
				for (i, v) in x.iter().enumerate() {
					let off = v - re * (w * i as f64).cos() - im * (w * i as f64).sin();
					parts[i % 480 / 20] += off * off / (x.len() / 24) as f64;
				}
				let edge = parts[0].max(parts[23]);
				let inside = parts[1..23].iter().sum::<f64>() / 22.0;
				println!(
					"{layout:?} channel {c}: edge {:.1} dB, inside {:.1} dB",
					db(edge.sqrt() as f32, loud),
					db(inside.sqrt() as f32, loud)
				);
				// What Opus itself adds moves a little with the CPU: on one x86-64 machine the edge was
				// 7.6 dB over the inside, but 43 dB below the tone. A click is far above that.
				assert!(
					edge < inside * 4.0 || db(edge.sqrt() as f32, loud) < -40.0,
					"{layout:?} channel {c}: louder where packets meet"
				);
				assert!(db(inside.sqrt() as f32, loud) < -30.0, "{layout:?} channel {c}");
			}
		}
	}

	/// The output has `from`, the client asked for stereo: the capture's way into the encoder.
	fn downmix(from: Speakers, sink: &mut RtpAudioSink) -> Converted<&mut RtpAudioSink> {
		Converted::new(SurroundConverter::new(from, true, RATE, ChannelLayout::Stereo), sink)
	}

	/// Every channel of a wide output reaches a stereo client on its side and at its level.
	#[test]
	fn a_wide_output_reaches_a_stereo_client_at_level() {
		const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
		let layouts: [(Speakers, &[(f32, f32)]); 4] = [
			(Speakers::new(4, 0), &[(1., 0.), (0., 1.), (H, 0.), (0., H)]),
			(Speakers::new(6, 0x3f), &[(1., 0.), (0., 1.), (H, H), (0., 0.), (H, 0.), (0., H)]),
			(Speakers::new(6, 0x60f), &[(1., 0.), (0., 1.), (H, H), (0., 0.), (H, 0.), (0., H)]),
			(Speakers::new(8, 0x63f), &[(1., 0.), (0., 1.), (H, H), (0., 0.), (H, 0.), (0., H), (H, 0.), (0., H)]),
		];
		for (from, gains) in layouts {
			for quality in [AudioQuality::Standard, AudioQuality::High, AudioQuality::Raw] {
				let n = usize::from(from.channels);
				let rx = receiver();
				let mut sink = RtpAudioSink::new(rx.local_addr().unwrap(), Codec::for_quality(quality), epoch()).unwrap();
				let mut dec = opus::Decoder::new(RATE, opus::Channels::Stereo).unwrap();
				let mut pcm: Vec<i16> = Vec::new();
				for block in 0..100 {
					// Half level: all tones together stay under the limiter's ceiling.
					let half: Vec<u8> = tones(block * 480, 480, n)
						.chunks_exact(4)
						.flat_map(|b| (f32::from_le_bytes(b.try_into().unwrap()) / 2.0).to_le_bytes())
						.collect();
					let had = sink.packets;
					downmix(from, &mut sink).write_all(&half).unwrap();
					for pkt in received(&rx, sink.packets - had) {
						if quality == AudioQuality::Raw {
							pcm.extend(pkt[RTP_HEADER..].chunks_exact(2).map(|b| i16::from_be_bytes([b[0], b[1]])));
						} else {
							let mut out = [0i16; 960];
							let (_, payload) = crate::native_audio::rtp_opus(&pkt).unwrap();
							assert_eq!(dec.decode(payload, &mut out, false).unwrap(), 480);
							pcm.extend_from_slice(&out);
						}
					}
				}
				let late = &pcm[pcm.len() / 2..];
				for (c, &(left, right)) in gains.iter().enumerate() {
					let (freq, loud) = TONES[c];
					for (side, gain) in [(0, left), (1, right)] {
						let got = level(late, 2, side, freq);
						let what = format!("{from:?} {quality:?}: channel {c} on side {side}");
						if gain == 0.0 {
							assert!(db(got, loud / 2.0) < -35.0, "{what}: {:.1} dB", db(got, loud / 2.0));
						} else {
							let off = db(got, loud / 2.0 * gain);
							assert!(off.abs() < 0.5, "{what}: {off:.2} dB off");
						}
					}
				}
			}
		}
	}

	/// Plain stereo sound on a wide output: the client gets the very packets a stereo output gives.
	#[test]
	fn stereo_on_a_wide_output_is_the_same_stream() {
		for quality in [AudioQuality::Standard, AudioQuality::High, AudioQuality::Raw] {
			let run = |from: Option<Speakers>| -> Vec<Vec<u8>> {
				let rx = receiver();
				let mut sink = RtpAudioSink::new(rx.local_addr().unwrap(), Codec::for_quality(quality), epoch()).unwrap();
				let mut payloads = Vec::new();
				for block in 0..50 {
					let two = tones(block * 480, 480, 2);
					let had = sink.packets;
					match from {
						None => sink.write_all(&two).unwrap(),
						Some(from) => {
							let rest = vec![0; (usize::from(from.channels) - 2) * 4];
							let wide: Vec<u8> = two.chunks_exact(8).flat_map(|f| [f, &rest[..]].concat()).collect();
							downmix(from, &mut sink).write_all(&wide).unwrap();
						}
					}
					payloads.extend(received(&rx, sink.packets - had).into_iter().map(|p| p[RTP_HEADER..].to_vec()));
				}
				payloads
			};
			let stereo = run(None);
			for from in [Speakers::new(4, 0), Speakers::new(6, 0x60f), Speakers::new(8, 0x63f)] {
				assert!(run(Some(from)) == stereo, "{quality:?} {from:?}");
			}
		}
	}

	/// Every channel at full scale adds up to three times that: turned down, not cut off.
	#[test]
	fn a_downmix_past_full_scale_is_limited_cleanly() {
		for channels in [6u16, 8] {
			let rx = receiver();
			let mut sink = RtpAudioSink::new(rx.local_addr().unwrap(), Codec::L16, epoch()).unwrap();
			let mut pcm: Vec<i16> = Vec::new();
			for block in 0..100 {
				let one = tones(block * 480, 480, 1);
				let wide: Vec<u8> = one
					.chunks_exact(4)
					.flat_map(|b| (f32::from_le_bytes(b.try_into().unwrap()) / TONES[0].1).to_le_bytes().repeat(usize::from(channels)))
					.collect();
				downmix(Speakers::new(channels, 0), &mut sink).write_all(&wide).unwrap();
				for pkt in received(&rx, 2) {
					pcm.extend(pkt[RTP_HEADER..].chunks_exact(2).map(|b| i16::from_be_bytes([b[0], b[1]])));
				}
			}
			let ceiling = pulsar_core::audio::Limiter::CEILING;
			let peak = pcm.iter().map(|v| f32::from(v.unsigned_abs()) / 32767.0).fold(0.0, f32::max);
			assert!(peak <= ceiling + 1e-3, "{channels}: peak {peak}");
			let late = &pcm[pcm.len() / 2..];
			let (freq, _) = TONES[0];
			let tone = level(late, 2, 0, freq);
			assert!(db(tone, ceiling).abs() < 0.5, "{channels}: {:.2} dB", db(tone, ceiling));
			for h in 2..10 {
				let d = db(level(late, 2, 0, freq * h as f32), tone);
				assert!(d < -40.0, "{channels}: harmonic {h} at {d:.1} dB");
			}
		}
	}

	/// The output changes under a running stereo stream: the client hears the same level throughout.
	#[test]
	fn a_stereo_stream_follows_the_output() {
		use pulsar_core::audio::{AudioRepair, Repaired};
		let rx = receiver();
		let link = StreamLink::new();
		let ep = epoch();
		let mut repair = AudioRepair::new();
		let mut dec = opus::Decoder::new(RATE, opus::Channels::Stereo).unwrap();
		let mut old: Option<RtpAudioSink> = None;
		for (part, channels) in [2u16, 8, 2, 6, 4, 8, 6, 2].into_iter().enumerate() {
			let codec = Codec::for_quality(AudioQuality::High);
			let mut sink =
				RtpAudioSink::on_link(rx.local_addr().unwrap(), codec, ChannelLayout::Stereo, ep.clone(), &link).unwrap();
			if let Some(mut old) = old.take() {
				assert!(old.write_all(&tones(0, 480, 2)).is_err(), "the capture before must end");
			}
			let (mut pcm, mut restarts) = (Vec::new(), 0);
			for block in 0..60 {
				// Only the front pair plays, as from a stereo program.
				let mut wide = tones(block * 480, 480, usize::from(channels));
				for f in wide.chunks_exact_mut(usize::from(channels) * 4) {
					f[8..].fill(0);
				}
				if channels == 2 {
					sink.write_all(&wide).unwrap();
				} else {
					downmix(Speakers::new(channels, 0), &mut sink).write_all(&wide).unwrap();
				}
				let now = std::time::Instant::now();
				repair.push(received(&rx, 1).remove(0), now);
				while let Some(r) = repair.pop(now, std::time::Duration::from_millis(20)) {
					match r {
						Repaired::Packet(rtp) => {
							let mut out = [0i16; 960];
							let (_, payload) = crate::native_audio::rtp_opus(&rtp).unwrap();
							assert_eq!(dec.decode(payload, &mut out, false).unwrap(), 480);
							pcm.extend_from_slice(&out);
						}
						Repaired::Restart => restarts += 1,
						Repaired::Lost(n) => panic!("{n} packets lost"),
					}
				}
			}
			assert_eq!((pcm.len(), restarts), (60 * 960, u32::from(part > 0)), "part {part}");
			for c in 0..2 {
				let off = db(level(&pcm[pcm.len() / 2..], 2, c, TONES[c].0), TONES[c].1);
				assert!(off.abs() < 0.5, "part {part}, {channels} channels: side {c} is {off:.2} dB off");
			}
			old = Some(sink);
		}
	}

	#[test]
	fn uncompressed_surround_is_refused() {
		let dest = "127.0.0.1:9".parse().unwrap();
		assert!(RtpAudioSink::on_link(dest, Codec::L16, ChannelLayout::Surround51, epoch(), &StreamLink::new()).is_err());
		assert_eq!(
			Codec::for_layout(AudioQuality::Raw, ChannelLayout::Surround71),
			Codec::for_layout(AudioQuality::High, ChannelLayout::Surround71)
		);
	}

	/// The Linux host capture from end to end with a stand-in `pactl` and `parec` (shell scripts
	/// that print an output's channels and play a file): no sound server, no device. It runs
	/// itself again in a process of its own, for the `PATH`.
	#[cfg(target_os = "linux")]
	#[test]
	fn linux_captures_what_the_output_has() {
		const DIR: &str = "PULSAR_TEST_FAKE_PULSE";
		if let Some(dir) = std::env::var_os(DIR) {
			return linux_capture(std::path::Path::new(&dir));
		}
		use std::os::unix::fs::PermissionsExt;
		let dir = std::env::temp_dir().join(format!("pulsar-fake-pulse-{}", std::process::id()));
		std::fs::create_dir_all(&dir).unwrap();
		let script = |name: &str, body: &str| {
			let p = dir.join(name);
			std::fs::write(&p, format!("#!/bin/sh\nd=$(dirname \"$0\")\n{body}\n")).unwrap();
			std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
		};
		script("pactl", "[ -f \"$d/sources\" ] || exit 1\nif [ \"$1\" = info ]; then echo 'Default Sink: out'; else cat \"$d/sources\"; fi");
		script(
			"parec",
			"echo \"$@\" > \"$d/args\"\nfor a in \"$@\"; do case $a in --channels=*) n=${a#--channels=};; esac; done\ncat \"$d/$n.pcm\"\nexec sleep 5",
		);
		for n in [2, 6, 8] {
			std::fs::write(dir.join(format!("{n}.pcm")), tones(0, 48_000, n)).unwrap();
		}
		let me = std::env::current_exe().unwrap();
		let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default());
		let out = std::process::Command::new(me)
			.args(["linux_captures_what_the_output_has", "--nocapture"])
			.env("PATH", path)
			.env(DIR, &dir)
			.output()
			.unwrap();
		let _ = std::fs::remove_dir_all(&dir);
		assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
	}

	#[cfg(target_os = "linux")]
	fn linux_capture(dir: &std::path::Path) {
		use super::super::opus_ms::ps5::{Decoded, Surround};
		use ChannelLayout::{Stereo, Surround51, Surround71};
		// (channels of the default output, asked, channels recorded, sent as)
		for (has, asked, recorded, sent) in [
			(Some(6), Surround51, 6, Surround51),
			(Some(8), Surround71, 8, Surround71),
			(Some(8), Surround51, 8, Surround51),
			(Some(6), Surround71, 6, Surround71),
			(Some(2), Surround51, 2, Stereo),
			(Some(8), Stereo, 2, Stereo),
			(None, Surround71, 2, Stereo), // no pactl
		] {
			let what = format!("output {has:?}, asked {asked:?}");
			match has {
				Some(n) => std::fs::write(
					dir.join("sources"),
					format!("1\tmic\tPipeWire\ts16le 1ch 48000Hz\tIDLE\n2\tout.monitor\tPipeWire\tfloat32le {n}ch 48000Hz\tIDLE\n"),
				)
				.unwrap(),
				None => std::fs::remove_file(dir.join("sources")).unwrap(),
			}
			let rx = receiver();
			let procs = Arc::new(Mutex::new(Vec::new()));
			let ep = epoch();
			let input = pulsar_core::audio::AudioInput::Pulse("@DEFAULT_MONITOR@".into());
			let dest = format!("rtp://{}", rx.local_addr().unwrap());
			assert!(super::super::spawn_pulse_audio_linux(&procs, "no-ffmpeg", &input, &dest, asked, AudioQuality::High, &ep));
			let packets = received(&rx, 90);
			let args = std::fs::read_to_string(dir.join("args")).unwrap();
			assert!(args.contains(&format!("--channels={recorded} ")), "{what}: {args}");
			let mut port = Vec::new();
			let mut dec = Surround::new(if sent == Surround71 { 8 } else { 6 });
			let mut kind = Decoded::Nothing;
			for p in &packets {
				if p == &packets[45] {
					port.clear();
				}
				kind = dec.decode(crate::native_audio::rtp_opus(p).unwrap().1, false, &mut port);
			}
			match (sent, recorded) {
				(Stereo, _) => {
					assert_eq!((kind, dec.multistream), (Decoded::Stereo, 0), "{what}");
					assert!(db(level(&port, 2, 1, TONES[1].0), TONES[1].1).abs() < 0.5, "{what}");
				}
				(Surround51, 6) => check_port(&port, &PORT_51, &what),
				(Surround71, 8) => check_port(&port, &PORT_71, &what),
				// 5.1 on 7.1 speakers: its surround pair is the side pair.
				(Surround71, _) => check_port(&port, &PORT_51, &what),
				(Surround51, _) => {
					for (c, at) in [(4, 4), (5, 5), (6, 4), (7, 5)] {
						let want = TONES[c].1 * if c < 6 { std::f32::consts::FRAC_1_SQRT_2 } else { 1.0 };
						assert!(db(level(&port, 8, at, TONES[c].0), want).abs() < 0.5, "{what}: channel {c}");
					}
				}
			}
			ep.fetch_add(1, Ordering::SeqCst);
			for mut c in procs.lock().unwrap().drain(..) {
				let _ = c.kill();
				let _ = c.wait();
			}
		}
	}
}
