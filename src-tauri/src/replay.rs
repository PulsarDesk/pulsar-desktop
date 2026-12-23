//! Client-side instant replay ("save the last 30 s") and screenshots of a streamed session.
//!
//! The host's video reaches this process as RTP datagrams (`play/hold.rs`), which forwards them
//! to the native renderer. A per-session [`Tap`] gets a copy of each one (normal path and the
//! FEC-rebuilt packets) and hands it to a recorder thread over a bounded channel (`try_send`:
//! the receive loop never blocks; a full channel is a gap like any lost packet). The thread
//! reorders by sequence number (waiting out NACK / FEC repairs), depacketizes exactly like the
//! renderer (`crates/pulsar-render/src/stream/rtp.rs`: H.264 RFC 6184 single / STAP-A / FU-A,
//! HEVC RFC 7798 single / AP / FU, AV1 aomedia aggregation) into Annex-B access units / AV1
//! temporal units, drops every incomplete one, and keeps a ring of them:
//!
//! * replay ON (`replay_set(true)`, off by default): from the newest keyframe at or before
//!   "now − 30 s", capped at 256 MB (the oldest GOP goes first);
//! * replay OFF: only from the newest keyframe (capped at 64 MB), so a screenshot still works.
//!
//! Keyframes. Pulsar streams long GOPs with reference-frame invalidation / intra refresh, so an
//! IDR can be minutes apart. While replay is on, the recorder asks the host for one (the
//! `MediaNack([0])` keyframe sentinel, sent by hold.rs) only when it has seen NO keyframe for
//! 10 s — at most one request per 10 s. On the host's ffmpeg CLI fallback that sentinel
//! restarts the capture (desktop sessions without a loss-recovery mode, debounced), but that
//! path always runs a GOP of 2 s or less (`pulsar-core` `pipeline::command`), so the condition
//! never holds there and no restart is ever caused; on the native / in-process encoders the
//! sentinel is a cheap forced IDR. With no keyframe at all (intra refresh) the ring keeps a
//! time window instead and the written stream gets the last parameter sets in front, so it
//! decodes after one refresh period.
//!
//! Saving writes the buffered units straight into an MP4 (`mp4mux.rs`, no re-encode, no
//! ffmpeg) with their 90 kHz RTP timestamps: the clip plays at the speed it was streamed,
//! variable frame rate included. Video only (the audio is a separate Opus stream that is not
//! buffered yet). A screenshot decodes from the newest keyframe to the newest complete frame
//! with the OS decoder (`video_still.rs`: Media Foundation on Windows, VideoToolbox on macOS,
//! GStreamer on Linux) and writes the last picture as PNG (HDR10 / HLG tone-mapped to SDR).
//!
//! The ffmpeg CLI is only a fallback, used when the user has one (`process::ffmpeg_available`):
//! for a clip the MP4 writer cannot make (no parameter sets in the buffer) and for screenshots
//! where no native decoder works: HEVC or AV1 on a Windows without the codec extension, AV1 on a
//! Mac that does not decode it, a Linux without the GStreamer decoder plugin. Without ffmpeg
//! those cases fail with a message.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

/// How far back a saved clip reaches.
pub const CLIP_SECS: u64 = 30;
/// RTP video clock.
const HZ: u64 = 90_000;
/// Memory cap while replay is on.
const CAP_REPLAY: usize = 256 << 20;
/// Memory cap while replay is off (only the current GOP is kept, for screenshots).
const CAP_IDLE: usize = 64 << 20;
/// With no keyframe in the ring (an intra-refresh stream) keep at least this much.
const KEYLESS_SECS: u64 = 3;
/// Replay on: ask for a keyframe when none came for this long, at most once per this long.
const KEY_EVERY: Duration = Duration::from_secs(10);
/// A screenshot with no keyframe buffered waits this long for one.
const SHOT_KEY_WAIT: Duration = Duration::from_secs(3);
/// How long a missing packet is waited for (NACK / FEC repair) before it is written off.
const WAIT_MS: u64 = 600;
/// Packets held behind a hole before it is written off regardless of time.
const MAX_PENDING: usize = 8192;
/// A sequence jump this large is an encoder restart (a fresh random base), not loss.
const RESYNC: i64 = 3000;
/// Packets queued to the recorder thread before the tap drops them.
const QUEUE: usize = 4096;

/// The user's setting (`replay_set`), off by default.
static ENABLED: AtomicBool = AtomicBool::new(false);

// ---- Codec ---------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VCodec {
	H264,
	Hevc,
	Av1,
}

impl VCodec {
	/// The wire codec id (`StreamReq::codec`), like `pulsar_core::adapt::codec_from_wire`.
	pub fn from_wire(id: &str) -> Self {
		match id.trim().to_ascii_lowercase().as_str() {
			"h265" | "hevc" => VCodec::Hevc,
			"av1" => VCodec::Av1,
			_ => VCodec::H264,
		}
	}

	fn fourcc(self) -> &'static [u8; 4] {
		match self {
			VCodec::H264 => b"H264",
			VCodec::Hevc => b"HEVC",
			VCodec::Av1 => b"AV01",
		}
	}
}

// ---- Depacketizer --------------------------------------------------------------------------

/// One complete access unit (Annex-B) / temporal unit (AV1 low-overhead OBUs).
#[derive(Clone, Debug)]
pub struct Au {
	pub ts: u32,
	pub key: bool,
	pub data: Vec<u8>,
}

const START: [u8; 4] = [0, 0, 0, 1];

#[derive(Default)]
struct Build {
	ts: Option<u32>,
	broken: bool,
	nals: Vec<Vec<u8>>,
	fu: Option<Vec<u8>>,
	/// AV1: complete aggregation elements (joined over Z/Y continuations).
	elems: Vec<Vec<u8>>,
	/// AV1: an element continued in the next packet (Y=1).
	partial: Option<Vec<u8>>,
}

impl Build {
	fn is_empty(&self) -> bool {
		self.nals.is_empty() && self.fu.is_none() && self.elems.is_empty() && self.partial.is_none()
	}
}

/// Reorder buffer + depacketizer. Pure: time comes in as milliseconds.
pub struct Assembler {
	codec: VCodec,
	pending: BTreeMap<u64, (u64, Vec<u8>)>,
	next: Option<u64>,
	hi: u64,
	gap: bool,
	au: Build,
}

fn rtp_header(p: &[u8]) -> Option<(u16, u32, bool, usize)> {
	if p.len() < 12 || p[0] >> 6 != 2 {
		return None;
	}
	let cc = (p[0] & 0x0f) as usize;
	let mut off = 12 + cc * 4;
	if p[0] & 0x10 != 0 {
		if off + 4 > p.len() {
			return None;
		}
		off += 4 + (((p[off + 2] as usize) << 8) | p[off + 3] as usize) * 4;
	}
	if off >= p.len() {
		return None;
	}
	let seq = u16::from_be_bytes([p[2], p[3]]);
	let ts = u32::from_be_bytes([p[4], p[5], p[6], p[7]]);
	Some((seq, ts, p[1] & 0x80 != 0, off))
}

impl Assembler {
	pub fn new(codec: VCodec) -> Self {
		Self { codec, pending: BTreeMap::new(), next: None, hi: 0, gap: false, au: Build::default() }
	}

	pub fn codec(&self) -> VCodec {
		self.codec
	}

	/// Unwrap a 16-bit sequence number around the highest one seen.
	fn ext(&self, seq: u16) -> u64 {
		let d = seq.wrapping_sub(self.hi as u16) as i16 as i64;
		(self.hi as i64 + d).max(0) as u64
	}

	/// Feed one RTP datagram; returns the access units it completed.
	pub fn push(&mut self, pkt: &[u8], now_ms: u64) -> Vec<Au> {
		let Some((seq, ..)) = rtp_header(pkt) else { return Vec::new() };
		let e = match self.next {
			None => {
				// Base far from 0 so unwrapping never goes negative.
				let e = (1u64 << 32) + seq as u64;
				self.hi = e;
				self.next = Some(e);
				e
			}
			Some(next) => {
				let e = self.ext(seq);
				let d = e as i64 - next as i64;
				if d.abs() > RESYNC {
					// Encoder restart on a fresh RTP base: start over at this packet.
					self.pending.clear();
					self.au = Build::default();
					self.gap = false;
					self.next = Some(e);
				} else if d < 0 {
					return Vec::new(); // late duplicate / retransmit of something already used
				}
				e
			}
		};
		self.hi = self.hi.max(e);
		self.pending.entry(e).or_insert_with(|| (now_ms, pkt.to_vec()));
		self.drain(now_ms)
	}

	/// Write off holes whose wait ran out (call now and then without packets).
	pub fn poll(&mut self, now_ms: u64) -> Vec<Au> {
		self.drain(now_ms)
	}

	fn drain(&mut self, now_ms: u64) -> Vec<Au> {
		let mut out = Vec::new();
		while let Some(next) = self.next {
			if let Some((_, p)) = self.pending.remove(&next) {
				self.next = Some(next + 1);
				if let Some(au) = self.consume(&p) {
					out.push(au);
				}
				continue;
			}
			let Some((&k, &(t, _))) = self.pending.iter().next() else { break };
			if now_ms.saturating_sub(t) >= WAIT_MS || self.pending.len() > MAX_PENDING {
				self.next = Some(k);
				self.gap = true;
			} else {
				break;
			}
		}
		out
	}

	fn consume(&mut self, p: &[u8]) -> Option<Au> {
		let (_, ts, marker, off) = rtp_header(p)?;
		if std::mem::take(&mut self.gap) {
			// The unit this packet belongs to may have lost its head; one still open lost its tail.
			if self.au.ts != Some(ts) {
				self.au = Build { ts: Some(ts), ..Default::default() };
			}
			self.au.broken = true;
		} else if self.au.ts != Some(ts) {
			if !self.au.is_empty() {
				tracing::debug!("replay: access unit without a marker dropped");
			}
			self.au = Build { ts: Some(ts), ..Default::default() };
		}
		let pl = &p[off..];
		match self.codec {
			VCodec::H264 => self.h264(pl),
			VCodec::Hevc => self.hevc(pl),
			VCodec::Av1 => self.av1(pl),
		}
		if !marker {
			return None;
		}
		let b = std::mem::take(&mut self.au);
		if b.broken || b.fu.is_some() || b.partial.is_some() {
			return None;
		}
		finish(self.codec, ts, b)
	}

