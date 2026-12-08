<script lang="ts">
	// "Connect to a device" as a couch page (not a pop-up): the title big on the left with
	// the typed ID under it, the keypad on the right. Type with the pad (keypad), a keyboard
	// (the ID box) or a TV remote; A on Connect / Enter opens the device's games. B returns
	// (the shell's back handler). "ABC" swaps the keypad for letter keys (host names; nobody
	// needs a physical keyboard), "123" swaps back.
	import { onDestroy, tick } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import Numpad from '#lib/screens/Gaming/Numpad.svelte';
	import CouchKeyboard from './CouchKeyboard.svelte';
	import { t } from '#lib/i18n.svelte.js';
	import { canConnectTarget, fmtTarget, guardIdSpaces, reformatInput } from '#lib/connectTarget.js';
	import type { GamepadNav } from '#lib/gamepadNav.svelte.js';

	type Props = {
		nav: GamepadNav;
		onPick: (id: string) => void;
	};
	let { nav, onPick }: Props = $props();
	const navItem = nav.item;

	let target = $state('');
	let inputEl = $state<HTMLInputElement>();
	let letters = $state(false);
	/** Back (B / Esc) on the letter keys returns to the number pad, not out of the page. */
	const backToNumbers = () => void swap();
	onDestroy(() => nav.popBack(backToNumbers));
	/** Swap the keypad, keeping the pad on the swap key's place. */
	async function swap() {
		letters = !letters;
		if (letters) nav.pushBack(backToNumbers);
		else nav.popBack(backToNumbers);
		await tick();
		const k = document.querySelector<HTMLElement>(letters ? '.cconnect .right .done' : '.cconnect .right .abc');
		if (k) nav.focus(k);
	}
	const canConnect = $derived(canConnectTarget(target));

	function go() {
		if (canConnect) onPick(fmtTarget(target));
	}

	tick().then(() => (inputEl ? nav.focus(inputEl) : nav.focusFirst()));
</script>

<div class="cconnect">
	<div class="left">
		<span class="eyebrow"><Icon name="monitor" size={16} />{t('couch.connectSub')}</span>
		<h1>{t('couch.connect')}</h1>
		<input
			class="idbox"
			bind:this={inputEl}
			use:navItem
			value={target}
			oninput={(e) => (target = reformatInput(e.currentTarget))}
			onkeydown={(e) => (e.key === 'Enter' ? go() : guardIdSpaces(e))}
			placeholder="000 000 000"
			aria-label={t('home.targetAria')}
			inputmode="numeric"
			spellcheck="false"
			autocomplete="off"
		/>
		<p class="hint">{t('home.idOrIp')}</p>
		<div class="actions">
			<button class="cbtn primary" use:navItem disabled={!canConnect} onclick={go}>
				<Icon name="gaming" size={18} />{t('gaming.connect')}
			</button>
		</div>
	</div>
	<div class="right" class:letters data-navside>
		{#if letters}
			<CouchKeyboard
				value={target}
				{navItem}
				field={false}
				symbols=".-:"
				space={false}
				doneLabel="123"
				onInput={(v) => (target = fmtTarget(v))}
				onDone={swap}
			/>
		{:else}
			<Numpad value={target} setValue={(v) => (target = fmtTarget(v))} {navItem} />
			<button class="key abc" use:navItem onclick={swap} aria-label={t('couch.letters')}>
				<Icon name="keyboard" size={18} />ABC
			</button>
		{/if}
	</div>
</div>

<style>
	.cconnect {
		flex: 1;
		min-height: 0;
		display: flex;
		align-items: flex-end;
		justify-content: space-between;
		gap: clamp(24px, 6vw, 96px);
		padding: 0 var(--couch-pad) clamp(28px, 7vh, 80px);
	}
	.left {
		flex: 1;
		min-width: 0;
		display: flex;
		flex-direction: column;
		gap: 12px;
		max-width: 720px;
	}
	.eyebrow {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		font-size: 14px;
		font-weight: 600;
		color: rgb(255 255 255 / 0.8);
	}
	h1 {
		margin: 0;
		font-family: var(--font-display);
		font-size: clamp(36px, 6vw, 76px);
		font-weight: 700;
		letter-spacing: -0.02em;
		line-height: 1.02;
		color: #fff;
	}
	.idbox {
		width: 100%;
		margin-top: 8px;
		padding: 14px 12px 10px;
		border: none;
		border-bottom: 2px solid rgb(255 255 255 / 0.25);
		border-radius: 0;
		background: transparent;
		outline: none;
		color: #fff;
		font-family: var(--font-mono);
		font-size: clamp(30px, 4.2vw, 54px);
		font-weight: 600;
		letter-spacing: 0.08em;
	}
	.idbox::placeholder {
		color: rgb(255 255 255 / 0.22);
	}
	/* Selected: no ring like the buttons — the line under the ID lights up and the box gets
	   a soft fill instead (it reads as "typing here"). */
	.idbox:focus,
	:global(:root) .idbox:global([data-navfocus]) {
		outline: none;
		box-shadow: 0 3px 0 0 #fff !important;
		border-bottom-color: #fff !important;
		background: linear-gradient(0deg, rgb(255 255 255 / 0.09), transparent 85%);
	}
	.hint {
		margin: 0;
		font-size: 14px;
		color: rgb(255 255 255 / 0.55);
	}
	.actions {
		display: flex;
		gap: 12px;
		margin-top: 10px;
	}
	.actions .cbtn:disabled {
		opacity: 0.45;
		cursor: default;
	}
	.right {
		flex: none;
		width: clamp(260px, 30vw, 380px);
	}
	.right.letters {
		width: auto;
	}
	/* The number pad's big key text is for digits; the letter keys' word keys stay small. */
	.right.letters :global(.key.mid) {
		width: 124px;
		font-size: 16px;
	}
	.right.letters :global(.key svg) {
		flex: none;
	}
	.abc {
		width: 100%;
		margin-top: 10px;
		height: 56px;
		display: flex;
		align-items: center;
		justify-content: center;
		gap: 10px;
		border: 1px solid var(--border);
		border-radius: 14px;
		background: var(--surface-2);
		color: var(--text);
		font: inherit;
		font-size: 16px;
		font-weight: 700;
		letter-spacing: 0.06em;
		cursor: pointer;
	}
	.right :global(.numpad) {
		max-width: none;
	}
	.right :global(.key) {
		border-radius: 14px;
		font-size: 26px;
	}
	.right :global(.key.wide) {
		display: flex;
		align-items: center;
		justify-content: center;
		gap: 8px;
		font-size: 16px;
	}
	@media (max-width: 760px) {
		.cconnect {
			flex-direction: column;
			align-items: stretch;
			justify-content: flex-end;
		}
		.right {
			width: 100%;
		}
	}
</style>
