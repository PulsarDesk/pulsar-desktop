//! Multistream Opus (5.1 / 7.1) through the libopus the `opus` crate already links; that crate has
//! no multistream encoder of its own.
//!
//! The layout is Opus mapping family 1 (RFC 7845 5.1.1.2): channels in Vorbis order, streams /
//! coupled streams / mapping as libopus's surround encoder makes them. That is what the clients
//! that ask for surround decode (the PS5 app: `family1_layout` in its `opus.rs`), and what
//! ffmpeg's `-mapping_family 1` meant. `ChannelLayout::opus_mapping()` of pulsar-core is the
//! identity and does NOT describe this stream.

use opusic_sys as ffi;
use pulsar_core::audio::ChannelLayout;

/// Streams, coupled streams and channel mapping of a family 1 stream; `None` for stereo (a plain
/// Opus packet).
pub(super) fn family1(layout: ChannelLayout) -> Option<(u8, u8, &'static [u8])> {
	match layout {
		ChannelLayout::Stereo => None,
		ChannelLayout::Surround51 => Some((4, 2, &[0, 4, 1, 2, 3, 5])),
		ChannelLayout::Surround71 => Some((5, 3, &[0, 6, 1, 2, 3, 4, 5, 7])),
	}
}

/// For each channel of the encoder's input (Vorbis order), its place in the capture's order
/// (FL FR FC LFE BL BR SL SR). 5.1 = FL FC FR RL RR LFE, 7.1 = FL FC FR SL SR RL RR LFE.
pub(super) fn vorbis_order(layout: ChannelLayout) -> &'static [usize] {
	match layout {
		ChannelLayout::Stereo => &[0, 1],
		ChannelLayout::Surround51 => &[0, 2, 1, 4, 5, 3],
		ChannelLayout::Surround71 => &[0, 2, 1, 6, 7, 4, 5, 3],
	}
}

/// A 48 kHz family 1 encoder with the stereo path's settings (restricted low delay, VBR,
/// complexity 10).
pub(super) struct MsEncoder {
	st: *mut ffi::OpusMSEncoder,
	order: &'static [usize],
	vorbis: Vec<f32>,
}

// SAFETY: the state is only touched through `&mut self`; libopus keeps no thread affinity.
unsafe impl Send for MsEncoder {}

impl MsEncoder {
	/// `layout` must be 5.1 or 7.1.
	pub(super) fn new(layout: ChannelLayout, bitrate: u32) -> Result<Self, String> {
		let (streams, coupled, mapping) = family1(layout).ok_or("multistream Opus is for 5.1 and 7.1")?;
		let channels = usize::from(layout.channels());
		let (mut s, mut c, mut err) = (0, 0, 0);
		let mut map = [0u8; 8];
		// SAFETY: every out pointer is valid; `map` has room for `channels` (at most 8) entries.
		let st = unsafe {
			ffi::opus_multistream_surround_encoder_create(
				48_000,
				channels as i32,
				1,
				&mut s,
				&mut c,
				map.as_mut_ptr(),
				ffi::OPUS_APPLICATION_RESTRICTED_LOWDELAY,
				&mut err,
			)
		};
		if st.is_null() || err != ffi::OPUS_OK {
			return Err(format!("multistream opus encoder: error {err}"));
		}
		// Owned from here on: an early return below frees it.
		let enc = Self { st, order: vorbis_order(layout), vorbis: Vec::new() };
		if (s, c, &map[..channels]) != (i32::from(streams), i32::from(coupled), mapping) {
			return Err(format!("libopus made another layout: {s} streams, {c} coupled, {:?}", &map[..channels]));
		}
		for (request, value) in [
			(ffi::OPUS_SET_BITRATE_REQUEST, bitrate as i32),
			(ffi::OPUS_SET_VBR_REQUEST, 1),
			(ffi::OPUS_SET_COMPLEXITY_REQUEST, 10),
		] {
			// SAFETY: these requests take one opus_int32.
			let r = unsafe { ffi::opus_multistream_encoder_ctl(enc.st, request, value) };
			if r != ffi::OPUS_OK {
				return Err(format!("multistream opus setting {request}: error {r}"));
			}
		}
		Ok(enc)
	}

