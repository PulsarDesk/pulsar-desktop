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
use std::sync::Arc;

/// What the appsink callback shares with the decode loop.
#[derive(Default)]
struct Out {
	/// Pictures this pipeline produced.
	frames: AtomicU64,
	/// Push instants by pts, for the decode-time tile.
	pushed: Mutex<VecDeque<(u64, std::time::Instant)>>,
	/// A sample that could not become a frame (e.g. an unimportable dmabuf layout).
	bad: AtomicBool,
	/// The decode loop moved on to another pipeline: whatever this one still produces is stale.
	retired: AtomicBool,
}

struct Running {
	pipe: decode::Pipe,
	out: Arc<Out>,
	dmabuf: bool,
	gen: u64,
}

impl Running {
	fn frames(&self) -> u64 {
		self.out.frames.load(Ordering::Relaxed)
	}

	/// Stop a pipeline whose decoder may hang, without waiting for it: `set_state(Null)` joins the
	/// streaming thread, and a wedged driver would take the decode loop down with it.
	fn abandon(self) {
		self.out.retired.store(true, Ordering::Relaxed);
		let _ = std::thread::Builder::new().name("pulsar-dec-stop".into()).spawn(move || drop(self));
	}
}

fn announce(sel: &Selected, dmabuf: bool) {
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
					Ok(f) => f,
					Err(e) => {
						if !o.bad.swap(true, Ordering::Relaxed) {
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
	announce(sel, dmabuf);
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
}

impl Dec {
	fn open(codec: Codec) -> Option<Dec> {
		let mut skip = Vec::new();
		let (sel, cur) = open_next(codec, &mut skip)?;
		Some(Dec { codec, sel, cur, skip, good: None, restarts: 0, fed: 0, seen: 0 })
	}

	/// Put `cur` in the place of the running pipeline, which is stopped without waiting.
	fn replace(&mut self, sel: Selected, cur: Running) {
		self.sel = sel;
		std::mem::replace(&mut self.cur, cur).abandon();
		self.fed = 0;
		self.seen = 0;
	}

	/// The same decoder in a fresh pipeline. The old one is stopped first: a V4L2 decoder opens
	/// its device once.
	fn restart(&mut self, dmabuf: bool) -> bool {
		self.cur.out.retired.store(true, Ordering::Relaxed);
		let _ = self.cur.pipe.pipeline.set_state(gst::State::Null);
		match start(self.codec, &self.sel, dmabuf) {
			Some(r) => {
				self.replace(self.sel.clone(), r);
				true
			}
			None => false,
		}
	}

	/// The current decoder failed (`stuck`: it hangs, so it must not be waited for). One that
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
			if !d.restart(d.cur.dmabuf) && !d.next_candidate() {
				report_no_decoder(codec);
				return;
			}
			(exhausted, busy) = (false, None);
			resync(&mut seen_key);
		}
		// The presenter could not import this decoder's dmabufs (or they have a layout no import
		// path takes): the same decoder with system-memory output from now on.
		let unusable = d.cur.frames() == 0 && d.cur.out.bad.load(Ordering::Relaxed);
		if d.cur.dmabuf && (unusable || ZC_FAILED_GEN.load(Ordering::Relaxed) == d.cur.gen) {
			eprintln!("pulsar-render: {} dmabuf import failed — system-memory output", d.sel.name);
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
			failed = Some(("gives pictures that cannot be shown".into(), false));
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
	fn pts_never_runs_backwards() {
		let mut c = PtsClock::default();
		assert_eq!(c.next_ns(u32::MAX - 1499), 0);
		assert_eq!(c.next_ns(1), 1501 * 100_000 / 9); // across the 32-bit wrap
		let a = c.next_ns(3001);
		let b = c.next_ns(10); // the host restarted its encoder: the time jumps back
		assert!(b > a);
		assert!(c.next_ns(10) > b, "a repeated timestamp still advances");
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
