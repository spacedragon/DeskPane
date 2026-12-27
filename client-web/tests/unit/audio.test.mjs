import assert from 'node:assert/strict';
import test from 'node:test';
import { Sound } from '../../web/js/audio.js';

async function start(t, { load = async () => {} } = {}) {
  const decoded = [];
  const contexts = [];
  const fakes = {
    AudioContext: class {
      state = 'running';
      audioWorklet = { addModule: load };
      constructor() { contexts.push(this); }
      async resume() { this.state = 'running'; }
      async close() { this.state = 'closed'; }
    },
    AudioWorkletNode: class { port = { postMessage() {} }; connect() {} disconnect() {} },
    EncodedAudioChunk: class { constructor(chunk) { Object.assign(this, chunk); } },
    AudioDecoder: class {
      state = 'unconfigured';
      configure() { this.state = 'configured'; }
      decode(chunk) { decoded.push(chunk.data); }
      close() { this.state = 'closed'; }
    },
  };
  Object.assign(globalThis, fakes);
  t.after(() => { for (const name of Object.keys(fakes)) delete globalThis[name]; });
  const sound = new Sound({ codec: 'opus' });
  const opened = await sound.unlock().catch((error) => error);
  return { sound, opened, contexts, context: contexts[0], play: (...counts) => { for (const seq of counts) sound.accept(seq, seq); return decoded.splice(0); } };
}

test('repeated and late packets are not played', async (t) => {
  const { play } = await start(t);
  assert.deepEqual(play(1, 2, 2, 4, 3, 5), [1, 2, 4, 5]);
  assert.deepEqual(play(65535), [], 'older than the last one');
});

for (const [name, pause, resume] of [
  ['the system interrupted it', ({ context }) => { context.state = 'interrupted'; }, ({ context }) => { context.state = 'running'; }],
  ['it was turned off', ({ sound }) => { sound.muted = true; }, ({ sound }) => { sound.muted = false; }],
]) {
  test(`sound plays at once after ${name} for minutes`, async (t) => {
    const all = await start(t);
    assert.deepEqual(all.play(100), [100]);
    pause(all);
    const during = Array.from({ length: 36_000 }, (_, i) => 101 + i);
    assert.deepEqual(all.play(...during), []);
    resume(all);
    assert.deepEqual(all.play(36_101, 36_101, 36_100, 36_102), [36_101, 36_102]);
  });
}

test('a player that failed to load is tried again on the next click', async (t) => {
  let loads = 0;
  const load = async () => { if (!loads++) throw new Error('offline'); };
  const { sound, opened, contexts, play } = await start(t, { load });
  assert.equal(opened.message, 'offline');
  assert.ok(sound.failed);
  assert.equal(contexts[0].state, 'closed');
  assert.deepEqual(play(1, 2), []);
  await sound.unlock();
  assert.ok(!sound.failed);
  assert.equal(contexts.length, 2);
  assert.deepEqual(play(3, 4), [3, 4]);
});

test('a load that fails late leaves the newer player alone', async (t) => {
  let fail;
  let loads = 0;
  const late = new Promise((_, reject) => { fail = reject; });
  const { sound, contexts, play } = await start(t, { load: () => (++loads === 2 ? late : Promise.resolve()) });
  sound.close();
  const outdated = sound.unlock();
  sound.close();
  await sound.unlock();
  fail(new Error('gone'));
  await outdated;
  assert.ok(!sound.failed);
  assert.equal(contexts[2].state, 'running');
  assert.deepEqual(play(1), [1]);
});
