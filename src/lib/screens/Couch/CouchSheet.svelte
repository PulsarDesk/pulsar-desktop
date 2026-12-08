<script lang="ts">
	// Couch mode's own popup: a full-height panel that slides in from the right over a dark
	// scrim (the TV-launcher look), instead of the app's centred card modal. Pad-navigable
	// (`data-navmodal` confines the roving focus to it); B / Escape / a click on the scrim close
	// it. No × button: the hint footer says which button goes back.
	import type { Snippet } from 'svelte';
	import { portal } from '#lib/portal.js';
	import { openModal, closeModal } from '#lib/overlayModals.svelte.js';
	import { closeOnEscape } from '#lib/escapeStack.js';
	import { couchCue } from './feedback.js';
	import { t } from '#lib/i18n.svelte.js';

	type Props = {
		title: string;
		/** Small line under the title. */
		sub?: string;
		/** Button glyph for "back" in the footer hint (✕/○ vs A/B is the caller's choice). */
		backGlyph?: string;
		selectGlyph?: string;
		ps?: boolean;
		/** Keyboard keys (Enter / Esc) instead of a pad's buttons: key-cap shaped. */
		kbd?: boolean;
		/** Wider panel (controller list, settings). */
		wide?: boolean;
		onClose: () => void;
		children: Snippet;
	};
	let {
		title,
		sub = '',
		backGlyph = 'B',
		selectGlyph = 'A',
		ps = false,
		kbd = false,
		wide = false,
		onClose,
		children
	}: Props = $props();

	// Occlude native video panes while up (split mode on Linux composites them over the webview).
	$effect(() => {
		openModal();
		return closeModal;
	});
	$effect(() => closeOnEscape(() => onClose()));
</script>

<div class="scrim" use:portal onclick={() => { couchCue('back', false); onClose(); }} role="presentation"></div>
<div class="sheet" class:wide data-couchui use:portal role="dialog" aria-modal="true" aria-label={title} data-navmodal="">
	<header>
		<h2>{title}</h2>
		{#if sub}<p>{sub}</p>{/if}
	</header>
	<div class="body">
		{@render children()}
	</div>
	<footer aria-hidden="true">
		<span class="hint"><span class="g" class:ps class:kbd>{selectGlyph}</span>{t('couch.hintSelect')}</span>
		<span class="hint"><span class="g" class:ps class:kbd>{backGlyph}</span>{t('couch.hintBack')}</span>
	</footer>
</div>

<style>
	.scrim {
		position: fixed;
		inset: 0;
		z-index: 70;
		background: oklch(0.08 0.01 260 / 0.62);
		animation: fade 160ms ease-out 1;
	}
	.sheet {
		position: fixed;
		z-index: 71;
		top: 0;
		right: 0;
		bottom: 0;
		width: min(460px, 92vw);
		display: flex;
		flex-direction: column;
		background: oklch(0.17 0.018 260);
		border-left: 1px solid rgb(255 255 255 / 0.08);
		box-shadow: -30px 0 60px -20px rgb(0 0 0 / 0.6);
		color: #fff;
		animation: slide 200ms cubic-bezier(0.2, 0.8, 0.2, 1) 1;
	}
	.sheet.wide {
		width: min(720px, 94vw);
	}
	header {
		flex: none;
		padding: 34px 32px 14px;
	}
	h2 {
		margin: 0;
		font-size: 26px;
		font-weight: 700;
		font-family: var(--font-display);
	}
	header p {
		margin: 6px 0 0;
		font-size: 14px;
		color: rgb(255 255 255 / 0.6);
	}
	.body {
		flex: 1;
		min-height: 0;
		overflow: auto;
		padding: 8px 20px 20px;
	}
	footer {
		flex: none;
		display: flex;
		justify-content: flex-end;
		gap: 22px;
		margin: 0 32px;
		padding: 14px 0 22px;
		border-top: 1px solid rgb(255 255 255 / 0.08);
		font-size: 14px;
		color: rgb(255 255 255 / 0.8);
	}
	.hint {
		display: inline-flex;
		align-items: center;
		gap: 8px;
	}
	.g {
		min-width: 24px;
		height: 24px;
		padding: 0 6px;
		display: inline-grid;
		place-items: center;
		border-radius: 12px;
		background: rgb(255 255 255 / 0.92);
		color: #111;
		font-size: 12px;
		font-weight: 800;
	}
	.g.kbd {
		border-radius: 6px;
		font-size: 11px;
	}
	.g.ps {
		font-size: 14px;
	}

	/* Big rows for the pad: shared by every sheet's content (`.srow`). */
	.sheet :global(.srow) {
		width: 100%;
		min-height: 58px;
		display: flex;
		align-items: center;
		gap: 16px;
		padding: 0 18px;
		border: none;
		border-radius: 12px;
		background: transparent;
		color: rgb(255 255 255 / 0.9);
		font: inherit;
		font-size: 17px;
		font-weight: 600;
		text-align: left;
		cursor: pointer;
	}
	.sheet :global(.srow:hover),
	.sheet :global(.srow[data-navfocus]) {
		background: rgb(255 255 255 / 0.1);
		color: #fff;
	}
	.sheet :global(.srow:disabled) {
		opacity: 0.4;
		cursor: default;
	}
	.sheet :global(.srow .ssub) {
		margin-left: auto;
		font-size: 13px;
		font-weight: 500;
		color: rgb(255 255 255 / 0.55);
	}
	.sheet :global(.ssep) {
		height: 1px;
		margin: 10px 18px;
		background: rgb(255 255 255 / 0.08);
	}
	.sheet :global(.slabel) {
		margin: 14px 18px 6px;
		font-size: 12px;
		font-weight: 700;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: rgb(255 255 255 / 0.5);
	}

	@keyframes slide {
		from {
			transform: translateX(40px);
			opacity: 0;
		}
	}
	@keyframes fade {
		from {
			opacity: 0;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.scrim,
		.sheet {
			animation: none;
		}
	}
</style>
