//! What the app's own probes and sessions found, kept for the hardware report. The probes in
//! `process.rs` only return "works" or "does not": here they also leave the reason. Written
//! while they run, read by the report; nothing in here starts anything. In memory only.

use super::{EncoderProbe, Gpu, Outcome};
use std::fmt;
use std::sync::Mutex;

/// Longest raw message kept (characters). The report scrubs it, then cuts it shorter.
const RAW_MAX: usize = 1000;

/// The stream this machine sent last.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostStream {
	codec: &'static str,
	encoder: &'static str,
	/// The encoder sits on another GPU than the captured screen.
	other_gpu: bool,
	/// How the screen was captured (`dxgi`, `wgc`, `sck`, …); empty = not known yet.
	source: String,
}

impl fmt::Display for HostStream {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}, encoder {}", self.codec, self.encoder)?;
		if self.other_gpu {
			write!(f, " on another GPU")?;
		}
		if !self.source.is_empty() {
			write!(f, ", capture {}", self.source)?;
		}
		Ok(())
	}
}

/// The stream this machine showed last.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClientStream {
	/// The renderer's decoder and whether it is hardware (`hw` / `sw` / `na`).
	decoder: Option<(String, String)>,
	/// The renderer gave up: no decoder here shows this codec.
	failed: Option<&'static str>,
	/// Codec and encoder the remote host reported.
	host: Option<(&'static str, &'static str)>,
}

impl fmt::Display for ClientStream {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match &self.decoder {
			Some((name, hw)) => {
				let kind = match hw.as_str() {
					"hw" => "hardware",
					"sw" => "software",
					_ => "hardware or software unknown",
				};
				write!(f, "decoder {name} ({kind})")?;
			}
			None => write!(f, "decoder unknown")?,
		}
		if let Some(codec) = self.failed {
			write!(f, ", gave up: nothing here decodes this {codec} stream")?;
		}
		if let Some((codec, encoder)) = self.host {
			write!(f, ", {codec} from a host with {encoder}")?;
		}
		Ok(())
	}
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Journal {
	pub(crate) encoders: Vec<EncoderProbe>,
	pub(crate) decoder_error: Option<String>,
	pub(crate) gstreamer: Option<String>,
	pub(crate) last_host: Option<HostStream>,
	pub(crate) last_client: Option<ClientStream>,
	/// The GPUs and drivers when the probes started; `None` = not known.
	pub(super) gpus: Option<Vec<Gpu>>,
}

impl Journal {
	/// Record one probe result; a repeated probe replaces its older result in place.
	pub(super) fn note(&mut self, family: &str, backend: &str, codec: &str, outcome: Outcome) {
		let cap = |s: String| s.chars().take(RAW_MAX).collect::<String>();
		let outcome = match outcome {
			Outcome::Failed(s) => Outcome::Failed(cap(s)),
			Outcome::Skipped(s) => Outcome::Skipped(cap(s)),
			o => o,
		};
		match self.encoders.iter_mut().find(|p| p.family == family && p.backend == backend && p.codec == codec) {
			Some(p) => p.outcome = outcome,
			None => self.encoders.push(EncoderProbe {
				family: family.into(),
				backend: backend.into(),
				codec: codec.into(),
				outcome,
			}),
		}
	}
}

static JOURNAL: Mutex<Journal> = Mutex::new(Journal {
	encoders: Vec::new(),
	decoder_error: None,
	gstreamer: None,
	last_host: None,
	last_client: None,
	gpus: None,
});

fn with<R>(f: impl FnOnce(&mut Journal) -> R) -> R {
	f(&mut JOURNAL.lock().unwrap_or_else(|e| e.into_inner()))
}

pub(crate) fn snapshot() -> Journal {
	with(|j| j.clone())
}

/// One encoder probe finished (or was left out on purpose).
pub(crate) fn note(family: &str, backend: &str, codec: &str, outcome: Outcome) {
	with(|j| j.note(family, backend, codec, outcome));
}

