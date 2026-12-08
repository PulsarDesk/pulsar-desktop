// Split screen device picks, per SCREEN (pane index), made in the couch split set-up. A pick
// can be made before the screen has a host: it is applied when that screen's session goes
// live (`applyPane`, called by the page), and straight away on a live screen.
//
// Routing: controllers → set_controller_lock, keyboards / mice → set_kbm_lock (per-device on
// Linux), microphone → set_play_mic + mic_start / mic_stop (one screen per mic), sound →
// set_play_speaker ('' = the usual output, '-' = sound off, else that output device).
import { api } from '#lib/api.js';

export type PickKind = 'pad' | 'kbm' | 'mic' | 'spk';
export type PaneDevs = { pads: string[]; kbm: string[]; mic: string; spk: string };

export const paneDevs = $state<Record<number, PaneDevs>>({});
/** When a pick was last changed: a backend read-back older than the change must not undo it. */
export const picked = { at: 0 };

const blank = (): PaneDevs => ({ pads: [], kbm: [], mic: '', spk: '' });
export function devsOf(i: number): PaneDevs {
	return paneDevs[i] ?? blank();
}
function ensure(i: number): PaneDevs {
	paneDevs[i] ??= blank();
	return paneDevs[i];
}

/** The screen a device is picked for, or -1. */
export function ownerPane(kind: PickKind, key: string): number {
	for (const [i, d] of Object.entries(paneDevs)) {
		if (kind === 'pad' ? d.pads.includes(key) : kind === 'kbm' ? d.kbm.includes(key) : d[kind] === key) return +i;
	}
	return -1;
}

/** Undo a device's routing on a live screen (`pid` = its play id). */
function release(kind: PickKind, key: string, pid: number) {
	if (pid < 0) return;
	if (kind === 'pad') api.setControllerLock(key, pid, false).catch(() => {});
	else if (kind === 'kbm') api.setKbmLock(key, pid, false).catch(() => {});
	else if (kind === 'mic') {
		api.setPlayMic(pid, '').catch(() => {});
		api.micStop(pid).catch(() => {});
	} else api.setPlaySpeaker(pid, '').catch(() => {});
}
function route(kind: PickKind, key: string, pid: number) {
	if (pid < 0) return;
	if (kind === 'pad') api.setControllerLock(key, pid, true).catch(() => {});
	else if (kind === 'kbm') api.setKbmLock(key, pid, true).catch(() => {});
	else if (kind === 'mic') {
		api.setPlayMic(pid, key).catch(() => {});
		api.micStart(pid).catch(() => {});
	} else api.setPlaySpeaker(pid, key).catch(() => {});
}

/**
 * Pick device `key` for screen `to` (-1 = no screen), taking it from the screen that had it.
 * `pidOf` maps a screen to its live play id (-1 while it has none: the pick waits).
 */
export function assign(kind: PickKind, key: string, to: number, pidOf: (i: number) => number) {
	const from = ownerPane(kind, key);
	if (from === to) return;
	picked.at = Date.now();
	if (from >= 0) {
		const d = ensure(from);
		if (kind === 'pad') d.pads = d.pads.filter((x) => x !== key);
		else if (kind === 'kbm') d.kbm = d.kbm.filter((x) => x !== key);
		else d[kind] = '';
		release(kind, key, pidOf(from));
	}
	if (to < 0) return;
	const d = ensure(to);
	if (kind === 'pad') d.pads = [...d.pads, key];
	else if (kind === 'kbm') d.kbm = [...d.kbm, key];
	else d[kind] = key; // one mic / output per screen: the old one becomes free
	route(kind, key, pidOf(to));
}

/** Sound on (the usual output) / off for a screen. */
export function toggleSound(i: number, pid: number) {
	picked.at = Date.now();
	const d = ensure(i);
	d.spk = d.spk === '-' ? '' : '-';
	if (pid >= 0) api.setPlaySpeaker(pid, d.spk).catch(() => {});
}

/** A screen's session went live: apply what was picked for it. */
export function applyPane(i: number, pid: number) {
	const d = paneDevs[i];
	if (!d || pid < 0) return;
	for (const k of d.pads) route('pad', k, pid);
	for (const k of d.kbm) route('kbm', k, pid);
	if (d.mic) route('mic', d.mic, pid);
	if (d.spk) api.setPlaySpeaker(pid, d.spk).catch(() => {});
}

/**
 * A live screen's routing as the backend has it (a pad joined by A elsewhere, a mic set in
 * the stream menu): it wins over the picks for that screen.
 */
export function syncLive(i: number, pid: number, pads: string[], mic: string | undefined, spk: string | undefined) {
	const d = ensure(i);
	d.pads = pads;
	for (const [j, o] of Object.entries(paneDevs)) if (+j !== i) o.pads = o.pads.filter((x) => !pads.includes(x));
	d.mic = mic ?? '';
	d.spk = spk ?? '';
}

/** Leaving split: forget every pick. */
export function clearPicks() {
	for (const k of Object.keys(paneDevs)) delete paneDevs[+k];
}
