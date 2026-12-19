<script lang="ts">
	// Bottom navigation dock for gaming mode — replaces the left sidebar. The gaming
	// personality is a pure client (no host), so the dock carries only Connect + Settings
	// (no Devices / Connections), an identity+status chip, and a live controller count.
	import { onMount, onDestroy, tick } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import Modal from '#lib/Modal.svelte';
	import Controllers from '#lib/Controllers.svelte';
	import { api } from '#lib/api.js';
	import { t } from '#lib/i18n.svelte.js';
	import type { Action } from 'svelte/action';
	import type { GamepadNav } from '#lib/gamepadNav.svelte.js';

	type GView = 'home' | 'settings' | 'games';
	type Props = {
		gview: GView;
		onView: (v: GView) => void;
		/** GamepadNav.item — dock buttons are controller/keyboard focusable. */
		navItem: Action<HTMLElement>;
		/** The shell's GamepadNav — drives the controllers popup's pad focus + B-to-close. */
		nav: GamepadNav;
		online: boolean;
		connecting: boolean;
		connError: string;
		fullscreen: boolean;
		onToggleFullscreen: () => void;
		onGoOnline: () => void;
		/** Current split layout ('off' = single-session) — lights up the split button. */
		splitMode?: 'off' | 'h2' | 'v2' | 'grid4';
		/** Open the split-layout chooser (SplitPicker). */
		onSplit?: () => void;
	};
	let {
		gview,
		onView,
		navItem,
		nav,
		online,
		connecting,
		connError,
		fullscreen,
		onToggleFullscreen,
		onGoOnline,
		splitMode = 'off',
		onSplit
	}: Props = $props();

	// Controllers detail popup: clicking the controller-count chip opens a modal listing
	// every connected pad + its settings (slot order, emulation, vibration). Pad-navigable
	// (the modal is [data-navmodal] so GamepadNav confines focus to it) and B/Esc closes.
	let showCtrls = $state(false);
	function openCtrls() {
		showCtrls = true;
		nav.pushBack(closeCtrls); // B / Escape closes the popup instead of leaving the view
		tick().then(() => nav.focusFirst()); // land focus inside the modal
	}
	function closeCtrls() {
		showCtrls = false;
		nav.popBack(closeCtrls);
		tick().then(() => nav.focusFirst()); // return focus to the dock
	}

	const NAV: { id: GView; icon: string }[] = [
		{ id: 'home', icon: 'gaming' },
		{ id: 'settings', icon: 'settings' }
	];

	let avatarUrl = $state('');
	let userName = $state('');
	let pads = $state(0);
	let timer: ReturnType<typeof setInterval> | undefined;

	onMount(() => {
		api.selfAvatar().then((u) => (avatarUrl = u ?? '')).catch(() => {});
		api.deviceUserName().then((n) => (userName = n ?? '')).catch(() => {});
		const refresh = () =>
			api.controllers()
				.then((c) => (pads = c.filter((p) => p.connected).length))
				.catch(() => {});
		refresh();
		timer = setInterval(refresh, 2000);
	});
	onDestroy(() => clearInterval(timer));
</script>