	fn h264(&mut self, pl: &[u8]) {
		let t = pl[0] & 0x1f;
		match t {
			1..=23 => self.au.nals.push(pl.to_vec()),
			24 => split_aggregate(&pl[1..], &mut self.au.nals),
			28 if pl.len() >= 2 => {
				let fh = pl[1];
				if fh & 0x80 != 0 {
					self.au.fu = Some(vec![(pl[0] & 0xe0) | (fh & 0x1f)]);
				} else if self.au.fu.is_none() {
					self.au.broken = true; // a fragment without its start
					return;
				}
				let fu = self.au.fu.as_mut().unwrap();
				fu.extend_from_slice(&pl[2..]);
				if fh & 0x40 != 0 {
					let n = self.au.fu.take().unwrap();
					self.au.nals.push(n);
				}
			}
			_ => {}
		}
	}

	fn hevc(&mut self, pl: &[u8]) {
		if pl.len() < 2 {
			return;
		}
		let t = (pl[0] >> 1) & 0x3f;
		match t {
			0..=47 => self.au.nals.push(pl.to_vec()),
			48 => split_aggregate(&pl[2..], &mut self.au.nals),
			49 if pl.len() >= 3 => {
				let fh = pl[2];
				if fh & 0x80 != 0 {
					// Original 2-byte header: the FU type in the PayloadHdr's type field.
					self.au.fu = Some(vec![(pl[0] & 0x81) | ((fh & 0x3f) << 1), pl[1]]);
				} else if self.au.fu.is_none() {
					self.au.broken = true;
					return;
				}
				let fu = self.au.fu.as_mut().unwrap();
				fu.extend_from_slice(&pl[3..]);
				if fh & 0x40 != 0 {
					let n = self.au.fu.take().unwrap();
					self.au.nals.push(n);
				}
			}
			_ => {}
		}
	}

	fn av1(&mut self, pl: &[u8]) {
		let agg = pl[0];
		let z = agg & 0x80 != 0;
		let y = agg & 0x40 != 0;
		let w = (agg >> 4) & 0x03;
		let mut elems: Vec<&[u8]> = Vec::new();
		let mut p = 1usize;
		while p < pl.len() {
			let last = w != 0 && elems.len() + 1 == w as usize;
			let len = if last {
				pl.len() - p
			} else {
				let (v, n) = read_leb128(pl, p);
				p += n;
				v
			};
			if p + len > pl.len() {
				self.au.broken = true;
				return;
			}
			elems.push(&pl[p..p + len]);
			p += len;
		}
		let n = elems.len();
		for (i, el) in elems.into_iter().enumerate() {
			let mut cur = if i == 0 && z {
				match self.au.partial.take() {
					Some(mut part) => {
						part.extend_from_slice(el);
						part
					}
					None => {
						self.au.broken = true; // the start of this OBU was lost
						continue;
					}
				}
			} else {
				if self.au.partial.take().is_some() {
					self.au.broken = true;
				}
				el.to_vec()
			};
			if i + 1 == n && y {
				self.au.partial = Some(std::mem::take(&mut cur));
			} else {
				self.au.elems.push(cur);
			}
		}
	}
}

/// STAP-A / AP body: [16-bit size][NAL]…
fn split_aggregate(mut b: &[u8], out: &mut Vec<Vec<u8>>) {
	while b.len() >= 2 {
		let s = u16::from_be_bytes([b[0], b[1]]) as usize;
		if s == 0 || 2 + s > b.len() {
			break;
		}
		out.push(b[2..2 + s].to_vec());
		b = &b[2 + s..];
	}
}

pub(crate) fn read_leb128(d: &[u8], pos: usize) -> (usize, usize) {
	let mut v = 0usize;
	let mut n = 0usize;
	for i in 0..8 {
		let Some(&b) = d.get(pos + i) else { break };
		v |= ((b & 0x7f) as usize) << (7 * i);
		n += 1;
		if b & 0x80 == 0 {
			break;
		}
	}
	(v, n)
}

fn leb128(mut v: usize, out: &mut Vec<u8>) {
	loop {
		let b = (v & 0x7f) as u8;
		v >>= 7;
		if v == 0 {
			out.push(b);
			break;
		}
		out.push(b | 0x80);
	}
}

fn h264_type(n: &[u8]) -> u8 {
	n.first().map_or(0, |b| b & 0x1f)
}

fn hevc_type(n: &[u8]) -> u8 {
	n.first().map_or(0, |b| (b >> 1) & 0x3f)
}

/// Is this NAL a keyframe picture (H.264 IDR; HEVC IRAP incl. CRA)?
pub fn nal_is_key(codec: VCodec, n: &[u8]) -> bool {
	match codec {
		VCodec::H264 => h264_type(n) == 5,
		VCodec::Hevc => (16..=21).contains(&hevc_type(n)),
		VCodec::Av1 => false,
	}
}

/// Is this NAL a parameter set (H.264 SPS / PPS; HEVC VPS / SPS / PPS)?
fn nal_is_param(codec: VCodec, n: &[u8]) -> bool {
	match codec {
		VCodec::H264 => matches!(h264_type(n), 7 | 8),
		VCodec::Hevc => matches!(hevc_type(n), 32..=34),
		VCodec::Av1 => false,
	}
}

/// AV1 OBUs of a low-overhead temporal unit: (type, whole OBU bytes).
pub(crate) fn av1_obus(tu: &[u8]) -> Vec<(u8, &[u8])> {
	let mut out = Vec::new();
	let mut p = 0usize;
	while p < tu.len() {
		let h = tu[p];
		let t = (h >> 3) & 0x0f;
		let mut q = p + 1 + usize::from(h & 0x04 != 0);
		if q > tu.len() {
			break;
		}
		let len = if h & 0x02 != 0 {
			let (v, n) = read_leb128(tu, q);
			q += n;
			v
		} else {
			tu.len() - q
		};
		if q + len > tu.len() {
			break;
		}
		out.push((t, &tu[p..q + len]));
		p = q + len;
	}
	out
}

pub(crate) const OBU_SEQ: u8 = 1;
pub(crate) const OBU_TD: u8 = 2;
const OBU_FRAME_HEADER: u8 = 3;
const OBU_FRAME: u8 = 6;

/// One AV1 aggregation element whose OBU carries no size field (RFC-style packetizers strip
/// it): give it one, so the units concatenate into a low-overhead bitstream.
fn sized_obu(el: &[u8]) -> Vec<u8> {
	let Some(&h) = el.first() else { return Vec::new() };
	if h & 0x02 != 0 {
		return el.to_vec();
	}
	let hl = 1 + usize::from(h & 0x04 != 0);
	if el.len() < hl {
		return Vec::new();
	}
	let mut o = Vec::with_capacity(el.len() + 4);
	o.push(h | 0x02);
	o.extend_from_slice(&el[1..hl]);
	leb128(el.len() - hl, &mut o);
	o.extend_from_slice(&el[hl..]);
	o
}

fn finish(codec: VCodec, ts: u32, b: Build) -> Option<Au> {
	match codec {
		VCodec::H264 | VCodec::Hevc => {
			if b.nals.is_empty() {
				return None;
			}
			let key = b.nals.iter().any(|n| nal_is_key(codec, n));
			let mut data = Vec::with_capacity(b.nals.iter().map(|n| n.len() + 4).sum());
			for n in b.nals.iter().filter(|n| !n.is_empty()) {
				data.extend_from_slice(&START);
				data.extend_from_slice(n);
			}
			Some(Au { ts, key, data })
		}
		VCodec::Av1 => {
			if b.elems.is_empty() {
				return None;
			}
			// Pulsar's own packetizer sends sized OBUs in arbitrary chunks (raw concatenation
			// is the bitstream, as the renderer does); an RFC-style one sends one size-less OBU
			// per element.
			let sized = b.elems[0].first().is_some_and(|h| h & 0x02 != 0);
			let mut tu: Vec<u8> = Vec::new();
			if sized {
				for e in &b.elems {
					tu.extend_from_slice(e);
				}
			} else {
				for e in &b.elems {
					tu.extend(sized_obu(e));
				}
			}
			let obus = av1_obus(&tu);
			let has_seq = obus.iter().any(|(t, _)| *t == OBU_SEQ);
			// The first frame header's `show_existing_frame` (1 bit) and `frame_type` (2 bits;
			// 0 = key): a sequence header alone does not make a random access point.
			let key_frame = obus
				.iter()
				.find(|(t, _)| *t == OBU_FRAME || *t == OBU_FRAME_HEADER)
				.and_then(|(_, o)| crate::mp4mux::obu_payload(o)?.first())
				.is_some_and(|b| b & 0xe0 == 0);
			let has_frame = obus.iter().any(|(t, _)| *t == OBU_FRAME || *t == OBU_FRAME_HEADER);
			if !has_frame && !has_seq {
				return None;
			}
			// Low-overhead TUs start with a temporal delimiter.
			let data = if obus.first().is_some_and(|(t, _)| *t == OBU_TD) {
				tu
			} else {
				let mut d = vec![0x12, 0x00];
				d.extend_from_slice(&tu);
				d
			};
			Some(Au { ts, key: has_seq && key_frame, data })
		}
	}
}

// ---- Ring ----------------------------------------------------------------------------------

#[derive(Clone)]
pub struct Stored {
	/// Monotonic 90 kHz time (RTP time, re-based across encoder restarts).
	pub pts: u64,
	pub key: bool,
	pub data: Arc<[u8]>,
}

