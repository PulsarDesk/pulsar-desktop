//! "Copy hardware report" (Settings → General → Diagnostics): a short plain-text summary of
//! this machine's GPUs and of which video encoders / decoders work on it, for the GitHub form
//! `.github/ISSUE_TEMPLATE/hardware-report.yml`. Always English, whatever the UI language.
//!
//! - **No probe runs here.** The encoder results are what the app's own probes wrote into
//!   [`journal`] while they ran (startup, or a stream start), the decoder results are
//!   `AppState::local_caps`. Whatever has no result yet says "not probed yet". This matters:
//!   an encoder test can hang a GPU driver, and Media Foundation AV1 encoding has crashed whole
//!   Snapdragon machines.
//! - **Privacy.** [`system`] never reads names of displays, windows, networks or devices, nor
//!   serial numbers, and [`HwReport::render`] sends every value through [`scrub::Scrubber`]
//!   (user, host, paths, addresses, IDs). The user sees the text before sharing it.
//! - **One data structure.** [`HwReport`] knows nothing about GStreamer, an installed ffmpeg or the native
//!   encoders: a probe is a family, the backend that ran it, a codec and an [`Outcome`]. A
//!   change of the probes only has to keep calling [`journal::note`].

pub(crate) mod journal;
mod scrub;
mod system;
#[cfg(test)]
mod tests;

/// The GitHub form. Fixed here, so the webview cannot make the app open another address.
const FORM_URL: &str = "https://github.com/PulsarDesk/pulsar-desktop/issues/new?template=hardware-report.yml";

/// Longest failure reason in the report (characters, after scrubbing).
const REASON_MAX: usize = 160;

/// What a probe said about one codec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
	Ok,
	/// The probe ran and failed; the reason in the tool's or driver's own words.
	Failed(String),
	/// Not probed on purpose.
	Skipped(String),
	/// The app offers it without a probe.
	Assumed,
}

