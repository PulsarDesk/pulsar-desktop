// Shared polling for the couch's two connection indicators (network + relay). One loop:
// every 5 s while no panel is open, every second while one is (then the relay read sends a
// measuring heartbeat too). Each pass reads the relay link + byte counters (transfer rates
// from their change) and pings the router (the local link's own latency); the adapter /
// Wi-Fi details are re-read every few passes.
import { api } from '#lib/api.js';
import type { NetDetail } from '#lib/api.commands.js';

export type RelayLink = {
	online: boolean;
	rtt_ms: number[];
	sent: number;
	acked: number;
	last_ack_ms: number | null;
	rx: number;
	tx: number;
	relay_rx: number;
	relay_tx: number;
};

/** Router round trips kept for the graph. */
const GW_SAMPLES = 60;

export const linkStats = $state<{
	link: RelayLink | null;
	net: 'wired' | 'wifi' | 'mobile' | 'unknown';
	detail: NetDetail | null;
	relay: string;
	/** Bytes per second, all traffic / the relayed part. */
	rate: { rx: number; tx: number; relay_rx: number; relay_tx: number };
	/** Router round trips, oldest first (ms; `null` = no answer). */
	gw: (number | null)[];
}>({ link: null, net: 'unknown', detail: null, relay: '', rate: { rx: 0, tx: 0, relay_rx: 0, relay_tx: 0 }, gw: [] });

/** Open panels that want the live (1 s, measuring) reads. Plain (not state): panels change it
 *  from their effects, which must not track it. */
let live = 0;

let users = 0;
let timer: ReturnType<typeof setTimeout> | undefined;
let prev: { at: number; l: RelayLink } | null = null;
let busy = false;
let pass = 0;

async function readRelay() {
	const l = await api.relayLink(live > 0);
	const now = performance.now();
	if (prev && now - prev.at > 200) {
		const s = (now - prev.at) / 1000;
		const d = (k: 'rx' | 'tx' | 'relay_rx' | 'relay_tx') => Math.max(0, (l[k] - prev!.l[k]) / s);
		linkStats.rate = { rx: d('rx'), tx: d('tx'), relay_rx: d('relay_rx'), relay_tx: d('relay_tx') };
	}
	prev = { at: now, l };
	linkStats.link = l;
}
async function readGateway() {
	const ms = await api.gatewayPing();
	linkStats.gw = [...linkStats.gw, ms].slice(-GW_SAMPLES);
}
async function readDetail() {
	const d = await api.networkDetail();
	linkStats.detail = d;
	if (d) linkStats.net = d.kind;
	else linkStats.net = await api.networkLink();
}

async function read() {
	if (busy) return;
	busy = true;
	const jobs = [readRelay(), readGateway()];
	// The adapter details: every pass at first, then every 5th (5 s live, 25 s idle).
	if (pass++ % 5 === 0) jobs.push(readDetail());
	await Promise.allSettled(jobs);
	busy = false;
}
function loop() {
	read();
	timer = setTimeout(loop, live > 0 ? 1000 : 5000);
}

/** Start reading (refcounted); returns the stop. */
export function useLinkStats(): () => void {
	if (users++ === 0) {
		api
			.getConfig()
			.then((c) => (linkStats.relay = c.relay))
			.catch(() => {});
		pass = 0;
		loop();
	}
	return () => {
		if (--users > 0) return;
		clearTimeout(timer);
		prev = null;
	};
}
/** A panel opened (live reads) / closed. */
export function setLive(on: boolean) {
	live = Math.max(0, live + (on ? 1 : -1));
	if (on) {
		clearTimeout(timer);
		pass = 0;
		loop();
	}
}

/** Now / average / jitter (mean change between neighbours) / loss % of round-trip samples. */
export function rttSummary(s: (number | null)[]) {
	const got = s.filter((v): v is number => v != null);
	const recent = got.slice(-20);
	const avg = recent.length ? recent.reduce((a, b) => a + b, 0) / recent.length : null;
	let jit = 0;
	for (let i = 1; i < recent.length; i++) jit += Math.abs(recent[i] - recent[i - 1]);
	const jitter = recent.length > 1 ? jit / (recent.length - 1) : null;
	const now = s.length && s[s.length - 1] != null ? (s[s.length - 1] as number) : null;
	const loss = s.length > 2 ? ((s.length - got.length) / s.length) * 100 : null;
	return { now, avg, jitter, loss };
}

export function fmtBytes(n: number, lang: string) {
	const u = ['B', 'KB', 'MB', 'GB', 'TB'];
	let i = 0;
	while (n >= 1024 && i < u.length - 1) {
		n /= 1024;
		i++;
	}
	return `${n.toLocaleString(lang, { maximumFractionDigits: n < 10 && i > 0 ? 1 : 0 })} ${u[i]}`;
}
/** Bytes per second as bits (Mbit/s, kbit/s), the way link speeds are read. */
export function fmtRate(bps: number, lang: string) {
	const b = bps * 8;
	if (b >= 1e6) return `${(b / 1e6).toLocaleString(lang, { maximumFractionDigits: 1 })} Mbit/s`;
	if (b >= 1e3) return `${Math.round(b / 1e3).toLocaleString(lang)} kbit/s`;
	return `${Math.round(b)} bit/s`;
}
/** A link speed in Mbit/s: "2.4 Gbit/s" / "866 Mbit/s". */
export function fmtLink(mbps: number, lang: string) {
	if (mbps >= 1000) return `${(mbps / 1000).toLocaleString(lang, { maximumFractionDigits: 1 })} Gbit/s`;
	return `${Math.round(mbps).toLocaleString(lang)} Mbit/s`;
}
