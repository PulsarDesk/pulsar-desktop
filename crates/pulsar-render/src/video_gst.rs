//! The GStreamer decode pass (the default Linux build; `video.rs` holds the libav one behind
//! the `libav` feature). A child module of `video`, so it feeds the same mailbox, flags and
//! counters the presenter and linux.rs read.
//!
//! Access units come from the Rust RTP path (`spawn_rtp_feed`, shared with libav); each goes
//! into an `appsrc → parser → decoder → appsink` pipeline (`decode::build`, gst_probe.rs). The
//! appsink callback turns every decoded sample into a presenter frame
//! (`decode::frame_from_sample`) and queues it at once, on the decoder's streaming thread — a
//! hardware decoder finishes a picture after its AU was pushed, and waiting for it on this
//! thread would add up to one AU-wait period of latency.
//!
//! The libav pass's stream rules are kept: wait for the first keyframe, loss hold, the
//! decoder-stall IDR request, the zero-output fallback to the next validated candidate, a
//! 4:4:4 keyframe → the software decoder (and back), the decoder reopen after a GL context
//! loss, and the switch timeout. Differences:
//!
//! - A pipeline rebuild (fallback, reopen, zero-copy failure, a decoder that reported an error)
//!   starts a fresh decoder, so it waits for a keyframe and asks the host for one.
//! - Access units stay in our own queue while the decoder is busy (`Pipe::busy`): `appsrc` would
//!   take them all and hide the backlog from the queue's bound.
//! - There is no libavformat demux (`PULSAR_LINUX_DEMUX=ffmpeg`), the app always names the Unix
//!   socket.

use super::*;
use crate::avshim as ff;
use crate::decode::{self, Selected, Tier};
use crate::stream::{rtp, Codec};
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer::prelude::*;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;

/// What the appsink callback shares with the decode loop.
#[derive(Default)]
struct Out {
	/// Pictures this pipeline produced.
	frames: AtomicU64,
	/// Push instants by pts, for the decode-time tile.
	pushed: Mutex<VecDeque<(u64, std::time::Instant)>>,
	/// Samples in a row that could not become a frame (e.g. an unimportable dmabuf layout).
	bad: AtomicU32,
	/// The decode loop moved on to another pipeline: whatever this one still produces is stale.
	retired: AtomicBool,
}

struct Running {
	pipe: decode::Pipe,
	out: Arc<Out>,
	dmabuf: bool,
	gen: u64,
}

/// Pictures in a row that cannot be shown before a decoder that did show some is given up.
const BAD_LIMIT: u32 = 3;

impl Running {
	fn frames(&self) -> u64 {
		self.out.frames.load(Ordering::Relaxed)
	}

	/// The decoder works but nothing of it can be shown: from the start, or since the stream
	/// changed (size, bit depth).
	fn unusable(&self) -> bool {
		let bad = self.out.bad.load(Ordering::Relaxed);
		bad >= BAD_LIMIT || (bad > 0 && self.frames() == 0)
	}

	/// Stop a pipeline whose decoder may hang, without waiting for it: `set_state(Null)` joins the
	/// streaming thread, and a wedged driver would take the decode loop down with it.
	fn abandon(self) {
		self.out.retired.store(true, Ordering::Relaxed);
		let _ = std::thread::Builder::new().name("pulsar-dec-stop".into()).spawn(move || drop(self));
	}
}

fn announce(codec: Codec, sel: &Selected, dmabuf: bool) {
	use std::io::Write;
	let hw = if sel.tier == Tier::Software { "sw" } else { "hw" };
	eprintln!(
		"pulsar-render: decoder={} tier={} node={} zero_copy={} (gstreamer)",
		sel.name,
		sel.tier.as_str(),
		sel.node.as_deref().unwrap_or("-"),
		dmabuf
	);
	println!("vidsink-dec {} {hw} {}", sel.name, sel.tier.as_str());
	let _ = std::io::stdout().flush();
	*DEC_LABEL.lock().unwrap() = format!("{} ({})", sel.name, if hw == "hw" { "HW" } else { "SW" });
	if hw == "sw" {
		report_cpu_decoding(codec);
	}
}

