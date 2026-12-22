<script lang="ts">
	import { t } from '#lib/i18n.svelte.js';
	import type { Config } from '#lib/types.js';
	import TwoFactor from './TwoFactor.svelte';
	import PairedDevices from './PairedDevices.svelte';
	import { enforceOtpRule, otpToggle } from '#lib/otpRule.js';

	// Unattended access, the custom connect password and two-factor auth are backed by the
	// core Config (the host enforces all three). 2FA also covers unattended access: such a
	// connection skips the password but still has to send the authenticator code.
	let {
		config = $bindable(),
		toggleUnattended,
		saveConfig
	}: {
		config?: Config | null;
		toggleUnattended?: () => void;
		saveConfig?: () => void;
	} = $props();

	// The elevate-on-launch toggle only does anything on a Windows host (UAC), so only show it
	// there — a non-Windows host has no UAC to request.
	const IS_WINDOWS = typeof navigator !== 'undefined' && /Windows/i.test(navigator.userAgent);

	// The one-time password switch: unused while unattended access is on, and it can only be
	// off while a connect password is set (another way in). See `otpRule.ts`.
	const otp = $derived(otpToggle(config));
	function toggleOtp() {
		if (!config || otp.disabled) return;
		config.one_time_password = !otp.on;
		saveConfig?.();
	}
	function setConnectPw(v: string) {
		if (!config) return;
		config.connect_password = v;
		// Removing the password while the one-time password is off turns it back on.
		enforceOtpRule(config);
		saveConfig?.();
	}
</script>

<div class="subgroup">{t('settings.subAccess')}</div>
<div class="subdesc">{t('settings.subAccessDesc')}</div>
<div class="srow">
	<div class="st"><b>{t('settings.unattended')}</b><span>{t('settings.unattendedDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.unattended')} class:on={config?.unattended_access} aria-pressed={config?.unattended_access ?? false} onclick={() => toggleUnattended?.()}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.connectPw')}</b><span>{t('settings.connectPwDesc')}</span>
		<!-- Unattended access skips the password step entirely (`require_auth =
		     !unattended_access` in host.rs), so the host never consults this password.
		     Leaving it editable implied a protection that isn't applied. -->
		{#if config?.unattended_access}
			<span class="blocked">{t('settings.connectPwBlocked')}</span>
		{/if}
	</div>
	<div class="field" style="width:220px">
		{#if config}
			<input
				type="password"
				value={config.connect_password ?? ''}
				placeholder={t('settings.connectPwPlaceholder')}
				disabled={config.unattended_access}
				onchange={(e) => setConnectPw((e.currentTarget as HTMLInputElement).value.trim())}
				aria-label={t('settings.connectPw')}
			/>
		{/if}
	</div>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.otp')}</b><span>{t('settings.otpDesc')}</span>
		{#if otp.note === 'unattended'}
			<span class="blocked">{t('settings.otpUnattended')}</span>
		{:else if otp.note === 'needPassword'}
			<span class="blocked">{t('settings.otpNeedPw')}</span>
		{/if}
	</div>
	<button class="toggle" aria-label={t('settings.otp')} class:on={otp.on} aria-pressed={otp.on} disabled={otp.disabled} onclick={toggleOtp}><span class="knob"></span></button>
</div>
<TwoFactor bind:config {saveConfig} />
<div class="subgroup">{t('settings.subTrusted')}</div>
<div class="subdesc">{t('settings.subTrustedDesc')}</div>
<PairedDevices />
<div class="subgroup">{t('settings.subControl')}</div>
<div class="subdesc">{t('settings.subControlDesc')}</div>
<div class="srow">
	<div class="st"><b>{t('settings.remoteCursor')}</b><span>{t('settings.remoteCursorDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.remoteCursor')} class:on={config?.show_remote_cursor ?? true} aria-pressed={config?.show_remote_cursor ?? true} onclick={() => { if (config) { config.show_remote_cursor = !(config.show_remote_cursor ?? true); saveConfig?.(); } }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.startViewOnly')}</b><span>{t('settings.startViewOnlyDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.startViewOnly')} class:on={config?.start_view_only ?? false} aria-pressed={config?.start_view_only ?? false} onclick={() => { if (config) { config.start_view_only = !config.start_view_only; saveConfig?.(); } }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.connWindowForward')}</b><span>{t('settings.connWindowForwardDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.connWindowForward')} class:on={config?.connections_window_forward ?? false} aria-pressed={config?.connections_window_forward ?? false} onclick={() => { if (config) { config.connections_window_forward = !config.connections_window_forward; saveConfig?.(); } }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.watchOnly')}</b><span>{t('settings.watchOnlyDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.watchOnly')} class:on={config?.watch_only ?? false} aria-pressed={config?.watch_only ?? false} onclick={() => { if (config) { config.watch_only = !config.watch_only; saveConfig?.(); } }}><span class="knob"></span></button>
</div>
{#if IS_WINDOWS}
	<div class="srow">
		<div class="st"><b>{t('settings.requestAdmin')}</b><span>{t('settings.requestAdminDesc')}</span></div>
		<button class="toggle" aria-label={t('settings.requestAdmin')} class:on={config?.request_admin ?? true} aria-pressed={config?.request_admin ?? true} onclick={() => { if (config) { config.request_admin = !(config.request_admin ?? true); saveConfig?.(); } }}><span class="knob"></span></button>
	</div>
{/if}

<style>
	.srow {
		display: flex;
		align-items: center;
		gap: 20px;
		padding: 16px 0;
		border-bottom: 1px solid var(--border);
	}
	.st {
		flex: 1;
	}
	.st b {
		font-size: 14px;
		font-weight: 600;
		display: block;
	}
	.st span {
		font-size: 12.5px;
		color: var(--text-faint);
		margin-top: 3px;
		line-height: 1.45;
		display: block;
		max-width: 46ch;
	}
	.blocked {
		color: var(--warn, #b8860b) !important;
		font-size: 12px !important;
	}
	.toggle:disabled {
		opacity: 0.45;
		cursor: not-allowed;
	}
	.field {
		display: flex;
		align-items: center;
		gap: 8px;
		padding: 8px 12px;
		border: 1px solid var(--border);
		border-radius: 8px;
		background: var(--surface);
	}
	.field input {
		border: none;
		outline: none;
		background: transparent;
		color: var(--text);
		font-size: 13px;
		width: 100%;
	}
</style>
