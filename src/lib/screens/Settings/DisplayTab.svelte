<script lang="ts">
	import { onMount } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import { api, type HostAudioApp } from '#lib/api.js';
	import type { Config } from '#lib/types.js';
	import {
		ui,
		saveUi,
		CODECS,
		encodersForPlatform,
		type VideoCodec,
		type AudioQuality,
		type Encoder,
		RINGTONES,
		type Ringtone
	} from '#lib/settings.svelte.js';
	import { caps, decodeAvailable, encoderAvailable } from '#lib/caps.svelte.js';
	import { gameStore, saveGames } from '#lib/games.svelte.js';
	import { t } from '#lib/i18n.svelte.js';
	import { STATUS_FIELDS, STATUS_BUTTONS } from '../Session/StatusBar.svelte';

	// Status bar field picker: keep the canonical order whatever the click order was.
	function toggleField(f: string) {
		const on = ui.statusFields.includes(f);
		ui.statusFields = STATUS_FIELDS.filter((x) => (x === f ? !on : ui.statusFields.includes(x)));
		saveUi();
	}
	function toggleButton(b: string) {
		const on = ui.statusButtons.includes(b);
		ui.statusButtons = STATUS_BUTTONS.filter((x) => (x === b ? !on : ui.statusButtons.includes(x)));
		saveUi();
	}
	// Ringtone of an incoming voice call: picking one plays it once; "custom" asks for a file.
	const fileName = (p: string) => p.split(/[\/]/).pop() ?? p;
	async function pickRingtone() {
		const path = await api.pickRingtone().catch(() => null);
		if (!path) return;
		ui.ringtonePath = path;
		ui.ringtone = 'custom';
		saveUi();
		api.ringtonePreview('custom', path).catch(() => {});
	}
	function setRingtone(r: Ringtone) {
		ui.ringtone = r;
		saveUi();
		if (r === 'custom' && !ui.ringtonePath) {
			pickRingtone();
			return;
		}
		if (r === 'none') api.ringtonePreview(r, '', true).catch(() => {});
		else api.ringtonePreview(r, ui.ringtonePath).catch(() => {});
	}

	// Same-host co-op component (ProtoInput) status, refreshed when the tab opens.
	let coop = $state<{ supported: boolean; installed: boolean; dir: string; missing: string[] } | null>(null);
	onMount(() => {
		api.coopStatus().then((s) => (coop = s)).catch(() => {});
	});

	let {
		config = $bindable(),
		detected,
		saveConfig,
		toggleTransmit,
		toggleMute,
		clientOnly = false
	}: {
		config: Config | null;
		detected: string[];
		saveConfig: () => void;
		toggleTransmit: () => void;
		toggleMute: () => void;
		/** Gaming-mode settings: hide the HOST section (what this device sends when shared). */
		clientOnly?: boolean;
	} = $props();

	// CODECS/ENCODERS labels are mostly brand names (kept verbatim); only the
	// "auto"/"software" entries are translated.
	const codecLabel = (value: string, fallback: string) =>
		value === 'auto' ? t('codec.auto') : fallback;
	const encLabel = (value: string, fallback: string) =>
		value === 'auto' ? t('enc.auto') : value === 'software' ? t('enc.software') : fallback;

	// The maintainer's gating rule: show ONLY this platform's encoder families
	// (foreign ones never render), and DISABLE the platform-native ones the startup
	// probe found unusable. `auto`/`software` are always enabled (software = the
	// universal terminal fallback). Codec buttons gate on the CLIENT decode probe.
	const encoderOptions = $derived(encodersForPlatform(caps.v?.platform ?? 'linux'));

	// Audio capture devices the host can record from. A configured device can vanish
	// at any time (USB mic unplugged), so we refresh on mount AND poll every ~10s
	// while this tab is open — and if the saved choice is gone we KEEP it in the list
	// flagged "(missing)" rather than silently resetting it, so the user sees why
	// audio went silent. Empty value = platform default.
	let audioSources = $state<string[]>([]);
	async function refreshAudioSources() {
		const next = await api.listAudioSources().catch(() => []);
		// Only REASSIGN when the device list actually changed. The 10 s poll otherwise
		// rebuilt the {#each audioSources} <option> list every tick even when identical —
		// a childList mutation INSIDE the gaming-mode navContainer subtree, which fired its
		// MutationObserver → a full forced-layout re-scan of the whole Settings panel every
		// 10 s. On opi5/WebKitGTK (software paint, no forced-layout batching) that was a
		// recurring hitch ("Settings starts freezing"); skipping the no-op reassign stops it.
		if (next.length !== audioSources.length || next.some((s, i) => s !== audioSources[i])) {
			audioSources = next;
		}
	}
	onMount(() => {
		refreshAudioSources();
		const id = setInterval(refreshAudioSources, 10_000);
		return () => clearInterval(id);
	});

	// Host-side per-app audio exclusions (Windows 10 20H1+ process loopback). Polled while
	// this tab is open so newly started apps appear without leaving Settings; only reassigned
	// when the list actually changes (same MutationObserver guard as `audioSources` above).
	let hostAudioSupported = $state(false);
	let hostAudioApps = $state<HostAudioApp[]>([]);
	let customAudioApp = $state('');
	async function refreshHostAudioApps() {
		const res = await api.hostAudioApps().catch(() => ({ supported: false, apps: [] }));
		if (res.supported !== hostAudioSupported) hostAudioSupported = res.supported;
		const next = res.apps;
		const same =
			next.length === hostAudioApps.length &&
			next.every(
				(a, i) =>
					a.key === hostAudioApps[i].key &&
					a.name === hostAudioApps[i].name &&
					a.muted === hostAudioApps[i].muted &&
					a.voice === hostAudioApps[i].voice
			);
		if (!same) hostAudioApps = next;
	}
	function syncMutedPref(key: string, muted: boolean) {
		const low = key.trim().toLowerCase();
		if (!low) return;
		const prev = (ui.mutedAudioApps ?? []).map((k) => k.toLowerCase());
		const next = muted
			? prev.includes(low)
				? prev
				: [...prev, low]
			: prev.filter((k) => k !== low);
		ui.mutedAudioApps = next;
		saveUi();
	}
	async function toggleAudioApp(app: HostAudioApp) {
		const muted = !app.muted;
		hostAudioApps = hostAudioApps.map((a) => (a.key === app.key ? { ...a, muted } : a));
		syncMutedPref(app.key, muted);
		await api.setHostAudioAppMuted(app.key, muted).catch(() => {});
		await refreshHostAudioApps();
	}
	async function addCustomAudioApp() {
		const raw = customAudioApp.trim();
		if (!raw) return;
		const key = raw.includes('.') ? raw.toLowerCase() : `${raw.toLowerCase()}.exe`;
		customAudioApp = '';
		syncMutedPref(key, true);
		await api.setHostAudioAppMuted(key, true).catch(() => {});
		await refreshHostAudioApps();
	}
	onMount(() => {
		if (clientOnly) return;
		refreshHostAudioApps();
		const id = setInterval(refreshHostAudioApps, 5_000);
		return () => clearInterval(id);
	});
	// The dropdown options: the live devices, plus the saved device if it's no longer
	// present (so the user keeps seeing their choice, flagged unavailable).
	const audioMissing = $derived(
		!!config?.audio_input && !audioSources.includes(config.audio_input)
	);
	// Only the upscalers this machine can run (the app decides per OS / GPU); a saved pick it
	// can't run shows as the nearest one (SGSR → FSR, AI → auto), like the app applies it.
	let upModes = $state<string[]>(['off', 'auto', 'fsr', 'ai', 'sgsr']);
	onMount(() => {
		api
			.upscaleModes()
			.then((m) => {
				if (!m.length) return;
				upModes = m;
				if (!m.includes(ui.upscale)) {
					ui.upscale = (ui.upscale === 'sgsr' && m.includes('fsr') ? 'fsr' : 'auto') as typeof ui.upscale;
					saveUi();
				}
			})
			.catch(() => {});
	});
