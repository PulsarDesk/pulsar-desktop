<script lang="ts">
	// A driver a Windows host needs for its virtual controllers. The row appears only when that
	// driver does not work, with a button that repairs it (and says how the repair ended).
	import { onMount } from 'svelte';
	import type { Action } from 'svelte/action';
	import { api } from '#lib/api.js';
	import { t } from '#lib/i18n.svelte.js';

	const noopAction: Action<HTMLElement> = () => {};
	let { driver, navItem = noopAction }: { driver: 'usbip' | 'vigem'; navItem?: Action<HTMLElement> } =
		$props();

	let status = $state<Awaited<ReturnType<typeof api.driverStatus>> | null>(null);
	let outcome = $state<string | null>(null);
	let repairing = $state(false);

	async function check() {
		status = await api.driverStatus(driver).catch(() => null);
	}
	onMount(check);

	async function repair() {
		if (repairing) return;
		repairing = true;
		outcome = null;
		outcome = await api.driverRepair(driver).catch(() => 'driver.out.failed');
		await check();
		repairing = false;
	}
</script>

{#if (status && status.state !== 'ok') || outcome}
	<div class="row">
		<div class="txt">
			<b>{t(`${driver}.title`)}</b>
			<span role="status"
				>{t(repairing ? `${driver}.busy` : (outcome ?? status?.reason ?? `${driver}.missing`))}</span
			>
		</div>
		{#if status?.state === 'repair'}
			<button class="btn btn-ghost" use:navItem disabled={repairing} onclick={repair}
				>{t('driver.repair')}</button
			>
		{/if}
	</div>
{/if}

<style>
	.row {
		display: flex;
		align-items: center;
		gap: 12px;
	}
	.txt {
		display: flex;
		flex-direction: column;
		gap: 2px;
		flex: 1;
		min-width: 0;
	}
	.txt b {
		font-size: 13px;
		font-weight: 600;
	}
	.txt span {
		font-size: 11.5px;
		color: var(--text-faint);
	}
</style>
