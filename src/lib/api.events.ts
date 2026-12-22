// Tauri event subscriptions: side-channel messages, session activity, auth
// prompts, and the client-side play telemetry stream. Re-exported by `api.ts`.

import { isTauri, mockInputActivity } from './api.invoke';
import type { AuthPrompt, DataText, FileBegin, FileRecv, FsEntries, HostDisplay, LocalCaps, SessionEvent } from './api.types';
import type { CallState, PulsarToast } from './types';

async function listenTo<T>(event: string, cb: (e: T) => void): Promise<() => void> {
	if (!isTauri) return () => {};
	const { listen } = await import('@tauri-apps/api/event');
	return listen<T>(event, (e) => cb(e.payload));
}

/** Effect-scoped subscription collector. `listen()` resolves ASYNCHRONOUSLY, so an
 * effect teardown that races it would see nothing to unsubscribe and the listener
 * would register afterwards — permanently. `add()` parks each pending unlisten
 * (running it immediately when the scope is already disposed); return `dispose`
 * as the `$effect` cleanup. */
export function listenScope() {
	let disposed = false;
	const offs: Array<() => void> = [];
	return {
		add(...subs: Array<Promise<() => void>>) {
			for (const p of subs)
				p.then((off) => {
					if (disposed) off();
					else offs.push(off);
				});
		},
		dispose() {
			disposed = true;
			offs.forEach((off) => off());
			offs.length = 0;
		}
	};
}

/** The startup capability probe finished (every launch): platform + validated
 * encoder/decoder lists. The splash waits for this; Settings gates on it. */
export const onLocalCaps = (cb: (caps: LocalCaps) => void) => listenTo<LocalCaps>('local-caps', cb);

/** Controller-navigation snapshot from the gilrs bridge (gaming-mode menu nav). Booleans
 * fold the D-pad + left stick into directions; a/b/x = face buttons; lb/rb = bumpers. */
export type NavInput = {
	up: boolean;
	down: boolean;
	left: boolean;
	right: boolean;
	a: boolean;
	b: boolean;
	x: boolean;
	lb: boolean;
	rb: boolean;
};
/** Subscribe to the gilrs→webview controller-nav bridge (started via api.gamepadNavStart).
 * The only pad-nav input on Linux (no webview Gamepad API), preferred everywhere. */
export const onGamepadNav = (cb: (s: NavInput) => void) => listenTo<NavInput>('gamepad-nav', cb);
/** One game's large art (a console's key art, a JPEG `data:` URL), fetched in the
 * background after `listRemoteGames(target)` returned the list. */
export type GameArt = { target: string; id: string; image: string };
export const onGameArt = (cb: (a: GameArt) => void) => listenTo<GameArt>('game-art', cb);
/** The host of a game list said who it is with the list (name and/or picture data URL),
 * before any stream. */
export type GameHostIdentity = { target: string; name: string | null; avatar: string | null };
export const onGameHostIdentity = (cb: (h: GameHostIdentity) => void) =>
	listenTo<GameHostIdentity>('game-host-identity', cb);
/** Linux .deb/.rpm update download progress (bytes; total 0 = unknown). */
export const onPkgUpdateProgress = (cb: (p: { received: number; total: number }) => void) =>
	listenTo<{ received: number; total: number }>('pkg-update-progress', cb);
/** The node (re)bound its UDP socket on `go_online` — the ACTUAL port for direct
 * `ip:port` connects (Home shows it next to the local IP). */
export const onNodePort = (cb: (port: number) => void) => listenTo<number>('node-port', cb);
/** A controller's PS / Home / Guide button was pressed (always-on watcher, every platform).
 * The shell toggles gaming mode on/off when idle — entering gaming mode from remote, or
 * leaving it — but only when NOT in a session. Payload-less. */
export const onGuideToggle = (cb: () => void) => listenTo<null>('guide-toggle', () => cb());
/** The Guide/PS button woke a hidden/background Pulsar (Settings → wake with controller). */
/** Gaming split: a controller pressed A and joined a pane (`pane` = its index). */
export const onPadJoined = (cb: (e: { uuid: string; name: string; play_id: number; pane: number }) => void) =>
	listenTo<{ uuid: string; name: string; play_id: number; pane: number }>('pad-joined', cb);
