<script lang="ts">
	// The gaming-mode app shell: a controller-first, immersive client. Owns the single
	// GamepadNav (so focus moves across the centered home, the connect pop-up, and the
	// bottom dock), swaps between the connect home and Settings, and renders the bottom
	// dock in place of the left sidebar. No host UI (devices / connections) — gaming mode
	// is a pure client and this device refuses inbound while it is on.
	import { onMount, onDestroy } from 'svelte';
	import GamingHome from '#lib/screens/Gaming/GamingHome.svelte';
	import GamesScreen from '#lib/screens/Gaming/GamesScreen.svelte';
	import Settings from '#lib/screens/Settings.svelte';
	import BottomDock from './BottomDock.svelte';
	import { gamingNav } from '#lib/gamepadNav.svelte.js';
	import { api, onGamepadNav, onGameArt, onGameHostIdentity, type GameInfo } from '#lib/api.js';
	import { setPeerIdentity } from '#lib/peers.svelte.js';
	import { t } from '#lib/i18n.svelte.js';
	import type { Target } from './sessions.svelte';

	type Props = {
		/** Whether the gaming home is the active view (false while a session tab is up) —
		 * gates the controller-nav bridge so it doesn't poll/move focus during a session. */
		active: boolean;
		online: boolean;
		connecting: boolean;
		connError: string;
		fullscreen: boolean;
		onToggleFullscreen: () => void;
		onGoOnline: () => void;
		onConnect: (t: Target, m?: 'remote' | 'game', gameId?: string) => void;
		onAuthDone?: (target: string) => void;
		/** Current split layout ('off' = single-session). */
		splitMode?: 'off' | 'h2' | 'v2' | 'grid4';
		/** Open the split-layout chooser. */
		onSplit?: () => void;
	};
	let {
		active,
		online,
		connecting,
		connError,
		fullscreen,
		onToggleFullscreen,
		onGoOnline,
		onConnect,
		onAuthDone = () => {},
		splitMode = 'off',
		onSplit
	}: Props = $props();

	let gview = $state<'home' | 'settings' | 'games'>('home');

	// Connect flow (NO popups): pick a host on the home → 'games' view shows a connecting/
	// loading state while the host library is fetched, then the games as a full screen.
	let gamesTarget = $state('');
	// Display name of the picked host (LAN / recents card), for the games-screen header.
	let gamesTargetName = $state('');
	let hostGames = $state<GameInfo[] | null>(null);
	let gamesLoading = $state(false);
	let gamesErr = $state('');
	// Live host-desktop thumbnail (from the host's built-in `desktop` entry) for the
	// pinned Desktop card.
	let desktopImg = $state('');
	/// The host's whole-screen card is a console's home screen (shown as "Home screen").
	let consoleHome = $state(false);

	async function openGames(id: string, name = '') {
		gamesTarget = id;
		gamesTargetName = name;
		hostGames = null;
		desktopImg = '';
		consoleHome = false;
		gamesErr = '';
		gamesLoading = true;
		gview = 'games';
		nav.focusFirst();
		try {
			const fetched = await api.listRemoteGames(id);
			// The host always publishes a built-in "desktop" entry (carrying a fresh live
			// screenshot). Use its image for the pinned Desktop card and drop it from the
			// list so Desktop isn't shown twice.
			const home = fetched.find((g) => g.id === 'desktop');
			desktopImg = home?.image || arts.get(id + '|desktop') || '';
			// A console host's whole-screen card is its home screen, not a desktop.
			consoleHome = home?.kind === 'console-home';
			hostGames = withArt(id, fetched.filter((g) => g.id !== 'desktop'));
		} catch (e) {
			gamesErr = e instanceof Error ? e.message : String(e);
		} finally {
			gamesLoading = false;
			onAuthDone(id); // dismiss any password prompt the games-fetch opened
			// GamesScreen self-selects its first card once the list mounts (focusFirst()
			// here would land on the Back button, which registers before the cards).
		}
	}
	function backHome() {
		gview = 'home';
		hostGames = null;
		gamesErr = '';
		gamesTarget = '';
	}
	function playPick(gameId: string) {
		// '' = the whole screen as it is; `desktop` on a console = its home screen first.
		const name =
			gameId === 'desktop' && consoleHome
				? t('gaming.homeScreen')
				: gameId
					? (hostGames?.find((g) => g.id === gameId)?.title ?? gameId)
					: t(consoleHome ? 'gaming.consoleScreen' : 'gaming.desktop');
		onConnect({ name, id: gamesTarget }, 'game', gameId);
		backHome();
	}

	// The shared gaming nav singleton (so the top-bar chrome buttons can join the same
	// roving focus). Wire this shell's view-specific back/bumper handlers into it.
	const nav = gamingNav;
	nav.setOpts({
		// B / Escape: from games/settings return to the connect home; on the home it's a
		// no-op (leaving gaming mode is the top-bar toggle, not a stray B).
		onBack: () => {
			if (gview !== 'home') backHome();
		},
		// Bumpers cycle the dock destinations.
		onBumper: () => {
			gview = gview === 'home' ? 'settings' : 'home';
		}
	});

	// F11 is NOT handled here: the app-wide shortcut in +page.svelte already toggles
	// fullscreen (with an auto-repeat guard). This shell had its own F11 listener too, so in
	// gaming mode one press toggled TWICE (off then straight back on) — fullscreen could not
	// be left and the window kept re-sizing (2026-11-10). The dock button is the other way out.

	// The gilrs→webview controller-nav bridge: the ONLY pad-nav input on Linux (WebKitGTK
	// has no Gamepad API) and the preferred one everywhere. Feed each snapshot into the nav.
	let unlistenNav: (() => void) | null = null;
	let dead = false;

	// A game's large art arrives after the list: it replaces that card's small picture. Kept
	// per host + game (the art does not change), so an event that beats the list's own reply,
	// or a later visit, still finds it.
	let unlistenArt: (() => void) | null = null;
	let unlistenIdentity: (() => void) | null = null;
	const arts = new Map<string, string>();
	const withArt = (target: string, games: GameInfo[]) =>
		games.map((g) => {
			const image = arts.get(target + '|' + g.id);
			return image ? { ...g, image } : g;
		});

	onMount(() => {
		onGamepadNav((s) => nav.ingestBridge(s)).then((off) => { if (dead) off(); else unlistenNav = off; });
		onGameArt((a) => {
			arts.set(a.target + '|' + a.id, a.image);
			if (a.id === 'desktop') {
				if (a.target === gamesTarget) desktopImg = a.image;
				return;
			}
			if (a.target === gamesTarget && hostGames) hostGames = withArt(a.target, hostGames);
		}).then((off) => { if (dead) off(); else unlistenArt = off; });
		// The host said who it is with its list: its picture shows before any stream.
		onGameHostIdentity((h) => {
			setPeerIdentity(h.target, { name: h.name ?? undefined, avatar: h.avatar ?? undefined });
		}).then((off) => { if (dead) off(); else unlistenIdentity = off; });
	});
	onDestroy(() => {
		dead = true;
		nav.stop();
		api.gamepadNavStop().catch(() => {});
		unlistenNav?.();
		unlistenArt?.();
		unlistenIdentity?.();
	});

	// Start/stop the pad nav + bridge with visibility: don't poll gilrs or move focus on
	// the (hidden) home while a session tab is active.
	$effect(() => {
		if (active) {
			nav.start();
			api.gamepadNavStart().catch(() => {});
		} else {
			nav.stop();
			api.gamepadNavStop().catch(() => {});
		}
	});
