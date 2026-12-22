import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';

// Mock only the file-manager surface of the api: local listings resolve
// immediately, remote listings are captured so each test can push the host's
// `fs-entries` reply by hand (the real flow is fire-and-forget + event).
let fsEntriesCb:
	| ((e: { id: number; path: string; entries: { name: string; dir: boolean; size: number; sentinel?: boolean }[] }) => void)
	| undefined;
let transferCb: ((e: TransferEvent) => void) | undefined;
let dropCb: ((kind: 'over' | 'leave' | 'drop', paths: string[]) => void) | undefined;
let old = false;

vi.mock('#lib/api.js', async (importOriginal) => {
	const orig = await importOriginal<typeof import('#lib/api.js')>();
	return {
		...orig,
		api: {
			...orig.api,
			localLs: vi.fn(async (path: string) =>
				path === ''
					? [
							{ name: 'Belgeler', dir: true, size: 0 },
							{ name: 'yerel.txt', dir: false, size: 2048 }
						]
					: []
			),
			fsList: vi.fn(async () => {}),
			fsGet: vi.fn(async () => 'id'),
			sendFilePath: vi.fn(async () => 'id'),
			transferSend: vi.fn(async () => 'id'),
			transferPick: vi.fn(async () => true),
			transferList: vi.fn(async () => ({ old, items: [] })),
			receivedFolder: vi.fn(async () => 'D:\\Alınan')
		},
		onFsEntries: vi.fn(async (cb: typeof fsEntriesCb) => {
			fsEntriesCb = cb;
			return () => {};
		}),
		onTransfer: vi.fn(async (cb: typeof transferCb) => {
			transferCb = cb;
			return () => {};
		}),
		onFileDrop: vi.fn(async (cb: typeof dropCb) => {
			dropCb = cb;
			return () => {};
		})
	};
});

import Files from './Files.svelte';
import { api } from '#lib/api.js';
import type { TransferEvent } from '#lib/api.types.js';
import en from '#lib/i18n/en.json';
import hostEn from '../../../../src-tauri/lang/en.json';

const props = (playId: number) => ({ props: { playId } });

