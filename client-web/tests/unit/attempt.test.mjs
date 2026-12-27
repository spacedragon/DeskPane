import assert from 'node:assert/strict';
import test from 'node:test';
import { down, undisturbed } from '../browser/attempt.mjs';

/** Every attempt delivers one entry of `attempts`: `[lines, whether control changed]`. */
function fake(...attempts) {
  let turn = 0;
  let waiting = [];
  let runs = 0;
  const host = { turns: async () => turn, read: async () => waiting.splice(0), settle: async () => {} };
  const action = async () => {
    const [lines, disturbed] = attempts[Math.min(runs++, attempts.length - 1)];
    waiting.push(...lines);
    if (disturbed) turn++;
  };
  return { host, action, runs: () => runs };
}

test('only the attempt that counts is evidence', async () => {
  const wheel = 'MouseWheel { delta_y: 40 }';
  const lost = fake([[wheel], true], [[], false]);
  const log = await undisturbed(lost.host, lost.action);
  assert.equal(lost.runs(), 2);
  assert.throws(() => assert.match(log, /Wheel/), 'the wheel came in the discarded attempt');
  const kept = fake([[], true], [[wheel], false]);
  assert.match(await undisturbed(kept.host, kept.action), /Wheel/);
});

test('a key that was let go again is not held', async () => {
  const [press, release] = ['Key { key: KeyW, pressed: true }', 'Key { key: KeyW, pressed: false }'];
  const old = fake([[press, release], true], [[release], false]);
  assert.ok(!down(await undisturbed(old.host, old.action), 'KeyW'));
  assert.ok(!down(`${press}\n${release}\n`, 'KeyW'));
  assert.ok(!down('', 'KeyW'));
  assert.ok(down(`${release}\n${press}\n`, 'KeyW'));
});

test('what is forbidden counts in every attempt', async () => {
  const bad = fake([['MouseButton { pressed: true }'], true], [[], false]);
  await assert.rejects(undisturbed(bad.host, bad.action, { forbidden: /pressed: true/ }), assert.AssertionError);
});

test('it gives up when control never lasts', async () => {
  const never = fake([[], true]);
  await assert.rejects(undisturbed(never.host, never.action), /never lasted/);
  assert.equal(never.runs(), 10);
});
