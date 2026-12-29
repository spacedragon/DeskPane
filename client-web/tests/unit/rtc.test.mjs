import assert from 'node:assert/strict';
import test from 'node:test';
import { Desktop } from '../../web/js/desktop.js';
import { Input } from '../../web/js/input.js';
import { LanPath, parseStunMeta, scope, selectedPath } from '../../web/js/rtc.js';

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
  // RFC 2544 / Fake-IP TUN (198.18.0.0/15) must never be labeled public4.
  remote.address = '198.18.0.15';
  assert.equal(selectedPath(reports).route, 'overlay');
  remote.address = '198.19.255.1';
  assert.equal(selectedPath(reports).route, 'overlay');
  // Documentation, special-use, Teredo, 6to4 and out-of-range octets remain unknown.
  for (const addr of ['192.0.0.1', '192.0.2.1', '192.88.99.1', '198.51.100.1', '203.0.113.10',
      '2001:db8::1', '2001::1', '2002:abcd::1', '3fff::1', '999.1.1.1']) {
    remote.address = addr;
    assert.equal(selectedPath(reports).route, 'unknown', addr);
    assert.equal(scope(addr), 'unknown', addr);
  }
  remote.address = '240e:390:1234::1';
  assert.equal(selectedPath(reports).route, 'public6');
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
function peer(t) {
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
  replace('HTMLVideoElement', class { requestVideoFrameCallback() {} });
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
  const message = (data) => dc.onmessage({ data });
  return {
    dc,
    ready() {
      pc.ontrack({ track: { kind: 'video' }, receiver: {} });
      message('ready');
    },
    tag: (timestamp, seq) => message(JSON.stringify([timestamp, 41, seq, false])),
    draw: (rtpTimestamp) => draw(0, { rtpTimestamp }),
    at(ms, pong = true) { now = ms; if (pong) message('pong'); tick(); },
  };
}

async function path(t) {
  const p = peer(t);
  const shown = [], failures = [];
  const lan = new LanPath({ drawTrack: () => true, on: { shown: (f) => shown.push(f.seq) } }, null,
    { offer() {}, ready() {}, fallback: (reason) => failures.push(reason) });
  t.after(() => lan.close());
  await lan.start(false);
  p.ready();
  return { ...p, shown, failures, lan };
}

test('a late direct tag cannot enable input for a frame drawn while watching', (t) => {
  const p = peer(t);
  const sent = [];
  let host;
  p.dc.send = (text) => { if (text !== 'ping') sent.push(JSON.parse(text)); };
  const input = new Input((type, payload) => desktop.input(type, payload));
  const picture = {
    stop() {}, drawTrack: () => true, on: { shown: (frame) => desktop.shown(frame) },
    accept: (frame) => desktop.shown(frame),
  };
  const desktop = new Desktop({
    welcome: { displays: [{ id: 'a' }], control_enabled: true, capabilities: { video_stream: true, webrtc_lan: true } },
    listen: (sink) => { host = sink; }, send: (type, payload) => sent.push({ type, payload }), close() {},
  }, { picture, input, control: false, codecs: ['h264'], on: { change() {}, ended() {} } });
  t.after(() => desktop.stop());
  desktop.start();
  p.ready();
  const health = (epoch) => host.message({ type: 'video_health', payload: { epoch, input_epoch: 81, latest: 2 } });
  health(41);
  p.tag(10, 1); p.draw(10);
  assert.equal(desktop.lanStats.frames, 1);
  p.draw(20);
  desktop.control = true;
  p.tag(20, 2);
  input.key('key_a', true);
  assert.deepEqual(sent.filter(({ type, payload }) => type === 'input_event' || payload.active), []);
  assert.equal(sent.filter(({ type }) => type === 'rtc_stop').length, 1);
  health(42);
  assert.ok(!input.active);
  host.video({ epoch: 42, seq: 3, key: true });
  input.key('key_b', true);
  assert.deepEqual(sent.slice(-3).map(({ type }) => type), ['video_presented', 'control_state', 'input_event']);
});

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

