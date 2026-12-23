//! Linux: decode the units with GStreamer, already a dependency there (the host's encode and the
//! renderer's decode). They go as MP4 (`mp4mux`) through a `gst-launch-1.0` child's stdin and
//! come back as raw NV12 / P010 pictures on its stdout; only the last one is kept.
//!
//! A child, not the in-process library: a decoder plugin that crashes or hangs takes neither the
//! app nor a live session with it, and an AppImage can fall back to the system's GStreamer (and
//! its decoders), which cannot be loaded next to the bundled one.
//!
//! Decoders, first one that works: libav (`gstreamer1.0-libav`), then the plugins-bad ones the
//! .deb requires (openh264, libde265 — 8-bit only —, aom), then whatever `decodebin` finds
//! (hardware included). So HDR10 HEVC needs the libav plugin or a hardware decoder.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{Matrix, Picture, Transfer, Yuv};
use crate::replay::{Stored, VCodec};

/// All attempts together: a long 4K GOP decodes slower than it was streamed on a weak CPU.
const LIMIT: Duration = Duration::from_secs(60);

/// The pipeline stages between the MP4 on stdin and raw video.
fn decoders(codec: VCodec) -> &'static [&'static str] {
	match codec {
		VCodec::H264 => &["qtdemux ! avdec_h264", "qtdemux ! h264parse ! openh264dec", "decodebin"],
		VCodec::Hevc => &["qtdemux ! avdec_h265", "qtdemux ! h265parse ! libde265dec", "decodebin"],
		VCodec::Av1 => &["qtdemux ! av1parse ! dav1ddec", "qtdemux ! av1dec", "decodebin"],
	}
}

/// The `gst-launch-1.0` commands to try: an AppImage's own GStreamer, then the system's.
fn launchers() -> Vec<Command> {
	let mut v = Vec::new();
	if let Some(appdir) = std::env::var_os("APPDIR").filter(|d| !d.is_empty()) {
		let appdir = std::path::PathBuf::from(appdir);
		let bin = appdir.join("usr/bin/gst-launch-1.0");
		if bin.is_file() && appdir.join("usr/lib/gstreamer-1.0").is_dir() {
			// The tool has no RUNPATH into the AppImage: hand it the libraries.
			let mut lib = appdir.join("usr/lib").into_os_string();
			if let Some(cur) = std::env::var_os("LD_LIBRARY_PATH").filter(|d| !d.is_empty()) {
				lib.push(":");
				lib.push(cur);
			}
			let mut c = Command::new(bin);
			c.env("LD_LIBRARY_PATH", lib);
			v.push(c);
		}
	}
	let mut c = Command::new("gst-launch-1.0");
	pulsar_core::capture::use_system_gst_env(&mut c);
	// The H.264 / HEVC decoders the .deb / .rpm carry, in a folder GStreamer does not search.
	if let Some(p) = packaged_decoders() {
		c.arg(format!("--gst-plugin-load={}", p.display()));
	}
	v.push(c);
	v
}

/// `libgstpulsarlibav.so` of the .deb / .rpm (`scripts/gst/build-gst-libav.sh`).
fn packaged_decoders() -> Option<std::path::PathBuf> {
	let exe = std::env::current_exe().ok()?;
	let p = exe.parent()?.join("../lib/Pulsar/resources/gst-plugins/libgstpulsarlibav.so");
	p.is_file().then_some(p)
}

/// The plane layout of a raw NV12 / P010 frame (`GstVideoInfo`'s default): (stride, luma rows).
fn layout(w: usize, h: usize, p010: bool) -> (usize, usize) {
	((w * if p010 { 2 } else { 1 }).next_multiple_of(4), h.next_multiple_of(2))
}

enum Fail {
	/// `gst-launch-1.0` itself does not start.
	NoLauncher(String),
	/// This decoder did not do it.
	Decoder(String),
	TimedOut,
}

