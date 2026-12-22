<script lang="ts">
	// "Copy hardware report" (Settings → General → Diagnostics). One click copies the text AND
	// shows it, so the user sees what they share before they open the GitHub form. The backend
	// (src-tauri/src/hw_report.rs) only reads results of earlier probes: opening this starts none.
	import Modal from '#lib/Modal.svelte';
	import { api, copyText } from '#lib/api.js';
	import { caps } from '#lib/caps.svelte.js';
	import { t } from '#lib/i18n.svelte.js';
	import { gamingNav, navContainer } from '#lib/gamepadNav.svelte.js';

	let { onClose, padNav = false }: { onClose: () => void; padNav?: boolean } = $props();

	let text = $state('');
	let note = $state<'' | 'copied' | 'copyFailed' | 'openFailed'>('');
	let failed = $state(false);
	let first = true;

	async function copy() {
		note = (await copyText(text)) ? 'copied' : 'copyFailed';
	}

	// Again when the startup probe brings its results (`caps`): the text then has more in it. Only
	// the first text is copied by itself; the clipboard is not overwritten behind the user's back.
	$effect(() => {
		void caps.v;
		let stale = false;
		api.hardwareReport()
			.then((r) => {
				if (stale || r === text) return;
				text = r;
				failed = false;
				note = '';
				if (first) {
					first = false;
					return copy();
				}
			})
			.catch(() => {
				if (!stale && !text) failed = true;
			});
		return () => {
			stale = true;
		};
	});

	$effect(() => {
		if (!padNav) return;
		const back = () => onClose(); // B closes the dialog, not Settings
		gamingNav.pushBack(back);
		return () => gamingNav.popBack(back);
	});

	function openForm() {
		api.openHardwareReportForm().catch(() => (note = 'openFailed'));
	}
</script>

<Modal title={t('settings.hwReport')} {onClose} navModal={padNav}>
	<div class="body" use:navContainer={padNav}>
		<p class="hint">{t('settings.hwReportNote')}</p>
		{#if failed}
			<p class="hint" role="alert">{t('settings.hwReportFailed')}</p>
		{:else if !text}
			<p class="hint" role="status">{t('settings.hwReportLoading')}</p>
		{:else}
			<!-- Focusable: a long report scrolls with the keyboard too. -->
			<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
			<pre class="mono selectable" tabindex="0" aria-label={t('settings.hwReport')}>{text}</pre>
		{/if}
		<div class="foot">
			<span class="note" class:bad={note === 'copyFailed' || note === 'openFailed'} role="status">
				{#if note === 'copied'}{t('settings.hwReportCopied')}{:else if note === 'copyFailed'}{t('settings.hwReportCopyFailed')}{:else if note === 'openFailed'}{t('settings.hwReportOpenFailed')}{/if}
			</span>
			<button class="act" disabled={!text} onclick={copy}>{t('settings.hwReportCopyAgain')}</button>
			<button class="act" onclick={openForm}>{t('settings.hwReportForm')}</button>
		</div>
	</div>
</Modal>

<style>
	.hint {
		margin: 0 0 12px;
		font-size: 12.5px;
		line-height: 1.45;
		color: var(--text-muted);
	}
	pre {
		margin: 0;
		padding: 12px;
		max-height: 46vh;
		overflow: auto;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
		font-size: 12px;
		line-height: 1.5;
		color: var(--text);
		background: var(--surface-2);
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
	}
	pre:focus-visible {
		outline: 2px solid var(--accent);
		outline-offset: 2px;
	}
	.foot {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 10px;
		margin-top: 14px;
	}
	.note {
		flex: 1;
		font-size: 12.5px;
		font-weight: 600;
		color: var(--accent-fg);
	}
	.note.bad {
		color: var(--text);
	}
	/* Same as GeneralTab's action buttons. */
	.act {
		flex-shrink: 0;
		padding: 8px 14px;
		border: 1px solid var(--border);
		border-radius: 10px;
		background: var(--surface, transparent);
		color: var(--text);
		font: inherit;
		font-weight: 600;
		cursor: pointer;
	}
	.act:hover {
		border-color: var(--accent);
		color: var(--accent-fg);
	}
	.act:disabled {
		opacity: 0.45;
		cursor: not-allowed;
	}
</style>
