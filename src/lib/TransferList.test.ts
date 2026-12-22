import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import type { Transfer, TransferEvent } from '#lib/api.types.js';

let cb: ((e: TransferEvent) => void) | undefined;
let listed: Transfer[] = [];

vi.mock('#lib/api.js', async (importOriginal) => {
	const orig = await importOriginal<typeof import('#lib/api.js')>();
	return {
		...orig,
		api: {
			...orig.api,
			transferList: vi.fn(async () => ({ old: false, items: listed })),
			transferAction: vi.fn(async () => {})
		},
		onTransfer: vi.fn(async (f: typeof cb) => {
			cb = f;
			return () => {};
		})
	};
});

import TransferList from './TransferList.svelte';
import { api } from '#lib/api.js';
import en from './i18n/en.json';

const item = (x: Partial<Transfer>): Transfer => ({
	id: 'a', peer: 'k', outgoing: true, name: 'Oyun', state: 'running', question: null, files: 5, bytes: 1024 * 1024 * 512,
	files_total: 20, bytes_total: 1024 * 1024 * 1024, bytes_per_s: 1024 * 1024 * 20, current: 'Oyun/a.pak',
	problems: [], problem_count: 0, links: 0, path: null, confirmed: true, ...x
});

describe('TransferList', () => {
	beforeEach(() => {
		listed = [];
		vi.clearAllMocks();
	});

	it('shows how far a copy is and pauses, continues and cancels it', async () => {
		listed = [item({})];
		render(TransferList, { props: { side: 'play', session: 4 } });
		expect(await screen.findByRole('progressbar', { name: 'Oyun' })).toHaveAttribute('aria-valuenow', '50');
		expect(screen.getByText('20 MB/s')).toBeInTheDocument();
		expect(screen.getByText('512 MB / 1 GB · 5 / 20 dosya')).toBeInTheDocument();
		await fireEvent.click(screen.getByRole('button', { name: 'Duraklat: Oyun' }));
		expect(api.transferAction).toHaveBeenLastCalledWith('play', 4, 'a', 'pause');

		cb?.({ side: 'play', sessions: [4], item: item({ state: 'paused', reason: 'paused' }) });
		await fireEvent.click(await screen.findByRole('button', { name: 'Devam et: Oyun' }));
		expect(api.transferAction).toHaveBeenLastCalledWith('play', 4, 'a', 'resume');
		await fireEvent.click(screen.getByRole('button', { name: 'İptal et: Oyun' }));
		expect(api.transferAction).toHaveBeenLastCalledWith('play', 4, 'a', 'cancel');
	});

	it('takes only what belongs to its session', async () => {
		render(TransferList, { props: { side: 'host', session: 4 } });
		await waitFor(() => expect(cb).toBeDefined());
		cb?.({ side: 'play', sessions: [4], item: item({ name: 'yanlis taraf' }) });
		cb?.({ side: 'host', sessions: [5], item: item({ name: 'baska cihaz' }) });
		cb?.({ side: 'host', sessions: [3, 4], item: item({ name: 'bizim' }) });
		expect(await screen.findByText('bizim')).toBeInTheDocument();
		expect(screen.queryByText('yanlis taraf')).not.toBeInTheDocument();
		expect(screen.queryByText('baska cihaz')).not.toBeInTheDocument();
	});

	it('names the files that were left out and why', async () => {
		listed = [
			item({
				state: 'done', outgoing: false, path: 'D:\\Oyun', problem_count: 3, links: 2,
				problems: [{ path: 'Oyun/con.txt', reason: 'bad_name' }, { path: 'Oyun/x', reason: 'from_the_future' }]
			})
		];
		render(TransferList, { props: { side: 'play', session: 4 } });
		await fireEvent.click(await screen.findByRole('button', { name: 'Kopyalanmayan: 3' }));
		expect(screen.getByText('Oyun/con.txt')).toBeInTheDocument();
		expect(screen.getByText('hedef bu adı kaydedemiyor')).toBeInTheDocument();
		expect(screen.getByText('Kopyalanamadı')).toBeInTheDocument();
		expect(screen.getByText('ve 1 tane daha')).toBeInTheDocument();
		expect(screen.getByText('Atlanan sembolik bağlantı: 2')).toBeInTheDocument();
		await fireEvent.click(screen.getByRole('button', { name: 'Klasörde göster: Oyun' }));
		expect(api.transferAction).toHaveBeenLastCalledWith('play', 4, 'a', 'show');
		await fireEvent.click(screen.getByRole('button', { name: 'Listeden kaldır: Oyun' }));
		expect(screen.queryByText('Oyun')).not.toBeInTheDocument();
	});

	it('asks what to do about a folder that exists, and says what updating does', async () => {
		const question = { folders: ['Oyun', 'Mods'], answer_here: true };
		listed = [item({ id: 'q', state: 'waiting', question, name: 'Oyun (+1)' }), item({ id: 'later', name: 'son.zip' })];
		render(TransferList, { props: { side: 'play', session: 4 } });
		const ask = await screen.findByRole('group', { name: 'Ne yapılacağını seç: Oyun (+1)' });
		expect(ask).toHaveTextContent('Karşı cihazda zaten var: Oyun, Mods');
		expect(ask).toHaveTextContent('oradaki daha yeni olsa bile (örneğin oyun kaydı). Hiçbir şeyi silmez');
		// It stands above newer copies, and the usual buttons are not beside its answers.
		expect(screen.getAllByRole('listitem')[0]).toContainElement(ask);
		expect(screen.queryByRole('button', { name: 'Duraklat: Oyun (+1)' })).not.toBeInTheDocument();
		for (const [name, action] of [['Klasörü güncelle', 'update'], ['Yeni kopya oluştur', 'newcopy'], ['İptal et', 'cancel']]) {
			await fireEvent.click(screen.getByRole('button', { name }));
			expect(api.transferAction).toHaveBeenLastCalledWith('play', 4, 'q', action);
		}
		cb?.({ side: 'play', sessions: [4], item: item({ id: 'q', name: 'Oyun (+1)' }) });
		await waitFor(() => expect(screen.queryByRole('group')).not.toBeInTheDocument());
	});

	it('names this device for a folder that is fetched', async () => {
		listed = [item({ outgoing: false, state: 'waiting', question: { folders: ['Oyun'], answer_here: true } })];
		render(TransferList, { props: { side: 'play', session: 4 } });
		expect(await screen.findByText('Bu cihazda zaten var: Oyun')).toBeInTheDocument();
	});

	it('only tells the side that is not asked', async () => {
		listed = [item({ outgoing: false, state: 'waiting', question: { folders: ['Oyun'], answer_here: false } })];
		render(TransferList, { props: { side: 'host', session: 4 } });
		expect(await screen.findByText('Karşı cihazdan yanıt bekleniyor')).toBeInTheDocument();
		expect(screen.queryByRole('group')).not.toBeInTheDocument();
		await fireEvent.click(screen.getByRole('button', { name: 'İptal et: Oyun' }));
		expect(api.transferAction).toHaveBeenLastCalledWith('host', 4, 'a', 'cancel');
		expect(screen.queryByRole('button', { name: 'Duraklat: Oyun' })).not.toBeInTheDocument();
	});

	it('says what kept an existing file from being replaced', async () => {
		listed = [
			item({
				state: 'done', problem_count: 2,
				problems: [
					{ path: 'Oyun/oyun.exe', reason: 'disk_error', obstacle: 'in_use' },
					{ path: 'Oyun/x', reason: 'disk_error', obstacle: 'from_the_future' }
				]
			})
		];
		render(TransferList, { props: { side: 'play', session: 4 } });
		await fireEvent.click(await screen.findByRole('button', { name: 'Kopyalanmayan: 2' }));
		expect(screen.getByText(/Var olan dosya kullanımda/)).toBeInTheDocument();
		expect(screen.getByText('Var olan dosya değiştirilemedi')).toBeInTheDocument();
	});

	it('does not claim that a file reached an old Pulsar', async () => {
		listed = [item({ state: 'done', confirmed: false })];
		render(TransferList, { props: { side: 'play', session: 4 } });
		expect(await screen.findByText(/ulaştığını doğrulayamıyor/)).toBeInTheDocument();
	});

	it('has a text for every reason the core gives', () => {
		const ids = [
			'cancelled', 'paused', 'disconnected', 'no_control', 'no_space', 'refused', 'busy', 'disk_error', 'not_found',
			'corrupt', 'peer_too_old', 'incomplete', 'protocol', 'unreadable', 'changed', 'bad_name', 'read_only',
			'no_folder', 'no_drive', 'relay_limit', 'source_lost', 'other'
		];
		for (const id of ids) expect(en).toHaveProperty([`xfer.r.${id}`]);
		for (const id of ['in_the_way', 'read_only', 'in_use', 'other']) expect(en).toHaveProperty([`xfer.o.${id}`]);
	});
});
