<script lang="ts" module>
	// Which play currently OWNS the global keyboard/mouse capture (kbdhook is one
	// per app, last call wins). On a tab switch the effect re-run order across
	// sibling Session components isn't guaranteed, so a deactivating tab must not
	// disarm a capture another tab just re-armed — only the recorded owner may stop.
	let captureOwner = -1;
	// One kbd-leave event ends ONE session. Every Session listens to the same global event;
	// ending the active tab activates the next one synchronously, so a later listener in the
	// same dispatch saw `active` turn true and ended its session too (one Ctrl+Shift+Q closed
	// every tab). The first handler claims the event; the rest within the window ignore it.
	let lastLeaveAt = -Infinity;
	const LEAVE_DEDUPE_MS = 400;
</script>

<script lang="ts">
	import VideoStatus from './Session/VideoStatus.svelte';
	import StatusBar, { STATUS_BAR_H } from './Session/StatusBar.svelte';
	import { caps } from '#lib/caps.svelte.js';
	import DropCover from '#lib/DropCover.svelte';
	import { SessionMedia } from './Session/media.svelte';
	import {
		api,
		onKbdLeave,
		onKbdEngaged,
		onKbdReleased,
		onKbdDetach,
		onOverlayToggle,
		onOverlayCmd,
		onOverlayEnd,
		onOverlayClose,
		onOverlayControl,
		onOverlayChat,
		onOverlayFs,
		onOverlayFiles,
		onFsEntries,
		onFileDrop,
		onHostPointerLock,
		onPeerAvatar,
		onPeerName,
		onChatMsg,
		onCallState,
		onChatBubbles,
		onCallBtns,
		onPlayDims,
		onHostPointer,
		onHostDisplayStreamed,
		onPlayEnded
	} from '#lib/api.js';
	import { listenScope } from '#lib/api.events.js';
	import { setPeerIdentity } from '#lib/peers.svelte.js';
	import { SessionInput } from './Session/input.svelte';
	import { evdevCode } from '#lib/keymap.js';
	import { SessionControls } from './Session/controls.svelte';
	import { autoResFor } from './Session/autoRes';
	import { SessionSideChannels } from './Session/sidechannels.svelte';
	import { SessionUi } from './Session/ui.svelte';
	import { ui, saveUi, swapLivePads, type AudioQuality, type Encoder, type VideoCodec } from '#lib/settings.svelte.js';
	import { t } from '#lib/i18n.svelte.js';

	type Target = { name: string; id: string };
	type Props = {
		playId: number;
		target: Target;
		mode: 'remote' | 'game';
		conn: 'direct' | 'relay';
		wsPort?: number;
		selfId?: string;
		native?: boolean;
		embedded?: boolean;
		/** Host's validated stream caps (QueryStreamCaps) — gate the menu options. */
		hostCodecs?: string[];
		hostEncoders?: string[];
		/** Host's streamable monitors (primary first); the session menu's screen picker. */
		hostDisplays?: import('#lib/api.types.js').HostDisplay[];
		fullscreen?: boolean;
		/** True while this is the ACTIVE tab. Inactive session tabs stay mounted (just
		 * CSS-hidden), so the GLOBAL keyboard/mouse capture and the payload-less combo
		 * events (kbd-leave / overlay-toggle / kbd-engaged…) must only be owned/handled
		 * by the visible tab — otherwise one combo ends/changes EVERY open session. */
		active?: boolean;
		/** Split mode: this session is one pane of a tiled grid (not a fullscreen tab). In
		 * split, `active` means THIS is the FOCUSED pane; non-focused panes stay live (no
		 * rect-zeroing / data-occluded) and the embedded --wid container path is forced so
		 * the renderers compose side-by-side. */
		split?: boolean;
		/** Split mode: clicking this pane's video focuses the pane (routes input to it). */
		onPaneFocus?: () => void;
		/** This session streams ONE host window (the pane's "app" pick), not a monitor. In
		 * split mode the host then fits that window to this pane's shape (and restores it). */
		windowCapture?: boolean;
		/** A shell modal (e.g. the SplitPicker) is open ON TOP — hide this pane's native render
		 * window (which on Linux composites OVER the webview, hiding the modal) while true. */
		occludeNative?: boolean;
		/** Gaming split: "press A to join this pane" (shown on the renderer banner). */
		joinPrompt?: string;
		onToggleFullscreen: () => void;
		onEnd?: () => void;
		/** The session moved here from another window (a dragged tab): it's already running,
		 * so the connect-time auto-engage must not fire again. */
		adopted?: boolean;
		/** Shown in a picture-in-picture window (issue #18): no status bar, and hovering the
		 * video never takes control (a click does). */
		pip?: boolean;
		/** Pulsar menu → "Small window" (`ov set pip on|off`): open / leave the PiP window. */
		onPip?: (on: boolean) => void;
		/** The view is temporarily resized (a PiP grown on hover): resolution-follows-window
		 * keeps its last pick meanwhile. */
		resHold?: boolean;
	};
	let {
		playId,
		target,
		mode,
		conn,
		wsPort = 0,
		selfId = '',
		native = false,
		embedded = false,
		hostCodecs = [],
		hostEncoders = [],
		hostDisplays = [],
		fullscreen = false,
		active = true,
		split = false,
		onPaneFocus,
		windowCapture = false,
		occludeNative = false,
		joinPrompt = '',
		onToggleFullscreen,
		onEnd = () => {},
		adopted = false,
		pip = false,
		onPip,
		resHold = false
	}: Props = $props();

	// Reverse direction: ask the host to connect back to us so roles swap.
	// The host connects back to us and the roles swap — so THIS session ends: left running, the
	// new host (us) streams a screen that shows the old stream (a picture-in-picture loop the
	// bitrate never settles on). A beat later, so the request reaches the host first.
	function reverse() {
		if (playId < 0 || !selfId) return;
		api.reversePlay(playId, selfId.replace(/\s/g, ''))
			.then(() =>
				setTimeout(() => {
					onEnd();
					// We are the host now: get Pulsar out of the way so the other side sees this
					// screen, not our app (to the tray, or the taskbar without one).
					void import('@tauri-apps/api/window')
						.then(({ getCurrentWindow }) => {
							const w = getCurrentWindow();
							return ui.tray ? w.hide() : w.minimize();
						})
						.catch(() => {});
				}, 1000)
			)
			.catch(() => {});
	}

	const connLabel = $derived(conn === 'relay' ? 'Relay' : 'P2P');

	// Status bar under the video (Settings → Display). Not in split panes or the Linux
	// single-surface mode (the video there is not positioned over `.screen`), and in fullscreen
	// only when asked to (fullscreen gives the video the whole screen, issue #10). Hidden there,
	// its menu button goes back onto the video (`ovbtnShown`).
	// Split panes get one each (under their own video). Only the Linux single-surface mode has
	// none (its video isn't positioned over `.screen`; split never uses it).
	const showBar = $derived(
		!pip && ui.statusBar && !(embedded && !split) && (!fullscreen || ui.statusBarFullscreen)
	);
	// The menu button sits in the bar → hide the one the renderer draws on the video (the
	// saved overlay-button setting itself is untouched). Pushed on change only; the initial
	// state rides the renderer's one-shot seed in controls.svelte.ts.
	const ovbtnShown = $derived(ui.overlayButton && !(showBar && ui.statusBarMenu));
	let ovbtnSent: boolean | null = null;
	$effect(() => {
		const want = ovbtnShown;
		if (!native || playId < 0) return;
		if (ovbtnSent === null) {
			ovbtnSent = ui.overlayButton; // what the seed applied
		}
		if (want === ovbtnSent) return;
		ovbtnSent = want;
		api.setOverlayButton(playId, want).catch(() => {});
	});

	let canvas: HTMLCanvasElement;
	// The video + audio + live-stats engine (canvas WebSocket sink, mpv vstats, RTT/host
	// summary, the 1s fps/stall timer). Owns all the streaming metric state + derivations;
	// see Session/media.svelte.ts. Created at component init so its effects scope to + tear
	// down with this component. Inputs are getters so the effects re-run exactly as before.
	const media = new SessionMedia(
		{
			playId: () => playId,
			wsPort: () => wsPort,
			native: () => native,
			embedded: () => embedded,
			// `controls` is declared just below; this getter is only read later from the 1 s
			// stall timer (after init), so the lazy reference is safe and lets the stall
			// detector suppress itself while a codec/encoder/resolution switch is in flight.
			switching: () => controls.switching
		},
		() => canvas
	);

	// The host's ACTIVE codec+encoder (its Stats push) — shown faintly under the
	// selectors so the request vs. reality is always visible.
	const activeInfo = $derived(
		media.hostCodec && media.hostEncoder ? `${media.hostCodec} · ${media.hostEncoder}` : ''
	);

	// How the video fills the viewport (AnyDesk-style): fit (keep aspect),
	// stretch (fill, may distort), or original (1:1 native pixels).
	let fitMode = $state<'fit' | 'stretch' | 'original'>('fit');
	// Show local cursor (Settings → Display): keeps the local OS cursor visible alongside the
	// host's cursor in Remote Desktop mode (helpful on high-latency / relayed links), auto-hiding
	// when a game locks the pointer.
	let pointerLocked = $state(false);
	// A lock belongs to one play: a reconnect (new playId) starts unlocked, else a session
	// that dropped while a game held the pointer would keep the local cursor hidden.
	$effect.pre(() => {
		void playId;
		pointerLocked = false;
	});
	const useLocalCursor = $derived(ui.localCursor && mode === 'remote' && !pointerLocked);
	// Host-stream control state + live setters (resolution/fps/bitrate/quality/pacing/audio +
	// codec/encoder). See Session/controls.svelte.ts. Created at component init so its
	// persisted frame-pacing one-shot effect scopes to the component. (The decoder is
	// auto-selected by the renderer and shown read-only.)
	const controls = new SessionControls({
		playId: () => playId,
		native: () => native,
		mode: () => mode
	});

	// Native renderer: video is in the native render window, so skip the webview canvas/WS
	// path entirely. ARM the capture watcher now, but it starts DISENGAGED (click-to-engage):
	// the devices are only grabbed once the user clicks the session video — never
	// automatically at session start, so a broken/erroring session can't trap the keyboard.
	// Gated on `active`: kbdhook::enable is GLOBAL (last call wins), so only the visible
	// tab may own it — capture re-arms on tab activation and stops on deactivation.
	// Game mode's connect-time auto-engage already happened (plain let: not reactive).
	// svelte-ignore state_referenced_locally
	let autoEngaged = adopted;
	// Whether this tab was the visible one when its stream came up (null = not up yet). A
	// session that connected in the background (another tab was in front) must NOT grab
	// input the first time the user switches to its tab — switching tabs never engages.
	let activeAtConnect: boolean | null = null;
	$effect(() => {
		if (!native || playId < 0) return;
		const isActive = active;
		if (activeAtConnect === null) activeAtConnect = isActive;
		if (!isActive) return;
		captureOwner = playId;
		// true = also capture mouse. Game mode = Moonlight/Parsec-style "control immediately
			// on connect": engage right after the watcher is armed (remote stays click-to-engage
			// so a manual remote connect never grabs the local desktop unasked).
			// Only at CONNECT, in the tab that was in front: coming back from the Home tab or
			// switching to another tab re-arms the watcher but stays disengaged until the user
			// clicks the video again.
			const autoEngage = mode === 'game' && activeAtConnect && !autoEngaged;
			autoEngaged = true;
			api.kbdCaptureStart(playId, true)
				// auto: only if Pulsar is focused right now — a session started while the user is
				// in another app engages when they come back to Pulsar, not before.
				.then(() => (autoEngage ? api.kbdEngage(true) : undefined))
				.catch(() => {});
		// macOS: is the event tap allowed (Accessibility)? Asked again whenever Pulsar gets the
		// focus back — the user may have just granted it in System Settings; the capture is then
		// re-armed so the tap starts for this session.
		const id = playId;
		const checkMac = () =>
			api
				.kbdOsCapture()
				.then((ok) => {
					const was = macCapture;
					macCapture = ok;
					if (ok && !was && captureOwner === id) {
						// Granted mid-session: hand control from the canvas path to the tap.
						if (input.controlling) input.stopControl();
						api.kbdCaptureStart(id, true).catch(() => {});
					}
				})
				.catch(() => {});
		if (isMac) {
			checkMac();
			window.addEventListener('focus', checkMac);
		}
		return () => {
			if (isMac) window.removeEventListener('focus', checkMac);
			if (captureOwner !== playId) return; // another tab re-armed it for itself
			captureOwner = -1;
			// With this session's id: another window may own the capture by now.
			api.kbdCaptureStop(playId).catch(() => {});
		};
	});

	// The HOST's pushed identity (image + display name): shown in the session menu
	// AND cached against the target id so recents/LAN/devices keep the face+name.
	/** Where the renderer's closed-state chat bubbles are (client fractions; Linux only). */
	let chatBubbles = $state<[number, number, number, number][]>([]);
	/** Where the renderer's in-call card buttons are (client fractions; Linux only). */
	let callBtns = $state<{ kind: 'mic' | 'hangup' | 'hdryes' | 'hdrno'; rect: [number, number, number, number] }[]>([]);
	let peerAvatar = $state('');
	let peerName = $state('');
	// The last call-state for this session was 'active' (its end turns the mic switch off).
	let callWasActive = false;
	const displayTarget = $derived(peerName ? { name: peerName, id: target.id } : target);
	$effect(() => {
		const scope = listenScope();
		scope.add(
			onPeerAvatar((e) => {
				if (e.peer !== String(playId)) return;
				peerAvatar = e.dataUrl;
				setPeerIdentity(target.id, { avatar: e.dataUrl });
			}),
			onPeerName((e) => {
				if (e.peer !== String(playId)) return;
				peerName = e.name;
				setPeerIdentity(target.id, { name: e.name });
			}),
			// Voice call (call.rs turns the mic on for the call and off after it): keep the mic
			// switch (status bar, menu) in step.
			onCallState((c) => {
				if (c.side !== 'client' || c.id !== playId) return;
				if (c.phase === 'active') sidechan.micOn = true;
				else if (callWasActive) sidechan.micOn = false;
				callWasActive = c.phase === 'active';
			}),
			// Inbound chat: surface as a renderer toast (visible while the overlay is
			// closed) AND into the overlay's native Chat log.
			onChatMsg((e) => {
				if (e.peer !== String(playId) || !native) return;
				const who = peerName || target.name;
				api.renderToast(playId, `${who}: ${e.text}`).catch(() => {});
				api.renderChat(playId, 'in', e.text).catch(() => {});
			}),
			// Linux: the renderer's closed-state chat bubbles (the video container is input
			// pass-through there, so the webview puts click hotspots over them).
			onChatBubbles((e) => {
				if (e.id !== playId) return;
				chatBubbles = e.rects;
			}),
			// Linux: the in-call card's mic switch / hang-up, the same way.
			onCallBtns((e) => {
				if (e.id !== playId) return;
				callBtns = e.btns;
			})
		);
		return scope.dispose;
	});

	// Video diagnostics → the native renderer's persistent banner. The webview sits UNDER
	// the video surface on the native path, so VideoStatus's DOM overlays are invisible
	// there; the renderer is the only place the viewer can read why the screen is black.
	$effect(() => {
		if (!native) return;
		const text = media.videoErr
			? media.videoErr
			: media.stalled
				? media.mbps > 0
					? t('session.noDecode')
					: t('session.streamStopped')
				: joinPrompt;
		api.renderBanner(playId, text).catch(() => {});
	});

	// The person at the host is on their own mouse (issue #7): the canvas path (Linux/macOS)
	// shows the local cursor meanwhile, next to the host's marked one. Falls back to off if the
	// idle message is lost.
	let hostBusy = $state(false);
	$effect(() => {
		if (playId < 0 || mode !== 'remote') {
			hostBusy = false;
			return;
		}
		let idle: ReturnType<typeof setTimeout> | undefined;
		const scope = listenScope();
		scope.add(
			onHostPointer((e) => {
				if (e.id !== playId) return;
				hostBusy = e.active && ui.hostCursor;
				clearTimeout(idle);
				if (hostBusy) idle = setTimeout(() => (hostBusy = false), 2000);
			})
		);
		return () => {
			clearTimeout(idle);
			scope.dispose();
		};
	});

	// The host streams another monitor than this menu asked for (Wayland host: the person
	// there chose it in the screen-share dialog): show that one as selected.
	$effect(() => {
		if (playId < 0) return;
		const scope = listenScope();
		scope.add(
			onHostDisplayStreamed((e) => {
				if (e.id === playId) controls.streamDisplay = e.idx;
			})
		);
		return () => scope.dispose();
	});

	// Live engage state of the native capture (drives the status hint): a video click
	// engages (kbd-engaged), the release combo (Ctrl+Alt+Z / 3×RightCtrl) or focus loss
	// disengages. Each edge also pushes a transient helper tooltip onto the renderer
	// (bottom-center): "how to release" on engage, "click to control" on release.
	let nativeEngaged = $state(false);
	$effect(() => {
		const scope = listenScope();
		// Payload-less edges from the GLOBAL capture — only the active tab owns it.
		scope.add(
			onKbdEngaged(() => {
				if (!active) return;
				nativeEngaged = true;
				if (native && playId >= 0) api.renderHint(playId, 'engage').catch(() => {});
			}),
			onKbdReleased(() => {
				if (!active) return;
				nativeEngaged = false;
				// Always sent (even while the overlay is open): the renderer also derives the
				// CURSOR visibility from this edge, not just the tooltip.
				if (native && playId >= 0) api.renderHint(playId, 'click').catch(() => {});
			}),
			// Only an explicit user detach drops the canvas control (cursor back, pointer
			// unconfined) — a transient focus-loss release must keep the confinement.
			onKbdDetach(() => {
				if (active) input.detach();
			})
		);
		return scope.dispose;
	});

	// In-app native video: on Linux/Windows the renderer is embedded in a pass-through
	// container/child window the Rust side positions over THIS screen's rect; on macOS
	// pulsar-render owns a borderless panel that tracks this rect (viewrect in points,
	// cross-process NSView embedding is impossible). Either way the video renders inside
	// the session tab (chrome/tabs stay visible) instead of covering the window. Report
	// the rect on layout/resize; the tab going inactive (display:none) yields a 0×0 rect
	// → container unmaps. Cleanup reports 0×0 so an unmounted tab never leaves video up.
	// Split mode forces the embedded per-pane `--wid` container path (rect-positioned over
	// the grid cell) and NEVER the single fullscreen GtkGLArea surface — 4 renderers must
	// compose side-by-side, so `embedded` (the single-surface mode) is treated as off here.
	const useEmbedded = $derived(embedded && !split);
	let screenEl = $state<HTMLDivElement | null>(null);
	$effect(() => {
		const el = screenEl;
		// Track the fullscreen prop: while the native video is up the webview is
		// render-suspended (data-occluded), and WebKitGTK then starves the
		// ResizeObserver — a fullscreen toggle resized the window but the video
		// container KEPT its old rect (small video with bars in fullscreen, an
		// oversized one back in windowed). Re-running this effect on the toggle
		// (plus the window resize listener + settle-delayed reports below) pushes
		// the fresh rect without relying on RO delivery.
		void fullscreen;
		if (!native || useEmbedded || playId < 0 || !el) return;
		// A shell modal (the SplitPicker) is open ON TOP. On Linux the native --wid render window
		// composites OVER the webview, so it would hide the modal. Unmap it (0×0) while occluded;
		// reading `occludeNative` makes this effect re-run + re-report the real rect when it closes.
		if (occludeNative) {
			api.nativeViewRect(playId, 0, 0, 0, 0).catch(() => {});
			return;
		}
		const report = () => {
			const r = el.getBoundingClientRect();
			api
				.nativeViewRect(
					playId,
					Math.round(r.x),
					Math.round(r.y),
					Math.round(r.width),
					Math.round(r.height),
					Math.round(window.innerWidth),
					Math.round(window.innerHeight)
				)
				.catch(() => {});
		};
		const ro = new ResizeObserver(report);
		ro.observe(el);
		window.addEventListener('resize', report);
		report();
		// The OS fullscreen transition lands a few frames later than the prop flip;
		// re-measure after it settles (and once more for slow WMs/animations).
		const t1 = setTimeout(report, 120);
		const t2 = setTimeout(report, 450);
		return () => {
			clearTimeout(t1);
			clearTimeout(t2);
			ro.disconnect();
			window.removeEventListener('resize', report);
		};
	});
	// "Resolution follows the window" (Settings → Display, default on): a view smaller than the
	// host screen asks for a smaller stream (autoRes.ts; the encoder scales, the host display
	// mode stays). Only with resolution on Auto (a picked size wins), not in split (panes have
	// their own sizes), not with screen adaptation (it already fits the host to the view), not
	// while a PiP is grown on hover. Settled for 1.5 s before asking: each ask restarts the
	// host's encoder. Turning it off (or a condition ending) goes back to the host's size.
	let autoResSent: [number, number] = [0, 0];
	$effect(() => {
		const el = screenEl;
		const on =
			ui.autoResWindow &&
			native &&
			!split &&
			controls.streamRes === 'auto' &&
			!controls.streamAdapt &&
			playId >= 0;
		const host = hostDisplays[controls.streamDisplay] ?? hostDisplays[0];
		const hostW = host?.width ?? 0;
		const hostH = host?.height ?? 0;
		if (resHold) return;
		if (!on || !el) {
			if (autoResSent[0] !== 0 && playId >= 0 && controls.streamRes === 'auto' && !controls.streamAdapt) {
				autoResSent = [0, 0];
				controls.setAutoRes(0, 0);
			}
			return;
		}
		let timer: ReturnType<typeof setTimeout> | undefined;
		const send = () => {
			const r = el.getBoundingClientRect();
			const dpr = window.devicePixelRatio || 1;
			const want = autoResFor(Math.round(r.width * dpr), Math.round(r.height * dpr), hostW, hostH);
			if (want[0] === autoResSent[0] && want[1] === autoResSent[1]) return;
			autoResSent = want;
			controls.setAutoRes(want[0], want[1]);
		};
		const schedule = () => {
			clearTimeout(timer);
			timer = setTimeout(send, 1500);
		};
		const ro = new ResizeObserver(schedule);
		ro.observe(el);
		schedule();
		return () => {
			clearTimeout(timer);
			ro.disconnect();
		};
	});
	// Split pane streaming ONE host window: ask the host to fit that window to this pane's shape
	// (screen adaptation's per-window form — the host restores the window when the session ends).
	// Sent once the pane's size settles, and again only when it changes noticeably (a layout
	// reshape), since every send is a capture restart on the host.
	let fitSent: [number, number] | null = null;
	$effect(() => {
		const el = screenEl;
		if (!split || !windowCapture || playId < 0 || !el) return;
		let timer: ReturnType<typeof setTimeout> | undefined;
		const send = () => {
			const r = el.getBoundingClientRect();
			const dpr = window.devicePixelRatio || 1;
			const w = Math.round(r.width * dpr);
			const h = Math.round(r.height * dpr);
			if (w < 64 || h < 64) return;
			if (fitSent && Math.abs(w - fitSent[0]) / fitSent[0] < 0.04 && Math.abs(h - fitSent[1]) / fitSent[1] < 0.04) return;
			fitSent = [w, h];
			controls.setAdapt(true, w, h);
		};
		const schedule = () => {
			clearTimeout(timer);
			timer = setTimeout(send, 700);
		};
		const ro = new ResizeObserver(schedule);
		ro.observe(el);
		schedule();
		return () => {
			clearTimeout(timer);
			ro.disconnect();
		};
	});
	// The 0×0 "unmap" report lives in its OWN effect (no `fullscreen` dependency):
	// the reporter above re-runs on every fullscreen toggle, and unmapping the
	// container from ITS cleanup blanked the video for a frame on each toggle.
	$effect(() => {
		if (!native || useEmbedded || playId < 0) return;
		return () => {
			api.nativeViewRect(playId, 0, 0, 0, 0).catch(() => {});
		};
	});

	// Overlay-open button hotspot: position + drag. The renderer draws the button at
	// ui.overlayBtnPos (egui POINTS); the hotspot mirrors it in CSS px (pt × 1.25,
	// the renderer's fixed pixels-per-point; -1.5 centers the 48px hotspot over the
	// 45px visual). Dragging streams `ovbtnpos` to the renderer live and persists the
	// final spot; a press that never crosses the threshold stays a click (toggle).
	const BTN_PPP = 1.25;
	const BTN_HOT = 48; // hotspot square, CSS px
	const btnCss = $derived({
		x: (ui.overlayBtnPos?.x ?? 90) * BTN_PPP - 1.5,
		y: (ui.overlayBtnPos?.y ?? 70) * BTN_PPP - 1.5
	});
	let btnDrag: { px: number; py: number; ox: number; oy: number; moved: boolean } | null = null;
	let btnPosPushed = 0;
	function pushBtnPos(x: number, y: number) {
		// Live stream, rAF-throttled (pointermove can fire >120 Hz).
		const now = performance.now();
		if (now - btnPosPushed < 16) return;
		btnPosPushed = now;
		if (playId >= 0) api.setOverlayButtonPos(playId, x, y).catch(() => {});
	}
	function onBtnDown(e: PointerEvent) {
		e.stopPropagation();
		btnDrag = { px: e.clientX, py: e.clientY, ox: btnCss.x, oy: btnCss.y, moved: false };
		(e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
	}
	function onBtnMove(e: PointerEvent) {
		if (!btnDrag) return;
		const dx = e.clientX - btnDrag.px;
		const dy = e.clientY - btnDrag.py;
		if (!btnDrag.moved && Math.abs(dx) < 4 && Math.abs(dy) < 4) return;
		btnDrag.moved = true;
		// Clamp inside the video area (.screen — same rect the renderer container fills).
		const r = screenEl?.getBoundingClientRect();
		const maxX = Math.max(0, (r?.width ?? window.innerWidth) - BTN_HOT);
		const maxY = Math.max(0, (r?.height ?? window.innerHeight) - BTN_HOT);
		const cx = Math.min(maxX, Math.max(0, btnDrag.ox + dx));
		const cy = Math.min(maxY, Math.max(0, btnDrag.oy + dy));
		const pt = { x: (cx + 1.5) / BTN_PPP, y: (cy + 1.5) / BTN_PPP };
		ui.overlayBtnPos = pt; // reactive: the hotspot follows
		pushBtnPos(pt.x, pt.y);
	}
	function onBtnUp(e: PointerEvent) {
		if (!btnDrag) return;
		const wasDrag = btnDrag.moved;
		btnDrag = null;
		try {
			(e.currentTarget as HTMLElement).releasePointerCapture(e.pointerId);
		} catch {
			/* already released */
		}
		if (wasDrag) {
			// Persist + make sure the renderer has the FINAL spot (the throttle may
			// have eaten the last move).
			saveUi();
			const p = ui.overlayBtnPos;
			if (playId >= 0) api.setOverlayButtonPos(playId, p.x, p.y).catch(() => {});
		} else {
			dock.toggleOverlay();
		}
	}
	// Cancelled pointer (touch gesture takeover / capture loss): no pointerup follows, so
	// clear the drag here — otherwise the next plain HOVER over the hotspot keeps dragging
	// the button with no press. Finalize a real drag (persist + final renderer pos), but
	// never toggle the overlay from a cancel.
	function onBtnCancel(e: PointerEvent) {
		if (!btnDrag) return;
		const wasDrag = btnDrag.moved;
		btnDrag = null;
		try {
			(e.currentTarget as HTMLElement).releasePointerCapture(e.pointerId);
		} catch {
			/* already released */
		}
		if (wasDrag) {
			saveUi();
			const p = ui.overlayBtnPos;
			if (playId >= 0) api.setOverlayButtonPos(playId, p.x, p.y).catch(() => {});
		}
	}

	// Click-to-engage: the container is input pass-through, so clicks on the video land
	// HERE. Capture phase on the whole screen — in native mode everything under the video
	// is occluded anyway, so any click in the session area means "take control".
	function onScreenDown(e: PointerEvent) {
		// The overlay-button hotspot opens the overlay; it must never count as the
		// click-to-engage opt-in.
		if ((e.target as HTMLElement | null)?.closest?.('.ovbtn-hotspot')) return;
		// Split mode: a click anywhere in this pane focuses it (routes keyboard/mouse +
		// unlocked controllers here) before the engage/pointer handling below.
		onPaneFocus?.();
		// GAME mode only: engage the evdev grab (relative mouselook) on the click. REMOTE mode
		// drives control through the canvas VNC path (input.onDown → absolute pointer + buttons)
		// instead — the grab is fragile (needs its capture thread up) and useless for a phone
		// host, and its relative motion never reached hosts where the grab didn't engage.
		if (native && mode === 'game' && !nativeEngaged) {
			api.kbdEngage().catch(() => {});
			// Start the host cursor where the user clicked: map the click into the video
			// rect (normalized 0..1) and send it as one absolute move before the relative
			// capture takes over — so control begins at the clicked spot, not wherever the
			// host pointer happened to be.
			const el = screenEl;
			if (el && playId >= 0) {
				const r = el.getBoundingClientRect();
				if (r.width > 0 && r.height > 0) {
					const nx = Math.min(1, Math.max(0, (e.clientX - r.x) / r.width));
					const ny = Math.min(1, Math.max(0, (e.clientY - r.y) / r.height));
					api.inputPointer(playId, nx, ny).catch(() => {});
				}
			}
		}
	}

	// Size the windowed session to the HOST's aspect ratio on the first decoded frame
	// (`play-dims` from the native renderer): keep the current window width, set the
	// height so the video area matches the stream's w:h exactly (16:9 host → 16:9
	// video, 4:3 → 4:3). Re-fires when the host's ORIENTATION flips (portrait↔landscape) —
	// e.g. a phone host rotating mid-session re-encodes at swapped dims, and the window
	// should follow so the video isn't stuck letterboxed in the old shape. Skipped in
	// fullscreen/maximized (and for minor AR jitter — only a portrait↔landscape flip re-sizes).
	// Live decoded stream dimensions (from `play-dims`), used by the input engine to map the
	// cursor over the real video rect (letterbox-aware).
	let streamW = $state(0);
	let streamH = $state(0);
	let sizedToHost = false;
	let sizedLandscape: boolean | null = null;
	$effect(() => {
		if (!native || playId < 0) return;
		const scope = listenScope();
		scope.add(onPlayDims(async (e) => {
			if (e.id !== playId || e.w <= 0 || e.h <= 0) return;
			// Track the live stream dims so the input engine maps the cursor over the ACTUAL
			// video letterbox rect (a portrait phone in a wider window is pillarboxed — mapping
			// over the whole canvas would over-scale one axis). Always updated, even fullscreen.
			if (streamW !== e.w || streamH !== e.h) {
				console.warn(`[session] stream dims ${e.w}x${e.h} (input letterbox mapping active)`);
			}
			streamW = e.w;
			streamH = e.h;
			// A picture-in-picture window keeps the size it was given / the user gave it.
			if (fullscreen || pip) return;
			const landscape = e.w >= e.h;
			// First frame, or an orientation flip → (re)size; otherwise leave the window alone
			// so the user's manual resize sticks.
			if (sizedToHost && sizedLandscape === landscape) return;
			sizedToHost = true;
			sizedLandscape = landscape;
			try {
				const { getCurrentWindow } = await import('@tauri-apps/api/window');
				const { LogicalSize } = await import('@tauri-apps/api/dpi');
				const win = getCurrentWindow();
				if ((await win.isFullscreen()) || (await win.isMaximized())) return;
				// Chrome = everything around the video area (titlebar + tabs).
				const chrome = Math.max(
					0,
					window.innerHeight - (screenEl?.getBoundingClientRect().height ?? window.innerHeight)
				);
				let w = window.innerWidth;
				let h = Math.round(chrome + (w * e.h) / e.w);
				const maxH = Math.round((window.screen?.availHeight ?? 1080) * 0.92);
				if (h > maxH) {
					h = maxH;
					w = Math.round(((h - chrome) * e.w) / e.h);
				}
				await win.setSize(new LogicalSize(w, h));
			} catch {
				/* not in Tauri / no window control — keep the current size */
			}
		}));
		return scope.dispose;
	});

	// Single-surface (Linux): the rkmpp video is a GtkGLArea BEHIND this webview, so the
	// whole page must be transparent over the video — flag <html> so the app frame
	// (`.window`) goes transparent and the GLArea shows through. Chrome/dock stay opaque.
	$effect(() => {
		if (typeof document === 'undefined') return;
		document.documentElement.toggleAttribute('data-embedded', useEmbedded);
		return () => document.documentElement.removeAttribute('data-embedded');
	});

	// macOS: the OS-level capture (kbdhook/mac.rs, a CGEventTap) runs once Pulsar has the
	// Accessibility permission. Then it owns control like Windows' hook does (Cmd+Tab etc. reach
	// the host, click-to-engage happens in the tap); without it the canvas path stays in charge.
	const isMac = typeof navigator !== 'undefined' && /Macintosh|Mac OS X/i.test(navigator.userAgent);
	let macCapture = $state(false);

	// Remote-control input engine (the `controlling` flag, absolute-positioning pointer/key
	// forwarding, the rAF pump). See Session/input.svelte.ts. Created at component init so its
	// effect scopes to + tears down with this component; inputs are getters so it tracks them.
	const input = new SessionInput({
		playId: () => playId,
		wsPort: () => wsPort,
		canvas: () => canvas,
		mode: () => mode,
		native: () => native,
		streamW: () => streamW,
		streamH: () => streamH,
		fitMode: () => fitMode,
		// Windows (and macOS with its event tap) do the free cursor in the native capture
		// (kbdhook/imp.rs, pulsar-macinput); this is the canvas path — remote mode only.
		pointerFree: () => ui.pointerFree && mode === 'remote' && caps.v?.platform !== 'windows',
		hoverBlocked: () => pip || dock.overlayOpen || media.stalled,
		osCapture: () => isMac && macCapture,
		osEngaged: () => nativeEngaged
	});
	function stopControl() {
		input.stopControl();
	}

	// Side channels — clipboard, file transfer, two-way chat, microphone (remote-desktop only).
	const openFiles = () => api.openFilesWindow(playId, displayTarget.name).catch(() => {});
	// Files dropped on the picture go to the host's folder for received files; the Files window
	// shows how it goes. In a split only the focused pane takes them.
	let dropping = $state(false);
	$effect(() => {
		if (!active || playId < 0) return;
		const id = playId;
		let off: (() => void) | undefined;
		let gone = false;
		void onFileDrop((kind, paths) => {
			dropping = kind === 'over';
			if (kind !== 'drop' || !paths.length) return;
			api
				.transferSend(id, paths, '')
				.then(openFiles)
				.catch((e) => {
					sidechan.flash(String(e));
					api.renderToast(id, String(e)).catch(() => {});
				});
		}).then((u) => (gone ? u() : (off = u)));
		return () => {
			gone = true;
			dropping = false;
			off?.();
		};
	});

	// Owns the chat/clipboard/mic state + the inbound-events effect; the active menu body
	// (`panel`) lives here too (chat is a side channel). See Session/sidechannels.svelte.ts.
	const sidechan = new SessionSideChannels({
		playId: () => playId,
		menuOpen: () => dock.menuOpen
	});

	// Floating-menu + game-overlay UI controller (dock open/floating-drag, the Ctrl+Shift+M
	// overlay's debounced open/close, Escape-to-close). See Session/ui.svelte.ts. Cross-cutting
	// actions are passed as callbacks (release control, end the tab, fullscreen, reset panel).
	// Take control of this session the way a click on its video does (see onScreenDown): the
	// OS-level capture on Windows native, on macOS with the Accessibility permission and in game
	// mode, the canvas path otherwise. Used when
	// the Pulsar menu closes by the combo that opened it, or by a click on the video beside it.
	// The picture-in-picture window's own controls (issue #18) drive these from outside.
	export function pipTakeControl() {
		takeControl();
	}
	export function pipToggleMenu() {
		dock.toggleOverlay();
	}
	export function pipToggleSpeaker() {
		controls.toggleTransmit();
	}
	export function pipSpeakerOn(): boolean {
		return controls.transmitAudio;
	}
	/** The host's monitors and the one streamed (the PiP bar's monitor picker). */
	export function pipMonitors(): { list: import('#lib/api.types.js').HostDisplay[]; current: number } {
		return { list: hostDisplays, current: controls.streamDisplay };
	}
	export function pipSetMonitor(idx: number) {
		controls.setMonitor(idx);
	}
	/** Keyboard/mouse are captured for the host (the OS hook engaged, or the canvas controls). */
	export function pipEngaged(): boolean {
		return nativeEngaged || input.controlling;
	}

	function takeControl() {
		if (!active || playId < 0) return;
		if (native && (isWindows || macCapture || mode === 'game')) {
			if (!nativeEngaged) api.kbdEngage().catch(() => {});
		} else {
			input.startControl();
		}
	}
	const dock = new SessionUi({
		playId: () => playId,
		stopControl,
		takeControl,
		onEnd: () => onEnd(),
		onToggleFullscreen: () => onToggleFullscreen(),
		resetPanel: () => (sidechan.panel = 'menu')
	});

	// Windows native: relay the webview's own key events to the capture's key handler. On some
	// machines the OS keyboard hook is never called while Pulsar's window has focus (the mouse
	// hook still is), so the keys only ever reach THIS webview — without the relay nothing was
	// typed on the host and Ctrl+Alt+Z / Ctrl+Shift+M were dead. Where the hook works it
	// swallows these keys first (engaged: all of them; disengaged: the combo triggers), so the
	// webview never sees them and nothing is sent twice. Rust decides engaged vs. combo vs. drop.
	//
	// It runs while the Pulsar menu is open too: the menu released control, so Rust drops plain
	// keys, but the combos must still fire (the menu opened on Ctrl+Shift+M and a second press
	// did nothing — the relay was off, and nothing else carries the key on these machines) and
	// the modifiers' up-strokes must still be seen.
	const isWindows = typeof navigator !== 'undefined' && /Windows/i.test(navigator.userAgent);
	// Until this time (ms) the Ctrl+Shift of the combo that opened the menu count as held. They
	// went down while control was engaged, where the keys never reach the OS: its key state
	// says "up" and the next M arrives here as a bare "m" (Rust keeps them the same way, see
	// `keep_chord`). Ends at the first real Ctrl / Shift edge.
	let chordHeldUntil = 0;
	$effect(() => {
		if (!isWindows || !native || playId < 0 || !active) return;
		if (typeof window === 'undefined') return;
		const relay = (e: KeyboardEvent, down: boolean) => {
			if (input.controlling) return; // the VNC-style path already forwards these
			const modifier = /^(Control|Shift|Alt)(Left|Right)$/.test(e.code);
			if (modifier && !e.code.startsWith('Alt')) chordHeldUntil = 0;
			const el = e.target as HTMLElement | null;
			const editable =
				!!el && (el.isContentEditable || /^(input|textarea|select)$/i.test(el.tagName));
			// Disengaged typing in a field stays local (Rust would ignore it anyway). The
			// modifiers still go: Rust tracks them for the combos, and a missed up-stroke
			// would leave one latched there.
			if (!nativeEngaged && editable && !modifier) return;
			const code = evdevCode(e.code);
			if (!code) return;
			const chord = (e.ctrlKey && e.shiftKey) || Date.now() < chordHeldUntil;
			const combo =
				(chord && /^(KeyM|KeyQ|F11)$/.test(e.code)) ||
				(e.ctrlKey && e.altKey && e.code === 'KeyZ');
			if (nativeEngaged || combo) {
				// The key acts on the host (or is a Pulsar combo) — not on this webview.
				e.preventDefault();
				e.stopImmediatePropagation();
			}
			api.kbdWebKey(code, down).catch(() => {});
		};
		const kd = (e: KeyboardEvent) => relay(e, true);
		const ku = (e: KeyboardEvent) => relay(e, false);
		window.addEventListener('keydown', kd, true);
		window.addEventListener('keyup', ku, true);
		return () => {
			window.removeEventListener('keydown', kd, true);
			window.removeEventListener('keyup', ku, true);
		};
	});

	// Keyboard relay for the overlay's NATIVE Chat composer: while the overlay is
	// open the evdev grab is suspended, so keys land in this (focused) webview —
	// pipe them to the renderer (its child window can't take X focus without
	// killing the focus-gated combos). Shortcuts (Ctrl/Alt/Meta chords) pass through.
	$effect(() => {
		if (!native || playId < 0 || typeof window === 'undefined' || !dock.overlayOpen) return;
		const navDirs: Record<string, string> = {
			ArrowUp: 'up',
			ArrowDown: 'down',
			ArrowLeft: 'left',
			ArrowRight: 'right',
			Escape: 'escape'
		};
		// Text-editing keys for the composer, with their modifiers: Ctrl+Backspace deletes a
		// word, Ctrl+←/→ jumps one, Shift selects, Home/End/Delete, Ctrl+A (⌥/⌘ on macOS).
		const editKeys: Record<string, string> = {
			Backspace: 'backspace',
			Delete: 'delete',
			ArrowLeft: 'left',
			ArrowRight: 'right',
			Home: 'home',
			End: 'end'
		};
		const onKey = (e: KeyboardEvent) => {
			// One typed character (an emoji is 2 UTF-16 units, so count code points). AltGr is
			// reported as Ctrl+Alt on Windows: AltGr+Q = '@' on a Turkish keyboard (also # $ { [ ] }
			// \ | ~ €) is text, not a shortcut — it used to be dropped as a Ctrl/Alt chord.
			const typed = [...e.key].length === 1;
			// (A chord like Ctrl+Alt+Z reports the plain letter, so a plain letter/digit with
			// Alt is a shortcut; on macOS Option+key yields the special character itself.)
			const altGr =
				e.getModifierState?.('AltGraph') ||
				(e.altKey && !e.metaKey && !/^[a-z0-9]$/i.test(e.key));
			if (typed && altGr) {
				api.renderKin(playId, 't', e.key).catch(() => {});
				e.preventDefault();
				e.stopPropagation();
				return;
			}
			const mods = (e.ctrlKey ? 'ctrl+' : '') + (e.altKey ? 'alt+' : '') + (e.metaKey ? 'meta+' : '');
			const edit =
				editKeys[e.key] ?? ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'a' ? 'a' : undefined);
			// Plain ←/→ stay on the nav channel and plain Backspace on its own path (below).
			const plain = !mods && !e.shiftKey && (edit === 'left' || edit === 'right' || edit === 'backspace');
			if (edit && !plain) {
				api.renderKin(playId, 'k', mods + (e.shiftKey ? 'shift+' : '') + edit).catch(() => {});
				e.preventDefault();
				e.stopPropagation();
				return;
			}
			if (e.ctrlKey || e.altKey || e.metaKey) return;
			const dir = navDirs[e.key];
			if (dir) {
				// Arrows / Escape drive the overlay nav on the SAME `k <dir>` channel the pad
				// uses → keyboard navigates the menus (up/down/left/right) like a controller.
				api.renderNav(playId, dir).catch(() => {});
			} else if (e.key === 'Enter') {
				// Enter both activates the focused nav item (non-chat views) AND sends the
				// chat composer (chat view) — each view consumes only its own channel.
				api.renderNav(playId, 'go').catch(() => {});
				api.renderKin(playId, 'k', 'enter').catch(() => {});
			} else if (typed) {
				api.renderKin(playId, 't', e.key).catch(() => {});
			} else if (e.key === 'Backspace') {
				api.renderKin(playId, 'k', 'backspace').catch(() => {});
			} else {
				return;
			}
			e.preventDefault();
			e.stopPropagation();
		};
		// Ctrl+V: the paste lands here (the keydown above lets the chord through) → the composer.
		const onPaste = (e: ClipboardEvent) => {
			const text = e.clipboardData?.getData('text/plain')?.replace(/\s*\r?\n\s*/g, ' ');
			if (!text) return;
			api.renderKin(playId, 't', text).catch(() => {});
			e.preventDefault();
		};
		window.addEventListener('keydown', onKey, true);
		window.addEventListener('paste', onPaste, true);
		return () => {
			window.removeEventListener('keydown', onKey, true);
			window.removeEventListener('paste', onPaste, true);
		};
	});

	// Auto-fade the in-control hint after a couple of seconds (Parsec-style); it
	// reappears each time control is (re-)taken.
	let hintFade = $state(false);
	$effect(() => {
		if (!input.controlling) {
			hintFade = false;
			return;
		}
		// Free cursor: control taken by hovering again — no hint flash on every pass.
		hintFade = input.quietHint;
		if (hintFade) return;
		const tmr = setTimeout(() => (hintFade = true), 2500);
		return () => clearTimeout(tmr);
	});

	// The OS-level keyboard hook / evdev capture saw the LEAVE combo (Ctrl+Shift+Q — the
	// webview never gets those keys while capture suppresses them). Native: END the
	// session (the user's exit combo); webview: just drop the canvas control. Releasing
	// control WITHOUT ending is 3×RightCtrl → kbd-released (handled above). Payload-less
	// global event: only the active tab may act, or one combo would end every session.
	$effect(() => {
		const scope = listenScope();
		scope.add(
			onKbdLeave(() => {
				if (!active) return;
				const now = performance.now();
				if (now - lastLeaveAt < LEAVE_DEDUPE_MS) return;
				lastLeaveAt = now;
				if (native) onEnd();
				else stopControl();
			})
		);
		return scope.dispose;
	});

	// Host closed the session (or a network error) — the hold-loop emits `play-ended`. Release
	// the input grab and end the tab so the native path doesn't freeze on mpv's last frame with
	// the keyboard/mouse still captured (you'd be stuck needing an SSH kill). kbdCaptureStop is
	// called directly (not via stopControl) so it ungrabs regardless of the `controlling` flag.
	$effect(() => {
		const scope = listenScope();
		scope.add(
			onPlayEnded((eid) => {
				if (eid !== playId) return;
				// Only the capture owner disarms — a BACKGROUND tab's death must not
				// drop the active tab's grab.
				if (captureOwner === playId) {
					captureOwner = -1;
					api.kbdCaptureStop(playId).catch(() => {});
				}
				nativeEngaged = false;
				onEnd();
			})
		);
		return scope.dispose;
	});

	// Ctrl+Shift+M (from the OS-level keyboard hook / evdev capture) toggles the game
	// overlay without ending the session. Payload-less, like kbd-leave; applies to this
	// active play tab.
	$effect(() => {
		const scope = listenScope();
		// The OS keyboard hook / evdev emits overlay-toggle whenever capture is active, with no
		// knowledge of mode. The webview overlay only renders in game mode (`{#if mode === 'game'}`),
		// so in a remote session without a native renderer (native=false) a toggle would just drop
		// control with nothing shown. Only honor it in game mode, or when a native renderer
		// (pulsar-render on Windows/Linux/macOS) is up — there the overlay is drawn on the video
		// and works in any mode. Payload-less global event:
		// only the active tab toggles, never every mounted game/native tab at once.
		scope.add(
			onOverlayToggle((chordHeld) => {
				if (!active) return;
				if (chordHeld) chordHeldUntil = Date.now() + 5000; // = CHORD_KEEP (kbdhook)
				if (mode === 'game' || native) dock.toggleOverlay();
			})
		);
		return scope.dispose;
	});

	// Linux native overlay (`pulsar-render`): the egui overlay is the real UI on Linux (the
	// webview overlay is occluded by the video), so its interactions arrive as events and apply
	// through the SAME setters — codec/encoder/fps/etc go to the host, End/Close mirror locally.
	$effect(() => {
		const scope = listenScope();
		scope.add(onOverlayCmd((id, field, val) => {
			if (id !== playId) return;
			switch (field) {
				case 'codec': controls.setCodec(val as VideoCodec); break;
				case 'encoder': controls.setEncoder(val as Encoder); break;
				case 'res': controls.setRes(val as 'auto' | '720p' | '1080p' | '1440p' | '4K'); break;
				case 'fps': controls.setFps(val as 'auto' | '30' | '60' | '120'); break;
				case 'display': controls.setMonitor(Number(val) || 0); break;
				case 'bitrate': controls.setBitrate(Number(val) || 0); break;
				// "Automatic adjustment" row (Streaming): the same switch as Settings → Display.
				case 'autoadj': controls.setAutoAdjust(val === 'on' || val === '1' || val === 'true'); break;
				case 'quality': controls.setQuality(val as 'latency' | 'quality'); break;
				case 'pace': controls.setFramePacing(val === 'on' || val === '1' || val === 'true'); break;
				case 'statshud': controls.setStatsHud(val === 'on' || val === '1' || val === 'true'); break;
				// Picture upscaling picked in the native menu: the same setting as Settings → Display.
				case 'upscale':
					if (val === 'off' || val === 'auto' || val === 'fsr' || val === 'ai' || val === 'sgsr') {
						ui.upscale = val;
						saveUi();
					}
					break;
				// "Show my name on my pointer" (Streaming row): saved + sent to the host Rust-side.
				case 'curlabel': api.setCursorLabel(playId, val === 'on').catch(() => {}); break;
				// "Only watch" (Streaming row): this session sends the host no input while on.
				case 'watch': api.setWatchOnly(playId, val === 'on').catch(() => {}); break;
				case 'ovbtn': controls.setOverlayButton(val === 'on' || val === '1' || val === 'true'); break;
				// Renderer-side button drag (Windows: the webview hotspot is buried under
				// the video child): mirror + persist the new position, like the hotspot drag.
				case 'btnpos': {
					const [bx, by] = val.split(',').map(Number);
					if (Number.isFinite(bx) && Number.isFinite(by)) {
						ui.overlayBtnPos = { x: bx, y: by };
						api.setOverlayButtonPos(playId, bx, by).catch(() => {});
					}
					break;
				}
				// View-fit is applied renderer-side instantly; mirror it for the webview
				// canvas path so both presenters agree.
				case 'fit': fitMode = (val as 'fit' | 'stretch' | 'original') ?? 'fit'; break;
				// Ses section: host-audio transmit / host-mute / mic — reuse the menu's
				// toggles (flip only when the desired state differs).
				case 'atx': if ((val === 'on') !== controls.transmitAudio) controls.toggleTransmit(); break;
				case 'amute': if ((val === 'on') !== controls.muteHost) controls.toggleMute(); break;
				case 'msens': {
					const v = Number(val);
					if (v > 0) {
						ui.mouseSens = v;
						saveUi();
					}
					break;
				}
				// Display → "Show the other side's cursor": the same switch as in Settings.
				case 'hostptr': {
					ui.hostCursor = val === 'on';
					saveUi();
					break;
				}
				// Display → "Free cursor": the same switch as Settings → Display.
				case 'ptrfree': {
					ui.pointerFree = val === 'on';
					saveUi();
					break;
				}
				case 'aquality':
					if (['auto', 'standard', 'high', 'raw'].includes(val)) controls.setAudioQuality(val as AudioQuality);
					break;
				case 'mic': if ((val === 'on') !== sidechan.micOn) sidechan.toggleMic(); break;
				// Audio → Microphone device / Audio output: already applied Rust-side (render_stats
				// decodes the name); saved here so the next start and session use it too.
				case 'micdev':
					ui.micDevice = val;
					saveUi();
					break;
				case 'spkdev':
					ui.speakerDevice = val;
					saveUi();
					break;
				// 'call' (Audio → Voice call) is handled Rust-side (render_stats → call.rs); a
				// stale renderer's on/off value never reaches here.
				case 'sendclip': sidechan.sendClipboard(); break;
				// Overlay Tools toggle: the same switch as Settings → General.
				case 'clipsync': {
					ui.clipboardSync = val === 'on';
					saveUi();
					api.setClipboardSync(ui.clipboardSync).catch(() => {});
					break;
				}
				// 'pickfile' is handled Rust-side (rfd native dialog) — the renderer
				// intercepts the cmd before emitting overlay-cmd so this case is never
				// reached; kept as a no-op guard against stale renderer builds.
				case 'pickfile': break;
				// Overlay controller swap: the egui list's ▲/▼ buttons emit
				// `ov set ctrlswap i,j` where i and j are row indices of the CONNECTED pads
				// (ranked by controllerOrder; stale entries of unplugged pads are not rows).
				// Swap those two pads' places in controllerOrder, persist, and push the new
				// order to the Rust reader (which will re-emit the updated `ctrls` line on the
				// next 16 ms tick).
				case 'ctrlswap': {
					const [ci, cj] = val.split(',').map(Number);
					if (!Number.isFinite(ci) || !Number.isFinite(cj) || ci === cj) break;
					api.controllers().then((pads) => {
						const connected = pads.filter((p) => p.connected).map((p) => p.uuid);
						const order = [...ui.controllerOrder];
						// swapLivePads appends connected pads missing from `order`, then swaps
						// the pads at rows ci↔cj in place.
						const swapped = swapLivePads(order, connected, ci, cj);
						if (!swapped) return;
						ui.controllerOrder.length = 0;
						ui.controllerOrder.push(...order);
						saveUi();
						api.setControllerOrder($state.snapshot(ui.controllerOrder) as string[]).catch(() => {});
					}).catch(() => {});
					break;
				}
				// Overlay emulation-target picker: the egui seg buttons emit
				// `ov set ctrlemu uuid,target` where target is 'auto'/'xbox360'/'ds4'.
				// Persist to ui.controllerEmulation and push the new map to the Rust reader.
				case 'ctrlemu': {
					const comma = val.indexOf(',');
					if (comma < 0) break;
					const uuid = val.slice(0, comma);
					const target = val.slice(comma + 1) as 'auto' | 'xbox' | 'xbox360' | 'ds4';
					// Normalise 'xbox360' token from the renderer to 'xbox' used by the settings map.
					const normalised: 'auto' | 'xbox' | 'ds4' = target === 'xbox360' ? 'xbox' : target;
					if (uuid) {
						ui.controllerEmulation[uuid] = normalised;
						saveUi();
						api.setControllerEmulation($state.snapshot(ui.controllerEmulation) as Record<string, string>).catch(() => {});
					}
					break;
				}
				// Overlay PER-PAD vibration picker: the egui Controllers view emits
				// `ov set ctrlrumble uuid,level` (off/weak/medium/strong). Persist to
				// ui.controllerRumble[uuid] and push the map to the SDL pad manager (live).
				case 'ctrlrumble': {
					const comma = val.indexOf(',');
					if (comma < 0) break;
					const uuid = val.slice(0, comma);
					const lvl = val.slice(comma + 1).trim();
					if (uuid && (lvl === 'off' || lvl === 'weak' || lvl === 'medium' || lvl === 'strong')) {
						ui.controllerRumble[uuid] = lvl;
						saveUi();
						api.setControllerRumble($state.snapshot(ui.controllerRumble) as Record<string, string>).catch(() => {});
					}
					break;
				}
				// DualSense headphone bar on the overlay hub: `ov set hpvol uuid,level` (0-100, up
				// to 200 with boost) and its boost pill `ov set hpboost uuid,0|1`. Rust already
				// applied them live; persist them per pad and resync the maps.
				// Pulsar's own volume from the Audio view: `ov set mvol N` (0-100). Rust already
				// applied it; persist it (the +page effect pushes it back, a no-op).
				case 'mvol': {
					const v = Number(val);
					if (Number.isFinite(v)) {
						ui.masterVolume = Math.min(100, Math.max(0, Math.round(v)));
						saveUi();
					}
					break;
				}
				case 'hpvol':
				case 'hpboost': {
					const comma = val.indexOf(',');
					if (comma < 0) break;
					const uuid = val.slice(0, comma);
					const v = Number(val.slice(comma + 1));
					if (!uuid || !Number.isFinite(v)) break;
					ui.headsetBoost ??= {};
					if (field === 'hpboost') {
						if (v) ui.headsetBoost[uuid] = true;
						else {
							delete ui.headsetBoost[uuid];
							if ((ui.headsetVolume[uuid] ?? 100) > 100) ui.headsetVolume[uuid] = 100;
						}
					} else {
						const max = ui.headsetBoost[uuid] ? 200 : 100;
						ui.headsetVolume[uuid] = Math.min(max, Math.max(0, Math.round(v)));
					}
					saveUi();
					api.setDs5HeadsetVolume(
						$state.snapshot(ui.headsetVolume) as Record<string, number>,
						$state.snapshot(ui.headsetBoost) as Record<string, boolean>,
					).catch(() => {});
					break;
				}
				// Overlay enable/disable SET: the egui Controllers view emits
				// `ov set ctrldisable uuid,state` (state 1 = disabled, 0 = enabled).
				case 'ctrldisable': {
					const comma = val.indexOf(',');
					if (comma < 0) break;
					const uuid = val.slice(0, comma);
					const state = val.slice(comma + 1).trim();
					if (uuid) {
						if (state === '1') ui.controllerDisabled[uuid] = true;
						else delete ui.controllerDisabled[uuid];
						saveUi();
						const list = Object.keys($state.snapshot(ui.controllerDisabled));
						api.setDisabledControllers(list).catch(() => {});
					}
					break;
				}
				// Overlay controller-LOCK SET (split mode): the egui Controllers view emits
				// `ov set ctrllock uuid,state` (state 1 = locked to this pane, 0 = unlocked).
				// Mirrors `ctrldisable` exactly; forwarded with this session's play id so the
				// backend can scope the lock owner.
				case 'ctrllock': {
					const comma = val.indexOf(',');
					if (comma < 0) break;
					const uuid = val.slice(0, comma);
					const state = val.slice(comma + 1).trim();
					if (uuid) {
						api.setControllerLock(uuid, playId, state === '1').catch(() => {});
					}
					break;
				}
				// Overlay vibration TEST: `ov set ctrltest <uuid>` → one-shot rumble pulse on
				// that pad at its current level so the player can feel it.
				case 'ctrltest': {
					const uuid = val.trim();
					if (uuid) api.testControllerRumble(uuid).catch(() => {});
					break;
				}
				case 'reverse': reverse(); break;
				case 'fullscreen': onToggleFullscreen(); break;
				// Tools → "Keep on top" (issue #18): pins the window showing this session.
				case 'pin': api.playPinSet(playId, val === 'on').catch(() => {}); break;
				// Tools → "Small window" (issue #18): into / out of picture-in-picture.
				case 'pip': onPip?.(val === 'on'); break;
				// Tools → window opacity (issue #18): the window showing this session.
				case 'opacity': {
					const pct = Number(val);
					if (Number.isFinite(pct)) api.playAlphaSet(playId, pct).catch(() => {});
					break;
				}
				// Overlay "Ekran uyarlama" (screen adaptation): `ov set adapt <w>x<h>` turns it on
				// with the pane's pixel size, `ov set adapt off` turns it off. The host switches the
				// captured monitor to the best-fit mode (and reverts on exit).
				case 'adapt': {
					if (val === 'off') {
						controls.setAdapt(false, 0, 0);
					} else {
						const m = /^(\d+)x(\d+)$/.exec(val);
						if (m) controls.setAdapt(true, Number(m[1]), Number(m[2]));
					}
					break;
				}
			}
		}));
		// Native Chat: composer line from the overlay → host + echo back so the
		// renderer's log shows it.
		scope.add(onOverlayChat((e) => {
			if (e.id !== playId) return;
			api.sendChat(playId, e.text).catch(() => {});
			api.renderChat(playId, 'out', e.text).catch(() => {});
		}));
		// Native Files: remote-pane requests → the session's fs commands; replies
		// flow back via onFsEntries → renderFs below.
		scope.add(onOverlayFs((e) => {
			if (e.id !== playId) return;
			if (e.op === 'fsls') api.fsList(playId, e.path).catch(() => {});
			else if (e.op === 'fsget') api.fsGet(playId, e.path).catch(() => {});
			else if (e.op === 'fssend') api.sendFilePath(playId, e.path).catch(() => {});
		}));
		scope.add(onFsEntries((e) => {
			if (e.id !== playId) return;
			api
				.renderFs(playId, JSON.stringify({ path: e.path, entries: e.entries }))
				.catch(() => {});
		}));
		// Overlay Files box → the dedicated per-session file window (we own the
		// peer label; the renderer only signals the click).
		scope.add(onOverlayFiles((id) => {
			if (id === playId) openFiles();
		}));
		// End/Close carry the play id — gate like onOverlayChat/onOverlayFs, or one
		// native overlay's End would terminate EVERY mounted session tab.
		scope.add(onOverlayEnd((id) => {
			if (id === playId) dock.endSession();
		}));
		scope.add(onOverlayClose((id) => {
			if (id === playId) dock.closeOverlay();
		}));
		// The click that closed the overlay landed on the video beside the menu: it takes
		// control as well, the way a click on the video does (see onScreenDown) — one click
		// instead of two. Windows already engaged in Rust (kbdEngage is a no-op then).
		scope.add(onOverlayControl((id) => {
			if (id === playId) takeControl();
		}));
		scope.add(onHostPointerLock((e) => {
			if (e.id === playId) pointerLocked = e.on;
		}));
		// NOTE: focus loss must NOT close the overlay (alt-tabbing away and back kept
		// losing it). It can't strand either: a click on the overlay refocuses the
		// app (renderer XSetInputFocus), so the close combo + scrim click keep working.
		return scope.dispose;
	});

