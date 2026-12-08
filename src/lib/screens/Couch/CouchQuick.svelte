<script lang="ts">
	// Couch quick settings for THIS machine (inside a CouchSheet, from the couch menu), all with
	// the pad: brightness, display mode (resolution + refresh, with a 15 s "keep this?" that
	// reverts on its own — a mode the TV can't show must not strand a pad-only user), HDR, VRR,
	// display scaling,
	// Wi-Fi (switch network; a new one's password on the on-screen keyboard) and the power
	// profile. A control this OS / display can't drive is left out.
	import { onDestroy, tick } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import { t } from '#lib/i18n.svelte.js';
	import { api, type QsDisplay, type QsMode, type QsWifiList, type QsWifiNet, type QsPower } from '#lib/api.js';
	import type { GamepadNav } from '#lib/gamepadNav.svelte.js';
	import CouchKeyboard from './CouchKeyboard.svelte';

	type Props = { nav: GamepadNav };
	let { nav }: Props = $props();
	const navItem = nav.item;

	let disp = $state<QsDisplay | null>(null);
	let wifi = $state<QsWifiList | null>(null);
	let power = $state<QsPower | null>(null);
	let err = $state('');
	let busy = $state('');

	const fail = (e: unknown) => (err = String(e));
	api.qsDisplayState().then((d) => (disp = d)).catch(() => {});
	api.qsPowerState().then((p) => (power = p)).catch(() => {});
	function loadWifi() {
		api.qsWifiList().then((w) => (wifi = w)).catch(() => (wifi = { available: false, networks: [] }));
	}
	loadWifi();

	// ---- brightness: steps of 10, sent after the pad stops a moment
	let bTimer: ReturnType<typeof setTimeout> | undefined;
	function bright(d: number) {
		if (!disp || disp.brightness == null) return;
		disp.brightness = Math.max(0, Math.min(100, Math.round((disp.brightness + d) / 10) * 10));
		clearTimeout(bTimer);
		const v = disp.brightness;
		bTimer = setTimeout(() => api.qsSetBrightness(v).catch(fail), 150);
	}

	// ---- display mode
	const key = (m: QsMode) => `${m.width}x${m.height}`;
	const sizes = $derived.by(() => {
		const seen = new Map<string, QsMode>();
		for (const m of disp?.modes ?? []) if (!seen.has(key(m))) seen.set(key(m), m);
		return [...seen.values()].sort((a, b) => b.width * b.height - a.width * a.height).slice(0, 6);
	});
	const rates = $derived(
		disp?.current
			? [...new Set((disp.modes ?? []).filter((m) => key(m) === key(disp!.current!)).map((m) => m.hz))].sort((a, b) => b - a)
			: []
	);
	/** A mode change waiting for "Keep" (else reverted to `prev` when the count ends). */
	let pending = $state<{ prev: QsMode; left: number } | null>(null);
	let pTimer: ReturnType<typeof setInterval> | undefined;
	async function setMode(m: QsMode) {
		if (!disp?.current || busy) return;
		const prev = disp.current;
		if (key(prev) === key(m) && prev.hz === m.hz) return;
		busy = 'mode';
		try {
			await api.qsSetMode(m.width, m.height, m.hz);
			disp.current = m;
			pending = { prev, left: 15 };
			clearInterval(pTimer);
			pTimer = setInterval(() => {
				if (!pending) return clearInterval(pTimer);
				if (--pending.left <= 0) revert();
			}, 1000);
			await tick();
			const k = document.querySelector<HTMLElement>('.qs .keep');
			if (k) nav.focus(k);
		} catch (e) {
			fail(e);
		} finally {
			busy = '';
		}
	}
	function keep() {
		clearInterval(pTimer);
		pending = null;
	}
	function revert() {
		clearInterval(pTimer);
		const p = pending;
		pending = null;
		if (!p || !disp) return;
		api.qsSetMode(p.prev.width, p.prev.height, p.prev.hz)
			.then(() => disp && (disp.current = p.prev))
			.catch(fail);
	}
	function pickSize(m: QsMode) {
		// Same refresh if the new size has it, else its fastest.
		const hz = disp?.current?.hz ?? 60;
		const at = (disp?.modes ?? []).filter((x) => key(x) === key(m));
		const pick = at.find((x) => x.hz === hz) ?? at.sort((a, b) => b.hz - a.hz)[0] ?? m;
		setMode(pick);
	}
	onDestroy(() => {
		// Closing the sheet mid-countdown keeps the OLD mode (nothing was confirmed).
		if (pending) revert();
		clearTimeout(bTimer);
	});

	function hdr() {
		if (!disp || disp.hdr == null || busy) return;
		const on = !disp.hdr;
		busy = 'hdr';
		api.qsSetHdr(on)
			.then(() => disp && (disp.hdr = on))
			.catch(fail)
			.finally(() => (busy = ''));
	}

	function vrr() {
		if (!disp || disp.vrr == null || busy) return;
		const on = !disp.vrr;
		busy = 'vrr';
		api.qsSetVrr(on)
			.then(() => disp && (disp.vrr = on))
			.catch(fail)
			.finally(() => (busy = ''));
	}
	function setScale(pct: number) {
		if (!disp || disp.scale == null || disp.scale === pct || busy) return;
		busy = 'scale';
		api.qsSetScale(pct)
			.then(() => disp && (disp.scale = pct))
			.catch(fail)
			.finally(() => (busy = ''));
	}

	// ---- Wi-Fi
	let pwFor = $state<QsWifiNet | null>(null);
	let pw = $state('');
	async function join(n: QsWifiNet, password: string | null = null) {
		if (n.connected || busy) return;
		if (!n.saved && n.secure && password == null) {
			pwFor = n;
			pw = '';
			nav.pushBack(cancelPw);
			await tick();
			const k = document.querySelector<HTMLElement>('.qs .pwbox .key');
			if (k) nav.focus(k);
			return;
		}
		busy = 'wifi:' + n.ssid;
		err = '';
		try {
			await api.qsWifiConnect(n.ssid, password);
			cancelPw();
			loadWifi();
		} catch (e) {
			fail(e);
		} finally {
			busy = '';
		}
	}
	function cancelPw() {
		if (!pwFor) return;
		pwFor = null;
		nav.popBack(cancelPw);
	}
	onDestroy(() => nav.popBack(cancelPw));
	const bars = (s: number) => (s >= 70 ? 3 : s >= 45 ? 2 : s >= 20 ? 1 : 0);

	// ---- power profile
	function setPower(id: string) {
		if (!power || power.active === id || busy) return;
		busy = 'power';
		api.qsSetPower(id)
			.then(() => power && (power.active = id))
			.catch(fail)
			.finally(() => (busy = ''));
	}
	const powerIcon = (k: string) => (k === 'saver' ? 'moon' : k === 'performance' ? 'bolt' : 'sun');
	const powerLabel = (p: { kind: string; name: string }) =>
		p.kind === 'saver' ? t('couch.qsSaver') : p.kind === 'balanced' ? t('couch.qsBalanced') : p.kind === 'performance' ? t('couch.qsPerformance') : p.name;
