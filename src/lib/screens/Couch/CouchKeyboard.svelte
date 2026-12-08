<script lang="ts">
	// On-screen keyboard for the pad (couch search): letter keys on a grid the d-pad walks,
	// X / Square deletes (the nav's `data-navdelete` key), Done closes. A physical keyboard
	// types into the field as usual. Also the connect page's letter keys (`field` off, its own
	// symbol row, no space; Done = back to the number pad).
	import Icon from '#lib/Icon.svelte';
	import type { Action } from 'svelte/action';
	import { t, i18n } from '#lib/i18n.svelte.js';

	type Props = {
		value: string;
		navItem: Action<HTMLElement>;
		onInput: (v: string) => void;
		onDone: () => void;
		/** Show the search field above the keys (the couch search). */
		field?: boolean;
		/** Extra rows of symbols (e.g. `.-:` for host names); `|` starts another row. */
		symbols?: string;
		space?: boolean;
		/** The Done key's text (default "Done"). */
		doneLabel?: string;
		/** A Shift key (capitals) — passwords. */
		shift?: boolean;
	};
	let { value, navItem, onInput, onDone, field = true, symbols = '', space = true, doneLabel, shift = false }: Props =
		$props();
	let caps = $state(false);

	const ROWS = ['1234567890', 'qwertyuiop', 'asdfghjkl', 'zxcvbnm'];
	// The UI language's own letters as an extra row (game titles are mostly Latin).
	const EXTRA: Record<string, string> = { tr: 'çğıöşü' };
	const rows = $derived(
		field ? [...ROWS, ...(EXTRA[i18n.lang] ? [EXTRA[i18n.lang]] : [])] : [...ROWS, ...(symbols ? symbols.split('|') : [])]
	);
	const add = (k: string) => onInput(value + (caps ? k.toLocaleUpperCase(i18n.lang) : k));
</script>

{#if field}
<div class="field" aria-live="polite">
	<Icon name="search" size={18} />
	<input
		value={value}
		oninput={(e) => onInput((e.currentTarget as HTMLInputElement).value)}
		onkeydown={(e) => e.key === 'Enter' && onDone()}
		placeholder={t('couch.searchPh')}
		aria-label={t('couch.search')}
		spellcheck="false"
		autocomplete="off"
	/>
</div>
{/if}

<div class="keys">
	{#each rows as row (row)}
		<div class="krow">
			{#each [...row] as k (k)}
				<button class="key" class:lower={shift && !caps} use:navItem onclick={() => add(k)}>{k}</button>
			{/each}
		</div>
	{/each}
	<div class="krow">
		{#if shift}
			<button class="key mid" class:done={caps} use:navItem aria-pressed={caps} onclick={() => (caps = !caps)}>⇧ {t('couch.shift')}</button>
		{/if}
		{#if space}<button class="key wide" use:navItem onclick={() => add(' ')}>{t('couch.space')}</button>{/if}
		<button class="key mid del" data-navdelete="" use:navItem aria-label={t('couch.backspace')} onclick={() => onInput(value.slice(0, -1))}>
			<Icon name="backspace" size={18} />{t('gaming.delete')}
		</button>
		<button class="key mid" use:navItem onclick={() => onInput('')}>{t('couch.clear')}</button>
		<button class="key mid done" use:navItem onclick={onDone}>{doneLabel ?? t('couch.done')}</button>
	</div>
</div>

<style>
	.field {
		display: flex;
		align-items: center;
		gap: 12px;
		height: 56px;
		margin: 0 0 16px;
		padding: 0 18px;
		border-radius: 12px;
		background: rgb(255 255 255 / 0.08);
		color: rgb(255 255 255 / 0.6);
	}
	.field input {
		flex: 1;
		min-width: 0;
		border: none;
		outline: none;
		background: transparent;
		color: #fff;
		font: inherit;
		font-size: 20px;
	}
	.keys {
		display: flex;
		flex-direction: column;
		gap: 8px;
	}
	.krow {
		display: flex;
		justify-content: center;
		gap: 8px;
	}
	.key {
		flex: 0 0 auto;
		width: 52px;
		height: 52px;
		display: grid;
		place-items: center;
		border: none;
		border-radius: 10px;
		background: rgb(255 255 255 / 0.08);
		color: #fff;
		font: inherit;
		font-size: 19px;
		font-weight: 600;
		text-transform: uppercase;
		cursor: pointer;
	}
	.key:hover {
		background: rgb(255 255 255 / 0.16);
	}
	.key.wide {
		width: 172px;
		font-size: 15px;
		text-transform: none;
	}
	.key.mid {
		width: 100px;
		font-size: 15px;
		text-transform: none;
	}
	.key.lower {
		text-transform: none;
	}
	.key.del {
		display: flex;
		align-items: center;
		justify-content: center;
		gap: 8px;
	}
	.key.done {
		background: #fff;
		color: #111;
	}
</style>