</script>

<!-- STREAMING (client): what this device receives when connecting to a host —
     decode, presentation and viewing prefs. -->
<div class="subgroup">{t('settings.subQuality')}</div>
<div class="subdesc">{t('settings.subQualityDesc')}</div>
<div class="srow">
	<div class="st"><b>{t('settings.quality')}</b><span>{t('settings.qualityDesc')}</span></div>
	<div class="seg">
		{#each [['auto', t('settings.qAuto')], ['hq', t('settings.qHq')], ['fast', t('settings.qFast')]] as [v, l] (v)}
			<button class:active={ui.quality === v} onclick={() => { ui.quality = v; saveUi(); }}>{l}</button>
		{/each}
	</div>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.codec')}</b><span>{t('settings.codecDesc')}</span>
	</div>
	<div class="seg">
		{#each CODECS as c (c.value)}
			<button
				class:active={ui.codec === c.value}
				disabled={!decodeAvailable(c.value)}
				title={decodeAvailable(c.value) ? '' : t('settings.notAvailable')}
				onclick={() => { ui.codec = c.value as VideoCodec; saveUi(); }}>{codecLabel(c.value, c.label)}</button
			>
		{/each}
	</div>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.autoAdjust')}</b><span>{t('settings.autoAdjustDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.autoAdjust')} class:on={ui.autoAdjust !== false} aria-pressed={ui.autoAdjust !== false} onclick={() => { ui.autoAdjust = ui.autoAdjust === false; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.autoResWindow')}</b><span>{t('settings.autoResWindowDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.autoResWindow')} class:on={ui.autoResWindow} aria-pressed={ui.autoResWindow} onclick={() => { ui.autoResWindow = !ui.autoResWindow; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.hdr')}</b><span>{t('settings.hdrDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.hdr')} class:on={ui.hdr} aria-pressed={ui.hdr} onclick={() => { ui.hdr = !ui.hdr; saveUi(); }}><span class="knob"></span></button>
</div>
{#if !ui.hdr}
	<div class="srow">
		<div class="st"><b>{t('settings.hdrSuggest')}</b><span>{t('settings.hdrSuggestDesc')}</span></div>
		<button class="toggle" aria-label={t('settings.hdrSuggest')} class:on={ui.hdrSuggest !== false} aria-pressed={ui.hdrSuggest !== false} onclick={() => { ui.hdrSuggest = ui.hdrSuggest === false; saveUi(); }}><span class="knob"></span></button>
	</div>
{/if}
<div class="srow">
	<div class="st"><b>{t('settings.preOptimize')}</b><span>{t('settings.preOptimizeDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.preOptimize')} class:on={config?.pre_optimize_stream ?? true} aria-pressed={config?.pre_optimize_stream ?? true} onclick={() => { if (config) { config.pre_optimize_stream = !(config.pre_optimize_stream ?? true); saveConfig?.(); } }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.framePacing')}</b><span>{t('settings.framePacingDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.framePacing')} class:on={ui.framePacing} aria-pressed={ui.framePacing} onclick={() => { ui.framePacing = !ui.framePacing; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="subgroup">{t('settings.subScreen')}</div>
<div class="subdesc">{t('settings.subScreenDesc')}</div>
<div class="srow">
	<div class="st"><b>{t('settings.statsHud')}</b><span>{t('settings.statsHudDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.statsHud')} class:on={ui.statsHud} aria-pressed={ui.statsHud} onclick={() => { ui.statsHud = !ui.statsHud; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.statusBar')}</b><span>{t('settings.statusBarDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.statusBar')} class:on={ui.statusBar} aria-pressed={ui.statusBar} onclick={() => { ui.statusBar = !ui.statusBar; saveUi(); }}><span class="knob"></span></button>
</div>
{#if ui.statusBar}
<div class="srow sub">
	<div class="st"><b>{t('settings.statusFields')}</b>
		<div class="chips" role="group" aria-label={t('settings.statusFields')}>
			{#each STATUS_FIELDS as f (f)}
				<button class="chip" class:on={ui.statusFields.includes(f)} aria-pressed={ui.statusFields.includes(f)} onclick={() => toggleField(f)}>{t(`status.${f}`)}</button>
			{/each}
		</div>
	</div>
</div>
<div class="srow sub">
	<div class="st"><b>{t('settings.statusButtons')}</b><span>{t('settings.statusButtonsDesc')}</span>
		<div class="chips" role="group" aria-label={t('settings.statusButtons')}>
			{#each STATUS_BUTTONS as b (b)}
				<button class="chip" class:on={ui.statusButtons.includes(b)} aria-pressed={ui.statusButtons.includes(b)} onclick={() => toggleButton(b)}>{t('status.btnName.' + b)}</button>
			{/each}
		</div>
	</div>
</div>
<div class="srow sub">
	<div class="st"><b>{t('settings.statusBarFullscreen')}</b><span>{t('settings.statusBarFullscreenDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.statusBarFullscreen')} class:on={ui.statusBarFullscreen} aria-pressed={ui.statusBarFullscreen} onclick={() => { ui.statusBarFullscreen = !ui.statusBarFullscreen; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow sub">
	<div class="st"><b>{t('settings.statusBarMenu')}</b><span>{t('settings.statusBarMenuDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.statusBarMenu')} class:on={ui.statusBarMenu} aria-pressed={ui.statusBarMenu} onclick={() => { ui.statusBarMenu = !ui.statusBarMenu; saveUi(); }}><span class="knob"></span></button>
</div>
{/if}
<div class="srow">
	<div class="st"><b>{t('settings.overlayButton')}</b><span>{t('settings.overlayButtonDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.overlayButton')} class:on={ui.overlayButton} aria-pressed={ui.overlayButton} onclick={() => { ui.overlayButton = !ui.overlayButton; saveUi(); }}><span class="knob"></span></button>
</div>

<div class="subgroup">{t('settings.subAudio')}</div>
<div class="subdesc">{t('settings.subAudioDesc')}</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.masterVolume', { n: ui.masterVolume ?? 100 })}</b>
		<span>{t('settings.masterVolumeDesc')}</span>
	</div>
	<input
		class="prange"
		type="range"
		min="0"
		max="100"
		step="5"
		aria-label={t('settings.masterVolumeAria')}
		value={ui.masterVolume ?? 100}
		oninput={(e) => { ui.masterVolume = Math.round(Number(e.currentTarget.value)); saveUi(); }}
	/>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.audioQuality')}</b>
		<span>{t('settings.audioQualityDesc')}</span>
	</div>
	<select
		class="select"
		aria-label={t('settings.audioQuality')}
		value={ui.audioQuality}
		onchange={(e) => { ui.audioQuality = e.currentTarget.value as AudioQuality; saveUi(); }}
	>
		{#each ['auto', 'standard', 'high', 'raw'] as q (q)}
			<option value={q}>{t('settings.aq.' + q)}</option>
		{/each}
	</select>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.ringtone')}</b>
		<span>{ui.ringtone === 'custom' && ui.ringtonePath ? fileName(ui.ringtonePath) : t('settings.ringtoneDesc')}</span>
	</div>
	<div class="ringctl">
		<button
			class="btn btn-ghost ringbtn"
			aria-label={t('settings.ringtonePlay')}
			title={t('settings.ringtonePlay')}
			disabled={ui.ringtone === 'none' || (ui.ringtone === 'custom' && !ui.ringtonePath)}
			onclick={() => api.ringtonePreview(ui.ringtone, ui.ringtonePath).catch(() => {})}
		><Icon name="speaker" size={15} /></button>
		{#if ui.ringtone === 'custom'}
			<button class="btn btn-ghost ringbtn" onclick={pickRingtone}>{t('settings.ringtonePick')}</button>
		{/if}
		<select
			class="select"
			aria-label={t('settings.ringtone')}
			value={ui.ringtone}
			onchange={(e) => setRingtone(e.currentTarget.value as Ringtone)}
		>
			{#each RINGTONES as r (r)}
				<option value={r}>{t('settings.ring.' + r)}</option>
			{/each}
		</select>
	</div>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.echoCancel')}</b><span>{t('settings.echoCancelDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.echoCancel')} class:on={ui.echoCancel !== false} aria-pressed={ui.echoCancel !== false} onclick={() => { ui.echoCancel = ui.echoCancel === false; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="subgroup">{t('settings.subMouse')}</div>
<div class="subdesc">{t('settings.subMouseDesc')}</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.mouseSens')}</b>
		<span>{t('settings.mouseSensDesc')}</span>
	</div>
	<select
		class="select"
		aria-label={t('settings.mouseSens')}
		value={String(ui.mouseSens)}
		onchange={(e) => { ui.mouseSens = Number(e.currentTarget.value); saveUi(); }}
	>
		{#each [0.25, 0.5, 0.75, 1, 1.25, 1.5, 2] as v (v)}
			<option value={String(v)}>{v}×</option>
		{/each}
	</select>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.pointerFree')}</b>
		<span>{t('settings.pointerFreeDesc')}</span>
	</div>
	<button class="toggle" aria-label={t('settings.pointerFree')} class:on={ui.pointerFree} aria-pressed={ui.pointerFree} onclick={() => { ui.pointerFree = !ui.pointerFree; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.localCursor')}</b>
		<span>{t('settings.localCursorDesc')}</span>
	</div>
	<button class="toggle" aria-label={t('settings.localCursor')} class:on={ui.localCursor} aria-pressed={ui.localCursor} onclick={() => { ui.localCursor = !ui.localCursor; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.touchpadGestures')}</b>
		<span>{t('settings.touchpadGesturesDesc')}</span>
	</div>
	<button class="toggle" aria-label={t('settings.touchpadGestures')} class:on={ui.touchpadGestures} aria-pressed={ui.touchpadGestures} onclick={() => { ui.touchpadGestures = !ui.touchpadGestures; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.upscale')}</b>
		<span>{t('settings.upscaleDesc')}</span>
	</div>
	<select
		class="select"
		aria-label={t('settings.upscale')}
		value={ui.upscale}
		onchange={(e) => {
			ui.upscale = (e.currentTarget as HTMLSelectElement).value as typeof ui.upscale;
			saveUi();
		}}
	>
		{#each upModes as m (m)}
			<option value={m}
				>{m === 'off'
					? t('settings.upscaleOff')
					: m === 'auto'
						? t('settings.upscaleAuto')
						: m === 'ai'
							? t('settings.upscaleAi')
							: m === 'sgsr'
								? 'Snapdragon GSR'
								: 'FSR'}</option
			>
		{/each}
	</select>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.hostCursor')}</b>
		<span>{t('settings.hostCursorDesc')}</span>
	</div>
	<button class="toggle" aria-label={t('settings.hostCursor')} class:on={ui.hostCursor} aria-pressed={ui.hostCursor} onclick={() => { ui.hostCursor = !ui.hostCursor; saveUi(); }}><span class="knob"></span></button>
</div>
{#if !clientOnly}
<!-- HOST: what this device sends when it shares its screen. Resolution/fps/bitrate
     edit gameStore.host, which the +page effect pushes to the core via
     api.setStreamSettings (same wiring the Games card used); the rest are core
     Config fields the host applies per session. -->
<div class="subgroup">{t('settings.subHostVideo')}</div>
<div class="subdesc">{t('settings.subHostVideoDesc')}</div>
<div class="srow">
	<div class="st"><b>{t('settings.resolution')}</b></div>
	<div class="seg">
		{#each ['1080p', '1440p', '4K'] as v (v)}
			<button class:active={gameStore.host.resolution === v} onclick={() => { gameStore.host.resolution = v; saveGames(); }}>{v}</button>
		{/each}
	</div>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.streamFps', { fps: gameStore.host.fps })}</b></div>
	<input class="prange" type="range" min="30" max="240" step="10" bind:value={gameStore.host.fps} onchange={saveGames} aria-label={t('settings.streamFpsAria')} />
</div>
<div class="srow">
	<div class="st"><b>{t('settings.streamBitrate', { n: gameStore.host.bitrate })}</b></div>
	<input class="prange" type="range" min="5" max="100" step="5" bind:value={gameStore.host.bitrate} onchange={saveGames} aria-label={t('settings.streamBitrateAria')} />
</div>
<div class="srow">
	<div class="st"><b>{t('settings.virtualMonitor')}</b><span>{t('settings.virtualMonitorDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.virtualMonitor')} class:on={ui.virtualMonitor === true} aria-pressed={ui.virtualMonitor === true} onclick={() => { ui.virtualMonitor = ui.virtualMonitor !== true; saveUi(); }}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st">
		<b>{t('settings.encoder')}</b>
		<span>{t('settings.encoderDesc')}</span>
	</div>
	<select
		class="select"
		aria-label={t('settings.encoder')}
		value={ui.encoder}
		onchange={(e) => { ui.encoder = e.currentTarget.value as Encoder; saveUi(); }}
	>
		{#each encoderOptions as e (e.value)}
			<option value={e.value} disabled={!encoderAvailable(e.value)}>
				{encLabel(e.value, e.label)}{encoderAvailable(e.value) ? '' : ` — ${t('settings.notAvailable')}`}
			</option>
		{/each}
	</select>
</div>
{#if detected.length}
	<div class="detnote mono selectable">
		{t('settings.detected', {
			list: detected.filter((d) => d !== 'software').join(', ') || t('settings.detectedNone')
		})}
	</div>
{/if}
{#if coop?.supported}
	<div class="srow">
		<div class="st">
			<b>{t('settings.coop')}</b>
			<span>{t('settings.coopDesc')}</span>
			<span class="mono coopst" class:ok={coop.installed}>
				{coop.installed ? t('settings.coopInstalled') : t('settings.coopMissing')}
				<button class="linkbtn" onclick={() => api.openCoopDir().catch(() => {})}>{t('settings.coopOpenDir')}</button>
			</span>
		</div>
		<button
			class="toggle"
			aria-label={t('settings.coop')}
			class:on={config?.coop_isolation ?? false}
			aria-pressed={config?.coop_isolation ?? false}
			onclick={() => { if (config) { config.coop_isolation = !(config.coop_isolation ?? false); saveConfig?.(); } }}
		><span class="knob"></span></button>
	</div>
{/if}
<div class="subgroup">{t('settings.subHostAudio')}</div>
<div class="subdesc">{t('settings.subHostAudioDesc')}</div>
<div class="srow">
	<div class="st"><b>{t('settings.audioTransmit')}</b><span>{t('settings.audioTransmitDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.audioTransmit')} class:on={config?.transmit_audio} aria-pressed={config?.transmit_audio ?? false} onclick={toggleTransmit}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.audioMute')}</b><span>{t('settings.audioMuteDesc')}</span></div>
	<button class="toggle" aria-label={t('settings.audioMute')} class:on={config?.mute_host_audio} aria-pressed={config?.mute_host_audio ?? false} onclick={toggleMute}><span class="knob"></span></button>
</div>
<div class="srow">
	<div class="st"><b>{t('settings.audioInput')}</b><span>{t('settings.audioInputDesc')}</span></div>
	{#if config}
		<div class="audiowrap">
			<Icon name="mic" size={15} />
			<select
			class="select audiosel"
			aria-label={t('settings.audioInput')}
			bind:value={config.audio_input}
			onchange={saveConfig}
		>
			<option value="">{t('settings.audioInputDefault')}</option>
			{#each audioSources as src (src)}
				<option value={src}>{src}</option>
			{/each}
			{#if audioMissing}
				<!-- The saved device is gone — keep it selectable + flagged so the user
				     sees why audio is silent instead of us silently resetting it. -->
				<option value={config.audio_input}>{config.audio_input} {t('settings.audioInputMissing')}</option>
			{/if}
			</select>
		</div>
	{/if}
</div>
{#if hostAudioSupported}
	<div class="srow srow-apps">
		<div class="st">
			<div class="appshead">
				<b>{t('settings.audioApps')}</b>
				<button
					class="btn btn-ghost ringbtn"
					aria-label={t('settings.audioAppsRefresh')}
					title={t('settings.audioAppsRefresh')}
					onclick={refreshHostAudioApps}
				><Icon name="refresh" size={14} /></button>
			</div>
			<span>{t('settings.audioAppsDesc')}</span>
			{#if hostAudioApps.length > 0}
				<div class="chips">
					{#each hostAudioApps as app (app.key.toLowerCase())}
						<button
							class="chip"
							class:on={app.muted}
							aria-pressed={app.muted}
							title={app.key}
							onclick={() => toggleAudioApp(app)}
						>
							{app.name}{#if app.voice}<em class="voicebadge">{t('settings.audioAppsVoice')}</em>{/if}
						</button>
					{/each}
				</div>
			{:else}
				<span class="appsempty">{t('settings.audioAppsEmpty')}</span>
			{/if}
			<form
				class="appsadd"
				onsubmit={(e) => {
					e.preventDefault();
					addCustomAudioApp();
				}}
			>
				<input
					class="appinput"
					type="text"
					placeholder={t('settings.audioAppsAddPh')}
					aria-label={t('settings.audioAppsAddPh')}
					bind:value={customAudioApp}
				/>
				<button class="btn btn-ghost ringbtn" type="submit" disabled={!customAudioApp.trim()}>
					{t('settings.audioAppsAdd')}
				</button>
			</form>
		</div>
	</div>
{/if}
{/if}

<style>
	.srow.sub {
		padding-left: 18px;
	}
	.chips {
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
		margin-top: 8px;
	}
	.chip {
		font-family: var(--font-sans);
		font-size: 12px;
		padding: 5px 10px;
		border-radius: 999px;
		border: 1px solid var(--border-strong);
		background: var(--surface);
		color: var(--text-muted);
		cursor: pointer;
	}
	.chip.on {
		background: var(--accent);
		border-color: var(--accent);
		color: #fff;
	}
	.chip:focus-visible {
		outline: 2px solid var(--accent);
		outline-offset: 2px;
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
	.ringctl {
		display: flex;
		align-items: center;
		gap: 6px;
		flex: none;
	}
	.ringbtn {
		padding: 7px 10px;
	}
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
	/* Belt-and-suspenders for dark mode: even if a native popup ignores `color-scheme`,
	   force the <option> rows to the app palette so the list stays readable. */
	.select option {
		background: var(--surface);
		color: var(--text);
	}
	.select option:disabled {
		color: var(--text-faint);
	}
	.detnote {
		font-size: 11.5px;
		color: var(--text-faint);
		padding: 10px 0 0;
	}
	.audiowrap {
		display: flex;
		align-items: center;
		gap: 8px;
		color: var(--text-faint);
	}
	.audiosel {
		max-width: 250px;
		font-family: var(--font-mono);
		font-size: 12.5px;
	}
	.srow-apps {
		align-items: flex-start;
	}
	.appshead {
		display: flex;
		align-items: center;
		gap: 8px;
	}
	.voicebadge {
		font-style: normal;
		font-size: 10.5px;
		margin-left: 6px;
		opacity: 0.78;
	}
	.appsempty {
		margin-top: 8px;
		font-size: 12px;
		color: var(--text-faint);
	}
	.appsadd {
		display: flex;
		align-items: center;
		gap: 8px;
		margin-top: 10px;
	}
	.appinput {
		font-family: var(--font-mono);
		font-size: 12.5px;
		color: var(--text);
		background: var(--surface);
		border: 1px solid var(--border-strong);
		border-radius: var(--r-sm);
		padding: 6px 10px;
		width: 200px;
	}
	.appinput:focus-visible {
		outline: 2px solid var(--accent);
		outline-offset: 2px;
	}
	/* Section header ("Streaming" / "Host") — splits the tab into the client-side
	   viewing prefs and the host-side encode/send knobs. */
	.coopst {
		margin-top: 4px;
		font-size: 11px;
		color: var(--warn, var(--text-muted));
		display: flex;
		gap: 10px;
		align-items: center;
		flex-wrap: wrap;
	}
	.coopst.ok {
		color: var(--ok, var(--accent));
	}
	.linkbtn {
		border: none;
		background: none;
		padding: 0;
		color: var(--accent);
		cursor: pointer;
		font: inherit;
		text-decoration: underline;
	}
	/* the global .prange is width:100%; cap it so it sits as a right-hand control */
	input.prange {
		width: 240px;
		flex: none;
		margin-top: 0;
	}
</style>
