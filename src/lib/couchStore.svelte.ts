// Couch mode's memory: what each host offered the last time we asked (its game list), the
// large art that came after it, and which games were played where. All of it is kept on
// this device so the couch screens paint at once from memory — no host has to answer
// before a game can be shown — and a fresh list replaces the stored one when it arrives.
//
// Lists + art live in IndexedDB (art is large: a console's key art is a JPEG data URL of
// a few hundred kB, too much for localStorage's quota). The recent-games timeline is small
// and lives in localStorage. Everything is loaded once when this module is imported (at
// app start, before couch mode opens), so entering couch mode reads only memory.

import type { GameInfo } from './api.types';
import { normalizeId } from './peers.svelte';

/** One host's game list as last fetched. `desktop` is filtered out (its picture is kept
 * in `desktopImg`), like the gaming shell does. */
export type HostLibrary = {
	games: GameInfo[];
	desktopImg: string;
	consoleHome: boolean;
	/** epoch ms of the fetch. */
	at: number;
};

/** One game played on one host. `gameId` '' = the whole screen ("Desktop"). */
export type RecentGame = {
	target: string;
	gameId: string;
	title: string;
	at: number;
	/** Total time played (ms), summed over the sessions that ended. */
	playMs?: number;
};

/** A game the user starred ("Favorites" row). `gameId` '' = the whole screen. */
export type FavGame = {
	target: string;
	gameId: string;
	title: string;
	/** epoch ms when it was starred. */
	at: number;
};

const RECENT_KEY = 'pulsar.couch.recent.v1';
const FAV_KEY = 'pulsar.couch.fav.v1';
const RECENT_MAX = 30;
const DB_NAME = 'pulsar-couch';
const STORE = 'kv';
const hasLS = typeof localStorage !== 'undefined';
const hasIDB = typeof indexedDB !== 'undefined';

export const couch = $state<{
	libs: Record<string, HostLibrary>;
	art: Record<string, string>;
	recent: RecentGame[];
	favs: FavGame[];
	/** True once the IndexedDB contents are in memory. */
	loaded: boolean;
}>({ libs: {}, art: {}, recent: loadList(RECENT_KEY), favs: loadList(FAV_KEY), loaded: !hasIDB });

/** Couch's quick menu (window, mode, running games). The shell opens it from its menu
 * button; the page opens it on the Guide / PS button while couch is on screen. */
export const couchMenu = $state({ open: false });

function loadList<T extends { target: string }>(k: string): T[] {
	if (!hasLS) return [];
	try {
		const list = JSON.parse(localStorage.getItem(k) ?? '[]');
		return Array.isArray(list) ? list.filter((r) => r && typeof r.target === 'string') : [];
	} catch {
		return [];
	}
}

function saveList(k: string, list: unknown[]) {
	if (!hasLS) return;
	try {
		localStorage.setItem(k, JSON.stringify(list));
	} catch {
		// quota: keep the in-memory list
	}
}
const saveRecent = () => saveList(RECENT_KEY, $state.snapshot(couch.recent));
const saveFavs = () => saveList(FAV_KEY, $state.snapshot(couch.favs));

// ---- IndexedDB (best effort: any failure leaves the in-memory cache working) ----------

let dbp: Promise<IDBDatabase | null> | null = null;
function db(): Promise<IDBDatabase | null> {
	if (!hasIDB) return Promise.resolve(null);
	dbp ??= new Promise((resolve) => {
		try {
			const req = indexedDB.open(DB_NAME, 1);
			req.onupgradeneeded = () => req.result.createObjectStore(STORE);
			req.onsuccess = () => resolve(req.result);
			req.onerror = () => resolve(null);
		} catch {
			resolve(null);
		}
	});
	return dbp;
}

function put(key: string, value: unknown) {
	db().then((d) => {
		if (!d) return;
		try {
			d.transaction(STORE, 'readwrite').objectStore(STORE).put(value, key);
		} catch {
			/* ignore */
		}
	});
}

function del(key: string) {
	db().then((d) => {
		if (!d) return;
		try {
			d.transaction(STORE, 'readwrite').objectStore(STORE).delete(key);
		} catch {
			/* ignore */
		}
	});
}

/** Load everything into memory once. */
function loadAll() {
	db().then((d) => {
		if (!d) {
			couch.loaded = true;
			return;
		}
		try {
			const store = d.transaction(STORE, 'readonly').objectStore(STORE);
			const req = store.openCursor();
			const libs: Record<string, HostLibrary> = {};
			const art: Record<string, string> = {};
			req.onsuccess = () => {
				const cur = req.result;
				if (cur) {
					const k = String(cur.key);
					if (k.startsWith('lib:')) libs[k.slice(4)] = cur.value as HostLibrary;
					else if (k.startsWith('art:') && typeof cur.value === 'string') art[k.slice(4)] = cur.value;
					cur.continue();
					return;
				}
				// Anything that arrived meanwhile (a fetch during the load) wins.
				couch.libs = { ...libs, ...couch.libs };
				couch.art = { ...art, ...couch.art };
				couch.loaded = true;
			};
			req.onerror = () => (couch.loaded = true);
		} catch {
			couch.loaded = true;
		}
	});
}
loadAll();