/// [`note`] for a probe that returns `Ok` or the reason it failed.
pub(crate) fn note_result(family: &str, backend: &str, codec: &str, result: &Result<(), String>) {
	note(
		family,
		backend,
		codec,
		match result {
			Ok(()) => Outcome::Ok,
			Err(why) => Outcome::Failed(why.clone()),
		},
	);
}

/// The GPUs the probes run on.
pub(super) fn note_gpus(gpus: Option<Vec<Gpu>>) {
	with(|j| j.gpus = gpus);
}

/// The renderer's decoder probe: `None` = it answered.
pub(crate) fn note_decoder_probe(error: Option<String>) {
	with(|j| j.decoder_error = error);
}

/// The GStreamer the encoder probes ran on, from `gst-launch-1.0 --version`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn note_gstreamer(version_output: Option<&str>, bundled: bool) {
	let text = match version_output.map(gst_version) {
		None => "not installed".to_string(),
		Some(v) => format!("{} ({})", v.unwrap_or("version unknown"), if bundled { "bundled" } else { "system" }),
	};
	with(|j| j.gstreamer = Some(text));
}

/// `1.20.3` out of `gst-launch-1.0 version 1.20.3\nGStreamer 1.20.3\n…`.
fn gst_version(out: &str) -> Option<&str> {
	let v = out.lines().find_map(|l| l.trim().strip_prefix("GStreamer "))?.split_whitespace().next()?;
	v.starts_with(|c: char| c.is_ascii_digit()).then_some(v)
}

/// A host stream started (or moved to another encoder): its stats label
/// (`H.265 · NVIDIA NVENC · 1080p · …`) and the capture it uses (empty = keep the known one).
pub(crate) fn note_host_stream(label: &str, source: &str) {
	let Some((codec, encoder)) = parse_label(label) else { return };
	let other_gpu = label.split(" · ").nth(1).is_some_and(|e| e.ends_with(OTHER_GPU));
	// The measured path may encode on the display GPU instead of NVENC.
	let encoder = if source.ends_with("-mf") { "Media Foundation" } else { encoder };
	with(|j| {
		let source = match (&j.last_host, source) {
			(Some(h), "") if h.codec == codec && h.encoder == encoder => h.source.clone(),
			_ => source.to_string(),
		};
		j.last_host = Some(HostStream { codec, encoder, other_gpu, source });
	});
}

/// A session as client starts: the decoder and host of the one before do not belong to it.
pub(crate) fn note_client_start() {
	with(|j| j.last_client = Some(ClientStream::default()));
}

/// The renderer named the decoder it runs. A renderer that gave up on one codec can go on in
/// another without a restart, so that is over.
pub(crate) fn note_client_decoder(name: &str, hw: &str) {
	let decoder = Some((name.to_string(), hw.to_string()));
	with(|j| {
		let c = j.last_client.get_or_insert_with(ClientStream::default);
		(c.decoder, c.failed) = (decoder, None);
	});
}

/// The renderer found no decoder for the stream (`vidsink-nodec <codec>`). The one it named
/// before did not work, so the report must not show it as running.
pub(crate) fn note_client_no_decoder(codec: &str) {
	let codec = match codec {
		"h264" => "H.264",
		"h265" => "HEVC",
		"av1" => "AV1",
		_ => "unknown",
	};
	with(|j| j.last_client.get_or_insert_with(ClientStream::default).failed = Some(codec));
}

/// The remote host reported its stream. Only known codec and encoder names are kept: the label
/// is text from another machine.
pub(crate) fn note_client_host(label: &str) {
	let Some(host) = parse_label(label) else { return };
	with(|j| j.last_client.get_or_insert_with(ClientStream::default).host = Some(host));
}

/// What `host/handlers.rs` (`mark_native_path`) adds to the encoder's name.
const OTHER_GPU: &str = " (other GPU)";

