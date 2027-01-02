import assert from 'node:assert/strict';
import test from 'node:test';
import { Desktop } from '../../web/js/desktop.js';
import { Input } from '../../web/js/input.js';
import { Sound } from '../../web/js/audio.js';

const display = (id, is_primary = false) => ({ id, name: id, x: 0, y: 0, width: 1920, height: 1080, dpi_scale: 1, is_primary });

function start(t, { welcome = {}, ...options } = {}) {
  const sent = [];
  let clock = 0;
  let host;
  let ended = null;
  const link = {
    route: 'relay',
    welcome: {
      displays: [display('a', true), display('b')], selected_display: null, control_enabled: true,
      capabilities: { video_stream: true, video_policy: true, audio_stream: true }, ...welcome,
    },
    send: (type, payload) => sent.push([type, payload]),
    listen: (on) => { host = on; },
    rtt: () => 5,
    close: () => sent.push(['closed']),
  };
  const picture = { accept() {}, stop() {}, lost() {} };
  const input = new Input((type, payload) => link.send(type, payload));
  const desktop = new Desktop(link, {
    picture, input, sound: null, codecs: ['h264', 'hevc'], control: true, policy: { game: false },
    on: { change() {}, ended: (how) => { ended = how; } }, now: () => clock, ...options,
  });
  desktop.start();
  t.after(() => desktop.stop());
  return {
    desktop, input, video: (frame) => host.video(frame),
    say: (type, payload) => host.message({ type, payload }),
    audio: (stream, seq) => host.audio(stream, seq, null),
    closed: () => host.closed(),
    pass: (ms) => { clock += ms; desktop.tick(); },
    log: () => sent.splice(0).filter(([type]) => type !== 'ping'),
    get ended() { return ended; },
  };
}

const health = (epoch, input_epoch = epoch, latest = null) => ({ epoch, input_epoch, latest, window: null });

test('control starts only after the current desktop was shown', (t) => {
  const s = start(t);
  assert.deepEqual(s.log().map(([type, p]) => [type, p.reason ?? p.target?.display_id]),
    [['control_state', 'awaiting_picture'], ['start_stream', 'a']]);
  s.say('video_health', health(1));
  assert.ok(!s.input.active);
  s.desktop.shown({ epoch: 1, seq: 4, key: true });
  assert.deepEqual(s.log(), [
    ['video_presented', { epoch: 1, seq: 4 }], ['control_state', { active: true, reason: 'ready' }]]);
  assert.equal(s.input.epoch, 1);
});

test('the QUIC Blank then Complete order recovers on the same epoch first frame', (t) => {
  const stops = [];
  const accepted = [];
  const picture = { stop: (options) => stops.push(options), accept: (frame) => accepted.push(frame), lost() {} };
  const s = start(t, { picture });
  s.say('video_health', health(1));
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  assert.ok(s.desktop.picturing);
  // Blank: health moves to epoch 3 without a token, then protection.
  s.say('video_health', health(3, null, null));
  s.say('video_stream_status', { stream_id: 0, state: 'secure_desktop_protected', reason: 'protected' });
  assert.deepEqual(stops.at(-1), { clear: true });
  assert.ok(!s.desktop.picturing);
  assert.equal(s.input.epoch, null);
  // Complete: health is still epoch 3, now with a token and latest 2.
  s.say('video_health', health(3, 4, 2));
  // An older sequence from the pre-Blank stream must not redraw it.
  s.video({ epoch: 3, seq: 1, key: true });
  assert.equal(accepted.length, 0);
  // The legitimate first frame of the recovered stream displays at once.
  s.video({ epoch: 3, seq: 2, key: true });
  assert.equal(accepted.length, 1);
  s.desktop.shown({ epoch: 3, seq: 2, key: true });
  assert.ok(s.desktop.picturing);
  assert.equal(s.input.epoch, 4);
});

test('a new health after an error does not let an old key frame redraw', (t) => {
  const accepted = [];
  const s = start(t, { picture: { stop() {}, accept: (frame) => accepted.push(frame), lost() {} } });
  s.say('video_health', health(50));
  s.desktop.shown({ epoch: 50, seq: 1, key: true });
  s.say('video_stream_status', { stream_id: 0, state: 'error', reason: 'boom' });
  assert.ok(!s.desktop.picturing);
  s.say('video_health', health(50, 50, 2));
  s.video({ epoch: 50, seq: 1, key: true });
  s.desktop.shown({ epoch: 50, seq: 1, key: true });
  assert.equal(accepted.length, 0);
  assert.ok(!s.desktop.picturing);
  s.video({ epoch: 50, seq: 2, key: true });
  s.desktop.shown({ epoch: 50, seq: 2, key: true });
  assert.equal(accepted.length, 1);
  assert.ok(s.desktop.picturing);
});