async function negotiation(t, { internet = true, offerDelay = 0, answerApplyDelay = 0, rejectAnswer = false } = {}) {
  const events = [], failures = [], submitted = [], added = [];
  let now = 0, pc, nextId = 1, remoteDescCalls = 0, signalingState = 'stable';
  const timers = new Map();
  const dc = { readyState: 'open', bufferedAmount: 0, send() {} };
  const replace = (name, value) => {
    const old = Object.getOwnPropertyDescriptor(globalThis, name);
    Object.defineProperty(globalThis, name, { value, configurable: true });
    t.after(() => old ? Object.defineProperty(globalThis, name, old) : delete globalThis[name]);
  };
  const schedule = (fn, ms, repeat = false) => {
    const id = nextId++;
    timers.set(id, { at: now + Math.max(0, ms), ms: Math.max(0, ms), fn, repeat });
    return id;
  };
  const cancel = (id) => { timers.delete(id); };
  const sleep = (ms) => new Promise((resolve) => schedule(resolve, ms));
  const advanceTo = async (target) => {
    while (true) {
      let next = null;
      for (const [id, entry] of timers) {
        if (entry.at <= target && (!next || entry.at < next.entry.at)) next = { id, entry };
      }
      if (!next) break;
      now = next.entry.at;
      if (next.entry.repeat) next.entry.at = now + next.entry.ms;
      else timers.delete(next.id);
      next.entry.fn();
      for (let i = 0; i < 6; i++) await Promise.resolve();
    }
    now = target;
    for (let i = 0; i < 6; i++) await Promise.resolve();
  };
  replace('performance', { now: () => now });
  replace('setTimeout', (fn, ms = 0) => schedule(fn, ms, false));
  replace('clearTimeout', cancel);
  replace('setInterval', (fn, ms = 0) => schedule(fn, ms, true));
  replace('clearInterval', cancel);
  replace('RTCRtpReceiver', { getCapabilities: () => ({
    codecs: [{ mimeType: 'video/H264', sdpFmtpLine: 'packetization-mode=1' }],
  }) });
  replace('RTCPeerConnection', class {
    constructor() { pc = this; }
    addTransceiver() { return { setCodecPreferences() {} }; }
    createDataChannel() { return dc; }
    async createOffer() {
      if (offerDelay) await sleep(offerDelay);
      return { sdp: 'offer' };
    }
    async setLocalDescription() { signalingState = 'have-local-offer'; }
    async setRemoteDescription() {
      remoteDescCalls++;
      if (rejectAnswer || signalingState !== 'have-local-offer') {
        throw new Error(`InvalidStateError: cannot apply answer in state ${signalingState}`);
      }
      if (answerApplyDelay) await sleep(answerApplyDelay);
      signalingState = 'stable';
    }
    async addIceCandidate(init) { added.push({ at: now, candidate: init.candidate }); }
    async getStats() { return new Map(); }
    close() { events.push({ at: now, step: 'close' }); }
  });
  const lan = new LanPath({ drawTrack: () => true, on: { shown() {} } }, null, {
    offer() { events.push({ at: now, step: 'offer' }); },
    candidate(line) { submitted.push({ at: now, candidate: line }); },
    ready() { events.push({ at: now, step: 'ready' }); },
    fallback(reason) { failures.push({ at: now, reason }); },
  });
  t.after(() => lan.close());
  const started = lan.start(false, internet);
  return {
    lan, dc, events, failures, submitted, added, started, timers,
    now: () => now,
    setNow: (ms) => { now = ms; },
    remoteDescCalls: () => remoteDescCalls,
    emitLocal: (candidate) => pc.onicecandidate?.({ candidate: { candidate } }),
    ready: () => dc.onmessage({ data: 'ready' }),
    advanceTo,
  };
}

