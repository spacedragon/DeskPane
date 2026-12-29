import assert from 'node:assert/strict';
import test from 'node:test';
import { Directory } from '../../web/js/directory.js';

test('only the documented responses identify a missing number or a rate limit', async (t) => {
  t.mock.timers.enable({ apis: ['Date'], now: 1 });
  t.mock.method(performance, 'now', () => Date.now());
  globalThis.document = { querySelector: () => ({ content: 'http://localhost' }) };
  Object.defineProperty(navigator, 'onLine', { configurable: true, value: true });
  let calls = 0, answer;
  t.mock.method(globalThis, 'fetch', async (url, options) => {
    calls++;
    assert.equal(url.href, 'http://localhost/v1/numbers/482913053');
    assert.equal(options.credentials, 'omit');
    assert.equal(options.redirect, 'error');
    assert.equal(options.referrerPolicy, 'no-referrer');
    if (!answer) throw new TypeError();
    return answer.clone();
  });
  const dir = new Directory((record) => {
    if (record !== 'valid') throw new Error();
    return { host: 'test' };
  });
  const lookup = () => dir.lookup('482913053');
  const reject = async (code, seconds) => {
    const before = calls;
    await assert.rejects(lookup, { code });
    t.mock.timers.tick(seconds * 1000 - 1);
    await assert.rejects(lookup, { code });
    assert.equal(calls, before + 1);
    t.mock.timers.tick(1);
  };
  for (const seconds of [15, 30, 60, 120, 240, 480, 960, 1920, 3600, 3600]) {
    await reject('unavailable', seconds);
  }
  answer = Response.json({ record: 'valid' });
  assert.deepEqual(await lookup(), { host: 'test' });
  dir.forget();
  answer = new Response('error code: 1015', { status: 429 });
  await reject('unavailable', 15);
  answer = Response.json({ error_code: 1015 }, { status: 429, headers: { 'Retry-After': '7' } });
  await reject('unavailable', 7);
  answer = Response.json({ error: 'limited' }, { status: 429, headers: { 'Retry-After': '63' } });
  await reject('limited', 63);
  answer = Response.json({ error: 'limited' }, { status: 429, headers: { 'Retry-After': '86401' } });
  await reject('limited', 86401);
  answer = Response.json({ error: 'not_found' }, { status: 503 });
  await reject('unavailable', 15);
  answer = Response.json({ error: 'not_found' }, { status: 404 });
  await assert.rejects(lookup, { code: 'not_found' });
  answer = Response.json({ record: 'bad' });
  await reject('unavailable', 15);
  const valid = JSON.stringify({ record: 'valid' });
  answer = new Response(valid.padEnd(4097), { headers: { 'Content-Length': '10' } });
  await reject('unavailable', 30);
  answer = new Response(valid.padEnd(4096));
  assert.deepEqual(await lookup(), { host: 'test' });
  const before = calls;
  await lookup();
  assert.equal(calls, before);
  dir.forget();
  await lookup();
  assert.equal(calls, before + 1);
  Object.defineProperty(navigator, 'onLine', { value: false });
  dir.forget();
  // A stale offline signal must not suppress a working directory.
  assert.deepEqual(await lookup(), { host: 'test' });
  dir.forget();
  answer = undefined;
  await assert.rejects(lookup, { code: 'network_unavailable' });
});

test('a paired lookup coalesces callers and rejects another public key', async (t) => {
  globalThis.document = { querySelector: () => ({ content: 'http://localhost' }) };
  const host = 'a'.repeat(64);
  const route = { host, relay: 'local' };
  const directory = new Directory(() => route);
  let calls = 0;
  t.mock.method(globalThis, 'fetch', async (url) => {
    assert.equal(url.pathname, '/v1/keys/' + host);
    calls++;
    return Response.json({ record: 'test' });
  });
  const lookup = () => directory.lookupHost(host, async () => true);
  assert.deepEqual(await Promise.all([lookup(), lookup()]), [route, route]);
  assert.equal(calls, 1);
  assert.equal(await directory.lookupHost(host, async () => false), undefined);
  assert.equal(calls, 1);
  route.host = 'b'.repeat(64);
  assert.equal(await lookup(), undefined);
});

test('a cooldown protects overlapping lookups and a pending reservation', async (t) => {
  t.mock.timers.enable({ apis: ['Date'], now: 1 });
  t.mock.method(performance, 'now', () => Date.now());
  globalThis.document = { querySelector: () => ({ content: 'http://localhost' }) };
  const dir = new Directory();
  const pending = [];
  t.mock.method(globalThis, 'fetch', () => new Promise((resolve) => pending.push(resolve)));
  const limit = (seconds) => Response.json({ error: 'limited' }, {
    status: 429, headers: { 'Retry-After': String(seconds) },
  });
  let resume;
  const paired = dir.lookupHost('a'.repeat(64), () => new Promise((resolve) => { resume = resolve; }));
  const first = dir.lookup('482913053');
  const second = dir.lookup('482913054');
  pending[1](limit(90));
  await assert.rejects(second, { code: 'limited' });
  pending[0](limit(10));
  await assert.rejects(first, { code: 'limited' });
  t.mock.timers.tick(10_000);
  assert.equal(dir.waitSeconds, 80);
  resume(true);
  await Promise.resolve();
  assert.equal(pending.length, 2);
  assert.equal(await paired, undefined);
});

test('wall clock adjustments cannot end or prolong a directory wait', async (t) => {
  globalThis.document = { querySelector: () => ({ content: 'http://localhost' }) };
  let mono = 1000, wall = 1_000_000;
  t.mock.method(performance, 'now', () => mono);
  t.mock.method(Date, 'now', () => wall);
  const fetch = t.mock.method(globalThis, 'fetch', async () =>
    Response.json({ error: 'limited' }, { status: 429, headers: { 'Retry-After': '60' } }));
  const dir = new Directory();
  const lookup = () => dir.lookup('482913053');
  await assert.rejects(lookup, { code: 'limited' });
  wall += 120_000;
  mono += 10_000;
  assert.equal(dir.waitSeconds, 50);
  await assert.rejects(lookup, { code: 'limited' });
  assert.equal(fetch.mock.callCount(), 1);
  wall -= 240_000;
  mono += 50_000;
  assert.equal(dir.waitSeconds, 0);
  await assert.rejects(lookup, { code: 'limited' });
  assert.equal(fetch.mock.callCount(), 2);
});

test('a fractional clock keeps the full deadline without displaying an extra second', async (t) => {
  globalThis.document = { querySelector: () => ({ content: 'http://localhost' }) };
  let now = 4500.4;
  t.mock.method(performance, 'now', () => now);
  const fetch = t.mock.method(globalThis, 'fetch', async () =>
    Response.json({ error: 'limited' }, { status: 429, headers: { 'Retry-After': '3661' } }));
  const dir = new Directory();
  const lookup = () => assert.rejects(dir.lookup('482913053'), { code: 'limited' });
  await lookup();
  assert.equal(dir.waitSeconds, 3661);
  now += 3660999;
  assert.equal(dir.waitSeconds, 1);
  now += 1;
  await lookup();
  assert.equal(fetch.mock.callCount(), 2);
  assert.equal(dir.waitSeconds, 3661);
  const deadline = now + 3661000;
  now += 1000;
  assert.equal(dir.waitSeconds, 3660);
  now = deadline - 0.000001;
  assert.equal(dir.waitSeconds, 1);
  await lookup();
  assert.equal(fetch.mock.callCount(), 2);
  now = deadline;
  await lookup();
  assert.equal(fetch.mock.callCount(), 3);
});
