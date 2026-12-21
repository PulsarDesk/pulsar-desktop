<script lang="ts">
	import { onMount } from 'svelte';
	import { addPeer, avatarFor, isSaved, markSeen } from '#lib/peers.svelte.js';
	import { api, type LanDevice } from '#lib/api.js';
	import Icon from '#lib/Icon.svelte';
	import { t } from '#lib/i18n.svelte.js';

	type Target = { name: string; id: string };
	type Props = {
		onConnect: (t: Target, m?: 'remote' | 'game', gameId?: string) => void;
	};
	let { onConnect }: Props = $props();

	// LAN auto-discovery: poll the core for Pulsar devices announcing on this
	// network (the multicast beacon). Works even offline (relay-less).
	let lan = $state<LanDevice[]>([]);
	async function refreshLan() {
		try {
			lan = await api.lanDevices();
			// Seen on this network now: Devices shows it as the device's "last online".
			for (const d of lan) if (d.id) markSeen(d.id);
		} catch {
			/* core not bound yet — keep the last list */
		}
	}
	onMount(() => {
		refreshLan();
		const timer = setInterval(refreshLan, 2000);
		return () => clearInterval(timer);
	});

	const platformLabel = (p: string) =>
		({ windows: 'Windows', linux: 'Linux', macos: 'macOS', android: 'Android', ios: 'iOS' })[p] ?? '';

	function initials(name: string) {
		return name
			.split(' ')
			.map((w) => w[0])
			.slice(0, 2)
			.join('')
			.toUpperCase();
	}
</script>

<section class="card lan">
	<div class="lanhdr">
		<span class="ltitle"><span class="lpulse"></span>{t('devices.lanTitle')}</span>
		{#if lan.length}<span class="lcount">{lan.length}</span>{/if}
	</div>
	{#if lan.length === 0}
		<div class="lanempty">{t('devices.lanScanning')}</div>
	{:else}
		<div class="langrid">
			{#each lan as d (d.addr + '|' + d.id)}
				<article class="ldev">
					<span class="lavatar">
						{#if d.id && avatarFor(d.id)}
							<!-- last-seen identity image from the peers cache (the beacon itself
							     can't carry an image — it must fit one small multicast packet) -->
							<img src={avatarFor(d.id)} alt="" />
						{:else}
							{initials(d.name)}
						{/if}
						<span class="pres"></span>
					</span>
					<div class="lmeta">
						<div class="lname">{d.name}</div>
						<div class="lsub">
							<span class="mono selectable">{d.id || d.addr}</span>
							{#if platformLabel(d.platform)}<span class="plat">{platformLabel(d.platform)}</span>{/if}
						</div>
					</div>
					{#if d.has_id}
						<div class="lactions">
							<!-- Already in the address book → no Save button. -->
							{#if !isSaved(d.id)}
								<button class="lsave" title={t('devices.lanSave')} aria-label={t('devices.lanSave')} onclick={() => addPeer(d.name, d.id, 'pc')}>
									<Icon name="star" size={14} />
								</button>
							{/if}
							<button class="btn btn-primary lbtn" onclick={() => onConnect({ name: d.name, id: d.id })}>
								{t('home.connect')}
							</button>
						</div>
					{/if}
				</article>
			{/each}
		</div>
	{/if}
</section>

<style>
	/* LAN auto-discovery section (a card like Recents; the page stack spaces it). */
	.lanhdr {
		display: flex;
		align-items: center;
		gap: 8px;
		margin-bottom: 12px;
	}
	.ltitle {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		font-size: 12px;
		font-weight: 600;
		letter-spacing: 0.07em;
		text-transform: uppercase;
		color: var(--text-muted);
	}
	.lcount {
		padding: 1px 8px;
		border-radius: 10px;
		background: var(--accent-soft);
		color: var(--accent-fg);
		font-size: 11.5px;
		font-weight: 700;
	}
	.lpulse {
		width: 7px;
		height: 7px;
		border-radius: 50%;
		background: var(--ok);
		flex: none;
		/* Finite on purpose: an endless animation makes WebKitGTK repaint this area every display
		   frame (software rendering on the Orange Pi: the idle home screen held a core at ~90 %). */
		animation: lpulse 1.8s ease-out 3;
	}
	@keyframes lpulse {
		0% {
			box-shadow: 0 0 0 0 color-mix(in oklch, var(--ok) 55%, transparent);
		}
		70% {
			box-shadow: 0 0 0 7px transparent;
		}
		100% {
			box-shadow: 0 0 0 0 transparent;
		}
	}
	.lanempty {
		font-size: 12.5px;
		color: var(--text-faint);
		padding: 14px;
		border: 1px dashed var(--border);
		border-radius: var(--r-sm);
	}
	.langrid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(300px, 1fr));
		gap: 10px;
	}
	.ldev {
		display: flex;
		align-items: center;
		gap: 12px;
		padding: 12px 12px 12px 14px;
		border: 1px solid var(--border);
		border-radius: 14px;
		background: var(--surface);
		transition:
			border-color 140ms var(--ease),
			box-shadow 140ms var(--ease),
			transform 140ms var(--ease);
	}
	.ldev:hover {
		border-color: var(--border-strong);
		box-shadow: 0 8px 20px rgb(0 0 0 / 0.12);
		transform: translateY(-1px);
	}
	.lavatar {
		position: relative;
		width: 42px;
		height: 42px;
		border-radius: 12px;
		background: var(--accent-soft);
		color: var(--accent-fg);
		display: grid;
		place-items: center;
		font-weight: 700;
		font-size: 14px;
		font-family: var(--font-display);
		flex: none;
	}
	.lavatar img {
		width: 100%;
		height: 100%;
		object-fit: cover;
		border-radius: 12px;
	}
	/* Seen on this network right now: online. */
	.pres {
		position: absolute;
		right: -3px;
		bottom: -3px;
		width: 12px;
		height: 12px;
		border-radius: 50%;
		background: var(--ok);
		border: 2.5px solid var(--surface);
	}
	.lmeta {
		flex: 1;
		min-width: 0;
	}
	.lname {
		font-size: 14px;
		font-weight: 600;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.lsub {
		display: flex;
		align-items: center;
		gap: 6px;
		margin-top: 3px;
		font-size: 11.5px;
		color: var(--text-faint);
		white-space: nowrap;
		overflow: hidden;
	}
	.lsub .mono {
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.plat {
		flex: none;
		padding: 0 6px;
		border-radius: 6px;
		background: var(--surface-3, var(--accent-soft));
		color: var(--text-muted);
		font-size: 10.5px;
		font-weight: 600;
	}
	.lactions {
		display: flex;
		align-items: center;
		gap: 4px;
		flex: none;
	}
	.lsave {
		width: 30px;
		height: 30px;
		border: none;
		border-radius: 9px;
		background: transparent;
		color: var(--text-faint);
		cursor: pointer;
		display: grid;
		place-items: center;
	}
	.lsave:hover {
		background: var(--surface-3, var(--accent-soft));
		color: var(--warn);
	}
	.lbtn {
		padding: 7px 14px;
		font-size: 13px;
		border-radius: 999px;
	}
	@media (prefers-reduced-motion: reduce) {
		.ldev {
			transition: none;
		}
	}
</style>
