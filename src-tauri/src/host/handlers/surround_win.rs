//! The host's sound on Windows, in the layout the client asked for: stereo, or 5.1 / 7.1 (the PS5
//! app).
//!
//! The channels come from the default output: with more than two there, games and players render
//! more than two, all of them are captured, and [`remix`](super::remix) makes the client's layout of
//! them. A stereo output is streamed in stereo by pulsar-core's stereo capture. A watch looks at the
//! output every second, so speakers set up, plugged in or picked during the session change the
//! capture without a new request ([`StreamLink`]).
//!
//! A stereo client needs this too: a stereo process loopback of a 7.1 output is what Windows folds
//! down to stereo, 13.6 dB too quiet (measured), the front channels too.
//!
//! Capture, in this order:
//! 1. **Process loopback** in the output's own channels, with everything the stereo capture has:
//!    it ignores the host's volume and mute, leaves Pulsar (or all but one app) out, and goes
//!    through the DualSense and App-sounds routing (`ds5_route`, `app_mix`). pulsar-core's process
//!    loopback asks for stereo only, so the capture itself is here. The format is ours to pick
//!    (OBS records 5.1 this way); asking for the output's own channels leaves nothing for Windows
//!    to fold.
//! 2. **Endpoint loopback** (`endpoint_pcm`), after the host's volume, when 1 does not start. Not
//!    for a stereo client: it is quieter with 3, but keeps the host's volume and Pulsar's own sound
//!    out.
//! 3. Stereo.
//!
//! `PULSAR_SURROUND_CAPTURE=process|endpoint` takes only that one, `=0` captures stereo.
//! Measured on Windows 11 with the Steam virtual speakers in 5.1 and 7.1 (one tone per channel, client
//! side included). Real multichannel speakers, and a DualSense as the default output, are untested.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::sync::atomic::Ordering;
use std::time::Duration;

use pulsar_core::audio::{
	compensation_gain, AudioQuality, ChannelLayout, DefaultRenderWatch, EndpointObservation, ProcessLoopbackMode,
};
use windows::core::{implement, Interface, GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

use super::opus_rtp::{self, Codec, RtpAudioSink, StreamLink};
use super::remix::{Shape, Speakers};

/// How often the watch looks at the output's channels.
const LOOK: Duration = Duration::from_secs(1);
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const BUFFER_SILENT: u32 = 0x2;

/// The channels and speakers of the output `id` mixes in (`None` = the default output).
fn output_speakers(id: Option<&str>) -> Result<Speakers, String> {
	// SAFETY: COM calls on interfaces made here; the format is copied before it is freed.
	unsafe {
		let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
		let all: IMMDeviceEnumerator =
			CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| format!("MMDeviceEnumerator: {e}"))?;
		let device = match id {
			Some(id) => {
				let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
				all.GetDevice(PCWSTR(wide.as_ptr()))
			}
			None => all.GetDefaultAudioEndpoint(eRender, eConsole),
		}
		.map_err(|e| format!("output device: {e}"))?;
		let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(|e| format!("IAudioClient: {e}"))?;
		let fmt = client.GetMixFormat().map_err(|e| format!("GetMixFormat: {e}"))?;
		if fmt.is_null() {
			return Err("GetMixFormat returned nothing".into());
		}
		let speakers = speakers_in(fmt);
		CoTaskMemFree(Some(fmt as *const _));
		Ok(speakers)
	}
}

/// # Safety
/// `fmt` points to a whole format block: WAVEFORMATEX and the `cbSize` bytes it announces.
unsafe fn speakers_in(fmt: *const WAVEFORMATEX) -> Speakers {
	let head = std::ptr::read_unaligned(fmt);
	let extensible = head.wFormatTag == WAVE_FORMAT_EXTENSIBLE
		&& usize::from(head.cbSize) >= std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>();
	let mask = if extensible {
		std::ptr::read_unaligned(fmt.cast::<WAVEFORMATEXTENSIBLE>()).dwChannelMask
	} else {
		0
	};
	Speakers::new(head.nChannels, mask)
}

/// One thread's look at the default output beyond its channels (kept: a new one logs the output).
#[derive(Default)]
struct Output(Option<DefaultRenderWatch>);