/// The kept access units + the last parameter sets seen.
pub struct Ring {
	pub codec: VCodec,
	pub aus: VecDeque<Stored>,
	bytes: usize,
	/// Annex-B parameter-set NALs (with start codes) / the AV1 sequence header OBU.
	params: Vec<(u8, Vec<u8>)>,
	last_raw: Option<u32>,
	last_pts: u64,
	last_delta: u64,
	/// Total keyframes ever pushed (a screenshot waits for this to move).
	pub keys_seen: u64,
}

impl Ring {
	pub fn new(codec: VCodec) -> Self {
		Self {
			codec,
			aus: VecDeque::new(),
			bytes: 0,
			params: Vec::new(),
			last_raw: None,
			last_pts: 0,
			last_delta: HZ / 60,
			keys_seen: 0,
		}
	}

	#[cfg_attr(not(test), allow(dead_code))]
	pub fn bytes(&self) -> usize {
		self.bytes
	}

	pub fn span_90k(&self) -> u64 {
		match (self.aus.front(), self.aus.back()) {
			(Some(a), Some(b)) => b.pts - a.pts,
			_ => 0,
		}
	}

	fn timeline(&mut self, raw: u32) -> u64 {
		let pts = match self.last_raw {
			None => 0,
			Some(prev) => {
				let d = raw.wrapping_sub(prev) as i32 as i64;
				if d > 0 && d <= 10 * HZ as i64 {
					self.last_delta = (d as u64).min(HZ / 10).max(1);
					self.last_pts + d as u64
				} else {
					// Encoder restart (new random base) or a backward step: one frame on.
					self.last_pts + self.last_delta
				}
			}
		};
		self.last_raw = Some(raw);
		self.last_pts = pts;
		pts
	}

	fn remember_params(&mut self, au: &Au) {
		match self.codec {
			VCodec::H264 | VCodec::Hevc => {
				for n in split_annexb(&au.data) {
					if nal_is_param(self.codec, n) {
						let t = if self.codec == VCodec::H264 { h264_type(n) } else { hevc_type(n) };
						let mut v = START.to_vec();
						v.extend_from_slice(n);
						match self.params.iter_mut().find(|(k, _)| *k == t) {
							Some(slot) => slot.1 = v,
							None => self.params.push((t, v)),
						}
					}
				}
			}
			VCodec::Av1 => {
				if let Some((_, o)) = av1_obus(&au.data).into_iter().find(|(t, _)| *t == OBU_SEQ) {
					self.params = vec![(OBU_SEQ, o.to_vec())];
				}
			}
		}
	}

	/// Add a complete unit, then trim to `window_90k` (from the newest keyframe that still
	/// covers it) and `cap` bytes.
	pub fn push(&mut self, au: Au, window_90k: u64, cap: usize) {
		let pts = self.timeline(au.ts);
		self.remember_params(&au);
		if au.key {
			self.keys_seen += 1;
		}
		self.bytes += au.data.len();
		self.aus.push_back(Stored { pts, key: au.key, data: au.data.into() });
		self.trim(window_90k, cap);
	}

	pub fn trim(&mut self, window_90k: u64, cap: usize) {
		let Some(newest) = self.aus.back().map(|a| a.pts) else { return };
		let edge = newest.saturating_sub(window_90k);
		let k = self.aus.iter().rposition(|a| a.key && a.pts <= edge);
		match k {
			Some(k) => self.drop_front(k),
			None => {
				// No keyframe old enough: keep a time window (at least KEYLESS_SECS), never
				// dropping a keyframe.
				let edge = newest.saturating_sub(window_90k.max(KEYLESS_SECS * HZ));
				let n = self.aus.iter().take_while(|a| !a.key && a.pts < edge).count();
				self.drop_front(n);
			}
		}
		while self.bytes > cap && self.aus.len() > 1 {
			// Oldest GOP first; with no later keyframe, the oldest unit.
			let n = self.aus.iter().skip(1).position(|a| a.key).map_or(1, |j| j + 1);
			self.drop_front(n);
		}
	}

	fn drop_front(&mut self, n: usize) {
		for a in self.aus.drain(..n) {
			self.bytes -= a.data.len();
		}
	}

	/// The units a file is written from: from index `from`, with the parameter sets in front
	/// of the first one when it does not carry them (no keyframe there, or an encoder that sent
	/// them only once).
	pub fn snapshot(&self, from: usize) -> Vec<Stored> {
		let mut v: Vec<Stored> = self.aus.iter().skip(from).cloned().collect();
		if let Some(first) = v.first_mut() {
			let carried = if self.codec == VCodec::Av1 {
				av1_obus(&first.data).iter().any(|(t, _)| *t == OBU_SEQ)
			} else {
				split_annexb(&first.data).into_iter().any(|n| nal_is_param(self.codec, n))
			};
			if !carried && !self.params.is_empty() {
				let mut d: Vec<u8> = Vec::new();
				if self.codec == VCodec::Av1 {
					// After the temporal delimiter.
					let obus = av1_obus(&first.data);
					let td = obus.first().filter(|(t, _)| *t == OBU_TD).map_or(0, |(_, o)| o.len());
					d.extend_from_slice(&first.data[..td]);
					for (_, p) in &self.params {
						d.extend_from_slice(p);
					}
					d.extend_from_slice(&first.data[td..]);
				} else {
					for (_, p) in &self.params {
						d.extend_from_slice(p);
					}
					d.extend_from_slice(&first.data);
				}
				first.data = d.into();
			}
		}
		v
	}

	/// Index of the newest keyframe (a screenshot decodes from there).
	pub fn newest_key(&self) -> Option<usize> {
		self.aus.iter().rposition(|a| a.key)
	}
}

/// NAL payloads of an Annex-B buffer (start codes and trailing zero bytes stripped: a NAL never
/// ends in 0x00).
pub(crate) fn split_annexb(d: &[u8]) -> Vec<&[u8]> {
	let mut starts = Vec::new();
	let mut i = 0usize;
	while i + 3 <= d.len() {
		if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
			starts.push((i, i + 3));
			i += 3;
		} else {
			i += 1;
		}
	}
	let mut out = Vec::new();
	for (j, &(_, s)) in starts.iter().enumerate() {
		let mut e = starts.get(j + 1).map_or(d.len(), |&(b, _)| b);
		while e > s && d[e - 1] == 0 {
			e -= 1;
		}
		out.push(&d[s..e]);
	}
	out
}

// ---- Files ---------------------------------------------------------------------------------

/// IVF: 32-byte header, then per frame `[u32 size][u64 pts][data]`, time base 1/90000.
fn write_ivf(path: &Path, codec: VCodec, aus: &[Stored]) -> std::io::Result<()> {
	let f = std::fs::File::create(path)?;
	let mut w = std::io::BufWriter::new(f);
	let base = aus.first().map_or(0, |a| a.pts);
	let mut h = Vec::with_capacity(32);
	h.extend_from_slice(b"DKIF");
	h.extend_from_slice(&0u16.to_le_bytes());
	h.extend_from_slice(&32u16.to_le_bytes());
	h.extend_from_slice(codec.fourcc());
	h.extend_from_slice(&0u16.to_le_bytes()); // width / height: from the sequence header
	h.extend_from_slice(&0u16.to_le_bytes());
	h.extend_from_slice(&(HZ as u32).to_le_bytes());
	h.extend_from_slice(&1u32.to_le_bytes());
	h.extend_from_slice(&(aus.len() as u32).to_le_bytes());
	h.extend_from_slice(&0u32.to_le_bytes());
	w.write_all(&h)?;
	for a in aus {
		w.write_all(&(a.data.len() as u32).to_le_bytes())?;
		w.write_all(&(a.pts - base).to_le_bytes())?;
		w.write_all(&a.data)?;
	}
	w.flush()
}

/// MPEG-2 CRC-32 (PSI sections).
fn crc32_mpeg(d: &[u8]) -> u32 {
	let mut c = 0xFFFF_FFFFu32;
	for &b in d {
		c ^= (b as u32) << 24;
		for _ in 0..8 {
			c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
		}
	}
	c
}

const TS_PMT_PID: u16 = 0x1000;
const TS_VIDEO_PID: u16 = 0x100;

