import assert from 'node:assert/strict';
import test from 'node:test';
import { Picture } from '../../web/js/video.js';

test('a recovery key bypasses the old decode queue even with identical codec parameters', (t) => {
  const decoders = [];
  globalThis.EncodedVideoChunk = class { constructor(chunk) { Object.assign(this, chunk); } };
  globalThis.VideoDecoder = class {
    constructor({ output }) { this.output = output; decoders.push(this); }
    configure() { this.state = 'configured'; }
    decode(chunk) { this.last = chunk.timestamp; }
    close() { this.state = 'closed'; }
    finish() { this.output({ timestamp: this.last, displayWidth: 1, displayHeight: 1, close() {} }); }
  };
  t.after(() => { delete globalThis.VideoDecoder; delete globalThis.EncodedVideoChunk; });
  const shown = [];
  const picture = new Picture({ getContext: () => ({ drawImage() {} }) }, {
    shown: (frame) => shown.push(frame.epoch), needKey() {},
  });
  const send = (epoch, seq) => picture.accept({
    epoch, seq, key: seq === 0, codec: 2, data: new Uint8Array([0, 0, 1, 7, 100, 0, 33]),
  });
  for (let seq = 0; seq < 40; seq++) send(1, seq);
  assert.ok(picture.waiting);
  send(2, 0);
  assert.equal(picture.backlog, 1);
  assert.equal(decoders[0].state, 'closed');
  decoders[0].finish();
  assert.deepEqual(shown, [], 'a stale callback cannot draw or confirm the old picture');
  send(2, 1);
  assert.ok(!picture.waiting, 'the first delta must not cause another recovery');
  decoders[1].finish();
  assert.deepEqual(shown, [2]);
});
