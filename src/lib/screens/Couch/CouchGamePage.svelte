<script lang="ts">
	// One game's page (A on a game tile): its art behind (the shell's backdrop), the title big,
	// where it is and how much it was played, and what can be done with it: play, star, see
	// the device's other games, drop it from "Continue playing". B returns.
	import Icon from '#lib/Icon.svelte';
	import { t, i18n } from '#lib/i18n.svelte.js';
	import { ago, playTime } from '#lib/couchStore.svelte.js';
	import type { GamepadNav } from '#lib/gamepadNav.svelte.js';
	import type { CouchGame } from './types';

	type Props = {
		nav: GamepadNav;
		game: CouchGame;
		fav: boolean;
		/** It is in "Continue playing" (offers to remove it there). */
		recent: boolean;
		onPlay: () => void;
		onFav: () => void;
		onOpenDevice: () => void;
		onForget: () => void;
		/** Open this game's own stream picks. */
		onStream: () => void;
		/** This game has its own stream picks (the button says so). */
		ownStream: boolean;
		/** Offline but it can be woken (it sent its wake details before). */
		canWake?: boolean;
		onWake?: () => void;
	};
	let { nav, game, fav, recent, onPlay, onFav, onOpenDevice, onForget, onStream, ownStream, canWake = false, onWake }: Props = $props();
	let waking = $state(false);
	function wake() {
		waking = true;
		onWake?.();
		setTimeout(() => (waking = false), 20000);
	}
	const navItem = nav.item;
	const played = $derived(playTime(game.playMs));
</script>

<div class="cgame">
	<div class="body">
		<span class="eyebrow">
			<span class="dot" class:on={game.online}></span>
			{game.deviceName} · {game.online ? t('couch.online') : t('couch.offline')}
		</span>
		<h1>{game.title}</h1>
		<div class="facts">
			{#if game.at}
				<span><b>{t('couch.lastPlayed')}</b>{ago(game.at, i18n.lang)}</span>
			{/if}
			{#if played}
				<span>
					<b>{t('couch.playTime')}</b>
					{played.h ? t('couch.hm', { h: played.h, m: played.m }) : t('couch.m', { m: played.m })}
				</span>
			{/if}
		</div>
		<div class="actions">
			<button class="cbtn primary" data-navdefault use:navItem onclick={onPlay}>
				<Icon name="play" size={18} />{t('couch.play')}
			</button>
			<button
				class="cbtn icon"
				class:on={fav}
				use:navItem
				aria-pressed={fav}
				title={fav ? t('couch.unfav') : t('couch.fav')}
				aria-label={fav ? t('couch.unfav') : t('couch.fav')}
				onclick={onFav}><Icon name="star" size={20} /></button
			>
			{#if canWake && !game.online}
				<button class="cbtn" use:navItem disabled={waking} onclick={wake}>
					<Icon name="power" size={18} />{waking ? t('couch.waking') : t('couch.wake')}
				</button>
			{/if}
			<button class="cbtn" class:on={ownStream} use:navItem onclick={onStream}>
				<Icon name="settings" size={18} />{t('couch.gsButton')}
			</button>
			<button class="cbtn" use:navItem onclick={onOpenDevice}>
				<Icon name="library" size={18} />{t('couch.deviceGames', { name: game.deviceName })}
			</button>
			{#if recent}
				<button
					class="cbtn icon"
					use:navItem
					title={t('couch.forget')}
					aria-label={t('couch.forget')}
					onclick={onForget}><Icon name="x" size={20} /></button
				>
			{/if}
		</div>
	</div>
</div>

<style>
	.cgame {
		flex: 1;
		min-height: 0;
		display: flex;
		flex-direction: column;
		justify-content: flex-end;
		padding: 0 var(--couch-pad) clamp(28px, 7vh, 80px);
	}
	.body {
		display: flex;
		flex-direction: column;
		gap: 12px;
		max-width: min(1000px, 80vw);
	}
	.eyebrow {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		font-size: 14px;
		font-weight: 600;
		color: rgb(255 255 255 / 0.8);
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
		font-size: clamp(36px, 6.5vw, 84px);
		font-weight: 700;
		letter-spacing: -0.02em;
		line-height: 1.02;
		color: #fff;
		text-shadow: 0 2px 24px rgb(0 0 0 / 0.5);
		display: -webkit-box;
		-webkit-line-clamp: 2;
		line-clamp: 2;
		-webkit-box-orient: vertical;
		overflow: hidden;
	}
	.facts {
		display: flex;
		gap: 28px;
		font-size: 16px;
		color: rgb(255 255 255 / 0.85);
	}
	.facts span {
		display: flex;
		flex-direction: column;
		gap: 2px;
	}
	.facts b {
		font-size: 12px;
		font-weight: 700;
		letter-spacing: 0.06em;
		text-transform: uppercase;
		color: rgb(255 255 255 / 0.5);
	}
	.actions {
		display: flex;
		flex-wrap: wrap;
		gap: 12px;
		margin-top: 10px;
	}
	.actions :global(.cbtn.icon) {
		width: 52px;
		padding: 0;
		justify-content: center;
	}
	.actions :global(.cbtn.on) {
		color: #ffd257;
	}
	.actions :global(.cbtn.on svg) {
		fill: currentColor;
	}
</style>
