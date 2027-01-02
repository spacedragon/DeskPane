// Decides which input reaches the Host. No DOM here, so tests can drive it.
// The rules are those of client-gpui/src/model/input.rs: nothing is sent
// without control and a current picture, and whatever was pressed is released.

const KEYS = new Set([
  ...'ABCDEFGHIJKLMNOPQRSTUVWXYZ'].map((c) => `key_${c.toLowerCase()}`)
  .concat([...'0123456789'].map((d) => `digit${d}`))
  .concat(Array.from({ length: 12 }, (_, i) => `f${i + 1}`))
  .concat(`escape tab caps_lock space enter backspace delete insert home end page_up page_down
    arrow_up arrow_down arrow_left arrow_right minus equal bracket_left bracket_right backslash
    semicolon quote backquote comma period slash shift_left shift_right control_left control_right
    alt_left alt_right meta_left meta_right`.trim().split(/\s+/)));

// The protocol has no keypad. These type the same character.
const KEYPAD = {
  NumpadEnter: 'enter', NumpadDecimal: 'period', NumpadSubtract: 'minus', NumpadDivide: 'slash',
};

/** Protocol name of a `KeyboardEvent`, or null. */
export function keyName({ code, key }) {
  if (!code) return null;
  if (code.startsWith('Numpad')) {
    // Without Num Lock the keypad moves the cursor.
    if (key?.length > 1 && key !== 'Enter') code = key;
    else if (KEYPAD[code]) return KEYPAD[code];
    else code = code.replace('Numpad', 'Digit');
  }
  const name = code.replace(/([a-z0-9])([A-Z])/g, '$1_$2').toLowerCase();
  return KEYS.has(name) ? name : null;
}

const SHIFTED = {
  '!': '1', '@': '2', '#': '3', $: '4', '%': '5', '^': '6', '&': '7', '*': '8', '(': '9', ')': '0',
  _: '-', '+': '=', '{': '[', '}': ']', '|': '\\', ':': ';', '"': "'", '~': '`', '<': ',', '>': '.', '?': '/',
};
const PLAIN = {
  '-': 'minus', '=': 'equal', '[': 'bracket_left', ']': 'bracket_right', '\\': 'backslash',
  ';': 'semicolon', "'": 'quote', '`': 'backquote', ',': 'comma', '.': 'period', '/': 'slash',
  ' ': 'space', '\n': 'enter', '\t': 'tab',
};
// Phone keyboards insert these by themselves.
const TYPOGRAPHIC = { '‘': "'", '’': "'", '“': '"', '”': '"', '–': '-', '—': '-', '\u00a0': ' ' };

/** The key that types `char` on a US layout as `[name, shift]`, or null. */
export function charKey(char) {
  char = TYPOGRAPHIC[char] ?? char;
  if (/^[a-z]$/.test(char)) return [`key_${char}`, false];
  if (/^[A-Z]$/.test(char)) return [`key_${char.toLowerCase()}`, true];
  if (/^[0-9]$/.test(char)) return [`digit${char}`, false];
  if (PLAIN[char]) return [PLAIN[char], false];
  return SHIFTED[char] ? [charKey(SHIFTED[char])[0], true] : null;
}

const COMMAND = /^meta_/;
const MODIFIER = /^(shift|control|alt|meta)_/;
// Command shortcuts that mean the same with Control on the Host.
const SHORTCUT = new Set([...'acvxzysfwtrl'].map((c) => `key_${c}`));
const BUTTONS = [['left', 1], ['right', 2], ['middle', 4], ['x1', 8], ['x2', 16]];
const unit = (v) => Math.min(1, Math.max(0, v));

export class Input {
  #seq = 0;
  #keys = new Set();
  #buttons = new Set();
  /** What the mouse itself holds, also while nothing is sent. */
  #bits = 0;
  /** Keys of the typing field, which reach the Host as text. */
  #typing = new Set();
  #command = false;
  #control = false;
  #synthetic = false;
  #chord = { armed: false, other: 0 };

  /**
   * @param send `(type, payload)` to the Host
   * @param mac whether the local keyboard has Command keys
   */
  constructor(send, { mac = false } = {}) {
    this.send = send;
    this.mac = mac;
    /** The picture that input refers to. Null while input is not allowed. */
    this.epoch = null;
    /** Counts the changes of control. A gesture is worth only the turn it began in. */
    this.turn = 0;
  }

  get active() {
    return this.epoch !== null;
  }

  /** Whatever was held belongs to the earlier desktop. */
  allow(epoch, reason = 'desktop_changed') {
    if (epoch === this.epoch) return;
    if (this.active) this.release(reason);
    this.epoch = epoch;
    this.turn++;
    this.#typing.clear();
  }

  /** Lets go of everything, here and on the Host. */
  release(reason) {
    this.#keys.clear();
    this.#buttons.clear();
    this.#typing.clear();
    this.#command = this.#control = this.#synthetic = false;
    this.#chord = { armed: false, other: 0 };
    if (this.active) this.send('release_all_input', { reason });
  }

