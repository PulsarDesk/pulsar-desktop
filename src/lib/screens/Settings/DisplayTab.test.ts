import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import DisplayTab from './DisplayTab.svelte';
import { ui } from '#lib/settings.svelte.js';
import { api } from '#lib/api.js';

afterEach(() => {
	vi.restoreAllMocks();
});

describe('Settings → Görüntü → touchpad gestures', () => {
	it('toggles sending 3/4-finger touchpad gestures to the host (default on)', async () => {
		ui.touchpadGestures = true;
		render(DisplayTab, {
			props: { config: null, detected: [], saveConfig: () => {}, toggleTransmit: () => {}, toggleMute: () => {} }
		});
		const btn = await screen.findByRole('button', { name: 'Touchpad hareketlerini gönder' });
		expect(btn).toHaveAttribute('aria-pressed', 'true');
		await fireEvent.click(btn);
		expect(ui.touchpadGestures).toBe(false);
		expect(btn).toHaveAttribute('aria-pressed', 'false');
		await fireEvent.click(btn);
		expect(ui.touchpadGestures).toBe(true);
	});
});

describe('Settings → Display → host audio app exclusions', () => {
	it('hides the row when per-app exclusion is unsupported', async () => {
		vi.spyOn(api, 'hostAudioApps').mockResolvedValue({ supported: false, apps: [] });
		render(DisplayTab, {
			props: { config: null, detected: [], saveConfig: () => {}, toggleTransmit: () => {}, toggleMute: () => {} }
		});
		await new Promise((r) => setTimeout(r, 0));
		expect(screen.queryByPlaceholderText('discord.exe')).toBeNull();
	});

	it('toggles an active app and adds a custom executable to ui.mutedAudioApps', async () => {
		ui.mutedAudioApps = [];
		const listSpy = vi.spyOn(api, 'hostAudioApps').mockResolvedValue({
			supported: true,
			apps: [
				{ key: 'Discord.exe', name: 'Discord', muted: false, voice: true },
				{ key: 'ASBR.exe', name: 'ASBR', muted: false, voice: false }
			]
		});
		const muteSpy = vi.spyOn(api, 'setHostAudioAppMuted').mockResolvedValue(undefined);

		render(DisplayTab, {
			props: { config: null, detected: [], saveConfig: () => {}, toggleTransmit: () => {}, toggleMute: () => {} }
		});

		const discordBtn = await screen.findByRole('button', { name: /Discord/ });
		expect(discordBtn).toHaveAttribute('aria-pressed', 'false');

		// Update mock so the post-toggle refresh sees Discord muted.
		listSpy.mockResolvedValue({
			supported: true,
			apps: [
				{ key: 'Discord.exe', name: 'Discord', muted: true, voice: true },
				{ key: 'ASBR.exe', name: 'ASBR', muted: false, voice: false }
			]
		});
		await fireEvent.click(discordBtn);
		expect(muteSpy).toHaveBeenCalledWith('Discord.exe', true);
		expect(ui.mutedAudioApps).toContain('discord.exe');

		// Adding a custom executable without ".exe" appends ".exe" and excludes it.
		const input = screen.getByPlaceholderText('discord.exe') as HTMLInputElement;
		await fireEvent.input(input, { target: { value: 'telegram' } });
		await fireEvent.submit(input.closest('form')!);
		expect(muteSpy).toHaveBeenCalledWith('telegram.exe', true);
		expect(ui.mutedAudioApps).toContain('telegram.exe');
	});
});
