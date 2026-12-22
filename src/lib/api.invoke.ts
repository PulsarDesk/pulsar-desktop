// The Tauri invoke bridge + the deterministic browser/test mock. When running
// outside Tauri (e.g. `vite dev` in a browser, or component tests) it falls back
// to a mock so the UI is fully usable without the native shell.

import type { Transfer, TransferEvent } from './api.types';
import type { Config } from './types';
import { otpActive } from './otpRule';

export const isTauri =
	typeof window !== 'undefined' &&
	'__TAURI_INTERNALS__' in (window as unknown as Record<string, unknown>);

const DEFAULT_CONFIG: Config = {
	relay: 'relay.pulsardesk.com',
	relay_keys: {},
	use_local_relay: false,
	network_mode: 'auto',
	port_mapping: true,
	device_name: 'This Device',
	language: 'en',
	unattended_access: false,
	connect_password: '',
	one_time_password: true,
	totp_secret: '',
	transmit_audio: true,
	mute_host_audio: false,
	audio_input: '',
	node_port: 0,
	avatar_mode: 'user',
	native_player: false,
	request_admin: true,
	pre_optimize_stream: true,
	show_remote_cursor: true,
	share_cursor_label: true,
	start_view_only: false,
	connections_window_forward: false,
	watch_only: false
};

let mockConfig: Config = { ...DEFAULT_CONFIG };

/** Browser mock keyboards / mice (`list_input_devices` / `input_device_kinds`). Empty like a
 * machine without per-device input — the device test then reports nothing. */
const MOCK_KBM: { key: string; kind: 'keyboard' | 'mouse' }[] = [];
/** `onInputActivity` subscribers in the browser mock. */
export const mockInputActivity = new Set<(a: { key: string; kind: 'keyboard' | 'mouse' }) => void>();
let mockIdentifyOff: (() => void) | null = null;
/** Mock `input_identify`: while on, a keydown is the first mock keyboard, a mousemove the first
 * mock mouse (throttled ~8/s per device, off by itself 20 s after the last `true`). */
function mockIdentify(on: boolean) {
	mockIdentifyOff?.();
	mockIdentifyOff = null;
	if (!on || typeof window === 'undefined') return;
	const last = new Map<string, number>();
	const emit = (kind: 'keyboard' | 'mouse') => {
		const dev = MOCK_KBM.find((d) => d.kind === kind);
		if (!dev) return;
		const now = Date.now();
		if (now - (last.get(dev.key) ?? 0) < 125) return;
		last.set(dev.key, now);
		mockInputActivity.forEach((cb) => cb({ key: dev.key, kind }));
	};
	const onKey = () => emit('keyboard');
	const onMove = () => emit('mouse');
	window.addEventListener('keydown', onKey);
	window.addEventListener('mousemove', onMove);
	const ttl = setTimeout(() => mockIdentify(false), 20_000);
	mockIdentifyOff = () => {
		clearTimeout(ttl);
		window.removeEventListener('keydown', onKey);
		window.removeEventListener('mousemove', onMove);
	};
}

// Browser-mock credential + pairing stores (the real ones live in Rust files).
const mockCreds = new Map<string, { pw: string; paired: boolean }>();
/** Browser mock of the machine-wide "Shared Pulsar for all users" setting. */
let mockShared = true;
let mockPaired: { key: string; fingerprint: string; name: string; id: string; pairedAt: number; lastSeen: number; blocked: boolean; paired: boolean }[] = [
	{ key: 'ab'.repeat(32), fingerprint: 'abab abab abab abab', name: 'Salon Laptopu', id: '641 724 395', pairedAt: 1_762_000_000_000, lastSeen: 0, blocked: false, paired: true }
];
const credKey = (t: unknown) => String(t ?? '').replace(/\s/g, '');

/** Browser preview: a copy that asks, one the relay stopped, one that runs, and one that is done
 * with files left out. */
