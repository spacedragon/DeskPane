// Turns touches into pointer actions. No DOM here, so tests can drive it.

const TAP_MS = 250;
const HOLD_MS = 500;
const SLOP = 10;
// Two fingers may pinch though neither moves far enough on its own.
const PINCH = 16;

const mid = ([a, b]) => ({ x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 });
const span = ([a, b]) => Math.hypot(a.x - b.x, a.y - b.y);

/**
 * `act` receives:
 *   moveBy(dx, dy)     move the pointer like a touchpad, in pixels
 *   moveTo(x, y)       put the pointer under the finger
 *   press(button) / lift(button) / click(button)
 *   scroll(dx, dy)     pixels the fingers moved
 *   zoom(factor, x, y) around a point, while two fingers spread or close
 *   pan(dx, dy)        while zooming
 */
export class Touch {
  #points = new Map();
  #most = 0;
  #began = 0;
  #aimed = true;
  #moved = false;
  #dragging = false;
  #held = null;
  #pair = null;
  /** Where the first of two fingers left, while the other may still tell what they did. */
  #gone = null;
  #tap = null;
  #turn = 0;

  /** `turn()` changes with control. A touch from an earlier turn presses nothing. */
  constructor(act, { direct = false, turn = () => 0, later = setTimeout, cancel = clearTimeout } = {}) {
    Object.assign(this, { act, direct, turn, later, cancel });
  }

  /** `inside` tells whether the finger is on the picture. */
  down(id, x, y, t, inside = true) {
    // The finger that stayed was at rest.
    if (this.#gone) this.#last([...this.#points.keys()][0]);
    this.#points.set(id, { x, y, x0: x, y0: y });
    this.#most = Math.max(this.#most, this.#points.size);
    if (this.#points.size === 1) {
      this.#most = 1;
      this.#began = t;
      this.#turn = this.turn();
      this.#moved = false;
      this.#dragging = false;
      this.#dragReady = false;
      // Beside the picture there is nothing to point at. Two fingers still work.
      this.#aimed = inside || !this.direct;
      if (!this.#aimed) return;
      if (this.direct) this.act.moveTo(x, y);
      // A tap and then a touch that moves drags, as on a laptop.
      this.#dragReady = !this.direct && this.#tap?.turn === this.#turn && t - this.#tap.t < TAP_MS;
      this.#held = this.later(() => this.#hold(), HOLD_MS);
    } else {
      this.#stopHold();
      this.#endDrag();
      this.#pair = this.#points.size === 2 ? { ...this.#shape(), kind: null, last: null, seen: null } : null;
    }
  }
  #dragReady = false;

  get #current() {
    return this.#turn === this.turn();
  }

  #shape() {
    const points = [...this.#points.values(), ...(this.#gone ? [this.#gone] : [])];
    return { ...mid(points), span: span(points) };
  }

  get #pinched() {
    return this.#pair !== null && Math.abs(this.#shape().span - this.#pair.span) > PINCH;
  }

  #stopHold() {
    this.cancel(this.#held);
    this.#held = null;
  }

  #hold() {
    this.#held = null;
    if (this.#moved || this.#points.size !== 1) return;
    this.#moved = true;
    if (!this.#current) return;
    if (this.#dragReady) this.#startDrag();
    else if (this.direct) this.act.click('right');
    else this.#startDrag();
  }

  #startDrag() {
    this.#dragging = true;
    this.act.press('left');
  }

  #endDrag() {
    if (this.#dragging) this.act.lift('left');
    this.#dragging = false;
  }

  move(id, x, y) {
    const point = this.#points.get(id);
    if (!point) return;
    const [dx, dy] = [x - point.x, y - point.y];
    if (!this.#moved) {
      const far = Math.hypot(x - point.x0, y - point.y0) >= SLOP;
      if (this.#pair) [point.x, point.y] = [x, y];
      if (!far && !this.#pinched) return;
      this.#moved = true;
      this.#stopHold();
      // The other finger left more or less in place, so this one moves alone.
      const gone = this.#gone;
      if (gone && Math.hypot(gone.x - gone.x0, gone.y - gone.y0) <= PINCH - SLOP) this.#pair = this.#gone = null;
      if (this.#most === 1 && this.#aimed && this.#current && (this.direct || this.#dragReady)) {
        if (this.direct) this.act.moveTo(point.x0, point.y0);
        this.#startDrag();
      }
    }
    [point.x, point.y] = [x, y];
    if (this.#points.size === 1 && this.#most === 1) {
      if (!this.#aimed) return;
      if (this.direct) this.act.moveTo(x, y);
      else this.act.moveBy(dx, dy);
    } else if (this.#gone) {
      this.#last(id);
    } else if (this.#pair) {
      this.#two(id);
    }
  }

  /** The last report about two fingers. */
  #last(id) {
    this.#two(id, true);
    this.#pair = this.#gone = null;
  }

  #two(id, last = false) {
    const [was, now] = [this.#pair, this.#shape()];
    if (!was.kind) {
      // Fingers that move together still report one after the other, and the
      // first report alone looks like a pinch. So wait for the other finger, or
      // for the same one again, which shows that the other was at rest.
      const rested = was.last === id;
      const shape = last ? now : rested ? was.seen : was.last === null ? null : now;
      [was.last, was.seen] = [shape === now ? null : id, now];
      if (!shape) return;
      const travel = Math.hypot(shape.x - was.x, shape.y - was.y);
      const spread = Math.abs(shape.span - was.span);
      if (Math.max(travel, spread) < SLOP) return;
      was.kind = spread > travel ? 'zoom' : 'scroll';
    }
    if (was.kind === 'zoom') {
      this.act.zoom(now.span / (was.span || 1), now.x, now.y);
      this.act.pan(now.x - was.x, now.y - was.y);
    } else if (this.#current) {
      this.act.scroll(now.x - was.x, now.y - was.y);
    }
    this.#pair = { ...now, kind: was.kind };
  }

  /** `x` and `y` tell where the finger left. */
  up(id, t, x, y) {
    const point = this.#points.get(id);
    if (!point) return;
    x ??= point.x;
    y ??= point.y;
    if (this.#most > 1) this.#part(id, point, x, y);
    else if (x !== point.x || y !== point.y) this.move(id, x, y);
    this.#points.delete(id);
    if (this.#points.size) return;
    this.#stopHold();
    this.#endDrag();
    this.#tap = null;
    if (!this.#aimed || !this.#current || this.#moved || t - this.#began > HOLD_MS) return;
    if (this.#most === 1) {
      this.act.click('left');
      this.#tap = { t, turn: this.#turn };
    } else if (this.#most === 2) {
      this.act.click('right');
    }
  }

  /**
   * One of two fingers leaves, perhaps before both have reported. Where both
   * have left decides at the latest.
   */
  #part(id, point, x, y) {
    if (!this.#pair || this.#pair.kind) {
      this.#pair = null;
      return;
    }
    [point.x, point.y] = [x, y];
    if (Math.hypot(x - point.x0, y - point.y0) >= SLOP || this.#pinched) this.#moved = true;
    const { last } = this.#pair;
    if (this.#gone) {
      if (this.#moved) this.#last(id);
      else this.#pair = this.#gone = null;
      return;
    }
    if (last !== null && last !== id) this.#two(id);
    if (this.#pair.kind) this.#pair = null;
    else this.#gone = point;
  }

  /** The system took the touches over, or control ended. */
  reset() {
    this.#stopHold();
    this.#points.clear();
    this.#pair = this.#gone = null;
    this.#tap = null;
    this.#endDrag();
  }
}
