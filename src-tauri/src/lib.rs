//! Tauri command layer — the bridge between the SvelteKit UI and `pulsar-core`.
//!
//! Each `#[tauri::command]` is a thin async wrapper around the core: load/save
//! config, bind a [`Node`] + register with the relay (get an ID), connect to a
//! peer (P2P → relay), and enumerate controllers. The heavy lifting all lives in
//! `pulsar-core`; this file just marshals JSON to/from the UI.
//!
//! The command implementations and their supporting types live in submodules:
//! `state` (the managed `AppState` + session value types), `events` (serde
//! payloads), `util` (shared helpers + statics), `auth` (connection authorization),
//! `host` (`go_online` serving loop), `play` (client remote-play lifecycle),
//! `render` (Linux native renderer plumbing), `session_cmds` (live in-session
//! commands), and `commands` (the assorted remaining commands).

use tauri::{Emitter, Manager, WindowEvent};

mod access;
mod adapt_memory;
mod audio_devices;
mod audio_io;
mod auth;
mod device_creds;
mod avatar;
mod caps;
mod caps_guard;
mod bt_pair;
#[cfg(windows)]
mod firewall;
mod firewall_mac;
mod autostart;
mod screen_permission;
#[cfg(windows)]
mod dpi_watch;
mod display_watch;
mod drm_node;
#[cfg(target_os = "linux")]
mod dbus;
#[cfg(not(windows))]
mod scale_watch;
mod clipboard_sync;
mod commands;
mod connections;
mod local_relay;
mod logging;
#[cfg(target_os = "macos")]
mod mac_activate;
// Host-side "screen adaptation" (Parsec-style): switch a captured monitor to the
// best-fit display mode for a client split-pane and revert on teardown. Windows, Linux
// (X11 xrandr + wlroots/KDE/GNOME Wayland) and macOS (CoreGraphics).
mod display_mode;
#[cfg(windows)]
mod virtual_monitor;
// Same-host co-op input isolation (opt-in ProtoInput component, Windows host).
mod coop;
mod events;
mod files;
mod files_window;
mod fs_browse;
mod host;
mod hw_report;
mod i18n;
mod instance;
mod user_host;
#[cfg(unix)]
mod instance_unix;
#[cfg(windows)]
mod instance_win;
mod io_cmds;
#[cfg(windows)]
mod job;
mod legacy_install;
mod kbdhook;
mod mic_capture;
mod pcm_out;
mod master_volume;
mod wake_store;
mod wol;
mod device_test;
mod library_scan;
mod game_file;
mod pad_model;
mod ringtone;
mod sys_battery;
mod relay_stats;
mod link_cause;
mod net_detail;
mod qs_system;
mod sys_power;
mod pad_power;
mod ui_sound;
mod call;
// Audio → App sounds, client side: the host's app list to the renderer, its mutes back.
mod audio_apps;
mod native_audio;
mod native_view;
mod focus_gate;
mod gesture;
mod headless;
// `pulsar --headless-host` / `--split-seat …`: the host with no window, tray or webview.
pub mod headless_host;
// Pulsar Split seat host (`--split-seat`): seat context, control pipe protocol 1.
mod seat;
// "Shared Pulsar for all users": machine-wide identity/config + one host per PC.
mod shared_mode;
mod pad_wake;
mod link_hint;
mod mobile_link;
mod pinch;
mod pip;
mod play;
// Client-side instant replay (last 30 s) + screenshots of a streamed session.
mod replay;
// Replay clip MP4 writer + screenshot picture decode + Desktop-card thumbnail (no ffmpeg CLI).
mod mp4mux;
mod video_still;
mod desk_thumb;
mod pad_notice;
mod input_notice;
mod play_notice;
// Sleep / display off ends the sessions this machine is viewing; waking reconnects them.
mod power_watch;
mod wlan_lowlat;
mod timer_res;
// Display / system kept awake while a session streams (host) or is in use (client).
mod keep_awake;
mod process;
mod qs_display;
#[cfg(all(unix, not(target_os = "macos")))]
mod render;
#[cfg(any(unix, target_os = "windows"))]
mod render_stats;
// Client-side controller subsystem on SDL3 (sdl3-sys FFI) — ONE process-global SDL
// gamepad context that reads input (→ host) AND actuates rumble (SDL's HID drivers,
// working where the evdev node has no EV_FF: BT DualSense, RK3588). Replaces gilrs;
// see controllers.rs.
mod controllers;
#[cfg(not(target_os = "linux"))]
mod touchpad_mouse;
mod transfers;
mod session_cmds;
mod remote_cursor;
mod splash;
mod split_join;
mod state;
mod tabwin;
mod toast;
mod twofa;
mod ui_start;
mod winpin;
mod winalpha;
mod pairing;
mod pkg_update;
mod update_guard;
mod driver_setup;
mod util;
mod viewer;

use state::AppState;

// `native_view::spawn` calls `crate::no_window` — keep it reachable at the crate
// root (it lives in `process`), preserving that path after the split.
pub(crate) use process::no_window;