	/// Encode one frame (`pcm`: interleaved, the capture's channel order) into `out`; the packet
	/// never exceeds `out`.
	pub(super) fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> Result<usize, String> {
		let channels = self.order.len();
		self.vorbis.clear();
		for frame in pcm.chunks_exact(channels) {
			self.vorbis.extend(self.order.iter().map(|&at| frame[at]));
		}
		let frames = self.vorbis.len() / channels;
		// SAFETY: `vorbis` holds `frames` whole frames, `out` has `out.len()` bytes.
		let n = unsafe {
			ffi::opus_multistream_encode_float(
				self.st,
				self.vorbis.as_ptr(),
				frames as i32,
				out.as_mut_ptr(),
				out.len() as i32,
			)
		};
		usize::try_from(n).map_err(|_| format!("multistream opus encode: error {n}"))
	}
}

impl Drop for MsEncoder {
	fn drop(&mut self) {
		// SAFETY: made by opus_multistream_surround_encoder_create, freed once.
		unsafe { ffi::opus_multistream_encoder_destroy(self.st) };
	}
}

/// The PS5 app's surround decoder, call for call (`ps5/host/src/opus.rs`: `family1_layout`,
/// `Surround::decode`, `Fallback`, `reorder_to_port`), so a test hears what a released client
/// plays. It cannot be linked: that crate is built for the console only.
#[cfg(test)]
pub(super) mod ps5 {
	use super::ffi;

	/// Longest Opus frame: 120 ms.
	const MAX_FRAMES: usize = 5760;
	const GIVE_UP_AFTER: u32 = 8;

	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	pub enum Decoded {
		Nothing,
		/// 8-channel frames: L R C LFE Ls Rs Lb Rb.
		Port,
		Stereo,
	}

	pub struct Surround {
		ms: *mut ffi::OpusMSDecoder,
		stereo: opus::Decoder,
		channels: usize,
		in_a_row: u32,
		pub is_stereo: bool,
		/// Packets the multistream decoder took.
		pub multistream: u32,
	}

	impl Surround {
		pub fn new(channels: usize) -> Surround {
			let (streams, coupled, mapping): (i32, i32, &[u8]) = match channels {
				6 => (4, 2, &[0, 4, 1, 2, 3, 5]),
				8 => (5, 3, &[0, 6, 1, 2, 3, 4, 5, 7]),
				_ => panic!("5.1 or 7.1"),
			};
			let mut err = 0;
			// SAFETY: `mapping` has `channels` entries.
			let ms = unsafe {
				ffi::opus_multistream_decoder_create(48_000, channels as i32, streams, coupled, mapping.as_ptr(), &mut err)
			};
			assert!(!ms.is_null() && err == 0);
			Surround {
				ms,
				stereo: opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap(),
				channels,
				in_a_row: 0,
				is_stereo: false,
				multistream: 0,
			}
		}

		/// `restart`: the packet is the first of a new stream (`AudioFrame::restart`).
		pub fn decode(&mut self, packet: &[u8], restart: bool, out: &mut Vec<i16>) -> Decoded {
			if restart {
				(self.in_a_row, self.is_stereo) = (0, false);
			}
			if !self.is_stereo {
				let mut pcm = vec![0i16; MAX_FRAMES * self.channels];
				// SAFETY: `pcm` has room for MAX_FRAMES frames.
				let got = unsafe {
					ffi::opus_multistream_decode(
						self.ms,
						packet.as_ptr(),
						packet.len() as i32,
						pcm.as_mut_ptr(),
						MAX_FRAMES as i32,
						0,
					)
				};
				if got > 0 {
					(self.in_a_row, self.multistream) = (0, self.multistream + 1);
					let to: &[usize] = if self.channels == 6 { &[0, 2, 1, 4, 5, 3] } else { &[0, 2, 1, 4, 5, 6, 7, 3] };
					for frame in pcm[..got as usize * self.channels].chunks_exact(self.channels) {
						let mut o = [0i16; 8];
						for (s, at) in frame.iter().zip(to) {
							o[*at] = *s;
						}
						out.extend_from_slice(&o);
					}
					return Decoded::Port;
				}
			}
			let mut two = vec![0i16; MAX_FRAMES * 2];
			let Ok(got) = self.stereo.decode(packet, &mut two, false) else { return Decoded::Nothing };
			two.truncate(got * 2);
			if !self.is_stereo {
				self.in_a_row += 1;
				if self.in_a_row < GIVE_UP_AFTER {
					for f in two.chunks_exact(2) {
						out.extend_from_slice(&[f[0], f[1], 0, 0, 0, 0, 0, 0]);
					}
					return Decoded::Port;
				}
				self.is_stereo = true;
			}
			out.extend_from_slice(&two);
			Decoded::Stereo
		}
	}

	impl Drop for Surround {
		fn drop(&mut self) {
			// SAFETY: made by opus_multistream_decoder_create, freed once.
			unsafe { ffi::opus_multistream_decoder_destroy(self.ms) };
		}
	}
}
