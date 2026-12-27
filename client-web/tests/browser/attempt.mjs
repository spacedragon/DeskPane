import assert from 'node:assert/strict';

/**
 * A busy computer rebuilds the picture now and then, which pauses control for a
 * moment and rightly drops what is pressed meanwhile. So this repeats `action`
 * if control changed during it.
 *
 * Returns what the Host received in the one attempt that counts, and nothing
 * else. `forbidden` must match nothing that arrives from the previous step on,
 * also not in a discarded attempt.
 *
 * @param turns names the current turn of control, once there is one
 * @param flush resolves once the Host has handled everything sent before
 * @param read takes what the Host received since the last call, as lines
 * @param action gets a function that returns the log of this attempt so far
 * @param prepare runs before every attempt and may change control. What it
 *   sends must not be forbidden, unless an attempt of its own took it.
 */
export async function undisturbed({ turns, flush, read }, action, { prepare, forbidden, attempts = 10 } = {}) {
  const take = async () => {
    await flush();
    return (await read()).map((line) => `${line}\n`).join('');
  };
  const check = (log) => { if (forbidden) assert.doesNotMatch(log, forbidden); };
  for (let i = 0; i < attempts; i++) {
    check(await take());
    if (prepare) {
      await prepare();
      check(await take());
    }
    const before = await turns();
    let log = '';
    const seen = async () => (log += await take());
    await action(seen);
    check(await seen());
    if (await turns() === before) return log;
  }
  throw new Error('control never lasted');
}

/** Whether `key` is down after these events, not only that it once was. */
export const down = (log, key) => log.includes(`${key}, pressed: `)
  && log.split(`${key}, pressed: `).at(-1).startsWith('true');
