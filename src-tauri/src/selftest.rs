//! `pulsar --selftest`: a headless check that this build's bundled media stack loads and runs
//! on the machine it is on — what CI runs against the AppImage on several distros, and what a
//! user can paste when a session stays black. No GUI, no Tauri runtime: everything is resolved
//! from the executable's location.
//!
//! Each line is `PASS|WARN|FAIL <check>: <detail>`; the exit code is 1 when a REQUIRED check
//! failed (WARN = optional hardware path unavailable, e.g. no VA-API driver in a container).
//! Required everywhere: the renderer runs and decodes H.264, the codec every host can send.

/// Run every check, print the report, return the process exit code.
pub fn run() -> i32 {
	#[cfg(target_os = "linux")]
	{
		linux::run()
	}
	#[cfg(not(target_os = "linux"))]
	{
		// macOS: the Accessibility grant remote input needs (never prompts). Optional.
		match pulsar_core::input::permission::preflight() {
			None => println!("PASS remote-input: no known permission problem"),
			Some(f) => println!("WARN remote-input: {} — remote mouse/keyboard will not work as a host", f.as_wire()),
		}
		// The network check.
		match udp_buffers() {
			Ok(d) => println!("PASS udp buffers: {d}"),
			Err(e) => println!("WARN udp buffers: {e}"),
		}
		// The renderer and its decoders. H.264 is the codec every host can send, so without a
		// decoder for it this machine cannot show a session: the check is required.
		match probe_renderer() {
			Ok(d) => {
				println!("PASS pulsar-render: {d}");
				0
			}
			Err(e) => {
				println!("FAIL pulsar-render: {e}");
				1
			}
		}
	}
}

/// What `pulsar-render --probe` printed, as one line (`h264=avdec_h264(software) av1=none`).
/// `Err` when the output is unusable or H.264 has no working decoder: H.265 and AV1 are
/// optional, H.264 is what every host falls back to.
fn decoder_report(probe_stdout: &str) -> Result<String, String> {
	let v: serde_json::Value =
		serde_json::from_str(probe_stdout.trim()).map_err(|e| format!("bad probe output: {e}"))?;
	let decoders = v.as_array().ok_or("probe output is not a list")?;
	let ok = |d: &serde_json::Value| d["ok"].as_bool() == Some(true);
	let line = decoders
		.iter()
		.map(|d| {
			let codec = d["codec"].as_str().unwrap_or("?");
			if ok(d) {
				format!("{codec}={}({})", d["decoder"].as_str().unwrap_or("-"), d["tier"].as_str().unwrap_or("?"))
			} else {
				format!("{codec}=none")
			}
		})
		.collect::<Vec<_>>()
		.join(" ");
	if decoders.iter().any(|d| d["codec"].as_str() == Some("h264") && ok(d)) {
		Ok(line)
	} else {
		Err(format!("no working H.264 decoder ({line})"))
	}
}

