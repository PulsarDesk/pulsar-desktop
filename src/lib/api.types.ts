// Shared types for the SvelteKit ↔ Rust core (pulsar-core) bridge. Pure type
// definitions, re-exported by `api.ts` so importers are unaffected.

/** A game a launcher installed (`scan_libraries`); `key` = `steam:570`, `xbox:<family>`, `gog:…`. */
export interface FoundGame {
	key: string;
	store: 'steam' | 'epic' | 'gog' | 'xbox' | 'ubisoft' | 'ea' | 'battlenet' | 'riot' | 'lutris';
	title: string;
	type: 'program';
	path: string;
	args: string;
	image: string;
}

export interface ScannedApp {
	name: string;
	path: string;
}

export interface GameInfo {
	id: string;
	title: string;
	kind: string;
	/** Optional cover image (data: URL or http URL): a user cover, the Steam logo, or a
	 * live host-desktop thumbnail for the built-in `desktop` entry. Empty/absent = icon. */
	image?: string;
}

/** A Pulsar device auto-discovered on the local network (multicast beacon). */
export interface LanDevice {
	/** Grouped relay id (e.g. `482 913 056`), or empty if the peer is relay-less. */
	id: string;
	/** Whether `id` can be used to connect via the normal flow. */
	has_id: boolean;
	name: string;
	/** `ip:port` the peer announced. */
	addr: string;
	/** `windows` / `linux` / `macos`. */
	platform: string;
}

/** Result of starting a remote-play session. */
export interface PlayInfo {
	/** Play/tab id — used to address input + stop for this session. */
	id: number;
	/** How the link was made. */
	transport: string;
	/** Loopback WebSocket port the webview opens to receive the RTP video. */
	ws_port: number;
	/** True if the host is this same machine — control is disabled (feedback loop). */
	local: boolean;
	/** True when a native renderer is in use (no webview video canvas). */
	native: boolean;
	/** True when the Linux single-surface renderer is active (video in a GLArea behind
	 * this webview); the session screen must be transparent to show it through. */
	embedded: boolean;
	/** The HOST's validated stream caps: codecs + encoder backends it can really emit
	 * (QueryStreamCaps). Empty = unknown (old host / timeout) — no menu gating then. */
	host_codecs: string[];
	host_encoders: string[];
	/** The host's streamable monitors (primary at index 0). The session menu lists
	 * these so the user can pick which screen to view. Empty = no picker. */
	host_displays: HostDisplay[];
	/** This client's own decodable codecs (startup probe). */
	client_codecs: string[];
}

/** One capture-able host window (Phase 2b co-op "Pencere" capture). `hwnd` is the
 * per-OS window id the host echoes back as the capture target: the Win32 HWND on a
 * Windows host, the X window id on Linux X11, the `CGWindowID` on macOS, and on a
 * Wayland host the single [`PORTAL_PICK`] entry (the person at the host picks the window
 * in the portal dialog). `title` is the caption shown to the user in the picker. */
export interface WindowInfo {
	hwnd: number;
	title: string;
}

/** The `hwnd` of a Wayland host's only window entry: "let the host pick in the portal
 * dialog". Not a real window — every pane that streams it shows its OWN window, so it is
 * never treated as "already used by pane N". */
export const PORTAL_PICK = -1;

/** One host monitor advertised by QueryStreamCaps. `idx` is what `setPlayMonitor`
 * echoes back (0 = primary); `name` is human-facing; `width`/`height` are pixels. */
export interface HostDisplay {
	idx: number;
	name: string;
	width: number;
	height: number;
	primary: boolean;
}

/** Everything a split pane can stream from one host (`list_remote_sources`): its games,
 * its open app windows (stream only that window) and its monitors. */
export interface RemoteSources {
	games: GameInfo[];
	windows: WindowInfo[];
	displays: HostDisplay[];
}

/** A side-channel text message: `peer` is the host-side peer id, or (for client
 * events) the play id as a string. */
export interface DataText {
	peer: string;
	text: string;
}

/** Host: files from a client arrived (`ok`, in `folder`) or did not (`file-recv` event). */
export interface FileRecv {
	peer: string;
	name: string;
	ok: boolean;
	folder: string;
}

/** Which role this device has in the session a copy belongs to; the session id is the play id
 * or the `sid`. */
export type TransferSide = 'play' | 'host';
export type TransferAct = 'pause' | 'resume' | 'cancel' | 'update' | 'newcopy' | 'show' | 'remove';

/** A copy of files and folders between the two devices (`pulsar_core::transfer::Status`). */
export interface Transfer {
	id: string;
	peer: string;
	outgoing: boolean;
	name: string;
	state: 'waiting' | 'running' | 'paused' | 'failed' | 'done';
	/** Why it is paused or failed: `xfer.r.<reason>`. */
	reason?: string;
	/** It waits, because these folders exist at the target: does it update them, or make new ones?
	 * `answer_here`: this device started it, so its user is asked. */
	question: { folders: string[]; answer_here: boolean } | null;
	files: number;
	bytes: number;
	/** null while the sender still counts. */
	files_total: number | null;
	bytes_total: number | null;
	bytes_per_s: number;
	/** The file being copied. */
	current: string;
	/** Files left out: the first ones, and how many there are. */
	problems: { path: string; reason: string; /** What is wrong with the file there: `xfer.o.<obstacle>`. */ obstacle?: string }[];
	problem_count: number;
	/** Symbolic links, which are not copied. */
	links: number;
	/** Where it was saved here. */
	path: string | null;
	/** False: sent to an old Pulsar, which never tells whether it arrived. */
	confirmed: boolean;
}

