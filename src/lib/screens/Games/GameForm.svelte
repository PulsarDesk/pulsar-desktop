<script lang="ts">
	import Modal from '#lib/Modal.svelte';
	import Icon from '#lib/Icon.svelte';
	import { api } from '#lib/api.js';
	import { addGame, updateGame, isBuiltin, type Game, type GameType } from '#lib/games.svelte.js';
	import { t } from '#lib/i18n.svelte.js';

	export type GameDraft = { title: string; type: 'program'; path: string; args: string; image: string };
	type Props = {
		/** Open the modal: edit `g`, or add (prefilled from `draft` when given). */
		open?: (g?: Game, draft?: GameDraft) => void;
		/** Fill the open form from a dropped / picked file. */
		fill?: (d: GameDraft) => void;
		/** Whether the modal is open (the Games screen routes a file drop into it). */
		isOpen?: boolean;
		/** Files are being dragged over the window. */
		dragging?: boolean;
	};
	let { open = $bindable(), fill = $bindable(), isOpen = $bindable(false), dragging = false }: Props = $props();

	const typeLabel = (ty: GameType) => t('type.' + ty);
	const TYPES: GameType[] = ['program', 'command'];

	let showForm = $state(false);
	let editingId = $state<string | null>(null);
	let form = $state<Omit<Game, 'id'>>(blank());
	let coverInput = $state<HTMLInputElement>();

	// Cover image: either a URL typed into the field, or a local file read as a data URL.
	function onCoverFile(e: Event) {
		const f = (e.target as HTMLInputElement).files?.[0];
		if (!f) return;
		const reader = new FileReader();
		reader.onload = () => (form.image = String(reader.result));
		reader.readAsDataURL(f);
	}

	// The advanced section starts open only when the game uses something in it.
	let advOpen = $state(false);
	const canSave = $derived(
		!!form.title.trim() &&
			(!!(editingId && isBuiltin(editingId)) ||
				(form.type === 'program' ? !!form.path.trim() : !!form.command.trim()))
	);
	const fileName = (p: string) => p.split(/[\\/]/).pop() ?? p;

	// The title / cover the last file gave: replaced by the next file unless the user changed them.
	let autoTitle = '';
	let autoImage = '';
	function fillDraft(d: GameDraft) {
		form.type = 'program';
		form.path = d.path;
		form.args = d.args;
		if (!form.title.trim() || form.title === autoTitle) form.title = d.title;
		if (d.image && (!form.image || form.image === autoImage)) form.image = d.image;
		autoTitle = d.title;
		autoImage = d.image;
	}
	fill = fillDraft;
	let reading = $state(false);
	async function pickProgram() {
		const p = await api.pickProgram().catch(() => null);
		if (!p) return;
		reading = true;
		const d = await api.inspectGameFile(p).catch(() => null);
		reading = false;
		fillDraft(d ?? { title: fileName(p).replace(/\.[^.]+$/, ''), type: 'program', path: p, args: '', image: '' });
	}

	function blank(): Omit<Game, 'id'> {
		return { title: '', type: 'program', path: '', args: '', command: '', image: '', cmdStart: '', cmdStop: '' };
	}

	// Exposed to the parent (bound function prop) so the "+" button and per-game
	// edit buttons can open this modal in add/edit mode.
	$effect(() => {
		isOpen = showForm;
	});
	open = (g?: Game, draft?: GameDraft) => {
		autoTitle = '';
		autoImage = '';
		if (g) {
			editingId = g.id;
			form = { title: g.title, type: g.type, path: g.path, args: g.args, command: g.command, image: g.image, cmdStart: g.cmdStart, cmdStop: g.cmdStop, coopMutexes: g.coopMutexes ?? '', coopProfile: g.coopProfile ?? false };
		} else {
			editingId = null;
			form = blank();
			if (draft) fillDraft(draft);
		}
		advOpen =
			form.type !== 'program' ||
			!!(form.args || form.cmdStart || form.cmdStop || form.coopMutexes || form.coopProfile) ||
			(!!form.image && !form.image.startsWith('data:'));
		showForm = true;
	};

	function submitForm() {
		if (!form.title.trim()) return;
		if (editingId) updateGame(editingId, form);
		else addGame(form);
		showForm = false;
	}
