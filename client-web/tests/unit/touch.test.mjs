import assert from 'node:assert/strict';
import test from 'node:test';
import { Touch } from '../../web/js/touch.js';

function start(direct = false) {
  const seen = [];
  let timer = null;
  const round = (v) => (typeof v === 'number' ? Math.round(v * 100) / 100 : v);
  const act = new Proxy({}, { get: (_, name) => (...args) => seen.push([name, ...args.map(round)].join(' ')) });
  const touch = new Touch(act, {
    direct, later: (f) => (timer = f), cancel: () => { timer = null; },
  });
  return { touch, log: () => seen.splice(0), hold: () => timer?.() };
}

test('touchpad: tap clicks, slide moves, two fingers tap right', () => {
  const { touch, log } = start();
  touch.down(1, 100, 100, 0);
  touch.up(1, 80);
  assert.deepEqual(log(), ['click left']);
  touch.down(1, 100, 100, 1000);
  touch.move(1, 120, 100);
  touch.move(1, 125, 104);
  touch.up(1, 1200);
  assert.deepEqual(log(), ['moveBy 20 0', 'moveBy 5 4']);
  touch.down(1, 100, 100, 2000);
  touch.down(2, 180, 100, 2010);
  touch.up(1, 2080);
  touch.up(2, 2090);
  assert.deepEqual(log(), ['click right']);
});

test('touchpad: tap and slide drags, so does holding', () => {
  const { touch, log, hold } = start();
  touch.down(1, 100, 100, 0);
  touch.up(1, 50);
  touch.down(1, 100, 100, 150);
  touch.move(1, 130, 100);
  touch.up(1, 400);
  assert.deepEqual(log(), ['click left', 'press left', 'moveBy 30 0', 'lift left']);
  touch.down(1, 100, 100, 2000);
  hold();
  touch.move(1, 101, 100);
  touch.up(1, 3000);
  assert.deepEqual(log(), ['press left', 'moveBy 1 0', 'lift left']);
});

test('two fingers scroll or zoom, never both, and never click afterwards', () => {
  const { touch, log } = start();
  touch.down(1, 100, 100, 0);
  touch.down(2, 200, 100, 5);
  touch.move(1, 100, 130);
  touch.move(2, 200, 130);
  touch.up(1, 100);
  touch.move(2, 260, 130);
  touch.up(2, 110);
  assert.ok(log().every((action) => action.startsWith('scroll')));
  touch.down(1, 100, 100, 1000);
  touch.down(2, 200, 100, 1005);
  touch.move(2, 250, 100);
  assert.deepEqual(log(), ['zoom 1.5 175 100', 'pan 25 0']);
  touch.reset();
  assert.deepEqual(log(), []);
});

test('direct: the pointer is under the finger, holding is a right click', () => {
  const { touch, log, hold } = start(true);
  touch.down(1, 10, 20, 0);
  touch.up(1, 60);
  assert.deepEqual(log(), ['moveTo 10 20', 'click left']);
  touch.down(1, 10, 20, 1000);
  hold();
  touch.up(1, 1700);
  assert.deepEqual(log(), ['moveTo 10 20', 'click right']);
  touch.down(1, 10, 20, 3000);
  touch.move(1, 40, 20);
  touch.up(1, 3100);
  assert.deepEqual(log(), ['moveTo 10 20', 'moveTo 10 20', 'press left', 'moveTo 40 20', 'lift left']);
});

test('a second finger or the system ends a drag', () => {
  const { touch, log } = start(true);
  touch.down(1, 10, 20, 0);
  touch.move(1, 40, 20);
  log();
  touch.down(2, 80, 20, 50);
  assert.deepEqual(log(), ['lift left']);
  touch.reset();
  touch.down(1, 10, 20, 1000);
  touch.move(1, 40, 20);
  touch.reset();
  assert.equal(log().at(-1), 'lift left');
});
