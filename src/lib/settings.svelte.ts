// Locally-persisted UI/host preferences — including the video encoding selection.
// (Relay + network mode live in the core Config; these display/security/general
// prefs persist here until the streaming backend consumes them.)

export type VideoCodec = 'auto' | 'h264' | 'h265' | 'av1';
export type RumbleStrength = 'off' | 'weak' | 'medium' | 'strong';
/** Session audio: auto = the highest the link carries (Raw on a LAN with room, else High). */
export type AudioQuality = 'auto' | 'standard' | 'high' | 'raw';
/** How long a viewed session keeps this machine's display awake after the last input
 * (minutes, or always / off). Rust: `keep_awake::set_client_awake`. */
export type ClientAwake = '30' | '120' | 'always' | 'off';
/** Incoming-call ringtones (synthesized in `ringtone.rs`), plus silent and a custom file. */
export const RINGTONES = ['classic', 'chime', 'pulse', 'none', 'custom'] as const;
export type Ringtone = (typeof RINGTONES)[number];

export const CLIENT_AWAKE_MODES: ClientAwake[] = ['30', '120', 'always', 'off'];
/** DualSense feature choice: auto = on, but auto-degrade may turn it off on a weak
 *  Bluetooth link; on = always on; off = off. Same tokens as the Rust `Mode`. */
export type Ds5Mode = 'auto' | 'on' | 'off';

/** DualSense passthrough settings (Settings → Kumandalar → DualSense), pushed to Rust with
 *  `set_ds5_settings` (`pulsar_core::input::ds5::degrade::Ds5Prefs`, same JSON names). */
export interface Ds5Settings {
	/** Master switch ("Use DualSense features"). Off = plain gamepad forwarding.
	 *  Applies from the next connection. */
	enabled: boolean;
	triggers: Ds5Mode;
	haptics: Ds5Mode;
	speaker: Ds5Mode;
	mic: Ds5Mode;
	leds: Ds5Mode;
	rumble: Ds5Mode;
	/** "Controller headset jack": headphones in the pad's jack get the session audio and this
	 *  device stays silent (PS5 gibi). Shed last. */
	headset: Ds5Mode;
	/** Shed `auto` features (speaker → mic → HD haptics → headset jack) while Bluetooth is weak. */
	autoDegrade: boolean;
	/** Haptics/speaker jitter buffer in ms (advanced). */
	jitterMs: number;
}

export const DS5_DEFAULTS: Ds5Settings = {
	enabled: true,
	triggers: 'auto',
	haptics: 'auto',
	speaker: 'auto',
	mic: 'auto',
	leds: 'auto',
	rumble: 'auto',
	headset: 'auto',
	autoDegrade: true,
	jitterMs: 64
};

/** The DualSense features in UI order, with their i18n label keys. `sheddable` = auto-degrade
 * can turn it off on a weak link (pulsar-core `SHED_ORDER`); the others only offer On / Off
 * (their Auto behaves as On; a stored 'auto' is shown as On). */
export const DS5_FEATURES = [
	{ key: 'triggers', label: 'ds5.triggers', sheddable: false },
	{ key: 'haptics', label: 'ds5.haptics', sheddable: true },
	{ key: 'speaker', label: 'ds5.speaker', sheddable: true },
	{ key: 'mic', label: 'ds5.mic', sheddable: true },
	{ key: 'leds', label: 'ds5.leds', sheddable: false },
	{ key: 'rumble', label: 'ds5.rumble', sheddable: false },
	{ key: 'headset', label: 'ds5.headset', sheddable: true }
] as const satisfies readonly { key: keyof Ds5Settings; label: string; sheddable: boolean }[];

/** Whether a mode button shows as selected: for a feature that is never shed, a stored
 * 'auto' is the same as 'on'. */
export function ds5ModeSelected(sheddable: boolean, value: Ds5Mode, button: Ds5Mode): boolean {
	if (sheddable) return value === button;
	return button === 'off' ? value === 'off' : value !== 'off';
}