// Re-export every `#[tauri::command]` so `tauri::generate_handler!` below resolves
// them by bare name (they're defined across the submodules above).
use auth::{disconnect_all_peers, disconnect_peer, respond_request, submit_password};
use avatar::{avatar_preview, device_host_name, device_user_name, self_avatar};
use commands::{
	auto_connect_target, available_encoders, connect, controllers, default_ui_hwaccel, force_ac,
	forget_peer, gamepad_nav_start, gamepad_nav_stop, get_config, lan_devices, launch_remote_game,
	list_audio_sources, list_remote_games, list_remote_sources, coop_status, open_coop_dir, local_ip, log_dir_path, new_password, node_port,
	open_log_dir, publish_games, run_command, scan_folder, self_update_possible, session_password,
	set_config, set_controller_emulation, set_controller_order, set_controller_rumble, set_ds5_headset_volume, set_ds5_settings,
	set_disabled_controllers, set_host_serving, set_language, set_pad_background, set_client_awake, set_pad_wake, set_stream_settings, set_tray,
	steam_path, test_controller_rumble, webview_sw_painted,
};
use connections::{list_connections, set_view_only, show_connections, take_pending_chat};
use files_window::open_files_window;
use fs_browse::local_ls;
use host::go_online;
use io_cmds::{
	chat_log, confine_pointer, host_send_chat, input_button, input_char, input_key, input_pen,
	input_pinch, input_pointer, input_scroll, input_touch, kbd_capture_start, kbd_capture_stop, kbd_engage,
	kbd_os_capture, kbd_request_permission, kbd_web_key, list_input_devices, mic_start,
	mic_stop, native_view_rect, read_clipboard_text, send_chat, send_clipboard,
	set_active_session, set_controller_lock, set_kbm_lock, input_identify, set_pane_count,
	set_window_fullscreen, write_clipboard_text,
};
use play::{start_remote_play, stop_stream};
use session_cmds::{
	fs_list, host_window_list, render_banner, render_chat, render_fs, render_hint,
	render_chat_open, render_kin, render_nav, render_toast, reverse_play, set_cursor_label, set_watch_only, set_frame_pacing, set_overlay,
	set_overlay_button, set_overlay_button_pos, set_mouse_sensitivity, set_touchpad_gestures, set_pointer_free, set_local_cursor, set_host_cursor, set_ds4_headset, set_play_adapt, set_play_audio, set_play_audio_quality, set_play_bitrate, set_play_auto_adjust, hdr_suggest_answer,
	set_play_codec, set_play_encoder, set_play_fps, set_play_monitor, set_play_quality,
	set_play_resolution, set_play_window, set_stats_hud, upscale_modes,
};

// Headless `pulsar --relay` mode lives in its own module to keep this file focused.
mod relay_mode;
pub use relay_mode::run_relay;

// DualSense passthrough (client HID path, probe). See pulsar-core docs/dualsense.md.
mod ds5;
// DualShock 4 headset jack on the client (experimental, Windows USB).
mod ds4_headset;
/// Headless `pulsar --ds5-probe`: drive a connected DualSense through the passthrough path.
pub fn ds5_probe() -> i32 {
	ds5::probe::run()
}
/// Headless `pulsar --ds5-bridge [seconds]`: show a BT DualSense to local games as wired.
pub fn ds5_bridge(secs: Option<u64>) -> i32 {
	ds5::bridge::run_cli(secs)
}

// Headless `pulsar --selftest` (bundled media stack check; CI runs it on the AppImage).
mod selftest;
/// main.rs, before Tauri starts: the machine is in shared mode, so Pulsar must run elevated.
pub fn shared_mode_requires_admin() -> bool {
	shared_mode::requires_admin()
}

pub fn selftest() -> i32 {
	selftest::run()
}

/// The app's Tauri context, shared by the GUI (`run`) and the headless host so the
/// frontend assets are embedded once.
pub(crate) fn context() -> tauri::Context<tauri::Wry> {
	tauri::generate_context!()
}

/// `pulsar --host-only`: a GUI instance whose UI only offers hosting (no connect form,
/// devices, games or game mode). Set once in `run()`.
static HOST_ONLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn host_only_mode() -> bool {
	HOST_ONLY.load(std::sync::atomic::Ordering::Relaxed)
}

/// The UI asks once at startup whether it runs as `--host-only`.
#[tauri::command]
fn host_only() -> bool {
	host_only_mode()
}

/// Windows, before the elevation relaunch: if this user's Pulsar already runs, hand it this
/// launch (show / connect / background) and return `true` (the caller exits), so a running
/// Pulsar is reached without a UAC prompt. `false` = none runs, start normally.
pub fn hand_to_running_instance(args: &[String]) -> bool {
	let f = instance::forward(args);
	if f == instance::Forward::NotRunning {
		return false;
	}
	instance::explain(&f);
	true
}

/// `pulsar --firewall-setup` / `--firewall-remove` (see firewall.rs). 0 elsewhere (no-op).
pub fn firewall_cli(add: bool) -> i32 {
	#[cfg(windows)]
	{
		firewall::cli(add)
	}
	#[cfg(not(windows))]
	{
		let _ = add;
		0
	}
}

/// `pulsar --<driver>-setup` / `-remove` / `-status` (see driver_setup/mod.rs).
pub fn driver_cli(args: &[String]) -> Option<i32> {
	driver_setup::cli(args)
}

/// `pulsar --probe-nvenc` (see `process::nvenc_codecs_isolated`): prints `nvenc <codecs>`.
pub fn probe_nvenc_cli() -> i32 {
	#[cfg(windows)]
	{
		let list: Vec<&str> = pulsar_capture::nvenc_codecs()
			.iter()
			.map(|c| match c {
				pulsar_capture::Codec::H264 => "h264",
				pulsar_capture::Codec::H265 => "h265",
				pulsar_capture::Codec::Av1 => "av1",
			})
			.collect();
		println!("nvenc {}", list.join(","));
		// One line: the parent reads it line by line (`process::spawn_nvenc_probe`).
		if let Some(e) = pulsar_capture::nvenc_error() {
			println!("nvenc-error {}", e.split_whitespace().collect::<Vec<_>>().join(" "));
		}
	}
	0
}

