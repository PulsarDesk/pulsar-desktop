<script lang="ts">
	// Games (remote mode): this computer's game list — what it publishes to clients as a host.
	// Same look as game mode's Library: a hero with the focused game's art and its actions, a
	// search + "Scan games" toolbar, and a grid of 16:9 cover tiles. Hovering / focusing a tile
	// selects it for the hero; a tile click starts it. Controllers and the folder scan follow.
	import { onMount } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import Controllers from '#lib/Controllers.svelte';
	import Modal from '#lib/Modal.svelte';
	import GameForm from '#lib/screens/Games/GameForm.svelte';
	import FolderScan from '#lib/screens/Games/FolderScan.svelte';
	import { api, onFileDrop } from '#lib/api.js';
	import { gameStore, removeGame, isBuiltin, ensureSteamDefault, addGame, DESKTOP_ID, type Game } from '#lib/games.svelte.js';
	import type { GameDraft } from '#lib/screens/Games/GameForm.svelte';
	import { libImport, importLibraries } from '#lib/libraryImport.svelte.js';
	import { t, i18n } from '#lib/i18n.svelte.js';

	type Props = { onStream: (game: Game) => void };
	let { onStream }: Props = $props();

	// The built-in Desktop entry keeps its default title as data ("Desktop", or "Desktop"
	// saved by older versions); show it in the UI language unless the user renamed it.
	const gameTitle = (g: Game) =>
		isBuiltin(g.id) && (g.title === 'Desktop' || g.title === 'Masaüstü') ? t('gaming.desktop') : g.title;
	// The built-in Desktop entry shows this computer's wallpaper; Steam its own backdrop.
	let wallpaper = $state('');
	const isSteam = (g: Game) => g.id === 'steam' || (!g.image && g.title.trim().toLowerCase() === 'steam');
	// Only pictures the webview can load (as game mode's Library does).
	const artOf = (g: Game) =>
		g.image && /^(data:|https?:|\/)/.test(g.image) ? g.image : g.id === DESKTOP_ID ? wallpaper : '';
	let padsOpen = $state(false);
	const initials = (s: string) =>
		s.split(/\s+/).filter(Boolean).map((w) => w[0]).slice(0, 2).join('').toUpperCase();

	// Opened by the add / edit buttons; the modal + its state live in <GameForm>.
	let openForm = $state<(g?: Game, draft?: GameDraft) => void>(() => {});
	let fillForm = $state<(d: GameDraft) => void>(() => {});
	let formOpen = $state(false);

	// ---- drag & drop: an .exe / shortcut dropped anywhere on this screen adds it ----
	let dragging = $state(false);
	async function dropped(paths: string[]) {
		const drafts = (await Promise.all(paths.map((p) => api.inspectGameFile(p).catch(() => null)))).filter(
			(d): d is GameDraft => !!d
		);
		if (!drafts.length) return;
		// Into the open form, or one file → the form prefilled to confirm.
		if (formOpen) return fillForm(drafts[0]);
		if (drafts.length === 1) return openForm(undefined, drafts[0]);
		// Several at once: add them all (not twice the same program + arguments).
		let n = 0;
		for (const d of drafts) {
			if (gameStore.games.some((g) => g.path === d.path && g.args === d.args)) continue;
			addGame({ ...d, command: '', cmdStart: '', cmdStop: '' });
			n++;
		}
		scanNote = t('games.dropAdded', { n });
	}

	// ---- search ----
	let query = $state('');
	const fold = (s: string) =>
		s.toLocaleLowerCase(i18n.lang).normalize('NFD').replace(/\p{M}/gu, '').replace(/ı/g, 'i');
	const shown = $derived.by(() => {
		const words = fold(query).split(/\s+/).filter(Boolean);
		return words.length ? gameStore.games.filter((g) => words.every((w) => fold(gameTitle(g)).includes(w))) : gameStore.games;
	});

	// ---- selection (hero) ----
	let selId = $state('');
	const sel = $derived(shown.find((g) => g.id === selId) ?? shown[0]);
	const selArt = $derived(sel ? artOf(sel) : '');

	// ---- library scan (Steam / Epic / GOG / …) ----
	let scanNote = $state('');
	function scan() {
		scanNote = '';
		importLibraries().then((n) => (scanNote = n > 0 ? t('couch.libAdded', { n }) : t('couch.libNone')));
	}

	// ---- launch ----
	async function launch(g: Game) {
		if (g.cmdStart) await api.runCommand(g.cmdStart);
		if (g.type === 'program' && g.path) await api.runCommand(`"${g.path}" ${g.args}`.trim());
		else if (g.type === 'command' && g.command) await api.runCommand(g.command);
		onStream(g);
	}

	onMount(() => {
		// Seed a deletable Steam default once, if Steam is installed.
		api.steamPath().then((p) => ensureSteamDefault(p)).catch(() => {});
		api.desktopWallpaper().then((w) => (wallpaper = w ?? '')).catch(() => {});
		let off: (() => void) | undefined;
		let gone = false;
		void onFileDrop((kind, paths) => {
			dragging = kind === 'over';
			if (kind === 'drop') void dropped(paths);
		}).then((u) => (gone ? u() : (off = u)));
		return () => {
			gone = true;
			off?.();
		};
	});