/// Cut `data` into 188-byte TS packets on `pid` (PUSI + optional PCR on the first; the last is
/// padded with adaptation-field stuffing).
fn ts_packets(out: &mut Vec<u8>, pid: u16, cc: &mut u8, pcr: Option<u64>, mut data: &[u8]) {
	let mut first = true;
	while first || !data.is_empty() {
		let pcr_here = if first { pcr } else { None };
		let min_af = if pcr_here.is_some() { 8 } else { 0 };
		let n = data.len().min(184 - min_af);
		let af_len = 184 - n; // whole adaptation field incl. its length byte
		let mut pkt = [0xFFu8; 188];
		pkt[0] = 0x47;
		pkt[1] = (if first { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1f);
		pkt[2] = pid as u8;
		pkt[3] = (if af_len > 0 { 0x30 } else { 0x10 }) | (*cc & 0x0f);
		*cc = cc.wrapping_add(1);
		if af_len > 0 {
			pkt[4] = (af_len - 1) as u8;
			if af_len > 1 {
				pkt[5] = 0x00;
				if let Some(b) = pcr_here {
					pkt[5] = 0x10;
					pkt[6..12].copy_from_slice(&[
						(b >> 25) as u8,
						(b >> 17) as u8,
						(b >> 9) as u8,
						(b >> 1) as u8,
						((b & 1) << 7) as u8 | 0x7e,
						0,
					]);
				}
			}
		}
		pkt[4 + af_len..].copy_from_slice(&data[..n]);
		out.extend_from_slice(&pkt);
		data = &data[n..];
		first = false;
	}
}

fn ts_section(out: &mut Vec<u8>, pid: u16, cc: &mut u8, body: &[u8]) {
	let mut sec = body.to_vec();
	let crc = crc32_mpeg(&sec);
	sec.extend_from_slice(&crc.to_be_bytes());
	let mut pl = vec![0u8]; // pointer field
	pl.extend_from_slice(&sec);
	pl.resize(184, 0xFF);
	ts_packets(out, pid, cc, None, &pl);
}

/// MPEG-TS (H.264 / HEVC: Annex-B is what TS carries, with a 90 kHz PTS per access unit).
/// ffmpeg's IVF demuxer has no HEVC, so TS is the timestamped container for both.
fn write_ts(path: &Path, codec: VCodec, aus: &[Stored]) -> std::io::Result<()> {
	let stream_type: u8 = if codec == VCodec::Hevc { 0x24 } else { 0x1b };
	let mut out = Vec::with_capacity(aus.iter().map(|a| a.data.len()).sum::<usize>() * 105 / 100 + 1024);
	let (mut cc_pat, mut cc_pmt, mut cc_v) = (0u8, 0u8, 0u8);
	let s = 13u8; // PAT section length
	ts_section(&mut out, 0, &mut cc_pat, &[
		0x00, 0xb0, s, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01,
		0xe0 | (TS_PMT_PID >> 8) as u8, TS_PMT_PID as u8,
	]);
	let s = 18u8; // PMT section length
	ts_section(&mut out, TS_PMT_PID, &mut cc_pmt, &[
		0x02, 0xb0, s, 0x00, 0x01, 0xc1, 0x00, 0x00,
		0xe0 | (TS_VIDEO_PID >> 8) as u8, TS_VIDEO_PID as u8, 0xf0, 0x00,
		stream_type, 0xe0 | (TS_VIDEO_PID >> 8) as u8, TS_VIDEO_PID as u8, 0xf0, 0x00,
	]);
	let base = aus.first().map_or(0, |a| a.pts);
	for a in aus {
		// Start at 1 s; 33-bit PTS.
		let pts = (a.pts - base + HZ) & ((1u64 << 33) - 1);
		let mut pes = vec![0, 0, 1, 0xe0, 0, 0, 0x80, 0x80, 5];
		pes.extend_from_slice(&[
			0x21 | ((pts >> 29) as u8 & 0x0e),
			(pts >> 22) as u8,
			((pts >> 14) as u8 & 0xfe) | 1,
			(pts >> 7) as u8,
			((pts << 1) as u8 & 0xfe) | 1,
		]);
		pes.extend_from_slice(&a.data);
		ts_packets(&mut out, TS_VIDEO_PID, &mut cc_v, Some(pts.saturating_sub(HZ / 10)), &pes);
	}
	std::fs::write(path, out)
}

/// Write the units with their timestamps in a container ffmpeg reads; returns its `-f` name.
pub fn write_stream(path: &Path, codec: VCodec, aus: &[Stored]) -> std::io::Result<&'static str> {
	match codec {
		VCodec::Av1 => write_ivf(path, codec, aus).map(|_| "ivf"),
		_ => write_ts(path, codec, aus).map(|_| "mpegts"),
	}
}

/// `Pulsar <host> <YYYY-MM-DD HH-MM-SS>.<ext>` with the host name made file-name safe.
pub fn file_name(host: &str, when: &chrono::DateTime<chrono::Local>, ext: &str) -> String {
	let mut h: String = host
		.chars()
		.map(|c| if c.is_control() || "\\/:*?\"<>|".contains(c) { ' ' } else { c })
		.collect::<String>()
		.split_whitespace()
		.collect::<Vec<_>>()
		.join(" ");
	h = h.trim_matches('.').trim().chars().take(60).collect::<String>().trim().to_string();
	if h.is_empty() {
		h = "session".into();
	}
	format!("Pulsar {h} {}.{ext}", when.format("%Y-%m-%d %H-%M-%S"))
}

/// `dir/name`, or `name (2)` … when it exists.
fn unique_path(dir: &Path, name: &str) -> PathBuf {
	let p = dir.join(name);
	if !p.exists() {
		return p;
	}
	let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
	(2..1000).map(|i| dir.join(format!("{stem} ({i}).{ext}"))).find(|p| !p.exists()).unwrap_or(p)
}

fn temp_path(tag: &str) -> PathBuf {
	let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
	std::env::temp_dir().join(format!("pulsar-{tag}-{}-{n}.tmp", std::process::id()))
}

/// `cmd.output()` with a time limit: a user's own ffmpeg is an unknown build, and a wedged one
/// must not hang the caller. Past `limit` the process is killed and the result is `TimedOut`.
pub(crate) fn output_within(cmd: &mut std::process::Command, limit: Duration) -> std::io::Result<std::process::Output> {
	use std::io::Read;
	use std::process::Stdio;
	let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
	fn collect(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
		std::thread::spawn(move || {
			let mut v = Vec::new();
			if let Some(mut p) = pipe {
				let _ = p.read_to_end(&mut v);
			}
			v
		})
	}
	let (out, err) = (collect(child.stdout.take()), collect(child.stderr.take()));
	let until = Instant::now() + limit;
	let status = loop {
		if let Some(st) = child.try_wait()? {
			break st;
		}
		if Instant::now() >= until {
			let _ = child.kill();
			let _ = child.wait();
			// The readers are left alone: a launcher shim's own child may still hold the pipes.
			return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("no result in {} s", limit.as_secs())));
		}
		std::thread::sleep(Duration::from_millis(5));
	};
	Ok(std::process::Output { status, stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default() })
}

/// The longest one ffmpeg call of a clip / screenshot may take.
const FFMPEG_LIMIT: Duration = Duration::from_secs(60);

fn ffmpeg(bin: &str, args: &[&str]) -> Result<std::process::Output, String> {
	let mut c = std::process::Command::new(bin);
	c.args(args);
	crate::process::no_window(&mut c);
	output_within(&mut c, FFMPEG_LIMIT).map_err(|e| format!("ffmpeg failed ({bin}): {e}"))
}

fn stderr_tail(o: &std::process::Output) -> String {
	let s = String::from_utf8_lossy(&o.stderr);
	let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
	lines[lines.len().saturating_sub(3)..].join(" | ")
}

/// ffmpeg fallback: remux the units into `out` (MP4; Matroska when `out` ends in .mkv) without
/// re-encoding.
pub fn save_clip_ffmpeg(bin: &str, codec: VCodec, aus: &[Stored], out: &Path) -> Result<(), String> {
	if aus.is_empty() {
		return Err("nothing buffered yet".into());
	}
	let tmp = temp_path("clip");
	let fmt = write_stream(&tmp, codec, aus).map_err(|e| format!("temp file: {e}"))?;
	let tmp_s = tmp.to_string_lossy().into_owned();
	let out_s = out.to_string_lossy().into_owned();
	let mut args: Vec<&str> = vec!["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-f", fmt, "-i", &tmp_s, "-map", "0:v:0", "-c", "copy"];
	if codec == VCodec::Hevc {
		args.extend(["-tag:v", "hvc1"]); // plays in QuickTime / Apple players too
	}
	if !out_s.ends_with(".mkv") {
		args.extend(["-movflags", "+faststart"]);
	}
	args.push(&out_s);
	let r = ffmpeg(bin, &args);
	let _ = std::fs::remove_file(&tmp);
	let o = r?;
	if !o.status.success() || !out.is_file() {
		let _ = std::fs::remove_file(out);
		return Err(format!("ffmpeg remux failed: {}", stderr_tail(&o)));
	}
	Ok(())
}

/// Whether this ffmpeg build has the zscale + tonemap filters (HDR → SDR screenshots).
fn has_tonemap(bin: &str) -> bool {
	static CACHE: OnceLock<Mutex<std::collections::HashMap<String, bool>>> = OnceLock::new();
	let m = CACHE.get_or_init(Default::default);
	if let Some(v) = m.lock().unwrap().get(bin) {
		return *v;
	}
	let v = ffmpeg(bin, &["-hide_banner", "-nostdin", "-filters"])
		.map(|o| {
			let s = String::from_utf8_lossy(&o.stdout);
			let has = |f: &str| s.lines().any(|l| l.split_whitespace().nth(1) == Some(f));
			has("zscale") && has("tonemap")
		})
		.unwrap_or(false);
	m.lock().unwrap().insert(bin.to_owned(), v);
	v
}

/// ffmpeg fallback: decode the units and write the LAST decoded picture as PNG. Returns whether
/// the picture was tone-mapped from HDR.
pub fn save_shot_ffmpeg(bin: &str, codec: VCodec, aus: &[Stored], out: &Path) -> Result<bool, String> {
	if aus.is_empty() {
		return Err("no picture buffered yet".into());
	}
	let tmp = temp_path("shot");
	let fmt = write_stream(&tmp, codec, aus).map_err(|e| format!("temp file: {e}"))?;
	let tmp_s = tmp.to_string_lossy().into_owned();
	let out_s = out.to_string_lossy().into_owned();
	let r = (|| {
		// The stream's transfer: PQ / HLG = HDR (ffmpeg prints it with the stream info).
		let probe = ffmpeg(bin, &["-hide_banner", "-nostdin", "-f", fmt, "-i", &tmp_s])?;
		let info = String::from_utf8_lossy(&probe.stderr).to_ascii_lowercase();
		let hdr = info.contains("smpte2084") || info.contains("arib-std-b67");
		let tonemap = hdr && has_tonemap(bin);
		if hdr && !tonemap {
			tracing::warn!("replay: HDR screenshot saved without tone mapping (this ffmpeg has no zscale/tonemap)");
		}
		let post = if tonemap {
			"zscale=t=linear:npl=203,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=pc,format=rgb24"
		} else {
			"format=rgb24"
		};
		// Only the last few pictures are converted + encoded (`-update 1` keeps overwriting
		// the one file, so the last decoded picture wins); a decode that yields fewer
		// pictures than units retries over all of them.
		let n = aus.len();
		for skip in [n.saturating_sub(4), 0] {
			let vf = if skip > 0 { format!("select='gte(n\\,{skip})',{post}") } else { post.to_string() };
			let _ = std::fs::remove_file(out);
			let shot = |mode| {
				ffmpeg(
					bin,
					&[
						"-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-flags2", "+showall", "-f", fmt, "-i",
						&tmp_s, "-map", "0:v:0", "-vf", &vf, mode, "passthrough", "-update", "1", "-c:v", "png",
						"-f", "image2", &out_s,
					],
				)
			};
			let mut o = shot("-fps_mode")?;
			// Before ffmpeg 5.1 (Ubuntu 22.04 has 4.4) the option had another name.
			if !o.status.success() && String::from_utf8_lossy(&o.stderr).contains("fps_mode") {
				o = shot("-vsync")?;
			}
			if o.status.success() && out.is_file() && std::fs::metadata(out).map_or(0, |m| m.len()) > 0 {
				return Ok(tonemap);
			}
			if skip == 0 {
				return Err(format!("ffmpeg decode failed: {}", stderr_tail(&o)));
			}
		}
		Err("no picture decoded".to_string())
	})();
	let _ = std::fs::remove_file(&tmp);
	r
}

