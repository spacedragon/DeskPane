import assert from 'node:assert/strict';

/**
 * A busy computer rebuilds the picture now and then, which pauses control for a
 * moment and rightly drops what is pressed meanwhile. So this repeats `action`
 * if control changed during it.
 *
 * Returns what the Host received in the one attempt that counts, and nothing
 * else. `forbidden` must not match in any attempt, also not in a discarded one.
 *
 * @param turns names the current turn of control, once there is one
 * @param read takes what the Host received since the last call, as lines
 * @param settle resolves once the Host has received what was sent
 * @param action gets a function that returns the log of this attempt so far
 */
export async function undisturbed({ turns, read, settle }, action, { forbidden, attempts = 10 } = {}) {
  const check = (log) => { if (forbidden) assert.doesNotMatch(log, forbidden); };
  for (let i = 0; i < attempts; i++) {
    const before = await turns();
    const late = (await read()).join('\n');
    if (i) check(late);
    let log = '';
    const seen = async () => (log += (await read()).map((line) => `${line}\n`).join(''));
    await action(seen);
    await settle();
    check(await seen());
    if (await turns() === before) return log;
  }
  throw new Error('control never lasted');
}

/** Whether `key` is down after these events, not only that it once was. */
export const down = (log, key) => log.split(`${key}, pressed: `).at(-1).startsWith('true') && log.includes(`${key}, pressed: `);
