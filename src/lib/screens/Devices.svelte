<script lang="ts">
	import { onMount } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import DeviceFormModal from '#lib/DeviceFormModal.svelte';
	import { savedPeers, removePeer, toggleFav, fmtPeerId, normalizeId, markSeen } from '#lib/peers.svelte.js';
	import { isLive } from '#lib/presence.svelte.js';
	import { api, type LanDevice } from '#lib/api.js';
	import { t, i18n } from '#lib/i18n.svelte.js';

	type Target = { name: string; id: string };
	type Props = { onConnect: (t: Target, m?: 'remote' | 'game') => void };
	let { onConnect }: Props = $props();

	let q = $state('');

	// add/edit-device dialog (shared with the gaming home): `editDev` is the device being
	// edited, null when adding a new one.
	let adding = $state(false);
	let editDev = $state<{ id: string; name: string; image?: string } | null>(null);
	function openEdit(d: { id: string; name: string; image?: string }) {
		editDev = { id: d.id, name: d.name, image: d.image };
		adding = true;
	}
	function closeForm() {
		adding = false;
		editDev = null;
	}

	const peers = $derived(savedPeers());
	// Ids are stored canonical (despaced) — despace the query too so typing the
	// grouped form ("641 724…") still matches.
	const filtered = $derived.by(() => {
		const ql = q.trim().toLowerCase();
		const qd = ql.replace(/\s/g, '');
		return peers.filter(
			(d) => !ql || d.name.toLowerCase().includes(ql) || (!!qd && d.id.includes(qd))
		);
	});

	// Online presence: a saved device is "online" when its id (or address) is seen
	// in the LAN discovery beacon list. Poll like the Home LAN section does.
	let lan = $state<LanDevice[]>([]);
	async function refreshLan() {
		try {
			lan = await api.lanDevices();
		} catch {
			/* core not bound yet — keep the last list */
		}
	}
	onMount(() => {
		refreshLan();
		const timer = setInterval(refreshLan, 3000);
		return () => clearInterval(timer);
	});
	// Address-host equality (NOT startsWith — "192.168.1.4" prefix-matches ".40"/".42"):
	// strip the :port and compare the host exactly, or compare the full addr verbatim.
	const addrHost = (a: string) => {
		const i = a.lastIndexOf(':');
		return i > a.indexOf(']') ? a.slice(0, i) : a; // keep IPv6 (":"-rich) intact unless :port follows
	};
	const isOnline = (id: string) =>
		isLive(id) ||
		lan.some((d) => (d.id && normalizeId(d.id) === id) || d.addr === id || addrHost(d.addr) === addrHost(id));

	// Remember when each device was last seen reachable ("last online" while it isn't).
	$effect(() => {
		for (const d of peers) if (isOnline(d.id)) markSeen(d.id);
	});
	// "12 Dec 2026" in the UI language.
	const fmtDate = (ms: number) =>
		new Date(ms).toLocaleDateString(i18n.lang, { day: 'numeric', month: 'short', year: 'numeric' });

	function relTime(ms: number | null): string {
		if (ms == null) return t('devices.never');
		const m = Math.floor((Date.now() - ms) / 60000);
		if (m < 1) return t('devices.justNow');
		if (m < 60) return t('devices.minAgo', { n: m });
		const h = Math.floor(m / 60);
		if (h < 24) return t('devices.hourAgo', { n: h });
		return t('devices.dayAgo', { n: Math.floor(h / 24) });
	}

	// Favourites first, then the most recently used; each section is its own grid.
	const byRecent = (a: { lastConnected: number | null }, b: { lastConnected: number | null }) =>
		(b.lastConnected ?? 0) - (a.lastConnected ?? 0);
	const favs = $derived(filtered.filter((d) => d.fav).sort(byRecent));
	const rest = $derived(filtered.filter((d) => !d.fav).sort(byRecent));
	const onlineCount = $derived(peers.filter((d) => isOnline(d.id)).length);

	function initials(name: string) {
		return name
			.split(' ')
			.map((w) => w[0])
			.slice(0, 2)
			.join('')
			.toUpperCase();
	}
</script>

<header class="hero">
	<div class="htext">
		<span class="eyebrow"><Icon name="devices" size={14} />{t('devices.title')} · {peers.length} · {t('devices.online')} {onlineCount}</span>
		<h1>{t('devices.title')}</h1>
		<p class="sub">{t('devices.sub')}</p>
	</div>
	<div class="hacts">
		<label class="search">
			<Icon name="search" size={16} />
			<input bind:value={q} placeholder={t('devices.search')} aria-label={t('devices.searchAria')} />
		</label>
		<button class="btn btn-primary" onclick={() => (adding = true)}>
			<Icon name="plus" size={17} />{t('devices.add')}
		</button>
	</div>
</header>

