<script lang="ts">
	// Couch Library: THIS computer's own games (the ones it publishes as a host), to play
	// here — A starts the game on this machine (`launch_local_game`), no stream. The games of
	// other devices are on Home (one list, each tile naming its device) and on each device's
	// page. Search filters by title.
	import Icon from '#lib/Icon.svelte';
	import CouchTile from './CouchTile.svelte';
	import { t, i18n } from '#lib/i18n.svelte.js';
	import type { GamepadNav } from '#lib/gamepadNav.svelte.js';

	export type LocalGame = { id: string; title: string; img: string };
	type Props = {
		nav: GamepadNav;
		games: LocalGame[];
		/** Start a game here. */
		onLaunch: (g: LocalGame) => void;
		onBackdrop: (img: string) => void;
		/** Search text ('' = all); `onSearch` opens the keyboard. */
		query?: string;
		onSearch: () => void;
		/** Look for Steam / Epic / GOG games again; `scanning` while it runs. */
		onScan?: () => void;
		scanning?: boolean;
	};
	let { nav, games, onLaunch, onBackdrop, query = '', onSearch, onScan, scanning = false }: Props = $props();
	const navItem = nav.item;

	const fold = (s: string) =>
		s.toLocaleLowerCase(i18n.lang).normalize('NFD').replace(/\p{M}/gu, '').replace(/ı/g, 'i');
	const shown = $derived.by(() => {
		const words = fold(query).split(/\s+/).filter(Boolean);
		return words.length ? games.filter((g) => words.every((w) => fold(g.title).includes(w))) : games;
	});
	let selId = $state('');
	const sel = $derived(shown.find((g) => g.id === selId) ?? shown[0]);
	$effect(() => onBackdrop(sel?.img ?? ''));
</script>

<div class="clib">
	<header class="lhead">
		<span class="eyebrow"><Icon name="monitor" size={14} />{t('couch.thisPc')}</span>
		<h1>{sel ? sel.title : t('couch.library')}</h1>
		<div class="acts">
			{#if sel}
				<button class="play" data-navdefault use:navItem onclick={() => onLaunch(sel)}>
					<Icon name="play" size={18} />{t('couch.playHere')}
				</button>
			{/if}
			<button class="search" class:has={!!query} use:navItem onclick={onSearch}>
				<Icon name="search" size={18} />
				<span>{query || t('couch.search')}</span>
			</button>
			{#if onScan}
				<button class="scan" class:spin={scanning} use:navItem disabled={scanning} onclick={onScan}>
					<Icon name="refresh" size={17} />{t('couch.libScan')}
				</button>
			{/if}
		</div>
	</header>

	<section class="row">
		{#if query}<div class="rhead"><h2>{t('couch.results', { n: shown.length })}</h2></div>{/if}
		{#if shown.length}
			<div class="grid">
				{#each shown as g (g.id)}
					<CouchTile
						title={g.title}
						sub={t('couch.thisPc')}
						img={g.img}
						selected={sel?.id === g.id}
						{navItem}
						onselect={() => (selId = g.id)}
						onclick={() => onLaunch(g)}
					/>
				{/each}
			</div>
		{:else}
			<div class="empty">{query ? t('couch.noResults') : t('couch.noLocalGames')}</div>
		{/if}
	</section>
</div>

<style>
	.clib {
		flex: 1;
		min-height: 0;
		overflow-x: hidden;
		overflow-y: auto;
		display: flex;
		flex-direction: column;
		gap: 14px;
		padding-bottom: 24px;
		scrollbar-width: none;
	}
	.clib::-webkit-scrollbar {
		display: none;
	}
	.lhead {
		flex: none;
		min-height: max(150px, 24vh);
		display: flex;
		flex-direction: column;
		justify-content: flex-end;
		gap: 8px;
		padding: 0 var(--couch-pad);
	}
	.eyebrow {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		font-size: 13px;
		font-weight: 600;
		color: rgb(255 255 255 / 0.78);
	}
	h1 {
		margin: 0;
		font-family: var(--font-display);
		font-size: clamp(26px, 4vw, 48px);
		font-weight: 700;
		letter-spacing: -0.02em;
		color: #fff;
		text-shadow: 0 2px 24px rgb(0 0 0 / 0.5);
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.rhead {
		display: flex;
		align-items: center;
		gap: 10px;
		padding: 0 var(--couch-pad);
	}
	.rhead h2 {
		margin: 0;
		font-size: 19px;
		font-weight: 600;
		color: #fff;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.acts {
		display: flex;
		flex-wrap: wrap;
		gap: 12px;
		margin-top: 6px;
	}
	.play {
		display: inline-flex;
		align-items: center;
		gap: 10px;
		height: 44px;
		padding: 0 22px;
		border: none;
		border-radius: 22px;
		background: #fff;
		color: #111;
		font: inherit;
		font-size: 15px;
		font-weight: 700;
		cursor: pointer;
	}
	/* Search button beside Play: what was typed, or "Search". */
	.search {
		align-self: flex-start;
		display: inline-flex;
		align-items: center;
		gap: 10px;
		height: 44px;
		min-width: 260px;
		max-width: 100%;
		padding: 0 18px;
		border: 1px solid rgb(255 255 255 / 0.14);
		border-radius: 22px;
		background: rgb(0 0 0 / 0.25);
		color: rgb(255 255 255 / 0.6);
		font: inherit;
		font-size: 15px;
		cursor: pointer;
	}
	.scan {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		height: 44px;
		padding: 0 18px;
		border: 1px solid rgb(255 255 255 / 0.14);
		border-radius: 22px;
		background: rgb(0 0 0 / 0.25);
		color: rgb(255 255 255 / 0.8);
		font: inherit;
		font-size: 15px;
		cursor: pointer;
	}
	.scan:hover {
		background: rgb(255 255 255 / 0.12);
		color: #fff;
	}
	.scan.spin :global(svg) {
		animation: spin 0.9s linear infinite;
	}
	@keyframes spin {
		to {
			transform: rotate(360deg);
		}
	}
	.search.has {
		color: #fff;
		border-color: rgb(255 255 255 / 0.4);
	}
	.search span {
		overflow: hidden;
		white-space: nowrap;
		text-overflow: ellipsis;
	}
	/* Search results: tiles wrap into a grid (room around each for the selection ring). */
	.grid {
		display: flex;
		flex-wrap: wrap;
		gap: 18px;
		padding: 12px var(--couch-pad) 14px;
	}
	.empty {
		margin: 0 var(--couch-pad);
		font-size: 14px;
		color: rgb(255 255 255 / 0.65);
	}
</style>
