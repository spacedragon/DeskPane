// The session screen: one Host from Connect to Disconnect.
import { audioFormat, Sound } from './audio.js';
import { Desktop } from './desktop.js';
import { Input, keyName, Wheel } from './input.js';
import { known, label, t } from './i18n.js';
import { BUSY_MS, GAP_MS, retryClock, retryDelay } from './reconnect.js';
import { Touch } from './touch.js';
import { Picture, videoCodecs } from './video.js';
import { View } from './view.js';

const STUN_LABEL = { default: 'stun_default', custom: 'stun_custom', off: 'stun_off' };

const $ = (id) => document.getElementById(id);
const MAC = /Mac|iPhone|iPad/.test(navigator.platform);
const TOUCH = matchMedia('(pointer: coarse)').matches || navigator.maxTouchPoints > 1;
const CLOSE_GRACE_MS = 10_000;
const LIMITS = [null, 20, 8, 3];
const STRIP = [
  ['Esc', 'escape'], ['Tab', 'tab'], ['Ctrl', 'control_left', true], ['Alt', 'alt_left', true],
  ['Shift', 'shift_left', true], ['Win', 'meta_left', true], ['←', 'arrow_left'], ['↑', 'arrow_up'],
  ['↓', 'arrow_down'], ['→', 'arrow_right'], ['Del', 'delete'], ['Home', 'home'], ['End', 'end'],
  ['PgUp', 'page_up'], ['PgDn', 'page_down'],
  ...Array.from({ length: 12 }, (_, i) => [`F${i + 1}`, `f${i + 1}`]),
];

/** Whether the Host no longer knows this session, so that only a new key helps. */
const over = ({ code, message }) => code === 'key_spent'
  || ['deskpane:invalid_token', 'deskpane:revoked'].includes(message);

export class Viewer {
  #run = null;
  #desktop = null;
  #settings;
  #save;
  #message;
  #exit;
  #toast;
  #rate = null;
  #wakeLock = null;
  #waitForSound = false;
  #fullscreen = false;

