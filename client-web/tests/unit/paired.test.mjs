import assert from 'node:assert/strict';
import test from 'node:test';
import { PairedTransport, unpairHost } from '../../web/js/paired-transport.js';

test('a failed directory lookup keeps the transport failure eligible for recovery', async () => {
  const lost = { kind: 'client', code: 'connection_lost' };
  const transport = new PairedTransport({ id: 'offline', relay: 'old' }, {
    directory: { async lookupHost() { throw { code: 'unavailable' }; } },
    make: () => ({ async open() { throw lost; } }),
  });
  await assert.rejects(transport.open({ automatic: true }), lost);
});

test('a busy new route survives until the next click and is saved only after Welcome', async () => {
  const entry = { id: 'test', relay: 'old' };
  let lookups = 0, updates = 0;
  const calls = [];
  const vault = { ...entry };
  const settings = {
    directory: { async lookupHost() { lookups++; return { relay: 'new' }; } },
    pairs: { async update(e, changes) {
      Object.assign(vault, changes);
      if (changes.relay) updates++;
    } },
    make: ({ relay }) => ({
      async open({ takeOver }) {
        calls.push([relay, takeOver]);
        if (relay === 'old') throw { kind: 'client', code: 'host_unreachable' };
        if (!takeOver) throw { kind: 'host', code: 'session_busy', holder: 'guest' };
        return {};
      },
    }),
    ready() {},
  };
  const first = new PairedTransport(entry, settings);
  await assert.rejects(first.open({ automatic: true }), { holder: 'guest' });
  assert.equal(vault.relay, 'old');
  assert.equal(vault.candidate.relay, 'new');
  const second = new PairedTransport(structuredClone(vault), { ...settings, takeOverRelay: 'new' });
  await second.open({ automatic: false });
  assert.equal(updates, 0);
  second.connected();
  assert.equal(updates, 1);
  await assert.rejects(second.open({ automatic: true }), { holder: 'guest' });
  assert.deepEqual(calls, [['old', false], ['new', false], ['new', true], ['new', false]]);
  assert.equal(lookups, 1);
});

test('a single takeover click is never replayed after an uncertain failure', async () => {
  const claims = [];
  let queried = false;
  const transport = new PairedTransport({ id: 'other', relay: 'old' }, {
    directory: { async lookupHost() { if (!queried) { queried = true; return { relay: 'new' }; } } },
    pairs: { async update() {} },
    make: () => ({ async open({ takeOver }) {
      claims.push(takeOver);
      throw { kind: 'client', code: 'connection_lost' };
    } }),
    takeOverRelay: 'old',
  });
  await assert.rejects(transport.open({ automatic: false }), { code: 'connection_lost' });
  await assert.rejects(transport.open({ automatic: false }), { code: 'connection_lost' });
  assert.deepEqual(claims, [true, false, false, false]);
});

test('a stale candidate cannot strand a saved relay after both go offline', async () => {
  const entry = { id: 'retry', relay: 'saved' };
  const calls = [];
  let online = false, looked = false;
  const transport = new PairedTransport(entry, {
    pairs: { async update() {} },
    ready() {},
    directory: { async lookupHost() {
      if (looked) return;
      looked = true;
      return { relay: 'stale' };
    } },
    make: ({ relay }) => ({ async open() {
      calls.push(relay);
      if (!online || relay !== 'saved') throw { kind: 'client', code: 'connection_lost' };
      return {};
    } }),
  });
  await assert.rejects(transport.open({ automatic: true }), { code: 'connection_lost' });
  assert.equal(entry.candidate.relay, 'stale');
  online = true;
  await transport.open({ automatic: true });
  transport.connected();
  await Promise.resolve();
  assert.equal(entry.candidate, null);
  assert.deepEqual(calls, ['saved', 'stale', 'stale', 'saved']);
});

test('connect and unpair share a bounded candidate and can fall back within the cooldown', async (t) => {
  t.mock.timers.enable({ apis: ['Date'], now: 1000 });
  const entry = { relay: 'saved', candidate: { relay: 'candidate', until: 301000 } };
  const calls = [];
  const dial = ({ relay }) => {
    const attempt = async () => {
      calls.push(relay);
      if (relay === 'candidate') throw { kind: 'client', code: 'host_timeout' };
    };
    return { open: attempt, unpair: attempt };
  };
  await unpairHost(entry, dial);
  const next = structuredClone(entry);
  const transport = new PairedTransport(next, { make: dial, pairs: { async update() {} }, ready() {} });
  await transport.open({ automatic: true });
  transport.connected();
  await Promise.resolve();
  assert.equal(next.candidate, null);
  t.mock.timers.tick(300000);
  await unpairHost(entry, dial);
  assert.deepEqual(calls, ['candidate', 'saved', 'candidate', 'saved', 'saved']);
});