  held(name) {
    return this.#keys.has(name);
  }

  #emit(event) {
    this.send('input_event', { seq: ++this.#seq, event, video_epoch: this.epoch });
  }

  #key(key, pressed, repeat = false) {
    if (pressed) this.#keys.add(key);
    else this.#keys.delete(key);
    this.#emit({ kind: 'key', key, pressed, repeat });
  }

  /**
   * One physical key. Returns true once left Ctrl+Alt was pressed and let go
   * with no other key, which gives the keyboard back to the page.
   */
  key(name, pressed, repeat = false) {
    if (!this.active) return false;
    if (this.mac && COMMAND.test(name)) {
      this.#command = pressed && !this.macosHost;
      // macOS reports no release for keys let go while Command was held.
      if (!pressed) for (const key of [...this.#keys]) if (!MODIFIER.test(key)) this.#key(key, false);
      if (this.macosHost && (pressed || this.#keys.has(name))) this.#key(name, pressed, repeat);
      if (!pressed && this.#synthetic) {
        this.#synthetic = false;
        this.#key('control_left', false);
      }
      return false;
    }
    // A release without its press, for example of the key that opened the page.
    if (!pressed && !this.#keys.has(name)) return false;
    if (/^control_/.test(name)) this.#control = pressed;
    if (this.#command) {
      if (!SHORTCUT.has(name) && !MODIFIER.test(name)) return false;
      if (SHORTCUT.has(name)) {
        if (pressed && !this.#synthetic && !this.#control) {
          this.#synthetic = true;
          this.#key('control_left', true);
        }
        this.#key(name, pressed, repeat);
        if (pressed) this.#key(name, false);
        return false;
      }
    }
    // Held since before control came back. It has to be pressed again.
    if (repeat && !this.#keys.has(name)) return false;
    this.#key(name, pressed, repeat);
    return this.#releaseChord(name, pressed);
  }

  /** Whether a key that types text went down since control last changed. */
  fresh(code, repeat) {
    if (!repeat) this.#typing.add(code);
    return this.#typing.has(code);
  }

  /** A modifier of the key bar. It means itself, also where Command exists. */
  modifier(name, pressed) {
    if (!this.active || pressed === this.#keys.has(name)) return;
    if (/^control_/.test(name)) this.#control = pressed;
    this.#chord.armed = false;
    this.#key(name, pressed);
  }

  #releaseChord(name, pressed) {
    const chord = this.#chord;
    if (name !== 'control_left' && name !== 'alt_left') {
      chord.armed = false;
      return false;
    }
    if (pressed) {
      chord.armed = this.#keys.size === 2 && this.held('control_left') && this.held('alt_left');
      return false;
    }
    const done = chord.armed;
    chord.armed = false;
    return done;
  }

  /** Presses and lets go of keys in order, around keys that are held already. */
  tap(...names) {
    if (!this.active) return;
    const added = names.filter((name) => !this.#keys.has(name));
    for (const name of added) this.#key(name, true);
    for (const name of added.reverse()) this.#key(name, false);
  }

  /** Types text as US keys. Returns what these keys cannot express. */
  type(text) {
    let rest = '';
    for (const char of text) {
      const key = charKey(char);
      if (!key) rest += char;
      else if (key[1] && !this.held('shift_left')) this.tap('shift_left', key[0]);
      else this.tap(key[0]);
    }
    return rest;
  }

  move(x, y) {
    if (this.active) this.#emit({ kind: 'mouse_move_abs', x: unit(x), y: unit(y) });
  }

  button(button, pressed) {
    if (!this.active || pressed === this.#buttons.has(button)) return;
    if (pressed) this.#buttons.add(button);
    else this.#buttons.delete(button);
    this.#emit({ kind: 'mouse_button', button, pressed });
  }

  /**
   * Follows the bits of `PointerEvent.buttons`. A button that was let go on the
   * Host meanwhile stays so until it goes down again.
   */
  buttons(bits) {
    const fresh = bits & ~this.#bits;
    this.#bits = bits;
    for (const [name, bit] of BUTTONS) {
      if (fresh & bit) this.button(name, true);
      else if (!(bits & bit)) this.button(name, false);
    }
  }

  /** Units of 120 per notch, positive towards the top and the left. */
  wheel(delta_x, delta_y) {
    if (this.active && (delta_x || delta_y)) this.#emit({ kind: 'mouse_wheel', delta_x, delta_y });
  }
}

/** Turns DOM wheel events into whole protocol units without losing the rest. */
export class Wheel {
  #rest = [0, 0];

  add({ deltaX, deltaY, deltaMode }) {
    // About 100 pixels make up one notch, as in Chromium on Windows.
    const scale = [1.2, 40, 1200][deltaMode] ?? 1.2;
    return [deltaX, deltaY].map((delta, i) => {
      const exact = this.#rest[i] - delta * scale;
      const whole = Math.trunc(exact);
      this.#rest[i] = exact - whole;
      return whole || 0;
    });
  }
}
