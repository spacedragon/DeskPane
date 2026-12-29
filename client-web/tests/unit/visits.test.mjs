import assert from 'node:assert/strict';
import test from 'node:test';
import { Visits, VISITS } from '../../web/js/visits.js';

const minute = 60_000;
const route = { host: 'test', relay: 'test' };

function setup(t, end = () => {}) {
  t.mock.timers.enable({ apis: ['Date'], now: 1 });
  const store = new Map();
  Object.defineProperty(globalThis, 'localStorage', { configurable: true, value: {
    getItem(key) { return this[key] ?? null; },
    setItem(key, value) { this[key] = value; },
    removeItem(key) { delete this[key]; },
  } });
  Object.defineProperty(globalThis, 'sessionStorage', { configurable: true, value: {
    getItem: (key) => store.get(key),
    setItem: (key, value) => store.set(key, value),
    removeItem: (key) => store.delete(key),
  } });
  Object.defineProperty(navigator, 'locks', { configurable: true, value: {
    request: (id, options, run) => run({ name: id }),
  } });
  let serial = 0;
  const visits = new Visits((entry) => {
    const id = entry.id ?? String(++serial);
    return {
      public_key: () => id,
      end_visit: () => end(entry),
      async exchange(number, action, attempt, save) {
        await save(attempt ?? id, 'test', 'temporary');
        const pending = JSON.parse(store.get(VISITS)).find((item) => item.id === id);
        assert.ok(pending.pending && !pending.token && !pending.name);
        if (action !== 'success') throw { code: action };
        return JSON.stringify({ token: 'test', name: 'Test' });
      },
    };
  });
  return visits;
}

test('repeated five-minute gaps are allowed and a live desktop has no cumulative deadline', async (t) => {
  const visits = setup(t);
  const entry = await visits.admit(route, 'test', 'success');
  for (let i = 0; i < 10; i++) {
    visits.update(entry, { until: null });
    t.mock.timers.tick(12 * 60 * minute);
    visits.prune();
    assert.ok(visits.confirmed);
    visits.disconnected(entry, 'taken_over');
    t.mock.timers.tick(5 * minute - 1000);
    visits.disconnected(entry, 'busy');
    t.mock.timers.tick(1000);
    assert.ok(!visits.expired(entry));
  }
  t.mock.timers.tick(1000);
  visits.prune();
  assert.ok(!visits.confirmed && !sessionStorage.getItem(VISITS));
});

test('pending attempts expire separately, without deleting an earlier visit', async (t) => {
  const visits = setup(t);
  const live = await visits.admit(route, 'test', 'success');
  visits.update(live, { until: null });
  const lose = () => assert.rejects(visits.admit(route, 'test', 'connection_lost'), { code: 'connection_lost' });
  await lose();
  const first = visits.pending;
  await lose();
  await assert.rejects(visits.admit(route, '', 'finish_refused', visits.pending), { code: 'finish_refused' });
  assert.ok(visits.pending === first);
  t.mock.timers.tick(14 * minute);
  await lose();
  const last = visits.pending;
  t.mock.timers.tick(minute);
  visits.prune();
  assert.equal(JSON.parse(sessionStorage.getItem(VISITS)).length, 2);
  assert.ok(visits.pending === last && visits.confirmed === live);
  await assert.rejects(visits.admit(route, '', 'retry_unknown', last), { code: 'retry_unknown' });
  assert.ok(!visits.pending && visits.confirmed === live);
});

test('lost storage cannot leave an automatic reconnect or prevent ending the visit', async (t) => {
  const visits = setup(t);
  const entry = await visits.admit(route, 'test', 'success');
  visits.update(entry, { until: null });
  sessionStorage.setItem = () => { throw new Error(); };
  visits.disconnected(entry, 'taken_over');
  assert.ok(!sessionStorage.getItem(VISITS));
  assert.equal(visits.confirmed.reason, 'taken_over');
  visits.remove(entry);
  assert.ok(!visits.confirmed);
});