test('normal full ICE timing and missing answers keep the 5500ms fallback unchanged', async (t) => {
  const silent = await negotiation(t, { internet: true });
  await silent.started;
  await silent.advanceTo(5499);
  assert.deepEqual(silent.failures, []);
  await silent.advanceTo(5500);
  assert.deepEqual(silent.failures, [{ at: 5500, reason: 'timeout' }]);

  const local = await negotiation(t, { internet: false });
  await local.started;
  await local.advanceTo(3499);
  assert.deepEqual(local.failures, []);
  await local.advanceTo(3500);
  assert.deepEqual(local.failures, [{ at: 3500, reason: 'timeout' }]);

  // Reproduces synth04-ice02 timing (answer applied at +1689ms, trickle at +1939ms):
  // over 3500ms remain, so the 5500ms deadline is not widened.
  const medium = await negotiation(t, { internet: true, offerDelay: 13, answerApplyDelay: 5 });
  await medium.advanceTo(1684);
  const answer = medium.lan.answer('a=candidate:1 1 udp 100 192.168.1.2 4000 typ host\r\n');
  await medium.advanceTo(1689);
  await answer;
  medium.emitLocal('candidate:2 1 udp 100 8.8.8.8 4000 typ srflx raddr 0.0.0.0 rport 0');
  await medium.advanceTo(1939);
  assert.equal(medium.submitted.length, 1);
  assert.equal(medium.submitted[0].at, 1939);
  await medium.advanceTo(5499);
  assert.deepEqual(medium.failures, []);
  await medium.advanceTo(5500);
  assert.deepEqual(medium.failures, [{ at: 5500, reason: 'timeout' }]);
});

test('slow signalling preserves a bounded public ICE check window without unbounded waits', async (t) => {
  // Reproduces synth06-auth28 slow signalling: offer at +1364ms, answer at +3175ms,
  // answerApplied at +3848ms, public trickle at +4098ms. A ready arriving at +5700ms
  // (after the old 5500ms timeout) now succeeds.
  const lateReady = await negotiation(t, { internet: true, offerDelay: 1364, answerApplyDelay: 673 });
  await lateReady.advanceTo(3175);
  lateReady.emitLocal('candidate:2 1 udp 100 8.8.8.8 4000 typ srflx raddr 0.0.0.0 rport 0');
  const applied = lateReady.lan.answer(
    'a=candidate:1 1 udp 100 192.168.1.2 4000 typ host\r\n'
    + 'a=candidate:3 1 udp 100 2606:4700:4700::1111 4001 typ host\r\n',
  );
  await lateReady.advanceTo(3848);
  await applied;
  await lateReady.advanceTo(4098);
  assert.equal(lateReady.submitted.length, 1);
  assert.equal(lateReady.added.length, 1);
  await lateReady.advanceTo(5700);
  assert.deepEqual(lateReady.failures, []);
  lateReady.ready();
  assert.equal(lateReady.lan.active, true);
  assert.deepEqual(lateReady.failures, []);

  // Under the same slow signalling with silent ICE, fallback remains bounded
  // at +7098ms (3000ms after trickle, strictly capped at 7500ms).
  const slowSilent = await negotiation(t, { internet: true, offerDelay: 1364, answerApplyDelay: 673 });
  await slowSilent.advanceTo(3175);
  const slowApplied = slowSilent.lan.answer('a=candidate:1 1 udp 100 192.168.1.2 4000 typ host\r\n');
  await slowSilent.advanceTo(3848);
  await slowApplied;
  await slowSilent.advanceTo(7097);
  assert.deepEqual(slowSilent.failures, []);
  await slowSilent.advanceTo(7098);
  assert.deepEqual(slowSilent.failures, [{ at: 7098, reason: 'timeout' }]);

  // Even a very late answer applied at +5300ms cannot push fallback past 7500ms.
  const veryLate = await negotiation(t, { internet: true });
  await veryLate.started;
  await veryLate.advanceTo(5300);
  await veryLate.lan.answer('a=candidate:1 1 udp 100 192.168.1.2 4000 typ host\r\n');
  await veryLate.advanceTo(7499);
  assert.deepEqual(veryLate.failures, []);
  await veryLate.advanceTo(7500);
  assert.deepEqual(veryLate.failures, [{ at: 7500, reason: 'timeout' }]);
});

