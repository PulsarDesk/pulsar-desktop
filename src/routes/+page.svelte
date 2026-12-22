<script lang="ts">
	import { installClickCues } from '#lib/screens/Couch/feedback.js';
	import { onMount, untrack } from 'svelte';
	import PulsarMark from '#lib/PulsarMark.svelte';
	import { silentUpdateCheck, checkForUpdateUi, startPeriodicUpdateCheck } from '#lib/updater.js';
	import { update as updateStore } from '#lib/update.svelte.js';
	import {
		api,
		isTauri,
		onSessionEvent,
		onAuthPrompt,
		onReverseRequest,
		onFullscreenToggle,
		onLocalCaps,
		onPeerAvatar,
		onPeerName,
		onPeerId,
		onGuideToggle,
		onPadWake,
		onPadJoined,
		onControllerConnected,
		onNodeId,
		onNodeVersionError,
		onSessionPassword
	} from '#lib/api.js';
	import { onRelayE2e, onSharedHost, onCliConnect, onPipReturn, onShortcut } from '#lib/api.js';
	import { pushShortcuts, runShortcut, shortcutOf } from '#lib/windowShortcuts.js';
	import type { AutoConnectTarget, CliConnect } from '#lib/types.js';
	import { setPeerIdentity, loadSharedPeers } from '#lib/peers.svelte.js';
	import {
		relayAuth,
		promptRelayAuth,
		markRelayAuthFailed,
		clearRelayAuth
	} from '#lib/relayAuth.svelte.js';
	import { gameStore } from '#lib/games.svelte.js';
	import { autoImportDue, importLibraries } from '#lib/libraryImport.svelte.js';
	import { ui, configTick, saveUi } from '#lib/settings.svelte.js';
	import { couchMenu } from '#lib/couchStore.svelte.js';
	import { modalCount } from '#lib/overlayModals.svelte.js';
	import { reverseConnectBack } from '#lib/connectTarget.js';
	import { initCaps } from '#lib/caps.svelte.js';
	import { t, i18n, i18nReady } from '#lib/i18n.svelte.js';
	import { theme } from '#lib/theme.svelte.js';
	import type { Config } from '#lib/types.js';
	import { otpActive, otpSwitch } from '#lib/otpRule.js';
	import Connecting from '#lib/screens/Connecting.svelte';
	import SessionView from '#lib/screens/Session.svelte';
	import Home from '#lib/screens/Home.svelte';
	import PaneGameConnect from '#lib/screens/Gaming/PaneGameConnect.svelte';
	import CouchPane from '#lib/screens/Couch/CouchPane.svelte';
	import CouchSplash from '#lib/screens/Couch/CouchSplash.svelte';
	import InputAssign from '#lib/screens/Gaming/InputAssign.svelte';
	import SplitSetup, { type SetupPane } from '#lib/screens/Couch/SplitSetup.svelte';
	import { applyPane, clearPicks } from '#lib/screens/Couch/splitPicks.svelte.js';
	import SplitPicker from './page/SplitPicker.svelte';
	import Approve from '#lib/screens/Approve.svelte';
	import Connections from '#lib/screens/Connections.svelte';
	import FilesWindow from '#lib/screens/FilesWindow.svelte';
	import ToastWindow from '#lib/screens/ToastWindow.svelte';
	import HostChat from '#lib/screens/HostChat.svelte';
	import Chrome from './page/Chrome.svelte';
	import ResizeEdges from './page/ResizeEdges.svelte';
	import Icon from '#lib/Icon.svelte';
	import Tabs from './page/Tabs.svelte';
	import TabGhost from './page/TabGhost.svelte';
	import HomeView from './page/HomeView.svelte';
	import PasswordModal from './page/PasswordModal.svelte';
	import UpdateModal from './page/UpdateModal.svelte';
	import RelayAuthModal from './page/RelayAuthModal.svelte';
	import Modal from '#lib/Modal.svelte';
	import Settings from '#lib/screens/Settings.svelte';
	import Controllers from '#lib/Controllers.svelte';
	import { SessionManager } from './page/sessions.svelte';
	import { TabWindows, isTabWin, isPip, myLabel } from './page/tabWindows.svelte';
	import { PipWindow } from './page/pipWindow.svelte';
	import PipPlaceholder from './page/PipPlaceholder.svelte';
	import PipBar from './page/PipBar.svelte';
	import { WindowPin } from './page/windowPin.svelte';
	import { setLivePeers } from '#lib/presence.svelte.js';
	import { setAuthDoneHandler } from '#lib/authDone.js';
	import { sharedHostErrorKey, IS_UNIX_UI } from '#lib/sharedMode.js';

	// When opened as the Allow/Deny approval popup (a separate window), render only
	// that prompt and skip all the main-app logic (don't re-register with the relay).
	const approveReq = (() => {
		if (typeof window === 'undefined') return null;
		// Primary: injected by the Rust window builder before page load.
		const inj = (window as unknown as { __APPROVE__?: { id: number; peer: string; pw: string } })
			.__APPROVE__;
		if (inj) return { id: Number(inj.id), peer: String(inj.peer ?? ''), pw: String(inj.pw ?? 'none') };
		// Fallback: query string.
		const p = new URLSearchParams(location.search);
		if (!p.has('approve')) return null;
		return { id: Number(p.get('approve')), peer: p.get('peer') ?? '', pw: p.get('pw') ?? 'none' };
	})();

	// When opened as the dedicated connections-management window (a separate window,
	// like the approval popup), render only the connections list and skip the main app.
	const connReq =
		typeof window !== 'undefined' &&
		!!(window as unknown as { __CONNECTIONS__?: boolean }).__CONNECTIONS__;

	// When opened as a per-session file-manager window (one per remote-play session,
	// label `files-<id>`), render only the standalone Files screen.
	const filesReq = (() => {
		if (typeof window === 'undefined') return null;
		const inj = (window as unknown as { __FILES__?: { id: number; peer: string } }).__FILES__;
		return inj ? { id: Number(inj.id), peer: String(inj.peer ?? '') } : null;
	})();

	// A dragged tab's picture outside its window (tabwin.rs `tab_ghost_show`, label `tabghost`).
	const ghostReq =
		typeof window !== 'undefined' && '__TABGHOST__' in window
			? String((window as unknown as { __TABGHOST__?: string }).__TABGHOST__ ?? '')
			: null;
	if (ghostReq !== null && typeof document !== 'undefined') {
		document.documentElement.style.background = 'transparent';
		document.body.style.background = 'transparent';
	}

	// The Pulsar toast window (toast.rs, label `toast`): render only the notice stack.
	const toastReq = typeof window !== 'undefined' && '__TOAST__' in window;

	// Any popup window short-circuits the main-app bootstrap (no relay re-register).
	// A detached session-tab window (tabwin.rs) shows the session shell only — no Home and no
	// app bootstrap either (the main window does that).
	const isPopup = !!approveReq || connReq || !!filesReq || toastReq || isTabWin || ghostReq !== null;
	// Every window's uncaught JS errors go to the app log (they were invisible: a listener that
	// failed to register, a rejected connect, …).
	if (typeof window !== 'undefined' && isTauri) {
		window.addEventListener('error', (e) => {
			api.uiLog(`js error: ${e.message} @ ${e.filename}:${e.lineno}`).catch(() => {});
		});
		window.addEventListener('unhandledrejection', (e) => {
			api.uiLog(`js unhandled rejection: ${String(e.reason)}`).catch(() => {});
		});
	}
	// The real popups (approval, connections, files, toasts): no sessions, no tab strip.
	const isPopupOnly = isPopup && !isTabWin;

	type View = 'home' | 'devices' | 'gaming' | 'settings';

	const NAV: { id: View; icon: string }[] = [
		{ id: 'home', icon: 'connect' },
		{ id: 'devices', icon: 'devices' },
		{ id: 'gaming', icon: 'gaming' },
		{ id: 'settings', icon: 'settings' }
	];

	let view = $state<View>('home');
	// `pulsar --host-only`: the UI offers hosting only — no connect form, devices, games,
	// game mode or split (asked once on mount; remote personality forced).
	let hostOnly = $state(false);
	const navItems = $derived(hostOnly ? NAV.filter((n) => n.id === 'home' || n.id === 'settings') : NAV);
	// App-level personality, persisted in `ui.appMode`. 'remote' = the general
	// remote-desktop app (left sidebar, host capability); 'game' = the controller-first
	// game-streaming client shell (bottom dock, centered ID, no hosting). Toggled from
	// the top bar; the CLI `--mode game` overrides it on launch (set in onMount).
	let mode = $state<'remote' | 'game'>(ui.appMode);

	// Flip the personality and persist the choice so the app reopens in the last mode.
	function toggleMode() {
		if (modeLocked || hostOnly) return;
		const next = mode === 'game' ? 'remote' : 'game';
		// Changing personality ALWAYS leaves split mode (either direction) — the split's panes are
		// tied to the mode it was entered in.
		if (sm.splitMode !== 'off') sm.exitSplit();
		mode = next;
		ui.appMode = next;
		saveUi();
	}
	// Split mode: the "how to split?" layout chooser is shown when the user presses the
	// chrome split button. The actual split state (layout / panes / focus) lives on the
	// SessionManager (sm.splitMode / sm.panes / sm.focusedPane).
	let showSplitPicker = $state(false);
	// Split mode hides the home (and with it Settings / the controllers popup) — the title
	// bar opens them as dialogs instead.
	let splitSettingsOpen = $state(false);
	let splitPadsOpen = $state(false);
	// Couch-coop input assignment modal (split + gaming) — `assignPanes` is derived after `sm` below.
	let showInputAssign = $state(false);
	// Couch split set-up (PS5-style boxes: what each screen shows and what plays it).
	let showSplitSetup = $state(false);
	/** Split set-up's "Choose host": the screen being picked for (the couch home shows, limited). */
	let splitPickFor = $state<number | null>(null);
	/** A pick from that home: connect into the screen, then back to the set-up. */
	function pickConnect(t: { name: string; id: string }, m?: 'remote' | 'game', gameId?: string) {
		const i = splitPickFor;
		splitPickFor = null;
		if (i == null) return;
		sm.connectIntoPane(i, t, m ?? 'game', gameId);
		showSplitSetup = true;
	}
	// The personality every pane runs in split mode, captured the moment the picker opens.
	// In SPLIT mode ALL panes are one fixed mode (gaming OR remote) — never a mix. When not
	// yet split we snapshot the app's current `mode`; once split we keep the established
	// `sm.splitSessionMode` so a reshape (e.g. 2→4) never flips the panes' personality.
	let splitEntryMode = $state<'game' | 'remote'>('remote');
	function openSplit() {
		splitEntryMode = sm.splitMode === 'off' ? mode : sm.splitSessionMode;
		showSplitPicker = true;
	}

	let selfId = $state('—');
	let selfPw = $state('');
	let online = $state(false);
	let config = $state<Config | null>(null);
	let connecting = $state(false);
	let connError = $state('');
	// Set to true when the relay rejects us with an incompatible protocol version.
	// Blocks the auto-retry effect so the app stays offline with the "update required"
	// message instead of hammering the relay it can never join.  Cleared only when
	// the user explicitly triggers a new connection (config change → goOnline).
	let versionBlocked = $state(false);
	// Multiple concurrent host connections (tabs), the active tab, fullscreen, and the
	// connect/disconnect lifecycle live in the session manager.
	const sm = new SessionManager({ getMode: () => mode, onAuthDone: (target) => closePwFor(target) });
	// Chrome-style tabs: tear a session tab off into its own window, or merge it into another.
	const tw = new TabWindows(sm);
	// "Keep on top" (issue #18) for this window.
	const pin = new WindowPin();
	// Picture-in-picture (issue #18). `sessionRefs`: the mounted session screens, by tab id —
	// the PiP window's own controls drive its one session through them.
	type PipControls = {
		pipTakeControl: () => void;
		pipToggleMenu: () => void;
		pipToggleSpeaker: () => void;
		pipSpeakerOn: () => boolean;
		pipEngaged: () => boolean;
		pipMonitors: () => { list: import('#lib/api.types.js').HostDisplay[]; current: number };
		pipSetMonitor: (idx: number) => void;
	};
	let sessionRefs = $state<Record<number, PipControls | undefined>>({});
	const pipSession = () => (sm.sessions[0] ? sessionRefs[sm.sessions[0].tabId] : undefined);
	const pipw = new PipWindow({
		restore: () => void tw.pipReturn(),
		takeControl: () => pipSession()?.pipTakeControl(),
		playId: () => sm.sessions[0]?.playId ?? -1,
		ownsInput: () => tw.ownsInput,
		engaged: () => pipSession()?.pipEngaged() ?? false
	});
	let pipSpeaker = $state(true);
	/** A window shortcut: keep this window on top / the session on screen to a small window
	 * (in a PiP window: bring it back). */
	function windowShortcut(name: 'pin' | 'pip') {
		if (name === 'pin') {
			if (pin.available) void pin.toggle();
			return;
		}
		if (!ui.pip) return;
		if (isPip) {
			void tw.pipReturn();
			return;
		}
		const tab = sm.splitMode === 'off' ? sm.activeTab : sm.panes[sm.focusedPane];
		if (typeof tab === 'number' && sm.canPip(tab)) void sm.toPip(tab);
	}
	// The host monitor the PiP streams (its bar's picker); read from the session when it grows.
	let pipMonitor = $state(0);
	$effect(() => {
		if (isPip && pipw.grown) pipMonitor = pipSession()?.pipMonitors().current ?? 0;
	});
	// Drag-to-split (IntelliJ-style): a tab dragged over the session area highlights the half
	// it would take (nearest edge); the middle just shows that tab. The native video is hidden
	// meanwhile so the highlight is visible over it.
	type Zone = 'left' | 'right' | 'top' | 'bottom' | 'center' | `pane${number}`;
	let stageEl = $state<HTMLDivElement | null>(null);
	let splitDrop = $state<Zone | null>(null);
	function zoneAt(x: number, y: number): Zone {
		const r = stageEl?.getBoundingClientRect();
		if (!r || r.width <= 0 || r.height <= 0) return 'center';
		const fx = (x - r.left) / r.width;
		const fy = (y - r.top) / r.height;
		// Already split: the pane under the pointer (grid order, row-major).
		if (sm.splitMode !== 'off') {
			const col = fx < 0.5 ? 0 : 1;
			const row = fy < 0.5 ? 0 : 1;
			const i = sm.splitMode === 'h2' ? col : sm.splitMode === 'v2' ? row : row * 2 + col;
			return `pane${i}`;
		}
		const edges: [Zone, number][] = [
			['left', fx],
			['right', 1 - fx],
			['top', fy],
			['bottom', 1 - fy]
		];
		edges.sort((a, b) => a[1] - b[1]);
		return edges[0][1] < 0.3 ? edges[0][0] : 'center';
	}
	function onStageDrag(tabId: number | null, x: number, y: number) {
		splitDrop = tabId === null ? null : zoneAt(x, y);
	}
	function onStageDrop(tabId: number, x: number, y: number) {
		splitDrop = null;
		const z = zoneAt(x, y);
		if (z.startsWith('pane')) sm.putInPane(tabId, Number(z.slice(4)));
		else if (z === 'center') sm.activeTab = tabId;
		else sm.splitWithTab(tabId, z as 'left' | 'right' | 'top' | 'bottom');
	}
	// The split shows as ONE group tab (its members inside). A member click focuses its pane;
	// any other tab is shown alone with the group parked; dragging a member back onto the strip
	// takes it out of the group.
	function selectTab(tab: 'home' | number) {
		sm.select(tab);
	}
	$effect(() => tw.watchEmpty(sm.sessions.length));
	// Where this window's tab area is, for a tab dragged from another window to drop onto.
	$effect(() => {
		void sm.sessions.length;
		void sm.splitMode;
		const on = !sm.fullscreen && !isPopupOnly;
		const report = () => tw.reportStrip(on);
		const t1 = setTimeout(report, 50);
		window.addEventListener('resize', report);
		return () => {
			clearTimeout(t1);
			window.removeEventListener('resize', report);
		};
	});
	// This window got the input (focused last): its visible session becomes the input target.
	$effect(() => {
		if (!tw.ownsInput || sm.splitMode !== 'off') return;
		const s = sm.sessions.find((x) => x.tabId === sm.activeTab);
		if (s && s.playId >= 0) api.setActiveSession(s.playId).catch(() => {});
	});
	// Hosts with a live session read as online in the recents / devices dots.
	$effect(() => setLivePeers(sm.sessions.filter((s) => s.phase === 'active').map((s) => s.target.id)));
	// The split panes that have a LIVE session, so each input device can be locked to one (couch
	// co-op). Drives the input-assign button/modal — shown with ≥2 live game panes.
	const setupPanes = $derived<SetupPane[]>(
		sm.panes.map((tabId, i) => {
			const s = tabId != null ? sm.sessions.find((x) => x.tabId === tabId) : undefined;
			return {
				index: i,
				playId: s?.playId ?? -1,
				name: s ? s.label || s.target.name : '',
				state: !s ? 'empty' : s.phase === 'active' ? 'live' : 'connecting'
			};
		})
	);
	// Split set-up picks made before a screen had a host apply once its session is live.
	const appliedPid: Record<number, number> = {};
	$effect(() => {
		for (const p of setupPanes) {
			const pid = p.state === 'live' ? p.playId : -1;
			if (pid >= 0 && appliedPid[p.index] !== pid) {
				appliedPid[p.index] = pid;
				applyPane(p.index, pid);
			} else if (pid < 0) delete appliedPid[p.index];
		}
	});
	$effect(() => {
		if (sm.splitMode === 'off') untrack(clearPicks);
	});
	const assignPanes = $derived(
		sm.panes
			.map((tabId, i) => ({
				index: i,
				playId: tabId != null ? (sm.sessions.find((s) => s.tabId === tabId)?.playId ?? -1) : -1
			}))
			.filter((p) => p.playId >= 0)
	);
	// Gaming split "press to join": pane order → backend, which pads are locked where (polled,
	// so an unplugged pad brings its pane's prompt back), and a toast when one joins.
	const joinOn = $derived(sm.splitMode !== 'off' && sm.splitSessionMode === 'game');
	let padLocks = $state<Record<string, number>>({});
	let padUuids = $state<string[]>([]);
	$effect(() => {
		const ids = joinOn
			? sm.panes.map((tabId) =>
					tabId != null ? (sm.sessions.find((s) => s.tabId === tabId)?.playId ?? -1) : -1
				)
			: [];
		api.setSplitJoin(ids).catch(() => {});
	});
	$effect(() => {
		if (!joinOn) return;
		const poll = () => {
			api.controllerLocks().then((l) => (padLocks = l)).catch(() => {});
			api.controllers()
				.then((c) => (padUuids = c.map((p) => p.uuid)))
				.catch(() => {});
		};
		poll();
		const timer = setInterval(poll, 1500);
		return () => clearInterval(timer);
	});
	function joinPromptFor(playId: number, paneIdx: number): string {
		if (!joinOn || playId < 0 || paneIdx < 0) return '';
		const has = padUuids.some((u) => padLocks[u] === playId);
		return has ? '' : t('split.joinPrompt', { n: paneIdx + 1 });
	}
	// Client-side password prompts — driven by the host's `auth-prompt` event, so they
	// appear at the same time as the host's Allow/Deny popup. Replying with the password
	// OR the host clicking Allow (whichever first) completes the connect. Multiple tabs
	// can be connecting at once, so these are a FIFO queue (one modal shown at a time):
	// a second host's prompt no longer overwrites and drops the first.
	let pwQueue = $state<{ req: number; peer: string; kind: 'password' | 'totp' }[]>([]);
	const pwPrompt = $derived(pwQueue[0] ?? null);
	let pwInput = $state('');
	let pwError = $state('');
	let pwChecking = $state(false);
	// The exact req id we last submitted a password for (the head being checked). A
	// wrong-password re-fire must replace THIS prompt, not any prompt that merely shares
	// the same peer id — two concurrent connects to the same peer would otherwise swap
	// the wrong head. Reset on close.
	let pwCheckingReq = $state<number | null>(null);

	function submitPw() {
		if (!pwPrompt) return;
		// Signal the connect timeout that auth interaction ended — re-arms the post-auth
		// handshake deadline (so only network time counts from here).
		sm.notifyAuthSubmit(pwPrompt.peer);
		api.submitPassword(pwPrompt.req, pwInput).catch(() => {});
		pwChecking = true;
		pwCheckingReq = pwPrompt.req;
		pwError = '';
	}
	function cancelPw() {
		if (pwPrompt) {
			// Resume the timeout: user dismissed auth, so the connect will error from the
			// host (auth refused) or hang — either way let the normal deadline apply.
			sm.notifyAuthSubmit(pwPrompt.peer);
			api.submitPassword(pwPrompt.req, null).catch(() => {});
		}
		closePw();
	}
	// Dequeue the current (head) prompt and re-arm the inputs for the next one, if any.
	function closePw() {
		pwQueue = pwQueue.slice(1);
		pwInput = '';
		pwError = '';
		pwChecking = false;
		pwCheckingReq = null;
	}
	// Does a prompt's reported peer identify the same host as this connect target? The
	// prompt's peer may carry a resolved `ip:port` while the target was typed as a bare ip
	// (or vice-versa), so a bare host bridges to an `ip:port` ONLY when the host segment is
	// EXACTLY equal — NOT a `startsWith` prefix. A prefix test collides distinct hosts
	// (`192.168.1.5` would match `192.168.1.50:…`, and `192.168.1.5` vs `192.168.1.5:9001`
	// could dismiss the wrong concurrent tab); requiring full-segment equality avoids that.
	function peerMatchesTarget(peer: string, targetId: string): boolean {
		const p = peer.replace(/\s/g, '');
		const want = targetId.replace(/\s/g, '');
		if (p === want) return true;
		// Strip the trailing `:port` (the LAST colon — keeps bracketed IPv6 hosts intact)
		// from whichever side carries it, then compare the bare hosts exactly.
		const host = (s: string) => (s.includes(':') ? s.slice(0, s.lastIndexOf(':')) : null);
		return host(p) === want || host(want) === p;
	}
	// A finished connect dismisses only ITS OWN queued prompt: with concurrent tabs,
	// dequeuing the head would remove the prompt the user is typing into whenever an
	// UNRELATED connect settles first — that prompt's req would never be answered and
	// its tab would hang on Connecting. Matched per-host via `peerMatchesTarget`.
	function closePwFor(targetId: string) {
		const i = pwQueue.findIndex((q) => peerMatchesTarget(q.peer, targetId));
		if (i < 0) return;
		pwQueue = pwQueue.filter((_, j) => j !== i);
		// The visible head was removed → re-arm the inputs for the next prompt (if any).
		if (i === 0) {
			pwInput = '';
			pwError = '';
			pwChecking = false;
			pwCheckingReq = null;
		}
	}
	// The Devices dialog's Pair / Unpair run their own short connect: let them close the
	// prompt they raised once the host answered.
	$effect(() => setAuthDoneHandler((target) => closePwFor(target)));
	// Does a queued password prompt belong to this connect target? Same per-host matching
	// as closePwFor — used to show "awaiting approval" only on the tab whose connect
	// actually has a pending prompt (not every concurrent Connecting).
	function hasPendingPromptFor(targetId: string): boolean {
		return pwQueue.some((q) => peerMatchesTarget(q.peer, targetId));
	}

	// Split GAMING mode drives the controller-nav bridge here: GamingShell (which normally
	// starts/stops the gilrs→webview `gamepad-nav` bridge) is NOT rendered in split, so without
	// this the panes' PaneGameConnect nav gets no controller input — pad nav looked dead in split.
	// Gaming split only (remote split has no pad nav).
	$effect(() => {
		if (sm.splitMode !== 'off' && sm.splitSessionMode === 'game') {
			api.gamepadNavStart().catch(() => {});
			return () => {
				api.gamepadNavStop().catch(() => {});
			};
		}
	});

	// DEV-ONLY update-modal preview. Nothing shows on its own (the live updater finds no
	// newer release in dev). Press Ctrl+Alt+U to step through: available → downloading →
	// installing → restarting → error → noSelfUpdate → off. This entire block is behind
	// `import.meta.env.DEV`, a compile-time constant, so it is dead-code-eliminated from
	// release builds — the shortcut exists ONLY in dev.
	if (import.meta.env.DEV) {
		$effect(() => {
			const states = [
				'off', 'available', 'downloading', 'installing', 'restarting', 'error', 'noSelfUpdate'
			];
			let i = 0;
			const onKey = (e: KeyboardEvent) => {
				if (!(e.ctrlKey && e.altKey && (e.key === 'U' || e.key === 'u'))) return;
				e.preventDefault();
				const st = states[(i = (i + 1) % states.length)];
				// Drive the store fields directly — +page holds the same singleton the modal reads.
				const u = updateStore;
				u.from = '0.7.3';
				u.to = '0.8.0';
				u.notes =
					'• Windows: encoder fallback chain — a dead NVENC/AMF pick no longer leaves a black screen\n' +
					'• Viewer shows why there is no video (host verdict, first-frame watchdog)\n' +
					'• Daily log file, openable from Settings → General\n' +
					'• macOS: bundled ffplay fallback when mpv is not installed';
				u.installable = st !== 'noSelfUpdate';
				u.error = st === 'error' ? 'signature verification failed (updater-latest/latest.json)' : '';
				u.received = st === 'downloading' ? 37 * 1024 * 1024 : 0;
				u.total = st === 'downloading' ? 86 * 1024 * 1024 : 0;
				u.phase =
					st === 'downloading' || st === 'installing' || st === 'restarting' || st === 'error'
						? (st as typeof u.phase)
						: 'idle';
				u.available = st !== 'off';
				u.open = st !== 'off';
			};
			window.addEventListener('keydown', onKey);
			return () => window.removeEventListener('keydown', onKey);
		});
	}

	// Host-side activity: who's connected + a recent event log. Keyed by SESSION id (a
	// device can hold several concurrent sessions — couch co-op / split panes), with the
	// peer kept for the label + kick routing.
	let hostSessions = $state<{ sid: number; peer: string; since: number }[]>([]);

	// The personality can't change while a connection is open — a client session (connecting
	// or live) or one this machine hosts. The open session belongs to the current personality:
	// switching used to silently end remote sessions on entering gaming, and to leave a game
	// session running inside the remote shell the other way round. Same rule as the
	// controller's Guide-button toggle.
	const modeLocked = $derived(sm.sessions.length > 0 || hostSessions.length > 0);
	/** Gaming mode shows the couch interface (Settings → Couch interface). */
	const couchOn = $derived(mode === 'game' && ui.couchUi);
	/** Controllers / input for a game split: the couch set-up, else the classic pop-up. */
	const couchSplit = $derived(couchOn && sm.splitMode !== 'off' && sm.splitSessionMode === 'game');
	// The couch look covers the whole app while it is on (home, split panes, modals), not
	// only while the couch home is on screen.
	$effect(() => {
		if (couchOn) document.documentElement.setAttribute('data-couch', '');
		else document.documentElement.removeAttribute('data-couch');
	});
	// Mouse / touch clicks in the couch screens sound like the pad's select / back.
	$effect(() => (couchOn ? installClickCues() : undefined));

	// Update badge: a session tab's video is drawn natively OVER the webview, so a modal opened
	// there sits hidden under it. Show it on the Home tab instead (split mode has no Home: the
	// panes' native video is occluded while the modal is up, see occludeNative below).
	function openUpdate() {
		if (sm.splitMode === 'off') sm.activeTab = 'home';
		updateStore.open = true;
	}
	// Peer map-key → the client's own device id (pushed via DataMsg::PeerId). Lets the
	// connect-tab list show a client's ID even on a direct/same-LAN connect (where the
	// session's peer key is the client's ip:port).
	let hostClientIds = $state<Record<string, string>>({});
	// Peer map-key → the connecting client's pushed display name, so the connect-tab list can
	// show "303 036 449 (orangepi)" next to the id/ip.
	let hostNames = $state<Record<string, string>>({});
	let activity = $state<string[]>([]);
	// Controller-connect toast (idle, not in a session): name + battery, bottom-right, ~4.5 s.
	let padToast = $state<{ name: string; battery: number | null } | null>(null);
	let padToastTimer: ReturnType<typeof setTimeout> | undefined;

	// Bind + register with the configured relay. Re-runnable: called on startup,
	// on manual retry, and whenever the relay/network settings change.
	// `creds` carries what the relay-auth PROMPT collected, for this one attempt only —
	// it is never stored. On success the relay issues a durable access key that the Rust
	// side persists, so later launches register with no prompt at all.
	async function goOnline(creds?: { password?: string; totp?: string }) {
		// A user-initiated or config-driven goOnline call clears the version-blocked
		// guard so the auto-retry effect can resume if the new registration also fails
		// for a transient reason (not a version mismatch).
		versionBlocked = false;
		connecting = true;
		connError = '';
		try {
			config = await api.getConfig();
			selfId = await api.goOnline(creds?.password ?? '', creds?.totp ?? '');
			clearRelayAuth();
			selfPw = await api.sessionPassword();
			online = true;
		} catch (e) {
			online = false;
			selfId = '—';
			selfPw = '';
			const msg = e instanceof Error ? e.message : String(e);
			// v4 relay auth: the relay wants a credential (RELAY_AUTH_REQUIRED:<pw>:<totp>)
			// or rejected the one we sent (RELAY_AUTH_FAILED). Surface it in Settings → Network,
			// where the password / 2FA inputs live, and don't spin the auto-retry loop.
			// v5 relay auth: the relay wants a credential we don't hold. Ask for it in a
			// PROMPT, right now — not as a permanent field in Settings. What the user
			// types is used once; the access key the relay returns is what gets stored.
			if (msg.startsWith('RELAY_AUTH_REQUIRED:')) {
				const [, pw, totp2] = msg.split(':');
				promptRelayAuth(pw === 'true', totp2 === 'true', config?.relay ?? '');
				versionBlocked = true;
				connError = t('relayAuth.required');
				connecting = false;
				return;
			}
			// Shared mode ("Shared Pulsar for all users"): another Windows session's Pulsar
			// is this PC's host. Keep retrying quietly — the `shared-host` event brings this one
			// online the moment its session takes the host over.
			if (msg.startsWith('SHARED_STANDBY')) {
				const user = msg.slice('SHARED_STANDBY:'.length);
				connError = user ? t('shared.standbyUser', { user }) : t('shared.standby');
				connecting = false;
				return;
			}
			// This Windows user's Pulsar in another session hosts (user_host.rs): stay a
			// client here. The auto-retry takes over once that one quits.
			if (msg === 'USER_HOST_ELSEWHERE') {
				connError = t('host.otherSession');
				connecting = false;
				return;
			}
			const sharedKey = sharedHostErrorKey(msg, IS_UNIX_UI);
			if (sharedKey) {
				versionBlocked = true;
				connError = t(sharedKey);
				connecting = false;
				return;
			}
			if (msg === 'RELAY_AUTH_FAILED') {
				markRelayAuthFailed();
				versionBlocked = true;
				connError = t('relayAuth.failed');
				connecting = false;
				return;
			}
			// The relay refuses logins from this address for some minutes. A login the user just
			// typed: say it in the prompt and wait for them. Else (a stored key) keep retrying.
			if (msg === 'RELAY_AUTH_THROTTLED') {
				connError = t('relayAuth.throttled');
				if (relayAuth.open) {
					markRelayAuthFailed(true);
					versionBlocked = true;
				}
				connecting = false;
				return;
			}
			if (msg === 'RELAY_FULL') {
				connError = `${t('connErr.relayFull')} — ${t('status.willRetry')}`;
				connecting = false;
				return;
			}
			// The relay replied with a version-mismatch error during initial registration
			// (ErrCode::Protocol mapped to ConnError::IncompatibleVersion in node.rs).
			// Show the clean "update required" message and block auto-retry — every retry
			// would fail the same way and overwrite this message with the generic one.
			// (The post-registration path uses the onNodeVersionError event instead.)
			if (msg.includes('incompatible protocol version')) {
				versionBlocked = true;
				connError = t('connErr.incompatibleVersion');
			} else {
				// The sidebar shows this as the offline tooltip; the auto-retry effect below
				// keeps trying, so say so instead of presenting a dead end.
				connError = isTauri ? `${msg} — ${t('status.willRetry')}` : msg;
			}
		} finally {
			connecting = false;
			// Whatever the answer was, a login typed into the prompt is not on its way any more.
			relayAuth.busy = false;
		}
	}

	// Keep the shell's config copy in sync with Settings saves: Settings persists via
	// the core into ITS OWN config snapshot, and this copy (driving the Home screen's
	// unattended-access warning + blanked one-time password) otherwise refreshed only
	// inside goOnline() — a toggle in Settings didn't reach Home until a reconnect.
	// `configTick` bumps ONLY on CORE config saves (not UI-only twiddles like the
	// overlay-button drag or in-session stream controls) — re-fetch on it so the shell
	// reflects unattended/avatar changes without churning IPC on every UI save.
	let lastConfigTick = configTick.n;
	$effect(() => {
		if (configTick.n === lastConfigTick || isPopup || !isTauri) return;
		lastConfigTick = configTick.n;
		api.getConfig().then((c) => {
			const wasActive = config ? otpActive(config) : false;
			config = c;
			// Proactively mint an OTP when it comes back into use while online (unattended
			// access toggled OFF, or the one-time password switched back ON): the lazy
			// per-connection mint (host.rs) runs AFTER a client connects, but the client
			// needs the code before it can connect — chicken-and-egg.  Minting here makes
			// the code visible on the Home screen the instant the host is re-secured.
			// (set_config already mints it and emits `session-password`; this is the
			// fallback when that event lost the race.)
			if (!otpActive(c)) {
				selfPw = '';
			} else if (online && !wasActive && !selfPw) {
				api.newPassword().then((pw) => { selfPw = pw; }).catch(() => {});
			}
		}).catch(() => {});
	});

	// Unattended hosts must come online without a human: a machine that boots before
	// its network is up (or loses the relay) would otherwise stay offline until someone
	// clicks "Go online". While offline and not mid-attempt, retry go_online on a
	// capped backoff (3s → 12s); each attempt surfaces via the normal connecting state.
	let retryDelay = 0;
	$effect(() => {
		if (isPopup || !isTauri || online || connecting) {
			if (online) retryDelay = 0; // a real success re-arms the fresh backoff
			return;
		}
		// Do NOT auto-retry when the relay rejected us with an incompatible protocol
		// version: every attempt would fail the same way and would overwrite the
		// "update required" message with the generic "will retry" text.  The user must
		// update the app; goOnline() clears this flag when explicitly called again.
		if (versionBlocked) return;
		retryDelay = retryDelay > 0 ? Math.min(12_000, retryDelay * 2) : 3000;
		const tmr = setTimeout(goOnline, retryDelay);
		return () => clearTimeout(tmr);
	});

	// Roll a fresh one-time password (host side).
	async function refreshPw() {
		if (!online) return; // no relay session → nothing to authenticate, don't mint a password
		try {
			selfPw = await api.newPassword();
		} catch {
			/* keep the current password */
		}
	}

	// Launch splash. In the app it is a SEPARATE native window (src-tauri splash.rs) that
	// appears the moment the process starts, while this (hidden) main window loads; once the
	// UI is ready `splashDone` swaps them. The in-window splash below is only for the
	// browser preview (`bun run dev`), where there is no splash window.
	let booting = $state(true);
	// The couch's own start (Big Picture style) each time the couch comes on: at launch in
	// game mode (after the boot splash), or on switching to game mode / turning couch on.
	let couchSplash = $state(false);
	let couchWas = false;
	$effect(() => {
		const on = couchOn && !booting;
		if (on && !couchWas) couchSplash = true;
		if (!on && !booting) couchSplash = false;
		couchWas = on;
	});
	let splashOn = $state(!isTauri);
	// Resolves once the launch splash has fully faded out. The CLI `--connect` auto-connect
	// awaits this before kicking off the actual network connect, so the Connecting screen
	// (with the real P2P/relay milestone) is shown AFTER the splash instead of a fast LAN
	// connect finishing behind the splash and jumping straight to video.
	let splashGone: () => void = () => {};
	const splashDone = new Promise<void>((resolve) => (splashGone = resolve));
	// Startup capability probe (encoders+decoders, re-run every launch): the splash
	// holds until it lands so the UI never shows un-gated options. Safety-capped in
	// boot() so a hung probe can't block startup.
	const capsReady = new Promise<void>((resolve) => {
		if (!isTauri) return resolve();
		onLocalCaps(() => resolve());
		api.localCaps()
			.then((c) => {
				if (c) resolve();
			})
			.catch(() => {});
	});
	// CLI --connect auto-connect: a one-shot, target-scoped password to auto-submit if
	// the kiosk host asks for one. Keyed by the auto-connect target id so it can NEVER
	// answer a later/unrelated host's prompt, and cleared after the first submit so a
	// wrong-password re-fire (or a second connect) falls through to the normal modal.
	let autoPw: { id: string; pw: string } | null = null;

	// Tabs a non-kiosk CLI connect opened (`--connect` shortcut). When they are all gone and
	// nothing else is open, Pulsar goes back to the tray (instance.rs `cli_session_done`) —
	// only if one of them really ran: a failed connect keeps its error on screen.
	let trayTabs = $state<number[]>([]);
	let trayTabsRan = false;

	/** CLI `--connect`: at launch (`cold`) or handed over by a later launch while running. */
	function startCliConnect(ac: AutoConnectTarget, o: { cold: boolean; returnToTray: boolean }) {
		// A host-only Pulsar never connects out: say so instead of silently showing Home.
		if (hostOnly) {
			sm.connectErr = t('cli.hostOnly');
			return;
		}
		if (ac.pw) autoPw = { id: ac.id, pw: ac.pw };
		const m = ac.mode === 'game' ? 'game' : 'remote';
		// A CLI `--mode game` launch enters the gaming personality (transient — not persisted to
		// ui.appMode, it's a launch-time override), so the user lands on the gaming home after.
		// A handed-over connect switches it only while nothing else is open.
		if (o.cold || sm.sessions.length === 0) mode = m;
		const gameId = m === 'game' ? (ac.app || '') : '';
		const before = new Set(sm.sessions.map((s) => s.tabId));
		// Cold start: show the splash, THEN the Connecting screen. The session is created now (so
		// the splash fades onto the Connecting screen, not the home view), but `holdConnecting`
		// defers the real network connect until the splash is gone — so the P2P/relay milestone
		// is on-screen instead of a fast connect finishing unseen. An open session to the same
		// device is focused instead of opened twice (startConnect's de-dup).
		void sm.startConnect(
			{ name: ac.app || t('home.remoteDevice'), id: ac.id },
			m,
			gameId,
			o.cold ? { holdConnecting: splashDone } : {}
		);
		const tab = sm.activeTab;
		if (typeof tab !== 'number' || before.has(tab)) return;
		// Keyboard capture engages at once, as on a `--connect` start (armed in Rust there).
		if (!o.cold) api.armCliEngage().catch(() => {});
		// Begin fullscreen so the host fills the screen with no app chrome. Toggle off with
		// Ctrl+Shift+F11; `--nofullscreen` opts out (dev test loops / embedded).
		if (!ac.nofullscreen) sm.enterFullscreenAuto();
		if (o.returnToTray) trayTabs = [...trayTabs, tab];
	}

	$effect(() => {
		if (trayTabs.length === 0) return;
		const live = sm.sessions.filter((s) => trayTabs.includes(s.tabId));
		if (live.some((s) => s.phase === 'active')) trayTabsRan = true;
		if (live.length > 0) return;
		const ran = trayTabsRan;
		trayTabs = [];
		trayTabsRan = false;
		// Another session still open: the user is working in Pulsar, leave the window be.
		if (ran && sm.sessions.length === 0) api.cliSessionDone(hostSessions.length === 0).catch(() => {});
	});
	const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

	async function boot() {
		if (typeof window === 'undefined') {
			splashGone();
			return;
		}
		// Only the popups the user is meant to act on now (approve / files) are pulled forward.
		// The connections window and toasts are placed by Rust: a game session opens the
		// connections window MINIMIZED, and showing + focusing it here once its page loaded
		// restored it over the streamed game and took the game's focus. Toasts never focus.
		if ((approveReq || filesReq) && isTauri) {
			try {
				const { getCurrentWindow } = await import('@tauri-apps/api/window');
				const w = getCurrentWindow();
				await w.show();
				await w.setFocus();
			} catch {
				/* carry on */
			}
		}
		if (isPopup) {
			// The popup windows (approve / connections) have no splash.
			booting = false;
			splashOn = false;
			splashGone();
			return;
		}
		// Window is up now → keep the splash visible a beat AND until the startup
		// capability probe + the active language dictionary land (≤5 s cap each), then
		// cross-fade to the UI (so the first real paint is never a flash of raw keys).
		// Splash milestones (local startup only — relay + update check run in parallel and
		// never hold the splash): mounted → the language → then the encoder probe, if it's
		// still running.
		if (isTauri) {
			let capsDone = false;
			void capsReady.then(() => (capsDone = true));
			void api.splashUi().catch(() => {});
			void Promise.race([i18nReady, wait(5000)]).then(() => {
				if (!capsDone) void api.splashEncoder().catch(() => {});
			});
		}
		await Promise.all([
			// The splash window is already up in the app; the browser preview's in-window
			// splash keeps its short minimum so it doesn't just blink.
			isTauri ? Promise.resolve() : wait(1300),
			Promise.race([capsReady, wait(5000)]),
			Promise.race([i18nReady, wait(5000)])
		]);
		if (isTauri) {
			// No rAF here: WebKitGTK doesn't run animation frames for a HIDDEN window, so
			// waiting on one stalls until the Rust fallback (that was the old slow launch).
			await api.splashDone().catch(() => {});
		}
		booting = false; // start the opacity fade
		await wait(500);
		splashOn = false; // unmount once faded
		splashGone(); // release the held --connect auto-connect (Connecting screen now visible)
	}

	onMount(async () => {
		initCaps();
		boot();
		if (!isPopupOnly) {
			hostOnly = await api.hostOnly().catch(() => false);
			if (hostOnly) mode = 'remote';
		}
		if (!isPopupOnly) void tw.init();
		if (isPip) void pipw.init();
		// The window shortcuts (issue #18): from the input hook (in control / focused) — the
		// window owning the input acts — and from this webview's own keys otherwise.
		if (!isPopupOnly && isTauri) {
			await onShortcut((name) => {
				if (tw.ownsInput) runShortcut(name, () => windowShortcut(name));
			});
			window.addEventListener('keydown', (e) => {
				const name = shortcutOf(e);
				if (!name) return;
				e.preventDefault();
				runShortcut(name, () => windowShortcut(name));
			});
		}
		// The PiP window hands a session back: the placeholder tab here becomes it again.
		if (!isPopupOnly && !isPip && isTauri) {
			await onPipReturn((to, play, session) => {
				if (to === myLabel) sm.fromPip(play, session);
			});
			// "Small window when minimized" (Settings → General, default on): minimizing this
			// window sends the session on screen (the active tab / the focused pane) to a PiP.
			const { getCurrentWindow } = await import('@tauri-apps/api/window');
			const me = getCurrentWindow();
			let wasMin = false;
			await me.onResized(async () => {
				const min = await me.isMinimized().catch(() => false);
				if (min && !wasMin && ui.pip && ui.pipAutoMinimize) {
					const tab = sm.splitMode === 'off' ? sm.activeTab : sm.panes[sm.focusedPane];
					if (typeof tab === 'number' && sm.canPip(tab)) void sm.toPip(tab);
				}
				wasMin = min;
			});
		}
		if (isTabWin && isTauri) {
			// The capture's fullscreen combo (Ctrl+Shift+F11) — for this window's session.
			await onFullscreenToggle(() => {
				if (tw.ownsInput) sm.toggleFullscreen();
			});
		}
		if (isPopup) return; // approval popup: nothing else to bootstrap
		// opi5: when GPU compositing is forced on, run the present-keepalive so WebKitGTK/Mali
		// doesn't intermittently freeze the display when the page goes idle (see acKeepalive).
		if (isTauri) {
			api.forceAc()
				.then((on) => {
					if (on) import('#lib/acKeepalive.js').then((m) => m.startAcKeepalive());
				})
				.catch(() => {});
			// Flag the root when the webview is software-painted (AC off) so the gaming-mode CSS
			// strips expensive blurred shadows only there (cheap on the GPU path; keep the full look).
			api.webviewSwPainted()
				.then((sw) => document.documentElement.toggleAttribute('data-sw-ui', sw))
				.catch(() => {});
		}
		// The one-time password rotates after each successful auth (host-side) — reflect
		// the fresh code in the SelfCard immediately instead of waiting for a re-poll.
		onSessionPassword((pw) => {
			// An empty code (unattended / one-time password switched off) always applies.
			if (!config?.unattended_access || !pw) selfPw = pw;
		});
		// The relay restarted and reissued a DIFFERENT 9-digit ID (it lost its
		// pubkey→id map). goOnline() reads the ID once, so without this the Home
		// screen would keep showing the dead old one. Adopt the rotated ID live.
		onNodeId((id) => {
			if (online) selfId = id;
		});
		// The relay we registered with advertises E2E as required (v4 policy). Pulsar always
		// encrypts, so this only lights the "relay forces E2E" lock badge in Settings → Network.
		onRelayE2e((required) => {
			relayAuth.e2eRequired = required;
		});
		// The relay was redeployed with a newer protocol version while we were
		// already online. The Rust backend has taken the node offline; mirror that
		// in the UI so the user sees the "update required" message instead of a
		// stale (unreachable) ID. Auto-retry is intentionally NOT triggered here
		// (every re-register would be refused too) — the user must update first.
		// Shared mode: this session took the PC's host over (go online now) or handed it to
		// the session that is active now (show standby; the retry loop keeps polling).
		onSharedHost((e) => {
			if (e.held) {
				if (!online && !connecting) goOnline();
			} else {
				online = false;
				selfId = '—';
				selfPw = '';
				connError = e.holder ? t('shared.standbyUser', { user: e.holder }) : t('shared.standby');
			}
		});
		// Shared mode: the saved-devices list is machine-wide (Rust file), not this user's
		// webview storage.
		loadSharedPeers().catch(() => {});
		onNodeVersionError(() => {
			versionBlocked = true;
			online = false;
			selfId = '—';
			selfPw = '';
			connError = t('connErr.incompatibleVersion');
		});
		// Sync the persisted tray preference into the Rust backend BEFORE going online (it
		// has no dependency on being online) so CloseRequested knows whether to hide-to-tray
		// or quit even while the startup relay registration is still in flight. If the relay
		// is unreachable, goOnline blocks for its full timeout; a close during that window
		// would otherwise hide-to-tray for a user who disabled it, leaving a ghost process.
		api.setTray(ui.tray).catch(() => {});
		api.setWindowPinEnabled(ui.windowPin).catch(() => {});
		api.setPipEnabled(ui.pip).catch(() => {});
		api.setWindowAlphaPrefs(ui.opacity, ui.opacityDefault).catch(() => {});
		pushShortcuts();
		api.setPadWake(ui.padWake).catch(() => {});
		api.setPadBackground(ui.padBackground).catch(() => {});
		api.setClientAwake(ui.clientAwake).catch(() => {});
		api.setDs5Settings($state.snapshot(ui.ds5)).catch(() => {});
		// The per-pad controller settings live in memory only on the Rust side: push the saved
		// ones before any session (else they apply only once a Controllers panel is opened).
		api.setControllerOrder($state.snapshot(ui.controllerOrder) as string[]).catch(() => {});
		api.setControllerEmulation($state.snapshot(ui.controllerEmulation) as Record<string, string>).catch(() => {});
		api.setControllerRumble($state.snapshot(ui.controllerRumble) as Record<string, string>).catch(() => {});
		api.setDisabledControllers(Object.keys($state.snapshot(ui.controllerDisabled))).catch(() => {});
		api.setDs5HeadsetVolume(
			$state.snapshot(ui.headsetVolume) as Record<string, number>,
			$state.snapshot(ui.headsetBoost ?? {}) as Record<string, boolean>
		).catch(() => {});
		api.setClipboardSync(ui.clipboardSync).catch(() => {});
		await goOnline();
		// Surface incoming connections on the host UI.
		await onSessionEvent((e) => {
			if (e.kind === 'request') {
				activity = [t('activity.wants', { peer: e.peer }), ...activity].slice(0, 8);
			} else if (e.kind === 'connected') {
				// Keyed by sid: a 2nd session from the same device adds a row, not replace.
				if (!hostSessions.some((s) => s.sid === e.sid))
					hostSessions = [...hostSessions, { sid: e.sid, peer: e.peer, since: Date.now() }];
				activity = [t('activity.connected', { peer: e.peer }), ...activity].slice(0, 8);
			} else if (e.kind === 'disconnected') {
				hostSessions = hostSessions.filter((s) => s.sid !== e.sid);
				activity = [t('activity.left', { peer: e.peer }), ...activity].slice(0, 8);
			} else if (e.kind === 'rejected') {
				activity = [t('activity.rejected', { peer: e.peer }), ...activity].slice(0, 8);
			} else if (e.kind === 'launch') {
				activity = [t('activity.launch', { peer: e.peer, detail: e.detail }), ...activity].slice(0, 8);
			} else if (e.kind === 'stream') {
				activity = [t('activity.stream', { peer: e.peer, detail: e.detail }), ...activity].slice(0, 8);
			}
		});
		// Host role: a connecting CLIENT pushed its identity (name/avatar, peer-keyed
		// by its device id) — cache it so recents / LAN / devices show who it is.
		// Client-side pushes use a play id ("3") as the peer key; only real device
		// ids (9 digits / an address) belong in the cache.
		const isDeviceId = (p: string) => /^\d{9}$/.test(p.replace(/\s/g, '')) || /[.:]/.test(p);
		await onPeerAvatar((e) => {
			if (isDeviceId(e.peer)) setPeerIdentity(e.peer, { avatar: e.dataUrl });
		});
		await onPeerName((e) => {
			if (isDeviceId(e.peer)) setPeerIdentity(e.peer, { name: e.name });
			hostNames = { ...hostNames, [e.peer]: e.name };
		});
		// A connecting client pushed its OWN device id — show it in the connect-tab list
		// instead of its ip:port (direct/same-LAN connects, where the peer key is an addr).
		await onPeerId((e) => {
			hostClientIds = { ...hostClientIds, [e.peer]: e.id };
		});
		// Controller PS/Guide button (always-on watcher): toggle gaming mode on/off, but
		// ONLY when idle — never while connecting/in a client session or hosting one, and
		// never in the approval popup. In gaming mode this leaves it; from remote it enters.
		await onGuideToggle(() => {
			if (isPopup) return;
			// Couch on screen: the Guide button opens its quick menu (like a console's home
			// button); leaving gaming mode is an entry there.
			if (couchOn && sm.activeTab === 'home' && sm.splitMode === 'off') {
				couchMenu.open = !couchMenu.open;
				return;
			}
			toggleMode(); // a no-op while a connection is open (modeLocked)
		});
		// Settings → "wake on controller": the Guide/PS button brought the hidden/background
		// window forward (Rust did the show/focus) — land in gaming mode (never toggle out).
		await onPadJoined((e) => {
			padLocks = { ...padLocks, [e.uuid]: e.play_id };
			if (!padUuids.includes(e.uuid)) padUuids = [...padUuids, e.uuid];
			api.renderToast(e.play_id, t('split.joined', { n: e.pane + 1, name: e.name })).catch(() => {});
		});
		await onPadWake(() => {
			if (isPopup) return;
			// A PS press during a session belongs to the game (Rust skips the wake then too).
			if (sm.sessions.length > 0) return;
			if (mode !== 'game') toggleMode();
		});
		// Controller connected → toast (only when idle; in a session it's surfaced in-overlay).
		await onControllerConnected((e) => {
			if (sm.sessions.length > 0) return;
			padToast = e;
			clearTimeout(padToastTimer);
			padToastTimer = setTimeout(() => (padToast = null), 4500);
		});
		// A controlled client asked to reverse direction — connect back to it so the
		// roles swap (it must be online/serving for this to land).
		// A --host-only instance never connects out (it offers hosting only).
		await onReverseRequest((e) => {
			const back = reverseConnectBack(hostOnly, e.id);
			if (!back) {
				api.uiLog(`reverse request from ${e.id}: ignored (host-only or no id)`).catch(() => {});
				return;
			}
			api.uiLog(`reverse request from ${back}: connecting back`).catch(() => {});
			sm.startConnect({ name: t('home.remoteDevice'), id: back }, 'remote').catch((err) =>
				api.uiLog(`reverse connect-back failed: ${err}`).catch(() => {})
			);
		});
		// Client (Linux native): Ctrl+Shift+F11 (evdev-captured, so it never reaches the
		// webview as a keydown) — toggle fullscreen (SAME action as the button + F11). The
		// shell F11/Ctrl+Shift+F11 (unengaged app) is a separate $effect window listener below.
		await onFullscreenToggle(() => {
			if (tw.ownsInput) sm.toggleFullscreen(); // the combo was for a session in THIS window
		});
		// A host is asking us for a password — show the prompt (a re-fire means the
		// previous password was wrong).
		await onAuthPrompt((e) => {
			// Auto-connect: answer the kiosk host's FIRST password prompt without UI, but
			// only for the CLI target itself (same despaced id/ip:port matching as closePwFor)
			// and only ONCE — clear it so a wrong-password re-fire, a reverse-direction connect,
			// or a manual connect to a different host falls through to the interactive modal.
			// Never a 2FA code: that is the user's authenticator, not the CLI password.
			if (autoPw && e.kind !== 'totp') {
				const want = autoPw.id.replace(/\s/g, '');
				const p = e.peer.replace(/\s/g, '');
				if (p === want || p.startsWith(want + ':') || want.startsWith(p + ':')) {
					const pw = autoPw.pw;
					autoPw = null;
					// Auto-submit is instant: no need to pause the timeout (no human delay).
					api.submitPassword(e.req, pw).catch(() => {});
					return;
				}
			}
			// A re-fire for the connection currently being checked (same peer, fresh req) means
			// the previous password was wrong — replace the head's req in place and flag the error.
			// Match on the SPECIFIC req we submitted (pwCheckingReq), not just the peer: two
			// concurrent connects to the same peer id would otherwise swap the wrong head.
			if (pwPrompt && pwChecking && pwPrompt.req === pwCheckingReq && pwPrompt.peer === e.peer) {
				// Auth is still interactive — keep the pause alive. Same kind again = the answer
				// was wrong (a password re-ask, or a 2FA retry); password → code = the password
				// passed and this host also wants its 2FA code.
				sm.notifyAuthStart(e.peer);
				const sameKind = e.kind === pwPrompt.kind;
				pwQueue = [{ req: e.req, peer: e.peer, kind: e.kind }, ...pwQueue.slice(1)];
				pwError = !sameKind ? '' : e.kind === 'totp' ? t('pw.totpError') : t('pw.error');
				if (!sameKind) pwInput = '';
				pwChecking = false;
				pwCheckingReq = null;
				return;
			}
			// Otherwise it's a (possibly concurrent) new connection's prompt — queue it. If it
			// becomes the visible head, arm the inputs for it.
			// Pause this connection's timeout: the user now has unlimited time to type the
			// password or wait for the host operator to click Allow/Deny.
			sm.notifyAuthStart(e.peer);
			const wasEmpty = pwQueue.length === 0;
			pwQueue = [...pwQueue, { req: e.req, peer: e.peer, kind: e.kind }];
			if (wasEmpty) {
				pwInput = '';
				pwChecking = false;
				pwError = e.retry && e.kind === 'totp' ? t('pw.totpError') : '';
			}
		});
		// CLI `--connect <id|ip>`: initiate a session on startup (kiosk / automated test).
		// `--mode game` + `--app <name|id>` start a game session; an empty/Desktop app in
		// game mode streams the whole desktop (host's tolerant on_launch match launches
		// nothing). Remote mode always carries an empty gameId.
		const ac = await api.autoConnectTarget().catch(() => null);
		// A later launch (a `--connect` shortcut while Pulsar runs, instance.rs) queues its
		// target; take it on the event, and once now for any that came while this UI loaded.
		const takeCli = async () => {
			for (const c of await api.takeCliConnects().catch(() => [] as CliConnect[]))
				startCliConnect(c.target, { cold: false, returnToTray: c.returnToTray });
		};
		await onCliConnect(() => void takeCli());
		void takeCli();
		if (ac && ac.id) {
			// Appliance/kiosk (CLI --connect): update on BOOT, before connecting. If an
			// update installs, the app relaunches and never reaches startConnect below;
			// otherwise we continue into the session. `timeoutMs` keeps the manifest
			// fetch quick when the endpoint is unreachable; `overallTimeoutMs` bounds the
			// whole flow so a stalled download (flaky Wi-Fi, throttling, half-open TCP)
			// can't hang the boot path before connect. Mid-session is never interrupted
			// (this is the launch path only).
			await silentUpdateCheck({
				timeoutMs: 8000,
				overallTimeoutMs: 60000,
				// startConnect runs only after this resolves, but a peer can connect to
				// this host (incoming control) during the manifest fetch — abort the
				// install so we never tear down a session that began in the gap.
				isBusy: () => sm.sessions.length > 0 || hostSessions.length > 0
			});
			// Not `--kiosk` (a desktop shortcut): back to the tray when the session ends.
			startCliConnect(ac, { cold: true, returnToTray: !ac.kiosk });
		}
		// Auto-update: only when this launch is IDLE (no CLI --connect into a live
		// session) — the updater must never interrupt a remote session. Deferred a few
		// seconds so it never delays first paint / the splash. Self-swallows all errors.
		if (!(ac && ac.id)) {
			// Restore the gaming-mode fullscreen preference on a normal (non-kiosk) launch:
			// if the user last left game mode fullscreen, reopen fullscreen. The window is
			// already shown (boot()) and goOnline() has completed, so the OS-level
			// fullscreen sticks. Scoped to game mode so remote never reopens fullscreen.
			if (mode === 'game' && ui.gamingFullscreen && !sm.fullscreen) sm.toggleFullscreen();
			setTimeout(() => {
				// Consent-based UX (default): surface the update in the chrome badge +
				// modal; download/install only on user action. The autoUpdate setting
				// (default OFF) restores the silent install, still session-guarded.
				void checkForUpdateUi(() => sm.sessions.length > 0 || hostSessions.length > 0);
			}, 3000);
			// The boot check runs once; a launch left open for days re-checks hourly (idle only).
			startPeriodicUpdateCheck(() => sm.sessions.length > 0 || hostSessions.length > 0);
		}
	});

	// Theme lives in the shared `theme` store (persisted + cross-window via a storage
	// event), so every window — main and the approval/connections popups — reflects
	// the current theme and follows live toggles. Reading `theme.dark` here makes this
	// re-apply whenever any window changes it.
	$effect(() => {
		document.documentElement.setAttribute('data-theme', theme.dark ? 'dark' : 'light');
	});

	// Keep <html lang> in sync so CSS text-transform uses the right casing rules
	// (Turkish lowercase i uppercases to a dotted İ — wrong for English copy).
	$effect(() => {
		document.documentElement.lang = i18n.lang;
	});

	// Native-video occlusion: when the active tab is a native session whose child window
	// is actually painting over the webview (`play-ready` landed), the entire webview is
	// hidden behind it — so every decorative CSS animation (Connect pulse rings, LAN radar,
	// session veils, spinners) is just wasted repaint work (≈0.5 core of software rendering
	// on the Pi). Flag the root with `data-occluded` so app.css pauses those animations.
	// This ONLY suspends visual repaint: the process, all event handling, tab switching,
	// and the active-session input rAF pump keep running. Cleared the instant the active
	// tab leaves the native session (home/another tab) or the session ends.
	// A webview modal is up over a session (split picker, password prompt, update…): the
	// native video is hidden for it (occludeNative) and the webview must paint again.
	const webModalUp = $derived(
		showSplitPicker ||
			modalCount.n > 0 ||
			!!pwPrompt ||
			showInputAssign ||
			showSplitSetup ||
			(updateStore.open && updateStore.available)
	);
	$effect(() => {
		// In split mode the panes only tile PART of the window (chrome/tabs + any empty
		// PaneConnect cells stay visible), so the webview is never fully occluded — keep
		// repaint live. Single-tab mode is unchanged.
		const s = sm.sessions.find((x) => x.tabId === sm.activeTab);
		const occluded =
			sm.splitMode === 'off' && !!s && !!s.native && s.phase === 'active' && !!s.ready && !webModalUp && !splitDrop && !tw.dropHover;
		// (A modal's entry animation starts at opacity 0 — paused, it would stay invisible.)
		document.documentElement.toggleAttribute('data-occluded', occluded);
	});

	// The next launch's splash window paints in the look (and language) the app was last left in.
	$effect(() => {
		if (!isTauri || isPopup) return;
		void api
			.setSplashTheme((theme.dark ? 'dark' : 'light') + (mode === 'game' ? ' game' : '') + ' lang=' + i18n.lang)
			.catch(() => {});
	});

	// Give the whole app a gaming look (cyan accent) while the app is in gaming mode OR
	// a game-stream session is the active tab; revert as soon as both are false.
	$effect(() => {
		// Split mode: every pane is the SAME fixed personality, so the gaming look follows
		// `sm.splitSessionMode` (NOT the focused pane). Single-tab mode reads the active tab.
		if (sm.splitMode !== 'off') {
			document.documentElement.toggleAttribute(
				'data-gaming',
				mode === 'game' || sm.splitSessionMode === 'game'
			);
			return;
		}
		const s = sm.sessions.find((x) => x.tabId === sm.activeTab);
		document.documentElement.toggleAttribute(
			'data-gaming',
			mode === 'game' || (!!s && s.mode === 'game')
		);
	});

	// Gaming mode is a pure client: this device may NOT be a host. Tell the core to
	// refuse inbound (the Rust serve loop denies at auth, before any popup), and kick
	// any sessions that are already connected so "nobody is connected in gaming mode"
	// holds. Leaving gaming mode re-enables hosting. The Rust default is "serving", so
	// this only ever needs to flip it off/on.
	$effect(() => {
		if (isPopup || !isTauri) return;
		api.setHostServing(mode !== 'game').catch(() => {});
		if (mode === 'game') {
			// Authoritative kick of EVERY inbound session (covers any the UI list missed).
			api.disconnectAllPeers().catch(() => {});
			// Per-session kick converges the local list (kickPeer filters each out, so it stops
			// writing once empty). Do NOT reassign `hostSessions = []` here — this effect READS
			// hostSessions, so a fresh-array write would re-trigger itself forever (the splash-
			// stuck infinite reactive loop).
			for (const s of hostSessions) kickPeer(s.sid);
		}
	});

	// Suppress the webview's native right-click menu (the browser-like context menu
	// looks out of place in a desktop app), but keep it on editable fields so the
	// user can still cut/copy/paste in inputs.
	$effect(() => {
		const onCtx = (e: MouseEvent) => {
			const el = e.target as HTMLElement | null;
			if (el && (el.isContentEditable || el.closest('input, textarea'))) return;
			e.preventDefault();
		};
		document.addEventListener('contextmenu', onCtx);
		return () => document.removeEventListener('contextmenu', onCtx);
	});

	// Shell shortcut: F11 / Ctrl+Shift+F11 toggles IMMERSIVE fullscreen (true-fullscreen that also
	// hides the top bar everywhere, incl. the home). Fires only when keys reach the webview — i.e.
	// the unengaged app shell; an engaged session's keys are evdev/hook-captured (handled by
	// onFullscreenToggle). Ignored while typing in a field.
	$effect(() => {
		const onKey = (e: KeyboardEvent) => {
			const el = e.target as HTMLElement | null;
			if (el && (el.isContentEditable || /^(input|textarea|select)$/i.test(el.tagName))) return;
			if (e.key === 'F11') {
				// Guard auto-repeat: holding F11 fired a keydown EVERY frame → toggled fullscreen
				// over and over ("constant fullscreen"). One toggle per physical press. Also stop the
				// event so WebKitGTK/the WM never ALSO acts on F11 (its own fullscreen binding fought
				// ours, which is why F11 behaved differently). SAME action as the button.
				e.preventDefault();
				e.stopImmediatePropagation();
				if (e.repeat) return;
				sm.toggleFullscreen();
			}
		};
		window.addEventListener('keydown', onKey);
		return () => window.removeEventListener('keydown', onKey);
	});

	// Tab shortcuts (browser-style), only while no session is engaged — an engaged session's
	// keys go to the host and never reach this listener (Session.svelte stops them in the
	// capture phase). Ctrl+Tab / Ctrl+Shift+Tab cycle; Ctrl+1…8 pick the tab at that
	// position in the bar (1 = Home), Ctrl+9 the last one.
	$effect(() => {
		const onKey = (e: KeyboardEvent) => {
			if (!e.ctrlKey || e.altKey || e.metaKey) return;
			const order: ('home' | number)[] = [...(isTabWin ? [] : ['home' as const]), ...sm.sessions.map((s) => s.tabId)];
			let next: 'home' | number | undefined;
			if (e.key === 'Tab') {
				const i = Math.max(0, order.indexOf(sm.activeTab));
				next = order[(i + (e.shiftKey ? order.length - 1 : 1)) % order.length];
			} else if (!e.shiftKey && /^Digit[1-9]$/.test(e.code)) {
				const n = Number(e.code.slice(5));
				next = n === 9 ? order[order.length - 1] : order[n - 1];
			} else return;
			e.preventDefault();
			if (next !== undefined && next !== sm.activeTab) sm.activeTab = next;
		};
		window.addEventListener('keydown', onKey);
		return () => window.removeEventListener('keydown', onKey);
	});

	// Split mode: grid-cell placement for a paned session (CSS grid line numbers). Pane
	// order is row-major: h2 = [left,right]; v2 = [top,bottom]; grid4 = [TL,TR,BL,BR].
	function paneCellStyle(i: number): string {
		if (sm.splitMode === 'h2') return `grid-column:${i + 1};grid-row:1`;
		if (sm.splitMode === 'v2') return `grid-row:${i + 1};grid-column:1`;
		// grid4 (2×2)
		const col = (i % 2) + 1;
		const row = Math.floor(i / 2) + 1;
		return `grid-column:${col};grid-row:${row}`;
	}

	// Host: kick a connected SESSION (by sid, so a same-device co-op sibling survives).
	function kickPeer(sid: number) {
		api.disconnectPeer(sid).catch(() => {});
		hostSessions = hostSessions.filter((s) => s.sid !== sid);
	}

	// Keep the core's published game list in sync so connecting clients can see it.
	$effect(() => {
		if (isPopup) return;
		api.publishGames($state.snapshot(gameStore.games)).catch(() => {});
	});

	// Library import on startup too, not only when game mode opens: a host that never opens
	// game mode otherwise publishes none of its Steam / Epic / … games to clients. Once per
	// app run (game mode then skips its own automatic run), a few seconds after boot.
	onMount(() => {
		if (isPopupOnly || isPip || isTabWin || !isTauri) return;
		const t = setTimeout(() => {
			if (autoImportDue()) void importLibraries();
		}, 5000);
		return () => clearTimeout(t);
	});

	// The capture's relative-mouse sensitivity follows the setting (startup + every change,
	// from Settings or the session menu).
	$effect(() => {
		if (isPopup) return;
		api.setMouseSensitivity(ui.mouseSens).catch(() => {});
	});

	// Touchpad gestures to the host follow the setting (startup + every change).
	$effect(() => {
		if (isPopup) return;
		api.setTouchpadGestures(ui.touchpadGestures).catch(() => {});
	});

	// Free cursor (remote mode) follows the setting (startup + every change, Settings or menu).
	$effect(() => {
		if (isPopup) return;
		api.setPointerFree(ui.pointerFree).catch(() => {});
	});

	// Local OS cursor (remote mode, 0 ms latency) follows the setting.
	$effect(() => {
		if (isPopup) return;
		api.setLocalCursor(ui.localCursor).catch(() => {});
	});

	// Picture upscaling (Settings → Display) follows the setting.
	$effect(() => {
		if (isPopup) return;
		api.setUpscale(ui.upscale).catch(() => {});
	});

	// Host pointer marker (remote mode) follows the setting.
	$effect(() => {
		if (isPopup) return;
		api.setHostCursor(ui.hostCursor).catch(() => {});
	});

	// Client mic / output device picks (session menu → Ses) follow the setting.
	$effect(() => {
		if (isPopup) return;
		api.setAudioDevices(ui.micDevice ?? '', ui.speakerDevice ?? '').catch(() => {});
	});

	// Waking a sleeping PS5 host before connecting (Settings → Network) follows the setting.
	$effect(() => {
		if (isPopup) return;
		api.setWakeHosts(ui.wakeHosts !== false).catch(() => {});
		api.replaySet(ui.replay === true).catch(() => {});
	});

	// Pulsar's own volume (Settings → Display → Audio, session menu → Audio) follows the setting.
	$effect(() => {
		if (isPopup) return;
		api.setMasterVolume(ui.masterVolume ?? 100).catch(() => {});
	});

	// Ringtone of an incoming voice call (Settings → Display → Audio) follows the setting.
	$effect(() => {
		if (isPopup) return;
		api.setRingtone(ui.ringtone ?? 'classic', ui.ringtonePath ?? '').catch(() => {});
	});

	// Echo cancellation (Settings → Display → Audio) follows the setting; on unless turned off.
	$effect(() => {
		if (isPopup) return;
		api.setEchoCancel(ui.echoCancel !== false).catch(() => {});
	});

	// Experimental DS4 headset jack (Windows USB) follows the setting.
	$effect(() => {
		if (isPopup) return;
		api.setDs4Headset(ui.ds4Headset).catch(() => {});
	});

	// Keep the core's host stream settings in sync (resolution/fps/bitrate/encoder/hdr).
	$effect(() => {
		if (isPopup) return;
		const res = gameStore.host.resolution;
		const [width, height] = res === '4K' ? [3840, 2160] : res === '1080p' ? [1920, 1080] : [2560, 1440];
		api
			.setStreamSettings({
				width,
				height,
				fps: gameStore.host.fps,
				bitrate_kbps: gameStore.host.bitrate * 1000,
				encoder: ui.encoder,
				hdr: ui.hdr,
				hdr_suggest: ui.hdrSuggest !== false,
				virtual_monitor: ui.virtualMonitor === true
			})
			.catch(() => {});
	});
