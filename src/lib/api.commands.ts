// The `api` object: typed wrappers over the Tauri commands exposed by the Rust
// core. Re-exported by `api.ts`.

import type { AutoConnectTarget, CliConnect, CallSide, CallState, Config, ConnInfo, ControllerInfo, PulsarToast } from './types';

/** `network_detail` (see `src-tauri/src/net_detail.rs`). */
export type QsMode = { width: number; height: number; hz: number };
export type QsDisplay = {
	brightness: number | null;
	modes: QsMode[];
	current: QsMode | null;
	hdr: boolean | null;
	name: string;
	/** Display scaling % (null = not adjustable here) and the offered steps. */
	scale?: number | null;
	scales?: number[];
	/** Variable refresh rate; null = the display can't / no switch on this OS. */
	vrr?: boolean | null;
};
export type QsWifiNet = { ssid: string; signal: number; secure: boolean; saved: boolean; connected: boolean; band: string | null };
export type QsWifiList = { available: boolean; networks: QsWifiNet[] };
export type QsPower = { profiles: { id: string; kind: string; name: string }[]; active: string | null };
export type BtStatus = { available: boolean; powered: boolean; supported: boolean };
export type BtDevice = { id: string; name: string; kind: string; paired: boolean; connected: boolean; rssi: number | null };

export type NetDetail = {
	kind: 'wired' | 'wifi' | 'mobile' | 'unknown';
	adapter: string;
	usb: boolean;
	link_mbps: number | null;
	gateway: string | null;
	wifi: {
		ssid: string | null;
		gen: number | null;
		band: string | null;
		channel: number | null;
		signal: number | null;
		rx_mbps: number | null;
		tx_mbps: number | null;
	} | null;
};
import type { FsEntry, LocalCaps, TransferAct, TransferList, TransferSide } from './api.types';
import type { FoundGame, GameInfo, LanDevice, PenSample, PlayInfo, RemoteSources, ScannedApp, TouchSample, WindowInfo } from './api.types';
import { invoke } from './api.invoke';
import { withLanNames } from './lanName';
import type { ClientAwake, Ds5Settings } from './settings.svelte';

// The keyboard/mouse capture commands must land on the Rust side IN ISSUE ORDER. A tab
// re-arm is a stop immediately followed by a start (effect cleanup + re-run in one tick);
// Tauri runs async commands concurrently, and the start overtaking the stop left the
// capture DISARMED while the UI showed control engaged (no keys, no clicks, no
// Ctrl+Alt+Z — seen 2026-11-07). One promise chain serializes them.
let kbdChain: Promise<unknown> = Promise.resolve();
const kbdSerial = <T>(run: () => Promise<T>): Promise<T> => {
	const next = kbdChain.then(run, run);
	kbdChain = next.catch(() => undefined);
	return next;
};

