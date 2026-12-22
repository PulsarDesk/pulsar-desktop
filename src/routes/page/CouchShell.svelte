<script lang="ts">
	// Couch mode: gaming mode's TV interface (Settings → General → Controller → "Couch
	// interface", default on; off = the classic GamingShell). A full-screen launcher for the
	// controller: tabs on top (L1 / R1), the selected game's art behind everything, rows of
	// games across every device, button hints at the bottom.
	//
	// Fast on purpose: it is a view inside the already-running webview (no window or process
	// starts), and every list and picture comes from couchStore's memory, loaded at app start.
	// A host is only asked when a device's games are opened or refreshed; the stored list
	// shows meanwhile and the fresh one replaces it.
	import CouchLink from '#lib/screens/Couch/CouchLink.svelte';
	import { couchCue } from '#lib/screens/Couch/feedback.js';
	import { inputSource } from '#lib/inputSource.svelte.js';
	import { onMount, onDestroy, tick } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import Settings from '#lib/screens/Settings.svelte';
	import CouchDevices from '#lib/screens/Couch/CouchDevices.svelte';
	import { allGames } from '#lib/screens/Couch/allGames.js';
	import { gameStore, DESKTOP_ID } from '#lib/games.svelte.js';
	import GamesScreen from '#lib/screens/Gaming/GamesScreen.svelte';
	import CouchConnect from '#lib/screens/Couch/CouchConnect.svelte';
	import CouchHome from '#lib/screens/Couch/CouchHome.svelte';
	import CouchLibrary from '#lib/screens/Couch/CouchLibrary.svelte';
	import CouchSheet from '#lib/screens/Couch/CouchSheet.svelte';
	import CouchPads from '#lib/screens/Couch/CouchPads.svelte';
	import CouchGamePage from '#lib/screens/Couch/CouchGamePage.svelte';
	import CouchKeyboard from '#lib/screens/Couch/CouchKeyboard.svelte';
	import CouchGameStream from '#lib/screens/Couch/CouchGameStream.svelte';
	import CouchQuick from '#lib/screens/Couch/CouchQuick.svelte';
	import CouchUpdate from '#lib/screens/Couch/CouchUpdate.svelte';
	import { libImport, importLibraries, autoImportDue } from '#lib/libraryImport.svelte.js';
	import CouchBluetooth from '#lib/screens/Couch/CouchBluetooth.svelte';
	import { gameStreamKey } from '#lib/streamPicks.js';
	import Controllers from '#lib/Controllers.svelte';
	import type { CouchDevice, CouchGame } from '#lib/screens/Couch/types.js';
	import { gamingNav } from '#lib/gamepadNav.svelte.js';
	import { openModal, closeModal } from '#lib/overlayModals.svelte.js';
	import { api, isTauri, onGamepadNav, onGameArt, onGameHostIdentity, type LanDevice } from '#lib/api.js';
	import type { ControllerInfo } from '#lib/types.js';
	import {
		normalizeId,
		fmtPeerId,
		setPeerIdentity,
		savedPeers
	} from '#lib/peers.svelte.js';
	import { isLive } from '#lib/presence.svelte.js';
	import { couchDevices } from '#lib/screens/Couch/devices.js';
	import {
		couch,
		couchMenu,
		saveLibrary,
		saveArt,
		artFor,
		libraryOf,
		isFav,
		toggleFav,
		forgetRecentGame
	} from '#lib/couchStore.svelte.js';
	import { t, i18n } from '#lib/i18n.svelte.js';
	import { ui } from '#lib/settings.svelte.js';
	import { update } from '#lib/update.svelte.js';
	import type { Target } from './sessions.svelte';

	type Props = {
		/** The home is the visible tab (false while a session tab is up): gates pad nav. */
		active: boolean;
		online: boolean;
		connecting: boolean;
		connError: string;
		onGoOnline: () => void;
		onConnect: (t: Target, m?: 'remote' | 'game', gameId?: string) => void;
		onAuthDone?: (target: string) => void;
		splitMode?: 'off' | 'h2' | 'v2' | 'grid4';
		onSplit?: () => void;
		/** Window fullscreen + its toggle: couch's quick menu is the way out (no title bar). */
		fullscreen?: boolean;
		onToggleFullscreen?: () => void;
		/** Leave gaming mode (back to the remote-desktop UI); locked while a session runs. */
		onToggleMode?: () => void;
		modeLocked?: boolean;
		/** Open session tabs: couch lists them so a hidden tab bar never strands a game. */
		running?: { tabId: number; name: string }[];
		onResume?: (tabId: number) => void;
		/** Sessions this machine hosts (installing an update ends them too). */
		hostCount?: number;
		/** Split set-up's "Choose host" for screen `pickFor` (0-based): this home, limited to
		 *  picking (Home / Library / Devices, no menu or split); a pick connects into that screen
		 *  (`onConnect` is the caller's), Back at the top cancels (`onPickCancel`). */
		pickFor?: number | null;
		onPickCancel?: () => void;
	};
	let {
		active,
		online,
		connecting,
		connError,
		onGoOnline,
		onConnect,
		onAuthDone = () => {},
		splitMode = 'off',
		onSplit,
		fullscreen = false,
		onToggleFullscreen,
		onToggleMode,
		modeLocked = false,
		running = [],
		onResume,
		hostCount = 0,
		pickFor = null,
		onPickCancel
	}: Props = $props();
	const picking = $derived(pickFor != null);

	type Tab = 'home' | 'library' | 'devices' | 'settings';
	const ALL_TABS: Tab[] = ['home', 'library', 'devices', 'settings'];
	const TABS = $derived<Tab[]>(picking ? ['home', 'library', 'devices'] : ALL_TABS);
	let tab = $state<Tab>('home');
	/** A device's own games screen, over the tabs (B returns). */
	let page = $state<{ target: string; name: string } | null>(null);
	const tabEls: Partial<Record<Tab, HTMLElement>> = {};

	// ---- devices --------------------------------------------------------------------------

	let lan = $state<LanDevice[]>([]);
	const lanHosts = $derived(lan.filter((d) => d.has_id && d.id));
	const lanKeys = $derived(new Set(lanHosts.map((d) => normalizeId(d.id))));
	const isOnline = (id: string) => lanKeys.has(normalizeId(id)) || isLive(id);

	/** Every device worth a tile (shared with the split panes: `couchDevices`). */
	const devices = $derived<CouchDevice[]>(couchDevices(lan));
	/** Home: the devices found on this network. Devices tab: the saved ones only. */
	const network = $derived(devices.filter((d) => lanKeys.has(d.id)));
	const saved = $derived.by(() => {
		const ids = new Set(savedPeers().map((p) => normalizeId(p.id)));
		return devices.filter((d) => ids.has(d.id));
	});
	/** Home's "Games": every device's stored games in one row, each naming its device. */
	const gamesAll = $derived(allGames(devices, { continue: t('gaming.continue'), running: t('gaming.running') }));
	/** Library: this computer's own games (what it publishes as a host), played here. */
	const localGames = $derived(
		gameStore.games
			.filter((g) => g.id !== DESKTOP_ID && ((g.type === 'program' && g.path.trim()) || (g.type === 'command' && g.command.trim())))
			.map((g) => ({ id: g.id, title: g.title, img: g.image && /^(data:|https?:|\/)/.test(g.image) ? g.image : '' }))
	);
	// Library import: Steam / Epic / GOG games join this machine's list when game mode opens
	// (and on "Scan" in the Library). The progress card shows only if it takes a while.
	let importSlow = $state(false);
	function runImport(manual = false) {
		const slow = setTimeout(() => (importSlow = true), manual ? 0 : 600);
		importLibraries()
			.then((n) => {
				if (n > 0) showToast(t('couch.libAdded', { n }));
				else if (manual) showToast(t('couch.libNone'));
			})
			.finally(() => {
				clearTimeout(slow);
				importSlow = false;
			});
	}
	const importPhase = $derived(
		({ steam: 'Steam', epic: 'Epic Games', gog: 'GOG', xbox: 'Xbox / Microsoft Store', other: 'EA · Ubisoft · Battle.net · Riot', art: t('couch.libArt') } as Record<string, string>)[
			libImport.phase
		] ?? ''
	);
	function launchLocal(g: { id: string; title: string }) {
		showToast(t('couch.launched', { title: g.title }));
		api.launchLocalGame(g.id).catch(() => showToast(t('couch.launchFailed', { title: g.title }), true));
	}
	const devName = (id: string) => devices.find((d) => d.id === normalizeId(id))?.name ?? fmtPeerId(id);

	const recents = $derived<CouchGame[]>(
		couch.recent.slice(0, 14).map((r) => ({
			key: r.target + '|' + r.gameId,
			target: r.target,
			gameId: r.gameId,
			title: r.title,
			deviceName: devName(r.target),
			img: artFor(r.target, r.gameId),
			online: isOnline(r.target),
			at: r.at,
			playMs: r.playMs
		}))
	);
	const favGames = $derived<CouchGame[]>(
		couch.favs.map((f) => {
			const r = couch.recent.find((x) => x.target === f.target && x.gameId === f.gameId);
			return {
				key: f.target + '|' + f.gameId,
				target: f.target,
				gameId: f.gameId,
				title: f.title,
				deviceName: devName(f.target),
				img: artFor(f.target, f.gameId),
				online: isOnline(f.target),
				at: r?.at ?? 0,
				playMs: r?.playMs
			};
		})
	);

	// ---- a game's page (A on a game tile) ---------------------------------------------------

	let game = $state<CouchGame | null>(null);
	/** The page shows the game's freshest facts (play time, last played) from the stores. */
	const gameNow = $derived.by<CouchGame | null>(() => {
		if (!game) return null;
		const g = game;
		const r = couch.recent.find((x) => x.target === normalizeId(g.target) && x.gameId === g.gameId);
		return { ...g, at: r?.at ?? g.at, playMs: r?.playMs ?? g.playMs, online: isOnline(g.target) };
	});
	const gameFav = $derived(
		!!gameNow && couch.favs.some((f) => f.target === normalizeId(gameNow.target) && f.gameId === gameNow.gameId)
	);
	const gameRecent = $derived(
		!!gameNow && couch.recent.some((r) => r.target === normalizeId(gameNow.target) && r.gameId === gameNow.gameId)
	);
	let gameReturn: HTMLElement | null = null;
	function openGame(g: CouchGame) {
		gameReturn = document.activeElement as HTMLElement | null;
		game = g;
		backdrop(g.img);
		tick().then(() => nav.focusFirst());
	}
	function closeGame() {
		game = null;
		tick().then(() => (gameReturn?.isConnected ? nav.focus(gameReturn) : focusTab()));
	}

	// ---- library search (the on-screen keyboard) --------------------------------------------

	let query = $state('');
	let kbOpen = $state(false);
	function openKb() {
		kbOpen = true;
		nav.pushBack(closeKb);
		tick().then(() => nav.focusFirst());
	}
	function closeKb() {
		kbOpen = false;
		nav.popBack(closeKb);
		tick().then(() => focusTab());
	}

	// ---- host lists ---------------------------------------------------------------------

	let busy = $state<Record<string, boolean>>({});
	let errors = $state<Record<string, string>>({});
	const inflight = new Map<string, Promise<void>>();

	/** Ask `id` for its games (one request at a time per host) and store the answer. */
	function fetchLib(id: string): Promise<void> {
		id = normalizeId(id);
		const running = inflight.get(id);
		if (running) return running;
		busy[id] = true;
		delete errors[id];
		const p = api
			.listRemoteGames(id)
			.then((list) => {
				saveLibrary(id, list);
			})
			.catch((e) => {
				errors[id] = e instanceof Error ? e.message : String(e);
			})
			.finally(() => {
				busy[id] = false;
				inflight.delete(id);
				onAuthDone(id); // dismiss a password prompt the fetch opened
			});
		inflight.set(id, p);
		return p;
	}

	function openDevice(id: string, name = '') {
		const nid = normalizeId(id);
		page = { target: nid, name: name || devName(nid) };
		backdrop('');
		void fetchLib(nid);
	}
	function closePage() {
		page = null;
		tick().then(() => focusTab());
	}

	// The device page reads the stored list; while none exists the fetch shows the skeleton.
	const pageLib = $derived(page ? libraryOf(page.target) : undefined);
	const pageGames = $derived(
		page && pageLib
			? pageLib.games.map((g) => ({ ...g, image: couch.art[page!.target + '|' + g.id] || g.image }))
			: null
	);
	const pageDesktopImg = $derived(page ? artFor(page.target, '') : '');
	const pageLoading = $derived(!!page && !pageLib && !!busy[page.target]);
	const pageErr = $derived(page && !pageLib ? (errors[page.target] ?? '') : '');

	function pagePlay(gameId: string) {
		if (!page) return;
		const lib = pageLib;
		const title =
			gameId === 'desktop' && lib?.consoleHome
				? t('gaming.homeScreen')
				: gameId
					? (lib?.games.find((g) => g.id === gameId)?.title ?? gameId)
					: t(lib?.consoleHome ? 'gaming.consoleScreen' : 'gaming.desktop');
		onConnect({ name: title, id: page.target }, 'game', gameId);
	}
	function play(g: CouchGame) {
		onConnect({ name: g.title, id: g.target }, 'game', g.gameId);
	}

	// ---- connect by ID ---------------------------------------------------------------------

	// A couch page like a game's (not a pop-up); B returns to where it was opened.
	let connectOpen = $state(false);
	/** A game's page is full-screen: no tab bar, no hint bar over the art. */
	const immersive = $derived(!!gameNow && !connectOpen);
	let connectReturn: HTMLElement | null = null;
	function openConnect() {
		connectReturn = document.activeElement as HTMLElement | null;
		game = null;
		connectOpen = true;
		backdrop('');
	}
	function closeConnect() {
		connectOpen = false;
		tick().then(() => (connectReturn?.isConnected ? nav.focus(connectReturn) : focusTab()));
	}

	// ---- controllers ----------------------------------------------------------------------

	let pads = $state<ControllerInfo[]>([]);
	const padsOn = $derived(pads.filter((p) => p.connected));
	const battery = $derived(padsOn.find((p) => p.battery != null)?.battery ?? null);
	/** PlayStation glyphs (✕ ○ L1 R1) for a DualShock / DualSense, else Xbox letters. */
	const ps = $derived(/ds|dual|playstation|ps[45]/i.test(padsOn[0]?.kind + ' ' + padsOn[0]?.label));
	let showCtrls = $state(false);
	let ctrlsReturn: HTMLElement | null = null;
	/** The controller panel's second page: the full per-pad options (order, on/off, emulation,
	 * vibration, DualSense) — the same `Controllers` the classic screens use, in couch style. */
	let ctrlsDetail = $state<false | 'general' | { uuid: string }>(false);
	const ctrlsTitle = $derived.by(() => {
		const d = ctrlsDetail;
		if (!d) return t('controllers.title');
		if (d === 'general') return t('couch.padSettings');
		const p = pads.find((x) => x.uuid === d.uuid);
		return p ? p.label || p.name : t('couch.padSettings');
	});
	function openCtrls() {
		ctrlsReturn = document.activeElement as HTMLElement | null;
		ctrlsDetail = false;
		showCtrls = true;
		nav.pushBack(closeCtrls);
		tick().then(() => nav.focusFirst());
	}
	function closeCtrls() {
		// B on the detail page goes back to the pad list, not out of the panel.
		if (ctrlsDetail) {
			ctrlsDetail = false;
			tick().then(() => nav.focusFirst());
			return;
		}
		showCtrls = false;
		nav.popBack(closeCtrls);
		tick().then(() => (ctrlsReturn?.isConnected ? nav.focus(ctrlsReturn) : focusTab()));
	}

	// ---- network + sound (top bar) ----------------------------------------------------------

	/** The output the streamed sound plays on ('' = the system default): Pulsar's own pick. */
	let showAudio = $state(false);
	let speakers = $state<string[]>([]);
	/** The OS's current default output (what "System default" plays on). */
	let defaultSpeaker = $state<string | null>(null);
	let audioReturn: HTMLElement | null = null;
	// ---- one game's own stream picks (game page) -------------------------------------------
	let streamFor = $state<CouchGame | null>(null);
	let streamReturn: HTMLElement | null = null;
	// ---- quick settings / Bluetooth sheets (from the menu) -------------------------------------
	let sheet = $state<'' | 'quick' | 'bt' | 'update'>('');
	function openSheet(s: 'quick' | 'bt' | 'update') {
		sheet = s;
		nav.pushBack(closeSheet);
		if (s === 'update') tick().then(() => nav.focusFirst());
	}
	function closeSheet() {
		sheet = '';
		nav.popBack(closeSheet);
		tick().then(() => focusTab());
	}

	// ---- instant replay / screenshot of the live stream (menu) --------------------------------
	let toast = $state<{ text: string; bad?: boolean } | null>(null);
	let toastTimer: ReturnType<typeof setTimeout> | undefined;
	function showToast(text: string, bad = false) {
		toast = { text, bad };
		clearTimeout(toastTimer);
		toastTimer = setTimeout(() => (toast = null), 5000);
	}
	async function capture(kind: 'clip' | 'shot') {
		showToast(kind === 'clip' ? t('couch.capSavingClip') : t('couch.capSavingShot'));
		try {
			const path = kind === 'clip' ? await api.replaySave() : await api.screenshotSave();
			const name = path.split(/[\\/]/).pop() ?? path;
			showToast((kind === 'clip' ? t('couch.capClipSaved') : t('couch.capShotSaved')) + ' · ' + name);
		} catch (e) {
			showToast(t('couch.capFailed') + ' — ' + String(e), true);
		}
	}

	// ---- Wake a sleeping host (Wake-on-LAN / PS5 wake) ---------------------------------------
	let wakeable = $state<string[]>([]);
	api.wakeableHosts().then((w) => (wakeable = w)).catch(() => {});
	const canWake = (target: string) => wakeable.some((w) => w.replace(/\s/g, '') === target.replace(/\s/g, ''));
	const wakeKey = (target: string) => wakeable.find((w) => w.replace(/\s/g, '') === target.replace(/\s/g, '')) ?? target;

	function openStream(g: CouchGame) {
		streamReturn = document.activeElement as HTMLElement | null;
		streamFor = g;
		nav.pushBack(closeStream);
	}
	function closeStream() {
		streamFor = null;
		nav.popBack(closeStream);
		tick().then(() => (streamReturn?.isConnected ? nav.focus(streamReturn) : focusTab()));
	}

	function openAudio() {
		audioReturn = document.activeElement as HTMLElement | null;
		showAudio = true;
		nav.pushBack(closeAudio);
		api
			.defaultSpeaker()
			.then((d) => (defaultSpeaker = d))
			.catch(() => {});
		api
			.listSpeakers()
			.then((l) => (speakers = l))
			.catch(() => {})
			.finally(() => tick().then(() => nav.focusFirst()));
	}
	function closeAudio() {
		showAudio = false;
		nav.popBack(closeAudio);
		tick().then(() => (audioReturn?.isConnected ? nav.focus(audioReturn) : focusTab()));
	}
	function pickSpeaker(name: string) {
		ui.speakerDevice = name;
	}

	// ---- quick menu (the Guide / PS button, or the ≡ button) ------------------------------

	function openMenu() {
		couchMenu.open = true;
	}
	function closeMenu() {
		couchMenu.open = false;
	}
	// Opened from anywhere (the page sets it on the Guide button): register the back handler
	// and move the pad focus into the sheet; closing returns focus to the tabs.
	$effect(() => {
		if (!couchMenu.open) return;
		// Picking a host for a split screen: no menu (the Guide button too) — Back cancels.
		if (picking) {
			couchMenu.open = false;
			return;
		}
		nav.pushBack(closeMenu);
		tick().then(() => nav.focusFirst());
		return () => {
			nav.popBack(closeMenu);
			tick().then(() => focusTab());
		};
	});
	function menuDo(fn?: () => void) {
		closeMenu();
		fn?.();
	}
	// Power (this machine): the first press arms the row ("Press again to …"), a second one
	// within 4 s runs it. Moving away or closing the menu disarms it.
	type Power = 'sleep' | 'restart' | 'shutdown';
	let armed = $state<Power | null>(null);
	let powerErr = $state('');
	let armTimer: ReturnType<typeof setTimeout> | undefined;
	function power(act: Power) {
		powerErr = '';
		if (armed !== act) {
			armed = act;
			clearTimeout(armTimer);
			armTimer = setTimeout(() => (armed = null), 4000);
			return;
		}
		armed = null;
		clearTimeout(armTimer);
		api.systemPower(act).then(
			() => closeMenu(),
			(e) => (powerErr = e instanceof Error ? e.message : String(e))
		);
	}
	$effect(() => {
		if (!couchMenu.open) {
			armed = null;
			powerErr = '';
		}
	});
	const POWER: { act: Power; icon: string; label: string; again: string }[] = [
		{ act: 'sleep', icon: 'moon', label: 'couch.sleep', again: 'couch.sleepAgain' },
		{ act: 'restart', icon: 'refresh', label: 'couch.restart', again: 'couch.restartAgain' },
		{ act: 'shutdown', icon: 'power', label: 'couch.shutdown', again: 'couch.shutdownAgain' }
	];

	async function winCtl(action: 'min' | 'close') {
		closeMenu();
		if (!isTauri) return;
		try {
			const { getCurrentWindow } = await import('@tauri-apps/api/window');
			const w = getCurrentWindow();
			if (action === 'min') await w.minimize();
			else await w.close();
		} catch (e) {
			console.warn(`[couch] window ${action} failed`, e);
		}
	}

	// ---- backdrop -------------------------------------------------------------------------

	// The selected tile's art fills the screen behind the content. Art too small to fill it
	// (an 80 px console icon) is never stretched: the plain backdrop shows instead. The old
	// picture stays until the new one has loaded, so moving along a row never flashes.
	let bgShown = $state('');
	let bgWanted = '';
	const bigArt = new Map<string, boolean>();
	function backdrop(img: string) {
		bgWanted = img;
		if (!img) {
			bgShown = '';
			return;
		}
		const known = bigArt.get(img);
		if (known !== undefined) {
			bgShown = known ? img : '';
			return;
		}
		const im = new Image();
		im.onload = () => {
			const big = !img.endsWith('.svg') && im.naturalWidth >= 480;
			bigArt.set(img, big);
			if (bgWanted === img) bgShown = big ? img : '';
		};
		im.onerror = () => bigArt.set(img, false);
		im.src = img;
	}

	// ---- nav ------------------------------------------------------------------------------

	const nav = gamingNav;
	const navItem = nav.item;
	function focusTab() {
		const el = tabEls[tab];
		if (el) nav.focus(el);
	}
	// Picking over a live split: hide the native video panes while this home is up.
	$effect(() => {
		if (!picking) return;
		openModal();
		return closeModal;
	});
	// Picking starts on Home (Settings is not part of it).
	$effect(() => {
		if (picking && tab === 'settings') goTab('home');
	});
	function goTab(next: Tab) {
		page = null;
		game = null;
		connectOpen = false;
		if (next !== tab) backdrop('');
		tab = next;
		tick().then(() => focusTab());
	}
	nav.setOpts({
		onBack: () => {
			if (connectOpen) closeConnect();
			else if (game) closeGame();
			else if (page) closePage();
			else if (tab === 'library' && query) query = '';
			else if (tab !== 'home') goTab('home');
			// Nothing left to back out of (home): B / Esc opens the menu (power, exit, …), like
			// a console's home screen.
			else if (picking) onPickCancel?.();
			else openMenu();
		},
		onBumper: (dir) => {
			const i = TABS.indexOf(tab);
			goTab(TABS[(i + dir + TABS.length) % TABS.length]);
		}
	});

	// ---- this device's battery (laptop / handheld; none on a desktop) -----------------------

	let sysBatt = $state<{ percent: number; charging: boolean } | null>(null);
	const readBattery = () =>
		api
			.systemBattery()
			.then((b) => (sysBatt = b))
			.catch(() => {});

	// ---- clock ----------------------------------------------------------------------------

	let now = $state(new Date());
	// The clock follows the DEVICE's regional format (24 h / 12 h, its locale), not the app
	// language: an English UI on a Turkish-region PC still reads 20:14.
	let timeFmt = $state<{ locale: string | null; h24: boolean | null }>({ locale: null, h24: null });
	api.timeFormat().then((f) => (timeFmt = f)).catch(() => {});
	const clockFmt = $derived.by(() => {
		const opts: Intl.DateTimeFormatOptions = { hour: '2-digit', minute: '2-digit' };
		if (timeFmt.h24 != null) opts.hourCycle = timeFmt.h24 ? 'h23' : 'h12';
		try {
			return new Intl.DateTimeFormat(timeFmt.locale ?? undefined, opts);
		} catch {
			return new Intl.DateTimeFormat(undefined, opts);
		}
	});
	const clock = $derived(clockFmt.format(now));

	// ---- lifecycle ------------------------------------------------------------------------

	let dead = false;
	const offs: (() => void)[] = [];
	const keep = (p: Promise<() => void>) => p.then((off) => (dead ? off() : offs.push(off)));

	onMount(() => {
		keep(onGamepadNav((s) => nav.ingestBridge(s)));
		keep(onGameArt((a) => saveArt(a.target, a.id, a.image)));
		keep(
			onGameHostIdentity((h) =>
				setPeerIdentity(h.target, { name: h.name ?? undefined, avatar: h.avatar ?? undefined })
			)
		);
		const clockTimer = setInterval(() => (now = new Date()), 10_000);
		readBattery();
		if (autoImportDue()) runImport();
		const battTimer = setInterval(readBattery, 60_000);
		return () => {
			clearInterval(clockTimer);
			clearInterval(battTimer);
		};
	});
	onDestroy(() => {
		dead = true;
		couchMenu.open = false;
		nav.setCue(null);
		nav.stop();
		api.gamepadNavStop().catch(() => {});
		for (const off of offs) off();
	});

	// Navigation sounds + vibration (Settings → Interface sounds / Navigation vibration).
	nav.setCue(couchCue);

	// Pad nav, the LAN beacon list and the controller list run only while couch is visible.
	$effect(() => {
		if (!active) {
			nav.stop();
			api.gamepadNavStop().catch(() => {});
			return;
		}
		nav.start();
		api.gamepadNavStart().catch(() => {});
		const refresh = () => {
			api.lanDevices().then((d) => (lan = d)).catch(() => {});
			api.controllers().then((c) => (pads = c)).catch(() => {});
		};
		refresh();
		const timer = setInterval(refresh, 2500);
		return () => clearInterval(timer);
	});

	const tabLabel = (x: Tab) => t('couch.tab.' + x);
	// The buttons of what is in use (Big Picture style): keyboard keys until a pad is pressed
	// (or while none is connected), a pad's after; before any input, a connected pad wins.
	const kbdMode = $derived(
		inputSource.kind === 'kbd' || padsOn.length === 0
	);
	const glyph = $derived(
		kbdMode
			? { a: 'Enter', b: 'Esc', lb: 'Q', rb: 'E' }
			: ps
				? { a: '✕', b: '○', lb: 'L1', rb: 'R1' }
				: { a: 'A', b: 'B', lb: 'LB', rb: 'RB' }
	);
