<script lang="ts">
	// Couch Home: the last game played up front (its art fills the screen behind, owned by
	// the shell), with Play and the device's games; then "Continue playing", the devices
	// found on this network, and every device's games in ONE row (each tile names its
	// device). The selected tile drives the hero.
	import Icon from '#lib/Icon.svelte';
	import CouchTile from './CouchTile.svelte';
	import { t, i18n } from '#lib/i18n.svelte.js';
	import { ago, playTime } from '#lib/couchStore.svelte.js';
	import type { GamepadNav } from '#lib/gamepadNav.svelte.js';
	import type { CouchDevice, CouchGame } from './types';

	type Props = {
		nav: GamepadNav;
		recents: CouchGame[];
		/** Starred games ("Favorites" row; hidden when empty). */
		favs?: CouchGame[];
		/** Devices found on this network (LAN discovery). */
		network: CouchDevice[];
		/** Every device's stored games, one list (`allGames`). */
		games?: CouchGame[];
		onPlay: (g: CouchGame) => void;
		/** A game tile: open the game's page. */
		onOpen: (g: CouchGame) => void;
		onOpenDevice: (id: string, name: string) => void;
		onConnectNew: () => void;
		/** The picture the shell shows behind everything ('' = none). */
		onBackdrop: (img: string) => void;
	};
	let { nav, recents, favs = [], network, games = [], onPlay, onOpen, onOpenDevice, onConnectNew, onBackdrop }: Props =
		$props();
	const navItem = nav.item;

	// The hero follows the tile that holds the focus: a game (any row), a device of the
	// network row, or the "Connect" tile. Keys: 'r:' recents, 'f:' favorites, 'g:' games,
	// 'd:' devices, 'c' connect; '' = nothing picked yet (the first game, else the last played).
	let selKey = $state('');
	const selDev = $derived(selKey.startsWith('d:') ? network.find((d) => 'd:' + d.id === selKey) : undefined);
	const sel = $derived.by(() => {
		if (selKey === 'c' || selDev) return undefined;
		return (
			recents.find((r) => 'r:' + r.key === selKey) ??
			favs.find((f) => 'f:' + f.key === selKey) ??
			games.find((g) => 'g:' + g.key === selKey) ??
			games[0] ??
			recents[0]
		);
	});
	/** Which tile shows the ring: the picked one, or the default the hero shows. */
	const ringKey = $derived(selKey || (games[0] ? 'g:' + games[0].key : recents[0] ? 'r:' + recents[0].key : ''));
	const selPlayed = $derived(sel ? playTime(sel.playMs) : null);
	$effect(() => onBackdrop(selDev ? selDev.img : (sel?.img ?? '')));

	// A vertical mouse wheel scrolls a shelf sideways.
	function shelfWheel(e: WheelEvent) {
		const el = e.currentTarget as HTMLElement;
		if (Math.abs(e.deltaY) <= Math.abs(e.deltaX) || el.scrollWidth <= el.clientWidth) return;
		e.preventDefault();
		el.scrollLeft += e.deltaY;
	}
	const gamesSub = (d: CouchDevice) =>
		d.count == null ? t('couch.notLoaded') : t('couch.gamesCount', { n: d.count });
</script>