</script>

<div class="qs">
	{#if err}<p class="err selectable">{err}</p>{/if}

	{#if pwFor}
		<div class="pwbox">
			<h3 class="plain">{t('couch.qsWifiPw', { ssid: pwFor.ssid })}</h3>
			<div class="pwfield">{pw ? '•'.repeat(pw.length - 1) + pw.slice(-1) : ''}<span class="caret"></span></div>
			<CouchKeyboard
				value={pw}
				{navItem}
				field={false}
				shift
				symbols={'!@#$%&*()|-_.,?+/=:;'}
				space
				doneLabel={busy ? t('couch.qsJoining') : t('couch.qsJoin')}
				onInput={(v) => (pw = v)}
				onDone={() => pwFor && pw && join(pwFor, pw)}
			/>
		</div>
	{:else}
		{#if disp}
			<section>
				<h3><Icon name="monitor" size={16} />{t('couch.qsDisplay')}{#if disp.name}<span class="dname">{disp.name}</span>{/if}</h3>
				{#if disp.brightness != null}
					<div class="row">
						<span class="lbl">{t('couch.qsBrightness')}</span>
						<button class="step" use:navItem aria-label="−" onclick={() => bright(-10)}>−</button>
						<div class="meter"><i style:width="{disp.brightness}%"></i></div>
						<button class="step" use:navItem aria-label="+" onclick={() => bright(10)}>+</button>
						<span class="val">{disp.brightness}%</span>
					</div>
				{/if}
				{#if pending}
					<div class="row confirm">
						<span class="lbl">{t('couch.qsKeepMode', { n: pending.left })}</span>
						<button class="opt on keep" use:navItem onclick={keep}>{t('couch.qsKeep')}</button>
						<button class="opt" use:navItem onclick={revert}>{t('couch.qsRevert')}</button>
					</div>
				{/if}
				{#if sizes.length > 1}
					<div class="row">
						<span class="lbl">{t('couch.qsResolution')}</span>
						<div class="opts">
							{#each sizes as m (key(m))}
								{@const on = disp.current != null && key(disp.current) === key(m)}
								<button class="opt" class:on aria-pressed={on} use:navItem onclick={() => pickSize(m)}>{m.width}×{m.height}</button>
							{/each}
						</div>
					</div>
				{/if}
				{#if rates.length > 1}
					<div class="row">
						<span class="lbl">{t('couch.qsRefresh')}</span>
						<div class="opts">
							{#each rates as hz (hz)}
								{@const on = disp.current?.hz === hz}
								<button
									class="opt"
									class:on
									aria-pressed={on}
									use:navItem
									onclick={() => disp?.current && setMode({ ...disp.current, hz })}>{hz} Hz</button
								>
							{/each}
						</div>
					</div>
				{/if}
				{#if disp.hdr != null}
					<div class="row">
						<span class="lbl">HDR</span>
						<button class="opt" class:on={disp.hdr} aria-pressed={disp.hdr} use:navItem onclick={hdr}>
							{disp.hdr ? t('couch.qsOn') : t('couch.qsOff')}
						</button>
					</div>
				{/if}
				{#if disp.vrr != null}
					<div class="row">
						<span class="lbl">VRR</span>
						<button class="opt" class:on={disp.vrr} aria-pressed={disp.vrr} use:navItem onclick={vrr} title={t('couch.qsVrrHint')}>
							{disp.vrr ? t('couch.qsOn') : t('couch.qsOff')}
						</button>
					</div>
				{/if}
				{#if disp.scale != null && (disp.scales?.length ?? 0) > 1}
					<div class="row">
						<span class="lbl">{t('couch.qsScale')}</span>
						<div class="opts">
							{#each disp.scales ?? [] as pct (pct)}
								{@const on = disp.scale === pct}
								<button class="opt" class:on aria-pressed={on} use:navItem onclick={() => setScale(pct)}>{pct}%</button>
							{/each}
						</div>
					</div>
				{/if}
			</section>
		{/if}

		{#if wifi?.available}
			<section>
				<h3><Icon name="wifi" size={16} />Wi-Fi</h3>
				{#each wifi.networks.slice(0, 8) as n (n.ssid)}
					<button class="net" class:on={n.connected} use:navItem onclick={() => join(n)}>
						<svg class="wb" viewBox="0 0 24 24" width="20" height="20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
							<path class:dim={bars(n.signal) < 3} d="M1.5 9a15 15 0 0121 0" />
							<path class:dim={bars(n.signal) < 2} d="M5 12.5a10 10 0 0114 0" />
							<path class:dim={bars(n.signal) < 1} d="M8.5 16a5 5 0 017 0" />
							<path d="M12 19.5h.01" stroke-width="3" />
						</svg>
						<span class="ssid">{n.ssid}</span>
						{#if n.band}<span class="tag">{n.band} GHz</span>{/if}
						{#if n.secure}<Icon name="lock" size={14} />{/if}
						<span class="st">
							{n.connected ? t('couch.qsConnected') : busy === 'wifi:' + n.ssid ? t('couch.qsJoining') : n.saved ? t('couch.qsSaved') : ''}
						</span>
					</button>
				{/each}
				<button class="opt small" use:navItem onclick={loadWifi}><Icon name="refresh" size={15} />{t('couch.qsRescan')}</button>
			</section>
		{/if}

		{#if power && power.profiles.length > 1}
			<section>
				<h3><Icon name="bolt" size={16} />{t('couch.qsPower')}</h3>
				<div class="opts">
					{#each power.profiles as p (p.id)}
						<button class="opt" class:on={power.active === p.id} aria-pressed={power.active === p.id} use:navItem onclick={() => setPower(p.id)}>
							<Icon name={powerIcon(p.kind)} size={16} />{powerLabel(p)}
						</button>
					{/each}
				</div>
			</section>
		{/if}

		{#if !disp && !wifi?.available && !power}
			<p class="none">{t('couch.qsNothing')}</p>
		{/if}
	{/if}
</div>

<style>
	.qs {
		display: flex;
		flex-direction: column;
		gap: 26px;
	}
	section {
		display: flex;
		flex-direction: column;
		gap: 12px;
	}
	h3 {
		display: flex;
		align-items: center;
		gap: 8px;
		margin: 0;
		font-size: 12px;
		font-weight: 700;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: rgb(255 255 255 / 0.5);
	}
	.dname,
	h3.plain {
		text-transform: none;
		letter-spacing: 0;
		font-weight: 600;
	}
	.dname {
		margin-left: 6px;
		color: rgb(255 255 255 / 0.4);
	}
	h3.plain {
		font-size: 15px;
		color: rgb(255 255 255 / 0.8);
	}
	.row {
		display: flex;
		align-items: center;
		gap: 10px;
		flex-wrap: wrap;
	}
	.lbl {
		width: 120px;
		flex: none;
		font-size: 14px;
		font-weight: 600;
		color: rgb(255 255 255 / 0.75);
	}
	.opts {
		display: flex;
		flex-wrap: wrap;
		gap: 8px;
	}
	.opt,
	.step {
		height: 42px;
		padding: 0 15px;
		display: inline-flex;
		align-items: center;
		gap: 8px;
		border: 1px solid rgb(255 255 255 / 0.12);
		border-radius: 21px;
		background: rgb(255 255 255 / 0.06);
		color: rgb(255 255 255 / 0.88);
		font: inherit;
		font-size: 14.5px;
		font-weight: 600;
		cursor: pointer;
	}
	.opt.small {
		align-self: flex-start;
		height: 36px;
		font-size: 13.5px;
	}
	.step {
		width: 42px;
		padding: 0;
		justify-content: center;
		font-size: 20px;
	}
	.opt.on {
		background: #fff;
		color: #111;
		border-color: #fff;
	}
	.meter {
		flex: 1;
		min-width: 120px;
		height: 8px;
		border-radius: 4px;
		background: rgb(255 255 255 / 0.12);
		overflow: hidden;
	}
	.meter i {
		display: block;
		height: 100%;
		background: #fff;
		transition: width 0.15s;
	}
	.val {
		width: 44px;
		text-align: right;
		font-variant-numeric: tabular-nums;
		color: rgb(255 255 255 / 0.8);
	}
	.confirm .lbl {
		width: auto;
		color: oklch(0.82 0.16 85);
	}
	.net {
		display: flex;
		align-items: center;
		gap: 12px;
		min-height: 50px;
		padding: 0 14px;
		border: none;
		border-radius: 12px;
		background: rgb(255 255 255 / 0.05);
		color: rgb(255 255 255 / 0.88);
		font: inherit;
		font-size: 15px;
		text-align: left;
		cursor: pointer;
	}
	.net.on {
		background: rgb(255 255 255 / 0.12);
	}
	.wb .dim {
		opacity: 0.25;
	}
	.ssid {
		flex: 1;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		font-weight: 600;
	}
	.tag {
		font-size: 12px;
		color: rgb(255 255 255 / 0.5);
	}
	.st {
		font-size: 13px;
		color: rgb(255 255 255 / 0.55);
	}
	.net.on .st {
		color: var(--ok, #3fb950);
	}
	.pwbox {
		display: flex;
		flex-direction: column;
		gap: 14px;
	}
	.pwfield {
		min-height: 52px;
		padding: 12px 16px;
		border-radius: 12px;
		background: rgb(255 255 255 / 0.08);
		font-family: var(--font-mono);
		font-size: 22px;
		letter-spacing: 0.12em;
		color: #fff;
		word-break: break-all;
	}
	.caret {
		display: inline-block;
		width: 2px;
		height: 1em;
		margin-left: 2px;
		vertical-align: -0.12em;
		background: #fff;
		animation: blink 1s steps(1) infinite;
	}
	@keyframes blink {
		50% {
			opacity: 0;
		}
	}
	.err {
		margin: 0;
		padding: 10px 14px;
		border-radius: 10px;
		background: oklch(0.65 0.21 25 / 0.18);
		color: oklch(0.85 0.1 25);
		font-size: 14px;
	}
	.none {
		color: rgb(255 255 255 / 0.55);
	}
</style>
