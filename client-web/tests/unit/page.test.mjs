import assert from 'node:assert/strict';
import { readdir, readFile } from 'node:fs/promises';
import test from 'node:test';
import { all, pick, setLanguage, t } from '../../web/js/i18n.js';
import { retryDelay } from '../../web/js/reconnect.js';
import { h264Codec } from '../../web/js/video.js';

const web = new URL('../../web/', import.meta.url);

test('languages are chosen like in the native clients', () => {
  for (const [tags, language] of [
    [['zh-CN'], 'zh-Hans'], [['zh-TW'], 'zh-Hant'], [['zh-HK'], 'zh-Hant'], [['zh-Hans-HK'], 'zh-Hans'],
    [['zh-Hant-CN'], 'zh-Hant'], [['fr-FR', 'zh-MO'], 'zh-Hant'], [['de'], 'en'], [['zh'], 'zh-Hans'], [['en-GB', 'zh'], 'en'],
  ]) assert.equal(pick(tags), language, tags.join());
});

test('every text exists in three languages with the same values', () => {
  const values = (text) => (text.match(/\{\w+\}/g) ?? []).sort().join();
  for (const [key, texts] of Object.entries(all)) {
    assert.equal(texts.length, 3, key);
    for (const text of texts) {
      assert.ok(text.trim(), key);
      assert.equal(values(text), values(texts[0]), key);
      assert.ok(!/iroh|wasm|webassembly|opaque|webrtc|datachannel/i.test(text), key);
    }
  }
  setLanguage('zh-Hant');
  assert.equal(t('connect'), '連線');
  setLanguage('en');
});

test('every text that the page names exists, and none is left over', async () => {
  const files = (await readdir(new URL('js/', web))).filter((f) => f.endsWith('.js') && f !== 'i18n.js');
  const source = (await Promise.all(files.map((f) => readFile(new URL(`js/${f}`, web), 'utf8')))).join('\n');
  const html = await readFile(new URL('index.html', web), 'utf8');
  for (const [, key] of html.matchAll(/data-t(?:-label)?="(\w+)"/g)) assert.ok(key in all, key);
  for (const [, key] of source.matchAll(/\bt\('(\w+)'/g)) assert.ok(key in all, key);
  for (const key of Object.keys(all)) {
    if (!key.startsWith('e_')) assert.ok(source.includes(`'${key}'`) || html.includes(`"${key}"`), `unused: ${key}`);
  }
});

test('the page loads nothing from elsewhere', async () => {
  const html = await readFile(new URL('index.html', web), 'utf8');
  assert.match(html, /default-src 'none'/);
  assert.doesNotMatch(html, /unsafe-inline|(?<!wasm-)unsafe-eval|style="|\son\w+="|(src|href)="(https?:)?\/\//);
});

test('a lost session is retried, a refused one is not', () => {
  const lost = { kind: 'client', code: 'connection_lost' };
  const at = (attempt, elapsed = 0, access = 'legacy') => retryDelay(lost, { access, attempt, elapsed, resuming: true });
  assert.deepEqual([1, 2, 3, 4, 5, 9].map((n) => at(n)), [500, 1000, 2000, 3000, 3000, 3000]);
  assert.equal(at(3, 179_000), 1000);
  assert.equal(at(3, 180_000), null);
  assert.equal(at(3, 180_000, 'guest'), 2000);
  assert.equal(at(3, 300_000, 'guest'), null);
  assert.equal(retryDelay(lost, { attempt: 1, elapsed: 0, resuming: false }), null);
  for (const error of [{ kind: 'host', code: 'unauthorized' }, { kind: 'client', code: 'key_spent' }]) {
    assert.equal(retryDelay(error, { attempt: 1, elapsed: 0, resuming: true }), null);
  }
  assert.equal(at(12, 600_000, 'paired'), 3000);
  for (const access of ['legacy', 'guest', 'paired']) {
    const busy = { kind: 'host', code: 'session_busy' };
    const state = { access, attempt: 1, elapsed: 20_000, automatic: true, busyElapsed: 0 };
    for (const busyElapsed of [0, 1000, 2000, 11_000]) {
      assert.equal(retryDelay(busy, { ...state, busyElapsed }), 1000);
    }
    assert.equal(retryDelay(busy, { ...state, busyElapsed: 12_000 }), null);
    assert.equal(retryDelay(busy, { ...state, automatic: false }), null);
    assert.equal(retryDelay({ kind: 'host', code: 'control_disabled' }, { ...state, resuming: true }), null);
    assert.equal(retryDelay({ ...busy, holder: 'guest' }, state), null);
    assert.equal(retryDelay({ ...busy, message: 'taken_over' }, state), null);
  }
});

test('the decoder is set up for the profile that the Host sends', () => {
  const key = Uint8Array.from([0, 0, 0, 1, 9, 0xf0, 0, 0, 1, 0x67, 0x64, 0, 0x2a, 1, 0, 0, 1, 0x65]);
  assert.equal(h264Codec(key), 'avc1.64002a');
  assert.equal(h264Codec(Uint8Array.from([0, 0, 1, 0x65, 1, 2, 3, 4])), null);
});
