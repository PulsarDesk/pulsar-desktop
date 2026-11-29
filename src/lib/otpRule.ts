// The host's one-time-password switch (Settings → Security). Mirrors pulsar-core
// `Config::otp_active` / `otp_can_disable` / `enforce_otp_rule` — the Rust side enforces the
// same rule on every `set_config`, this keeps the UI in step without a round trip.

import type { Config } from './types';

type OtpFields = Pick<Config, 'unattended_access' | 'connect_password' | 'one_time_password'>;

/** The switch's stored value (a config written before it existed = on). */
export function otpSwitch(c: Partial<OtpFields> | null | undefined): boolean {
	return c?.one_time_password ?? true;
}

/** The host issues and accepts a one-time password right now. */
export function otpActive(c: Partial<OtpFields> | null | undefined): boolean {
	return !c?.unattended_access && otpSwitch(c);
}

/** What the Settings switch shows: its state, whether it can be flipped, and why not. */
export function otpToggle(c: Partial<OtpFields> | null | undefined): {
	on: boolean;
	disabled: boolean;
	note: 'unattended' | 'needPassword' | null;
} {
	if (c?.unattended_access) return { on: false, disabled: true, note: 'unattended' };
	const on = otpSwitch(c);
	// Off needs another way in: a connect password. Without one it stays on and locked.
	if (!c?.connect_password) return { on: true, disabled: true, note: 'needPassword' };
	return { on, disabled: false, note: null };
}

/** Turn the one-time password back on when no connect password is left. True = changed. */
export function enforceOtpRule(c: OtpFields): boolean {
	if (c.one_time_password === false && !c.connect_password) {
		c.one_time_password = true;
		return true;
	}
	return false;
}