  /** `message(text)` translates what a Host said, `exit()` leaves. */
  constructor({ settings, save, message, exit, toast }) {
    this.#settings = settings;
    this.#save = save;
    this.#message = message;
    this.#exit = exit;
    this.#toast = toast;
    this.canvas = $('picture');
    this.view = new View($('stage'), this.canvas);
    this.wheel = new Wheel();
    this.input = new Input((type, payload) => this.#desktop?.input(type, payload), { mac: MAC });
    this.picture = new Picture(this.canvas, {
      shown: (frame) => this.#shown(frame),
      needKey: (epoch, reason) => this.#desktop?.needKey(epoch, reason),
      failed: (codec) => this.#desktop?.decoderFailed(codec),
      rtt: () => this.#desktop?.rtt,
    });
    this.#bindPointer();
    this.#bindKeyboard();
    this.#bindControls();
    this.#bindPage();
    setInterval(() => this.#measure(), 1000);
  }

  #link = null;

  async prepare() {
    const [codecs, format] = await Promise.all([videoCodecs(), audioFormat()]);
    this.codecs = codecs;
    this.sound = new Sound(format);
  }

  get running() {
    return this.#run !== null;
  }

  /** A restored visit waits for a click before enabling sound. */
  connect(transport) {
    this.leave();
    const run = { transport, closedAt: transport.closedAt, name: '', tries: 0, since: 0, resuming: false, wait: null };
    this.#run = run;
    this.canvas.classList.remove('live');
    this.view.fit();
    this.input.release('disconnect');
    this.#waitForSound = !!transport.automatic;
    if (!this.#waitForSound) this.#startSound();
    this.sound.muted = this.#waitForSound || this.#settings.muted;
    $('host-name').textContent = '';
    this.#openPanel(false);
    this.#cover({ title: t('connecting'), text: t('connecting_hint'), busy: true });
    this.render();
    if (transport.busySince != null) {
      this.#startBusy(run, { kind: 'host', code: 'session_busy' }, transport.busySince);
    }
    this.#attempt(run);
    this.#stayAwake();
  }

  // A reload carries only the wall time. Within a page either clock can
  // end the window, even when the other pauses during sleep.
  #startBusy(run, error, wall, limit = BUSY_MS) {
    const now = Date.now();
    wall ??= now;
    const age = now - wall;
    const since = retryClock.now() - age;
    const timer = retryClock.schedule(() => {
      if (run !== this.#run || run.busy?.timer !== timer) return;
      run.attempt = null;
      run.transport.abort();
      this.#stopRetry(run, error);
    }, Math.max(0, limit - age));
    run.busy = { since, wall, error, timer, limit };
  }

  #busyElapsed(run) {
    if (!run.busy) return 0;
    const age = Date.now() - run.busy.wall;
    return age < 0 ? BUSY_MS : Math.max(age, retryClock.now() - run.busy.since);
  }

  #busyExpired(run) {
    return run.busy && this.#busyElapsed(run) >= run.busy.limit;
  }

  async #attempt(run) {
    retryClock.cancel(run.wait);
    run.wait = null;
    const now = retryClock.now();
    if (this.#busyExpired(run)) return this.#stopRetry(run, run.busy.error);
    run.deferred = document.hidden;
    if (run.deferred) return;
    // VisitTransport checks the tab's own deadline, including after a reload.
    if (run.transport.access === 'legacy' && run.tries && now - run.since >= GAP_MS.legacy) {
      return this.#stopRetry(run, { kind: 'client', code: 'key_spent' });
    }
    const attempt = run.attempt = { automatic: !!run.transport.automatic || run.tries > 0 };
    let link;
    try {
      link = await run.transport.open({ sound: this.sound.format !== null,
        automatic: attempt.automatic });
    } catch (error) {
      if (run === this.#run && run.attempt === attempt) this.#failed(run, error);
      return;
    }
    // Someone left while the Host was still answering.
    if (run !== this.#run || run.attempt !== attempt) return link.close({ end: run.transport.access === 'legacy' && run !== this.#run });
    // A delayed timer cannot extend consent when the page wakes up.
    if (this.#busyExpired(run)) {
      link.close();
      return this.#stopRetry(run, run.busy.error);
    }
    try {
      run.transport.connected?.();
    } catch (error) {
      link.close();
      return this.#exit(error);
    }
    retryClock.cancel(run.busy?.timer);
    run.busy = null;
    run.closedAt = null;
    // A hidden desktop can receive Welcome without ever displaying a frame.
    run.tries = 0;
    if (run.transport.access === 'paired') run.resuming = true;
    this.#link = link;
    const desktop = new Desktop(link, {
      picture: this.picture,
      input: this.input,
      sound: this.sound,
      listening: this.#listening,
      codecs: this.codecs,
      control: this.#settings.control,
      policy: this.#policy(),
      on: {
        change: () => this.render(),
        ended: ({ error, lost }) => {
          this.#desktop = this.#link = null;
          if (lost && run === this.#run) {
            this.#failed(run, error
              ? { kind: 'host', code: error.code, message: error.message }
              : { kind: 'client', code: 'connection_lost' });
          }
        },
      },
    });
    this.#desktop = desktop;
    const name = link.welcome.host_name || 'DeskPane';
    $('host-name').textContent = name;
    $('stage').setAttribute('aria-label', name);
    desktop.start({ visible: !document.hidden });
    this.render();
    $('stage').focus({ preventScroll: true });
  }

  #failed(run, error) {
    const now = retryClock.now();
    if (!run.tries++) run.since = now;
    if (this.#busyExpired(run) && error.message !== 'taken_over' && !over(error)) {
      return this.#stopRetry(run, run.busy.error);
    }
    if (error.code === 'session_busy' && error.message !== 'taken_over' && !run.busy) {
      if (run.attempt.automatic) this.#startBusy(run, error);
      else if (run.closedAt != null && error.holder !== 'guest') {
        const age = Date.now() - run.closedAt;
        if (age >= 0 && age < CLOSE_GRACE_MS) {
          this.#startBusy(run, { kind: 'client', code: 'pair_closing' }, run.closedAt, CLOSE_GRACE_MS);
        }
      }
    }
    run.transport.lost?.(run.busy?.wall);
    const delay = retryDelay(error, {
      access: run.transport.access, attempt: run.tries, elapsed: now - run.since,
      resuming: run.resuming, automatic: run.attempt.automatic || !!run.busy, busyElapsed: this.#busyElapsed(run),
    });
    this.render();
    if (delay === null) return this.#stopRetry(run, error);
    const hint = run.transport.access === 'guest' && !run.busy
      && ['connection_lost', 'host_unreachable', 'host_timeout'].includes(error.code) ? t('guest_restart') : '';
    this.#cover(run.resuming || run.busy ? { title: t('reconnecting'), text: hint, busy: true }
      : { title: t('connecting'), text: [this.explain(error), hint].filter(Boolean).join(' '), busy: true });
    // A hidden page cannot show anything. It continues when it is back.
    run.wait = retryClock.schedule(() => {
      run.wait = null;
      if (run !== this.#run) return;
      this.#attempt(run);
    }, delay);
  }

  #stopRetry(run, error) {
    retryClock.cancel(run.wait);
    retryClock.cancel(run.busy?.timer);
    return run.transport.access === 'legacy' ? this.#stopped(error) : this.#exit(error);
  }