const DS5_MODES: readonly Ds5Mode[] = ['auto', 'on', 'off'];

/** Merge a saved (possibly old or hand-edited) DualSense block over the defaults. */
export function normalizeDs5(saved: unknown): Ds5Settings {
	const out: Ds5Settings = { ...DS5_DEFAULTS };
	if (!saved || typeof saved !== 'object') return out;
	const s = saved as Record<string, unknown>;
	if (typeof s.enabled === 'boolean') out.enabled = s.enabled;
	if (typeof s.autoDegrade === 'boolean') out.autoDegrade = s.autoDegrade;
	for (const f of DS5_FEATURES) {
		const v = s[f.key];
		if (typeof v === 'string' && DS5_MODES.includes(v as Ds5Mode)) out[f.key] = v as Ds5Mode;
	}
	const j = Number(s.jitterMs);
	if (Number.isFinite(j) && j > 0) out.jitterMs = Math.min(500, Math.max(11, Math.round(j)));
	return out;
}

export type Encoder =
	| 'auto'
	| 'nvenc'
	| 'qsv'
	| 'amf'
	| 'videotoolbox'
	| 'vaapi'
	| 'rkmpp'
	| 'software';

/** One game's own stream picks: `res` 'default' / a preset / "WxH", `fps` and `bitrate`
 *  (Mbit) 0 = the global pick. */
export type GameStream = { res: string; fps: number; bitrate: number };

