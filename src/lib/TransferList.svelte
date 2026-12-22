<script lang="ts">
	// The copies of files and folders with the device of one session: how far each is, what
	// stopped it, what was left out, the question about a folder that exists, and the buttons for it. Used in the Files window (client)
	// and in Connections (host).
	import { untrack } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import { api, onTransfer, type Transfer, type TransferAct, type TransferSide } from '#lib/api.js';
	import { listenScope } from '#lib/api.events.js';
	import { fmtBytes } from '#lib/screens/Couch/linkStats.svelte.js';
	import { i18n, t } from '#lib/i18n.svelte.js';

	type Props = { side: TransferSide; session: number };
	let { side, session }: Props = $props();
	const fmtSize = (n: number) => fmtBytes(n, i18n.lang);

	let items = $state<Transfer[]>([]);
	let open = $state<Record<string, boolean>>({});

	const over = (x: Transfer) => x.state === 'done' || x.state === 'failed';

	function put(x: Transfer) {
		const at = items.findIndex((i) => i.id === x.id);
		if (at < 0) items.push(x);
		else items[at] = x;
	}

	$effect(() => {
		const [s, id] = [side, session];
		untrack(() => (items = []));
		// What an event said meanwhile is newer than the list.
		const heard = new Set<string>();
		const scope = listenScope();
		scope.add(
			onTransfer((e) => {
				if (e.side !== s || !e.sessions.includes(id)) return;
				heard.add(e.item.id);
				put(e.item);
			})
		);
		let gone = false;
		api
			.transferList(s, id)
			.then((l) => {
				if (gone) return;
				const late = items;
				items = l.items.map((x) => (heard.has(x.id) ? (late.find((i) => i.id === x.id) ?? x) : x));
				late.filter((x) => heard.has(x.id)).forEach(put);
			})
			.catch(() => {});
		return () => {
			gone = true;
			scope.dispose();
		};
	});

	const act = (x: Transfer, a: TransferAct) =>
		api.transferAction(side, session, x.id, a).catch(() => {});
	function remove(x: Transfer) {
		api.transferAction(side, session, x.id, 'remove').catch(() => {});
		items = items.filter((i) => i.id !== x.id);
	}

	// (A later core may know more of them.)
	const known = (kind: 'r' | 'o', id: string) => {
		const s = t(`xfer.${kind}.${id}`);
		return s.startsWith('xfer.') ? t(`xfer.${kind}.other`) : s;
	};
	const why = (reason = 'other') => known('r', reason);
	const problem = (p: Transfer['problems'][number]) => (p.obstacle ? known('o', p.obstacle) : why(p.reason));
	const asks = (x: Transfer) => !!x.question?.answer_here;
	const part = (x: Transfer) => {
		if (x.state === 'done') return 1;
		if (x.bytes_total) return Math.min(1, x.bytes / x.bytes_total);
		return x.files_total ? Math.min(1, x.files / x.files_total) : 0;
	};
	function amount(x: Transfer): string {
		if (x.state === 'done') return `${t('xfer.files', { n: x.files })} · ${fmtSize(x.bytes)}`;
		if (x.bytes_total == null) return x.bytes ? fmtSize(x.bytes) : '';
		const files = x.files_total && x.files_total > 1 ? ` · ${t('xfer.filesOf', { n: x.files, total: x.files_total })}` : '';
		return `${t('xfer.of', { n: fmtSize(x.bytes), total: fmtSize(x.bytes_total) })}${files}`;
	}
	function stand(x: Transfer): string {
		if (x.question) return t(asks(x) ? 'xfer.ask.here' : 'xfer.ask.there');
		if (x.state === 'waiting') return t('xfer.waiting');
		if (x.state === 'paused' || x.state === 'failed') return why(x.reason);
		if (x.state === 'done') return !x.outgoing ? t('xfer.received') : x.confirmed ? t('xfer.sent') : t('xfer.unconfirmed');
		if (x.files_total == null) return t('xfer.counting');
		return x.bytes_per_s ? `${fmtSize(x.bytes_per_s)}/s` : t('xfer.running');
	}
	// What needs an answer comes first: it moves no further without one.
	const newest = $derived([...items].reverse().sort((a, b) => Number(asks(b)) - Number(asks(a))));
