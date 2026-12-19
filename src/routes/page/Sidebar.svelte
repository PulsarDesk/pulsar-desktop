<script lang="ts">
	import PulsarMark from '#lib/PulsarMark.svelte';
	import Icon from '#lib/Icon.svelte';
	import { api } from '#lib/api.js';
	import { t } from '#lib/i18n.svelte.js';

	type View = 'home' | 'devices' | 'gaming' | 'settings';
	type Props = {
		nav: { id: View; icon: string }[];
		view: View;
		online: boolean;
		connecting: boolean;
		connError: string;
		/** Active inbound (host) connections — shown as a badge on "Connections". */
		hostCount?: number;
		onView: (v: View) => void;
		onGoOnline: () => void;
	};
	let { nav, view, online, connecting, connError, hostCount = 0, onView, onGoOnline }: Props = $props();

	// The identity chip: the OS account image (or wallpaper, per avatar_mode) and
	// the OS user's display name replace the static "Sen" / "Bu cihaz" labels.
	// Loaded once — both only change outside the app. Failures (browser mock,
	// anonymous mode, no image) keep the textual fallbacks.
	let avatarUrl = $state('');
	let userName = $state('');
	api.selfAvatar()
		.then((u) => (avatarUrl = u ?? ''))
		.catch(() => {});
	api.deviceUserName()
		.then((n) => (userName = n ?? ''))
		.catch(() => {});
</script>

