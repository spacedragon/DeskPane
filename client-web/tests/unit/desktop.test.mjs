import assert from 'node:assert/strict';
import test from 'node:test';
import { Desktop } from '../../web/js/desktop.js';
import { Input } from '../../web/js/input.js';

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
      capabilities: { video_stream: true, video_visibility: true, video_policy: true, audio_stream: true }, ...welcome,
    },
    send: (type, payload) => sent.push([type, payload]),
    listen: (on) => { host = on; },
    rtt: () => 5,
    close: () => sent.push(['closed']),
  };
  const picture = { accept() {}, stop() {}, lost() {}, confirmHealth() {} };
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

const status = (s, state, reason) => s.say('video_stream_status', { stream_id: 0, state, reason });

test('a failed relay picture restarts while sound and health keep the visit alive', (t) => {
  const played = [];
  const sound = { format: {}, accept: (seq) => played.push(seq), reset() {} };
  const s = start(t, { sound, control: false });
  status(s, 'running');
  s.say('video_health', health(1));
  s.desktop.shown({ epoch: 1, seq: 1, key: true });
  s.log();
  status(s, 'error');
  status(s, 'stopped', 'stopped_by_client');
  for (let i = 1; i <= 4; i++) {
    s.say('video_health', health(null, null));
    s.audio(65535, i);
    s.pass(250);
  }
  assert.deepEqual(s.log().filter(([type]) => type.startsWith('start_')).map(([type]) => type), ['start_stream']);
  assert.deepEqual(played, [1, 2, 3, 4]);
  assert.equal(s.ended, null);
  assert.ok(!s.desktop.picturing);
  status(s, 'running');
  s.say('video_health', health(2));
  s.desktop.shown({ epoch: 2, seq: 1, key: true });
  assert.ok(s.desktop.picturing && !s.input.active);
});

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

function holding(t, independent = true) {
  const s = start(t, { welcome: { capabilities: { video_stream: true, video_visibility: true, desktop_input: independent } } });
  s.say('video_health', health(1, 81));
  s.desktop.shown({ epoch: 1, seq: 0, key: true });
  s.input.key('key_a', true);
  s.log();
  return s;
}

test('a stream error releases held input and fences old health, pictures and status', (t) => {
  const s = holding(t);
  s.say('video_stream_status', { stream_id: 1, state: 'error' });
  assert.ok(s.input.held('key_a'));
  status(s, 'error');
  status(s, 'error');
  assert.deepEqual(s.log().map(([type]) => type), ['release_all_input', 'control_state', 'stop_stream']);
  assert.ok(!s.input.active && !s.input.held('key_a'));
  s.pass(500);
  status(s, 'error'); // queued before the stop reply
  s.say('video_health', health(1, 81));
  s.desktop.shown({ epoch: 1, seq: 2, key: true });
  s.input.key('key_a', false);
  assert.deepEqual(s.log().map(([type]) => type), ['start_stream']);
  status(s, 'stopped', 'stopped_by_client');
  s.say('video_health', health(2, 82));
  s.desktop.shown({ epoch: 1, seq: 3, key: true });
  s.input.key('key_b', true);
  assert.deepEqual(s.log(), []);
  s.desktop.shown({ epoch: 2, seq: 1, key: true });
  s.input.key('key_b', true);
  s.input.key('key_b', false);
  const keys = s.log().filter(([type]) => type === 'input_event');
  assert.deepEqual(keys.map(([, p]) => [p.video_epoch, p.event.pressed]), [[82, true], [82, false]]);
});

test('failure retries back off, stop even with intermittent frames and allow one explicit restart', (t) => {
  const s = start(t, { control: false });
  s.log();
  for (const [epoch, delay] of [[1, 500], [2, 2000]]) {
    status(s, 'error');
    status(s, 'stopped', 'stopped_by_client');
    s.pass(delay - 1);
    assert.deepEqual(s.log().map(([type]) => type), ['stop_stream']);
    s.pass(1);
    assert.deepEqual(s.log().map(([type]) => type), ['start_stream']);
    status(s, 'running');
    s.say('video_health', health(epoch));
    s.desktop.shown({ epoch, seq: 1, key: true });
    s.log();
  }
  status(s, 'error');
  status(s, 'stopped', 'stopped_by_client');
  status(s, 'running');
  s.pass(5000);
  assert.ok(s.desktop.videoInterrupted);
  assert.deepEqual(s.log().map(([type]) => type), ['stop_stream']);
  s.desktop.visible = false;
  s.desktop.visible = true;
  assert.ok(s.desktop.videoInterrupted && !s.log().some(([type]) => type === 'start_stream'));
  s.desktop.retryVideo();
  s.desktop.retryVideo();
  assert.deepEqual(s.log().map(([type]) => type), ['start_stream']);
  assert.ok(!s.desktop.videoInterrupted);
  for (let i = 0; i < 10; i++) {
    s.say('video_health', health(null, null));
    s.pass(1000);
  }
  assert.ok(s.desktop.videoInterrupted, 'even a silent restart must end');
  assert.equal(s.ended, null);
});

