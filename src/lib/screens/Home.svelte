<script lang="ts">
	import { onMount } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import { historyPeers, removeFromHistory, fmtPeerId, normalizeId, addPeer, isSaved } from '#lib/peers.svelte.js';
	import { isLive } from '#lib/presence.svelte.js';
	import { api, onNodePort } from '#lib/api.js';
	import { t } from '#lib/i18n.svelte.js';
	import { canConnectTarget, fmtTarget, guardIdSpaces, reformatInput } from '#lib/connectTarget.js';
	import SelfCard from './Home/SelfCard.svelte';
	import LanDevices from './Home/LanDevices.svelte';

	type Target = { name: string; id: string };
	type Props = {
		selfId: string;
		selfPw?: string;
		online?: boolean;
		connecting?: boolean;
		/** Host's unattended-access toggle — no one-time password is issued when ON. */
		unattended?: boolean;
		/** The one-time password is switched off (Settings → Security): none is issued. */
		otpOff?: boolean;
		hostSessions: { sid: number; peer: string; since: number }[];
		/** Peer map-key → the client's own device id (pushed via DataMsg::PeerId). */
		hostClientIds?: Record<string, string>;
		/** Peer map-key → the client's pushed display name. */
		hostNames?: Record<string, string>;
		activity: string[];
		debug?: boolean;
		/** Connect-only variant (used inside a split pane): hides the device-global "share
		 * your own id / Allow this device" half (SelfCard) + the page header, so the pane
		 * focuses purely on connecting OUT to a remote device. Same components/styling. */
		connectOnly?: boolean;
		/** Host-only variant (`pulsar --host-only`): only the SelfCard (this device's ID,
		 * password and connected clients) — no connect form, recents or LAN devices. */
		hostOnly?: boolean;
		onRefreshPw?: () => void;
		/** Kick a connected session by its session id. */
		onDisconnect?: (sid: number) => void;
		onConnect: (t: Target, m?: 'remote' | 'game', gameId?: string) => void;
	};
	let {
		selfId,
		selfPw = '',
		online = false,
		connecting = false,
		unattended = false,
		otpOff = false,
		hostSessions,
		hostClientIds = {},
		hostNames = {},
		activity,
		debug = false,
		connectOnly = false,
		hostOnly = false,
		onRefreshPw = () => {},
		onDisconnect = () => {},
		onConnect
	}: Props = $props();

	let showAllHistory = $state(false);
	const allHistory = $derived(historyPeers());
	const recents = $derived(showAllHistory ? allHistory : allHistory.slice(0, 6));

	// Local IP + the node's ACTUAL bound port (direct-connect target "ip:port").
	// Snapshot at mount for late opens; the node-port event keeps it live across
	// go_online rebinds (e.g. after a Settings port change → reconnect).
	let localIp = $state('');
	let nodePort = $state(0);
	// LAN-discovered device keys (normalized ids + addresses), polled so the recents list
	// can show which saved peers are reachable RIGHT NOW (a green dot). A peer neither on this
	// LAN nor in a live session reads as "unknown", not offline — see presence.svelte.ts.
	let lanKeys = $state<Set<string>>(new Set());
	const isOnline = (id: string) => lanKeys.has(normalizeId(id)) || lanKeys.has(id) || isLive(id);
	onMount(() => {
		api.localIp().then((ip) => (localIp = ip)).catch(() => {});
		api.nodePort().then((p) => (nodePort = p)).catch(() => {});
		const refreshLan = () =>
			api.lanDevices().then((list) => {
				const s = new Set<string>();
				for (const d of list) {
					if (d.id) s.add(normalizeId(d.id));
					if (d.addr) {
						s.add(d.addr);
						s.add(d.addr.split(':')[0]);
					}
				}
				lanKeys = s;
			}).catch(() => {});
		refreshLan();
		const lanTimer = setInterval(refreshLan, 4000);
		let off: (() => void) | undefined;
		let dead = false;
		onNodePort((p) => (nodePort = p)).then((o) => {
			// If Home unmounted before listen() resolved, unlisten right away —
			// otherwise this late registration would leak past the cleanup below.
			if (dead) o();
			else off = o;
		});
		return () => {
			dead = true;
			clearInterval(lanTimer);
			off?.();
		};
	});

	let target = $state('');

	function setTarget(v: string) {
		target = fmtTarget(v);
	}
	const canConnect = $derived(canConnectTarget(target));

	function go() {
		// No password up front — startConnect prompts via a popup if the host asks. No
		// mode argument: the shell's default connect mode is remote (gaming streaming has
		// its own screen now), so a plain connect here is always remote desktop.
		if (canConnect) onConnect({ name: t('home.remoteDevice'), id: fmtTarget(target) });
	}
	// "5 min ago" for a recent's last connection.
	function ago(ms: number): string {
		const m = Math.floor((Date.now() - ms) / 60000);
		if (m < 1) return t('devices.justNow');
		if (m < 60) return t('devices.minAgo', { n: m });
		const h = Math.floor(m / 60);
		if (h < 24) return t('devices.hourAgo', { n: h });
		return t('devices.dayAgo', { n: Math.floor(h / 24) });
	}

	function initials(name: string) {
		return name
			.split(' ')
			.map((w) => w[0])
			.slice(0, 2)
			.join('')
			.toUpperCase();
	}
