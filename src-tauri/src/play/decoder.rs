//! This computer cannot decode a running stream: move the session to a codec it can, without the
//! user doing anything. The renderer says so on stdout (`vidsink-nodec <codec>` = nothing decodes
//! it, `vidsink-decsw <codec>` = only the CPU does); the switch itself is the one the session menu
//! uses (`set_play_codec`). The same when the HOST's encoder for the codec is gone and its error
//! names the way out ([`host_gave_up`]). Also the one-time hint that a Microsoft Store extension is all that
//! keeps a codec from being decoded in hardware.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};

use crate::caps::DecoderCap;
use crate::state::AppState;

/// `DecoderCap::tier` of a codec only a second GPU decodes (`pulsar-render --probe`).
const TIER_OTHER_GPU: &str = "hwaccel-other-gpu";
/// `DecoderCap::name` of a codec whose Store extension is missing although a GPU decodes it.
const STORE_MISSING: &str = "store-extension-missing";

/// How long a codec that failed here stays out of new sessions. Not for good: a driver reset
/// also fails every decoder, and the app may run for weeks.
const FAILED_FOR: Duration = Duration::from_secs(600);

static FAILED: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

/// `codecs` without the ones whose decoder failed here lately. If that leaves none, all of them.
pub(crate) fn without_failed(codecs: &[String]) -> Vec<String> {
	let mut failed = FAILED.lock().unwrap();
	failed.retain(|(_, at)| at.elapsed() < FAILED_FOR);
	drop_failed(codecs, |c| failed.iter().any(|(f, _)| f == c))
}

fn drop_failed(codecs: &[String], failed: impl Fn(&str) -> bool) -> Vec<String> {
	let left: Vec<String> = codecs.iter().filter(|c| !failed(c)).cloned().collect();
	if left.is_empty() {
		codecs.to_vec()
	} else {
		left
	}
}

/// The codecs a decoder probe reports as decoded in hardware. One that only a second GPU decodes
/// counts when the display's GPU decodes none: it costs a copy between the GPUs and keeps the
/// second one awake, so it must not win the automatic pick over HEVC on the first.
pub(crate) fn hw_codecs(decoders: &[DecoderCap]) -> Vec<String> {
	let hw = |other: bool| -> Vec<String> {
		decoders
			.iter()
			.filter(|d| d.ok && d.hw && (d.tier == TIER_OTHER_GPU) == other)
			.map(|d| d.codec.clone())
			.collect()
	};
	let own = hw(false);
	if own.is_empty() {
		hw(true)
	} else {
		own
	}
}

/// The codec to go on in, out of the session's `codecs` without the failed one: hardware-decoded
/// first, then the one most likely to work. Without a probe result only H.264 is a safe guess.
fn fallback_codec(failed: &str, codecs: &[String], decoders: &[DecoderCap]) -> Option<String> {
	let hw = hw_codecs(decoders);
	let usable = |c: &str| match decoders.iter().find(|d| d.codec == c) {
		Some(d) => d.ok,
		None => decoders.is_empty() && c == "h264",
	};
	let mut left: Vec<&str> = ["h264", "h265", "av1"]
		.into_iter()
		.filter(|&c| c != failed && codecs.iter().any(|x| x == c) && usable(c))
		.collect();
	left.sort_by_key(|&c| !hw.iter().any(|h| h == c));
	left.first().map(|c| c.to_string())
}

/// `vidsink-nodec`: nothing on this computer decodes play `id`'s stream.
pub(crate) fn failed(app: &AppHandle, id: u64, codec: &str) {
	tracing::warn!(id, codec, "the renderer has no working decoder for this stream");
	spawn(app, id, codec, false);
}

/// `vidsink-decsw`: play `id`'s stream is decoded, but on the CPU.
pub(crate) fn on_cpu(app: &AppHandle, id: u64, codec: &str) {
	tracing::info!(id, codec, "the renderer decodes this stream on the CPU");
	spawn(app, id, codec, true);
}