test('duplicate answers, late answers, and event-loop stalls past deadline remain bounded', async (t) => {
  // Stateful peer mock rejects a second setRemoteDescription. Duplicate answers
  // while the first call is still pending AND after ready must apply only once
  // and must never trigger relay fallback.
  const dup = await negotiation(t, { internet: true, answerApplyDelay: 200 });
  await dup.started;
  dup.emitLocal('candidate:1 1 udp 100 8.8.8.8 4000 typ srflx raddr 0.0.0.0 rport 0');
  const sdp = 'a=candidate:2 1 udp 100 192.168.1.2 4000 typ host\r\n'
    + 'a=candidate:3 1 udp 100 1.1.1.1 4001 typ srflx\r\n';
  await dup.advanceTo(1000);
  const first = dup.lan.answer(sdp);
  const secondWhilePending = dup.lan.answer(sdp);
  await secondWhilePending;
  assert.equal(dup.remoteDescCalls(), 1);
  assert.deepEqual(dup.failures, []);
  await dup.advanceTo(1200);
  await first;
  await dup.advanceTo(1450);
  assert.equal(dup.submitted.length, 1);
  assert.equal(dup.added.length, 1);
  dup.ready();
  assert.equal(dup.lan.active, true);
  // Duplicate answer after ready must also be ignored without calling setRemoteDescription.
  await dup.lan.answer(sdp);
  assert.equal(dup.remoteDescCalls(), 1);
  assert.equal(dup.lan.active, true);
  assert.deepEqual(dup.failures, []);
  // Connected session continues receiving pongs past 7500ms without hitting negotiation deadline.
  dup.setNow(10000);
  dup.dc.onmessage({ data: 'pong' });
  assert.equal(dup.lan.active, true);
  assert.deepEqual(dup.failures, []);

  // A legitimate first setRemoteDescription failure still falls back with 'answer'.
  const bad = await negotiation(t, { internet: true, rejectAnswer: true });
  await bad.started;
  await bad.lan.answer('a=candidate:2 1 udp 100 192.168.1.2 4000 typ host\r\n');
  assert.equal(bad.remoteDescCalls(), 1);
  assert.deepEqual(bad.failures, [{ at: 0, reason: 'answer' }]);

  // Late answer arriving after the 5500ms timeout cannot renew the timer or open the channel.
  const late = await negotiation(t, { internet: true });
  await late.started;
  await late.advanceTo(5500);
  assert.deepEqual(late.failures, [{ at: 5500, reason: 'timeout' }]);
  await late.lan.answer('a=candidate:2 1 udp 100 192.168.1.2 4000 typ host\r\n');
  assert.equal(late.remoteDescCalls(), 0);
  late.ready();
  assert.equal(late.lan.active, false);
  assert.equal(late.failures.length, 1);

  // Event loop stalls past 5500ms BEFORE the timeout callback fires:
  // answer() must fail with timeout instead of applying or extending.
  const stalledAnswer = await negotiation(t, { internet: true });
  await stalledAnswer.started;
  stalledAnswer.setNow(5600);
  await stalledAnswer.lan.answer('a=candidate:2 1 udp 100 192.168.1.2 4000 typ host\r\n');
  assert.equal(stalledAnswer.remoteDescCalls(), 0);
  assert.deepEqual(stalledAnswer.failures, [{ at: 5600, reason: 'timeout' }]);

  // Event loop stalls past 7500ms BEFORE the timeout callback fires:
  // a late ready must fail with timeout instead of activating the peer.
  const stalledReady = await negotiation(t, { internet: true });
  await stalledReady.started;
  await stalledReady.advanceTo(5000);
  await stalledReady.lan.answer('a=candidate:2 1 udp 100 192.168.1.2 4000 typ host\r\n');
  stalledReady.setNow(7600);
  stalledReady.ready();
  assert.equal(stalledReady.lan.active, false);
  assert.deepEqual(stalledReady.failures, [{ at: 7600, reason: 'timeout' }]);

  // Event loop stalls past the 7500ms cap BEFORE the timeout callback fires,
  // and the delayed grace callback executes first: must fail with timeout and NOT trickle.
  const stalledGrace = await negotiation(t, { internet: true });
  await stalledGrace.started;
  stalledGrace.emitLocal('candidate:1 1 udp 100 8.8.8.8 4000 typ srflx raddr 0.0.0.0 rport 0');
  await stalledGrace.advanceTo(5000);
  await stalledGrace.lan.answer('a=candidate:2 1 udp 100 192.168.1.2 4000 typ host\r\n');
  const graceEntry = [...stalledGrace.timers.values()].find((entry) => entry.ms === 250);
  assert.ok(graceEntry);
  stalledGrace.setNow(7600);
  graceEntry.fn();
  assert.equal(stalledGrace.submitted.length, 0);
  assert.deepEqual(stalledGrace.failures, [{ at: 7600, reason: 'timeout' }]);

  // Delayed grace callback firing BEFORE the cap (+4900ms) stays pinned at 7500ms.
  const delayedGrace = await negotiation(t, { internet: true });
  await delayedGrace.started;
  delayedGrace.emitLocal('candidate:1 1 udp 100 8.8.8.8 4000 typ srflx raddr 0.0.0.0 rport 0');
  await delayedGrace.advanceTo(3848);
  await delayedGrace.lan.answer('a=candidate:2 1 udp 100 192.168.1.2 4000 typ host\r\n');
  const delayedEntry = [...delayedGrace.timers.values()].find((entry) => entry.ms === 250);
  assert.ok(delayedEntry);
  delayedEntry.at = 4900;
  await delayedGrace.advanceTo(4900);
  assert.equal(delayedGrace.submitted.length, 1);
  assert.equal(delayedGrace.submitted[0].at, 4900);
  await delayedGrace.advanceTo(7499);
  assert.deepEqual(delayedGrace.failures, []);
  await delayedGrace.advanceTo(7500);
  assert.deepEqual(delayedGrace.failures, [{ at: 7500, reason: 'timeout' }]);
});

