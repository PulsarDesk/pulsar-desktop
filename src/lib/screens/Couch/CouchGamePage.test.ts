import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import CouchGamePage from './CouchGamePage.svelte';
import CouchLibrary from './CouchLibrary.svelte';
import CouchKeyboard from './CouchKeyboard.svelte';
import { GamepadNav } from '#lib/gamepadNav.svelte.js';
import type { CouchGame } from './types';

const game: CouchGame = {
	key: '641724395|g1',
	target: '641724395',
	gameId: 'g1',
	title: 'Forza Horizon',
	deviceName: 'Salon PC',
	img: '',
	online: true,
	at: Date.now() - 3600_000,
	playMs: 125 * 60_000
};

describe('Couch game page', () => {
	it('shows play time and runs its actions', async () => {
		const onPlay = vi.fn();
		const onFav = vi.fn();
		const onForget = vi.fn();
		render(CouchGamePage, {
			props: { nav: new GamepadNav(), game, fav: false, recent: true, onPlay, onFav, onOpenDevice: () => {}, onForget, onStream: vi.fn(), ownStream: false }
		});
		expect(screen.getByRole('heading', { level: 1 })).toHaveTextContent('Forza Horizon');
		expect(screen.getByText('2 sa 5 dk')).toBeInTheDocument();
		await fireEvent.click(screen.getByRole('button', { name: 'Oyna' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Favorilere ekle' }));
		await fireEvent.click(screen.getByRole('button', { name: "Oynamaya devam et'ten kaldır" }));
		expect(onPlay).toHaveBeenCalledOnce();
		expect(onFav).toHaveBeenCalledOnce();
		expect(onForget).toHaveBeenCalledOnce();
	});

	it('hides "remove" for a game that is not in Continue playing', () => {
		render(CouchGamePage, {
			props: {
				nav: new GamepadNav(),
				game: { ...game, playMs: 0 },
				fav: true,
				recent: false,
				onPlay: () => {},
				onFav: () => {},
				onOpenDevice: () => {},
				onForget: () => {},
				onStream: vi.fn(),
				ownStream: false
			}
		});
		expect(screen.queryByRole('button', { name: "Oynamaya devam et'ten kaldır" })).toBeNull();
		expect(screen.getByRole('button', { name: 'Favorilerden çıkar' })).toHaveAttribute('aria-pressed', 'true');
	});
});

describe('Couch library (this computer)', () => {
	it('filters this computer’s games by the typed words, accents and case ignored, and starts one here', async () => {
		const onLaunch = vi.fn();
		render(CouchLibrary, {
			props: {
				nav: new GamepadNav(),
				games: [
					{ id: 'g1', title: 'Forza Horizon 5', img: '' },
					{ id: 'g2', title: 'Hades', img: '' }
				],
				onLaunch,
				onBackdrop: () => {},
				query: 'FÖRZA',
				onSearch: () => {}
			}
		});
		expect(screen.getByText('1 sonuç')).toBeInTheDocument();
		expect(screen.queryByText('Hades')).toBeNull();
		await fireEvent.click(screen.getByRole('button', { name: 'Burada oyna' }));
		expect(onLaunch).toHaveBeenCalledWith(expect.objectContaining({ id: 'g1' }));
	});
});

describe('Couch keyboard', () => {
	it('types, deletes and finishes', async () => {
		const onInput = vi.fn();
		const onDone = vi.fn();
		const nav = new GamepadNav();
		render(CouchKeyboard, { props: { value: 'ab', navItem: nav.item, onInput, onDone } });
		await fireEvent.click(screen.getByRole('button', { name: 'q' }));
		expect(onInput).toHaveBeenLastCalledWith('abq');
		await fireEvent.click(screen.getByRole('button', { name: 'Sil' }));
		expect(onInput).toHaveBeenLastCalledWith('a');
		await fireEvent.click(screen.getByRole('button', { name: 'Tamam' }));
		expect(onDone).toHaveBeenCalledOnce();
	});
});
