//! `host::libav` without the `libav` cargo feature (the default build): the in-process libav
//! X11 engine (`libav.rs`) is not compiled, so the app links no FFmpeg library (issue #24 — a
//! .deb linked against one libavcodec soname did not install on distros with another).
//!
//! X11 hosts then encode through the in-process GStreamer pipeline (`x11_gst.rs`: live bitrate,
//! keyframe on request, short-GOP recovery — see `handlers.rs`, "x11 gst"), with the ffmpeg CLI
//! only as the fallback when one is installed. This stand-in keeps the session plumbing
//! (`libav_slot`, the fast path, the keyframe / RFI hooks) compiling unchanged: no engine is
//! ever built, so the slot stays empty and every branch on it is dead.

#![cfg(target_os = "linux")]

use pulsar_core::pipeline::StreamPlan;
use pulsar_core::service::LossRecovery;

/// Never constructed (uninhabited).
pub enum LibavHost {}

/// The engine parameters: [`Params::from_plan`] never yields one, so no start is tried.
pub struct Params {
	pub rfi: bool,
}

impl Params {
	pub fn from_plan(_plan: &StreamPlan) -> Option<Self> {
		None
	}
}

impl LibavHost {
	pub fn start(_params: Params) -> Result<Self, String> {
		Err("built without the in-process libav engine (cargo feature `libav`)".into())
	}

	pub fn is_alive(&self) -> bool {
		match *self {}
	}

	pub fn set_bitrate(&self, _kbps: u32) {
		match *self {}
	}

	pub fn request_keyframe(&self) {
		match *self {}
	}

	pub fn request_rfi(&self, _first: u16, _last: u16) {
		match *self {}
	}

	pub fn set_recovery(&self, _r: LossRecovery) {
		match *self {}
	}

	pub fn stop(self) {
		match self {}
	}
}
