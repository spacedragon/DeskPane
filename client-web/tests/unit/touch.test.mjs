import assert from 'node:assert/strict';
import test from 'node:test';
import { Input } from '../../web/js/input.js';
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
  touch.move(2, 225, 100);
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

test('direct: a finger beside the picture presses nothing', () => {
  const { touch, log, hold } = start(true);
  touch.down(1, 5, 5, 0, false);
  touch.up(1, 60);
  touch.down(1, 5, 5, 1000, false);
  hold();
  touch.up(1, 1700);
  touch.down(1, 5, 5, 3000, false);
  touch.move(1, 80, 80);
  touch.up(1, 3300);
  assert.deepEqual(log(), []);
  // Two fingers still zoom, but their tap has no place to click.
  touch.down(1, 5, 5, 5000, false);
  touch.down(2, 105, 5, 5010);
  touch.up(1, 5050);
  touch.up(2, 5060);
  assert.deepEqual(log(), []);
  touch.down(1, 0, 5, 6000, false);
  touch.down(2, 100, 5, 6010);
  touch.move(2, 125, 5);
  touch.move(2, 150, 5);
  assert.deepEqual(log(), ['zoom 1.5 75 5', 'pan 25 0']);
});

test('the finger that stays after a two-finger touch presses nothing', () => {
  for (const direct of [true, false]) {
    const { touch, log } = start(direct);
    if (!direct) { touch.down(1, 50, 50, 0); touch.up(1, 50); }
    touch.down(1, 50, 50, 100, true);
    touch.down(2, 0, 5, 110, false);
    log();
    touch.up(1, 150);
    touch.move(2, 60, 60);
    touch.move(2, 90, 90);
    touch.up(2, 400);
    assert.deepEqual(log(), []);
  }
});

test('direct: a drag that began on the picture ends beside it', () => {
  const { touch, log } = start(true);
  touch.down(1, 10, 10, 0, true);
  touch.move(1, 10, 40);
  touch.move(1, 10, 900);
  touch.up(1, 400);
  assert.deepEqual(log(), ['moveTo 10 10', 'moveTo 10 10', 'press left', 'moveTo 10 40', 'moveTo 10 900', 'lift left']);
});

test('touchpad: the finger may be anywhere', () => {
  const { touch, log } = start();
  touch.down(1, 5, 5, 0, false);
  touch.up(1, 60);
  assert.deepEqual(log(), ['click left']);
});

test('two fingers in line scroll along it, whichever reports first', () => {
  for (const order of [[1, 2], [2, 1]]) {
    for (const [dx, dy] of [[0, 1], [0, -1], [1, 0]]) {
      const { touch, log } = start();
      const at = (id, way) => [200 + dx * way + (id - 1) * dx * 100, 300 + dy * way + (id - 1) * dy * 100];
      touch.down(1, ...at(1, 0), 0);
      touch.down(2, ...at(2, 0), 5);
      for (const way of [20, 40, 60]) for (const id of order) touch.move(id, ...at(id, way));
      const seen = log().map((action) => action.split(' '));
      assert.ok(seen.every(([name]) => name === 'scroll'), seen.join(' | '));
      const sum = (i) => seen.reduce((all, action) => all + Number(action[i]), 0);
      assert.deepEqual([sum(1), sum(2)], [dx * 60, dy * 60], 'nothing of the way is lost');
    }
  }
});

test('a pinch zooms with both fingers or with one at rest', () => {
  for (const moving of [[1], [2], [1, 2], [2, 1]]) {
    const { touch, log } = start();
    touch.down(1, 100, 100, 0);
    touch.down(2, 100, 200, 5);
    for (const way of [15, 30, 45]) for (const id of moving) touch.move(id, 100, id === 1 ? 100 - way : 200 + way);
    const seen = log();
    assert.ok(seen.length && seen.every((action) => /^(zoom|pan)/.test(action)), seen.join(' | '));
    const factor = seen.filter((action) => action.startsWith('zoom')).reduce((all, action) => all * action.split(' ')[1], 1);
    assert.ok(Math.abs(factor - (1 + 0.45 * moving.length)) < 0.03, `${factor}`);
  }
});

