<script lang="ts">
	// The couch's two connection indicators (top bar), each a pill with a status dot that
	// opens a panel on hover or when the pad lands on it. Both panels share one layout:
	// title + status, the details, a live round-trip graph with now / average / jitter / loss,
	// and download | upload side by side (rate now, total since start).
	// - `net`: how this computer is online — the adapter (USB?), link speed, on Wi-Fi the
	//   generation / band / channel / signal; the graph is the round trip to the ROUTER (the
	//   local link's own latency); traffic = everything Pulsar moved (direct + relayed).
	// - `relay`: the relay link — its address; the graph is heartbeat round trips (a measuring
	//   heartbeat a second while open); traffic = only what went through the relay.
	import { onDestroy } from 'svelte';
	import type { Action } from 'svelte/action';
	import Icon from '#lib/Icon.svelte';
	import { t, i18n } from '#lib/i18n.svelte.js';
	import { linkStats, useLinkStats, setLive, rttSummary, fmtBytes, fmtRate, fmtLink } from './linkStats.svelte';

	type Props = {
		kind: 'net' | 'relay';
		navItem: Action<HTMLElement>;
		/** The app's online state (the shell's): connecting counts as yellow. */
		online: boolean;
		connecting: boolean;
	};
	let { kind, navItem, online, connecting }: Props = $props();

	const stop = useLinkStats();
	let open = $state(false);
	$effect(() => {
		if (!open) return;
		setLive(true);
		return () => setLive(false);
	});
	onDestroy(stop);

	type Level = 'ok' | 'warn' | 'bad';

	// --- relay
	const link = $derived(linkStats.link);
	const relayRtt = $derived(rttSummary(link?.rtt_ms ?? []));
	const answered = $derived(link && link.sent > 1 ? Math.min(100, Math.round((link.acked / link.sent) * 100)) : null);
	const relayLevel = $derived.by<Level>(() => {
		if (!online && !connecting) return 'bad';
		if (connecting || !link?.online) return 'warn';
		if (link.last_ack_ms == null || link.last_ack_ms > 25000) return 'warn';
		if ((relayRtt.avg ?? 0) > 150 || (answered ?? 100) < 80) return 'warn';
		return 'ok';
	});
	const relayStatus = $derived(
		relayLevel === 'bad'
			? t('couch.link.offline')
			: connecting
				? t('couch.link.connecting')
				: relayLevel === 'warn'
					? t('couch.net.weak')
					: t('couch.net.good')
	);

	// --- network
	const net = $derived(linkStats.net);
	const detail = $derived(linkStats.detail);
	const wifi = $derived(detail?.wifi ?? null);
	const gwRtt = $derived(rttSummary(linkStats.gw));
	const netLevel = $derived.by<Level>(() => {
		if (net === 'unknown' && !detail) return 'warn';
		const got = linkStats.gw.filter((v) => v != null).length;
		if (linkStats.gw.length >= 3 && got === 0) return 'bad';
		if ((gwRtt.loss ?? 0) > 20 || (gwRtt.avg ?? 0) > 60) return 'bad';
		if ((gwRtt.loss ?? 0) > 3 || (gwRtt.avg ?? 0) > 20 || (gwRtt.jitter ?? 0) > 15) return 'warn';
		if (wifi?.signal != null && wifi.signal < 40) return 'warn';
		return 'ok';
	});
	const netStatus = $derived(
		netLevel === 'bad' ? t('couch.net.bad') : netLevel === 'warn' ? t('couch.net.weak') : t('couch.net.good')
	);
	const wifiBarsLit = $derived.by(() => {
		const sig = wifi?.signal;
		if (sig == null) return 3;
		return sig >= 70 ? 3 : sig >= 45 ? 2 : sig >= 20 ? 1 : 0;
	});
	const netIcon = $derived(net === 'wired' ? 'ethernet' : net === 'mobile' ? 'phone' : net === 'wifi' ? 'wifi' : 'globe');
	/** "Wi-Fi 6E" / "Wi-Fi 7" / "Wi-Fi" / "Cable" / … */
	const netTitle = $derived.by(() => {
		if (net !== 'wifi') return t('couch.netShort.' + net);
		const g = wifi?.gen;
		if (!g) return 'Wi-Fi';
		return `Wi-Fi ${g}${g === 6 && wifi?.band === '6' ? 'E' : ''}`;
	});
	/** Small facts under the title. */
	const netChips = $derived.by(() => {
		const c: string[] = [];
		if (wifi?.band) c.push(`${wifi.band.replace('.', i18n.lang === 'en' ? '.' : ',')} GHz`);
		if (wifi?.channel != null) c.push(t('couch.net.channel', { n: wifi.channel }));
		if (wifi?.signal != null) c.push(t('couch.net.signal', { n: wifi.signal }));
		const speed = wifi?.rx_mbps ?? detail?.link_mbps;
		if (speed) c.push(fmtLink(speed, i18n.lang));
		if (detail?.usb) c.push('USB');
		return c;
	});

	const bytes = (n: number) => fmtBytes(n, i18n.lang);
	const rate = (n: number) => fmtRate(n, i18n.lang);
	const ms = (v: number | null) => (v == null ? '—' : `${v < 10 ? v.toFixed(1) : Math.round(v)} ms`);
	const pct = (v: number | null) => (v == null ? '—' : (v / 100).toLocaleString(i18n.lang, { style: 'percent', maximumFractionDigits: 0 }));

	// The graph: the samples, scaled to the worst (at least `floor` ms); a lost sample breaks
	// the line and marks the bottom.
	const W = 300;
	const H = 64;
	function graphOf(s: (number | null)[], floor: number) {
		const got = s.filter((v): v is number => v != null);
		if (got.length < 2) return null;
		const top = Math.max(floor, ...got) * 1.15;
		const step = W / Math.max(1, s.length - 1);
		let line = '';
		let pen = false;
		const lost: number[] = [];
		s.forEach((v, i) => {
			const x = i * step;
			if (v == null) {
				pen = false;
				lost.push(x);
				return;
			}
			const y = H - (v / top) * H;
			line += `${pen ? 'L' : 'M'}${x.toFixed(1)},${y.toFixed(1)} `;
			pen = true;
		});
		return { line, top, lost };
	}
	const graph = $derived(kind === 'net' ? graphOf(linkStats.gw, 20) : graphOf(link?.rtt_ms ?? [], 50));

	const level = $derived(kind === 'net' ? netLevel : relayLevel);
	const rtt = $derived(kind === 'net' ? gwRtt : relayRtt);
	const down = $derived(kind === 'net' ? { now: linkStats.rate.rx, total: link?.rx ?? 0 } : { now: linkStats.rate.relay_rx, total: link?.relay_rx ?? 0 });
	const up = $derived(kind === 'net' ? { now: linkStats.rate.tx, total: link?.tx ?? 0 } : { now: linkStats.rate.relay_tx, total: link?.relay_tx ?? 0 });

	let leaveTimer: ReturnType<typeof setTimeout> | undefined;
	const show = () => {
		clearTimeout(leaveTimer);
		open = true;
	};
	const hide = () => {
		clearTimeout(leaveTimer);
		leaveTimer = setTimeout(() => (open = false), 120);
	};
