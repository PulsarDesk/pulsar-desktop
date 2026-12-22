import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';

const row = (sid: number, view_only: boolean) => ({ sid, peer: '641724395', since_ms: 1, view_only });
let host = [row(1, false), row(2, false)];
let changed: (() => void) | undefined;

vi.mock('#lib/api.js', async (importOriginal) => {
	const orig = await importOriginal<typeof import('#lib/api.js')>();
	return {
		...orig,
		api: {
			...orig.api,
			callStates: vi.fn(async () => []),
			listConnections: vi.fn(async () => host),
			setViewOnly: vi.fn(async (_sid: number, on: boolean) => {
				// A paired device: the host changes all its sessions.
				host = host.map((r) => ({ ...r, view_only: on }));
			})
		},
		onConnectionsChanged: vi.fn(async (cb: () => void) => {
			changed = cb;
			return () => {};
		})
	};
});

import Connections from './Connections.svelte';
import { api } from '#lib/api.js';

describe('Connections window: control', () => {
	it('follows the host: all panes of a blocked device, and an allow in Settings', async () => {
		render(Connections);
		const buttons = await screen.findAllByRole('button', { name: 'Kontrolü engelle' });
		expect(buttons).toHaveLength(2);
		await fireEvent.click(buttons[0]);
		expect(api.setViewOnly).toHaveBeenCalledWith(1, true);
		await waitFor(() => expect(screen.getAllByText('Yalnızca izliyor')).toHaveLength(2));
		host = host.map((r) => ({ ...r, view_only: false }));
		changed?.();
		await waitFor(() => expect(screen.queryByText('Yalnızca izliyor')).not.toBeInTheDocument());
	});
});
