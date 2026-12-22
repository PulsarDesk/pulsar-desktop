import { describe, it, expect, beforeEach, beforeAll } from 'vitest';
import en from './i18n/en.json';
import tr from './i18n/tr.json';
import ru from './i18n/ru.json';
import kk from './i18n/kk.json';
import zh from './i18n/zh.json';
import { t, i18n, setLang, cycleLang, LANGS, loadLang, i18nReady, detect } from './i18n.svelte';

describe('i18n', () => {
	// Dictionaries load lazily (per-language JSON chunks). Preload every language the
	// assertions touch so the synchronous `t()` calls below see them.
	beforeAll(async () => {
		await i18nReady;
		await Promise.all(LANGS.map((l) => loadLang(l.value)));
	});
	beforeEach(() => setLang('tr'));

	it('resolves keys in the active language', () => {
		setLang('tr');
		expect(t('nav.settings')).toBe('Ayarlar');
		setLang('en');
		expect(t('nav.settings')).toBe('Settings');
	});

	it('interpolates {placeholders}', () => {
		setLang('en');
		expect(t('activity.connected', { peer: '123 456 789' })).toBe('123 456 789 connected');
		expect(t('devices.minAgo', { n: 5 })).toBe('5 min ago');
	});

	it('returns the raw key when the string is unknown', () => {
		expect(t('does.not.exist')).toBe('does.not.exist');
	});

	it('offers Turkish, English, Russian, Kazakh and Simplified Chinese', () => {
		expect(LANGS.map((l) => l.value).sort()).toEqual(['en', 'kk', 'ru', 'tr', 'zh']);
	});

	it('persists the choice and cycles through all languages via cycleLang', () => {
		setLang('tr');
		expect(i18n.lang).toBe('tr');
		expect(localStorage.getItem('pulsar.lang.v1')).toBe('tr');
		cycleLang();
		expect(i18n.lang).toBe('en');
		cycleLang();
		expect(i18n.lang).toBe('ru');
		cycleLang();
		expect(i18n.lang).toBe('kk');
		cycleLang();
		expect(i18n.lang).toBe('zh');
		cycleLang();
		expect(i18n.lang).toBe('tr');
	});

	it('detects Simplified Chinese and respects language preference order', () => {
		for (const code of ['zh', 'zh-CN', 'zh-Hans', 'zh-Hans-SG', 'zh_SG']) {
			expect(detect([code])).toBe('zh');
		}
		expect(detect(['en-US', 'zh-CN'])).toBe('en');
		expect(detect(['zh-Hant-TW', 'ru'])).toBe('ru');
	});

	it('loads the Chinese catalog and interpolates placeholders', () => {
		setLang('zh');
		expect(t('nav.settings')).toBe('设置');
		expect(t('devices.minAgo', { n: 5 })).toBe('5 分钟前');
	});

	it('has every text, with the same placeholders, in all languages', () => {
		const holes = (s: string) => (s.match(/\{\w+\}/g) ?? []).sort().join();
		for (const [lang, d] of Object.entries({ tr, ru, kk, zh } as Record<string, Record<string, string>>)) {
			expect(Object.keys(d).sort(), lang).toEqual(Object.keys(en).sort());
			for (const [k, s] of Object.entries(en)) expect(holes(d[k]), `${lang} ${k}`).toBe(holes(s));
		}
	});

	it('says that received files can be replaced by an update', () => {
		const update = { en: 'update', tr: 'güncelle', ru: 'обновлени', kk: 'жаңарту', zh: '更新' };
		for (const [lang, d] of Object.entries({ en, tr, ru, kk, zh } as Record<string, Record<string, string>>)) {
			const word = update[lang as keyof typeof update];
			expect(d['settings.receivedFolderDesc'].toLowerCase(), lang).toContain(word);
		}
	});

	it('defaults a new install to English unless the OS language is shipped', () => {
		expect(detect(['de-DE', 'fr-FR'])).toBe('en');
		expect(detect([])).toBe('en');
		expect(detect(['tr-TR'])).toBe('tr');
		expect(detect(['de-DE', 'tr'])).toBe('tr');
	});
});
