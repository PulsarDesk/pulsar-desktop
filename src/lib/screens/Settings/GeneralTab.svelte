<script lang="ts">
	import Icon from '#lib/Icon.svelte';
	import type { Config } from '#lib/types.js';
	import { ui, saveUi, CLIENT_AWAKE_MODES, type ClientAwake } from '#lib/settings.svelte.js';
	import { t, i18n, setLang, LANGS } from '#lib/i18n.svelte.js';
	import { theme, setDark } from '#lib/theme.svelte.js';
	import { api, isTauri } from '#lib/api.js';
	import type { SharedModeStatus } from '#lib/api.types.js';
	import { sharedErrorKey, sharedNoAccessKey } from '#lib/sharedMode.js';
	import { checkNow } from '#lib/updater.js';
	import { SHORTCUT_KEYS, pushShortcuts } from '#lib/windowShortcuts.js';
	import HardwareReport from './HardwareReport.svelte';
	import pkg from '../../../../package.json';
	import { couchStartSound } from '#lib/screens/Couch/feedback.js';

	// Start with the computer (+ in the background): read from the OS (it is the source of
	// truth — an installer or another Pulsar may have changed it), written on toggle.
	let autostart = $state(false);
	let autostartBg = $state(false);
	let autostartErr = $state('');
	$effect(() => {
		if (!isTauri) return;
		api.autostartStatus()
			.then(([on, bg]) => {
				autostart = on;
				autostartBg = bg;
			})
			.catch(() => {});
	});
	function applyAutostart(on: boolean, bg: boolean) {
		autostartErr = '';
		const prev = [autostart, autostartBg];
		autostart = on;
		autostartBg = bg;
		api.setAutostart(on, bg).catch((e) => {
			[autostart, autostartBg] = prev;
			autostartErr = String(e);
		});
	}

	let {
		config = $bindable(),
		saveConfig,
		setAvatar,
		padNav = false
	}: {
		config: Config | null;
		saveConfig: () => void;
		setAvatar: (mode: string) => void;
		/** Shown inside the gaming-mode shell: dialogs must work with a controller. */
		padNav?: boolean;
	} = $props();

	let hwReport = $state(false);

	// The shipped version comes from the Tauri shell (tauri.conf / Cargo.toml);
	// the browser mock falls back to package.json's.
	let version = $state(pkg.version);
	if (isTauri) {
		import('@tauri-apps/api/app')
			.then((m) => m.getVersion())
			.then((v) => (version = v))
			.catch(() => {});
	}

	// "Check now": one update check on request (also with automatic checks off). A newer
	// release opens the update window; otherwise the result shows next to the version.
	let checking = $state(false);
	let checkMsg = $state('');
	async function runCheckNow() {
		checking = true;
		checkMsg = '';
		const r = await checkNow();
		checking = false;
		if (r === 'latest') checkMsg = t('settings.upToDate');
		else if (r === 'error') checkMsg = t('settings.checkFailed');
	}

	// App log directory (file logging is always on; this is where a black-screen
	// report comes from). The path is shown so it can be found even when no file
	// manager opens.
	let logDir = $state('');
	let received = $state('');
	$effect(() => {
		api.receivedFolder().then((p) => (received = p)).catch(() => {});
	});
	const pickReceived = (reset: boolean) =>
		api
			.pickReceivedFolder(reset)
			.then((p) => (received = p))
			.catch((e) => (receivedErr = String(e)));
	let receivedErr = $state('');
	if (isTauri) {
		api.logDirPath()
			.then((p) => (logDir = p))
			.catch(() => {});
	}
	function openLogs() {
		api.openLogDir()
			.then((p) => (logDir = p))
			.catch(() => {});
	}

	// "Shared Pulsar for all users": one device ID / config / pairings for the whole PC
	// (machine-wide, admin-only files) instead of one per Windows user. Changing it restarts
	// Pulsar; other users' Pulsar follows on its next start.
	let shared = $state<SharedModeStatus | null>(null);
	let sharedBusy = $state(false);
	let sharedErr = $state('');
	api.sharedModeStatus()
		.then((s) => (shared = s))
		.catch(() => {});
	const sharedNote = $derived.by(() => {
		if (sharedErr) return sharedErr;
		if (!shared) return '';
		if (shared.noAccess) return t(sharedNoAccessKey(!!shared.unix));
		if (shared.enabled !== shared.active) return t('settings.restartRequired');
		if (shared.active && !shared.held)
			return shared.holder ? t('shared.standbyUser', { user: shared.holder }) : t('shared.standby');
		return '';
	});
	function toggleShared() {
		if (!shared || sharedBusy) return;
		const next = !shared.enabled;
		sharedBusy = true;
		sharedErr = '';
		// On success the app restarts itself; the browser mock just flips.
		api.setSharedMode(next)
			.then(() => {
				if (shared) shared = { ...shared, enabled: next };
			})
			.catch((e) => {
				const msg = e instanceof Error ? e.message : String(e);
				sharedErr = t(sharedErrorKey(msg, !!shared?.unix));
			})
			.finally(() => (sharedBusy = false));
	}

	// Display name defaults: an unset name falls back to the OS user's name on the
	// wire (host.rs/play.rs already do this), so the input mirrors that — the OS
	// name is the PLACEHOLDER, and a value equal to it (or the core's placeholder
	// "Pulsar Device", saved by older versions in Turkish) renders as empty instead of looking like a custom choice.
	// A name equal to the machine HOSTNAME is replaced by the OS name on the wire too
	// (util::announce_name), so it must not show as a custom value either — it did, and the
	// field said "desktop-ab12cd" while peers saw the user's real name.
	let userName = $state('');
	let hostName = $state('');
	api.deviceUserName().then((n) => (userName = n)).catch(() => {});
	api.deviceHostName().then((n) => (hostName = n)).catch(() => {});
	const shownName = $derived.by(() => {
		const v = (config?.device_name ?? '').trim();
		const isHost = !!hostName && v.toLowerCase() === hostName.toLowerCase();
		return v === userName || v === 'Pulsar Device' || v === 'Pulsar Cihazı' || isHost ? '' : v;
	});
	// Identity image preview: what peers will actually receive for the chosen mode.
	let avatarPrev = $state<string | null>(null);
	let avatarLoading = $state(false);
	$effect(() => {
		const mode = config?.avatar_mode ?? 'user';
		let live = true;
		avatarLoading = true;
		api.avatarPreview(mode)
			.then((u) => live && (avatarPrev = u))
			.catch(() => live && (avatarPrev = null))
			.finally(() => live && (avatarLoading = false));
		return () => (live = false);
	});

	function onNameChange(e: Event) {
		if (!config) return;
		config.device_name = (e.currentTarget as HTMLInputElement).value.trim();
		saveConfig();
	}

	// App-UI hardware acceleration (webview GPU compositing) — distinct from video encode/decode.
	// The toggle shows the effective state (the per-device default when no explicit pref is set);
	// changing it persists a preference that applies after an app restart.
	let defaultHwaccel = $state(true);
	let hwaccelChanged = $state(false);
	if (isTauri) api.defaultUiHwaccel().then((v) => (defaultHwaccel = v)).catch(() => {});
	const hwaccelOn = $derived(config?.ui_hardware_accel ?? defaultHwaccel);
	function toggleHwaccel() {
		if (!config) return;
		config.ui_hardware_accel = !hwaccelOn;
		saveConfig();
		hwaccelChanged = true;
	}