  /** The page or the network is back, so waiting longer makes no sense. */
  #hurry() {
    const run = this.#run;
    if (document.hidden || !run || run.stopped || this.#desktop) return;
    if (this.#busyExpired(run)) {
      run.attempt = null;
      run.transport.abort();
      return this.#stopRetry(run, run.busy.error);
    }
    // Network events must not accelerate the short wait for our own close.
    if (run.busy && run.closedAt != null && run.wait != null) return;
    // Wake queued work only. An in-flight Hello may still own a lookup.
    if (run.wait != null || run.deferred) this.#attempt(run);
  }

  #stopped(error) {
    const run = this.#run;
    run.stopped = true;
    this.#exitFullscreen();
    this.#sleep();
    const back = { text: t('new_key'), go: () => this.#exit() };
    const again = () => { this.#run = null; this.connect(run.transport); };
    const actions = over(error) ? [{ ...back, main: true }] : [back, { text: t('retry'), main: true, go: again }];
    this.#cover({
      title: t(run.resuming ? 'session_ended' : 'cannot_connect'), text: this.explain(error), actions,
    });
  }

  /** What went wrong, in the user's language. */
  explain(error) {
    if (over(error)) return t('e_key_spent');
    const { kind, code, message } = error;
    if (kind === 'host') {
      const text = this.#message(message);
      if (text !== message || !known(`e_${code}`)) return text || code;
    }
    return known(`e_${code}`) ? t(`e_${code}`) : t('e_connection_lost');
  }

  /** Ends the session, or gives up connecting. */
  leave(end = this.#run?.transport.access === 'legacy') {
    const run = this.#run;
    if (!run) return;
    this.#run = null;
    retryClock.cancel(run.wait);
    retryClock.cancel(run.busy?.timer);
    const notified = end && !!this.#desktop;
    this.#desktop?.stop({ end });
    run.transport.abort();
    this.picture.stop({ clear: true });
    this.sound.close();
    this.#typing(false);
    this.#exitFullscreen();
    this.#sleep();
    return notified;
  }

  /** What the user wants and the browser can do. */
  get #listening() {
    return !this.#waitForSound && !this.#settings.muted && !this.sound.failed;
  }

  async #startSound() {
    try {
      await this.sound.unlock();
    } catch {
      if (this.#desktop) this.#desktop.listening = this.#listening;
      this.#toast(t('sound_not_loaded'));
      this.render();
    }
  }

  #policy() {
    return { game: false, max_mbps: this.#settings.limit ?? null };
  }

  #shown(frame) {
    const { width, height } = this.canvas;
    if (this.laidOut !== `${width}x${height}`) {
      this.laidOut = `${width}x${height}`;
      this.view.layout();
    }
    this.canvas.classList.add('live');
    if (this.#run) this.#run.resuming = true;
    this.#desktop?.shown(frame);
  }

  // Screen -------------------------------------------------------------------

  render() {
    const desktop = this.#desktop;
    const wanted = desktop?.control ?? this.#settings.control;
    const paused = desktop && !desktop.hostControl;
    $('state').textContent = !desktop ? '' : paused ? t('host_paused') : t('connected');
    const control = $('control');
    control.setAttribute('aria-pressed', wanted);
    label(control, t(wanted ? 'control_on' : 'control_off'));
    control.querySelector('use').setAttribute('href', wanted ? '#i-pointer' : '#i-eye');
    control.querySelector('span').textContent = t(wanted ? 'control' : 'view_only');
    const sound = $('sound');
    const missing = this.#noSound();
    const playable = !missing;
    sound.disabled = !playable;
    sound.querySelector('use').setAttribute('href', playable && this.#listening ? '#i-sound' : '#i-muted');
    label(sound, t(missing ?? (this.#listening ? 'sound_on' : 'sound_off')));
    label($('full'), t(this.#fullscreen ? 'exit_fullscreen' : 'fullscreen'));
    $('full').querySelector('use').setAttribute('href', this.#fullscreen ? '#i-unfull' : '#i-full');
    $('keyboard').hidden = !TOUCH;
    $('touch-field').hidden = !TOUCH;
    $('stage').classList.toggle('controlling', desktop?.controlling ?? false);

    this.#options($('bandwidth'), LIMITS.map((mbps) => [mbps ?? '', mbps ? `${mbps} Mbps` : t('automatic')]), this.#settings.limit ?? '');
    this.#options($('touch'), [['touchpad', t('touchpad')], ['direct', t('direct')]], this.#settings.direct ? 'direct' : 'touchpad');
    const displays = desktop?.displays ?? [];
    $('display-field').hidden = displays.length < 2;
    this.#options($('display'), displays.map((d, i) => [d.id, `${i + 1}: ${d.width} × ${d.height}`]), desktop?.target?.id);
    $('panel-help').textContent = t(TOUCH ? 'touch_help' : 'release_help');
    $('cad').disabled = !desktop?.controlling;

    if (!desktop) return this.#banner(null);
    const status = desktop.video;
    if (desktop.undecodable) this.#cover({ title: t('e_undecodable') });
    else if (!desktop.capabilities.video_stream) this.#cover({ title: t('e_no_video') });
    else if (!desktop.target) this.#cover({ title: t('no_display') });
    else if (desktop.videoInterrupted) this.#cover({
      title: t('video_interrupted'),
      text: this.#message(status?.reason ?? ''),
      actions: [
        { text: t('disconnect'), go: () => this.#exit() },
        { text: t('retry_video'), main: true, go: () => {
          desktop.retryVideo();
          $('stage').focus({ preventScroll: true });
        } },
      ],
    });
    else if (status?.state === 'secure_desktop_protected' && !desktop.picturing) {
      this.#cover({ title: t('waiting_picture'), text: this.#message(status.reason ?? '') });
    } else if (!desktop.picturing) this.#cover({ title: t('waiting_picture'), busy: true });
    else this.#cover(null);
    this.#banner(desktop.picturing && paused && wanted ? t('host_paused') : null);
  }

  /** Why there is no sound, or null. */
  #noSound() {
    if (this.sound?.format == null) return 'sound_unsupported';
    return { off: 'sound_not_shared', failed: 'sound_failed' }[this.#desktop?.hostSound] ?? null;
  }

  #options(select, options, value) {
    const wanted = JSON.stringify(options);
    if (select.dataset.options !== wanted) {
      select.dataset.options = wanted;
      select.replaceChildren(...options.map(([id, text]) => new Option(text, id)));
    }
    select.value = value ?? '';
  }

  #banner(text) {
    $('banner').hidden = !text;
    if (text) $('banner').textContent = text;
  }

  #cover(content) {
    $('cover').hidden = !content;
    if (!content) return;
    const { title, text = '', busy = false, actions } = content;
    if ($('cover-title').textContent !== title) $('cover-title').textContent = title;
    $('cover-text').textContent = text;
    $('cover-text').hidden = !text;
    $('cover-spinner').hidden = !busy;
    const buttons = actions ?? [{ text: t(this.#desktop ? 'disconnect' : 'cancel'), go: () => this.#exit() }];
    const names = JSON.stringify(buttons.map((b) => b.text));
    // Replacing a button while it is being pressed would swallow the click.
    if ($('cover-actions').dataset.names === names && !actions) return;
    $('cover-actions').dataset.names = names;
    $('cover-actions').replaceChildren(...buttons.map(({ text: name, main, go }) => {
      const button = document.createElement('button');
      button.textContent = name;
      if (main) button.className = 'primary';
      button.onclick = go;
      return button;
    }));
  }

  #measure() {
    const desktop = this.#desktop;
    const { frames, codec } = this.picture.stats;
    const lan = desktop?.lanStats;
    const bytes = this.picture.stats.bytes + (lan?.video ?? 0);
    const now = performance.now();
    const last = this.#rate;
    this.#rate = { frames, bytes, now };
    if (!desktop || !last || $('panel').hidden) return;
    const seconds = (now - last.now) / 1000;
    const rtt = desktop.rtt;
    const { width, height } = this.canvas;
    const rows = [
      [t('stat_path'), t(desktop.route)],
      [t('stat_rtt'), rtt == null ? '–' : `${Math.round(rtt)} ms`],
      [t('stat_video'), desktop.picturing ? `${width} × ${height} ${{ h264: 'H.264', hevc: 'HEVC' }[codec] ?? ''}` : '–'],
      [t('stat_rate'), `${Math.round((frames - last.frames) / seconds)} fps · ${(Math.max(0, bytes - last.bytes) * 8 / seconds / 1e6).toFixed(1)} Mbps`],
      ...(lan ? [
        [t('stat_signal'), t('relay')],
        [t('stat_stun'), t(STUN_LABEL[lan.stun] ?? 'stun_off')],
        [t('stat_pair'), lan.pair || '–'],
        ...(lan.pairChanges ? [[t('stat_switches'), String(lan.pairChanges)]] : []),
        [t('stat_drawn'), String(lan.frames)],
        [t('stat_in_video'), `${lan.video} B`],
        [t('stat_in_audio'), `${lan.audio} B`],
        [t('stat_input'), `${lan.inputs} · ${lan.bytes} B`],
      ] : desktop.fallback ? [[t('stat_fallback'), desktop.fallback]] : []),
      ...(lan ? [] : this.#noSound() ? [[t('stat_no_sound'), t(this.#noSound())]] : this.sound.running ? [[t('stat_sound'), `${this.sound.buffered} ms`]] : []),
    ];
    $('stats').replaceChildren(...rows.flatMap((row) => row.map((text, i) => {
      const cell = document.createElement(i ? 'dd' : 'dt');
      cell.textContent = text;
      return cell;
    })));
  }

  // Pointer ------------------------------------------------------------------

  #bindPointer() {
    const { input, view } = this;
    const stage = $('stage');
    const at = (point) => input.move(point.x, point.y);
    const touch = new Touch({
      moveBy: (dx, dy) => at(view.movePointer(dx * 1.4, dy * 1.4)),
      moveTo: (x, y) => { view.pointer = view.locate(x, y); at(view.pointer); },
      press: (button) => input.button(button, true),
      lift: (button) => input.button(button, false),
      click: (button) => { input.button(button, true); input.button(button, false); this.#lift(); },
      scroll: (dx, dy) => input.wheel(...this.wheel.add({ deltaX: -dx * 2, deltaY: -dy * 2, deltaMode: 0 })),
      zoom: (factor, x, y) => view.zoomBy(factor, x, y),
      pan: (dx, dy) => view.pan(dx, dy),
    }, { turn: () => input.turn, later: (f, ms) => setTimeout(f, ms), cancel: (id) => clearTimeout(id) });
    this.touch = touch;
    touch.direct = this.#settings.direct;

    const pointer = (event) => {
      if (event.pointerType === 'touch') return;
      at(view.locate(event.clientX, event.clientY));
      input.buttons(event.type === 'pointermove' && !stage.hasPointerCapture(event.pointerId) ? 0 : event.buttons);
    };
    stage.addEventListener('pointerdown', (event) => {
      event.preventDefault();
      if (document.activeElement !== $('typing') || event.pointerType !== 'touch') stage.focus({ preventScroll: true });
      this.#openPanel(false);
      this.sound.resume();
      const inside = view.inside(view.locate(event.clientX, event.clientY));
      // A button may be let go anywhere, but is pressed only on the picture.
      if (event.pointerType !== 'touch' && !inside) return;
      stage.setPointerCapture(event.pointerId);
      if (event.pointerType === 'touch') touch.down(event.pointerId, event.clientX, event.clientY, event.timeStamp, inside);
      else pointer(event);
    });
    stage.addEventListener('pointermove', (event) => {
      if (event.pointerType === 'touch') touch.move(event.pointerId, event.clientX, event.clientY);
      else pointer(event);
    });
    stage.addEventListener('pointerup', (event) => {
      if (event.pointerType === 'touch') touch.up(event.pointerId, event.timeStamp, event.clientX, event.clientY);
      else pointer(event);
    });
    stage.addEventListener('pointercancel', (event) => {
      if (event.pointerType === 'touch') touch.reset();
      else input.buttons(0);
    });
    stage.addEventListener('contextmenu', (event) => event.preventDefault());
    stage.addEventListener('wheel', (event) => {
      event.preventDefault();
      input.wheel(...this.wheel.add(event));
    }, { passive: false });
    // Safari zooms the page with its own events.
    for (const type of ['gesturestart', 'gesturechange', 'touchmove']) {
      $('session').addEventListener(type, (event) => {
        if (type !== 'touchmove' || stage.contains(event.target)) event.preventDefault();
      }, { passive: false });
    }
  }

  // Keyboard -----------------------------------------------------------------

  #bindKeyboard() {
    const { input } = this;
    const stage = $('stage');
    const typing = $('typing');
    const press = (event) => {
      if (event.isComposing) return;
      const name = keyName(event);
      const stale = event.type === 'keydown' && !input.fresh(event.code || event.key, event.repeat);
      if (stale && event.target === typing) return event.preventDefault();
      if (!name) return;
      if (event.type === 'keydown' && event.target === typing) {
        // Characters come as text, so that phone keyboards and layouts work.
        const text = event.key.length === 1 || ['Enter', 'Backspace', 'Unidentified', 'Dead', 'Process'].includes(event.key);
        if (text && !event.ctrlKey && !event.altKey && !event.metaKey) return;
      }
      if (!input.active) return;
      event.preventDefault();
      event.stopPropagation();
      if (input.key(name, event.type === 'keydown', event.repeat)) {
        $('leave').focus();
        this.#toast(t('keys_released'));
      }
      if (event.type === 'keydown') this.#lift(name);
    };
    for (const node of [stage, typing]) {
      node.addEventListener('keydown', press);
      node.addEventListener('keyup', press);
      // Whatever is held would stay down on the Host.
      node.addEventListener('blur', () => { input.release('window_blur'); this.touch.reset(); this.#strip(); });
    }

    // Always holds one character, so that deleting it can be noticed.
    const empty = () => { typing.value = '\u200b'; typing.setSelectionRange(1, 1); };
    const typed = () => {
      const text = typing.value.replace('\u200b', '');
      if (!typing.value.includes('\u200b')) input.tap('backspace');
      if (text && input.type(text)) this.#toast(t('not_typeable'));
      if (text) this.#lift();
      empty();
    };
    typing.addEventListener('focus', empty);
    typing.addEventListener('input', (event) => { if (!event.isComposing) typed(); });
    typing.addEventListener('compositionend', () => setTimeout(typed));
    typing.addEventListener('blur', () => this.#typing(false));
    $('keyboard').addEventListener('pointerdown', (event) => event.preventDefault());
    $('keyboard').addEventListener('click', () => this.#typing($('keys').hidden));

    $('keys').replaceChildren(...STRIP.map(([text, name, sticky]) => {
      const button = document.createElement('button');
      button.textContent = text;
      button.dataset.key = name;
      if (sticky) button.setAttribute('aria-pressed', 'false');
      // Keeps the focus, and with it the keyboard on the screen.
      button.addEventListener('pointerdown', (event) => event.preventDefault());
      button.addEventListener('click', () => {
        if (sticky) {
          input.modifier(name, !input.held(name));
          this.#sticky = input.held(name) ? [...this.#sticky, name] : this.#sticky.filter((n) => n !== name);
          this.#strip();
        } else {
          input.tap(name);
          this.#lift();
        }
      });
      return button;
    }));
  }

  /** Modifiers of the key bar that wait for the next key. */
  #sticky = [];

  /** Lets go of them once that key or click was sent. */
  #lift(name) {
    if (!this.#sticky.length || /^(control|alt|shift|meta)_/.test(name ?? '')) return;
    for (const key of this.#sticky) this.input.modifier(key, false);
    this.#sticky = [];
    this.#strip();
  }

  #strip() {
    this.#sticky = this.#sticky.filter((name) => this.input.held(name));
    for (const button of $('keys').querySelectorAll('[aria-pressed]')) {
      button.setAttribute('aria-pressed', this.input.held(button.dataset.key));
    }
  }

  #typing(open) {
    $('keys').hidden = !open;
    $('keyboard').setAttribute('aria-pressed', open);
    if (open) $('typing').focus({ preventScroll: true });
    else if (document.activeElement === $('typing')) $('stage').focus({ preventScroll: true });
  }

  // Controls -----------------------------------------------------------------

  #bindControls() {
    const settings = this.#settings;
    const store = (change) => { Object.assign(settings, change); this.#save(); this.render(); };
    $('leave').onclick = () => this.#exit();
    $('control').onclick = () => {
      const control = !(this.#desktop?.control ?? settings.control);
      if (this.#desktop) this.#desktop.control = control;
      store({ control });
    };
    $('sound').onclick = () => {
      const muted = this.#listening;
      this.#waitForSound = false;
      this.sound.muted = muted;
      if (!muted) this.#startSound();
      store({ muted });
      if (this.#desktop) this.#desktop.listening = this.#listening;
    };
    $('full').onclick = () => (this.#fullscreen ? this.#exitFullscreen() : this.#enterFullscreen());
    $('more').onclick = () => this.#openPanel($('panel').hidden);
    $('handle').onclick = () => $('session').classList.toggle('folded');
    $('fit').onclick = () => this.view.fit();
    $('cad').onclick = () => { this.input.tap('control_left', 'alt_left', 'delete'); this.#openPanel(false); };
    $('display').onchange = (event) => this.#desktop?.selectDisplay(event.target.value);
    $('bandwidth').onchange = (event) => {
      store({ limit: Number(event.target.value) || null });
      this.#desktop?.setPolicy(this.#policy());
    };
    $('touch').onchange = (event) => {
      store({ direct: event.target.value === 'direct' });
      this.touch.direct = settings.direct;
    };
    $('session').addEventListener('keydown', (event) => {
      if (event.key === 'Escape' && !$('panel').hidden) this.#openPanel(false);
    });
  }

  #openPanel(open) {
    $('panel').hidden = !open;
    $('more').setAttribute('aria-expanded', open);
    if (open) this.#measure();
  }

  async #enterFullscreen() {
    this.#setFullscreen(true);
    try {
      // An iPhone has no full screen for pages. Hiding the bar still helps.
      await document.documentElement.requestFullscreen?.({ navigationUI: 'hide' });
      if (navigator.keyboard?.lock && document.fullscreenElement) {
        await navigator.keyboard.lock();
        this.#toast(t('esc_help'));
      }
    } catch { /* The page still fills the window. */ }
    $('stage').focus({ preventScroll: true });
  }

  #exitFullscreen() {
    if (!this.#fullscreen) return;
    navigator.keyboard?.unlock?.();
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
    this.#setFullscreen(false);
  }

  #setFullscreen(on) {
    this.#fullscreen = on;
    $('session').classList.toggle('immersive', on);
    $('session').classList.toggle('folded', on);
    $('handle').hidden = !on;
    this.#openPanel(false);
    this.render();
  }

  async #stayAwake() {
    if (document.hidden || this.#wakeLock) return;
    this.#wakeLock = await navigator.wakeLock?.request('screen').catch(() => null) ?? null;
    this.#wakeLock?.addEventListener('release', () => { this.#wakeLock = null; });
    if (!this.#run || this.#run.stopped) this.#sleep();
  }

  #sleep() {
    this.#wakeLock?.release().catch(() => {});
  }

  // Page ---------------------------------------------------------------------

  #bindPage() {
    document.addEventListener('visibilitychange', () => {
      const visible = !document.hidden;
      if (!visible) { this.touch.reset(); this.#typing(false); }
      if (this.#desktop) this.#desktop.visible = visible;
      if (!visible || !this.#run || this.#run.stopped) return;
      this.#hurry();
      this.sound.resume();
      this.#stayAwake();
    });
    window.addEventListener('online', () => this.#hurry());
    window.addEventListener('blur', () => { this.input.release('window_blur'); this.touch.reset(); this.#strip(); });
    document.addEventListener('fullscreenchange', () => {
      if (!document.fullscreenElement && this.#fullscreen) this.#exitFullscreen();
    });
    // The Host lets go of keys at once if this still gets out.
    window.addEventListener('pagehide', () => this.leave());
    // The keyboard of a phone covers the page instead of resizing it.
    const viewport = window.visualViewport;
    const resize = () => {
      if (viewport.scale !== 1) return;
      $('session').style.setProperty('--height', `${viewport.height}px`);
      $('session').style.setProperty('--top', `${viewport.offsetTop}px`);
    };
    viewport?.addEventListener('resize', resize);
    viewport?.addEventListener('scroll', resize);
    if (viewport) resize();
  }
}