impl Output {
	fn seen(&mut self) -> Option<EndpointObservation> {
		if self.0.is_none() {
			self.0 = DefaultRenderWatch::new().ok();
		}
		self.0.as_mut()?.poll(true)
	}
}

/// The speakers of output `id`, for a capture that delivers `channels` from it.
pub(super) fn speakers_of(id: Option<&str>, channels: u16) -> Speakers {
	if channels == 4 && id.is_none() && is_pad(channels, Output::default().seen().as_ref()) {
		// The front pair only.
		return Speakers { channels, mask: 0 };
	}
	match output_speakers(id) {
		Ok(s) if s.channels == channels => s,
		// It changed in between, or cannot be read: the usual speakers for that many channels.
		_ => Speakers::new(channels, 0),
	}
}

/// A DualSense that became the default output: four channels, but the back pair drives its haptics.
fn is_pad(channels: u16, seen: Option<&EndpointObservation>) -> bool {
	channels == 4 && seen.is_some_and(|o| o.is_dualsense)
}

/// 48 kHz f32 in these channels.
fn capture_format(s: Speakers) -> WAVEFORMATEXTENSIBLE {
	let block = s.channels * 4;
	WAVEFORMATEXTENSIBLE {
		Format: WAVEFORMATEX {
			wFormatTag: WAVE_FORMAT_EXTENSIBLE,
			nChannels: s.channels,
			nSamplesPerSec: 48_000,
			nAvgBytesPerSec: 48_000 * u32::from(block),
			nBlockAlign: block,
			wBitsPerSample: 32,
			cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>()) as u16,
		},
		Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
		dwChannelMask: s.mask,
		SubFormat: SUBTYPE_IEEE_FLOAT,
	}
}

struct Event(HANDLE);

impl Event {
	fn new(manual_reset: bool) -> Result<Self, String> {
		// SAFETY: a plain unnamed event.
		unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }.map(Event).map_err(|e| format!("CreateEventW: {e}"))
	}
}

impl Drop for Event {
	fn drop(&mut self) {
		// SAFETY: our own handle, closed once.
		let _ = unsafe { CloseHandle(self.0) };
	}
}

/// Signals its event when the activation is done. It shares the event: the system may still hold
/// the handler after the waiting side gave up.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(std::sync::Arc<SharedEvent>);

struct SharedEvent(Event);
// SAFETY: an event handle may be signalled and waited on from any thread.
unsafe impl Send for SharedEvent {}
unsafe impl Sync for SharedEvent {}

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
	fn ActivateCompleted(
		&self,
		_op: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
	) -> windows::core::Result<()> {
		// SAFETY: the shared event outlives this handler.
		unsafe { SetEvent(self.0 .0 .0) }
	}
}

/// An audio client on the process loopback of `pid`'s tree, or of everything but it.
unsafe fn activate(pid: u32, mode: ProcessLoopbackMode) -> Result<IAudioClient, String> {
	let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
		ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
		Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
			ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
				TargetProcessId: pid,
				ProcessLoopbackMode: match mode {
					ProcessLoopbackMode::Include => PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
					ProcessLoopbackMode::Exclude => PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
				},
			},
		},
	};
	/// A `PROPVARIANT` holding a `VT_BLOB`, laid out as the documentation has it. Not the crate's
	/// type: dropping that one would free the blob.
	#[repr(C)]
	struct BlobVariant {
		vt: u16,
		reserved: [u16; 3],
		size: u32,
		data: *mut u8,
	}
	const VT_BLOB: u16 = 65;
	let blob = BlobVariant {
		vt: VT_BLOB,
		reserved: [0; 3],
		size: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
		data: (&raw mut params).cast(),
	};
	let done = std::sync::Arc::new(SharedEvent(Event::new(true)?));
	let handler: IActivateAudioInterfaceCompletionHandler = Activated(done.clone()).into();
	let op = ActivateAudioInterfaceAsync(
		VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
		&IAudioClient::IID,
		Some((&raw const blob).cast::<PROPVARIANT>()),
		&handler,
	)
	.map_err(|e| format!("ActivateAudioInterfaceAsync: {e}"))?;
	// No time limit: `params` must stay until the system is done with it. The caller has its own
	// (`start_process_capture`) and leaves this thread behind.
	if WaitForSingleObject(done.0 .0, u32::MAX) != WAIT_OBJECT_0 {
		return Err("waiting for the activation failed".into());
	}
	let (mut hr, mut unknown) = (HRESULT(0), None);
	op.GetActivateResult(&mut hr, &mut unknown).map_err(|e| format!("GetActivateResult: {e}"))?;
	hr.ok().map_err(|e| format!("process loopback: {e}"))?;
	unknown.ok_or("process loopback: no interface")?.cast().map_err(|e| format!("IAudioClient: {e}"))
}