/// Start `sel`'s pipeline with the appsink callback that publishes frames.
fn start(codec: Codec, sel: &Selected, dmabuf: bool) -> Option<Running> {
	let pipe = match decode::build(codec, sel, dmabuf, None) {
		Ok(p) => p,
		Err(e) => {
			eprintln!("pulsar-render: {e}");
			return None;
		}
	};
	let gen = DEC_GEN.fetch_add(1, Ordering::Relaxed) + 1;
	let out = Arc::new(Out::default());
	let (o, dec) = (out.clone(), pipe.dec.downgrade());
	let mut last_pub = std::time::Instant::now();
	pipe.sink.set_callbacks(
		gst_app::AppSinkCallbacks::builder()
			.new_sample(move |sink| {
				let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
				if o.retired.load(Ordering::Relaxed) {
					return Err(gst::FlowError::Eos);
				}
				let incaps = dec.upgrade().and_then(|d| decode_input_caps(&d));
				let colour = decode::colour_of_sample(incaps.as_deref(), sample.caps());
				let mut f = match decode::frame_from_sample(&sample, colour, dmabuf) {
					Ok(f) => {
						o.bad.store(0, Ordering::Relaxed);
						f
					}
					Err(e) => {
						if o.bad.fetch_add(1, Ordering::Relaxed) == 0 {
							eprintln!("pulsar-render: decoded picture not presentable: {e}");
						}
						return Ok(gst::FlowSuccess::Ok);
					}
				};
				publish(&o, &sample, &mut f, gen, &mut last_pub);
				let nf = ff::frame_into_raw(f);
				// Loss hold: decoded against a missing reference — keep decoding, don't show.
				{
					let (show, ended) = LOSS_HOLD.lock().unwrap().on_frame(mono_ms());
					if let Some(e) = ended {
						report_hold_end(e);
					}
					if !show {
						let mut nf = nf;
						unsafe { ff::av_frame_free(&mut nf) };
						return Ok(gst::FlowSuccess::Ok);
					}
				}
				{
					let mut q = MBX.lock().unwrap();
					q.push_back(FramePtr(nf));
					while q.len() > QCAP.load(Ordering::Relaxed) {
						if let Some(old) = q.pop_front() {
							let mut o = old.0;
							unsafe { ff::av_frame_free(&mut o) };
						}
					}
				}
				notify_frame();
				Ok(gst::FlowSuccess::Ok)
			})
			.build(),
	);
	announce(codec, sel, dmabuf);
	Some(Running { pipe, out, dmabuf, gen })
}

fn decode_input_caps(dec: &gst::Element) -> Option<gst::Caps> {
	dec.static_pad("sink")?.current_caps()
}

/// Bookkeeping per decoded picture: counters, the decode-time EMA (push → picture), the
/// source-rate EMA the pacer reads, the decoder generation tag.
fn publish(o: &Out, sample: &gst::Sample, f: &mut ff::AVFrame, gen: u64, last_pub: &mut std::time::Instant) {
	if o.frames.fetch_add(1, Ordering::Relaxed) == 0 {
		clear_no_decoder();
	}
	f.opaque = gen as usize as *mut c_void;
	if let Some(pts) = sample.buffer().and_then(|b| b.pts()) {
		let pts = pts.nseconds();
		let mut q = o.pushed.lock().unwrap();
		while let Some(&(p, t)) = q.front() {
			if p > pts {
				break;
			}
			q.pop_front();
			if p == pts {
				let us = t.elapsed().as_micros() as u64;
				let prev = DEC_US.load(Ordering::Relaxed);
				DEC_US.store(if prev == 0 { us } else { (prev * 7 + us) / 8 }, Ordering::Relaxed);
			}
		}
	}
	let now = std::time::Instant::now();
	let dt = now.duration_since(*last_pub).as_micros() as u64;
	if (1_000..1_000_000).contains(&dt) {
		let prev = SRC_US.load(Ordering::Relaxed);
		SRC_US.store((prev * 7 + dt) / 8, Ordering::Relaxed);
	}
	*last_pub = now;
}

/// One decode pass over `sdp` — the GStreamer twin of the libav `decode_once`.
pub(super) unsafe fn decode_once(sdp: &CString) {
	let Ok(path) = sdp.to_str() else { return };
	let Some(name) = crate::stream::sdp_unix_name(path) else {
		eprintln!("pulsar-render: SDP {path} names no Unix video socket — this build has no libavformat demux");
		return;
	};
	let codec = match crate::stream::parse_sdp(path) {
		Ok((_, c)) => c,
		Err(e) => {
			eprintln!("pulsar-render: SDP {path} unreadable: {e}");
			return;
		}
	};
	if !decode::init() {
		return;
	}
	let (q, stop, thread) = spawn_rtp_feed(&name, codec);
	run(codec, &q, sdp);
	stop.store(true, Ordering::SeqCst);
	if let Some(t) = thread {
		let _ = t.join();
	}
}

/// Open the next validated candidate not in `skip` (adding the ones that fail to open).
fn open_next(codec: Codec, skip: &mut Vec<String>) -> Option<(Selected, Running)> {
	while let Some(p) = decode::select_skipping(codec, skip) {
		if let Some(r) = start(codec, &p.sel, p.sel.zero_copy && !zc_failed_before(&p.sel)) {
			return Some((p.sel, r));
		}
		skip.push(p.sel.key());
	}
	None
}