test('a recovery key arriving before its health is held, not re-asked', (t) => {
  const accepted = [];
  const requests = [];
  const picture = { stop() {}, accept: (frame) => accepted.push(frame), lost() {}, ask: (...args) => requests.push(args) };
  const s = start(t, { picture });
  s.say('video_health', health(3));
  s.desktop.shown({ epoch: 3, seq: 0, key: true });
  s.say('video_stream_status', { stream_id: 0, state: 'secure_desktop_protected', reason: 'protected' });
  s.video({ epoch: 3, seq: 2, key: true });
  assert.equal(accepted.length, 0);
  s.say('video_health', health(3, 4, 2));
  assert.equal(accepted.length, 1);
  assert.deepEqual(requests, []);
  s.desktop.shown({ epoch: 3, seq: 2, key: true });
  assert.ok(s.desktop.picturing);
});

test('a restarted Host with a low epoch recovers after a protected desktop', (t) => {
  const accepted = [];
  const s = start(t, { picture: { stop() {}, accept: (frame) => accepted.push(frame), lost() {} } });
  s.say('video_health', health(105, 105));
  s.desktop.shown({ epoch: 105, seq: 1, key: true });
  s.say('video_stream_status', { stream_id: 0, state: 'secure_desktop_protected', reason: 'protected' });
  assert.ok(!s.desktop.picturing);
  s.say('video_health', health(1, 1, 0));
  s.video({ epoch: 1, seq: 0, key: true });
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  assert.equal(accepted.length, 1);
  assert.ok(s.desktop.picturing);
  assert.equal(s.input.epoch, 1);
});

test('a key before recovery health still repairs under regular heartbeats', (t) => {
  const accepted = [];
  const requests = [];
  const picture = { stop() {}, accept: (frame) => accepted.push(frame), lost() {}, ask: (...args) => requests.push(args) };
  const s = start(t, { picture });
  s.say('video_health', health(3));
  s.desktop.shown({ epoch: 3, seq: 0, key: true });
  s.say('video_stream_status', { stream_id: 0, state: 'secure_desktop_protected', reason: 'protected' });
  s.video({ epoch: 3, seq: 2, key: true });
  assert.equal(accepted.length, 0);
  s.say('video_health', health(3, 4, 2));
  // The held key is released by the health report itself.
  assert.equal(accepted.length, 1);
  s.desktop.shown({ epoch: 3, seq: 2, key: true });
  assert.ok(s.desktop.picturing);
  assert.equal(s.input.epoch, 4);
  // Heartbeats after recovery trigger no repair requests.
  for (let i = 0; i < 4; i++) {
    s.pass(250);
    s.say('video_health', health(3, 4, 2));
  }
  assert.deepEqual(requests, []);
});

test('a recovery key before its health is held and released by that health', (t) => {
  const accepted = [];
  const requests = [];
  const picture = { stop() {}, accept: (frame) => accepted.push(frame), lost() {}, ask: (...args) => requests.push(args) };
  const s = start(t, { picture });
  s.say('video_health', health(3));
  s.desktop.shown({ epoch: 3, seq: 0, key: true });
  s.say('video_stream_status', { stream_id: 0, state: 'secure_desktop_protected', reason: 'protected' });
  s.video({ epoch: 3, seq: 2, key: true });
  assert.equal(accepted.length, 0);
  s.pass(1000);
  assert.deepEqual(requests, [], 'a held key frame needs no repair request');
  s.say('video_health', health(3, 4, 2));
  assert.equal(accepted.length, 1);
  s.desktop.shown({ epoch: 3, seq: 2, key: true });
  assert.ok(s.desktop.picturing);
  assert.equal(s.input.epoch, 4);
});

test('a held stale key is discarded and a fresh key is requested', (t) => {
  const accepted = [];
  const requests = [];
  const picture = { stop() {}, accept: (frame) => accepted.push(frame), lost() {}, ask: (...args) => requests.push(args) };
  const s = start(t, { picture });
  s.say('video_health', health(3));
  s.desktop.shown({ epoch: 3, seq: 0, key: true });
  s.say('video_stream_status', { stream_id: 0, state: 'secure_desktop_protected', reason: 'protected' });
  s.video({ epoch: 3, seq: 1, key: true });
  s.say('video_health', health(3, 4, 2));
  assert.equal(accepted.length, 0);
  s.pass(400);
  assert.deepEqual(requests, [[3, 'awaiting_picture']]);
});

test('a read-only page recovers from a held key without a token', (t) => {
  const accepted = [];
  const s = start(t, { control: false, picture: { stop() {}, accept: (frame) => accepted.push(frame), lost() {} } });
  s.say('video_health', health(7, null));
  s.desktop.shown({ epoch: 7, seq: 0, key: true });
  s.say('video_stream_status', { stream_id: 0, state: 'error', reason: 'boom' });
  s.video({ epoch: 7, seq: 1, key: true });
  s.say('video_health', health(7, null, 1));
  assert.equal(accepted.length, 1);
  s.desktop.shown({ epoch: 7, seq: 1, key: true });
  assert.ok(s.desktop.picturing);
});

