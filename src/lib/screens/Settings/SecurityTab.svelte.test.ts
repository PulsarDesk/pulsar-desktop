import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import { flushSync } from 'svelte';
import SecurityTab from './SecurityTab.svelte';
import type { Config } from '#lib/types.js';

// The one-time password switch (Settings → Security): unused with unattended access, and
// only switchable off while a connect password is set.
function setup(over: Partial<Config>) {
	const config = $state({
		unattended_access: false,
		connect_password: '',
		one_time_password: true,
		totp_secret: '',
		...over
	} as Config);
	const saveConfig = vi.fn();
	render(SecurityTab, { props: { config, saveConfig } });
	const toggle = () => screen.getByRole('button', { name: 'Tek seferlik şifre' });
	return { config, saveConfig, toggle };
}

describe('Security tab one-time password switch', () => {
	it('stays on and disabled without a connect password', async () => {
		const { toggle, saveConfig } = setup({});
		expect(toggle()).toBeDisabled();
		expect(toggle()).toHaveAttribute('aria-pressed', 'true');
		expect(screen.getByText('Önce bir bağlantı şifresi belirle.')).toBeInTheDocument();
		await fireEvent.click(toggle());
		expect(saveConfig).not.toHaveBeenCalled();
	});

	it('shows off and disabled while unattended access is on', () => {
		const { toggle } = setup({ unattended_access: true, connect_password: 'pw' });
		expect(toggle()).toBeDisabled();
		expect(toggle()).toHaveAttribute('aria-pressed', 'false');
		expect(screen.getByText('Gözetimsiz erişimle kullanılmaz.')).toBeInTheDocument();
	});

	it('switches off with a connect password and saves', async () => {
		const { toggle, config, saveConfig } = setup({ connect_password: 'pw' });
		expect(toggle()).not.toBeDisabled();
		await fireEvent.click(toggle());
		expect(config.one_time_password).toBe(false);
		expect(saveConfig).toHaveBeenCalledTimes(1);
		flushSync();
		expect(toggle()).toHaveAttribute('aria-pressed', 'false');
	});

	it('turns back on when the connect password is removed', async () => {
		const { toggle, config, saveConfig } = setup({ connect_password: 'pw', one_time_password: false });
		const input = screen.getByLabelText('Bağlantı şifresi') as HTMLInputElement;
		input.value = '';
		await fireEvent.change(input);
		expect(config.connect_password).toBe('');
		expect(config.one_time_password).toBe(true);
		expect(saveConfig).toHaveBeenCalled();
		flushSync();
		expect(toggle()).toBeDisabled();
		expect(toggle()).toHaveAttribute('aria-pressed', 'true');
	});
});
