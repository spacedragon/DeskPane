// Places the picture in the stage: fitted, zoomed and moved.

const clamp = (v, low, high) => Math.min(high, Math.max(low, v));

export class View {
  zoom = 1;
  x = 0;
  y = 0;
  /** Where the touchpad pointer is, as a share of the picture. */
  pointer = { x: 0.5, y: 0.5 };

  constructor(stage, canvas) {
    this.stage = stage;
    this.canvas = canvas;
    new ResizeObserver(() => this.layout()).observe(stage);
  }

  layout() {
    const { clientWidth: w, clientHeight: h } = this.stage;
    const { width, height } = this.canvas;
    if (!w || !h) return;
    const scale = Math.min(w / width, h / height) * this.zoom;
    this.size = { w: width * scale, h: height * scale };
    const place = (at, room, size) => (size <= room ? (room - size) / 2 : clamp(at, room - size, 0));
    this.x = place(this.x, w, this.size.w);
    this.y = place(this.y, h, this.size.h);
    this.canvas.style.transform = `translate(${this.x}px, ${this.y}px) scale(${scale})`;
  }

  fit() {
    this.zoom = 1;
    this.layout();
  }

  zoomBy(factor, clientX, clientY) {
    const box = this.stage.getBoundingClientRect();
    const [px, py] = [clientX - box.left, clientY - box.top];
    const zoom = clamp(this.zoom * factor, 1, 8);
    const real = zoom / this.zoom;
    this.zoom = zoom;
    this.x = px - (px - this.x) * real;
    this.y = py - (py - this.y) * real;
    this.layout();
  }

  pan(dx, dy) {
    this.x += dx;
    this.y += dy;
    this.layout();
  }

  /** A position in the page as a share of the picture. */
  locate(clientX, clientY) {
    const box = this.stage.getBoundingClientRect();
    return { x: (clientX - box.left - this.x) / this.size.w, y: (clientY - box.top - this.y) / this.size.h };
  }

  inside({ x, y }) {
    return x >= 0 && x <= 1 && y >= 0 && y <= 1;
  }

  /** Moves the pointer and keeps it in sight while zoomed. */
  movePointer(dx, dy) {
    const { pointer, size, stage } = this;
    pointer.x = clamp(pointer.x + dx / size.w, 0, 1);
    pointer.y = clamp(pointer.y + dy / size.h, 0, 1);
    const [w, h] = [stage.clientWidth, stage.clientHeight];
    const [px, py] = [this.x + pointer.x * size.w, this.y + pointer.y * size.h];
    const edge = Math.min(w, h) / 6;
    this.x += clamp(px, edge, w - edge) - px;
    this.y += clamp(py, edge, h - edge) - py;
    this.layout();
    return pointer;
  }
}
