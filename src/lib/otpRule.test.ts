import { describe, expect, it } from 'vitest';
import { enforceOtpRule, otpActive, otpToggle } from './otpRule';

describe('one-time password switch', () => {
	it('defaults on for an old config without the field', () => {
		expect(otpActive({ unattended_access: false, connect_password: '' })).toBe(true);
		expect(otpToggle({ unattended_access: false, connect_password: 'pw' })).toEqual({ on: true, disabled: false, note: null });
	});

	it('is off and locked while unattended access is on', () => {
		const c = { unattended_access: true, connect_password: 'pw', one_time_password: true };
		expect(otpToggle(c)).toEqual({ on: false, disabled: true, note: 'unattended' });
		expect(otpActive(c)).toBe(false);
	});

	it('stays on and locked without a connect password', () => {
		const c = { unattended_access: false, connect_password: '', one_time_password: false };
		expect(otpToggle(c)).toEqual({ on: true, disabled: true, note: 'needPassword' });
	});

	it('can be off with a connect password', () => {
		const c = { unattended_access: false, connect_password: 'pw', one_time_password: false };
		expect(otpToggle(c)).toEqual({ on: false, disabled: false, note: null });
		expect(otpActive(c)).toBe(false);
	});

	it('comes back on when the password is removed', () => {
		const c = { unattended_access: false, connect_password: 'pw', one_time_password: false };
		expect(enforceOtpRule(c)).toBe(false);
		c.connect_password = '';
		expect(enforceOtpRule(c)).toBe(true);
		expect(c.one_time_password).toBe(true);
	});
});
