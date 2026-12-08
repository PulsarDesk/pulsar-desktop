<script lang="ts">
	// One 16:9 couch tile: the game's art as a cover (or a centred icon / initials when the
	// art is too small to fill it), the title on a shade at the bottom, optional corner tags.
	// Selected = pad / keyboard focus or the mouse over it (raised, accent ring).
	import Icon from '#lib/Icon.svelte';
	import type { Action } from 'svelte/action';

	type Props = {
		title: string;
		/** Small line under the title (device name, "Running", …). */
		sub?: string;
		img?: string;
		/** Icon name when there is no art (else the title's initials). */
		icon?: string;
		/** Tag in the top-left corner. */
		badge?: string;
		/** Busy (a fetch for this tile runs): a faint pulse. */
		busy?: boolean;
		selected?: boolean;
		size?: 'lg' | 'md';
		navItem: Action<HTMLElement>;
		/** Mark this tile as the first pad focus of the screen. */
		navDefault?: boolean;
		onselect?: () => void;
		onclick: () => void;
	};
	let {
		title,
		sub = '',
		img = '',
		icon = '',
		badge = '',
		busy = false,
		selected = false,
		size = 'md',
		navItem,
		navDefault = false,
		onselect,
		onclick
	}: Props = $props();

	// Art narrower than this is an icon (a PS5 host sends 80 px icons; the Steam logo is an
	// SVG mark) — shown centred, never stretched into a blurry cover.
	const SMALL_ART = 240;
	// Measured per picture: a stale answer for the previous `img` never applies to a new one.
	// Unknown (still loading) counts as a cover, so a big picture never flashes as an icon.
	let measured = $state<{ src: string; small: boolean } | null>(null);
	const small = $derived(img.endsWith('.svg') || (measured?.src === img && measured.small));
	function loaded(e: Event) {
		const el = e.currentTarget as HTMLImageElement;
		measured = { src: img, small: el.naturalWidth < SMALL_ART };
	}
	const initials = (s: string) =>
		s.split(/\s+/).filter(Boolean).map((w) => w[0]).slice(0, 2).join('').toUpperCase();
</script>

<button
	class="ctile {size}"
	class:sel={selected}
	class:art={!!img && !small}
	class:busy
	data-navdefault={navDefault ? '' : undefined}
	use:navItem
	onfocus={onselect}
	onpointerenter={onselect}
	{onclick}
	aria-label={sub ? `${title}, ${sub}` : title}
>
	{#if img}
		<img src={img} alt="" class:icon={small} onload={loaded} decoding="async" />
	{:else}
		<span class="mark">
			{#if icon}<Icon name={icon} size={30} />{:else}{initials(title)}{/if}
		</span>
	{/if}
	<span class="foot">
		<span class="name">{title}</span>
		{#if sub}<span class="sub">{sub}</span>{/if}
	</span>
	{#if badge}<span class="badge">{badge}</span>{/if}
</button>

<style>
	.ctile {
		position: relative;
		flex: none;
		aspect-ratio: 16 / 9;
		padding: 0;
		border: 1px solid rgb(255 255 255 / 0.08);
		border-radius: 12px;
		background: rgb(255 255 255 / 0.06);
		color: #fff;
		cursor: pointer;
		overflow: hidden;
		display: grid;
		place-items: center;
		transition:
			transform 140ms var(--ease),
			box-shadow 140ms var(--ease),
			border-color 140ms var(--ease);
	}
	.ctile.lg {
		height: clamp(130px, 22vh, 220px);
	}
	.ctile.md {
		height: clamp(104px, 17vh, 168px);
	}
	.ctile img {
		position: absolute;
		inset: 0;
		width: 100%;
		height: 100%;
		object-fit: cover;
		display: block;
	}
	.ctile img.icon {
		position: static;
		width: auto;
		height: 46%;
		aspect-ratio: 1;
		max-width: 46%;
		margin-bottom: 22px;
		border-radius: 14px;
		object-fit: contain;
	}
	.mark {
		width: 60px;
		height: 60px;
		margin-bottom: 22px;
		border-radius: 16px;
		background: rgb(255 255 255 / 0.1);
		color: rgb(255 255 255 / 0.85);
		display: grid;
		place-items: center;
		font-weight: 700;
		font-size: 21px;
		font-family: var(--font-display);
	}
	.foot {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		padding: 22px 12px 9px;
		display: flex;
		flex-direction: column;
		gap: 1px;
		text-align: left;
		background: linear-gradient(180deg, transparent, rgb(0 0 0 / 0.78));
	}
	.name {
		font-size: 13.5px;
		font-weight: 600;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.sub {
		font-size: 11.5px;
		color: rgb(255 255 255 / 0.7);
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.ctile:hover {
		border-color: rgb(255 255 255 / 0.22);
	}
	.ctile.sel {
		transform: scale(1.05);
		border-color: #fff;
		box-shadow:
			0 0 0 2px #fff,
			0 14px 34px -10px rgb(0 0 0 / 0.7);
		z-index: 1;
	}
	.ctile.busy {
		animation: busy 1.2s ease-in-out 6;
	}
	@keyframes busy {
		50% {
			opacity: 0.55;
		}
	}
	.badge {
		position: absolute;
		top: 8px;
		left: 8px;
		padding: 3px 8px;
		border-radius: 6px;
		background: #fff;
		color: #111;
		font-size: 11px;
		font-weight: 700;
		letter-spacing: 0.02em;
	}
	@media (prefers-reduced-motion: reduce) {
		.ctile {
			transition: none;
		}
		.ctile.sel {
			transform: none;
		}
		.ctile.busy {
			animation: none;
		}
	}
</style>