test('a failed lookup reservation does not turn a network loss into a storage refusal', async () => {
  const lost = { kind: 'client', code: 'connection_lost' };
  const transport = new PairedTransport({ relay: 'saved' }, {
    pairs: { async reserveLookup() { throw { code: 'pair_storage' }; } },
    directory: { lookupHost: (_, reserve) => reserve() },
    make: () => ({ async open() { throw lost; } }),
  });
  await assert.rejects(transport.open({ automatic: true }), lost);
});

for (const action of ['reconnect', 'take over', 'unpair']) {
  test(action + ' uses the new relay when both routes failed after a busy reply', async (t) => {
    t.mock.timers.enable({ apis: ['Date'], now: 1000 });
    const vault = { relay: 'old' };
    const calls = [];
    let state = 'busy', lookups = 0;
    const make = ({ relay }) => {
      const attempt = async ({ takeOver = false } = {}) => {
        calls.push([relay, takeOver]);
        if (relay === 'old' || state === 'offline') throw { kind: 'client', code: 'connection_lost' };
        if (state === 'busy') throw { kind: 'host', code: 'session_busy', holder: 'guest' };
        return {};
      };
      return { open: attempt, unpair: attempt };
    };
    const tab = (takeOverRelay) => new PairedTransport(structuredClone(vault), {
      make, takeOverRelay, ready() {},
      pairs: { async update(entry, changes) { Object.assign(vault, changes); } },
      directory: { async lookupHost() { lookups++; return { relay: 'new' }; } },
    });
    await assert.rejects(tab().open({ automatic: true }), { holder: 'guest' });
    state = 'offline';
    await assert.rejects(tab().open({ automatic: true }), { code: 'connection_lost' });
    t.mock.timers.tick(30_000);
    assert.deepEqual(calls.map(([relay]) => relay), ['old', 'new', 'new', 'old']);
    assert.equal(vault.relay, 'old');
    assert.equal(vault.candidate.relay, 'new');
    state = 'online';
    if (action === 'unpair') {
      await unpairHost(structuredClone(vault), make);
    } else {
      const next = tab(action === 'take over' ? 'new' : undefined);
      await next.open({ automatic: action === 'reconnect' });
      assert.equal(vault.relay, 'old');
      next.connected();
      assert.equal(vault.relay, 'new');
      assert.equal(vault.candidate, null);
      await next.open({ automatic: true });
    }
    assert.equal(calls.at(-1)[0], 'new');
    assert.equal(calls.filter(([, take]) => take).length, action === 'take over' ? 1 : 0);
    assert.equal(lookups, 1);
  });
}

test('a stale candidate cannot consume a takeover approved on the saved relay', async () => {
  const entry = { relay: 'saved', candidate: { relay: 'stale', until: Date.now() + 300000 } };
  const calls = [];
  const make = ({ relay }) => ({ async open({ takeOver }) {
    calls.push([relay, takeOver]);
    if (relay === 'stale') throw { kind: 'client', code: 'host_unreachable' };
    if (!takeOver) throw { kind: 'host', code: 'session_busy', holder: 'guest' };
  } });
  await assert.rejects(new PairedTransport(entry, { make }).open({ automatic: false }), { busyRelay: 'saved' });
  const retry = new PairedTransport(entry, { make, takeOverRelay: 'saved' });
  await retry.open({ automatic: false });
  assert.deepEqual(calls, [['stale', false], ['saved', false], ['saved', true]]);
});

for (const change of ['expired', 'disconnected']) {
  test('fresh approval is required on the fallback relay after the candidate ' + change, async (t) => {
    t.mock.timers.enable({ apis: ['Date'], now: 1000 });
    const entry = { relay: 'saved', candidate: { relay: 'new', until: 301000 } };
    const calls = [];
    const make = ({ relay }) => ({ async open({ takeOver }) {
      calls.push([relay, takeOver]);
      if (takeOver && relay === 'new') throw { kind: 'client', code: 'host_timeout' };
      if (!takeOver) throw { kind: 'host', code: 'session_busy', holder: 'guest' };
    } });
    const click = (takeOverRelay) => new PairedTransport(entry, { make, takeOverRelay }).open({ automatic: false });
    await assert.rejects(click(), { busyRelay: 'new' });
    if (change === 'expired') t.mock.timers.tick(300000);
    await assert.rejects(click('new'), { busyRelay: 'saved' });
    await click('saved');
    const expected = [['new', false]];
    if (change === 'disconnected') expected.push(['new', true]);
    assert.deepEqual(calls, [...expected, ['saved', false], ['saved', true]]);
  });
}