// ---- API -----------------------------------------------------------------------------

const key = (target: string) => normalizeId(target);
const artKey = (target: string, gameId: string) => key(target) + '|' + gameId;

/** Remember a fresh game list for `target` (the raw list, `desktop` entry included). */
export function saveLibrary(target: string, fetched: GameInfo[], prevDesktopImg = '') {
	const home = fetched.find((g) => g.id === 'desktop');
	const lib: HostLibrary = {
		games: fetched.filter((g) => g.id !== 'desktop'),
		desktopImg: home?.image || prevDesktopImg || couch.libs[key(target)]?.desktopImg || '',
		consoleHome: home?.kind === 'console-home',
		at: Date.now()
	};
	couch.libs[key(target)] = lib;
	put('lib:' + key(target), $state.snapshot(lib));
	return lib;
}

export function libraryOf(target: string): HostLibrary | undefined {
	return couch.libs[key(target)];
}

/** Large art for one game (the `game-art` event). `desktop` updates the library's picture. */
export function saveArt(target: string, gameId: string, image: string) {
	if (!image) return;
	const k = artKey(target, gameId);
	if (couch.art[k] === image) return;
	couch.art[k] = image;
	put('art:' + k, image);
}

/** Best picture for a game: its large art, else the list's cover, else (whole screen) the
 * host's desktop picture. '' = none. */
export function artFor(target: string, gameId: string): string {
	const big = couch.art[artKey(target, gameId || 'desktop')];
	if (big) return big;
	const lib = couch.libs[key(target)];
	if (!lib) return '';
	if (!gameId || gameId === 'desktop') return lib.desktopImg;
	return lib.games.find((g) => g.id === gameId)?.image ?? '';
}

/** A game was started on `target` (called on every successful game-mode connect). */
export function recordGamePlay(target: string, gameId: string, title: string) {
	const t = key(target);
	const prev = couch.recent.find((r) => r.target === t && r.gameId === gameId);
	const rest = couch.recent.filter((r) => r !== prev);
	couch.recent = [{ target: t, gameId, title, at: Date.now(), playMs: prev?.playMs ?? 0 }, ...rest].slice(
		0,
		RECENT_MAX
	);
	saveRecent();
}

/** A game session ended after `ms`: add it to that game's total. */
export function addPlayTime(target: string, gameId: string, ms: number) {
	if (!(ms > 0)) return;
	const t = key(target);
	const r = couch.recent.find((x) => x.target === t && x.gameId === gameId);
	if (!r) return;
	r.playMs = (r.playMs ?? 0) + ms;
	saveRecent();
}

export function isFav(target: string, gameId: string): boolean {
	const t = key(target);
	return couch.favs.some((f) => f.target === t && f.gameId === gameId);
}

/** Star / unstar a game. Returns the new state. */
export function toggleFav(target: string, gameId: string, title: string): boolean {
	const t = key(target);
	if (isFav(t, gameId)) {
		couch.favs = couch.favs.filter((f) => !(f.target === t && f.gameId === gameId));
		saveFavs();
		return false;
	}
	couch.favs = [{ target: t, gameId, title, at: Date.now() }, ...couch.favs];
	saveFavs();
	return true;
}

/** "3 h 20 min" / "45 min" / "" (under a minute) for a play time. */
export function playTime(ms: number | undefined): { h: number; m: number } | null {
	const min = Math.floor((ms ?? 0) / 60_000);
	if (min < 1) return null;
	return { h: Math.floor(min / 60), m: min % 60 };
}

export function forgetRecentGame(target: string, gameId: string) {
	const t = key(target);
	couch.recent = couch.recent.filter((r) => !(r.target === t && r.gameId === gameId));
	saveRecent();
}

/** Drop everything stored for a host (its list and art). */
export function forgetHost(target: string) {
	const t = key(target);
	delete couch.libs[t];
	del('lib:' + t);
	for (const k of Object.keys(couch.art)) {
		if (k.startsWith(t + '|')) {
			delete couch.art[k];
			del('art:' + k);
		}
	}
}

/** "2 h ago"-style label for a timestamp, in `lang`. */
export function ago(at: number, lang: string, now = Date.now()): string {
	const s = Math.round((at - now) / 1000);
	const rtf = new Intl.RelativeTimeFormat(lang, { numeric: 'auto' });
	const a = Math.abs(s);
	if (a < 60) return rtf.format(0, 'second');
	if (a < 3600) return rtf.format(Math.round(s / 60), 'minute');
	if (a < 86400) return rtf.format(Math.round(s / 3600), 'hour');
	if (a < 86400 * 30) return rtf.format(Math.round(s / 86400), 'day');
	return rtf.format(Math.round(s / (86400 * 30)), 'month');
}

/** Tests: empty memory (storage left alone). */
export function _resetCouch() {
	couch.libs = {};
	couch.art = {};
	couch.recent = [];
	couch.favs = [];
}