/** Touches that reach the real rules for input. */
function controlled(direct) {
  const sent = [];
  let timer = null;
  let zoomed = 0;
  let panned = 0;
  const input = new Input((type, p) => {
    if (p.event?.kind === 'mouse_wheel') sent.push('wheel');
    if (p.event?.kind === 'mouse_button') sent.push(`${p.event.pressed ? '+' : '-'}${p.event.button}`);
  });
  const touch = new Touch({
    moveBy() {}, moveTo() {}, pan() { panned++; }, zoom() { zoomed++; },
    scroll: (dx, dy) => input.wheel(dx, dy),
    press: (button) => input.button(button, true),
    lift: (button) => input.button(button, false),
    click: (button) => { input.button(button, true); input.button(button, false); },
  }, { direct, turn: () => input.turn, later: (f) => (timer = f), cancel: () => { timer = null; } });
  return { input, touch, hold: () => timer?.(), log: () => sent.splice(0), zoomed: () => zoomed, panned: () => panned };
}

test('a touch from before control changed presses nothing afterwards', () => {
  for (const direct of [true, false]) {
    // Down while paused, or down while controlling and paused in between. Control may name the same desktop again.
    for (const before of [null, 7]) {
      const change = (input) => { input.allow(null); input.allow(7); };
      const gestures = {
        tap: ({ input, touch }) => { touch.down(1, 50, 50, 0); change(input); touch.up(1, 60); },
        hold: ({ input, touch, hold }) => { touch.down(1, 50, 50, 0); change(input); hold(); touch.move(1, 90, 90); touch.up(1, 900); },
        drag: ({ input, touch }) => { touch.down(1, 50, 50, 0); change(input); touch.move(1, 90, 90); touch.up(1, 300); },
        'right tap': ({ input, touch }) => { touch.down(1, 50, 50, 0); change(input); touch.down(2, 90, 50, 20); touch.up(1, 60); touch.up(2, 70); },
      };
      for (const [name, gesture] of Object.entries(gestures)) {
        const all = controlled(direct);
        all.input.allow(before);
        gesture(all);
        assert.deepEqual(all.log(), [], `${name}, direct ${direct}, before ${before}`);
        all.touch.down(1, 50, 50, 5000);
        all.touch.up(1, 5060);
        assert.deepEqual(all.log(), ['+left', '-left'], `a new tap after ${name}`);
      }
    }
  }
});

test('a drag that control interrupted is not taken up again', () => {
  const { input, touch, log } = controlled(true);
  input.allow(7);
  touch.down(1, 50, 50, 0);
  touch.move(1, 90, 90);
  input.allow(null);
  input.allow(8);
  touch.move(1, 120, 120);
  touch.up(1, 300);
  assert.deepEqual(log(), ['+left']);
});

test('two fingers zoom while control is paused and across its return', () => {
  const { input, touch, log, zoomed } = controlled(true);
  touch.down(1, 100, 100, 0);
  touch.down(2, 200, 100, 5);
  touch.move(2, 230, 100);
  touch.move(2, 260, 100);
  const paused = zoomed();
  assert.ok(paused > 0);
  input.allow(7);
  touch.move(2, 300, 100);
  assert.ok(zoomed() > paused);
  touch.up(1, 100);
  touch.up(2, 110);
  assert.deepEqual(log(), []);
});

test('a pinch of one report still zooms once a finger lifts', () => {
  for (const [direct, inside] of [[false, true], [true, true], [true, false]]) {
    for (const first of [1, 2]) {
      const { touch, log } = start(direct);
      touch.down(1, 100, 100, 0, inside);
      touch.down(2, 200, 100, 5, inside);
      log();
      touch.move(2, 250, 100);
      touch.up(first, 100, first === 1 ? 100 : 250, 100);
      touch.up(3 - first, 110, first === 1 ? 250 : 100, 100);
      assert.deepEqual(log(), ['zoom 1.5 175 100', 'pan 25 0'], `finger ${first} lifts first`);
    }
  }
});

test('a short scroll stays one, whichever finger lifts first', () => {
  for (const [a, b] of [[1, 2], [2, 1]]) {
    const { touch, log } = start();
    const y = (id) => (id === 1 ? 100 : 200);
    const begin = () => { touch.down(1, 100, 100, 0); touch.down(2, 100, 200, 5); };
    const lift = (...ids) => ids.forEach((id) => touch.up(id, 100, 100, y(id) + 20));
    for (const [name, moves, lifts] of [
      ['both reported', [a, b], [a, b]],
      ['only the first reported, the other lifts first', [a], [b, a]],
      ['only the first reported and lifts first', [a], [a, b]],
      ['only the lifts tell', [], [a, b]],
    ]) {
      begin();
      for (const id of moves) touch.move(id, 100, y(id) + 20);
      lift(...lifts);
      assert.deepEqual(log(), ['scroll 0 20'], name);
    }
    // The second finger reports only after the first has left.
    begin();
    touch.move(a, 100, y(a) + 20);
    touch.up(a, 100, 100, y(a) + 20);
    touch.move(b, 100, y(b) + 20);
    touch.move(b, 100, y(b) + 60);
    touch.up(b, 200, 100, y(b) + 60);
    assert.deepEqual(log(), ['scroll 0 20'], 'one finger alone does not scroll on');
  }
});