export interface UiSettings {
	quality: string;
	/** Legacy, unused (never applied to a stream); kept so old stores still parse. */
	res: string;
	/** Legacy, unused (never applied to a stream); kept so old stores still parse. */
	fps: number;
	/** Video bitrate limit in Mbit (0 = automatic). The adaptive controller's ceiling: it
	 *  still lowers the rate on a weak link. Picked in the session menu, applied on connect. */
	bitrate: number;
	/** "Otomatik ayar": true = the adaptive controller adapts bitrate / resolution / fps to the
	 *  link; false = the picks stay fixed (Moonlight-like; an automatic bitrate = the measured
	 *  good rate). Settings → Display and the session menu; applied live and on connect. */
	autoAdjust: boolean;
	/** "Resolution follows the window": with the resolution on Auto, a session shown smaller
	 * than the host's screen asks for a smaller stream (the host's encoder scales; its display
	 * mode never changes). Default on. */
	autoResWindow: boolean;
	/** Stream resolution picked in the session menu ('auto', a preset like '1080p', or 'WxH'),
	 *  applied on the next connect. */
	streamRes: string;
	/** Stream frame rate picked in the session menu (0 = automatic), applied on connect. */
	streamFps: number;
	/** Per-game stream picks (couch game page), keyed by `gameStreamKey(host, gameId)`; a
	 *  field at 'default' / 0 falls back to the global pick above. */
	gameStream: Record<string, GameStream>;
	codec: VideoCodec;
	/** Host-side hardware encoder. */
	encoder: Encoder;
	/** Audio quality asked of the host (Settings + session menu). */
	audioQuality: AudioQuality;
	/** Relative-mouse sensitivity (games that grabbed the mouse); 1 = the mouse's own speed. */
	mouseSens: number;
	/** Remote mode: the cursor may leave the video — leaving hands mouse + keyboard back to
	 * this PC, coming back over the video takes control again (Parsec-style, issue #3). Off =
	 * the cursor stays locked to the video until Ctrl+Alt+Z. Also in the session menu. */
	pointerFree: boolean;
	/** Remote mode: keep the local OS cursor visible at 0 ms latency while controlling
	 * (auto-hides on host PointerLock). Default off. */
	localCursor: boolean;
	/** 3 / 4-finger touchpad swipes and taps go to the host while controlling it (the host does
	 * what its own OS settings say for that gesture); this PC's own gestures are held off
	 * meanwhile where the OS allows it. Default on. */
	touchpadGestures: boolean;
	/** Remote mode: mark the host's pointer ("Host") while the person at the host uses their
	 * own mouse, and show ours separately (issue #7). Default on; also in the session menu. */
	hostCursor: boolean;
	/** Picture upscaling (client): 'off' | 'auto' (the GPU's AI upscaler, else FSR) | 'fsr' |
	 * 'ai' (NVIDIA RTX / Intel Video Super Resolution) | 'sgsr' (Snapdragon GSR; FSR off Windows).
	 * Default 'auto' (AI, else Snapdragon GSR on Qualcomm, else FSR): it only acts when the
	 * picture is scaled UP (the adaptive ladder dropped the stream below the screen's size, or a
	 * smaller host), so a full-size stream is untouched and a lowered one comes back sharp. */
	upscale: 'off' | 'auto' | 'fsr' | 'ai' | 'sgsr';
	/** Allow more than one session to the same device (same host, mode and game): a repeat
	 * connect opens another session instead of switching to the open one. Off by default. */
	duplicateSessions: boolean;
	/** "Keep on top" (issue #18): the title bar's pin and the Pulsar menu's row keep a window
	 * above other apps. On by default; off hides both and releases every pinned window. */
	windowPin: boolean;
	/** Window transparency (issue #18): a session window can be made see-through (Pulsar menu →
	 * Tools, per window). On by default; off = every window opaque. */
	opacity: boolean;
	/** The opacity (%) every session window starts with (30..100; 100 = opaque). */
	opacityDefault: number;
	/** "Small window" (picture-in-picture, issue #18): a session can go to a small window of its
	 * own while its tab stays. On by default; off brings every PiP back and hides the entries. */
	pip: boolean;
	/** Shortcuts (issue #18): Ctrl+Shift+<key> toggles keep-on-top / sends the session on screen
	 * to a small window (in a PiP window: brings it back). `KeyboardEvent.code` of the key
	 * ('KeyT'); '' = off. Caught before the host sees them, also while in control. */
	shortcutPin: string;
	shortcutPip: string;
	/** Minimizing a window sends its session on screen to a PiP. On by default. */
	pipAutoMinimize: boolean;
	/** The PiP grows while the pointer rests on it (its controls get room). On by default. */
	pipHoverGrow: boolean;
	/** How much it grows, in % of its size (125 / 150 / 200). */
	pipHoverScale: number;
	/** Where the last PiP was left (logical x, y, w, h): the next one opens there. */
	pipLast: number[] | null;
	/** Session status bar under the video (issue #5). Off by default. */
	statusBar: boolean;
	/** Which facts the status bar shows (`StatusBar.svelte` STATUS_FIELDS). */
	statusFields: string[];
	/** The Pulsar menu button lives in the status bar instead of on the video. */
	statusBarMenu: boolean;
	/** Keep the status bar in fullscreen too (off: fullscreen gives the video the whole
	 * screen, issue #10). */
	statusBarFullscreen: boolean;
	/** Quick audio toggles in the status bar (`StatusBar.svelte` STATUS_BUTTONS, issue #9). */
	statusButtons: string[];
	/** Experimental (USB; Windows, Linux, macOS): session audio plays through a cabled DS4's headset jack
	 * while headphones are in. Off by default; untested on hardware. */
	ds4Headset: boolean;
	/** Echo cancellation of the microphone against what this computer plays (the call voice and
	 * the host's session audio), and on a Linux host of the system-audio capture. On by default;
	 * off for headphones-only setups that want the untouched mic. */
	echoCancel: boolean;
	/** Client microphone sent to the host, by device name ('' = system default). Picked in the
	 * in-session menu (Audio → Microphone device); falls back to the default while unplugged. */
	micDevice: string;
	/** Client output the session audio plays on, by device name ('' = system default). Picked
	 * in the in-session menu (Audio → Audio output); falls back to the default while unplugged. */
	speakerDevice: string;
	/** Ringtone of an incoming voice call (`RINGTONES`); `custom` plays `ringtonePath`. */
	ringtone: Ringtone;
	/** The custom ringtone file (decoded natively; other formats need an installed ffmpeg). */
	ringtonePath: string;
	hdr: boolean;
	/** "HDR öner": with `hdr` (Otomatik HDR) off, offer HDR in a card while the host screen is HDR. */
	hdrSuggest: boolean;
	/** Host: screen adaptation may use a virtual monitor of the client's exact pane size (Windows, Virtual Display Driver). */
	virtualMonitor: boolean;
	unattended: boolean;
	tray: boolean;
	/** Pad Guide/PS button brings a hidden/background Pulsar forward in gaming mode. */
	padWake: boolean;
	/** Controller input reaches the host while another app is focused (Moonlight's
	 * "process gamepad input in the background"). Off by default. */
	padBackground: boolean;
	/** Keep the display awake while a session is viewed and focused, until this long after
	 * the last input (gamepad included). Also holds back an idle screen lock. Default 30 min. */
	clientAwake: ClientAwake;
	/** Two-way clipboard sync with every open session (viewed and hosted). On by default;
	 * also switchable from the session overlay. */
	clipboardSync: boolean;
	/** Show the verbose host activity log under "connected devices". */
	debug: boolean;
	/** Moonlight-style frame pacing on the Linux native renderer: buffer ~1-2 frames and
	 * present at a steady cadence to smooth network/decode jitter (slightly higher latency).
	 * Off = present newest immediately (lowest latency). */
	framePacing: boolean;
	/** Always-on mini stats HUD over the video while the overlay is closed. */
	statsHud: boolean;
	/** Parsec-style always-visible overlay-open button (Pulsar mark) over the video. */
	overlayButton: boolean;
	/** Overlay-open button position — egui POINTS from the video's top-left (the
	 * renderer draws there; the webview hotspot mirrors it as CSS px ×1.25).
	 * Drag-movable in-session; default mirrors overlay.rs BTN_POS_DEFAULT. */
	overlayBtnPos: { x: number; y: number };
	/** Feature 1: whether to forward physical controllers to the host (both remote
	 * and game mode). When false the client reads controllers locally but does not
	 * send Gamepad frames. Default true. */
	forwardControllers: boolean;
	/** Feature 3: stable ordering of controllers by gilrs uuid hex. Index = player
	 * slot (0=Player1 …). Unknown UUIDs are appended at the end. Default [] (natural
	 * gilrs enumeration order). */
	controllerOrder: string[];
	/** Per-controller emulation target keyed by gilrs uuid hex: 'auto' (resolve from
	 * detected kind), 'xbox' (Xbox 360), or 'ds4' (DualShock 4). Absent = 'auto'. */
	controllerEmulation: Record<string, 'auto' | 'xbox' | 'ds4'>;
	/** PER-CONTROLLER vibration (rumble) strength, keyed by gilrs/SDL uuid hex: the host's
	 * motor magnitudes are scaled per pad on the client (off = motors stay still, strong =
	 * full). Pushed to the SDL pad manager via `set_controller_rumble`. Absent uuid =
	 * 'medium'. */
	controllerRumble: Record<string, RumbleStrength>;
	/** DualSense headphone level per pad uuid (0-100, default 100) while the session audio
	 *  plays through the pad's headset jack ("Controller headset jack"). Set from the in-session
	 *  menu's bars (`ov set hpvol`) or here; pushed with `set_ds5_headset_volume`. */
	headsetVolume: Record<string, number>;
	/** DualSense headphone boost per pad uuid (true = the level goes up to 200 %: twice the
	 *  amplitude, soft-limited). Turning it off brings a level above 100 back to 100. Set here or
	 *  from the in-session menu's bar (`ov set hpboost`). */
	headsetBoost: Record<string, boolean>;
	/** Pulsar's own volume, 0-100 (default 100): everything Pulsar plays on this computer
	 *  (session audio, voice call, ringtone, a DualSense's headphones). Set in Settings → Audio
	 *  or the in-session menu's Audio view (`ov set mvol`); pushed with `set_master_volume`. */
	masterVolume: number;
	/** Wake a sleeping PS5 host on this LAN before connecting (its Remote Play wake credential, which the host
	 *  sends a trusted client). On by default; pushed with `set_wake_hosts`. */
	wakeHosts: boolean;
	/** Per-controller DISABLED flag keyed by uuid hex (true = off). A disabled pad isn't
	 * forwarded to the host and doesn't rumble. Absent = enabled. */
	controllerDisabled: Record<string, boolean>;
	/** Treat the DS4/DS5 touchpad as a mouse (one finger = pointer, two = scroll, press =
	 * click; Settings → Genel → Oyun kolu). Default true. */
	touchpadAsMouse: boolean;
	/** App-level personality (persisted): 'remote' = the general remote-desktop app
	 * (left sidebar, host capability); 'game' = the controller-first game-streaming
	 * shell (bottom dock, centered ID + numpad, no hosting). Toggled from the top bar;
	 * the CLI `--mode game` overrides it on launch. Default 'remote'. */
	appMode: 'remote' | 'game';
	/** Auto-install app updates (download + install + relaunch silently at idle
	 * launch). Default OFF — updates are surfaced in the chrome badge + modal and
	 * installed only on explicit user action. Kiosk (--connect) boots always
	 * auto-update unless `checkUpdates` is off. Off whenever `checkUpdates` is off. */
	autoUpdate: boolean;
	/** Look for updates on its own: at launch (3 s after an idle start), hourly while
	 * idle, and before a kiosk (--connect) session. Off = no update request at all;
	 * `autoUpdate` then counts as off too. Default ON. */
	checkUpdates: boolean;
	/** Whether GAMING mode was left in fullscreen — persisted so the app reopens
	 * fullscreen in game mode the way the user last had it (the bottom-dock button /
	 * F11 toggle writes this; restored at startup only when appMode==='game'). Scoped
	 * to game mode so a fullscreen remote session never reopens fullscreen. Default false. */
	gamingFullscreen: boolean;
	/** Gaming mode opens the couch interface (full-screen launcher for the TV and the
	 * controller: tabs on top, game art, button hints). Off = the classic gaming shell
	 * (device home + bottom dock). Default ON. */
	couchUi: boolean;
	/** Couch interface: navigation sounds (move / select / back / tab). Default ON. */
	couchSounds: boolean;
	/** Couch interface: the splash's start sound. Default ON. */
	couchStartSound: boolean;
	/** Instant replay: keep the last ~30 s of a streamed game so the couch menu can save it as a
	 *  clip (costs a keyframe every ~10 s on the stream). Off by default. */
	replay: boolean;
	/** Couch interface sounds' volume, 0-100. */
	couchSoundVolume: number;
	/** Couch interface: a short vibration on the pad being used while navigating. */
	couchRumble: 'off' | 'weak' | 'medium' | 'strong';
	/** DualSense passthrough settings. */
	ds5: Ds5Settings;
}

