<script lang="ts">
	// Dedicated connections-management window (opened by Rust as a separate OS window
	// with `window.__CONNECTIONS__` set). Lists every active inbound connection and
	// lets the host disconnect each — the single place to manage all connections.
	// Opens forward for a Remote connection, hidden for a Game one (decided host-side).
	import { onMount } from 'svelte';
	import Icon from '#lib/Icon.svelte';
	import TransferList from '#lib/TransferList.svelte';
	import { api, onCallState, onConnectionsChanged, onHostChat, onOpenChat, onPeerAvatar, onPeerName, onPeerId, onSessionEvent } from '#lib/api.js';
	import type { CallPhase } from '#lib/types.js';
	import { fmtPeerId } from '#lib/peers.svelte.js';
	import { t } from '#lib/i18n.svelte.js';
	import { closeOnEscape } from '#lib/escapeStack.js';

	// One row PER SESSION (keyed by sid), not per device: a single client device can hold
	// several concurrent sessions (couch co-op / split panes), each its own row. `peer`
	// groups a device's sessions together (identity, chat history, "oturum N/M" sub-label).
	type Row = { sid: number; peer: string; since: number; viewOnly: boolean };
	let rows = $state<Row[]>([]);
	// For a device with >1 live session, label each row "oturum i/n" so the host can tell
	// the panes apart; single-session devices get no sub-label. Computed from the live rows.
	function sessionLabel(r: Row): string {
		const sameDevice = rows.filter((x) => x.peer === r.peer);
		if (sameDevice.length < 2) return '';
		const i = sameDevice.findIndex((x) => x.sid === r.sid);
		return t('host.sessionN', { i: i + 1, n: sameDevice.length });
	}
	// Peer id → pushed identity (image + display name). Seeded from the snapshot
	// (peer_meta host-side) so a window opened AFTER the push still shows them;
	// kept across a row's disconnect/reconnect so a brief drop doesn't blank them.
	let avatars = $state<Record<string, string>>({});
	let names = $state<Record<string, string>>({});
	// Peer map-key → the client's OWN device id (pushed via DataMsg::PeerId). On a
	// direct/same-LAN connect the map-key is the client's ip:port; this shows the real
	// id instead. `idFor()` renders the id (grouped) when known, else the key (ip:port).
	let clientIds = $state<Record<string, string>>({});
	const idFor = (peer: string) => fmtPeerId(clientIds[peer] ?? peer);

	// Voice call per session (sid → phase), from `call-state` (host side only). The row's phone
	// button rings the client / cancels / hangs up; an incoming call is answered here too (the
	// toast card has Answer + Decline).
	let calls = $state<Record<number, CallPhase>>({});
	// Sessions whose client takes calls (an older Pulsar never answers: no button then).
	let callable = $state<Record<number, boolean>>({});
	function callClick(r: Row) {
		const phase = calls[r.sid] ?? 'idle';
		const action = phase === 'idle' ? 'start' : phase === 'incoming' ? 'accept' : 'hangup';
		api.callAction('host', r.sid, action).catch(() => {});
	}
	// The host's word on who may control: a new session can start blocked, and a paired device is
	// blocked or allowed as a whole, here or in Settings.
	async function syncControl() {
		const list = await api.listConnections().catch(() => null);
		if (!list) return;
		const blocked = new Map(list.map((c) => [c.sid, !!c.view_only]));
		rows = rows.map((r) => ({ ...r, viewOnly: blocked.get(r.sid) ?? r.viewOnly }));
	}

	const callTitle = (p: CallPhase | undefined, ok = true) =>
		!ok && (p ?? 'idle') === 'idle'
			? t('host.callNa')
			: p === 'outgoing' ? t('call.cancel') : p === 'incoming' ? t('call.accept') : p === 'active' ? t('call.hangup') : t('host.call');

	onMount(() => {
		// Initial snapshot (connections that existed before this window opened).
		api
			.callStates()
			.then((list) => {
				for (const c of list)
					if (c.side === 'host') {
						calls = { ...calls, [c.id]: c.phase };
						callable = { ...callable, [c.id]: c.supported };
					}
			})
			.catch(() => {});
		api
			.listConnections()
			.then((list) => {
				rows = list.map((c) => ({
					sid: c.sid,
					peer: c.peer,
					since: c.since_ms,
					viewOnly: !!c.view_only
				}));
				for (const c of list) {
					if (c.avatar) avatars = { ...avatars, [c.peer]: c.avatar };
					if (c.name) names = { ...names, [c.peer]: c.name };
					if (c.client_id) clientIds = { ...clientIds, [c.peer]: c.client_id };
				}
			})
			.catch(() => {});
		// Live updates: the same `session` events the host emits broadcast to every window.
		// Dead-flag guard (same as Home/Connecting): a listen() resolving AFTER this
		// window tears down must unlisten immediately, not land in a dead array.
		let dead = false;
		const unlistens: (() => void)[] = [];
		const track = (u: () => void) => {
			if (dead) u();
			else unlistens.push(u);
		};
		onSessionEvent((e) => {
			if (e.kind === 'connected') {
				// Keyed by sid: a 2nd session from the SAME device adds a 2nd row (couch
				// co-op), it does not replace the 1st.
				if (!rows.some((r) => r.sid === e.sid))
					rows = [...rows, { sid: e.sid, peer: e.peer, since: Date.now(), viewOnly: false }];
			} else if (e.kind === 'disconnected') {
				// Drop only THIS session's row (by sid); a same-device sibling pane survives.
				rows = rows.filter((r) => r.sid !== e.sid);
			}
		}).then(track);
		onConnectionsChanged(syncControl).then(track);
		onPeerAvatar((e) => {
			avatars = { ...avatars, [e.peer]: e.dataUrl };
		}).then(track);
		onPeerName((e) => {
			names = { ...names, [e.peer]: e.name };
		}).then(track);
		onPeerId((e) => {
			clientIds = { ...clientIds, [e.peer]: e.id };
		}).then(track);
		// Seed the modal's history from the host-side backlog: events broadcast only
		// to live windows, so lines from before this window opened live there.
		api
			.chatLog()
			.then((log) => {
				// Prepend the backlog BEFORE anything onHostChat already delivered in the gap
				// between listener registration and this async resolve — replacing `history`
				// wholesale would drop those just-arrived live messages.
				const seeded: Record<string, Msg[]> = {};
				for (const [peer, text, me] of log) {
					(seeded[peer] ??= []).push({ me, text });
				}
				const merged: Record<string, Msg[]> = { ...seeded };
				for (const [peer, live] of Object.entries(history)) {
					merged[peer] = [...(seeded[peer] ?? []), ...live];
				}
				history = merged;
			})
			.catch(() => {});
		// Inbound chat from clients → the per-peer history + an unread badge until
		// that peer's modal is opened.
		onHostChat((e) => {
			pushMsg(e.peer, { me: false, text: e.text });
			// Don't badge a device whose chat modal is currently open (history keyed by peer).
			if (msgRow?.peer !== e.peer) unread = { ...unread, [e.peer]: (unread[e.peer] ?? 0) + 1 };
		}).then(track);
		onCallState((c) => {
			if (c.side === 'host') {
				calls = { ...calls, [c.id]: c.phase };
				callable = { ...callable, [c.id]: c.supported };
			}
		}).then(track);
		// A clicked chat toast: open that client's chat (a window built for it asks on mount).
		onOpenChat((peer) => {
			wantChat = peer;
		}).then(track);
		api
			.takePendingChat()
			.then((p) => {
				if (p) wantChat = p;
			})
			.catch(() => {});
		return () => {
			dead = true;
			unlistens.forEach((u) => u());
		};
	});

	// Keep the OS window title translated + live. The Rust side sets an initial title
	// at window-build time from its own (tr/en-only) i18n, so it was wrong for ru/kk and
	// never updated on a language change. Driving it from the frontend i18n fixes both:
	// this re-runs whenever the language changes (the cross-window broadcast updates
	// `i18n.lang` in this window too).
	$effect(() => {
		const title = t('host.activeTitle');
		import('@tauri-apps/api/window')
			.then(({ getCurrentWindow }) => getCurrentWindow().setTitle(title))
			.catch(() => {});
	});

	// Live "for N" elapsed label, refreshed each second.
	let now = $state(Date.now());
	$effect(() => {
		const tmr = setInterval(() => (now = Date.now()), 1000);
		return () => clearInterval(tmr);
	});
	function elapsed(since: number): string {
		const s = Math.max(0, Math.floor((now - since) / 1000));
		if (s < 60) return t('host.elapsedSec', { n: s });
		const m = Math.floor(s / 60);
		return m < 60
			? t('host.elapsedMin', { n: m })
			: t('host.elapsedHour', { h: Math.floor(m / 60), m: m % 60 });
	}

	// "Send message" MODAL: per-DEVICE chat history (inbound via host-chat above + every
	// line we sent), keyed by `peer` so a device's panes share one conversation. The modal
	// is OPENED from a row, so we keep that row's `sid` to route the reply to the exact
	// session (host_send_chat takes a sid now). Sending reuses the host→client chat channel
	// (DataMsg::Chat) — it pops up on the client as a toast.
	type Msg = { me: boolean; text: string };
	let history = $state<Record<string, Msg[]>>({});
	// The row whose chat modal is open (null = closed). Holds the sid (send target) + peer
	// (history/unread key).
	let msgRow = $state<Row | null>(null);
	let msgText = $state('');
	// Per-DEVICE unread counter (badge on the row's chat button) — cleared on open.
	let unread = $state<Record<string, number>>({});
	// Index of the first message that was unread when the modal opened — the "— New —"
	// divider sits above it until the modal closes (messages arriving while it is open are
	// read on arrival and don't move it). null = nothing was unread.
	let newFrom = $state<number | null>(null);
	function pushMsg(peer: string, m: Msg) {
		history = { ...history, [peer]: [...(history[peer] ?? []), m] };
	}

	// Keep the conversation at its newest line: a message arriving while the modal is open
	// scrolls the log down — unless the user scrolled up to read older lines (then it stays
	// put). Our own sent line always scrolls down. Opening lands on the "— New —" divider
	// when there is one, else at the bottom.
	let logEl = $state<HTMLDivElement | null>(null);
	let stick = true;
	let forceBottom = false;
	const nearBottom = (el: HTMLElement) => el.scrollHeight - el.scrollTop - el.clientHeight < 48;
	function onLogScroll() {
		if (logEl) stick = nearBottom(logEl);
	}
	let lastLen = -1;
	$effect(() => {
		const el = logEl;
		const len = msgRow ? (history[msgRow.peer]?.length ?? 0) : -1;
		if (!el || len < 0) {
			lastLen = -1;
			return;
		}
		const opened = lastLen < 0;
		lastLen = len;
		// After the DOM update for the new line.
		queueMicrotask(() => {
			if (opened) {
				const divider = el.querySelector<HTMLElement>('.mnew');
				if (divider) divider.scrollIntoView({ block: 'start' });
				else el.scrollTop = el.scrollHeight;
				stick = nearBottom(el);
				return;
			}
			if (stick || forceBottom) el.scrollTop = el.scrollHeight;
			forceBottom = false;
			stick = nearBottom(el);
		});
	});
	function openMsg(r: Row) {
		msgRow = r;
		msgText = '';
		sendErr = null;
		const u = unread[r.peer] ?? 0;
		newFrom = u > 0 ? Math.max(0, (history[r.peer]?.length ?? 0) - u) : null;
		unread = { ...unread, [r.peer]: 0 };
	}
	// The chat a clicked toast asked for, opened once its row is known (a freshly built window
	// gets the rows asynchronously).
	let wantChat = $state<string | null>(null);
	$effect(() => {
		const peer = wantChat;
		if (!peer) return;
		const r = rows.find((x) => x.peer === peer);
		if (!r) return;
		wantChat = null;
		if (msgRow?.peer !== peer) openMsg(r);
	});
	function closeMsg() {
		msgRow = null;
		sendErr = null;
		newFrom = null;
	}
	$effect(() => {
		if (msgRow) return closeOnEscape(closeMsg);
	});
	// A failed send (session gone, channel closed) must be VISIBLE: only a confirmed
	// send lands in the history; on failure the composer gets the text back and the
	// modal shows the backend's reason (e.g. "device not connected").
	let sendErr = $state<string | null>(null);
	function sendMsg(r: Row) {
		const text = msgText.trim();
		if (!text) return;
		sendErr = null;
		msgText = '';
		api
			.hostSendChat(r.sid, text)
			.then(() => {
				forceBottom = true;
				pushMsg(r.peer, { me: true, text });
			})
			.catch((e) => {
				if (msgRow?.sid === r.sid) {
					sendErr = typeof e === 'string' && e ? e : t('host.msgFailed');
					if (!msgText) msgText = text;
				}
			});
	}

	// "Sadece izleme": revoke/restore THIS session's control — the host drops its input
	// events while set; the stream keeps running (AnyDesk permission model). Keyed by sid
	// so one pane of a same-host co-op pair can be view-only-d alone. A paired device is blocked
	// as a whole and stays so until allowed again; the other rows follow through `syncControl`.
	function toggleViewOnly(r: Row) {
		const next = !r.viewOnly;
		rows = rows.map((x) => (x.sid === r.sid ? { ...x, viewOnly: next } : x));
		api.setViewOnly(r.sid, next).catch(() => {}).then(syncControl);
	}