/// Decoders whose zero-copy output this presenter could not import (per process).
static ZC_BROKEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn zc_failed_before(sel: &Selected) -> bool {
	ZC_BROKEN.lock().unwrap().contains(&sel.key())
}

/// Restarts of one decoder that keeps failing before the walk moves on to the next candidate…
const MAX_RESTARTS: u32 = 3;
/// …counted anew once it has run this many pictures without an error.
const HEALTHY_FRAMES: u64 = 300;
/// A decoder that takes no input and gives no picture for this long is stuck.
const STUCK: std::time::Duration = std::time::Duration::from_secs(2);

/// Access units in a row without a picture, after a decoder has shown some, that mean it died
/// without an error (a GPU that lost its video engine, a size it cannot do): about 2 s.
const SILENT_AUS: u32 = 120;

/// Finds such a decoder. Damaged references also stop a decoder's output, but only until the next
/// keyframe (asked for by `DecodeStall`), so silence counts only from a keyframe on.
#[derive(Default)]
struct Silence {
	aus: u32,
}

impl Silence {
	/// One access unit went in (`key` = a keyframe); `got` = pictures came out since the last one.
	fn on_au(&mut self, key: bool, got: bool) -> bool {
		if got {
			self.aus = 0;
		} else if key || self.aus > 0 {
			self.aus += 1;
		}
		self.aus >= SILENT_AUS
	}
}

/// The decoder in use and what the fallback walk knows.
struct Dec {
	codec: Codec,
	sel: Selected,
	cur: Running,
	/// Candidates that do not work on this stream (`Selected::key`).
	skip: Vec<String>,
	/// The last decoder that gave a picture of this stream.
	good: Option<Selected>,
	restarts: u32,
	/// Access units fed to `cur`.
	fed: u32,
	/// `cur.frames()` at the last look.
	seen: u64,
	silence: Silence,
}

impl Dec {
	fn open(codec: Codec) -> Option<Dec> {
		let mut skip = Vec::new();
		let (sel, cur) = open_next(codec, &mut skip)?;
		Some(Dec { codec, sel, cur, skip, good: None, restarts: 0, fed: 0, seen: 0, silence: Silence::default() })
	}

	/// Put `cur` in the place of the running pipeline, which is stopped without waiting.
	fn replace(&mut self, sel: Selected, cur: Running) {
		self.sel = sel;
		std::mem::replace(&mut self.cur, cur).abandon();
		self.fed = 0;
		self.seen = 0;
		self.silence = Silence::default();
	}

	/// The same decoder in a fresh pipeline. The old one is stopped first: a V4L2 decoder opens
	/// its device once. False = it does not stop or start; the caller moves on.
	fn restart(&mut self, dmabuf: bool) -> bool {
		self.cur.out.retired.store(true, Ordering::Relaxed);
		if !self.cur.pipe.stop_within(STUCK) {
			eprintln!("pulsar-render: decoder {} does not stop", self.sel.name);
			return false;
		}
		match start(self.codec, &self.sel, dmabuf) {
			Some(r) => {
				self.replace(self.sel.clone(), r);
				true
			}
			None => false,
		}
	}

	/// The current decoder failed (`stuck`: it hangs, or a restart cannot help). One that
	/// works on this stream is restarted a few times — a damaged access unit makes some decoders
	/// (libde265) end the pipeline — else the next validated candidate takes over, else the last
	/// one that did give pictures. False = nothing decodes this stream.
	fn recover(&mut self, stuck: bool) -> bool {
		if self.cur.frames() >= HEALTHY_FRAMES {
			self.restarts = 0;
		}
		if !stuck && self.cur.frames() > 0 && self.restarts < MAX_RESTARTS {
			self.restarts += 1;
			if self.restart(self.cur.dmabuf) {
				return true;
			}
		}
		self.next_candidate() || {
			let Some(g) = self.good.clone() else { return false };
			std::thread::sleep(std::time::Duration::from_millis(500));
			match start(self.codec, &g, g.zero_copy && !zc_failed_before(&g)) {
				Some(r) => {
					self.replace(g, r);
					true
				}
				None => false,
			}
		}
	}

	fn next_candidate(&mut self) -> bool {
		self.skip.push(self.sel.key());
		match open_next(self.codec, &mut self.skip) {
			Some((s, r)) => {
				self.replace(s, r);
				self.restarts = 0;
				true
			}
			None => false,
		}
	}
}

/// 90 kHz RTP timestamps as a strictly increasing pts: a host that restarts its encoder may jump
/// back, and `GstVideoDecoder` reorders or drops pictures whose time runs backwards.
#[derive(Default)]
struct PtsClock {
	last: Option<u32>,
	ticks: u64,
}

