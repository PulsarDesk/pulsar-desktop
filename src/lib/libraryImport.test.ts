import { describe, it, expect, beforeEach } from 'vitest';
import { mergeFound } from './libraryImport.svelte.js';
import { gameStore, _reset, removeGame } from './games.svelte.js';
import type { FoundGame } from './api.js';

const f = (key: string, title: string, args = 'steam://rungameid/' + key): FoundGame => ({
	key,
	store: 'steam',
	title,
	type: 'program',
	path: 'explorer.exe',
	args,
	image: ''
});

describe('library import', () => {
	beforeEach(() => _reset());

	it('adds launcher games once, skipping titles and launches already in the list', () => {
		gameStore.games.push({ id: 'x', title: 'Hades', type: 'program', path: 'C:/h.exe', args: '', command: '', image: '', cmdStart: '', cmdStop: '' });
		const n = mergeFound([f('steam:1', 'ELDEN RING'), f('epic:Min', 'HADES'), f('steam:1', 'ELDEN RING')]);
		expect(n).toBe(1);
		expect(gameStore.games.map((g) => g.id)).toEqual(['desktop', 'x', 'steam:1']);
		// A second scan adds nothing new.
		expect(mergeFound([f('steam:1', 'ELDEN RING')])).toBe(0);
	});

	it('does not bring back a game the user deleted, but adds new installs', () => {
		mergeFound([f('steam:1', 'ELDEN RING')]);
		removeGame('steam:1');
		expect(mergeFound([f('steam:1', 'ELDEN RING'), f('steam:2', 'Portal 2')])).toBe(1);
		expect(gameStore.games.some((g) => g.id === 'steam:1')).toBe(false);
		expect(gameStore.games.some((g) => g.id === 'steam:2')).toBe(true);
	});

	it('gives an imported game the scan’s picture later, never over one the user set', () => {
		mergeFound([f('xbox:A', 'Minecraft'), f('xbox:B', 'Forza')]);
		gameStore.games.find((g) => g.id === 'xbox:B')!.image = 'data:mine';
		const art = (k: string, t: string) => ({ ...f(k, t), image: 'https://img/' + k });
		expect(mergeFound([art('xbox:A', 'Minecraft'), art('xbox:B', 'Forza')])).toBe(0);
		expect(gameStore.games.find((g) => g.id === 'xbox:A')!.image).toBe('https://img/xbox:A');
		expect(gameStore.games.find((g) => g.id === 'xbox:B')!.image).toBe('data:mine');
	});
});
