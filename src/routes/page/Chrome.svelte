<script lang="ts">
	import { onMount } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import { isTauri, isWindowMaximized } from '#lib/api.js';
	import { t } from '#lib/i18n.svelte.js';
	import { gamingNav } from '#lib/gamepadNav.svelte.js';
	import { ui } from '#lib/settings.svelte.js';
	import { update } from '#lib/update.svelte.js';

	type Props = {
		title: string;
		/** Whether the app is in gaming mode (drives the toggle's active styling). */
		gaming: boolean;
		/** Flip the app-level personality (remote ↔ gaming). */
		onToggleMode: () => void;
		/** A connection is open (a client session or one this machine hosts): the mode can't
		 *  change, since the open session belongs to the current personality. */
		modeLocked?: boolean;
		/** Show the gaming-mode toggle (not in a detached tab window). */
		showMode?: boolean;
		/** Current split layout ('off' = normal single-tab flow) — lights up the button. */
		splitMode?: 'off' | 'h2' | 'v2' | 'grid4';
		/** Open the split-layout chooser (SplitPicker). */
		onSplit?: () => void;
		/** Window fullscreen state — lights up the fullscreen toggle. */
		fullscreen?: boolean;
		/** Toggle window fullscreen (plain — keeps this bar on the home; immersive is F11).
		 *  `dragFrom` is passed only by a title-bar drag-out (see `onBarDown`). */
		onToggleFullscreen?: (dragFrom?: [number, number]) => void;
		/** Update badge click (the shell moves to Home first, then opens the modal). */
		onUpdate?: () => void;
		/** Split mode only (the home with its settings / controllers is hidden there): open
		 *  Settings / the controllers popup from the bar. */
		onOpenSettings?: () => void;
		onOpenControllers?: () => void;
		/** "Keep on top" (issue #18, window-level): this window is pinned above other apps. */
		pinned?: boolean;
		/** Pin / unpin this window. Absent = no pin button (feature off in Settings). */
		onTogglePin?: () => void;
		/** Linux Wayland: the desktop may ignore keep-on-top (the tooltip says so). */
		pinMaybeIgnored?: boolean;
	};
	let {
		title,
		gaming,
		onToggleMode,
		modeLocked = false,
		showMode = true,
		splitMode = 'off',
		onSplit,
		fullscreen = false,
		onToggleFullscreen,
		onUpdate,
		onOpenSettings,
		pinned = false,
		onTogglePin,
		pinMaybeIgnored = false,
		onOpenControllers
	}: Props = $props();

	// Real app version (from tauri.conf) instead of a hardcoded string. Empty outside Tauri.
	let ver = $state('');
	// The window is FRAMELESS (decorations:false) — this bar IS the title bar, so it draws its
	// own minimize / maximize-restore / close controls. `maximized` swaps the max↔restore glyph.
	let maximized = $state(false);
	let unlistenResize: (() => void) | undefined;
	// Sync onMount returning a sync cleanup; the async setup runs in an IIFE (an async onMount's
	// return value is NOT used as a cleanup by Svelte, which is what tripped the type check).
	onMount(() => {
		if (!isTauri) return;
		(async () => {
			try {
				const { getVersion } = await import('@tauri-apps/api/app');
				ver = await getVersion();
			} catch {
				/* keep empty → shows plain "Pulsar" */
			}
			try {
				const { getCurrentWindow } = await import('@tauri-apps/api/window');
				const w = getCurrentWindow();
				maximized = await isWindowMaximized();
				unlistenResize = await w.onResized(async () => {
					maximized = await isWindowMaximized();
				});
			} catch {
				/* not in Tauri / API unavailable */
			}
		})();
		return () => unlistenResize?.();
	});

	// macOS draws its own traffic lights over the left of this toolbar (`ui_start.rs`): no
	// min/max/close of ours there, and the version moves right to clear them.
	const isMacWindow = typeof navigator !== 'undefined' && /Macintosh|Mac OS X/i.test(navigator.userAgent);

	// Frameless window controls — minimize / maximize-restore / close via the Tauri window API.
	async function winCtl(action: 'min' | 'max' | 'close') {
		if (!isTauri) return;
		try {
			const { getCurrentWindow } = await import('@tauri-apps/api/window');
			const w = getCurrentWindow();
			if (action === 'min') await w.minimize();
			else if (action === 'max') {
				// In fullscreen this is the way back out — through the SAME toggle as the
				// fullscreen button / F11, so the app's fullscreen state stays in sync.
				if (fullscreen && onToggleFullscreen) onToggleFullscreen();
				else if (await isWindowMaximized()) await w.unmaximize();
				else await w.maximize();
			} else await w.close();
		} catch (e) {
			console.warn(`[winctl] ${action} failed`, e);
		}
	}

	// Title-bar grab while FULLSCREEN: Tauri's drag region would move the monitor-sized window
	// as-is. Take the press over instead (this listener runs before Tauri's document-level one):
	// once the pointer actually moves, leave fullscreen and hand the drag to the OS with the
	// window re-centred under the grab point — like dragging a maximized window. A double-click
	// leaves fullscreen too (Tauri's would toggle maximize underneath it).
	const DRAG_SLOP = 4;
	function onBarDown(e: MouseEvent) {
		if (!fullscreen || !onToggleFullscreen || e.button !== 0) return;
		const el = e.target as HTMLElement | null;
		if (!el?.hasAttribute('data-tauri-drag-region')) return;
		e.stopPropagation();
		e.preventDefault();
		const toggle = onToggleFullscreen;
		if (e.detail === 2) {
			toggle();
			return;
		}
		const x0 = e.clientX;
		const y0 = e.clientY;
		const done = () => {
			window.removeEventListener('mousemove', move, true);
			window.removeEventListener('mouseup', done, true);
		};
		const move = (m: MouseEvent) => {
			if (Math.abs(m.clientX - x0) < DRAG_SLOP && Math.abs(m.clientY - y0) < DRAG_SLOP) return;
			done();
			if ((m.buttons & 1) === 0) return;
			toggle([x0 / Math.max(1, window.innerWidth), y0]);
		};
		window.addEventListener('mousemove', move, true);
		window.addEventListener('mouseup', done, true);
	}

	// Register a top-bar button with the gaming nav ONLY while in gaming mode, so the
	// controller can roam up to it (gaming/theme). Reactive: re-applies when the
	// mode toggles. In remote mode the nav isn't running, so it stays a plain button.
	function navItem(node: HTMLElement, on: boolean) {
		let off: (() => void) | undefined;
		const apply = (g: boolean) => {
			off?.();
			off = undefined;
			if (g) off = gamingNav.item(node).destroy;
		};
		apply(on);
		return { update: apply, destroy: () => off?.() };
	}
	const pinShortcut = $derived(
		ui.shortcutPin.startsWith('Key') ? `Ctrl+Shift+${ui.shortcutPin.slice(3)}` : ''
	);
	const pinTitle = $derived(
		(pinned ? t('chrome.unpin') : t('chrome.pin')) +
			(pinShortcut ? ` (${pinShortcut})` : '') +
			(pinMaybeIgnored ? ' — ' + t('chrome.pinWayland') : '')
	);
	const fullscreenTitle = $derived(`${t('gaming.fullscreen')} (F11 · Ctrl+Shift+F11)`);
