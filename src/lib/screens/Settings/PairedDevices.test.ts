import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, waitFor, within } from '@testing-library/svelte';
import PairedDevices from './PairedDevices.svelte';
import { api, type PairedDevice } from '#lib/api.js';
import tr from '#lib/i18n/tr.json';
import en from '#lib/i18n/en.json';
import ru from '#lib/i18n/ru.json';
import kk from '#lib/i18n/kk.json';
import zh from '#lib/i18n/zh.json';

const dev = (over: Partial<PairedDevice>): PairedDevice => ({
	key: 'cd'.repeat(32),
	fingerprint: 'cdcd cdcd cdcd cdcd',
	name: 'Eski Tablet',
	id: '111 222 333',
	pairedAt: 1_762_000_000_000,
	lastSeen: 0,
	blocked: true,
	paired: true,
	...over
});

describe('a device whose control is blocked', () => {
	afterEach(() => vi.restoreAllMocks());

	it('shows the block and gives control back', async () => {
		let blocked = true;
		vi.spyOn(api, 'listPairedDevices').mockImplementation(async () => [
			dev({ blocked }),
			dev({ key: 'ef'.repeat(32), name: 'Ofis', blocked: false })
		]);
		const allow = vi.spyOn(api, 'allowPairedDevice').mockImplementation(async () => !(blocked = false));
		render(PairedDevices);
		expect(await screen.findByText('Sen izin verene kadar kontrol engelli')).toBeInTheDocument();
		expect(screen.queryByRole('button', { name: 'Kontrole izin ver: Ofis' })).not.toBeInTheDocument();
		await fireEvent.click(screen.getByRole('button', { name: 'Kontrole izin ver: Eski Tablet' }));
		expect(allow).toHaveBeenCalledWith('cd'.repeat(32));
		await waitFor(() => expect(screen.queryByText('Sen izin verene kadar kontrol engelli')).not.toBeInTheDocument());
		// Focus stays in the same row for keyboard and gamepad.
		await waitFor(() => expect(screen.getByRole('button', { name: 'Kaldır: Eski Tablet' })).toHaveFocus());
	});

	it('says when the device unpaired itself, and that removing lifts the block', async () => {
		vi.spyOn(api, 'listPairedDevices').mockResolvedValue([dev({ paired: false })]);
		render(PairedDevices);
		expect(await screen.findByText(/Eşleşmeyi kendisi kaldırdı/)).toBeInTheDocument();
		await fireEvent.click(screen.getByRole('button', { name: 'Kaldır: Eski Tablet' }));
		expect(await screen.findByText(/Kontrol engeli de kalkar/)).toBeInTheDocument();
	});

	it('says when the change could not be saved', async () => {
		vi.spyOn(api, 'listPairedDevices').mockResolvedValue([dev({})]);
		vi.spyOn(api, 'allowPairedDevice').mockRejectedValue('disk');
		render(PairedDevices);
		await fireEvent.click(await screen.findByRole('button', { name: 'Kontrole izin ver: Eski Tablet' }));
		expect(await screen.findByRole('alert')).toHaveTextContent('Değişiklik kaydedilemedi');
	});

	it('has its texts in every language', () => {
		for (const d of [tr, en, ru, kk, zh] as Record<string, string>[])
			for (const k of ['Blocked', 'Left', 'Allow', 'AllowFailed', 'RevokeBlocked']) expect(d[`settings.paired${k}`], k).toBeTruthy();
	});
});

describe('Settings → Güvenlik → paired devices', () => {
	// The browser mock's pairing store is shared across tests: cancel first, then remove.
	it('keeps the device when the confirm is cancelled', async () => {
		render(PairedDevices);
		await fireEvent.click(await screen.findByRole('button', { name: 'Kaldır: Salon Laptopu' }));
		const dialog = await screen.findByRole('dialog', { name: 'Eşleşmeyi kaldır' });
		await fireEvent.click(within(dialog).getByRole('button', { name: 'İptal' }));
		expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
		expect(screen.getByText('Salon Laptopu')).toBeInTheDocument();
	});

	it('lists the paired clients and revokes one after confirming', async () => {
		render(PairedDevices);
		expect(await screen.findByText('Salon Laptopu')).toBeInTheDocument();
		expect(screen.getByText(/641 724 395 · abab abab abab abab/)).toBeInTheDocument();
		await fireEvent.click(screen.getByRole('button', { name: 'Kaldır: Salon Laptopu' }));
		// Nothing is removed until the dialog is confirmed.
		const dialog = await screen.findByRole('dialog', { name: 'Eşleşmeyi kaldır' });
		expect(screen.getByText('Salon Laptopu')).toBeInTheDocument();
		await fireEvent.click(within(dialog).getByRole('button', { name: 'Kaldır' }));
		expect(await screen.findByText('Eşleşmiş cihaz yok.')).toBeInTheDocument();
		expect(screen.queryByText('Salon Laptopu')).not.toBeInTheDocument();
	});
});