const previewTransfers: Transfer[] = [
	{
		id: 'b', peer: '', outgoing: false, name: 'fotograflar', state: 'done', question: null, files: 212, bytes: 1_840_000_000,
		files_total: 214, bytes_total: 1_846_000_000, bytes_per_s: 0, current: '', problem_count: 2, links: 0,
		problems: [{ path: 'fotograflar/2026/con.jpg', reason: 'bad_name' }, { path: 'fotograflar/catalog.db', reason: 'changed' }],
		path: 'C:\\Users\\Pulsar\\Pulsar Received\\fotograflar', confirmed: true
	},
	{
		id: 'a', peer: '', outgoing: true, name: 'Oyun', state: 'running', question: null, files: 8120, bytes: 41_200_000_000,
		files_total: 32_400, bytes_total: 103_000_000_000, bytes_per_s: 38_500_000, current: 'Oyun/data/levels/castle_04.pak',
		problems: [], problem_count: 0, links: 0, path: null, confirmed: true
	},
	{
		id: 'q', peer: '', outgoing: true, name: 'Kayitlar', state: 'waiting', question: { folders: ['Kayitlar'], answer_here: true },
		files: 0, bytes: 0, files_total: null, bytes_total: null, bytes_per_s: 0, current: '',
		problems: [], problem_count: 0, links: 0, path: null, confirmed: true
	},
	{
		id: 'r', peer: '', outgoing: false, name: 'Arsiv', state: 'paused', reason: 'relay_limit', question: null, files: 310, bytes: 14_900_000_000,
		files_total: 900, bytes_total: 40_000_000_000, bytes_per_s: 0, current: '',
		problems: [], problem_count: 0, links: 0, path: null, confirmed: true
	}
];
/** Who hears of a change to them (`onTransfer`). */
export const mockTransferEvents = new Set<(e: TransferEvent) => void>();
function mockTransferAction(args?: Record<string, unknown>) {
	const x = previewTransfers.find((x) => x.id === args?.id);
	const to = { pause: 'paused', resume: 'running', update: 'running', newcopy: 'running', cancel: 'failed' }[String(args?.action)];
	if (!x || !to) return;
	Object.assign(x, { state: to, question: null, reason: { paused: 'paused', failed: 'cancelled' }[to] });
	mockTransferEvents.forEach((cb) => cb({ side: 'play', sessions: [Number(args?.session)], item: { ...x } }));
}

