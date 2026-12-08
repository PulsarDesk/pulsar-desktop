// Couch feedback for every couch navigator (the shell, split panes, split set-up): the
// interface sounds (Settings → Interface sounds, at the interface volume) and a short
// vibration on the pad being used (Settings → Navigation vibration). Both native: a pad press
// is no webview "user gesture", and the tick must reach the pad that moved.
import { api, isTauri } from '#lib/api.js';
import { ui } from '#lib/settings.svelte.js';
import { inputSource } from '#lib/inputSource.svelte.js';
import type { NavCue } from '#lib/gamepadNav.svelte.js';

const RUMBLE = { off: 0, weak: 1, medium: 2, strong: 3 } as const;

/** `haptic: false` = a mouse / touch action (no pad to shake). */
export function couchCue(c: NavCue, haptic = true) {
	if (!isTauri) return;
	if (ui.couchSounds) api.uiSound(c, ui.couchSoundVolume).catch(() => {});
	const r = RUMBLE[ui.couchRumble] ?? 0;
	if (haptic && r && inputSource.kind === 'pad') api.navRumble(r, c !== 'move').catch(() => {});
}

/** The clickable things a mouse / touch click sounds for. */
const CLICKABLE = 'button, a[href], [role="button"], [role="tab"], select, input[type="checkbox"], [data-navitem]';

/** While the couch is on: a mouse / touch click on a control sounds like the pad's select —
 *  or its back, on a control marked `data-cue="back"` (back / close buttons). Pad and
 *  keyboard presses (synthetic clicks, `detail` 0) already sound through the navigator.
 *  Returns the remover. */
export function installClickCues(): () => void {
	const on = (e: MouseEvent) => {
		if (!e.isTrusted || e.detail === 0) return;
		const el = (e.target as Element | null)?.closest?.(CLICKABLE) as HTMLElement | null;
		if (!el || (el as HTMLButtonElement).disabled || el.getAttribute('aria-disabled') === 'true') return;
		// Only the couch's own screens (`data-couchui`): never a click meant for a session.
		if (!el.closest('[data-couchui]')) return;
		couchCue(el.closest('[data-cue="back"]') ? 'back' : 'select', false);
	};
	window.addEventListener('click', on, true);
	return () => window.removeEventListener('click', on, true);
}

/** The couch splash's sound. */
export function couchStartSound() {
	if (isTauri && ui.couchStartSound) api.uiSound('startup', ui.couchSoundVolume).catch(() => {});
}
