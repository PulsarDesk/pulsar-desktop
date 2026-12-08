<script lang="ts" module>
	export type SetupPane = {
		index: number;
		/** The session's play id; -1 = nothing streams there yet. */
		playId: number;
		name: string;
		state: 'empty' | 'connecting' | 'live';
	};
</script>

<script lang="ts">
	// Split screen set-up in the couch look (like the PS5 app's): one box per screen of the
	// layout, laid out as the screens are. Its head picks the HOST it streams ("Choose host":
	// the couch home, limited to picking); under it "Assign devices" and only the devices this
	// screen has. That button opens the screen's picker: per kind (controllers, keyboard,
	// mouse, microphone, sound output) every device, A = give it to this screen / take it away
	// (one on another screen moves). Picks work before a host is chosen: they apply when the
	// screen's session goes live (`splitPicks.svelte.ts`). In the picker LB / RB move the
	// focused device to the previous / next screen.
	import { couchCue } from './feedback.js';
	import { onMount, onDestroy, tick } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import { GamepadNav } from '#lib/gamepadNav.svelte.js';
	import { api, onGamepadNav, onMicLevel, onInputActivity } from '#lib/api.js';
	import type { ControllerInfo } from '#lib/types.js';
	import { t } from '#lib/i18n.svelte.js';
	import { closeOnEscape } from '#lib/escapeStack.js';
	import { openModal, closeModal } from '#lib/overlayModals.svelte.js';
	import { paneDevs, devsOf, ownerPane, assign, toggleSound, syncLive, picked, type PickKind } from './splitPicks.svelte';

	type Props = {
		panes: SetupPane[];
		layout: 'h2' | 'v2' | 'grid4';
		onPick: (i: number) => void;
		onLayout: () => void;
		onExit: () => void;
		onClose: () => void;
	};
	let { panes, layout, onPick, onLayout, onExit, onClose }: Props = $props();

	const nav = new GamepadNav();
	nav.setCue(couchCue);
	const navItem = nav.item;

	/** The screens' colours (a player's light bar): blue, red, green, pink. */
	const INK = ['oklch(0.72 0.15 255)', 'oklch(0.7 0.18 25)', 'oklch(0.75 0.16 150)', 'oklch(0.75 0.15 340)'];

	let pads = $state<ControllerInfo[]>([]);
	let kbms = $state<string[]>([]);
	/** key → "keyboard" / "mouse" (Linux; elsewhere there are no per-device keys). */
	let kbmKind = $state<Record<string, string>>({});
	let speakers = $state<string[]>([]);
	let mics = $state<string[]>([]);

	const pidOf = (i: number) => panes.find((p) => p.index === i && p.state === 'live')?.playId ?? -1;

	/** Live screens: the backend's routing wins (a pad that joined by A, a stream-menu mic). */
	function sync(locks: Record<string, number>, ps?: Record<string, string>, pm?: Record<string, string>) {
		if (Date.now() - picked.at < 2500) return;
		for (const p of panes) {
			const pid = pidOf(p.index);
			if (pid < 0) continue;
			const mine = Object.keys(locks).filter((u) => locks[u] === pid);
			const d = devsOf(p.index);
			syncLive(p.index, pid, mine, pm ? pm[pid] : d.mic, ps ? ps[pid] : d.spk);
		}
	}
	async function load() {
		const [p, locks, k, kinds, spk, ps, mc, pm] = await Promise.all([
			api.controllers().catch(() => [] as ControllerInfo[]),
			api.controllerLocks().catch(() => ({}) as Record<string, number>),
			api.listInputDevices().catch(() => [] as string[]),
			api.inputDeviceKinds().catch(() => ({}) as Record<string, string>),
			api.listSpeakers().catch(() => [] as string[]),
			api.playSpeakers().catch(() => ({}) as Record<string, string>),
			api.listMics().catch(() => [] as string[]),
			api.playMics().catch(() => ({}) as Record<string, string>)
		]);
		pads = p.filter((x) => x.connected !== false);
		kbms = k;
		kbmKind = kinds;
		speakers = spk;
		mics = mc;
		sync(locks, ps, pm);
	}

	type Kind = 'pad' | 'kbd' | 'mouse' | 'mic' | 'spk';
	type Dev = { key: string; kind: Kind; pick: PickKind; label: string; sub?: string; icon: string };
	const KINDS: { kind: Kind; icon: string; label: string }[] = [
		{ kind: 'pad', icon: 'gaming', label: 'couch.splitPads' },
		{ kind: 'kbd', icon: 'keyboard', label: 'couch.splitKeyboard' },
		{ kind: 'mouse', icon: 'mouse', label: 'couch.splitMouse' },
		{ kind: 'mic', icon: 'mic', label: 'couch.splitMic' },
		{ kind: 'spk', icon: 'headphones', label: 'couch.splitSound' }
	];
	/** No per-device keyboards / mice (macOS without Input Monitoring): they follow the selected screen. */
	const kbmFollow = $derived(!kbms.length);
	const devs = $derived.by<Dev[]>(() => {
		const out: Dev[] = [];
		pads.forEach((p, i) =>
			out.push({ key: p.uuid, kind: 'pad', pick: 'pad', label: t('couch.splitPad', { n: i + 1 }), sub: p.name, icon: 'gaming' })
		);
		for (const k of kbms) {
			const mouse = kbmKind[k] === 'mouse';
			out.push({ key: k, kind: mouse ? 'mouse' : 'kbd', pick: 'kbm', label: k, icon: mouse ? 'mouse' : 'keyboard' });
		}
		for (const m of mics) out.push({ key: m, kind: 'mic', pick: 'mic', label: m, icon: 'mic' });
		for (const s of speakers) out.push({ key: s, kind: 'spk', pick: 'spk', label: s, icon: 'headphones' });
		return out;
	});
	// `paneDevs` is read so the rows follow every pick.
	const ownerOf = (d: Dev) => (void paneDevs, ownerPane(d.pick, d.key));
	const valid = (i: number) => panes.some((p) => p.index === i);

	function move(d: Dev, to: number) {
		assign(d.pick, d.key, to, pidOf);
	}
	/** LB / RB: to the previous / next screen, through "no screen". */
	function step(d: Dev, dir: 1 | -1) {
		const ring = [-1, ...panes.map((p) => p.index)];
		const cur = ownerOf(d);
		const i = Math.max(0, ring.indexOf(valid(cur) ? cur : -1));
		move(d, ring[(i + dir + ring.length) % ring.length]);
	}

	/** The screen whose "Assign devices" picker is open. */
	let assignFor = $state<number | null>(null);
	function openAssign(i: number) {
		assignFor = i;
		tick().then(() => nav.focusFirst());
	}
	function closeAssign() {
		const i = assignFor;
		assignFor = null;
		tick().then(() => {
			const el = document.querySelector<HTMLElement>(`[data-assign="${i}"]`);
			if (el) nav.focus(el);
		});
	}
	/** A device under test: pads vibrate and outputs chime in place (`pinged` = a short ✓);
	 *  a microphone opens a level meter (`testing`). */
	let pinged = $state('');
	let testing = $state<Dev | null>(null);
	let level = $state(0);
	let testErr = $state(false);
	let pingTimer: ReturnType<typeof setTimeout> | undefined;
	function ping(key: string) {
		pinged = key;
		clearTimeout(pingTimer);
		pingTimer = setTimeout(() => (pinged = ''), 1500);
	}
	let unMic: (() => void) | null = null;
	/** Keyboard / mouse test: when THIS device last sent input, and which other one did. */
	let hitAt = $state(0);
	let other = $state('');
	let now = $state(Date.now());
	let identTimer: ReturnType<typeof setInterval> | undefined;
	let identPing = 0;
	const lit = $derived(now - hitAt < 450);
	const otherName = $derived(devs.find((x) => x.key === other)?.label ?? other);
	/** While a keyboard is under test its keys must not drive this screen (Enter = Done…):
	 *  only Escape gets through. */
	function eatKeys(e: KeyboardEvent) {
		if (testing?.kind === 'kbd' && e.key !== 'Escape') {
			e.preventDefault();
			e.stopImmediatePropagation();
		}
	}
	async function testDev(d: Dev) {
		if (d.kind === 'pad') {
			api.testControllerRumble(d.key).catch(() => {});
			ping(d.kind + d.key);
		} else if (d.kind === 'spk') {
			ping(d.kind + d.key);
			api.testSpeaker(d.key).catch(() => {});
		} else if (d.kind === 'kbd' || d.kind === 'mouse') {
			testing = d;
			hitAt = 0;
			other = '';
			unMic?.();
			const off = await onInputActivity((a) => {
				if (testing !== d) return;
				if (a.key === d.key) {
					hitAt = Date.now();
					other = '';
				} else other = a.key;
			});
			if (testing !== d) off();
			else unMic = off;
			api.inputIdentify(true).catch(() => {});
			identPing = Date.now();
			clearInterval(identTimer);
			identTimer = setInterval(() => {
				now = Date.now();
				// The backend stops by itself 20 s after the last "on".
				if (now - identPing > 5000) {
					identPing = now;
					api.inputIdentify(true).catch(() => {});
				}
			}, 100);
			window.addEventListener('keydown', eatKeys, true);
			tick().then(() => nav.focusFirst());
		} else if (d.kind === 'mic') {
			testing = d;
			level = 0;
			testErr = false;
			unMic?.();
			const off = await onMicLevel((e) => {
				if (e.name !== d.key) return;
				if (e.level < 0) testErr = true;
				else level = e.level;
			});
			if (testing !== d) off();
			else unMic = off;
			api.micMeter(d.key, true).catch(() => (testErr = true));
			tick().then(() => nav.focusFirst());
		}
	}
	function closeTest() {
		const d = testing;
		testing = null;
		unMic?.();
		unMic = null;
		if (d?.kind === 'mic') api.micMeter(d.key, false).catch(() => {});
		if (d?.kind === 'kbd' || d?.kind === 'mouse') {
			clearInterval(identTimer);
			window.removeEventListener('keydown', eatKeys, true);
			api.inputIdentify(false).catch(() => {});
		}
		tick().then(() => {
			const el = d && document.querySelector<HTMLElement>(`.picker [data-dev="${CSS.escape(d.kind + d.key)}"]`);
			if (el) nav.focus(el);
			else nav.focusFirst();
		});
	}
	const back = () => (testing ? closeTest() : assignFor != null ? closeAssign() : onClose());

	nav.setOpts({
		onBack: back,
		onBumper: (dir) => {
			const el = document.activeElement as HTMLElement | null;
			const key = el?.dataset?.dev;
			const d = key ? devs.find((x) => x.kind + x.key === key) : undefined;
			if (d) {
				step(d, dir);
				tick().then(() => {
					const to = document.querySelector<HTMLElement>(`[data-dev="${CSS.escape(key!)}"]`);
					if (to) nav.focus(to);
				});
			}
		}
	});

	function stateLabel(p: SetupPane) {
		if (p.state === 'live') return t('couch.splitLive');
		if (p.state === 'connecting') return t('couch.splitConnecting');
		return '';
	}

	let unlistenNav: (() => void) | null = null;
	let unEsc = () => {};
	let dead = false;
	let timer: ReturnType<typeof setInterval> | undefined;
	onMount(() => {
		unEsc = closeOnEscape(back);
		// Hide the panes' native video meanwhile (it composites over the webview on Linux).
		openModal();
		onGamepadNav((s) => nav.ingestBridge(s)).then((off) => (dead ? off() : (unlistenNav = off)));
		nav.start();
		void load().then(() => tick().then(() => nav.focusFirst()));
		// A controller plugged in / joining by A elsewhere shows up here too.
		timer = setInterval(() => {
			api.controllers().then((p) => (pads = p.filter((x) => x.connected !== false))).catch(() => {});
			api.controllerLocks().then((l) => sync(l)).catch(() => {});
		}, 1500);
	});
	onDestroy(() => {
		dead = true;
		if (testing) closeTest();
		clearTimeout(pingTimer);
		clearInterval(identTimer);
		clearInterval(timer);
		unEsc();
		closeModal();
		nav.stop();
		unlistenNav?.();
	});