</script>

<section class="hero" class:has-art={!!selArt || (!!sel && isSteam(sel))} class:steam={!selArt && !!sel && isSteam(sel)}>
	{#if selArt}<img class="backdrop" src={selArt} alt="" decoding="async" />{:else if sel && isSteam(sel)}<img class="steam-mark hero-mark" src="/steam.svg" alt="" />{/if}
	<div class="shade"></div>
	<div class="hero-body">
		<span class="eyebrow"><Icon name="monitor" size={14} />{t('games.title')} · {t('games.count', { n: gameStore.games.length })}</span>
		<h1>{sel ? gameTitle(sel) : t('games.title')}</h1>
		{#if sel}
			<div class="hero-acts">
				<button class="hero-play" onclick={() => launch(sel)}><Icon name="play" size={17} />{t('games.launch')}</button>
				<button class="hero-ghost" onclick={() => openForm(sel)}><Icon name="settings" size={16} />{t('games.edit')}</button>
				{#if !isBuiltin(sel.id)}
					<button class="hero-ghost" onclick={() => removeGame(sel.id)}><Icon name="x" size={16} />{t('games.remove')}</button>
				{/if}
			</div>
		{:else}
			<p class="hero-sub">{t('games.sub')}</p>
		{/if}
	</div>
</section>

<div class="toolbar">
	<label class="search">
		<Icon name="search" size={16} />
		<input type="search" bind:value={query} placeholder={t('couch.search')} aria-label={t('couch.search')} />
	</label>
	<span class="note" aria-live="polite">
		{#if libImport.running}{t('games.scanning')}{:else}{scanNote}{/if}
	</span>
	<button class="btn" class:busy={libImport.running} disabled={libImport.running} onclick={scan}>
		<Icon name="refresh" size={16} />{t('couch.libScan')}
	</button>
	<button class="btn" onclick={() => (padsOpen = true)}><Icon name="gaming" size={16} />{t('settings.tab.controllers')}</button>
	<button class="btn btn-primary" onclick={() => openForm()}><Icon name="plus" size={16} />{t('games.add')}</button>
</div>

{#if gameStore.games.length === 0}
	<div class="empty card">
		<Icon name="gaming" size={28} />
		<div class="et">{t('games.empty')}</div>
		<!-- eslint-disable-next-line svelte/no-at-html-tags -->
		<p>{@html t('games.emptyBody')}</p>
	</div>
{:else if shown.length === 0}
	<div class="empty card"><div class="et">{t('couch.noResults')}</div></div>
{:else}
	<div class="grid">
		{#each shown as g (g.id)}
			{@const art = artOf(g)}
			<button
				class="tile"
				class:sel={sel?.id === g.id}
				class:art={!!art || isSteam(g)}
				class:steam={!art && isSteam(g)}
				onpointerenter={() => (selId = g.id)}
				onfocus={() => (selId = g.id)}
				onclick={() => launch(g)}
				aria-label={`${t('games.launch')}: ${gameTitle(g)}`}
			>
				{#if art}
					<img src={art} alt="" loading="lazy" decoding="async" />
				{:else if isSteam(g)}
					<img class="steam-mark" src="/steam.svg" alt="" />
				{:else}
					<span class="mark">{initials(gameTitle(g))}</span>
				{/if}
				<span class="foot"><span class="name">{gameTitle(g)}</span></span>
				<span class="playhint"><Icon name="play" size={18} /></span>
			</button>
		{/each}
	</div>
{/if}

<!-- Controllers: behind the toolbar button (and in Settings → Controllers), not inline. -->
{#if padsOpen}
	<Modal title={t('settings.tab.controllers')} onClose={() => (padsOpen = false)}>
		<Controllers />
	</Modal>
{/if}

<FolderScan />

<GameForm bind:open={openForm} bind:fill={fillForm} bind:isOpen={formOpen} {dragging} />

{#if dragging && !formOpen}
	<div class="dropcover" aria-hidden="true">
		<div class="dropcard"><Icon name="download" size={30} />{t('games.dropAdd')}</div>
	</div>
{/if}

<style>
	/* ---- hero: the focused game's art behind its title and actions ---- */
	.hero {
		position: relative;
		overflow: hidden;
		min-height: 220px;
		border-radius: var(--r-lg);
		border: 1px solid var(--border);
		background: linear-gradient(135deg, var(--accent-soft), var(--surface));
		margin-bottom: 16px;
		display: flex;
		align-items: flex-end;
	}
	.backdrop {
		position: absolute;
		inset: 0;
		width: 100%;
		height: 100%;
		object-fit: cover;
		transform: scale(1.04);
		animation: fade 220ms var(--ease);
	}
	@keyframes fade {
		from {
			opacity: 0;
		}
	}
	.shade {
		position: absolute;
		inset: 0;
		background: linear-gradient(to top, rgb(0 0 0 / 0.78), rgb(0 0 0 / 0.25) 55%, rgb(0 0 0 / 0.05));
		opacity: 0;
	}
	.has-art .shade {
		opacity: 1;
	}
	.hero-body {
		position: relative;
		padding: 22px 24px;
		display: flex;
		flex-direction: column;
		gap: 8px;
		min-width: 0;
		width: 100%;
	}
	.eyebrow {
		display: inline-flex;
		align-items: center;
		gap: 7px;
		font-size: 12.5px;
		font-weight: 600;
		color: var(--text-muted);
	}
	h1 {
		margin: 0;
		font-family: var(--font-display);
		font-size: clamp(24px, 3.2vw, 38px);
		letter-spacing: -0.03em;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.has-art .eyebrow {
		color: rgb(255 255 255 / 0.8);
	}
	.has-art h1 {
		color: #fff;
		text-shadow: 0 2px 20px rgb(0 0 0 / 0.5);
	}
	.hero-sub {
		margin: 0;
		color: var(--text-muted);
		font-size: 14px;
	}
	.hero-acts {
		display: flex;
		flex-wrap: wrap;
		gap: 10px;
		margin-top: 4px;
	}
	.hero-play,
	.hero-ghost {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		height: 40px;
		padding: 0 18px;
		border-radius: 20px;
		font: inherit;
		font-size: 14px;
		font-weight: 600;
		cursor: pointer;
	}
	.hero-play {
		border: none;
		background: var(--accent);
		color: var(--text-on-accent);
	}
	.has-art .hero-play {
		background: #fff;
		color: #111;
	}
	.hero-ghost {
		border: 1px solid var(--border-strong);
		background: var(--surface);
		color: var(--text);
	}
	.has-art .hero-ghost {
		border-color: rgb(255 255 255 / 0.2);
		background: rgb(0 0 0 / 0.3);
		color: #fff;
	}
	.has-art .hero-ghost:hover {
		background: rgb(255 255 255 / 0.14);
	}

	/* ---- toolbar ---- */
	.toolbar {
		display: flex;
		align-items: center;
		gap: 10px;
		margin-bottom: 14px;
	}
	.search {
		display: flex;
		align-items: center;
		gap: 8px;
		flex: 0 1 320px;
		min-width: 160px;
		height: 38px;
		padding: 0 12px;
		border: 1px solid var(--border);
		border-radius: 19px;
		background: var(--surface);
		color: var(--text-faint);
	}
	.search:focus-within {
		border-color: var(--accent);
	}
	.search input {
		flex: 1;
		min-width: 0;
		border: none;
		outline: none;
		background: none;
		color: var(--text);
		font: inherit;
		font-size: 14px;
	}
	.note {
		flex: 1;
		min-width: 0;
		font-size: 13px;
		color: var(--text-muted);
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.toolbar .btn {
		flex: none;
	}
	.busy :global(svg) {
		animation: spin 0.9s linear infinite;
	}
	@keyframes spin {
		to {
			transform: rotate(360deg);
		}
	}

	/* ---- grid of 16:9 cover tiles ---- */
	.grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(190px, 1fr));
		gap: 14px;
		margin-bottom: 22px;
	}
	.tile {
		position: relative;
		aspect-ratio: 16 / 9;
		padding: 0;
		border: 1px solid var(--border);
		border-radius: 12px;
		background: linear-gradient(135deg, var(--accent-soft), var(--surface));
		overflow: hidden;
		cursor: pointer;
		display: grid;
		place-items: center;
		color: var(--text);
		transition:
			transform 140ms var(--ease),
			box-shadow 140ms var(--ease),
			border-color 140ms var(--ease);
	}
	.tile img {
		position: absolute;
		inset: 0;
		width: 100%;
		height: 100%;
		object-fit: cover;
	}
	.mark {
		font-family: var(--font-display);
		font-weight: 700;
		font-size: 26px;
		color: var(--accent-fg);
		margin-bottom: 18px;
	}
	.foot {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		padding: 18px 10px 8px;
		text-align: left;
	}
	.tile.art .foot {
		background: linear-gradient(to top, rgb(0 0 0 / 0.75), transparent);
		color: #fff;
	}
	.name {
		display: block;
		font-size: 13px;
		font-weight: 600;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.playhint {
		position: absolute;
		top: 8px;
		right: 8px;
		width: 32px;
		height: 32px;
		border-radius: 50%;
		display: grid;
		place-items: center;
		background: #fff;
		color: #111;
		opacity: 0;
		transform: scale(0.85);
		transition:
			opacity 140ms var(--ease),
			transform 140ms var(--ease);
	}
	.tile.sel {
		transform: translateY(-2px);
		border-color: var(--accent);
		box-shadow:
			0 0 0 2px var(--accent),
			0 10px 24px rgb(0 0 0 / 0.25);
	}
	.tile.sel .playhint {
		opacity: 1;
		transform: none;
	}
	.tile:focus-visible {
		outline: none;
	}
	@media (prefers-reduced-motion: reduce) {
		.tile,
		.playhint,
		.backdrop {
			transition: none;
			animation: none;
		}
	}

	/* Steam: its own dark-blue backdrop with the logo (no game art to show). */
	.steam {
		background: radial-gradient(120% 140% at 20% 0%, #2a475e 0%, #1b2838 45%, #171a21 100%);
	}
	.steam-mark {
		width: 34%;
		max-width: 84px;
		aspect-ratio: 1;
		margin-bottom: 18px;
		filter: drop-shadow(0 4px 14px rgb(0 0 0 / 0.45));
	}
	.tile img.steam-mark {
		position: static;
		width: 34%;
		height: auto;
	}
	.hero-mark {
		position: absolute;
		right: 6%;
		top: 50%;
		width: 150px;
		max-width: 150px;
		margin: 0;
		transform: translateY(-50%);
		opacity: 0.9;
	}
	/* Files dragged over the screen: the whole screen is the drop target. */
	.dropcover {
		position: fixed;
		inset: 0;
		z-index: 50;
		display: grid;
		place-items: center;
		background: rgb(0 0 0 / 0.35);
		pointer-events: none;
		animation: fade 120ms var(--ease);
	}
	.dropcard {
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 12px;
		padding: 34px 48px;
		border: 2px dashed var(--accent);
		border-radius: var(--r-lg);
		background: var(--surface);
		color: var(--text);
		font-size: 17px;
		font-weight: 600;
		box-shadow: 0 20px 50px rgb(0 0 0 / 0.3);
	}
	.empty {
		text-align: center;
		color: var(--text-faint);
		padding: 32px 24px;
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 8px;
		margin-bottom: 18px;
	}
	.empty .et {
		font-family: var(--font-display);
		font-size: 17px;
		color: var(--text);
	}
	.empty p {
		font-size: 13.5px;
		margin: 0;
	}
</style>
