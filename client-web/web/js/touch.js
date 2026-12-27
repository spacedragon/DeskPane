// Turns touches into pointer actions. No DOM here, so tests can drive it.

const TAP_MS = 250;
const HOLD_MS = 500;
const SLOP = 10;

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
  #tap = null;

  constructor(act, { direct = false, later = setTimeout, cancel = clearTimeout } = {}) {
    Object.assign(this, { act, direct, later, cancel });
  }

  /** `inside` tells whether the finger is on the picture. */
  down(id, x, y, t, inside = true) {
    this.#points.set(id, { x, y, x0: x, y0: y });
    this.#most = Math.max(this.#most, this.#points.size);
    if (this.#points.size === 1) {
      this.#most = 1;
      this.#began = t;
      this.#moved = false;
      this.#dragging = false;
      this.#dragReady = false;
      // Beside the picture there is nothing to point at. Two fingers still work.
      this.#aimed = inside || !this.direct;
      if (!this.#aimed) return;
      if (this.direct) this.act.moveTo(x, y);
      // A tap and then a touch that moves drags, as on a laptop.
      this.#dragReady = !this.direct && this.#tap !== null && t - this.#tap < TAP_MS;
      this.#held = this.later(() => this.#hold(), HOLD_MS);
    } else {
      this.#stopHold();
      this.#endDrag();
      this.#pair = this.#points.size === 2 ? { ...this.#shape(), kind: null } : null;
    }
  }
  #dragReady = false;

  #shape() {
    const points = [...this.#points.values()];
    return { ...mid(points), span: span(points) };
  }

  #stopHold() {
    this.cancel(this.#held);
    this.#held = null;
  }

  #hold() {
    this.#held = null;
    if (this.#moved || this.#points.size !== 1) return;
    this.#moved = true;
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
      if (Math.hypot(x - point.x0, y - point.y0) < SLOP) return;
      this.#moved = true;
      this.#stopHold();
      if (this.#points.size === 1 && this.#aimed && (this.direct || this.#dragReady)) {
        if (this.direct) this.act.moveTo(point.x0, point.y0);
        this.#startDrag();
      }
    }
    [point.x, point.y] = [x, y];
    if (this.#points.size === 1 && this.#most === 1) {
      if (!this.#aimed) return;
      if (this.direct) this.act.moveTo(x, y);
      else this.act.moveBy(dx, dy);
    } else if (this.#pair) {
      this.#two();
    }
  }

  #two() {
    const [was, now] = [this.#pair, this.#shape()];
    if (!was.kind) {
      const travel = Math.hypot(now.x - was.x, now.y - was.y);
      const spread = Math.abs(now.span - was.span);
      if (Math.max(travel, spread) < SLOP) return;
      was.kind = spread > travel ? 'zoom' : 'scroll';
    }
    if (was.kind === 'zoom') {
      this.act.zoom(now.span / (was.span || 1), now.x, now.y);
      this.act.pan(now.x - was.x, now.y - was.y);
    } else {
      this.act.scroll(now.x - was.x, now.y - was.y);
    }
    this.#pair = { ...now, kind: was.kind };
  }

  up(id, t) {
    if (!this.#points.delete(id)) return;
    this.#pair = null;
    if (this.#points.size) return;
    this.#stopHold();
    this.#endDrag();
    this.#tap = null;
    if (!this.#aimed || this.#moved || t - this.#began > HOLD_MS) return;
    if (this.#most === 1) {
      this.act.click('left');
      this.#tap = t;
    } else if (this.#most === 2) {
      this.act.click('right');
    }
  }

  /** The system took the touches over, or control ended. */
  reset() {
    this.#stopHold();
    this.#points.clear();
    this.#pair = null;
    this.#tap = null;
    this.#endDrag();
  }
}
