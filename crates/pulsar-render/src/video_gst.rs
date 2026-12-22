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
//! loss, and the switch timeout. Differences: a pipeline rebuild (fallback, reopen, zero-copy
//! failure) starts a fresh decoder, so it waits for a keyframe and asks the host for one; there
//! is no libavformat demux (`PULSAR_LINUX_DEMUX=ffmpeg`), the app always names the Unix socket.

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
	/// When the last one came (mono ms).
	last_ms: AtomicU64,
	/// Push instants by pts, for the decode-time tile.
	pushed: Mutex<VecDeque<(u64, std::time::Instant)>>,
	/// A sample that could not become a frame (e.g. an unimportable dmabuf layout).
	bad: AtomicBool,
}

struct Running {
	pipe: decode::Pipe,
	out: Arc<Out>,
	dmabuf: bool,
	gen: u64,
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
				let incaps = dec.upgrade().and_then(|d| decode_input_caps(&d));
				let mut f = match decode::frame_from_sample(&sample, decode::colour_of(incaps.as_deref())) {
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
	o.frames.fetch_add(1, Ordering::Relaxed);
	o.last_ms.store(mono_ms(), Ordering::Relaxed);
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

fn run(codec: Codec, q: &AuQueue, sdp: &CString) {
	let mut skip: Vec<String> = Vec::new();
	if std::env::var_os("PULSAR_YUV444").is_some() {
		let _ = decode::yuv444_decoder(codec);
	}
	let mut hw_before_444: Option<Selected> = None;
	let Some((mut sel, mut cur)) = open_next(codec, &mut skip) else {
		eprintln!("pulsar-render: no decoder validated for this codec");
		return;
	};
	let mut seen_key = false;
	let mut au_since_open: u32 = 0;
	let mut fallback_exhausted = false;
	let mut fed_since_out: u32 = 0;
	let mut last_out_seen: u64 = 0;
	let mut last_out_ms: u64 = 0;
	let mut dec_stall = crate::stream::recovery::DecodeStall::default();
	// 90 kHz RTP timestamps unwrapped to a monotonic pts.
	let mut pts90: i64 = 0;
	let mut last_ts: Option<u32> = None;
	// A rebuilt pipeline starts without references: re-sync on a keyframe, asked for at once.
	let resync = |seen_key: &mut bool| {
		*seen_key = false;
		rtp::NEED_IDR.store(true, Ordering::Relaxed);
	};
	while !STOP.load(Ordering::Relaxed) && !REOPEN.load(Ordering::Relaxed) {
		// GL context loss: a fresh decoder (its device may have died with the GPU).
		if DECODER_RESET.swap(false, Ordering::Relaxed) && sel.tier != Tier::Software {
			eprintln!("pulsar-render: reopening decoder {} after GL context loss", sel.name);
			let dmabuf = cur.dmabuf;
			drop(cur);
			cur = match start(codec, &sel, dmabuf) {
				Some(r) => r,
				None => {
					skip.push(sel.key());
					match open_next(codec, &mut skip) {
						Some((s, r)) => {
							sel = s;
							r
						}
						None => {
							eprintln!("pulsar-render: every decoder candidate failed after GL context loss");
							return;
						}
					}
				}
			};
			au_since_open = 0;
			last_out_seen = 0;
			fallback_exhausted = false;
			resync(&mut seen_key);
		}
		// The presenter could not import this decoder's dmabufs: the same decoder with
		// system-memory output from now on.
		if cur.dmabuf && ZC_FAILED_GEN.load(Ordering::Relaxed) == cur.gen {
			eprintln!("pulsar-render: {} dmabuf import failed — system-memory output", sel.name);
			ZC_BROKEN.lock().unwrap().push(sel.key());
			drop(cur);
			match start(codec, &sel, false) {
				Some(r) => cur = r,
				None => return,
			}
			au_since_open = 0;
			last_out_seen = 0;
			resync(&mut seen_key);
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
		if let Some(prev) = last_ts {
			pts90 += au.pts_90k.wrapping_sub(prev) as i32 as i64;
		}
		last_ts = Some(au.pts_90k);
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
			let next = if chroma == Some(3) && sel.tier != Tier::Software {
				decode::yuv444_decoder(codec).map(|s| (s, Some(sel.clone()), "4:4:4 stream — decoding in software"))
			} else if chroma.is_some_and(|c| c != 3) && hw_before_444.is_some() {
				hw_before_444.clone().map(|s| (s, None, "4:2:0 stream again — back to the hardware decoder"))
			} else {
				None
			};
			if let Some((nsel, before, why)) = next {
				let dmabuf = nsel.zero_copy && !zc_failed_before(&nsel);
				if let Some(r) = start(codec, &nsel, dmabuf) {
					eprintln!("pulsar-render: {why} ({})", nsel.name);
					cur = r;
					sel = nsel;
					hw_before_444 = before;
					au_since_open = 0;
					last_out_seen = 0;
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
		au_since_open = au_since_open.saturating_add(1);
		fed_since_out = fed_since_out.saturating_add(1);
		let pts_ns = (pts90.max(0) as u64).saturating_mul(100_000) / 9;
		{
			let mut p = cur.out.pushed.lock().unwrap();
			p.push_back((pts_ns, std::time::Instant::now()));
			while p.len() > 64 {
				p.pop_front();
			}
		}
		let pushed = cur.pipe.push(au.data, pts_ns, au.key);
		let err = cur.pipe.error();
		if let Some(e) = &err {
			eprintln!("pulsar-render: decoder {} error: {e}", sel.name);
		}
		// Pictures since the previous AU (a hardware decoder returns them asynchronously).
		let produced = cur.out.frames.load(Ordering::Relaxed);
		let got = produced != last_out_seen;
		if got {
			let now = mono_ms();
			// Fed a few AUs (not just one slow frame) and nothing came out for 0.5 s.
			if last_out_ms > 0 && fed_since_out > 4 && now.saturating_sub(last_out_ms) >= 500 {
				eprintln!(
					"pulsar-render: decoder gave no picture for {} ms while fed {fed_since_out} AU(s)",
					now - last_out_ms
				);
			}
			last_out_ms = now;
			last_out_seen = produced;
			fed_since_out = 0;
		}
		// ZERO-OUTPUT FALLBACK (as libav): ~2 s of AUs and not one picture, or the pipeline
		// failed outright → the next validated candidate, re-synced on a keyframe.
		let dead = !pushed || err.is_some();
		if (dead || (au_since_open >= 120 && cur.out.frames.load(Ordering::Relaxed) == 0)) && !fallback_exhausted {
			skip.push(sel.key());
			eprintln!(
				"pulsar-render: decoder {} {} — trying the next candidate",
				sel.name,
				if dead { "failed" } else { "gave zero output" }
			);
			match open_next(codec, &mut skip) {
				Some((s, r)) => {
					sel = s;
					cur = r;
					au_since_open = 0;
					last_out_seen = 0;
					resync(&mut seen_key);
				}
				None => {
					eprintln!("pulsar-render: every decoder candidate failed on this stream");
					fallback_exhausted = true;
					if dead {
						return;
					}
				}
			}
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
		assert_eq!(run.out.frames.load(Ordering::Relaxed), 1);
	}
}
