// The couch's device list, shared by the couch shell and the split panes' couch connect
// (CouchPane): every device worth a tile — played on, connected to in game mode, saved, on
// the LAN, or with a stored game list — most recently played first, then online ones.
import type { LanDevice } from '#lib/api.js';
import { allPeers, gameHistoryPeers, savedPeers, normalizeId, fmtPeerId } from '#lib/peers.svelte.js';
import { isLive } from '#lib/presence.svelte.js';
import { couch } from '#lib/couchStore.svelte.js';
import type { CouchDevice } from './types';

export function couchDevices(lan: LanDevice[]): CouchDevice[] {
	const lanHosts = lan.filter((d) => d.has_id && d.id);
	const lanKeys = new Set(lanHosts.map((d) => normalizeId(d.id)));
	const lanName = (id: string) => lanHosts.find((d) => normalizeId(d.id) === id)?.name ?? '';
	const isOnline = (id: string) => lanKeys.has(normalizeId(id)) || isLive(id);

	const deviceOf = (id: string): CouchDevice => {
		const nid = normalizeId(id);
		const p = allPeers().find((x) => x.id === nid);
		const lib = couch.libs[nid];
		const pic = p?.image && !p.image.startsWith('icon:') ? p.image : p?.avatar;
		return {
			id: nid,
			name: (p?.saved ? p.name : '') || lanName(nid) || p?.name || fmtPeerId(nid),
			online: isOnline(nid),
			img: lib?.desktopImg || pic || '',
			icon: p?.image?.startsWith('icon:') ? p.image.slice(5) : '',
			count: lib ? lib.games.length : null
		};
	};

	const order = new Map<string, number>();
	const bump = (id: string, at: number) => {
		const k = normalizeId(id);
		order.set(k, Math.max(order.get(k) ?? 0, at));
	};
	for (const r of couch.recent) bump(r.target, r.at);
	for (const p of gameHistoryPeers()) bump(p.id, p.gameConnected ?? 0);
	for (const p of savedPeers()) bump(p.id, 0);
	for (const d of lanHosts) bump(d.id, 0);
	for (const id of Object.keys(couch.libs)) bump(id, couch.libs[id].at ? 1 : 0);
	return [...order.entries()]
		.map(([id, at]) => ({ dev: deviceOf(id), at }))
		.sort((a, b) => b.at - a.at || Number(b.dev.online) - Number(a.dev.online))
		.map((x) => x.dev);
}