test('answer arriving before 5500ms reserves bounded window before setRemoteDescription awaits', async (t) => {
  // Reproduces synth07 timing: answer arrives at start+5156ms (344ms before 5500ms),
  // setRemoteDescription spans 385ms (18ms scheduling + 367ms await, finishing at +5541ms).
  // Old 5500ms timer must not fire mid-await; trickle proceeds and late ready succeeds.
  const cross = await negotiation(t, { internet: true, answerApplyDelay: 385 });
  await cross.started;
  cross.emitLocal('candidate:1 1 udp 100 8.8.8.8 4000 typ srflx raddr 0.0.0.0 rport 0');
  await cross.advanceTo(5156);
  const applying = cross.lan.answer(
    'a=candidate:2 1 udp 100 192.168.1.2 4000 typ host\r\n'
    + 'a=candidate:3 1 udp 100 2606:4700:4700::1111 4001 typ host\r\n',
  );
  // Duplicate answer while the first setRemoteDescription is awaiting across 5500ms.
  await cross.advanceTo(5300);
  await cross.lan.answer('a=candidate:2 1 udp 100 192.168.1.2 4000 typ host\r\n');
  assert.equal(cross.remoteDescCalls(), 1);
  // Crossing 5500ms mid-await must not fail.
  await cross.advanceTo(5500);
  assert.deepEqual(cross.failures, []);
  await cross.advanceTo(5541);
  await applying;
  await cross.advanceTo(5791);
  assert.equal(cross.submitted.length, 1);
  assert.equal(cross.submitted[0].at, 5791);
  assert.equal(cross.added.length, 1);
  await cross.advanceTo(6800);
  cross.ready();
  assert.equal(cross.lan.active, true);
  assert.deepEqual(cross.failures, []);

  // If setRemoteDescription hangs past the 7500ms cap, fallback fires at 7500ms
  // and later resolution cannot revive the closed peer or trickle candidates.
  const hung = await negotiation(t, { internet: true, answerApplyDelay: 4000 });
  await hung.started;
  hung.emitLocal('candidate:1 1 udp 100 8.8.8.8 4000 typ srflx raddr 0.0.0.0 rport 0');
  await hung.advanceTo(5156);
  const hungApply = hung.lan.answer('a=candidate:2 1 udp 100 192.168.1.2 4000 typ host\r\n');
  await hung.advanceTo(7499);
  assert.deepEqual(hung.failures, []);
  await hung.advanceTo(7500);
  assert.deepEqual(hung.failures, [{ at: 7500, reason: 'timeout' }]);
  await hung.advanceTo(9500);
  await hungApply;
  hung.ready();
  assert.equal(hung.lan.active, false);
  assert.equal(hung.submitted.length, 0);
  assert.equal(hung.failures.length, 1);

  // Local LAN (3500ms) never extends even when answer arrives before 3500ms.
  const lanLate = await negotiation(t, { internet: false, answerApplyDelay: 400 });
  await lanLate.started;
  await lanLate.advanceTo(3200);
  const lanApply = lanLate.lan.answer('a=candidate:2 1 udp 100 192.168.1.2 4000 typ host\r\n');
  await lanLate.advanceTo(3500);
  assert.deepEqual(lanLate.failures, [{ at: 3500, reason: 'timeout' }]);
  await lanLate.advanceTo(3700);
  await lanApply;
  assert.equal(lanLate.lan.active, false);
});

