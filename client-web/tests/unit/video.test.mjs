import assert from 'node:assert/strict';
import test from 'node:test';
import { Desktop } from '../../web/js/desktop.js';
import { Input } from '../../web/js/input.js';
import { Picture } from '../../web/js/video.js';

function mockDecoders(t) {
  const decoders = [];
  globalThis.EncodedVideoChunk = class { constructor(chunk) { Object.assign(this, chunk); } };
  globalThis.VideoDecoder = class {
    constructor({ output }) { this.output = output; decoders.push(this); }
    configure() { this.state = 'configured'; }
    decode(chunk) { this.last = chunk.timestamp; }
    close() { this.state = 'closed'; }
    finish(close = () => {}) { this.output({ timestamp: this.last, displayWidth: 1, displayHeight: 1, close }); }
  };
  t.after(() => { delete globalThis.VideoDecoder; delete globalThis.EncodedVideoChunk; });
  return decoders;
}

test('a recovery key bypasses the old decode queue even with identical codec parameters', (t) => {
  const decoders = mockDecoders(t);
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

function session(t, capabilities = { video_visibility: true }) {
  const decoders = mockDecoders(t);
  let now = 1000, host;
  t.mock.method(performance, 'now', () => now);
  const requests = [];
  const picture = new Picture({ getContext: () => ({ drawImage() {}, clearRect() {} }) }, {
    shown: (frame) => desktop.shown(frame), rtt: () => 50,
    needKey: (epoch, reason) => desktop.needKey(epoch, reason),
  });
  const desktop = new Desktop({
    welcome: { displays: [{ id: 'a' }], control_enabled: true, capabilities: { video_stream: true, ...capabilities } },
    listen: (sink) => { host = sink; }, close() {},
    send(type, payload) { if (type === 'request_idr') requests.push([now, payload.epoch]); },
  }, { picture, input: new Input(() => {}), control: true, codecs: ['h264'], on: { change() {}, ended() {} } });
  t.after(() => desktop.stop());
  desktop.start();
  const health = (epoch, latest = 32) => host.message({ type: 'video_health', payload: { epoch, input_epoch: 81, latest } });
  const frame = (epoch, seq) => host.video({
    epoch, seq, key: seq === 1, codec: 2, data: new Uint8Array([0, 0, 1, 7, 100, 0, 33]),
  });
  const advance = (ms) => { now += ms; desktop.tick(); };
  return { desktop, picture, decoders, host, health, frame, requests, advance };
}

function restartWatcher(t) {
  const s = session(t);
  s.desktop.control = false;
  s.health(1, 1);
  s.frame(1, 1);
  s.decoders[0].finish();
  s.host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'error' } });
  s.host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'stopped', reason: 'stopped_by_client' } });
  s.advance(500);
  s.frame(2, 1);
  return s;
}

for (const pending of [true, false]) {
  test('a still recovery key ' + (pending ? 'waiting for health' : 'in the decoder') + ' predates control', (t) => {
    const { desktop, decoders, picture, health, frame, requests, advance } = restartWatcher(t);
    const old = decoders.at(-1);
    let closed = 0;
    const finish = () => old.finish(() => closed++);
    if (pending) finish();
    desktop.control = true;
    desktop.control = true;
    health(2, 1);
    if (!pending) finish();
    health(2, 1);
    advance(1249);
    assert.equal(requests.length, 0);
    advance(1);
    assert.deepEqual(requests, [[2750, 2]]);
    assert.equal(closed, 1);
    assert.equal(picture.stats.frames, 1, 'the old turn never reaches the canvas');
    assert.ok(!desktop.picturing && !desktop.controlling);
    // The IDR may advance the video epoch and arrive before its health.
    frame(3, 1);
    decoders.at(-1).finish();
    assert.ok(!desktop.picturing && !desktop.controlling);
    health(3, 1);
    assert.ok(desktop.picturing && desktop.controlling);
    assert.equal(picture.stats.frames, 2);
    for (let i = 0; i < 12; i++) {
      health(3, 1);
      advance(1000);
    }
    assert.ok(!desktop.videoInterrupted && desktop.controlling);
    assert.equal(requests.length, 1);
  });
}

