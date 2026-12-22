import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import RelayAuthModal from './RelayAuthModal.svelte';
import { relayAuth, promptRelayAuth, markRelayAuthFailed } from '#lib/relayAuth.svelte.js';
import { t } from '#lib/i18n.svelte.js';

describe('RelayAuthModal', () => {
	it('tells a relay that checks no logins for now from a wrong password', async () => {
		const onSubmit = vi.fn();
		promptRelayAuth(true, false, 'relay.example:21116');
		render(RelayAuthModal, { props: { onSubmit } });
		await fireEvent.input(screen.getByLabelText(t('relayAuth.password')), { target: { value: 'geheim' } });
		await fireEvent.click(screen.getByRole('button', { name: t('relayAuth.connect') }));
		expect(onSubmit).toHaveBeenCalledWith('geheim', '');
		expect(relayAuth.busy).toBe(true);

		markRelayAuthFailed(true);
		expect(await screen.findByText(t('relayAuth.throttled'))).toBeInTheDocument();
		expect(screen.queryByText(t('relayAuth.failed'))).not.toBeInTheDocument();
		expect(relayAuth.busy).toBe(false);

		markRelayAuthFailed();
		expect(await screen.findByText(t('relayAuth.failed'))).toBeInTheDocument();
		expect(screen.queryByText(t('relayAuth.throttled'))).not.toBeInTheDocument();

		// A new prompt starts without either.
		promptRelayAuth(true, false, 'relay.example:21116');
		expect([relayAuth.failed, relayAuth.throttled]).toEqual([false, false]);
	});
});