test('parseStunMeta accepts trusted stun URLs or off and rejects unsafe values', () => {
  assert.deepEqual(parseStunMeta(undefined), { urls: ['stun:stun.cloudflare.com:3478'], mode: 'default' });
  assert.deepEqual(parseStunMeta(''), { urls: ['stun:stun.cloudflare.com:3478'], mode: 'default' });
  assert.deepEqual(parseStunMeta('stun:stun.cloudflare.com:3478'), { urls: ['stun:stun.cloudflare.com:3478'], mode: 'default' });
  assert.deepEqual(parseStunMeta('off'), { urls: [], mode: 'off' });
  assert.deepEqual(parseStunMeta(' OFF '), { urls: [], mode: 'off' });
  assert.deepEqual(
    parseStunMeta('STUN:stun.example.org:5349 stun:8.8.8.8:19302 stun:[2606:4700:4700::1111]:3478'),
    {
      urls: ['stun:stun.example.org:5349', 'stun:8.8.8.8:19302', 'stun:[2606:4700:4700::1111]:3478'],
      mode: 'custom',
    },
  );
  // Reject TURN, credentials, private/Fake-IP/doc literals; fall back safely to default when nothing valid remains.
  for (const bad of [
    'turn:turn.example.org:3478',
    'turns:turn.example.org:5349',
    'stun:user@stun.example.org:3478',
    'stun:127.0.0.1:3478',
    'stun:192.168.1.1:3478',
    'stun:100.64.1.1:3478',
    'stun:198.18.0.15:3478',
    'stun:203.0.113.10:3478',
    'stun:[fc00::1]:3478',
    'stun:[2001:db8::1]:3478',
    'stun:stun.example.org:0',
    'stun:stun.example.org/path',
  ]) {
    assert.deepEqual(parseStunMeta(bad), { urls: ['stun:stun.cloudflare.com:3478'], mode: 'default' }, bad);
  }
  // Valid custom entries are kept even if accompanied by an invalid token, capped at 4.
  assert.deepEqual(
    parseStunMeta('turn:evil.invalid stun:a.example:3478 stun:b.example:3478 stun:c.example:3478 stun:d.example:3478 stun:e.example:3478'),
    {
      urls: ['stun:a.example:3478', 'stun:b.example:3478', 'stun:c.example:3478', 'stun:d.example:3478'],
      mode: 'custom',
    },
  );
});