/// Per-window focus map driving the global input-capture gate (`kbdhook::set_focused`),
/// OR-ed across ALL Pulsar windows so an app-internal focus handoff (main → approval
/// popup / connections window) isn't treated as "unfocused" (that cleared the ENGAGED
/// latch mid-session). Module-scoped because BOTH the `Focused` and `Destroyed` arms
/// below must maintain it: tao's GTK backend doesn't guarantee a final Focused(false)
/// for a window destroyed while focused (the approve popup is closed programmatically
/// right after its Allow click), and a stale `true` would pin the evdev grab/combos on
/// after Pulsar loses focus — while unique approve-N labels grew the map forever.
static WIN_FOCUS: std::sync::Mutex<Option<std::collections::HashMap<String, bool>>> =
	std::sync::Mutex::new(None);

/// Recompute the OR of all per-window focus states and push it to the capture gate.
fn refresh_focus_gate(map: &std::collections::HashMap<String, bool>) {
	let any = map.values().any(|f| *f);
	focus_gate::set_window_focused(any);
	kbdhook::set_focused(any);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
/// Acquire a per-user/per-session single-instance lock. Returns false if another
/// Pulsar is already running **for this user/seat**, in which case the caller
/// should exit. ASTER seats / different OS users are separate sessions, so each
/// still gets its own instance.
#[cfg(windows)]
fn acquire_single_instance() -> bool {
	use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
	use windows_sys::Win32::System::Threading::CreateMutexW;
	// "Local\\" namespace → scoped to the logon session (per ASTER seat / per user
	// with fast-user-switching), not machine-global.
	use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
	let name: Vec<u16> = "Local\\PulsarSingletonMutex\0".encode_utf16().collect();
	let h = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
	if h.is_null() {
		// ACCESS_DENIED: it exists, owned by an elevated Pulsar of ours (a non-elevated
		// launch after a declined UAC prompt) — that is "already running", never a second
		// app with the same identity. Any other failure: never block startup over the lock.
		return unsafe { GetLastError() } != ERROR_ACCESS_DENIED;
	}
	// Held for the whole process (never closed) so the OS releases it only on exit.
	unsafe { GetLastError() != ERROR_ALREADY_EXISTS }
}

/// The headless host's variant of [`acquire_single_instance`]: it must never run next to a
/// GUI (same identity, they would fight over the relay ID), so it does not fail open on
/// `ERROR_ACCESS_DENIED`. That is what a non-elevated `--headless-host` gets when an
/// elevated GUI (the default, `request_admin`) owns the mutex: the object exists but its
/// High-integrity label refuses MUTEX_ALL_ACCESS. Other creation failures still fail open.
#[cfg(windows)]
pub(crate) fn acquire_single_instance_strict() -> bool {
	use windows_sys::Win32::Foundation::{GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS};
	use windows_sys::Win32::System::Threading::CreateMutexW;
	let name: Vec<u16> = "Local\\PulsarSingletonMutex\0".encode_utf16().collect();
	let h = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
	let err = unsafe { GetLastError() };
	if h.is_null() {
		if err == ERROR_ACCESS_DENIED {
			return false; // exists, owned by a more privileged (elevated) Pulsar
		}
		tracing::warn!(err, "single-instance mutex not creatable — starting anyway");
		return true;
	}
	err != ERROR_ALREADY_EXISTS
}

#[cfg(not(windows))]
pub(crate) fn acquire_single_instance_strict() -> bool {
	acquire_single_instance()
}

/// Unix (Linux/macOS) analog of the Windows named-mutex guard: take an advisory
/// `flock(LOCK_EX|LOCK_NB)` on a per-user lock file. Like the named mutex, the lock
/// is scoped per-user (the path carries the uid), so ASTER-style seats / separate OS
/// users each get their own Pulsar while a second instance for the *same* user gets
/// `false`. The fd is held for the whole process lifetime (stashed in a static and
/// never closed) — the kernel drops the lock automatically on exit/crash.
#[cfg(not(windows))]
fn acquire_single_instance() -> bool {
	use std::os::unix::ffi::OsStrExt;
	use std::sync::OnceLock;

	// Keep the locked fd alive for the process lifetime; dropping/closing it releases
	// the flock. `OnceLock` both stores it and makes a redundant call idempotent.
	static LOCK_FD: OnceLock<i32> = OnceLock::new();
	if let Some(&fd) = LOCK_FD.get() {
		return fd >= 0;
	}

	let uid = unsafe { libc::getuid() };
	let mut path = std::env::temp_dir();
	path.push(format!("pulsar-{uid}.lock"));

	// Build a NUL-terminated C path for open(2).
	let mut c_path: Vec<u8> = path.as_os_str().as_bytes().to_vec();
	c_path.push(0);

	let fd = unsafe {
		libc::open(
			c_path.as_ptr() as *const libc::c_char,
			libc::O_RDWR | libc::O_CREAT,
			0o600,
		)
	};
	if fd < 0 {
		// Can't even open the lock file — fail open (let the app run) rather than block it.
		let _ = LOCK_FD.set(-1);
		return true;
	}

	let locked = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0;
	if locked {
		// Leak the fd via the static so the lock is held until the process exits.
		let _ = LOCK_FD.set(fd);
		true
	} else {
		// Another instance for this user holds the lock — release our fd and bail.
		unsafe { libc::close(fd) };
		let _ = LOCK_FD.set(-1);
		false
	}
}

/// Diagnostic (`PULSAR_RUMBLE_TEST=1 pulsar`): exercise the SDL3 client rumble path in
/// isolation — no host session. Brings up the SDL gamepad subsystem, opens any attached
/// pad, then rumbles slot 0 at full for ~1.2 s and stops, logging each step (subsystem
/// up, opened pad + GUID, `SDL_RumbleGamepad` ok). Lets the HID rumble path be verified
/// on a target without a host/game; exits when done. No-op in normal runs.
pub fn rumble_selftest() {
	tracing_subscriber::fmt()
		.with_env_filter(
			tracing_subscriber::EnvFilter::try_from_default_env()
				.unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("debug")),
		)
		.init();
	tracing::info!("rumble self-test: bringing up SDL3 controller subsystem");
	let Some(sdl) = controllers::manager() else {
		tracing::error!("rumble self-test: SDL gamepad subsystem failed to start");
		return;
	};
	// Give SDL a moment to enumerate + open any attached pads (it logs each open).
	std::thread::sleep(std::time::Duration::from_millis(1500));
	tracing::info!("rumble self-test: FULL rumble → slot 0 for 1.2 s (feel the pad now)");
	sdl.rumble(None, 0, 255, 255);
	std::thread::sleep(std::time::Duration::from_millis(1200));
	tracing::info!("rumble self-test: stop");
	sdl.rumble(None, 0, 0, 0);
	std::thread::sleep(std::time::Duration::from_millis(400));
	tracing::info!("rumble self-test: done");
}