/// Codec and encoder of a stats label, as names from our own lists (never the text itself).
/// `None` for an error line (`!…`) or a label of another shape.
fn parse_label(label: &str) -> Option<(&'static str, &'static str)> {
	use pulsar_core::pipeline::HwEncoder as E;
	const ENCODERS: [E; 9] = [
		E::Nvenc,
		E::Amf,
		E::Vaapi,
		E::Qsv,
		E::VideoToolbox,
		E::Vulkan,
		E::MediaFoundation,
		E::Rkmpp,
		E::Software,
	];
	let mut parts = label.split(" · ");
	let codec = parts.next()?;
	let codec = [("H.264", "H.264"), ("H.265", "HEVC"), ("AV1", "AV1")]
		.into_iter()
		.find(|(wire, _)| codec == *wire || codec.strip_prefix(wire).is_some_and(|r| r.starts_with(' ')))?
		.1;
	let encoder = parts.next()?;
	let encoder = encoder.strip_suffix(OTHER_GPU).unwrap_or(encoder);
	let encoder = ENCODERS
		.iter()
		.map(|e| e.label())
		.find(|l| encoder == *l || encoder.strip_suffix(" (KMS)") == Some(*l))
		.unwrap_or("another encoder");
	Some((codec, encoder))
}

/// The line of a probe's error output that says why: the first one, because the tools print the
/// cause first and then what else failed because of it. Chatter of the libraries (GLib and
/// GStreamer warnings, `libva info`) can come before it and is only used when nothing else is there.
pub(crate) fn why(stderr: &str) -> Option<String> {
	let lines = || stderr.lines().map(str::trim).filter(|l| !l.is_empty());
	let chatter = |l: &str| {
		l.starts_with("libva info:") || l.starts_with("WARNING:") || l.contains("-WARNING **") || l.contains("-CRITICAL **")
	};
	let l = lines().find(|l| l.starts_with("ERROR: ")).or_else(|| lines().find(|l| !chatter(l))).or_else(|| lines().next())?;
	// gst-launch: `ERROR: from element /GstPipeline:pipeline0/GstNvH264Enc:nvh264enc0: <cause>`.
	let l = match l.strip_prefix("ERROR: from element ") {
		Some(rest) => rest.split_once(": ").map_or(rest, |(_, cause)| cause),
		None => l,
	};
	// ffmpeg: `[h264_nvenc @ 0x55d0c8a3f2c0] <cause>`: the address says nothing.
	let mut out = String::with_capacity(l.len());
	let mut rest = l;
	while let Some(at) = rest.find(" @ 0x") {
		out.push_str(&rest[..at]);
		rest = rest[at + 5..].trim_start_matches(|c: char| c.is_ascii_hexdigit());
	}
	out.push_str(rest);
	Some(out)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_repeated_probe_replaces_its_result_in_place() {
		let mut j = Journal::default();
		j.note("nvenc", "NVENC SDK", "h264", Outcome::Failed("no answer".into()));
		j.note("amf", "ffmpeg", "h264", Outcome::Ok);
		j.note("nvenc", "NVENC SDK", "h264", Outcome::Ok);
		assert_eq!(j.encoders.len(), 2);
		assert_eq!((j.encoders[0].family.as_str(), &j.encoders[0].outcome), ("nvenc", &Outcome::Ok));
	}

	#[test]
	fn the_cause_is_the_first_error_line_without_addresses() {
		let ff = "\n[h264_nvenc @ 0x55d0c8a3f2c0] Cannot load libcuda.so.1\n[vost#0:0/h264_nvenc @ 0x55d0c8a40000] Error while opening encoder\n";
		assert_eq!(why(ff).as_deref(), Some("[h264_nvenc] Cannot load libcuda.so.1"));
		let gst = "ERROR: from element /GstPipeline:pipeline0/GstNvH264Enc:nvh264enc0: Could not configure supporting library.\nAdditional debug info:\n";
		assert_eq!(why(gst).as_deref(), Some("Could not configure supporting library."));
		assert_eq!(why(" \n"), None);
	}

	#[test]
	fn library_chatter_is_not_the_cause() {
		let glib = "(gst-launch-1.0:4242): GStreamer-WARNING **: 10:11:12.131: Failed to load plugin\nlibva info: VA-API version 1.20.0\n";
		let gst = format!("{glib}WARNING: from element /GstPipeline:pipeline0: x\nERROR: from element /GstPipeline:pipeline0/GstVaH264Enc:e: No profile.\n");
		assert_eq!(why(&gst).as_deref(), Some("No profile."));
		assert_eq!(why(&format!("{glib}[h264_vaapi @ 0x1f] No usable encoding profile found.\n")).as_deref(), Some("[h264_vaapi] No usable encoding profile found."));
		assert_eq!(why("WARNING: erroneous pipeline: no element \"x\"\n").as_deref(), Some("WARNING: erroneous pipeline: no element \"x\""));
	}

	#[test]
	fn a_stats_label_gives_only_known_names() {
		assert_eq!(parse_label("H.265 · NVIDIA NVENC · 1080p · 60fps · 30 Mbps"), Some(("HEVC", "NVIDIA NVENC")));
		assert_eq!(parse_label("H.265 4:4:4 · NVIDIA NVENC · 1080p"), Some(("HEVC", "NVIDIA NVENC")));
		assert_eq!(parse_label("H.264 · Rockchip MPP (KMS) · 1080p"), Some(("H.264", "Rockchip MPP")));
		assert_eq!(
			parse_label("H.264 · Media Foundation (other GPU) · 2304p (encoder limit) · 60fps"),
			Some(("H.264", "Media Foundation"))
		);
		assert_eq!(parse_label("AV1 · Bob's PC · 1080p"), Some(("AV1", "another encoder")));
		assert_eq!(parse_label("AV1 · Bob's PC (other GPU) · 1080p"), Some(("AV1", "another encoder")));
		assert_eq!(parse_label("!encoder failed · Bob's PC"), None);
		assert_eq!(parse_label("Bob's PC · NVIDIA NVENC"), None);
	}

	#[test]
	fn the_gstreamer_version_line() {
		assert_eq!(gst_version("gst-launch-1.0 version 1.20.3\nGStreamer 1.20.3\nhttps://launchpad.net\n"), Some("1.20.3"));
		assert_eq!(gst_version("nonsense"), None);
	}

	/// The only test that touches the process-wide journal.
	#[test]
	fn the_last_streams_are_remembered() {
		note_host_stream("H.265 · NVIDIA NVENC · 1080p", "");
		note_host_stream("H.265 · NVIDIA NVENC · 1080p", "wgc");
		note_host_stream("H.265 · NVIDIA NVENC · 1080p", "");
		assert_eq!(snapshot().last_host.unwrap().to_string(), "HEVC, encoder NVIDIA NVENC, capture wgc");
		note_host_stream("H.265 · NVIDIA NVENC · 1080p", "dxgi-mf");
		assert_eq!(snapshot().last_host.unwrap().to_string(), "HEVC, encoder Media Foundation, capture dxgi-mf");
		note_host_stream("H.264 · Media Foundation (other GPU) · 1080p", "dxgi-mf");
		assert_eq!(snapshot().last_host.unwrap().to_string(), "H.264, encoder Media Foundation on another GPU, capture dxgi-mf");
		note_host_stream("H.264 · Software (CPU) · 1080p", "wgc-sw");
		assert_eq!(snapshot().last_host.unwrap().to_string(), "H.264, encoder Software (CPU), capture wgc-sw");
		// The host's label usually comes before the renderer names its decoder.
		note_client_start();
		note_client_host("H.265 · VA-API · 1080p");
		note_client_decoder("hevc_rkmpp", "hw");
		assert_eq!(
			snapshot().last_client.unwrap().to_string(),
			"decoder hevc_rkmpp (hardware), HEVC from a host with VA-API"
		);
		// It named a decoder, then gave up on the stream.
		note_client_no_decoder("h265");
		assert_eq!(
			snapshot().last_client.unwrap().to_string(),
			"decoder hevc_rkmpp (hardware), gave up: nothing here decodes this HEVC stream, HEVC from a host with VA-API"
		);
		// The same renderer goes on in another codec.
		note_client_host("H.264 · VA-API · 1080p");
		note_client_decoder("h264_rkmpp", "hw");
		assert_eq!(
			snapshot().last_client.unwrap().to_string(),
			"decoder h264_rkmpp (hardware), H.264 from a host with VA-API"
		);
		note_client_start();
		assert_eq!(snapshot().last_client.unwrap().to_string(), "decoder unknown");
	}
}
