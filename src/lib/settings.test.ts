// @vitest-environment node
// (No DOM needed — these helpers are pure logic; avoids jsdom ESM issues.)
import { describe, it, expect } from 'vitest';
import { swapLivePads, rankAmong, moveAmong, ds5ModeSelected } from './settings.svelte';

describe('swapLivePads', () => {
	it('swaps two existing entries', () => {
		const order = ['aaa', 'bbb', 'ccc'];
		expect(swapLivePads(order, ['aaa', 'bbb', 'ccc'], 0, 1)).toBe(true);
		expect(order).toEqual(['bbb', 'aaa', 'ccc']);
	});

	it('returns false for same index or negative indices', () => {
		const order = ['aaa', 'bbb'];
		expect(swapLivePads(order, ['aaa', 'bbb'], 1, 1)).toBe(false);
		expect(swapLivePads(order, ['aaa', 'bbb'], -1, 0)).toBe(false);
		expect(order).toEqual(['aaa', 'bbb']);
	});

	it('maps overlay rows to connected pads, skipping stale entries', () => {
		// OLD is not plugged in: rows are A (0) and B (1).
		const order = ['OLD', 'A', 'B'];
		expect(swapLivePads(order, ['A', 'B'], 0, 1)).toBe(true);
		expect(order).toEqual(['OLD', 'B', 'A']);
	});

	it('appends connected pads missing from the order, never empty entries', () => {
		const order: string[] = [];
		expect(swapLivePads(order, ['p0', 'p1'], 0, 1)).toBe(true);
		expect(order).toEqual(['p1', 'p0']);
		const o2 = ['a'];
		expect(swapLivePads(o2, ['a'], 0, 2)).toBe(false);
		expect(o2).toEqual(['a']);
	});
});

describe('rankAmong', () => {
	it('skips entries of pads never seen', () => {
		expect(rankAmong(['OLD1', 'OLD2', 'A'], ['A'], 'A')).toBe(0);
		expect(rankAmong(['B', 'OLD', 'A'], ['A', 'B'], 'A')).toBe(1);
	});

	it('ranks pads missing from the order after it', () => {
		expect(rankAmong(['A'], ['A', 'N'], 'N')).toBe(1);
	});
});

describe('moveAmong', () => {
	it('swaps with the nearest known pad across stale entries', () => {
		const order = ['A', 'OLD', 'B'];
		expect(moveAmong(order, ['A', 'B'], 'B', -1)).toBe(true);
		expect(order).toEqual(['B', 'OLD', 'A']);
	});

	it('does nothing at the ends', () => {
		const order = ['A', 'OLD'];
		expect(moveAmong(order, ['A'], 'A', 1)).toBe(false);
		expect(moveAmong(order, ['A'], 'A', -1)).toBe(false);
		expect(order).toEqual(['A', 'OLD']);
	});
});

describe('ds5ModeSelected', () => {
	it('shows a stored auto as On for features that are never shed', () => {
		expect(ds5ModeSelected(false, 'auto', 'on')).toBe(true);
		expect(ds5ModeSelected(false, 'auto', 'off')).toBe(false);
		expect(ds5ModeSelected(false, 'off', 'off')).toBe(true);
		expect(ds5ModeSelected(true, 'auto', 'on')).toBe(false);
		expect(ds5ModeSelected(true, 'auto', 'auto')).toBe(true);
	});
});
