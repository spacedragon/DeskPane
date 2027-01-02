import assert from 'node:assert/strict';
import test from 'node:test';
import { charKey, Input, keyName, Wheel } from '../../web/js/input.js';

function start(options) {
  const sent = [];
  const input = new Input((type, payload) => sent.push([type, payload]), options);
  input.allow(7);
  const log = () => sent.splice(0).map(([type, p]) => {
    if (type !== 'input_event') return `${type}:${p.reason}`;
    const { kind, key, button, pressed } = p.event;
    return kind === 'key' || kind === 'mouse_button' ? `${pressed ? '+' : '-'}${key ?? button}` : kind;
  });
  return { input, sent, log };
}

test('browser key codes become protocol keys', () => {
  for (const [event, name] of [
    [{ code: 'KeyA' }, 'key_a'], [{ code: 'Digit0' }, 'digit0'], [{ code: 'F12' }, 'f12'],
    [{ code: 'PageUp' }, 'page_up'], [{ code: 'BracketLeft' }, 'bracket_left'], [{ code: 'MetaRight' }, 'meta_right'],
    [{ code: 'Numpad7', key: '7' }, 'digit7'], [{ code: 'Numpad7', key: 'Home' }, 'home'],
    [{ code: 'NumpadEnter', key: 'Enter' }, 'enter'], [{ code: 'NumpadAdd', key: '+' }, null],
    [{ code: 'F13' }, null], [{ code: '' }, null], [{ code: 'Fn' }, null],
  ]) assert.equal(keyName(event), name, JSON.stringify(event));
});

test('nothing is sent without control and a picture', () => {
  const { input, sent } = start();
  input.allow(null);
  sent.length = 0;
  input.key('key_a', true);
  input.button('left', true);
  input.move(0.5, 0.5);
  input.wheel(0, 120);
  input.tap('escape');
  input.release('window_blur');
  assert.deepEqual(sent, []);
});

test('numbers rise and every event names the picture', () => {
  const { input, sent } = start();
  input.move(-1, 2);
  input.key('key_a', true);
  input.allow(8);
  input.key('key_b', true);
  const events = sent.filter(([type]) => type === 'input_event').map(([, p]) => p);
  assert.deepEqual(events.map((e) => [e.seq, e.video_epoch]), [[1, 7], [2, 7], [3, 8]]);
  assert.deepEqual(events[0].event, { kind: 'mouse_move_abs', x: 0, y: 1 });
});

test('a lost picture or focus releases what is held, once', () => {
  const { input, log } = start();
  input.key('shift_left', true);
  input.button('left', true);
  input.allow(null, 'signal_lost');
  assert.deepEqual(log(), ['+shift_left', '+left', 'release_all_input:signal_lost']);
  input.allow(8);
  // The real release arrives after focus came back. It has no press any more.
  input.key('shift_left', false);
  input.buttons(0);
  assert.deepEqual(log(), []);
});

test('Command shortcuts of a Mac arrive as Control and never stick', () => {
  const { input, log } = start({ mac: true });
  input.key('meta_left', true);
  input.key('key_c', true);
  input.key('key_v', true);
  // macOS sends no key up for C and V here.
  input.key('meta_left', false);
  assert.deepEqual(log(), ['+control_left', '+key_c', '-key_c', '+key_v', '-key_v', '-control_left']);
  input.key('meta_left', true);
  input.key('key_q', true);
  input.key('meta_left', false);
  assert.deepEqual(log(), [], 'a shortcut of the Mac itself is not typed');
});

test('Mac Host receives Command and Control separately even when macOS omits a key up', () => {
  const { input, log } = start({ mac: true });
  input.macosHost = true;
  input.key('meta_left', true);
  input.key('key_c', true);
  input.key('meta_left', false);
  input.key('control_left', true);
  input.key('key_c', true);
  input.key('key_c', false);
  input.key('control_left', false);
  assert.deepEqual(log(), ['+meta_left', '+key_c', '-key_c', '-meta_left',
    '+control_left', '+key_c', '-key_c', '-control_left']);
});

test('other systems forward their Windows key', () => {
  const { input, log } = start();
  input.key('meta_left', true);
  input.key('key_d', true);
  input.key('key_d', false);
  input.key('meta_left', false);
  assert.deepEqual(log(), ['+meta_left', '+key_d', '-key_d', '-meta_left']);
});