test('a finger that lands decides what the one that left had begun', () => {
  const { touch, log } = start();
  touch.down(1, 100, 100, 0);
  touch.down(2, 200, 100, 5);
  touch.move(2, 250, 100);
  touch.up(2, 50, 250, 100);
  touch.down(3, 200, 100, 80);
  assert.deepEqual(log(), ['zoom 1.5 175 100', 'pan 25 0']);
  touch.move(3, 200, 130);
  touch.move(1, 100, 130);
  assert.deepEqual(log(), ['scroll 0 30'], 'a gesture of its own');
});

test('a tap from before control changed does not turn the next touch into a drag', () => {
  for (const before of [null, 7]) {
    const { input, touch, log } = controlled(false);
    input.allow(before);
    touch.down(1, 50, 50, 0);
    touch.up(1, 60);
    input.allow(null);
    input.allow(8);
    log();
    touch.down(1, 50, 50, 150);
    touch.move(1, 90, 90);
    touch.up(1, 300);
    assert.deepEqual(log(), [], `before ${before}`);
    touch.down(1, 50, 50, 1000);
    touch.up(1, 1060);
    touch.down(1, 50, 50, 1150);
    touch.move(1, 90, 90);
    touch.up(1, 1300);
    assert.deepEqual(log(), ['+left', '-left', '+left', '-left'], 'tap and drag in one turn');
  }
});

test('two fingers from before control changed do not scroll afterwards', () => {
  for (const direct of [true, false]) {
    for (const before of [null, 7]) {
      for (const [name, paused, resumed] of [
        ['only lifts after it', [20], []], ['begins after it', [], [20, 40]], ['goes on after it', [20, 40], [60, 80]],
      ]) {
        const { input, touch, log } = controlled(direct);
        input.allow(before);
        const to = (way) => { touch.move(1, 100, 100 + way); touch.move(2, 100, 200 + way); };
        touch.down(1, 100, 100, 0);
        touch.down(2, 100, 200, 5);
        input.allow(null);
        if (name === 'only lifts after it') touch.move(1, 100, 120);
        else paused.forEach(to);
        input.allow(7);
        resumed.forEach(to);
        const end = 100 + ([...paused, ...resumed].at(-1));
        touch.up(1, 100, 100, end);
        touch.up(2, 110, 100, end + 100);
        assert.deepEqual(log(), [], `${name}, direct ${direct}, before ${before}`);
        touch.down(1, 100, 100, 1000);
        touch.down(2, 100, 200, 1005);
        to(20);
        touch.up(1, 1100, 100, 120);
        touch.up(2, 1110, 100, 220);
        assert.deepEqual(log(), ['wheel'], 'a new gesture scrolls');
      }
    }
  }
});

test('a pinch that began while paused still zooms and pans after it', () => {
  const { input, touch, log, zoomed, panned } = controlled(true);
  touch.down(1, 100, 100, 0);
  touch.down(2, 200, 100, 5);
  touch.move(2, 250, 100);
  input.allow(7);
  touch.up(1, 100, 100, 100);
  touch.up(2, 110, 250, 100);
  assert.deepEqual([zoomed(), panned(), log()], [1, 1, []]);
});

test('where two fingers leave decides between a pinch, a scroll and a tap', () => {
  for (const direct of [true, false]) {
    for (const [first, second] of [[1, 2], [2, 1]]) {
      const run = (one, two) => {
        const { touch, log } = start(direct);
        const end = { 1: one, 2: two };
        touch.down(1, 100, 100, 0);
        touch.down(2, 200, 100, 10);
        log();
        touch.up(first, 80, ...end[first]);
        touch.up(second, 95, ...end[second]);
        return log();
      };
      const name = `direct ${direct}, finger ${first} first`;
      assert.deepEqual(run([100, 100], [250, 100]), ['zoom 1.5 175 100', 'pan 25 0'], name);
      assert.deepEqual(run([50, 100], [200, 100]), ['zoom 1.5 125 100', 'pan -25 0'], name);
      assert.deepEqual(run([100, 140], [200, 140]), ['scroll 0 40'], name);
      assert.deepEqual(run([100, 100], [200, 100]), ['click right'], name);
      assert.deepEqual(run([103, 100], [200, 104]), ['click right'], `${name}, a little unsteady`);
    }
  }
});

