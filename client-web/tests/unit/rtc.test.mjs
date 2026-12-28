import assert from 'node:assert/strict';
import test from 'node:test';
import { LanPath, selectedPath } from '../../web/js/rtc.js';

test('only the selected inbound video transport classifies a direct path', () => {
  const video = { type: 'inbound-rtp', kind: 'video', transportId: 't', bytesReceived: 1 };
  const pair = { state: 'succeeded', nominated: true, localCandidateId: 'l', remoteCandidateId: 'r', currentRoundTripTime: 0.007 };
  const local = { protocol: 'udp', candidateType: 'prflx', address: 'opaque.local' };
  const remote = { protocol: 'udp', candidateType: 'host', address: '192.168.0.2' };
  const reports = new Map([['v', video], ['t', { selectedCandidatePairId: 'p' }], ['p', pair], ['l', local], ['r', remote]]);
  assert.deepEqual(selectedPath(reports), { route: 'lan', pair: 'prflx/host UDP', rtt: 7 });
  remote.address = '2606:4700:4700::1111';
  assert.equal(selectedPath(reports).route, 'public6');
  remote.address = '8.8.8.8';
  remote.candidateType = 'srflx';
  assert.equal(selectedPath(reports).route, 'public4');
  local.networkType = 'vpn';
  assert.equal(selectedPath(reports).route, 'overlay');
  local.networkType = undefined;
  remote.address = '100.64.1.1';
  assert.equal(selectedPath(reports).route, 'overlay');
  remote.address = undefined;
  assert.equal(selectedPath(reports).route, 'unknown');
  remote.candidateType = 'relay';
  assert.equal(selectedPath(reports).route, 'checking');
  remote.candidateType = 'host';
  pair.nominated = false;
  assert.equal(selectedPath(reports).route, 'checking');
  pair.nominated = true;
  video.bytesReceived = 0;
  assert.equal(selectedPath(reports).route, 'checking');
  reports.delete('v');
  assert.equal(selectedPath(reports).route, 'checking');
});

// Drive the same event handlers that Chrome calls, but put a watchdog tick
// exactly between a tag arriving and the video element showing the frame.
async function path(t) {
  const shown = [], failures = [];
  let now = 0, tick, draw, pc;
  const dc = { readyState: 'open', bufferedAmount: 0, send() {} };
  const replace = (name, value) => {
    const old = Object.getOwnPropertyDescriptor(globalThis, name);
    Object.defineProperty(globalThis, name, { value, configurable: true });
    t.after(() => old ? Object.defineProperty(globalThis, name, old) : delete globalThis[name]);
  };
  replace('performance', { now: () => now });
  replace('setInterval', (fn) => { tick = fn; return 0; });
  replace('RTCRtpReceiver', { getCapabilities: () => ({
    codecs: [{ mimeType: 'video/H264', sdpFmtpLine: 'packetization-mode=1' }],
  }) });
  replace('MediaStream', class {});
  replace('document', { createElement: () => ({
    requestVideoFrameCallback(fn) { draw = fn; }, async play() {},
  }) });
  replace('RTCPeerConnection', class {
    constructor() { pc = this; }
    addTransceiver() { return { setCodecPreferences() {} }; }
    createDataChannel() { return dc; }
    async createOffer() { return { sdp: 'offer' }; }
    async setLocalDescription() {}
    async getStats() { return new Map(); }
    close() {}
  });
  const lan = new LanPath({ drawTrack: () => true, on: { shown: (f) => shown.push(f.seq) } }, null,
    { offer() {}, ready() {}, fallback: (reason) => failures.push(reason) });
  t.after(() => lan.close());
  await lan.start(false);
  pc.ontrack({ track: { kind: 'video' }, receiver: {} });
  const message = (data) => dc.onmessage({ data });
  message('ready');
  return {
    shown, failures, dc, lan,
    tag: (timestamp, seq) => message(JSON.stringify([timestamp, 41, seq, false])),
    draw: (rtpTimestamp) => draw(0, { rtpTimestamp }),
    at(ms, pong = true) { now = ms; if (pong) message('pong'); tick(); },
  };
}

test('the first update after long stillness gets a full deadline', async (t) => {
  const p = await path(t);
  p.tag(10, 1); p.draw(10);
  p.at(30000); p.tag(20, 2); p.at(30100);
  assert.deepEqual(p.failures, []);
  p.draw(20); p.at(50000);
  assert.deepEqual(p.shown, [1, 2]);
  assert.deepEqual(p.failures, []);
});

test('a missing final picture expires even while the channel answers', async (t) => {
  const p = await path(t);
  p.tag(10, 1); p.draw(10);
  p.at(100); p.tag(20, 2); p.at(3200);
  assert.deepEqual(p.failures, ['stalled']);
});

test('new tags do not postpone a stall and a newer presentation clears it across wrap', async (t) => {
  const p = await path(t);
  p.tag(0xfffffff0, 1); p.draw(0xfffffff0);
  p.tag(0xfffffffe, 2); p.at(2000); p.tag(8, 3); p.draw(8);
  p.at(5000);
  assert.deepEqual(p.failures, []);
  p.draw(9); p.draw(10); p.tag(9, 4); p.tag(10, 5);
  assert.deepEqual(p.shown, [1, 3, 5]);
  p.tag(11, 6); p.at(7000); p.tag(12, 7); p.at(8100);
  assert.deepEqual(p.failures, ['stalled']);
});

test('a full ordered channel falls back once without resending the press', async (t) => {
  const p = await path(t);
  p.dc.bufferedAmount = 20000;
  p.lan.send('input_event', { seq: 1, event: { kind: 'key' } });
  p.lan.send('release_all_input', { reason: 'disconnect' });
  await Promise.resolve();
  assert.deepEqual(p.failures, ['channel']);
});

test('drawing a queued frame retains the deadline of its successor', async (t) => {
  const p = await path(t);
  p.tag(17, 1); p.draw(17);
  p.at(100); p.tag(18, 2);
  p.at(300); p.tag(19, 3);
  p.at(1500); p.draw(18);
  p.at(3400);
  assert.deepEqual(p.failures, ['stalled']);
});

test('a tag without a first picture uses the full ready-to-picture budget', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const p = await path(t);
  p.tag(1, 1);
  p.at(4000);
  t.mock.timers.tick(4999);
  assert.deepEqual(p.failures, []);
  t.mock.timers.tick(1);
  assert.deepEqual(p.failures, ['picture']);
});

test('loss of channel pongs has a distinct cause even on a still desktop', async (t) => {
  const p = await path(t);
  p.tag(1, 1); p.draw(1);
  p.at(2500, false);
  assert.deepEqual(p.failures, ['pong']);
});
