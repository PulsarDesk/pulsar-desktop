<script lang="ts">
	import type { Snippet } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import { t } from '#lib/i18n.svelte.js';
	import { gamingNav } from '#lib/gamepadNav.svelte.js';
	import { portal } from '#lib/portal.js';
	import { openModal, closeModal } from '#lib/overlayModals.svelte.js';
	import { closeOnEscape } from '#lib/escapeStack.js';

	let {
		title,
		onClose,
		children,
		/** Mark the dialog `[data-navmodal]` so the gaming-mode GamepadNav confines roving
		 * focus to it (controller-navigable popups). Off for normal remote-mode modals. */
		navModal = false,
		/** Large dialog (e.g. Settings shown over split mode). */
		wide = false
	}: { title: string; onClose: () => void; children: Snippet; navModal?: boolean; wide?: boolean } = $props();

	// While this modal is up, occlude every pane's native render (split-mode #8): on Linux the
	// native video composites OVER the webview, so without this a live pane would hide the modal.
	$effect(() => {
		openModal();
		return closeModal;
	});
	$effect(() => closeOnEscape(() => onClose()));

	// Register the close (×) button with the gaming nav when this is a controller-navigable
	// popup, so the pad can reach it (otherwise the × at the top was unreachable). No-op for
	// normal modals (the action just doesn't register the node).
	function closeNav(node: HTMLElement) {
		if (!navModal) return;
		return gamingNav.item(node);
	}
</script>

<div class="backdrop" use:portal onclick={onClose} role="presentation"></div>
<div class="modal" class:wide use:portal role="dialog" aria-modal="true" aria-label={title} data-navmodal={navModal ? '' : undefined}>
	<div class="mhead">
		<h3>{title}</h3>
		<button class="x" use:closeNav aria-label={t('modal.close')} onclick={onClose}><Icon name="x" size={16} /></button>
	</div>
	<div class="mbody">
		{@render children()}
	</div>
</div>

<style>
	.backdrop {
		position: fixed;
		inset: 0;
		background: oklch(0.2 0.02 268 / 0.45);
		z-index: 70;
	}
	.modal {
		position: fixed;
		z-index: 71;
		top: 50%;
		left: 50%;
		transform: translate(-50%, -50%);
		width: min(520px, 90%);
		max-height: 84%;
		overflow-x: hidden;
		overflow-y: auto;
		background: var(--surface);
		border: 1px solid var(--border);
		border-radius: var(--r-lg);
		box-shadow: var(--shadow-lg);
	}
	.modal.wide {
		width: min(1040px, 94%);
		max-height: 88%;
	}
	.mhead {
		display: flex;
		align-items: center;
		justify-content: space-between;
		padding: 18px 20px;
		border-bottom: 1px solid var(--border);
	}
	.mhead h3 {
		font-size: 18px;
	}
	.x {
		width: 30px;
		height: 30px;
		display: grid;
		place-items: center;
		border: 1px solid var(--border);
		background: var(--surface);
		border-radius: var(--r-sm);
		color: var(--text-muted);
		cursor: pointer;
	}
	.x:hover {
		color: var(--text);
		border-color: var(--border-strong);
	}
	.mbody {
		padding: 20px;
	}

	/* Couch interface (gaming mode's TV launcher): the same dialogs, in its dark console
	   style — deeper scrim, larger type, no card border. */
	:global(:root[data-couch]) .backdrop {
		background: oklch(0.08 0.01 260 / 0.66);
	}
	:global(:root[data-couch]) .modal {
		width: min(600px, 92%);
		background: oklch(0.17 0.018 260);
		border: 1px solid rgb(255 255 255 / 0.08);
		border-radius: 18px;
		box-shadow: 0 30px 80px -20px rgb(0 0 0 / 0.7);
		color: #fff;
	}
	:global(:root[data-couch]) .modal.wide {
		width: min(1040px, 94%);
	}
	:global(:root[data-couch]) .mhead {
		padding: 26px 28px 8px;
		border-bottom: none;
	}
	:global(:root[data-couch]) .mhead h3 {
		font-size: 24px;
		font-family: var(--font-display);
	}
	:global(:root[data-couch]) .x {
		width: 38px;
		height: 38px;
		border: none;
		border-radius: 19px;
		background: rgb(255 255 255 / 0.08);
		color: rgb(255 255 255 / 0.75);
	}
	:global(:root[data-couch]) .mbody {
		padding: 16px 28px 28px;
		font-size: 15px;
	}
</style>