test('one finger that leaves elsewhere has moved, not tapped', () => {
  const touchpad = start();
  touchpad.touch.down(1, 100, 100, 0);
  touchpad.touch.up(1, 80, 140, 100);
  assert.deepEqual(touchpad.log(), ['moveBy 40 0']);
  const direct = start(true);
  direct.touch.down(1, 100, 100, 0);
  direct.touch.up(1, 80, 140, 100);
  assert.deepEqual(direct.log(), ['moveTo 100 100', 'moveTo 100 100', 'press left', 'moveTo 140 100', 'lift left']);
  direct.touch.down(1, 100, 100, 1000);
  direct.touch.up(1, 1080, 103, 100);
  assert.deepEqual(direct.log(), ['moveTo 100 100', 'click left']);
});

/** Two fingers 100 px apart that spread by `one` and `two`, or close if negative. */
function spread(direct, one, two, { moves = [], lifts = [1, 2], ms = 90 } = {}) {
  const { touch, log } = start(direct);
  const end = { 1: [100 - one, 100], 2: [200 + two, 100] };
  touch.down(1, 100, 100, 0);
  touch.down(2, 200, 100, 10);
  log();
  for (const id of moves) touch.move(id, ...end[id]);
  touch.up(lifts[0], ms - 10, ...end[lifts[0]]);
  touch.up(lifts[1], ms, ...end[lifts[1]]);
  return log();
}

test('two fingers that change their distance by more than 16 px pinch, however little each moves', () => {
  for (const direct of [true, false]) {
    for (const moves of [[], [1, 2], [2, 1], [1], [2]]) {
      for (const lifts of [[1, 2], [2, 1]]) {
        const name = `direct ${direct}, moves ${moves}, lifts ${lifts}`;
        const run = (one, two, ms) => spread(direct, one, two, { moves, lifts, ms });
        for (const [one, two] of [[9, 9], [-9, -9], [8.5, 8], [-8, -8.5]]) {
          const seen = run(one, two);
          assert.deepEqual(seen.map((action) => action.split(' ')[0]), ['zoom', 'pan'], `${name}: ${one} and ${two}`);
          assert.equal(Number(seen[0].split(' ')[1]), Math.round(100 + one + two) / 100, name);
        }
        for (const [one, two] of [[8, 8], [-8, -8], [8, 7.5], [9, 0], [0, -9], [9, -9], [0, 0]]) {
          assert.deepEqual(run(one, two), ['click right'], `${name}: ${one} and ${two}`);
        }
        assert.deepEqual(run(8, 8, 700), [], `${name}: no tap after a while`);
      }
    }
  }
});

test('a small pinch goes on smoothly and never turns into a click', () => {
  const { touch, log } = start(true);
  touch.down(1, 100, 100, 0);
  touch.down(2, 200, 100, 10);
  log();
  let factor = 1;
  for (const way of [3, 6, 9, 12, 20]) for (const id of [1, 2]) touch.move(id, id === 1 ? 100 - way : 200 + way, 100);
  touch.up(1, 80, 80, 100);
  touch.up(2, 90, 220, 100);
  for (const [name, value] of log().map((action) => action.split(' '))) {
    assert.match(name, /zoom|pan/);
    if (name === 'zoom') factor *= value;
  }
  assert.ok(Math.abs(factor - 1.4) < 0.03, `${factor}`);
});

test('a finger that took part before it left counts, one that left in place does not', () => {
  for (const [first, expected] of [[9, ['zoom 1.21 101.5 100', 'pan 1.5 0']], [2, []]]) {
    const { touch, log } = start();
    touch.down(1, 50, 100, 0);
    touch.down(2, 150, 100, 10);
    touch.up(1, 60, 50 - first, 100);
    touch.move(2, 162, 100);
    touch.up(2, 90, 162, 100);
    assert.deepEqual(log(), expected);
  }
});

test('a small pinch zooms while control is paused and across its return', () => {
  for (const resume of ['before the lift', 'after it']) {
    const { input, touch, log, zoomed } = controlled(true);
    touch.down(1, 100, 100, 0);
    touch.down(2, 200, 100, 10);
    touch.move(1, 91, 100);
    if (resume === 'before the lift') input.allow(7);
    touch.up(1, 80, 91, 100);
    touch.up(2, 90, 209, 100);
    assert.deepEqual([zoomed(), log()], [1, []], resume);
  }
});