{#if adding}
	<DeviceFormModal device={editDev} onClose={closeForm} />
{/if}

{#snippet tile(d: (typeof peers)[number])}
	{@const on = isOnline(d.id)}
	<article class="dev" class:on>
		<div class="top">
			<div class="avatar">
				{#if d.image && !d.image.startsWith('icon:')}
					<img src={d.image} alt="" />
				{:else if d.image?.startsWith('icon:')}
					<Icon name={d.image.slice(5)} size={26} />
				{:else if d.avatar}
					<img src={d.avatar} alt="" />
				{:else}
					<span class="init">{initials(d.name)}</span>
				{/if}
				<span class="pres" class:on title={on ? t('devices.online') : t('devices.unknown')}></span>
			</div>
			<div class="tools">
				<button class="ic fav" class:on={d.fav} aria-label={t('devices.fav')} title={t('devices.fav')} onclick={() => toggleFav(d.id)}>
					<Icon name="star" size={14} />
				</button>
				<button class="ic" aria-label={t('devices.edit')} title={t('devices.edit')} onclick={() => openEdit(d)}>
					<Icon name="edit" size={14} />
				</button>
				<button
					class="ic danger"
					aria-label={t('devices.remove')}
					title={t('devices.remove')}
					onclick={() => {
						removePeer(d.id);
						// Its saved password goes with it (a pairing stays until unpaired / revoked).
						api.setDevicePassword(d.id, '').catch(() => {});
					}}
				>
					<Icon name="x" size={15} />
				</button>
			</div>
		</div>
		<div class="dname">{d.name}</div>
		<div class="did mono selectable">{fmtPeerId(d.id)}</div>
		<!-- Presence: online now, else when it was last seen online (or unknown). -->
		<div class="presence" class:on>
			<span class="pdot"></span>
			{#if on}
				{t('devices.online')}
			{:else if d.lastSeen}
				{t('devices.lastSeen', { t: relTime(d.lastSeen) })}
			{:else}
				{t('devices.unknown')}
			{/if}
		</div>
		<dl class="facts">
			<div>
				<dt><Icon name="connect" size={12} />{t('devices.lastConnect')}</dt>
				<dd>{d.lastConnected ? relTime(d.lastConnected) : t('devices.never')}</dd>
			</div>
			<div>
				<dt><Icon name="plus" size={12} />{t('devices.addedOn')}</dt>
				<dd>{d.addedAt ? fmtDate(d.addedAt) : '—'}</dd>
			</div>
		</dl>
		<button class="btn connect" class:btn-primary={on} onclick={() => onConnect({ name: d.name, id: d.id })}>
			<Icon name="connect" size={15} />{t('devices.connect')}
		</button>
	</article>
{/snippet}

{#if peers.length === 0}
	<div class="empty card">
		<Icon name="devices" size={28} />
		<div class="et">{t('devices.empty')}</div>
		<!-- eslint-disable-next-line svelte/no-at-html-tags -->
		<p>{@html t('devices.emptyBody')}</p>
	</div>
{:else}
	{#if favs.length}
		<h2 class="sec"><Icon name="star" size={14} />{t('devices.fav')}</h2>
		<div class="grid">
			{#each favs as d (d.id)}{@render tile(d)}{/each}
		</div>
	{/if}
	{#if rest.length}
		{#if favs.length}<h2 class="sec"><Icon name="devices" size={14} />{t('devices.title')}</h2>{/if}
		<div class="grid">
			{#each rest as d (d.id)}{@render tile(d)}{/each}
		</div>
	{/if}
{/if}

<style>
	.hero {
		display: flex;
		align-items: flex-end;
		justify-content: space-between;
		gap: 20px;
		flex-wrap: wrap;
		padding: 22px 24px;
		margin-bottom: 20px;
		border: 1px solid var(--border);
		border-radius: var(--r-lg);
		background:
			radial-gradient(120% 160% at 0% 0%, var(--accent-soft), transparent 60%),
			var(--surface);
	}
	.htext {
		min-width: 0;
	}
	.eyebrow {
		display: inline-flex;
		align-items: center;
		gap: 7px;
		font-size: 12.5px;
		font-weight: 600;
		color: var(--text-muted);
	}
	h1 {
		margin: 6px 0 0;
		font-family: var(--font-display);
		font-size: clamp(24px, 3vw, 34px);
		letter-spacing: -0.03em;
	}
	.sub {
		color: var(--text-muted);
		font-size: 14px;
		margin: 6px 0 0;
	}
	.hacts {
		display: flex;
		align-items: center;
		gap: 10px;
	}
	.search {
		display: flex;
		align-items: center;
		gap: 8px;
		width: 280px;
		height: 38px;
		padding: 0 12px;
		border: 1px solid var(--border);
		border-radius: 19px;
		background: var(--bg, var(--surface));
		color: var(--text-faint);
	}
	.search:focus-within {
		border-color: var(--accent);
	}
	.search input {
		flex: 1;
		min-width: 0;
		border: none;
		outline: none;
		background: none;
		color: var(--text);
		font: inherit;
		font-size: 14px;
	}
	.sec {
		display: flex;
		align-items: center;
		gap: 8px;
		margin: 4px 0 12px;
		font-size: 13px;
		font-weight: 600;
		color: var(--text-muted);
		text-transform: uppercase;
		letter-spacing: 0.06em;
	}
	.grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(230px, 1fr));
		gap: 14px;
		margin-bottom: 24px;
	}
	.dev {
		display: flex;
		flex-direction: column;
		padding: 16px;
		border: 1px solid var(--border);
		border-radius: var(--r-lg);
		background: var(--surface);
		transition:
			border-color 140ms var(--ease),
			box-shadow 140ms var(--ease),
			transform 140ms var(--ease);
	}
	.dev:hover {
		border-color: var(--border-strong);
		box-shadow: 0 10px 24px rgb(0 0 0 / 0.12);
		transform: translateY(-1px);
	}
	.top {
		display: flex;
		align-items: flex-start;
		justify-content: space-between;
		margin-bottom: 12px;
	}
	.avatar {
		position: relative;
		width: 56px;
		height: 56px;
		border-radius: 16px;
		display: grid;
		place-items: center;
		background: var(--accent-soft);
		color: var(--accent-fg);
	}
	.avatar img {
		width: 100%;
		height: 100%;
		object-fit: cover;
		border-radius: 16px;
	}
	.init {
		font-family: var(--font-display);
		font-weight: 700;
		font-size: 18px;
	}
	.pres {
		position: absolute;
		right: -3px;
		bottom: -3px;
		width: 14px;
		height: 14px;
		border-radius: 50%;
		background: var(--border-strong);
		border: 3px solid var(--surface);
	}
	.pres.on {
		background: var(--ok);
	}
	.tools {
		display: flex;
		gap: 4px;
		opacity: 0.55;
		transition: opacity 140ms var(--ease);
	}
	.dev:hover .tools,
	.tools:focus-within {
		opacity: 1;
	}
	.ic {
		width: 28px;
		height: 28px;
		border: none;
		border-radius: 8px;
		background: transparent;
		color: var(--text-faint);
		cursor: pointer;
		display: grid;
		place-items: center;
	}
	.ic:hover {
		background: var(--surface-3, var(--accent-soft));
		color: var(--text);
	}
	.ic.fav.on {
		color: var(--warn);
		opacity: 1;
	}
	.ic.danger:hover {
		color: var(--danger-text);
	}
	.dname {
		font-size: 15.5px;
		font-weight: 600;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.did {
		font-size: 12px;
		color: var(--text-faint);
		margin-top: 3px;
	}
	.presence {
		display: inline-flex;
		align-self: flex-start;
		align-items: center;
		gap: 6px;
		margin-top: 10px;
		padding: 3px 10px 3px 8px;
		border-radius: 999px;
		background: var(--surface-3, var(--accent-soft));
		color: var(--text-muted);
		font-size: 12px;
		font-weight: 600;
	}
	.presence.on {
		background: color-mix(in oklch, var(--ok) 16%, transparent);
		color: var(--ok);
	}
	.pdot {
		width: 7px;
		height: 7px;
		border-radius: 50%;
		background: var(--text-faint);
	}
	.presence.on .pdot {
		background: var(--ok);
		box-shadow: 0 0 0 3px color-mix(in oklch, var(--ok) 22%, transparent);
	}
	/* Last connection · added on: two labelled columns under a hairline. */
	.facts {
		display: grid;
		grid-template-columns: 1fr 1fr;
		gap: 10px;
		margin: 12px 0 0;
		padding-top: 12px;
		border-top: 1px solid var(--border);
	}
	.facts div {
		min-width: 0;
	}
	.facts dt {
		display: flex;
		align-items: center;
		gap: 5px;
		font-size: 11px;
		font-weight: 600;
		letter-spacing: 0.04em;
		text-transform: uppercase;
		color: var(--text-faint);
	}
	.facts dd {
		margin: 3px 0 0;
		font-size: 13px;
		font-weight: 600;
		color: var(--text);
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.connect {
		margin-top: 14px;
		justify-content: center;
		width: 100%;
	}
	.empty {
		text-align: center;
		color: var(--text-faint);
		padding: 40px 24px;
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 8px;
	}
	.empty .et {
		font-family: var(--font-display);
		font-size: 17px;
		color: var(--text);
	}
	.empty p {
		font-size: 13.5px;
		max-width: 40ch;
		line-height: 1.5;
		margin: 0;
	}
</style>
