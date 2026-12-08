<script lang="ts">
	// Couch Devices: the SAVED devices only (the network's devices are on Home), as a grid;
	// A opens one's games. Last, "Connect to a device" (by ID or IP).
	import CouchTile from './CouchTile.svelte';
	import { t } from '#lib/i18n.svelte.js';
	import type { GamepadNav } from '#lib/gamepadNav.svelte.js';
	import type { CouchDevice } from './types';

	type Props = {
		nav: GamepadNav;
		devices: CouchDevice[];
		onOpenDevice: (id: string, name: string) => void;
		onConnectNew: () => void;
		onBackdrop: (img: string) => void;
	};
	let { nav, devices, onOpenDevice, onConnectNew, onBackdrop }: Props = $props();
	const navItem = nav.item;
	$effect(() => onBackdrop(''));
	const gamesSub = (d: CouchDevice) =>
		(d.online ? t('couch.online') : t('couch.offline')) +
		' · ' +
		(d.count == null ? t('couch.notLoaded') : t('couch.gamesCount', { n: d.count }));
</script>

<div class="cdev">
	<header>
		<h1>{t('couch.savedDevices')}</h1>
		{#if !devices.length}<p>{t('couch.noSaved')}</p>{/if}
	</header>
	<div class="grid">
		{#each devices as d (d.id)}
			<CouchTile title={d.name} sub={gamesSub(d)} img={d.img} icon={d.icon || 'monitor'} {navItem} onclick={() => onOpenDevice(d.id, d.name)} />
		{/each}
		<CouchTile title={t('couch.connect')} sub={t('couch.connectSub')} icon="plus" {navItem} onclick={onConnectNew} />
	</div>
</div>

<style>
	.cdev {
		flex: 1;
		min-height: 0;
		overflow-x: hidden;
		overflow-y: auto;
		display: flex;
		flex-direction: column;
		gap: 10px;
		padding-bottom: 24px;
		scrollbar-width: none;
	}
	.cdev::-webkit-scrollbar {
		display: none;
	}
	header {
		flex: none;
		min-height: max(130px, 20vh);
		display: flex;
		flex-direction: column;
		justify-content: flex-end;
		gap: 8px;
		padding: 0 var(--couch-pad);
	}
	h1 {
		margin: 0;
		font-family: var(--font-display);
		font-size: clamp(26px, 4vw, 48px);
		font-weight: 700;
		letter-spacing: -0.02em;
		color: #fff;
	}
	p {
		margin: 0;
		font-size: 15px;
		color: rgb(255 255 255 / 0.65);
	}
	.grid {
		display: flex;
		flex-wrap: wrap;
		gap: 18px;
		padding: 12px var(--couch-pad) 14px;
	}
</style>
