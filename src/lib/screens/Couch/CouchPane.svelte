<script lang="ts">
	// A split pane's connect screen in the couch look (game mode with the couch interface on):
	// the pane number up top, "Continue playing" (one press streams it into this pane), your
	// devices; a device opens its games, screens and open windows from memory at once while
	// a fresh list loads. Each pane has its own pad nav, driven only while it is the focused
	// pane (like PaneGameConnect, which stays the classic look).
	import { couchCue } from './feedback.js';
	import { onMount, onDestroy } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import CouchTile from './CouchTile.svelte';
	import CouchConnect from './CouchConnect.svelte';
	import { GamepadNav } from '#lib/gamepadNav.svelte.js';
	import { api, onGamepadNav, type LanDevice } from '#lib/api.js';
	import type { HostDisplay, WindowInfo } from '#lib/api.types.js';
	import { t, i18n } from '#lib/i18n.svelte.js';
	import { normalizeId, fmtPeerId } from '#lib/peers.svelte.js';
	import { couch, saveLibrary, libraryOf, artFor, ago } from '#lib/couchStore.svelte.js';
	import { couchDevices } from './devices';

	type Target = { name: string; id: string };
	type Props = {
		index: number;
		focused?: boolean;
		onConnect: (
			i: number,
			target: Target,
			mode: 'remote' | 'game',
			gameId?: string,
			displayIdx?: number,
			windowHwnd?: number
		) => void;
		usageFor?: (id: string) => { windows: Record<number, number>; displays: Record<number, number> };
		onFetched?: (id: string) => void;
		/** Hosts are chosen in the split set-up (the limited couch home): an empty screen only
		 *  says so and offers that, instead of its own device list. */
		onChoose?: () => void;
	};
	let { index, focused = false, onConnect, usageFor, onFetched, onChoose }: Props = $props();

	const nav = new GamepadNav();
	nav.setCue(couchCue);
	const navItem = nav.item;

	let lan = $state<LanDevice[]>([]);
	const devices = $derived(couchDevices(lan));
	const devName = (id: string) => devices.find((d) => d.id === normalizeId(id))?.name ?? fmtPeerId(id);

	const recents = $derived(
		couch.recent.slice(0, 12).map((r) => ({
			key: r.target + '|' + r.gameId,
			target: r.target,
			gameId: r.gameId,
			title: r.title,
			img: artFor(r.target, r.gameId),
			at: r.at
		}))
	);

	// ---- a device's sources --------------------------------------------------------------

	let dev = $state<{ id: string; name: string } | null>(null);
	let busy = $state(false);
	let err = $state('');
	let windows = $state<WindowInfo[]>([]);
	let displays = $state<HostDisplay[]>([]);
	const lib = $derived(dev ? libraryOf(dev.id) : undefined);
	const usage = $derived(dev && usageFor ? usageFor(dev.id) : { windows: {}, displays: {} });

	async function openDevice(id: string, name = '') {
		const nid = normalizeId(id);
		dev = { id: nid, name: name || devName(nid) };
		bg = '';
		err = '';
		windows = [];
		displays = [];
		busy = true;
		nav.focusFirst();
		try {
			const src = await api.listRemoteSources(nid);
			if (dev?.id !== nid) return;
			saveLibrary(nid, src.games);
			windows = src.windows;
			displays = src.displays;
			onFetched?.(nid);
		} catch (e) {
			if (dev?.id === nid) err = e instanceof Error ? e.message : String(e);
		} finally {
			if (dev?.id === nid) busy = false;
		}
	}
	function back() {
		dev = null;
		bg = '';
		nav.focusFirst();
	}

	function play(target: string, gameId: string, title: string) {
		onConnect(index, { name: title, id: target }, 'game', gameId);
		dev = null;
	}
	function playDisplay(idx: number) {
		if (!dev) return;
		onConnect(index, { name: t('gaming.screenN', { n: idx + 1 }), id: dev.id }, 'game', '', idx);
		dev = null;
	}
	function playWindow(w: WindowInfo) {
		if (!dev) return;
		onConnect(index, { name: w.title, id: dev.id }, 'game', '', undefined, w.hwnd);
		dev = null;
	}

	type Tile = { key: string; title: string; sub?: string; img: string; icon: string; badge?: string; go: () => void };
	const devTiles = $derived.by<Tile[]>(() => {
		if (!dev || !lib) return [];
		const d = dev;
		const out: Tile[] = [];
		for (const g of lib.games.filter((g) => g.kind === 'console-continue'))
			out.push({ key: g.id, title: g.title, img: artFor(d.id, g.id), icon: '', badge: t('gaming.continue'), go: () => play(d.id, g.id, g.title) });
		if (lib.consoleHome)
			out.push({ key: 'desktop', title: t('gaming.homeScreen'), img: '', icon: 'home', go: () => play(d.id, 'desktop', t('gaming.homeScreen')) });
		const whole = lib.consoleHome ? t('gaming.consoleScreen') : t('gaming.desktop');
		out.push({ key: '', title: whole, img: lib.desktopImg, icon: 'monitor', go: () => play(d.id, '', whole) });
		for (const g of lib.games.filter((g) => g.kind !== 'console-continue'))
			out.push({
				key: g.id,
				title: g.title,
				img: artFor(d.id, g.id) || (g.id === 'steam' ? '/steam.svg' : ''),
				icon: '',
				badge: g.kind === 'game-running' ? t('gaming.running') : undefined,
				go: () => play(d.id, g.id, g.title)
			});
		return out;
	});
	const screenTiles = $derived<Tile[]>(
		displays.length > 1
			? displays.map((s) => ({
					key: 'd:' + s.idx,
					title: t('gaming.screenN', { n: s.idx + 1 }),
					sub: usage.displays[s.idx] ? t('gaming.inPane', { n: usage.displays[s.idx] }) : s.width ? `${s.width}×${s.height}` : '',
					img: '',
					icon: 'monitor',
					go: () => playDisplay(s.idx)
				}))
			: []
	);
	const windowTiles = $derived<Tile[]>(
		windows.map((w) => ({
			key: 'w:' + w.hwnd,
			title: w.title,
			sub: usage.windows[w.hwnd] ? t('gaming.inPane', { n: usage.windows[w.hwnd] }) : t('gaming.windowKind'),
			img: '',
			icon: 'monitor',
			go: () => playWindow(w)
		}))
	);

	// ---- art behind the pane (the selected tile's), never a stretched icon ----------------

	let bg = $state('');
	const bigArt = new Map<string, boolean>();
	function select(img: string) {
		if (!img) return void (bg = '');
		const known = bigArt.get(img);
		if (known !== undefined) return void (bg = known ? img : '');
		const im = new Image();
		im.onload = () => {
			const big = !img.endsWith('.svg') && im.naturalWidth >= 480;
			bigArt.set(img, big);
			if (big) bg = img;
		};
		im.src = img;
	}

	// ---- connect by ID --------------------------------------------------------------------

	let connectOpen = $state(false);

	nav.setOpts({
		onBack: () => {
			if (connectOpen) connectOpen = false;
			else if (dev) back();
		}
	});

	let unlistenNav: (() => void) | null = null;
	let dead = false;
	let lanTimer: ReturnType<typeof setInterval> | undefined;
	onMount(() => {
		onGamepadNav((s) => {
			if (focused) nav.ingestBridge(s);
		}).then((off) => (dead ? off() : (unlistenNav = off)));
		const refresh = () => api.lanDevices().then((d) => (lan = d)).catch(() => {});
		refresh();
		lanTimer = setInterval(refresh, 4000);
	});
	onDestroy(() => {
		dead = true;
		clearInterval(lanTimer);
		nav.stop();
		unlistenNav?.();
	});
	$effect(() => {
		if (focused) nav.start();
		else nav.stop();
	});

	// A vertical wheel scrolls a shelf sideways — only while the pane itself has nothing to
	// scroll down to (a small pane: the wheel must reach the rows below).
	function shelfWheel(e: WheelEvent) {
		const el = e.currentTarget as HTMLElement;
		if (Math.abs(e.deltaY) <= Math.abs(e.deltaX) || el.scrollWidth <= el.clientWidth) return;
		const body = el.closest<HTMLElement>('.pbody');
		if (body && body.scrollHeight > body.clientHeight + 1) return;
		e.preventDefault();
		el.scrollLeft += e.deltaY;
	}
