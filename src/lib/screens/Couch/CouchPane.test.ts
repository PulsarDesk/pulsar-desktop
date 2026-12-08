import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import CouchPane from './CouchPane.svelte';
import { _resetCouch, recordGamePlay } from '#lib/couchStore.svelte.js';

describe('Couch split pane', () => {
	beforeEach(() => _resetCouch());

	it('streams a recent game into its own pane with one press', async () => {
		recordGamePlay('641724395', 'g1', 'Forza Horizon');
		const onConnect = vi.fn();
		render(CouchPane, { props: { index: 1, focused: true, onConnect } });
		expect(screen.getByText('2')).toBeInTheDocument();
		await fireEvent.click(screen.getByRole('button', { name: /Forza Horizon/ }));
		expect(onConnect).toHaveBeenCalledWith(1, { name: 'Forza Horizon', id: '641724395' }, 'game', 'g1');
	});
});