</script>

<div class="setup" data-couchui role="dialog" aria-modal="true" aria-label={t('couch.splitTitle')} data-navmodal>
	<header>
		<div>
			<h1>{t('couch.splitTitle')}</h1>
			<p>{t('couch.splitHint')}</p>
		</div>
		<button class="cbtn" use:navItem onclick={onLayout}>
			<span class="lay {layout}" aria-hidden="true"><i></i><i></i>{#if layout === 'grid4'}<i></i><i></i>{/if}</span>
			{t('couch.splitLayout')}
		</button>
	</header>

	<div class="boxes {layout}">
		{#each panes as p (p.index)}
			{@const i = p.index}
			{@const sound = devsOf(i).spk}
			{@const mine = devs.filter((d) => ownerOf(d) === i)}
			<div class="box" style:--ink={INK[i % 4]}>
				<button class="bhead" use:navItem onclick={() => onPick(i)}>
					<span class="num">{i + 1}</span>
					<span class="bt">
						<span class="bn">{p.state !== 'empty' ? p.name : t('couch.splitChooseHost')}</span>
						{#if stateLabel(p)}<span class="bs" class:ok={p.state === 'live'}>{stateLabel(p)}</span>{/if}
					</span>
					<Icon name={p.state === 'empty' ? 'plus' : 'arrowRight'} size={18} />
				</button>
				<button class="assignbtn" use:navItem data-assign={i} onclick={() => openAssign(i)}>
					<Icon name="gaming" size={17} />{t('couch.splitAssign')}
					<span class="cnt">{mine.length}</span>
				</button>
				{#if mine.length || sound === '-'}
					<ul class="assigned">
						{#each mine as d (d.kind + d.key)}
							<li><Icon name={d.icon} size={16} /><span class="cl">{d.label}</span>{#if d.sub}<span class="cs">{d.sub}</span>{/if}</li>
						{/each}
						{#if sound === '-'}<li class="muted"><Icon name="speakerOff" size={16} /><span class="cl">{t('couch.splitSoundOff')}</span></li>{/if}
					</ul>
				{:else}
					<p class="none">{t('couch.splitNoneAssigned')}</p>
				{/if}
			</div>
		{/each}
	</div>

	<footer>
		<button class="cbtn primary" data-navdefault use:navItem onclick={onClose}>
			<Icon name="play" size={18} />{t('couch.play')}
		</button>
		<button class="cbtn" use:navItem onclick={onExit}>
			<Icon name="x" size={18} />{t('split.exit')}
		</button>
	</footer>
	{#if assignFor != null}
		{@const i = assignFor}
		{@const sound = devsOf(i).spk}
		<div class="picker" role="dialog" aria-modal="true" aria-label={t('couch.splitAssignFor', { n: i + 1 })} data-navmodal style:--ink={INK[i % 4]}>
			<div class="psheet">
				<h2><span class="num">{i + 1}</span>{t('couch.splitAssignFor', { n: i + 1 })}</h2>
				{#each KINDS as k (k.kind)}
					{@const list = devs.filter((d) => d.kind === k.kind)}
					<div class="arow">
						<span class="al"><Icon name={k.icon} size={15} />{t(k.label)}</span>
						<div class="chips">
							{#if kbmFollow && (k.kind === 'kbd' || k.kind === 'mouse')}
								<span class="chip static">{t('couch.splitKbmFollow')}</span>
							{:else}
								{#each list as d (d.key)}
									{@const on = ownerOf(d)}
									<button
										class="chip"
										class:mine={on === i}
										data-dev={d.kind + d.key}
										use:navItem
										aria-pressed={on === i}
										title={on === i ? t('couch.splitRemove') : valid(on) ? t('couch.splitTakeFrom', { n: on + 1 }) : t('couch.splitAdd')}
										onclick={() => move(d, on === i ? -1 : i)}
									>
										<Icon name={on === i ? 'check' : d.icon} size={16} />
										<span class="cl">{d.label}</span>
										{#if d.sub}<span class="cs">{d.sub}</span>{/if}
										{#if valid(on) && on !== i}<span class="on" style:--ink={INK[on % 4]}>{on + 1}</span>{/if}
									</button>
									<button
										class="tbtn"
										class:ok={pinged === d.kind + d.key}
										use:navItem
										title={t('couch.splitTestOf', { name: d.label })}
										aria-label={t('couch.splitTestOf', { name: d.label })}
										onclick={() => testDev(d)}
									>
										{#if pinged === d.kind + d.key}<Icon name="check" size={14} />{:else}{t('couch.splitTest')}{/if}
									</button>
								{/each}
								{#if k.kind === 'spk'}
									<button class="chip sound" class:off={sound === '-'} use:navItem aria-pressed={sound === '-'} onclick={() => toggleSound(i, pidOf(i))}>
										<Icon name="speakerOff" size={16} />
										<span class="cl">{t('couch.splitSoundOff')}</span>
									</button>
								{:else if !list.length}
									<span class="none">{t('couch.splitKindNone')}</span>
								{/if}
							{/if}
						</div>
					</div>
				{/each}
				<button class="cbtn primary done" use:navItem data-navdefault onclick={closeAssign}>{t('couch.splitDone')}</button>
			</div>
		</div>
	{/if}
	{#if testing}
		<div class="tpop" role="dialog" aria-modal="true" aria-label={t('couch.splitTestOf', { name: testing.label })} data-navmodal>
			<div class="tsheet">
				<span class="tic"><Icon name={testing.icon} size={22} /></span>
				<h2>{testing.label}</h2>
				{#if testing.kind === 'kbd' || testing.kind === 'mouse'}
					<p>{t(testing.kind === 'kbd' ? 'couch.splitKbdPress' : 'couch.splitMouseMove')}</p>
					<div class="probe" class:lit aria-live="polite">
						<Icon name={hitAt ? 'check' : testing.icon} size={26} />
						<span>{hitAt ? t('couch.splitSeen') : t('couch.splitWaiting')}</span>
					</div>
					{#if other}<p class="tother">{t('couch.splitOther', { name: otherName })}</p>{/if}
				{:else if testErr}
					<p class="terr">{t('couch.splitMicFail')}</p>
				{:else}
					<p>{t('couch.splitMicSpeak')}</p>
					<div class="meter" aria-hidden="true"><i style:width="{Math.round(level * 100)}%" class:hot={level > 0.35}></i></div>
				{/if}
				<button class="cbtn primary" use:navItem data-navdefault onclick={closeTest}>{t('couch.splitDone')}</button>
			</div>
		</div>
	{/if}
</div>

<style>
	.setup {
		--couch-pad: clamp(20px, 3.4vw, 56px);
		position: absolute;
		inset: 0;
		z-index: 40;
		display: flex;
		flex-direction: column;
		gap: 18px;
		padding: clamp(18px, 4vh, 40px) var(--couch-pad);
		overflow-y: auto;
		background:
			radial-gradient(120% 70% at 80% -10%, oklch(0.3 0.06 250 / 0.5), transparent 60%),
			oklch(0.12 0.015 260);
		color: #fff;
	}
	header {
		display: flex;
		align-items: flex-start;
		justify-content: space-between;
		gap: 20px;
	}
	h1 {
		margin: 0;
		font-family: var(--font-display);
		font-size: clamp(28px, 3.6vw, 46px);
		font-weight: 700;
		letter-spacing: -0.02em;
	}
	header p {
		margin: 6px 0 0;
		font-size: 14.5px;
		color: rgb(255 255 255 / 0.65);
	}
	.lay {
		display: inline-grid;
		grid-template-columns: 1fr 1fr;
		gap: 2px;
		width: 22px;
		height: 16px;
	}
	.lay.v2 {
		grid-template-columns: 1fr;
	}
	.lay i {
		border-radius: 2px;
		background: currentColor;
	}
	.boxes {
		flex: 1;
		min-height: 260px;
		display: grid;
		gap: 16px;
		grid-template-columns: 1fr 1fr;
	}
	.boxes.v2 {
		grid-template-columns: 1fr;
	}
	.boxes.grid4 {
		grid-template-rows: 1fr 1fr;
	}
	.box {
		min-width: 0;
		display: flex;
		flex-direction: column;
		gap: 14px;
		padding: 16px;
		border: 1px solid rgb(255 255 255 / 0.08);
		border-top: 4px solid var(--ink);
		border-radius: 18px;
		background: rgb(255 255 255 / 0.05);
	}
	.bhead {
		display: flex;
		align-items: center;
		gap: 14px;
		padding: 10px 12px;
		border: none;
		border-radius: 12px;
		background: transparent;
		color: #fff;
		text-align: left;
		cursor: pointer;
	}
	.bhead:hover {
		background: rgb(255 255 255 / 0.06);
	}
	.num {
		flex: none;
		width: 34px;
		height: 34px;
		display: grid;
		place-items: center;
		border-radius: 50%;
		background: var(--ink);
		color: #111;
		font-weight: 800;
		font-size: 16px;
	}
	.bt {
		flex: 1;
		min-width: 0;
		display: flex;
		flex-direction: column;
		gap: 2px;
	}
	.bn {
		font-family: var(--font-display);
		font-size: clamp(18px, 1.8vw, 24px);
		font-weight: 700;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.bs {
		font-size: 13px;
		color: rgb(255 255 255 / 0.6);
	}
	.bs.ok {
		color: var(--ok);
	}
	.chips {
		display: flex;
		flex-wrap: wrap;
		gap: 10px;
	}
	.chip {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		max-width: 100%;
		height: 40px;
		padding: 0 14px;
		border: 1px solid rgb(255 255 255 / 0.14);
		border-radius: 20px;
		background: rgb(255 255 255 / 0.08);
		color: #fff;
		font-size: 14px;
		font-weight: 600;
		cursor: pointer;
	}
	.assignbtn {
		align-self: flex-start;
		display: inline-flex;
		align-items: center;
		gap: 10px;
		height: 44px;
		margin: 0 4px;
		padding: 0 18px;
		border: 1px solid rgb(255 255 255 / 0.16);
		border-radius: 22px;
		background: rgb(255 255 255 / 0.08);
		color: #fff;
		font-size: 15px;
		font-weight: 600;
		cursor: pointer;
	}
	.assignbtn .cnt {
		display: grid;
		place-items: center;
		min-width: 22px;
		height: 22px;
		padding: 0 6px;
		border-radius: 11px;
		background: var(--ink);
		color: #111;
		font-size: 12px;
		font-weight: 800;
	}
	.assigned {
		margin: 0;
		padding: 0 4px;
		list-style: none;
		display: flex;
		flex-direction: column;
		gap: 6px;
	}
	.assigned li {
		display: flex;
		align-items: center;
		gap: 10px;
		min-height: 36px;
		padding: 0 12px;
		border-radius: 10px;
		background: color-mix(in oklch, var(--ink) 16%, transparent);
		font-size: 14.5px;
		font-weight: 600;
	}
	.assigned li.muted {
		background: rgb(255 255 255 / 0.05);
		color: rgb(255 255 255 / 0.6);
	}
	.assigned .cl,
	.assigned .cs {
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.assigned .cs {
		font-weight: 500;
		color: rgb(255 255 255 / 0.6);
	}
	.box > .none {
		align-self: flex-start;
		margin: 0 4px;
	}
	.picker {
		position: absolute;
		inset: 0;
		z-index: 2;
		display: grid;
		place-items: center;
		padding: var(--couch-pad);
		background: rgb(0 0 0 / 0.6);
	}
	.psheet {
		width: min(900px, 100%);
		max-height: 100%;
		overflow: auto;
		display: flex;
		flex-direction: column;
		gap: 10px;
		padding: 26px 28px;
		border-radius: 20px;
		border-top: 3px solid var(--ink);
		background: oklch(0.18 0.015 260);
		box-shadow: 0 20px 60px rgb(0 0 0 / 0.5);
	}
	.psheet h2 {
		display: flex;
		align-items: center;
		gap: 12px;
		margin: 0 0 8px;
		font-size: 22px;
		font-weight: 700;
	}
	.psheet .num {
		display: grid;
		place-items: center;
		width: 30px;
		height: 30px;
		border-radius: 50%;
		background: var(--ink);
		color: #111;
		font-size: 15px;
		font-weight: 800;
	}
	.picker .chip.mine {
		border-color: var(--ink);
		background: color-mix(in oklch, var(--ink) 30%, transparent);
	}
	.picker .chip.sound.off {
		border-color: rgb(255 255 255 / 0.5);
		background: rgb(255 255 255 / 0.16);
		color: #fff;
	}
	.tbtn {
		display: inline-grid;
		place-items: center;
		height: 40px;
		min-width: 52px;
		margin-left: -6px;
		padding: 0 12px;
		border: 1px dashed rgb(255 255 255 / 0.22);
		border-radius: 20px;
		background: transparent;
		color: rgb(255 255 255 / 0.7);
		font-size: 13px;
		font-weight: 600;
		cursor: pointer;
	}
	.tbtn.ok {
		border-style: solid;
		border-color: var(--ok, #3fb950);
		color: var(--ok, #3fb950);
	}
	.tpop {
		position: absolute;
		inset: 0;
		z-index: 3;
		display: grid;
		place-items: center;
		background: rgb(0 0 0 / 0.55);
	}
	.tsheet {
		width: min(460px, 90%);
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 14px;
		padding: 28px;
		border-radius: 20px;
		background: oklch(0.2 0.015 260);
		box-shadow: 0 20px 60px rgb(0 0 0 / 0.5);
		text-align: center;
	}
	.tsheet .tic {
		display: grid;
		place-items: center;
		width: 52px;
		height: 52px;
		border-radius: 50%;
		background: rgb(255 255 255 / 0.1);
	}
	.tsheet h2 {
		margin: 0;
		font-size: 19px;
	}
	.tsheet p {
		margin: 0;
		font-size: 14.5px;
		color: rgb(255 255 255 / 0.65);
	}
	.tsheet .terr {
		color: oklch(0.8 0.13 25);
	}
	.probe {
		display: flex;
		align-items: center;
		justify-content: center;
		gap: 12px;
		width: 100%;
		height: 76px;
		border-radius: 16px;
		border: 2px solid rgb(255 255 255 / 0.14);
		background: rgb(255 255 255 / 0.05);
		color: rgb(255 255 255 / 0.6);
		font-size: 16px;
		font-weight: 700;
		transition:
			background 0.12s,
			border-color 0.12s,
			color 0.12s;
	}
	.probe.lit {
		border-color: var(--ok, #3fb950);
		background: color-mix(in oklch, var(--ok, #3fb950) 22%, transparent);
		color: #fff;
	}
	.tsheet .tother {
		font-size: 13.5px;
		color: oklch(0.85 0.12 80);
	}
	.meter {
		width: 100%;
		height: 14px;
		border-radius: 7px;
		background: rgb(255 255 255 / 0.1);
		overflow: hidden;
	}
	.meter i {
		display: block;
		height: 100%;
		border-radius: 7px;
		background: var(--ok, #3fb950);
		transition: width 60ms linear;
	}
	.meter i.hot {
		background: oklch(0.82 0.16 130);
	}
	.done {
		align-self: flex-end;
		margin-top: 10px;
	}
	.chip .on {
		display: grid;
		place-items: center;
		flex: none;
		width: 20px;
		height: 20px;
		border-radius: 50%;
		background: var(--ink);
		color: #111;
		font-size: 11px;
		font-weight: 800;
	}
	.chip:hover {
		background: rgb(255 255 255 / 0.16);
	}
	.chip .cl,
	.chip .cs {
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.chip .cs {
		font-weight: 500;
		color: rgb(255 255 255 / 0.6);
	}
	.chip.sound.off {
		color: rgb(255 255 255 / 0.55);
	}
	.chip.static {
		cursor: default;
		border-style: dashed;
		background: transparent;
		color: rgb(255 255 255 / 0.6);
	}
	.assign {
		display: flex;
		flex-direction: column;
		gap: 8px;
		padding: 0 4px;
	}
	.ah {
		font-size: 11.5px;
		font-weight: 700;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: rgb(255 255 255 / 0.45);
	}
	.arow {
		display: flex;
		align-items: center;
		gap: 12px;
		min-height: 40px;
	}
	.al {
		flex: none;
		width: 128px;
		display: inline-flex;
		align-items: center;
		gap: 8px;
		font-size: 13.5px;
		font-weight: 600;
		color: rgb(255 255 255 / 0.7);
	}
	.arow .chips {
		flex: 1;
		min-width: 0;
		gap: 8px;
	}
	.none {
		align-self: center;
		font-size: 13.5px;
		color: rgb(255 255 255 / 0.35);
	}
	footer {
		display: flex;
		gap: 12px;
	}
	.cbtn {
		display: inline-flex;
		align-items: center;
		gap: 10px;
		height: 48px;
		padding: 0 22px;
		border: 1px solid rgb(255 255 255 / 0.16);
		border-radius: 24px;
		background: rgb(255 255 255 / 0.1);
		color: #fff;
		font-size: 15px;
		font-weight: 600;
		cursor: pointer;
	}
	.cbtn:hover {
		background: rgb(255 255 255 / 0.18);
	}
	.cbtn.primary {
		border-color: #fff;
		background: #fff;
		color: #111;
	}
</style>