</script>

<div class="cpane" class:focused data-couchui>
	<div class="pbg" class:on={!!bg} style:background-image={bg ? `url("${bg}")` : undefined} aria-hidden="true"></div>
	<div class="pshade" aria-hidden="true"></div>

	<div class="pbody">
		<header class="phead">
			<span class="num">{index + 1}</span>
			{#if connectOpen}
				<button class="rbtn" data-cue="back" use:navItem aria-label={t('couch.hintBack')} onclick={() => (connectOpen = false)}>
					<Icon name="arrowLeft" size={18} />
				</button>
			{:else if dev}
				<button class="rbtn" data-cue="back" use:navItem aria-label={t('couch.hintBack')} onclick={back}>
					<Icon name="arrowLeft" size={18} />
				</button>
				<h2>{dev.name}</h2>
				{#if lib}<span class="count">{t('couch.updated', { when: ago(lib.at, i18n.lang) })}</span>{/if}
				<button
					class="rbtn"
					class:spin={busy}
					use:navItem
					aria-label={t('couch.refresh')}
					title={t('couch.refresh')}
					onclick={() => dev && openDevice(dev.id, dev.name)}><Icon name="refresh" size={16} /></button
				>
			{:else if !onChoose}
				<h2>{t('split.pickGame')}</h2>
			{/if}
		</header>

		{#if connectOpen}
			<CouchConnect
				{nav}
				onPick={(id) => {
					connectOpen = false;
					openDevice(id);
				}}
			/>
		{:else if dev}
			{#if devTiles.length}
				<div class="shelf" onwheel={shelfWheel}>
					{#each devTiles as g (g.key)}
						<CouchTile title={g.title} img={g.img} icon={g.icon} badge={g.badge} {navItem} onselect={() => select(g.img)} onclick={g.go} />
					{/each}
				</div>
			{:else if busy}
				<div class="shelf">
					<CouchTile title={t('couch.loadGames')} sub={dev.name} icon="refresh" busy {navItem} onclick={() => {}} />
				</div>
			{/if}
			{#if err}<p class="err selectable">{err}</p>{/if}
			{#if screenTiles.length}
				<h3>{t('gaming.screens')}</h3>
				<div class="shelf" onwheel={shelfWheel}>
					{#each screenTiles as g (g.key)}
						<CouchTile title={g.title} sub={g.sub} img={g.img} icon={g.icon} {navItem} onselect={() => select('')} onclick={g.go} />
					{/each}
				</div>
			{/if}
			{#if windowTiles.length}
				<h3>{t('gaming.windows')}</h3>
				<div class="shelf" onwheel={shelfWheel}>
					{#each windowTiles as g (g.key)}
						<CouchTile title={g.title} sub={g.sub} img="" icon="monitor" {navItem} onselect={() => select('')} onclick={g.go} />
					{/each}
				</div>
			{/if}
		{:else if onChoose}
			<div class="pempty">
				<p>{t('couch.paneEmpty', { n: index + 1 })}</p>
				<button class="pchoose" use:navItem onclick={onChoose}>
					<Icon name="plus" size={18} />{t('couch.splitChooseHost')}
				</button>
			</div>
		{:else}
			{#if recents.length}
				<h3>{t('couch.continue')}</h3>
				<div class="shelf" onwheel={shelfWheel}>
					{#each recents as r (r.key)}
						<CouchTile
							title={r.title}
							sub={devName(r.target) + ' · ' + ago(r.at, i18n.lang)}
							img={r.img}
							icon={r.gameId ? '' : 'monitor'}
							{navItem}
							onselect={() => select(r.img)}
							onclick={() => play(r.target, r.gameId, r.title)}
						/>
					{/each}
				</div>
			{/if}
			<h3>{t('couch.yourDevices')}</h3>
			<div class="shelf" onwheel={shelfWheel}>
				{#each devices as d (d.id)}
					<CouchTile
						title={d.name}
						sub={(d.online ? t('couch.online') : t('couch.offline')) +
							' · ' +
							(d.count == null ? t('couch.notLoaded') : t('couch.gamesCount', { n: d.count }))}
						img={d.img}
						icon={d.icon || 'monitor'}
						{navItem}
						onselect={() => select(d.img)}
						onclick={() => openDevice(d.id, d.name)}
					/>
				{/each}
				<CouchTile title={t('couch.connect')} sub={t('couch.connectSub')} icon="plus" {navItem} onclick={() => (connectOpen = true)} />
			</div>
		{/if}
	</div>
</div>


<style>
	.pempty {
		flex: 1;
		min-height: 60%;
		display: flex;
		flex-direction: column;
		align-items: center;
		justify-content: center;
		gap: 16px;
		text-align: center;
	}
	.pempty p {
		margin: 0;
		font-size: 16px;
		color: rgb(255 255 255 / 0.6);
	}
	.pchoose {
		height: 48px;
		padding: 0 22px;
		display: inline-flex;
		align-items: center;
		gap: 10px;
		border: none;
		border-radius: 24px;
		background: #fff;
		color: #111;
		font: inherit;
		font-size: 16px;
		font-weight: 700;
		cursor: pointer;
	}
	.cpane {
		--couch-pad: clamp(16px, 3vw, 40px);
		position: relative;
		flex: 1;
		min-width: 0;
		min-height: 0;
		display: flex;
		flex-direction: column;
		overflow: hidden;
		background: oklch(0.14 0.015 260);
		color: #fff;
	}
	.pbg {
		position: absolute;
		inset: 0;
		background: center / cover no-repeat;
		opacity: 0;
		transition: opacity 0.25s ease;
	}
	.pbg.on {
		opacity: 1;
	}
	.pshade {
		position: absolute;
		inset: 0;
		pointer-events: none;
		background:
			linear-gradient(90deg, oklch(0.12 0.015 260 / 0.92), oklch(0.12 0.015 260 / 0.45)),
			linear-gradient(0deg, oklch(0.12 0.015 260 / 0.9), transparent 70%);
	}
	.pbody {
		position: relative;
		flex: 1;
		min-height: 0;
		overflow-y: auto;
		overflow-x: hidden;
		scrollbar-width: none;
		display: flex;
		flex-direction: column;
		padding: 18px 0 16px;
	}
	.pbody::-webkit-scrollbar {
		display: none;
	}
	/* Rows keep their height in a small pane: the pane scrolls instead of squashing them. */
	.pbody > :global(*) {
		flex: none;
	}
	.phead {
		display: flex;
		align-items: center;
		gap: 12px;
		padding: 0 var(--couch-pad) 6px;
		margin-bottom: auto;
	}
	.num {
		flex: none;
		width: 30px;
		height: 30px;
		display: grid;
		place-items: center;
		border-radius: 50%;
		background: rgb(255 255 255 / 0.18);
		color: #fff;
		font-size: 15px;
		font-weight: 800;
	}
	.cpane.focused .num {
		background: #fff;
		color: #111;
	}
	.phead h2 {
		margin: 0;
		min-width: 0;
		font-family: var(--font-display);
		font-size: clamp(20px, 2.4vw, 30px);
		font-weight: 700;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.count {
		font-size: 12.5px;
		color: rgb(255 255 255 / 0.6);
		white-space: nowrap;
	}
	.rbtn {
		flex: none;
		width: 34px;
		height: 34px;
		display: grid;
		place-items: center;
		border: 1px solid rgb(255 255 255 / 0.16);
		border-radius: 17px;
		background: rgb(255 255 255 / 0.08);
		color: #fff;
		cursor: pointer;
	}
	.rbtn.spin :global(svg) {
		animation: spin 0.9s linear 12;
	}
	@keyframes spin {
		to {
			transform: rotate(360deg);
		}
	}
	h3 {
		margin: 10px 0 0;
		padding: 0 var(--couch-pad);
		font-size: 16px;
		font-weight: 600;
	}
	.shelf {
		display: flex;
		gap: 14px;
		overflow-x: auto;
		overflow-y: hidden;
		padding: 10px var(--couch-pad) 12px;
		scroll-padding-inline: var(--couch-pad);
		scrollbar-width: none;
	}
	.shelf::-webkit-scrollbar {
		display: none;
	}
	.err {
		margin: 4px var(--couch-pad);
		font-size: 13px;
		color: var(--danger-text);
	}
</style>
