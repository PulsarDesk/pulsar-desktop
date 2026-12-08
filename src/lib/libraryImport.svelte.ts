// Library import (game mode): add the games Steam / Epic / GOG / Xbox (Microsoft Store) / EA /
// Ubisoft / Battle.net / Riot (Lutris on Linux) installed on this machine to
// its game list (`gameStore`), so they show in the couch Library and to clients — like
// launchers that fill their library on their own. Runs when game mode opens; the UI shows
// its progress only when it takes a while.
//
// No duplicates: a launcher game is added once (its key, `steam:570`, is remembered — so a
// game the user deleted is not re-added) and never when the list already holds the same
// program + arguments or the same title.
import { api, isTauri, onLibraryScan, type FoundGame } from '#lib/api.js';
import { gameStore, saveGames } from '#lib/games.svelte.js';

export const libImport = $state({ running: false, phase: '', done: 0, total: 0, added: 0 });

const fold = (s: string) =>
	s
		.toLowerCase()
		.normalize('NFD')
		.replace(/\p{M}/gu, '')
		.replace(/[^\p{L}\p{N}]+/gu, '');

/** Merge scanned games into the list; returns how many were added. */
export function mergeFound(found: FoundGame[]): number {
	const seen = new Set(gameStore.libKeys ?? []);
	const titles = new Set(gameStore.games.map((g) => fold(g.title)));
	const launches = new Set(gameStore.games.map((g) => (g.path + ' ' + g.args).trim().toLowerCase()));
	let added = 0;
	for (const f of found) {
		if (seen.has(f.key)) {
			// Imported before without a picture (or before pictures were looked up): take the
			// scan's now. A picture the user set is kept.
			const g = gameStore.games.find((x) => x.id === f.key);
			if (g && !g.image && f.image) g.image = f.image;
			continue;
		}
		seen.add(f.key);
		const t = fold(f.title);
		const launch = (f.path + ' ' + f.args).trim().toLowerCase();
		if (gameStore.games.some((g) => g.id === f.key) || (t && titles.has(t)) || launches.has(launch)) continue;
		titles.add(t);
		launches.add(launch);
		gameStore.games.push({
			id: f.key,
			title: f.title,
			type: 'program',
			path: f.path,
			args: f.args,
			command: '',
			image: f.image,
			cmdStart: '',
			cmdStop: ''
		});
		added++;
	}
	gameStore.libKeys = [...seen];
	gameStore.libImportedAt = Date.now();
	saveGames();
	return added;
}

let inflight: Promise<number> | null = null;
let autoDone = false;

/** The automatic run when game mode opens: once per app run (a manual scan is always allowed). */
export function autoImportDue(): boolean {
	if (autoDone) return false;
	autoDone = true;
	return true;
}

/** Scan the launchers and merge (one run at a time). Resolves to the number added. */
export function importLibraries(): Promise<number> {
	if (inflight) return inflight;
	if (!isTauri) return Promise.resolve(0);
	Object.assign(libImport, { running: true, phase: '', done: 0, total: 0, added: 0 });
	let stop: (() => void) | undefined;
	inflight = (async () => {
		try {
			stop = await onLibraryScan((e) => Object.assign(libImport, { phase: e.phase, done: e.done, total: e.total }));
			const added = mergeFound(await api.scanLibraries());
			libImport.added = added;
			return added;
		} catch {
			return 0;
		} finally {
			stop?.();
			libImport.running = false;
			inflight = null;
		}
	})();
	return inflight;
}
