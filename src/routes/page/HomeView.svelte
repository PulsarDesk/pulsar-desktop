<script lang="ts">
	import Icon from '#lib/Icon.svelte';
	import { ui } from '#lib/settings.svelte.js';
	import { t } from '#lib/i18n.svelte.js';
	import Home from '#lib/screens/Home.svelte';
	import Devices from '#lib/screens/Devices.svelte';
	import Settings from '#lib/screens/Settings.svelte';
	import Games from '#lib/screens/Games.svelte';
	import Sidebar from './Sidebar.svelte';
	import GamingShell from './GamingShell.svelte';
	import CouchShell from './CouchShell.svelte';
	import type { Game } from '#lib/games.svelte.js';
	import type { Target } from './sessions.svelte';

	type View = 'home' | 'devices' | 'gaming' | 'settings';
	type Props = {
		nav: { id: View; icon: string }[];
		/** `--host-only`: Home shows only this device's host card (no connect UI). */
		hostOnly?: boolean;
		view: View;
		mode: 'remote' | 'game';
		selfId: string;
		selfPw: string;
		online: boolean;
		connecting: boolean;
		connError: string;
		/** Host's unattended-access toggle — when ON no one-time password is issued. */
		unattended: boolean;
		/** The one-time password is switched off (Settings → Security): none is issued. */
		otpOff?: boolean;
		connectErr: string;
		hostSessions: { sid: number; peer: string; since: number }[];
		/** Peer map-key → the client's own device id (pushed via DataMsg::PeerId). */
		hostClientIds: Record<string, string>;
		/** Peer map-key → the client's pushed display name. */
		hostNames: Record<string, string>;
		activity: string[];
		/** Whether the home view is the active tab (gates the gaming pad-nav bridge). */
		active: boolean;
		/** Window fullscreen state + toggle (gaming mode can go immersive). */
		fullscreen: boolean;
		onToggleFullscreen: () => void;
		onView: (v: View) => void;
		onGoOnline: () => void;
		onRefreshPw: () => void;
		/** Kick a connected session by its session id. */
		onDisconnect: (sid: number) => void;
		onConnect: (target: Target, m?: 'remote' | 'game', gameId?: string) => void;
		onStream: (game: Game) => void;
		onClearConnectErr: () => void;
		/** Settle the password prompt queued for `target` (game-list fetch auth). */
		onAuthDone?: (target: string) => void;
		/** Current split layout ('off' = single-session) — for the gaming-shell dock button. */
		splitMode?: 'off' | 'h2' | 'v2' | 'grid4';
		/** Open the split-layout chooser (gaming mode dock button). */
		onSplit?: () => void;
		/** Couch interface: leave gaming mode + whether that is locked (a session runs). */
		onToggleMode?: () => void;
		modeLocked?: boolean;
		/** Couch interface: open session tabs (its top bar / quick menu resume them). */
		running?: { tabId: number; name: string }[];
		/** Split set-up's "Choose host" for that screen (couch only); see CouchShell. */
		pickFor?: number | null;
		onPickCancel?: () => void;
		onResume?: (tabId: number) => void;
	};
	let {
		nav,
		hostOnly = false,
		view,
		mode,
		selfId,
		selfPw,
		online,
		connecting,
		connError,
		unattended,
		otpOff = false,
		connectErr,
		hostSessions,
		hostClientIds,
		hostNames,
		activity,
		active,
		fullscreen,
		onToggleFullscreen,
		onView,
		onGoOnline,
		onRefreshPw,
		onDisconnect,
		onConnect,
		onStream,
		onClearConnectErr,
		onAuthDone = () => {},
		splitMode = 'off',
		onSplit,
		onToggleMode,
		modeLocked = false,
		running = [],
		onResume,
		pickFor = null,
		onPickCancel
	}: Props = $props();
</script>

{#if mode === 'game' && ui.couchUi}
	<!-- Gaming mode, couch interface (the default): the TV launcher. -->
	<CouchShell
		{active}
		{online}
		{connecting}
		{connError}
		{onGoOnline}
		{onConnect}
		{onAuthDone}
		{splitMode}
		{onSplit}
		{fullscreen}
		{onToggleFullscreen}
		{onToggleMode}
		{modeLocked}
		{running}
		{onResume}
		hostCount={hostSessions.length}
		{pickFor}
		{onPickCancel}
	/>
{:else if mode === 'game'}
	<!-- Gaming mode: a controller-first pure-client shell (bottom dock, centered ID +
	     numpad, game recents). No host UI — devices/connections are hidden because this
	     device refuses inbound while gaming. -->
	<GamingShell
		{active}
		{online}
		{connecting}
		{connError}
		{fullscreen}
		{onToggleFullscreen}
		{onGoOnline}
		{onConnect}
		{onAuthDone}
		{splitMode}
		{onSplit}
	/>
{:else}
<div class="body">
	<Sidebar {nav} {view} {online} {connecting} {connError} hostCount={hostSessions.length} {onView} {onGoOnline} />

	<!-- content -->
	<main class="content" class:pinned={view === 'settings'}>
		{#if connectErr}
			<div class="flash" role="alert">
				<Icon name="shield" size={16} />
				<span class="selectable">{connectErr}</span>
				<button class="flashx" aria-label={t('flash.close')} onclick={onClearConnectErr}>
					<Icon name="x" size={14} />
				</button>
			</div>
		{/if}
		{#if view === 'home'}
			<Home
				{selfId}
				{selfPw}
				{online}
				{connecting}
				{unattended}
				{otpOff}
				{hostSessions}
				{hostClientIds}
				{hostNames}
				{activity}
				debug={ui.debug}
				{hostOnly}
				{onRefreshPw}
				{onDisconnect}
				{onConnect}
			/>
		{:else if view === 'devices'}
			<Devices {onConnect} />
		{:else if view === 'gaming'}
			<Games {onStream} />
		{:else if view === 'settings'}
			<Settings onReconnect={onGoOnline} />
		{/if}
	</main>
</div>
{/if}

<style>
	/* Settings scrolls its own content card (title + tab rail stay put), so the page itself
	   must not scroll there. */
	.content.pinned {
		overflow: hidden;
		display: flex;
		flex-direction: column;
	}
	.body {
		display: flex;
		flex: 1;
		min-height: 0;
		width: 100%;
	}
	.flash {
		display: flex;
		align-items: center;
		gap: 9px;
		margin-bottom: 16px;
		padding: 11px 14px;
		border-radius: var(--r-sm);
		background: color-mix(in oklch, var(--danger) 12%, var(--surface));
		border: 1px solid color-mix(in oklch, var(--danger) 40%, var(--border));
		color: var(--danger-text);
		font-size: 13px;
		line-height: 1.4;
	}
	.flash span {
		flex: 1;
		word-break: break-word;
	}
	.flashx {
		flex: none;
		border: none;
		background: transparent;
		color: var(--danger-text);
		cursor: pointer;
		padding: 2px;
		display: grid;
		place-items: center;
		border-radius: 4px;
	}
	.flashx:hover {
		background: color-mix(in oklch, var(--danger) 18%, transparent);
	}
</style>
