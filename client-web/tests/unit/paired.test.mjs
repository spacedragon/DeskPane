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
  const first = new PairedTransport(entry, { ...settings, takeOver: false });
  await assert.rejects(first.open({ automatic: true }), { holder: 'guest' });
  assert.equal(vault.relay, 'old');
  assert.equal(vault.candidate.relay, 'new');
  const second = new PairedTransport(structuredClone(vault), { ...settings, takeOver: true });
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
    takeOver: true,
  });
  await assert.rejects(transport.open({ automatic: false }), { code: 'connection_lost' });
  await assert.rejects(transport.open({ automatic: false }), { code: 'connection_lost' });
  assert.deepEqual(claims, [true, false, false]);
});

test('a stale candidate cannot strand a saved relay after both go offline', async () => {
  const entry = { id: 'retry', relay: 'saved' };
  const calls = [];
  let online = false, looked = false;
  const transport = new PairedTransport(entry, {
    pairs: { async update() {} },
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
  assert.equal(entry.candidate, null);
  online = true;
  await transport.open({ automatic: true });
  assert.deepEqual(calls, ['saved', 'stale', 'saved']);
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
  await new PairedTransport(next, { make: dial, pairs: { async update() {} } }).open({ automatic: true });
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
