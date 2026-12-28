import assert from 'node:assert/strict';
import test from 'node:test';
import { PairedTransport } from '../../web/js/paired-transport.js';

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
  const settings = {
    directory: { async lookupHost() { lookups++; return { relay: 'new' }; } },
    pairs: { async update(e, changes) { assert.equal(changes.relay, 'new'); updates++; } },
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
  const second = new PairedTransport(entry, { ...settings, takeOver: true });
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
  const transport = new PairedTransport({ id: 'other', relay: 'old' }, {
    directory: { async lookupHost() { return { relay: 'new' }; } },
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