// Labels are brand names shown verbatim; the `auto` / `software` labels are only English
// fallbacks — the UI shows them through i18n (`codec.auto`, `enc.auto`, `enc.software`).
export const CODECS: { value: VideoCodec; label: string }[] = [
	{ value: 'auto', label: 'Automatic' },
	{ value: 'h264', label: 'H.264' },
	{ value: 'h265', label: 'H.265' },
	{ value: 'av1', label: 'AV1' }
];

export const ENCODERS: { value: Encoder; label: string }[] = [
	{ value: 'auto', label: 'Automatic (best hardware)' },
	{ value: 'nvenc', label: 'NVIDIA NVENC' },
	{ value: 'qsv', label: 'Intel QuickSync' },
	{ value: 'amf', label: 'AMD AMF' },
	{ value: 'videotoolbox', label: 'Apple VideoToolbox' },
	{ value: 'vaapi', label: 'VA-API (Linux)' },
	{ value: 'rkmpp', label: 'Rockchip MPP' },
	{ value: 'software', label: 'Software (CPU)' }
];

/** Per-platform encoder families: a platform shows ONLY its own backends (foreign
 * entries never render); availability within the family is a separate, probe-driven
 * disabled state (see `caps.svelte.ts`). `auto` + `software` exist everywhere —
 * software is the universal terminal fallback. */