/// Install the app's async runtime before anything uses `tauri::async_runtime`. Same shape as
/// tauri's default (multi-thread, all drivers) plus the worker hook of crates/pulsar-prio: the
/// host's video forwarder + wire pacer, the session read loop and the client's receive loop are
/// tokio tasks, and while a session runs (`pulsar_prio::session()`) the workers run raised
/// (hidden-gaps 1.13 / 1.14). The runtime lives for the whole process (tauri requires that).
/// The start / stop hooks track every runtime thread (Linux: a thread started from a boosted
/// worker inherits its nice value and drops back with the session; stale thread ids are
/// forgotten). Called by `run()` and the headless host modes only — not at the top of `main`:
/// the short CLI modes (`--probe-nvenc` on every encoder probe, `--selftest`, `--firewall-*`,
/// `--relay` with its own runtime) need no runtime, and `main` still calls `set_var` and may
/// re-exec (AppImage) while the process is single-threaded. Idempotent.
pub fn install_runtime() {
	static ONCE: std::sync::Once = std::sync::Once::new();
	ONCE.call_once(|| {
		match tokio::runtime::Builder::new_multi_thread()
			.enable_all()
			.on_thread_start(pulsar_prio::on_thread_start)
			.on_thread_stop(pulsar_prio::on_thread_stop)
			.on_thread_unpark(pulsar_prio::on_worker_unpark)
			.build()
		{
			Ok(rt) => {
				tauri::async_runtime::set(rt.handle().clone());
				std::mem::forget(rt);
			}
			// Leave tauri to build its default runtime (no worker boost).
			Err(e) => eprintln!("pulsar: own tokio runtime failed ({e}); using tauri's default"),
		}
	});
}