</script>

<div class="subgroup">{t('settings.subProfile')}</div>
<div class="subdesc">{t('settings.subProfileDesc')}</div>
<div class="srow">
	<div class="st"><b>{t('settings.language')}</b><span>{t('settings.languageDesc')}</span></div>
	<div class="seg">
		{#each LANGS as l (l.value)}
			<button class:active={i18n.lang === l.value} onclick={() => setLang(l.value)}>{l.label}</button>
		{/each}
	</div>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.displayName')}</b><span>{t('settings.displayNameDesc')}</span></div>
	<div class="field" style="width:220px">
		<Icon name="devices" size={15} />
		{#if config}
			<input
				value={shownName}
				placeholder={userName}
				onchange={onNameChange}
				aria-label={t('settings.displayName')}
			/>
		{/if}
	</div>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.avatar')}</b><span>{t('settings.avatarDesc')}</span></div>
	<div
		class="avprev"
		class:loading={avatarLoading}
		title={avatarPrev ? t('settings.avatarPreview') : t('settings.avatarNone')}
	>
		{#if avatarPrev}<img src={avatarPrev} alt={t('settings.avatarPreview')} />{:else}<Icon name="x" size={14} />{/if}
	</div>
	<div class="seg">
		{#each [['user', t('settings.avatarUser')], ['wallpaper', t('settings.avatarWall')], ['anonymous', t('settings.avatarAnon')]] as [v, l] (v)}
			<button class:active={config?.avatar_mode === v} onclick={() => setAvatar(v)}>{l}</button>
		{/each}
	</div>
</div>
<div class="subgroup">{t('settings.subApp')}</div>
<div class="subdesc">{t('settings.subAppDesc')}</div>
<div class="srow">
	<div class="st"><b>{t('settings.darkTheme')}</b><span>{t('settings.darkThemeDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.darkTheme')} class:on={theme.dark} aria-pressed={theme.dark} onclick={() => setDark(!theme.dark)}><span class="knob"></span></button>
</div>
{#if shared?.supported}
	<div class="srow">
		<div class="st">
			<b>{t('settings.sharedMode')}</b>
			<span>{t(shared.unix ? 'settings.sharedModeDescUnix' : 'settings.sharedModeDesc')}{#if sharedNote} <strong class="restart">· {sharedNote}</strong>{/if}</span>
		</div>
		<button class="toggle" aria-label={t('settings.sharedMode')} class:on={shared.enabled} aria-pressed={shared.enabled} disabled={sharedBusy} onclick={toggleShared}><span class="knob"></span></button>
	</div>
{/if}
<div class="srow">
	<div class="st"><b>{t('settings.windowPin')}</b><span>{t('settings.windowPinDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.windowPin')} class:on={ui.windowPin} aria-pressed={ui.windowPin} onclick={() => { ui.windowPin = !ui.windowPin; saveUi(); api.setWindowPinEnabled(ui.windowPin).catch(() => {}); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.opacity')}</b><span>{t('settings.opacityDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.opacity')} class:on={ui.opacity} aria-pressed={ui.opacity} onclick={() => { ui.opacity = !ui.opacity; saveUi(); api.setWindowAlphaPrefs(ui.opacity, ui.opacityDefault).catch(() => {}); }}><span class="knob"></span></button>
</div>
<div class="srow" class:dim={!ui.opacity}>
	<div class="st"><b>{t('settings.opacityDefault')}</b><span>{t('settings.opacityDefaultDesc')}</span></div>
	<select
		class="select"
		aria-label={t('settings.opacityDefault')}
		disabled={!ui.opacity}
		value={ui.opacityDefault}
		onchange={(e) => { ui.opacityDefault = Number(e.currentTarget.value); saveUi(); api.setWindowAlphaPrefs(ui.opacity, ui.opacityDefault).catch(() => {}); }}
	>
		{#each [100, 90, 80, 70, 50] as v (v)}
			<option value={v}>%{v}</option>
		{/each}
	</select>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.pip')}</b><span>{t('settings.pipDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.pip')} class:on={ui.pip} aria-pressed={ui.pip} onclick={() => { ui.pip = !ui.pip; saveUi(); api.setPipEnabled(ui.pip).catch(() => {}); }}><span class="knob"></span></button>
</div>
{#each [['shortcutPin', 'settings.shortcutPin'], ['shortcutPip', 'settings.shortcutPip']] as [field, label] (field)}
	{@const k = field as 'shortcutPin' | 'shortcutPip'}
	<div class="srow" class:dim={k === 'shortcutPin' ? !ui.windowPin : !ui.pip}>
		<div class="st"><b>{t(label)}</b><span>{t('settings.shortcutDesc')}</span></div>
		<select
			class="select"
			aria-label={t(label)}
			value={ui[k]}
			onchange={(e) => {
				const v = e.currentTarget.value;
				// One key, one shortcut: taking the other's key turns that one off.
				const other = k === 'shortcutPin' ? 'shortcutPip' : 'shortcutPin';
				if (v && ui[other] === v) ui[other] = '';
				ui[k] = v;
				saveUi();
				pushShortcuts();
			}}
		>
			<option value="">{t('settings.shortcutOff')}</option>
			{#each SHORTCUT_KEYS as code (code)}
				<option value={code}>Ctrl+Shift+{code.slice(3)}</option>
			{/each}
		</select>
	</div>
{/each}
<div class="srow" class:dim={!ui.pip}>
	<div class="st"><b>{t('settings.pipAutoMinimize')}</b><span>{t('settings.pipAutoMinimizeDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.pipAutoMinimize')} class:on={ui.pipAutoMinimize} aria-pressed={ui.pipAutoMinimize} disabled={!ui.pip} onclick={() => { ui.pipAutoMinimize = !ui.pipAutoMinimize; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow" class:dim={!ui.pip}>
	<div class="st"><b>{t('settings.pipHoverGrow')}</b><span>{t('settings.pipHoverGrowDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.pipHoverGrow')} class:on={ui.pipHoverGrow} aria-pressed={ui.pipHoverGrow} disabled={!ui.pip} onclick={() => { ui.pipHoverGrow = !ui.pipHoverGrow; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow" class:dim={!ui.pip || !ui.pipHoverGrow}>
	<div class="st"><b>{t('settings.pipHoverScale')}</b><span>{t('settings.pipHoverScaleDesc')}</span></div>
	<div class="seg">
		{#each [125, 150, 200] as v (v)}
			<button class:active={ui.pipHoverScale === v} disabled={!ui.pip || !ui.pipHoverGrow} onclick={() => { ui.pipHoverScale = v; saveUi(); }}>%{v}</button>
		{/each}
	</div>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.tray')}</b><span>{t('settings.trayDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.tray')} class:on={ui.tray} aria-pressed={ui.tray} onclick={() => { ui.tray = !ui.tray; saveUi(); api.setTray(ui.tray).catch(() => {}); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.checkUpdates')}</b><span>{t('settings.checkUpdatesDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.checkUpdates')} class:on={ui.checkUpdates} aria-pressed={ui.checkUpdates} onclick={() => { ui.checkUpdates = !ui.checkUpdates; if (!ui.checkUpdates) ui.autoUpdate = false; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.autoUpdate')}</b><span>{t(ui.checkUpdates ? 'settings.autoUpdateDesc' : 'settings.autoUpdateNeedsCheck')}</span></div>
	<button class="toggle" aria-label={t('settings.autoUpdate')} class:on={ui.autoUpdate && ui.checkUpdates} aria-pressed={ui.autoUpdate && ui.checkUpdates} disabled={!ui.checkUpdates} onclick={() => { ui.autoUpdate = !ui.autoUpdate; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.clipboardSync')}</b><span>{t('settings.clipboardSyncDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.clipboardSync')} class:on={ui.clipboardSync} aria-pressed={ui.clipboardSync} onclick={() => { ui.clipboardSync = !ui.clipboardSync; saveUi(); api.setClipboardSync(ui.clipboardSync).catch(() => {}); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.uiHwaccel')}</b>
		<span>{t('settings.uiHwaccelDesc')}{#if hwaccelChanged} <strong class="restart">· {t('settings.restartRequired')}</strong>{/if}</span>
	</div>
	<button class="toggle" aria-label={t('settings.uiHwaccel')} class:on={hwaccelOn} aria-pressed={hwaccelOn} onclick={toggleHwaccel}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.autostart')}</b>
		<span>{autostartErr || t('settings.autostartDesc')}</span>
	</div>
	<button class="toggle" aria-label={t('settings.autostart')} class:on={autostart} aria-pressed={autostart} onclick={() => applyAutostart(!autostart, autostartBg)}><span class="knob"></span></button>
</div>
<div class="srow" class:dim={!autostart}>
	<div class="st">
		<b>{t('settings.autostartBg')}</b>
		<span>{t('settings.autostartBgDesc')}</span>
	</div>
	<button class="toggle" aria-label={t('settings.autostartBg')} class:on={autostartBg} aria-pressed={autostartBg} disabled={!autostart} onclick={() => applyAutostart(autostart, !autostartBg)}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.duplicateSessions')}</b>
		<span>{t('settings.duplicateSessionsDesc')}</span>
	</div>
	<button class="toggle" aria-label={t('settings.duplicateSessions')} class:on={ui.duplicateSessions} aria-pressed={ui.duplicateSessions} onclick={() => { ui.duplicateSessions = !ui.duplicateSessions; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.clientAwake')}</b>
		<span>{t('settings.clientAwakeDesc')}</span>
	</div>
	<select
		class="select"
		aria-label={t('settings.clientAwake')}
		value={ui.clientAwake}
		onchange={(e) => { ui.clientAwake = e.currentTarget.value as ClientAwake; saveUi(); api.setClientAwake(ui.clientAwake).catch(() => {}); }}
	>
		{#each CLIENT_AWAKE_MODES as m (m)}
			<option value={m}>{t('settings.clientAwake.' + m)}</option>
		{/each}
	</select>
</div>
<div class="subgroup">{t('settings.subPad')}</div>
<div class="subdesc">{t('settings.subPadDesc')}</div>
<div class="srow">
	<div class="st"><b>{t('settings.couchUi')}</b><span>{t('settings.couchUiDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.couchUi')} class:on={ui.couchUi} aria-pressed={ui.couchUi} onclick={() => { ui.couchUi = !ui.couchUi; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow" class:dim={!ui.couchUi}>
	<div class="st"><b>{t('settings.couchSounds')}</b><span>{t('settings.couchSoundsDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.couchSounds')} class:on={ui.couchSounds} aria-pressed={ui.couchSounds} onclick={() => { ui.couchSounds = !ui.couchSounds; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow" class:dim={!ui.couchUi}>
	<div class="st"><b>{t('settings.couchStartSound')}</b><span>{t('settings.couchStartSoundDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.couchStartSound')} class:on={ui.couchStartSound} aria-pressed={ui.couchStartSound} onclick={() => { ui.couchStartSound = !ui.couchStartSound; saveUi(); if (ui.couchStartSound) couchStartSound(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.replay')}</b><span>{t('settings.replayDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.replay')} class:on={ui.replay} aria-pressed={ui.replay} onclick={() => { ui.replay = !ui.replay; saveUi(); api.replaySet(ui.replay).catch(() => {}); }}><span class="knob"></span></button>
</div>
<div class="srow" class:dim={!ui.couchUi || (!ui.couchSounds && !ui.couchStartSound)}>
	<div class="st"><b>{t('settings.couchSoundVolume')}</b><span>{t('settings.couchSoundVolumeDesc')}</span></div>
	<select
		class="select"
		aria-label={t('settings.couchSoundVolume')}
		value={String(ui.couchSoundVolume)}
		onchange={(e) => { ui.couchSoundVolume = Number(e.currentTarget.value); saveUi(); if (isTauri) api.uiSound('select', ui.couchSoundVolume).catch(() => {}); }}
	>
		{#each [10, 20, 30, 40, 50, 60, 70, 80, 90, 100] as v (v)}
			<option value={String(v)}>{(v / 100).toLocaleString(i18n.lang, { style: 'percent' })}</option>
		{/each}
	</select>
</div>
<div class="srow" class:dim={!ui.couchUi}>
	<div class="st"><b>{t('settings.couchRumble')}</b><span>{t('settings.couchRumbleDesc')}</span></div>
	<select
		class="select"
		aria-label={t('settings.couchRumble')}
		value={ui.couchRumble}
		onchange={(e) => { ui.couchRumble = e.currentTarget.value as typeof ui.couchRumble; saveUi(); const r = { off: 0, weak: 1, medium: 2, strong: 3 }[ui.couchRumble]; if (r && isTauri) api.navRumble(r, true).catch(() => {}); }}
	>
		{#each ['off', 'weak', 'medium', 'strong'] as m (m)}
			<option value={m}>{t('settings.couchRumble.' + m)}</option>
		{/each}
	</select>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.padWake')}</b><span>{t('settings.padWakeDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.padWake')} class:on={ui.padWake} aria-pressed={ui.padWake} onclick={() => { ui.padWake = !ui.padWake; saveUi(); api.setPadWake(ui.padWake).catch(() => {}); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.padBackground')}</b><span>{t('settings.padBackgroundDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.padBackground')} class:on={ui.padBackground} aria-pressed={ui.padBackground} onclick={() => { ui.padBackground = !ui.padBackground; saveUi(); api.setPadBackground(ui.padBackground).catch(() => {}); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.touchpadMouse')}</b><span>{t('settings.touchpadMouseDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.touchpadMouse')} class:on={ui.touchpadAsMouse} aria-pressed={ui.touchpadAsMouse} onclick={() => { ui.touchpadAsMouse = !ui.touchpadAsMouse; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.receivedFolder')}</b>
		<span>{t('settings.receivedFolderDesc')}{#if received} <span class="mono path selectable">{received}</span>{/if}{#if receivedErr} <strong class="restart">· {receivedErr}</strong>{/if}</span>
	</div>
	<button class="act" onclick={() => pickReceived(true)}>{t('files.defaultFolder')}</button>
	<button class="act" onclick={() => pickReceived(false)}>{t('files.changeFolder')}</button>
</div>
<div class="subgroup">{t('settings.subDiag')}</div>
<div class="subdesc">{t('settings.subDiagDesc')}</div>
<div class="srow">
	<div class="st"><b>{t('settings.debug')}</b><span>{t('settings.debugDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.debug')} class:on={ui.debug} aria-pressed={ui.debug} onclick={() => { ui.debug = !ui.debug; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.logs')}</b>
		<span>{t('settings.logsDesc')}{#if logDir} <span class="mono path selectable">{logDir}</span>{/if}</span>
	</div>
	<button class="act" onclick={openLogs}>{t('settings.openLogs')}</button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.hwReport')}</b><span>{t('settings.hwReportDesc')}</span></div>
	<button class="act" onclick={() => (hwReport = true)}>{t('settings.hwReportCopy')}</button>
</div>
{#if hwReport}
	<HardwareReport onClose={() => (hwReport = false)} {padNav} />
{/if}
<div class="srow">
	<div class="st">
		<b>{t('settings.version')}</b>
		<span>{t('settings.versionDesc')}{#if checkMsg} <strong class="restart">· {checkMsg}</strong>{/if}</span>
	</div>
	<span class="mono ver selectable">Pulsar v{version}</span>
	{#if isTauri}
		<button class="act" disabled={checking} onclick={runCheckNow}>{checking ? t('settings.checking') : t('settings.checkNow')}</button>
	{/if}
</div>

<style>
	/* Same as SecurityTab: an unavailable switch (auto-install while checks are off). */
	.toggle:disabled {
		opacity: 0.45;
		cursor: not-allowed;
	}
	/* Same as DisplayTab's selects. */
	.select {
		font-family: var(--font-sans);
		font-size: 13px;
		color: var(--text);
		background: var(--surface);
		border: 1px solid var(--border-strong);
		border-radius: var(--r-sm);
		padding: 8px 11px;
		cursor: pointer;
		min-width: 180px;
	}
	.select:focus-visible {
		outline: 2px solid var(--accent);
		outline-offset: 2px;
	}
	.select option {
		background: var(--surface);
		color: var(--text);
	}
	.avprev {
		flex: none;
		width: 40px;
		height: 40px;
		margin-left: auto;
		margin-right: 10px;
		border-radius: 10px;
		overflow: hidden;
		display: grid;
		place-items: center;
		background: var(--surface-2);
		border: 1px solid var(--border);
		color: var(--text-faint);
		transition: opacity var(--dur) var(--ease);
	}
	.avprev.loading {
		opacity: 0.5;
	}
	.avprev img {
		width: 100%;
		height: 100%;
		object-fit: cover;
	}
	.act {
		flex-shrink: 0;
		padding: 8px 14px;
		border: 1px solid var(--border);
		border-radius: 10px;
		background: var(--surface, transparent);
		color: var(--text);
		font: inherit;
		font-weight: 600;
		cursor: pointer;
	}
	.act:hover {
		border-color: var(--accent);
		color: var(--accent-fg);
	}
	.path {
		word-break: break-all;
		opacity: 0.8;
	}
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
	.ver {
		font-size: 13px;
		color: var(--text-muted);
	}
	.restart {
		color: var(--accent-fg);
		font-weight: 600;
	}
</style>
