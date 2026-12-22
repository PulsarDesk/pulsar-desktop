//! The report text and, above all, its privacy: every field and driver message is poisoned with
//! the kinds of personal data the report must never show. Headless: nothing here opens a GPU,
//! an encoder, a decoder or a capture.

use super::scrub::Scrubber;
use super::*;

/// The user, host and network of an invented machine.
fn scrubber() -> Scrubber {
	let v = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
	Scrubber::new(
		&v(&[r"C:\Users\zeynep.k", "/home/zeynep"]),
		&v(&["zeynep.k", "zeynep", "Zeynep Karaca"]),
		&v(&["ZEYNEP-PC", "Living room", "relay.karaca.example:21116"]),
	)
}

const POISON: &[&str] = &[
	r"cannot open C:\Users\zeynep.k\AppData\Local\Pulsar\ffmpeg.exe",
	r"cannot open C:/Users/zeynep.k/AppData/Local/x.log",
	r"cannot open c:\users\ZEYNEP.K\x.log",
	"cannot open /home/zeynep/.cache/gstreamer-1.0/registry.bin",
	"cannot open '/home/zeynep/my videos/holiday 2026.mkv': denied",
	"cannot open /Users/Zeynep Karaca/Library/x",
	r"cannot open \\ZEYNEP-PC\share\secret.txt",
	r"cannot open D:\Family Photos\secret dir\a.bin",
	"cannot open ~/secret/a.bin",
	"socket /run/user/1000/secret/wayland-0",
	"user Zeynep Karaca on ZEYNEP-PC (Living room)",
	"zeynep@zeynep-pc.local: refused",
	"mail zeynep.k@karaca.example",
	"relay relay.karaca.example:21116 timed out",
	"see https://karaca.example/secret?id=5",
	"peer 192.168.50.20:21116 lost",
	"peer [2a02:ff0:1234::7]:21116 lost",
	"peer fe80::1ff:fe23:4567:890a%eth0 lost",
	"adapter 32:de:00:11:22:33",
	"adapter 32-DE-00-11-22-33",
	"id 123456789",
	"id 123 456 789",
	"Serial Number: PF3XYZ99",
	"s/n PF3XYZ99",
	"device {4d36e968-e325-11ce-bfc1-08002be10318}",
	"flag -I/home/zeynep/secret/include and -L/home/zeynep/secret/lib",
	"cannot open file:///home/zeynep/secret/a",
	r"cannot open \\?\C:\Users\zeynep.k\secret\a.bin",
	r"cannot open \\?\UNC\ZEYNEP-PC\secret\a.bin",
	r"cannot open C:\Users\ZEYNEP~1.K\AppData\a.bin",
	"user=zeynep;host=ZEYNEP-PC;display=zeynep-pc:0",
	"zeynep's machine, _zeynep_, (Zeynep)",
	"peer 192.168.50.20. Retry",
	"session peer-123456789 and id:123456789.",
];

const SECRETS: &[&str] = &[
	"zeynep", "karaca", "living room", "192.168", "2a02", "fe80", "32:de", "32-de", "123456789", "123 456 789",
	"pf3xyz99", "4d36e968", "secret", "holiday", "family", "appdata", ".cache", "21116", "registry.bin",
];

fn assert_clean(text: &str) {
	let low = text.to_lowercase();
	for s in SECRETS {
		assert!(!low.contains(s), "{s:?} leaked in: {text}");
	}
}

fn probe(family: &str, backend: &str, codec: &str, outcome: Outcome) -> EncoderProbe {
	EncoderProbe { family: family.into(), backend: backend.into(), codec: codec.into(), outcome }
}

fn sample() -> HwReport {
	HwReport {
		version: "0.44.0".into(),
		package: "Windows installer (NSIS)".into(),
		os: "Windows 11 Pro 24H2, build 26100.2605".into(),
		cpu: "AMD Ryzen 7 5800H with Radeon Graphics, x86_64".into(),
		gpus: Some(vec![Gpu {
			name: "NVIDIA GeForce RTX 3060".into(),
			vendor: "NVIDIA".into(),
			driver: "32.0.15.6094 (NVIDIA 560.94)".into(),
		}]),
		displays: Some(vec![Display { width: 1920, height: 1200, hz: 120, primary: true, hdr: Some(false) }]),
		capture: vec!["DXGI Desktop Duplication or Windows Graphics Capture".into()],
		probed: true,
		encoders: vec![
			probe("nvenc", "NVENC SDK", "h264", Outcome::Ok),
			probe("nvenc", "NVENC SDK", "h265", Outcome::Ok),
			probe("nvenc", "NVENC SDK", "av1", Outcome::Failed("not supported by this GPU".into())),
		],
		decoders: vec![DecoderProbe {
			codec: "h265".into(),
			name: "hevc (d3d11va)".into(),
			tier: "zero-copy".into(),
			hw: true,
			ten_bit: true,
			incompatible_with: vec!["amf".into()],
			outcome: Outcome::Ok,
		}],
		..Default::default()
	}
}