test('the Win key of the key bar is one, also on a phone from Apple', () => {
  const { input, log } = start({ mac: true });
  input.modifier('meta_left', true);
  assert.ok(input.held('meta_left'));
  input.tap('key_r');
  input.modifier('meta_left', false);
  assert.deepEqual(log(), ['+meta_left', '+key_r', '-key_r', '-meta_left']);
  assert.ok(!input.held('meta_left'));
  input.tap('key_r');
  assert.deepEqual(log(), ['+key_r', '-key_r'], 'nothing lingers');
  // A real Command key keeps its meaning.
  input.key('meta_left', true);
  input.key('key_c', true);
  input.key('meta_left', false);
  assert.deepEqual(log(), ['+control_left', '+key_c', '-key_c', '-control_left']);
});

test('left Ctrl+Alt alone gives the keyboard back, shortcuts and AltGr do not', () => {
  const run = (...keys) => {
    const { input } = start();
    return keys.some(([name, down]) => input.key(name, down));
  };
  const [ctrl, alt] = ['control_left', 'alt_left'];
  assert.ok(run([ctrl, true], [alt, true], [alt, false]));
  assert.ok(run([alt, true], [ctrl, true], [ctrl, false]));
  assert.ok(!run([ctrl, true], [alt, true], ['delete', true], ['delete', false], [alt, false], [ctrl, false]));
  assert.ok(!run([ctrl, true], ['alt_right', true], ['alt_right', false], [ctrl, false]));
  assert.ok(!run([ctrl, true], [ctrl, false]));
});

test('text becomes US keys and the rest is returned', () => {
  const { input, log } = start();
  assert.equal(input.type('aB1!é中'), 'é中');
  assert.deepEqual(log(), ['+key_a', '-key_a', '+shift_left', '+key_b', '-key_b', '-shift_left',
    '+digit1', '-digit1', '+shift_left', '+digit1', '-digit1', '-shift_left']);
  for (let c = 32; c < 127; c++) assert.ok(charKey(String.fromCharCode(c)), String.fromCharCode(c));
  assert.deepEqual(charKey('“'), ['quote', true]);
});

test('keys that are held already stay held after a tap', () => {
  const { input, log } = start();
  input.key('control_left', true);
  input.tap('control_left', 'alt_left', 'delete');
  assert.deepEqual(log(), ['+control_left', '+alt_left', '+delete', '-delete', '-alt_left']);
});

test('buttons follow the state of the browser', () => {
  const { input, log } = start();
  input.buttons(1);
  input.buttons(3);
  input.buttons(2);
  input.buttons(0);
  assert.deepEqual(log(), ['+left', '+right', '-left', '-right']);
});

test('small wheel steps add up in whole units, away from the user is positive', () => {
  const wheel = new Wheel();
  assert.deepEqual(wheel.add({ deltaX: 0, deltaY: 100, deltaMode: 0 }), [0, -120]);
  assert.deepEqual(wheel.add({ deltaX: 0, deltaY: -3, deltaMode: 1 }), [0, 120]);
  let sum = 0;
  for (let i = 0; i < 100; i++) sum += wheel.add({ deltaX: 0, deltaY: 0.5, deltaMode: 0 })[1];
  assert.ok(Math.abs(sum + 60) <= 1, String(sum));
});

test('a mouse button from before control changed has to be pressed again', () => {
  for (const before of [null, 7]) {
    const { input, log } = start();
    input.allow(before);
    input.buttons(1);
    input.allow(null);
    input.allow(7);
    log();
    input.buttons(1);
    input.buttons(3);
    assert.deepEqual(log(), ['+right'], 'only the button that went down now');
    input.buttons(0);
    input.buttons(1);
    input.buttons(0);
    assert.deepEqual(log(), ['-right', '+left', '-left']);
  }
});

test('a key that was held before control changed does not repeat into it', () => {
  const { input, log } = start();
  input.key('key_w', true);
  input.key('key_w', true, true);
  input.allow(null);
  input.allow(8);
  log();
  input.key('key_w', true, true);
  input.key('key_w', false);
  assert.deepEqual(log(), []);
  input.key('key_w', true);
  assert.deepEqual(log(), ['+key_w']);
});

test('a key of the typing field repeats only under the control it went down in', () => {
  const { input } = start();
  assert.ok(input.fresh('KeyA', false));
  assert.ok(input.fresh('KeyA', true));
  assert.ok(!input.fresh('Backspace', true), 'it went down elsewhere');
  input.allow(null);
  assert.ok(input.fresh('KeyB', false));
  input.allow(7);
  assert.ok(!input.fresh('KeyA', true));
  assert.ok(!input.fresh('KeyB', true));
  assert.ok(input.fresh('KeyA', false));
  assert.ok(input.fresh('KeyA', true));
  input.release('window_blur');
  assert.ok(!input.fresh('KeyA', true));
});
