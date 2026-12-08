// The user's saved stream picks (resolution / fps / bitrate limit from the session menu),
// turned into what `start_remote_play` takes, so every connect starts on them.

import { ui } from '#lib/settings.svelte.js';

/** A resolution pick ('auto', a preset, or an explicit "WxH") → pixels; [0, 0] = automatic. */
export function resToWh(v: string): [number, number] {
	const wh = /^(\d+)x(\d+)$/.exec(v);
	if (wh) return [Number(wh[1]), Number(wh[2])];
	switch (v) {
		case '4K':
			return [3840, 2160];
		case '1440p':
			return [2560, 1440];
		case '1080p':
			return [1920, 1080];
		case '720p':
			return [1280, 720];
		default:
			return [0, 0];
	}
}

/** The per-game picks' key: the host (spaces dropped) and the game id ('' = whole screen). */
export const gameStreamKey = (host: string, gameId: string) => `${host.replace(/\s/g, '')}:${gameId}`;

/** The saved picks as connect arguments; 0 = automatic for each. `autoAdjust` = "Otomatik
 *  ayar" (false: the picks stay fixed for the whole session). `game` = a `gameStreamKey`: that
 *  game's own picks win over the global ones, field by field. */
export function savedStreamPicks(game?: string): {
	width: number;
	height: number;
	fps: number;
	bitrateKbps: number;
	autoAdjust: boolean;
} {
	const own = game ? ui.gameStream?.[game] : undefined;
	const res = own && own.res && own.res !== 'default' ? own.res : (ui.streamRes ?? 'auto');
	const fps = own && own.fps > 0 ? own.fps : ui.streamFps;
	const mbit = own && own.bitrate > 0 ? own.bitrate : ui.bitrate;
	const [width, height] = resToWh(res);
	return {
		width,
		height,
		fps: fps > 0 ? fps : 0,
		bitrateKbps: mbit > 0 ? mbit * 1000 : 0,
		autoAdjust: ui.autoAdjust !== false
	};
}
