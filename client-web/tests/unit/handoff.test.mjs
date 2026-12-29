import assert from 'node:assert/strict';
import test from 'node:test';
import { receiveMove } from '../../web/js/handoff.js';

test('only a timely acknowledged move with a live requester releases the desktop', async (t) => {
  t.mock.timers.enable({ apis: ['Date'], now: 1000 });
  const old = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
  let held = true, disconnected = 0;
  Object.defineProperty(globalThis, 'navigator', { configurable: true, value: { locks: {
    request: async (_, options, fn) => fn(held ? null : {}),
  } } });
  t.after(() => old ? Object.defineProperty(globalThis, 'navigator', old) : delete globalThis.navigator);
  const replies = [];
  const channel = { postMessage: (message) => replies.push(message) };
  receiveMove(channel, () => disconnected++);
  const send = (type, id, until = 6000) => channel.onmessage({ data: { type, id, until } });
  await send('request', 'first');
  assert.deepEqual(replies, [{ type: 'ready', id: 'first' }]);
  await send('confirm', 'other');
  t.mock.timers.tick(5000);
  await send('confirm', 'first');
  await send('request', 'delayed');
  assert.equal(replies.length, 1);
  await send('request', 'cancelled', 11000);
  held = false;
  await send('confirm', 'cancelled', 11000);
  assert.equal(disconnected, 0);
  held = true;
  await send('request', 'next', 11000);
  await send('confirm', 'next', 11000);
  await send('confirm', 'next', 11000);
  assert.equal(disconnected, 1);
});