</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="screen" class:embedded={useEmbedded} style:bottom={showBar ? `${STATUS_BAR_H}px` : null} bind:this={screenEl} onpointerdowncapture={onScreenDown}>
	<!-- svelte-ignore a11y_no_static_element_interactions -->
	<canvas
		bind:this={canvas}
		class="video {fitMode}"
		class:on={media.hasVideo}
		class:nativeinput={native}
		class:control={input.controlling && !hostBusy}
		class:localcursor={useLocalCursor}
		tabindex="0"
		onpointerdown={input.onDown}
		onpointermove={input.onMove}
		onpointerup={input.onUp}
		onpointercancel={input.onCancel}
		onwheel={input.onWheel}
		onpointerenter={input.onEnter}
		onpointerleave={input.clearMove}
		onblur={stopControl}
		oncontextmenu={(e) => e.preventDefault()}
	></canvas>

	<VideoStatus
		{native}
		{embedded}
		{mode}
		{target}
		{nativeEngaged}
		hasVideo={media.hasVideo}
		videoErr={media.videoErr}
		stalled={media.stalled}
		controlling={input.controlling}
		{hintFade}
		onStartControl={input.startControl}
	/>

	<!-- The in-session UI (menu/overlay/HUD) is the NATIVE egui overlay drawn by
	     pulsar-render over the video on every platform — `native` is always true, so the
	     old webview Menu/Overlay surfaces were removed. Everything else here is non-visual
	     plumbing (input capture, viewrect, engage, overlay-cmd handlers). -->

	<!-- Parsec-style overlay-open hotspot: the VISUAL button is drawn by the native
	     renderer (egui, over the video); this invisible webview button sits at the
	     exact same spot and receives the pointer (the video container is input
	     pass-through on Linux). Click = open the overlay; drag = move the button
	     (live-streamed to the renderer, persisted). Hidden while open / disabled. -->
	{#if native && ovbtnShown && !dock.overlayOpen}
		<button
			class="ovbtn-hotspot"
			aria-label={t('session.overlayBtn')}
			style="left:{btnCss.x}px; top:{btnCss.y}px"
			onpointerdown={onBtnDown}
			onpointermove={onBtnMove}
			onpointerup={onBtnUp}
			onpointercancel={onBtnCancel}
			onlostpointercapture={onBtnCancel}
		></button>
	{/if}

	<!-- Chat bubble hotspots (Linux: the video container is input pass-through): a click on a
	     bubble the renderer draws opens the overlay on the Chat. -->
	{#if native && !dock.overlayOpen}
		{#each chatBubbles as r, i (i)}
			<button
				class="bubble-hotspot"
				aria-label={t('session.openChat')}
				style="left:{r[0] * 100}%; top:{r[1] * 100}%; width:{r[2] * 100}%; height:{r[3] * 100}%"
				onclick={() => {
					chatBubbles = [];
					api.renderChatOpen(playId).catch(() => {}).finally(() => dock.toggleOverlay());
				}}
			></button>
		{/each}
		<!-- The in-call card's buttons (Linux: same pass-through reason). -->
		{#each callBtns as b (b.kind)}
			<button
				class="bubble-hotspot"
				aria-label={b.kind === 'hangup' ? t('call.hangup') : b.kind === 'hdryes' ? t('session.hdrSwitch') : b.kind === 'hdrno' ? t('session.hdrDismiss') : t('session.mic')}
				style="left:{b.rect[0] * 100}%; top:{b.rect[1] * 100}%; width:{b.rect[2] * 100}%; height:{b.rect[3] * 100}%"
				onclick={() => {
					if (b.kind === 'hangup') api.callAction('client', playId, 'hangup').catch(() => {});
					// The "HDR öner" card (drawn with the call card's buttons).
					else if (b.kind === 'hdryes' || b.kind === 'hdrno') api.hdrSuggestAnswer(playId, b.kind === 'hdryes').catch(() => {});
					else sidechan.toggleMic();
				}}
			></button>
		{/each}
	{/if}

	<!-- Codec/encoder switch veil: the Rust side hides the native video container for
	     the restart window, so this brief loading screen is what the user sees. -->
	{#if controls.switching}
		<div class="switchveil">
			<div class="pulse" aria-hidden="true"><span></span><span></span><span></span></div>
			<div class="swmsg">{t('session.switching')}</div>
		</div>
	{/if}

	{#if dropping}<DropCover icon="upload" text={t('files.drop')} />{/if}
</div>

{#if showBar}
	<StatusBar
		fields={ui.statusFields}
		{conn}
		res={media.hostRes}
		fps={media.fps}
		codec={media.hostCodec}
		encoder={media.hostEncoder}
		decoder={media.decoderCodec}
		latencyMs={media.latencyMs}
		jitterMs={media.jitterMs}
		decodeMs={media.decodeMs}
		mbps={media.mbps}
		lossPct={media.lossPct}
		menu={native && ui.statusBarMenu}
		onMenu={() => dock.toggleOverlay()}
		buttons={ui.statusButtons}
		speakerOn={controls.transmitAudio}
		micOn={sidechan.micOn}
		micAvailable={mode === 'remote'}
		hostMuted={controls.muteHost}
		onSpeaker={controls.toggleTransmit}
		onPip={ui.pip && onPip ? () => onPip?.(true) : undefined}
		onMic={sidechan.toggleMic}
		onHostMute={controls.toggleMute}
	/>
{/if}

<style>
	.screen {
		position: absolute;
		inset: 0;
		display: grid;
		place-items: center;
		background:
			radial-gradient(700px 380px at 50% 30%, oklch(0.3 0.06 272 / 0.3), transparent 70%),
			#0c0d12;
		overflow: hidden;
	}
	/* Single-surface (Linux): the video is a GtkGLArea BEHIND this webview, so the screen
	   must be transparent to show it through; the dock/menu/hints stay opaque on top. */
	.screen.embedded {
		background: transparent;
	}
	.video {
		display: none;
		background: #000;
		/* Pen and touch belong to the remote (input.svelte.ts forwards them): no local
		   panning, pinch-zoom or pen-to-scroll on the video. */
		touch-action: none;
	}
	.video.on {
		display: block;
	}
	/* Native (Linux) renderer: the canvas is never drawn to (the video is a native child
	   window composited over the webview) but it IS the VNC input surface — the pointer
	   handlers live on it. Without this it was an unsized 300×150 box, hidden until vstats
	   flowed (display:none) — clicks/moves mostly missed it, so control never started and
	   the phone cursor never appeared. Make it a transparent full-bleed input layer that is
	   always hittable while a native session is up. */
	.video.nativeinput {
		display: block;
		position: absolute;
		inset: 0;
		width: 100%;
		height: 100%;
		background: transparent;
	}
	/* AnyDesk-style fit modes */
	.video.fit {
		max-width: 100%;
		max-height: 100%;
	}
	/* "Doldur" = fill the height (vertical), preserving aspect; width overflows and
	   is cropped by the screen's overflow:hidden rather than distorting horizontally. */
	.video.stretch {
		height: 100%;
		width: auto;
		max-width: none;
		max-height: none;
	}
	.video.original {
		max-width: none;
		max-height: none;
	}
	.video:focus {
		outline: none;
	}
	.video.control {
		outline: 2px solid var(--accent);
		outline-offset: -2px;
	}
	.video.control:not(.localcursor) {
		/* While controlling (and not using local OS cursor), the HOST's cursor is the pointer —
		   hide the local one over the video so there aren't two arrows fighting. */
		cursor: none;
	}
	/* invisible pointer target matching the renderer-drawn Pulsar-mark button
	   (drag-movable; left/top come inline from ui.overlayBtnPos in egui pt × 1.25
	   scale, button ≈45px → 48px hotspot) */
	.ovbtn-hotspot {
		position: absolute;
		width: 48px;
		height: 48px;
		border: none;
		background: transparent;
		cursor: pointer;
		z-index: 6;
		touch-action: none;
	}
	.bubble-hotspot {
		position: absolute;
		border: none;
		background: transparent;
		cursor: pointer;
		z-index: 6;
	}
	.switchveil {
		position: absolute;
		inset: 0;
		z-index: 5;
		display: flex;
		flex-direction: column;
		align-items: center;
		justify-content: center;
		gap: 10px;
		background: #0c0d12;
	}
	.switchveil .pulse {
		position: relative;
		width: 72px;
		height: 72px;
	}
	.switchveil .pulse span {
		position: absolute;
		inset: 0;
		margin: auto;
		width: 72px;
		height: 72px;
		border-radius: 50%;
		border: 2px solid var(--accent);
		opacity: 0;
		animation: swpulse 1.6s cubic-bezier(0.2, 0.6, 0.3, 1) infinite;
	}
	.switchveil .pulse span:nth-child(2) {
		animation-delay: 0.53s;
	}
	.switchveil .pulse span:nth-child(3) {
		animation-delay: 1.06s;
	}
	@keyframes swpulse {
		0% {
			transform: scale(0.25);
			opacity: 0.9;
		}
		100% {
			transform: scale(1);
			opacity: 0;
		}
	}
	.swmsg {
		font-size: 13px;
		color: oklch(0.8 0.01 265);
	}
</style>