/// pulsar-core's `run_process_loopback_capture_mode` in the channels `from`: 48 kHz f32le of what
/// `pid`'s tree (or everything but it) plays goes to `sink` until that fails. Blocking. `started`
/// runs once the capture is live.
pub(super) fn run_process_loopback<W: Write>(
	mut sink: W,
	pid: u32,
	mode: ProcessLoopbackMode,
	from: Speakers,
	started: impl FnOnce(),
) -> Result<(), String> {
	let fmt = capture_format(from);
	let block = usize::from(from.channels) * 4;
	// SAFETY: COM calls on interfaces made here. A packet's memory is read between GetBuffer and
	// ReleaseBuffer only, `frames * block` bytes as the format we set says.
	unsafe {
		let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
		let client = activate(pid, mode)?;
		let ready = Event::new(false)?;
		// Event-driven, buffer 0: what a process loopback takes (as in pulsar-core).
		client
			.Initialize(
				AUDCLNT_SHAREMODE_SHARED,
				AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
				0,
				0,
				(&raw const fmt).cast::<WAVEFORMATEX>(),
				None,
			)
			.map_err(|e| format!("Initialize ({} channels): {e}", from.channels))?;
		client.SetEventHandle(ready.0).map_err(|e| format!("SetEventHandle: {e}"))?;
		let capture: IAudioCaptureClient = client.GetService().map_err(|e| format!("IAudioCaptureClient: {e}"))?;
		client.Start().map_err(|e| format!("Start: {e}"))?;
		started();
		let mut silence: Vec<u8> = Vec::new();
		let mut read = || -> Result<(), String> {
			loop {
				let _ = WaitForSingleObject(ready.0, 2000);
				while capture.GetNextPacketSize().map_err(|e| format!("GetNextPacketSize: {e}"))? > 0 {
					let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
					capture
						.GetBuffer(&mut data, &mut frames, &mut flags, None, None)
						.map_err(|e| format!("GetBuffer: {e}"))?;
					let bytes = frames as usize * block;
					let written = if flags & BUFFER_SILENT != 0 || data.is_null() {
						silence.resize(bytes, 0);
						sink.write_all(&silence)
					} else {
						sink.write_all(std::slice::from_raw_parts(data, bytes))
					};
					let _ = capture.ReleaseBuffer(frames);
					if written.is_err() {
						return Ok(()); // the stream moved on
					}
				}
			}
		};
		let ended = read();
		let _ = client.Stop();
		ended
	}
}

/// Which captures may take more than two channels (`PULSAR_SURROUND_CAPTURE`): process, endpoint.
fn allowed(knob: Option<&str>, asked: ChannelLayout) -> (bool, bool) {
	match knob {
		Some("process") => (true, false),
		Some("endpoint") => (false, true),
		Some("0") => (false, false),
		_ => (true, asked != ChannelLayout::Stereo),
	}
}

/// One session's sound.
struct Session {
	dest: std::net::SocketAddr,
	asked: ChannelLayout,
	quality: AudioQuality,
	/// The process captured, or left out.
	pid: u32,
	mode: ProcessLoopbackMode,
	epoch: crate::process::ProcEpoch,
	born: u64,
	link: StreamLink,
	/// The process loopback does not give every channel here, only the endpoint loopback does. That one
	/// is silent while the output is muted or at volume 0: stereo then.
	by_endpoint: Cell<bool>,
	/// Set while an endpoint loopback runs: the virtual sink it holds on to, if any.
	tapped: RefCell<Option<Option<String>>>,
}

