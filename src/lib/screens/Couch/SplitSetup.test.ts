import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor, within } from '@testing-library/svelte';
import SplitSetup from './SplitSetup.svelte';
import { api } from '#lib/api.js';
import { applyPane, clearPicks, devsOf } from './splitPicks.svelte.js';

const panes = [
	{ index: 0, playId: 7, name: 'Salon PC', state: 'live' as const },
	{ index: 1, playId: -1, name: '', state: 'empty' as const }
];
const props = (onPick = vi.fn()) => ({ panes, layout: 'h2' as const, onPick, onLayout: vi.fn(), onExit: vi.fn(), onClose: vi.fn() });
/** Screen n's box (1-based), by its head. */
const box = (n: number) => document.querySelectorAll<HTMLElement>('.box')[n - 1];
/** Open screen n's "Assign devices" picker; returns it. */
async function picker(n: number) {
	await fireEvent.click(within(box(n)).getByRole('button', { name: /Cihaz ata/ }));
	return await screen.findByRole('dialog', { name: new RegExp(`${n}\\. ekrana cihaz ata`) });
}

describe('Couch split set-up', () => {
	beforeEach(() => {
		clearPicks();
		vi.restoreAllMocks();
	});

	it('shows only assigned devices under a screen; the rest are in its picker', async () => {
		render(SplitSetup, { props: props() });
		const pk = await picker(1);
		await fireEvent.click(await within(pk).findByRole('button', { name: /^Headphones/ }));
		await fireEvent.click(within(pk).getByRole('button', { name: /Tamam/ }));
		expect(box(1).textContent).toContain('Headphones (Arctis 7)');
		expect(box(1).textContent).not.toContain('Speakers');
		expect(box(2).textContent).not.toContain('Headphones');
		expect(document.querySelector('.free')).toBeNull();
	});

	it('gives a live screen a sound output, takes it away, and turns its sound off', async () => {
		const spk = vi.spyOn(api, 'setPlaySpeaker');
		render(SplitSetup, { props: props() });
		const pk = await picker(1);
		await fireEvent.click(await within(pk).findByRole('button', { name: /^Headphones/ }));
		expect(spk).toHaveBeenCalledWith(7, 'Headphones (Arctis 7)');
		// Now it's this screen's (A takes it away again).
		await fireEvent.click(within(pk).getByTitle(/Bu ekrandan çıkar/));
		expect(spk).toHaveBeenLastCalledWith(7, '');
		await fireEvent.click(pk.querySelector<HTMLElement>('.chip.sound')!);
		expect(spk).toHaveBeenLastCalledWith(7, '-');
	});

	it('gives a live screen a microphone and turns that screen’s mic on', async () => {
		const set = vi.spyOn(api, 'setPlayMic');
		const start = vi.spyOn(api, 'micStart');
		render(SplitSetup, { props: props() });
		await fireEvent.click(await within(await picker(1)).findByRole('button', { name: /^Headset Microphone/ }));
		expect(set).toHaveBeenCalledWith(7, 'Headset Microphone (Arctis 7)');
		expect(start).toHaveBeenCalledWith(7);
	});

	it('keeps a pick for a screen with no host yet and applies it once it is live', async () => {
		const spk = vi.spyOn(api, 'setPlaySpeaker');
		render(SplitSetup, { props: props() });
		await fireEvent.click(await within(await picker(2)).findByRole('button', { name: /^Speakers/ }));
		expect(spk).not.toHaveBeenCalled();
		expect(devsOf(1).spk).toBe('Speakers (Realtek)');
		applyPane(1, 9);
		expect(spk).toHaveBeenCalledWith(9, 'Speakers (Realtek)');
	});

	it('moves a device from one screen to another', async () => {
		const spk = vi.spyOn(api, 'setPlaySpeaker');
		render(SplitSetup, { props: props() });
		let pk = await picker(1);
		await fireEvent.click(await within(pk).findByRole('button', { name: /^Headphones/ }));
		await fireEvent.click(within(pk).getByRole('button', { name: /Tamam/ }));
		pk = await picker(2);
		await fireEvent.click(within(pk).getByTitle(/1\. ekrandan al/));
		expect(spk).toHaveBeenLastCalledWith(7, '');
		expect(devsOf(1).spk).toBe('Headphones (Arctis 7)');
		expect(devsOf(0).spk).toBe('');
	});

	it('tests a device from the picker: an output chimes, a microphone opens its meter', async () => {
		const chime = vi.spyOn(api, 'testSpeaker');
		const meter = vi.spyOn(api, 'micMeter');
		render(SplitSetup, { props: props() });
		const pk = await picker(1);
		await within(pk).findByRole('button', { name: /^Headphones/ });
		await fireEvent.click(within(pk).getByRole('button', { name: 'Dene: Headphones (Arctis 7)' }));
		expect(chime).toHaveBeenCalledWith('Headphones (Arctis 7)');
		await fireEvent.click(within(pk).getByRole('button', { name: 'Dene: Headset Microphone (Arctis 7)' }));
		await waitFor(() => expect(meter).toHaveBeenCalledWith('Headset Microphone (Arctis 7)', true));
		const pop = await screen.findByRole('dialog', { name: 'Dene: Headset Microphone (Arctis 7)' });
		await fireEvent.click(within(pop).getByRole('button', { name: /Tamam/ }));
		expect(meter).toHaveBeenLastCalledWith('Headset Microphone (Arctis 7)', false);
	});

	it('sends an empty screen’s box to that screen to connect it', async () => {
		const onPick = vi.fn();
		render(SplitSetup, { props: props(onPick) });
		await fireEvent.click(screen.getByRole('button', { name: /Host seç/ }));
		await waitFor(() => expect(onPick).toHaveBeenCalledWith(1));
	});
});
