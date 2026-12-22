//! When a decoder that swallows access units without a picture is replaced, and by what. Pure
//! (the caller passes the clock), so the ladder is tested without a decoder.
//!
//! The graphics card gets a second, fresh decoder before the CPU is tried, and only after the
//! CPU failed too is the codec given up (`Step::Dead`): the app then restarts the stream in
//! another codec.
//!
//! Windows walks the whole ladder. macOS starts at `Path::GpuSync`: VideoToolbox picks GPU or CPU
//! by itself, so one fresh session is all there is to try. Linux has more than one decoder per
//! codec and its own walk (`video_gst.rs`, `video.rs`).

/// How the decoder is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
	/// On the GPU; an async-only MFT is accepted as the last resort.
	Gpu,
	/// On the GPU, synchronous MFTs only (an async one driven synchronously never emits).
	GpuSync,
	/// Without a D3D manager: the MFT decodes on the CPU.
	Cpu,
}

impl Path {
	/// The next one to try after this one failed.
	pub fn next(self) -> Option<Path> {
		match self {
			Path::Gpu => Some(Path::GpuSync),
			Path::GpuSync => Some(Path::Cpu),
			Path::Cpu => None,
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
	Keep,
	Reopen(Path),
	Dead,
}

/// Access units in, no picture out: this many mean the decoder does not work. A stream without
/// B-frames gives a picture within a few; more than 45 kept a slow host's session (10 fps) on
/// the Connecting screen for over 10 s.
const DEAD_AUS: u32 = 45;
/// …over at least this long (ms) since the keyframe: a released backlog brings 45 at once.
const DEAD_MS: u64 = 1_000;
/// Pictures after which a decoder counts as proven: its next failure starts the ladder again
/// instead of going straight on to the CPU.
const PROVEN: u32 = 600;

pub struct Health {
	path: Path,
	/// Access units and pictures of this decoder.
	aus: u32,
	pics: u32,
	/// The keyframe fed since the last picture (its time), and the access units from it on.
	/// Without one a decoder has nothing to restart from and is not to blame.
	key: Option<(u64, u32)>,
}

impl Health {
	/// A decoder was opened on `path`.
	pub fn opened(path: Path) -> Health {
		Health { path, aus: 0, pics: 0, key: None }
	}

	/// It has shown enough pictures to be trusted (see [`PROVEN`]).
	#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
	pub fn proven(&self) -> bool {
		self.pics >= PROVEN
	}

	/// One access unit went in at `now` (ms); `out` pictures came out.
	pub fn on_decode(&mut self, now: u64, key: bool, out: usize) -> Step {
		self.aus = self.aus.saturating_add(1);
		if out > 0 {
			self.pics = self.pics.saturating_add(out as u32);
			self.key = None;
			return Step::Keep;
		}
		match self.key.as_mut() {
			Some((_, n)) => *n += 1,
			None if key => self.key = Some((now, 1)),
			None => {}
		}
		// The first decoder of a stream that never showed anything: no keyframe asked for (an
		// async MFT may have swallowed it with the stream's start).
		let cold = self.path == Path::Gpu && self.pics == 0 && self.aus >= DEAD_AUS;
		let dead = self.key.is_some_and(|(at, n)| n >= DEAD_AUS && now.saturating_sub(at) >= DEAD_MS);
		if !cold && !dead {
			return Step::Keep;
		}
		let next = if self.proven() && self.path != Path::Cpu { Some(Path::GpuSync) } else { self.path.next() };
		next.map_or(Step::Dead, Step::Reopen)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Feed `n` access units 20 ms apart, the first a keyframe, with no picture.
	fn starve(h: &mut Health, t: &mut u64, n: u32) -> Step {
		let mut last = Step::Keep;
		for i in 0..n {
			*t += 20;
			last = h.on_decode(*t, i == 0, 0);
			if last != Step::Keep {
				break;
			}
		}
		last
	}

	#[test]
	fn the_gpu_is_tried_twice_then_the_cpu_then_the_codec_is_given_up() {
		let mut t = 0;
		assert_eq!(starve(&mut Health::opened(Path::Gpu), &mut t, 60), Step::Reopen(Path::GpuSync));
		assert_eq!(starve(&mut Health::opened(Path::GpuSync), &mut t, 60), Step::Reopen(Path::Cpu));
		assert_eq!(starve(&mut Health::opened(Path::Cpu), &mut t, 60), Step::Dead);
	}

	#[test]
	fn a_decoder_without_a_keyframe_or_in_a_burst_is_not_blamed() {
		// Mid-stream loss: nothing decodes until the keyframe that was asked for comes.
		let mut h = Health::opened(Path::GpuSync);
		for t in 0..500 {
			assert_eq!(h.on_decode(t * 16, false, 0), Step::Keep);
		}
		// A backlog of 60 released at once.
		let mut h = Health::opened(Path::GpuSync);
		for i in 0..60 {
			assert_eq!(h.on_decode(5, i == 0, 0), Step::Keep);
		}
		// A picture clears the count.
		assert_eq!(h.on_decode(2_000, false, 1), Step::Keep);
		assert_eq!(h.on_decode(2_016, false, 0), Step::Keep);
	}

	#[test]
	fn a_proven_decoder_that_dies_is_reopened_on_the_gpu() {
		let mut h = Health::opened(Path::GpuSync);
		for t in 0..700 {
			h.on_decode(t * 16, t == 0, 1);
		}
		let mut t = 20_000;
		assert_eq!(starve(&mut h, &mut t, 60), Step::Reopen(Path::GpuSync));
		// A short-lived one goes on to the CPU.
		let mut h = Health::opened(Path::GpuSync);
		h.on_decode(0, true, 1);
		assert_eq!(starve(&mut h, &mut t, 60), Step::Reopen(Path::Cpu));
	}
}