pub fn run() {
	// Before anything below touches `tauri::async_runtime` (crates/pulsar-prio worker hooks).
	install_runtime();
	logging::init();
	tracing::info!(version = env!("CARGO_PKG_VERSION"), "Pulsar starting");
	// An update to a newer build is being installed right now (Windows: the NSIS
	// installer is running, the app is between exit and relaunch). Starting this OLD exe
	// would lock it against the installer — say so and get out of the way.
	if update_guard::blocked_by_update() {
		tracing::info!("an update is being installed — not starting the old build");
		update_guard::notify_blocked();
		return;
	}
	// The old exe an update renamed aside (`pulsar.old-<n>.exe`, ~30 MB) and programs older
	// releases bundled (ffplay.exe): delete them now that this build runs (best effort).
	#[cfg(windows)]
	update_guard::remove_install_leftovers();
	#[cfg(windows)]
	unsafe {
		// Children inherit the error mode: a crashing ffmpeg encoder probe (h264_vulkan
		// access-violates on some hybrid AMD+NVIDIA boxes) must fail silently, not hang
		// startup behind a WER "Application Error" dialog.
		use windows_sys::Win32::System::Diagnostics::Debug::{
			SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX,
		};
		SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
	}
	let args: Vec<String> = std::env::args().collect();
	{
		// The auto-connect CLI (`--connect …`, see instance::parse_auto_connect).
		let host_only = args.iter().any(|a| a == "--host-only");
		HOST_ONLY.store(host_only, std::sync::atomic::Ordering::Relaxed);
		if host_only {
			tracing::info!("--host-only: the UI offers hosting only");
		}
		// A host-only instance never connects out: `--connect` is ignored there.
		let target = instance::parse_auto_connect(&args).filter(|_| {
			if host_only {
				tracing::warn!("--connect ignored: --host-only never connects out");
			}
			!host_only
		});
		if let Some(ref ac) = target {
			tracing::info!(id = %ac.id, mode = %ac.mode, app = %ac.app, kiosk = ac.kiosk, "auto-connect target set from CLI");
		}
		let _ = util::AUTO_CONNECT.set(target);
	}
	if !acquire_single_instance() {
		// Normally main.rs already handed the launch over (Windows, before the UAC relaunch);
		// here: Linux/macOS, or one that started meanwhile.
		tracing::info!("another Pulsar instance is already running for this user — handing this launch to it");
		let f = instance::forward(&args);
		instance::explain(&f);
		return;
	}
	// Later launches reach this one from now on (queued until `setup` attaches the app).
	#[cfg(windows)]
	instance_win::spawn_server();
	#[cfg(unix)]
	instance_unix::spawn_server();
	// Per-user or machine-wide ("Shared Pulsar for all users") data — decided before any
	// path is resolved; may set up %ProgramData%\Pulsar on an elevated first launch.
	let _ = shared_mode::resolved();
	// A per-user pulsar-setup install left behind by the first in-app update (the updater
	// installs per-machine): point its shortcuts here and remove it.
	legacy_install::migrate_in_background();

	tauri::Builder::default()
		.manage(local_relay::LocalRelay::default())
		.manage(AppState::new())
		.plugin(tauri_plugin_process::init())
		.plugin(tauri_plugin_updater::Builder::new().build())
		.setup(|app| {
			#[cfg(target_os = "linux")]
			autostart::migrate();
			use tauri::menu::{Menu, MenuItem};
			use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

			// Load persisted config (relay endpoint, network mode, etc.) FIRST: the host core
			// needs it even when no window can be created (locked session, see ui_start.rs).
			let path = util::config_path(app.handle());
			let mut cfg = pulsar_core::config::Config::load(&path);
			// A new install (no config yet): the OS language when it is Turkish, else English.
			cfg.language = crate::i18n::config_language(&cfg, &path);
			tracing::info!(relay = %cfg.relay, "config loaded");
			if let Some(code) = crate::splash::language_hint(app.handle()) {
				crate::i18n::set_ui_language(&code);
			} else {
				crate::i18n::set_lang(&cfg.language);
			}
			*app.state::<AppState>().config.lock().unwrap() = cfg;
			crate::files::load_received_dir(app.handle());
			crate::transfers::sweep(app.handle());

			// The main window (tauri.conf `create:false`, `visible:false`) + the splash. Built
			// right here in a usable session — the frontend swaps them via `splash_done` once
			// ready (splash.rs also holds the never-ready fallback). In a LOCKED session (or
			// if the build fails) it's deferred/retried and the host goes online without it.
			// Also sets the display scale for the native renderer's overlay.
			// Windows: firewall allow rules for Pulsar + its bundled programs (elevated only) —
			// one decision instead of a prompt per program; ours before the app goes online.
			#[cfg(windows)]
			crate::firewall::setup(app.handle());
			#[cfg(windows)]
			crate::driver_setup::startup();
			// macOS: the same for an ENABLED Application Firewall (one admin prompt per version).
			#[cfg(target_os = "macos")]
			crate::firewall_mac::setup(app.handle());
			crate::ui_start::start(app.handle());
			// Client mic / output device lists for the session menu (idle without sessions).
			crate::audio_devices::start_watcher(app.handle().clone());
			// Shared mode: the machine-wide host lease (one host per PC, follows the active session).
			crate::shared_mode::lease::start(app.handle().clone());

			// Later launches (a double-click, a `--connect` shortcut) reach this instance
			// through the launch pipe / socket (instance.rs); requests that came during
			// startup run now.
			instance::attach(app.handle());
			// The renderer's local-cursor hiding follows the real capture state.
			crate::session_cmds::spawn_engage_sync(app.handle().clone());
			crate::power_watch::spawn(app.handle().clone());
			// Two-way clipboard sync with every open session (on by default).
			crate::clipboard_sync::spawn_watcher(app.handle().clone());
			crate::remote_cursor::start(app.handle());
			crate::host::takeover::start();
			// Touchpad gestures (Windows: the Raw Input reader, and the local gesture settings a
			// crashed run left switched off are put back here).
			crate::kbdhook::gesture_startup(
				app.path().app_config_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
			);
			// Linux: put back a display mode a crashed earlier run left adapted (screen
			// adaptation; macOS needs nothing — its change is app-scoped and dies with us).
			#[cfg(target_os = "linux")]
			std::thread::spawn(crate::display_mode::recover_stale);

			// Startup capability probe (encode + decode), Moonlight-style: every launch,
			// in the background; the frontend splash waits for the `local-caps` event.
			crate::caps::spawn_startup_probe(app.handle().clone());
			// WebView2 render scale follows the window's DPI after a display change.
			#[cfg(windows)]
			crate::dpi_watch::start(app.handle().clone());
			// macOS: the display-scale counterpart (CoreGraphics display reconfiguration) —
			// keeps the renderer overlay's scale current. Linux hooks each main window build
			// (ui_start.rs → scale_watch::watch_window).
			#[cfg(target_os = "macos")]
			crate::scale_watch::start(app.handle());

			// Always-on PS/Guide-button watcher: lets a controller toggle gaming mode (the
			// `guide-toggle` event) even from remote mode, independent of the gaming-mode nav
			// bridge. The shell only acts on it when idle (not mid-session).
			crate::commands::spawn_guide_watcher(app.handle().clone());

			// Kiosk auto-engage is ONE-SHOT: arm it only when THIS launch will actually
			// auto-connect. AUTO_CONNECT alone is the wrong key — app.restart() preserves
			// argv, so it stays Some for every later manual session of a `--connect`
			// process — and a `.skip-autoconnect` marker (consumed by auto_connect_target)
			// means the frontend will NOT auto-connect, so kiosk-engage must stay disarmed too.
			{
				let auto = util::AUTO_CONNECT.get().map_or(false, |t| t.is_some());
				let skip = util::config_path(app.handle())
					.with_file_name(".skip-autoconnect")
					.exists();
				if auto && !skip {
					kbdhook::arm_kiosk_engage();
				}
			}

			// System tray: once launched, Pulsar stays resident in the tray. Closing
			// the window hides it (see on_window_event); the only full exit is the
			// tray's quit item. (Tray labels pick the language at startup — a language
			// change applies to them after a restart.)
			// A tray/menu error must not fail setup (Tauri panics on that, killing the host).
			let menu = (|| -> tauri::Result<_> {
				let show =
					MenuItem::with_id(app, "show", crate::i18n::t("tray.show"), true, None::<&str>)?;
				let quit =
					MenuItem::with_id(app, "quit", crate::i18n::t("tray.quit"), true, None::<&str>)?;
				Menu::with_items(app, &[&show, &quit])
			})();
			let menu = match menu {
				Ok(m) => m,
				Err(e) => {
					tracing::warn!("tray menu unavailable — closing the window will quit: {e}");
					app.state::<AppState>()
						.tray_missing
						.store(true, std::sync::atomic::Ordering::Relaxed);
					return Ok(());
				}
			};
			let mut tray = TrayIconBuilder::with_id("main")
				.menu(&menu)
				.show_menu_on_left_click(false)
				.on_menu_event(|app, event| match event.id.as_ref() {
					"show" => {
						crate::ui_start::request_now();
						if let Some(w) = app.get_webview_window("main") {
							let _ = w.show();
							let _ = w.unminimize();
							let _ = w.set_focus();
						}
					}
					"quit" => app.exit(0),
					_ => {}
				})
				.on_tray_icon_event(|tray, event| {
					// Left-click toggles the window (show ↔ hide).
					if let TrayIconEvent::Click {
						button: MouseButton::Left,
						button_state: MouseButtonState::Up,
						..
					} = event
					{
						let app = tray.app_handle();
						if let Some(w) = app.get_webview_window("main") {
							if w.is_visible().unwrap_or(false) {
								let _ = w.hide();
							} else {
								let _ = w.show();
								let _ = w.unminimize();
								let _ = w.set_focus();
							}
						}
					}
				});
			if let Some(icon) = app.default_window_icon().cloned() {
				tray = tray.icon(icon);
			}
			// The StatusNotifierItem tray (tray-icon `ksni`) shows its title as the tooltip
			// heading (a tooltip would repeat it underneath); on macOS a title would be text
			// beside the menu-bar icon, so the title is Linux only and the tooltip everywhere else.
			#[cfg(target_os = "linux")]
			{
				tray = tray.title("Pulsar");
			}
			#[cfg(not(target_os = "linux"))]
			{
				tray = tray.tooltip("Pulsar");
			}
			// No tray is not fatal: stock GNOME (no AppIndicator extension) has no
			// StatusNotifierWatcher, and tray-icon's StatusNotifierItem backend then errors out —
			// which, returned from setup, aborted the whole app at launch.
			if let Err(e) = tray.build(app) {
				tracing::warn!("tray icon unavailable — closing the window will quit: {e}");
				app.state::<AppState>()
					.tray_missing
					.store(true, std::sync::atomic::Ordering::Relaxed);
			}
			Ok(())
		})
		.on_window_event(|window, event| match event {
			// Closing the window hides Pulsar to the tray rather than quitting, so a
			// single launch stays resident until the tray's "Quit" is chosen — UNLESS
			// the user has turned off "Run in system tray" (ui.tray = false), in which
			// case the window close actually quits.
			WindowEvent::CloseRequested { api, .. } => {
				// Only the MAIN window hides-to-tray; secondary windows (approval popup,
				// connections manager) close NORMALLY so a host-side win.close() works
				// (prevent_close + hide would otherwise leave them stuck hidden).
				if pip::is_pip_window(window.label()) {
					// A picture-in-picture window closed by the OS (Alt+F4, taskbar): its
					// session goes back to its tab instead of ending — see pip.rs.
					if pip::close_requested(window.app_handle(), window.label()) {
						api.prevent_close();
					}
				} else if tabwin::is_tab_window(window.label()) {
					// A detached session-tab window: its sessions end (like closing those tabs),
					// their video moved out first — see tabwin::close_tab_window.
					api.prevent_close();
					if let Some(w) = window.app_handle().get_webview_window(window.label()) {
						tabwin::close_tab_window(window.app_handle(), &w);
					}
				} else if window.label() == "main" {
					let st = window.state::<AppState>();
					let tray_off = st.tray_disabled.load(std::sync::atomic::Ordering::Relaxed)
						|| st.tray_missing.load(std::sync::atomic::Ordering::Relaxed);
					if tray_off {
						// Tray disabled or unavailable → let the window close normally (quit the app).
					} else {
						api.prevent_close();
						let _ = window.hide();
					}
				}
			}
			// A fullscreen RESIZE must re-fill the window's children. Native `set_fullscreen`
			// resizes the main window, but wry/the frontend don't reliably re-fill the native video
			// render child on that transition (the occluded webview starves its ResizeObserver, so
			// the frontend's nativeViewRect report can fire with a stale windowed rect) — which left
			// the in-session video small with black bars. Snap every direct child to the full client
			// WHILE fullscreen, driven by the real resize event; windowed resizes are left to the
			// frontend, which tracks the video AREA, not the whole window.
			#[cfg(windows)]
			WindowEvent::Resized(_) => {
				if pip::is_pip_window(window.label()) {
					pip::note_resized(window);
				}
				if tabwin::is_session_window(window.label()) && window.is_fullscreen().unwrap_or(false) {
					if let Ok(h) = window.hwnd() {
						unsafe { crate::io_cmds::fill_children_to_client(h.0 as _) };
					}
				}
			}
			// Native fullscreen (set_fullscreen) never marks the main window topmost, and
			// set_window_fullscreen re-applies the window's own pin on exit (winpin.rs), so this
			// arm no longer manages fullscreen z-order - it only tracks per-window focus below.
			WindowEvent::Moved(_) if tabwin::is_tab_window(window.label()) => {
				tabwin::note_moved(window.app_handle(), window.label());
			}
			// A picture-in-picture window the user dragged / resized: its record follows (pip.rs).
			WindowEvent::Moved(_) if pip::is_pip_window(window.label()) => {
				pip::note_moved(window);
			}
			#[cfg(not(windows))]
			WindowEvent::Resized(_) if pip::is_pip_window(window.label()) => {
				pip::note_resized(window);
			}
			WindowEvent::ScaleFactorChanged { scale_factor, .. } if window.label() == "main" => {
				#[cfg(windows)]
				crate::process::set_ui_scale(*scale_factor);
				// Linux/macOS: remember it AND push it to the live renderers (scale_watch.rs; on
				// Linux tao never emits this event — the GTK scale-factor watch there covers it).
				#[cfg(not(windows))]
				crate::scale_watch::changed(window.app_handle(), *scale_factor);
			}
			WindowEvent::Focused(focused) => {
				// Capture/forward keyboard+mouse + the overlay/leave combos ONLY while
				// SOME Pulsar window is focused (Linux evdev grab is otherwise global).
				// See WIN_FOCUS for why the map is OR-ed across all windows.
				{
					let mut g = WIN_FOCUS.lock().unwrap();
					let map = g.get_or_insert_with(Default::default);
					map.insert(window.label().to_string(), *focused);
					refresh_focus_gate(map);
				}
				// The session window focused last owns keyboard/mouse capture (tab windows).
				if *focused {
					tabwin::note_focus(window.app_handle(), window.label());
					// Its opacity (Settings → transparency) once it is surely mapped.
					if tabwin::is_session_window(window.label()) {
						if let Some(w) = window.app_handle().get_webview_window(window.label()) {
							winalpha::reapply(&w);
						}
					}
				}
				// Losing focus while the overlay is open would otherwise STRAND it: the combo is
				// now focus-gated off, so it couldn't be closed. Auto-close it on blur so the
				// state resets — refocusing then re-enables the combo cleanly.
				if !*focused {
					let _ = window.emit("window-blur", ());
				}
			}
			// A destroyed window must leave the focus map (no Focused(false) is
			// guaranteed first — see WIN_FOCUS): drop its entry and recompute the
			// gate so a popup that died focused can't hold the global grab on.
			//
			// For approval popups (`approve-<id>` labels): if the operator closed the
			// window via the OS chrome (title-bar X) instead of clicking Allow/Deny,
			// the pending oneshot was never resolved — the client would hang for up to
			// 60–120 s and OPEN_POPUP_COUNT would have leaked (C1 fix). Resolve it
			// with a deny so the race exits immediately and the counter is decremented
			// by the normal `close_approval_window` path in `race_host_auth`.
			WindowEvent::Destroyed => {
				{
					let mut g = WIN_FOCUS.lock().unwrap();
					if let Some(map) = g.as_mut() {
						if map.remove(window.label()).is_some() {
							refresh_focus_gate(map);
						}
					}
				}
				// A pinned window that is gone must not stay in the pin set.
				winpin::forget(window.label());
				pip::forget(window.label());
				winalpha::forget(window.label());
				// Deny the pending auth request if an approval popup was closed by the OS.
				let label = window.label();
				if let Some(id_str) = label.strip_prefix("approve-") {
					if let Ok(id) = id_str.parse::<u64>() {
						// Extract the Arc clone so `State<'_>` (which borrows `window`)
						// is fully dropped before the MutexGuard is created. Then pull
						// the sender out of the map and drop the guard before sending,
						// which is what the borrow checker requires here.
						let pending = std::sync::Arc::clone(&window.state::<AppState>().pending);
						let tx = pending.lock().unwrap().remove(&id);
						if let Some(tx) = tx {
							// Window closed via OS chrome = deny (no control granted).
							let _ = tx.send(crate::auth::AuthDecision {
								allow: false,
								view_only: false,
							});
						}
					}
				}
			}
			_ => {}
		})
		.invoke_handler(tauri::generate_handler![
			get_config,
			host_only,
			log_dir_path,
			local_relay::set_local_relay,
			local_relay::local_relay_status,
			open_log_dir,
			hw_report::hardware_report,
			hw_report::open_hardware_report_form,
			set_config,
			set_language,
			go_online,
			connect,
			lan_devices,
			controllers,
			set_controller_order,
			set_controller_emulation,
			set_controller_rumble,
			set_ds5_settings,
			driver_setup::driver_status,
			driver_setup::driver_repair,
			set_ds5_headset_volume,
			set_disabled_controllers,
			test_controller_rumble,
			commands::nav_rumble,
			commands::time_format,
			commands::launch_local_game,
			library_scan::scan_libraries,
			device_test::test_speaker,
			device_test::mic_meter,
			replay::replay_set,
			replay::replay_status,
			replay::replay_save,
			replay::screenshot_save,
			qs_system::qs_wifi_list,
			qs_system::qs_wifi_connect,
			qs_system::qs_wifi_disconnect,
			qs_system::qs_power_state,
			qs_system::qs_set_power,
			qs_display::qs_display_state,
			qs_display::qs_set_brightness,
			qs_display::qs_set_mode,
			qs_display::qs_set_hdr,
			qs_display::qs_set_scale,
			qs_display::qs_set_vrr,
			bt_pair::bt_status,
			bt_pair::bt_scan,
			bt_pair::bt_pair,
			bt_pair::bt_forget,
			bt_pair::bt_power,
			bt_pair::bt_open_settings,
			force_ac,
			default_ui_hwaccel,
			webview_sw_painted,
			splash::splash_done,
			splash::splash_ui,
			splash::splash_encoder,
			splash::set_splash_theme,
			local_ip,
			node_port,
			auto_connect_target,
			instance::take_cli_connects,
			instance::arm_cli_engage,
			instance::cli_session_done,
			self_update_possible,
			pkg_update::update_install_kind,
			pkg_update::linux_package_update,
			update_guard::mark_update_installing,
			update_guard::clear_update_installing,
			update_guard::launch_update_window,
			split_join::set_split_join,
			split_join::controller_locks,
			steam_path,
			scan_folder,
			run_command,
			publish_games,
			list_remote_games,
			list_remote_sources,
			coop_status,
			open_coop_dir,
			launch_remote_game,
			available_encoders,
			list_audio_sources,
			set_stream_settings,
			set_tray,
			set_pad_wake,
			set_pad_background,
			set_client_awake,
			set_host_serving,
			gamepad_nav_start,
			gamepad_nav_stop,
			start_remote_play,
			stop_stream,
			set_play_resolution,
			set_play_adapt,
			set_play_encoder,
			set_play_codec,
			set_play_fps,
			set_play_bitrate,
			set_play_auto_adjust,
			hdr_suggest_answer,
			set_play_quality,
			set_play_monitor,
			set_play_window,
			host_window_list,
			set_frame_pacing,
			set_stats_hud,
			set_overlay_button,
			set_cursor_label,
			set_watch_only,
			set_overlay_button_pos,
			render_hint,
			render_banner,
			render_toast,
			render_chat_open,
			upscale_modes,
			render_chat,
			render_fs,
			render_kin,
			render_nav,
			set_overlay,
			set_play_audio,
			set_play_audio_quality,
			set_mouse_sensitivity,
			set_touchpad_gestures,
			set_pointer_free,
			set_local_cursor,
			crate::session_cmds::set_upscale,
			set_ds4_headset,
			crate::session_cmds::set_echo_cancel,
			crate::session_cmds::set_audio_devices,
			crate::session_cmds::list_speakers,
			crate::session_cmds::list_mics,
			crate::session_cmds::set_play_mic,
			crate::session_cmds::play_mics,
			crate::session_cmds::default_speaker,
			crate::session_cmds::set_play_speaker,
			crate::session_cmds::play_speakers,
			set_host_cursor,
			reverse_play,
			set_window_fullscreen,
			kbd_engage,
			kbd_os_capture,
			kbd_request_permission,
			kbd_web_key,
			native_view_rect,
			crate::caps::local_caps,
			self_avatar,
			device_user_name,
			device_host_name,
			avatar_preview,
			session_password,
			new_password,
			respond_request,
			submit_password,
			disconnect_peer,
			disconnect_all_peers,
			list_connections,
			show_connections,
			take_pending_chat,
			open_files_window,
			tabwin::tab_strip_rect,
			tabwin::tab_drop_target,
			autostart::set_autostart,
			autostart::autostart_status,
			screen_permission::screen_permission,
			screen_permission::open_screen_permission_settings,
			tabwin::ui_log,
			tabwin::tab_play_ready,
			tabwin::tab_ghost_show,
			tabwin::tab_ghost_move,
			tabwin::tab_ghost_hide,
			tabwin::tab_window_label,
			tabwin::tab_input_window,
			tabwin::tab_take_handoff,
			tabwin::tab_detach,
			tabwin::tab_move,
			winpin::window_pin_set,
			winpin::window_pin_get,
			winpin::play_pin_set,
			winpin::set_window_pin_enabled,
			winpin::window_pin_maybe_ignored,
			pip::pip_open,
			pip::pip_return,
			pip::pip_restore,
			pip::pip_focus,
			pip::set_pip_enabled,
			pip::pip_resize,
			pip::pip_snap,
			pip::pip_size,
			pip::pip_close,
			winalpha::set_window_alpha_prefs,
			winalpha::play_alpha_set,
			kbdhook::set_window_shortcuts,
			toast::toast_list,
			toast::toast_open,
			toast::toast_close,
			toast::toast_call,
			call::call_action,
			call::call_states,
			call::set_ringtone,
			call::ringtone_preview,
			call::pick_ringtone,
			call::pick_program,
			game_file::inspect_game_file,
			avatar::desktop_wallpaper,
			ui_sound::ui_sound,
			sys_battery::system_battery,
			mobile_link::network_link,
			relay_stats::relay_link,
			net_detail::network_detail,
			net_detail::gateway_ping,
			sys_power::system_power,
			pad_power::controller_power_off,
			set_view_only,
			input_pointer,
			input_button,
			input_scroll,
			input_pinch,
			input_key,
			input_char,
			input_pen,
			input_touch,
			confine_pointer,
			kbd_capture_start,
			kbd_capture_stop,
			set_active_session,
			set_pane_count,
			set_controller_lock,
			set_kbm_lock,
			input_identify,
			list_input_devices,
			io_cmds::input_device_kinds,
			send_clipboard,
			clipboard_sync::set_clipboard_sync,
			master_volume::set_master_volume,
			wake_store::set_wake_hosts,
			wake_store::wake_host,
			wake_store::wakeable_hosts,
			twofa::totp_begin,
			twofa::totp_verify,
			pairing::list_paired_devices,
			shared_mode::shared_mode_status,
			shared_mode::set_shared_mode,
			shared_mode::shared_peers_get,
			shared_mode::shared_peers_set,
			pairing::revoke_paired_device,
			pairing::allow_paired_device,
			device_creds::device_creds,
			device_creds::get_device_password,
			device_creds::set_device_password,
			device_creds::forget_device_creds,
			device_creds::pair_device,
			device_creds::unpair_device,
			read_clipboard_text,
			write_clipboard_text,
			send_chat,
			host_send_chat,
			chat_log,
			transfers::transfer_send,
			transfers::send_file_path,
			transfers::transfer_pick,
			transfers::transfer_list,
			transfers::transfer_action,
			transfers::received_folder,
			transfers::pick_received_folder,
			fs_list,
			transfers::fs_get,
			local_ls,
			mic_start,
			mic_stop,
			forget_peer
		])
		.build(context())
		.expect("error while running Pulsar")
		.run(|_app, ev| match ev {
			tauri::RunEvent::Exit => {
				// Local touchpad gestures switched off while engaged come back on exit.
				crate::kbdhook::gesture_shutdown();
			}
			// macOS: a click on the Dock icon (or opening the app again from Finder /
			// Launchpad) does not start a second process; the system sends "reopen". With
			// the window hidden to the menu bar, show it.
			#[cfg(target_os = "macos")]
			tauri::RunEvent::Reopen {
				has_visible_windows: false,
				..
			} => instance::surface(_app, ""),
			_ => {}
		});
}