</script>

{#if showForm}
	<Modal title={editingId ? t('games.editTitle') : t('games.add')} onClose={() => (showForm = false)}>
		<div class="f">
			<!-- 1. The program: one button opens the file picker; the title follows its name. -->
			{#if form.type === 'program'}
				{#if form.path}
					<div class="picked">
						<span class="pname">{fileName(form.path)}</span>
						<span class="ppath mono" title={form.path}>{form.path}</span>
						<button type="button" class="btn btn-ghost" onclick={pickProgram}>{t('games.changeProgram')}</button>
					</div>
				{:else}
					<button type="button" class="pick" class:over={dragging} disabled={reading} onclick={pickProgram}>
						<Icon name="download" size={22} />
						<span class="pt">{dragging ? t('games.dropHere') : t('games.pickProgram')}</span>
						<span class="ph">{t('games.pickHint')}</span>
					</button>
				{/if}
			{/if}

			<!-- 2. Its name. -->
			<span class="fl">{t('games.fTitle')}</span>
			<div class="field"><input bind:value={form.title} placeholder={t('games.fTitlePlaceholder')} aria-label={t('games.fTitle')} /></div>

			<!-- 3. A cover picture (optional). -->
			<span class="fl">{t('games.fCover')}</span>
			<div class="cover-row">
				{#if form.image}
					<div class="cover-prev"><img src={form.image} alt="" /><button type="button" class="clear" onclick={() => (form.image = '')} aria-label={t('games.fCoverClear')}>×</button></div>
				{/if}
				<button type="button" class="btn btn-ghost" onclick={() => coverInput?.click()}>{t('games.fCoverUpload')}</button>
				<input bind:this={coverInput} type="file" accept="image/*" class="hidden-file" onchange={onCoverFile} />
			</div>

			<!-- Everything else is for special cases. -->
			<details class="adv" bind:open={advOpen}>
				<summary>{t('games.advanced')}</summary>
				<div class="f">
					<span class="fl">{t('games.fType')}</span>
					<div class="seg">
						{#each TYPES as v (v)}
							<button class:active={form.type === v} onclick={() => (form.type = v)}>{typeLabel(v)}</button>
						{/each}
					</div>
					{#if form.type === 'program'}
						<span class="fl">{t('games.fExePath')}</span>
						<div class="field"><input bind:value={form.path} placeholder={t('games.fExePlaceholder')} aria-label={t('games.fPathAria')} style="font-family:var(--font-mono)" /></div>
						<span class="fl">{t('games.fArgs')}</span>
						<div class="field"><input bind:value={form.args} placeholder="--fullscreen" aria-label={t('games.fArgsAria')} /></div>
					{:else}
						<span class="fl">{t('games.fCommand')}</span>
						<div class="field"><input bind:value={form.command} placeholder="steam steam://rungameid/…" aria-label={t('games.fCommand')} style="font-family:var(--font-mono)" /></div>
					{/if}
					<span class="fl">{t('games.fCoverUrl')}</span>
					<div class="field"><input bind:value={form.image} placeholder={t('games.fCoverPlaceholder')} aria-label={t('games.fCoverUrl')} /></div>
					<span class="fl">{t('games.fCmdStart')}</span>
					<div class="field"><input bind:value={form.cmdStart} placeholder={t('games.fCmdStartPlaceholder')} aria-label={t('games.fCmdStartAria')} style="font-family:var(--font-mono)" /></div>
					<span class="fl">{t('games.fCmdStop')}</span>
					<div class="field"><input bind:value={form.cmdStop} placeholder={t('games.fCmdStopPlaceholder')} aria-label={t('games.fCmdStopAria')} style="font-family:var(--font-mono)" /></div>
					{#if form.type === 'program'}
						<!-- Same-host co-op: how a SECOND copy of this game may start next to the first. -->
						<span class="fl">{t('games.fCoopMutexes')}</span>
						<div class="field"><input bind:value={form.coopMutexes} placeholder={t('games.fCoopMutexesPlaceholder')} aria-label={t('games.fCoopMutexes')} style="font-family:var(--font-mono)" /></div>
						<label class="fcheck">
							<input type="checkbox" bind:checked={form.coopProfile} />
							<span>{t('games.fCoopProfile')}</span>
						</label>
					{/if}
				</div>
			</details>

			<div class="factions">
				<button class="btn btn-ghost" onclick={() => (showForm = false)}>{t('games.cancel')}</button>
				<button class="btn btn-primary" disabled={!canSave} onclick={submitForm}>{t('games.fSave')}</button>
			</div>
		</div>
	</Modal>
{/if}

<style>
	.pick {
		display: grid;
		justify-items: center;
		gap: 4px;
		padding: 22px 16px;
		border: 1.5px dashed var(--border-strong);
		border-radius: var(--r-lg);
		background: var(--surface);
		color: var(--text);
		font: inherit;
		cursor: pointer;
	}
	.pick.over {
		border-style: solid;
		border-color: var(--accent);
		background: var(--accent-soft);
		transform: scale(1.01);
	}
	.pick {
		transition:
			background 120ms var(--ease),
			border-color 120ms var(--ease),
			transform 120ms var(--ease);
	}
	.pick:hover {
		border-color: var(--accent);
		background: var(--accent-soft);
	}
	.pt {
		font-size: 15px;
		font-weight: 600;
	}
	.ph {
		font-size: 12.5px;
		color: var(--text-muted);
	}
	.picked {
		display: grid;
		grid-template-columns: 1fr auto;
		grid-template-rows: auto auto;
		column-gap: 12px;
		align-items: center;
		padding: 12px 14px;
		border: 1px solid var(--border);
		border-radius: var(--r-lg);
		background: var(--surface);
	}
	.picked .btn {
		grid-row: 1 / 3;
		grid-column: 2;
	}
	.pname {
		font-weight: 600;
		font-size: 14px;
	}
	.ppath {
		font-size: 11.5px;
		color: var(--text-faint);
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
		min-width: 0;
	}
	.adv {
		margin-top: 12px;
		border-top: 1px solid var(--border);
		padding-top: 10px;
	}
	.adv summary {
		cursor: pointer;
		font-size: 13px;
		font-weight: 600;
		color: var(--text-muted);
	}
	.fcheck {
		display: flex;
		align-items: center;
		gap: 8px;
		font-size: 12.5px;
		color: var(--text-muted);
	}
	.f {
		display: flex;
		flex-direction: column;
		gap: 6px;
	}
	.fl {
		display: block;
		font-size: 12px;
		font-weight: 600;
		color: var(--text-muted);
		margin-top: 8px;
	}
	.factions {
		display: flex;
		justify-content: flex-end;
		gap: 10px;
		margin-top: 18px;
	}
	.cover-row {
		display: flex;
		gap: 10px;
		align-items: center;
	}
	.hidden-file {
		display: none;
	}
	.cover-prev {
		position: relative;
		width: 160px;
		height: 90px;
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		overflow: hidden;
		background: var(--surface-2);
	}
	.cover-prev img {
		width: 100%;
		height: 100%;
		object-fit: cover;
		display: block;
	}
	.cover-prev .clear {
		position: absolute;
		top: 4px;
		right: 4px;
		width: 20px;
		height: 20px;
		border: none;
		border-radius: 50%;
		background: oklch(0.2 0.02 265 / 0.6);
		color: #fff;
		font-size: 14px;
		line-height: 1;
		cursor: pointer;
		display: grid;
		place-items: center;
	}
</style>