#[test]
fn no_message_leaks_personal_data() {
	let s = scrubber();
	for p in POISON {
		assert_clean(&s.message(p));
		// Glued to other text, repeated, over several lines.
		assert_clean(&s.message(&format!("[h264_nvenc] {p}, {p}\n{p}")));
	}
}

/// The whole report with every text field poisoned.
#[test]
fn no_field_of_the_report_leaks_personal_data() {
	let s = scrubber();
	// Names, paths, mail, MAC and serials are removed from fields as well; bare addresses and
	// IDs only from messages (a driver version looks like an address).
	let in_field = r"Zeynep Karaca ZEYNEP-PC C:\Users\zeynep.k\x /home/zeynep/y Living room zeynep@a.example 32:de:00:11:22:33 serial: PF3XYZ99";
	for p in POISON {
		let f = || in_field.to_string();
		let mut r = sample();
		r.version = f();
		r.package = f();
		r.os = f();
		r.cpu = f();
		r.gpus = Some(vec![Gpu { name: f(), vendor: f(), driver: f() }]);
		r.session = Some(f());
		r.gstreamer = Some(f());
		r.capture = vec![f()];
		r.encoders = vec![
			probe(in_field, in_field, "h264", Outcome::Failed(p.to_string())),
			probe("amf", "ffmpeg", in_field, Outcome::Skipped(p.to_string())),
		];
		r.decoders[0].name = f();
		r.decoders[0].tier = f();
		r.decoders[0].incompatible_with = vec![f()];
		r.decoders.push(DecoderProbe { outcome: Outcome::Failed(p.to_string()), codec: f(), ..r.decoders[0].clone() });
		r.decoder_error = Some(p.to_string());
		r.last_host = Some(f());
		r.last_client = Some(f());
		assert_clean(&r.render(&s));
	}
}

/// Cutting comes after scrubbing: a name or path at the limit must not survive in part.
#[test]
fn a_long_reason_is_cut_after_scrubbing() {
	let s = scrubber();
	for pad in REASON_MAX - 40..REASON_MAX + 5 {
		let raw = format!("{} /home/zeynep/secret/file {}", "x".repeat(pad), "y".repeat(300));
		let out = reason(&raw, &s);
		assert_clean(&out);
		assert!(out.chars().count() <= REASON_MAX + 3);
	}
}

/// The useful part of real driver messages stays.
#[test]
fn driver_messages_stay_readable() {
	let s = scrubber();
	for keep in [
		"[h264_nvenc] Cannot load libcuda.so.1",
		"[h264_nvenc] Driver does not support the required nvenc API version. Required: 13.0 Found: 12.2",
		"[av1_nvenc] No capable devices found",
		"[h264_amf] CreateComponent(AMFVideoEncoderVCE_AVC) failed with error 30",
		"[h264_qsv] Error creating a MFX session: -9",
		"Error code: -542398533",
		"HRESULT 0x887A0004",
		"vah264enc is not installed",
		"libva error: vaGetDriverNameByIndex() failed with unknown libva error",
		"Failed to open /dev/dri/renderD128",
		"no answer within 15 s (GPU driver busy?)",
	] {
		assert_eq!(s.message(keep), keep);
	}
	assert_eq!(
		s.message("dlopen of /usr/lib/x86_64-linux-gnu/dri/iHD_drv_video.so failed"),
		"dlopen of <path>/iHD_drv_video.so failed"
	);
	assert_eq!(s.message(r"LoadLibrary C:\Windows\System32\nvEncodeAPI64.dll failed"), r"LoadLibrary <path>/nvEncodeAPI64.dll failed");
}

/// An account or host named like hardware or a system must not break the fields.
#[test]
fn common_names_stay_in_fields_and_go_from_messages() {
	let v = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
	let s = Scrubber::new(&v(&["/home/pi"]), &v(&["pi", "ubuntu"]), &v(&["orangepi"]));
	assert_eq!(s.field("Orange Pi 5B (rockchip,rk3588s)"), "Orange Pi 5B (rockchip,rk3588s)");
	assert_eq!(s.field("Ubuntu 24.04.1 LTS"), "Ubuntu 24.04.1 LTS");
	assert_eq!(s.message("user pi on orangepi"), "user <user> on <host>");
	assert_eq!(s.message("open /home/pi/x"), "open <path>");
	// Driver versions look like IPv4 addresses.
	assert_eq!(s.field("32.0.15.6094"), "32.0.15.6094");
	assert_eq!(s.field("31.0.101.2"), "31.0.101.2");
}

