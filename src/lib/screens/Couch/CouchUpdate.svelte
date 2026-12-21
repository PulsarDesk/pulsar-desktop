<script lang="ts">
	// The update, couch style (inside a CouchSheet, from the top bar's Update pill or the
	// menu): versions, what's new, what installing ends, progress — all with the pad. The
	// desktop's update window (UpdateModal) stays off while the couch is on screen.
	import Icon from '#lib/Icon.svelte';
	import { t } from '#lib/i18n.svelte.js';
	import { update } from '#lib/update.svelte.js';
	import { installUpdate } from '#lib/updater.js';
	import type { GamepadNav } from '#lib/gamepadNav.svelte.js';

	type Props = {
		nav: GamepadNav;
		/** Sessions installing would end (this device's and the ones it hosts). */
		openSessions?: number;
		onClose: () => void;
	};
	let { nav, openSessions = 0, onClose }: Props = $props();
	const navItem = nav.item;

	const busy = $derived(update.phase === 'downloading' || update.phase === 'installing');
	const mb = (b: number) => (b / (1024 * 1024)).toFixed(1);
</script>

<div class="cu">
	<div class="ver">
		<span>v{update.from}</span>
		<Icon name="arrowRight" size={18} />
		<strong>v{update.to}</strong>
	</div>

	{#if update.notes}
		<section>
			<h3>{t('update.notes')}</h3>
			<div class="notes">{update.notes}</div>
		</section>
	{/if}

	{#if openSessions > 0 && update.phase !== 'restarting'}
		<p class="warn"><Icon name="power" size={16} />{t('update.sessionsClose', { n: openSessions })}</p>
	{/if}

	{#if update.phase === 'error'}
		<p class="err">{t('update.error')}: {update.error}</p>
	{/if}

	{#if busy || update.phase === 'restarting'}
		<div class="prog">
			<div class="plabel">
				<span>
					{update.phase === 'downloading'
						? t('update.downloading')
						: update.phase === 'installing'
							? t('update.installing')
							: t('update.restarting')}
				</span>
				{#if update.phase === 'downloading' && update.total > 0}
					<span class="mono">{mb(update.received)} / {mb(update.total)} MB · {update.progressPct}%</span>
				{/if}
			</div>
			<div class="bar" class:indet={update.phase !== 'downloading' || update.total === 0}>
				<i style:width={update.phase === 'downloading' && update.total > 0 ? `${update.progressPct}%` : '100%'}></i>
			</div>
		</div>
	{:else}
		<div class="acts">
			<button class="opt primary" data-navdefault="" use:navItem onclick={() => void installUpdate()}>
				<Icon name="download" size={18} />{update.phase === 'error' ? t('update.retry') : t('update.install')}
			</button>
			<button class="opt" data-cue="back" use:navItem onclick={onClose}>{t('update.close')}</button>
		</div>
	{/if}
</div>

<style>
	.cu {
		display: flex;
		flex-direction: column;
		gap: 22px;
	}
	.ver {
		display: flex;
		align-items: center;
		gap: 12px;
		font-size: 22px;
		font-variant-numeric: tabular-nums;
		color: rgb(255 255 255 / 0.6);
	}
	.ver strong {
		color: #fff;
		font-weight: 700;
	}
	section {
		display: flex;
		flex-direction: column;
		gap: 10px;
	}
	h3 {
		margin: 0;
		font-size: 12px;
		font-weight: 700;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: rgb(255 255 255 / 0.5);
	}
	.notes {
		max-height: 34vh;
		overflow: auto;
		white-space: pre-wrap;
		font-size: 15px;
		line-height: 1.5;
		color: rgb(255 255 255 / 0.82);
	}
	.warn,
	.err {
		display: flex;
		align-items: center;
		gap: 10px;
		margin: 0;
		padding: 12px 14px;
		border-radius: 12px;
		font-size: 14.5px;
	}
	.warn {
		background: oklch(0.82 0.16 85 / 0.12);
		color: oklch(0.86 0.14 85);
	}
	.err {
		background: oklch(0.65 0.2 25 / 0.15);
		color: oklch(0.8 0.14 25);
	}
	.prog {
		display: flex;
		flex-direction: column;
		gap: 10px;
	}
	.plabel {
		display: flex;
		justify-content: space-between;
		font-size: 15px;
		font-weight: 600;
		color: rgb(255 255 255 / 0.85);
	}
	.mono {
		font-variant-numeric: tabular-nums;
		color: rgb(255 255 255 / 0.6);
	}
	.bar {
		height: 8px;
		border-radius: 4px;
		background: rgb(255 255 255 / 0.12);
		overflow: hidden;
	}
	.bar i {
		display: block;
		height: 100%;
		background: #fff;
		transition: width 0.2s;
	}
	.bar.indet i {
		width: 30% !important;
		animation: slide 1.2s ease-in-out infinite;
	}
	@keyframes slide {
		from {
			transform: translateX(-100%);
		}
		to {
			transform: translateX(340%);
		}
	}
	.acts {
		display: flex;
		gap: 10px;
	}
	.opt {
		height: 46px;
		padding: 0 20px;
		display: inline-flex;
		align-items: center;
		gap: 8px;
		border: 1px solid rgb(255 255 255 / 0.12);
		border-radius: 23px;
		background: rgb(255 255 255 / 0.06);
		color: rgb(255 255 255 / 0.88);
		font: inherit;
		font-size: 15px;
		font-weight: 600;
		cursor: pointer;
	}
	.opt.primary {
		background: #fff;
		color: #111;
		border-color: #fff;
	}
</style>
