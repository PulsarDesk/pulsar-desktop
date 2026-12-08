<script lang="ts">
	import { onMount, tick } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import Modal from '#lib/Modal.svelte';
	import DeviceFormModal from '#lib/DeviceFormModal.svelte';
	import ConnectModal from './ConnectModal.svelte';
	import { t } from '#lib/i18n.svelte.js';
	import { api, type LanDevice } from '#lib/api.js';
	import {
		gameHistoryPeers,
		removeFromGameHistory,
		fmtPeerId,
		normalizeId,
		avatarFor,
		savedPeers,
		isSaved,
		addPeer,
		unsavePeer
	} from '#lib/peers.svelte.js';
	import { isLive } from '#lib/presence.svelte.js';
	import type { GamepadNav } from '#lib/gamepadNav.svelte.js';

	type Props = {
		/** The shared GamepadNav (our items + the connect modal register against it). */
		nav: GamepadNav;
		/** Pick a host by id → the shell opens the connecting/games screen (no popup for games). */
		onPickHost: (id: string, name?: string) => void;
		/** The couch opens its own connect page instead of the pop-up. */
		onConnectNew?: () => void;
	};
	let { nav, onPickHost, onConnectNew }: Props = $props();
	const navItem = nav.item;

	// Game-only recents (separate timeline from remote recents / Devices).
	const recents = $derived(gameHistoryPeers(12));
	// The Devices address book (shared with remote mode). The star on a LAN host / recent
	// saves it here (or takes it out); "+" adds one by ID.
	const devices = $derived(savedPeers());
	// "+" opens the same device form as edit (empty); its ID field opens the keypad.
	let addOpen = $state(false);
	let idPick = $state<{ current: string; set: (id: string) => void } | null>(null);
	// The keypad calls onClose BEFORE onPick, so keep the setter outside `idPick`.
	let pickSet: ((id: string) => void) | null = null;
	function openAdd() {
		addOpen = true;
		nav.pushBack(closeEditDev);
		tick().then(() => nav.focusFirst());
	}
	// Removing a saved device asks first (one stray pad press must not delete it) — both the
	// Devices card's × and un-starring a LAN / recent card.
	let removeDev = $state<{ id: string; name: string } | null>(null);
	// The button that opened the confirm: focus returns to it on cancel (so a pad user lands
	// back inside the same card), else to the first item.
	let removeFrom: HTMLElement | null = null;
	function askRemove(p: { id: string; name: string }) {
		removeFrom = typeof document !== 'undefined' ? (document.activeElement as HTMLElement | null) : null;
		removeDev = { id: p.id, name: p.name };
		nav.pushBack(closeRemove); // B / Escape cancels
		tick().then(() => nav.focusFirst());
	}
	function closeRemove() {
		removeDev = null;
		nav.popBack(closeRemove);
		const from = removeFrom;
		removeFrom = null;
		tick().then(() => {
			if (from?.isConnected) nav.focus(from);
			else nav.focusFirst();
		});
	}
	// The star adds at once; taking a device out of Devices goes through the confirm.
	function toggleStar(id: string, name: string) {
		if (isSaved(id)) askRemove({ id, name: savedPeers().find((p) => p.id === normalizeId(id))?.name ?? name });
		else addPeer(name, id);
	}
	function confirmRemove() {
		if (removeDev) {
			unsavePeer(removeDev.id);
			// Its saved password goes with it (a pairing stays until unpaired / revoked).
			api.setDevicePassword(removeDev.id, '').catch(() => {});
		}
		closeRemove();
	}

	// LAN auto-discovery: Pulsar hosts announcing on this network (multicast beacon).
	let lan = $state<LanDevice[]>([]);
	const lanHosts = $derived(lan.filter((d) => d.has_id && d.id));
	// LAN-reachable keys (normalized ids + addresses) for the recents online/offline dot.
	const lanKeys = $derived(
		new Set(
			lan.flatMap((d) => [d.id ? normalizeId(d.id) : '', d.addr, d.addr?.split(':')[0]]).filter(Boolean)
		)
	);
	const isOnline = (id: string) => lanKeys.has(normalizeId(id)) || lanKeys.has(id) || isLive(id);
	onMount(() => {
		const refresh = () => api.lanDevices().then((d) => (lan = d)).catch(() => {});
		refresh();
		const timer = setInterval(refresh, 2000);
		return () => clearInterval(timer);
	});

	// The connect pop-up collects ONLY the host id (ID box + numpad); on submit the shell
	// shows the games screen. A recent/LAN card already has the id, so it skips the popup.
	let modalOpen = $state(false);

	function initials(name: string) {
		return name.split(' ').map((w) => w[0]).slice(0, 2).join('').toUpperCase();
	}

	// Device edit: the SAME dialog as the remote Devices screen (name, ID, picture).
	let editDev = $state<{ id: string; name: string; image?: string } | null>(null);
	function openEdit(p: { id: string; name: string; image?: string }) {
		editDev = { id: p.id, name: p.name, image: p.image };
		nav.pushBack(closeEditDev); // B / Escape closes the dialog
		tick().then(() => nav.focusFirst());
	}
	function closeEditDev() {
		editDev = null;
		addOpen = false;
		nav.popBack(closeEditDev);
		tick().then(() => nav.focusFirst());
	}

	// The hero shows the selected device: the one holding the (pad / keyboard) focus or under
	// the mouse. None at first (the hero then shows the screen's title).
	let selId = $state('');
	const sel = $derived.by(() => {
		if (!selId) return undefined;
		const lanHost = lanHosts.find((d) => d.id === selId);
		if (lanHost) return { id: lanHost.id, name: lanHost.name };
		return recents.find((r) => r.id === selId) ?? devices.find((p) => p.id === selId);
	});

	// A vertical mouse wheel scrolls a shelf sideways (it has no vertical scroll of its own).
	function shelfWheel(e: WheelEvent) {
		const el = e.currentTarget as HTMLElement;
		if (Math.abs(e.deltaY) <= Math.abs(e.deltaX) || el.scrollWidth <= el.clientWidth) return;
		e.preventDefault();
		el.scrollLeft += e.deltaY;
	}

	// Display image for a recent: the user-chosen `image` (icon: or data URL) wins,
	// then the pushed identity avatar, else initials.
	const recentImg = (r: { image?: string; avatar?: string }) =>
		r.image && !r.image.startsWith('icon:') ? r.image : r.avatar;
	const recentIcon = (r: { image?: string }) =>
		r.image?.startsWith('icon:') ? r.image.slice(5) : '';
