import assert from 'node:assert/strict';
import test from 'node:test';
import { down, undisturbed } from '../browser/attempt.mjs';

const WHEEL = 'MouseWheel { delta_y: 40 }';
const PRESS = 'Key { key: KeyW, pressed: true }';
const RELEASE = 'Key { key: KeyW, pressed: false }';

/** A Host that has only what was acknowledged. Everything else is on its way. */
function fake() {
  let turn = 0;
  let sent = [];
  let arrived = [];
  return {
    send: (...lines) => sent.push(...lines),
    disturb: () => turn++,
    turns: async () => turn,
    flush: async () => { arrived.push(...sent.splice(0)); },
    read: async () => arrived.splice(0),
  };
}

test('only the attempt that counts is evidence, however late events arrive', async () => {
  const host = fake();
  let runs = 0;
  const log = await undisturbed(host, async () => { if (!runs++) { host.send(WHEEL); host.disturb(); } });
  assert.equal(runs, 2);
  assert.throws(() => assert.match(log, /Wheel/), 'the wheel belongs to the discarded attempt');
  assert.match(await undisturbed(host, async () => host.send(WHEEL)), /Wheel/);
});

test('an event on its way between two steps belongs to neither, but is still checked', async () => {
  const host = fake();
  await undisturbed(host, async () => {});
  host.send(WHEEL);
  assert.equal(await undisturbed(host, async () => {}), '', 'it does not satisfy the next step');
  host.send(WHEEL);
  await assert.rejects(undisturbed(host, async () => {}, { forbidden: /Wheel/ }), assert.AssertionError);
});

test('what is forbidden counts in every attempt and in its preparation', async () => {
  for (const when of ['prepare', 'action']) {
    const host = fake();
    let runs = 0;
    const step = (name) => async () => {
      if (name === when && !runs++) { host.send(WHEEL); host.disturb(); }
    };
    const run = undisturbed(host, step('action'), { prepare: step('prepare'), forbidden: /Wheel/ });
    await assert.rejects(run, assert.AssertionError, when);
  }
});

test('a preparation can take what it expects in an attempt of its own', async () => {
  const host = fake();
  const log = await undisturbed(host, async () => host.send(RELEASE), {
    prepare: async () => {
      assert.ok(down(await undisturbed(host, async () => host.send(PRESS)), 'KeyW'));
      host.disturb();
    },
    forbidden: /pressed: true/,
  });
  assert.equal(log, `${RELEASE}\n`);
});

test('a key that was let go again is not held', async () => {
  const host = fake();
  let runs = 0;
  const log = await undisturbed(host, async () => {
    if (runs++) return host.send(RELEASE);
    host.send(PRESS);
    host.disturb();
  });
  assert.ok(!down(log, 'KeyW'));
  assert.ok(!down(`${PRESS}\n${RELEASE}\n`, 'KeyW'));
  assert.ok(!down('', 'KeyW'));
  assert.ok(down(`${RELEASE}\n${PRESS}\n`, 'KeyW'));
});

test('it gives up when control never lasts', async () => {
  const host = fake();
  let runs = 0;
  await assert.rejects(undisturbed(host, async () => { runs++; host.disturb(); }), /never lasted/);
  assert.equal(runs, 10);
});