export const onPadWake = (cb: () => void) => listenTo<null>('pad-wake', () => cb());
/** Detachable tabs: sessions moved INTO this window (tab_move) — the tab records. */
export const onTabAdopt = (cb: (e: [string, unknown]) => void) => listenTo<[string, unknown]>('tab-adopt', cb);
/** The session window that now owns keyboard/mouse capture (focused last). */
/** This tab window was dropped on another window's tab area: merge into it (label). */
export const onTabMergeInto = (cb: (e: [string, string]) => void) => listenTo<[string, string]>('tab-merge-into', cb);
/** A session ended for a known reason (before its `play-ended`): [play id, reason key]. */
export const onPlayError = (cb: (e: [number, string]) => void) => listenTo<[number, string]>('play-error', cb);
/** A tab dragged from another window is over this window's tab area (true) / left it. */
export const onTabDropHover = (cb: (e: [string, boolean]) => void) => listenTo<[string, boolean]>('tab-drop-hover', cb);
export const onInputWindow = (cb: (label: string) => void) => listenTo<string>('input-window', cb);
/** A keyboard / mouse sent input while `inputIdentify(true)` is on (split set-up device test).
 * `key` = its `listInputDevices` key. At most ~8 per second per device. */
export type InputActivity = { key: string; kind: 'keyboard' | 'mouse' };
export const onInputActivity = (cb: (a: InputActivity) => void): Promise<() => void> => {
	if (!isTauri) {
		mockInputActivity.add(cb);
		return Promise.resolve(() => mockInputActivity.delete(cb));
	}
	return listenTo<InputActivity>('input-activity', cb);
};
/** A controller was just connected (always-on watcher). Carries its name + battery (0..100
 * or null). The shell shows a toast when idle (not in a session). */
export const onControllerConnected = (cb: (e: { name: string; battery: number | null }) => void) =>
	listenTo<{ name: string; battery: number | null }>('controller-connected', cb);
/** The relay reissued a DIFFERENT 9-digit device ID (a relay restart that lost its
 * pubkey→id map): the displayed ID + LAN beacon rotated. Payload is the new grouped
 * ID — the Home screen must adopt it, else it keeps showing the now-unreachable old one. */
export const onNodeId = (cb: (id: string) => void) => listenTo<string>('node-id', cb);
/** Host: the relay rejected a re-registration from an already-online node because of
 * an incompatible protocol version (relay redeployed with a newer build). The node is
 * stranded and has been taken offline — the UI should set online=false and show the
 * "update required" error so the user knows to update. */
/** Shared mode: this Pulsar took (`held`) or handed over the PC's machine-wide host lease. */
export const onSharedHost = (cb: (e: { held: boolean; holder: string | null }) => void) =>
	listenTo<{ held: boolean; holder: string | null }>('shared-host', cb);
/** Host (macOS): a stream's native capture was refused for want of the Screen Recording
 * permission — the home screen shows how to grant it. */
export const onHostScreenPermission = (cb: () => void) =>
	listenTo<boolean>('host-screen-permission', () => cb());
export const onNodeVersionError = (cb: () => void) => listenTo<null>('node-version-error', () => cb());
/** Host: the one-time connect password was rotated (after a successful auth) — the
 * Home SelfCard updates instantly instead of waiting for the next poll. */
export const onSessionPassword = (cb: (pw: string) => void) =>
	listenTo<string>('session-password', cb);
/** The relay this node just registered with advertises E2E as REQUIRED (v4 relay policy).
 * Pulsar always encrypts, so this only drives a "relay forces E2E" lock indicator. */
export const onRelayE2e = (cb: (required: boolean) => void) =>
	listenTo<boolean>('relay-e2e', cb);
/** Client: a chat line arrived from the host (`peer` = play id as string). */
export const onChatMsg = (cb: (e: DataText) => void) => listenTo<DataText>('chat-msg', cb);
/** Client (Linux renderer): where the closed-state chat bubbles are, as client fractions
 * `[x, y, w, h]` of the renderer window (`id` = play id; empty = none shown). */
export const onChatBubbles = (cb: (e: { id: number; rects: [number, number, number, number][] }) => void) =>
	listenTo<{ id: number; rects: [number, number, number, number][] }>('chat-bubbles', cb);