fn spawn(app: &AppHandle, id: u64, codec: &str, works: bool) {
	let (app, codec) = (app.clone(), codec.to_string());
	tauri::async_runtime::spawn(async move { fall_back(&app, id, &codec, works).await });
}

/// The host says that it cannot encode the running codec `cur` and that another one works.
pub(super) fn host_gave_up(label: &str, cur: &str) -> bool {
	label.starts_with('!')
		&& ((cur != "h264" && label.contains(crate::host::CHOOSE_H264))
			|| (cur == "av1" && label.contains(crate::host::AV1_FAILED)))
}

/// The codec the host really streams although the session asked it for `cur`, when its stats line
/// says so. A late line about another codec than `cur` counts for nothing.
pub(crate) fn host_moved(label: &str, cur: &str) -> Option<&'static str> {
	use pulsar_core::pipeline::VCodec;
	let asked = VCodec::from_wire(cur)?;
	let first = label.split(" · ").next()?;
	[VCodec::H265, VCodec::H264, VCodec::Av1]
		.into_iter()
		.find(|&c| c != asked && first == crate::host::other_codec_part(c, asked))
		.map(|c| c.wire_id())
}

/// Follow the host to `to`: the decoder here is still set up for `codec`. Once per codec and
/// session, like [`host_failed`].
pub(super) fn follow_host(app: &AppHandle, id: u64, codec: &str, to: &'static str) {
	let (app, codec) = (app.clone(), codec.to_string());
	tauri::async_runtime::spawn(async move {
		let Some((codecs, _)) = known(&app, id).await else { return };
		if codecs.iter().any(|c| c == to) && take_codec(&app, id, &codec) {
			switch(&app, id, &codec, to.to_string(), true).await;
		}
	});
}

/// Take `codec` out of play `id`'s choice; false when it is gone already.
fn take_codec(app: &AppHandle, id: u64, codec: &str) -> bool {
	let state = app.state::<AppState>();
	let mut plays = state.plays.lock().unwrap();
	let Some(p) = plays.get_mut(&id) else { return false };
	let had = p.codecs.len();
	p.codecs.retain(|c| c != codec);
	p.codecs.len() < had
}

/// Move play `id` off `codec`, which its host cannot encode (`label` = the host's error, shown when
/// there is nothing to move to). Once per codec and session; other hosts still get asked for it.
pub(super) fn host_failed(app: &AppHandle, id: u64, codec: &str, label: String) {
	tracing::warn!(id, codec, %label, "the host has no working encoder for this stream");
	let (app, codec) = (app.clone(), codec.to_string());
	tauri::async_runtime::spawn(async move {
		if !host_fall_back(&app, id, &codec, &label).await {
			let _ = app.emit("host-stats", crate::events::PlayStats { id, label });
		}
	});
}

async fn host_fall_back(app: &AppHandle, id: u64, codec: &str, label: &str) -> bool {
	let Some((codecs, decoders)) = known(app, id).await else { return false };
	let Some(next) = host_fallback_codec(label, codec, &codecs, &hw_codecs(&decoders)) else { return false };
	take_codec(app, id, codec) && switch(app, id, codec, next, true).await
}

/// The codec to ask the host for instead of `failed`: H.264 where it says so, else the automatic
/// pick among the rest.
fn host_fallback_codec(label: &str, failed: &str, codecs: &[String], hw: &[String]) -> Option<String> {
	let left: Vec<String> = codecs.iter().filter(|c| *c != failed).cloned().collect();
	if label.contains(crate::host::CHOOSE_H264) {
		return left.into_iter().find(|c| c == "h264");
	}
	(!left.is_empty()).then(|| crate::play::resolve_codec("auto", &left, hw))
}

/// Restart play `id`'s stream in `to` and tell the UI (`host` = the host could not encode `from`,
/// else this computer could not decode it).
async fn switch(app: &AppHandle, id: u64, from: &str, to: String, host: bool) -> bool {
	tracing::warn!(id, from, %to, host, "restarting the stream in another codec");
	if let Err(e) = crate::session_cmds::set_play_codec(app.clone(), app.state(), id, to.clone()).await {
		tracing::warn!(id, error = %e, "codec fallback failed");
		return false;
	}
	let _ = app.emit("play-codec-fallback", serde_json::json!({ "id": id, "from": from, "to": to, "host": host }));
	true
}