test('a screen-only Host recovers read-only without ever issuing a token', (t) => {
  const accepted = [];
  const s = start(t, {
    welcome: { capabilities: { video_stream: true, control_enabled: true, desktop_input: false, macos_keyboard: false } },
    picture: { stop() {}, accept: (frame) => accepted.push(frame), lost() {} },
  });
  s.say('video_health', health(1, null));
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  s.say('video_health', health(3, null, null));
  s.say('video_stream_status', { stream_id: 0, state: 'secure_desktop_protected', reason: 'protected' });
  // Health first, then the legitimate first frame of the reused epoch.
  s.say('video_health', health(3, null, 2));
  s.video({ epoch: 3, seq: 1, key: true });
  assert.equal(accepted.length, 0);
  s.video({ epoch: 3, seq: 2, key: true });
  s.desktop.shown({ epoch: 3, seq: 2, key: true });
  assert.ok(s.desktop.picturing);
  assert.equal(s.input.epoch, null);
  s.input.key('key_a', true);
  assert.ok(!s.log().some(([type]) => type === 'input_event'));
});

test('a screen-only Host recovers when the key frame precedes its health', (t) => {
  const accepted = [];
  const s = start(t, {
    welcome: { capabilities: { video_stream: true, control_enabled: true, desktop_input: false } },
    picture: { stop() {}, accept: (frame) => accepted.push(frame), lost() {} },
  });
  s.say('video_health', health(1, null));
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  s.say('video_stream_status', { stream_id: 0, state: 'error', reason: 'boom' });
  s.video({ epoch: 1, seq: 1, key: true });
  assert.equal(accepted.length, 0);
  s.say('video_health', health(1, null, 1));
  assert.equal(accepted.length, 1);
  s.desktop.shown({ epoch: 1, seq: 1, key: true });
  assert.ok(s.desktop.picturing);
  assert.equal(s.input.epoch, null);
});

test('a negotiated Host without a token yet still waits for one', (t) => {
  const accepted = [];
  const s = start(t, {
    welcome: { capabilities: { video_stream: true, desktop_input: true, macos_keyboard: true } },
    picture: { stop() {}, accept: (frame) => accepted.push(frame), lost() {} },
  });
  s.say('video_health', health(1, 81));
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  s.say('video_stream_status', { stream_id: 0, state: 'secure_desktop_protected', reason: 'protected' });
  // Tokenless health must not recover a Host that can grant input.
  s.say('video_health', health(1, null, 1));
  s.video({ epoch: 1, seq: 1, key: true });
  assert.equal(accepted.length, 0);
  s.say('video_health', health(1, 82, 1));
  assert.equal(accepted.length, 1);
  s.desktop.shown({ epoch: 1, seq: 1, key: true });
  assert.ok(s.desktop.picturing);
  assert.equal(s.input.epoch, 82);
});

test('returning to the page restarts audio the Host ended with the video', (t) => {
  const s = start(t, { sound: { format: {}, accept() {}, reset() {} } });
  // Audio waits for the capture to report running.
  assert.ok(!s.log().some(([type]) => type === 'start_audio_stream'));
  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  assert.ok(s.log().some(([type]) => type === 'start_audio_stream'));
  s.desktop.visible = false;
  s.log();
  s.desktop.visible = true;
  const resumed = s.log();
  assert.ok(resumed.some(([type]) => type === 'start_stream'));
  assert.ok(!resumed.some(([type]) => type === 'start_audio_stream'));
  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  assert.ok(s.log().some(([type]) => type === 'start_audio_stream'));
  // Muted pages stay silent across the same return.
  s.desktop.listening = false;
  s.log();
  s.desktop.visible = false;
  s.desktop.visible = true;
  assert.ok(!s.log().some(([type]) => type === 'start_audio_stream'));
});

test('a media restart keeps the picture and input desktop', (t) => {
  const stops = [];
  const accepted = [];
  const picture = { stop: (options) => stops.push(options), accept: (frame) => accepted.push(frame), lost() {} };
  const s = start(t, { welcome: { capabilities: { video_stream: true, desktop_input: true } }, picture });
  s.say('video_health', health(1, 81));
  s.desktop.shown({ epoch: 1, seq: 4, key: true });
  assert.ok(s.desktop.picturing);
  assert.equal(s.input.epoch, 81);
  // Restart: new epoch, same input token, then the status itself.
  s.say('video_health', health(2, 81));
  s.say('video_stream_status', { stream_id: 0, state: 'starting', reason: 'simulated video restart' });
  assert.ok(s.desktop.picturing);
  assert.equal(s.input.epoch, 81);
  assert.deepEqual(stops, [undefined], 'no picture clear on a media-only restart');
  s.video({ epoch: 2, seq: 0, key: true });
  s.desktop.shown({ epoch: 2, seq: 0, key: true });
  assert.ok(s.desktop.picturing);
  assert.equal(s.input.epoch, 81);
});

test('muted pages never request audio on running, display change, or return', (t) => {
  const s = start(t, { listening: false, sound: { format: {}, accept() {}, reset() {} } });
  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  s.say('display_state', { displays: [display('a', true), display('b')], selected_display_id: 'b' });
  s.desktop.visible = false;
  s.desktop.visible = true;
  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  assert.ok(!s.log().some(([type]) => type === 'start_audio_stream'));
});