</script>

{#if items.length}
	<section class="xfers" aria-label={t('xfer.title')}>
		<header class="xhead">
			<span>{t('xfer.title')}</span>
			{#if items.some(over)}
				<button class="link" onclick={() => items.filter(over).forEach(remove)}>{t('xfer.clear')}</button>
			{/if}
		</header>
		<ul>
			{#each newest as x (x.id)}
				<li class="xfer" class:asks={!!x.question} class:failed={x.state === 'failed'} class:done={x.state === 'done'}>
					<div class="line">
						<Icon name={x.outgoing ? 'upload' : 'download'} size={14} />
						<span class="nm selectable" title={x.path ?? x.name}>{x.name}</span>
						{#if asks(x)}
							<!-- Its buttons are below, with what they do. -->
						{:else if !over(x)}
							{#if x.question}
								<!-- Only the other side can say how it goes on. -->
							{:else if x.state === 'paused'}
								<button class="act" title={t('xfer.resume')} aria-label={`${t('xfer.resume')}: ${x.name}`} onclick={() => act(x, 'resume')}>
									<Icon name="play" size={12} />
								</button>
							{:else}
								<button class="act" title={t('xfer.pause')} aria-label={`${t('xfer.pause')}: ${x.name}`} onclick={() => act(x, 'pause')}>
									<Icon name="pause" size={12} />
								</button>
							{/if}
							<button class="act" title={t('xfer.cancel')} aria-label={`${t('xfer.cancel')}: ${x.name}`} onclick={() => act(x, 'cancel')}>
								<Icon name="x" size={12} />
							</button>
						{:else}
							{#if x.path}
								<button class="act" title={t('xfer.show')} aria-label={`${t('xfer.show')}: ${x.name}`} onclick={() => act(x, 'show')}>
									<Icon name="folder" size={12} />
								</button>
							{/if}
							<button class="act" title={t('xfer.remove')} aria-label={`${t('xfer.remove')}: ${x.name}`} onclick={() => remove(x)}>
								<Icon name="x" size={12} />
							</button>
						{/if}
					</div>
					{#if !over(x) && !x.question}
						<div
							class="bar"
							class:held={x.state !== 'running'}
							role="progressbar"
							aria-label={x.name}
							aria-valuemin="0"
							aria-valuemax="100"
							aria-valuenow={Math.floor(part(x) * 100)}
						>
							<span style:width="{part(x) * 100}%"></span>
						</div>
					{/if}
					<div class="sub">
						<span class="st">{stand(x)}</span>
						<span class="mono">{amount(x)}</span>
					</div>
					{#if asks(x)}
						{@const folders = x.question!.folders.join(', ')}
						<div class="ask" role="group" aria-label={`${t('xfer.ask.here')}: ${x.name}`}>
							<p class="selectable">
								<strong>{t(x.outgoing ? 'xfer.ask.send' : 'xfer.ask.fetch', { folders })}</strong>
								{t('xfer.ask.what')}
							</p>
							<div class="answers">
								<button class="answer" onclick={() => act(x, 'update')}>{t('xfer.ask.update')}</button>
								<button class="answer" onclick={() => act(x, 'newcopy')}>{t('xfer.ask.new')}</button>
								<button class="answer" onclick={() => act(x, 'cancel')}>{t('xfer.cancel')}</button>
							</div>
						</div>
					{/if}
					{#if x.state === 'running' && x.current && x.current !== x.name}
						<div class="cur mono" title={x.current}>{x.current}</div>
					{/if}
					{#if x.problem_count}
						<button class="warn" aria-expanded={!!open[x.id]} onclick={() => (open[x.id] = !open[x.id])}>
							{t('xfer.leftOut', { n: x.problem_count })}
						</button>
						{#if open[x.id]}
							<ul class="probs selectable">
								{#each x.problems as p, i (i)}
									<li><span class="mono">{p.path}</span> <span class="r">{problem(p)}</span></li>
								{/each}
								{#if x.problem_count > x.problems.length}
									<li class="r">{t('xfer.more', { n: x.problem_count - x.problems.length })}</li>
								{/if}
							</ul>
						{/if}
					{/if}
					{#if x.links}<div class="cur">{t('xfer.links', { n: x.links })}</div>{/if}
				</li>
			{/each}
		</ul>
	</section>
{/if}

<style>
	.xfers {
		display: flex;
		flex-direction: column;
		min-height: 0;
		font-size: 12px;
	}
	.xhead {
		display: flex;
		align-items: center;
		justify-content: space-between;
		padding: 0 2px 6px;
		font-size: 11px;
		font-weight: 700;
		opacity: 0.75;
	}
	.link {
		border: none;
		background: transparent;
		color: inherit;
		font: inherit;
		font-weight: 500;
		text-decoration: underline;
		cursor: pointer;
	}
	ul {
		list-style: none;
		margin: 0;
		padding: 0;
	}
	.xfers > ul {
		overflow-y: auto;
		display: flex;
		flex-direction: column;
		gap: 6px;
	}
	.xfer {
		border: 1px solid color-mix(in oklab, currentColor 16%, transparent);
		border-radius: var(--r-sm);
		padding: 7px 9px;
	}
	.line {
		display: flex;
		align-items: center;
		gap: 7px;
	}
	.nm {
		flex: 1;
		min-width: 0;
		font-weight: 600;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.act {
		flex: none;
		display: grid;
		place-items: center;
		width: 24px;
		height: 24px;
		border: 1px solid color-mix(in oklab, currentColor 22%, transparent);
		border-radius: 6px;
		background: transparent;
		color: inherit;
		cursor: pointer;
		transition: background var(--dur) var(--ease);
	}
	.ask {
		margin-top: 5px;
		line-height: 1.45;
	}
	.ask p {
		margin: 0;
		overflow-wrap: anywhere;
	}
	.ask strong {
		display: block;
	}
	.answers {
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
		margin-top: 7px;
	}
	.answer {
		padding: 5px 11px;
		border: 1px solid color-mix(in oklab, currentColor 22%, transparent);
		border-radius: var(--r-sm);
		background: transparent;
		color: inherit;
		font: inherit;
		cursor: pointer;
		transition: background var(--dur) var(--ease);
	}
	.answer:hover,
	.act:hover {
		background: var(--accent);
		border-color: var(--accent);
		color: #fff;
	}
	.act:focus-visible,
	.answer:focus-visible,
	.link:focus-visible,
	.warn:focus-visible {
		outline: 2px solid var(--accent);
		outline-offset: 2px;
	}
	.bar {
		height: 4px;
		margin: 7px 0 5px;
		border-radius: 2px;
		background: color-mix(in oklab, currentColor 14%, transparent);
		overflow: hidden;
	}
	.bar span {
		display: block;
		height: 100%;
		background: var(--accent);
		transition: width 400ms linear;
	}
	.bar.held span {
		opacity: 0.45;
	}
	.sub {
		display: flex;
		flex-wrap: wrap;
		justify-content: space-between;
		gap: 2px 10px;
		font-size: 11px;
		opacity: 0.8;
	}
	.asks .line,
	.done .line,
	.failed .line {
		margin-bottom: 3px;
	}
	.failed .st {
		color: oklch(0.68 0.17 25);
	}
	.cur {
		margin-top: 2px;
		font-size: 10.5px;
		opacity: 0.6;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.warn {
		margin-top: 4px;
		padding: 0;
		border: none;
		background: transparent;
		color: oklch(0.72 0.14 65);
		font-size: 11px;
		text-align: left;
		text-decoration: underline;
		cursor: pointer;
	}
	.probs {
		max-height: 150px;
		overflow-y: auto;
		margin-top: 4px;
		font-size: 10.5px;
		line-height: 1.5;
		overflow-wrap: anywhere;
	}
	.r {
		opacity: 0.7;
	}
</style>
