//! What an encoder can carry, and what to do when it stops working. Pure decisions, no GPU.

/// The picture sizes an NVENC encoder takes for one codec (`nvEncGetEncodeCaps`): Sunshine
/// refuses a stream past the first two (`nvenc_base.cpp`), Pulsar scales it down instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SizeLimits {
	/// `NV_ENC_CAPS_WIDTH_MAX` / `HEIGHT_MAX`; 0 = the driver did not say.
	pub(crate) width: u32,
	pub(crate) height: u32,
	/// `NV_ENC_CAPS_MB_NUM_MAX`: 16×16 blocks per frame; 0 = the driver did not say.
	pub(crate) blocks: u32,
}

/// 16×16 blocks of a `w × h` picture.
fn blocks(w: u32, h: u32) -> u64 {
	w.div_ceil(16) as u64 * h.div_ceil(16) as u64
}

impl SizeLimits {
	fn takes(&self, w: u32, h: u32) -> bool {
		(self.width == 0 || w <= self.width)
			&& (self.height == 0 || h <= self.height)
			&& (self.blocks == 0 || blocks(w, h) <= self.blocks as u64)
	}

	/// `w × h`, or the largest even size of the same shape these limits take.
	pub(crate) fn fit(&self, w: u32, h: u32) -> (u32, u32) {
		if self.takes(w, h) {
			return (w, h);
		}
		let (mut bw, mut bh) = crate::fit_aspect(w, h, self.width, self.height);
		if !self.takes(bw, bh) {
			let s = (self.blocks as f64 / blocks(bw, bh) as f64).sqrt();
			(bw, bh) = ((bw as f64 * s) as u32, (bh as f64 * s) as u32);
			// Partial blocks count as whole ones: step down until it fits.
			while bw > 32 && bh > 32 && !self.takes(bw, bh) {
				(bw, bh) = crate::fit_aspect(w, h, bw - 16, bh);
			}
		}
		(bw.max(2) & !1, bh.max(2) & !1)
	}
}

/// The smaller sizes to try when a Media Foundation encoder refuses `w × h`, largest first. Media
/// Foundation has no query for an encoder's largest picture, only the answer to its media types.
/// 4096×2304 is what most H.264 hardware ends at, 3840×2160 and 1920×1080 are what it is built
/// for. Portrait pictures take the turned box.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn smaller_sizes(w: u32, h: u32) -> Vec<(u32, u32)> {
	let mut out: Vec<(u32, u32)> = Vec::new();
	for (long, short) in [(4096, 2304), (3840, 2160), (1920, 1080)] {
		let (bw, bh) = if h > w { (short, long) } else { (long, short) };
		let s = crate::fit_aspect(w, h, bw, bh);
		if s != (w & !1, h & !1) && out.last() != Some(&s) {
			out.push(s);
		}
	}
	out
}

/// What the capture thread does about an encoder whose `submit` keeps failing.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FailStep {
	/// Not long enough to call it dead.
	Wait,
	/// Build capture and encoder once more on the same monitor (a driver restart heals so).
	Rebuild,
	/// The rebuilt encoder failed too: the host takes the next encoder.
	Dead,
}

/// Watches the encoder's results over the capture thread's life.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Default)]
pub(crate) struct FailWatch {
	failing_since: Option<std::time::Instant>,
	rebuilt_at: Option<std::time::Instant>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl FailWatch {
	/// Failing without one success for this long = dead.
	const DEAD_AFTER: std::time::Duration = std::time::Duration::from_secs(1);
	/// A second death within this time of a rebuild is not healed by another one.
	const REBUILD_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

	pub(crate) fn ok(&mut self) {
		self.failing_since = None;
	}

	pub(crate) fn failed(&mut self, now: std::time::Instant) -> FailStep {
		let since = *self.failing_since.get_or_insert(now);
		if now.duration_since(since) < Self::DEAD_AFTER {
			return FailStep::Wait;
		}
		if self.rebuilt_at.is_some_and(|t| now.duration_since(t) < Self::REBUILD_EVERY) {
			return FailStep::Dead;
		}
		self.rebuilt_at = Some(now);
		self.failing_since = None;
		FailStep::Rebuild
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::time::{Duration, Instant};

	#[test]
	fn a_picture_past_the_encoder_is_scaled_in_its_own_shape() {
		let h264 = SizeLimits { width: 4096, height: 4096, blocks: 65536 };
		assert_eq!(h264.fit(3840, 2160), (3840, 2160));
		assert_eq!(h264.fit(5120, 1440), (4096, 1152));
		assert_eq!(h264.fit(7680, 4320), (4096, 2304));
		assert_eq!(h264.fit(2160, 5120), (1728, 4096));
		// The driver said nothing: unchanged.
		assert_eq!(SizeLimits::default().fit(7680, 4320), (7680, 4320));
	}

	#[test]
	fn the_block_count_is_a_limit_of_its_own() {
		let l = SizeLimits { width: 4096, height: 4096, blocks: 8160 };
		assert_eq!(l.fit(1920, 1080), (1920, 1080));
		let (w, h) = l.fit(3840, 2160);
		assert!(l.takes(w, h) && w % 2 == 0 && h % 2 == 0, "{w}x{h}");
		assert!(w > 1800 && (w as f64 / h as f64 - 16.0 / 9.0).abs() < 0.02, "{w}x{h}");
	}

	#[test]
	fn a_refused_size_steps_down() {
		assert_eq!(smaller_sizes(5120, 1440), vec![(4096, 1152), (3840, 1080), (1920, 540)]);
		assert_eq!(smaller_sizes(3840, 2160), vec![(1920, 1080)]);
		assert_eq!(smaller_sizes(1440, 2560), vec![(1080, 1920)]);
		// A stream of 1080p or less is refused for another reason.
		assert!(smaller_sizes(1920, 1080).is_empty() && smaller_sizes(1280, 720).is_empty());
	}

	#[test]
	fn a_dead_encoder_is_rebuilt_once_then_given_up() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let mut w = FailWatch::default();
		assert_eq!(w.failed(t), FailStep::Wait);
		assert_eq!(w.failed(t + ms(900)), FailStep::Wait);
		// One good frame starts the count again.
		w.ok();
		assert_eq!(w.failed(t + ms(1100)), FailStep::Wait);
		assert_eq!(w.failed(t + ms(2100)), FailStep::Rebuild);
		assert_eq!(w.failed(t + ms(2200)), FailStep::Wait);
		assert_eq!(w.failed(t + ms(3300)), FailStep::Dead);
		// Much later it is a new incident.
		w.ok();
		assert_eq!(w.failed(t + ms(60_000)), FailStep::Wait);
		assert_eq!(w.failed(t + ms(61_000)), FailStep::Rebuild);
	}
}