/// The host-silent virtual sink while a session has it armed. Asked for each time: the session that
/// armed it may leave before this one, and the real output is the default again then.
fn armed_sink() -> Option<String> {
	super::REDIRECT_SINK_ID.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// What to stream from an output with `speakers`, seen as `seen`.
fn shape_for(asked: ChannelLayout, speakers: Speakers, seen: Option<&EndpointObservation>, by_endpoint: bool) -> Shape {
	let silent = by_endpoint && seen.is_some_and(|o| compensation_gain(o).is_none());
	if is_pad(speakers.channels, seen) || silent {
		Shape::STEREO
	} else {
		Shape::of(asked, speakers)
	}
}

impl Session {
	/// The output whose channels count (`None` = the default one). A process loopback hears the apps
	/// wherever the default output is, also when the user picks another one while the sink is armed;
	/// an endpoint loopback hears the sink. At the start it is the sink too: a new default takes a
	/// moment to show.
	fn output_id(&self, starting: bool) -> Option<String> {
		if starting || self.by_endpoint.get() || self.tapped.borrow().is_some() {
			armed_sink()
		} else {
			None
		}
	}

	/// The running endpoint loopback holds on to a sink that is not armed any more, or misses one
	/// that is by now.
	fn astray(&self) -> bool {
		self.tapped.borrow().as_ref().is_some_and(|sink| *sink != armed_sink())
	}

	/// Take the endpoint's loopback into `sink`; `false` = it did not start.
	fn tap(&self, sink: RtpAudioSink, fmt: pulsar_core::audio::LoopbackFormat, armed: Option<String>, shape: Shape) -> bool {
		let started = super::endpoint_pcm::run(sink, fmt, armed.clone(), shape);
		if started {
			*self.tapped.borrow_mut() = Some(armed);
		}
		started
	}

	/// What the output calls for now.
	fn wanted(&self, output: &mut Output, starting: bool) -> Result<Shape, String> {
		let speakers = output_speakers(self.output_id(starting).as_deref())?;
		let by_endpoint = self.by_endpoint.get();
		let seen = if by_endpoint || speakers.channels == 4 { output.seen() } else { None };
		Ok(shape_for(self.asked, speakers, seen.as_ref(), by_endpoint))
	}

	fn over(&self) -> bool {
		self.epoch.load(Ordering::SeqCst) != self.born
	}

	fn sink(&self, layout: ChannelLayout) -> Option<(RtpAudioSink, Codec)> {
		let codec = Codec::for_layout(self.quality, layout);
		match RtpAudioSink::on_link(self.dest, codec, layout, self.epoch.clone(), &self.link) {
			Ok(s) => Some((s.of_generation(self.born), codec)),
			Err(e) => {
				tracing::warn!(?layout, "audio: in-process encoder unavailable: {e}");
				None
			}
		}
	}

	/// Start the capture for `shape`; the one before it ends. What runs then, `None` = nothing.
	fn start(&self, shape: Shape) -> Option<Shape> {
		*self.tapped.borrow_mut() = None;
		let (process, endpoint) = allowed(std::env::var("PULSAR_SURROUND_CAPTURE").ok().as_deref(), self.asked);
		if shape != Shape::STEREO {
			if process && pulsar_core::audio::process_loopback_supported() {
				let (sink, codec) = self.sink(shape.layout)?;
				if super::ds5_route::start(sink, self.pid, self.mode, shape) {
					tracing::info!(from = ?shape.source, to = ?shape.layout, encoder = codec.name(), mode = ?self.mode, "audio: process loopback in every channel of the output");
					self.by_endpoint.set(false);
					return Some(shape);
				}
			}
			self.by_endpoint.set(endpoint);
			let silent = Output::default().seen().is_some_and(|o| compensation_gain(&o).is_none());
			if endpoint && !silent {
				let armed = armed_sink();
				if let Ok(fmt) = pulsar_core::audio::loopback_format(armed.as_deref()) {
					let (sink, codec) = self.sink(shape.layout)?;
					if fmt.channels > 2 && self.tap(sink, fmt, armed, shape) {
						tracing::info!(to = ?shape.layout, encoder = codec.name(), "audio: endpoint loopback in every channel of the output (host volume applies)");
						return Some(shape);
					}
				}
			}
			tracing::warn!(?shape, "audio: no capture of every channel, taking stereo from Windows");
		}
		if pulsar_core::audio::process_loopback_supported() {
			let (sink, codec) = self.sink(ChannelLayout::Stereo)?;
			if super::ds5_route::start(sink, self.pid, self.mode, Shape::STEREO) {
				tracing::info!(encoder = codec.name(), mode = ?self.mode, asked = ?self.asked, "audio: process loopback in stereo");
				return Some(Shape::STEREO);
			}
		}
		if self.asked == ChannelLayout::Stereo {
			// The caller has more to fall back to.
			return None;
		}
		let armed = armed_sink();
		let fmt = pulsar_core::audio::loopback_format(armed.as_deref()).ok()?;
		let (sink, _) = self.sink(ChannelLayout::Stereo)?;
		self.tap(sink, fmt, armed, Shape::STEREO).then_some(Shape::STEREO)
	}

	/// Follow the output's channels until the stream is over.
	fn watch(self, on: Shape) {
		let mut follow = Follow::new(on);
		let mut output = Output::default();
		while !self.over() {
			std::thread::sleep(LOOK);
			let Ok(now) = self.wanted(&mut output, false) else { continue };
			if self.astray() {
				// Counts as nothing running: started again, on the right output.
				follow.on = None;
			}
			let Some(want) = follow.look(now) else { continue };
			if self.over() {
				return;
			}
			tracing::info!(from = ?follow.on, to = ?want, "audio: the output's channels changed");
			follow.on = self.start(want);
			if follow.on.is_none() {
				tracing::warn!("audio: the capture did not start again, trying on");
			}
		}
	}
}

/// When a changed output is worth a new capture: seen twice in a row (a device being set up passes
/// through other formats), and not a wide one whose capture already failed.
struct Follow {
	/// What is captured; `None` = nothing, the last start failed altogether.
	on: Option<Shape>,
	/// The shape last asked for: another one than `on` when its capture did not start.
	tried: Shape,
	seen: Option<Shape>,
}

impl Follow {
	fn new(on: Shape) -> Self {
		Self { on: Some(on), tried: on, seen: None }
	}

	/// The output has the shape `now`: what to start, if anything.
	fn look(&mut self, now: Shape) -> Option<Shape> {
		if self.on == Some(now) {
			(self.tried, self.seen) = (now, None);
			return None;
		}
		if self.on.is_some() && now == self.tried {
			return None;
		}
		if self.seen != Some(now) {
			self.seen = Some(now);
			return None;
		}
		(self.tried, self.seen) = (now, None);
		Some(now)
	}
}

/// Start the sound for a client that asked for `asked`. `target` = one app's process
/// (its tree only), `None` = everything but Pulsar. `false` = nothing started.
pub(super) fn start(
	dest: &str,
	asked: ChannelLayout,
	quality: AudioQuality,
	target: Option<u32>,
	epoch: &crate::process::ProcEpoch,
) -> bool {
	let Some(dest) = opus_rtp::rtp_dest(dest) else { return false };
	let (pid, mode) = match target {
		Some(pid) => (pid, ProcessLoopbackMode::Include),
		None => (std::process::id(), ProcessLoopbackMode::Exclude),
	};
	let session = Session {
		dest,
		asked,
		quality,
		pid,
		mode,
		epoch: epoch.clone(),
		born: epoch.load(Ordering::SeqCst),
		link: StreamLink::new(),
		by_endpoint: Cell::new(false),
		tapped: RefCell::new(None),
	};
	let shape = match session.wanted(&mut Output::default(), true) {
		Ok(s) => s,
		Err(e) => {
			tracing::warn!("audio: the output's channels cannot be read ({e}), streaming stereo");
			Shape::STEREO
		}
	};
	let Some(on) = session.start(shape) else {
		session.link.end();
		return false;
	};
	let watch = std::thread::Builder::new().name("audio-channels".into()).spawn(move || session.watch(on));
	if let Err(e) = watch {
		tracing::warn!("audio: the output's channels are not followed: {e}");
	}
	true
}

#[cfg(test)]
mod tests {
	use super::*;

	fn shape(channels: u16) -> Shape {
		Shape::of(ChannelLayout::Surround51, Speakers::new(channels, 0))
	}

	#[test]
	fn format_block_round_trips() {
		for (channels, mask) in [(6, 0x3f), (6, 0x60f), (8, 0x63f)] {
			let s = Speakers::new(channels, mask);
			let fmt = capture_format(s);
			// SAFETY: a whole format block.
			assert_eq!(unsafe { speakers_in((&raw const fmt).cast()) }, s);
			let (block, rate, extra) = (fmt.Format.nBlockAlign, fmt.Format.nAvgBytesPerSec, fmt.Format.cbSize);
			assert_eq!((block, rate, extra), (channels * 4, 48_000 * u32::from(channels) * 4, 22));
		}
	}

	#[test]
	fn a_changed_output_is_followed_once_it_stands() {
		let mut f = Follow::new(shape(2));
		assert_eq!(f.look(shape(2)), None);
		assert_eq!(f.look(shape(6)), None, "seen once");
		assert_eq!(f.look(shape(8)), None, "still moving");
		assert_eq!(f.look(shape(8)), Some(shape(8)));
		f.on = Some(shape(8));
		assert_eq!(f.look(shape(8)), None);
		// Back to stereo, then surround whose capture fails (stereo runs on): not tried again...
		assert_eq!((f.look(shape(2)), f.look(shape(2))), (None, Some(shape(2))));
		f.on = Some(shape(2));
		assert_eq!((f.look(shape(6)), f.look(shape(6))), (None, Some(shape(6))));
		f.on = Some(shape(2));
		assert_eq!((f.look(shape(6)), f.look(shape(6))), (None, None));
		// ...until the output was stereo in between.
		f.look(shape(2));
		assert_eq!((f.look(shape(6)), f.look(shape(6))), (None, Some(shape(6))));
		// Nothing runs at all: keep trying.
		f.on = None;
		assert_eq!((f.look(shape(6)), f.look(shape(6))), (None, Some(shape(6))));
	}

	#[test]
	fn a_pad_or_a_silent_endpoint_is_stereo() {
		let seen = |is_dualsense: bool, muted: bool, scalar: f32| EndpointObservation {
			id: "x".into(),
			is_dualsense,
			muted,
			level_db: -6.0,
			scalar,
			hw_volume: false,
		};
		let of = |channels: u16, o: Option<EndpointObservation>, by_endpoint: bool| {
			shape_for(ChannelLayout::Surround51, Speakers::new(channels, 0), o.as_ref(), by_endpoint)
		};
		assert_eq!(of(4, Some(seen(true, false, 1.0)), false), Shape::STEREO);
		assert_eq!(of(4, Some(seen(false, false, 1.0)), false), shape(4), "a real quad set");
		// Only the endpoint loopback hears the host's mute and volume 0.
		for o in [seen(false, true, 1.0), seen(false, false, 0.0)] {
			assert_eq!(of(6, Some(o.clone()), false), shape(6));
			assert_eq!(of(6, Some(o), true), Shape::STEREO);
		}
		assert_eq!(of(6, Some(seen(false, false, 0.5)), true), shape(6));
		assert_eq!(of(6, None, true), shape(6), "unknown");
		// A stereo client gets every channel of a wide output, downmixed; the pad's haptics never.
		let stereo = |channels: u16, o: Option<EndpointObservation>, by_endpoint: bool| {
			shape_for(ChannelLayout::Stereo, Speakers::new(channels, 0), o.as_ref(), by_endpoint)
		};
		for channels in [4, 6, 8] {
			let want = Shape { layout: ChannelLayout::Stereo, source: Some(Speakers::new(channels, 0)) };
			assert_eq!(stereo(channels, Some(seen(false, true, 0.0)), false), want);
		}
		assert_eq!(stereo(2, None, false), Shape::STEREO);
		assert_eq!(stereo(4, Some(seen(true, false, 1.0)), false), Shape::STEREO);
		assert_eq!(stereo(8, Some(seen(false, true, 1.0)), true), Shape::STEREO);
	}

	/// The session that armed the virtual sink leaves while this one streams on: from then on the
	/// real output counts, not the sink's channels.
	#[test]
	fn the_sink_counts_only_while_it_is_armed() {
		let arm = |id: Option<&str>| *super::super::REDIRECT_SINK_ID.lock().unwrap() = id.map(String::from);
		let epoch: crate::process::ProcEpoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
		let session = Session {
			dest: "127.0.0.1:9".parse().unwrap(),
			asked: ChannelLayout::Stereo,
			quality: AudioQuality::High,
			pid: 0,
			mode: ProcessLoopbackMode::Exclude,
			epoch,
			born: 0,
			link: StreamLink::new(),
			by_endpoint: Cell::new(false),
			tapped: RefCell::new(None),
		};
		let sink = Some("sink".to_string());
		arm(Some("sink"));
		assert_eq!(session.output_id(true), sink);
		assert_eq!(session.output_id(false), None, "a process loopback follows the default output");
		// An endpoint loopback of the sink.
		*session.tapped.borrow_mut() = Some(sink.clone());
		assert_eq!(session.output_id(false), sink);
		assert!(!session.astray());
		arm(None);
		assert_eq!((session.output_id(true), session.output_id(false)), (None, None));
		assert!(session.astray(), "it must let go of the sink");
		// One of the real output, and the sink gets armed.
		*session.tapped.borrow_mut() = Some(None);
		assert!(!session.astray());
		arm(Some("sink"));
		assert!(session.astray());
		// A process loopback never needs a new start for that alone.
		*session.tapped.borrow_mut() = None;
		assert!(!session.astray());
		session.by_endpoint.set(true);
		assert_eq!(session.output_id(false), sink);
		arm(None);
	}

	#[test]
	fn the_knob_narrows_the_captures() {
		assert_eq!(allowed(None, ChannelLayout::Surround51), (true, true));
		assert_eq!(allowed(None, ChannelLayout::Stereo), (true, false));
		for asked in [ChannelLayout::Stereo, ChannelLayout::Surround71] {
			assert_eq!(allowed(Some("process"), asked), (true, false));
			assert_eq!(allowed(Some("endpoint"), asked), (false, true));
			assert_eq!(allowed(Some("0"), asked), (false, false));
		}
	}

	/// On real hardware, and silent: a tone per channel goes to the sinkless virtual output only
	/// (Steam Streaming Speakers and the like, set to 5.1 and 7.1 for the test and put back), and
	/// the process loopback of this process alone must deliver every one in its place, and what a
	/// stereo client gets of them at the usual levels. The default
	/// output, its volume and what other programs play are not touched.
	/// `PULSAR_TEST_SURROUND=1 <test program> --ignored --nocapture process_loopback_delivers`
	#[test]
	#[ignore = "plays into the virtual sink (PULSAR_TEST_SURROUND=1)"]
	fn process_loopback_delivers_every_channel() {
		use super::super::opus_rtp::tests::{db, level, tones, TONES};
		use crate::audio_devices as devs;
		use sdl3_sys::audio::*;
		if std::env::var("PULSAR_TEST_SURROUND").as_deref() != Ok("1") {
			return;
		}
		let layout_of = |channels: u16| match channels {
			6 => ChannelLayout::Surround51,
			8 => ChannelLayout::Surround71,
			_ => ChannelLayout::Stereo,
		};
		struct PutBack(String, ChannelLayout);
		impl Drop for PutBack {
			fn drop(&mut self) {
				println!("back to {:?}: {:?}", self.1, pulsar_core::audio::set_render_device_format(&self.0, self.1));
			}
		}
		/// Keeps 1.5 s, then ends the capture like a stream that is over.
		struct Take(std::sync::Arc<std::sync::Mutex<Vec<u8>>>, usize);
		impl Write for Take {
			fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
				let mut got = self.0.lock().unwrap();
				got.extend_from_slice(b);
				if got.len() >= self.1 {
					return Err(std::io::ErrorKind::BrokenPipe.into());
				}
				Ok(b.len())
			}
			fn flush(&mut self) -> std::io::Result<()> {
				Ok(())
			}
		}
		let out = super::super::locate_virtual_sink().unwrap().expect("a virtual sink");
		let before = output_speakers(Some(&out.id)).unwrap();
		println!("{}: {before:?}", out.friendly_name);
		let _back = PutBack(out.id.clone(), layout_of(before.channels));
		for layout in [ChannelLayout::Surround51, ChannelLayout::Surround71] {
			pulsar_core::audio::set_render_device_format(&out.id, layout).unwrap();
			std::thread::sleep(Duration::from_secs(1));
			let now = output_speakers(Some(&out.id)).unwrap();
			println!("set to {layout:?}: {now:?}");
			assert_eq!(now.channels, u16::from(layout.channels()), "the virtual sink does not take {layout:?}");
			let n = usize::from(now.channels);
			let list = devs::devices(devs::Kind::Speaker).expect("SDL audio");
			let (id, name) = list.iter().find(|(_, d)| d.eq_ignore_ascii_case(&out.friendly_name)).expect("the sink in SDL's list");
			let spec = SDL_AudioSpec { format: SDL_AUDIO_F32LE, channels: n as i32, freq: 48_000 };
			let pcm = tones(0, 48_000 * 4, n);
			let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
			let take = Take(got.clone(), 48_000 * n * 4 * 3 / 2);
			// SAFETY: a stream of our own on one named device, destroyed below.
			let stream = unsafe {
				let s = SDL_OpenAudioDeviceStream(SDL_AudioDeviceID(*id), &spec, None, std::ptr::null_mut());
				assert!(!s.is_null(), "{name}: {}", devs::sdl_error());
				assert!(SDL_PutAudioStreamData(s, pcm.as_ptr().cast(), pcm.len() as i32));
				assert!(SDL_ResumeAudioStreamDevice(s));
				s
			};
			std::thread::sleep(Duration::from_millis(500));
			let ended = run_process_loopback(take, std::process::id(), ProcessLoopbackMode::Include, now, || {
				println!("capture is live in {n} channels");
			});
			// SAFETY: opened above, used nowhere else.
			unsafe { SDL_DestroyAudioStream(stream) };
			assert_eq!(ended, Ok(()));
			let got = got.lock().unwrap();
			let i16s = |b: &[u8]| -> Vec<i16> {
				b.chunks_exact(4).map(|b| (f32::from_le_bytes(b.try_into().unwrap()) * 32767.0) as i16).collect()
			};
			let pcm = i16s(&got);
			let late = &pcm[pcm.len() / 3 / n * n..];
			let mut wrong = Vec::new();
			// Half level: the sum of all of them stays under full scale.
			let half: Vec<u8> = got.chunks_exact(4).flat_map(|b| (f32::from_le_bytes(b.try_into().unwrap()) / 2.0).to_le_bytes()).collect();
			let mut two = Vec::new();
			super::super::remix::SurroundConverter::new(now, true, 48_000, ChannelLayout::Stereo).convert(&half, &mut two);
			let two = i16s(&two);
			for (c, &(freq, loud)) in TONES[..n].iter().enumerate().filter(|(c, _)| *c != 3) {
				let want = loud / 2.0 * if c < 2 { 1.0 } else { std::f32::consts::FRAC_1_SQRT_2 };
				let d = db(level(&two[two.len() / 3 / 2 * 2..], 2, c % 2, freq), want);
				println!("{layout:?} tone {c} ({freq} Hz) in the stereo downmix: {d:.1} dB off");
				if d.abs() > 1.0 {
					wrong.push(format!("tone {c} in the downmix: {d:.1} dB"));
				}
			}
			for (c, &(freq, want)) in TONES[..n].iter().enumerate() {
				let at: Vec<String> = (0..n).map(|o| format!("{:6.1}", db(level(late, n, o, freq), want))).collect();
				println!("{layout:?} tone {c} ({freq} Hz) in each channel, dB: {}", at.join(" "));
				for o in 0..n {
					let d = db(level(late, n, o, freq), want);
					if (o == c) != (d > -20.0) || (o == c && d.abs() > 1.0) {
						wrong.push(format!("tone {c} in channel {o}: {d:.1} dB"));
					}
				}
			}
			assert!(wrong.is_empty(), "{layout:?}: {wrong:?}");
		}
	}
}