</script>

<!-- App toolbar (the OS now draws the title bar + window controls + drag/resize). -->
<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="chrome" class:mac={isMacWindow} data-tauri-drag-region onmousedown={onBarDown}>
	<!-- The version sits on the left: the right group grows with every new button. -->
	<span class="ver"><span class="vname">Pulsar</span>{#if ver}<span class="mono vnum">v{ver}</span>{/if}</span>
	<div class="ctitle">{title}</div>
	<div class="cright">
		<div class="tools">
			{#if update.available}
				<!-- Update badge: sits LEFT of the split button; pulses until the user opens
				     the modal. Shown even when this install can't self-update (the modal then
				     explains how to update manually). -->
				<button
					class="game-btn upd"
					use:navItem={gaming}
					title={t('update.available')}
					aria-label={t('update.available')}
					onclick={() => (onUpdate ? onUpdate() : (update.open = true))}
				>
					<Icon name="download" size={16} />
					<span class="upd-dot"></span>
				</button>
			{/if}
			{#if onSplit}
				<button
					class="game-btn"
					class:on={splitMode !== 'off'}
					use:navItem={gaming}
					title={t('chrome.split')}
					aria-label={t('chrome.splitToggle')}
					aria-pressed={splitMode !== 'off'}
					onclick={onSplit}
				>
					<Icon name="split" size={16} />
				</button>
			{/if}
			{#if splitMode !== 'off' && onOpenControllers}
				<button
					class="game-btn"
					use:navItem={gaming}
					title={t('controllers.title')}
					aria-label={t('controllers.title')}
					onclick={onOpenControllers}
				>
					<Icon name="gaming" size={16} />
				</button>
			{/if}
			{#if splitMode !== 'off' && onOpenSettings}
				<button
					class="game-btn"
					use:navItem={gaming}
					title={t('nav.settings')}
					aria-label={t('nav.settings')}
					onclick={onOpenSettings}
				>
					<Icon name="settings" size={16} />
				</button>
			{/if}
			{#if onTogglePin && !fullscreen}
				<!-- "Keep on top" (issue #18): the window, with all its tabs. Hidden in fullscreen
				     (the pin survives it and comes back on leaving). -->
				<button
					class="game-btn"
					class:on={pinned}
					use:navItem={gaming}
					title={pinTitle}
					aria-label={t('chrome.pin')}
					aria-pressed={pinned}
					onclick={() => onTogglePin()}
				>
					<Icon name="pin" size={16} />
				</button>
			{/if}
			{#if onToggleFullscreen}
				<button
					class="game-btn"
					class:on={fullscreen}
					use:navItem={gaming}
					title={fullscreenTitle}
					aria-label={t('gaming.fullscreen')}
					aria-pressed={fullscreen}
					onclick={() => onToggleFullscreen()}
				>
					<Icon name="expand" size={16} />
				</button>
			{/if}
			{#if showMode}
				<button
					class="game-btn"
					class:on={gaming}
					use:navItem={gaming}
					title={modeLocked ? t('chrome.gamingLocked') : t('chrome.gamingMode')}
					aria-label={t('chrome.gamingToggle')}
					aria-pressed={gaming}
					disabled={modeLocked}
					onclick={() => {
						if (!modeLocked) onToggleMode();
					}}
				>
					<Icon name="gaming" size={16} />
				</button>
			{/if}
		</div>
		{#if isTauri && !isMacWindow}
			<div class="winctl">
				<button class="wc" onclick={() => winCtl('min')} title={t('chrome.minimize')} aria-label={t('chrome.minimize')}>
					<Icon name="winmin" size={15} />
				</button>
				<button class="wc" onclick={() => winCtl('max')} title={t('chrome.maximize')} aria-label={t('chrome.maximize')}>
					<Icon name={maximized || fullscreen ? 'winrestore' : 'winmax'} size={14} />
				</button>
				<button class="wc close" onclick={() => winCtl('close')} title={t('chrome.close')} aria-label={t('chrome.close')}>
					<Icon name="x" size={15} />
				</button>
			</div>
		{/if}
	</div>
</div>

<style>
	/* The title bar is part of the app frame: the same colour as the sidebar and tab strip,
	   no rule under it (the content canvas below draws its own edge). */
	.chrome {
		height: 44px;
		flex: none;
		display: flex;
		align-items: center;
		padding: 0 14px;
		background: var(--frame);
		user-select: none;
		position: relative;
	}
	/* Room for the macOS traffic lights (three 12 px buttons from x = 16). */
	.chrome.mac {
		padding-left: 84px;
	}
	.ctitle {
		position: absolute;
		left: 0;
		right: 0;
		text-align: center;
		font-family: var(--font-display);
		font-size: 13px;
		font-weight: 600;
		letter-spacing: -0.01em;
		color: var(--text-muted);
		pointer-events: none;
	}
	.cright {
		margin-left: auto;
		display: flex;
		align-items: center;
		gap: 8px;
		z-index: 1;
	}
	/* The window's tools on one pill-shaped rail. */
	.tools {
		display: flex;
		align-items: center;
		gap: 2px;
		padding: 2px;
		border: 1px solid var(--border);
		border-radius: var(--r-pill);
		background: var(--surface-2);
	}
	.tools:empty {
		display: none;
	}
	.ver {
		display: inline-flex;
		align-items: baseline;
		gap: 6px;
		/* Over the drag region: never steal the title-bar drag. */
		pointer-events: none;
		z-index: 1;
		white-space: nowrap;
		overflow: hidden;
		max-width: 22%;
	}
	.vname {
		font-family: var(--font-display);
		font-size: 13px;
		font-weight: 600;
		letter-spacing: -0.02em;
		color: var(--text-muted);
	}
	.vnum {
		font-size: 11px;
		color: var(--text-faint);
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.upd {
		position: relative;
		color: var(--accent-fg);
	}
	.upd-dot {
		position: absolute;
		top: 4px;
		right: 5px;
		width: 7px;
		height: 7px;
		border-radius: 50%;
		background: var(--accent);
		box-shadow: 0 0 0 2px var(--surface-2);
		animation: upd-pulse 1.6s ease-in-out infinite;
	}
	@keyframes upd-pulse {
		0%,
		100% {
			opacity: 1;
			transform: scale(1);
		}
		50% {
			opacity: 0.45;
			transform: scale(0.8);
		}
	}
	.game-btn {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		width: 32px;
		height: 28px;
		border: 1px solid transparent;
		border-radius: var(--r-pill);
		background: transparent;
		color: var(--text-muted);
		cursor: pointer;
		transition:
			background 140ms var(--ease),
			color 140ms var(--ease),
			border-color 140ms var(--ease),
			box-shadow 140ms var(--ease);
	}
	.game-btn:hover:not(:disabled) {
		background: var(--surface);
		color: var(--text);
		box-shadow: var(--shadow-xs);
	}
	.game-btn:disabled {
		opacity: 0.45;
		cursor: not-allowed;
	}
	/* Active = the toggle is on (gaming mode, split, pin, fullscreen): accent tint + ring
	   (in gaming mode the accent family is cyan via data-gaming). */
	.game-btn.on {
		background: var(--accent-soft);
		border-color: var(--accent-ring);
		color: var(--accent-fg);
	}
	/* An active toggle stays lit under the pointer (the plain hover rule outranks `.on`: right
	   after the click the pointer is still on it and the button looked switched off). */
	.game-btn.on:hover:not(:disabled) {
		background: var(--accent-soft);
		border-color: var(--accent);
		color: var(--accent-fg);
		box-shadow: none;
		filter: brightness(1.08);
	}
	/* Frameless window controls: flush to the top-right corner, full bar height, no border —
	   the standard custom-title-bar look. `margin-right` cancels the bar's right padding so they
	   reach the window edge; close gets the red hover. Not a drag region (they're buttons). */
	.winctl {
		display: flex;
		align-items: stretch;
		height: 44px;
		margin-left: 6px;
		margin-right: -14px;
	}
	.wc {
		width: 46px;
		border: none;
		background: transparent;
		color: var(--text-muted);
		cursor: pointer;
		display: grid;
		place-items: center;
		transition:
			background 140ms var(--ease),
			color 140ms var(--ease);
	}
	.wc:hover {
		background: color-mix(in oklch, var(--text) 8%, transparent);
		color: var(--text);
	}
	.wc.close:hover {
		background: #e81123;
		color: #fff;
	}
	@media (prefers-reduced-motion: reduce) {
		.game-btn,
		.wc {
			transition: none;
		}
		.upd-dot {
			animation: none;
		}
	}
</style>
