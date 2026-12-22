//! Host-side PCM audio I/O for the mic side channel: a real-time player (host plays
//! the client's mic) and a recorder (client captures its mic). Linux audio tools
//! (`paplay`/`pw-cat`/`aplay`, `parecord`/`pw-record`/`arecord`); macOS records with
//! the user's own ffmpeg (AVFoundation), if any; Windows has no recorder process.
//! Both are the fallback for SDL3 (`mic_capture.rs`, `pcm_out.rs`). Extracted from
//! `lib.rs` (see PENDING-WORK #9).

use std::process::{Child, Stdio};

/// Raw-PCM audio format used for the mic side channel (s16le, 48kHz, mono).
const AUDIO_ARGS: &[&str] = &["--rate=48000", "--channels=1", "--format=s16le", "--raw"];

/// Spawn a real-time PCM player on the host (`paplay`/`pw-cat`/`aplay`), returning
/// the child + its stdin to pipe frames into. `None` if no player is available.
pub fn spawn_audio_player() -> Option<(Child, std::process::ChildStdin)> {
	let candidates: [(&str, Vec<String>); 3] = [
		("paplay", AUDIO_ARGS.iter().map(|s| s.to_string()).collect()),
		(
			"pw-cat",
			[
				"--playback",
				"--rate",
				"48000",
				"--channels",
				"1",
				"--format",
				"s16",
				"-",
			]
			.iter()
			.map(|s| s.to_string())
			.collect(),
		),
		(
			"aplay",
			["-q", "-f", "S16_LE", "-r", "48000", "-c", "1"]
				.iter()
				.map(|s| s.to_string())
				.collect(),
		),
	];
	for (prog, args) in candidates {
		if let Ok(mut child) = std::process::Command::new(prog)
			.args(&args)
			.stdin(Stdio::piped())
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.spawn()
		{
			if let Some(stdin) = child.stdin.take() {
				return Some((child, stdin));
			}
			let _ = child.kill();
		}
	}
	None
}

/// Spawn a mic recorder producing raw s16le 48 kHz mono PCM on stdout.
///
/// - Linux: tries `parecord` / `pw-record` / `arecord` in order.
/// - macOS: the ffmpeg CLI at `ffmpeg_path` with AVFoundation (`-f avfoundation -i ":0"`);
///   nothing is bundled, so an empty path means the user has none.
/// - Windows: nothing (ffmpeg has no WASAPI input).
///
/// Returns `None` if no suitable recorder could be spawned.
#[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
pub fn spawn_mic_recorder(ffmpeg_path: &str) -> Option<Child> {
	#[cfg(target_os = "macos")]
	{
		// AVFoundation: `:0` = first (default) audio capture device, no video.
		// Out: raw s16le 48 kHz mono on stdout, no info spam.
		let args = [
			"-hide_banner", "-loglevel", "error", "-f", "avfoundation", "-i", ":0", "-vn", "-f", "s16le", "-ar",
			"48000", "-ac", "1", "pipe:1",
		];
		if let Ok(child) = std::process::Command::new(ffmpeg_path)
			.args(args)
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(Stdio::null())
			.spawn()
		{
			return Some(child);
		}
	}

	// Linux: native PulseAudio / PipeWire / ALSA tools.
	let linux_candidates: [(&str, Vec<String>); 3] = [
		(
			"parecord",
			AUDIO_ARGS.iter().map(|s| s.to_string()).collect(),
		),
		(
			"pw-record",
			["--rate", "48000", "--channels", "1", "--format", "s16", "-"]
				.iter()
				.map(|s| s.to_string())
				.collect(),
		),
		(
			"arecord",
			["-q", "-f", "S16_LE", "-r", "48000", "-c", "1"]
				.iter()
				.map(|s| s.to_string())
				.collect(),
		),
	];
	for (prog, args) in linux_candidates {
		if let Ok(child) = std::process::Command::new(prog)
			.args(&args)
			.stdout(Stdio::piped())
			.stderr(Stdio::null())
			.spawn()
		{
			return Some(child);
		}
	}
	None
}