</script>

<div class="couch" data-couchui>
	{#if bgShown}
		{#key bgShown}
			<img class="cbg" src={bgShown} alt="" aria-hidden="true" />
		{/key}
	{/if}
	<div class="cshade" aria-hidden="true"></div>

	{#if picking}
		<div class="pickbar" role="status">
			<span class="pn">{(pickFor ?? 0) + 1}</span>
			{t('couch.pickFor', { n: (pickFor ?? 0) + 1 })}
			<button class="pcancel" use:navItem data-cue="back" onclick={() => onPickCancel?.()}>{t('couch.pickCancel')}</button>
		</div>
	{/if}
	<header class="ctop" class:gone={immersive}>
		<nav class="ctabs">
			<span class="bump">{glyph.lb}</span>
			{#each TABS as x (x)}
				<button
					class="ctab"
					class:on={tab === x && !page}
					aria-current={tab === x ? 'page' : undefined}
					bind:this={tabEls[x]}
					use:navItem
					onclick={() => goTab(x)}>{tabLabel(x)}</button
				>
			{/each}
			<span class="bump">{glyph.rb}</span>
		</nav>
		<div class="cright">
			{#each running as r (r.tabId)}
				<button class="cpill live" use:navItem onclick={() => onResume?.(r.tabId)} title={t('couch.resume')}>
					<span class="ldot"></span><span class="lname">{r.name}</span>
				</button>
			{/each}
			{#if update.available && update.installable}
				<!-- A release this install can put in itself: the couch's update sheet. One that
				     needs a manual update isn't offered on the couch. -->
				<button
					class="cpill upd"
					use:navItem
					onclick={() => openSheet('update')}
					title={t('update.available') + ' · v' + update.to}
				>
					<Icon name="download" size={18} /><span>{t('couch.update')}</span>
				</button>
			{/if}
			{#if !online}
				<button class="cpill warn" use:navItem onclick={onGoOnline} title={connError}>
					{connecting ? t('status.connecting') : t('status.goOnline')}
				</button>
			{/if}
			{#if onSplit && !picking}
				<button
					class="cicon"
					class:on={splitMode !== 'off'}
					use:navItem
					onclick={onSplit}
					title={t('couch.split')}
					aria-label={t('couch.split')}><Icon name="split" size={18} /></button
				>
			{/if}
			<button
				class="cicon"
				use:navItem
				onclick={openAudio}
				title={t('couch.audioOut') + ': ' + (ui.speakerDevice || t('couch.audioDefault'))}
				aria-label={t('couch.audioOut')}><Icon name="speaker" size={18} /></button
			>
			<button class="cpill" use:navItem onclick={openCtrls} title={t('controllers.title')} aria-label={t('controllers.title')}>
				<Icon name="gaming" size={18} />
				<span>{padsOn.length}</span>
				{#if battery != null}<span class="batt" class:low={battery <= 20}>{battery}%</span>{/if}
			</button>
			<CouchLink kind="net" {navItem} {online} {connecting} />
			<CouchLink kind="relay" {navItem} {online} {connecting} />
			<button
				class="cpill status"
				use:navItem
				onclick={() => openSheet('quick')}
				title={t('couch.qsTitle')}
				aria-label={t('couch.qsTitle')}
			>
				{#if sysBatt}
					<span
						class="sysbatt"
						class:charging={sysBatt.charging}
						class:low={sysBatt.percent < 20 && !sysBatt.charging}
						class:crit={sysBatt.percent < 10 && !sysBatt.charging}
						title={t('couch.battery', { n: sysBatt.percent }) + (sysBatt.charging ? ' · ' + t('couch.charging') : '')}
					>
						<svg width="26" height="14" viewBox="0 0 26 14" aria-hidden="true">
							<rect x="0.75" y="0.75" width="21.5" height="12.5" rx="3" fill="none" stroke="currentColor" stroke-width="1.5" />
							<rect x="23.3" y="4.5" width="2" height="5" rx="1" fill="currentColor" />
							<rect x="2.75" y="2.75" width={Math.max(1.5, (17.5 * sysBatt.percent) / 100)} height="8.5" rx="1.5" class="lvl" />
							{#if sysBatt.charging}<path d="M12.6 2.2 8.4 7.6h3.2l-1 4.2 4.3-5.5h-3.2z" class="bolt" />{/if}
						</svg>
						{sysBatt.percent}%
					</span>
				{/if}
				<span class="clock">{clock}</span>
			</button>
			{#if !picking}
				<button class="cicon" use:navItem onclick={openMenu} title={t('couch.menu')} aria-label={t('couch.menu')}>
					<Icon name="menu" size={18} />
				</button>
			{/if}
		</div>
	</header>

	<div class="cstage">
		{#if connectOpen}
			<CouchConnect
				{nav}
				onPick={(id) => {
					connectOpen = false;
					openDevice(id);
				}}
			/>
		{:else if gameNow}
			<CouchGamePage
				{nav}
				game={gameNow}
				fav={gameFav}
				recent={gameRecent}
				onPlay={() => gameNow && play(gameNow)}
				onFav={() => gameNow && toggleFav(gameNow.target, gameNow.gameId, gameNow.title)}
				onOpenDevice={() => {
					if (!gameNow) return;
					const g = gameNow;
					game = null;
					openDevice(g.target, g.deviceName);
				}}
				onForget={() => {
					if (!gameNow) return;
					forgetRecentGame(gameNow.target, gameNow.gameId);
					closeGame();
				}}
				onStream={() => gameNow && openStream(gameNow)}
				canWake={canWake(gameNow.target)}
				onWake={() => gameNow && api.wakeHost(wakeKey(gameNow.target)).catch(() => {})}
				ownStream={!!ui.gameStream?.[gameStreamKey(gameNow.target, gameNow.gameId)]}
			/>
		{:else if page}
			<GamesScreen
				{nav}
				target={page.target}
				targetName={page.name}
				games={pageGames}
				desktopImg={pageDesktopImg}
				consoleHome={pageLib?.consoleHome ?? false}
				loading={pageLoading}
				err={pageErr}
				onPlay={pagePlay}
				onBack={closePage}
				onBackdrop={backdrop}
			/>
		{:else if tab === 'home'}
			<CouchHome
				{nav}
				{recents}
				favs={favGames}
				{network}
				games={gamesAll}
				onPlay={play}
				onOpen={openGame}
				onOpenDevice={openDevice}
				onConnectNew={openConnect}
				onBackdrop={backdrop}
			/>
		{:else if tab === 'library'}
			<CouchLibrary {nav} games={localGames} onLaunch={launchLocal} onBackdrop={backdrop} {query} onSearch={openKb} onScan={() => runImport(true)} scanning={libImport.running} />
		{:else if tab === 'devices'}
			<CouchDevices {nav} devices={saved} onOpenDevice={openDevice} onConnectNew={openConnect} onBackdrop={backdrop} />
		{:else}
			<div class="settings-wrap">
				<Settings onReconnect={onGoOnline} padNav />
			</div>
		{/if}
	</div>

	<footer class="chints" class:gone={immersive} aria-hidden="true">
		<span class="hint"><span class="g" class:ps={ps && !kbdMode} class:wide={kbdMode}>{glyph.a}</span>{t('couch.hintSelect')}</span>
		{#if page || game || connectOpen || tab !== 'home'}
			<span class="hint"><span class="g" class:ps={ps && !kbdMode} class:wide={kbdMode}>{glyph.b}</span>{t('couch.hintBack')}</span>
		{/if}
		<span class="hint"><span class="g wide">{glyph.lb}</span><span class="g wide">{glyph.rb}</span>{t('couch.hintTabs')}</span>
	</footer>
</div>

{#if kbOpen}
	<CouchSheet title={t('couch.search')} onClose={closeKb} wide ps={ps && !kbdMode} kbd={kbdMode} backGlyph={glyph.b} selectGlyph={glyph.a}>
		<CouchKeyboard value={query} navItem={nav.item} onInput={(v) => (query = v)} onDone={closeKb} />
	</CouchSheet>
{/if}


{#if showCtrls}
	<CouchSheet
		title={ctrlsTitle}
		onClose={closeCtrls}
		wide
		ps={ps && !kbdMode}
		kbd={kbdMode}
		backGlyph={glyph.b}
		selectGlyph={glyph.a}
	>
		{#if ctrlsDetail}
			<div class="couch-ctrls">
				{#if ctrlsDetail === 'general'}
					<Controllers navItem={nav.item} general />
				{:else}
					<Controllers navItem={nav.item} pad={ctrlsDetail.uuid} />
				{/if}
			</div>
		{:else}
			<CouchPads
				{pads}
				navItem={nav.item}
				onSettings={() => {
					ctrlsDetail = 'general';
					tick().then(() => nav.focusFirst());
				}}
				onPadSettings={(uuid) => {
					ctrlsDetail = { uuid };
					tick().then(() => nav.focusFirst());
				}}
			/>
		{/if}
	</CouchSheet>
{/if}

{#if sheet === 'update' && update.available}
	<CouchSheet title={t('update.available')} onClose={closeSheet} wide ps={ps && !kbdMode} kbd={kbdMode} backGlyph={glyph.b} selectGlyph={glyph.a}>
		<CouchUpdate {nav} openSessions={running.length + hostCount} onClose={closeSheet} />
	</CouchSheet>
{:else if sheet === 'quick'}
	<CouchSheet title={t('couch.qsTitle')} sub={t('couch.qsSub')} onClose={closeSheet} wide ps={ps && !kbdMode} kbd={kbdMode} backGlyph={glyph.b} selectGlyph={glyph.a}>
		<CouchQuick {nav} />
	</CouchSheet>
{:else if sheet === 'bt'}
	<CouchSheet title="Bluetooth" sub={t('couch.btSub')} onClose={closeSheet} wide ps={ps && !kbdMode} kbd={kbdMode} backGlyph={glyph.b} selectGlyph={glyph.a}>
		<CouchBluetooth navItem={nav.item} />
	</CouchSheet>
{/if}

{#if importSlow && libImport.running}
	<div class="cimport" role="status" aria-live="polite">
		<div class="itext">
			<Icon name="library" size={18} />
			<span>{t('couch.libScanning')}</span>
			{#if importPhase}<span class="iphase">{importPhase}{#if libImport.total} · {libImport.done}/{libImport.total}{/if}</span>{/if}
		</div>
		<div class="ibar" class:indet={!libImport.total}>
			<span style:width={libImport.total ? `${Math.round((100 * libImport.done) / libImport.total)}%` : ''}></span>
		</div>
	</div>
{/if}

{#if toast}
	<div class="ctoast" class:bad={toast.bad} role="status">{toast.text}</div>
{/if}

{#if streamFor}
	<CouchSheet title={t('couch.gsTitle')} sub={streamFor.title} onClose={closeStream} wide ps={ps && !kbdMode} kbd={kbdMode} backGlyph={glyph.b} selectGlyph={glyph.a}>
		<CouchGameStream gameKey={gameStreamKey(streamFor.target, streamFor.gameId)} navItem={nav.item} />
	</CouchSheet>
{/if}

{#if showAudio}
	<CouchSheet title={t('couch.audioOut')} sub={t('couch.audioSub')} onClose={closeAudio} ps={ps && !kbdMode} kbd={kbdMode} backGlyph={glyph.b} selectGlyph={glyph.a}>
		{#each ['', ...speakers] as name (name)}
			<button class="srow" class:sel={(ui.speakerDevice ?? '') === name} use:navItem onclick={() => pickSpeaker(name)}>
				<Icon name={name ? 'speaker' : 'monitor'} size={20} />
				<span class="sname">
					{name || t('couch.audioDefault')}
					{#if !name && defaultSpeaker}<small>{t('couch.audioNow', { name: defaultSpeaker })}</small>{/if}
					{#if name && name === defaultSpeaker}<small>{t('couch.audioIsDefault')}</small>{/if}
				</span>
				{#if (ui.speakerDevice ?? '') === name}<span class="ssub"><Icon name="check" size={18} /></span>{/if}
			</button>
		{/each}
	</CouchSheet>
{/if}

{#if couchMenu.open}
	<CouchSheet title={t('couch.menu')} sub={clock} onClose={closeMenu} ps={ps && !kbdMode} kbd={kbdMode} backGlyph={glyph.b} selectGlyph={glyph.a}>
		{#if running.length}
			<div class="slabel">{t('couch.playing')}</div>
			{#each running as r (r.tabId)}
				<button class="srow" use:navItem onclick={() => menuDo(() => onResume?.(r.tabId))}>
					<Icon name="play" size={20} />{r.name}<span class="ssub">{t('couch.resume')}</span>
				</button>
			{/each}
			<div class="ssep"></div>
		{/if}
		{#if running.length}
			<button class="srow" use:navItem onclick={() => menuDo(() => capture('shot'))}>
				<Icon name="eye" size={20} />{t('couch.capShot')}
			</button>
			{#if ui.replay}
				<button class="srow" use:navItem onclick={() => menuDo(() => capture('clip'))}>
					<Icon name="play" size={20} />{t('couch.capClip')}
				</button>
			{/if}
			<div class="ssep"></div>
		{/if}
		{#if update.available && update.installable}
			<button class="srow" use:navItem onclick={() => menuDo(() => openSheet('update'))}>
				<Icon name="download" size={20} />{t('couch.update')}<span class="ssub">v{update.to}</span>
			</button>
		{/if}
		<button class="srow" use:navItem onclick={() => menuDo(() => openSheet('quick'))}>
			<Icon name="sun" size={20} />{t('couch.qsTitle')}
		</button>
		<button class="srow" use:navItem onclick={() => menuDo(() => openSheet('bt'))}>
			<Icon name="relay" size={20} />Bluetooth
		</button>
		<button class="srow" use:navItem onclick={() => menuDo(openCtrls)}>
			<Icon name="gaming" size={20} />{t('controllers.title')}<span class="ssub">{padsOn.length}</span>
		</button>
		{#if padsOn.some((p) => p.can_power_off)}
			<button
				class="srow"
				use:navItem
				onclick={() => menuDo(() => void api.controllerPowerOff().catch((e) => console.warn('[couch] pads off', e)))}
			>
				<Icon name="power" size={20} />{t('couch.padsOff')}
			</button>
		{/if}
		{#if onSplit}
			<button class="srow" use:navItem onclick={() => menuDo(onSplit)}>
				<Icon name="split" size={20} />{t('couch.split')}
			</button>
		{/if}
		<button class="srow" use:navItem onclick={() => menuDo(() => goTab('settings'))}>
			<Icon name="settings" size={20} />{t('couch.tab.settings')}
		</button>
		<div class="ssep"></div>
		{#if onToggleFullscreen}
			<button class="srow" use:navItem onclick={() => menuDo(onToggleFullscreen)}>
				<Icon name={fullscreen ? 'winrestore' : 'expand'} size={20} />
				{fullscreen ? t('couch.exitFullscreen') : t('gaming.fullscreen')}
			</button>
		{/if}
		{#if onToggleMode}
			<button class="srow" use:navItem disabled={modeLocked} onclick={() => menuDo(onToggleMode)}>
				<Icon name="monitor" size={20} />{t('couch.leaveGaming')}
				{#if modeLocked}<span class="ssub">{t('couch.lockedWhilePlaying')}</span>{/if}
			</button>
		{/if}
		{#if isTauri}
			<button class="srow" use:navItem onclick={() => winCtl('min')}>
				<Icon name="winmin" size={20} />{t('chrome.minimize')}
			</button>
			<button class="srow" use:navItem onclick={() => winCtl('close')}>
				<Icon name="x" size={20} />{t('couch.closeApp')}
			</button>
			<div class="ssep"></div>
			<div class="slabel">{t('couch.power')}</div>
			{#each POWER as p (p.act)}
				<button class="srow" class:armed={armed === p.act} use:navItem onclick={() => power(p.act)}>
					<Icon name={p.icon} size={20} />{armed === p.act ? t(p.again) : t(p.label)}
				</button>
			{/each}
			{#if powerErr}<p class="perr selectable">{powerErr}</p>{/if}
		{/if}
	</CouchSheet>
{/if}

<style>
	.pickbar {
		position: relative;
		z-index: 5;
		display: flex;
		align-items: center;
		gap: 12px;
		margin: 14px var(--couch-pad) 0;
		padding: 10px 12px 10px 14px;
		border-radius: 14px;
		background: rgb(255 255 255 / 0.1);
		border: 1px solid rgb(255 255 255 / 0.16);
		color: #fff;
		font-size: 16px;
		font-weight: 600;
	}
	.pickbar .pn {
		display: grid;
		place-items: center;
		width: 28px;
		height: 28px;
		border-radius: 50%;
		background: #fff;
		color: #111;
		font-size: 14px;
		font-weight: 800;
	}
	.pcancel {
		margin-left: auto;
		height: 36px;
		padding: 0 16px;
		border: 1px solid rgb(255 255 255 / 0.2);
		border-radius: 18px;
		background: transparent;
		color: #fff;
		font: inherit;
		font-size: 14px;
		cursor: pointer;
	}
	.ctoast {
		position: fixed;
		left: 50%;
		bottom: 40px;
		z-index: 2000;
		transform: translateX(-50%);
		max-width: min(80vw, 760px);
		padding: 14px 22px;
		border-radius: 14px;
		background: rgb(20 22 28 / 0.95);
		border: 1px solid rgb(255 255 255 / 0.12);
		box-shadow: 0 12px 40px rgb(0 0 0 / 0.5);
		color: #fff;
		font-size: 15px;
		font-weight: 600;
	}
	/* Library import progress (bottom-right, only when the scan takes a while). */
	.cimport {
		position: fixed;
		right: 32px;
		bottom: 40px;
		z-index: 1900;
		width: min(360px, 80vw);
		display: flex;
		flex-direction: column;
		gap: 10px;
		padding: 14px 18px;
		border-radius: 14px;
		background: rgb(20 22 28 / 0.95);
		border: 1px solid rgb(255 255 255 / 0.12);
		box-shadow: 0 12px 40px rgb(0 0 0 / 0.5);
		color: #fff;
		font-size: 14px;
		font-weight: 600;
	}
	.itext {
		display: flex;
		align-items: center;
		gap: 8px;
	}
	.iphase {
		margin-left: auto;
		color: rgb(255 255 255 / 0.6);
		font-variant-numeric: tabular-nums;
	}
	.ibar {
		height: 6px;
		border-radius: 3px;
		background: rgb(255 255 255 / 0.12);
		overflow: hidden;
	}
	.ibar span {
		display: block;
		height: 100%;
		border-radius: 3px;
		background: #fff;
		transition: width 200ms ease-out;
	}
	.ibar.indet span {
		width: 35%;
		animation: ind 1.1s ease-in-out infinite;
	}
	@keyframes ind {
		from {
			transform: translateX(-100%);
		}
		to {
			transform: translateX(290%);
		}
	}
	/* Battery + clock: one pill, opens the quick settings. */
	.cpill.status {
		gap: 12px;
	}
	.cpill.status .clock {
		font-size: 17px;
		min-width: 0;
	}
	.ctoast.bad {
		border-color: oklch(0.65 0.21 25 / 0.6);
	}
	.couch {
		--couch-pad: clamp(24px, 4vw, 64px);
		position: relative;
		flex: 1;
		min-height: 0;
		width: 100%;
		display: flex;
		flex-direction: column;
		isolation: isolate;
		overflow: hidden;
		color: #fff;
		background: radial-gradient(120% 90% at 80% -10%, oklch(0.3 0.06 250) 0%, transparent 60%),
			oklch(0.14 0.015 260);
	}
	/* The selected game's art, right-weighted, fading into the page on the left and at the
	   bottom so the text stays readable. No blur on purpose (software-painted webviews such
	   as the Orange Pi's would repaint it expensively). */
	.cbg {
		position: absolute;
		inset: 0;
		width: 100%;
		height: 100%;
		object-fit: cover;
		object-position: 70% 20%;
		z-index: -2;
		pointer-events: none;
		animation: bg-in 260ms ease-out 1;
	}
	@keyframes bg-in {
		from {
			opacity: 0;
		}
	}
	.cshade {
		position: absolute;
		inset: 0;
		z-index: -1;
		pointer-events: none;
		background:
			linear-gradient(90deg, oklch(0.12 0.015 260 / 0.92) 0%, oklch(0.12 0.015 260 / 0.55) 45%, transparent 80%),
			linear-gradient(0deg, oklch(0.12 0.015 260) 0%, oklch(0.12 0.015 260 / 0.7) 38%, transparent 70%);
	}
	@media (prefers-reduced-motion: reduce) {
		.cbg {
			animation: none;
		}
	}

	.ctop.gone,
	.chints.gone {
		display: none;
	}
	.ctop {
		flex: none;
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 16px;
		padding: 18px var(--couch-pad) 8px;
	}
	.ctabs {
		display: flex;
		align-items: center;
		gap: 4px;
		min-width: 0;
	}
	/* L1 / R1 badges: room on both sides so the pad focus ring of the tab beside them
	   (5px outside the button) is never drawn under the badge. */
	.bump {
		margin-right: 10px;
		padding: 3px 7px;
		border-radius: 6px;
		background: rgb(255 255 255 / 0.92);
		color: #111;
		font-size: 11px;
		font-weight: 800;
		letter-spacing: 0.02em;
	}
	.ctab + .bump {
		margin: 0 0 0 10px;
	}
	.ctab {
		position: relative;
		z-index: 1;
		padding: 8px 14px;
		border: none;
		border-radius: 10px;
		background: transparent;
		color: rgb(255 255 255 / 0.66);
		font: inherit;
		font-size: 17px;
		font-weight: 600;
		cursor: pointer;
		white-space: nowrap;
	}
	.ctab:hover {
		color: #fff;
	}
	.ctab.on {
		color: #fff;
	}
	.ctab.on::after {
		content: '';
		position: absolute;
		left: 14px;
		right: 14px;
		bottom: 1px;
		height: 3px;
		border-radius: 2px;
		background: var(--accent);
	}
	.cright {
		display: flex;
		align-items: center;
		gap: 10px;
		flex: none;
	}
	.cicon,
	.cpill {
		height: 38px;
		display: inline-flex;
		align-items: center;
		justify-content: center;
		gap: 7px;
		border: 1px solid rgb(255 255 255 / 0.16);
		border-radius: 19px;
		background: rgb(0 0 0 / 0.25);
		color: rgb(255 255 255 / 0.85);
		font: inherit;
		font-size: 14px;
		font-weight: 600;
		cursor: pointer;
	}
	.cicon {
		width: 38px;
	}
	.cpill {
		padding: 0 14px;
	}
	.cicon:hover,
	.cpill:hover {
		background: rgb(255 255 255 / 0.12);
		color: #fff;
	}
	:global(.sheet .srow.sel) {
		color: #fff;
		font-weight: 700;
	}
	.sname {
		min-width: 0;
		display: flex;
		flex-direction: column;
		align-items: flex-start;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.sname small {
		max-width: 100%;
		overflow: hidden;
		text-overflow: ellipsis;
		font-size: 13px;
		font-weight: 500;
		color: rgb(255 255 255 / 0.55);
	}
	.cicon.on {
		border-color: var(--accent);
		color: var(--accent-fg);
	}
	/* An armed power row (second press runs it). */
	:global(.sheet .srow.armed) {
		background: color-mix(in oklch, var(--danger, #e5484d) 30%, transparent);
		color: #fff;
	}
	.perr {
		margin: 6px 18px 0;
		font-size: 13px;
		color: var(--danger-text);
	}
	.cpill.live {
		max-width: 260px;
		border-color: color-mix(in oklch, var(--accent) 70%, transparent);
	}
	.ldot {
		flex: none;
		width: 8px;
		height: 8px;
		border-radius: 50%;
		background: var(--ok, #3ddc84);
	}
	.lname {
		overflow: hidden;
		white-space: nowrap;
		text-overflow: ellipsis;
	}
	/* The full controller options (`Controllers` + `Ds5Settings`) in couch style: no card
	   frame, bigger controls, and the explanatory lines hidden (the panel shows controls, not
	   paragraphs). */
	.couch-ctrls :global(.ctrls) {
		border: none;
		padding: 0 4px;
		background: transparent;
	}
	.couch-ctrls :global(.chead),
	.couch-ctrls :global(.ctrls > .hint),
	.couch-ctrls :global(.both-modes),
	.couch-ctrls :global(.ds5 .hint),
	.couch-ctrls :global(.ds5 .txt span) {
		display: none;
	}
	.couch-ctrls :global(.none) {
		padding: 24px 0;
		font-size: 16px;
		color: rgb(255 255 255 / 0.5);
		text-align: center;
	}
	.couch-ctrls :global(.slot-list) {
		gap: 12px;
	}
	.couch-ctrls :global(.pad-card),
	.couch-ctrls :global(.ds5) {
		gap: 14px;
		padding: 18px 20px;
		border: none;
		border-radius: 14px;
		background: rgb(255 255 255 / 0.06);
	}
	.couch-ctrls :global(.ds5) {
		margin-top: 14px;
	}
	.couch-ctrls :global(.pad-card) {
		align-items: stretch;
	}
	.couch-ctrls :global(.pad-card .seg-row) {
		padding-left: 4px;
	}
	.couch-ctrls :global(.pad-top) {
		gap: 12px;
		font-size: 15px;
	}
	.couch-ctrls :global(.slot-label) {
		min-width: 0;
		padding: 4px 10px;
		border-radius: 999px;
		background: #fff;
		color: #111;
		font-family: var(--font-sans);
		font-size: 13px;
		font-weight: 800;
	}
	.couch-ctrls :global(.pad-top .name) {
		max-width: none;
		font-size: 17px;
		font-weight: 600;
		color: #fff;
	}
	.couch-ctrls :global(.pad-top .kind),
	.couch-ctrls :global(.pad-top .dot) {
		display: none;
	}
	.couch-ctrls :global(.pad-top .batt) {
		padding: 3px 9px;
		border-color: rgb(255 255 255 / 0.2);
		font-size: 13px;
		color: rgb(255 255 255 / 0.85);
	}
	.couch-ctrls :global(.enable-btn) {
		height: 36px;
		padding: 0 16px;
		border-radius: 18px;
		font-size: 14px;
	}
	.couch-ctrls :global(.mv-btn) {
		width: 36px;
		height: 36px;
		padding: 0;
		border: none;
		border-radius: 10px;
		background: rgb(255 255 255 / 0.1);
		color: #fff;
		font-size: 12px;
	}
	.couch-ctrls :global(.reorder-btns) {
		gap: 6px;
	}
	.couch-ctrls :global(.seg-row) {
		gap: 14px;
	}
	.couch-ctrls :global(.seg-lab),
	.couch-ctrls :global(.ds5 .txt b) {
		min-width: 9ch;
		font-size: 15px;
		font-weight: 600;
		color: rgb(255 255 255 / 0.75);
	}
	.couch-ctrls :global(.seg) {
		gap: 4px;
		padding: 4px;
		border-radius: 12px;
		background: rgb(255 255 255 / 0.07);
	}
	.couch-ctrls :global(.seg-btn),
	.couch-ctrls :global(.test-btn),
	.couch-ctrls :global(.adv-btn) {
		height: 36px;
		padding: 0 14px;
		border: none;
		border-radius: 9px;
		background: transparent;
		color: rgb(255 255 255 / 0.75);
		font-size: 14px;
		font-weight: 600;
	}
	.couch-ctrls :global(.seg-btn.on) {
		background: #fff;
		color: #111;
	}
	.couch-ctrls :global(.test-btn),
	.couch-ctrls :global(.adv-btn) {
		background: rgb(255 255 255 / 0.1);
		color: #fff;
	}
	.couch-ctrls :global(.ds5 .toggle) {
		width: 54px;
		height: 31px;
		background: rgb(255 255 255 / 0.2);
	}
	.couch-ctrls :global(.ds5 .toggle.on) {
		background: var(--accent);
	}
	.couch-ctrls :global(.ds5 .toggle .knob) {
		width: 25px;
		height: 25px;
	}
	.cpill.warn {
		border-color: color-mix(in oklch, var(--warn, orange) 60%, transparent);
	}
	.cpill.upd {
		border-color: color-mix(in oklch, var(--accent) 70%, transparent);
		color: var(--accent);
	}
	.batt {
		font-size: 12.5px;
		color: rgb(255 255 255 / 0.7);
	}
	.batt.low {
		color: var(--danger-text);
	}
	.sysbatt {
		display: inline-flex;
		align-items: center;
		gap: 7px;
		font-size: 14px;
		font-weight: 600;
		font-variant-numeric: tabular-nums;
		color: rgb(255 255 255 / 0.85);
	}
	.sysbatt .lvl {
		fill: currentColor;
	}
	.sysbatt .bolt {
		fill: #111;
		stroke: #fff;
		stroke-width: 0.8;
	}
	/* The battery icon's colour (the percent stays white): green while charging, orange
	   under 20 %, red under 10 %. */
	.sysbatt.charging svg {
		color: var(--ok, #3fb950);
	}
	.sysbatt.low svg {
		color: oklch(0.76 0.17 55);
	}
	.sysbatt.crit svg {
		color: oklch(0.65 0.22 25);
	}
	.clock {
		font-size: 20px;
		font-weight: 600;
		font-variant-numeric: tabular-nums;
		min-width: 56px;
		text-align: right;
	}

	.cstage {
		flex: 1;
		min-height: 0;
		display: flex;
		animation: stage-in 160ms ease-out 1;
	}
	@keyframes stage-in {
		from {
			opacity: 0.4;
		}
	}
	/* The device page (`GamesScreen`) and the Devices tab (`GamingHome`) are the classic gaming
	   screens; here they get the couch look: the couch side margin, sans type instead of mono
	   labels, translucent white tiles with a white selection ring (like `CouchTile`). */
	.cstage :global(.gscreen),
	.cstage :global(.ghome) {
		padding-top: 18px;
	}
	.cstage :global(.gscreen .ghead),
	.cstage :global(.gscreen .hero),
	.cstage :global(.gscreen .section),
	.cstage :global(.gscreen .hint),
	.cstage :global(.ghome .hero),
	.cstage :global(.ghome .rlab) {
		padding-left: var(--couch-pad);
		padding-right: var(--couch-pad);
	}
	.cstage :global(.gscreen .shelf),
	.cstage :global(.ghome .shelf) {
		padding-left: var(--couch-pad);
		padding-right: var(--couch-pad);
		scroll-padding-inline: var(--couch-pad);
	}
	.cstage :global(.ghome .empty) {
		margin-left: var(--couch-pad);
		border-color: rgb(255 255 255 / 0.12);
		color: rgb(255 255 255 / 0.5);
		font-size: 14px;
	}
	.cstage :global(.gscreen .section),
	.cstage :global(.ghome .rlab) {
		font-family: var(--font-sans);
		font-size: 19px;
		font-weight: 600;
		letter-spacing: 0;
		text-transform: none;
		color: #fff;
	}
	.cstage :global(.gscreen .hsub),
	.cstage :global(.gscreen .hid),
	.cstage :global(.ghome .hid),
	.cstage :global(.ghome .eyebrow),
	.cstage :global(.ghome .rid) {
		font-family: var(--font-sans);
		letter-spacing: 0;
		color: rgb(255 255 255 / 0.65);
	}
	.cstage :global(.gscreen .hsub),
	.cstage :global(.ghome .hid) {
		font-size: 15px;
	}
	.cstage :global(.ghome .eyebrow) {
		font-size: 13px;
		font-weight: 600;
		text-transform: none;
	}
	.cstage :global(.gscreen .htitle-big),
	.cstage :global(.ghome h1) {
		font-size: clamp(30px, 5vw, 60px);
		color: #fff;
	}
	.cstage :global(.gscreen .back) {
		width: 44px;
		height: 44px;
		border: 1px solid rgb(255 255 255 / 0.16);
		border-radius: 22px;
		background: rgb(0 0 0 / 0.25);
		color: #fff;
	}
	.cstage :global(.gscreen .havatar),
	.cstage :global(.gscreen .tmark),
	.cstage :global(.ghome .ravatar) {
		background: rgb(255 255 255 / 0.1);
		color: rgb(255 255 255 / 0.85);
	}
	.cstage :global(.gscreen .tile),
	.cstage :global(.ghome .dtile) {
		border: 1px solid rgb(255 255 255 / 0.08);
		border-radius: 12px;
		background: rgb(255 255 255 / 0.06);
		color: #fff;
	}
	.cstage :global(.gscreen .tile.sel),
	.cstage :global(.ghome .dtile.sel) {
		transform: scale(1.05);
		border-color: #fff;
		box-shadow:
			0 0 0 2px #fff,
			0 14px 34px -10px rgb(0 0 0 / 0.7);
	}
	.cstage :global(.gscreen .tname) {
		background: linear-gradient(180deg, transparent, rgb(0 0 0 / 0.78));
		font-size: 13.5px;
	}
	.cstage :global(.gscreen .badge),
	.cstage :global(.gscreen .used) {
		background: #fff;
		color: #111;
		font-weight: 700;
	}
	.cstage :global(.ghome .connect) {
		height: 52px;
		padding: 0 26px;
		border: 1px solid #fff;
		border-radius: 10px;
		background: #fff;
		color: #111;
		box-shadow: none;
		font-size: 17px;
	}
	.cstage :global(.ghome .connect::before) {
		display: none;
	}
	.cstage :global(.ghome .ract),
	.cstage :global(.ghome .radd) {
		border-color: rgb(255 255 255 / 0.16);
		background: oklch(0.2 0.02 260);
		color: #fff;
	}
	.cstage :global(.ghome .rsaved),
	.cstage :global(.ghome .rstar.on) {
		color: #ffd257;
	}
	.cstage :global(.ghome .radd) {
		width: 28px;
		height: 28px;
		border-radius: 14px;
	}

	/* Settings in the couch look: no light card, big type, a white pill on the selected
	   category, translucent panels over the backdrop (the classic Settings screen, restyled;
	   its rows and controls keep working the same). */
	.settings-wrap {
		flex: 1;
		min-height: 0;
		overflow: hidden;
		/* 10px of inner room each side: the pad focus ring (5px outside the control) of the
		   category rail and the search box would be clipped by `overflow: hidden` at 0. */
		margin: 6px calc(var(--couch-pad) - 10px) 0;
		padding: 8px 10px 0;
		color: #fff;
	}
	.settings-wrap :global(.head) {
		margin-bottom: 22px;
	}
	.settings-wrap :global(.head h1) {
		font-size: 34px;
		font-family: var(--font-display);
		letter-spacing: -0.02em;
	}
	.settings-wrap :global(.head .sub) {
		font-size: 15px;
		color: rgb(255 255 255 / 0.6);
	}
	.settings-wrap :global(.allbtn) {
		height: 44px;
		padding: 0 18px;
		border-radius: 22px;
		border: 1px solid rgb(255 255 255 / 0.16);
		background: rgb(255 255 255 / 0.08);
		color: #fff;
		font-size: 15px;
	}
	.settings-wrap :global(.layout) {
		grid-template-columns: 250px 1fr;
		gap: 28px;
	}
	.settings-wrap :global(.rail) {
		gap: 6px;
	}
	.settings-wrap :global(.rail .tab) {
		padding: 14px 18px;
		gap: 14px;
		border-radius: 12px;
		font-size: 17px;
		font-weight: 600;
		color: rgb(255 255 255 / 0.7);
	}
	.settings-wrap :global(.rail .tab:hover) {
		background: rgb(255 255 255 / 0.08);
		color: #fff;
	}
	.settings-wrap :global(.rail .tab.on) {
		background: #fff;
		color: #111;
	}
	.settings-wrap :global(.search) {
		max-width: none;
		height: 48px;
		padding: 0 18px;
		border: 1px solid rgb(255 255 255 / 0.12);
		border-radius: 12px;
		background: rgb(255 255 255 / 0.06);
		color: rgb(255 255 255 / 0.55);
	}
	.settings-wrap :global(.search input) {
		color: #fff;
		font-size: 16px;
	}
	.settings-wrap :global(.card) {
		padding: 6px 26px 26px;
		border-radius: 16px;
		background: oklch(0.17 0.018 260 / 0.82);
		border: 1px solid rgb(255 255 255 / 0.07);
	}
	.settings-wrap :global(.subgroup) {
		margin-top: 30px;
		font-family: var(--font-sans);
		font-size: 13px;
		font-weight: 700;
		letter-spacing: 0.08em;
		color: rgb(255 255 255 / 0.5);
	}
	.settings-wrap :global(.subgroup:first-child) {
		margin-top: 18px;
	}
	.settings-wrap :global(.subdesc) {
		font-size: 14px;
		color: rgb(255 255 255 / 0.5);
	}
	.settings-wrap :global(.srow) {
		gap: 24px;
		padding: 20px 4px;
		border-bottom: 1px solid rgb(255 255 255 / 0.07);
	}
	.settings-wrap :global(.st b) {
		font-size: 17px;
	}
	.settings-wrap :global(.st span) {
		font-size: 14px;
		max-width: 60ch;
		color: rgb(255 255 255 / 0.55);
	}
	.settings-wrap :global(.toggle) {
		width: 54px;
		height: 31px;
		padding: 3px;
		background: rgb(255 255 255 / 0.2);
	}
	.settings-wrap :global(.toggle.on) {
		background: var(--accent);
	}
	.settings-wrap :global(.toggle .knob) {
		width: 25px;
		height: 25px;
	}
	.settings-wrap :global(.select) {
		min-width: 220px;
		height: 44px;
		padding: 0 14px;
		border: 1px solid rgb(255 255 255 / 0.14);
		border-radius: 10px;
		background: rgb(255 255 255 / 0.07);
		color: #fff;
		font-size: 15px;
	}
	.settings-wrap :global(.select option) {
		background: oklch(0.2 0.02 260);
		color: #fff;
	}
	.settings-wrap :global(.seg) {
		padding: 4px;
		border-radius: 12px;
		background: rgb(255 255 255 / 0.07);
	}
	.settings-wrap :global(.seg button) {
		height: 38px;
		padding: 0 16px;
		border-radius: 9px;
		font-size: 15px;
		color: rgb(255 255 255 / 0.7);
	}
	.settings-wrap :global(.seg button.active) {
		background: #fff;
		color: #111;
	}
	.settings-wrap :global(.btn) {
		min-height: 42px;
		border-radius: 10px;
		font-size: 15px;
	}

	.chints {
		flex: none;
		display: flex;
		justify-content: flex-end;
		align-items: center;
		gap: 26px;
		padding: 12px var(--couch-pad) 18px;
		border-top: 1px solid rgb(255 255 255 / 0.08);
		margin: 0 var(--couch-pad);
		padding-inline: 0;
		font-size: 15px;
		color: rgb(255 255 255 / 0.85);
	}
	.hint {
		display: inline-flex;
		align-items: center;
		gap: 8px;
	}
	.g {
		min-width: 26px;
		height: 26px;
		padding: 0 6px;
		display: inline-grid;
		place-items: center;
		border-radius: 13px;
		background: rgb(255 255 255 / 0.92);
		color: #111;
		font-size: 13px;
		font-weight: 800;
	}
	.g.ps {
		font-size: 15px;
	}
	.g.wide {
		border-radius: 6px;
		font-size: 11px;
	}

	/* Couch buttons (Play, device games) — shared by the couch screens. */
	.couch :global(.cbtn) {
		display: inline-flex;
		align-items: center;
		gap: 10px;
		height: 52px;
		padding: 0 26px;
		border: 1px solid rgb(255 255 255 / 0.14);
		border-radius: 10px;
		background: rgb(255 255 255 / 0.12);
		color: #fff;
		font: inherit;
		font-size: 17px;
		font-weight: 600;
		cursor: pointer;
	}
	.couch :global(.cbtn:hover) {
		background: rgb(255 255 255 / 0.2);
	}
	.couch :global(.cbtn.primary) {
		background: #fff;
		color: #111;
		border-color: #fff;
		min-width: 150px;
		justify-content: center;
	}
	.couch :global(.cbtn.primary:hover) {
		background: rgb(255 255 255 / 0.88);
	}
	.couch :global(.cbtn.primary svg) {
		fill: currentColor;
	}
</style>
