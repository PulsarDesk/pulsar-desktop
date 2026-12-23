import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import DriverRow from './DriverRow.svelte';
import { api } from '#lib/api.js';

describe.each([
	['usbip', 'Sanal DualSense sürücüsü'],
	['vigem', 'Sanal oyun kolu sürücüsü']
] as const)('the %s driver row', (driver, title) => {

	it('is hidden while the driver works', async () => {
		render(DriverRow, { driver });
		await new Promise((r) => setTimeout(r));
		expect(screen.queryByText(title)).toBeNull();
	});

	it('repairs on request and tells how it ended', async () => {
		const status = vi
			.spyOn(api, 'driverStatus')
			.mockResolvedValueOnce({ state: 'repair', reason: null })
			.mockResolvedValue({ state: 'ok', reason: null });
		const repair = vi.spyOn(api, 'driverRepair').mockResolvedValue('driver.out.done');
		render(DriverRow, { driver });
		await fireEvent.click(await screen.findByRole('button', { name: 'Sürücüyü onar' }));
		expect(await screen.findByText('Sürücü çalışıyor.')).toBeTruthy();
		expect(repair.mock.calls).toEqual([[driver]]);
		expect(screen.queryByRole('button', { name: 'Sürücüyü onar' })).toBeNull();
		status.mockRestore();
		repair.mockRestore();
	});

	it('a refused admin prompt leaves the button', async () => {
		const status = vi.spyOn(api, 'driverStatus').mockResolvedValue({ state: 'repair', reason: null });
		const repair = vi.spyOn(api, 'driverRepair').mockResolvedValue('driver.out.declined');
		render(DriverRow, { driver });
		await fireEvent.click(await screen.findByRole('button', { name: 'Sürücüyü onar' }));
		expect(await screen.findByText(/yönetici izni verilmedi/)).toBeTruthy();
		expect(screen.getByRole('button', { name: 'Sürücüyü onar' })).toBeTruthy();
		status.mockRestore();
		repair.mockRestore();
	});

	it('says why when a repair cannot help', async () => {
		const status = vi.spyOn(api, 'driverStatus').mockResolvedValue({ state: 'blocked', reason: 'driver.out.usbBoot' });
		render(DriverRow, { driver });
		expect(await screen.findByText(/USB diskten çalışıyor/)).toBeTruthy();
		expect(screen.queryByRole('button', { name: 'Sürücüyü onar' })).toBeNull();
		status.mockRestore();
	});
});