</script>

<div class="gshell">
	<div class="gstage">
		{#if gview === 'games'}
			<GamesScreen
				{nav}
				target={gamesTarget}
				targetName={gamesTargetName}
				games={hostGames}
				{desktopImg}
				{consoleHome}
				loading={gamesLoading}
				err={gamesErr}
				onPlay={playPick}
				onBack={backHome}
			/>
		{:else if gview === 'settings'}
			<div class="settings-wrap">
				<Settings onReconnect={onGoOnline} padNav />
			</div>
		{:else}
			<GamingHome {nav} onPickHost={openGames} />
		{/if}
	</div>

	<BottomDock
		{gview}
		{nav}
		navItem={nav.item}
		{online}
		{connecting}
		{connError}
		{fullscreen}
		{onToggleFullscreen}
		{onGoOnline}
		{splitMode}
		{onSplit}
		onView={(v) => (gview = v)}
	/>
</div>

<style>
	.gshell {
		display: flex;
		flex-direction: column;
		flex: 1;
		min-height: 0;
		width: 100%;
		/* Positioned ancestor so the controllers popup (Modal, position:absolute inset:0)
		   covers the whole gaming shell instead of escaping to the document. */
		position: relative;
		/* The title bar above is the app frame (no border of its own). */
		border-top: 1px solid var(--border);
		/* A cooler, more immersive backdrop than the neutral remote shell. */
		background:
			radial-gradient(120% 80% at 50% -10%, var(--accent-soft) 0%, transparent 60%),
			var(--bg-tint);
	}
	.gstage {
		flex: 1;
		min-height: 0;
		display: flex;
	}
	.settings-wrap {
		flex: 1;
		min-height: 0;
		/* Settings (padNav) fills this box and scrolls its own content card, so the title
		   and the tab rail stay put; nothing here scrolls. */
		overflow: hidden;
		/* A panel floating on the backdrop, like the dock below it. */
		margin: 16px 18px 14px;
		padding: 24px;
		background: var(--bg);
		border: 1px solid var(--border);
		border-radius: var(--r-lg);
	}
</style>
