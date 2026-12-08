<script lang="ts">
	// Gaming-mode host games — a full IN-STAGE screen (NOT a popup), laid out like a console
	// launcher: a large hero for the selected tile (its art as the backdrop, title, kind) above
	// horizontal shelves of cover tiles. Shown after picking a host on the home: a
	// connecting/loading state while the host's library is fetched, then the shelf (Desktop
	// pinned first). Back (button / B / Esc) returns home. The pad moves along a shelf with
	// left/right (same-row nav + scrollIntoView inline scroll the shelf) and between shelves
	// with up/down.
	import { tick } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import { type GameInfo } from '#lib/api.js';
	import type { HostDisplay, WindowInfo } from '#lib/api.types.js';
	import { t } from '#lib/i18n.svelte.js';
	import { allPeers, fmtPeerId, normalizeId } from '#lib/peers.svelte.js';
	import type { GamepadNav } from '#lib/gamepadNav.svelte.js';

	type Props = {
		nav: GamepadNav;
		/** Host id being connected to (for the header). */
		target: string;
		/** Host display name from the picked card (LAN / recents); falls back to the peer store. */
		targetName?: string;
		/** Fetched games, or null while loading / on error. */
		games: GameInfo[] | null;
		/** Live host-desktop thumbnail (data URL) for the pinned Desktop card, if any. */
		desktopImg?: string;
		/** The whole-screen card is a console's home screen ("Home screen", not "Desktop"). */
		consoleHome?: boolean;
		loading: boolean;
		err: string;
		/** Launch: '' = whole Desktop, else the game id. */
		onPlay: (gameId: string) => void;
		onBack: () => void;
		/** Split pane: the host's open app windows. Picking one streams ONLY that window. */
		windows?: WindowInfo[];
		onPlayWindow?: (w: WindowInfo) => void;
		/** Split pane: the host's monitors. When given, the pane layout is used — Games, Open
		 * windows, Screens — instead of the single pinned Desktop card. */
		displays?: HostDisplay[];
		onPlayDisplay?: (idx: number) => void;
		/** Sources another pane already streams: hwnd / monitor idx → 1-based pane number. */
		usedWindows?: Record<number, number>;
		usedDisplays?: Record<number, number>;
		/** Couch: the shell draws the selected tile's art full-screen (behind its tab bar and
		 *  hints) instead of this screen's own backdrop. */
		onBackdrop?: (img: string) => void;
	};
	let {
		nav,
		target,
		targetName = '',
		games,
		desktopImg = '',
		consoleHome = false,
		loading,
		err,
		onPlay,
		onBack,
		windows = [],
		onPlayWindow,
		displays,
		onPlayDisplay,
		usedWindows = {},
		usedDisplays = {},
		onBackdrop
	}: Props = $props();
	// Header identity: name + icon of the host, like its home card. Name: the picked card, else
	// the stored peer (game/remote recents, devices, pushed identity) — never just the bare id.
	const peer = $derived(allPeers().find((p) => p.id === normalizeId(target)));
	const hostName = $derived.by(() => {
		const n = (targetName || peer?.name || '').trim();
		return n && normalizeId(n) !== normalizeId(target) ? n : '';
	});
	const hostImg = $derived(peer?.image && !peer.image.startsWith('icon:') ? peer.image : peer?.avatar);
	const hostIcon = $derived(peer?.image?.startsWith('icon:') ? peer.image.slice(5) : '');
	const paneMode = $derived(displays !== undefined);
	const navItem = nav.item;

	// Cover image for a fetched game: the host-sent cover, else the bundled Steam logo for
	// the Steam default, else none (the tile shows initials).
	function coverFor(g: GameInfo): string {
		if (g.image) return g.image;
		if (g.id === 'steam' || g.title.toLowerCase() === 'steam') return '/steam.svg';
		return '';
	}

	function initials(name: string) {
		return name.split(' ').map((w) => w[0]).slice(0, 2).join('').toUpperCase();
	}

	/** One launcher tile. `icon` is used when there is no art (else initials of the title). */
	type Tile = {
		key: string;
		title: string;
		sub: string;
		img: string;
		icon?: string;
		/** Pane number another pane already streams this source in. */
		used?: number;
		/** A short tag on the tile's corner ("Continue"). */
		badge?: string;
		play: () => void;
	};
	type Shelf = { key: string; label: string; tiles: Tile[]; empty?: string };

	// A console host lists the game in front as a "continue" card (kind `console-continue`):
	// pinned first, it streams that game as it is, without starting anything.
	const contGame = $derived((games ?? []).find((g) => g.kind === 'console-continue'));
	const contTile = $derived<Tile | undefined>(
		contGame && {
			key: 'g:' + contGame.id,
			title: contGame.title,
			sub: t('gaming.continueSub'),
			img: coverFor(contGame),
			badge: t('gaming.continue'),
			play: () => onPlay(contGame.id)
		}
	);
	const gameTiles = $derived(
		(games ?? []).filter((g) => g.kind !== 'console-continue').map<Tile>((g) => ({
			key: 'g:' + g.id,
			title: g.title,
			// A console host marks the game in front: it is continued, not started again.
			sub: g.kind === 'game-running' ? t('gaming.runningSub') : paneMode ? t('gaming.gameKind') : g.kind,
			badge: g.kind === 'game-running' ? t('gaming.running') : undefined,
			img: coverFor(g),
			play: () => onPlay(g.id)
		}))
	);

	const shelves = $derived.by<Shelf[]>(() => {
		if (!paneMode) {
			// The whole screen as it is ('' launches nothing): a desktop host's "Desktop", a
			// console's "Whole screen".
			const desktop: Tile = {
				key: 'desktop',
				title: consoleHome ? t('gaming.consoleScreen') : t('gaming.desktop'),
				sub: consoleHome ? t('gaming.consoleScreenSub') : t('gaming.wholeScreen'),
				img: desktopImg,
				icon: 'monitor',
				play: () => onPlay('')
			};
			// A console's home screen: the host brings it to the front first (`desktop`).
			const home: Tile[] = consoleHome
				? [
						{
							key: 'home',
							title: t('gaming.homeScreen'),
							sub: t('gaming.homeScreenSub'),
							img: '',
							icon: 'home',
							play: () => onPlay('desktop')
						}
					]
				: [];
			return [
				{
					key: 'all',
					label: t('gaming.sectionGames'),
					tiles: [...(contTile ? [contTile] : []), ...home, desktop, ...gameTiles],
					empty: gameTiles.length ? undefined : t('home.noHostGames')
				}
			];
		}
		// Split pane: one picker, three kinds of source. A source another pane already shows
		// carries an "in pane N" tag (still pickable: the same screen twice is allowed).
		const out: Shelf[] = [
			{
				key: 'games',
				label: t('gaming.sectionGames'),
				tiles: [...(contTile ? [contTile] : []), ...gameTiles],
				empty: gameTiles.length ? undefined : t('home.noHostGames')
			}
		];
		if (windows.length && onPlayWindow) {
			out.push({
				key: 'windows',
				label: t('gaming.windows'),
				tiles: windows.map((w) => ({
					key: 'w:' + w.hwnd,
					title: w.title,
					sub: usedWindows[w.hwnd] ? t('gaming.inPane', { n: usedWindows[w.hwnd] }) : t('gaming.windowKind'),
					img: '',
					icon: 'monitor',
					used: usedWindows[w.hwnd],
					play: () => onPlayWindow(w)
				}))
			});
		}
		const ds = displays?.length ? displays : [{ idx: 0, name: '', width: 0, height: 0, primary: true }];
		out.push({
			key: 'screens',
			label: t('gaming.screens'),
			tiles: ds.map((d) => ({
				key: 'd:' + d.idx,
				title: t('gaming.screenN', { n: d.idx + 1 }),
				sub: usedDisplays[d.idx]
					? t('gaming.inPane', { n: usedDisplays[d.idx] })
					: (d.width ? `${d.width}×${d.height}` : t('gaming.wholeScreen')) +
						(d.primary && d.width ? ` · ${t('gaming.primary')}` : ''),
				img: desktopImg && d.primary ? desktopImg : '',
				icon: 'monitor',
				used: usedDisplays[d.idx],
				play: () => onPlayDisplay?.(d.idx)
			}))
		});
		return out;
	});

	// The hero shows the selected tile: the one holding (pad / keyboard) focus, or the one under
	// the mouse. Falls back to the first tile so the hero is never empty.
	let selKey = $state('');
	const allTiles = $derived(shelves.flatMap((s) => s.tiles));
	const sel = $derived(allTiles.find((x) => x.key === selKey) ?? allTiles[0]);

	// Art too small to fill a tile (a PS5 host sends 80 px icons; the Steam logo is an SVG
	// mark) is shown as a centred icon instead of a stretched, blurry cover, and never as
	// the hero backdrop. Keyed by tile; set once the image has loaded.
	const SMALL_ART = 240;
	let small = $state<Record<string, boolean>>({});
	function artLoaded(key: string, e: Event) {
		const img = e.currentTarget as HTMLImageElement;
		const s = img.src.endsWith('.svg') || img.naturalWidth < SMALL_ART;
		if (small[key] !== s) small[key] = s;
	}
	const isSmall = (tile: Tile) => small[tile.key] ?? tile.img.endsWith('.svg');
	const bgImg = $derived(!loading && !err && sel?.img && small[sel.key] === false ? sel.img : '');
	$effect(() => onBackdrop?.(bgImg));

	// Once the list has loaded, select the first tile so controller nav starts ON a game — not
	// parked on the Back button (which registers first) or the bottom dock.
	let root = $state<HTMLElement>();
	let didAutofocus = false;
	$effect(() => {
		// Track loading/err/games so this re-runs as the fetch resolves.
		const ready = !loading && !err;
		void games;
		if (loading) {
			didAutofocus = false; // re-arm for the next fetch
			return;
		}
		if (!ready || didAutofocus) return;
		didAutofocus = true;
		// Wait for the tiles to mount + lay out, then focus the first one. nav.focus()
		// validates registration + visibility, so a not-yet-painted node is a no-op.
		tick().then(() => {
			const first = root?.querySelector<HTMLElement>('.tile');
			if (first) nav.focus(first);
		});
	});

	// A vertical mouse wheel scrolls a shelf sideways (it has no vertical scroll of its own).
	function shelfWheel(e: WheelEvent) {
		const el = e.currentTarget as HTMLElement;
		if (Math.abs(e.deltaY) <= Math.abs(e.deltaX) || el.scrollWidth <= el.clientWidth) return;
		e.preventDefault();
		el.scrollLeft += e.deltaY;
	}