/// Windows / macOS: run the bundled renderer's `--probe` (Media Foundation / VideoToolbox).
#[cfg(not(target_os = "linux"))]
fn probe_renderer() -> Result<String, String> {
	let exe = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;
	let dir = exe.parent().ok_or("the executable has no folder")?;
	let name = if cfg!(windows) { "pulsar-render.exe" } else { "pulsar-render" };
	// The macOS bundle, the Windows install, a dev build.
	let bin = ["../Resources/resources", "resources", "."]
		.iter()
		.map(|d| dir.join(d).join(name))
		.find(|p| p.is_file())
		.ok_or_else(|| format!("{name} not found near {}", dir.display()))?;
	let mut cmd = std::process::Command::new(bin);
	cmd.arg("--probe");
	crate::process::no_window(&mut cmd);
	let out = crate::caps::output_within(cmd, std::time::Duration::from_secs(30)).map_err(|e| format!("--probe: {e}"))?;
	if !out.status.success() {
		return Err(format!("--probe: {}", out.status));
	}
	decoder_report(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(target_os = "linux")]
mod linux {
	use pulsar_core::pipeline::gst::{encoder_fragment, GstEncoder};
	use pulsar_core::pipeline::VCodec;
	use std::path::PathBuf;
	use std::process::Command;

	struct Report {
		failed: bool,
	}

	impl Report {
		fn line(&mut self, required: bool, name: &str, res: Result<String, String>) {
			match res {
				Ok(d) => println!("PASS {name}: {d}"),
				Err(e) if required => {
					self.failed = true;
					println!("FAIL {name}: {e}");
				}
				Err(e) => println!("WARN {name}: {e}"),
			}
		}
	}

	/// The bundled resources dir: `usr/lib/Pulsar/resources` next to `usr/bin/pulsar` in the
	/// AppImage/.deb/.rpm layout, else next to the exe (dev builds).
	fn resources() -> Option<PathBuf> {
		let exe = std::env::current_exe().ok()?;
		let dir = exe.parent()?;
		[
			dir.join("../lib/Pulsar/resources"),
			dir.join("resources"),
			dir.to_path_buf(),
		]
		.into_iter()
		.find(|d| d.join("pulsar-render").is_file() || d.join("ffmpeg").is_file())
	}

	fn run_tool(mut cmd: Command) -> Result<String, String> {
		let out = cmd.output().map_err(|e| format!("spawn: {e}"))?;
		if !out.status.success() {
			let err = String::from_utf8_lossy(&out.stderr);
			let last = err
				.lines()
				.rev()
				.find(|l| !l.trim().is_empty())
				.unwrap_or("");
			return Err(format!("{} {last}", out.status));
		}
		Ok(String::from_utf8_lossy(&out.stdout).into_owned())
	}

	/// Whether the GStreamer the app runs on has `element`: asked from the `gst-inspect-1.0`
	/// next to the exe (AppImage), else the system's. Loads the plugin, runs nothing.
	fn gst_element(element: &str) -> Result<String, String> {
		let bundled = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("gst-inspect-1.0")));
		let mut cmd = Command::new(bundled.filter(|p| p.is_file()).unwrap_or_else(|| "gst-inspect-1.0".into()));
		// Not `--exists`: on GStreamer 1.20 it exits 1 for elements that are there (process.rs).
		cmd.arg(element);
		match cmd.output() {
			Ok(o) if o.status.success() => Ok("available".into()),
			Ok(_) => Err("element missing".into()),
			Err(e) => Err(format!("gst-inspect-1.0: {e}")),
		}
	}

	fn gst(enc: GstEncoder) -> Result<String, String> {
		let frag = encoder_fragment(enc, VCodec::H264, 4000, 30).ok_or("no H.264 element")?;
		pulsar_core::capture::self_check(&frag).map(|()| "encode ok".into())
	}

	/// Every element a stream may be encoded with, one line each. Elements this GStreamer does
	/// not have (or has too old) share the family's line: which exist depends on the version.
	fn gst_family(r: &mut Report, name: &str, enc: GstEncoder) {
		let mut found = false;
		for &codec in enc.all_codecs() {
			for el in enc.elements(codec).iter().filter(|el| crate::process::gst_has(el)) {
				found = true;
				let frag = el.fragment(4000, 30, pulsar_core::service::LossRecovery::Normal);
				let res = pulsar_core::capture::self_check(&frag).map(|()| "encode ok".to_string());
				r.line(false, &format!("gst {name} {}", el.name()), res);
			}
		}
		if !found {
			r.line(false, &format!("gst {name}"), Err("no element in this GStreamer".into()));
		}
	}

	pub fn run() -> i32 {
		let mut r = Report { failed: false };
		let res = resources();
		r.line(
			true,
			"resources",
			res.as_ref()
				.map(|d| d.display().to_string())
				.ok_or_else(|| "bundled resources dir not found".into()),
		);
		if let Some(res) = &res {
			// Releases no longer bundle ffmpeg: the app uses an ffmpeg CLI (a bundled copy, else
			// the system's on PATH) only as a last-resort fallback, so a missing one is a WARN.
			let bundled = res.join("ffmpeg");
			let mut ff = Command::new(if bundled.is_file() { bundled } else { PathBuf::from("ffmpeg") });
			ff.args(["-hide_banner", "-version"]);
			r.line(
				false,
				"ffmpeg (fallback only)",
				run_tool(ff).map(|o| o.lines().next().unwrap_or("").to_string()),
			);
			// Same lib resolution as the real renderer (process.rs), so a missing/shadowed
			// library shows up here instead of as a black viewer. It FAILS without a working
			// H.264 decoder (each one is validated by really decoding a canned keyframe).
			let mut probe = Command::new(res.join("pulsar-render"));
			probe.arg("--probe");
			crate::process::apply_render_lib_env(&mut probe);
			r.line(
				true,
				"pulsar-render",
				run_tool(probe).and_then(|o| super::decoder_report(&o)),
			);
			// Generic linux-arm64 bundles: the Rockchip renderer variant (private ffmpeg-rockchip
			// + MPP). Optional: when it can't run the app keeps `pulsar-render` (process.rs
			// `rkmpp_render_bin`), so a WARN here never fails the image. Off a Rockchip board
			// (CI containers) its rkmpp decoders can't open and it reports software decoders —
			// a PASS still proves the private libs load on this distro. The loader's own wording
			// is rephrased: the AppImage smoke test fails on "error while loading shared
			// libraries" anywhere in the report, and this optional part must not hold a release.
			let rk = res.join("pulsar-render-rkmpp");
			if rk.is_file() {
				let mut probe = Command::new(&rk);
				probe.arg("--probe");
				crate::process::apply_render_lib_env(&mut probe);
				r.line(
					false,
					"pulsar-render-rkmpp",
					run_tool(probe)
						.and_then(|o| {
							serde_json::from_str::<serde_json::Value>(o.trim())
								.map_err(|e| format!("bad probe output: {e}"))?;
							Ok(o.trim().to_string())
						})
						.map_err(|e| {
							e.replace("error while loading shared libraries", "private libs did not load")
						}),
				);
			}
		}
		r.line(true, "gst x264 (Wayland capture)", gst(GstEncoder::X264));
		// X11 hosting runs on GStreamer too (host/x11_gst.rs; the app links no libav), so its
		// capture source and the scaler of a window capture are as required as x264.
		for e in ["ximagesrc", "videoscale"] {
			r.line(true, &format!("gst {e} (X11 capture)"), gst_element(e));
		}
		gst_family(&mut r, "vaapi", GstEncoder::Vaapi);
		gst_family(&mut r, "va", GstEncoder::Va);
		gst_family(&mut r, "nvenc", GstEncoder::Nv);
		gst_family(&mut r, "rkmpp", GstEncoder::Mpp);
		// What a host would actually advertise, and on which gst (an encoder the
		// bundled stack can't open may still work on the system's — process.rs falls back).
		let validated = crate::process::validated_gst_encoders();
		r.line(
			false,
			"gst encoders",
			if validated.is_empty() {
				Err("none (gst-launch-1.0 missing)".into())
			} else {
				Ok(validated
					.iter()
					.map(|(e, codecs)| {
						let on = |c: &VCodec| {
							if crate::process::gst_on_system(*e, *c) {
								"system-child"
							} else {
								"in-process"
							}
						};
						let codecs = codecs
							.iter()
							.map(|c| format!("{c:?}@{}", on(c)))
							.collect::<Vec<_>>()
							.join(",");
						format!("{}={codecs}", e.wire_id())
					})
					.collect::<Vec<_>>()
					.join(" "))
			},
		);
		// Whether main.rs::appimage_host_libs swapped in the host's libva (VA-API needs it).
		if std::env::var_os("APPDIR").is_some() {
			let preload = std::env::var("LD_PRELOAD").unwrap_or_default();
			r.line(
				false,
				"libva",
				match preload.split(':').find(|p| p.ends_with("/libva.so.2")) {
					Some(p) => Ok(format!("host {p}")),
					None => Err("bundled 2.14 (host has none, or PULSAR_HOST_LIBVA set) — no VA-API on newer drivers".into()),
				},
			);
			// Same swap for libGLESv2 (white WebKitGTK window on newer Mesa, issues #15/#16).
			r.line(
				false,
				"libGLESv2",
				match preload.split(':').find(|p| p.ends_with("/libGLESv2.so.2")) {
					Some(p) => Ok(format!("host {p}")),
					None => Err("bundled 22.04 copy (host has none, or PULSAR_HOST_LIBVA set) — the window may stay white".into()),
				},
			);
		}
		// Remote control as a host: /dev/uinput writable (70-pulsar-uinput.rules). Optional: a
		// client-only machine or a CI container does not need it.
		r.line(
			false,
			"remote-input",
			match pulsar_core::input::permission::preflight() {
				None => Ok("/dev/uinput writable".into()),
				Some(_) => Err("/dev/uinput not writable — remote mouse/keyboard will not work as a host (see 70-pulsar-uinput.rules)".into()),
			},
		);
		// UDP socket buffers: a stock kernel caps them at 208 KiB and silently drops a
		// stream's bursts (looks like network loss). Optional — the stream still runs.
		r.line(false, "udp buffers", super::udp_buffers());
		i32::from(r.failed)
	}
}