/// Run one pipeline over `mp4` and return the last whole frame of `frame` bytes.
fn run(mut cmd: Command, pipeline: &str, mp4: &std::sync::Arc<Vec<u8>>, frame: usize, until: Instant) -> Result<Vec<u8>, Fail> {
	cmd.arg("-q").args(pipeline.split_whitespace());
	cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
	let mut child = cmd.spawn().map_err(|e| Fail::NoLauncher(e.to_string()))?;
	let (Some(mut stdin), Some(mut stdout), Some(mut stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
		let _ = child.kill();
		let _ = child.wait();
		return Err(Fail::NoLauncher("no pipes".into()));
	};
	let mp4 = mp4.clone();
	// A decoder that gives up closes its end: the write fails and the thread ends.
	let feed = std::thread::spawn(move || {
		let _ = stdin.write_all(&mp4);
	});
	let errors = std::thread::spawn(move || {
		let mut v = Vec::new();
		let _ = stderr.read_to_end(&mut v);
		String::from_utf8_lossy(&v).into_owned()
	});
	let frames = std::thread::spawn(move || {
		// `last` is always a whole frame; `cur` the one coming in.
		let (mut last, mut cur) = (Vec::new(), vec![0u8; frame]);
		let mut at = 0;
		loop {
			match stdout.read(&mut cur[at..]) {
				Ok(0) => break,
				Ok(n) => at += n,
				Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
				Err(_) => break,
			}
			if at == frame {
				last.resize(frame, 0);
				std::mem::swap(&mut last, &mut cur);
				at = 0;
			}
		}
		(last, at)
	});
	let status = loop {
		match child.try_wait() {
			Ok(Some(st)) => break st,
			Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
			_ => {
				let _ = child.kill();
				let _ = child.wait();
				return Err(Fail::TimedOut);
			}
		}
	};
	let _ = feed.join();
	let errors = errors.join().unwrap_or_default();
	let (last, rest) = frames.join().unwrap_or_default();
	if !status.success() || last.is_empty() || rest != 0 {
		let why = errors.lines().map(str::trim).find(|l| l.contains("ERROR") || l.contains("erroneous")).unwrap_or("no picture came out");
		return Err(Fail::Decoder(why.to_owned()));
	}
	Ok(last)
}

pub fn last_picture(codec: VCodec, aus: &[Stored]) -> Result<Picture, String> {
	let info = crate::mp4mux::stream_info(codec, aus).ok_or("no parameter sets in the stream")?;
	let mut mp4 = Vec::new();
	crate::mp4mux::mux(&mut mp4, codec, aus)?;
	let mp4 = std::sync::Arc::new(mp4);
	let (w, h) = (info.width as usize, info.height as usize);
	let p010 = info.bit_depth > 8;
	let (stride, rows) = layout(w, h, p010);
	let until = Instant::now() + LIMIT;
	let mut why = Vec::new();
	let mut no_launcher = String::new();
	for stack in 0..launchers().len() {
		for dec in decoders(codec) {
			// `Command` is not `Clone`: a fresh one per attempt.
			let Some(cmd) = launchers().into_iter().nth(stack) else { break };
			// The size is pinned, so what comes out is exactly the frames counted here; the
			// conversion only repacks (no colour conversion: `to_rgb` does that).
			// An old libde265dec (GStreamer 1.20) passes a 10-bit picture on as 8-bit: garbage.
			let depth = if p010 { "video/x-raw,format={P010_10LE,I420_10LE} ! " } else { "" };
			let pipeline = format!(
				"fdsrc fd=0 blocksize=262144 ! {dec} ! {depth}videoconvert matrix-mode=none ! \
				 video/x-raw,format={},width={w},height={h} ! fdsink fd=1 sync=false",
				if p010 { "P010_10LE" } else { "NV12" }
			);
			match run(cmd, &pipeline, &mp4, stride * rows * 3 / 2, until) {
				Ok(buf) => {
					tracing::info!(decoder = dec, "screenshot decoded with GStreamer");
					let (matrix, transfer, full_range) = super::signalled(&info).unwrap_or((Matrix::Bt709, Transfer::Sdr, false));
					let (y, uv) = buf.split_at(stride * rows);
					let f = Yuv {
						y,
						y_stride: stride,
						uv,
						uv_stride: stride,
						width: info.width,
						height: info.height,
						p010,
						matrix,
						full_range,
						transfer,
					};
					let (rgb, tone_mapped) = super::to_rgb(&f);
					return Ok(Picture { width: f.width, height: f.height, rgb, tone_mapped });
				}
				Err(Fail::Decoder(e)) => {
					tracing::debug!(decoder = dec, error = %e, "screenshot: this GStreamer decoder did not work");
					why.push(e);
				}
				Err(Fail::NoLauncher(e)) => {
					no_launcher = e;
					break;
				}
				Err(Fail::TimedOut) => return Err(format!("the decoder did not finish in {} s", LIMIT.as_secs())),
			}
		}
	}
	if why.is_empty() {
		return Err(format!("GStreamer's gst-launch-1.0 does not start ({no_launcher}); install the GStreamer tools"));
	}
	let name = match codec {
		VCodec::H264 => "H.264",
		VCodec::Hevc => "HEVC",
		VCodec::Av1 => "AV1",
	};
	tracing::warn!(?why, "screenshot: no GStreamer decoder worked");
	Err(format!("no working GStreamer decoder for {name}; install the GStreamer libav plugin (gstreamer1.0-libav / gst-libav)"))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The last of the fixture's pictures is the blue one, whatever decoder is installed.
	/// CPU decoding of 182x102 pictures; skipped without a working GStreamer decoder unless
	/// `PULSAR_TEST_GST=1` insists.
	#[test]
	fn the_last_picture_comes_back() {
		use crate::mp4mux::tests::{clip, HDR10_HEVC, SDR_AV1, SDR_H264, SDR_HEVC};
		for (codec, es, hdr) in [
			(VCodec::H264, SDR_H264, false),
			(VCodec::Hevc, SDR_HEVC, false),
			(VCodec::Hevc, HDR10_HEVC, true),
			(VCodec::Av1, SDR_AV1, false),
		] {
			let pic = match last_picture(codec, &clip(codec, es)) {
				Ok(p) => p,
				Err(e) if std::env::var_os("PULSAR_TEST_GST").is_none() => {
					eprintln!("SKIPPED {codec:?}: {e}");
					continue;
				}
				Err(e) => panic!("{codec:?}: {e}"),
			};
			assert_eq!((pic.width, pic.height, pic.tone_mapped), (182, 102, hdr));
			for px in [0, (51 * 182 + 91) * 3, pic.rgb.len() - 3] {
				let c = &pic.rgb[px..px + 3];
				assert!(c[2] > 180 && c[0] < 60 && c[1] < 60, "{codec:?} hdr={hdr}: {c:?} is not blue");
			}
		}
	}

	/// Every decoder in the list on its own (run by hand: which ones exist depends on the
	/// machine).
	#[test]
	#[ignore]
	fn each_decoder() {
		use crate::mp4mux::tests::{clip, HDR10_HEVC, SDR_AV1, SDR_H264, SDR_HEVC};
		for (codec, es, fmt, bytes) in [
			(VCodec::H264, SDR_H264, "NV12", 1),
			(VCodec::Hevc, SDR_HEVC, "NV12", 1),
			(VCodec::Hevc, HDR10_HEVC, "P010_10LE", 2),
			(VCodec::Av1, SDR_AV1, "NV12", 1),
		] {
			let mut mp4 = Vec::new();
			crate::mp4mux::mux(&mut mp4, codec, &clip(codec, es)).unwrap();
			let mp4 = std::sync::Arc::new(mp4);
			for dec in decoders(codec) {
				let p = format!(
					"fdsrc fd=0 blocksize=262144 ! {dec} ! videoconvert matrix-mode=none ! \
					 video/x-raw,format={fmt},width=182,height=102 ! fdsink fd=1 sync=false"
				);
				let (stride, rows) = layout(182, 102, bytes == 2);
				let cmd = launchers().pop().unwrap();
				match run(cmd, &p, &mp4, stride * rows * 3 / 2, Instant::now() + LIMIT) {
					Ok(_) => eprintln!("{codec:?} {fmt} {dec}: ok"),
					Err(Fail::Decoder(e)) => eprintln!("{codec:?} {fmt} {dec}: {e}"),
					Err(Fail::NoLauncher(e)) => eprintln!("no gst-launch: {e}"),
					Err(Fail::TimedOut) => eprintln!("{codec:?} {dec}: timed out"),
				}
			}
		}
	}

	#[test]
	fn raw_frame_layout_matches_gstvideoinfo() {
		assert_eq!(layout(1920, 1080, false), (1920, 1080));
		assert_eq!(layout(1366, 767, false), (1368, 768));
		assert_eq!(layout(1366, 767, true), (2732, 768));
	}
}