/// A name that is also a word of our own tags must not match in them again and again.
#[test]
fn tags_are_not_scrubbed_again() {
	let v = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
	let s = Scrubber::new(&[], &v(&["user", "path"]), &v(&["host"]));
	assert_eq!(s.message("user at host, /opt/x and http://a.b"), "<user> at <host>, <path> and <url>");
	assert_eq!(s.message("[user] <User>"), "[<user>] <<user>>");
	assert_eq!(Scrubber::new(&[], &v(&["Home"]), &[]).field("Windows 11 Home 24H2"), "Windows 11 Home 24H2");
}

/// The Turkish dotted and dotless i in every case, composed or not.
#[test]
fn names_with_a_turkish_i_are_removed() {
	let v = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
	for name in ["İnci", "inci", "INCI", "i\u{307}nci", "Işıl", "ışıl", "IŞIL"] {
		let s = Scrubber::new(&[], &v(&[name]), &[]);
		assert_eq!(s.field(&format!("for {name}.")), "for <user>.", "{name}");
	}
	let s = Scrubber::new(&[], &v(&["İnci"]), &[]);
	assert_eq!(s.message("İNCİ inci Inci"), "<user> <user> <user>");
}

/// The folder can carry an older name than the account.
#[test]
fn the_home_folder_name_is_removed_too() {
	let v = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
	let s = Scrubber::new(&v(&[r"C:\Users\zeynep", "/home/oldname/"]), &v(&["other"]), &[]);
	assert_eq!(s.message("for zeynep and Oldname"), "for <user> and <user>");
}

/// Empty names must not turn into a rule that matches everywhere.
#[test]
fn empty_names_remove_nothing() {
	let e = vec![String::new(), " ".into(), "/".into()];
	assert_eq!(Scrubber::new(&e, &e, &e).field("NVIDIA GeForce"), "NVIDIA GeForce");
}

/// The names of the machine that runs the test, through the scrubber the app uses.
#[test]
fn this_machines_own_names_are_removed() {
	let s = Scrubber::for_this_machine(&["relay.karaca.example:21116".into(), "Living room".into()]);
	for key in ["USERPROFILE", "HOME"] {
		if let Ok(home) = std::env::var(key) {
			let out = s.message(&format!("cannot open {home}/x.bin"));
			assert_eq!(out, "cannot open <path>", "{key}");
		}
	}
	for key in ["USERNAME", "USER", "COMPUTERNAME"] {
		if let Ok(name) = std::env::var(key) {
			assert!(!s.message(&format!("for [{name}] now")).contains(&name), "{key}");
		}
	}
	assert_clean(&s.message("relay relay.karaca.example:21116, Living room"));
}

#[test]
fn the_report_text() {
	let s = scrubber();
	let mut r = sample();
	r.last_host = Some("HEVC, encoder NVIDIA NVENC, capture wgc".into());
	assert_eq!(
		r.render(&s),
		"Pulsar hardware report
Pulsar: 0.44.0 (Windows installer (NSIS))
OS: Windows 11 Pro 24H2, build 26100.2605
CPU: AMD Ryzen 7 5800H with Radeon Graphics, x86_64
GPU: NVIDIA GeForce RTX 3060 [NVIDIA], driver 32.0.15.6094 (NVIDIA 560.94)
Display: 1920x1200, 120 Hz, HDR off, primary
Capture: DXGI Desktop Duplication or Windows Graphics Capture

Encoders
  nvenc (NVENC SDK): H.264/HEVC ok; AV1 failed: not supported by this GPU

Decoders
  HEVC: ok, hardware, hevc (d3d11va) (zero-copy), 10-bit HDR ok, not with streams from amf

Last session as host: HEVC, encoder NVIDIA NVENC, capture wgc
Last session as client: none since Pulsar started
"
	);
}

#[test]
fn two_equal_cards_are_two_lines() {
	let mut r = sample();
	let card = Gpu { name: "NVIDIA GeForce RTX 3060".into(), vendor: "NVIDIA".into(), driver: "1.2".into() };
	r.gpus = Some(vec![card.clone(), card]);
	let text = r.render(&scrubber());
	assert_eq!(text.lines().filter(|l| *l == "GPU: NVIDIA GeForce RTX 3060 [NVIDIA], driver 1.2").count(), 2, "{text}");
}