const PLATFORM_ENCODERS: Record<string, Encoder[]> = {
	linux: ['auto', 'nvenc', 'vaapi', 'qsv', 'rkmpp', 'software'],
	windows: ['auto', 'nvenc', 'amf', 'qsv', 'software'],
	macos: ['auto', 'videotoolbox', 'software']
};

export function encodersForPlatform(platform: string): { value: Encoder; label: string }[] {
	const family = PLATFORM_ENCODERS[platform] ?? PLATFORM_ENCODERS.linux;
	return ENCODERS.filter((e) => family.includes(e.value));
}

const DEFAULTS: UiSettings = {
	quality: 'auto',
	res: '1440p',
	fps: 60,
	bitrate: 0,
	autoAdjust: true,
	streamRes: 'auto',
	autoResWindow: true,
	streamFps: 0,
	gameStream: {},
	codec: 'auto',
	encoder: 'auto',
	audioQuality: 'auto',
	mouseSens: 1,
	pointerFree: false,
	localCursor: false,
	touchpadGestures: true,
	hostCursor: true,
	duplicateSessions: false,
	upscale: 'auto',
	windowPin: true,
	opacity: true,
	opacityDefault: 100,
	pip: true,
	pipAutoMinimize: true,
	shortcutPin: 'KeyT',
	shortcutPip: 'KeyP',
	pipHoverGrow: true,
	pipHoverScale: 150,
	pipLast: null,
	statusBar: false,
	// The always-on stats HUD's set (codec · fps · latency · decode · bitrate).
	statusFields: ['codec', 'fps', 'latency', 'decode', 'bitrate'],
	statusBarMenu: false,
	statusButtons: ['speaker', 'mic'],
	statusBarFullscreen: false,
	ds4Headset: false,
	echoCancel: true,
	micDevice: '',
	speakerDevice: '',
	ringtone: 'classic',
	ringtonePath: '',
	hdr: false,
	hdrSuggest: true,
	virtualMonitor: false,
	unattended: true,
	tray: true,
	padWake: false,
	padBackground: false,
	clientAwake: '30',
	clipboardSync: true,
	debug: false,
	// Off by default (2026-11-08): pacing buffers ~1-2 frames — latency the maintainer would
	// rather not pay by default. On = smoother under network/decode jitter.
	framePacing: false,
	statsHud: false,
	overlayButton: true,
	overlayBtnPos: { x: 90, y: 70 },
	forwardControllers: true,
	controllerOrder: [],
	controllerEmulation: {},
	controllerRumble: {},
	headsetVolume: {},
	headsetBoost: {},
	masterVolume: 100,
	wakeHosts: true,
	controllerDisabled: {},
	touchpadAsMouse: true,
	appMode: 'remote',
	autoUpdate: false,
	checkUpdates: true,
	gamingFullscreen: false,
	couchUi: true,
	couchSounds: true,
	couchStartSound: true,
	replay: false,
	couchSoundVolume: 70,
	couchRumble: 'weak',
	ds5: DS5_DEFAULTS
};

