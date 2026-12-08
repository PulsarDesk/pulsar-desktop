<script lang="ts">
	// Couch's controller panel: just the pads that are connected, one card each (player
	// number, model, battery, its own settings, turn off). The general controller settings
	// (player order, DualSense) are one button away below.
	import Icon from '#lib/Icon.svelte';
	import type { Action } from 'svelte/action';
	import type { ControllerInfo } from '#lib/types.js';
	import { t } from '#lib/i18n.svelte.js';
	import { api, isTauri } from '#lib/api.js';

	type Props = {
		pads: ControllerInfo[];
		navItem: Action<HTMLElement>;
		/** The general controller settings (player order, DualSense). */
		onSettings: () => void;
		/** One pad's own settings. */
		onPadSettings: (uuid: string) => void;
	};
	let { pads, navItem, onSettings, onPadSettings }: Props = $props();
	const on = $derived(pads.filter((p) => p.connected));
	// Turned off this panel: hidden until the next list no longer has them (≤ 2.5 s).
	let off = $state<Record<string, boolean>>({});
	let err = $state('');
	function powerOff(uuid: string) {
		err = '';
		if (!isTauri) return;
		api.controllerPowerOff(uuid).then(
			() => (off[uuid] = true),
			(e) => (err = e instanceof Error ? e.message : String(e))
		);
	}
</script>

<div class="pads">
	{#each on as p, i (p.uuid)}
		<div class="pad" class:gone={off[p.uuid]}>
			<span class="num">{i + 1}</span>
			<span class="ico"><Icon name="gaming" size={26} /></span>
			<span class="name">{p.label || p.name}</span>
			{#if p.battery != null}
				<span class="batt" class:low={p.battery <= 20}>
					<span class="bar"><span style:width="{p.battery}%"></span></span>
					{p.battery}%
				</span>
			{:else}
				<span class="wired"><Icon name="plug" size={16} /></span>
			{/if}
			<button
				class="poff"
				use:navItem
				title={t('couch.padOwnSettings', { name: p.label || p.name })}
				aria-label={t('couch.padOwnSettings', { name: p.label || p.name })}
				onclick={() => onPadSettings(p.uuid)}><Icon name="settings" size={18} /></button
			>
			{#if p.can_power_off}
				<button
					class="poff"
					use:navItem
					title={t('couch.padOff')}
					aria-label={t('couch.padOff')}
					onclick={() => powerOff(p.uuid)}><Icon name="power" size={18} /></button
				>
			{/if}
		</div>
	{:else}
		<div class="empty">
			<Icon name="gaming" size={40} />
			<span>{t('couch.noPads')}</span>
		</div>
	{/each}
</div>

{#if err}<p class="perr selectable">{err}</p>{/if}

<button class="srow more" use:navItem data-navdefault="" onclick={onSettings}>
	<Icon name="settings" size={20} />{t('couch.padSettings')}
</button>

<style>
	.pads {
		display: flex;
		flex-direction: column;
		gap: 10px;
		margin-bottom: 18px;
	}
	.pad {
		display: flex;
		align-items: center;
		gap: 16px;
		height: 76px;
		padding: 0 20px;
		border-radius: 14px;
		background: rgb(255 255 255 / 0.06);
	}
	.num {
		width: 30px;
		height: 30px;
		flex: none;
		display: grid;
		place-items: center;
		border-radius: 50%;
		background: #fff;
		color: #111;
		font-size: 15px;
		font-weight: 800;
	}
	.ico {
		display: grid;
		color: rgb(255 255 255 / 0.85);
	}
	.name {
		flex: 1;
		min-width: 0;
		font-size: 18px;
		font-weight: 600;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.batt {
		display: inline-flex;
		align-items: center;
		gap: 10px;
		font-size: 15px;
		font-weight: 600;
		font-variant-numeric: tabular-nums;
		color: rgb(255 255 255 / 0.85);
	}
	.bar {
		width: 54px;
		height: 8px;
		border-radius: 4px;
		background: rgb(255 255 255 / 0.15);
		overflow: hidden;
	}
	.bar span {
		display: block;
		height: 100%;
		border-radius: 4px;
		background: var(--ok, #3ddc84);
	}
	.batt.low {
		color: var(--danger-text);
	}
	.batt.low .bar span {
		background: var(--danger-text);
	}
	.pad.gone {
		opacity: 0.35;
	}
	.poff {
		flex: none;
		width: 40px;
		height: 40px;
		display: grid;
		place-items: center;
		border: 1px solid rgb(255 255 255 / 0.16);
		border-radius: 20px;
		background: rgb(255 255 255 / 0.08);
		color: #fff;
		cursor: pointer;
	}
	.perr {
		margin: -8px 4px 14px;
		font-size: 13px;
		color: var(--danger-text);
	}
	.wired {
		display: grid;
		color: rgb(255 255 255 / 0.55);
	}
	.empty {
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 14px;
		padding: 40px 0 30px;
		color: rgb(255 255 255 / 0.5);
		font-size: 16px;
	}
</style>