test('a display change restarts audio exactly once when the new stream runs', (t) => {
  const s = start(t, { sound: { format: {}, accept() {}, reset() {} } });
  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  s.log();
  s.say('display_state', { displays: [display('a', true), display('b')], selected_display_id: 'b' });
  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  assert.equal(s.log().filter(([type]) => type === 'start_audio_stream').length, 1);
});

test('a Mac picture acknowledges the media epoch and input carries the separate Host token', (t) => {
  const s = start(t, { welcome: { capabilities: { video_stream: true, desktop_input: true, macos_keyboard: true } } });
  assert.ok(s.input.macosHost);
  s.say('video_health', health(100, 81));
  s.desktop.shown({ epoch: 100, seq: 3, key: true });
  s.input.key('key_a', true);
  s.say('video_health', health(101, null));
  s.say('video_health', health(102, 82));
  s.desktop.shown({ epoch: 100, seq: 4, key: true });
  assert.ok(!s.input.active);
  s.desktop.shown({ epoch: 102, seq: 5, key: true });
  s.input.key('key_b', true);
  const sent = s.log();
  assert.deepEqual(sent.filter(([type]) => type === 'input_event').map(([, p]) => p.video_epoch), [81, 82]);
  assert.deepEqual(sent.filter(([type]) => type === 'video_presented').at(-1)[1], { epoch: 102, seq: 5 });
});

function holding(t, independent = true) {
  const s = start(t, { welcome: { capabilities: { video_stream: true, desktop_input: independent } } });
  s.say('video_health', health(1, 81));
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  s.input.key('key_a', true);
  s.log();
  return s;
}

test('only an already confirmed input desktop survives a video restart', (t) => {
  for (const releaseDuring of [true, false]) {
    const s = holding(t);
    const turn = s.input.turn;
    for (let epoch = 2; epoch <= 5; epoch++) {
      s.say('video_health', health(epoch, 81));
      assert.equal(s.input.turn, turn);
      assert.ok(s.input.held('key_a'));
      assert.deepEqual(s.log(), []);
    }
    if (!releaseDuring) s.desktop.shown({ epoch: 5, seq: 0, key: true });
    s.input.key('key_a', false);
    const sent = s.log().filter(([type]) => type !== 'video_presented');
    assert.equal(sent.length, 1);
    assert.equal(sent[0][0], 'input_event');
    assert.equal(sent[0][1].video_epoch, 81);
    assert.equal(sent[0][1].event.pressed, false);
  }
});

test('a media gap cannot carry input across withdrawal, a boundary or a missing capability', (t) => {
  for (const stop of [
    (s) => s.say('video_health', health(3, null)),
    (s) => s.say('video_health', health(3, 82)),
    (s) => s.say('control_state', { active: false, reason: 'host_paused' }),
    (s) => s.say('error', { code: 'unauthorized' }),
    (s) => s.input.release('window_blur'),
    (s) => s.closed(),
  ]) {
    const s = holding(t);
    s.say('video_health', health(2, 81));
    assert.deepEqual(s.log(), []);
    stop(s);
    assert.equal(s.log().filter(([type]) => type === 'release_all_input').length, 1);
    assert.ok(!s.input.held('key_a'));
    s.input.key('key_a', false);
    assert.deepEqual(s.log(), []);
  }
  const legacy = holding(t, false);
  legacy.say('video_health', health(2, 81));
  assert.ok(!legacy.input.active);
});

test('another desktop releases held keys until it is shown', (t) => {
  const s = start(t);
  s.say('video_health', health(1));
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  s.input.key('key_a', true);
  s.log();
  s.say('video_health', health(2));
  assert.deepEqual(s.log().map(([type]) => type), ['release_all_input']);
  // A late frame of the old desktop allows nothing.
  s.desktop.shown({ epoch: 1, seq: 1, key: false });
  assert.ok(!s.input.active);
  s.desktop.shown({ epoch: 2, seq: 2, key: true });
  assert.equal(s.input.epoch, 2);
  s.say('video_health', health(2, null));
  assert.ok(!s.input.active, 'a protected desktop takes no input');
});

test('what is shown is confirmed soon, but not for every frame', (t) => {
  const s = start(t);
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  s.log();
  for (let seq = 1; seq <= 5; seq++) {
    s.pass(16);
    s.desktop.shown({ epoch: 1, seq, key: false });
  }
  assert.deepEqual(s.log(), []);
  s.pass(100);
  assert.deepEqual(s.log(), [['video_presented', { epoch: 1, seq: 5 }]]);
  s.pass(400);
  assert.deepEqual(s.log(), [], 'the Host may have sent something newer');
  s.say('video_health', health(1, 1, 5));
  s.log();
  s.pass(400);
  assert.deepEqual(s.log(), [['video_presented', { epoch: 1, seq: 5 }]], 'a still picture stays confirmed');
});

test('watching sends no input and says so', (t) => {
  const s = start(t, { control: false });
  s.say('video_health', health(1));
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  assert.ok(s.log().every(([type, p]) => type !== 'control_state' || (!p.active && p.reason === 'user_toggle')));
  s.desktop.control = true;
  assert.ok(!s.input.active);
  s.desktop.shown({ epoch: 1, seq: 1, key: false });
  assert.ok(s.input.active);
  s.input.button('left', true);
  s.log();
  s.desktop.control = false;
  assert.deepEqual(s.log(), [
    ['release_all_input', { reason: 'control_paused' }], ['control_state', { active: false, reason: 'user_toggle' }]]);
});