/// One encoder probe result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EncoderProbe {
	/// Wire id of the encoder family (`nvenc`, `vaapi`, …).
	pub(crate) family: String,
	/// What ran the probe (`NVENC SDK`, `native, AMD GPU`, `GStreamer bundled`, `installed ffmpeg`, …),
	/// with the GPU node if any.
	pub(crate) backend: String,
	/// `h264` / `h265` / `av1`.
	pub(crate) codec: String,
	pub(crate) outcome: Outcome,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DecoderProbe {
	codec: String,
	name: String,
	tier: String,
	hw: bool,
	ten_bit: bool,
	incompatible_with: Vec<String>,
	outcome: Outcome,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Gpu {
	name: String,
	vendor: String,
	driver: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Display {
	width: u32,
	height: u32,
	/// 0 = unknown.
	hz: u32,
	primary: bool,
	/// `None` = this OS does not tell the app.
	hdr: Option<bool>,
}

/// Everything the report says. Plain data: [`collect`] fills it, [`HwReport::render`] prints it.
#[derive(Clone, Debug, Default)]
struct HwReport {
	version: String,
	package: String,
	os: String,
	cpu: String,
	/// `None` = the system did not answer in time.
	gpus: Option<Vec<Gpu>>,
	displays: Option<Vec<Display>>,
	/// Linux: session type and desktop.
	session: Option<String>,
	/// Linux: version and stack.
	gstreamer: Option<String>,
	capture: Vec<String>,
	/// The startup probe has finished.
	probed: bool,
	/// The GPUs or their drivers are not the ones the probes ran on.
	gpus_changed: bool,
	encoders: Vec<EncoderProbe>,
	decoders: Vec<DecoderProbe>,
	/// Why the renderer's decoder probe gave no result.
	decoder_error: Option<String>,
	last_host: Option<String>,
	last_client: Option<String>,
}

const NOT_PROBED: &str = "not probed yet";
const UNKNOWN: &str = "unknown";

fn codec_label(id: &str) -> &str {
	match id {
		"h264" => "H.264",
		"h265" => "HEVC",
		"av1" => "AV1",
		other => other,
	}
}

fn or_unknown(s: String) -> String {
	if s.trim().is_empty() {
		UNKNOWN.into()
	} else {
		s
	}
}

impl HwReport {
	/// The report text. Every value goes through `s`: [`scrub::Scrubber::field`] for values the
	/// app read itself, [`scrub::Scrubber::message`] for text a driver or tool wrote.
	fn render(&self, s: &scrub::Scrubber) -> String {
		let mut out = String::from("Pulsar hardware report\n");
		let mut line = |k: &str, v: String| out.push_str(&format!("{k}: {}\n", or_unknown(v)));

		line("Pulsar", format!("{} ({})", s.field(&self.version), s.field(&self.package)));
		line("OS", s.field(&self.os));
		line("CPU", s.field(&self.cpu));
		match &self.gpus {
			None => line("GPU", "the system did not answer in time".into()),
			Some(g) if g.is_empty() => line("GPU", "none found".into()),
			Some(g) => {
				for g in g {
					let v = format!(
						"{} [{}], driver {}",
						or_unknown(s.field(&g.name)),
						or_unknown(s.field(&g.vendor)),
						or_unknown(s.field(&g.driver))
					);
					line("GPU", v);
				}
			}
		}
		if let Some(v) = &self.session {
			line("Session", s.field(v));
		}
		if let Some(v) = &self.gstreamer {
			line("GStreamer", s.field(v));
		}
		match &self.displays {
			None => line("Display", "the system did not answer in time".into()),
			Some(d) if d.is_empty() => line("Display", "none found".into()),
			Some(d) => {
				for d in d {
					let hz = if d.hz == 0 { "refresh rate unknown".to_string() } else { format!("{} Hz", d.hz) };
					let hdr = match d.hdr {
						Some(true) => "HDR on",
						Some(false) => "HDR off",
						None => "HDR state not available on this OS",
					};
					let primary = if d.primary { ", primary" } else { "" };
					line("Display", format!("{}x{}, {hz}, {hdr}{primary}", d.width, d.height));
				}
			}
		}
		for c in &self.capture {
			line("Capture", s.field(c));
		}

		if self.gpus_changed {
			out.push_str("\nA GPU or driver changed since Pulsar started: the results below are from before. Restart Pulsar for new ones.\n");
		}
		out.push_str("\nEncoders\n");
		if self.encoders.is_empty() {
			out.push_str(&format!("  {NOT_PROBED}\n"));
		}
		for l in encoder_lines(&self.encoders, s) {
			out.push_str(&format!("  {l}\n"));
		}
		out.push_str("\nDecoders\n");
		if let Some(e) = &self.decoder_error {
			out.push_str(&format!("  the decoder probe failed: {}\n", reason(e, s)));
		}
		if self.decoders.is_empty() && self.decoder_error.is_none() {
			out.push_str(&format!("  {}\n", if self.probed { "no result" } else { NOT_PROBED }));
		}
		for d in &self.decoders {
			out.push_str(&format!("  {}\n", decoder_line(d, s)));
		}
		if !self.probed {
			out.push_str("\nThe startup probe has not finished: the lists above may be incomplete.\n");
		}

		let none = || "none since Pulsar started".to_string();
		out.push_str(&format!(
			"\nLast session as host: {}\n",
			self.last_host.as_ref().map(|v| s.field(v)).unwrap_or_else(none)
		));
		out.push_str(&format!(
			"Last session as client: {}\n",
			self.last_client.as_ref().map(|v| s.field(v)).unwrap_or_else(none)
		));
		out
	}
}

/// A driver message: scrubbed first, cut after (a cut path or name could slip past the scrubber).
fn reason(raw: &str, s: &scrub::Scrubber) -> String {
	let clean = s.message(raw);
	if clean.chars().count() <= REASON_MAX {
		return clean;
	}
	let mut cut: String = clean.chars().take(REASON_MAX).collect();
	cut.push_str("...");
	cut
}

/// One line per family + backend; codecs with the same outcome share one entry.
fn encoder_lines(probes: &[EncoderProbe], s: &scrub::Scrubber) -> Vec<String> {
	let mut groups: Vec<((&str, &str), Vec<(Vec<&str>, String)>)> = Vec::new();
	for p in probes {
		let key = (p.family.as_str(), p.backend.as_str());
		let at = groups.iter().position(|g| g.0 == key).unwrap_or_else(|| {
			groups.push((key, Vec::new()));
			groups.len() - 1
		});
		let text = match &p.outcome {
			Outcome::Ok => "ok".to_string(),
			Outcome::Failed(why) => format!("failed: {}", reason(why, s)),
			Outcome::Skipped(why) => format!("not probed: {}", reason(why, s)),
			Outcome::Assumed => "offered without a probe".to_string(),
		};
		let entries = &mut groups[at].1;
		match entries.iter_mut().find(|e| e.1 == text) {
			Some(e) => e.0.push(codec_label(&p.codec)),
			None => entries.push((vec![codec_label(&p.codec)], text)),
		}
	}
	groups
		.into_iter()
		.map(|((family, backend), entries)| {
			let entries: Vec<String> = entries.iter().map(|(c, t)| format!("{} {t}", s.field(&c.join("/")))).collect();
			format!("{} ({}): {}", s.field(family), s.field(backend), entries.join("; "))
		})
		.collect()
}

fn decoder_line(d: &DecoderProbe, s: &scrub::Scrubber) -> String {
	let codec = s.field(codec_label(&d.codec));
	let state = match &d.outcome {
		Outcome::Ok => "ok",
		Outcome::Assumed => "assumed, not probed",
		Outcome::Failed(why) => return format!("{codec}: failed: {}", reason(why, s)),
		Outcome::Skipped(why) => return format!("{codec}: not probed: {}", reason(why, s)),
	};
	let mut v = format!(
		"{codec}: {state}, {}, {} ({})",
		if d.hw { "hardware" } else { "software" },
		or_unknown(s.field(&d.name)),
		or_unknown(s.field(&d.tier))
	);
	if d.ten_bit {
		v.push_str(", 10-bit HDR ok");
	}
	if !d.incompatible_with.is_empty() {
		v.push_str(&format!(", not with streams from {}", s.field(&d.incompatible_with.join("/"))));
	}
	v
}

/// The encoder list: every journaled probe, then what the app offers without having probed it
/// (software encoding today), read from the caps so this stays true when the probes change.
fn encoder_probes(journaled: Vec<EncoderProbe>, caps: Option<&crate::caps::LocalCaps>) -> Vec<EncoderProbe> {
	let mut out = journaled;
	let probed: Vec<(String, String)> = out.iter().map(|p| (p.family.clone(), p.codec.clone())).collect();
	for e in caps.map(|c| c.encoders.as_slice()).unwrap_or_default() {
		// A journaled family may carry more detail after its id ("vaapi, va plugin").
		let known = |c: &str| probed.iter().any(|(f, codec)| f.split(',').next() == Some(e.id.as_str()) && codec == c);
		let backend = match e.backend.as_str() {
			// Pulsar brings none: it is the user's own.
			"ffmpeg" => "installed ffmpeg",
			"gst" => "GStreamer",
			b => b,
		};
		out.extend(e.codecs.iter().filter(|c| !known(c)).map(|c| EncoderProbe {
			family: e.id.clone(),
			backend: backend.into(),
			codec: c.clone(),
			outcome: Outcome::Assumed,
		}));
	}
	out
}

/// `error` = the renderer probe gave no result, so the caps hold the app's built-in guess.
fn decoder_probes(caps: Option<&crate::caps::LocalCaps>, error: bool) -> Vec<DecoderProbe> {
	caps.map(|c| c.decoders.as_slice())
		.unwrap_or_default()
		.iter()
		.map(|d| DecoderProbe {
			codec: d.codec.clone(),
			name: d.name.clone(),
			tier: d.tier.clone(),
			hw: d.hw,
			ten_bit: d.ten_bit,
			incompatible_with: d.incompatible_with.clone(),
			outcome: match (d.ok, error) {
				(true, false) => Outcome::Ok,
				(true, true) => Outcome::Assumed,
				// Windows: a GPU here has it (`DecoderCap::name`).
				(false, _) if d.name == "store-extension-missing" => {
					Outcome::Failed("the Microsoft Store video extension is not installed".into())
				}
				(false, _) => Outcome::Failed("no working decoder found".into()),
			},
		})
		.collect()
}

/// The startup probe begins: remember the GPUs and drivers its results belong to. On its own
/// thread, so a slow answer does not hold the probe. Not on macOS, where the driver is part of
/// the system and the query starts a program.
pub(crate) fn note_probe_start() {
	if cfg!(target_os = "macos") {
		return;
	}
	std::thread::spawn(|| journal::note_gpus(system::gpus()));
}

/// The same GPUs with the same drivers, in any order (the order follows the primary display).
/// Unknown on either side = no claim.
fn gpus_changed(then: Option<&[Gpu]>, now: Option<&[Gpu]>) -> bool {
	let sorted = |g: &[Gpu]| {
		let mut v: Vec<_> = g.iter().map(|g| (g.name.clone(), g.driver.clone())).collect();
		v.sort();
		v
	};
	then.zip(now).is_some_and(|(a, b)| sorted(a) != sorted(b))
}

/// Blocking (display and registry / sysfs queries): call on a worker thread.
fn collect(app: &tauri::AppHandle) -> (HwReport, scrub::Scrubber) {
	use tauri::Manager;
	let state = app.state::<crate::state::AppState>();
	let caps = state.local_caps.lock().unwrap().clone();
	let (relay, device_name) = {
		let c = state.config.lock().unwrap();
		(c.relay.clone(), c.device_name.clone())
	};
	let capture_setting = state.stream_cfg.lock().unwrap().capture.clone();
	let j = journal::snapshot();
	let gpus = system::gpus();
	let report = HwReport {
		version: app.package_info().version.to_string(),
		package: system::package(),
		os: system::os(),
		cpu: system::cpu(),
		gpus_changed: gpus_changed(j.gpus.as_deref(), gpus.as_deref()),
		gpus,
		displays: system::displays(),
		session: system::session(),
		gstreamer: cfg!(target_os = "linux").then(|| j.gstreamer.clone().unwrap_or_else(|| "not checked yet".into())),
		capture: system::capture(&capture_setting),
		probed: caps.is_some(),
		encoders: encoder_probes(j.encoders, caps.as_ref()),
		decoders: decoder_probes(caps.as_ref(), j.decoder_error.is_some()),
		decoder_error: j.decoder_error,
		last_host: j.last_host.map(|h| h.to_string()),
		last_client: j.last_client.map(|c| c.to_string()),
	};
	(report, scrub::Scrubber::for_this_machine(&[relay, device_name]))
}

/// The report text for the Settings dialog. Starts no encoder, decoder or capture.
#[tauri::command]
pub(crate) async fn hardware_report(app: tauri::AppHandle) -> Result<String, String> {
	tauri::async_runtime::spawn_blocking(move || {
		let (report, scrubber) = collect(&app);
		report.render(&scrubber)
	})
	.await
	.map_err(|e| e.to_string())
}

/// Open the GitHub form in the browser. Nothing is sent: the user pastes the text there.
#[tauri::command]
pub(crate) async fn open_hardware_report_form() -> Result<(), String> {
	// Blocking: Windows may load shell extensions first.
	tauri::async_runtime::spawn_blocking(|| open_url(FORM_URL)).await.map_err(|e| e.to_string())?
}

/// ShellExecuteW and not `explorer <url>`: explorer opens a folder for some URLs with a query.
#[cfg(windows)]
fn open_url(url: &str) -> Result<(), String> {
	use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
	let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
	let (verb, file) = (wide("open"), wide(url));
	// SAFETY: both strings are NUL-terminated and outlive the call; the rest may be null.
	let h = unsafe {
		ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL)
	};
	// A value above 32 means success.
	if h as isize > 32 {
		Ok(())
	} else {
		Err(format!("no browser opened (code {})", h as isize))
	}
}

#[cfg(not(windows))]
fn open_url(url: &str) -> Result<(), String> {
	let (program, arg) = crate::library_scan::uri_launch(url);
	let mut cmd = std::process::Command::new(&program);
	cmd.arg(arg);
	// The browser must not keep a session boost (pulsar-prio).
	pulsar_prio::unboost_command(&mut cmd);
	let mut child = cmd.spawn().map_err(|e| format!("{program}: {e}"))?;
	// Reap it, so no zombie stays behind.
	std::thread::spawn(move || {
		let _ = child.wait();
	});
	Ok(())
}
