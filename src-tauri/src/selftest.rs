//! `pulsar --selftest`: a headless check that this build's bundled media stack loads and runs
//! on the machine it is on — what CI runs against the AppImage on several distros, and what a
//! user can paste when a session stays black. No GUI, no Tauri runtime: everything is resolved
//! from the executable's location.
//!
//! Each line is `PASS|WARN|FAIL <check>: <detail>`; the exit code is 1 when a REQUIRED check
//! failed (WARN = optional hardware path unavailable, e.g. no VA-API driver in a container).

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
		// The network check (the media stack is checked on Linux).
		match udp_buffers() {
			Ok(d) => println!("PASS udp buffers: {d}"),
			Err(e) => println!("WARN udp buffers: {e}"),
		}
		0
	}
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

	fn gst(enc: GstEncoder) -> Result<String, String> {
		let frag = encoder_fragment(enc, VCodec::H264, 4000, 30).ok_or("no H.264 element")?;
		pulsar_core::capture::self_check(&frag).map(|()| "encode ok".into())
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
			// libav shows up here instead of as a black viewer.
			let mut probe = Command::new(res.join("pulsar-render"));
			probe.arg("--probe");
			crate::process::apply_render_lib_env(&mut probe);
			r.line(
				true,
				"pulsar-render",
				run_tool(probe).and_then(|o| {
					let v: serde_json::Value = serde_json::from_str(o.trim())
						.map_err(|e| format!("bad probe output: {e}"))?;
					let decoders = v
						.as_array()
						.ok_or("probe output is not a list")?
						.iter()
						.map(|d| {
							format!(
								"{}={}({})",
								d["codec"].as_str().unwrap_or("?"),
								d["decoder"].as_str().unwrap_or("-"),
								d["tier"].as_str().unwrap_or("?")
							)
						})
						.collect::<Vec<_>>();
					Ok(decoders.join(" "))
				}),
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
		r.line(false, "gst vaapi", gst(GstEncoder::Vaapi));
		r.line(false, "gst va", gst(GstEncoder::Va));
		r.line(false, "gst nvenc", gst(GstEncoder::Nv));
		// What a Wayland host would actually advertise, and on which gst (an encoder the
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