test('resuming needs a new frame even with the same input token and a late decode', (t) => {
  const queued = [];
  const requests = [];
  const s = start(t, {
    picture: { stop() {}, accept: (frame) => queued.push(frame), ask: (...args) => requests.push(args) },
  });
  s.say('video_health', health(1, 81, 2));
  s.desktop.shown({ epoch: 1, seq: 1, key: true });
  s.desktop.control = false;
  s.video({ epoch: 1, seq: 2, key: false });
  s.desktop.control = true;
  s.pass(100);
  s.desktop.shown(queued.shift());
  s.pass(400);
  assert.deepEqual(requests, [[1, 'awaiting_picture']], 'ask for a picture if the desktop is still');
  s.input.key('key_a', true);
  assert.ok(!s.input.active);
  assert.ok(!s.log().some(([type]) => type === 'input_event'));
  s.say('video_health', health(2, 81, 4));
  s.video({ epoch: 1, seq: 3, key: true });
  s.desktop.shown(queued.shift());
  assert.ok(!s.input.active, 'a new frame from an outdated epoch grants no control');
  s.video({ epoch: 2, seq: 4, key: true });
  assert.ok(!s.input.active, 'receipt is not presentation');
  s.desktop.shown(queued.shift());
  assert.equal(s.input.epoch, 81);
});

test('the Host can pause control and give it back', (t) => {
  const s = start(t);
  s.say('video_health', health(1));
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  s.log();
  s.say('control_state', { active: false, reason: 'host_paused' });
  assert.ok(!s.input.active && !s.desktop.hostControl);
  s.log();
  s.say('control_state', { active: true, reason: 'ready' });
  assert.deepEqual(s.log(), [['control_state', { active: true, reason: 'ready' }]]);
  s.say('control_state', { active: true, reason: 'ready' });
  assert.deepEqual(s.log(), [], 'no endless confirmation');
});

test('changed displays pause input until the new picture', (t) => {
  const s = start(t);
  s.say('video_health', health(1));
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  s.say('control_state', { active: false, reason: 'display_changed' });
  assert.ok(!s.input.active && s.desktop.hostControl);
  s.log();
  s.say('display_state', { displays: [display('b', true)], selected_display_id: 'b', layout_revision: 2 });
  assert.deepEqual(s.log().map(([type, p]) => [type, p.target.display_id]), [['start_stream', 'b']]);
  s.say('video_health', health(2));
  s.desktop.shown({ epoch: 2, seq: 0, key: true });
  assert.equal(s.input.epoch, 2);
});

test('a hidden page neither controls nor receives a picture', (t) => {
  const s = start(t);
  s.say('video_health', health(1));
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  s.input.key('key_a', true);
  s.log();
  s.desktop.visible = false;
  assert.deepEqual(s.log().map(([type]) => type), ['release_all_input', 'control_state', 'stop_stream']);
  s.pass(60_000);
  assert.equal(s.ended, null);
  s.desktop.visible = true;
  s.pass(100);
  assert.equal(s.ended, null, 'the Host gets a moment to answer');
  assert.ok(s.log().some(([type]) => type === 'start_stream'));
  s.pass(4000);
  assert.deepEqual(s.ended, { lost: true, error: null });
});

test('a codec that cannot be decoded is not asked for again', (t) => {
  const s = start(t);
  s.log();
  s.desktop.decoderFailed('h264');
  assert.deepEqual(s.log()[0][1].codec_prefs, ['hevc']);
  s.desktop.decoderFailed('hevc');
  assert.deepEqual(s.log().map(([type]) => type), ['stop_stream']);
  assert.ok(s.desktop.undecodable);
});

test('revocation ends the session at once and other errors explain its end', (t) => {
  const revoked = start(t);
  const error = { code: 'unauthorized', message: 'deskpane:revoked' };
  revoked.say('error', error);
  assert.deepEqual(revoked.ended, { lost: true, error });
  assert.equal(revoked.log().at(-1)[0], 'closed');

  const other = start(t);
  other.say('error', { code: 'unsupported', message: 'x' });
  assert.equal(other.ended, null);
  other.closed();
  assert.equal(other.ended.error.code, 'unsupported');
});

test('leaving releases keys before the connection closes, and once', (t) => {
  const s = start(t);
  s.say('video_health', health(1));
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  s.input.key('key_a', true);
  s.log();
  s.desktop.stop();
  s.closed();
  assert.deepEqual(s.log().map(([type]) => type), ['release_all_input', 'closed']);
  assert.deepEqual(s.ended, { lost: false, error: null });
});

test('silence of the Host counts as a lost connection', (t) => {
  const s = start(t);
  s.pass(5900);
  assert.equal(s.ended, null);
  s.say('video_health', health(1));
  s.pass(5900);
  assert.equal(s.ended, null);
  s.pass(200);
  assert.ok(s.ended.lost);
});