// ---- Sessions ------------------------------------------------------------------------------

struct Shared {
	id: u64,
	host: Mutex<String>,
	want_idr: AtomicBool,
	/// A screenshot waits for a keyframe: ask now, whatever the replay setting.
	shot_wants_key: AtomicBool,
	ring: Mutex<Ring>,
}

fn sessions() -> &'static Mutex<Vec<Arc<Shared>>> {
	static S: OnceLock<Mutex<Vec<Arc<Shared>>>> = OnceLock::new();
	S.get_or_init(Default::default)
}

enum Msg {
	Pkt(VCodec, Vec<u8>),
}

/// The per-session tap `play/hold.rs` holds: one per streamed session, dropped with it.
pub struct Tap {
	tx: SyncSender<Msg>,
	shared: Arc<Shared>,
	codec_s: String,
	codec: VCodec,
}

impl Tap {
	/// Start the recorder for session `id` streaming `codec` (wire id).
	pub fn start(id: u64, codec: &str) -> Tap {
		let c = VCodec::from_wire(codec);
		let shared = Arc::new(Shared {
			id,
			host: Mutex::new(String::new()),
			want_idr: AtomicBool::new(false),
			shot_wants_key: AtomicBool::new(false),
			ring: Mutex::new(Ring::new(c)),
		});
		let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE);
		let sh = shared.clone();
		let _ = std::thread::Builder::new().name(format!("replay-{id}")).spawn(move || recorder(sh, rx, c));
		sessions().lock().unwrap().push(shared.clone());
		Tap { tx, shared, codec_s: codec.to_owned(), codec: c }
	}

	/// One video RTP datagram (as forwarded to the renderer). Never blocks.
	pub fn video(&mut self, codec: &str, rtp: &[u8]) {
		if codec != self.codec_s {
			self.codec_s = codec.to_owned();
			self.codec = VCodec::from_wire(codec);
		}
		if let Err(TrySendError::Full(_)) = self.tx.try_send(Msg::Pkt(self.codec, rtp.to_vec())) {
			tracing::trace!("replay: recorder queue full, packet dropped");
		}
	}

	/// The host's display name (file names).
	pub fn host_name(&self, name: &str) {
		*self.shared.host.lock().unwrap() = name.to_owned();
	}

	/// The recorder wants a keyframe from the host (send `MediaNack([0])`). Clears it.
	pub fn take_idr_request(&self) -> bool {
		self.shared.want_idr.swap(false, Ordering::Relaxed)
	}
}

impl Drop for Tap {
	fn drop(&mut self) {
		let id = self.shared.id;
		sessions().lock().unwrap().retain(|s| !Arc::ptr_eq(s, &self.shared));
		tracing::debug!(session = id, "replay: session tap closed");
	}
}

fn recorder(sh: Arc<Shared>, rx: Receiver<Msg>, codec: VCodec) {
	let t0 = Instant::now();
	let ms = || t0.elapsed().as_millis() as u64;
	let mut asm = Assembler::new(codec);
	let mut last_key = Instant::now();
	let mut last_req: Option<Instant> = None;
	loop {
		let aus = match rx.recv_timeout(Duration::from_millis(100)) {
			Ok(Msg::Pkt(c, p)) => {
				if c != asm.codec() {
					// A codec switch: a new stream, nothing before it can go in the same file.
					asm = Assembler::new(c);
					*sh.ring.lock().unwrap() = Ring::new(c);
				}
				asm.push(&p, ms())
			}
			Err(std::sync::mpsc::RecvTimeoutError::Timeout) => asm.poll(ms()),
			Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
		};
		let on = ENABLED.load(Ordering::Relaxed);
		if !aus.is_empty() {
			let (window, cap) = if on { (CLIP_SECS * HZ, CAP_REPLAY) } else { (0, CAP_IDLE) };
			let mut ring = sh.ring.lock().unwrap();
			for au in aus {
				if au.key {
					last_key = Instant::now();
				}
				ring.push(au, window, cap);
			}
		}
		let now = Instant::now();
		let due = last_req.is_none_or(|t| now.duration_since(t) >= KEY_EVERY);
		if on && due && now.duration_since(last_key) >= KEY_EVERY {
			sh.want_idr.store(true, Ordering::Relaxed);
			last_req = Some(now);
		}
		if sh.shot_wants_key.swap(false, Ordering::Relaxed) {
			sh.want_idr.store(true, Ordering::Relaxed);
		}
	}
}

/// The session a command acts on: `id`, else the most recently started live one.
fn pick(id: Option<u64>) -> Result<Arc<Shared>, String> {
	let s = sessions().lock().unwrap();
	match id {
		Some(id) => s.iter().rev().find(|x| x.id == id).cloned(),
		None => s.last().cloned(),
	}
	.ok_or_else(|| "no streamed session".to_string())
}

fn out_dir(app: &AppHandle, pictures: bool) -> Result<PathBuf, String> {
	let p = app.path();
	let base = if pictures { p.picture_dir() } else { p.video_dir() };
	let dir = base
		.or_else(|_| p.home_dir().map(|h| h.join(if pictures { "Pictures" } else { "Videos" })))
		.map_err(|e| e.to_string())?
		.join("Pulsar");
	std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
	Ok(dir)
}

fn host_label(sh: &Shared) -> String {
	let h = sh.host.lock().unwrap().clone();
	if h.trim().is_empty() { sh.id.to_string() } else { h }
}

#[derive(Clone, Serialize)]
struct Saved {
	kind: &'static str,
	path: String,
}

#[derive(Clone, Serialize)]
struct Failed {
	kind: &'static str,
	error: String,
}

fn report(app: &AppHandle, kind: &'static str, r: &Result<String, String>) {
	match r {
		Ok(path) => {
			tracing::info!(kind, %path, "replay: saved");
			let _ = app.emit("capture-saved", Saved { kind, path: path.clone() });
		}
		Err(error) => {
			tracing::warn!(kind, %error, "replay: save failed");
			let _ = app.emit("capture-failed", Failed { kind, error: error.clone() });
		}
	}
}

fn clip_blocking(app: &AppHandle, id: Option<u64>) -> Result<String, String> {
	let sh = pick(id)?;
	let (codec, aus) = {
		let r = sh.ring.lock().unwrap();
		(r.codec, r.snapshot(0))
	};
	if aus.is_empty() {
		return Err("nothing buffered yet".into());
	}
	let dir = out_dir(app, false)?;
	let out = unique_path(&dir, &file_name(&host_label(&sh), &chrono::Local::now(), "mp4"));
	let native = match crate::mp4mux::write(&out, codec, &aus) {
		Ok(()) => return Ok(out.to_string_lossy().into_owned()),
		Err(e) => e,
	};
	if !crate::process::ffmpeg_available(app) {
		return Err(format!("could not write the clip: {native}"));
	}
	tracing::warn!(error = %native, "replay: MP4 writer failed, trying the ffmpeg CLI");
	let bin = crate::process::ffmpeg_bin(app);
	match save_clip_ffmpeg(&bin, codec, &aus, &out) {
		Ok(()) => Ok(out.to_string_lossy().into_owned()),
		// AV1 in MP4 depends on the ffmpeg build; Matroska always takes it.
		Err(e) if codec == VCodec::Av1 => {
			tracing::warn!(error = %e, "replay: AV1 MP4 remux failed, trying Matroska");
			let out = out.with_extension("mkv");
			save_clip_ffmpeg(&bin, codec, &aus, &out).map(|_| out.to_string_lossy().into_owned())
		}
		Err(e) => Err(e),
	}
}

/// Native decode → PNG, else the ffmpeg CLI when there is one.
fn save_shot(app: &AppHandle, codec: VCodec, aus: &[Stored], out: &Path) -> Result<(), String> {
	let native = match crate::video_still::last_picture(codec, aus) {
		Ok(pic) => {
			if pic.tone_mapped {
				tracing::info!("replay: HDR screenshot tone-mapped to SDR");
			}
			return crate::video_still::save_png(&pic, out);
		}
		Err(e) => e,
	};
	if !crate::process::ffmpeg_available(app) {
		return Err(format!("could not decode the picture: {native}"));
	}
	tracing::info!(reason = %native, "replay: no native decode, screenshot through the ffmpeg CLI");
	save_shot_ffmpeg(&crate::process::ffmpeg_bin(app), codec, aus, out).map(|_| ())
}

fn shot_blocking(app: &AppHandle, id: Option<u64>) -> Result<String, String> {
	let sh = pick(id)?;
	let start = Instant::now();
	let (codec, aus) = loop {
		{
			let r = sh.ring.lock().unwrap();
			if let Some(k) = r.newest_key() {
				break (r.codec, r.snapshot(k));
			}
			if start.elapsed() >= SHOT_KEY_WAIT {
				// No keyframe came (an intra-refresh stream?): decode what there is.
				break (r.codec, r.snapshot(0));
			}
		}
		if start.elapsed() < Duration::from_millis(60) {
			sh.shot_wants_key.store(true, Ordering::Relaxed);
		}
		std::thread::sleep(Duration::from_millis(50));
	};
	if aus.is_empty() {
		return Err("no picture received yet".into());
	}
	let dir = out_dir(app, true)?;
	let out = unique_path(&dir, &file_name(&host_label(&sh), &chrono::Local::now(), "png"));
	save_shot(app, codec, &aus, &out)?;
	Ok(out.to_string_lossy().into_owned())
}

