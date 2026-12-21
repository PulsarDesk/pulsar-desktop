<script lang="ts">
	// The Connect screen's status badge ("Ready" / "Connecting…" / "Offline") plus its
	// connection-info popover, opened by hover or keyboard focus: the relay (address, health,
	// a round-trip sparkline with now / average / jitter / answered), how this device connects
	// (network mode, router port mapping, direct address), the data moved and the session
	// encryption. Reads the same shared poller as the gaming-mode relay pill
	// (`Couch/linkStats.svelte.ts`) and ONLY while open (1 s measuring reads), so an idle
	// Connect screen costs nothing.
	import { tick } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import { api } from '#lib/api.js';
	import { portal } from '#lib/portal.js';
	import { relayAuth } from '#lib/relayAuth.svelte.js';
	import { t, i18n } from '#lib/i18n.svelte.js';
	import type { Config } from '#lib/types.js';
	import { linkStats, useLinkStats, setLive, rttSummary, fmtBytes } from '../Couch/linkStats.svelte';

	type Props = {
		online: boolean;
		connecting: boolean;
		localIp: string;
		/** The node's bound UDP port (0 = offline). */
		nodePort: number;
	};
	let { online, connecting, localIp, nodePort }: Props = $props();

	const uid = $props.id();
	let open = $state(false);
	let badge: HTMLElement | undefined = $state();
	let pop: HTMLElement | undefined = $state();
	let pos = $state({ top: 0, right: 0, above: false, max: 600 });
	let config = $state<Config | null>(null);

	// Live reads only while the popover is open.
	$effect(() => {
		if (!open) return;
		const stop = useLinkStats();
		setLive(true);
		api
			.getConfig()
			.then((c) => (config = c))
			.catch(() => {});
		return () => {
			setLive(false);
			stop();
		};
	});

	type Level = 'ok' | 'warn' | 'bad';
	const link = $derived(linkStats.link);
	const samples = $derived((link?.rtt_ms ?? []).slice(-60));
	const rtt = $derived(rttSummary(samples));
	const answered = $derived(link && link.sent > 1 ? Math.min(100, Math.round((link.acked / link.sent) * 100)) : null);
	// Same thresholds as the gaming-mode relay pill.
	const level = $derived.by<Level>(() => {
		if (!online && !connecting) return 'bad';
		if (connecting || !link?.online) return 'warn';
		if (link.last_ack_ms == null || link.last_ack_ms > 25000) return 'warn';
		if ((rtt.avg ?? 0) > 150 || (answered ?? 100) < 80) return 'warn';
		return 'ok';
	});
	const status = $derived(
		level === 'bad'
			? t('couch.link.offline')
			: connecting
				? t('couch.link.connecting')
				: level === 'warn'
					? t('couch.net.weak')
					: t('couch.net.good')
	);

	const relayAddr = $derived(config?.use_local_relay ? t('home.info.localRelay') : linkStats.relay || config?.relay || '—');
	const mode = $derived(config?.network_mode ?? 'auto');
	const modeLabel = $derived(
		mode === 'p2p-only' ? t('settings.modeP2p') : mode === 'relay-only' ? t('settings.modeRelay') : t('settings.modeAuto')
	);
	const portMap = $derived(
		mode === 'relay-only'
			? t('home.info.portMapUnused')
			: (config?.port_mapping ?? true)
				? t('home.info.portMapOn')
				: t('home.info.portMapOff')
	);
	const direct = $derived(localIp ? `${localIp}${nodePort > 0 ? `:${nodePort}` : ''}` : '—');
	const heartbeat = $derived.by(() => {
		const a = link?.last_ack_ms;
		if (a == null || !link?.online) return '—';
		return a < 1500 ? t('home.info.justNow') : t('home.info.secsAgo', { n: Math.round(a / 1000) });
	});

	const bytes = (n: number) => fmtBytes(n, i18n.lang);
	const ms = (v: number | null) => (v == null ? '—' : `${v < 10 ? v.toFixed(1) : Math.round(v)} ms`);
	const pct = (v: number | null) =>
		v == null ? '—' : (v / 100).toLocaleString(i18n.lang, { style: 'percent', maximumFractionDigits: 0 });

	// Sparkline: scaled to the worst sample (at least 50 ms), line + soft area under it.
	const W = 300;
	const H = 44;
	const spark = $derived.by(() => {
		if (samples.length < 2) return null;
		const top = Math.max(50, ...samples) * 1.15;
		const step = W / (samples.length - 1);
		const pts = samples.map((v, i) => `${(i * step).toFixed(1)},${(H - (v / top) * H).toFixed(1)}`);
		const line = 'M' + pts.join(' L');
		return { line, area: `${line} L${W},${H} L0,${H} Z`, top, lastY: H - (samples[samples.length - 1] / top) * H };
	});

	// Fixed, portalled to <body>: below the badge, right-aligned to it, kept inside the
	// window (flips above when there's no room below).
	async function place() {
		if (!badge) return;
		const r = badge.getBoundingClientRect();
		const right = Math.max(8, window.innerWidth - r.right);
		const below = window.innerHeight - r.bottom - 16;
		pos = { top: r.bottom + 8, right, above: false, max: below };
		await tick();
		const h = pop?.scrollHeight ?? 0;
		// Too tall for below: flip above when that fits (or has more room); else it scrolls.
		const aboveRoom = r.top - 16;
		if (h > below && (h <= aboveRoom || aboveRoom > below)) {
			pos = { top: Math.max(8, r.top - 8 - Math.min(h, aboveRoom)), right, above: true, max: aboveRoom };
		}
	}

	let leaveTimer: ReturnType<typeof setTimeout> | undefined;
	function show() {
		clearTimeout(leaveTimer);
		if (open) return;
		open = true;
		place();
	}
	function hide() {
		clearTimeout(leaveTimer);
		leaveTimer = setTimeout(() => (open = false), 140);
	}
	function onKey(e: KeyboardEvent) {
		if (open && e.key === 'Escape') {
			e.stopPropagation();
			clearTimeout(leaveTimer);
			open = false;
		}
	}
	$effect(() => () => clearTimeout(leaveTimer));