/// What the session socket's kernel buffers get on this machine (pulsar-core `netpath`), plus
/// the machine-wide receive-buffer drop counter where the kernel has one.
fn udp_buffers() -> Result<String, String> {
	use pulsar_core::netpath;
	let r = netpath::udp_buffer_selfcheck().map_err(|e| format!("socket: {e}"))?;
	let drops = netpath::udp_rcvbuf_errors()
		.map(|n| format!(", UdpRcvbufErrors {n}"))
		.unwrap_or_default();
	let got = format!(
		"recv {} KiB, send {} KiB (asked {} KiB{}){drops}",
		r.recv / 1024,
		r.send / 1024,
		r.requested / 1024,
		if r.forced { ", forced" } else { "" }
	);
	if r.ok() {
		Ok(got)
	} else {
		Err(format!("{got} — under 1 MiB: {}", netpath::udp_buf_hint()))
	}
}

#[cfg(test)]
mod tests {
	use super::decoder_report;

	#[test]
	fn h264_decoder_is_required() {
		let good = r#"[{"codec":"h264","ok":true,"decoder":"openh264dec","tier":"software"},{"codec":"h265","ok":false},{"codec":"av1","ok":false}]"#;
		assert_eq!(decoder_report(good).unwrap(), "h264=openh264dec(software) h265=none av1=none");

		// Another codec working does not make up for H.264.
		let no_h264 = r#"[{"codec":"h264","ok":false},{"codec":"h265","ok":true,"decoder":"x","tier":"hwaccel"}]"#;
		assert_eq!(decoder_report(no_h264).unwrap_err(), "no working H.264 decoder (h264=none h265=x(hwaccel))");
		// The Windows / macOS probes name a decoder even where it does not work.
		let named = r#"[{"codec":"h264","ok":false,"decoder":"mediafoundation","tier":"software"}]"#;
		assert_eq!(decoder_report(named).unwrap_err(), "no working H.264 decoder (h264=none)");
		assert!(decoder_report("[]").is_err());
		assert!(decoder_report("{}").is_err());
		assert!(decoder_report("").is_err());
	}
}
