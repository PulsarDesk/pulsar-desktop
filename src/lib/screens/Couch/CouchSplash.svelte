<script lang="ts">
	// The couch interface's start (like Steam Big Picture's): the Pulsar mark grows out of a
	// light pulse on the dark couch background, the name rises under it, then it all fades into
	// the couch home, with Pulsar's start sound (Settings). ~1.7 s; any key, click or pad
	// button skips it.
	import { onMount } from 'svelte';
	import PulsarMark from '#lib/PulsarMark.svelte';
	import { t } from '#lib/i18n.svelte.js';
	import { couchStartSound } from './feedback.js';

	let { onDone }: { onDone: () => void } = $props();

	let leaving = $state(false);
	let finished = false;
	function finish() {
		if (finished) return;
		finished = true;
		leaving = true;
		setTimeout(onDone, 380);
	}

	onMount(() => {
		const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches;
		couchStartSound();
		const timer = setTimeout(finish, reduce ? 500 : 1700);
		const skip = () => finish();
		window.addEventListener('keydown', skip, true);
		// A pad button skips too (the browser Gamepad API; Linux has only the bridge, where the
		// splash simply runs its short course).
		let raf = 0;
		const poll = () => {
			try {
				const pads = navigator.getGamepads?.() ?? [];
				if (pads.some((p) => p?.buttons.some((b) => b.pressed))) return finish();
			} catch {
				/* no Gamepad API */
			}
			if (!finished) raf = requestAnimationFrame(poll);
		};
		if (!/linux/i.test(navigator.userAgent)) raf = requestAnimationFrame(poll);
		return () => {
			clearTimeout(timer);
			cancelAnimationFrame(raf);
			window.removeEventListener('keydown', skip, true);
		};
	});
</script>

<div class="csplash" class:leaving onpointerdown={finish} role="presentation" aria-hidden="true">
	<div class="glow"></div>
	<div class="pulse"></div>
	<div class="mark"><PulsarMark size={112} color="#fff" /></div>
	<div class="word">Pulsar</div>
	<div class="sub">{t('couch.splashSub')}</div>
</div>

<style>
	.csplash {
		position: fixed;
		inset: 0;
		z-index: 250;
		display: flex;
		flex-direction: column;
		align-items: center;
		justify-content: center;
		background: oklch(0.11 0.015 260);
		color: #fff;
		overflow: hidden;
		transition: opacity 0.38s ease;
	}
	.csplash.leaving {
		opacity: 0;
	}
	.glow {
		position: absolute;
		width: 90vmax;
		height: 90vmax;
		border-radius: 50%;
		background: radial-gradient(circle, oklch(0.45 0.14 265 / 0.45), transparent 60%);
		animation: glow 1.7s ease-out both;
	}
	.pulse {
		position: absolute;
		width: 140px;
		height: 140px;
		margin-top: -64px;
		border-radius: 50%;
		border: 2px solid rgb(255 255 255 / 0.7);
		animation: pulse 1.2s 0.15s cubic-bezier(0.2, 0.7, 0.3, 1) both;
	}
	.mark {
		position: relative;
		animation: mark 0.9s cubic-bezier(0.2, 0.8, 0.25, 1.15) both;
	}
	.word {
		position: relative;
		margin-top: 22px;
		font-family: var(--font-display);
		font-size: 42px;
		font-weight: 700;
		letter-spacing: 0.04em;
		animation: rise 0.7s 0.35s ease-out both;
	}
	.sub {
		position: relative;
		margin-top: 6px;
		font-size: 13px;
		font-weight: 700;
		letter-spacing: 0.2em;
		text-transform: uppercase;
		color: rgb(255 255 255 / 0.55);
		animation: rise 0.7s 0.55s ease-out both;
	}
	@keyframes glow {
		from {
			transform: scale(0.4);
			opacity: 0;
		}
		to {
			transform: scale(1);
			opacity: 1;
		}
	}
	@keyframes pulse {
		from {
			transform: scale(0.6);
			opacity: 0.9;
		}
		to {
			transform: scale(4);
			opacity: 0;
		}
	}
	@keyframes mark {
		from {
			transform: scale(0.55);
			opacity: 0;
		}
		to {
			transform: scale(1);
			opacity: 1;
		}
	}
	@keyframes rise {
		from {
			transform: translateY(14px);
			opacity: 0;
		}
		to {
			transform: none;
			opacity: 1;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.glow,
		.pulse,
		.mark,
		.word,
		.sub {
			animation: none;
		}
		.pulse {
			display: none;
		}
	}
</style>