test('unsupported and explained failures wait for the user, protection stays Host-managed', (t) => {
  for (const state of ['unsupported', 'error', 'secure_desktop_protected']) {
    const s = start(t);
    s.log();
    status(s, state, 'deskpane:video_unavailable_host');
    s.pass(5000);
    assert.equal(s.desktop.videoInterrupted, state !== 'secure_desktop_protected');
    assert.ok(!s.log().some(([type]) => type === 'start_stream'));
  }
});

for (const path of ['backoff', 'automatic', 'manual']) {
  test('foreground gives ' + path + ' recovery a fresh deadline even with continuing health', (t) => {
    const s = holding(t);
    status(s, path === 'manual' ? 'unsupported' : 'error');
    status(s, 'stopped', 'stopped_by_client');
    if (path === 'manual') s.desktop.retryVideo();
    if (path !== 'backoff') s.pass(2500);
    s.desktop.visible = false;
    if (path !== 'backoff') status(s, 'stopped', 'stopped_by_client');
    s.log();
    s.pass(30_000);
    assert.deepEqual(s.log(), []);
    s.desktop.visible = true;
    status(s, 'running');
    for (const ms of [5000, 4999]) {
      s.say('video_health', health(5, 6));
      s.pass(ms);
    }
    assert.deepEqual(s.log().map(([type]) => type), ['start_stream']);
    assert.ok(!s.desktop.videoInterrupted && !s.input.active);
    s.pass(1);
    assert.ok(s.desktop.videoInterrupted);
    assert.equal(s.ended, null);
  });
}

for (const change of ['codec', 'display']) {
  test('replacing the ' + change + ' fences old health and input during recovery', (t) => {
    const s = holding(t);
    status(s, 'error');
    status(s, 'stopped', 'stopped_by_client');
    s.pass(500);
    status(s, 'starting');
    s.say('video_health', health(5, 6));
    if (change === 'codec') s.desktop.decoderFailed('h264');
    else {
      s.desktop.selectDisplay('b');
      s.say('display_state', { displays: [display('b')], selected_display_id: 'b', layout_revision: 2 });
    }
    s.log();
    const epoch = change === 'codec' ? 5 : 7;
    s.say('video_health', health(epoch, 8));
    s.desktop.shown({ epoch, seq: 5, key: true });
    s.input.key('key_w', true);
    assert.deepEqual(s.log(), []);
    assert.ok(!s.desktop.picturing && !s.input.active);
    status(s, 'stopped', 'stopped_by_client');
    status(s, 'starting');
    status(s, 'running');
    for (let i = 0; i < 10; i++) {
      s.say('video_health', health(9, 10));
      s.pass(1000);
    }
    assert.ok(s.desktop.videoInterrupted);
  });
}

test('leaving, hiding or changing the display cancels the pending video restart', (t) => {
  for (const action of ['leave', 'hide', 'switch']) {
    const s = holding(t);
    status(s, 'error');
    s.log();
    if (action === 'leave') s.desktop.stop();
    if (action === 'hide') s.desktop.visible = false;
    if (action === 'switch') s.desktop.selectDisplay('b');
    status(s, 'stopped', 'stopped_by_client');
    status(s, 'error');
    s.pass(2500);
    assert.ok(!s.log().some(([type]) => type === 'start_stream'));
    if (action === 'switch') {
      for (const revision of [2, 2, 1]) {
        s.say('display_state', { displays: [display('b')], selected_display_id: 'b', layout_revision: revision });
      }
      s.pass(2500);
      assert.deepEqual(s.log().map(([type, p]) => [type, p.target.display_id]), [['start_stream', 'b']]);
    }
  }
});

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
  assert.deepEqual(s.log().map(([type, p]) => [type, p.target?.display_id]), [
    ['stop_stream', undefined], ['start_stream', 'b'],
  ]);
  status(s, 'stopped', 'stopped_by_client');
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
  assert.deepEqual(s.log().map(([type, p]) => [type, p.codec_prefs]), [
    ['stop_stream', undefined], ['start_stream', ['hevc']],
  ]);
  status(s, 'stopped', 'stopped_by_client');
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
  const s = start(t);
  s.say('video_health', health(1, 81));
  s.desktop.shown({ epoch: 1, seq: 1, key: true });
  assert.ok(s.input.active);
  s.desktop.visible = false;
  s.desktop.visible = true;
  s.log();
  const draw = (epoch) => {
    s.desktop.shown({ epoch, seq: 2, key: true });
    s.input.key('key_a', true);
    assert.ok(!s.desktop.picturing);
    assert.ok(!s.log().some(([type, p]) => type === 'input_event' || type === 'video_presented' || p?.reason === 'ready'));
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
  assert.ok(!s.input.active);
  s.desktop.shown({ epoch: 3, seq: 2, key: true });
  assert.equal(s.input.epoch, 83);
});
