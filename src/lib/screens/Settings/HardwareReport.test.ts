import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import GeneralTab from './GeneralTab.svelte';
import HardwareReport from './HardwareReport.svelte';
import { gamingNav } from '#lib/gamepadNav.svelte.js';
import { api } from '#lib/api.js';
import { caps } from '#lib/caps.svelte.js';
import type { LocalCaps } from '#lib/api.types.js';

const writeText = vi.fn<(text: string) => Promise<void>>();

async function open() {
	render(GeneralTab);
	await fireEvent.click(await screen.findByRole('button', { name: 'Donanım raporunu kopyala' }));
	return screen.findByRole('dialog', { name: 'Donanım raporu' });
}

describe('Settings → Genel → hardware report', () => {
	beforeEach(() => {
		vi.restoreAllMocks();
		caps.v = null;
		writeText.mockReset().mockResolvedValue();
		Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true });
	});

	it('copies the report, shows the same text and confirms', async () => {
		vi.spyOn(api, 'hardwareReport').mockResolvedValue('Pulsar hardware report\nGPU: X');
		const dialog = await open();
		await screen.findByText('Kopyalandı');
		expect(writeText).toHaveBeenCalledExactlyOnceWith('Pulsar hardware report\nGPU: X');
		expect(dialog.querySelector('pre')?.textContent).toBe('Pulsar hardware report\nGPU: X');
	});

	it('refreshes when the startup probe ends, without touching the clipboard again', async () => {
		const report = vi.spyOn(api, 'hardwareReport').mockResolvedValue('not probed yet');
		const dialog = await open();
		await screen.findByText('Kopyalandı');
		report.mockResolvedValue('nvenc ok');
		caps.v = { platform: 'windows', encoders: [], decoders: [] } as unknown as LocalCaps;
		await waitFor(() => expect(dialog.querySelector('pre')?.textContent).toBe('nvenc ok'));
		expect(writeText).toHaveBeenCalledTimes(1);
		expect(screen.queryByText('Kopyalandı')).toBeNull();
		await fireEvent.click(screen.getByRole('button', { name: 'Yeniden kopyala' }));
		await screen.findByText('Kopyalandı');
		expect(writeText).toHaveBeenLastCalledWith('nvenc ok');
	});

	it('opens the GitHub form only on request', async () => {
		const form = vi.spyOn(api, 'openHardwareReportForm').mockResolvedValue();
		await open();
		expect(form).not.toHaveBeenCalled();
		await fireEvent.click(screen.getByRole('button', { name: 'GitHub formunu aç' }));
		expect(form).toHaveBeenCalledTimes(1);
	});

	it('gives the controller B button back when it closes', async () => {
		const push = vi.spyOn(gamingNav, 'pushBack');
		const pop = vi.spyOn(gamingNav, 'popBack');
		const onClose = vi.fn();
		const { unmount } = render(HardwareReport, { onClose, padNav: true });
		await screen.findByText('Kopyalandı');
		const back = push.mock.calls[0][0];
		back();
		expect(onClose).toHaveBeenCalledTimes(1);
		unmount();
		expect(pop).toHaveBeenCalledWith(back);
	});

	it('says so when there is no report', async () => {
		vi.spyOn(api, 'hardwareReport').mockRejectedValue('x');
		await open();
		await screen.findByRole('alert');
		expect(writeText).not.toHaveBeenCalled();
		expect(screen.getByRole('button', { name: 'Yeniden kopyala' })).toBeDisabled();
	});
});