/** A button on the renderer's in-call card (Linux hotspot): `rect` = client fractions
 * `[x, y, w, h]` of the renderer window. */
export type CallBtnSpot = { kind: 'mic' | 'hangup' | 'hdryes' | 'hdrno'; rect: [number, number, number, number] };
/** Client (Linux renderer): where the in-call card's buttons are (`id` = play id; empty = no
 * card). */
export const onCallBtns = (cb: (e: { id: number; btns: CallBtnSpot[] }) => void) =>
	listenTo<{ id: number; btns: CallBtnSpot[] }>('call-btns', cb);
/** Host: a chat line arrived from a connected client. */
/** Connections window: open this client's chat (peer key; a chat toast was clicked). */
export const onOpenChat = (cb: (peer: string) => void) => listenTo<string>('open-chat', cb);
export const onHostChat = (cb: (e: DataText) => void) => listenTo<DataText>('host-chat', cb);
/** Host: a client pushed clipboard text. */
export const onClipboardIn = (cb: (e: DataText) => void) => listenTo<DataText>('clipboard', cb);
/** Client: the host pushed clipboard text. */
export const onDataClip = (cb: (e: DataText) => void) => listenTo<DataText>('data-clip', cb);
/** Host: an inbound file transfer finished. Also fires on the CLIENT when a
 * file-manager download lands (`peer` = play id as string then). */
export const onFileRecv = (cb: (e: FileRecv) => void) => listenTo<FileRecv>('file-recv', cb);
/** Toast window: the full list of Pulsar notices whenever it changes. */
export const onToasts = (cb: (list: PulsarToast[]) => void) => listenTo<PulsarToast[]>('toasts', cb);
/** A session's voice call changed (either side; `call.rs`). */
export const onCallState = (cb: (s: CallState) => void) => listenTo<CallState>('call-state', cb);
/** Client: the host started streaming a file-manager download (FileBegin received).
 * Used to cancel the short wall-clock timeout so the concurrency slot isn't released
 * while the transfer is legitimately in flight. `peer` = play id as string. */
export const onFileBegin = (cb: (e: FileBegin) => void) => listenTo<FileBegin>('file-begin', cb);
/** Client: a host directory listing arrived for the file panel (the reply to
 * `api.fsList`; `id` = play id, `path` = the echoed HOME-relative path). */
export const onFsEntries = (cb: (e: FsEntries) => void) => listenTo<FsEntries>('fs-entries', cb);
/** A peer's identity image arrived over a session (pushed once right after it's
 * up). `peer` is the connection's peer id on the host side, or the play id as a
 * string on the client side; `dataUrl` plugs straight into an `<img src>`. */
export const onPeerAvatar = (cb: (e: { peer: string; dataUrl: string }) => void) =>
	listenTo<{ peer: string; dataUrl: string }>('peer-avatar', cb);
/** A peer's display name arrived over a session (`DataMsg::PeerName`). Same peer
 * keying as `onPeerAvatar` (host side: peer id; client side: play id as string). */
export const onPeerName = (cb: (e: { peer: string; name: string }) => void) =>
	listenTo<[string, string]>('peer-name', (p) => cb({ peer: p[0], name: p[1] }));
/** Host: the paired-devices list changed (a pairing, an unpair, a revoke or a control block). */
export const onPairedDevicesChanged = (cb: () => void) => listenTo<null>('paired-devices-changed', () => cb());
/** Host: a session's control changed, or a new session is listed (`list_connections`). */
export const onConnectionsChanged = (cb: () => void) => listenTo<null>('connections-changed', () => cb());
/** A peer pushed its OWN relay device ID (`DataMsg::PeerId`) over the session. Keyed
 * like `onPeerName` by the host-side peer map-key; lets the host show the client's id
 * instead of its `ip:port` on a direct/same-LAN connect. */
export const onPeerId = (cb: (e: { peer: string; id: string }) => void) =>
	listenTo<[string, string]>('peer-id', (p) => cb({ peer: p[0], id: p[1] }));
/** Client: host entered or left pointer lock (`DataMsg::PointerLock`). */
export const onHostPointerLock = (cb: (e: { id: number; on: boolean }) => void) =>
	listenTo<[number, boolean]>('host-pointer-lock', (p) => cb({ id: p[0], on: p[1] }));