export async function invoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
	if (isTauri) {
		const { invoke: tauriInvoke } = await import('@tauri-apps/api/core');
		return tauriInvoke<T>(cmd, args);
	}
	return mock<T>(cmd, args);
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
function mock<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
	switch (cmd) {
		case 'get_config':
			return Promise.resolve(mockConfig as unknown as T);
		case 'set_config':
			mockConfig = args?.config as Config;
			return Promise.resolve(undefined as unknown as T);
		case 'go_online':
			return Promise.resolve('482 913 056' as unknown as T);
		case 'session_password':
			return Promise.resolve((otpActive(mockConfig) ? '7yf2-qk' : '') as unknown as T);
		case 'new_password':
			return Promise.resolve((otpActive(mockConfig) ? 'm4kp-zd' : '') as unknown as T);
		case 'connect': {
			// Mirror the core's behavior: relay-only tunnels, otherwise direct.
			const transport = mockConfig.network_mode === 'relay-only' ? 'relay' : 'direct';
			return Promise.resolve({ transport, peer: String(args?.target ?? '') } as unknown as T);
		}
		case 'lan_devices':
			// Sample devices so the browser preview shows the discovery section.
			return Promise.resolve([
				{ id: '719 204 663', has_id: true, name: 'Salon PC', addr: '192.168.1.42:50311', platform: 'windows' },
				{ id: '305 881 027', has_id: true, name: 'OrangePi', addr: '192.168.1.77:50990', platform: 'linux' }
			] as unknown as T);
		case 'controllers':
			return Promise.resolve([] as unknown as T);
		case 'list_input_devices':
			return Promise.resolve(MOCK_KBM.map((d) => d.key) as unknown as T);
		case 'input_identify':
			mockIdentify(Boolean(args?.on));
			return Promise.resolve(undefined as unknown as T);
		case 'set_kbm_lock':
			return Promise.resolve(undefined as unknown as T);
		case 'scan_libraries':
			return Promise.resolve([
				{ key: 'steam:1245620', store: 'steam', title: 'ELDEN RING', type: 'program', path: 'explorer.exe', args: 'steam://rungameid/1245620', image: '' },
				{ key: 'epic:Min', store: 'epic', title: 'Hades', type: 'program', path: 'explorer.exe', args: 'com.epicgames.launcher://apps/Min?action=launch', image: '' }
			] as unknown as T);
		case 'local_ip':
			return Promise.resolve('192.168.1.42' as unknown as T);
		case 'hardware_report':
			return Promise.resolve(
				'Pulsar hardware report\nPulsar: 0.0.0 (browser preview)\n\nEncoders\n  not probed yet\n\nDecoders\n  not probed yet\n' as unknown as T
			);
		case 'node_port':
			return Promise.resolve(21118 as unknown as T);
		case 'avatar_preview':
		case 'self_avatar':
			// No OS account image in the browser mock — the UI keeps its textual chip.
			return Promise.resolve(null as unknown as T);
		case 'device_user_name':
			return Promise.resolve('Deniz Yılmaz' as unknown as T);
		case 'controller_locks':
			return Promise.resolve({} as unknown as T);
		case 'list_speakers':
			return Promise.resolve(['Speakers (Realtek)', 'Headphones (Arctis 7)'] as unknown as T);
		case 'list_mics':
			return Promise.resolve(['Microphone (Realtek)', 'Headset Microphone (Arctis 7)'] as unknown as T);
		case 'input_device_kinds':
			return Promise.resolve(Object.fromEntries(MOCK_KBM.map((d) => [d.key, d.kind])) as unknown as T);
		case 'play_mics':
			return Promise.resolve({} as unknown as T);
		case 'set_play_mic':
		case 'launch_local_game':
		case 'test_speaker':
		case 'mic_meter':
			return Promise.resolve(undefined as unknown as T);
		case 'play_speakers':
			return Promise.resolve({} as unknown as T);
		case 'set_play_speaker':
			return Promise.resolve(undefined as unknown as T);
		case 'device_host_name':
			return Promise.resolve('DESKTOP-MOCK' as unknown as T);
		case 'steam_path':
			return Promise.resolve('' as unknown as T);
		case 'scan_folder':
			// No real filesystem in the browser mock.
			return Promise.resolve([] as unknown as T);
		case 'run_command':
			return Promise.resolve(undefined as unknown as T);
		case 'publish_games':
			return Promise.resolve(undefined as unknown as T);
		case 'list_remote_games':
			// No real host in the browser mock.
			return Promise.resolve([] as unknown as T);
		case 'coop_status':
			return Promise.resolve({ supported: false, installed: false, dir: '', missing: [] } as unknown as T);
		case 'open_coop_dir':
			return Promise.resolve(undefined as unknown as T);
		case 'list_remote_sources':
			return Promise.resolve({
				games: [],
				windows: [
					{ hwnd: 65772, title: 'Not Defteri' },
					{ hwnd: 131308, title: 'Hesap Makinesi' }
				],
				displays: [
					{ idx: 0, name: 'DISPLAY1', width: 1920, height: 1080, primary: true },
					{ idx: 1, name: 'DISPLAY2', width: 2560, height: 1440, primary: false }
				]
			} as unknown as T);
		case 'launch_remote_game':
			return Promise.resolve(undefined as unknown as T);
		case 'host_window_list':
			// Deterministic sample windows so the "Pencere" picker is browsable in the
			// browser preview (real hosts reply over a live session; the mock has none).
			return Promise.resolve([
				{ hwnd: 65772, title: 'Not Defteri' },
				{ hwnd: 131308, title: 'Hesap Makinesi' },
				{ hwnd: 198844, title: 'Firefox' }
			] as unknown as T);
		case 'available_encoders':
			return Promise.resolve(['software'] as unknown as T);
		case 'list_audio_sources':
			// Sample sources so the browser preview shows the dropdown populated.
			return Promise.resolve([
				'alsa_output.pci-0000_00_1f.3.analog-stereo.monitor',
				'alsa_input.pci-0000_00_1f.3.analog-stereo'
			] as unknown as T);
		case 'start_remote_play':
			return Promise.resolve({ id: 0, transport: 'direct', ws_port: 0, local: false, native: false, embedded: false, host_codecs: ['h264'], host_encoders: ['software'], host_displays: [{ idx: 0, name: 'DISPLAY1', width: 2560, height: 1440, primary: true }, { idx: 1, name: 'DISPLAY2', width: 1920, height: 1080, primary: false }], client_codecs: ['h264', 'h265'] } as unknown as T);
		case 'local_caps':
			return Promise.resolve({
				platform: 'linux',
				encoders: [
					{ id: 'vaapi', backend: 'ffmpeg', codecs: ['h264', 'h265'] },
					{ id: 'software', backend: 'ffmpeg', codecs: ['h264', 'h265', 'av1'] }
				],
				decoders: [
					{ codec: 'h264', ok: true, name: 'h264', hw: false, tier: 'software' },
					{ codec: 'h265', ok: true, name: 'hevc', hw: false, tier: 'software' },
					{ codec: 'av1', ok: true, name: 'libdav1d', hw: false, tier: 'software' }
				]
			} as unknown as T);
		case 'host_only':
			return Promise.resolve(false as unknown as T);
		case 'auto_connect_target':
			// No CLI auto-connect target in the browser mock (silences the reject log).
			return Promise.resolve(null as unknown as T);
		case 'take_cli_connects':
			return Promise.resolve([] as unknown as T);
		case 'arm_cli_engage':
		case 'cli_session_done':
			return Promise.resolve(undefined as unknown as T);
		case 'local_relay_status':
		case 'set_local_relay':
			// The browser mock has no relay to run; report it stopped so the toggle renders.
			return Promise.resolve({ running: false, port: 0, lanAddr: '' } as unknown as T);
		case 'self_update_possible':
			// The browser mock isn't an AppImage; pretend self-update is possible so the
			// preview behaves like a normal in-place-updatable build.
			return Promise.resolve(true as unknown as T);
		case 'update_install_kind':
			return Promise.resolve('inPlace' as unknown as T);
		case 'totp_begin':
			return Promise.resolve({
				secret: 'JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP',
				secretGrouped: 'JBSW Y3DP EHPK 3PXP JBSW Y3DP EHPK 3PXP',
				uri: 'otpauth://totp/Pulsar?secret=JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP&issuer=Pulsar',
				qrSvg: '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10" fill="#fff"/><rect x="2" y="2" width="6" height="6"/></svg>'
			} as unknown as T);
		case 'totp_verify':
			// The browser mock accepts any 6 digits.
			return Promise.resolve(/^\d{6}$/.test(String((args as { code?: string })?.code ?? '')) as unknown as T);
		case 'shared_mode_status':
			return Promise.resolve({
				supported: true,
				enabled: mockShared,
				active: mockShared,
				noAccess: false,
				elevated: true,
				held: true,
				holder: null,
				unix: false
			} as unknown as T);
		case 'set_shared_mode':
			mockShared = !!(args as { enabled?: boolean })?.enabled;
			return Promise.resolve(undefined as T);
		case 'shared_peers_get':
			return Promise.resolve(null as T);
		case 'shared_peers_set':
			return Promise.resolve(undefined as T);
		case 'device_creds': {
			const out: Record<string, { hasPassword: boolean; paired: boolean }> = {};
			for (const t of (args?.targets as string[]) ?? []) {
				const e = mockCreds.get(credKey(t));
				out[t] = { hasPassword: !!e?.pw, paired: !!e?.paired };
			}
			return Promise.resolve(out as unknown as T);
		}
		case 'get_device_password':
			return Promise.resolve((mockCreds.get(credKey(args?.target))?.pw ?? '') as unknown as T);
		case 'set_device_password': {
			const k = credKey(args?.target);
			const e = mockCreds.get(k) ?? { pw: '', paired: false };
			e.pw = String(args?.password ?? '');
			if (e.pw || e.paired) mockCreds.set(k, e);
			else mockCreds.delete(k);
			return Promise.resolve(undefined as unknown as T);
		}
		case 'forget_device_creds':
			mockCreds.delete(credKey(args?.target));
			return Promise.resolve(undefined as unknown as T);
		case 'pair_device': {
			const k = credKey(args?.target);
			mockCreds.set(k, { pw: mockCreds.get(k)?.pw ?? '', paired: true });
			return Promise.resolve({ paired: true, reason: '' } as unknown as T);
		}
		case 'unpair_device': {
			const k = credKey(args?.target);
			const e = mockCreds.get(k);
			if (e) e.paired = false;
			return Promise.resolve(true as unknown as T);
		}
		case 'list_paired_devices':
			return Promise.resolve(mockPaired.map((d) => ({ ...d })) as unknown as T);
		case 'revoke_paired_device': {
			const before = mockPaired.length;
			mockPaired = mockPaired.filter((d) => d.key !== args?.key);
			return Promise.resolve((mockPaired.length !== before) as unknown as T);
		}
		case 'allow_paired_device': {
			const d = mockPaired.find((x) => x.key === args?.key);
			if (d) d.blocked = false;
			return Promise.resolve(!!d as unknown as T);
		}
		case 'set_clipboard_sync':
		case 'mark_update_installing':
		case 'clear_update_installing':
		case 'launch_update_window':
			return Promise.resolve(undefined as unknown as T);
		case 'list_connections':
			return Promise.resolve([] as unknown as T);
		case 'respond_request':
		case 'submit_password':
		case 'disconnect_peer':
		case 'upscale_modes':
			return Promise.resolve(['off', 'auto', 'fsr', 'ai', 'sgsr'] as unknown as T);
		case 'take_pending_chat':
			return Promise.resolve(null as unknown as T);
		// "Keep on top" (issue #18): the mock just echoes the asked state.
		case 'window_pin_set':
		case 'play_pin_set':
			return Promise.resolve(Boolean(args?.on) as unknown as T);
		case 'window_pin_get':
		case 'window_pin_maybe_ignored':
			return Promise.resolve(false as unknown as T);
		case 'set_window_pin_enabled':
		case 'pip_return':
		case 'pip_restore':
		case 'pip_focus':
		case 'pip_close':
		case 'pip_resize':
		case 'set_pip_enabled':
		case 'set_window_alpha_prefs':
		case 'play_alpha_set':
		case 'set_window_shortcuts':
			return Promise.resolve(undefined as unknown as T);
		case 'usbip_driver_status':
			return Promise.resolve({ state: 'ok', reason: null } as unknown as T);
		case 'usbip_driver_repair':
			return Promise.resolve('done' as unknown as T);
		case 'pip_open':
			return Promise.resolve('pip-1' as unknown as T);
		case 'pip_snap':
		case 'pip_size':
			return Promise.resolve(null as unknown as T);
		case 'show_connections':
		case 'relaunch_to_home':
			return Promise.resolve(undefined as unknown as T);
		case 'set_controller_order':
		case 'set_controller_emulation':
		case 'set_controller_rumble':
		case 'set_ds5_settings':
		case 'set_ds5_headset_volume':
		case 'set_master_volume':
		case 'set_wake_hosts':
		case 'set_disabled_controllers':
		case 'set_tray':
		case 'set_pad_wake':
		case 'set_pad_background':
		case 'set_client_awake':
		case 'set_host_serving':
		case 'gamepad_nav_start':
		case 'gamepad_nav_stop':
		case 'set_stream_settings':
		case 'stop_stream':
		case 'set_play_resolution':
		case 'set_overlay':
		case 'set_active_session':
		case 'set_pane_count':
		case 'set_controller_lock':
		case 'set_split_join':
		case 'set_play_bitrate':
		case 'set_play_quality':
		case 'set_play_audio_quality':
		case 'set_mouse_sensitivity':
		case 'set_pointer_free':
		case 'set_local_cursor':
		case 'set_touchpad_gestures':
		case 'set_host_cursor':
		case 'set_ds4_headset':
		case 'set_echo_cancel':
		case 'set_audio_devices':
		case 'set_play_monitor':
		case 'set_play_auto_adjust':
		case 'set_frame_pacing':
		case 'set_stats_hud':
		case 'set_cursor_label':
		case 'set_watch_only':
		case 'set_overlay_button':
		case 'set_overlay_button_pos':
		case 'render_chat_open':
		case 'reverse_play':
		case 'set_window_fullscreen':
		case 'input_pointer':
		case 'input_button':
		case 'input_scroll':
		case 'input_pinch':
		case 'input_key':
		case 'input_char':
		case 'input_pen':
		case 'input_touch':
		case 'kbd_capture_start':
		case 'kbd_capture_stop':
		case 'kbd_engage':
		case 'kbd_web_key':
		case 'kbd_request_permission':
		case 'native_view_rect':
		case 'send_clipboard':
		case 'send_chat':
		case 'host_send_chat':
		case 'fs_list':
		case 'mic_start':
		case 'mic_stop':
		case 'toast_call':
		case 'call_action':
		case 'set_ringtone':
		case 'ringtone_preview':
		case 'ui_sound':
		case 'system_power':
		case 'controller_power_off':
		case 'set_language':
			return Promise.resolve(undefined as unknown as T);
		case 'relay_link': {
			// Browser preview: a healthy relay ~28 ms with some jitter, a session's worth of data.
			const rtt = Array.from({ length: 40 }, (_, i) => 24 + 6 * Math.sin(i / 3) + (i % 7 === 0 ? 18 : 0));
			return Promise.resolve({ online: true, rtt_ms: rtt, sent: 42, acked: 41, last_ack_ms: 800, rx: 1_845_000_000 + Math.round(performance.now() * 900), tx: 96_400_000 + Math.round(performance.now() * 40), relay_rx: 212_000_000, relay_tx: 18_300_000 } as unknown as T);
		}
		case 'default_speaker':
			return Promise.resolve('Speakers (Realtek)' as unknown as T);
		case 'network_detail':
			return Promise.resolve({
				kind: 'wifi',
				adapter: 'Qualcomm FastConnect C7700 Wi-Fi 7 Network Adapter',
				usb: false,
				link_mbps: 2401,
				gateway: '192.168.68.1',
				wifi: { ssid: 'Home Wi-Fi', gen: 6, band: '6', channel: 69, signal: 92, rx_mbps: 2401, tx_mbps: 2401 }
			} as unknown as T);
		case 'qs_display_state':
			return Promise.resolve({
				brightness: 70,
				name: 'Built-in display',
				hdr: false,
				scale: 150,
				scales: [100, 125, 150, 175, 200],
				vrr: true,
				current: { width: 2880, height: 1800, hz: 120 },
				modes: [
					{ width: 1920, height: 1200, hz: 60 },
					{ width: 1920, height: 1200, hz: 120 },
					{ width: 2560, height: 1600, hz: 60 },
					{ width: 2560, height: 1600, hz: 120 },
					{ width: 2880, height: 1800, hz: 60 },
					{ width: 2880, height: 1800, hz: 120 }
				]
			} as unknown as T);
		case 'qs_wifi_list':
			return Promise.resolve({
				available: true,
				networks: [
					{ ssid: 'Home Wi-Fi', signal: 92, secure: true, saved: true, connected: true, band: '6' },
					{ ssid: 'Home Wi-Fi 2.4', signal: 71, secure: true, saved: true, connected: false, band: '2.4' },
					{ ssid: 'Neighbour', signal: 38, secure: true, saved: false, connected: false, band: '5' },
					{ ssid: 'Cafe', signal: 22, secure: false, saved: false, connected: false, band: '2.4' }
				]
			} as unknown as T);
		case 'qs_power_state':
			return Promise.resolve({
				active: 'balanced',
				profiles: [
					{ id: 'saver', kind: 'saver', name: 'Best power efficiency' },
					{ id: 'balanced', kind: 'balanced', name: 'Balanced' },
					{ id: 'performance', kind: 'performance', name: 'Best performance' }
				]
			} as unknown as T);
		case 'bt_status':
			return Promise.resolve({ available: true, powered: true, supported: true } as unknown as T);
		case 'bt_scan':
			return new Promise((r) =>
				setTimeout(
					() =>
						r([
							{ id: 'a', name: 'DualSense Wireless Controller', kind: 'pad', paired: true, connected: true, rssi: -50 },
							{ id: 'b', name: 'Xbox Wireless Controller', kind: 'pad', paired: false, connected: false, rssi: -61 },
							{ id: 'c', name: 'Arctis 7+', kind: 'audio', paired: false, connected: false, rssi: -70 }
						] as unknown as T),
					1500
				)
			);
		case 'qs_set_brightness':
		case 'qs_set_mode':
		case 'qs_set_hdr':
		case 'qs_set_scale':
		case 'qs_set_vrr':
		case 'qs_wifi_connect':
		case 'qs_wifi_disconnect':
		case 'qs_set_power':
		case 'bt_pair':
		case 'bt_forget':
		case 'bt_power':
		case 'bt_open_settings':
		case 'replay_set':
			return Promise.resolve(undefined as unknown as T);
		case 'replay_save':
		case 'screenshot_save':
			return Promise.resolve('C:/Users/me/Videos/Pulsar/clip.mp4' as unknown as T);
		case 'wakeable_hosts':
			return Promise.resolve([] as unknown as T);
		case 'wake_host':
			return Promise.resolve(true as unknown as T);
		case 'time_format':
			return Promise.resolve({ locale: null, h24: null } as unknown as T);
		case 'gateway_ping':
			return Promise.resolve((4 + Math.random() * 5 + (Math.random() < 0.08 ? 14 : 0)) as unknown as T);
		case 'network_link':
			return Promise.resolve('wifi' as unknown as T);
		case 'system_battery':
			// Browser preview: a laptop at 76 % on battery (shows the couch top-bar meter).
			return Promise.resolve({ percent: 76, charging: false } as unknown as T);
		case 'kbd_os_capture':
			// Browser preview: no OS-level capture, the canvas path drives control.
			return Promise.resolve(false as unknown as T);
		case 'screen_permission':
			return Promise.resolve('na' as unknown as T);
		case 'open_screen_permission_settings':
			return Promise.resolve(undefined as unknown as T);
		case 'local_ls':
			// Deterministic sample listing so the file panel is browsable in the
			// browser preview (dirs first, alphabetical — like the real command).
			return Promise.resolve(
				(args?.path
					? []
					: [
							{ name: 'Belgeler', dir: true, size: 0 },
							{ name: 'İndirilenler', dir: true, size: 0 },
							{ name: 'notlar.txt', dir: false, size: 2048 }
						]) as unknown as T
			);
		case 'transfer_action':
			mockTransferAction(args);
			return Promise.resolve(undefined as unknown as T);
		case 'transfer_send':
		case 'send_file_path':
		case 'fs_get':
			return Promise.resolve('preview' as unknown as T);
		case 'transfer_pick':
			return Promise.resolve(false as unknown as T);
		case 'received_folder':
		case 'pick_received_folder':
			return Promise.resolve('C:\\Users\\Pulsar\\Pulsar Received' as unknown as T);
		case 'transfer_list':
			return Promise.resolve({ old: false, items: args?.side === 'play' ? previewTransfers : [] } as unknown as T);
		case 'call_states':
			return Promise.resolve([] as unknown as T);
		case 'pick_ringtone':
		case 'pick_program':
		case 'inspect_game_file':
		case 'desktop_wallpaper':
			return Promise.resolve(null as unknown as T);
		default:
			return Promise.reject(new Error(`unknown command: ${cmd}`));
	}
}