</script>

<svelte:window onkeydown={onKey} onresize={() => open && place()} onscrollcapture={() => open && place()} />

<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<span
	bind:this={badge}
	class="badge rbadge"
	class:online
	class:pending={connecting && !online}
	class:off={!online && !connecting}
	tabindex="0"
	aria-describedby={open ? `${uid}-pop` : undefined}
	onmouseenter={show}
	onmouseleave={hide}
	onfocus={show}
	onblur={hide}
	role="status"
>
	<span class="dot"></span>
	{#if connecting}{t('status.connecting')}{:else if online}{t('home.ready')}{:else}{t('status.offline')}{/if}
</span>

{#if open}
	<div
		use:portal
		bind:this={pop}
		id="{uid}-pop"
		class="rpop"
		class:above={pos.above}
		role="tooltip"
		style:top="{pos.top}px"
		style:right="{pos.right}px"
		style:max-height="{pos.max}px"
		onmouseenter={show}
		onmouseleave={hide}
	>
		<div class="head">
			<span class="hic {level}"><Icon name="relay" size={18} /></span>
			<div class="ttl">
				<b>{t('couch.link.relay')}</b>
				<span class="sub mono selectable">{relayAddr}</span>
			</div>
			<span class="state {level}"><span class="sdot"></span>{status}</span>
		</div>

		<div class="chart">
			<div class="eyebrow"><Icon name="bolt" size={12} />{t('couch.link.relayRtt')}</div>
			{#if spark}
				<svg viewBox="0 0 {W} {H}" preserveAspectRatio="none" aria-hidden="true">
					<defs>
						<linearGradient id="{uid}-g" x1="0" y1="0" x2="0" y2="1">
							<stop offset="0" stop-color="var(--accent)" stop-opacity="0.28" />
							<stop offset="1" stop-color="var(--accent)" stop-opacity="0" />
						</linearGradient>
					</defs>
					<path d={spark.area} fill="url(#{uid}-g)" />
					<path class="line" d={spark.line} />
				</svg>
				<span class="scale mono">{Math.round(spark.top)} ms</span>
			{:else}
				<span class="wait">{online || connecting ? t('couch.link.measuring') : t('couch.link.offline')}</span>
			{/if}
		</div>
		<div class="nums">
			<span><b class="mono">{ms(rtt.now)}</b>{t('couch.link.now')}</span>
			<span><b class="mono">{ms(rtt.avg)}</b>{t('couch.link.avg')}</span>
			<span><b class="mono">{ms(rtt.jitter)}</b>{t('couch.link.jitter')}</span>
			<span><b class="mono">{pct(answered)}</b>{t('couch.link.answered')}</span>
		</div>

		<div class="eyebrow sec"><Icon name="globe" size={12} />{t('home.info.thisDevice')}</div>
		<dl class="kv">
			<dt>{t('home.info.mode')}</dt>
			<dd>{modeLabel}</dd>
			<dt>{t('home.info.portMap')}</dt>
			<dd>{portMap}</dd>
			<dt>{t('home.info.direct')}</dt>
			<dd class="mono selectable">{direct}</dd>
			<dt>{t('home.info.heartbeat')}</dt>
			<dd class:mono={link?.last_ack_ms != null && link.last_ack_ms >= 1500}>{heartbeat}</dd>
		</dl>

		<div class="eyebrow sec"><Icon name="download" size={12} />{t('home.info.data')}<span class="since">{t('home.info.since')}</span></div>
		<dl class="kv">
			<dt>{t('home.info.viaRelay')}</dt>
			<dd class="mono">↓ {bytes(link?.relay_rx ?? 0)} · ↑ {bytes(link?.relay_tx ?? 0)}</dd>
			<dt>{t('home.info.allTraffic')}</dt>
			<dd class="mono">↓ {bytes(link?.rx ?? 0)} · ↑ {bytes(link?.tx ?? 0)}</dd>
		</dl>

		<div class="pq">
			<Icon name="shield" size={16} />
			<div>
				<b>{t('home.info.pq')}</b>
				<span class="mono">ML-KEM-1024 + ML-DSA-87</span>
				<span class="pqd">{relayAuth.e2eRequired ? t('home.info.pqDescForced') : t('home.info.pqDesc')}</span>
			</div>
		</div>
	</div>
{/if}

<style>
	.rbadge {
		cursor: default;
		outline: none;
		transition: box-shadow var(--dur) var(--ease);
	}
	.rbadge:focus-visible {
		box-shadow: 0 0 0 3px var(--accent-ring);
	}

	.rpop {
		position: fixed;
		z-index: 80;
		width: min(340px, calc(100vw - 16px));
		overflow: auto;
		overscroll-behavior: contain;
		padding: 14px;
		background: var(--surface);
		color: var(--text);
		border: 1px solid var(--border);
		border-radius: var(--r-lg);
		box-shadow: var(--shadow-lg);
		font-size: 12.5px;
		transform-origin: top right;
		animation: rpop-in 130ms var(--ease) both;
	}
	.rpop.above {
		transform-origin: bottom right;
	}
	@keyframes rpop-in {
		from {
			opacity: 0;
			scale: 0.97;
			translate: 0 -4px;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.rpop {
			animation: none;
		}
	}

	.head {
		display: flex;
		align-items: center;
		gap: 10px;
	}
	.hic {
		display: grid;
		place-items: center;
		width: 34px;
		height: 34px;
		flex: none;
		border-radius: var(--r-md);
		background: var(--ok-soft);
		color: var(--ok);
	}
	.hic.warn {
		background: var(--warn-soft);
		color: var(--warn);
	}
	.hic.bad {
		background: var(--surface-3);
		color: var(--text-faint);
	}
	.ttl {
		display: flex;
		flex-direction: column;
		min-width: 0;
		flex: 1;
	}
	.ttl b {
		font-size: 14px;
	}
	.sub {
		font-size: 11.5px;
		color: var(--text-muted);
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.state {
		display: inline-flex;
		align-items: center;
		gap: 5px;
		font-size: 11.5px;
		font-weight: 600;
		padding: 3px 9px;
		border-radius: var(--r-pill);
		background: var(--ok-soft);
		color: var(--ok);
		flex: none;
	}
	.state.warn {
		background: var(--warn-soft);
		color: var(--warn);
	}
	.state.bad {
		background: var(--surface-3);
		color: var(--text-faint);
	}
	.sdot {
		width: 6px;
		height: 6px;
		border-radius: 50%;
		background: currentColor;
	}

	.eyebrow {
		display: flex;
		align-items: center;
		gap: 6px;
		font-size: 10.5px;
		font-weight: 600;
		letter-spacing: 0.09em;
		text-transform: uppercase;
		color: var(--text-faint);
	}
	.eyebrow.sec {
		margin-top: 12px;
		padding-top: 10px;
		border-top: 1px solid var(--border);
	}

	.chart {
		position: relative;
		margin-top: 12px;
		padding: 9px 12px 7px;
		border-radius: var(--r-md);
		background: var(--surface-2);
		border: 1px solid var(--border);
	}
	.chart svg {
		display: block;
		width: 100%;
		height: 44px;
		margin-top: 6px;
		overflow: visible;
	}
	.chart .line {
		fill: none;
		stroke: var(--accent);
		stroke-width: 1.75;
		stroke-linejoin: round;
		stroke-linecap: round;
		vector-effect: non-scaling-stroke;
	}
	.scale {
		position: absolute;
		top: 9px;
		right: 12px;
		font-size: 10.5px;
		color: var(--text-faint);
	}
	.wait {
		display: grid;
		place-items: center;
		height: 44px;
		margin-top: 6px;
		color: var(--text-faint);
	}
	.nums {
		display: grid;
		grid-template-columns: repeat(4, minmax(0, 1fr));
		gap: 6px;
		margin-top: 10px;
	}
	.nums span {
		display: flex;
		flex-direction: column;
		gap: 2px;
		font-size: 11px;
		color: var(--text-faint);
	}
	.nums b {
		font-size: 13px;
		font-weight: 600;
		color: var(--text);
	}

	.kv {
		display: grid;
		grid-template-columns: auto minmax(0, 1fr);
		gap: 5px 14px;
		margin: 8px 0 0;
	}
	.kv dt {
		color: var(--text-muted);
	}
	.kv dd {
		margin: 0;
		text-align: right;
		font-weight: 600;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}

	.pq {
		display: flex;
		align-items: flex-start;
		gap: 10px;
		margin-top: 12px;
		padding: 9px 12px;
		border-radius: var(--r-md);
		background: var(--accent-soft);
		color: var(--accent-ink);
	}
	.pq > :global(svg) {
		flex: none;
		margin-top: 1px;
	}
	.pq div {
		display: flex;
		flex-direction: column;
		gap: 2px;
		min-width: 0;
	}
	.pq b {
		font-size: 12.5px;
	}
	.pq .mono {
		font-size: 11px;
		font-weight: 600;
		opacity: 0.85;
	}
	.since {
		margin-left: auto;
		font-weight: 500;
		letter-spacing: 0;
		text-transform: none;
	}
	.pqd {
		font-size: 11.5px;
		line-height: 1.4;
		color: var(--text-muted);
	}
</style>