export interface TransferList {
	/** The other side runs an older Pulsar that takes single files only. */
	old: boolean;
	items: Transfer[];
}

/** The `transfer` event: `sessions` are the live ones with that device. */
export interface TransferEvent {
	side: TransferSide;
	sessions: number[];
	item: Transfer;
}

/** One entry of a directory listing (file manager). Same JSON shape for the
 * remote (`fs-entries` event) and local (`local_ls`) sides. */
export interface FsEntry {
	name: string;
	dir: boolean;
	/** Byte size for files; 0 for directories. */
	size: number;
	/** True only for a notice line the host puts in: the trailing marker of a large
	 * directory cut to fit the wire budget ("… N daha"), or why it lists nothing (this
	 * client has no control: the text of `files.noControl` in English).  A sentinel
	 * entry must be rendered as inert text — it is not a real file and has no
	 * downloadable content.  Absent on older hosts → treated as false. */
	sentinel?: boolean;
}

/** A host directory listing for the file panel (the `fs-entries` event):
 * the play id it belongs to, the echoed HOME-relative path, and its entries
 * (dirs first, alphabetical; empty = rejected/unreadable path). */
export interface FsEntries {
	id: number;
	path: string;
	entries: FsEntry[];
}

export interface SessionEvent {
	kind: string;
	peer: string;
	/** The SESSION id (the host's `active`/`incoming` map key): the connections window
	 * keys rows by sid so one client device can hold several concurrent sessions
	 * (couch co-op / split panes); `peer` groups them. 0 for pre-accept events. */
	sid: number;
	detail: string;
}

/** A host is asking this client for a password — show a prompt and reply via
 * `api.submitPassword(req, …)`. */
export interface AuthPrompt {
	req: number;
	peer: string;
	/** `password` = the host's one-time / connect password; `totp` = the host has 2FA on and
	 * wants the 6-digit authenticator code (after the password step). */
	kind: 'password' | 'totp';
	/** The previous answer was wrong. */
	retry: boolean;
}

/** Settings → Security 2FA enrollment (`totp_begin`). */
export interface TotpSetup {
	/** Base32 secret — saved to `Config.totp_secret` once a code verifies it. */
	secret: string;
	/** The same in 4-character groups, for typing into an app by hand. */
	secretGrouped: string;
	uri: string;
	/** Inline SVG QR of `uri`. */
	qrSvg: string;
}

/** Startup-probed local capabilities (the `local-caps` event / `local_caps` command). */
export interface LocalCaps {
	platform: 'linux' | 'windows' | 'macos';
	encoders: { id: string; backend: 'native' | 'ffmpeg' | 'gst'; codecs: string[] }[];
	decoders: { codec: string; ok: boolean; name: string; hw: boolean; tier: string }[];
}

/** Per-device credential badges (`device_creds`): a saved password / paired with it. */
/** `shared_mode_status` — Settings → General → "Shared Pulsar for all users". */
export interface SharedModeStatus {
	/** The setting exists on this OS (Windows only). */
	supported: boolean;
	/** The machine-wide setting (what the toggle shows). */
	enabled: boolean;
	/** This process runs in shared mode (differs from `enabled` until a restart). */
	active: boolean;
	/** Shared mode is on but this Pulsar is not elevated, so it can't use the shared files. */
	noAccess: boolean;
	elevated: boolean;
	/** This Pulsar holds the machine-wide host lease (it is the PC's host). */
	held: boolean;
	/** Windows user whose session hosts right now (another Pulsar holds the lease). */
	holder: string | null;
	/** Linux/macOS: "elevated" = admin-group member; the toggle asks for the system password. */
	unix?: boolean;
}

export interface DeviceCredInfo {
	hasPassword: boolean;
	paired: boolean;
}

/** `pair_device` result. `reason`: "" on success, "denied" (host user said no / password
 * refused), "timeout", "unsupported" (old host). */
export interface PairOutcome {
	paired: boolean;
	reason: string;
}

/** A client this HOST trusts (Settings → Security → Paired devices). */
export interface PairedDevice {
	/** Hex public key — what `revoke_paired_device` takes. */
	key: string;
	/** Short grouped fingerprint for display. */
	fingerprint: string;
	name: string;
	id: string;
	pairedAt: number;
	lastSeen: number;
	/** Its control is blocked until the host user allows it. */
	blocked: boolean;
	/** False: it unpaired itself, only its block is left. */
	paired: boolean;
}

/** One pen sample for `inputPen` (PointerEvent `pointerType === 'pen'`). Positions are
 * 0..1 over the video; tilt in degrees (-90..90), twist 0..359, pressure 0..1. */
export type PenSample = {
	x: number;
	y: number;
	pressure: number;
	tiltX: number;
	tiltY: number;
	twist: number;
	inRange: boolean;
	contact: boolean;
	eraser: boolean;
	barrel: boolean;
};

/** One finger for `inputTouch`: the PointerEvent's `pointerId`, position 0..1 over the video. */
export type TouchSample = { id: number; x: number; y: number; pressure: number };