test('sound is asked for on demand, and late packets of the stream before are not played', (t) => {
  const played = [];
  const sound = { format: {}, accept: (seq) => played.push(seq), reset() {} };
  const s = start(t, { sound, listening: false });
  const sounds = () => s.log().filter(([type]) => /audio/.test(type)).map(([type, p]) => [type, p.stream_id]);
  assert.deepEqual(sounds(), []);
  s.desktop.listening = true;
  assert.deepEqual(sounds(), [['start_audio_stream', 65535]]);
  s.audio(65535, 1);
  s.desktop.listening = false;
  s.desktop.listening = true;
  assert.deepEqual(sounds(), [['stop_audio_stream', 65535], ['start_audio_stream', 65534]]);
  s.audio(65535, 2);
  s.say('audio_stream_status', { stream_id: 65535, state: 'error' });
  s.audio(65534, 1);
  assert.deepEqual(played, [1, 1]);
  assert.equal(s.desktop.hostSound, 'on');
});

test('a fast foreground return waits for health from the restarted stream', (t) => {
  const frames = [];
  const s = start(t, { picture: { stop() {}, accept: (frame) => frames.push(frame) } });
  s.say('video_health', health(1, 81));
  s.desktop.shown({ epoch: 1, seq: 1, key: true });
  assert.ok(s.input.active);
  s.desktop.visible = false;
  s.desktop.visible = true;
  s.log();
  const draw = (epoch) => {
    s.video({ epoch, seq: 2, key: true });
    s.desktop.shown(frames.shift());
    s.input.key('key_a', true);
    assert.ok(!s.log().some(([type, p]) => type === 'input_event' || p?.reason === 'ready'));
  };
  draw(1);
  // Another stream may already have been started and stopped in between.
  s.desktop.visible = false;
  s.desktop.visible = true;
  const stopped = () => s.say('video_stream_status', { stream_id: 0, state: 'stopped', reason: 'stopped_by_client' });
  stopped();
  s.say('video_health', health(2, 82));
  draw(2);
  stopped();
  draw(3);
  s.say('video_health', health(3, 83));
  assert.equal(s.input.epoch, 83);
});

async function relaySound(t) {
  const decoded = [];
  const flushed = [];
  const decoders = [];
  const players = [];
  const saved = {
    AudioContext: globalThis.AudioContext,
    AudioWorkletNode: globalThis.AudioWorkletNode,
    AudioDecoder: globalThis.AudioDecoder,
    EncodedAudioChunk: globalThis.EncodedAudioChunk,
    Audio: globalThis.Audio,
    MediaStream: globalThis.MediaStream,
  };
  globalThis.AudioContext = class { state = 'running'; destination = {}; async resume() {} audioWorklet = { addModule: async () => {} }; };
  globalThis.AudioWorkletNode = class { port = { onmessage: null, postMessage: (data) => flushed.push(data) }; connect() {} disconnect() {} };
  globalThis.AudioDecoder = class {
    state = 'configured';
    closed = false;
    constructor() { decoders.push(this); }
    configure() {}
    decode(chunk) { decoded.push(chunk.data); }
    close() { this.state = 'closed'; this.closed = true; }
  };
  globalThis.EncodedAudioChunk = class { constructor({ data }) { this.data = data; } };
  globalThis.MediaStream = class { constructor(tracks) { this.tracks = tracks; } };
  globalThis.Audio = class {
    muted = false;
    srcObject = null;
    constructor() { players.push(this); }
    play() { return Promise.resolve(); }
  };
  t.after(() => Object.assign(globalThis, saved));
  const sound = new Sound({ codec: 'opus', sampleRate: 48000, numberOfChannels: 2 });
  await sound.unlock();
  return { sound, decoded, flushed, decoders, players };
}