</script>

{#if !hostOnly}
	<!-- Connect: the screen's main action, a wide bar on top. -->
	<section class="connect" class:compact={connectOnly}>
		<span class="eyebrow"><Icon name="connect" size={14} />{t('home.connectRemote')}</span>
		{#if !connectOnly}<h1>{t('home.title')}</h1>{/if}
		<div class="bar">
			<div class="idfield">
				<Icon name="devices" size={20} />
				<input
					value={target}
					oninput={(e) => (target = reformatInput(e.currentTarget))}
					onkeydown={(e) => (e.key === 'Enter' ? go() : guardIdSpaces(e))}
					placeholder="000 000 000"
					aria-label={t('home.targetAria')}
					spellcheck="false"
					autocomplete="off"
				/>
			</div>
			<button class="btn btn-primary go" disabled={!canConnect} onclick={go}>
				<Icon name="connect" size={18} />{t('home.connect')}
			</button>
		</div>
		<p class="hint">{t('home.idOrIp')}</p>
	</section>
{/if}

<div class="stack">
	{#if !connectOnly}
		<SelfCard
			{selfId}
			{selfPw}
			{online}
			{unattended}
			{otpOff}
			{connecting}
			{hostSessions}
			{hostClientIds}
			{hostNames}
			{activity}
			{debug}
			{localIp}
			{nodePort}
			{onRefreshPw}
			{onDisconnect}
		/>
	{/if}

	{#if !hostOnly}
		<LanDevices {onConnect} />
	{/if}

	{#if !hostOnly}
		<section class="card recents">
			<div class="rhead">
				<span class="rlab"><Icon name="refresh" size={14} />{t('home.recents')}</span>
				{#if allHistory.length > 6}
					<button type="button" class="more" onclick={() => (showAllHistory = !showAllHistory)}>
						{showAllHistory ? t('home.showLess') : t('home.seeAll')}
					</button>
				{/if}
			</div>
			{#if recents.length === 0}
				<div class="empty">{t('home.noRecents')}</div>
			{:else}
				<div class="rgrid">
					{#each recents as r (r.id)}
						{@const on = isOnline(r.id)}
						<article class="rcard" class:on>
							<button class="rmain" onclick={() => onConnect({ name: r.name, id: r.id })}>
								<span class="ravatar">
									{#if r.avatar}<img src={r.avatar} alt="" />{:else}{initials(r.name)}{/if}
									<span class="rdot" class:on title={on ? t('home.online') : t('home.unknown')}></span>
								</span>
								<span class="rmeta">
									<span class="rname">{r.name}</span>
									<span class="rsub">
										<span class="rid mono">{fmtPeerId(r.id)}</span>
										{#if r.lastConnected}<span class="rwhen">{ago(r.lastConnected)}</span>{/if}
									</span>
								</span>
							</button>
							<div class="racts">
								{#if !isSaved(r.id)}
									<!-- Save to the address book (Devices) — hidden once it's saved. -->
									<button class="ric save" title={t('home.saveRecent')} aria-label={t('home.saveRecent')} onclick={() => addPeer(r.name, r.id)}>
										<Icon name="star" size={14} />
									</button>
								{/if}
								<button class="ric" title={t('home.removeRecent')} aria-label={t('home.removeRecent')} onclick={() => removeFromHistory(r.id)}>
									<Icon name="x" size={14} />
								</button>
								<button class="btn btn-primary rgo" aria-label={`${t('home.connect')}: ${r.name}`} onclick={() => onConnect({ name: r.name, id: r.id })}>
									{t('home.connect')}
								</button>
							</div>
						</article>
					{/each}
				</div>
			{/if}
		</section>
	{/if}
</div>

<style>
	/* ---- connect bar ---- */
	.connect {
		position: relative;
		overflow: hidden;
		padding: 26px 28px 22px;
		margin-bottom: 18px;
		border: 1px solid var(--border);
		border-radius: var(--r-lg);
		background:
			radial-gradient(90% 180% at 100% 0%, var(--accent-soft), transparent 55%),
			radial-gradient(70% 140% at 0% 100%, var(--accent-soft), transparent 60%),
			var(--surface);
	}
	.connect.compact {
		padding: 20px;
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
	.bar {
		display: flex;
		gap: 10px;
		margin-top: 16px;
	}
	.idfield {
		flex: 1;
		min-width: 0;
		display: flex;
		align-items: center;
		gap: 12px;
		height: 56px;
		padding: 0 18px;
		border: 1.5px solid var(--border-strong);
		border-radius: 16px;
		background: var(--bg, var(--surface));
		color: var(--text-faint);
		transition:
			border-color 120ms var(--ease),
			box-shadow 120ms var(--ease);
	}
	.idfield:focus-within {
		border-color: var(--accent);
		box-shadow: 0 0 0 4px var(--accent-ring, var(--accent-soft));
	}
	.idfield input {
		flex: 1;
		min-width: 0;
		border: none;
		outline: none;
		background: none;
		color: var(--text);
		font-family: var(--font-mono);
		font-size: 22px;
		letter-spacing: 0.08em;
	}
	.go {
		height: 56px;
		padding: 0 26px;
		border-radius: 16px;
		font-size: 15px;
		justify-content: center;
	}
	.hint {
		margin: 9px 2px 0;
		font-size: 12px;
		color: var(--text-faint);
	}

	/* ---- this device + recents ---- */
	.stack {
		display: flex;
		flex-direction: column;
		gap: 18px;
	}
	.recents {
		display: flex;
		flex-direction: column;
	}
	.rhead {
		display: flex;
		align-items: center;
		margin-bottom: 12px;
	}
	.rlab {
		display: inline-flex;
		align-items: center;
		gap: 7px;
		font-size: 12px;
		font-weight: 600;
		color: var(--text-muted);
		text-transform: uppercase;
		letter-spacing: 0.07em;
	}
	.more {
		margin-left: auto;
		background: none;
		border: none;
		color: var(--accent-ink);
		font: inherit;
		font-size: 12px;
		cursor: pointer;
	}
	.empty {
		font-size: 12.5px;
		color: var(--text-faint);
		line-height: 1.5;
		padding: 14px;
		border: 1px dashed var(--border);
		border-radius: var(--r-sm);
	}
	.rgrid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(300px, 1fr));
		gap: 10px;
	}
	/* Same card as "On your network" (LanDevices.svelte). */
	.rcard {
		display: flex;
		align-items: center;
		gap: 8px;
		padding: 12px 12px 12px 14px;
		border: 1px solid var(--border);
		border-radius: 14px;
		background: var(--surface);
		transition:
			border-color 140ms var(--ease),
			box-shadow 140ms var(--ease),
			transform 140ms var(--ease);
	}
	.rcard:hover {
		border-color: var(--border-strong);
		box-shadow: 0 8px 20px rgb(0 0 0 / 0.12);
		transform: translateY(-1px);
	}
	.rmain {
		flex: 1;
		min-width: 0;
		display: flex;
		align-items: center;
		gap: 12px;
		padding: 0;
		border: none;
		background: none;
		color: var(--text);
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	.ravatar {
		position: relative;
		width: 42px;
		height: 42px;
		border-radius: 12px;
		background: var(--accent-soft);
		color: var(--accent-fg);
		display: grid;
		place-items: center;
		font-weight: 700;
		font-size: 14px;
		font-family: var(--font-display);
		flex: none;
	}
	.ravatar img {
		width: 100%;
		height: 100%;
		object-fit: cover;
		border-radius: 12px;
	}
	.rdot {
		position: absolute;
		right: -3px;
		bottom: -3px;
		width: 12px;
		height: 12px;
		border-radius: 50%;
		background: var(--text-faint);
		border: 2.5px solid var(--surface);
	}
	.rdot.on {
		background: var(--ok);
	}
	.rmeta {
		display: flex;
		flex-direction: column;
		min-width: 0;
	}
	.rname {
		font-size: 14px;
		font-weight: 600;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.rsub {
		display: flex;
		align-items: center;
		gap: 6px;
		margin-top: 3px;
		font-size: 11.5px;
		color: var(--text-faint);
		white-space: nowrap;
		overflow: hidden;
	}
	.rid {
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.rwhen {
		flex: none;
		padding: 0 6px;
		border-radius: 6px;
		background: var(--surface-3, var(--accent-soft));
		color: var(--text-muted);
		font-size: 10.5px;
		font-weight: 600;
	}
	.racts {
		display: flex;
		align-items: center;
		gap: 4px;
		flex: none;
	}
	.ric {
		width: 30px;
		height: 30px;
		border: none;
		border-radius: 9px;
		background: transparent;
		color: var(--text-faint);
		cursor: pointer;
		display: grid;
		place-items: center;
		opacity: 0;
		transition: opacity 120ms var(--ease);
	}
	.rcard:hover .ric,
	.ric:focus-visible {
		opacity: 1;
	}
	.ric:hover {
		background: var(--surface-3, var(--accent-soft));
		color: var(--text);
	}
	.ric.save:hover {
		color: var(--warn);
	}
	.rgo {
		padding: 7px 14px;
		font-size: 13px;
		border-radius: 999px;
	}
	@media (prefers-reduced-motion: reduce) {
		.rcard {
			transition: none;
		}
	}
</style>
