import { describe, it, expect } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import ReadyInfo from './ReadyInfo.svelte';

describe('Ready badge connection info', () => {
	const props = { online: true, connecting: false, localIp: '192.168.1.10', nodePort: 50311 };

	it('opens on hover and on keyboard focus, and closes on Escape', async () => {
		render(ReadyInfo, { props });
		const badge = screen.getByText('Hazır');
		expect(screen.queryByRole('tooltip')).toBeNull();

		await fireEvent.mouseEnter(badge);
		const tip = await screen.findByRole('tooltip');
		expect(tip).toHaveTextContent('ML-KEM-1024 + ML-DSA-87');
		expect(tip).toHaveTextContent('192.168.1.10:50311');
		expect(badge.getAttribute('aria-describedby')).toBe(tip.id);

		await fireEvent.keyDown(window, { key: 'Escape' });
		expect(screen.queryByRole('tooltip')).toBeNull();

		await fireEvent.focus(badge);
		expect(await screen.findByRole('tooltip')).toBeInTheDocument();
	});
});