// ---- Commands ------------------------------------------------------------------------------

/// The user's "instant replay" setting (off by default; not persisted here — the UI calls this
/// with its saved value at start-up). On: keep the last 30 s and keep keyframes coming.
#[tauri::command]
pub(crate) fn replay_set(enabled: bool) {
	ENABLED.store(enabled, Ordering::Relaxed);
	tracing::info!(enabled, "replay: setting");
}

#[derive(Serialize)]
pub(crate) struct ReplayStatus {
	enabled: bool,
	/// A streamed session is being tapped.
	live: bool,
	/// Seconds of video buffered for that session.
	buffered_secs: f64,
}

/// Whether replay is on and how much the (given / latest) session has buffered.
#[tauri::command]
pub(crate) fn replay_status(id: Option<u64>) -> ReplayStatus {
	let enabled = ENABLED.load(Ordering::Relaxed);
	match pick(id) {
		Ok(sh) => {
			let span = sh.ring.lock().unwrap().span_90k();
			ReplayStatus { enabled, live: true, buffered_secs: span as f64 / HZ as f64 }
		}
		Err(_) => ReplayStatus { enabled, live: false, buffered_secs: 0.0 },
	}
}

/// Save the buffered replay (up to the last 30 s; with replay off, since the last keyframe) as
/// MP4 under Videos/Pulsar. Returns the file path; also emits `capture-saved` /
/// `capture-failed` `{ kind: "clip" }`. `id` = session id, default the latest session.
#[tauri::command]
pub(crate) async fn replay_save(app: AppHandle, id: Option<u64>) -> Result<String, String> {
	let a = app.clone();
	let r = tokio::task::spawn_blocking(move || clip_blocking(&a, id)).await.map_err(|e| e.to_string())?;
	report(&app, "clip", &r);
	r
}

/// Save the newest streamed picture as PNG under Pictures/Pulsar (waits up to 3 s for a
/// keyframe when none is buffered). Emits `capture-saved` / `capture-failed` `{ kind: "shot" }`.
#[tauri::command]
pub(crate) async fn screenshot_save(app: AppHandle, id: Option<u64>) -> Result<String, String> {
	let a = app.clone();
	let r = tokio::task::spawn_blocking(move || shot_blocking(&a, id)).await.map_err(|e| e.to_string())?;
	report(&app, "shot", &r);
	r
}