test('a current-turn delta beats the still-picture request', (t) => {
  const { desktop, decoders, health, frame, requests, advance } = restartWatcher(t);
  decoders.at(-1).finish();
  desktop.control = true;
  frame(2, 2);
  decoders.at(-1).finish();
  assert.ok(!desktop.picturing && !desktop.controlling);
  health(2, 2);
  advance(1500);
  assert.ok(desktop.picturing && desktop.controlling);
  assert.deepEqual(requests, []);
});

test('an unanswered turn refresh is not repeated and keeps the recovery deadline', (t) => {
  const { desktop, decoders, health, requests, advance } = restartWatcher(t);
  decoders.at(-1).finish();
  desktop.control = true;
  for (let i = 0; i < 10; i++) {
    health(2, 1);
    advance(1000);
  }
  assert.ok(desktop.videoInterrupted && !desktop.controlling);
  advance(1000);
  assert.equal(requests.length, 1);
});

test('an untagged peer can resume viewing after the ordered stop but never grant input', (t) => {
  const { desktop, decoders, picture, host, frame, health, requests, advance } = session(t, {});
  frame(0, 1);
  decoders[0].finish();
  assert.ok(desktop.picturing && !desktop.controlling);
  desktop.visible = false;
  desktop.visible = true;
  frame(0, 1);
  assert.equal(decoders.length, 1, 'ignore video crossing the stop');
  const stopped = () => host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'stopped', reason: 'stopped_by_client' } });
  assert.deepEqual(requests, []);
  stopped();
  stopped();
  assert.deepEqual(requests, [[1000, undefined]], 'replace the dropped key once after the barrier');
  frame(0, 1);
  decoders.at(-1).finish();
  assert.equal(picture.stats.frames, 2);
  health(0, 1);
  assert.ok(desktop.picturing && !desktop.controlling);
  host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'error' } });
  stopped();
  advance(500);
  frame(0, 1);
  decoders.at(-1).finish();
  for (let i = 0; i < 3; i++) {
    host.message({ type: 'pong', payload: {} });
    advance(4000);
  }
  assert.ok(desktop.picturing && !desktop.videoInterrupted && !desktop.controlling);
  assert.equal(requests.length, 1);
});

test('a late decoder callback cannot restore a failed stream or enable input', (t) => {
  const { desktop, decoders, host, health, frame, advance } = session(t);
  health(1);
  frame(1, 1);
  decoders[0].finish();
  assert.ok(desktop.controlling);
  frame(1, 2);
  host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'error' } });
  host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'stopped', reason: 'stopped_by_client' } });
  advance(500);
  health(2);
  frame(1, 1);
  frame(2, 1);
  decoders[0].finish();
  assert.ok(!desktop.picturing && !desktop.controlling);
  decoders[1].finish();
  assert.ok(desktop.picturing && desktop.controlling);
});

test('a restart retires both the displayed epoch and a newer health epoch before drawing', (t) => {
  const { desktop, picture, decoders, host, health, frame, advance } = session(t);
  health(1);
  frame(1, 1);
  decoders[0].finish();
  health(2);
  host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'error' } });
  advance(500);
  frame(1, 1);
  host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'stopped', reason: 'stopped_by_client' } });
  health(2);
  frame(2, 1);
  decoders.at(-1).finish();
  assert.equal(picture.stats.frames, 1);
  assert.ok(!desktop.picturing && !desktop.controlling);
  // The first usable key can beat its control message, even on a still screen.
  frame(3, 1);
  decoders.at(-1).finish();
  assert.equal(picture.stats.frames, 1);
  health(3);
  assert.equal(picture.stats.frames, 2);
  assert.ok(desktop.picturing && desktop.controlling);
});

test('only the newest decoded output waits for confirmation and closing drops it', (t) => {
  const decoders = mockDecoders(t);
  const picture = new Picture({ getContext: () => ({ drawImage: assert.fail }) }, {});
  picture.stop({ waitForHealth: true });
  const closed = [];
  for (const seq of [1, 2]) {
    picture.accept({ epoch: 7, seq, key: seq === 1, codec: 2, data: new Uint8Array([0, 0, 1, 7, 100, 0, 33]) });
    decoders[0].finish(() => closed.push(seq));
  }
  picture.confirmHealth(6);
  assert.deepEqual(closed, [1]);
  picture.stop();
  picture.confirmHealth(7);
  assert.deepEqual(closed, [1, 2]);
});