<nav class="dock">
	<div class="me">
		<div class="meavatar">
			{#if avatarUrl}<img src={avatarUrl} alt={t('sidebar.me')} />{:else}{t('sidebar.me')}{/if}
		</div>
		<div class="meinfo">
			<div class="mename">{userName || t('sidebar.thisDevice')}</div>
			<div class="mestatus" class:off={!online}>
				<span class="dot"></span>
				{#if connecting}{t('status.connecting')}{:else if online}{t('status.online')}{:else}{t('status.offline')}{/if}
			</div>
		</div>
		{#if !online && !connecting}
			<button class="reconnect" onclick={onGoOnline} title={connError}>{t('status.goOnline')}</button>
		{/if}
	</div>

	<div class="navmid">
		{#each NAV as n (n.id)}
			<button class="navlink" class:on={gview === n.id} use:navItem onclick={() => onView(n.id)}>
				<Icon name={n.icon} size={20} />
				<span>{t('nav.' + (n.id === 'home' ? 'home' : 'settings'))}</span>
			</button>
		{/each}
	</div>

	<div class="right">
		<button
			class="pads"
			use:navItem
			onclick={openCtrls}
			title={t('controllers.title')}
			aria-label={t('controllers.title')}
		>
			<Icon name="gaming" size={16} />
			<span class="mono">{pads}</span>
		</button>
	</div>
</nav>

{#if showCtrls}
	<Modal title={t('controllers.title')} onClose={closeCtrls} navModal>
		<Controllers navItem={nav.item} />
	</Modal>
{/if}

<style>
	/* A floating pill dock over the gaming shell's backdrop (replaces the sidebar). */
	.dock {
		flex: none;
		display: grid;
		grid-template-columns: 1fr auto 1fr;
		align-items: center;
		gap: 12px;
		height: 66px;
		margin: 0 18px 16px;
		padding: 0 12px 0 14px;
		border: 1px solid var(--border);
		border-radius: var(--r-xl);
		background: color-mix(in oklch, var(--surface) 86%, transparent);
		backdrop-filter: blur(14px);
		-webkit-backdrop-filter: blur(14px);
		box-shadow: var(--shadow);
	}
	.me {
		display: flex;
		align-items: center;
		gap: 10px;
		min-width: 0;
	}
	.meavatar {
		width: 36px;
		height: 36px;
		border-radius: 11px;
		background: var(--accent-soft);
		color: var(--accent-fg);
		display: grid;
		place-items: center;
		font-weight: 700;
		font-size: 11px;
		font-family: var(--font-display);
		overflow: hidden;
		flex: none;
	}
	.meavatar img {
		width: 100%;
		height: 100%;
		object-fit: cover;
		display: block;
	}
	.meinfo {
		min-width: 0;
	}
	.mename {
		font-size: 13px;
		font-weight: 600;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.mestatus {
		font-size: 11.5px;
		color: var(--ok);
		display: flex;
		align-items: center;
		gap: 5px;
	}
	.mestatus .dot {
		width: 7px;
		height: 7px;
		border-radius: 50%;
		background: var(--ok);
		box-shadow: 0 0 0 3px color-mix(in oklch, var(--ok) 22%, transparent);
	}
	.mestatus.off {
		color: var(--text-faint);
	}
	.mestatus.off .dot {
		background: var(--border-strong);
		box-shadow: none;
	}
	.reconnect {
		margin-left: 4px;
		font-size: 12px;
		font-weight: 600;
		color: var(--accent-ink);
		background: var(--accent-soft);
		border: 1px solid var(--accent-soft-2);
		border-radius: var(--r-pill);
		padding: 6px 12px;
		cursor: pointer;
		transition: background 140ms var(--ease);
	}
	.reconnect:hover {
		background: var(--accent-soft-2);
	}
	.navmid {
		display: flex;
		gap: 4px;
		padding: 4px;
		border-radius: var(--r-pill);
		background: var(--surface-2);
		border: 1px solid var(--border);
	}
	.navlink {
		display: flex;
		align-items: center;
		gap: 8px;
		min-width: 0;
		height: 40px;
		padding: 0 18px;
		border: 1px solid transparent;
		border-radius: var(--r-pill);
		cursor: pointer;
		font-family: var(--font-sans);
		font-size: 13.5px;
		font-weight: 600;
		color: var(--text-muted);
		background: transparent;
		transition:
			background 140ms var(--ease),
			color 140ms var(--ease),
			box-shadow 140ms var(--ease);
	}
	.navlink:hover {
		color: var(--text);
	}
	.navlink.on {
		color: var(--accent-ink);
		background: var(--surface);
		border-color: var(--border);
		box-shadow: var(--shadow-xs);
	}
	.right {
		justify-self: end;
		display: flex;
		align-items: center;
		gap: 12px;
	}
	.pads {
		display: flex;
		align-items: center;
		gap: 7px;
		color: var(--text-muted);
		font-size: 13px;
		font-family: inherit;
		border: 1px solid var(--border);
		border-radius: var(--r-pill);
		background: var(--surface-2);
		height: 38px;
		padding: 0 14px;
		cursor: pointer;
		transition:
			background 140ms var(--ease),
			color 140ms var(--ease);
	}
	.pads:hover {
		background: var(--surface-3);
		color: var(--text);
	}
	@media (prefers-reduced-motion: reduce) {
		.navlink,
		.pads,
		.reconnect {
			transition: none;
		}
	}
</style>