describe('Files panel (session file manager)', () => {
	beforeEach(() => {
		fsEntriesCb = undefined;
		old = false;
		vi.clearAllMocks();
	});

	it('renders the local pane from local_ls and requests the host home listing', async () => {
		render(Files, props(7));
		expect(await screen.findByText('Belgeler')).toBeInTheDocument();
		expect(screen.getByText('yerel.txt')).toBeInTheDocument();
		// size column for the local file
		expect(screen.getByText('2.0 KB')).toBeInTheDocument();
		// the remote pane asked the host for "" (= its HOME) on open
		expect(api.fsList).toHaveBeenCalledWith(7, '');
	});

	it('renders host entries when the fs-entries reply lands and downloads via fsGet', async () => {
		render(Files, props(7));
		await screen.findByText('Belgeler');
		fsEntriesCb?.({
			id: 7,
			path: '',
			entries: [
				{ name: 'Sunum', dir: true, size: 0 },
				{ name: 'rapor.pdf', dir: false, size: 123456 }
			]
		});
		expect(await screen.findByText('rapor.pdf')).toBeInTheDocument();
		await fireEvent.click(screen.getByRole('button', { name: 'İndir: rapor.pdf' }));
		expect(api.fsGet).toHaveBeenCalledWith(7, 'rapor.pdf', false, '');
		// A folder is copied with its button; its row still opens it.
		await fireEvent.click(screen.getByRole('button', { name: 'İndir: Sunum' }));
		expect(api.fsGet).toHaveBeenLastCalledWith(7, 'Sunum', true, '');
	});

	it('says in our language that the host gave no control', async () => {
		// The host sends its English text: both catalogs must hold the same one.
		expect(hostEn['files.noControl']).toBe(en['files.noControl']);
		render(Files, props(7));
		await screen.findByText('Belgeler');
		fsEntriesCb?.({
			id: 7,
			path: '',
			entries: [{ name: hostEn['files.noControl'], dir: false, size: 0, sentinel: true }]
		});
		expect(await screen.findByText('İzin yok: karşı cihaz sana kontrol vermedi')).toBeInTheDocument();
		expect(screen.queryByText('Klasör boş')).not.toBeInTheDocument();
	});

	it('enters a remote directory by clicking its row (fsList with the joined path)', async () => {
		render(Files, props(3));
		await screen.findByText('Belgeler');
		fsEntriesCb?.({ id: 3, path: '', entries: [{ name: 'Sunum', dir: true, size: 0 }] });
		await fireEvent.click(await screen.findByText('Sunum'));
		expect(api.fsList).toHaveBeenLastCalledWith(3, 'Sunum');
	});

	it('ignores fs-entries replies addressed to another play id', async () => {
		render(Files, props(7));
		await screen.findByText('Belgeler');
		fsEntriesCb?.({ id: 99, path: '', entries: [{ name: 'baskasi.txt', dir: false, size: 1 }] });
		// stays in the loading state — no foreign entries shown
		expect(screen.queryByText('baskasi.txt')).not.toBeInTheDocument();
	});

	it('sends a local file with gönder (send_file_path with the HOME-relative path)', async () => {
		render(Files, props(7));
		await screen.findByText('yerel.txt');
		await fireEvent.click(screen.getByRole('button', { name: 'Gönder: yerel.txt' }));
		expect(api.sendFilePath).toHaveBeenCalledWith(7, 'yerel.txt', '');
	});

	it('sends into the open host folder: picked, dropped and from the list', async () => {
		render(Files, props(7));
		await screen.findByText('yerel.txt');
		expect(screen.getByText('Gönderilecek yer: karşı cihazın alınan dosyalar klasörü')).toBeInTheDocument();
		expect(await screen.findByText('Kaydedilecek yer: D:\\Alınan')).toBeInTheDocument();
		fsEntriesCb?.({ id: 7, path: 'Oyunlar', entries: [] });
		expect(await screen.findByText('Gönderilecek yer: Oyunlar')).toBeInTheDocument();
		dropCb?.('over', []);
		expect(await screen.findByText('Göndermek için bırak')).toBeInTheDocument();
		dropCb?.('drop', ['C:\\a', 'C:\\b.txt']);
		expect(api.transferSend).toHaveBeenCalledWith(7, ['C:\\a', 'C:\\b.txt'], 'Oyunlar');
		await fireEvent.click(screen.getByRole('button', { name: 'Klasör gönder…' }));
		expect(api.transferPick).toHaveBeenCalledWith(7, true, 'Oyunlar');
		await fireEvent.click(screen.getByRole('button', { name: 'Gönder: Belgeler' }));
		expect(api.sendFilePath).toHaveBeenLastCalledWith(7, 'Belgeler', 'Oyunlar');
	});

	it('offers an old host single files only, into its received-files folder', async () => {
		old = true;
		render(Files, props(7));
		await screen.findByText('yerel.txt');
		fsEntriesCb?.({ id: 7, path: 'Sunum', entries: [{ name: 'alt', dir: true, size: 0 }] });
		await screen.findByText(/yalnızca tek tek dosya alır/);
		expect(screen.queryByRole('button', { name: 'İndir: alt' })).not.toBeInTheDocument();
		expect(screen.queryByRole('button', { name: 'Klasör gönder…' })).not.toBeInTheDocument();
		await fireEvent.click(screen.getByRole('button', { name: 'Gönder: yerel.txt' }));
		expect(api.sendFilePath).toHaveBeenCalledWith(7, 'yerel.txt', '');
	});

	it('says why an action did not start', async () => {
		vi.mocked(api.transferPick).mockRejectedValueOnce('Oturum yok');
		render(Files, props(7));
		await screen.findByText('yerel.txt');
		await fireEvent.click(screen.getByRole('button', { name: 'Dosya gönder…' }));
		expect(await screen.findByRole('alert')).toHaveTextContent('Oturum yok');
	});
});