test('muting before first Running or after startup failure sends no invalid stop and unmute starts once', (t) => {
  const assertValidU16 = (messages) => {
    for (const [type, payload] of messages) {
      if (type === 'start_audio_stream' || type === 'stop_audio_stream') {
        assert.ok(Number.isInteger(payload.stream_id) && payload.stream_id >= 0 && payload.stream_id <= 65535,
          `invalid u16 stream_id in ${type}: ${payload.stream_id}`);
      }
    }
  };
  const audioMessages = (s) => {
    const all = s.log();
    assertValidU16(all);
    return all.filter(([type]) => /audio/.test(type)).map(([type, p]) => [type, p.stream_id]);
  };

  // Early mute before first Running, then unmute before Running, then Running twice.
  const early = start(t, { sound: { format: {}, accept() {}, reset() {}, resetStream() {} }, listening: true });
  assert.equal(early.desktop.listening, true);
  assert.deepEqual(audioMessages(early), []);
  early.desktop.listening = false;
  assert.equal(early.desktop.listening, false, 'local mute updates immediately');
  assert.deepEqual(audioMessages(early), [], 'no stop_audio_stream before first request');
  early.desktop.listening = true;
  assert.equal(early.desktop.listening, true);
  assert.deepEqual(audioMessages(early), [], 'unmute before Running waits for Running');
  early.say('video_stream_status', { stream_id: 0, state: 'running' });
  early.say('video_stream_status', { stream_id: 0, state: 'running' });
  assert.deepEqual(audioMessages(early), [['start_audio_stream', 65535]]);

  // Video startup failure followed by mute, then unmute and Running.
  const videoFailed = start(t, { sound: { format: {}, accept() {}, reset() {}, resetStream() {} }, listening: true });
  videoFailed.say('video_stream_status', { stream_id: 0, state: 'error', reason: 'capture-start-failed' });
  videoFailed.desktop.listening = false;
  assert.equal(videoFailed.desktop.listening, false);
  assert.deepEqual(audioMessages(videoFailed), []);
  videoFailed.desktop.listening = true;
  assert.deepEqual(audioMessages(videoFailed), []);
  videoFailed.say('video_stream_status', { stream_id: 0, state: 'running' });
  assert.deepEqual(audioMessages(videoFailed), [['start_audio_stream', 65535]]);

  // Audio startup failure clears only the matching request; mute sends no stop; late stale status cannot clear a replacement.
  for (const terminal of ['error', 'unsupported', 'stopped']) {
    const failed = start(t, { sound: { format: {}, accept() {}, reset() {}, resetStream() {} }, listening: true });
    failed.say('video_stream_status', { stream_id: 0, state: 'running' });
    assert.deepEqual(audioMessages(failed), [['start_audio_stream', 65535]]);
    failed.say('audio_stream_status', { stream_id: 65535, state: terminal });
    if (terminal !== 'stopped') assert.equal(failed.desktop.hostSound, 'failed');
    failed.desktop.listening = false;
    assert.equal(failed.desktop.listening, false);
    assert.deepEqual(audioMessages(failed), [], `no stop after terminal ${terminal}`);
    failed.desktop.listening = true;
    assert.deepEqual(audioMessages(failed), [['start_audio_stream', 65534]]);
    assert.equal(failed.desktop.hostSound, 'on');
    // Late terminal status from old stream 65535 must not clear active 65534.
    failed.say('audio_stream_status', { stream_id: 65535, state: 'error' });
    failed.say('audio_stream_status', { stream_id: 65535, state: 'stopped' });
    assert.equal(failed.desktop.hostSound, 'on');
    failed.say('video_stream_status', { stream_id: 0, state: 'running' });
    assert.deepEqual(audioMessages(failed), [], 'still active after stale status');
    failed.desktop.listening = false;
    assert.deepEqual(audioMessages(failed), [['stop_audio_stream', 65534]]);
  }
});

test('a display switch resets relay audio so a new stream sequence 1 decodes after old 2000', async (t) => {
  const { sound, decoded, flushed, decoders, players } = await relaySound(t);
  const track = { kind: 'audio', id: 'webrtc-audio-1' };
  let trackFailed = 0;
  sound.track(track, () => { trackFailed++; });
  const s = start(t, { sound });
  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  assert.deepEqual(s.log().filter(([type]) => type === 'start_audio_stream'), [['start_audio_stream', { stream_id: 65535 }]]);
  s.audio(65535, 2000);
  assert.equal(decoded.length, 1);
  s.say('display_state', { displays: [display('a', true), display('b')] });
  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  assert.deepEqual(s.log().filter(([type]) => type === 'start_audio_stream'), [['start_audio_stream', { stream_id: 65534 }]]);
  assert.equal(decoders[0].closed, true, 'previous relay decoder is closed');
  assert.ok(flushed.includes(null), 'worklet buffer is flushed');
  assert.equal(players.length, 1);
  assert.deepEqual(players[0].srcObject?.tracks, [track], 'WebRTC audio track stays attached across relay reset');
  assert.equal(trackFailed, 0);
  s.audio(65534, 1);
  assert.equal(decoded.length, 2);
  s.audio(65535, 2001);
  assert.equal(decoded.length, 2);
  s.audio(65534, 2);
  assert.equal(decoded.length, 3);
});

test('hide and show restarts relay audio with first packet, filters delayed old packets, and preserves WebRTC track', async (t) => {
  const { sound, decoded, flushed, decoders, players } = await relaySound(t);
  const track = { kind: 'audio', id: 'webrtc-audio-2' };
  let trackFailed = 0;
  sound.track(track, () => { trackFailed++; });
  const s = start(t, { sound });
  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  assert.deepEqual(s.log().filter(([type]) => type === 'start_audio_stream'), [['start_audio_stream', { stream_id: 65535 }]]);
  s.audio(65535, 2000);
  assert.equal(decoded.length, 1);

  s.desktop.visible = false;
  assert.deepEqual(
    s.log().filter(([type]) => /audio/.test(type)),
    [['stop_audio_stream', { stream_id: 65535 }]],
    'hiding stops the outstanding relay audio stream before discarding its ID',
  );
  // Delayed packets from the previous stream while hidden are ignored.
  s.audio(65535, 2001);
  assert.equal(decoded.length, 1);

  s.desktop.visible = true;
  assert.deepEqual(s.log().filter(([type]) => type === 'start_audio_stream'), [], 'waits for Running after reshow');
  s.audio(65535, 2002);
  assert.equal(decoded.length, 1, 'delayed old packets stay filtered before new stream starts');

  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  assert.deepEqual(s.log().filter(([type]) => type === 'start_audio_stream'), [['start_audio_stream', { stream_id: 65534 }]]);
  assert.equal(decoders[0].closed, true);
  assert.ok(flushed.includes(null));
  assert.deepEqual(players[0].srcObject?.tracks, [track], 'WebRTC audio player survives hide/show relay reset');
  assert.equal(trackFailed, 0);

  // Delayed old packet after new stream adoption is filtered; first packet seq 1 of new stream decodes at once.
  s.audio(65535, 2003);
  assert.equal(decoded.length, 1);
  s.audio(65534, 1);
  assert.equal(decoded.length, 2);
  s.audio(65535, 2004);
  assert.equal(decoded.length, 2);
  s.audio(65534, 2);
  assert.equal(decoded.length, 3);
});