const KEY = 'pulsar.ui.v1';
const hasLS = typeof localStorage !== 'undefined';

function load(): UiSettings {
	if (!hasLS) return { ...DEFAULTS, ds5: { ...DS5_DEFAULTS } };
	try {
		const raw = localStorage.getItem(KEY);
		if (!raw) return { ...DEFAULTS, ds5: { ...DS5_DEFAULTS } };
		const saved = JSON.parse(raw) as Partial<UiSettings> & { decoder?: string };
		delete saved.decoder; // removed: the decoder is auto-selected and shown read-only
		// 'quicksync' was the old UI value; the wire/host vocabulary is 'qsv'.
		if ((saved.encoder as string) === 'quicksync') saved.encoder = 'qsv';
		// One-time move to the new pacing default: every earlier save stored `framePacing: true`
		// (the old default) whether or not the user ever touched it, so flip it once.
		const migrated = saved as Partial<UiSettings> & { pacingOffV2?: boolean };
		if (!migrated.pacingOffV2) {
			migrated.framePacing = false;
			migrated.pacingOffV2 = true;
		}
		// One-time move to the 'auto' upscaling default (v0.26/0.27 saved 'off', the old default,
		// for everyone): an explicit FSR / AI pick stays.
		const up = migrated as Partial<UiSettings> & { upscaleAutoV1?: boolean };
		if (!up.upscaleAutoV1) {
			if (up.upscale === undefined || up.upscale === 'off') up.upscale = 'auto';
			up.upscaleAutoV1 = true;
		}
		return { ...DEFAULTS, ...migrated, ds5: normalizeDs5(migrated.ds5) };
	} catch {
		return { ...DEFAULTS, ds5: { ...DS5_DEFAULTS } };
	}
}