test('a throttled repair retries the current epoch on a silent stream until a key arrives', (t) => {
  const { desktop, picture, decoders, host, health, frame, requests, advance } = session(t);
  health(1);
  frame(1, 1);
  decoders[0].finish();
  desktop.control = false;
  host.gap(1);
  desktop.control = true;
  health(2);
  for (let seq = 1; seq <= 32; seq++) frame(2, seq);
  assert.ok(picture.waiting);
  assert.equal(picture.backlog, 0);
  advance(599);
  assert.deepEqual(requests, [[1000, 1]]);
  advance(1);
  assert.deepEqual(requests, [[1000, 1], [1600, 2]]);
  // The first request got no key and the Host has since advanced.
  health(3);
  advance(599);
  assert.equal(requests.length, 2);
  advance(1);
  assert.deepEqual(requests.at(-1), [2200, 3]);
  frame(3, 1);
  advance(700);
  assert.ok(!desktop.controlling);
  decoders.at(-1).finish();
  assert.ok(desktop.controlling);
  advance(1000);
  assert.equal(requests.length, 3, 'receipt stops retries even before presentation');
});

test('recovery does not require a previous presentation and stops with the stream', (t) => {
  const { desktop, host, health, requests, advance } = session(t);
  health(1);
  host.gap(1);
  health(2);
  advance(600);
  assert.deepEqual(requests, [[1000, 1], [1600, 2]]);
  desktop.visible = false;
  advance(600);
  desktop.visible = true;
  health(3);
  advance(600);
  assert.equal(requests.length, 2, 'no repair inherited from the old stream');
});

test('an unanswered refresh on resume follows Host health until video progresses', (t) => {
  const { desktop, decoders, health, frame, requests, advance } = session(t);
  health(1, 1);
  frame(1, 1);
  decoders[0].finish();
  desktop.control = false;
  desktop.control = true;
  advance(400);
  health(2, 1);
  advance(600);
  assert.deepEqual(requests, [[1400, 1], [2000, 2]]);
  frame(2, 1);
  decoders.at(-1).finish();
  advance(1000);
  assert.ok(desktop.controlling);
  assert.equal(requests.length, 2);
});

test('a new key on resume bypasses pre-resume decodes below the backlog limit', (t) => {
  const { desktop, picture, decoders, health, frame, requests } = session(t);
  health(1, 1);
  frame(1, 1);
  decoders[0].finish();
  desktop.control = false;
  for (let seq = 2; seq <= 20; seq++) frame(1, seq);
  desktop.control = true;
  frame(1, 21);
  assert.equal(picture.backlog, 20, 'a delta still needs its reference pictures');
  health(2, 1);
  frame(2, 1);
  assert.equal(picture.backlog, 1);
  decoders[0].finish();
  assert.ok(!desktop.controlling, 'the abandoned decoder cannot confirm the new turn');
  decoders[1].finish();
  assert.ok(desktop.controlling);
  frame(2, 2);
  frame(3, 1);
  assert.equal(decoders.length, 2, 'do not keep restarting within the same turn');
  assert.deepEqual(requests, [], 'a usable replacement needs no further request');
});

test('an old key cannot cancel a repair after the Host advances', (t) => {
  const { desktop, decoders, host, health, frame, requests, advance } = session(t);
  health(1);
  host.gap(1);
  health(2);
  frame(1, 1);
  decoders[0].finish();
  assert.ok(!desktop.controlling);
  advance(600);
  assert.deepEqual(requests, [[1000, 1], [1600, 2]]);
  // A delta cannot vouch for an overdue replacement key either.
  frame(2, 2);
  advance(600);
  assert.deepEqual(requests.at(-1), [2200, 2]);
  frame(3, 1);
  health(3);
  advance(600);
  assert.equal(requests.length, 3, 'a matching report can also arrive after the key');
  decoders.at(-1).finish();
  assert.ok(desktop.controlling);
});