/** Client (Windows hook): the user pressed the Ctrl+Alt+Shift leave combo while
 * the OS-level keyboard hook had focus — the UI should drop control. */
export const onKbdLeave = (cb: () => void) => listenTo<null>('kbd-leave', () => cb());
/** Client (Linux native): capture ENGAGED — the user clicked the session video and the
 * evdev grab is now live (counterpart of kbd-leave, which only disengages capture). */
export const onKbdEngaged = (cb: () => void) => listenTo<null>('kbd-engaged', () => cb());
/** Client (Linux native): capture RELEASED without ending the session (3×RightCtrl) —
 * the grab is off, the session stays alive, the next video click re-engages. */
export const onKbdReleased = (cb: () => void) => listenTo<null>('kbd-released', () => cb());
/** The USER detached control (Ctrl+Alt+Z / 3×RightCtrl) — unlike `kbd-released`, which also
 * fires on a focus-loss disengage. */
export const onKbdDetach = (cb: () => void) => listenTo<null>('kbd-detach', () => cb());
/** Client (game mode): the user pressed the Ctrl+Shift+M overlay combo — toggle the
 * in-session gaming overlay. Payload-less; the session stays alive (unlike kbd-leave). */
/** `chordHeld` (Windows hook only): the combo released control with Ctrl+Shift still down,
 * and the OS never saw them go down — the next trigger key reaches the webview bare. */
export const onOverlayToggle = (cb: (chordHeld: boolean) => void) =>
	listenTo<boolean | null>('overlay-toggle', (p) => cb(p === true));
/** Client (Linux native): the user pressed the Ctrl+Shift+F11 combo — toggle the Tauri
 * window's fullscreen state. Payload-less; the session stays alive (unlike kbd-leave). */
export const onFullscreenToggle = (cb: () => void) => listenTo<null>('fullscreen-toggle', () => cb());
/** A user shortcut (issue #18) caught by the input hook: 'pin' (keep on top) / 'pip' (small
 * window). Every window hears it; the one owning the input acts. */
export const onShortcut = (cb: (name: 'pin' | 'pip') => void) => listenTo<'pin' | 'pip'>('shortcut', cb);
/** A later launch (a `--connect` shortcut) queued a connect: fetch it with `takeCliConnects`. */
export const onCliConnect = (cb: () => void) => listenTo<null>('cli-connect', () => cb());
/** Client (Linux native overlay): the user changed a setting in the native egui overlay
 * (`pulsar-render`). Forwarded here so the existing setters apply it to the host.
 * Carries the play id — every mounted Session subscribes, so handlers must gate on it. */
export const onOverlayCmd = (cb: (id: number, field: string, val: string) => void) =>
	listenTo<[number, string, string]>('overlay-cmd', (p) => cb(p[0], p[1], p[2]));
/** Client (Linux native overlay): the user pressed "End" in the native overlay.
 * Payload is the play id (gate on it — see `onOverlayCmd`). */
export const onOverlayEnd = (cb: (id: number) => void) => listenTo<number>('overlay-end', (id) => cb(id));
/** Client (Linux native overlay): the user dismissed the native overlay (scrim click).
 * Payload is the play id (gate on it — see `onOverlayCmd`). */
export const onOverlayClose = (cb: (id: number) => void) => listenTo<number>('overlay-close', (id) => cb(id));
/** The click that closed the native overlay landed on the video beside it: take control. */
export const onOverlayControl = (cb: (id: number) => void) => listenTo<number>('overlay-control', (id) => cb(id));
/** Client (Linux native overlay): the user sent a chat line from the overlay's
 * NATIVE composer. Payload tuple (play id, text). */
export const onOverlayChat = (cb: (e: { id: number; text: string }) => void) =>
	listenTo<[number, string]>('overlay-chat', (p) => cb({ id: p[0], text: p[1] }));
/** Client (Linux native overlay): native Files view remote-pane ops — `op` is
 * 'fsls' (list dir) / 'fsget' (download) / 'fssend' (upload a LOCAL absolute path). */
export const onOverlayFs = (cb: (e: { id: number; op: string; path: string }) => void) =>
	listenTo<[number, string, string]>('overlay-fs', (p) => cb({ id: p[0], op: p[1], path: p[2] }));