export const ui = $state<UiSettings>(load());

// A monotonically-rising tick bumped on every successful save. The Settings
// screen watches it (via $effect) to surface the "saved" toast — the tabs call
// saveUi() directly, so this is the only channel back up to the screen.
export const saveTick = $state({ n: 0 });

// A separate tick bumped ONLY when the CORE config (relay/unattended/avatar/audio…)
// is persisted — distinct from saveTick, which fires on every UI-only twiddle too
// (overlay-button drag, in-session stream controls). The shell (+page) re-fetches its
// config copy off THIS, so it doesn't churn IPC on UI-only saves.
export const configTick = $state({ n: 0 });

export function saveUi() {
	if (hasLS) localStorage.setItem(KEY, JSON.stringify($state.snapshot(ui)));
	saveTick.n++;
}

/**
 * The player ranking of `uuid` among the pads in `known` (the pads this app has seen),
 * in `order` (stale entries of pads never seen are skipped, as the play reader skips them
 * when it numbers the host slots); pads missing from `order` rank after it. Pure helper.
 */
export function rankAmong(order: string[], known: string[], uuid: string): number {
	const k = new Set(known);
	const ranked = order.filter((u) => k.has(u));
	for (const u of known) if (!ranked.includes(u)) ranked.push(u);
	const i = ranked.indexOf(uuid);
	return i >= 0 ? i : ranked.length;
}

/**
 * Move `uuid` one place up (`dir` = -1) or down (+1) among the pads in `known`: it swaps
 * places in `order` with the nearest such pad, so stale entries in between never eat a
 * press. Mutates `order`; false when there is nothing to swap with. Pure helper.
 */
export function moveAmong(order: string[], known: string[], uuid: string, dir: -1 | 1): boolean {
	const idx = order.indexOf(uuid);
	if (idx < 0) return false;
	const k = new Set(known);
	for (let j = idx + dir; j >= 0 && j < order.length; j += dir) {
		if (k.has(order[j])) {
			[order[idx], order[j]] = [order[j], order[idx]];
			return true;
		}
	}
	return false;
}

/**
 * The overlay's `ctrlswap i,j`: `i`/`j` are rows of the CONNECTED pads, ranked by `order`
 * (pads not in it yet are appended first). Swaps those two pads' places in `order`, leaving
 * stale entries (pads not plugged in) where they are. Mutates `order`; false when the rows
 * don't map to two pads. Used by Session.svelte. Pure helper.
 */
export function swapLivePads(order: string[], connected: string[], i: number, j: number): boolean {
	if (!Number.isFinite(i) || !Number.isFinite(j) || i === j || i < 0 || j < 0) return false;
	for (const u of connected) if (u && !order.includes(u)) order.push(u);
	const live = order.filter((u) => connected.includes(u));
	const a = live[i];
	const b = live[j];
	if (!a || !b) return false;
	const ia = order.indexOf(a);
	const ib = order.indexOf(b);
	[order[ia], order[ib]] = [order[ib], order[ia]];
	return true;
}