</script>

<div class="conns">
	<header class="hero">
		<div class="htext">
			<span class="eyebrow">
				<span class="live" class:idle={rows.length === 0}></span>
				{t('host.connectionsBtn')}
			</span>
			<h1>{t('host.activeTitle')}</h1>
		</div>
		<span class="count" class:zero={rows.length === 0}>{rows.length}</span>
	</header>

	{#if rows.length === 0}
		<div class="empty">
			<span class="etile"><Icon name="monitor" size={26} /></span>
			<span class="et">{t('host.noConnections')}</span>
			<p>{t('host.noConnectionsHint')}</p>
		</div>
	{:else}
		<div class="list">
			{#each rows as r (r.sid)}
				<div class="pitem" class:watch={r.viewOnly}>
					<div class="prow">
						<span class="pavatar">
							{#if avatars[r.peer]}<img src={avatars[r.peer]} alt="" />{:else}<span class="init">{idFor(r.peer).slice(0, 2)}</span>{/if}
							<span class="pres"></span>
						</span>
						<div class="pmeta">
							<span class="pname">
								{names[r.peer] ?? t('home.remoteDevice')}
								{#if sessionLabel(r)}<span class="psub">· {sessionLabel(r)}</span>{/if}
							</span>
							<span class="ptime"><span class="mono selectable">{idFor(r.peer)}</span><span class="sep">·</span><span class="mono">{elapsed(r.since)}</span></span>
						</div>
						{#if r.viewOnly}
							<span class="tag"><Icon name="eye" size={12} />{t('host.watchOnly')}</span>
						{/if}
					</div>
					<!-- Icon-only tools (labels in tooltips) + the one labelled, destructive action. -->
					<div class="acts">
						<button
							class="act"
							class:off={r.viewOnly}
							onclick={() => toggleViewOnly(r)}
							title={r.viewOnly ? t('host.viewOnlyOn') : t('host.viewOnly')}
							aria-label={t('host.viewOnly')}
						>
							<Icon name={r.viewOnly ? 'pointerOff' : 'pointer'} size={15} />
						</button>
						<button
							class="act"
							class:unread={(unread[r.peer] ?? 0) > 0}
							onclick={() => openMsg(r)}
							title={t('host.sendMsg')}
							aria-label={t('host.sendMsg')}
						>
							<Icon name="chat" size={15} />
							{#if (unread[r.peer] ?? 0) > 0}<span class="abadge">{unread[r.peer]}</span>{/if}
						</button>
						<button
							class="act call"
							class:oncall={calls[r.sid] === 'active'}
							class:ringing={calls[r.sid] === 'outgoing' || calls[r.sid] === 'incoming'}
							disabled={!callable[r.sid] && (calls[r.sid] ?? 'idle') === 'idle'}
							onclick={() => callClick(r)}
							title={callTitle(calls[r.sid], callable[r.sid])}
							aria-label={callTitle(calls[r.sid], callable[r.sid])}
						>
							<Icon name={calls[r.sid] === 'active' || calls[r.sid] === 'outgoing' ? 'phoneOff' : 'phone'} size={15} />
						</button>
						<button
							class="kick"
							onclick={() => api.disconnectPeer(r.sid).catch(() => {})}
							title={t('host.disconnect')}
							aria-label={t('host.disconnect')}
						>
							<Icon name="power" size={14} />
							<span class="klabel">{t('host.disconnect')}</span>
						</button>
					</div>
					<!-- They belong to the device: once, under its first session. -->
					{#if rows.find((x) => x.peer === r.peer)?.sid === r.sid}
						<TransferList side="host" session={r.sid} />
					{/if}
				</div>
			{/each}
		</div>
	{/if}

	<!-- Message popup: this window's chat HISTORY with the peer + a composer.
	     Sent lines go over the host→client chat channel; inbound lines arrive via
	     host-chat. -->
	{#if msgRow}
		<div class="mmask" role="presentation" onclick={closeMsg}>
			<div class="mbox" role="dialog" aria-label={t('host.sendMsg')} onclick={(e) => e.stopPropagation()}>
				<header class="mhdr">
					<span class="pavatar small">
						{#if avatars[msgRow.peer]}<img src={avatars[msgRow.peer]} alt="" />{:else}<span class="init">{idFor(msgRow.peer).slice(0, 2)}</span>{/if}
						<span class="pres"></span>
					</span>
					<div class="mwho">
						<b>{names[msgRow.peer] ?? t('home.remoteDevice')}</b>
						<span class="mid mono selectable">{idFor(msgRow.peer)}</span>
					</div>
					<button class="mclose" onclick={closeMsg} title={t('host.toastClose')}>
						<Icon name="x" size={15} />
					</button>
				</header>
				<div class="mlog" bind:this={logEl} onscroll={onLogScroll}>
					{#if (history[msgRow.peer] ?? []).length === 0}
						<div class="mempty">
							<Icon name="chat" size={20} />
							<span>{t('host.chatEmpty')}</span>
						</div>
					{:else}
						{#each history[msgRow.peer] ?? [] as m, i (i)}
							{#if i === newFrom}
								<div class="mnew" role="separator"><span>{t('host.msgNew')}</span></div>
							{/if}
							<div class="mline selectable" class:me={m.me}>{m.text}</div>
						{/each}
					{/if}
				</div>
				{#if sendErr}
					<div class="merr selectable" role="alert">{sendErr}</div>
				{/if}
				<form class="composer" class:typed={!!msgText.trim()} onsubmit={(e) => { e.preventDefault(); if (msgRow) sendMsg(msgRow); }}>
					<!-- Enter sends, Shift+Enter is a new line; the field grows with the text
					     (up to ~5 lines) instead of a one-line box. -->
					<textarea
						class="msgin"
						rows="1"
						bind:value={msgText}
						placeholder={t('host.msgPlaceholder')}
						aria-label={t('host.msgPlaceholder')}
						{@attach (el) => el.focus()}
						{@attach (el) => {
							const fit = () => {
								el.style.height = 'auto';
								el.style.height = Math.min(el.scrollHeight, 112) + 'px';
							};
							fit();
							el.addEventListener('input', fit);
							return () => el.removeEventListener('input', fit);
						}}
						onkeydown={(e) => {
							if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
								e.preventDefault();
								if (msgRow && msgText.trim()) sendMsg(msgRow);
							}
						}}
					></textarea>
					<button class="msgsend" type="submit" disabled={!msgText.trim()} title={t('host.msgSend')} aria-label={t('host.msgSend')}>
						<Icon name="send" size={16} />
					</button>
				</form>
			</div>
		</div>
	{/if}
</div>

<style>
	.conns {
		height: 100vh;
		display: flex;
		flex-direction: column;
		background: var(--bg, var(--surface));
		color: var(--text);
		padding: 12px;
		gap: 12px;
		box-sizing: border-box;
	}

	/* ── Hero header: eyebrow + display title, live count tile on the right ── */
	.hero {
		flex: none;
		display: flex;
		align-items: center;
		gap: 14px;
		padding: 14px 14px 14px 16px;
		border: 1px solid var(--border);
		border-radius: var(--r-lg);
		background:
			radial-gradient(120% 170% at 0% 0%, var(--accent-soft), transparent 62%),
			var(--surface);
	}
	.htext {
		min-width: 0;
		flex: 1;
	}
	.eyebrow {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		font-size: 11.5px;
		font-weight: 600;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: var(--text-muted);
	}
	.hero h1 {
		margin: 5px 0 0;
		font-family: var(--font-display);
		font-size: 20px;
		font-weight: 600;
		letter-spacing: -0.02em;
		line-height: 1.15;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	/* Live status dot: a soft halo that breathes while anyone is connected. */
	.live {
		position: relative;
		width: 8px;
		height: 8px;
		border-radius: 50%;
		background: var(--ok);
		flex: none;
	}
	.live::after {
		content: '';
		position: absolute;
		inset: -4px;
		border-radius: 50%;
		background: color-mix(in oklch, var(--ok) 30%, transparent);
		animation: halo 2.4s var(--ease) infinite;
	}
	.live.idle {
		background: var(--border-strong);
	}
	.live.idle::after {
		display: none;
	}
	@keyframes halo {
		0% {
			transform: scale(0.6);
			opacity: 0.9;
		}
		70%,
		100% {
			transform: scale(1.5);
			opacity: 0;
		}
	}
	.count {
		flex: none;
		min-width: 42px;
		height: 42px;
		padding: 0 10px;
		box-sizing: border-box;
		display: grid;
		place-items: center;
		border-radius: 13px;
		background: var(--accent);
		color: var(--text-on-accent, #fff);
		font-family: var(--font-display);
		font-size: 20px;
		font-weight: 700;
		font-variant-numeric: tabular-nums;
		box-shadow: var(--shadow-accent);
		transition:
			background 140ms var(--ease),
			color 140ms var(--ease),
			box-shadow 140ms var(--ease);
	}
	.count.zero {
		background: var(--surface-3);
		color: var(--text-faint);
		box-shadow: none;
	}

	/* ── Empty state ── */
	.empty {
		flex: 1;
		display: flex;
		flex-direction: column;
		align-items: center;
		justify-content: center;
		gap: 8px;
		padding: 24px;
		text-align: center;
		border: 1px dashed var(--border-strong);
		border-radius: var(--r-lg);
		color: var(--text-faint);
	}
	.etile {
		width: 56px;
		height: 56px;
		display: grid;
		place-items: center;
		margin-bottom: 4px;
		border-radius: 16px;
		background: var(--accent-soft);
		color: var(--accent-fg);
	}
	.empty .et {
		font-family: var(--font-display);
		font-size: 16px;
		font-weight: 600;
		color: var(--text);
	}
	.empty p {
		margin: 0;
		max-width: 32ch;
		font-size: 13px;
		line-height: 1.5;
	}

	/* ── Session cards ── */
	.list {
		display: flex;
		flex-direction: column;
		gap: 10px;
		overflow-y: auto;
		/* room for the card hover shadow at the edges of the scroller */
		margin: -2px;
		padding: 2px;
	}
	.pitem {
		flex: none;
		display: flex;
		flex-direction: column;
		gap: 12px;
		padding: 14px;
		background: var(--surface);
		border: 1px solid var(--border);
		border-radius: var(--r-lg);
		animation: cardin 220ms var(--ease-out, var(--ease)) both;
		transition:
			border-color 140ms var(--ease),
			box-shadow 140ms var(--ease);
	}
	.pitem:hover {
		border-color: var(--border-strong);
		box-shadow: var(--shadow-sm);
	}
	@keyframes cardin {
		from {
			opacity: 0;
			transform: translateY(4px);
		}
	}
	.prow {
		display: flex;
		align-items: center;
		gap: 12px;
		min-width: 0;
	}
	.pavatar {
		position: relative;
		width: 42px;
		height: 42px;
		border-radius: 13px;
		background: var(--accent-soft);
		color: var(--accent-fg);
		display: grid;
		place-items: center;
		flex: none;
	}
	.pavatar img {
		width: 100%;
		height: 100%;
		object-fit: cover;
		display: block;
		/* the pushed identity image stays inside the rounded tile */
		border-radius: inherit;
	}
	.init {
		font-family: var(--font-display);
		font-size: 14px;
		font-weight: 700;
		text-transform: uppercase;
	}
	/* connected = always online; the dot only marks it as a live session */
	.pres {
		position: absolute;
		right: -3px;
		bottom: -3px;
		width: 13px;
		height: 13px;
		box-sizing: border-box;
		border-radius: 50%;
		background: var(--ok);
		border: 3px solid var(--surface);
	}
	.pmeta {
		display: flex;
		flex-direction: column;
		gap: 3px;
		min-width: 0;
		flex: 1;
	}
	.pname {
		font-size: 14.5px;
		font-weight: 600;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.psub {
		font-weight: 500;
		color: var(--text-faint);
	}
	.ptime {
		display: flex;
		align-items: center;
		gap: 6px;
		min-width: 0;
		font-size: 11.5px;
		color: var(--text-faint);
		white-space: nowrap;
		overflow: hidden;
	}
	.ptime .mono {
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.ptime .mono:last-child {
		flex: none;
		font-variant-numeric: tabular-nums;
	}
	.sep {
		opacity: 0.6;
	}
	/* "View only" status chip */
	.tag {
		flex: none;
		display: inline-flex;
		align-items: center;
		gap: 5px;
		padding: 3px 9px 3px 7px;
		border-radius: var(--r-pill);
		background: var(--warn-soft);
		color: color-mix(in oklch, var(--warn) 70%, var(--text));
		font-size: 11px;
		font-weight: 600;
		white-space: nowrap;
	}

	/* per-session actions: tool chips left, Disconnect right */
	.acts {
		display: flex;
		align-items: center;
		gap: 6px;
		padding-top: 12px;
		border-top: 1px solid var(--border);
	}
	.act {
		position: relative;
		width: 34px;
		height: 34px;
		display: grid;
		place-items: center;
		flex: none;
		padding: 0;
		border: 1px solid var(--border);
		border-radius: var(--r-pill);
		background: var(--surface-2);
		color: var(--text-muted);
		cursor: pointer;
		transition:
			background 120ms var(--ease),
			color 120ms var(--ease),
			border-color 120ms var(--ease);
	}
	.act:hover:not(:disabled) {
		background: var(--accent-soft);
		border-color: var(--accent-soft-2);
		color: var(--accent-ink);
	}
	.act:focus-visible,
	.kick:focus-visible {
		outline: 2px solid var(--accent-ring);
		outline-offset: 2px;
	}
	/* Remote control turned off for this viewer: red, like the other "off" states. */
	.act.off,
	.act.off:hover {
		background: var(--danger-soft);
		border-color: color-mix(in oklch, var(--danger) 45%, transparent);
		color: var(--danger-text);
	}
	.act.unread {
		color: var(--accent-ink);
		border-color: var(--accent-soft-2);
	}
	.act.call.ringing {
		color: var(--accent-ink);
		border-color: var(--accent-soft-2);
		animation: callpulse 1.2s ease-in-out infinite;
	}
	.act.call:disabled {
		opacity: 0.4;
		cursor: default;
	}
	/* Not `.live`: that is the header's status dot. */
	.act.call.oncall,
	.act.call.oncall:hover {
		background: var(--danger);
		border-color: var(--danger);
		color: var(--text-on-accent, #fff);
	}
	@keyframes callpulse {
		50% {
			background: var(--accent-soft);
		}
	}
	.abadge {
		position: absolute;
		top: -5px;
		right: -5px;
		min-width: 17px;
		height: 17px;
		padding: 0 4px;
		box-sizing: border-box;
		border-radius: var(--r-pill);
		background: var(--accent);
		color: var(--text-on-accent, #fff);
		border: 2px solid var(--surface);
		font-size: 9.5px;
		font-weight: 700;
		display: grid;
		place-items: center;
	}
	.kick {
		margin-left: auto;
		height: 34px;
		display: inline-flex;
		align-items: center;
		gap: 6px;
		min-width: 0;
		padding: 0 14px 0 11px;
		border: 1px solid color-mix(in oklch, var(--danger) 35%, transparent);
		border-radius: var(--r-pill);
		background: transparent;
		color: var(--danger-text);
		font: inherit;
		font-size: 12.5px;
		font-weight: 600;
		cursor: pointer;
		transition:
			background 120ms var(--ease),
			color 120ms var(--ease),
			border-color 120ms var(--ease);
	}
	.kick :global(svg) {
		flex: none;
	}
	.klabel {
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.kick:hover {
		background: var(--danger);
		border-color: var(--danger);
		color: var(--text-on-accent, #fff);
	}
	/* very narrow window: Disconnect collapses to its icon */
	@media (max-width: 300px) {
		.klabel {
			display: none;
		}
		.kick {
			width: 34px;
			padding: 0;
			justify-content: center;
		}
	}

	/* ── Message popup ── */
	.mmask {
		position: fixed;
		inset: 0;
		background: oklch(0.2 0.02 265 / 0.45);
		backdrop-filter: blur(3px);
		display: grid;
		place-items: center;
		z-index: 20;
		animation: fadein 140ms var(--ease) both;
	}
	.mbox {
		width: min(calc(100vw - 24px), 400px);
		max-height: calc(100vh - 24px);
		box-sizing: border-box;
		display: flex;
		flex-direction: column;
		gap: 10px;
		background: var(--surface);
		border: 1px solid var(--border);
		border-radius: var(--r-lg);
		padding: 12px;
		box-shadow: var(--shadow-lg);
		animation: boxin 180ms var(--ease-out, var(--ease)) both;
	}
	@keyframes fadein {
		from {
			opacity: 0;
		}
	}
	@keyframes boxin {
		from {
			opacity: 0;
			transform: translateY(6px) scale(0.98);
		}
	}
	.mhdr {
		display: flex;
		align-items: center;
		gap: 10px;
		padding: 2px 2px 10px;
		border-bottom: 1px solid var(--border);
	}
	.mwho {
		display: flex;
		flex-direction: column;
		gap: 1px;
		min-width: 0;
		flex: 1;
	}
	.mwho b {
		font-size: 14px;
		font-weight: 600;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.mid {
		color: var(--text-faint);
		font-size: 11px;
	}
	.mclose {
		flex: none;
		width: 30px;
		height: 30px;
		border: none;
		background: transparent;
		color: var(--text-muted);
		cursor: pointer;
		display: grid;
		place-items: center;
		border-radius: var(--r-pill);
		transition:
			background 120ms var(--ease),
			color 120ms var(--ease);
	}
	.mclose:hover {
		background: var(--surface-3);
		color: var(--text);
	}
	.pavatar.small {
		width: 34px;
		height: 34px;
		border-radius: 11px;
	}
	.pavatar.small .init {
		font-size: 12px;
	}
	.pavatar.small .pres {
		width: 11px;
		height: 11px;
		border-width: 2px;
	}
	.mlog {
		flex: 1;
		min-height: 140px;
		overflow-y: auto;
		display: flex;
		flex-direction: column;
		gap: 6px;
		padding: 4px 2px;
	}
	/* "———— New ————" above the first message that was unread when the modal opened. */
	.mnew {
		display: flex;
		align-items: center;
		gap: 8px;
		margin: 4px 0;
		color: var(--danger-text);
		font-size: 11px;
		font-weight: 700;
		letter-spacing: 0.04em;
		text-transform: uppercase;
	}
	.mnew::before,
	.mnew::after {
		content: '';
		flex: 1;
		height: 1px;
		background: color-mix(in oklch, var(--danger) 55%, transparent);
	}
	.mempty {
		margin: auto;
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 8px;
		max-width: 30ch;
		text-align: center;
		color: var(--text-faint);
		font-size: 12.5px;
		line-height: 1.45;
	}
	.mline {
		max-width: 85%;
		padding: 8px 12px;
		border-radius: 16px 16px 16px 5px;
		background: var(--surface-3);
		color: var(--text);
		font-size: 13.5px;
		line-height: 1.4;
		align-self: flex-start;
		word-break: break-word;
	}
	.mline.me {
		align-self: flex-end;
		border-radius: 16px 16px 5px 16px;
		background: var(--accent);
		color: var(--text-on-accent, #fff);
	}
	.merr {
		font-size: 12px;
		color: var(--danger-text);
		padding: 7px 10px;
		border-radius: var(--r-sm);
		background: var(--danger-soft);
	}
	/* chat composer: one pill field with the send button inside it. A sunken well, no
	   ring; the outline turns accent once there is text, and the send button lights up. */
	.composer {
		display: flex;
		align-items: flex-end;
		gap: 8px;
		padding: 4px 4px 4px 16px;
		background: var(--bg);
		border: 1px solid var(--border);
		border-radius: 22px;
		transition: border-color 140ms var(--ease);
	}
	.composer:focus-within {
		border-color: var(--border-strong);
	}
	.composer.typed {
		border-color: var(--accent);
	}
	.msgin {
		flex: 1;
		min-width: 0;
		resize: none;
		font: inherit;
		font-size: 14px;
		line-height: 1.4;
		color: var(--text);
		background: transparent;
		border: none;
		outline: none;
		padding: 8px 0;
		max-height: 112px;
		overflow-y: auto;
	}
	.msgin::placeholder {
		color: var(--text-faint);
	}
	.msgsend {
		flex: none;
		width: 36px;
		height: 36px;
		display: grid;
		place-items: center;
		color: var(--text-on-accent, #fff);
		background: var(--accent);
		border: none;
		border-radius: 50%;
		cursor: pointer;
		transition:
			background 120ms var(--ease),
			color 120ms var(--ease);
	}
	.msgsend:hover:not(:disabled) {
		background: var(--accent-hover);
	}
	.msgsend:disabled {
		background: var(--surface-3);
		color: var(--text-faint);
		cursor: default;
	}

	@media (prefers-reduced-motion: reduce) {
		.live::after,
		.pitem,
		.act.call.ringing,
		.mmask,
		.mbox {
			animation: none;
		}
		.pitem,
		.act,
		.kick,
		.count,
		.composer,
		.mclose,
		.msgsend {
			transition: none;
		}
	}
</style>
