<script lang="ts">
	import Icon from '#lib/Icon.svelte';
	import DropCover from '#lib/DropCover.svelte';
	import TransferList from '#lib/TransferList.svelte';
	import { t } from '#lib/i18n.svelte.js';
	import { api, onFileDrop, onFsEntries, onTransfer, type FsEntry } from '#lib/api.js';
	import { listenScope } from '#lib/api.events.js';
	import en from '#lib/i18n/en.json';

	// Two-pane (AnyDesk-style) file manager of a session, in its own window: LEFT = this
	// device (local_ls), RIGHT = the host (fsList over the session; replies arrive
	// asynchronously as the `fs-entries` event). Both sides speak HOME-relative
	// paths with `/` separators ("" = home) and are jailed to HOME in Rust, so the
	// breadcrumb math here never has to care about OS path syntax. The copying itself is
	// `transfers.rs`; TransferList shows it.
	type Props = { playId: number };
	let { playId }: Props = $props();

	let localPath = $state('');
	let localEntries = $state<FsEntry[]>([]);
	let localLoading = $state(true);
	let remotePath = $state('');
	let remoteEntries = $state<FsEntry[]>([]);
	let remoteLoading = $state(true);
	// Why the last action did not start (already in our language: Rust says it).
	let note = $state('');
	let noteTimer: ReturnType<typeof setTimeout> | undefined;
	let received = $state('');
	/** The host runs an older Pulsar: single files only, always into its received-files folder. */
	let old = $state(false);
	let dropping = $state(false);

	function failed(e: unknown) {
		note = String(e);
		clearTimeout(noteTimer);
		noteTimer = setTimeout(() => (note = ''), 8000);
	}

	// The host says why it lists nothing in English (its own language is not ours): show our
	// translation. Any other notice line stays as it came.
	const notice = (name: string) => (name === en['files.noControl'] ? t('files.noControl') : name);

	const join = (p: string, n: string) => (p ? `${p}/${n}` : n);
	const segs = (p: string) => (p ? p.split('/') : []);
	const parent = (p: string) => p.split('/').slice(0, -1).join('/');

	// Home itself is not a target: such copies go to the folder for received files.
	const dest = $derived(old ? '' : remotePath);
	const target = (path: string, usual: string) => (path ? path : usual);

	async function loadLocal(path: string) {
		localLoading = true;
		localPath = path;
		let list: FsEntry[] = [];
		try {
			list = await api.localLs(path);
		} catch {
			// shown as an empty folder
		}
		if (localPath !== path) return;
		localEntries = list;
		localLoading = false;
	}

	function loadRemote(path: string) {
		remoteLoading = true;
		remotePath = path; // optimistic — the host echoes it back in the reply
		api.fsList(playId, path).catch(() => (remoteLoading = false));
	}

	$effect(() => {
		const id = playId;
		const scope = listenScope();
		scope.add(
			onFsEntries((e) => {
				if (e.id !== id) return;
				remotePath = e.path;
				remoteEntries = e.entries;
				remoteLoading = false;
				// It answered, so by now it is known what it can do.
				api.transferList('play', id).then((l) => (old = l.old)).catch(() => {});
			}),
			// Something new is there: show it.
			onTransfer((e) => {
				if (e.side !== 'play' || !e.sessions.includes(id) || e.item.state !== 'done') return;
				if (e.item.outgoing) api.fsList(id, remotePath).catch(() => {});
				else void loadLocal(localPath);
			}),
			onFileDrop((kind, paths) => {
				dropping = kind === 'over';
				if (kind === 'drop' && paths.length) api.transferSend(id, paths, dest).catch(failed);
			})
		);
		api.receivedFolder().then((p) => (received = p)).catch(() => {});
		loadLocal('');
		loadRemote('');
		return scope.dispose;
	});

	function fmtSize(n: number): string {
		if (n < 1024) return `${n} B`;
		if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
		if (n < 1024 * 1024 * 1024) return `${(n / 1024 / 1024).toFixed(1)} MB`;
		return `${(n / 1024 / 1024 / 1024).toFixed(1)} GB`;
	}

	const download = (e: FsEntry) =>
		api.fsGet(playId, join(remotePath, e.name), e.dir, localPath).catch(failed);
	const upload = (e: FsEntry) => api.sendFilePath(playId, join(localPath, e.name), dest).catch(failed);
	const pick = (folder: boolean) => api.transferPick(playId, folder, dest).catch(failed);
	const pickReceived = () => api.pickReceivedFolder().then((p) => (received = p)).catch(failed);
