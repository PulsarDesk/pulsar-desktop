//! A capture device the user named as the host's audio source (Settings: a microphone, line-in,
//! Stereo Mix, a virtual cable), recorded in-process with SDL3 (WASAPI on Windows, Core Audio on
//! macOS) into the same encoder as every other capture. Linux names a PulseAudio source and reads
//! it with `parec` (`spawn_pulse_audio_linux`).
//!
//! It used to need the ffmpeg CLI (`-f dshow` / `-f avfoundation`). A saved DirectShow name is the
//! endpoint's own name, which is what SDL lists. What SDL cannot find (a DirectShow filter such as
//! `virtual-audio-capturer`, a device not plugged in) still goes to an installed ffmpeg.
//!
//! Once it runs it stays on its device: unplugged or failed, the stream is silent and the device is
//! looked for again every second. It never moves to another microphone by itself.

use std::io::Write as _;
use std::time::{Duration, Instant};

use pulsar_core::audio::{AudioQuality, ChannelLayout};
use sdl3_sys::audio::*;

use super::opus_rtp::{self, Codec, RtpAudioSink, StreamLink};
use super::remix::{self, SurroundConverter};
use crate::audio_devices::{self as devs, Dev, Kind, Retry};

/// How often SDL is asked for what it recorded: well inside one 10 ms packet.
const POLL: Duration = Duration::from_millis(3);
/// How long the first open may take before the caller falls back.
const OPEN: Duration = Duration::from_secs(3);
/// Longest name of a legacy wave-in device: DirectShow listed those cut off here.
const WAVE_NAME: usize = 31;

/// The recording device `name` stands for: its name; the start of exactly one name when it was
/// cut off; on macOS also its place in the list (an AVFoundation index, the only form
/// the setting had there).
fn find(name: &str, list: &[Dev], by_index: bool) -> Option<Dev> {
	let name = name.trim();
	let entry = |id: u32| list.iter().find(|d| d.0 == id).cloned();
	if let Some(d) = devs::resolve(name, list).and_then(entry) {
		return Some(d);
	}
	if name.encode_utf16().count() == WAVE_NAME {
		let mut hits = list.iter().filter(|(_, n)| n.starts_with(name));
		if let (Some(d), None) = (hits.next(), hits.next()) {
			return Some(d.clone());
		}
	}
	if by_index {
		return name.parse::<usize>().ok().and_then(|i| list.get(i)).cloned();
	}
	None
}

/// What goes to a client that asked for `asked` from a device with `channels`. Only a device with
/// exactly the 6 or 8 channels of a surround feed (an HDMI capture card): any other count is an
/// audio interface with that many microphones.
fn device_layout(asked: ChannelLayout, channels: u16) -> ChannelLayout {
	if matches!(channels, 6 | 8) {
		remix::send_layout(asked, channels)
	} else {
		ChannelLayout::Stereo
	}
}

/// An open SDL recording stream: 48 kHz f32 in `channels`.
struct Rec {
	stream: *mut SDL_AudioStream,
	id: u32,
	last_data: Instant,
}

impl Rec {
	fn open(id: u32, channels: u16) -> Option<Rec> {
		let spec = SDL_AudioSpec { format: SDL_AUDIO_F32LE, channels: i32::from(channels), freq: 48_000 };
		// SAFETY: plain SDL3 calls; AUDIO is up (`devs::devices` listed the device). The stream
		// opens paused.
		unsafe {
			let stream = SDL_OpenAudioDeviceStream(SDL_AudioDeviceID(id), &spec, None, std::ptr::null_mut());
			if stream.is_null() {
				return None;
			}
			if !SDL_ResumeAudioStreamDevice(stream) {
				SDL_DestroyAudioStream(stream);
				return None;
			}
			Some(Rec { stream, id, last_data: Instant::now() })
		}
	}

	/// Append what SDL has recorded to `buf`.
	fn read(&mut self, buf: &mut Vec<u8>) {
		let mut tmp = [0u8; 16 * 1024];
		loop {
			// SAFETY: the stream is live and ours; SDL writes at most `tmp.len()` bytes.
			let got = unsafe { SDL_GetAudioStreamData(self.stream, tmp.as_mut_ptr().cast(), tmp.len() as i32) };
			if got <= 0 {
				return;
			}
			buf.extend_from_slice(&tmp[..got as usize]);
			self.last_data = Instant::now();
		}
	}
}

impl Drop for Rec {
	fn drop(&mut self) {
		// SAFETY: destroys the stream `open` made (and closes its logical device).
		unsafe { SDL_DestroyAudioStream(self.stream) };
	}
}

/// The channels device `id` records.
fn device_channels(id: u32) -> u16 {
	let mut spec = SDL_AudioSpec::default();
	// SAFETY: a plain SDL3 query into our own struct.
	let ok = unsafe { SDL_GetAudioDeviceFormat(SDL_AudioDeviceID(id), &mut spec, std::ptr::null_mut()) };
	if ok { u16::try_from(spec.channels).unwrap_or(2) } else { 2 }
}

fn look_up(name: &str) -> Option<Dev> {
	find(name, &devs::devices(Kind::Mic)?, cfg!(target_os = "macos"))
}