</script>

<div class="ghome">
	<!-- Hero: the selected device (pad focus / mouse) big, else the screen's title; the
	     connect button beside it. Shelves of device tiles below, like the games screen. -->
	<div class="hero">
		<div class="hmeta">
			{#if sel}
				<span class="eyebrow mono">
					<span class="rdot" class:on={isOnline(sel.id)}></span>
					{isOnline(sel.id) ? t('home.online') : t('home.unknown')}
				</span>
				<h1 class="selectable">{sel.name}</h1>
				<span class="hid mono selectable">{fmtPeerId(sel.id)}</span>
			{:else}
				<span class="eyebrow mono">{t('gaming.eyebrow')}</span>
				<h1>{t('gaming.devices')}</h1>
			{/if}
		</div>
		<button class="btn btn-primary connect" data-navdefault use:navItem onclick={() => (onConnectNew ? onConnectNew() : (modalOpen = true))}>
			<Icon name="connect" size={20} />
			{t('gaming.connectCta')}
		</button>
	</div>

	<div class="shelves">
		{#if lanHosts.length}
			<section>
				<div class="rlab"><span class="lpulse"></span>{t('gaming.lan')}</div>
				<div class="shelf" onwheel={shelfWheel}>
					{#each lanHosts as d (d.addr + '|' + d.id)}
						{@render tile({ id: d.id, name: d.name, avatar: avatarFor(d.id) }, 'lan')}
					{/each}
				</div>
			</section>
		{/if}

		<section>
			<div class="rlab">{t('gaming.recents')}</div>
			{#if recents.length === 0}
				<div class="empty">{t('gaming.noRecents')}</div>
			{:else}
				<div class="shelf" onwheel={shelfWheel}>
					{#each recents as r (r.id)}
						{@render tile(r, 'recent')}
					{/each}
				</div>
			{/if}
		</section>

		<section>
			<div class="rlab">
				{t('gaming.devices')}
				<button
					class="radd"
					use:navItem
					title={t('gaming.addDevice')}
					aria-label={t('gaming.addDevice')}
					onclick={openAdd}><Icon name="plus" size={14} /></button
				>
			</div>
			{#if devices.length === 0}
				<div class="empty">{t('gaming.noDevices')}</div>
			{:else}
				<div class="shelf" onwheel={shelfWheel}>
					{#each devices as p (p.id)}
						{@render tile(p, 'device')}
					{/each}
				</div>
			{/if}
		</section>
	</div>
</div>

{#snippet tile(p: { id: string; name: string; image?: string; avatar?: string }, kind: 'lan' | 'recent' | 'device')}
	<div class="trow" data-navgroup>
		<button
			class="dtile"
			class:sel={sel?.id === p.id}
			data-navcard
			use:navItem
			onfocus={() => (selId = p.id)}
			onpointerenter={() => (selId = p.id)}
			onclick={() => onPickHost(p.id, p.name)}
		>
			<span class="ravatar">
				{#if recentImg(p)}
					<img class="rimg" src={recentImg(p)} alt="" />
				{:else if recentIcon(p)}
					<Icon name={recentIcon(p)} size={28} />
				{:else}{initials(p.name)}{/if}
			</span>
			<span class="rname">
				{#if kind !== 'lan'}<span class="rdot" class:on={isOnline(p.id)}></span>{/if}
				<span class="rtext">{p.name}</span>{#if kind !== 'device'}{@render savedMark(p.id)}{/if}
			</span>
			<span class="rid mono">{fmtPeerId(p.id)}</span>
		</button>
		<div class="ractions">
			{#if kind === 'device'}
				<button
					class="ract"
					use:navItem
					title={t('recent.edit')}
					aria-label={t('recent.edit')}
					onclick={() => openEdit(p)}><Icon name="edit" size={13} /></button
				>
				<button
					class="ract"
					use:navItem
					title={t('gaming.removeDevice')}
					aria-label={t('gaming.removeDevice')}
					onclick={() => askRemove(p)}><Icon name="x" size={13} /></button
				>
			{:else}
				{@render star(p.id, p.name)}
				{#if kind === 'recent'}
					<button
						class="ract"
						use:navItem
						title={t('home.removeRecent')}
						aria-label={t('home.removeRecent')}
						onclick={() => removeFromGameHistory(p.id)}><Icon name="x" size={13} /></button
					>
				{/if}
			{/if}
		</div>
	</div>
{/snippet}

{#snippet savedMark(id: string)}
	{#if isSaved(id)}<span class="rsaved" title={t('gaming.saved')}><Icon name="star" size={12} /></span>{/if}
{/snippet}

{#snippet star(id: string, name: string)}
	<button
		class="ract rstar"
		class:on={isSaved(id)}
		use:navItem
		title={t(isSaved(id) ? 'gaming.unstar' : 'gaming.star')}
		aria-label={t(isSaved(id) ? 'gaming.unstar' : 'gaming.star')}
		aria-pressed={isSaved(id)}
		onclick={() => toggleStar(id, name)}><Icon name="star" size={15} /></button
	>
{/snippet}


{#if idPick}
	<ConnectModal
		{nav}
		mode="id"
		initial={idPick.current}
		onPick={(id) => pickSet?.(id)}
		onClose={() => (idPick = null)}
	/>
{/if}

{#if modalOpen}
	<ConnectModal
		{nav}
		onPick={(id) => onPickHost(id)}
		onClose={() => (modalOpen = false)}
	/>
{/if}

{#if removeDev}
	<Modal title={t('gaming.removeDevice')} onClose={closeRemove} navModal>
		<div class="editform">
			<p class="confirm">{t('gaming.removeConfirm', { name: removeDev.name })}</p>
			<div class="factions">
				<button class="btn btn-ghost" use:navItem onclick={closeRemove}>{t('recent.cancel')}</button>
				<button class="btn btn-primary danger" use:navItem onclick={confirmRemove}>{t('gaming.removeYes')}</button>
			</div>
		</div>
	</Modal>
{/if}

{#if editDev || addOpen}
	<DeviceFormModal
		device={editDev}
		onClose={closeEditDev}
		note={t('gaming.editNeedsKbm')}
		{navItem}
		pickId={(current, set) => {
			pickSet = set;
			idPick = { current, set };
		}}
	/>
{/if}

<style>
	.ghome {
		flex: 1;
		min-height: 0;
		overflow-x: hidden;
		overflow-y: auto;
		display: flex;
		flex-direction: column;
		padding: 40px 0 24px;
		gap: 28px;
	}
	/* Hero: selected device (or the screen title) on the left, the connect button on the right. */
	.hero {
		display: flex;
		align-items: flex-end;
		justify-content: space-between;
		gap: 24px;
		padding: 0 40px;
		min-height: 120px;
	}
	.hmeta {
		display: flex;
		flex-direction: column;
		gap: 6px;
		min-width: 0;
	}
	.eyebrow {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		font-size: 11px;
		letter-spacing: 0.16em;
		text-transform: uppercase;
		color: var(--accent-fg);
	}
	h1 {
		margin: 0;
		font-family: var(--font-display);
		font-size: clamp(26px, 4.2vw, 46px);
		font-weight: 700;
		letter-spacing: -0.02em;
		line-height: 1.1;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.hid {
		font-size: 12.5px;
		color: var(--text-muted);
		letter-spacing: 0.04em;
	}
	.connect {
		flex: none;
		justify-content: center;
		min-width: 220px;
		padding: 15px 26px;
		font-size: 16px;
		/* Clip the glass-shine sweep to the button's rounded box. */
		position: relative;
		overflow: hidden;
	}
	/* Slow left→right "glass/lightning" highlight gliding across the connect button. Cheap: one
	 * skewed gradient layer animated with `transform` only. */
	.connect::before {
		content: '';
		position: absolute;
		inset: 0;
		background: linear-gradient(105deg, transparent 30%, rgba(255, 255, 255, 0.35) 50%, transparent 70%);
		transform: translateX(-150%);
		/* Finite on purpose: an endless animation makes WebKitGTK repaint this area every display
		   frame (software rendering on the Orange Pi: the idle home screen held a core at ~90 %). */
		animation: connect-shine 3.5s ease-in-out 2;
		pointer-events: none;
	}
	@keyframes connect-shine {
		0% {
			transform: translateX(-150%);
		}
		100% {
			transform: translateX(150%);
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.connect::before {
			animation: none;
			opacity: 0;
		}
	}

	.shelves {
		display: flex;
		flex-direction: column;
		gap: 14px;
	}
	.rlab {
		display: flex;
		align-items: center;
		gap: 8px;
		padding: 0 40px;
		font-size: 11px;
		color: var(--text-faint);
		font-weight: 600;
		text-transform: uppercase;
		letter-spacing: 0.08em;
	}
	.lpulse {
		width: 7px;
		height: 7px;
		border-radius: 50%;
		background: var(--ok);
		flex: none;
		/* Finite on purpose (see .connect::before). */
		animation: lpulse 1.8s ease-out 3;
	}
	@keyframes lpulse {
		0% {
			box-shadow: 0 0 0 0 color-mix(in oklch, var(--ok) 55%, transparent);
		}
		70% {
			box-shadow: 0 0 0 7px transparent;
		}
		100% {
			box-shadow: 0 0 0 0 transparent;
		}
	}
	.empty {
		margin: 8px 40px 0;
		font-size: 12.5px;
		color: var(--text-faint);
		padding: 14px 16px;
		border: 1px dashed var(--border);
		border-radius: var(--r-sm);
		max-width: 420px;
	}
	/* One horizontal row of tiles. The vertical padding leaves room for the selected tile's
	   scale + ring (overflow-y is clipped); overflow-y is explicit so it does not compute to
	   `auto` and become a nav scroll box. */
	.shelf {
		display: flex;
		gap: 16px;
		overflow-x: auto;
		overflow-y: hidden;
		padding: 12px 40px 14px;
		scroll-padding-inline: 40px;
		scrollbar-width: none;
	}
	.shelf::-webkit-scrollbar {
		display: none;
	}

	/* A device tile: picture in the middle, name and id below. Its actions float in the
	   top-right corner, shown on hover / focus. */
	.trow {
		position: relative;
		flex: none;
	}
	.dtile {
		height: clamp(120px, 20vh, 176px);
		aspect-ratio: 4 / 3;
		padding: 14px 12px 12px;
		display: flex;
		flex-direction: column;
		align-items: center;
		justify-content: center;
		gap: 6px;
		background: var(--surface-2);
		border: 1px solid var(--border);
		border-radius: var(--r);
		color: var(--text);
		cursor: pointer;
		text-align: center;
		transition:
			transform var(--dur) var(--ease),
			border-color var(--dur) var(--ease),
			box-shadow var(--dur) var(--ease);
	}
	.dtile:hover {
		border-color: var(--border-strong);
	}
	.dtile.sel {
		transform: scale(1.06);
		border-color: var(--accent);
		box-shadow:
			0 0 0 2px var(--accent),
			0 10px 28px -8px rgb(0 0 0 / 0.55);
	}
	@media (prefers-reduced-motion: reduce) {
		.dtile {
			transition: none;
		}
		.dtile.sel {
			transform: none;
		}
	}
	.ravatar {
		width: 56px;
		height: 56px;
		border-radius: 16px;
		background: var(--accent-soft);
		color: var(--accent-fg);
		display: grid;
		place-items: center;
		font-weight: 700;
		font-size: 18px;
		font-family: var(--font-display);
		flex: none;
		overflow: hidden;
	}
	.rimg {
		width: 100%;
		height: 100%;
		object-fit: cover;
	}
	.rname {
		max-width: 100%;
		font-size: 14px;
		font-weight: 600;
		display: inline-flex;
		align-items: center;
		gap: 6px;
		min-width: 0;
	}
	.rtext {
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.rid {
		font-size: 11px;
		color: var(--text-faint);
	}
	.rdot {
		width: 7px;
		height: 7px;
		border-radius: 50%;
		background: var(--text-faint);
		flex: none;
	}
	.rdot.on {
		background: var(--ok);
		box-shadow: 0 0 0 2px color-mix(in oklch, var(--ok) 22%, transparent);
	}
	.ractions {
		position: absolute;
		top: 8px;
		right: 8px;
		display: flex;
		gap: 4px;
		pointer-events: none;
		z-index: 2;
	}
	.ract {
		width: 28px;
		height: 28px;
		padding: 0;
		display: grid;
		place-items: center;
		border: 1px solid var(--border);
		border-radius: 8px;
		background: var(--surface);
		color: var(--text-muted);
		cursor: pointer;
		box-shadow: 0 2px 8px -2px rgb(0 0 0 / 0.25);
		opacity: 0;
		transform: scale(0.9);
		pointer-events: auto;
		transition:
			opacity var(--dur) var(--ease),
			transform var(--dur) var(--ease);
	}
	.trow:hover .ract,
	.trow:focus-within .ract,
	.trow:has(:global([data-navfocus])) .ract {
		opacity: 1;
		transform: none;
	}
	.ract:hover {
		background: var(--accent-soft);
		color: var(--accent-fg);
		border-color: var(--accent);
	}
	.rstar.on {
		color: var(--accent);
	}
	/* While the pad focus is on one of a tile's buttons the tile keeps an accent edge. */
	.trow:has(.ract:global([data-navfocus])) .dtile {
		border-color: var(--accent);
	}
	/* Saved marker next to the name (the star button itself only shows on hover/focus). */
	.rsaved {
		display: inline-grid;
		place-items: center;
		flex: none;
		color: var(--accent);
	}
	.rsaved :global(svg),
	.rstar.on :global(svg) {
		fill: currentColor;
	}
	/* Add (+) beside the Devices title. */
	.radd {
		flex: none;
		width: 22px;
		height: 22px;
		padding: 0;
		margin-left: 2px;
		display: grid;
		place-items: center;
		border: 1px solid var(--border);
		border-radius: 6px;
		background: var(--surface-2);
		color: var(--text-muted);
		cursor: pointer;
	}
	.radd:hover {
		background: var(--accent-soft);
		color: var(--accent-fg);
		border-color: var(--accent);
	}

	.confirm {
		margin: 0 0 18px;
		color: var(--text-muted);
		line-height: 1.5;
	}
	.danger {
		background: var(--danger);
		border-color: var(--danger);
	}
	/* Remove-device confirm dialog. */
	.editform {
		display: flex;
		flex-direction: column;
		gap: 6px;
	}
	.editform .factions {
		display: flex;
		justify-content: flex-end;
		gap: 10px;
		margin-top: 18px;
	}
</style>
