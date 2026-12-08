import { describe, it, expect, beforeEach } from 'vitest';
import {
	couch,
	_resetCouch,
	recordGamePlay,
	forgetRecentGame,
	saveLibrary,
	libraryOf,
	saveArt,
	artFor,
	ago,
	addPlayTime,
	toggleFav,
	isFav,
	playTime
} from './couchStore.svelte';

describe('couch store', () => {
	beforeEach(() => _resetCouch());

	it('keeps one recent entry per host + game, newest first, ids normalized', () => {
		recordGamePlay('641 724 395', 'g1', 'Game 1');
		recordGamePlay('641724395', 'g2', 'Game 2');
		recordGamePlay('641724395', 'g1', 'Game 1');
		expect(couch.recent.map((r) => r.gameId)).toEqual(['g1', 'g2']);
		expect(couch.recent[0].target).toBe('641724395');
		forgetRecentGame('641 724 395', 'g1');
		expect(couch.recent.map((r) => r.gameId)).toEqual(['g2']);
	});

	it('caps the recent list', () => {
		for (let i = 0; i < 40; i++) recordGamePlay('641724395', 'g' + i, 'G');
		expect(couch.recent.length).toBe(30);
		expect(couch.recent[0].gameId).toBe('g39');
	});

	it('stores a list without the desktop entry and keeps its picture', () => {
		saveLibrary('641724395', [
			{ id: 'desktop', title: 'Desktop', kind: 'desktop', image: 'data:desk' },
			{ id: 'g1', title: 'Game 1', kind: 'steam', image: 'data:cover' }
		]);
		const lib = libraryOf('641 724 395')!;
		expect(lib.games.map((g) => g.id)).toEqual(['g1']);
		expect(lib.desktopImg).toBe('data:desk');
		expect(lib.consoleHome).toBe(false);
	});

	it('marks a console home and keeps the old desktop picture when the new list has none', () => {
		saveLibrary('641724395', [{ id: 'desktop', title: 'D', kind: 'desktop', image: 'data:old' }]);
		saveLibrary('641724395', [{ id: 'desktop', title: 'Home', kind: 'console-home' }]);
		const lib = libraryOf('641724395')!;
		expect(lib.consoleHome).toBe(true);
		expect(lib.desktopImg).toBe('data:old');
	});

	it('artFor: large art, then the cover, then the desktop picture for the whole screen', () => {
		saveLibrary('641724395', [
			{ id: 'desktop', title: 'Desktop', kind: 'desktop', image: 'data:desk' },
			{ id: 'g1', title: 'Game 1', kind: 'steam', image: 'data:cover' }
		]);
		expect(artFor('641724395', 'g1')).toBe('data:cover');
		saveArt('641724395', 'g1', 'data:big');
		expect(artFor('641724395', 'g1')).toBe('data:big');
		expect(artFor('641724395', '')).toBe('data:desk');
		expect(artFor('641724395', 'nope')).toBe('');
		expect(artFor('999999999', 'g1')).toBe('');
	});

	it('ago formats in the given language', () => {
		const now = 1_000_000_000_000;
		expect(ago(now - 2 * 3600_000, 'en', now)).toBe('2 hours ago');
		expect(ago(now - 5 * 60_000, 'tr', now)).toBe('5 dakika önce');
	});

	it('sums play time and keeps it when the game is played again', () => {
		recordGamePlay('641724395', 'g1', 'Game 1');
		addPlayTime('641 724 395', 'g1', 30 * 60_000);
		recordGamePlay('641724395', 'g1', 'Game 1');
		addPlayTime('641724395', 'g1', 95 * 60_000);
		expect(couch.recent[0].playMs).toBe(125 * 60_000);
		expect(playTime(couch.recent[0].playMs)).toEqual({ h: 2, m: 5 });
		expect(playTime(20_000)).toBeNull();
		addPlayTime('641724395', 'unknown', 60_000); // not a recent game: ignored
		expect(couch.recent.length).toBe(1);
	});

	it('stars and unstars a game per host', () => {
		expect(toggleFav('641 724 395', 'g1', 'Game 1')).toBe(true);
		expect(isFav('641724395', 'g1')).toBe(true);
		expect(isFav('641724395', 'g2')).toBe(false);
		expect(couch.favs[0]).toMatchObject({ target: '641724395', gameId: 'g1', title: 'Game 1' });
		expect(toggleFav('641724395', 'g1', 'Game 1')).toBe(false);
		expect(couch.favs).toEqual([]);
	});
});
