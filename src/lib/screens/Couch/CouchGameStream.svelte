<script lang="ts">
	// One game's own stream picks (inside a CouchSheet, from the couch game page): resolution,
	// frame rate and bitrate limit, each "Default" (= the global pick from the session menu /
	// Settings) or a value. Saved at once; used by the next connect to that game
	// (`savedStreamPicks(gameStreamKey(...))`).
	import { t } from '#lib/i18n.svelte.js';
	import { ui, saveUi, type GameStream } from '#lib/settings.svelte.js';
	import type { Action } from 'svelte/action';

	type Props = { gameKey: string; navItem: Action<HTMLElement> };
	let { gameKey, navItem }: Props = $props();

	const RES = ['default', '720p', '1080p', '1440p', '4K'];
	const FPS = [0, 30, 60, 90, 120, 144];
	const MBIT = [0, 10, 20, 30, 50, 80, 120];

	const cur = $derived<GameStream>(ui.gameStream?.[gameKey] ?? { res: 'default', fps: 0, bitrate: 0 });
	function set(patch: Partial<GameStream>) {
		const next = { ...cur, ...patch };
		const all = { ...(ui.gameStream ?? {}) };
		// All back on Default = no own picks: drop the entry.
		if (next.res === 'default' && !next.fps && !next.bitrate) delete all[gameKey];
		else all[gameKey] = next;
		ui.gameStream = all;
		saveUi();
	}
	const resLabel = (r: string) => (r === 'default' ? t('couch.gsDefault') : r);
	const fpsLabel = (f: number) => (f ? `${f} fps` : t('couch.gsDefault'));
	const mbitLabel = (m: number) => (m ? `${m} Mbit/s` : t('couch.gsDefault'));
</script>

<p class="lead">{t('couch.gsLead')}</p>

<div class="grp">
	<h3>{t('couch.gsRes')}</h3>
	<div class="opts">
		{#each RES as r (r)}
			<button class="opt" class:on={cur.res === r} aria-pressed={cur.res === r} use:navItem onclick={() => set({ res: r })}>
				{resLabel(r)}
			</button>
		{/each}
	</div>
</div>
<div class="grp">
	<h3>{t('couch.gsFps')}</h3>
	<div class="opts">
		{#each FPS as f (f)}
			<button class="opt" class:on={cur.fps === f} aria-pressed={cur.fps === f} use:navItem onclick={() => set({ fps: f })}>
				{fpsLabel(f)}
			</button>
		{/each}
	</div>
</div>
<div class="grp">
	<h3>{t('couch.gsBitrate')}</h3>
	<div class="opts">
		{#each MBIT as m (m)}
			<button class="opt" class:on={cur.bitrate === m} aria-pressed={cur.bitrate === m} use:navItem onclick={() => set({ bitrate: m })}>
				{mbitLabel(m)}
			</button>
		{/each}
	</div>
</div>

<style>
	.lead {
		margin: 0 0 18px;
		font-size: 14px;
		color: rgb(255 255 255 / 0.6);
	}
	.grp + .grp {
		margin-top: 22px;
	}
	h3 {
		margin: 0 0 10px;
		font-size: 12px;
		font-weight: 700;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: rgb(255 255 255 / 0.5);
	}
	.opts {
		display: flex;
		flex-wrap: wrap;
		gap: 8px;
	}
	.opt {
		height: 44px;
		padding: 0 16px;
		border: 1px solid rgb(255 255 255 / 0.12);
		border-radius: 22px;
		background: rgb(255 255 255 / 0.06);
		color: rgb(255 255 255 / 0.85);
		font: inherit;
		font-size: 15px;
		font-weight: 600;
		cursor: pointer;
	}
	.opt.on {
		background: #fff;
		color: #111;
		border-color: #fff;
	}
</style>