</script>

<div class="gscreen" bind:this={root}>
	{#if bgImg && !onBackdrop}
		<!-- Backdrop: the selected tile's art, faded into the page. No blur filter on purpose
		     (software-painted webviews such as the Orange Pi's would repaint it expensively). -->
		<img class="backdrop" src={bgImg} alt="" aria-hidden="true" />
	{/if}

	<div class="ghead">
		<button class="back" use:navItem onclick={onBack} aria-label={t('gaming.back')}>
			<Icon name="arrowRight" size={16} class="flip" />
		</button>
		<span class="havatar">
			{#if hostImg}<img src={hostImg} alt="" />{:else if hostIcon}<Icon name={hostIcon} size={18} />{:else if hostName}{initials(hostName)}{:else}<Icon name="monitor" size={18} />{/if}
		</span>
		<span class="hmeta">
			{#if hostName}
				<span class="htitle selectable">{hostName}</span>
				<span class="hid mono selectable">{fmtPeerId(target)}</span>
			{:else}
				<span class="htitle mono selectable">{fmtPeerId(target)}</span>
			{/if}
		</span>
	</div>

	{#if loading}
		<!-- Skeleton of the launcher (hero + one shelf) while the host's list is fetched. -->
		<div class="hero skel-hero" role="status" aria-busy="true" aria-label={t('home.fetching')}>
			<span class="skel skel-title"></span>
			<span class="skel skel-sub"></span>
		</div>
		<div class="shelves" aria-hidden="true">
			<section class="shelfwrap">
				<span class="skel skel-label"></span>
				<div class="shelf">
					{#each [0, 1, 2, 3, 4] as i (i)}
						<span class="tile skel" style:animation-delay="{i * 90}ms"></span>
					{/each}
				</div>
			</section>
		</div>
	{:else if err}
		<div class="state err selectable">{err}</div>
		<button class="btn" use:navItem onclick={onBack}>{t('gaming.back')}</button>
	{:else}
		<div class="hero" class:compact={paneMode}>
			{#if sel}
				<h2 class="htitle-big">{sel.title}</h2>
				<span class="hsub mono">{sel.sub}</span>
			{/if}
		</div>

		<div class="shelves">
			{#each shelves as s (s.key)}
				<section class="shelfwrap">
					<div class="section mono">{s.label}</div>
					{#if s.tiles.length}
						<div class="shelf" onwheel={shelfWheel}>
							{#each s.tiles as tile (tile.key)}
								<button
									class="tile"
									class:sel={sel?.key === tile.key}
									class:art={!!tile.img && !isSmall(tile)}
									use:navItem
									onfocus={() => (selKey = tile.key)}
									onpointerenter={() => (selKey = tile.key)}
									onclick={tile.play}
									aria-label={tile.title}
								>
									{#if tile.img}
										<img
											src={tile.img}
											alt=""
											class:icon={isSmall(tile)}
											onload={(e) => artLoaded(tile.key, e)}
										/>
									{:else}
										<span class="tmark">
											{#if tile.icon}<Icon name={tile.icon} size={30} />{:else}{initials(tile.title)}{/if}
										</span>
									{/if}
									<span class="tname">{tile.title}</span>
									{#if tile.used}<span class="used mono">{tile.used}</span>{/if}
									{#if tile.badge}<span class="badge">{tile.badge}</span>{/if}
								</button>
							{/each}
						</div>
					{/if}
					{#if s.empty}<div class="hint">{s.empty}</div>{/if}
				</section>
			{/each}
		</div>
	{/if}
</div>

<style>
	.gscreen {
		position: relative;
		flex: 1;
		min-height: 0;
		overflow-x: hidden;
		overflow-y: auto;
		display: flex;
		flex-direction: column;
		padding: 28px 0 20px;
		gap: 16px;
		isolation: isolate;
	}
	.backdrop {
		position: absolute;
		inset: 0 0 auto 0;
		width: 100%;
		height: 72%;
		object-fit: cover;
		opacity: 0.32;
		z-index: -1;
		pointer-events: none;
		-webkit-mask-image: linear-gradient(180deg, #000 0%, #000 35%, transparent 100%);
		mask-image: linear-gradient(180deg, #000 0%, #000 35%, transparent 100%);
	}
	.ghead {
		display: flex;
		align-items: center;
		gap: 12px;
		padding: 0 40px;
	}
	.back {
		width: 36px;
		height: 36px;
		display: grid;
		place-items: center;
		border: 1px solid var(--border);
		border-radius: 9px;
		background: var(--surface-2);
		color: var(--text-muted);
		cursor: pointer;
		flex: none;
	}
	.back:hover {
		background: var(--surface-3);
		color: var(--text);
	}
	.back :global(.flip) {
		transform: rotate(180deg);
	}
	.havatar {
		width: 40px;
		height: 40px;
		border-radius: 10px;
		background: var(--accent-soft);
		color: var(--accent-fg);
		display: grid;
		place-items: center;
		font-weight: 700;
		font-size: 13px;
		font-family: var(--font-display);
		flex: none;
		overflow: hidden;
	}
	.havatar img {
		width: 100%;
		height: 100%;
		object-fit: cover;
		display: block;
	}
	.hmeta {
		display: flex;
		flex-direction: column;
		line-height: 1.25;
		min-width: 0;
	}
	.htitle {
		font-size: 17px;
		font-weight: 600;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.htitle.mono {
		letter-spacing: 0.04em;
	}
	.hid {
		font-size: 12px;
		color: var(--text-faint);
		letter-spacing: 0.04em;
	}
	.state {
		display: flex;
		align-items: center;
		justify-content: center;
		gap: 10px;
		font-size: 14px;
		color: var(--text-muted);
		padding: 40px 24px;
	}
	.state.err {
		color: var(--danger-text);
		word-break: break-word;
		text-align: center;
		max-width: 480px;
		align-self: center;
	}
	.gscreen > :global(.btn) {
		align-self: center;
	}
	/* Loading skeleton: grey blocks in the launcher's shapes, pulsing gently (opacity only). */
	.skel {
		display: block;
		background: var(--surface-3);
		border-radius: 8px;
		animation: skel-pulse 1.4s ease-in-out infinite;
	}
	.tile.skel {
		border-color: transparent;
		cursor: default;
		border-radius: var(--r);
	}
	.skel-title {
		width: min(420px, 60%);
		height: clamp(26px, 4.2vw, 46px);
	}
	.skel-sub {
		width: 180px;
		height: 13px;
		margin-top: 4px;
	}
	.skel-label {
		width: 64px;
		height: 11px;
		margin: 0 40px;
		border-radius: 4px;
	}
	@keyframes skel-pulse {
		0%,
		100% {
			opacity: 0.55;
		}
		50% {
			opacity: 1;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.skel {
			animation: none;
		}
	}


	/* Hero: the selected tile's title, big, bottom-aligned above the shelves. */
	.hero {
		flex: 1;
		min-height: 120px;
		display: flex;
		flex-direction: column;
		justify-content: flex-end;
		gap: 6px;
		padding: 0 40px;
	}
	.hero.compact {
		min-height: 64px;
	}
	.htitle-big {
		margin: 0;
		font-family: var(--font-display);
		font-size: clamp(26px, 4.2vw, 46px);
		font-weight: 700;
		letter-spacing: -0.02em;
		line-height: 1.1;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
		text-shadow: 0 2px 18px rgb(0 0 0 / 0.35);
	}
	.hero.compact .htitle-big {
		font-size: clamp(20px, 3vw, 30px);
	}
	.hsub {
		font-size: 12.5px;
		color: var(--text-muted);
		letter-spacing: 0.03em;
	}

	.shelves {
		display: flex;
		flex-direction: column;
		gap: 10px;
	}
	.section {
		padding: 0 40px;
		font-size: 11px;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: var(--text-faint, var(--text-muted));
	}
	/* One horizontal row of tiles. The vertical padding leaves room for the selected tile's
	   scale + ring (overflow-y is clipped); the side padding lines the row up with the hero.
	   overflow-y is set explicitly so it doesn't compute to `auto` and become a nav scroll box. */
	.shelf {
		display: flex;
		gap: 16px;
		overflow-x: auto;
		overflow-y: hidden;
		padding: 14px 40px 16px;
		scroll-padding-inline: 40px;
		scrollbar-width: none;
	}
	.shelf::-webkit-scrollbar {
		display: none;
	}
	.hint {
		font-size: 12.5px;
		color: var(--text-faint);
		padding: 8px 40px;
	}

	.tile {
		position: relative;
		flex: none;
		height: clamp(110px, 21vh, 190px);
		aspect-ratio: 16 / 9;
		padding: 0;
		border: 1px solid var(--border);
		border-radius: var(--r);
		background: var(--surface-2);
		color: var(--text);
		cursor: pointer;
		overflow: hidden;
		display: grid;
		place-items: center;
		transition:
			transform var(--dur) var(--ease),
			border-color var(--dur) var(--ease),
			box-shadow var(--dur) var(--ease);
	}
	.tile img {
		position: absolute;
		inset: 0;
		width: 100%;
		height: 100%;
		object-fit: cover;
		display: block;
	}
	/* Small art: a centred icon at close to its own size, not a stretched cover. */
	.tile img.icon {
		position: static;
		width: auto;
		height: 52%;
		aspect-ratio: 1;
		max-width: 50%;
		margin-bottom: 18px;
		border-radius: 14px;
		object-fit: contain;
	}
	.tmark {
		width: 64px;
		height: 64px;
		margin-bottom: 18px;
		border-radius: 16px;
		background: var(--accent-soft);
		color: var(--accent-fg);
		display: grid;
		place-items: center;
		font-weight: 700;
		font-size: 22px;
		font-family: var(--font-display);
	}
	.tname {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		padding: 18px 12px 9px;
		font-size: 13px;
		font-weight: 600;
		text-align: left;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.tile.art .tname {
		color: #fff;
		background: linear-gradient(180deg, transparent, rgb(0 0 0 / 0.72));
	}
	.tile.sel {
		transform: scale(1.06);
		border-color: var(--accent);
		box-shadow:
			0 0 0 2px var(--accent),
			0 10px 28px -8px rgb(0 0 0 / 0.55);
		z-index: 1;
	}
	.tile:hover {
		border-color: var(--border-strong);
	}
	@media (prefers-reduced-motion: reduce) {
		.tile {
			transition: none;
		}
		.tile.sel {
			transform: none;
		}
	}
	.badge {
		position: absolute;
		top: 8px;
		left: 8px;
		padding: 3px 8px;
		border-radius: 6px;
		background: var(--accent);
		color: var(--accent-contrast, #fff);
		font-size: 11px;
		font-weight: 600;
		letter-spacing: 0.02em;
	}
	.used {
		position: absolute;
		top: 8px;
		right: 8px;
		min-width: 22px;
		height: 22px;
		padding: 0 6px;
		display: grid;
		place-items: center;
		border-radius: 11px;
		background: var(--accent);
		color: var(--accent-contrast, #fff);
		font-size: 11px;
	}
</style>