/** Client (native overlay): the Files box was clicked — open the per-session
 * file-manager WINDOW (the session supplies the peer label). Payload = play id. */
export const onOverlayFiles = (cb: (id: number) => void) =>
	listenTo<number>('overlay-files', (id) => cb(id));
/** "Keep on top" (issue #18) changed for window `label` (title bar, Pulsar menu, Settings).
 * Every window hears it: compare the label with your own. */
export const onWindowPin = (cb: (label: string, on: boolean) => void) =>
	listenTo<[string, boolean]>('window-pin', (p) => cb(p[0], p[1]));
/** Picture-in-picture (issue #18): window `to` gets play `play`'s live record back from its
 * PiP window (swap the placeholder for it). Every window hears it: compare `to`. */
export const onPipReturn = (cb: (to: string, play: number, session: unknown) => void) =>
	listenTo<[string, number, unknown]>('pip-return', (p) => cb(p[0], p[1], p[2]));
/** PiP window `label`: the pointer came over it / left it (polled Rust-side). */
export const onPipHover = (cb: (label: string, on: boolean) => void) =>
	listenTo<[string, boolean]>('pip-hover', (p) => cb(p[0], p[1]));
/** Windows renderer: a press on a PiP's passive video — a click, or a drag (`drag`). */
export const onPipPress = (cb: (play: number, drag: boolean) => void) =>
	listenTo<[number, boolean]>('pip-press', (p) => cb(p[0], p[1]));
/** PiP window `label`: bring your session back (placeholder's "Bring back", setting off, Alt+F4). */
export const onPipRestore = (cb: (label: string) => void) => listenTo<string>('pip-restore', (l) => cb(l));
/** The Pulsar window lost focus — close the overlay so the focus-gated combo can't strand it. */
export const onWindowBlur = (cb: () => void) => listenTo<null>('window-blur', () => cb());
/** Client: the stream is REALLY up (first decoded frames/bitrate) — the Connecting
 * screen holds until this fires for the play id. */
export const onPlayReady = (cb: (id: number) => void) => listenTo<number>('play-ready', (e) => cb(e));
/** First frames decoded but held back while the adaptive bitrate settles ("optimizing"). */
export const onPlayOptimizing = (cb: (id: number) => void) =>
	listenTo<number>('play-optimizing', (e) => cb(e));
/** Client: a play session ended (host closed it, a network error, or we left). The UI must
 * release any input grab and drop the tab — otherwise the native path freezes on mpv's last
 * frame with the keyboard/mouse still captured (you'd be stuck). Payload is the play id. */
export const onPlayEnded = (cb: (id: number) => void) => listenTo<number>('play-ended', (e) => cb(e));
/** This machine is going into a sleep-like state (suspend, display off): the sessions it is
 * viewing are being ended (power_watch.rs). */
export const onSystemSleep = (cb: () => void) => listenTo<string>('system-sleep', () => cb());
/** …and it is back: the sessions sleep ended can be connected again. */
export const onSystemWake = (cb: () => void) => listenTo<string>('system-wake', () => cb());

/** Host: a controlling client asked to reverse direction — connect back to `id`. */
export const onReverseRequest = (cb: (e: { id: string }) => void) =>
	listenTo<{ id: string }>('reverse-request', cb);
/** Client: a real connection milestone (transport established) for the Connecting
 * screen, keyed by the target string. */
export const onConnPhase = (cb: (e: { target: string; transport: string }) => void) =>
	listenTo<{ target: string; transport: string }>('conn-phase', cb);
/** Client: the session-start bandwidth probe measured the path (kbit/s; `at_least` = every
 * train kept up, the path carries at least that) — for the Connecting screen, keyed by target. */
export const onConnProbe = (cb: (e: { target: string; kbps: number; at_least: boolean }) => void) =>
	listenTo<{ target: string; kbps: number; at_least: boolean }>('conn-probe', cb);
/** Client: round-trip time (ms) for a play session, from keepalive ping/pong, and how much
 * the recent round trips vary (`jitter`, ms). */