impl PtsClock {
	fn next_ns(&mut self, ts: u32) -> u64 {
		if let Some(prev) = self.last {
			let d = ts.wrapping_sub(prev) as i32;
			self.ticks += d.max(1) as u64;
		}
		self.last = Some(ts);
		self.ticks.saturating_mul(100_000) / 9
	}
}

fn run(codec: Codec, q: &AuQueue, sdp: &CString) {
	if std::env::var_os("PULSAR_YUV444").is_some() {
		let _ = decode::yuv444_decoder(codec);
	}
	let mut hw_before_444: Option<Selected> = None;
	let Some(mut d) = Dec::open(codec) else {
		report_no_decoder(codec);
		return;
	};
	let mut seen_key = false;
	let mut exhausted = false;
	let mut fed_since_out: u32 = 0;
	let mut last_out_ms: u64 = 0;
	let mut dec_stall = crate::stream::recovery::DecodeStall::default();
	let mut clock = PtsClock::default();
	// Since when the decoder has taken no input, and its picture count then.
	let mut busy: Option<(std::time::Instant, u64)> = None;
	// A rebuilt pipeline starts without references: re-sync on a keyframe, asked for at once.
	let resync = |seen_key: &mut bool| {
		*seen_key = false;
		rtp::NEED_IDR.store(true, Ordering::Relaxed);
	};
	while !STOP.load(Ordering::Relaxed) && !REOPEN.load(Ordering::Relaxed) {
		// GL context loss: a fresh decoder (its device may have died with the GPU).
		if DECODER_RESET.swap(false, Ordering::Relaxed) && d.sel.tier != Tier::Software {
			eprintln!("pulsar-render: reopening decoder {} after GL context loss", d.sel.name);
			// An import that failed on the lost context says nothing about the new one.
			ZC_BROKEN.lock().unwrap().clear();
			if !d.restart(d.sel.zero_copy) && !d.next_candidate() {
				report_no_decoder(codec);
				return;
			}
			(exhausted, busy) = (false, None);
			resync(&mut seen_key);
		}
		// The presenter could not show this decoder's dmabufs or CUDA memory (or they have a layout
		// no import path takes): the same decoder with system-memory output from now on.
		let unusable = d.cur.unusable();
		if d.cur.dmabuf && (unusable || ZC_FAILED_GEN.load(Ordering::Relaxed) == d.cur.gen) {
			eprintln!("pulsar-render: {} zero-copy output not usable — system-memory output", d.sel.name);
			ZC_BROKEN.lock().unwrap().push(d.sel.key());
			if !d.restart(false) && !d.next_candidate() {
				report_no_decoder(codec);
				return;
			}
			busy = None;
			resync(&mut seen_key);
			continue;
		}
		// A decoder that failed, hangs, or gives nothing on this stream.
		let mut failed: Option<(String, bool)> = None;
		if let Some(e) = d.cur.pipe.error() {
			failed = Some((format!("failed: {e}"), false));
		} else if unusable {
			failed = Some(("gives pictures that cannot be shown".into(), true));
		} else if d.cur.pipe.busy() {
			let frames = d.cur.frames();
			let since = match busy {
				Some((t, n)) if n == frames => t,
				_ => busy.insert((std::time::Instant::now(), frames)).0,
			};
			if since.elapsed() < STUCK {
				std::thread::sleep(std::time::Duration::from_micros(500));
				continue;
			}
			failed = Some(("is stuck".into(), true));
		} else if d.fed >= 120 && d.cur.frames() == 0 && !exhausted {
			// ZERO-OUTPUT FALLBACK (as libav): ~2 s of access units and not one picture.
			eprintln!("pulsar-render: decoder {} gave zero output — trying the next candidate", d.sel.name);
			if d.next_candidate() {
				resync(&mut seen_key);
			} else {
				// Keep feeding it: a later keyframe may still work (the message goes away then).
				report_no_decoder(codec);
				exhausted = true;
			}
			continue;
		}
		busy = None;
		if let Some((why, stuck)) = failed {
			eprintln!("pulsar-render: decoder {} {why}", d.sel.name);
			if !d.recover(stuck) {
				report_no_decoder(codec);
				return;
			}
			resync(&mut seen_key);
			continue;
		}
		let au = {
			let mut g = q.q.lock().unwrap();
			if g.is_empty() {
				g = q.cv.wait_timeout(g, std::time::Duration::from_millis(20)).unwrap().0;
			}
			g.pop_front()
		};
		let Some(au) = au else {
			if !seen_key && switch_timed_out() {
				SWITCHING.store(false, Ordering::Relaxed);
				SWITCH_DEADLINE_MS.store(0, Ordering::Relaxed);
				if let Ok(s) = sdp.to_str() {
					*REOPEN_SDP.lock().unwrap() = Some(s.to_string());
				}
				return;
			}
			continue;
		};
		let pts_ns = clock.next_ns(au.pts_90k);
		if !seen_key {
			if !au.key {
				continue;
			}
			seen_key = true;
			SWITCHING.store(false, Ordering::Relaxed);
			SWITCH_DEADLINE_MS.store(0, Ordering::Relaxed);
		}
		// 4:4:4 keyframe → the software decoder; 4:2:0 again → back to the hardware one.
		if au.key {
			let chroma = match codec {
				Codec::H264 | Codec::H265 => crate::stream::chroma::au_chroma_format(codec, &au.data),
				Codec::Av1 => None,
			};
			let next = if chroma == Some(3) && d.sel.tier != Tier::Software {
				decode::yuv444_decoder(codec).map(|s| (s, Some(d.sel.clone()), "4:4:4 stream — decoding in software"))
			} else if chroma.is_some_and(|c| c != 3) && hw_before_444.is_some() {
				hw_before_444.clone().map(|s| (s, None, "4:2:0 stream again — back to the hardware decoder"))
			} else {
				None
			};
			if let Some((nsel, before, why)) = next {
				let dmabuf = nsel.zero_copy && !zc_failed_before(&nsel);
				if let Some(r) = start(codec, &nsel, dmabuf) {
					eprintln!("pulsar-render: {why} ({})", nsel.name);
					d.replace(nsel, r);
					hw_before_444 = before;
				} else {
					hw_before_444 = None;
				}
			}
			let ended = LOSS_HOLD.lock().unwrap().on_keyframe(mono_ms());
			if let Some(e) = ended {
				report_hold_end(e);
			}
		}
		VBYTES.fetch_add(au.data.len() as u64, Ordering::Relaxed);
		d.fed = d.fed.saturating_add(1);
		fed_since_out = fed_since_out.saturating_add(1);
		{
			let mut p = d.cur.out.pushed.lock().unwrap();
			p.push_back((pts_ns, std::time::Instant::now()));
			while p.len() > 64 {
				p.pop_front();
			}
		}
		if !d.cur.pipe.push(au.data, pts_ns, au.key) {
			// The pipeline ended. Its error is usually on the bus (read above on the next pass);
			// without one (an EOS from inside) this is all there is to go by.
			let e = d.cur.pipe.error().unwrap_or_else(|| "takes no more input".into());
			eprintln!("pulsar-render: decoder {} failed: {e}", d.sel.name);
			if !d.recover(false) {
				report_no_decoder(codec);
				return;
			}
			resync(&mut seen_key);
			continue;
		}
		// Pictures since the previous AU (a hardware decoder returns them asynchronously).
		let produced = d.cur.frames();
		let got = produced != d.seen;
		if got {
			let now = mono_ms();
			// Fed a few AUs (not just one slow frame) and nothing came out for 0.5 s.
			if last_out_ms > 0 && fed_since_out > 4 && now.saturating_sub(last_out_ms) >= 500 {
				eprintln!(
					"pulsar-render: decoder gave no picture for {} ms while fed {fed_since_out} AU(s)",
					now - last_out_ms
				);
			}
			if d.seen == 0 {
				d.good = Some(d.sel.clone());
			}
			last_out_ms = now;
			d.seen = produced;
			fed_since_out = 0;
		}
		// It has shown pictures and now takes everything without giving one, keyframe included.
		if d.silence.on_au(au.key, got) && d.seen > 0 {
			eprintln!("pulsar-render: decoder {} went silent", d.sel.name);
			// One restart only: finding out took about 2 s of frozen picture.
			let again = d.restarts > 0 && d.cur.frames() < HEALTHY_FRAMES;
			if !d.recover(again) {
				report_no_decoder(codec);
				return;
			}
			resync(&mut seen_key);
			continue;
		}
		// Stall safety net (Windows / macOS / libav): AUs in, no picture out → ask for a keyframe.
		if dec_stall.on_decode(mono_ms(), got) {
			eprintln!("pulsar-render: decoder stalled (access units in, no picture out) — asking for a keyframe");
			rtp::NEED_IDR.store(true, Ordering::Relaxed);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The appsink callback path end to end: a canned keyframe through a software decoder
	/// lands in the presenter's mailbox as a planar frame with the stream's colour
	/// description (BT.601 from the VUI when a parser reports it). Skipped without gst-libav.
	#[test]
	fn decoded_keyframe_reaches_the_mailbox() {
		if !decode::init() || gst::ElementFactory::find("avdec_h264").is_none() {
			eprintln!("skipped: no avdec_h264");
			return;
		}
		let sel = Selected { name: "avdec_h264".into(), tier: Tier::Software, node: None, zero_copy: false };
		let run = start(Codec::H264, &sel, false).expect("pipeline");
		assert!(run.pipe.push(include_bytes!("../testdata/colour-bt601.h264").to_vec(), 0, true));
		let _ = run.pipe.src.end_of_stream();
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
		let f = loop {
			if let Some(f) = MBX.lock().unwrap().pop_front() {
				break f.0;
			}
			assert!(std::time::Instant::now() < deadline, "no frame published");
			std::thread::sleep(std::time::Duration::from_millis(10));
		};
		unsafe {
			assert_eq!((*f).format, ff::AVPixelFormat::AV_PIX_FMT_YUV420P as c_int);
			assert!((*f).width > 0 && (*f).height > 0);
			assert_eq!((*f).opaque as usize as u64, run.gen);
			if gst::ElementFactory::find("h264parse").is_some() {
				assert_eq!((*f).colorspace, ff::AVColorSpace::AVCOL_SPC_SMPTE170M);
			}
			let mut f = f;
			ff::av_frame_free(&mut f);
		}
		assert!(run.frames() >= 1); // (the file holds more than one picture)
	}

	#[test]
	fn silence_needs_a_keyframe_that_did_not_help() {
		let mut s = Silence::default();
		assert!((0..500).all(|_| !s.on_au(false, false)), "lost references: a keyframe is on its way");
		assert!(!s.on_au(true, false), "its picture comes a moment later");
		assert!((2..SILENT_AUS).all(|_| !s.on_au(false, false)));
		assert!(s.on_au(false, false), "it did not help");
		let mut s = Silence::default();
		assert!((1..SILENT_AUS).all(|i| !s.on_au(i == 1, false)), "a slow start after a keyframe");
		assert!(!s.on_au(false, true), "a picture resets it");
		assert!((1..SILENT_AUS).all(|i| !s.on_au(i == 1, false)));
		assert!(s.on_au(false, false));
	}

	#[test]
	fn pictures_that_cannot_be_shown_end_a_decoder() {
		if !decode::init() || gst::ElementFactory::find("avdec_h264").is_none() {
			eprintln!("skipped: no avdec_h264");
			return;
		}
		let sel = Selected { name: "avdec_h264".into(), tier: Tier::Software, node: None, zero_copy: false };
		let run = start(Codec::H264, &sel, false).expect("pipeline");
		assert!(!run.unusable());
		run.out.bad.store(1, Ordering::Relaxed);
		assert!(run.unusable(), "never a good one");
		run.out.frames.store(9, Ordering::Relaxed);
		assert!(!run.unusable(), "one bad picture in a working stream");
		run.out.bad.store(BAD_LIMIT, Ordering::Relaxed);
		assert!(run.unusable());
		assert!(run.pipe.stop_within(std::time::Duration::from_secs(5)));
	}

	#[test]
	fn pts_never_runs_backwards() {
		let mut c = PtsClock::default();
		assert_eq!(c.next_ns(u32::MAX - 1499), 0);
		assert_eq!(c.next_ns(1), 1501 * 100_000 / 9); // across the 32-bit wrap
		let a = c.next_ns(3001);
		let b = c.next_ns(10); // the host restarted its encoder: the time jumps back
		assert!(b > a);
		assert!(c.next_ns(10) > b, "a repeated timestamp still advances");
	}

	/// Stand-ins for hardware decoders: each shows a few pictures (so it passes the validation),
	/// then fails in the way its name stands for.
	mod fake {
		use gstreamer as gst;
		use gstreamer::glib;
		use gstreamer::prelude::*;
		use gstreamer::subclass::prelude::*;
		use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
		use std::sync::LazyLock;

		/// Lets a hanging one go at the end of the test.
		pub static RELEASE: AtomicBool = AtomicBool::new(false);
		pub const ERROR: &str = "v4l2slh264dec";
		pub const SILENT: &str = "v4l2h264dec";
		pub const HANG: &str = "v4l2video1h264dec";
		pub const UNSHOWABLE: &str = "v4l2video2h264dec";

		// (One type per name: GStreamer keeps a type's first factory, so a shared one would always
		// report the same name.)
		macro_rules! fake {
			($module:ident, $type_name:literal, $factory:expr) => {
				mod $module {
					use super::*;
					#[derive(Default)]
					pub struct Imp {
						n: AtomicU32,
					}
					#[glib::object_subclass]
					impl ObjectSubclass for Imp {
						const NAME: &'static str = $type_name;
						type Type = Fake;
						type ParentType = gst::Element;
					}
					impl ObjectImpl for Imp {
						fn constructed(&self) {
							self.parent_constructed();
							let o = self.obj();
							let sink = gst::Pad::builder_from_template(&o.pad_template("sink").unwrap())
								.chain_function(|_, parent, b| {
									let o = parent.unwrap().downcast_ref::<Fake>().unwrap();
									chain(o.upcast_ref(), $factory, o.imp().n.fetch_add(1, Ordering::Relaxed), b)
								})
								.event_function(|pad, parent, e| match e.view() {
									gst::EventView::Caps(_) => {
										let o = parent.unwrap().downcast_ref::<Fake>().unwrap();
										let nv12 = "video/x-raw,format=NV12,width=64,height=64,framerate=0/1".parse().unwrap();
										o.static_pad("src").unwrap().push_event(gst::event::Caps::new(&nv12))
									}
									_ => gst::Pad::event_default(pad, parent, e),
								})
								.build();
							o.add_pad(&sink).unwrap();
							o.add_pad(&gst::Pad::from_template(&o.pad_template("src").unwrap())).unwrap();
						}
					}
					impl GstObjectImpl for Imp {}
					impl ElementImpl for Imp {
						fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
							static M: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
								gst::subclass::ElementMetadata::new("fake", "Codec/Decoder/Video", "fake", "Pulsar")
							});
							Some(&M)
						}
						fn pad_templates() -> &'static [gst::PadTemplate] {
							static T: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
								[("sink", gst::PadDirection::Sink), ("src", gst::PadDirection::Src)]
									.map(|(n, d)| gst::PadTemplate::new(n, d, gst::PadPresence::Always, &gst::Caps::new_any()).unwrap())
									.to_vec()
							});
							&T
						}
					}
					glib::wrapper! {
						pub struct Fake(ObjectSubclass<Imp>) @extends gst::Element, gst::Object;
					}
				}
			};
		}
		fake!(error, "PulsarFakeError", ERROR);
		fake!(silent, "PulsarFakeSilent", SILENT);
		fake!(hang, "PulsarFakeHang", HANG);
		fake!(unshowable, "PulsarFakeUnshowable", UNSHOWABLE);

		pub fn register() {
			for (n, t) in [
				(ERROR, error::Fake::static_type()),
				(SILENT, silent::Fake::static_type()),
				(HANG, hang::Fake::static_type()),
				(UNSHOWABLE, unshowable::Fake::static_type()),
			] {
				gst::Element::register(None, n, gst::Rank::NONE, t).unwrap();
			}
		}

		/// Access unit number `n` of the decoder called `name`.
		fn chain(o: &gst::Element, name: &str, n: u32, b: gst::Buffer) -> Result<gst::FlowSuccess, gst::FlowError> {
			let mut size = 64 * 64 * 3 / 2;
			if n >= 5 {
				match name {
					ERROR => {
						gst::element_error!(o, gst::StreamError::Decode, ["fake failure"]);
						return Err(gst::FlowError::Error);
					}
					SILENT => return Ok(gst::FlowSuccess::Ok),
					HANG => {
						while !RELEASE.load(Ordering::Relaxed) {
							std::thread::sleep(std::time::Duration::from_millis(20));
						}
						return Err(gst::FlowError::Flushing);
					}
					// Too small for its caps: it cannot be mapped as a picture.
					_ => size = 16,
				}
			}
			let mut out = gst::Buffer::with_size(size).unwrap();
			out.get_mut().unwrap().set_pts(b.pts());
			o.static_pad("src").unwrap().push(out)
		}
	}

	/// Every way a hardware decoder can fail in a running session ends at the next candidate, down
	/// to the software one, inside one `run` (no new session, no restart of the process). Runs
	/// alone, on a machine without GPU nodes: `PULSAR_FALLBACK_TEST=1`.
	#[test]
	fn a_failing_hardware_decoder_falls_to_the_next() {
		if std::env::var_os("PULSAR_FALLBACK_TEST").is_none() {
			return;
		}
		assert!(!std::path::Path::new("/dev/dri/renderD128").exists(), "no real decoders");
		assert!(decode::init() && gst::ElementFactory::find("avdec_h264").is_some());
		fake::register();
		let q = Arc::new(AuQueue { q: Mutex::new(VecDeque::new()), cv: std::sync::Condvar::new() });
		let q2 = q.clone();
		let t = std::thread::spawn(move || run(Codec::H264, &q2, &CString::new("none").unwrap()));
		let key = include_bytes!("../testdata/test.h264").to_vec();
		let mut seen: Vec<String> = Vec::new();
		let (mut shown_by_last, mut n) = (0u32, 0u32);
		let t0 = std::time::Instant::now();
		while shown_by_last < 60 && t0.elapsed().as_secs() < 90 {
			assert!(!t.is_finished(), "the decode pass ended: {seen:?}");
			{
				let mut g = q.q.lock().unwrap();
				if g.len() < 8 {
					g.push_back(crate::stream::AccessUnit { data: key.clone(), pts_90k: n * 1500, key: true, conceal: false });
					n += 1;
				}
			}
			q.cv.notify_one();
			std::thread::sleep(std::time::Duration::from_millis(5));
			let label = DEC_LABEL.lock().unwrap().clone();
			if !label.is_empty() && seen.last() != Some(&label) {
				seen.push(label);
			}
			while let Some(f) = MBX.lock().unwrap().pop_front() {
				let mut f = f.0;
				unsafe { ff::av_frame_free(&mut f) };
				if seen.last().is_some_and(|l| l.starts_with("avdec_h264")) {
					shown_by_last += 1;
				}
			}
		}
		STOP.store(true, Ordering::Relaxed);
		fake::RELEASE.store(true, Ordering::Relaxed);
		t.join().unwrap();
		STOP.store(false, Ordering::Relaxed);
		println!("walk: {seen:?} in {:.1} s", t0.elapsed().as_secs_f64());
		let names: Vec<&str> = seen.iter().map(|l| l.split(' ').next().unwrap()).collect();
		assert_eq!(names, [fake::ERROR, fake::SILENT, fake::HANG, fake::UNSHOWABLE, "avdec_h264"]);
		assert!(shown_by_last >= 60);
	}

	/// The whole decode loop at 60 fps on a bench stream (`PULSAR_DECODE_SESSION=<file>`, see
	/// `gst_probe.rs` `bench_software_decoders`; run it with `PULSAR_HW_DECODE=0`), with damaged
	/// access units on the way and a host that answers a keyframe request by starting over. The
	/// picture must come back every time. Does nothing without the variable.
	#[test]
	fn a_damaged_stream_recovers() {
		let Some(path) = std::env::var_os("PULSAR_DECODE_SESSION").map(std::path::PathBuf::from) else { return };
		assert!(std::env::var("PULSAR_HW_DECODE").is_ok_and(|v| v == "0"), "software decoders only");
		let codec = decode::tests::bench_codec(&path.file_name().unwrap().to_string_lossy());
		let aus = decode::tests::bench_stream(&path);
		let q = Arc::new(AuQueue { q: Mutex::new(VecDeque::new()), cv: std::sync::Condvar::new() });
		let q2 = q.clone();
		let t = std::thread::spawn(move || run(codec, &q2, &CString::new("none").unwrap()));
		let (mut at, mut keys, mut shown, mut last_shown, mut worst) = (0usize, 0u32, 0u64, 0usize, 0usize);
		let mut idr_in: Option<u32> = None;
		const N: usize = 900;
		for n in 0..N {
			// The answer to a keyframe request comes a round trip later.
			if idr_in.is_none() && rtp::NEED_IDR.swap(false, Ordering::Relaxed) && n > 0 {
				idr_in = Some(5);
			}
			if let Some(k) = idr_in.as_mut() {
				*k -= 1;
				if *k == 0 {
					(at, idr_in) = (0, None);
					keys += 1;
				}
			}
			let (key, mut data) = aus[at % aus.len()].clone();
			at += 1;
			// Every 150th access unit: garbage in the slice data; every 200th: cut short.
			if !key && n % 150 == 149 {
				let l = data.len();
				data[l / 3..l / 2].iter_mut().enumerate().for_each(|(i, b)| *b = (i * 37 + n) as u8 | 1);
			} else if !key && n % 200 == 199 {
				data.truncate(data.len() / 2);
			}
			q.q.lock().unwrap().push_back(crate::stream::AccessUnit { data, pts_90k: n as u32 * 1500, key, conceal: false });
			q.cv.notify_one();
			std::thread::sleep(std::time::Duration::from_micros(16_667));
			let had = shown;
			while let Some(f) = MBX.lock().unwrap().pop_front() {
				let mut f = f.0;
				unsafe { ff::av_frame_free(&mut f) };
				shown += 1;
			}
			if shown > had {
				if had > 0 {
					worst = worst.max(n - last_shown);
				}
				last_shown = n;
			}
		}
		let label = DEC_LABEL.lock().unwrap().clone();
		println!(
			"session {label}: {shown}/{N} pictures, {keys} keyframes asked, longest gap {} ms, last {} ms ago, decode {:.1} ms, waiting {}",
			worst * 1000 / 60,
			(N - last_shown) * 1000 / 60,
			DEC_US.load(Ordering::Relaxed) as f64 / 1000.0,
			q.q.lock().unwrap().len()
		);
		STOP.store(true, Ordering::Relaxed);
		t.join().unwrap();
		assert!(last_shown + 60 > N, "the picture did not come back");
	}
}
