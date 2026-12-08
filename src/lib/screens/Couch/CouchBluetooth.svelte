<script lang="ts">
	// Couch Bluetooth (inside a CouchSheet, from the couch menu): pair a new controller or
	// headset with the pad alone. Opens with a scan; paired devices first (Forget), then the
	// ones found nearby (Pair). Where this OS can't pair from the app (macOS without
	// `blueutil`), it says so and offers the system Bluetooth settings.
	import { onMount } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import { t } from '#lib/i18n.svelte.js';
	import { api, type BtDevice, type BtStatus } from '#lib/api.js';
	import type { Action } from 'svelte/action';

	type Props = { navItem: Action<HTMLElement> };
	let { navItem }: Props = $props();

	let status = $state<BtStatus | null>(null);
	let devices = $state<BtDevice[]>([]);
	let scanning = $state(false);
	let busy = $state('');
	let err = $state('');
	/** A device being forgotten asks once more ("Press again"). */
	let armed = $state('');

	async function scan() {
		if (scanning) return;
		scanning = true;
		err = '';
		try {
			devices = await api.btScan(8);
		} catch (e) {
			err = String(e);
		} finally {
			scanning = false;
		}
	}
	onMount(async () => {
		status = await api.btStatus().catch(() => ({ available: false, powered: false, supported: false }));
		if (status.supported && status.available && status.powered) scan();
	});

	async function powerOn() {
		busy = 'power';
		try {
			await api.btPower(true);
			status = await api.btStatus();
			if (status.powered) scan();
		} catch (e) {
			err = String(e);
		} finally {
			busy = '';
		}
	}
	async function pair(d: BtDevice) {
		if (busy) return;
		busy = d.id;
		err = '';
		try {
			await api.btPair(d.id);
			devices = devices.map((x) => (x.id === d.id ? { ...x, paired: true, connected: true } : x));
		} catch (e) {
			err = t('couch.btPairFailed', { name: d.name }) + ' — ' + String(e);
		} finally {
			busy = '';
		}
	}
	async function forget(d: BtDevice) {
		if (armed !== d.id) {
			armed = d.id;
			setTimeout(() => armed === d.id && (armed = ''), 4000);
			return;
		}
		armed = '';
		busy = d.id;
		try {
			await api.btForget(d.id);
			devices = devices.map((x) => (x.id === d.id ? { ...x, paired: false, connected: false } : x));
		} catch (e) {
			err = String(e);
		} finally {
			busy = '';
		}
	}
	const paired = $derived(devices.filter((d) => d.paired));
	const found = $derived(devices.filter((d) => !d.paired).sort((a, b) => (b.rssi ?? -127) - (a.rssi ?? -127)));
	const icon = (k: string) => (k === 'pad' ? 'gaming' : k === 'audio' ? 'headphones' : k === 'input' ? 'keyboard' : 'link');
</script>

<div class="bt">
	{#if err}<p class="err selectable">{err}</p>{/if}

	{#if status && !status.supported}
		<p class="lead">{t('couch.btUnsupported')}</p>
		<button class="opt" use:navItem onclick={() => api.btOpenSettings().catch(() => {})}>
			<Icon name="settings" size={16} />{t('couch.btOpenSettings')}
		</button>
	{:else if status && !status.available}
		<p class="lead">{t('couch.btNoAdapter')}</p>
	{:else if status && !status.powered}
		<p class="lead">{t('couch.btOff')}</p>
		<button class="opt on" use:navItem disabled={busy === 'power'} onclick={powerOn}>{t('couch.btTurnOn')}</button>
	{:else if status}
		<p class="lead">{t('couch.btLead')}</p>
		<button class="opt" use:navItem disabled={scanning} onclick={scan}>
			<Icon name="refresh" size={16} />{scanning ? t('couch.btScanning') : t('couch.btScan')}
		</button>

		{#if paired.length}
			<h3>{t('couch.btPaired')}</h3>
			{#each paired as d (d.id)}
				<button class="dev" class:armed={armed === d.id} use:navItem onclick={() => forget(d)}>
					<Icon name={icon(d.kind)} size={20} />
					<span class="nm">{d.name}</span>
					<span class="st" class:ok={d.connected}>
						{armed === d.id ? t('couch.btForgetAgain') : d.connected ? t('couch.qsConnected') : t('couch.btForget')}
					</span>
				</button>
			{/each}
		{/if}

		<h3>{t('couch.btNearby')}</h3>
		{#each found as d (d.id)}
			<button class="dev" use:navItem disabled={!!busy} onclick={() => pair(d)}>
				<Icon name={icon(d.kind)} size={20} />
				<span class="nm">{d.name}</span>
				<span class="st">{busy === d.id ? t('couch.btPairing') : t('couch.btPair')}</span>
			</button>
		{:else}
			<p class="none">{scanning ? t('couch.btScanning') : t('couch.btNone')}</p>
		{/each}
		<p class="hint">{t('couch.btHint')}</p>
	{/if}
</div>

<style>
	.bt {
		display: flex;
		flex-direction: column;
		gap: 10px;
	}
	.lead,
	.hint,
	.none {
		margin: 0;
		font-size: 14px;
		color: rgb(255 255 255 / 0.6);
	}
	.hint {
		margin-top: 10px;
		font-size: 13px;
		color: rgb(255 255 255 / 0.45);
	}
	h3 {
		margin: 14px 0 2px;
		font-size: 12px;
		font-weight: 700;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: rgb(255 255 255 / 0.5);
	}
	.opt {
		align-self: flex-start;
		height: 42px;
		padding: 0 16px;
		display: inline-flex;
		align-items: center;
		gap: 8px;
		border: 1px solid rgb(255 255 255 / 0.12);
		border-radius: 21px;
		background: rgb(255 255 255 / 0.06);
		color: rgb(255 255 255 / 0.88);
		font: inherit;
		font-size: 14.5px;
		font-weight: 600;
		cursor: pointer;
	}
	.opt.on {
		background: #fff;
		color: #111;
	}
	.dev {
		display: flex;
		align-items: center;
		gap: 12px;
		min-height: 52px;
		padding: 0 14px;
		border: none;
		border-radius: 12px;
		background: rgb(255 255 255 / 0.05);
		color: rgb(255 255 255 / 0.9);
		font: inherit;
		font-size: 15px;
		text-align: left;
		cursor: pointer;
	}
	.dev:disabled {
		opacity: 0.6;
	}
	.dev.armed {
		background: oklch(0.65 0.21 25 / 0.2);
	}
	.nm {
		flex: 1;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		font-weight: 600;
	}
	.st {
		font-size: 13px;
		color: rgb(255 255 255 / 0.55);
	}
	.st.ok {
		color: var(--ok, #3fb950);
	}
	.err {
		margin: 0;
		padding: 10px 14px;
		border-radius: 10px;
		background: oklch(0.65 0.21 25 / 0.18);
		color: oklch(0.85 0.1 25);
		font-size: 14px;
	}
</style>