/// Play `id`'s negotiated codecs and this computer's decoder probe. Waits a moment for the play:
/// a failure at once can beat the end of `start_remote_play`.
async fn known(app: &AppHandle, id: u64) -> Option<(Vec<String>, Vec<DecoderCap>)> {
	let state = app.state::<AppState>();
	let mut codecs = None;
	for _ in 0..50 {
		codecs = state.plays.lock().unwrap().get(&id).map(|p| p.codecs.clone());
		if codecs.is_some() {
			break;
		}
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	let decoders = state.local_caps.lock().unwrap().as_ref().map(|c| c.decoders.clone()).unwrap_or_default();
	Some((codecs?, decoders))
}

async fn fall_back(app: &AppHandle, id: u64, codec: &str, works: bool) {
	let Some((codecs, decoders)) = known(app, id).await else { return };
	let state = app.state::<AppState>();
	let next = fallback_codec(codec, &codecs, &decoders);
	if works && !leave_cpu(codec, next.as_deref(), &decoders) {
		return; // the picture is there, and nothing better is known
	}
	{
		// One switch per failed codec: a second report about it (CPU, then dead) finds it gone.
		let mut plays = state.plays.lock().unwrap();
		let Some(p) = plays.get_mut(&id) else { return };
		if next.is_some() {
			if !p.codecs.iter().any(|c| c == codec) {
				return;
			}
			p.codecs.retain(|c| c != codec);
			drop(plays);
			FAILED.lock().unwrap().push((codec.to_string(), Instant::now()));
		}
	}
	let Some(next) = next else {
		tracing::error!(id, codec, "no other codec to go on in");
		let _ = app.emit("host-stats", crate::events::PlayStats { id, label: format!("!@{}", no_decoder_key(codec)) });
		return;
	};
	switch(app, id, codec, next, false).await;
}

/// Leave a stream that decodes on the CPU for `next`? Only when the probe had promised hardware
/// for it (else the CPU was the known deal, or the user's own pick) and `next` has hardware.
fn leave_cpu(codec: &str, next: Option<&str>, decoders: &[DecoderCap]) -> bool {
	decoders.iter().any(|d| d.codec == codec && d.ok && d.hw)
		&& next.is_some_and(|n| hw_codecs(decoders).iter().any(|h| h == n))
}

/// The UI's text for "nothing here decodes this stream" (`!@<key>` on `host-stats`).
fn no_decoder_key(codec: &str) -> &'static str {
	match codec {
		"h265" => "session.noDecoderH265",
		"av1" => "session.noDecoderAv1",
		_ => "session.noDecoderH264",
	}
}

/// The codecs worth a Store extension for this host, best first: one a GPU here decodes, the host
/// encodes, and only the extension is missing. A better codec that already decodes in hardware
/// ends the list (HEVC adds nothing to AV1).
fn store_hints(decoders: &[DecoderCap], host: &[String], allowed: &[String]) -> Vec<String> {
	let mut out = Vec::new();
	for codec in ["av1", "h265"] {
		match decoders.iter().find(|d| d.codec == codec) {
			Some(d) if !d.ok && d.name == STORE_MISSING && host.iter().any(|h| h == codec) => {
				out.push(codec.to_string());
			}
			Some(d) if d.ok && d.hw && d.tier != TIER_OTHER_GPU && allowed.iter().any(|a| a == codec) => break,
			_ => {}
		}
	}
	out
}

/// Tell the user, once per codec, which Store extension this PC lacks. The texts and the "once"
/// live in the UI (`sessions.svelte.ts`: it has every language); it sends the text back for a
/// native question, which a session window drawing over the webview cannot cover.
pub(crate) fn hint_store(app: &AppHandle, decoders: &[DecoderCap], host: &[String], allowed: &[String]) {
	let codecs = store_hints(decoders, host, allowed);
	if codecs.is_empty() {
		return;
	}
	#[cfg(windows)]
	store::listen(app);
	let _ = app.emit("store-codec-missing", codecs);
}