/// Stream the capture device `name`. `false` = there is no such device or it does not open (the
/// caller falls back).
pub(super) fn start(
	dest: &str,
	name: &str,
	asked: ChannelLayout,
	quality: AudioQuality,
	epoch: &crate::process::ProcEpoch,
) -> bool {
	let Some(addr) = opus_rtp::rtp_dest(dest) else { return false };
	let Some((id, found)) = look_up(name) else {
		tracing::warn!(device = name, "audio: no capture device with this name");
		return false;
	};
	let channels = device_channels(id);
	let layout = device_layout(asked, channels);
	let codec = Codec::for_layout(quality, layout);
	let link = StreamLink::new();
	let sink = match RtpAudioSink::on_link(addr, codec, layout, epoch.clone(), &link) {
		Ok(s) => s,
		Err(e) => {
			tracing::warn!("audio: in-process encoder unavailable: {e}");
			return false;
		}
	};
	let (live_tx, live_rx) = std::sync::mpsc::channel();
	let device = found.clone();
	let spawned = std::thread::Builder::new().name("audio-named".into()).spawn(move || {
		record(sink, id, &device, if layout == ChannelLayout::Stereo { 2 } else { channels }, layout, &live_tx)
	});
	if spawned.is_err() || !matches!(live_rx.recv_timeout(OPEN), Ok(true)) {
		// A device that opens late (a permission prompt) must not join the fallback.
		link.end();
		tracing::warn!(device = %found, err = %devs::sdl_error(), "audio: the capture device does not open");
		return false;
	}
	tracing::info!(device = %found, channels, to = ?layout, encoder = codec.name(), "audio: named capture device (SDL3)");
	true
}

/// Record `device` (now `id`) into `sink` until its stream is over.
fn record(
	mut sink: RtpAudioSink,
	id: u32,
	device: &str,
	channels: u16,
	layout: ChannelLayout,
	live: &std::sync::mpsc::Sender<bool>,
) {
	let mut rec = Rec::open(id, channels);
	if live.send(rec.is_some()).is_err() || rec.is_none() {
		return;
	}
	let mut conv = (layout != ChannelLayout::Stereo)
		.then(|| SurroundConverter::new(remix::sdl_speakers(channels), true, 48_000, layout));
	let mut retry = Retry::default();
	let mut next_check = Instant::now() + devs::CHECK_EVERY;
	let (mut pcm, mut out) = (Vec::new(), Vec::new());
	while !sink.retired() {
		let now = Instant::now();
		if let Some(r) = rec.as_mut() {
			pcm.clear();
			r.read(&mut pcm);
			let data = match conv.as_mut() {
				Some(c) => {
					out.clear();
					c.convert(&pcm, &mut out);
					&out
				}
				None => &pcm,
			};
			if sink.write_all(data).is_err() {
				break;
			}
			if now >= next_check {
				next_check = now + devs::CHECK_EVERY;
				let gone = devs::devices(Kind::Mic).is_some_and(|l| !l.iter().any(|d| d.0 == r.id));
				if gone || now.duration_since(r.last_data) > devs::STALL {
					tracing::warn!(device, gone, "audio: the capture device stopped, looking for it again");
					rec = None;
					retry.failed(now);
				}
			}
		} else if retry.due(now) {
			rec = look_up(device).and_then(|(id, _)| Rec::open(id, channels));
			if rec.is_some() {
				retry.ok();
				next_check = now + devs::CHECK_EVERY;
				tracing::info!(device, "audio: the capture device is back");
			} else {
				retry.failed(now);
			}
		}
		std::thread::sleep(if rec.is_some() { POLL } else { Duration::from_millis(100) });
	}
	tracing::info!(packets = sink.packets, device, "audio: named capture ended");
}

#[cfg(test)]
mod tests {
	use super::*;

	fn list() -> Vec<Dev> {
		["Microphone (Realtek(R) Audio)", "CABLE Output (VB-Audio Virtual Cable)", "Stereo Mix (Realtek(R) Audio)"]
			.iter()
			.enumerate()
			.map(|(i, n)| (10 + i as u32, n.to_string()))
			.collect()
	}

	#[test]
	fn a_saved_name_finds_its_device() {
		let id = |n: &str| find(n, &list(), false).map(|d| d.0);
		assert_eq!(id("Stereo Mix (Realtek(R) Audio)"), Some(12));
		assert_eq!(id(" stereo mix (realtek(r) audio)"), Some(12));
		assert_eq!(id("CABLE Output (VB-Audio Virtual"), None);
		assert_eq!(id("virtual-audio-capturer"), None);
		assert_eq!(id("1"), None, "an index means nothing on Windows");
	}

	#[test]
	fn a_cut_off_name_must_be_unique() {
		let long = |n: &str| (1, n.to_string());
		let name = "Microphone (High Definition Aud";
		assert_eq!(name.len(), WAVE_NAME);
		let one = vec![long("Microphone (High Definition Audio Device)")];
		assert_eq!(find(name, &one, false), Some(one[0].clone()));
		let two = vec![one[0].clone(), long("Microphone (High Definition Audio Controller)")];
		assert_eq!(find(name, &two, false), None);
	}

	#[test]
	fn an_avfoundation_index_is_a_place_in_the_list() {
		assert_eq!(find("1", &list(), true).map(|d| d.0), Some(11));
		assert_eq!(find("9", &list(), true), None);
	}

	#[test]
	fn only_a_surround_feed_is_sent_as_surround() {
		use ChannelLayout::{Stereo, Surround51, Surround71};
		assert_eq!(device_layout(Surround51, 6), Surround51);
		assert_eq!(device_layout(Surround71, 6), Surround71);
		assert_eq!(device_layout(Surround51, 8), Surround51);
		assert_eq!(device_layout(Surround51, 4), Stereo);
		assert_eq!(device_layout(Surround71, 18), Stereo);
		assert_eq!(device_layout(Stereo, 8), Stereo);
	}
}