<div class="chome">
	<section class="hero">
		{#if selDev}
			<span class="eyebrow">
				<span class="dot on"></span>
				{t('couch.onNetwork')}
			</span>
			<h1>{selDev.name}</h1>
			<span class="meta">{gamesSub(selDev)}</span>
			<div class="actions">
				<button class="cbtn primary" use:navItem onclick={() => onOpenDevice(selDev.id, selDev.name)}>
					<Icon name="library" size={18} />{t('couch.deviceGames', { name: selDev.name })}
				</button>
			</div>
		{:else if selKey === 'c'}
			<span class="eyebrow">{t('couch.connectSub')}</span>
			<h1>{t('couch.connect')}</h1>
			<span class="meta">{t('couch.welcomeSub')}</span>
		{:else if sel}
			<span class="eyebrow">
				<span class="dot" class:on={sel.online}></span>
				{sel.deviceName}
			</span>
			<h1>{sel.title}</h1>
			<span class="meta">
				{#if sel.at}{t('couch.played', { when: ago(sel.at, i18n.lang) })}{/if}
				{#if selPlayed}
					· {selPlayed.h ? t('couch.hm', { h: selPlayed.h, m: selPlayed.m }) : t('couch.m', { m: selPlayed.m })}
				{/if}
			</span>
			<div class="actions">
				<button class="cbtn primary" data-navdefault={!games.length || undefined} use:navItem onclick={() => onPlay(sel)}>
					<Icon name="play" size={18} />{t('couch.play')}
				</button>
				<button class="cbtn" use:navItem onclick={() => onOpenDevice(sel.target, sel.deviceName)}>
					<Icon name="library" size={18} />{t('couch.deviceGames', { name: sel.deviceName })}
				</button>
			</div>
		{:else}
			<span class="eyebrow">{t('gaming.eyebrow')}</span>
			<h1>{t('couch.welcome')}</h1>
			<span class="meta">{t('couch.welcomeSub')}</span>
		{/if}
	</section>

	{#if recents.length}
		<section class="row">
			<h2>{t('couch.recentlyPlayed')}</h2>
			<div class="shelf" onwheel={shelfWheel}>
				{#each recents as r (r.key)}
					<CouchTile
						title={r.title}
						sub={r.deviceName}
						img={r.img}
						icon={r.gameId ? '' : 'monitor'}
						selected={ringKey === 'r:' + r.key}
						{navItem}
						onselect={() => (selKey = 'r:' + r.key)}
						onclick={() => onOpen(r)}
					/>
				{/each}
			</div>
		</section>
	{/if}

	{#if favs.length}
		<section class="row">
			<h2>{t('couch.favorites')}</h2>
			<div class="shelf" onwheel={shelfWheel}>
				{#each favs as f (f.key)}
					<CouchTile
						title={f.title}
						sub={f.deviceName}
						img={f.img}
						icon={f.gameId ? '' : 'monitor'}
						selected={ringKey === 'f:' + f.key}
						{navItem}
						onselect={() => (selKey = 'f:' + f.key)}
						onclick={() => onOpen(f)}
					/>
				{/each}
			</div>
		</section>
	{/if}

	<section class="row">
		<h2>{t('couch.onNetwork')}</h2>
		<div class="shelf" onwheel={shelfWheel}>
			{#each network as d (d.id)}
				<CouchTile
					title={d.name}
					sub={t('couch.online') + ' · ' + gamesSub(d)}
					img={d.img}
					icon={d.icon || 'monitor'}
					selected={ringKey === 'd:' + d.id}
					{navItem}
					onselect={() => (selKey = 'd:' + d.id)}
					onclick={() => onOpenDevice(d.id, d.name)}
				/>
			{/each}
			<CouchTile
				title={t('couch.connect')}
				sub={t('couch.connectSub')}
				icon="plus"
				selected={ringKey === 'c'}
				{navItem}
				onselect={() => (selKey = 'c')}
				onclick={onConnectNew}
			/>
		</div>
	</section>

	{#if games.length}
		<section class="row">
			<h2>{t('couch.games')}</h2>
			<div class="shelf" onwheel={shelfWheel}>
				{#each games as g, i (g.key)}
					<CouchTile
						navDefault={i === 0}
						title={g.title}
						sub={g.deviceName}
						img={g.img}
						badge={g.badge}
						selected={ringKey === 'g:' + g.key}
						{navItem}
						onselect={() => (selKey = 'g:' + g.key)}
						onclick={() => onOpen(g)}
					/>
				{/each}
			</div>
		</section>
	{/if}
</div>

<style>
	.chome {
		flex: 1;
		min-height: 0;
		overflow-x: hidden;
		overflow-y: auto;
		display: flex;
		flex-direction: column;
		gap: 22px;
		padding-bottom: 24px;
		scrollbar-width: none;
	}
	.chome::-webkit-scrollbar {
		display: none;
	}
	.hero {
		flex: none;
		min-height: max(240px, 44vh);
		display: flex;
		flex-direction: column;
		justify-content: flex-end;
		gap: 10px;
		padding: 0 var(--couch-pad);
		max-width: min(900px, 70vw);
	}
	.eyebrow {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		font-size: 13px;
		font-weight: 600;
		letter-spacing: 0.04em;
		color: rgb(255 255 255 / 0.78);
	}
	.dot {
		width: 8px;
		height: 8px;
		border-radius: 50%;
		background: rgb(255 255 255 / 0.35);
	}
	.dot.on {
		background: var(--ok);
	}
	h1 {
		margin: 0;
		font-family: var(--font-display);
		font-size: clamp(30px, 5vw, 60px);
		font-weight: 700;
		letter-spacing: -0.02em;
		line-height: 1.05;
		color: #fff;
		text-shadow: 0 2px 24px rgb(0 0 0 / 0.5);
		display: -webkit-box;
		-webkit-line-clamp: 2;
		line-clamp: 2;
		-webkit-box-orient: vertical;
		overflow: hidden;
	}
	.meta {
		font-size: 15px;
		color: rgb(255 255 255 / 0.75);
	}
	.actions {
		display: flex;
		gap: 12px;
		margin-top: 8px;
		flex-wrap: wrap;
	}
	.row h2 {
		margin: 0 0 2px;
		padding: 0 var(--couch-pad);
		font-size: 19px;
		font-weight: 600;
		color: #fff;
	}
	.shelf {
		display: flex;
		gap: 18px;
		overflow-x: auto;
		overflow-y: hidden;
		padding: 14px var(--couch-pad) 16px;
		scroll-padding-inline: var(--couch-pad);
		scrollbar-width: none;
	}
	.shelf::-webkit-scrollbar {
		display: none;
	}
</style>