</script>

{#snippet crumbs(path: string, nav: (p: string) => void, label: string)}
	<nav class="crumbs" aria-label={label}>
		<button class="crumb" onclick={() => nav('')}>{t('files.home')}</button>
		{#each segs(path) as seg, i (i)}
			<span class="sep">/</span>
			<button
				class="crumb"
				onclick={() =>
					nav(
						segs(path)
							.slice(0, i + 1)
							.join('/')
					)}>{seg}</button
			>
		{/each}
	</nav>
{/snippet}

{#snippet act(e: FsEntry, action: (e: FsEntry) => void, icon: string, label: string)}
	<button class="act" title={label} aria-label={`${label}: ${e.name}`} onclick={() => action(e)}>
		<Icon name={icon} size={13} />
	</button>
{/snippet}

{#snippet listing(
	path: string,
	entries: FsEntry[],
	loading: boolean,
	nav: (p: string) => void,
	action: (e: FsEntry) => void,
	actionIcon: string,
	actionLabel: string
)}
	<div class="list">
		{#if loading}
			<div class="state">{t('files.loading')}</div>
		{:else}
			{#if path}
				<button class="row" onclick={() => nav(parent(path))}>
					<Icon name="folder" size={14} />
					<span class="nm up">{t('files.up')}</span>
				</button>
			{/if}
			{#if entries.length === 0}
				<div class="state">{t('files.empty')}</div>
			{:else}
				{#each entries as e (e.name)}
					{#if e.sentinel}
						<div class="row sentinel" aria-label={notice(e.name)}>
							<span class="nm trunc">{notice(e.name)}</span>
						</div>
					{:else if e.dir}
						<div class="row dir">
							<button class="into" onclick={() => nav(join(path, e.name))}>
								<Icon name="folder" size={14} />
								<span class="nm">{e.name}</span>
							</button>
							{#if !old}{@render act(e, action, actionIcon, actionLabel)}{/if}
						</div>
					{:else}
						<div class="row file">
							<Icon name="file" size={14} />
							<span class="nm selectable">{e.name}</span>
							<span class="sz mono">{fmtSize(e.size)}</span>
							{@render act(e, action, actionIcon, actionLabel)}
						</div>
					{/if}
				{/each}
			{/if}
		{/if}
	</div>
{/snippet}

<div class="files">
	{#if dropping}<DropCover icon="upload" text={t('files.drop')} />{/if}
	<div class="tools">
		<button class="tool" onclick={() => pick(false)}><Icon name="file" size={14} />{t('files.sendFiles')}</button>
		{#if !old}
			<button class="tool" onclick={() => pick(true)}><Icon name="folder" size={14} />{t('files.sendFolder')}</button>
		{/if}
		<span class="hint">{old ? t('files.oldPeer') : t('files.dropHint')}</span>
	</div>
	<div class="panes">
		<section class="pane" aria-label={t('files.local')}>
			<div class="pane-head"><Icon name="monitor" size={13} />{t('files.local')}</div>
			{@render crumbs(localPath, loadLocal, t('files.local'))}
			{@render listing(
				localPath,
				localEntries,
				localLoading,
				loadLocal,
				upload,
				'upload',
				t('files.upload')
			)}
			<div class="target">
				<span class="nm" title={target(localPath, received)}>{t('files.saveIn', { folder: target(localPath, received) })}</span>
				{#if !localPath}<button class="crumb" onclick={pickReceived}>{t('files.changeFolder')}</button>{/if}
			</div>
		</section>
		<section class="pane" aria-label={t('files.remote')}>
			<div class="pane-head"><Icon name="wifi" size={13} />{t('files.remote')}</div>
			{@render crumbs(remotePath, loadRemote, t('files.remote'))}
			{@render listing(
				remotePath,
				remoteEntries,
				remoteLoading,
				loadRemote,
				download,
				'download',
				t('files.download')
			)}
			<div class="target">
				<span class="nm" title={dest}>{t('files.sendTo', { folder: target(dest, t('files.theirReceived')) })}</span>
			</div>
		</section>
	</div>
	{#if note}<div class="files-note selectable" role="alert">{note}</div>{/if}
	<div class="xfers"><TransferList side="play" session={playId} /></div>
</div>

<style>
	.files {
		display: flex;
		flex-direction: column;
		flex: 1;
		min-height: 0;
	}
	.tools {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 8px;
		padding-bottom: 10px;
	}
	.tool {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		padding: 6px 11px;
		border: 1px solid oklch(0.36 0.016 265);
		border-radius: var(--r-sm);
		background: oklch(0.26 0.014 265 / 0.9);
		color: oklch(0.92 0.008 265);
		font-size: 12px;
		cursor: pointer;
		transition: background var(--dur) var(--ease);
	}
	.tool:hover {
		background: var(--accent);
		border-color: var(--accent);
		color: #fff;
	}
	.hint {
		font-size: 11px;
		color: oklch(0.68 0.02 265);
	}
	.target {
		display: flex;
		align-items: center;
		gap: 6px;
		padding: 5px 9px;
		border-top: 1px solid oklch(0.3 0.014 265 / 0.5);
		font-size: 11px;
		color: oklch(0.72 0.02 265);
	}
	/* The list takes what it needs, up to half of the window. */
	.xfers {
		flex: 0 1 auto;
		max-height: 45%;
		min-height: 0;
		display: flex;
		flex-direction: column;
	}
	.xfers :global(> section) {
		padding-top: 12px;
	}
	.panes {
		flex: 1;
		min-height: 0;
		display: grid;
		grid-template-columns: 1fr 1fr;
		gap: 10px;
	}
	.pane {
		min-width: 0;
		display: flex;
		flex-direction: column;
		border: 1px solid oklch(0.3 0.014 265 / 0.6);
		border-radius: var(--r-sm);
		background: oklch(0.2 0.012 265 / 0.6);
		overflow: hidden;
	}
	.pane-head {
		display: flex;
		align-items: center;
		gap: 6px;
		padding: 7px 9px;
		font-size: 10px;
		font-weight: 700;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: oklch(0.66 0.02 265);
		border-bottom: 1px solid oklch(0.3 0.014 265 / 0.6);
	}
	.crumbs {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 2px;
		padding: 5px 8px;
		border-bottom: 1px solid oklch(0.3 0.014 265 / 0.5);
		font-size: 11px;
	}
	.crumb {
		border: none;
		background: transparent;
		padding: 1px 3px;
		border-radius: 4px;
		color: oklch(0.8 0.02 265);
		font-size: 11px;
		cursor: pointer;
		max-width: 110px;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.crumb:hover {
		background: oklch(0.3 0.016 272 / 0.8);
		color: #fff;
	}
	.sep {
		color: oklch(0.55 0.02 265);
	}
	.list {
		flex: 1;
		min-height: 0;
		overflow-y: auto;
		padding: 4px;
		display: flex;
		flex-direction: column;
		gap: 2px;
	}
	.state {
		margin: auto;
		font-size: 11.5px;
		color: oklch(0.6 0.02 265);
		text-align: center;
		padding: 8px;
	}
	.row {
		display: flex;
		align-items: center;
		gap: 7px;
		width: 100%;
		padding: 6px 7px;
		border: none;
		border-radius: 6px;
		background: transparent;
		color: oklch(0.92 0.008 265);
		font-size: 12px;
		text-align: left;
		cursor: pointer;
		transition: background var(--dur) var(--ease);
	}
	.row:hover {
		background: oklch(0.3 0.016 272 / 0.7);
	}
	.row.dir {
		padding: 0 7px 0 0;
	}
	.into {
		flex: 1;
		min-width: 0;
		display: flex;
		align-items: center;
		gap: 7px;
		padding: 6px 0 6px 7px;
		border: none;
		background: transparent;
		color: inherit;
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	.row.file {
		cursor: default;
	}
	.row.sentinel {
		cursor: default;
		opacity: 0.5;
	}
	.nm.trunc {
		font-style: italic;
	}
	.nm {
		flex: 1;
		min-width: 0;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.nm.up {
		color: oklch(0.72 0.02 265);
	}
	.sz {
		flex: none;
		font-size: 10px;
		color: oklch(0.62 0.02 265);
	}
	.act {
		flex: none;
		display: grid;
		place-items: center;
		width: 24px;
		height: 24px;
		border: 1px solid oklch(0.36 0.016 265);
		border-radius: 6px;
		background: oklch(0.26 0.014 265 / 0.9);
		color: oklch(0.92 0.008 265);
		cursor: pointer;
		transition: background var(--dur) var(--ease);
	}
	.act:hover {
		background: var(--accent);
		border-color: var(--accent);
		color: #fff;
	}
	.files-note {
		margin-top: 8px;
		font-size: 11.5px;
		color: oklch(0.82 0.02 265);
		text-align: center;
		line-height: 1.4;
	}
</style>