</script>

{#if approveReq}
	<Approve id={approveReq.id} peer={approveReq.peer} pw={approveReq.pw} />
{:else if connReq}
	<Connections />
{:else if filesReq}
	<FilesWindow playId={filesReq.id} peer={filesReq.peer} />
{:else if ghostReq !== null}
	<TabGhost title={ghostReq} />
{:else if toastReq}
	<ToastWindow />
{:else}
	{#if !isTabWin}
		<HostChat />
	{/if}
	{#if padToast}
		<div class="pad-toast" role="status">
			<span class="pt-dot"></span>
			<span class="pt-name">{padToast.name}</span>
			<span class="pt-sub">{t('toast.padConnected')}{#if padToast.battery != null} · {padToast.battery}%{/if}</span>
		</div>
	{/if}
	<div class="desktop">
	<div class="window" class:fullscreen={sm.fullscreen} class:pip={isPip} class:pip-active={isPip && pipw.active}>
		<ResizeEdges fullscreen={sm.fullscreen} />
		{#if tw.dropHover}
			<!-- A tab dragged from another Pulsar window is over this one's tab area. -->
			<div class="tab-drop-hover" aria-hidden="true"><span>{t('tab.dropHere')}</span></div>
		{/if}
		{#if couchSplash}
			<CouchSplash onDone={() => (couchSplash = false)} />
		{/if}
		{#if splashOn}
			<div class="splash" class:gone={!booting} aria-hidden="true">
				<div class="splash-mark"><PulsarMark size={76} /></div>
				<div class="splash-word">Pulsar</div>
			</div>
		{/if}
		<!-- Couch (gaming mode's TV interface) in fullscreen is a kiosk: no title bar at all;
		     its own top bar + quick menu (Guide / PS button) carry the window actions. -->
		{#if !isPip && (!sm.fullscreen || (sm.splitMode === 'off' && sm.activeTab === 'home' && !couchOn))}
			<Chrome
				title={sm.activeTab === 'home' && mode !== 'game' ? t('nav.' + view) : ''}
				gaming={mode === 'game'}
				onToggleMode={toggleMode}
				{modeLocked}
				showMode={!isTabWin && !hostOnly}
				splitMode={sm.splitMode}
				onSplit={isTabWin || hostOnly ? undefined : openSplit}
				fullscreen={sm.fullscreen}
				onToggleFullscreen={sm.toggleFullscreen}
				onUpdate={openUpdate}
				onOpenSettings={() => (splitSettingsOpen = true)}
				pinned={pin.pinned}
				onTogglePin={pin.available ? () => void pin.toggle() : undefined}
				pinMaybeIgnored={pin.maybeIgnored}
				onOpenControllers={() =>
					couchSplit
						? (showSplitSetup = true)
						: sm.splitSessionMode === 'game' && assignPanes.length
						? (showInputAssign = true)
						: (splitPadsOpen = true)}
			/>
			{#if sm.sessions.length}
				<Tabs
					sessions={sm.sessions}
					activeTab={sm.splitMode === 'off' ? sm.activeTab : (sm.panes[sm.focusedPane] ?? -1)}
					onSelect={selectTab}
					onStripDrop={sm.ungroup}
					group={sm.group ? { members: sm.group.members, shown: sm.group.shown } : null}
					onGroupSelect={sm.showGroup}
					onGroupDragOut={tw.dragGroupOut}
					onEnd={sm.endSession}
					onRename={sm.renameTab}
					showHome={!isTabWin}
					onReorder={sm.moveTab}
					canMove={sm.canMove}
					onDragOut={tw.dragOut}
					canSplit={isTabWin ? undefined : sm.canSplitWith}
					canPip={sm.canPip}
					onPip={(id) => void sm.toPip(id)}
					onPipRestore={(id) => {
						const s = sm.sessions.find((x) => x.tabId === id);
						if (s) api.pipRestore(s.playId).catch(() => {});
					}}
					{onStageDrag}
					{onStageDrop}
				/>
			{/if}
		{/if}

		<!-- svelte-ignore a11y_no_static_element_interactions -->
		<div
			class="stage"
			class:split={sm.splitMode !== 'off'}
			data-layout={sm.splitMode}
			bind:this={stageEl}
			onpointerdowncapture={isPip ? pipw.down : undefined}
			onpointermovecapture={isPip ? pipw.move : undefined}
			onpointerupcapture={isPip ? pipw.up : undefined}
		>
		{#if splitDrop}
			<div class="split-drop" data-zone={splitDrop} aria-hidden="true">
				<span>{splitDrop === 'center' ? t('tab.dropShow') : splitDrop.startsWith('pane') ? t('tab.dropPane') : t('tab.dropSplit')}</span>
			</div>
		{/if}
		<!-- Home is hidden whenever a session tab is active OR split mode is on (split has
		     no "home" pane). Single-tab flow is unchanged when splitMode==='off'. -->
		{#if !isTabWin}
		<div
			class="layer"
			class:hidden={splitPickFor == null && (sm.activeTab !== 'home' || sm.splitMode !== 'off')}
			class:picking={splitPickFor != null}
		>
			<HomeView
				nav={navItems}
				{hostOnly}
				{view}
				{mode}
				{selfId}
				{selfPw}
				{online}
				{connecting}
				{connError}
				unattended={config?.unattended_access ?? false}
				otpOff={!config?.unattended_access && !otpSwitch(config)}
				connectErr={sm.connectErr}
				{hostSessions}
				{hostClientIds}
				{hostNames}
				{activity}
				active={splitPickFor != null || (sm.activeTab === 'home' && sm.splitMode === 'off')}
				fullscreen={sm.fullscreen}
				onToggleFullscreen={sm.toggleFullscreen}
				onView={(v) => (view = v)}
				onGoOnline={goOnline}
				onRefreshPw={refreshPw}
				onDisconnect={kickPeer}
				onConnect={splitPickFor != null ? pickConnect : sm.startConnect}
				onStream={sm.startHostSession}
				onClearConnectErr={() => (sm.connectErr = '')}
				onAuthDone={closePwFor}
				splitMode={sm.splitMode}
				onSplit={openSplit}
				onToggleMode={hostOnly ? undefined : toggleMode}
				{modeLocked}
				running={sm.sessions.map((s) => ({ tabId: s.tabId, name: s.label || s.target.name }))}
				onResume={selectTab}
				pickFor={splitPickFor}
				onPickCancel={() => {
					splitPickFor = null;
					showSplitSetup = true;
				}}
			/>
		</div>
		{/if}

		{#each sm.sessions as s (s.tabId)}
			{@const paneIdx = sm.splitMode === 'off' ? -1 : sm.panes.indexOf(s.tabId)}
			<!-- Split: a session in a pane becomes a grid cell (placed by paneCellStyle); a
			     session NOT in any pane stays mounted but hidden (background tab). Single: the
			     active tab shows, the rest are CSS-hidden — exactly as before. -->
			<div
				class="layer"
				class:hidden={sm.splitMode === 'off' ? sm.activeTab !== s.tabId : paneIdx < 0}
				class:pane={paneIdx >= 0}
				class:focused={paneIdx >= 0 && paneIdx === sm.focusedPane}
				style={paneIdx >= 0 ? paneCellStyle(paneIdx) : ''}
			>
				{#if s.pip}
					<PipPlaceholder
						name={s.label || s.target.name}
						pending={s.pip === 'pending'}
						onRestore={() => api.pipRestore(s.playId).catch(() => {})}
						onShow={() => api.pipFocus(s.playId).catch(() => {})}
					/>
				{:else if s.phase === 'connecting'}
					<Connecting
						target={s.target}
						mode={s.mode}
						awaitingApproval={hasPendingPromptFor(s.target.id)}
						preparing={s.playId >= 0}
						optimizing={!!s.optimizing}
						hostRetrying={!!s.hostRetrying}
						onCancel={() => sm.endSession(s.tabId)}
					/>
				{:else}
					<SessionView
						playId={s.playId}
						target={s.target}
						mode={s.mode}
						conn={s.conn}
						wsPort={s.wsPort}
						native={s.native ?? false}
						embedded={s.embedded ?? false}
						hostCodecs={s.hostCodecs ?? []}
						hostEncoders={s.hostEncoders ?? []}
						hostDisplays={s.hostDisplays ?? []}
						{selfId}
						active={tw.ownsInput &&
							(sm.splitMode === 'off' ? sm.activeTab === s.tabId : paneIdx === sm.focusedPane)}
						adopted={!!s.adopted}
						split={sm.splitMode !== 'off'}
						windowCapture={s.windowHwnd !== undefined}
						fullscreen={sm.fullscreen}
						onToggleFullscreen={sm.toggleFullscreen}
						onPaneFocus={paneIdx >= 0 ? () => sm.focusPane(paneIdx) : undefined}
						occludeNative={webModalUp || splitDrop !== null || tw.dropHover}
						joinPrompt={joinPromptFor(s.playId, paneIdx)}
						onEnd={() => sm.endSession(s.tabId)}
						pip={isPip}
						resHold={isPip && pipw.grown}
						onPip={(on) => {
							if (isPip && !on) void tw.pipReturn();
							else if (!isPip && on) void sm.toPip(s.tabId);
						}}
						bind:this={sessionRefs[s.tabId]}
					/>
				{/if}
			</div>
		{/each}

		<!-- Split mode: an empty pane (null) shows the FULL normal connect screen for the
		     split's fixed mode — the real Home (remote) or the real gaming connect flow
		     (game), just rendered inside the cell. Clicking it focuses the pane; connecting
		     fills THAT pane via sm.connectIntoPane (which forces the split mode + auto-assigns
		     a free host monitor). The screen is wrapped in an overflow:auto box sized to the
		     cell so a cramped 2×2 scrolls instead of overflowing. -->
		{#if sm.splitMode !== 'off'}
			{#each sm.panes as pane, i (i)}
				{#if pane === null}
					<!-- svelte-ignore a11y_no_static_element_interactions -->
					<!-- svelte-ignore a11y_click_events_have_key_events -->
					<div
						class="layer pane"
						class:focused={i === sm.focusedPane}
						style={paneCellStyle(i)}
						onpointerdowncapture={() => sm.focusPane(i)}
					>
						<div class="pane-connect-scroll" class:couch={sm.splitSessionMode === 'game' && couchOn}>
							{#if sm.splitSessionMode === 'game' && couchOn}
								<CouchPane
									index={i}
									focused={i === sm.focusedPane && !showSplitSetup && !showSplitPicker && splitPickFor == null}
									onConnect={sm.connectIntoPane}
									usageFor={(id) => sm.paneUsageFor(id)}
									onFetched={closePwFor}
									onChoose={() => {
										showSplitSetup = false;
										sm.focusPane(i);
										splitPickFor = i;
									}}
								/>
							{:else if sm.splitSessionMode === 'game'}
								<PaneGameConnect
									index={i}
									focused={i === sm.focusedPane}
									onConnect={sm.connectIntoPane}
									usageFor={(id) => sm.paneUsageFor(id)}
									onFetched={closePwFor}
								/>
							{:else}
								<Home
									connectOnly
									{selfId}
									{selfPw}
									{online}
									{connecting}
									unattended={config?.unattended_access ?? false}
									{hostSessions}
									{hostClientIds}
									{hostNames}
									{activity}
									debug={ui.debug}
									onConnect={(t, _m, g) => sm.connectIntoPane(i, t, 'remote', g)}
								/>
							{/if}
						</div>
					</div>
				{/if}
			{/each}
		{/if}
		</div>

		{#if isPip && pipw.grown && sm.sessions[0]}
			<PipBar
				active={pipw.active}
				pinned={pin.pinned}
				speakerOn={pipSpeaker}
				unread={pipw.unread}
				monitors={sm.sessions[0].hostDisplays ?? []}
				monitor={pipMonitor}
				onMonitor={(idx) => {
					pipSession()?.pipSetMonitor(idx);
					pipMonitor = idx;
				}}
				onMenu={() => {
					pipw.unread = 0;
					pipSession()?.pipToggleMenu();
				}}
				onRestore={() => void tw.pipReturn()}
				onTogglePin={pin.available ? () => void pin.toggle() : undefined}
				onSpeaker={() => {
					const ref = pipSession();
					ref?.pipToggleSpeaker();
					// The switch flips at once; read it back on the next tick.
					setTimeout(() => (pipSpeaker = ref?.pipSpeakerOn() ?? pipSpeaker), 0);
				}}
				onEnd={() => sm.sessions[0] && sm.endSession(sm.sessions[0].tabId)}
			/>
		{/if}

		{#if pwPrompt}
			<PasswordModal
				kind={pwPrompt.kind}
				bind:pwInput
				{pwError}
				{pwChecking}
				onSubmit={submitPw}
				onCancel={cancelPw}
			/>
		{/if}

		<!-- Installing restarts the app, which ends every open session (ours and the ones this
		     machine hosts): the modal says so. -->
		<UpdateModal openSessions={sm.sessions.length + hostSessions.length} nav={mode === 'game'} hidden={couchOn} />
		<!-- Relay authentication prompt: shown only when a relay actually demands a
		     credential. What the user types is used for that one registration; the relay's
		     access key is what persists, so this is a once-per-device dialog. -->
		<RelayAuthModal onSubmit={(password, totp) => goOnline({ password, totp })} />

		{#if splitSettingsOpen}
			<Modal title={t('nav.settings')} wide onClose={() => (splitSettingsOpen = false)}>
				<Settings onReconnect={goOnline} />
			</Modal>
		{/if}
		{#if splitPadsOpen}
			<Modal title={t('controllers.title')} onClose={() => (splitPadsOpen = false)}>
				<Controllers />
			</Modal>
		{/if}
		{#if showSplitPicker}
			<SplitPicker
				splitMode={sm.splitMode}
				entryMode={splitEntryMode}
				onPick={(layout) => {
					sm.setLayout(layout, splitEntryMode);
					if (couchOn && splitEntryMode === 'game') showSplitSetup = true;
				}}
				onExit={() => sm.exitSplit()}
				onClose={() => (showSplitPicker = false)}
			/>
		{/if}

		<!-- Split bottom bar: in split mode the top chrome is hidden while fullscreen (the kiosk's
		     default), leaving no way to change layout / exit split / drop fullscreen. Show a slim bar
		     BELOW the pane grid — a flex sibling AFTER .stage, so it sits in a video-free strip (the
		     Linux native render fills only the panes above it). Shown only when the top bar is hidden
		     (split + fullscreen) so the two never appear at once. -->
		{#if sm.splitMode !== 'off' && sm.fullscreen}
			<div class="split-bar" data-couchui>
				<button class="sb-btn danger" onclick={() => sm.exitSplit()}>
					<Icon name="x" size={15} />{t('split.exit')}
				</button>
				<button class="sb-btn" onclick={openSplit}>
					<Icon name="split" size={15} />{t('chrome.split')}
				</button>
				<button class="sb-btn" onclick={sm.toggleFullscreen}>
					<Icon name="expand" size={15} />{t('gaming.fullscreen')}
				</button>
				{#if couchSplit}
					<button class="sb-btn" onclick={() => (showSplitSetup = true)}>
						<Icon name="gaming" size={15} />{t('couch.splitSetup')}
					</button>
				{:else if sm.splitSessionMode === 'game' && assignPanes.length >= 2}
					<button class="sb-btn" onclick={() => (showInputAssign = true)}>
						<Icon name="gaming" size={15} />{t('chrome.inputAssign')}
					</button>
				{/if}
			</div>
		{/if}
		{#if showSplitSetup && couchSplit}
			<SplitSetup
				panes={setupPanes}
				layout={sm.splitMode === 'off' ? 'h2' : sm.splitMode}
				onPick={(i) => {
					// "Choose host": the couch home, limited to picking, for screen i.
					showSplitSetup = false;
					sm.focusPane(i);
					splitPickFor = i;
				}}
				onLayout={() => {
					showSplitSetup = false;
					openSplit();
				}}
				onExit={() => {
					showSplitSetup = false;
					sm.exitSplit();
				}}
				onClose={() => (showSplitSetup = false)}
			/>
		{/if}
		{#if showInputAssign}
			<InputAssign panes={assignPanes} onClose={() => (showInputAssign = false)} />
		{/if}
	</div>
	</div>
{/if}

<style>
	/* Split bottom bar — a flex strip BELOW the pane grid (so it never overlaps the panes' native
	   video on Linux), shown only when the top chrome is hidden (split + fullscreen). */
	.split-bar {
		flex: none;
		display: flex;
		align-items: center;
		justify-content: center;
		gap: 10px;
		height: 46px;
		padding: 0 14px;
		border-top: 1px solid var(--border);
		background: var(--surface);
		z-index: 2;
	}
	.sb-btn {
		display: inline-flex;
		align-items: center;
		gap: 7px;
		height: 32px;
		padding: 0 14px;
		font-size: 13px;
		font-weight: 600;
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		background: var(--surface-2);
		color: var(--text);
		cursor: pointer;
		transition:
			background var(--dur) var(--ease),
			color var(--dur) var(--ease);
	}
	.sb-btn:hover {
		background: var(--surface-3);
	}
	.sb-btn.danger:hover {
		background: #e81123;
		border-color: #e81123;
		color: #fff;
	}
	/* Couch: the split bar and the pane frames in the couch look (dark, white accents). */
	:global(:root[data-couch]) .split-bar {
		height: 54px;
		gap: 12px;
		border-top: 1px solid rgb(255 255 255 / 0.08);
		background: oklch(0.12 0.015 260);
	}
	:global(:root[data-couch]) .sb-btn {
		height: 38px;
		padding: 0 18px;
		font-size: 14px;
		border: 1px solid rgb(255 255 255 / 0.16);
		border-radius: 19px;
		background: rgb(255 255 255 / 0.08);
		color: #fff;
	}
	:global(:root[data-couch]) .sb-btn:hover {
		background: rgb(255 255 255 / 0.16);
	}
	:global(:root[data-couch]) .stage.split .layer.pane.focused {
		outline: 3px solid #fff;
		outline-offset: -3px;
	}
	.pane-connect-scroll.couch {
		padding: 0;
		overflow: hidden;
		background: none;
	}
	.stage {
		position: relative;
		flex: 1;
		min-height: 0;
	}
	/* "Drop the tab here": over the whole window while another window's tab hovers it (the
	   native video is hidden meanwhile so this shows). */
	.tab-drop-hover {
		position: absolute;
		z-index: 50;
		inset: 6px;
		display: grid;
		place-items: center;
		pointer-events: none;
		border: 2px dashed var(--accent);
		border-radius: 10px;
		background: color-mix(in srgb, var(--accent) 16%, transparent);
		color: var(--accent-ink);
		font-size: 14px;
		font-weight: 600;
		animation: drop-pulse 1s ease-in-out infinite alternate;
	}
	.tab-drop-hover span {
		padding: 5px 12px;
		border-radius: 8px;
		background: var(--surface);
		box-shadow: 0 2px 10px rgb(0 0 0 / 0.2);
	}
	@keyframes drop-pulse {
		from {
			background: color-mix(in srgb, var(--accent) 10%, transparent);
		}
		to {
			background: color-mix(in srgb, var(--accent) 24%, transparent);
		}
	}
	/* Drag-to-split preview: the part of the session area the dragged tab would take. */
	.split-drop {
		position: absolute;
		z-index: 20;
		display: grid;
		place-items: center;
		pointer-events: none;
		border: 2px solid var(--accent);
		border-radius: var(--r-md, 10px);
		background: color-mix(in srgb, var(--accent) 18%, transparent);
		color: var(--accent-ink);
		font-size: 14px;
		font-weight: 600;
		transition:
			inset 0.12s var(--ease),
			opacity 0.12s;
		inset: 8px;
	}
	.split-drop[data-zone='left'] {
		inset: 8px 50% 8px 8px;
	}
	.split-drop[data-zone='right'] {
		inset: 8px 8px 8px 50%;
	}
	.split-drop[data-zone='top'] {
		inset: 8px 8px 50% 8px;
	}
	.split-drop[data-zone='bottom'] {
		inset: 50% 8px 8px 8px;
	}
	/* Split: the pane under the pointer (h2 = columns, v2 = rows, grid4 = quarters). */
	.stage[data-layout='h2'] .split-drop[data-zone='pane0'] {
		inset: 8px 50% 8px 8px;
	}
	.stage[data-layout='h2'] .split-drop[data-zone='pane1'] {
		inset: 8px 8px 8px 50%;
	}
	.stage[data-layout='v2'] .split-drop[data-zone='pane0'] {
		inset: 8px 8px 50% 8px;
	}
	.stage[data-layout='v2'] .split-drop[data-zone='pane1'] {
		inset: 50% 8px 8px 8px;
	}
	.stage[data-layout='grid4'] .split-drop[data-zone='pane0'] {
		inset: 8px 50% 50% 8px;
	}
	.stage[data-layout='grid4'] .split-drop[data-zone='pane1'] {
		inset: 8px 8px 50% 50%;
	}
	.stage[data-layout='grid4'] .split-drop[data-zone='pane2'] {
		inset: 50% 50% 8px 8px;
	}
	.stage[data-layout='grid4'] .split-drop[data-zone='pane3'] {
		inset: 50% 8px 8px 50%;
	}
	.split-drop span {
		padding: 6px 12px;
		border-radius: 8px;
		background: var(--surface);
		box-shadow: 0 2px 10px rgb(0 0 0 / 0.2);
	}
	.layer {
		position: absolute;
		inset: 0;
		display: flex;
	}
	.layer.hidden {
		display: none;
	}
	/* Split set-up's "Choose host": the couch home covers the whole split stage. */
	.stage.split .layer.picking {
		position: absolute;
		inset: 0;
		z-index: 20;
	}
	/* ── Split mode ───────────────────────────────────────────────────────────────
	   The stage becomes a CSS grid; each pane (a paned session OR an empty connect screen)
	   is a RELATIVE grid item placed by inline grid-column/grid-row. Background sessions
	   (mounted but not in a pane) keep the absolute+hidden treatment. */
	.stage.split {
		display: grid;
		gap: 2px;
		background: var(--border);
	}
	.stage.split[data-layout='h2'] {
		grid-template-columns: 1fr 1fr;
		grid-template-rows: 1fr;
	}
	.stage.split[data-layout='v2'] {
		grid-template-columns: 1fr;
		grid-template-rows: 1fr 1fr;
	}
	.stage.split[data-layout='grid4'] {
		grid-template-columns: 1fr 1fr;
		grid-template-rows: 1fr 1fr;
	}
	/* A paned cell sits in the grid flow (not absolutely positioned). */
	.stage.split .layer.pane {
		position: relative;
		inset: auto;
		min-width: 0;
		min-height: 0;
		overflow: hidden;
	}
	/* The focused pane gets a subtle accent ring so the user knows where input goes. */
	.stage.split .layer.pane.focused {
		outline: 2px solid var(--accent);
		outline-offset: -2px;
		z-index: 1;
	}
	/* An empty pane renders the FULL connect screen (real Home / gaming flow). Those screens
	   are sized for a whole window, so a 2×2 cell would clip them — this box fills the cell
	   and scrolls (both axes) instead of overflowing. The inner padding gives the remote
	   Home (which has no built-in stage padding) breathing room; the gaming screens carry
	   their own. */
	.pane-connect-scroll {
		flex: 1;
		min-width: 0;
		min-height: 0;
		display: flex;
		flex-direction: column;
		overflow-x: hidden;
		overflow-y: auto;
		padding: 18px;
		background:
			radial-gradient(120% 80% at 50% -10%, var(--accent-soft) 0%, transparent 55%),
			var(--surface-2);
	}
	/* The gaming flow brings its own padded, scrolling layout — drop the wrapper's padding
	   so it isn't double-padded and let its internal scroll handle overflow. */
	.pane-connect-scroll:has(> :global(.pane-game)) {
		padding: 0;
		overflow: hidden;
	}
	/* Controller-connect toast (idle): bottom-right, brief. */
	.pad-toast {
		position: fixed;
		right: 18px;
		bottom: 18px;
		z-index: 90;
		display: flex;
		align-items: center;
		gap: 9px;
		padding: 10px 14px;
		border-radius: var(--r-md, 10px);
		background: var(--surface-2, var(--surface));
		border: 1px solid var(--accent-soft-2, var(--border));
		box-shadow: var(--shadow-2, 0 14px 34px oklch(0.2 0.03 265 / 0.28));
		font-size: 13px;
		color: var(--text);
	}
	.pad-toast .pt-dot {
		width: 8px;
		height: 8px;
		border-radius: 50%;
		background: var(--ok);
		box-shadow: 0 0 0 3px color-mix(in oklch, var(--ok) 22%, transparent);
		flex: none;
	}
	.pad-toast .pt-name {
		font-weight: 600;
	}
	.pad-toast .pt-sub {
		color: var(--text-muted);
	}
</style>
