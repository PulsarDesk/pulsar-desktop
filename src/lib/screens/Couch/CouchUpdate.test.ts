import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import { update } from '#lib/update.svelte.js';

const installUpdate = vi.fn(() => Promise.resolve());
vi.mock('#lib/updater.js', () => ({ installUpdate: () => installUpdate() }));

import CouchUpdate from './CouchUpdate.svelte';

const nav = { item: () => ({ destroy() {} }) } as never;

describe('Couch update sheet', () => {
	const show = (phase: typeof update.phase = 'idle') => {
		update.from = '0.46.0';
		update.to = '0.47.0';
		update.notes = '• Connections window stays in the taskbar';
		update.installable = true;
		update.available = true;
		update.phase = phase;
	};
	afterEach(() => {
		update.available = false;
		update.phase = 'idle';
	});

	it('shows the versions, the notes and Install first (the pad lands on it)', () => {
		show();
		render(CouchUpdate, { props: { nav, onClose: () => {} } });
		expect(screen.getByText('v0.47.0')).toBeInTheDocument();
		expect(screen.getByText(/taskbar/)).toBeInTheDocument();
		const [first] = screen.getAllByRole('button');
		expect(first).toHaveTextContent('Kur');
		expect(first).toHaveAttribute('data-navdefault');
	});

	it('installs on Install and closes on Close', async () => {
		show();
		const onClose = vi.fn();
		render(CouchUpdate, { props: { nav, onClose } });
		await fireEvent.click(screen.getByRole('button', { name: /Kur/ }));
		expect(installUpdate).toHaveBeenCalled();
		await fireEvent.click(screen.getByRole('button', { name: 'Kapat' }));
		expect(onClose).toHaveBeenCalled();
	});

	it('warns that installing ends the open sessions', () => {
		show();
		render(CouchUpdate, { props: { nav, openSessions: 2, onClose: () => {} } });
		expect(screen.getByText(/2 oturum kapanacak/)).toBeInTheDocument();
	});

	it('shows progress instead of the buttons while downloading', () => {
		show('downloading');
		render(CouchUpdate, { props: { nav, onClose: () => {} } });
		expect(screen.queryByRole('button')).not.toBeInTheDocument();
	});
});
