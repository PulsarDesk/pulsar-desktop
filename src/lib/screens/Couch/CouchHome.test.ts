import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import CouchHome from './CouchHome.svelte';
import { GamepadNav } from '#lib/gamepadNav.svelte.js';
import type { CouchDevice, CouchGame } from './types';

const game = (over: Partial<CouchGame> = {}): CouchGame => ({
	key: '641724395|g1',
	target: '641724395',
	gameId: 'g1',
	title: 'Forza Horizon',
	deviceName: 'Salon PC',
	img: '',
	online: true,
	at: Date.now(),
	...over
});
const dev = (over: Partial<CouchDevice> = {}): CouchDevice => ({
	id: '641724395',
	name: 'Salon PC',
	online: true,
	img: '',
	icon: '',
	count: 12,
	...over
});

describe('Couch home', () => {
	it('shows the last game in the hero and plays it', async () => {
		const onPlay = vi.fn();
		render(CouchHome, {
			props: {
				nav: new GamepadNav(),
				recents: [game(), game({ key: 'x|g2', gameId: 'g2', title: 'Astro Bot', deviceName: 'PS5' })],
				network: [dev()],
				onPlay,
				onOpen: () => {},
				onOpenDevice: () => {},
				onConnectNew: () => {},
				onBackdrop: () => {}
			}
		});
		expect(screen.getByRole('heading', { level: 1 })).toHaveTextContent('Forza Horizon');
		await fireEvent.click(screen.getByRole('button', { name: 'Oyna' }));
		expect(onPlay).toHaveBeenCalledWith(expect.objectContaining({ gameId: 'g1', target: '641724395' }));
	});

	it('the selected tile drives the hero and the backdrop', async () => {
		const onBackdrop = vi.fn();
		render(CouchHome, {
			props: {
				nav: new GamepadNav(),
				recents: [game({ img: 'data:a' }), game({ key: 'x|g2', gameId: 'g2', title: 'Astro Bot', deviceName: 'PS5', img: 'data:b' })],
				network: [],
				onPlay: () => {},
				onOpen: () => {},
				onOpenDevice: () => {},
				onConnectNew: () => {},
				onBackdrop
			}
		});
		expect(onBackdrop).toHaveBeenLastCalledWith('data:a');
		await fireEvent.pointerEnter(screen.getByRole('button', { name: 'Astro Bot, PS5' }));
		expect(screen.getByRole('heading', { level: 1 })).toHaveTextContent('Astro Bot');
		expect(onBackdrop).toHaveBeenLastCalledWith('data:b');
	});

	it('without recents it offers to connect; device tiles open the device', async () => {
		const onConnectNew = vi.fn();
		const onOpenDevice = vi.fn();
		render(CouchHome, {
			props: {
				nav: new GamepadNav(),
				recents: [],
				network: [dev({ count: null })],
				onPlay: () => {},
				onOpen: () => {},
				onOpenDevice,
				onConnectNew,
				onBackdrop: () => {}
			}
		});
		await fireEvent.click(screen.getAllByRole('button', { name: /Cihaza bağlan/ })[0]);
		expect(onConnectNew).toHaveBeenCalled();
		await fireEvent.click(screen.getByRole('button', { name: /Salon PC/ }));
		expect(onOpenDevice).toHaveBeenCalledWith('641724395', 'Salon PC');
		expect(screen.getByText(/oyunlar henüz yüklenmedi/)).toBeInTheDocument();
	});

	it('lists every device’s games in one row, each naming its device', async () => {
		const onOpen = vi.fn();
		render(CouchHome, {
			props: {
				nav: new GamepadNav(),
				recents: [],
				network: [],
				games: [game({ key: 'a|g1', title: 'Hades' }), game({ key: 'b|g7', target: 'b', gameId: 'g7', title: 'Astro Bot', deviceName: 'PS5' })],
				onPlay: () => {},
				onOpen,
				onOpenDevice: () => {},
				onConnectNew: () => {},
				onBackdrop: () => {}
			}
		});
		expect(screen.getByRole('heading', { name: 'Oyunlar' })).toBeInTheDocument();
		await fireEvent.click(screen.getByRole('button', { name: 'Astro Bot, PS5' }));
		expect(onOpen).toHaveBeenCalledWith(expect.objectContaining({ gameId: 'g7', deviceName: 'PS5' }));
		expect(screen.getByRole('button', { name: 'Hades, Salon PC' })).toBeInTheDocument();
	});

	it('the hero follows the focus off the games: a device shows the device', async () => {
		const onBackdrop = vi.fn();
		render(CouchHome, {
			props: {
				nav: new GamepadNav(),
				recents: [game({ key: 'r|1', title: 'Astro Bot', deviceName: 'PS5' })],
				network: [dev({ name: 'OrangePi', id: '111222333', img: 'data:pi' })],
				games: [game({ key: 'a|g1', title: 'Hades' })],
				onPlay: () => {},
				onOpen: () => {},
				onOpenDevice: () => {},
				onConnectNew: () => {},
				onBackdrop
			}
		});
		// Nothing picked yet: the first game.
		expect(screen.getByRole('heading', { level: 1 })).toHaveTextContent('Hades');
		expect(screen.getByRole('heading', { name: 'Son oynananlar' })).toBeInTheDocument();
		await fireEvent.pointerEnter(screen.getByRole('button', { name: /^OrangePi/ }));
		expect(screen.getByRole('heading', { level: 1 })).toHaveTextContent('OrangePi');
		expect(onBackdrop).toHaveBeenLastCalledWith('data:pi');
		await fireEvent.pointerEnter(screen.getByRole('button', { name: 'Astro Bot, PS5' }));
		expect(screen.getByRole('heading', { level: 1 })).toHaveTextContent('Astro Bot');
	});
});