export const api = {
	getConfig: () => invoke<Config>('get_config'),
	setConfig: (config: Config) => invoke<void>('set_config', { config }),
	/** Bind the node and register with the relay; returns this device's ID.
	 * `relayPassword`/`relayTotp` are ONE-SHOT values from the relay-auth prompt, used for
	 * this registration and never persisted — on success the relay's durable access key is
	 * stored by the backend, so later calls need neither. */
	goOnline: (relayPassword = '', relayTotp = '') =>
		invoke<string>('go_online', {
			relayPassword: relayPassword.trim() ? relayPassword.trim() : null,
			relayTotp: relayTotp.trim() ? relayTotp.trim() : null
		}),
	connect: (target: string) => invoke<ConnInfo>('connect', { target }),
	/** Run the relay inside this app (Settings → Network). While on, registration goes to
	 * loopback and the configured relay address is ignored. */
	setLocalRelay: (enabled: boolean) =>
		invoke<{ running: boolean; port: number; lanAddr: string }>('set_local_relay', { enabled }),
	/** Whether the in-app relay is currently running, and on what address. */
	localRelayStatus: () =>
		invoke<{ running: boolean; port: number; lanAddr: string }>('local_relay_status'),
	/** Pulsar devices auto-discovered on the local network (multicast beacon). A beacon
	 * without a name gets a localized generic label (never a blank row or saved name). */
	lanDevices: () => invoke<LanDevice[]>('lan_devices').then(withLanNames),
	controllers: () => invoke<ControllerInfo[]>('controllers'),
	/** Turn off a wireless pad (`uuid`), or every one (no uuid). Resolves to how many. */
	controllerPowerOff: (uuid?: string) => invoke<number>('controller_power_off', { uuid: uuid ?? null }),
	/** Persist the controller slot permutation. order[n] = gilrs uuid hex of the pad
	 * assigned to player-slot n. Written by the controller reorder UI; the play reader
	 * reads it each tick so changes apply live without reconnect. */
	setControllerOrder: (order: string[]) => invoke<void>('set_controller_order', { order }),
	/** Persist the per-controller emulation target. map[uuid] = 'auto'|'xbox'|'ds4'. The play
	 * reader reads it live so changes apply without reconnect. */
	setControllerEmulation: (map: Record<string, string>) =>
		invoke<void>('set_controller_emulation', { map }),
	/** Set PER-CONTROLLER vibration strength. map[uuid] = 'off'|'weak'|'medium'|'strong'. The
	 * SDL pad manager scales each pad's host rumble by its level live. */
	setControllerRumble: (map: Record<string, string>) =>
		invoke<void>('set_controller_rumble', { map }),
	/** DualSense passthrough settings (`ui.ds5`). Applies live to running pads; the master
	 * switch applies from the next connection. */
	setDs5Settings: (settings: Ds5Settings) =>
		invoke<void>('set_ds5_settings', { settings }),
	/** Does a driver for virtual controllers work on this PC: `usbip` (DualSense), `vigem` (Xbox
	 * 360, DualShock 4)? `ok` everywhere but on Windows. `reason`: the text key that says why a
	 * repair can't help. */
	driverStatus: (driver: string) =>
		invoke<{ state: 'ok' | 'repair' | 'blocked'; reason: string | null }>('driver_status', { driver }),
	/** Install or repair that driver (UAC prompt when needed); the text key of how it ended. */
	driverRepair: (driver: string) => invoke<string | null>('driver_repair', { driver }),
	/** Pulsar's own volume (0-100) over everything it plays here: session, call, ringtone and a
	 *  DualSense's headphones. Applied at once; running renderers follow. */
	setMasterVolume: (level: number) => invoke<void>('set_master_volume', { level }),
	/** Wake a sleeping PlayStation host (Remote Play wake credential it sent) before connecting. */
	setWakeHosts: (on: boolean) => invoke<void>('set_wake_hosts', { on }),
	/** Headphone level per DualSense uuid (0-100, up to 200 with boost) and, when given, the
	 *  boost switches (uuid → on). */
	setDs5HeadsetVolume: (map: Record<string, number>, boost?: Record<string, boolean>) =>
		invoke<void>('set_ds5_headset_volume', { map, boost: boost ?? null }),
	/** Set the disabled-controller set (uuid hex list). Disabled pads aren't forwarded. */
	setDisabledControllers: (uuids: string[]) =>
		invoke<void>('set_disabled_controllers', { uuids }),
	/** Fire a one-shot rumble pulse on one pad (by uuid) at its configured level so the
	 * user can FEEL the vibration setting. No-op if the level is 'off' or the pad is gone. */
	testControllerRumble: (uuid: string) =>
		invoke<void>('test_controller_rumble', { uuid }),
	/** Split set-up "Test": a short chime on one output device (by its SDL name). */
	testSpeaker: (name: string) => invoke<void>('test_speaker', { name }),
	/** Split set-up "Test": start / stop one microphone's level meter (event `mic-level`). */
	micMeter: (name: string, on: boolean) => invoke<void>('mic_meter', { name, on }),
	/** Whether GPU compositing is forced on (opi5). The shell runs the present-keepalive only
	 * when true. */
	forceAc: () => invoke<boolean>('force_ac'),
	/** Per-device DEFAULT for app-UI hardware acceleration (off on Orange Pi 5, on elsewhere) —
	 * shown by the Settings toggle when no explicit preference is set. */
	defaultUiHwaccel: () => invoke<boolean>('default_ui_hwaccel'),
	/** Whether the webview is software-painted (AC off) this session — the root gets `data-sw-ui`
	 * so the gaming CSS strips expensive blurred shadows only where needed. */
	webviewSwPainted: () => invoke<boolean>('webview_sw_painted'),
	/** The main UI is ready: reveal the (hidden) main window and close the launch splash window. */
	splashDone: () => invoke<void>('splash_done'),
	/** The UI bundle mounted (the splash's "preparing the interface" step). */
	splashUi: () => invoke<void>('splash_ui'),
	/** The UI is waiting on the startup encoder probe (the splash shows that step). */
	splashEncoder: () => invoke<void>('splash_encoder'),
	/** Remember the look ("dark"/"light", + " game", + " lang=xx") for the next launch's splash. */
	setSplashTheme: (theme: string) => invoke<void>('set_splash_theme', { theme }),
	/** This machine's primary LAN IPv4 (for "connect to me by IP"); empty if none. */
	localIp: () => invoke<string>('local_ip'),
	/** The node's actual bound UDP port (0 = not online yet) — shown as "ip:port". */
	nodePort: () => invoke<number>('node_port'),
	/** The local user's avatar (account photo / wallpaper, per the avatar_mode
	 * setting) as a `data:image/png;base64,…` URL, or null when none resolves —
	 * the UI keeps its textual chip then. */
	selfAvatar: () => invoke<string | null>('self_avatar'),
	avatarPreview: (mode: string) => invoke<string | null>('avatar_preview', { mode }),
	/** The OS user's display name (e.g. "Jane Doe") for the identity chip. */
	deviceUserName: () => invoke<string>('device_user_name'),
	deviceHostName: () => invoke<string>('device_host_name'),
	/** Path to an installed Steam launcher, or empty if Steam isn't found. */
	steamPath: () => invoke<string>('steam_path'),
	/** Scan a folder for launchable apps (host side). */
	scanFolder: (path: string) => invoke<ScannedApp[]>('scan_folder', { path }),
	/** Run a host-side prep command (session start/stop hook). */
	runCommand: (command: string) => invoke<void>('run_command', { command }),
	/** Publish this host's games so connecting clients can list/launch them. */
	publishGames: (games: unknown[]) => invoke<void>('publish_games', { games }),
	/** This host's current one-time password (clients must enter it to connect). */
	sessionPassword: () => invoke<string>('session_password'),
	/** Roll a fresh one-time password (invalidates the previous one). */
	newPassword: () => invoke<string>('new_password'),
	/** Approval popup → resolve an incoming connection request (Allow/Deny). */
	respondRequest: (id: number, allow: boolean, viewOnly = false) =>
		invoke<void>('respond_request', { id, allow, viewOnly }),
	/** Client password prompt → reply (null = cancelled). */
	submitPassword: (req: number, password: string | null) =>
		invoke<void>('submit_password', { req, password }),
	/** Host: kick a connected SESSION by its session id (so one pane of a same-host
	 * co-op pair can be kicked without ending the other). */
	disconnectPeer: (sid: number) => invoke<void>('disconnect_peer', { sid }),
	/** Host: kick EVERY connected client (authoritative) — used when entering gaming mode. */
	disconnectAllPeers: () => invoke<void>('disconnect_all_peers'),
	/** Host: snapshot of active inbound connections (the connections window's initial list). */
	listConnections: () =>
		invoke<
			{
				sid: number;
				peer: string;
				since_ms: number;
				mode: 'remote' | 'game';
				view_only: boolean;
				name: string | null;
				avatar: string | null;
				client_id: string | null;
			}[]
		>('list_connections'),
	/** Host: reveal/focus the dedicated connections window (sidebar button). */
	showConnections: () => invoke<void>('show_connections'),
	/** Connections window: the chat a clicked toast asked for (taken once; null = none). */
	takePendingChat: () => invoke<string | null>('take_pending_chat'),
	/** Client: open (or focus) the per-session file-manager window for play `id`;
	 * `peer` decorates the title/header so multi-session windows stay tellable apart. */
	openFilesWindow: (id: number, peer: string) => invoke<void>('open_files_window', { id, peer }),
	/** Detachable session tabs (tabwin.rs). Where this window's tab strip is (client CSS px;
	 * 0×0 = no strip, nothing can be dropped here). */
	tabStripRect: (x: number, y: number, w: number, h: number) =>
		invoke<void>('tab_strip_rect', { x, y, w, h }),
	/** The OTHER window whose tab strip is under the cursor (null = none). sx/sy: screen-px
	 * estimate, used only when the OS can't report the cursor. */
	tabDropTarget: (sx: number, sy: number) => invoke<string | null>('tab_drop_target', { sx, sy }),
	tabWindowLabel: () => invoke<string>('tab_window_label'),
	/** Picture upscaling for the session renderer (off | auto | fsr | ai). */
	setUpscale: (mode: string) => invoke<void>('set_upscale', { mode }),
	/** The picture upscalers this machine can run (per OS / GPU), in menu order. */
	upscaleModes: () => invoke<string[]>('upscale_modes'),
	/** Start with the computer (optionally in the background, to the tray). */
	setAutostart: (enabled: boolean, background: boolean) =>
		invoke<void>('set_autostart', { enabled, background }),
	/** [registered, background] — what the OS has, for the settings toggles. */
	autostartStatus: () => invoke<[boolean, boolean]>('autostart_status'),
	/** macOS Screen Recording permission (ScreenCaptureKit video + system audio): 'na' elsewhere.
	 * `request` shows the system dialog (once per app); a grant needs a restart of Pulsar. */
	screenPermission: (request: boolean) =>
		invoke<'na' | 'granted' | 'denied'>('screen_permission', { request }),
	/** System Settings → Privacy & Security → Screen Recording (macOS). */
	openScreenPermissionSettings: () => invoke<void>('open_screen_permission_settings'),
	/** A line into the app log (frontend steps of multi-window flows). */
	uiLog: (msg: string) => invoke<void>('ui_log', { msg }),
	/** Is play `id`'s stream already up (its `play-ready` may have gone out before this window
	 * adopted the tab)? */
	tabPlayReady: (id: number) => invoke<boolean>('tab_play_ready', { id }),
	/** The dragged tab's picture under the cursor while it is outside the window. */
	tabGhostShow: (title: string) => invoke<void>('tab_ghost_show', { title }),
	tabGhostMove: () => invoke<void>('tab_ghost_move'),
	tabGhostHide: () => invoke<void>('tab_ghost_hide'),
	/** The window keyboard/mouse capture belongs to (the session window focused last). */
	tabInputWindow: () => invoke<string>('tab_input_window'),
	/** A new tab window's sessions (once). */
	tabTakeHandoff: () => invoke<unknown>('tab_take_handoff'),
	/** Tear tabs off into a new window under the cursor; `grab` = where on the tab it's held. */
	tabDetach: (sessions: unknown, plays: number[], grab: [number, number], sx: number, sy: number) =>
		invoke<string>('tab_detach', { sessions, plays, grab, sx, sy }),
	/** Move tabs into window `to` (it adds them and comes to the front). */
	tabMove: (to: string, sessions: unknown, plays: number[]) =>
		invoke<void>('tab_move', { to, sessions, plays }),
	/** Toast window: the current Pulsar notices / click one (opens its folder) / dismiss one. */
	toastList: () => invoke<PulsarToast[]>('toast_list'),
	toastOpen: (id: number) => invoke<void>('toast_open', { id }),
	toastClose: (id: number) => invoke<void>('toast_close', { id }),
	/** A call card's button: `accept`, `decline` or `hangup`. */
	toastCall: (id: number, action: 'accept' | 'decline' | 'hangup') => invoke<void>('toast_call', { id, action }),
	/** Voice call of a session (`host` + sid, or `client` + play id): ring / answer / decline / hang up. */
	callAction: (side: CallSide, id: number, action: 'start' | 'accept' | 'decline' | 'hangup') =>
		invoke<void>('call_action', { side, id, action }),
	/** The "HDR öner" card was answered (✓ = switch this session to HDR10, ✗ = not now). */
	hdrSuggestAnswer: (id: number, accept: boolean) => invoke<void>('hdr_suggest_answer', { id, accept }),
	/** Every ongoing call (a window seeds itself, then follows `call-state`). */
	callStates: () => invoke<CallState[]>('call_states'),
	/** Settings: the ringtone of an incoming call (`custom` plays `path`). */
	setRingtone: (tone: string, path: string) => invoke<void>('set_ringtone', { tone, path }),
	/** Settings: play the picked ringtone for a few seconds, or stop it. */
	ringtonePreview: (tone: string, path: string, stop = false) =>
		invoke<void>('ringtone_preview', { tone, path, stop }),
	/** Settings: pick a custom ringtone file (null = cancelled). */
	pickRingtone: () => invoke<string | null>('pick_ringtone'),
	/** Games: pick a game's program file (null = cancelled). */
	pickProgram: () => invoke<string | null>('pick_program'),
	/** Games: the desktop wallpaper (16:9 JPEG data URL) for the Desktop entry; null = none. */
	desktopWallpaper: () => invoke<string | null>('desktop_wallpaper'),
	/** Games: read a dropped / picked file (.exe / .lnk / .url) into a game (null = unusable). */
	inspectGameFile: (path: string) =>
		invoke<{ title: string; type: 'program'; path: string; args: string; image: string } | null>('inspect_game_file', { path }),
	/** Couch interface: play a navigation sound (native, so pad presses need no webview gesture). */
	uiSound: (cue: 'move' | 'select' | 'back' | 'page' | 'startup', volume?: number) =>
		invoke<void>('ui_sound', { cue, volume: volume == null ? null : Math.round(volume) }),
	/** Couch: a short vibration on the pad last used (`strength` 1-3; `long` = select/back). */
	navRumble: (strength: number, long: boolean) => invoke<void>('nav_rumble', { strength, long }),
	/** Wake a sleeping host (Wake-on-LAN for a PC, Remote Play wake for a PS5) that sent its wake
	 *  details before; false = it never did. */
	wakeHost: (peer: string) => invoke<boolean>('wake_host', { peer }),
	/** The hosts `wakeHost` can wake (as the connect target was typed). */
	wakeableHosts: () => invoke<string[]>('wakeable_hosts'),
	// ---- couch quick settings (this machine) -------------------------------------------------
	qsDisplayState: () => invoke<QsDisplay>('qs_display_state'),
	qsSetBrightness: (pct: number) => invoke<void>('qs_set_brightness', { pct }),
	qsSetMode: (width: number, height: number, hz: number) => invoke<void>('qs_set_mode', { width, height, hz }),
	qsSetHdr: (on: boolean) => invoke<void>('qs_set_hdr', { on }),
	qsSetScale: (pct: number) => invoke<void>('qs_set_scale', { pct }),
	qsSetVrr: (on: boolean) => invoke<void>('qs_set_vrr', { on }),
	qsWifiList: () => invoke<QsWifiList>('qs_wifi_list'),
	qsWifiConnect: (ssid: string, password: string | null) => invoke<void>('qs_wifi_connect', { ssid, password }),
	qsWifiDisconnect: () => invoke<void>('qs_wifi_disconnect'),
	qsPowerState: () => invoke<QsPower>('qs_power_state'),
	qsSetPower: (id: string) => invoke<void>('qs_set_power', { id }),
	// ---- Bluetooth pairing (couch) --------------------------------------------------------------
	btStatus: () => invoke<BtStatus>('bt_status'),
	btScan: (secs: number) => invoke<BtDevice[]>('bt_scan', { secs }),
	btPair: (id: string) => invoke<void>('bt_pair', { id }),
	btForget: (id: string) => invoke<void>('bt_forget', { id }),
	btPower: (on: boolean) => invoke<void>('bt_power', { on }),
	btOpenSettings: () => invoke<void>('bt_open_settings'),
	// ---- instant replay / screenshot (this client) --------------------------------------------
	replaySet: (enabled: boolean) => invoke<void>('replay_set', { enabled }),
	replaySave: () => invoke<string>('replay_save'),
	screenshotSave: () => invoke<string>('screenshot_save'),
	/** The OS's regional time format (region locale + 24-hour choice) for the couch clock. */
	timeFormat: () => invoke<{ locale: string | null; h24: boolean | null }>('time_format'),
	/** This device's own battery (laptop / handheld); null without one. */
	/** How this computer is online (default route): the couch's network indicator. */
	/** The relay link (heartbeat round trips) + data used; `probe` measures once more now. */
	relayLink: (probe: boolean) =>
		invoke<{ online: boolean; rtt_ms: number[]; sent: number; acked: number; last_ack_ms: number | null; rx: number; tx: number; relay_rx: number; relay_tx: number }>(
			'relay_link',
			{ probe }
		),
	networkLink: () => invoke<'wired' | 'wifi' | 'mobile' | 'unknown'>('network_link'),
	/** The default route's adapter, link speed, Wi-Fi details and gateway (couch network panel). */
	networkDetail: () => invoke<NetDetail | null>('network_detail'),
	/** One echo to the router, ms (`null` = no answer in 1 s). */
	gatewayPing: () => invoke<number | null>('gateway_ping'),
	systemBattery: () => invoke<{ percent: number; charging: boolean } | null>('system_battery'),
	/** Couch quick menu: sleep / restart / shut down THIS machine. */
	systemPower: (action: 'sleep' | 'restart' | 'shutdown') => invoke<void>('system_power', { action }),
	/** Host: revoke/restore a connected SESSION's CONTROL ("Sadece izleme") — its
	 * input is dropped while set; the stream keeps running. Keyed by session id. */
	setViewOnly: (sid: number, on: boolean) => invoke<void>('set_view_only', { sid, on }),
	/** Host: chat backlog [(peer, text, me)] — seeds the connections window's message
	 * modal with lines from before that window existed. */
	chatLog: () => invoke<[string, string, boolean][]>('chat_log'),
	/** List the games published by the host at `target`. */
	listRemoteGames: (target: string) => invoke<GameInfo[]>('list_remote_games', { target }),
	/** Games + open windows + monitors of `target` in one authenticated round trip (the
	 * split-pane source picker; needs no live session to that host). */
	listRemoteSources: (target: string) => invoke<RemoteSources>('list_remote_sources', { target }),
	/** Same-host co-op component (ProtoInput) status: installed + its folder + missing files. */
	coopStatus: () =>
		invoke<{ supported: boolean; installed: boolean; dir: string; missing: string[] }>('coop_status'),
	/** Open (creating it) the folder the co-op component's files go into. */
	openCoopDir: () => invoke<void>('open_coop_dir'),
	/** Ask the host at `target` to launch one of its games. */
	/** Couch library: start one of THIS computer's games here (no stream), by its id. */
	launchLocalGame: (id: string) => invoke<void>('launch_local_game', { id }),
	/** Couch library import: games installed by Steam / Epic / GOG (Heroic on Linux). */
	scanLibraries: () => invoke<FoundGame[]>('scan_libraries'),
	launchRemoteGame: (target: string, gameId: string) =>
		invoke<void>('launch_remote_game', { target, gameId }),
	/** List the host's capture-able windows (Phase 2b co-op "Pencere" picker), routed
	 * through an EXISTING live session's control channel (`id` = its Rust play id). The
	 * user picks one and its `hwnd` becomes the new pane's window-capture target. Filled on
	 * Windows (WGC), Linux X11 (client windows), macOS (ScreenCaptureKit) and Wayland (ONE
	 * `PORTAL_PICK` entry: the host picks in the portal dialog); empty on an old host. */
	hostWindowList: (id: number) => invoke<WindowInfo[]>('host_window_list', { id }),
	/** Startup-probed local caps (null while the probe is still running — listen to
	 * the `local-caps` event for the push). */
	localCaps: () => invoke<LocalCaps | null>('local_caps'),
	/** Hardware encoders ffmpeg reports as available on this machine. */
	availableEncoders: () => invoke<string[]>('available_encoders'),
	/** Audio capture devices this host can record from (for the Settings dropdown).
	 * Can change at runtime (USB unplug), so the Settings screen re-queries on mount
	 * and polls periodically. Windows = DirectShow device names; Linux = pactl
	 * source names; macOS = empty. */
	listAudioSources: () => invoke<string[]>('list_audio_sources'),
	/** Push host stream settings (resolution/fps/bitrate/encoder/display) to the core. */
	setStreamSettings: (cfg: Record<string, unknown>) =>
		invoke<void>('set_stream_settings', { cfg }),
	/**
	 * Client: connect to a host, open its video (native renderer), and optionally
	 * stream local controller input — over one session held open until stopStream.
	 * Returns the transport used (`direct`/`relay`).
	 *
	 * `gamepad` is independent of `gameMode`: controllers can be forwarded in both
	 * remote-desktop and game-streaming sessions. It reflects the user's
	 * `ui.forwardControllers` preference, not the session mode.
	 */
	startRemotePlay: (
		target: string,
		gameId: string,
		port: number,
		codec: string,
		encoder: string,
		gamepad: boolean,
		gameMode = false,
		/** 'auto' | 'hq' | 'fast' — from Settings → Display 'Default quality'. */
		quality?: string,
		/** Treat the DS4/DS5 touchpad as a mouse (pointer / two-finger scroll / click; all desktop OSes). */
		touchpadAsMouse = true,
		/** Initial host monitor to capture (0 = primary; null = host default). A second
		 * same-host split pane passes a FREE display so two panes capture DIFFERENT
		 * monitors and dodge the host's DXGI same-monitor collision. */
		displayIdx?: number,
		/** Initial per-WINDOW capture target (Phase 2b co-op). A raw Win32 HWND (from
		 * `hostWindowList`, or the host-resolved game window) makes the host WGC-capture
		 * that single window instead of a whole monitor — so two panes can share ONE
		 * monitor. Wins over `displayIdx` on the host when set; null = monitor capture. */
		windowHwnd?: number,
		/** The user's saved stream picks (`savedStreamPicks()`); 0 = automatic for each. */
		picks?: { width: number; height: number; fps: number; bitrateKbps: number; autoAdjust?: boolean },
		/** 'auto' | 'standard' | 'high' | 'raw' (Settings / session menu). */
		audioQuality?: string
	) =>
		invoke<PlayInfo>('start_remote_play', {
			target,
			gameId,
			port,
			codec,
			encoder,
			gamepad,
			gameMode,
			quality: quality ?? null,
			touchpadAsMouse,
			displayIdx: displayIdx ?? null,
			windowHwnd: windowHwnd ?? null,
			initWidth: picks?.width || null,
			initHeight: picks?.height || null,
			initFps: picks?.fps || null,
			initBitrateKbps: picks?.bitrateKbps || null,
			audioQuality: audioQuality ?? null,
			autoAdjust: picks?.autoAdjust ?? null
		}),
	/** CLI `--host-only`: the UI offers hosting only. */
	hostOnly: () => invoke<boolean>('host_only'),
	/** CLI `--connect` auto-connect target (id/ip + password + mode + app), or null. */
	autoConnectTarget: () =>
		invoke<AutoConnectTarget | null>('auto_connect_target'),
	/** Connect requests of later launches (a `--connect` shortcut while Pulsar runs). */
	takeCliConnects: () => invoke<CliConnect[]>('take_cli_connects'),
	/** A CLI connect opened a NEW session: engage the keyboard capture like a `--connect` start. */
	armCliEngage: () => invoke<void>('arm_cli_engage'),
	/** The non-kiosk CLI session ended with nothing else open: back to the tray (or quit when
	 * "Run in system tray" is off and `quitOk`). */
	cliSessionDone: (quitOk: boolean) => invoke<void>('cli_session_done', { quitOk }),
	/** Stop one remote-play session (tab) by id. */
	stopStream: (id: number) => invoke<void>('stop_stream', { id }),
	/** Whether an in-app self-update can actually replace the running binary on this platform.
	 * False on Linux when launched without FUSE (no $APPIMAGE: extract-and-run / raw dev binary),
	 * where the updater would silently rewrite a throwaway temp file instead of the deployed
	 * AppImage. Used to skip the update with a clear warning rather than no-op'ing. */
	selfUpdatePossible: () => invoke<boolean>('self_update_possible'),
	/** How a found update installs here: `inPlace` (the updater plugin), `deb`/`rpm` (Linux
	 *  package: `linuxPackageUpdate`, behind one admin prompt) or `none` (manual only). */
	updateInstallKind: () => invoke<'inPlace' | 'deb' | 'rpm' | 'none'>('update_install_kind'),
	/** Linux .deb/.rpm: download the signed package from the update channel and install it via
	 *  pkexec + apt-get/dnf/zypper (`pkg-update-progress` events while downloading). Resolves
	 *  'installed' (relaunch), 'opened' (handed to the software installer) or 'cancelled'. */
	linuxPackageUpdate: (version: string) =>
		invoke<'installed' | 'opened' | 'cancelled'>('linux_package_update', { version }),
	/** Right before `install()`: until the new build starts, a launch of the OLD exe
	 *  (Windows: the gap while the installer runs) shows "updating" and exits. */
	markUpdateInstalling: (version: string) => invoke<void>('mark_update_installing', { version }),
	/** The install didn't happen after all (error / deferred) — unblock launches. */
	clearUpdateInstalling: () => invoke<void>('clear_update_installing'),
	/** Windows: open the branded "updating" window right before the quiet install. */
	launchUpdateWindow: () => invoke<void>('launch_update_window'),
	/** Change an active session's stream resolution live (0×0 = host default). */
	setPlayResolution: (id: number, width: number, height: number) =>
		invoke<void>('set_play_resolution', { id, width, height }),
	/** Switch the host's video encoder live (the host restarts ffmpeg with it). */
	setPlayEncoder: (id: number, encoder: string) =>
		invoke<void>('set_play_encoder', { id, encoder }),
	/** Switch the video codec live (h264/h265/av1; the host restarts ffmpeg with it). */
	setPlayCodec: (id: number, codec: string) => invoke<void>('set_play_codec', { id, codec }),
	/** Change the frame rate live (0 = host default). */
	setPlayFps: (id: number, fps: number) => invoke<void>('set_play_fps', { id, fps }),
	/** Switch which HOST monitor is streamed (session menu); idx into host_displays, 0 = primary. */
	setPlayMonitor: (id: number, displayIdx: number) =>
		invoke<void>('set_play_monitor', { id, displayIdx }),
	/** Toggle Parsec-style screen adaptation: when `on`, the host switches the captured monitor
	 *  to the mode best fitting a `w×h` pane and reverts on exit (no-op on a non-Windows host). */
	setPlayAdapt: (id: number, w: number, h: number, on: boolean) =>
		invoke<void>('set_play_adapt', { id, w, h, on }),
	/** Change the target bitrate live in kbps (0 = host default; UI converts Mbit→kbps). */
	setPlayBitrate: (id: number, kbps: number) => invoke<void>('set_play_bitrate', { id, kbps }),
	/** "Otomatik ayar" on/off for a live session (off = the picks stay fixed). */
	setPlayAutoAdjust: (id: number, on: boolean) => invoke<void>('set_play_auto_adjust', { id, on }),
	/** Switch the encode quality/perf profile live (the host restarts ffmpeg with it). */
	setPlayQuality: (id: number, quality: 'latency' | 'quality') =>
		invoke<void>('set_play_quality', { id, quality }),
	/** Toggle Moonlight-style frame pacing on the native renderer (pulsar-render on
	 * Windows, Linux and macOS; client-local, no host re-encode). No-op when only the
	 * mpv fallback runs. */
	setFramePacing: (id: number, on: boolean) => invoke<void>('set_frame_pacing', { id, on }),
	/** Toggle the always-on mini stats HUD on the native renderer (persisted in ui). */
	setStatsHud: (id: number, on: boolean) => invoke<void>('set_stats_hud', { id, on }),
	setCursorLabel: (id: number, on: boolean) => invoke<void>('set_cursor_label', { id, on }),
	/** "Only watch" for this session: no input goes to the host while on. */
	setWatchOnly: (id: number, on: boolean) => invoke<void>('set_watch_only', { id, on }),
	/** Toggle the always-visible overlay-open button on the native renderer. */
	setOverlayButton: (id: number, on: boolean) => invoke<void>('set_overlay_button', { id, on }),
	/** Move the overlay-open button (egui points from the renderer's top-left) — streamed
	 * live while the hotspot is dragged; the final spot is persisted in ui. */
	setOverlayButtonPos: (id: number, x: number, y: number) =>
		invoke<void>('set_overlay_button_pos', { id, x, y }),
	/** Push a transient helper tooltip to the native renderer ('engage' = how to release,
	 * 'click' = click-to-control), drawn bottom-center for ~3 s. */
	renderHint: (id: number, kind: 'engage' | 'click') => invoke<void>('render_hint', { id, kind }),
	/** Free-text toast on the native renderer (bottom-center, ~6 s) — inbound chat
	 * surfaces here because the video occludes the webview. */
	renderToast: (id: number, text: string) => invoke<void>('render_toast', { id, text }),
	/** A chat bubble's hotspot was clicked: the next overlay open shows the Chat. */
	renderChatOpen: (id: number) => invoke<void>('render_chat_open', { id }),
	/** Path of the app log directory. */
	logDirPath: () => invoke<string>('log_dir_path'),
	/** Open the app log directory in the file manager; resolves to its path. */
	openLogDir: () => invoke<string>('open_log_dir'),
	/** The hardware report as text (English). Reads earlier probe results, starts no probe. */
	hardwareReport: () => invoke<string>('hardware_report'),
	/** Open the GitHub hardware report form in the browser. */
	openHardwareReportForm: () => invoke<void>('open_hardware_report_form'),
	/** Persistent renderer status banner (empty text clears it). */
	renderBanner: (id: number, text: string) => invoke<void>('render_banner', { id, text }),
	/** One chat line into the native overlay's Chat view ('in' = from the host,
	 * 'out' = ours — both echoed so the renderer's log is the single truth). */
	renderChat: (id: number, dir: 'in' | 'out', text: string) =>
		invoke<void>('render_chat', { id, dir, text }),
	/** Push a host directory listing to the native Files view (one-line JSON). */
	renderFs: (id: number, json: string) => invoke<void>('render_fs', { id, json }),
	/** Relay a keyboard input to the overlay's Chat composer ('t' text / 'k' named key). */
	renderKin: (id: number, kind: 't' | 'k', data: string) =>
		invoke<void>('render_kin', { id, kind, data }),
	/** Relay a NAV keypress to the overlay (the same `k <dir>` channel the pad uses) so a
	 * physical keyboard drives the menus like a controller. dir: up/down/left/right/go/escape. */
	renderNav: (id: number, dir: string) => invoke<void>('render_nav', { id, dir }),
	/** Toggle host audio transmit + host-mute live (session-menu audio options). */
	setPlayAudio: (id: number, transmit: boolean, mute: boolean) =>
		invoke<void>('set_play_audio', { id, transmit, mute }),
	/** Relative-mouse sensitivity multiplier (process-wide; 1 = unchanged). */
	setMouseSensitivity: (value: number) => invoke<void>('set_mouse_sensitivity', { value }),
	setPointerFree: (on: boolean) => invoke<void>('set_pointer_free', { on }),
	setLocalCursor: (on: boolean) => invoke<void>('set_local_cursor', { on }),
	/** Settings → "Send touchpad gestures" (process-wide). */
	setTouchpadGestures: (on: boolean) => invoke<void>('set_touchpad_gestures', { on }),
	setHostCursor: (on: boolean) => invoke<void>('set_host_cursor', { on }),
	setDs4Headset: (on: boolean) => invoke<void>('set_ds4_headset', { on }),
	/** Echo cancellation of the mic (and a Linux host's system-audio capture) on / off. */
	setEchoCancel: (on: boolean) => invoke<void>('set_echo_cancel', { on }),
	/** This computer's mic sent to the host + the output the session plays on, by device name
	 * ('' = system default). Process-wide; running sessions move within half a second. */
	setAudioDevices: (mic: string, speaker: string) =>
		invoke<void>('set_audio_devices', { mic, speaker }),
	/** The playback devices present (names), for the split set-up's per-screen output. */
	listSpeakers: () => invoke<string[]>('list_speakers'),
	/** Split: play `id` plays on `device` ('' = the usual output, '-' = its sound off). */
	/** The OS's current default output's name (what "System default" plays on). */
	defaultSpeaker: () => invoke<string | null>('default_speaker'),
	setPlaySpeaker: (id: number, device: string) => invoke<void>('set_play_speaker', { id, device }),
	/** Split: every play's own output (play id → device name or '-'). */
	playSpeakers: () => invoke<Record<string, string>>('play_speakers'),
	/** Change the session's audio quality live (a re-stream): auto/standard/high/raw. */
	setPlayAudioQuality: (id: number, quality: string) =>
		invoke<void>('set_play_audio_quality', { id, quality }),
	/** Open/close the in-session gaming overlay (Linux: ungrabs input + pauses the
	 * native mpv; Windows/macOS: no-op pause, overlay floats over the live canvas). */
	setOverlay: (id: number, open: boolean) => invoke<void>('set_overlay', { id, open }),
	/** Split mode: tell the backend which play OWNS keyboard/mouse + the unlocked
	 * controllers (AppState.focused_session). Called on pane focus so input follows
	 * the focused pane. `playId` is the session's Rust play id. */
	setActiveSession: (playId: number) => invoke<void>('set_active_session', { playId }),
	/** Split mode: tell the backend how many panes are active (AppState.split_pane_count;
	 * default 1). Used as the resident-pool reap cap so up to 4 live renderers aren't
	 * reaped as "excess". Called after every pane-count change. */
	setPaneCount: (count: number) => invoke<void>('set_pane_count', { count }),
	/** Split mode: apply a controller-lock toggle from a session overlay. `locked=true`
	 * makes only this play forward that pad; `locked=false` releases it (if this play owns
	 * the lock). Mirrors the overlay `ctrllock` "uuid,0|1" wire. */
	setControllerLock: (uuid: string, playId: number, locked: boolean) =>
		invoke<void>('set_controller_lock', { uuid, playId, locked }),
	/** Split couch-coop: lock a physical KEYBOARD/MOUSE (by its stable key from listInputDevices)
	 * to a pane's session so two players can use separate kb+mouse, or unlock it. Mirrors
	 * setControllerLock. */
	setKbmLock: (devKey: string, playId: number, locked: boolean) =>
		invoke<void>('set_kbm_lock', { devKey, playId, locked }),
	/** Split: the keyboards/mice that can be assigned per pane (stable keys). Empty = none
	 * known (macOS without Input Monitoring): they follow the selected screen. */
	listInputDevices: () => invoke<string[]>('list_input_devices'),
	/** Each `listInputDevices` key's kind ("keyboard" / "mouse"). */
	inputDeviceKinds: () => invoke<Record<string, string>>('input_device_kinds'),
	/** Split set-up device test: while on, every keyboard / mouse that sends input is reported
	 * by `onInputActivity` (its `listInputDevices` key). Re-call `true` every few seconds while
	 * the test is shown — it turns itself off 20 s after the last call; `false` stops it. */
	inputIdentify: (on: boolean) => invoke<void>('input_identify', { on }),
	/** The microphones (names), for the split set-up's per-screen microphone. */
	listMics: () => invoke<string[]>('list_mics'),
	/** Split: play `id` records `device` ('' = the usual mic, '-' = none). */
	setPlayMic: (id: number, device: string) => invoke<void>('set_play_mic', { id, device }),
	/** Split: every play's own microphone (play id → device name or '-'). */
	playMics: () => invoke<Record<string, string>>('play_mics'),
	/** Gaming split "press to join": the panes' play ids in pane order (-1 = empty pane);
	 * [] turns it off. Unassigned pads then drive nothing until A locks them to a pane. */
	setSplitJoin: (playIds: number[]) => invoke<void>('set_split_join', { playIds }),
	/** Current controller → pane locks (uuid → play id). */
	controllerLocks: () => invoke<Record<string, number>>('controller_locks'),
	/** Ask the controlled host to reverse direction (it connects back to `myId`). */
	reversePlay: (id: number, myId: string) => invoke<void>('reverse_play', { id, myId }),
	/** Control: absolute pointer motion, normalized 0..1 over the remote screen. */
	inputPointer: (id: number, x: number, y: number) =>
		invoke<void>('input_pointer', { id, x, y }),
	/** Control: mouse button (0=left, 1=right, 2=middle) press/release. */
	inputButton: (id: number, button: number, down: boolean) =>
		invoke<void>('input_button', { id, button, down }),
	/** Control: scroll delta. */
	inputScroll: (id: number, dx: number, dy: number) =>
		invoke<void>('input_scroll', { id, dx, dy }),
	/** Control: touchpad pinch — phase 0 begin / 1 update / 2 end, `scale` cumulative since
	 * begin. A real pinch for hosts that inject gestures, Ctrl + wheel for the rest. */
	inputPinch: (id: number, phase: 0 | 1 | 2, scale: number) =>
		invoke<void>('input_pinch', { id, phase, scale }),
	/** Control: keyboard evdev keycode press/release. */
	inputKey: (id: number, code: number, down: boolean) =>
		invoke<void>('input_key', { id, code, down }),
	/** Control: type a resolved Unicode character verbatim (layout-independent). Sent for
	 * printable keys with no shortcut modifier so non-US layouts + AltGr symbols land
	 * correctly on the host regardless of ITS active layout. */
	inputChar: (id: number, ch: string) => invoke<void>('input_char', { id, ch }),
	/** Control: the pen's full state (sent on every change; the host lifts it after ~1 s
	 * without one, the Rust side keeps it alive while it hovers / touches). */
	inputPen: (id: number, pen: PenSample) => invoke<void>('input_pen', { id, pen }),
	/** Control: every finger on the video (empty = all lifted), positions 0..1. */
	inputTouch: (id: number, points: TouchSample[]) => invoke<void>('input_touch', { id, points }),
	/** Control (Windows): arm the low-level keyboard hook so OS-reserved keys
	 * (Win, Alt+Tab, Ctrl+Esc, media) go to the remote and are suppressed locally.
	 * No-op on non-Windows. */
	kbdCaptureStart: (id: number, mouse = false) =>
		kbdSerial(() => invoke<void>('kbd_capture_start', { id, mouse })),
	/** Control: disarm the low-level keyboard hook (release / blur / leave combo). */
	kbdCaptureStop: (id?: number) =>
		kbdSerial(() => invoke<void>('kbd_capture_stop', id === undefined ? {} : { id })),
	/** Control (Linux native): explicit click-to-engage — the user clicked the session
	 * video (the pass-through container let the click reach the webview). `auto` = not a
	 * click (game mode's connect-time engage): engages only while Pulsar is the focused app,
	 * otherwise once it gets the focus. */
	kbdEngage: (auto = false) =>
		kbdSerial(() => (auto ? invoke<void>('kbd_engage', { auto }) : invoke<void>('kbd_engage'))),
	/** Control: whether the OS-level input capture can run here — Windows always, macOS once
	 * Pulsar has the Accessibility permission (its CGEventTap needs it), Linux false. */
	kbdOsCapture: () => invoke<boolean>('kbd_os_capture'),
	/** Control (macOS): ask for the Accessibility permission (system prompt the first time,
	 * then System Settings → Privacy & Security → Accessibility). No-op elsewhere. */
	kbdRequestPermission: () => invoke<void>('kbd_request_permission'),
	/** Control (Windows native): relay a key edge the webview saw (evdev code) to the capture's
	 * key handler — the fallback for machines where the OS keyboard hook isn't called while
	 * Pulsar's window has focus. Combos (Ctrl+Alt+Z etc.) are decided on the Rust side. */
	kbdWebKey: (code: number, down: boolean) => invoke<void>('kbd_web_key', { code, down }),
	/** Client (Linux native): position the in-app video container over the session tab's
	 * content area (viewport CSS px, plus the webview's CSS viewport size so Linux can map
	 * CSS px to GDK logical px when GTK text-scaling-factor != 1.0). Zero area hides it
	 * (inactive tab / unmount). */
	nativeViewRect: (
		id: number,
		x: number,
		y: number,
		w: number,
		h: number,
		vw?: number,
		vh?: number
	) => invoke<void>('native_view_rect', { id, x, y, w, h, vw, vh }),
	/** Client → host: push clipboard text to the remote. */
	sendClipboard: (id: number, text: string) => invoke<void>('send_clipboard', { id, text }),
	/** Client → host: send a chat line. */
	sendChat: (id: number, text: string) => invoke<void>('send_chat', { id, text }),
	/** Host → client: reply to a connected SESSION's chat (routed by session id so
	 * two panes from one client device get the reply on the right pane). */
	hostSendChat: (sid: number, text: string) => invoke<void>('host_send_chat', { sid, text }),
	/** Client: send files and folders by their full paths (dropped on a window). `dest`: the
	 * host's folder as its listing names it, '' = its folder for received files. Resolves to the
	 * transfer's id; how it goes comes as `transfer` events. */
	transferSend: (id: number, paths: string[], dest: string) => invoke<string>('transfer_send', { id, paths, dest }),
	/** Client: pick files (or folders) in the system's dialog and send them. False = cancelled. */
	transferPick: (id: number, folder: boolean, dest: string) => invoke<boolean>('transfer_pick', { id, folder, dest }),
	/** Client: send a file or folder of the panel's local side, by its HOME-relative path. */
	sendFilePath: (id: number, path: string, dest = '') => invoke<string>('send_file_path', { id, path, dest }),
	/** The copies with the device of a session, oldest first. */
	transferList: (side: TransferSide, session: number) => invoke<TransferList>('transfer_list', { side, session }),
	/** `update` and `newcopy` answer its question. */
	transferAction: (side: TransferSide, session: number, id: string, action: TransferAct) =>
		invoke<void>('transfer_action', { side, session, id, action }),
	/** The folder received files go to (its full path). */
	receivedFolder: () => invoke<string>('received_folder'),
	/** Pick another folder for received files, or go back to the usual one; resolves to the one in use. */
	pickReceivedFolder: (reset = false) => invoke<string>('pick_received_folder', { reset }),
	/** Client → host: list a host directory ("" = the host user's HOME). The reply
	 * arrives asynchronously as the `fs-entries` event (see onFsEntries). */
	fsList: (id: number, path: string) => invoke<void>('fs_list', { id, path }),
	/** Client: get a file or folder of the host by its HOME-relative path, into the local folder
	 * `into` ('' = the folder for received files). Resolves to the transfer's id. */
	fsGet: (id: number, path: string, folder = false, into = '') => invoke<string>('fs_get', { id, path, folder, into }),
	/** List a LOCAL directory for the file panel's left pane (same shape + the
	 * same HOME jail as the remote listing; "" = this user's HOME). */
	localLs: (path: string) => invoke<FsEntry[]>('local_ls', { path }),
	/** Client: start streaming the microphone to the host. */
	micStart: (id: number) => invoke<void>('mic_start', { id }),
	/** Client: stop streaming the microphone. */
	micStop: (id: number) => invoke<void>('mic_stop', { id }),
	/** Sync the "run in system tray" preference to the backend so the CloseRequested
	 * handler knows whether to hide-to-tray (enabled=true) or quit (enabled=false). */
	setTray: (enabled: boolean) => invoke<void>('set_tray', { enabled }),
	setPadWake: (enabled: boolean) => invoke<void>('set_pad_wake', { enabled }),
	/** "Keep on top" (issue #18): pin / unpin THIS window above other apps. Resolves to the
	 * applied state; rejects while the feature is off in Settings. */
	windowPinSet: (on: boolean) => invoke<boolean>('window_pin_set', { on }),
	/** Is this window pinned? (A torn-off tab window starts pinned when its source was.) */
	windowPinGet: () => invoke<boolean>('window_pin_get'),
	/** Pin the window showing play `id` (the Pulsar menu's "Keep on top" row). */
	playPinSet: (id: number, on: boolean) => invoke<boolean>('play_pin_set', { id, on }),
	/** Settings → General → "Keep on top": off releases every pinned window. */
	setWindowPinEnabled: (enabled: boolean) => invoke<void>('set_window_pin_enabled', { enabled }),
	/** Picture-in-picture (issue #18): open play `play` in a small window of its own. `session`
	 * goes there; `placeholder` is what this window keeps; `last` = where the previous PiP was
	 * left (logical x, y, w, h). Resolves to the PiP window's label. */
	pipOpen: (session: unknown, placeholder: unknown, play: number, last: number[] | null) =>
		invoke<string>('pip_open', { session, placeholder, play, last }),
	/** PiP window: give the session back to its placeholder tab (the window then closes). */
	pipReturn: (session: unknown, play: number) => invoke<void>('pip_return', { session, play }),
	/** Placeholder tab: ask the PiP window of `play` to bring it back. */
	pipRestore: (play: number) => invoke<void>('pip_restore', { play }),
	/** Placeholder tab: show the PiP window of `play`. */
	pipFocus: (play: number) => invoke<void>('pip_focus', { play }),
	/** PiP window: its session ended — close at once. */
	pipClose: () => invoke<void>('pip_close'),
	/** PiP window: its own size as asked (logical [w, h]); `user` = the user resized it by hand. */
	pipSize: (user: boolean) => invoke<number[] | null>('pip_size', { user }),
	/** PiP window: resize (logical px), keeping the screen corner it sits in. */
	pipResize: (w: number, h: number, aroundCursor = false) =>
		invoke<void>('pip_resize', { w, h, aroundCursor }),
	/** PiP window: after a drag, snap into a near corner; resolves to [x, y, w, h] (logical). */
	pipSnap: () => invoke<number[] | null>('pip_snap'),
	/** Settings → General → transparency on/off and the default opacity (%) of every window. */
	setWindowAlphaPrefs: (enabled: boolean, defaultPct: number) =>
		invoke<void>('set_window_alpha_prefs', { enabled, defaultPct }),
	/** The Pulsar menu's opacity row: the window showing play `id` → `pct` %. */
	playAlphaSet: (id: number, pct: number) => invoke<void>('play_alpha_set', { id, pct }),
	/** Settings → General → the shortcuts' keys (evdev codes; Ctrl+Shift held; 0 = off). */
	setWindowShortcuts: (pin: number, pip: number) => invoke<void>('set_window_shortcuts', { pin, pip }),
	/** Settings → General → "Small window": off brings every PiP back. */
	setPipEnabled: (enabled: boolean) => invoke<void>('set_pip_enabled', { enabled }),
	/** Linux Wayland: the desktop may ignore keep-on-top (the pin's tooltip warns). */
	windowPinMaybeIgnored: () => invoke<boolean>('window_pin_maybe_ignored'),
	/** Background controller input (Settings → General): the pad keeps driving the host
	 * while another app is focused. Off = the host gets a released pad. */
	setPadBackground: (enabled: boolean) => invoke<void>('set_pad_background', { enabled }),
	/** "Keep the screen awake" (Settings → General): how long a viewed session keeps this
	 * machine's display awake after the last input. */
	setClientAwake: (mode: ClientAwake) => invoke<void>('set_client_awake', { mode }),
	/** "Shared Pulsar for all users" (Settings → General): machine-wide identity + host. */
	sharedModeStatus: () => invoke<import('./api.types').SharedModeStatus>('shared_mode_status'),
	/** Turn the machine-wide setting on/off; the app restarts itself on success. Rejects with
	 * `SHARED_ELEVATION` when Pulsar isn't running as administrator. */
	setSharedMode: (enabled: boolean) => invoke<void>('set_shared_mode', { enabled }),
	/** Shared mode: the machine-wide saved-devices list (JSON), `null` when per-user. */
	sharedPeersGet: () => invoke<string | null>('shared_peers_get'),
	sharedPeersSet: (json: string) => invoke<void>('shared_peers_set', { json }),
	/** Settings → Security 2FA: a fresh TOTP secret + its QR for the enrollment dialog. */
	totpBegin: () => invoke<import('./api.types').TotpSetup>('totp_begin'),
	/** Saved-password / paired badges for these device targets (Devices list). */
	deviceCreds: (targets: string[]) =>
		invoke<Record<string, import('./api.types').DeviceCredInfo>>('device_creds', { targets }),
	/** The custom password saved for a device (edit dialog); "" = none. Lives in the Rust
	 * store (DPAPI-sealed on Windows), never in localStorage. */
	getDevicePassword: (target: string) => invoke<string>('get_device_password', { target }),
	/** Save a device's custom password ("" removes it); sent up front on connect. */
	setDevicePassword: (target: string, password: string) =>
		invoke<void>('set_device_password', { target, password }),
	/** Drop a device's saved password + paired flag (device removed / id changed). */
	forgetDeviceCreds: (target: string) => invoke<void>('forget_device_creds', { target }),
	/** Ask the host at `target` to trust this client (Pair). */
	pairDevice: (target: string) => invoke<import('./api.types').PairOutcome>('pair_device', { target }),
	/** Unpair: always local; `true` = the host confirmed it forgot us too. */
	unpairDevice: (target: string) => invoke<boolean>('unpair_device', { target }),
	/** Host: the clients paired with this device (Settings → Security). */
	listPairedDevices: () => invoke<import('./api.types').PairedDevice[]>('list_paired_devices'),
	/** Host: stop trusting a paired client; it is asked for a password again. */
	revokePairedDevice: (key: string) => invoke<boolean>('revoke_paired_device', { key }),
	/** Host: give a blocked paired device its control back. */
	allowPairedDevice: (key: string) => invoke<boolean>('allow_paired_device', { key }),
	/** Whether `code` is the current authenticator code for `secret` (enrollment proof). */
	totpVerify: (secret: string, code: string) => invoke<boolean>('totp_verify', { secret, code }),
	/** Two-way clipboard sync with every open session (Settings → General / session overlay). */
	setClipboardSync: (enabled: boolean) => invoke<void>('set_clipboard_sync', { enabled }),
	/** Enable/disable this device's HOST role. `serving=false` (set when the app enters
	 * gaming mode) makes the host reject every inbound connection at auth time — nobody
	 * can connect to this machine. Outbound connects + relay registration are unaffected. */
	setHostServing: (serving: boolean) => invoke<void>('set_host_serving', { serving }),
	/** Start the gilrs→webview controller-nav bridge (gaming-mode menu navigation). Emits
	 * `gamepad-nav` events (see onGamepadNav). The ONLY pad-nav path on Linux (no webview
	 * Gamepad API there) and the preferred one everywhere. */
	gamepadNavStart: () => invoke<void>('gamepad_nav_start'),
	gamepadNavStop: () => invoke<void>('gamepad_nav_stop')
};
