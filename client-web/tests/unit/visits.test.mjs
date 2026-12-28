import assert from 'node:assert/strict';
import test from 'node:test';
import { Visits, VISITS } from '../../web/js/visits.js';

const minute = 60_000;
const route = { host: 'test', relay: 'test' };

function setup(t, end = () => {}) {
  t.mock.timers.enable({ apis: ['Date'], now: 1 });
  const store = new Map();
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
