import assert from 'node:assert/strict';
import test from 'node:test';
import { Sound } from '../../web/js/audio.js';

async function start(t) {
  const decoded = [];
  let context;
  const fakes = {
    AudioContext: class {
      state = 'running';
      audioWorklet = { addModule: async () => {} };
      constructor() { context = this; }
      async resume() { this.state = 'running'; }
      async close() {}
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
  await sound.unlock();
  return { sound, context, play: (...counts) => { for (const seq of counts) sound.accept(seq, seq); return decoded.splice(0); } };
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