#[test]
fn nothing_probed_yet_says_so() {
	let r = HwReport { gpus: Some(vec![]), displays: None, ..Default::default() };
	let t = r.render(&scrubber());
	assert!(t.contains("Encoders\n  not probed yet\n"), "{t}");
	assert!(t.contains("Decoders\n  not probed yet\n"), "{t}");
	assert!(t.contains("The startup probe has not finished"), "{t}");
	assert!(t.contains("GPU: none found\n"), "{t}");
	assert!(t.contains("Display: the system did not answer in time\n"), "{t}");
}

/// A driver update while Pulsar runs: the results belong to the old driver.
#[test]
fn results_from_before_a_driver_change_are_marked() {
	let g = |name: &str, driver: &str| Gpu { name: name.into(), vendor: "x".into(), driver: driver.into() };
	let then = [g("a", "1"), g("b", "2")];
	assert!(!gpus_changed(Some(&then), Some(&[g("b", "2"), g("a", "1")])), "order says nothing");
	assert!(!gpus_changed(None, Some(&then)) && !gpus_changed(Some(&then), None));
	assert!(gpus_changed(Some(&then), Some(&[g("a", "1"), g("b", "3")])));
	assert!(gpus_changed(Some(&then), Some(&then[..1])));
	let t = HwReport { gpus_changed: true, ..sample() }.render(&scrubber());
	assert!(t.contains("results below are from before"), "{t}");
}

fn caps() -> crate::caps::LocalCaps {
	use crate::caps::{DecoderCap, EncoderCap, LocalCaps};
	let enc = |id: &str, backend: &str, codecs: &[&str]| EncoderCap {
		id: id.into(),
		backend: backend.into(),
		codecs: codecs.iter().map(|c| c.to_string()).collect(),
	};
	let dec = |codec: &str, ok: bool, name: &str, tier: &str| DecoderCap {
		codec: codec.into(),
		ok,
		name: name.into(),
		hw: false,
		tier: tier.into(),
		incompatible_with: vec![],
		ten_bit: false,
		yuv444: false,
		yuv444_max_px_s: 0,
	};
	LocalCaps {
		platform: "linux".into(),
		encoders: vec![enc("vaapi", "gst", &["h264"]), enc("software", "ffmpeg", &["h264", "av1"])],
		decoders: vec![dec("h264", true, "h264", "software"), dec("av1", false, "", "")],
		#[cfg(target_os = "linux")]
		gst_encoders: Vec::new(),
	}
}

/// What the app offers without a probe is marked, what a probe answered is not repeated.
#[test]
fn unprobed_encoders_are_marked() {
	let journaled = vec![probe("vaapi, va plugin", "GStreamer system", "h264", Outcome::Ok)];
	let lines = encoder_lines(&encoder_probes(journaled, Some(&caps())), &scrubber());
	assert_eq!(
		lines,
		["vaapi, va plugin (GStreamer system): H.264 ok", "software (installed ffmpeg): H.264/AV1 offered without a probe"]
	);
}

/// x264 through GStreamer was probed; what an installed ffmpeg adds to the family was not.
#[test]
fn a_probed_family_still_shows_its_other_codecs() {
	let journaled = vec![probe("software", "GStreamer system", "h264", Outcome::Ok)];
	let lines = encoder_lines(&encoder_probes(journaled, Some(&caps())), &scrubber());
	assert!(lines.contains(&"software (GStreamer system): H.264 ok".to_string()), "{lines:?}");
	assert!(lines.contains(&"software (installed ffmpeg): AV1 offered without a probe".to_string()), "{lines:?}");
}

#[test]
fn a_missing_store_extension_is_named() {
	let mut c = caps();
	c.decoders[1].name = "store-extension-missing".into();
	let line = decoder_line(&decoder_probes(Some(&c), false)[1], &scrubber());
	assert_eq!(line, "AV1: failed: the Microsoft Store video extension is not installed");
}

/// After a failed decoder probe the caps hold a guess; the report must not call it a result.
#[test]
fn a_guessed_decoder_is_marked() {
	let s = scrubber();
	let ok: Vec<String> = decoder_probes(Some(&caps()), false).iter().map(|d| decoder_line(d, &s)).collect();
	assert_eq!(ok, ["H.264: ok, software, h264 (software)", "AV1: failed: no working decoder found"]);
	let guess = decoder_probes(Some(&caps()), true);
	assert!(decoder_line(&guess[0], &s).starts_with("H.264: assumed, not probed"));
}

/// By hand: the system part of this machine's report. Starts no encoder, decoder or capture.
#[test]
#[ignore = "prints this machine's hardware"]
fn print_this_machine() {
	let r = HwReport {
		os: system::os(),
		cpu: system::cpu(),
		gpus: system::gpus(),
		displays: system::displays(),
		..Default::default()
	};
	println!("{}", r.render(&Scrubber::for_this_machine(&[])));
}