test('LanPath respects deployment stun meta off/custom, filters Fake-IP, stops trickle once ready in both families, and counts pair switches', async (t) => {
  const seenIceServers = [];
  let onPairChange = null;
  const setupWithMeta = async (metaContent) => {
    const oldDoc = Object.getOwnPropertyDescriptor(globalThis, 'document');
    Object.defineProperty(globalThis, 'document', {
      configurable: true,
      value: {
        querySelector: (sel) => (sel === 'meta[name="stun"]' && metaContent !== undefined ? { content: metaContent } : null),
        createElement: () => ({ requestVideoFrameCallback() {}, async play() {} }),
      },
    });
    t.after(() => oldDoc ? Object.defineProperty(globalThis, 'document', oldDoc) : delete globalThis.document);
    const n = await negotiation(t, { internet: true });
    // Intercept RTCPeerConnection construction in a fresh run to inspect iceServers & sctp iceTransport.
    const OrigPC = globalThis.RTCPeerConnection;
    let lastPc;
    Object.defineProperty(globalThis, 'RTCPeerConnection', {
      configurable: true,
      value: class extends OrigPC {
        constructor(opts) {
          super(opts);
          seenIceServers.push(opts.iceServers);
          this.sctp = {
            transport: {
              iceTransport: {
                addEventListener(ev, fn) { if (ev === 'selectedcandidatepairchange') onPairChange = fn; },
              },
            },
          };
          lastPc = this;
        }
      },
    });
    const submitted = [], added = [], failures = [];
    const lan = new LanPath({ drawTrack: () => true, on: { shown() {} } }, null, {
      offer() {},
      candidate: (c) => submitted.push(c),
      ready() {},
      fallback: (r) => failures.push(r),
    });
    t.after(() => lan.close());
    await lan.start(false, true);
    return { n, lan, lastPc, submitted, added, failures };
  };

  // 1) stun=off passes empty iceServers while preserving full ICE trickle for native public candidates and rejecting 198.18 Fake-IP.
  const offRun = await setupWithMeta('off');
  assert.deepEqual(seenIceServers.at(-1), []);
  assert.equal(offRun.lan.stats.stun, 'off');
  await offRun.lan.answer('a=candidate:1 1 udp 100 192.168.1.2 4000 typ host\r\n');
  offRun.lastPc.onicecandidate({ candidate: { candidate: 'candidate:1 1 udp 100 198.18.0.15 4000 typ srflx raddr 0.0.0.0 rport 0' } });
  offRun.lastPc.onicecandidate({ candidate: { candidate: 'candidate:2 1 udp 100 8.8.8.8 4001 typ srflx raddr 0.0.0.0 rport 0' } });
  offRun.lastPc.onicecandidate({ candidate: { candidate: 'candidate:3 1 udp 100 240e:390:1234::1 4002 typ host' } });
  await offRun.n.advanceTo(250);
  // Fake-IP 198.18.0.15 filtered out; both native IPv4 and IPv6 preserved.
  assert.equal(offRun.submitted.length, 2);
  assert.ok(offRun.submitted.some((c) => c.includes('8.8.8.8')));
  assert.ok(offRun.submitted.some((c) => c.includes('240e:390:1234::1')));
  // Once fast IPv4 (or IPv6) opens ready, late slow candidates from the other family stop trickling.
  offRun.n.ready();
  assert.equal(offRun.lan.active, true);
  // Tick triggers iceTransport listener registration; simulated pair switch increments pairChanges.
  await offRun.n.advanceTo(500);
  assert.equal(offRun.lan.stats.pairChanges, 0);
  onPairChange?.();
  assert.equal(offRun.lan.stats.pairChanges, 1);
  offRun.lastPc.onicecandidate({ candidate: { candidate: 'candidate:4 1 udp 100 2606:4700:4700::1111 4003 typ srflx' } });
  offRun.lan.candidate('candidate:5 1 udp 100 1.1.1.1 4004 typ srflx');
  assert.equal(offRun.submitted.length, 2);
  assert.deepEqual(offRun.failures, []);

  // 2) Bidirectional check: custom STUN configured; fast IPv6 ready stops late slow IPv4 trickle.
  const customRun = await setupWithMeta('stun:stun.example.org:5349');
  assert.deepEqual(seenIceServers.at(-1), [{ urls: 'stun:stun.example.org:5349' }]);
  assert.equal(customRun.lan.stats.stun, 'custom');
  await customRun.lan.answer('a=candidate:1 1 udp 100 192.168.1.2 4000 typ host\r\n');
  customRun.lastPc.onicecandidate({ candidate: { candidate: 'candidate:2 1 udp 100 240e:390:1234::1 4002 typ host' } });
  await customRun.n.advanceTo(250);
  assert.equal(customRun.submitted.length, 1);
  assert.ok(customRun.submitted[0].includes('240e:390:1234::1'));
  customRun.n.ready();
  customRun.lastPc.onicecandidate({ candidate: { candidate: 'candidate:3 1 udp 100 8.8.8.8 4001 typ srflx' } });
  assert.equal(customRun.submitted.length, 1);
});
