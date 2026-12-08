// Every stored game of every device as ONE list (the couch Home's "Games" row): a tile per
// game, each saying which device it is on — not a row per device. Straight from the stored
// lists (`couch.libs`), so nothing waits for a host.
import { couch, artFor } from '#lib/couchStore.svelte.js';
import { normalizeId } from '#lib/peers.svelte.js';
import type { CouchDevice, CouchGame } from './types';

type Labels = { continue: string; running: string };

/** The games of `devices` (their stored lists), newest list first, each device's console
 *  "continue" / running card ahead of its other games. Whole-screen / home entries are left
 *  out: this is the games list, the device page has those. */
export function allGames(devices: CouchDevice[], l: Labels): CouchGame[] {
	const withLib = devices
		.map((dev) => ({ dev, lib: couch.libs[normalizeId(dev.id)] }))
		.filter((x) => !!x.lib)
		.sort((a, b) => Number(b.dev.online) - Number(a.dev.online) || (b.lib!.at ?? 0) - (a.lib!.at ?? 0));
	const out: CouchGame[] = [];
	for (const { dev, lib } of withLib) {
		const games = lib!.games
			.filter((g) => g.id !== 'desktop')
			.map<CouchGame>((g) => ({
				key: dev.id + '|' + g.id,
				target: dev.id,
				gameId: g.id,
				title: g.title,
				deviceName: dev.name,
				online: dev.online,
				at: 0,
				img: artFor(dev.id, g.id) || (g.id === 'steam' ? '/steam.svg' : ''),
				badge: g.kind === 'console-continue' ? l.continue : g.kind === 'game-running' ? l.running : undefined
			}));
		out.push(...games.filter((g) => g.badge), ...games.filter((g) => !g.badge));
	}
	return out;
}