#[cfg(windows)]
mod store {
	use tauri::{AppHandle, Listener};
	use windows_sys::Win32::UI::Shell::ShellExecuteW;
	use windows_sys::Win32::UI::WindowsAndMessaging::{
		MessageBoxW, IDYES, MB_ICONINFORMATION, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, SW_SHOWNORMAL,
	};

	#[derive(serde::Deserialize)]
	struct Ask {
		codec: String,
		title: String,
		text: String,
	}

	/// The Store page of a codec's extension. The id is chosen here, never by the webview.
	pub(super) fn page(codec: &str) -> Option<&'static str> {
		match codec {
			"h265" => Some("ms-windows-store://pdp/?ProductId=9NMZLZ57R3T7"), // HEVC Video Extensions
			"av1" => Some("ms-windows-store://pdp/?ProductId=9MVZQVXJBQ9V"),  // AV1 Video Extension
			_ => None,
		}
	}

	pub(super) fn listen(app: &AppHandle) {
		static ONCE: std::sync::Once = std::sync::Once::new();
		ONCE.call_once(|| {
			// Several windows may answer one event: the first question of this run wins.
			let asked = std::sync::atomic::AtomicBool::new(false);
			app.listen_any("store-codec-ask", move |e| {
				let Ok(a) = serde_json::from_str::<Ask>(e.payload()) else { return };
				let Some(url) = page(&a.codec) else { return };
				if !asked.swap(true, std::sync::atomic::Ordering::SeqCst) {
					std::thread::spawn(move || ask(&a, url));
				}
			});
		});
	}

	fn ask(a: &Ask, url: &str) {
		let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
		let (title, text, url) = (wide(&a.title), wide(&a.text), wide(url));
		let style = MB_YESNO | MB_ICONINFORMATION | MB_TOPMOST | MB_SETFOREGROUND;
		// SAFETY: NUL-terminated strings that outlive both calls.
		unsafe {
			if MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), style) == IDYES {
				ShellExecuteW(
					std::ptr::null_mut(),
					std::ptr::null(),
					url.as_ptr(),
					std::ptr::null(),
					std::ptr::null(),
					SW_SHOWNORMAL,
				);
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn dec(codec: &str, ok: bool, hw: bool, tier: &str, name: &str) -> DecoderCap {
		DecoderCap {
			codec: codec.into(),
			ok,
			name: name.into(),
			hw,
			tier: tier.into(),
			incompatible_with: Vec::new(),
			ten_bit: false,
			yuv444: false,
			yuv444_max_px_s: 0,
		}
	}
	fn hw(codec: &str) -> DecoderCap {
		dec(codec, true, true, "hwaccel", "mediafoundation")
	}
	fn sw(codec: &str) -> DecoderCap {
		dec(codec, true, false, "software", "mediafoundation")
	}
	fn other(codec: &str) -> DecoderCap {
		dec(codec, true, true, TIER_OTHER_GPU, "mediafoundation")
	}
	fn missing(codec: &str) -> DecoderCap {
		dec(codec, false, false, "software", STORE_MISSING)
	}
	fn set(v: &[&str]) -> Vec<String> {
		v.iter().map(|s| s.to_string()).collect()
	}

	#[test]
	fn falls_back_to_hardware_first_then_h264() {
		let all = set(&["h264", "h265", "av1"]);
		let probe = [hw("h264"), hw("h265"), hw("av1")];
		assert_eq!(fallback_codec("h265", &all, &probe).as_deref(), Some("h264"));
		assert_eq!(fallback_codec("h264", &all, &probe).as_deref(), Some("h265"));
		assert_eq!(fallback_codec("av1", &all, &[sw("h264"), hw("h265"), hw("av1")]).as_deref(), Some("h265"));
		assert_eq!(fallback_codec("h265", &all, &[sw("h264"), hw("h265"), sw("av1")]).as_deref(), Some("h264"));
		// Never a codec the probe refused or the host does not send.
		assert_eq!(fallback_codec("h264", &all, &[hw("h264"), missing("h265")]), None);
		assert_eq!(fallback_codec("h265", &set(&["h265"]), &probe), None);
		// No probe result: only H.264.
		assert_eq!(fallback_codec("h265", &all, &[]).as_deref(), Some("h264"));
		assert_eq!(fallback_codec("h264", &all, &[]), None);
	}

	#[test]
	fn a_second_gpu_counts_only_when_the_first_decodes_nothing() {
		assert_eq!(hw_codecs(&[hw("h264"), hw("h265"), other("av1")]), set(&["h264", "h265"]));
		assert_eq!(hw_codecs(&[sw("h264"), other("av1")]), set(&["av1"]));
	}

	#[test]
	fn cpu_decoding_is_left_only_for_hardware_the_probe_promised() {
		let probe = [hw("h264"), hw("h265"), sw("av1")];
		assert!(leave_cpu("h265", Some("h264"), &probe));
		assert!(!leave_cpu("av1", Some("h264"), &probe), "the probe already said software");
		assert!(!leave_cpu("h265", Some("av1"), &probe));
		assert!(!leave_cpu("h265", None, &probe));
	}

	#[test]
	fn a_host_without_the_encoder_moves_the_session_on() {
		let all = set(&["h264", "h265", "av1"]);
		let hw = set(&["h264", "h265"]);
		let no_enc = format!("!Video encoder failed to start (NVIDIA NVENC). {} in the session menu.", crate::host::CHOOSE_H264);
		let no_av1 = format!("!{}", crate::i18n::wire("host.av1Failed"));
		assert!(host_gave_up(&no_enc, "h265") && host_gave_up(&no_enc, "av1"));
		assert!(!host_gave_up(&no_enc, "h264"), "a late line about the codec just left");
		assert!(host_gave_up(&no_av1, "av1") && !host_gave_up(&no_av1, "h265"));
		assert!(!host_gave_up(&no_enc[1..], "h265"), "not an error line");
		assert!(!host_gave_up("!Screen capture failed to start: no permission", "h265"));
		assert_eq!(host_fallback_codec(&no_enc, "h265", &all, &hw).as_deref(), Some("h264"));
		assert_eq!(host_fallback_codec(&no_enc, "h265", &set(&["h265", "av1"]), &hw), None);
		// AV1 only: the usual automatic pick among the rest.
		assert_eq!(host_fallback_codec(&no_av1, "av1", &all, &hw).as_deref(), Some("h265"));
		assert_eq!(host_fallback_codec(&no_av1, "av1", &set(&["av1"]), &hw), None);
	}

	#[test]
	fn failed_codecs_leave_but_never_the_last_one() {
		assert_eq!(drop_failed(&set(&["h264", "h265"]), |c| c == "h265"), set(&["h264"]));
		assert_eq!(drop_failed(&set(&["h265"]), |c| c == "h265"), set(&["h265"]));
	}

	#[test]
	fn the_store_hint_names_only_what_would_help() {
		let host = set(&["h264", "h265", "av1"]);
		let ok = set(&["h264"]);
		let both = [hw("h264"), missing("h265"), missing("av1")];
		assert_eq!(store_hints(&both, &host, &ok), set(&["av1", "h265"]));
		assert_eq!(store_hints(&both, &set(&["h264", "h265"]), &ok), set(&["h265"]));
		// AV1 already runs in hardware: HEVC adds nothing.
		assert!(store_hints(&[missing("h265"), hw("av1")], &host, &set(&["h264", "av1"])).is_empty());
		// …but not on a host that does not send AV1.
		assert_eq!(store_hints(&[missing("h265"), hw("av1")], &set(&["h265"]), &ok), set(&["h265"]));
		assert!(store_hints(&[hw("h264"), sw("h265")], &host, &host).is_empty());
	}

	#[cfg(windows)]
	#[test]
	fn only_the_two_extensions_have_a_page() {
		assert!(store::page("h265").is_some() && store::page("av1").is_some());
		assert!(store::page("h264").is_none() && store::page("https://example.com").is_none());
	}
}