/** A microphone's live level while its meter runs (`api.micMeter`): 0..1, -1 = it failed to open. */
/** Library import progress (`scan_libraries`): phase 'steam' | 'epic' | 'gog' | 'xbox' | 'other' | 'done'. */
export type LibraryScanProgress = { phase: string; done: number; total: number };
export const onLibraryScan = (cb: (e: LibraryScanProgress) => void) => listenTo<LibraryScanProgress>('library-scan', cb);
export const onMicLevel = (cb: (e: { name: string; level: number }) => void) =>
	listenTo<{ name: string; level: number }>('mic-level', cb);
export const onPlayRtt = (cb: (e: { id: number; rtt: number; jitter?: number }) => void) =>
	listenTo<{ id: number; rtt: number; jitter?: number }>('play-rtt', cb);
/** Client: a short stream notice for a session WITHOUT the native renderer (which shows it as
 * its own toast) — e.g. "the link can't carry the picked resolution/fps, a lighter one is used". */
export const onPlayNotice = (cb: (e: { id: number; text: string }) => void) =>
	listenTo<{ id: number; text: string }>('play-notice', cb);
/** Client: the host's encode summary (e.g. "NVENC · 1080p · 60fps") for a session. */
export const onPlayStats = (cb: (e: { id: number; label: string }) => void) =>
	listenTo<{ id: number; label: string }>('host-stats', cb);
/** Client: the native renderer's ACTUAL decoder ("play-decoder", read-only display) —
 * payload tuple (play id, ffmpeg decoder name, 'hw' | 'sw' | 'na'). */
export const onPlayDecoder = (cb: (e: { id: number; name: string; hw: string }) => void) =>
	listenTo<[number, string, string]>('play-decoder', (p) => cb({ id: p[0], name: p[1], hw: p[2] }));
/** Client: the STREAM's pixel size (first frame / live res switch) — the session window
 * adopts the host's aspect ratio from this. Payload tuple (play id, width, height). */
/** Client: the host's monitor list changed mid-session (a monitor plugged in / removed, a
 * mode change) — payload tuple (play id, fresh list). Refreshes the monitor picker. */
export const onHostDisplays = (cb: (e: { id: number; displays: HostDisplay[] }) => void) =>
	listenTo<[number, HostDisplay[]]>('host-displays', (p) => cb({ id: p[0], displays: p[1] }));
/** Client: the host streams another monitor than the client asked for (Linux Wayland host:
 * the person there picked it in the screen-share dialog) — payload tuple (play id, host
 * monitor idx). The monitor picker moves its selection there. */
export const onHostDisplayStreamed = (cb: (e: { id: number; idx: number }) => void) =>
	listenTo<[number, number]>('host-display-streamed', (p) => cb({ id: p[0], idx: p[1] }));
/** Client: the person at the host is on their own mouse (`active`), remote mode (issue #7). */
export const onHostPointer = (cb: (e: { id: number; active: boolean }) => void) =>
	listenTo<[number, boolean]>('host-pointer', (p) => cb({ id: p[0], active: p[1] }));
export const onPlayDims = (cb: (e: { id: number; w: number; h: number }) => void) =>
	listenTo<[number, number, number]>('play-dims', (p) => cb({ id: p[0], w: p[1], h: p[2] }));
/** Client: real video stats from mpv (single-surface + native --wid renderer): fps,
 * dropped frames, Mbps, and decode/output latency in ms (`decodeMs`). */
export const onPlayVStats = (
	cb: (e: { id: number; fps: number; drops: number; mbps: number; decodeMs: number }) => void
) =>
	listenTo<{ id: number; fps: number; drops: number; mbps: number; decodeMs: number }>(
		'play-vstats',
		cb
	);

/** Subscribe to host-side session activity (connect/launch/stream/disconnect). */
export async function onSessionEvent(cb: (e: SessionEvent) => void): Promise<() => void> {
	if (!isTauri) return () => {};
	const { listen } = await import('@tauri-apps/api/event');
	return listen<SessionEvent>('session', (e) => cb(e.payload));
}

/** Subscribe to host password requests (client side). */
export async function onAuthPrompt(cb: (e: AuthPrompt) => void): Promise<() => void> {
	if (!isTauri) return () => {};
	const { listen } = await import('@tauri-apps/api/event');
	return listen<AuthPrompt>('auth-prompt', (e) => cb(e.payload));
}