for (const offline of [false, true]) {
  test('saving the other visit clears the storage warning with the ended Host ' + (offline ? 'offline' : 'online'), async (t) => {
    const visits = setup(t, () => { if (offline) throw Error(); });
    const keep = await visits.admit(route, '', 'success');
    const ended = await visits.admit({ ...route, host: 'other' }, '', 'success');
    ended.name = 'Original Host';
    const save = sessionStorage.setItem;
    sessionStorage.setItem = () => { throw Error('quota'); };
    await visits.end(ended);
    assert.equal(sessionStorage.getItem(VISITS), undefined);
    assert.equal(visits.endWarning.local, 'end_cleared');
    assert.equal(visits.endWarning.result, offline ? 'end_offline' : 'end_sent');
    assert.throws(() => visits.update(keep, { until: null }), { code: 'storage' });
    assert.equal(visits.endWarning.local, 'end_cleared');
    sessionStorage.setItem = save;
    visits.update(keep, { until: null });
    assert.deepEqual(JSON.parse(sessionStorage.getItem(VISITS)).map((v) => v.id), [keep.id]);
    assert.deepEqual(visits.endWarning, offline ? { name: 'Original Host', result: 'end_offline' } : null);
  });
}

test('only a saved replacement retires a previous guest and notification failure is harmless', async (t) => {
  const ended = [];
  const visits = setup(t, (entry) => { ended.push(entry.id); throw Error(); });
  const first = await visits.admit(route, '', 'success');
  const other = await visits.admit({ ...route, host: 'other' }, '', 'success');
  const save = sessionStorage.setItem;
  sessionStorage.setItem = (key, value) => {
    if (JSON.parse(value)[0].token) throw Error();
    save(key, value);
  };
  await assert.rejects(visits.admit(route, '', 'success'), { code: 'storage' });
  const pending = visits.pending;
  assert.ok(pending && visits.available.includes(first));
  assert.deepEqual(ended, []);
  sessionStorage.setItem = save;
  const next = await visits.admit(route, '', 'success');
  assert.deepEqual(ended, [first.id]);
  assert.ok(visits.pending === pending);
  assert.deepEqual(visits.available.map((v) => v.id), [next.id, other.id]);
});

test('only random IDs and recovery state are shared, and stale metadata is pruned', async (t) => {
  const visits = setup(t);
  const entry = await visits.admit(route, '', 'success');
  const name = 'deskpane.recovery.v1.' + entry.visit;
  const read = () => JSON.parse(localStorage.getItem(name));
  assert.match(entry.visit, /^[a-f0-9-]{36}$/);
  const first = read().round;
  visits.update(entry, { until: null, reason: null, busySince: null });
  assert.notEqual(read().round, first);
  visits.disconnected(entry, 'busy', Date.now());
  assert.deepEqual(read(), { round: entry.round, busySince: 1, stopped: false, expires: entry.until });
  assert.equal(visits.automatic, entry);
  visits.disconnected(entry, 'busy');
  assert.equal(read().stopped, true);
  assert.equal(visits.automatic, null);
  visits.remove(entry);
  assert.equal(read(), null);
  localStorage.setItem(name, JSON.stringify({ expires: 0 }));
  localStorage.setItem('unrelated', 'keep');
  await visits.restore();
  assert.equal(read(), null);
  assert.equal(localStorage.getItem('unrelated'), 'keep');
});

test('missing, unreadable and mismatched recovery records require a manual click', async (t) => {
  const visits = setup(t);
  for (const invalid of ['missing', 'broken', 'stale']) {
    const entry = await visits.admit(route, '', 'success');
    const key = 'deskpane.recovery.v1.' + entry.visit;
    const state = JSON.parse(localStorage.getItem(key));
    if (invalid === 'missing') localStorage.removeItem(key);
    if (invalid === 'broken') localStorage.setItem(key, '{');
    if (invalid === 'stale') localStorage.setItem(key, JSON.stringify({ ...state, round: 'old' }));
    await visits.restore();
    assert.equal(visits.automatic, null);
    assert.ok(visits.confirmed);
    visits.remove(visits.confirmed);
  }
});