</script>

<!-- Wi-Fi arcs lit by the signal (the router's distance): 3 / 2 / 1 / 0; unknown = all. -->
{#snippet wifiBars(size: number)}
	<svg class="wbars" viewBox="0 0 24 24" width={size} height={size} fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
		<path class:dim={wifiBarsLit < 3} d="M1.5 9a15 15 0 0121 0" />
		<path class:dim={wifiBarsLit < 2} d="M5 12.5a10 10 0 0114 0" />
		<path class:dim={wifiBarsLit < 1} d="M8.5 16a5 5 0 017 0" />
		<path d="M12 19.5h.01" stroke-width="3" />
	</svg>
{/snippet}

<div class="clink" role="presentation" onmouseenter={show} onmouseleave={hide}>
	<button
		class="lpill {level}"
		use:navItem
		onfocus={show}
		onblur={hide}
		onclick={() => (open = !open)}
		aria-expanded={open}
		aria-label={kind === 'net' ? netTitle + ': ' + netStatus : t('couch.link.relay') + ': ' + relayStatus}
	>
		<!-- The icon itself carries the state colour (no dot). -->
		{#if kind === 'net'}
			<span class="ic">{#if net === 'wifi'}{@render wifiBars(18)}{:else}<Icon name={netIcon} size={18} />{/if}</span>
		{:else}
			<span class="ic"><Icon name="relay" size={18} /></span>
			{#if relayLevel !== 'bad' && relayRtt.now != null}<span class="ms">{Math.round(relayRtt.now)} ms</span>{/if}
		{/if}
	</button>

	{#if open}
		<div class="pop" role="tooltip">
			<div class="phead {level}">
				<span class="ic">
					{#if kind === 'net' && net === 'wifi'}{@render wifiBars(20)}{:else}<Icon name={kind === 'net' ? netIcon : 'relay'} size={20} />{/if}
				</span>
				<div class="ttl">
					<b>{kind === 'net' ? netTitle : t('couch.link.relay')}</b>
					<span class="sub selectable">
						{#if kind === 'net'}{wifi?.ssid ?? detail?.adapter ?? ''}{:else}{linkStats.relay || '—'}{/if}
					</span>
				</div>
				<span class="state {level}"><span class="dot"></span>{kind === 'net' ? netStatus : relayStatus}</span>
			</div>

			{#if kind === 'net' && (netChips.length || (wifi?.ssid && detail?.adapter))}
				<div class="chips">
					{#each netChips as c (c)}<span>{c}</span>{/each}
				</div>
				{#if wifi?.ssid && detail?.adapter}<div class="adapter">{detail.adapter}</div>{/if}
			{/if}

			<div class="chart">
				<span class="clabel">{kind === 'net' ? t('couch.net.routerRtt') : t('couch.link.relayRtt')}</span>
				{#if graph}
					<svg viewBox="0 0 {W} {H}" preserveAspectRatio="none" aria-hidden="true">
						<path class="line {level}" d={graph.line} />
						{#each graph.lost as x (x)}<rect class="lost" x={x - 1} y={H - 6} width="2" height="6" />{/each}
					</svg>
					<span class="scale">{Math.round(graph.top)} ms</span>
				{:else}
					<span class="wait">{online || kind === 'net' ? t('couch.link.measuring') : t('couch.link.offline')}</span>
				{/if}
			</div>

			<div class="nums">
				<span><b>{ms(rtt.now)}</b>{t('couch.link.now')}</span>
				<span><b>{ms(rtt.avg)}</b>{t('couch.link.avg')}</span>
				<span><b>{ms(rtt.jitter)}</b>{t('couch.link.jitter')}</span>
				{#if kind === 'net'}
					<span><b>{pct(rtt.loss)}</b>{t('couch.link.loss')}</span>
				{:else}
					<span><b>{pct(answered)}</b>{t('couch.link.answered')}</span>
				{/if}
			</div>

			<div class="traffic">
				<div>
					<span class="tl"><Icon name="arrowLeft" size={13} />{t('couch.link.down')}</span>
					<b>{rate(down.now)}</b>
					<span class="tt">{t('couch.link.total', { v: bytes(down.total) })}</span>
				</div>
				<div>
					<span class="tl"><Icon name="arrowRight" size={13} />{t('couch.link.up')}</span>
					<b>{rate(up.now)}</b>
					<span class="tt">{t('couch.link.total', { v: bytes(up.total) })}</span>
				</div>
			</div>
			<p class="foot">{kind === 'net' ? t('couch.link.netFoot') : t('couch.link.relayFoot')}</p>
		</div>
	{/if}
</div>

<style>
	.clink {
		position: relative;
	}
	.lpill {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		height: 38px;
		padding: 0 14px;
		border: 1px solid rgb(255 255 255 / 0.1);
		border-radius: 19px;
		background: rgb(0 0 0 / 0.25);
		color: rgb(255 255 255 / 0.85);
		font: inherit;
		font-size: 14px;
		font-weight: 600;
		cursor: pointer;
	}
	.lpill:hover {
		background: rgb(255 255 255 / 0.12);
		color: #fff;
	}
	.ms {
		font-variant-numeric: tabular-nums;
	}
	.ic {
		display: inline-flex;
		color: var(--ok, #3fb950);
		filter: drop-shadow(0 0 6px color-mix(in oklch, currentColor 45%, transparent));
	}
	.wbars .dim {
		opacity: 0.25;
	}
	.warn .ic {
		color: oklch(0.82 0.16 85);
	}
	.bad .ic {
		color: oklch(0.65 0.21 25);
	}
	.dot {
		flex: none;
		width: 8px;
		height: 8px;
		border-radius: 50%;
		background: var(--ok, #3fb950);
		box-shadow: 0 0 8px var(--ok, #3fb950);
	}
	.warn .dot {
		background: oklch(0.82 0.16 85);
		box-shadow: 0 0 8px oklch(0.82 0.16 85);
	}
	.bad .dot {
		background: oklch(0.65 0.21 25);
		box-shadow: 0 0 8px oklch(0.65 0.21 25);
	}
	.pop {
		position: absolute;
		top: calc(100% + 10px);
		right: 0;
		z-index: 60;
		width: 360px;
		padding: 18px 18px 14px;
		border: 1px solid rgb(255 255 255 / 0.1);
		border-radius: 18px;
		background: oklch(0.17 0.018 260 / 0.97);
		box-shadow: 0 24px 60px -16px rgb(0 0 0 / 0.75);
		color: #fff;
		animation: pop 140ms ease-out 1;
	}
	@keyframes pop {
		from {
			opacity: 0;
			transform: translateY(-4px);
		}
	}
	.phead {
		display: flex;
		align-items: center;
		gap: 11px;
	}
	.ttl {
		display: flex;
		flex-direction: column;
		min-width: 0;
		flex: 1;
	}
	.ttl b {
		font-size: 17px;
	}
	.sub {
		font-size: 12.5px;
		color: rgb(255 255 255 / 0.55);
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.state {
		flex: none;
		display: inline-flex;
		align-items: center;
		gap: 7px;
		padding: 4px 10px;
		border-radius: 999px;
		background: rgb(255 255 255 / 0.07);
		font-size: 12px;
		font-weight: 600;
		color: rgb(255 255 255 / 0.85);
	}
	.chips {
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
		margin-top: 12px;
	}
	.chips span {
		padding: 3px 9px;
		border-radius: 7px;
		background: rgb(255 255 255 / 0.08);
		font-size: 12.5px;
		font-weight: 600;
		font-variant-numeric: tabular-nums;
	}
	.adapter {
		margin-top: 7px;
		font-size: 11.5px;
		color: rgb(255 255 255 / 0.4);
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.chart {
		position: relative;
		height: 84px;
		margin: 14px 0 12px;
		padding-top: 20px;
		border-radius: 10px;
		background: rgb(255 255 255 / 0.04);
		overflow: hidden;
	}
	.chart svg {
		width: 100%;
		height: 100%;
		display: block;
	}
	.clabel {
		position: absolute;
		top: 5px;
		left: 9px;
		font-size: 10.5px;
		font-weight: 600;
		letter-spacing: 0.04em;
		color: rgb(255 255 255 / 0.5);
	}
	.scale {
		position: absolute;
		top: 5px;
		right: 9px;
		font-size: 10.5px;
		color: rgb(255 255 255 / 0.4);
	}
	.line {
		fill: none;
		stroke: var(--ok, #3fb950);
		stroke-width: 2;
		stroke-linejoin: round;
		vector-effect: non-scaling-stroke;
	}
	.line.warn {
		stroke: oklch(0.82 0.16 85);
	}
	.line.bad {
		stroke: oklch(0.65 0.21 25);
	}
	.lost {
		fill: oklch(0.65 0.21 25);
	}
	.wait {
		display: grid;
		place-items: center;
		height: 100%;
		font-size: 13px;
		color: rgb(255 255 255 / 0.5);
	}
	.nums {
		display: grid;
		grid-template-columns: repeat(4, 1fr);
		gap: 6px;
	}
	.nums span {
		display: flex;
		flex-direction: column;
		font-size: 11px;
		color: rgb(255 255 255 / 0.55);
	}
	.nums b {
		font-size: 15px;
		color: #fff;
		font-variant-numeric: tabular-nums;
	}
	.traffic {
		display: grid;
		grid-template-columns: 1fr 1fr;
		gap: 10px;
		margin-top: 14px;
	}
	.traffic > div {
		display: flex;
		flex-direction: column;
		gap: 2px;
		padding: 10px 12px;
		border-radius: 12px;
		background: rgb(255 255 255 / 0.05);
	}
	.tl {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		font-size: 11.5px;
		color: rgb(255 255 255 / 0.6);
	}
	.tl :global(svg) {
		transform: rotate(-90deg);
	}
	.traffic b {
		font-size: 17px;
		font-variant-numeric: tabular-nums;
	}
	.tt {
		font-size: 11.5px;
		color: rgb(255 255 255 / 0.45);
		font-variant-numeric: tabular-nums;
	}
	.foot {
		margin: 10px 0 0;
		font-size: 11px;
		color: rgb(255 255 255 / 0.38);
	}
</style>