test('recovery via listening resets relay audio and ignores the old stream', async (t) => {
  const { sound, decoded, players } = await relaySound(t);
  const track = { kind: 'audio', id: 'webrtc-audio-3' };
  sound.track(track, () => {});
  const s = start(t, { sound });
  s.say('video_stream_status', { stream_id: 0, state: 'running' });
  s.audio(65535, 2000);
  assert.equal(decoded.length, 1);
  s.log();
  s.desktop.listening = false;
  s.desktop.listening = true;
  assert.deepEqual(s.log().filter(([type]) => type === 'start_audio_stream'), [['start_audio_stream', { stream_id: 65534 }]]);
  assert.deepEqual(players[0].srcObject?.tracks, [track]);
  s.audio(65534, 1);
  assert.equal(decoded.length, 2);
  s.audio(65535, 2001);
  assert.equal(decoded.length, 2);
  s.audio(65534, 2);
  assert.equal(decoded.length, 3);
});

test('a failed display switch and a delayed resume with mute stop the old relay stream and keep audio off', async (t) => {
  // 1. Failed display switch stops the active relay stream immediately so host packets cease.
  {
    const { sound, decoded } = await relaySound(t);
    const s = start(t, { sound });
    s.say('video_stream_status', { stream_id: 0, state: 'running' });
    assert.deepEqual(
      s.log().filter(([type]) => /audio/.test(type)),
      [['start_audio_stream', { stream_id: 65535 }]],
    );
    s.audio(65535, 10);
    assert.equal(decoded.length, 1);

    s.say('display_state', { displays: [display('b', true)], selected_display_id: 'b' });
    assert.deepEqual(
      s.log().filter(([type]) => /audio/.test(type)),
      [['stop_audio_stream', { stream_id: 65535 }]],
      'display switch stops the previous relay stream before discarding its ID',
    );
    s.say('video_stream_status', { stream_id: 0, state: 'error', reason: 'display-unavailable' });
    s.audio(65535, 11);
    assert.equal(decoded.length, 1, 'delayed packets from stopped stream are ignored');

    s.desktop.listening = false;
    assert.equal(s.desktop.listening, false);
    assert.deepEqual(s.log().filter(([type]) => /audio/.test(type)), [], 'no duplicate or invalid stop on mute');

    s.say('video_stream_status', { stream_id: 0, state: 'running' });
    assert.deepEqual(s.log().filter(([type]) => /audio/.test(type)), [], 'audio stays off while muted');
    s.audio(65535, 12);
    assert.equal(decoded.length, 1);
  }

  // 2. Hiding stops the old relay stream; muting during a delayed resume keeps audio off across Running.
  {
    const { sound, decoded } = await relaySound(t);
    const s = start(t, { sound });
    s.say('video_stream_status', { stream_id: 0, state: 'running' });
    assert.deepEqual(
      s.log().filter(([type]) => /audio/.test(type)),
      [['start_audio_stream', { stream_id: 65535 }]],
    );
    s.audio(65535, 2000);
    assert.equal(decoded.length, 1);

    s.desktop.visible = false;
    assert.deepEqual(
      s.log().filter(([type]) => /audio/.test(type)),
      [['stop_audio_stream', { stream_id: 65535 }]],
      'hiding stops the active relay stream immediately',
    );
    s.audio(65535, 2001);
    assert.equal(decoded.length, 1);

    s.desktop.visible = true;
    assert.deepEqual(s.log().filter(([type]) => /audio/.test(type)), []);
    s.desktop.listening = false;
    assert.equal(s.desktop.listening, false);
    assert.deepEqual(s.log().filter(([type]) => /audio/.test(type)), [], 'no invalid stop when muting before resumed Running');

    // Delayed Running arrives while muted: audio must stay off.
    s.say('video_stream_status', { stream_id: 0, state: 'running' });
    assert.deepEqual(s.log().filter(([type]) => /audio/.test(type)), []);
    s.audio(65535, 2002);
    assert.equal(decoded.length, 1);

    // Explicit unmute later starts a fresh stream whose sequence 1 decodes immediately.
    s.desktop.listening = true;
    assert.deepEqual(
      s.log().filter(([type]) => /audio/.test(type)),
      [['start_audio_stream', { stream_id: 65534 }]],
    );
    s.audio(65534, 1);
    assert.equal(decoded.length, 2);
  }
});