// ---- Tests ---------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
	use super::*;

	fn rtp(seq: u16, ts: u32, marker: bool, pl: &[u8]) -> Vec<u8> {
		let mut p = vec![0x80, if marker { 0x80 | 96 } else { 96 }];
		p.extend_from_slice(&seq.to_be_bytes());
		p.extend_from_slice(&ts.to_be_bytes());
		p.extend_from_slice(&7u32.to_be_bytes());
		p.extend_from_slice(pl);
		p
	}

	#[test]
	fn h264_fu_a_and_stap_a_reassemble_to_annexb() {
		let mut a = Assembler::new(VCodec::H264);
		// STAP-A with SPS + PPS, then an IDR in two FU-A fragments.
		let stap = [24u8, 0, 2, 0x67, 0xAA, 0, 2, 0x68, 0xBB];
		assert!(a.push(&rtp(10, 900, false, &stap), 0).is_empty());
		assert!(a.push(&rtp(11, 900, false, &[0x60 | 28, 0x80 | 5, 1, 2]), 0).is_empty());
		let out = a.push(&rtp(12, 900, true, &[0x60 | 28, 0x40 | 5, 3]), 0);
		assert_eq!(out.len(), 1);
		assert!(out[0].key);
		assert_eq!(out[0].data, vec![0, 0, 0, 1, 0x67, 0xAA, 0, 0, 0, 1, 0x68, 0xBB, 0, 0, 0, 1, 0x65, 1, 2, 3]);
	}

	#[test]
	fn reordered_packets_wait_and_a_lost_one_drops_only_its_unit() {
		let mut a = Assembler::new(VCodec::H264);
		assert_eq!(a.push(&rtp(1, 100, true, &[0x41, 1]), 0).len(), 1);
		// seq 3 before 2: held, then both units come out in order.
		assert!(a.push(&rtp(3, 300, true, &[0x41, 3]), 0).is_empty());
		let out = a.push(&rtp(2, 200, true, &[0x41, 2]), 10);
		assert_eq!(out.iter().map(|u| u.ts).collect::<Vec<_>>(), vec![200, 300]);
		// seq 4 (head of unit 400) lost: 5 closes the broken unit, 6 is whole.
		assert!(a.push(&rtp(5, 400, true, &[0x41, 5]), 100).is_empty());
		assert!(a.push(&rtp(6, 500, true, &[0x41, 6]), 100).is_empty());
		let out = a.poll(100 + WAIT_MS);
		assert_eq!(out.iter().map(|u| u.ts).collect::<Vec<_>>(), vec![500]);
		// A late retransmit of 4 is ignored.
		assert!(a.push(&rtp(4, 400, false, &[0x41, 4]), 800).is_empty());
	}

	#[test]
	fn sequence_wrap_and_encoder_restart() {
		let mut a = Assembler::new(VCodec::H264);
		assert_eq!(a.push(&rtp(65535, 1, true, &[0x65, 1]), 0).len(), 1);
		assert_eq!(a.push(&rtp(0, 2, true, &[0x41, 1]), 0).len(), 1);
		// Fresh random base far away: resync, not a 20000-packet hole.
		assert_eq!(a.push(&rtp(20000, 9, true, &[0x65, 1]), 0).len(), 1);
	}

	#[test]
	fn hevc_fu_restores_the_two_byte_header() {
		let mut a = Assembler::new(VCodec::Hevc);
		// IDR_W_RADL (19), layer 0, tid 1: header 0x26 0x01. FU PayloadHdr type 49 → 0x62 0x01.
		assert!(a.push(&rtp(1, 5, false, &[0x62, 0x01, 0x80 | 19, 9]), 0).is_empty());
		let out = a.push(&rtp(2, 5, true, &[0x62, 0x01, 0x40 | 19, 8]), 0);
		assert_eq!(out[0].data, vec![0, 0, 0, 1, 0x26, 0x01, 9, 8]);
		assert!(out[0].key);
	}

	#[test]
	fn av1_rfc_style_size_less_obus_get_sizes_and_a_td() {
		let mut a = Assembler::new(VCodec::Av1);
		// W=2: seq header (type 1, no size field) then a frame OBU (type 6) split Y/Z.
		let seq_obu = [0x08u8, 0xAA, 0xBB];
		let mut p1 = vec![0x40 | 0x20 | 0x08]; // Y=1, W=2, N=1
		p1.push(seq_obu.len() as u8);
		p1.extend_from_slice(&seq_obu);
		p1.extend_from_slice(&[0x30, 1, 2]); // frame OBU head (no size), continues
		assert!(a.push(&rtp(1, 7, false, &p1), 0).is_empty());
		let p2 = vec![0x80 | 0x10, 3, 4]; // Z=1, W=1
		let out = a.push(&rtp(2, 7, true, &p2), 0);
		assert_eq!(out.len(), 1);
		assert!(out[0].key);
		assert_eq!(out[0].data, vec![0x12, 0x00, 0x0A, 2, 0xAA, 0xBB, 0x32, 4, 1, 2, 3, 4]);
	}

	#[test]
	fn av1_pulsar_chunks_concatenate() {
		let mut a = Assembler::new(VCodec::Av1);
		// One sized frame OBU (type 6, size 4) split into two W=0 elements, Z=Y=0.
		let p1 = vec![0x00, 3, 0x32, 4, 1];
		let p2 = vec![0x00, 3, 2, 3, 4];
		assert!(a.push(&rtp(1, 7, false, &p1), 0).is_empty());
		let out = a.push(&rtp(2, 7, true, &p2), 0);
		assert_eq!(out[0].data, vec![0x12, 0x00, 0x32, 4, 1, 2, 3, 4]);
		assert!(!out[0].key);
	}

	fn au(ts_s: f64, key: bool, len: usize) -> Au {
		let mut data = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
		data.resize(len.max(5), 7);
		Au { ts: (ts_s * HZ as f64) as u32, key, data }
	}

	#[test]
	fn ring_keeps_the_keyframe_that_covers_the_window() {
		let mut r = Ring::new(VCodec::H264);
		let w = 30 * HZ;
		for i in 0..=600 {
			// 10 fps, a keyframe every 10 s.
			r.push(au(i as f64 / 10.0, i % 100 == 0, 10), w, usize::MAX);
		}
		// Newest = 60 s; window edge 30 s; keyframe at 30 s exactly.
		assert!(r.aus[0].key);
		assert_eq!(r.aus[0].pts, 30 * HZ);
		r.push(au(60.1, false, 10), w, usize::MAX);
		assert_eq!(r.aus[0].pts, 30 * HZ, "edge 30.1 s: the 30 s keyframe still covers it");
		// Replay off: only from the newest keyframe.
		r.trim(0, usize::MAX);
		assert_eq!(r.aus[0].pts, 60 * HZ);
	}

	#[test]
	fn ring_cap_drops_the_oldest_gop_and_keyless_keeps_a_window() {
		let mut r = Ring::new(VCodec::H264);
		for i in 0..30 {
			r.push(au(i as f64, i % 10 == 0, 1000), 100 * HZ, 25_000);
		}
		assert!(r.bytes() <= 25_000);
		assert!(r.aus[0].key, "cut at a GOP boundary");
		let mut k = Ring::new(VCodec::H264);
		for i in 0..100 {
			k.push(au(i as f64 / 10.0, false, 10), 0, usize::MAX);
		}
		assert!(k.span_90k() >= (KEYLESS_SECS - 1) * HZ && k.span_90k() <= KEYLESS_SECS * HZ);
	}

	#[test]
	fn keyless_snapshot_gets_the_parameter_sets() {
		let mut r = Ring::new(VCodec::H264);
		r.push(Au { ts: 0, key: true, data: vec![0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3] }, 0, usize::MAX);
		for i in 1..100u32 {
			r.push(Au { ts: i * 9000, key: false, data: vec![0, 0, 0, 1, 0x41, i as u8] }, 0, 300);
		}
		assert!(!r.aus[0].key);
		let s = r.snapshot(0);
		assert!(s[0].data.starts_with(&[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x41]));
	}

	#[test]
	fn a_keyframe_without_its_parameter_sets_gets_them_back() {
		let mut r = Ring::new(VCodec::H264);
		r.push(Au { ts: 0, key: true, data: vec![0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3] }, 0, usize::MAX);
		r.push(Au { ts: 3000, key: true, data: vec![0, 0, 0, 1, 0x65, 4] }, 0, usize::MAX);
		assert_eq!(r.aus.len(), 1);
		let s = r.snapshot(0);
		assert_eq!(&s[0].data[..], &[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 4]);
	}

	#[test]
	fn av1_sequence_header_with_an_inter_frame_is_no_keyframe() {
		let mut a = Assembler::new(VCodec::Av1);
		// Sized sequence header, then a frame OBU whose frame_type is 1 (inter).
		let out = a.push(&rtp(1, 7, true, &[0x00, 7, 0x0A, 1, 0xAA, 0x32, 2, 0x20, 1]), 0);
		assert!(!out[0].key);
		let out = a.push(&rtp(2, 8, true, &[0x00, 7, 0x0A, 1, 0xAA, 0x32, 2, 0x10, 1]), 0);
		assert!(out[0].key);
	}

	#[test]
	fn a_stuck_process_is_given_up_on() {
		let mut c = if cfg!(windows) {
			let mut c = std::process::Command::new("ping");
			c.args(["-n", "30", "127.0.0.1"]);
			c
		} else {
			let mut c = std::process::Command::new("sleep");
			c.arg("30");
			c
		};
		crate::process::no_window(&mut c);
		let t = Instant::now();
		let e = output_within(&mut c, Duration::from_millis(300)).unwrap_err();
		assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
		assert!(t.elapsed() < Duration::from_secs(10));
	}

	#[test]
	fn timeline_survives_an_encoder_restart() {
		let mut r = Ring::new(VCodec::H264);
		r.push(Au { ts: 1000, key: true, data: vec![0, 0, 0, 1, 0x65] }, HZ * 30, usize::MAX);
		r.push(Au { ts: 2500, key: false, data: vec![0, 0, 0, 1, 0x41] }, HZ * 30, usize::MAX);
		r.push(Au { ts: 3_000_000_000, key: true, data: vec![0, 0, 0, 1, 0x65] }, HZ * 30, usize::MAX);
		let p: Vec<u64> = r.aus.iter().map(|a| a.pts).collect();
		assert_eq!(p, vec![0, 1500, 3000]);
	}

	#[test]
	fn file_names_are_safe() {
		use chrono::TimeZone;
		let t = chrono::Local.with_ymd_and_hms(2026, 12, 8, 9, 5, 7).unwrap();
		assert_eq!(file_name("Ahmet's PC", &t, "mp4"), "Pulsar Ahmet's PC 2026-12-08 09-05-07.mp4");
		assert_eq!(file_name("a/b:c*?", &t, "png"), "Pulsar a b c 2026-12-08 09-05-07.png");
		assert_eq!(file_name("  ", &t, "png"), "Pulsar session 2026-12-08 09-05-07.png");
	}

	// ---- End to end: ffmpeg testsrc → host packetizer → recorder → MP4 / PNG -----------------

	fn test_ffmpeg() -> Option<String> {
		let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
		let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources").join(name);
		if p.is_file() && ffmpeg(&p.to_string_lossy(), &["-hide_banner", "-version"]).is_ok_and(|o| o.status.success()) {
			return Some(p.to_string_lossy().into_owned());
		}
		// Else one on PATH.
		ffmpeg("ffmpeg", &["-hide_banner", "-version"]).is_ok_and(|o| o.status.success()).then(|| "ffmpeg".to_string())
	}

	fn has_encoder(bin: &str, name: &str) -> bool {
		let o = ffmpeg(bin, &["-hide_banner", "-encoders"]).unwrap();
		String::from_utf8_lossy(&o.stdout).lines().any(|l| l.split_whitespace().nth(1) == Some(name))
	}

	/// Encode `frames` of testsrc at 30 fps with AUDs, split into access units.
	fn encode(bin: &str, codec: VCodec, frames: u32, dir: &Path, hdr: bool, size: &str) -> Vec<Vec<u8>> {
		let (enc, params, fmt, ext): (&str, &[&str], &str, &str) = match codec {
			VCodec::H264 => ("libx264", &["-x264-params", "aud=1:keyint=60:bframes=0"], "h264", "h264"),
			VCodec::Hevc if hdr => (
				"libx265",
				&["-x265-params", "aud=1:keyint=60:bframes=0:log-level=error:hdr10=1:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc"],
				"hevc",
				"hevc",
			),
			VCodec::Hevc => ("libx265", &["-x265-params", "aud=1:keyint=60:bframes=0:log-level=error"], "hevc", "hevc"),
			VCodec::Av1 if has_encoder(bin, "libaom-av1") => {
				("libaom-av1", &["-cpu-used", "8", "-g", "60", "-lag-in-frames", "0"], "obu", "obu")
			}
			// Homebrew's ffmpeg has no libaom.
			VCodec::Av1 => ("libsvtav1", &["-preset", "10", "-g", "60", "-svtav1-params", "pred-struct=1"], "obu", "obu"),
		};
		let out = dir.join(format!("src.{ext}"));
		let o = out.to_string_lossy().into_owned();
		let n = frames.to_string();
		let src = format!("testsrc=size={size}:rate=30");
		let mut a: Vec<&str> = vec!["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", &src, "-frames:v", &n, "-c:v", enc];
		a.extend(params);
		a.extend(["-pix_fmt", if hdr { "yuv420p10le" } else { "yuv420p" }, "-f", fmt, &o]);
		let r = ffmpeg(bin, &a).unwrap();
		assert!(r.status.success(), "encode: {}", stderr_tail(&r));
		let es = std::fs::read(&out).unwrap();
		match codec {
			VCodec::H264 | VCodec::Hevc => {
				let aud = |n: &[u8]| if codec == VCodec::H264 { h264_type(n) == 9 } else { hevc_type(n) == 35 };
				let mut aus: Vec<Vec<u8>> = Vec::new();
				for n in split_annexb(&es) {
					if aud(n) || aus.is_empty() {
						aus.push(Vec::new());
					}
					let cur = aus.last_mut().unwrap();
					cur.extend_from_slice(&START);
					cur.extend_from_slice(n);
				}
				aus
			}
			VCodec::Av1 => {
				let mut aus: Vec<Vec<u8>> = Vec::new();
				for (t, o) in av1_obus(&es) {
					if t == OBU_TD {
						aus.push(Vec::new());
					}
					if let Some(cur) = aus.last_mut() {
						cur.extend_from_slice(o);
					}
				}
				aus
			}
		}
	}

	fn count_frames(bin: &str, file: &Path) -> usize {
		let f = file.to_string_lossy().into_owned();
		let o = ffmpeg(bin, &["-hide_banner", "-nostdin", "-i", &f, "-map", "0:v:0", "-c", "copy", "-f", "framemd5", "-"]).unwrap();
		assert!(o.status.success(), "probe: {}", stderr_tail(&o));
		String::from_utf8_lossy(&o.stdout).lines().filter(|l| !l.starts_with('#')).count()
	}

	fn duration_s(bin: &str, file: &Path) -> f64 {
		let f = file.to_string_lossy().into_owned();
		let o = ffmpeg(bin, &["-hide_banner", "-nostdin", "-i", &f]).unwrap();
		let s = String::from_utf8_lossy(&o.stderr);
		let d = s.split("Duration: ").nth(1).and_then(|r| r.split(',').next()).unwrap_or("0:0:0");
		let p: Vec<f64> = d.trim().split(':').map(|x| x.parse().unwrap_or(0.0)).collect();
		p[0] * 3600.0 + p[1] * 60.0 + p[2]
	}

	fn end_to_end(codec: VCodec, hdr: bool) {
		end_to_end_sized(codec, hdr, 320, 240);
	}

	/// ffmpeg encodes the source and checks the results (skipped without one); the clip is
	/// written natively, the screenshot decoded natively where this OS can.
	fn end_to_end_sized(codec: VCodec, hdr: bool, w: u32, h: u32) {
		let Some(bin) = test_ffmpeg() else {
			eprintln!("SKIPPED: no ffmpeg in src-tauri/resources or on PATH (run scripts/fetch-ffmpeg.mjs)");
			return;
		};
		if codec == VCodec::Av1 {
			let o = ffmpeg(&bin, &["-hide_banner", "-muxers"]).unwrap();
			if !String::from_utf8_lossy(&o.stdout).lines().any(|l| l.split_whitespace().nth(1) == Some("obu")) {
				eprintln!("SKIPPED: this ffmpeg writes no AV1 elementary stream (4.4 does not)");
				return;
			}
		}
		let dir = std::env::temp_dir().join(format!("pulsar-replay-test-{codec:?}-{hdr}-{w}x{h}-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir_all(&dir).unwrap();
		let frames = 90u32;
		let src = encode(&bin, codec, frames, &dir, hdr, &format!("{w}x{h}"));
		assert_eq!(src.len(), frames as usize, "source access units");

		// Packetize exactly like the host: the native RTP sender, over loopback UDP.
		let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
		rx.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
		let cap = match codec {
			VCodec::H264 => pulsar_capture::Codec::H264,
			VCodec::Hevc => pulsar_capture::Codec::H265,
			VCodec::Av1 => pulsar_capture::Codec::Av1,
		};
		let mut tx = pulsar_capture::rtp::RtpSender::new_with_codec(rx.local_addr().unwrap(), cap).unwrap();
		let mut asm = Assembler::new(codec);
		let mut ring = Ring::new(codec);
		let mut buf = vec![0u8; 2048];
		let mut out_aus = 0usize;
		for (i, au) in src.iter().enumerate() {
			let ts = 12345u32.wrapping_add(i as u32 * 3000); // 30 fps
			let n = tx.send_access_unit(au, ts).unwrap();
			for _ in 0..n {
				let len = rx.recv(&mut buf).expect("loopback packet");
				for a in asm.push(&buf[..len], i as u64 * 33) {
					out_aus += 1;
					ring.push(a, CLIP_SECS * HZ, CAP_REPLAY);
				}
			}
		}
		assert_eq!(out_aus, frames as usize, "every access unit reassembled");
		assert_eq!(ring.aus.len(), frames as usize);
		assert!(ring.aus[0].key);

		// Native MP4 writer; ffmpeg reads it back frame for frame.
		let clip = dir.join("clip.mp4");
		crate::mp4mux::write(&clip, codec, &ring.snapshot(0)).unwrap();
		assert_eq!(count_frames(&bin, &clip), frames as usize, "frames in the clip");
		let d = duration_s(&bin, &clip);
		assert!((d - frames as f64 / 30.0).abs() < 0.1, "clip duration {d}");
		let probe = String::from_utf8_lossy(&ffmpeg(&bin, &["-hide_banner", "-nostdin", "-i", &clip.to_string_lossy()]).unwrap().stderr).into_owned();
		assert!(probe.contains(&format!("{w}x{h}")), "size in the MP4: {probe}");
		let info = crate::mp4mux::stream_info(codec, &ring.snapshot(0)).unwrap();
		assert_eq!((info.width, info.height), (w, h));
		assert_eq!(info.bit_depth, if hdr { 10 } else { 8 });

		// The ffmpeg CLI fallback still works.
		let ff = dir.join(if codec == VCodec::Av1 { "clip_ff.mkv" } else { "clip_ff.mp4" });
		save_clip_ffmpeg(&bin, codec, &ring.snapshot(0), &ff).unwrap();
		assert_eq!(count_frames(&bin, &ff), frames as usize, "frames in the ffmpeg clip");

		let k = ring.newest_key().unwrap();
		// Native decode of the newest picture.
		match crate::video_still::last_picture(codec, &ring.snapshot(k)) {
			Ok(pic) => {
				assert_eq!((pic.width, pic.height), (w, h));
				assert_eq!(pic.tone_mapped, hdr);
				let png = dir.join("native.png");
				crate::video_still::save_png(&pic, &png).unwrap();
				// The last testsrc frame matches ffmpeg's own decode (mean abs difference).
				let ffpng = dir.join("ff_last.png");
				let o = ffmpeg(&bin, &["-hide_banner", "-loglevel", "error", "-y", "-i", &clip.to_string_lossy(), "-vf", "select='gte(n\\,89)',format=rgb24", "-update", "1", "-f", "image2", &ffpng.to_string_lossy()]).unwrap();
				assert!(o.status.success(), "{}", stderr_tail(&o));
				let theirs = image::open(&ffpng).unwrap().to_rgb8();
				let diff: f64 = theirs.as_raw().iter().zip(&pic.rgb).map(|(a, b)| (*a as f64 - *b as f64).abs()).sum::<f64>() / pic.rgb.len() as f64;
				eprintln!("{codec:?} hdr={hdr}: native vs ffmpeg mean abs diff {diff:.2}");
				if !hdr {
					// Not 0: ffmpeg converts an untagged stream as BT.601, Pulsar as BT.709.
					assert!(diff < 10.0, "native picture differs from ffmpeg's ({diff})");
				}
			}
			Err(e) => {
				eprintln!("{codec:?}: no native decode here: {e}");
				assert!(!(cfg!(any(windows, target_os = "macos")) && codec == VCodec::H264), "H.264 must decode natively: {e}");
			}
		}

		let shot = dir.join("shot.png");
		let mapped = save_shot_ffmpeg(&bin, codec, &ring.snapshot(k), &shot).unwrap();
		let png = std::fs::read(&shot).unwrap();
		assert!(png.starts_with(b"\x89PNG"), "PNG written");
		// IHDR: w x h, 8-bit RGB.
		assert_eq!(&png[16..24], &[w.to_be_bytes(), h.to_be_bytes()].concat()[..]);
		assert_eq!((png[24], png[25]), (8, 2));
		if hdr {
			assert_eq!(mapped, has_tonemap(&bin), "HDR10 tone-mapped when the build can");
			eprintln!("HDR10 screenshot tone-mapped: {mapped}");
		} else {
			assert!(!mapped);
		}
		let _ = std::fs::remove_dir_all(&dir);
	}

	/// An encoder's Annex B stream (with or without AUDs) as access units at 60 fps.
	fn access_units(codec: VCodec, es: &[u8]) -> Vec<Stored> {
		let mut units: Vec<(bool, Vec<u8>)> = Vec::new();
		let mut picture_seen = true;
		for n in split_annexb(es) {
			let (vcl, first) = match codec {
				VCodec::H264 => ((1..=5).contains(&h264_type(n)), n.get(1).is_some_and(|b| b & 0x80 != 0)),
				_ => (hevc_type(n) < 32, n.get(2).is_some_and(|b| b & 0x80 != 0)),
			};
			// SEI suffixes aside (no encoder here writes them), what follows a picture opens the next.
			if picture_seen && (!vcl || first) {
				units.push((false, Vec::new()));
				picture_seen = false;
			}
			let u = units.last_mut().unwrap();
			u.0 |= nal_is_key(codec, n);
			u.1.extend_from_slice(&START);
			u.1.extend_from_slice(n);
			picture_seen |= vcl;
		}
		if !picture_seen {
			units.pop(); // what the capture's end cut off
		}
		units.into_iter().enumerate().map(|(i, (key, d))| Stored { pts: i as u64 * 1500, key, data: d.into() }).collect()
	}

	/// Streams a real encoder made (Annex B, `*.h264` / `*.h265` in `PULSAR_TEST_STREAMS`): each
	/// gives a clip ffmpeg reads whole and a picture close to ffmpeg's own decode, without the CLI
	/// in the product code. Run by hand on a host with the encoders.
	#[test]
	#[ignore = "needs captured streams (PULSAR_TEST_STREAMS) and an ffmpeg to check with"]
	fn real_encoder_streams_make_a_clip_and_a_picture() {
		let dir = PathBuf::from(std::env::var("PULSAR_TEST_STREAMS").expect("PULSAR_TEST_STREAMS"));
		let bin = test_ffmpeg().expect("an ffmpeg");
		let mut n = 0;
		for f in std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()) {
			let codec = match f.extension().and_then(|e| e.to_str()) {
				Some("h264") => VCodec::H264,
				Some("h265") => VCodec::Hevc,
				_ => continue,
			};
			let mut aus = access_units(codec, &std::fs::read(&f).unwrap());
			// A capture may begin before its first keyframe.
			aus.drain(..aus.iter().position(|a| a.key).expect("a keyframe"));
			let clip = f.with_extension(format!("{}.mp4", f.extension().unwrap().to_string_lossy()));
			crate::mp4mux::write(&clip, codec, &aus).unwrap();
			let c = clip.to_string_lossy().into_owned();
			assert_eq!(count_frames(&bin, &clip), aus.len(), "{f:?}: frames in the clip");
			let o = ffmpeg(&bin, &["-hide_banner", "-loglevel", "error", "-nostdin", "-i", &c, "-f", "null", "-"]).unwrap();
			assert!(o.status.success() && o.stderr.is_empty(), "{f:?}: {}", stderr_tail(&o));
			let t = Instant::now();
			let key = aus.iter().rposition(|a| a.key).unwrap();
			let pic = crate::video_still::last_picture(codec, &aus[key..]).unwrap();
			let took = t.elapsed();
			let png = clip.with_extension("png");
			crate::video_still::save_png(&pic, &png).unwrap();
			let last = clip.with_extension("ff.png");
			let sel = format!("select='gte(n\\,{})',scale=in_color_matrix=bt709:in_range=tv,format=rgb24", aus.len() - 1);
			let o = ffmpeg(&bin, &["-loglevel", "error", "-y", "-i", &c, "-vf", &sel, "-update", "1", "-f", "image2", &last.to_string_lossy()]).unwrap();
			assert!(o.status.success(), "{}", stderr_tail(&o));
			let (ours, theirs) = (image::open(&png).unwrap().to_rgb8(), image::open(&last).unwrap().to_rgb8());
			assert_eq!(ours.dimensions(), theirs.dimensions(), "{f:?}");
			let diff = ours.as_raw().iter().zip(theirs.as_raw()).map(|(a, b)| a.abs_diff(*b) as f64).sum::<f64>() / ours.as_raw().len() as f64;
			eprintln!("{:?}: {} frames, picture {:?}, mean abs diff to ffmpeg {diff:.2}, decoded in {took:?}", f.file_name().unwrap(), aus.len(), ours.dimensions());
			assert!(diff < 3.0, "{f:?}: the picture differs from ffmpeg's ({diff})");
			n += 1;
		}
		assert!(n > 0, "no streams in {dir:?}");
	}

	#[test]
	fn end_to_end_h264() {
		end_to_end(VCodec::H264, false);
	}

	#[test]
	fn end_to_end_hevc() {
		end_to_end(VCodec::Hevc, false);
	}

	#[test]
	fn end_to_end_hevc_hdr10() {
		end_to_end(VCodec::Hevc, true);
	}

	#[test]
	fn end_to_end_h264_1080_cropped() {
		end_to_end_sized(VCodec::H264, false, 1920, 1080);
	}

	#[test]
	fn end_to_end_av1() {
		end_to_end(VCodec::Av1, false);
	}
}