<aside class="sidebar">
	<div class="brand">
		<span class="brandmark"><PulsarMark size={22} /></span>
		<span class="nm">Pulsar</span>
	</div>
	<nav class="nav">
		{#each nav as n (n.id)}
			<button
				class="navlink"
				class:on={view === n.id}
				aria-current={view === n.id ? 'page' : undefined}
				onclick={() => onView(n.id)}
			>
				<span class="nicon"><Icon name={n.icon} size={17} /></span>
				<span class="nlabel">{t('nav.' + n.id)}</span>
			</button>
		{/each}
		{#if online}
			<!-- Reveal/focus the dedicated connections window (it auto-opens on a new
			     connection — forward for remote, hidden for game — this re-surfaces it). -->
			<div class="navsep" aria-hidden="true"></div>
			<button class="navlink" onclick={() => api.showConnections().catch(() => {})}>
				<span class="nicon"><Icon name="devices" size={17} /></span>
				<span class="nlabel">{t('host.connectionsBtn')}</span>
				{#if hostCount > 0}
					<span class="navbadge">{hostCount}</span>
				{/if}
			</button>
		{/if}
	</nav>
	<div class="sidefoot">
		<div class="me" class:off={!online} class:busy={connecting}>
			<div class="meavatar">
				<div class="meimg">
					{#if avatarUrl}<img src={avatarUrl} alt={t('sidebar.me')} />{:else}{t('sidebar.me')}{/if}
				</div>
				<span class="presence" aria-hidden="true"></span>
			</div>
			<div class="meinfo">
				<div class="mename">{userName || t('sidebar.thisDevice')}</div>
				<div class="mestatus" class:off={!online}>
					{#if connecting}{t('status.connecting')}{:else if online}{t('status.online')}{:else}{t('status.offline')}{/if}
				</div>
			</div>
		</div>
		{#if !online && !connecting}
			<button class="reconnect" onclick={onGoOnline} title={connError}>
				<Icon name="refresh" size={14} />{t('status.goOnline')}
			</button>
			{#if connError}<div class="connerr" title={connError}>{t('status.netError')}</div>{/if}
		{/if}
	</div>
</aside>

<style>
	.sidebar {
		width: 228px;
		flex: none;
		background: var(--frame);
		display: flex;
		flex-direction: column;
		padding: 12px 12px 14px;
	}
	.brand {
		display: flex;
		align-items: center;
		gap: 10px;
		padding: 6px 8px 18px;
	}
	/* The mark on a small raised tile, like the app icon. */
	.brandmark {
		width: 34px;
		height: 34px;
		flex: none;
		display: grid;
		place-items: center;
		border-radius: 11px;
		background:
			radial-gradient(120% 120% at 0% 0%, var(--accent-soft), transparent 70%),
			var(--surface);
		border: 1px solid var(--border);
		box-shadow: var(--shadow-xs);
	}
	.brand .nm {
		font-family: var(--font-display);
		font-weight: 600;
		font-size: 18px;
		letter-spacing: -0.03em;
	}
	.nav {
		display: flex;
		flex-direction: column;
		gap: 2px;
	}
	.navlink {
		position: relative;
		display: flex;
		align-items: center;
		gap: 11px;
		padding: 6px 10px 6px 6px;
		border: 1px solid transparent;
		border-radius: var(--r);
		cursor: pointer;
		text-align: left;
		font-family: var(--font-sans);
		font-size: 14px;
		font-weight: 500;
		color: var(--text-muted);
		background: transparent;
		transition:
			background 140ms var(--ease),
			border-color 140ms var(--ease),
			color 140ms var(--ease),
			box-shadow 140ms var(--ease);
	}
	.nicon {
		width: 30px;
		height: 30px;
		flex: none;
		display: grid;
		place-items: center;
		border-radius: 9px;
		color: var(--text-faint);
		transition:
			background 140ms var(--ease),
			color 140ms var(--ease);
	}
	.nlabel {
		min-width: 0;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.navlink:hover {
		color: var(--text);
		background: color-mix(in oklch, var(--surface-3) 70%, transparent);
	}
	.navlink:hover .nicon {
		color: var(--text-muted);
	}
	/* Active: a raised card on the frame, its icon on an accent tile, and a short accent bar
	   on the frame's edge. */
	.navlink.on {
		font-weight: 600;
		color: var(--text);
		background: var(--surface);
		border-color: var(--border);
		box-shadow: var(--shadow-xs);
	}
	.navlink.on .nicon {
		background: var(--accent-soft);
		color: var(--accent-fg);
	}
	.navlink.on::before {
		content: '';
		position: absolute;
		left: -12px;
		top: 50%;
		width: 3px;
		height: 18px;
		margin-top: -9px;
		border-radius: 0 3px 3px 0;
		background: var(--accent);
	}
	.navsep {
		height: 1px;
		margin: 8px 10px;
		background: var(--border);
	}
	/* live-connection count pill on "Connections" (only rendered when ≥1) */
	.navbadge {
		margin-left: auto;
		min-width: 20px;
		height: 20px;
		padding: 0 6px;
		border-radius: var(--r-pill, 999px);
		background: var(--accent);
		color: var(--text-on-accent);
		font-size: 11px;
		font-weight: 700;
		font-variant-numeric: tabular-nums;
		display: grid;
		place-items: center;
		box-shadow: 0 0 0 3px color-mix(in oklch, var(--accent) 18%, transparent);
	}
	.sidefoot {
		margin-top: auto;
		display: flex;
		flex-direction: column;
		gap: 8px;
	}
	/* Identity card: who this device is and whether it is reachable. */
	.me {
		display: flex;
		align-items: center;
		gap: 10px;
		padding: 9px 10px;
		border: 1px solid var(--border);
		border-radius: var(--r);
		background: var(--surface);
		box-shadow: var(--shadow-xs);
	}
	.meavatar {
		position: relative;
		flex: none;
	}
	.meimg {
		width: 34px;
		height: 34px;
		border-radius: 10px;
		background: var(--accent-soft);
		color: var(--accent-fg);
		display: grid;
		place-items: center;
		font-weight: 700;
		font-size: 11px;
		font-family: var(--font-display);
		/* the account-image variant must stay inside the rounded chip */
		overflow: hidden;
	}
	.meimg img {
		width: 100%;
		height: 100%;
		object-fit: cover;
		display: block;
	}
	/* Presence dot on the avatar's corner, ringed in the card colour. */
	.presence {
		position: absolute;
		right: -3px;
		bottom: -3px;
		width: 11px;
		height: 11px;
		border-radius: 50%;
		background: var(--ok);
		border: 2.5px solid var(--surface);
	}
	.me.off .presence {
		background: var(--border-strong);
	}
	.me.busy .presence {
		background: var(--warn);
		animation: me-pulse 1.4s ease-in-out infinite;
	}
	@keyframes me-pulse {
		50% {
			opacity: 0.4;
		}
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
		margin-top: 1px;
		font-size: 11.5px;
		color: var(--ok);
	}
	.mestatus.off {
		color: var(--text-faint);
	}
	.reconnect {
		display: flex;
		align-items: center;
		justify-content: center;
		gap: 7px;
		font-size: 12.5px;
		font-weight: 600;
		color: var(--accent-ink);
		background: var(--accent-soft);
		border: 1px solid var(--accent-soft-2);
		border-radius: var(--r-pill);
		padding: 7px 12px;
		cursor: pointer;
		transition: background 140ms var(--ease);
	}
	.reconnect:hover {
		background: var(--accent-soft-2);
	}
	.connerr {
		padding: 0 6px;
		font-size: 11px;
		color: var(--danger-text);
		line-height: 1.35;
		word-break: break-word;
	}
	@media (prefers-reduced-motion: reduce) {
		.navlink,
		.nicon,
		.reconnect {
			transition: none;
		}
		.me.busy .presence {
			animation: none;
		}
	}
</style>
