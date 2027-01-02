// One desktop session: which messages follow from what the Host reports. No DOM
// here, so tests can drive it with a fake link and a fake clock.

import { LanPath } from './rtc.js';

/** The first sound stream. Each further one counts down. */
const AUDIO_STREAM = 65535;
// Running or a single good frame between errors must not refill this budget.
const VIDEO_RETRY_MS = [500, 2000];
const VIDEO_RESTART_MS = 10_000;
// A delivered key can hold the Host's repair slot for one second.
// Allow one more health interval before asking for a replacement.
const TURN_REFRESH_MS = 1250;

export class Desktop {
  #link;
  #picture;
  #input;
  #sound;
  #on;
  #now;
  #timer = null;
  #pings = 0;
  #lastPing = 0;
  #heard;
  #health = null;
  #shown = null;
  #acked = null;
  #ackedAt = 0;
  #ready = false;
  #wanted;
  #turn = 0;
  #resumedAt = 0;
  #refreshTurn = false;
  #visible = true;
  #stopsPending = 0;
  #missedLegacyFrame = false;
  #layoutRevision = 0;
  #streaming = null;
  #replacing = false;
  #retries = 0;
  #retryAt = null;
  #recovering = false;
  #restartDeadline = null;
  #retired = null;
  #listening;
  #audioStream = AUDIO_STREAM + 1;
  #ended = false;
  #lan = null;
  fallback = null;
  #error = null;

  /**
   * @param link from `transport.js`
   * @param options `{picture, input, sound, listening, codecs, control, policy, on, now}`.
   *   `on` has `change()` and `ended({error, lost})`.
   */
  constructor(link, { picture, input, sound, listening = true, codecs, control, policy, on, now = () => performance.now() }) {
    this.#link = link;
    this.#picture = picture;
    this.#input = input;
    this.#sound = sound;
    this.#listening = listening;
    this.#on = on;
    this.#now = now;
    this.#wanted = control;
    this.codecs = codecs;
    this.policy = policy;
    const { welcome } = link;
    this.displays = welcome.displays;
    this.display = welcome.selected_display?.id ?? null;
    this.hostControl = welcome.control_enabled;
    this.capabilities = welcome.capabilities;
    /** What the Host last said about its picture and sound. */
    this.video = null;
    this.videoInterrupted = false;
    this.audio = null;
    this.undecodable = false;
    this.#heard = now();
  }

  start({ visible = true } = {}) {
    this.#visible = visible;
    this.#link.listen({
      message: (message) => this.#receive(message),
      video: (frame) => this.#frame(frame),
      gap: (epoch) => !this.#ended && this.#streaming && !this.#retired?.has(epoch) && this.#picture.lost(epoch, 'frame_lost'),
      // Packets of a stream that was stopped can still be on their way.
      audio: (stream, seq, data) => !this.#ended && stream === this.#audioStream && this.#sound?.accept(seq, data),
      closed: (reason) => {
        if (reason === 'revoked') this.#error = { code: 'unauthorized', message: 'deskpane:revoked' };
        if (reason === 'taken_over') this.#error = { code: 'session_busy', message: 'taken_over' };
        this.#end(true);
      },
    });
    this.#timer = setInterval(() => this.tick(), 100);
    this.#announce(false);
    if (visible && this.hostControl && this.target && this.capabilities.webrtc_lan && this.codecs.includes('h264')
        && globalThis.RTCPeerConnection && globalThis.HTMLVideoElement?.prototype.requestVideoFrameCallback) {
      this.#lan = new LanPath(this.#picture, this.#sound, {
        candidate: (candidate) => this.#send('rtc_candidate', { candidate }),
        offer: (sdp) => this.#send('rtc_offer', { sdp }),
        ready: () => this.#startMedia(),
        turn: () => this.#turn,
        fallback: (reason) => this.#relay(reason),
      });
      this.#lan.start(!!this.#audible, this.capabilities.webrtc_ice === true);
    } else this.#startMedia();
  }

  #startMedia() {
    this.#watch();
    if (this.#listening) this.#startSound();
  }

  #relay(reason) {
    if (!this.#lan || this.#ended) return;
    this.#lan.close();
    // Clear the local key state without sending a second release over iroh.
    this.#input.allow(null, 'signal_lost');
    this.#lan = null;
    this.fallback = reason;
    // This ordered iroh barrier tears down the old sender and releases every
    // held input before a new stream can acquire a fresh input epoch.
    this.#send('rtc_stop', { reason });
    this.#ready = false;
    this.#shown = this.#acked = this.#health = null;
    this.#announce(false);
    this.#startMedia();
    this.#on.change();
  }

  input(type, payload) {
    this.#send(type, payload);
  }

  #send(type, payload) {
    if (this.#ended) return;
    if (this.#lan && (['input_event', 'release_all_input', 'video_presented'].includes(type)
        || (type === 'control_state' && payload.active))) {
      if (this.#lan.active) this.#lan.send(type, payload);
    } else this.#link.send(type, payload);
  }

  // Control ------------------------------------------------------------------

  /** Whether the user wants to control the Host rather than watch. */
  get control() {
    return this.#wanted;
  }

  set control(wanted) {
    if (wanted === this.#wanted) return;
    this.#wanted = wanted;
    if (!wanted) this.#input.allow(null, 'control_paused');
    else {
      // A queued decode or a repeated acknowledgement of the old picture
      // must not re-enable input after a pause.
      this.#turn++;
      this.#resumedAt = this.#now();
      if (this.#retired && this.#picture.discardUnconfirmed()) this.#refreshTurn = true;
    }
    this.#ready = false;
    // The Host closes a direct peer on any inactive declaration. A watcher
    // is already inactive. Wait for a fresh matched picture before ready.
    if (!wanted && this.#lan) return this.#relay('paused');
    if (!this.#lan) this.#announce(false);
    this.#gate();
    this.#on.change();
  }

  /** Whether input reaches the Host right now. */
  get controlling() {
    return this.#input.active;
  }

  #announce(active) {
    const reason = active ? 'ready' : this.#wanted ? 'awaiting_picture' : 'user_toggle';
    this.#send('control_state', { active, reason });
  }

  /** The Host accepts input only for the desktop that this page has shown. */
  #confirmed() {
    const epoch = this.#health?.input_epoch ?? null;
    if (!this.capabilities.video_visibility || !this.#visible || !this.#wanted || !this.hostControl || this.#streaming === null
        || epoch === null || this.#health.epoch == null || this.#acked?.turn !== this.#turn) return null;
    // As in the native client, a new video epoch can repair the same
    // confirmed desktop. Keep its input token so a physical key-up can
    // arrive during the gap. Never acquire a token through this exception.
    const continuing = this.capabilities.desktop_input && this.#ready && this.#input.epoch === epoch;
    return continuing || this.#acked.epoch === this.#health.epoch ? epoch : null;
  }

  #gate(reason) {
    if (this.#acked && this.#acked.epoch === this.#health?.epoch) {
      this.#retired = null;
      this.#recovering = false;
      this.#restartDeadline = null;
    }
    const epoch = this.#confirmed();
    const before = this.#input.epoch;
    if (epoch !== null && !this.#ready) {
      this.#ready = true;
      this.#announce(true);
    }
    this.#input.allow(epoch, reason);
    if (before !== this.#input.epoch) this.#on.change();
  }

  // Picture ------------------------------------------------------------------

  /** The display that is shown, or would be. */
  get target() {
    const { displays } = this;
    return displays.find((d) => d.id === this.display) ?? displays.find((d) => d.is_primary) ?? displays[0] ?? null;
  }

  selectDisplay(id) {
    if (id === this.display) return;
    if (!this.#lan && this.#streaming !== null) this.#stopPicture();
    this.#retryAt = this.#restartDeadline = null;
    this.videoInterrupted = false;
    this.display = id;
    this.#send('select_display', { display_id: id });
    this.#on.change();
  }

  #watch() {
    const target = this.target;
    if (this.#ended || !this.#visible || !target || !this.capabilities.video_stream || !this.codecs.length) return;
    this.#retryAt = null;
    this.#refreshTurn = false;
    this.#restartDeadline = this.#recovering ? this.#now() + VIDEO_RESTART_MS : null;
    this.video = null;
    this.videoInterrupted = false;
    this.#picture.stop({ waitForHealth: this.#retired !== null });
    this.#shown = this.#acked = null;
    this.#replacing = this.#streaming !== null;
    if (this.#replacing) {
      this.#health = null;
      this.#ready = false;
      this.#input.allow(null, 'signal_lost');
    }
    this.#streaming = target.id;
    this.#send('start_stream', {
      ...(this.capabilities.video_policy && { policy: this.policy }),
      stream_id: 0,
      target: { kind: 'display', display_id: target.id },
      codec_prefs: this.#lan ? ['h264'] : this.codecs,
      max_width: 3840,
      max_height: 2160,
      scale_factor: 1,
      max_fps: 60,
      cursor_mode: 'remote_only',
    });
  }

  #stopPicture() {
    const streaming = this.#streaming !== null;
    // The last draw and the last health report can belong to different
    // epochs. Neither is evidence for the next stream.
    if (streaming) {
      this.#input.allow(null, 'signal_lost');
      this.#ready = false;
      if (this.capabilities.video_visibility && (this.#shown || this.#health || !this.#retired)) {
        this.#retired = new Set([this.#shown?.epoch, this.#health?.epoch]);
      }
    }
    this.#missedLegacyFrame = false;
    this.#health = this.#shown = this.#acked = null;
    this.#streaming = null;
    this.#retryAt = this.#restartDeadline = null;
    if (streaming) {
      // Health and stop replies share the ordered control stream. A new
      // start can race the last status and key from the old stream.
      this.#stopsPending++;
      this.#send('stop_stream', { stream_id: 0 });
    }
    this.#picture.stop({ clear: true });
  }

  #replacePicture() {
    // A codec or display change reuses stream zero. Starting/Running can
    // still be queued for the previous sender, so require the stop reply.
    if (this.#streaming !== null) this.#stopPicture();
    if (this.target) this.#watch();
  }

  #interrupt(retryable) {
    // A failed sender may never answer an IDR. Retire it on the ordered
    // control stream without touching the visit or the independent audio.
    this.#input.allow(null, 'signal_lost');
    if (this.#ready) this.#announce(false);
    this.#ready = false;
    this.#turn++;
    this.#stopPicture();
    this.#recovering = retryable && this.#retries < VIDEO_RETRY_MS.length;
    if (this.#recovering) {
      this.#retryAt = this.#now() + VIDEO_RETRY_MS[this.#retries++];
    } else this.videoInterrupted = true;
    this.#on.change();
  }

  retryVideo() {
    if (!this.videoInterrupted || this.#ended || !this.#visible) return;
    this.#retries = 0;
    this.#recovering = true;
    this.#watch();
    this.#on.change();
  }

  setPolicy(policy) {
    this.policy = policy;
    if (this.capabilities.video_policy) this.#send('set_video_policy', policy);
  }

  /** Nobody sees a hidden page, so the Host neither encodes nor is controlled. */
  set visible(visible) {
    if (visible === this.#visible) return;
    this.#visible = visible;
    this.#ready = false;
    if (visible) {
      // Timers and packets stood still too. Give the Host a moment to answer.
      this.#heard = Math.max(this.#heard, this.#now() - 3000);
      if (!this.videoInterrupted) this.#watch();
    } else {
      this.#input.allow(null, 'window_blur');
      this.#relay('hidden');
      this.#announce(false);
      this.#stopPicture();
    }
    this.#on.change();
  }

  /** The decoder gave up on a codec. */
  decoderFailed(codec) {
    if (this.#ended || this.#streaming === null) return;
    this.codecs = this.codecs.filter((c) => c !== codec);
    if (this.codecs.length) this.#replacePicture();
    else {
      this.#picture.stop();
      this.undecodable = true;
      this.#restartDeadline = null;
      this.#streaming = null;
      this.#send('stop_stream', { stream_id: 0 });
      this.#gate('signal_lost');
    }
    this.#on.change();
  }

  needKey(epoch, reason) {
    if (this.#streaming !== null) this.#send('request_idr', { stream_id: 0, reason, ...(epoch && { epoch }) });
  }

  #frame(frame) {
    if (this.#ended || this.#retired?.has(frame.epoch)) return;
    this.#heard = this.#now();
    if (this.#streaming !== null) {
      // Untagged video cannot be matched to health. Do not decode across
      // the ordered stop barrier, even if the new key beats the reply.
      if (!this.capabilities.video_visibility && this.#stopsPending) {
        this.#missedLegacyFrame = true;
        return;
      }
      frame.turn = this.#turn;
      this.#picture.accept(frame, this.#health?.epoch);
    }
  }

  /** Called once the canvas holds the frame. */
  shown({ epoch, seq, key, turn = this.#turn }) {
    if (this.#ended || this.#streaming === null || this.#retired?.has(epoch)) return;
    if (this.#retired && epoch !== this.#health?.epoch) return;
    if (this.#retired && turn !== this.#turn) return;
    this.#refreshTurn = false;
    const first = this.#shown === null;
    const urgent = key || this.#acked?.epoch !== epoch || this.#acked.turn !== turn;
    this.#shown = { epoch, seq, turn };
    if (!this.capabilities.video_visibility) {
      // A legacy picture restores viewing only. It cannot confirm input.
      this.#recovering = false;
      this.#restartDeadline = null;
    } else if (urgent || this.#now() - this.#ackedAt >= 100) this.#ack();
    if (first) this.#on.change();
  }

  get picturing() {
    return this.#shown !== null;
  }

  #ack() {
    if (!this.#shown || this.#ended) return;
    this.#acked = this.#shown;
    this.#ackedAt = this.#now();
    this.#send('video_presented', { epoch: this.#shown.epoch, seq: this.#shown.seq });
    this.#gate();
  }

  // Messages -----------------------------------------------------------------

  #receive({ type, payload }) {
    if (this.#ended) return;
    this.#heard = this.#now();
    switch (type) {
      case 'rtc_candidate':
        return this.#lan?.candidate(payload.candidate);
      case 'rtc_answer':
        return this.#lan?.answer(payload.sdp);
      case 'rtc_stop':
        return this.#relay(payload.reason);
      case 'ping':
        return this.#send('pong', payload);
      case 'video_health':
        if (!this.capabilities.video_visibility || this.#stopsPending || (!this.#lan && this.#streaming === null)) return;
        if (this.#retired?.has(payload.epoch)) return;
        this.#health = payload;
        if (this.#retired) this.#picture.confirmHealth(payload.epoch);
        if (this.#picture.refreshPending) this.#picture.confirmRefresh(payload.epoch);
        return this.#gate();
      case 'video_stream_status':
        if (payload.stream_id !== 0) return;
        if (this.#stopsPending && payload.state === 'stopped' && payload.reason === 'stopped_by_client') {
          this.#stopsPending--;
          if (!this.#stopsPending && this.#missedLegacyFrame) {
            this.#missedLegacyFrame = false;
            this.needKey(null, 'waiting_for_key');
          }
          return;
        }
        if (this.#stopsPending) return;
        if (this.#lan && ['unsupported', 'error'].includes(payload.state)) return this.#relay('codec');
        if (this.#streaming === null || this.#streaming !== this.target?.id) return;
        // An in-place replacement (e.g. RTC fallback) has no stop reply.
        // The Host sends Starting before it can fail the new request.
        if (payload.state === 'starting' || payload.state === 'running') this.#replacing = false;
        if (this.#replacing && payload.state === 'error') return;
        if (payload.state === 'stopped') return;
        this.video = payload;
        if (payload.state === 'error' || payload.state === 'unsupported') {
          return this.#interrupt(payload.state === 'error' && payload.reason == null);
        }
        if (payload.state === 'secure_desktop_protected') this.#restartDeadline = null;
        return this.#on.change();
      case 'audio_stream_status':
        if (payload.stream_id !== this.#audioStream) return;
        this.audio = payload;
        return this.#on.change();
      case 'control_state':
        if (payload.reason === 'display_changed' && !payload.active) {
          // Confirmed again with the next picture that is shown.
          this.#input.allow(null, 'display_changed');
          this.#ready = false;
          this.#acked = null;
        } else {
          if (payload.active && !this.hostControl) this.#ready = false;
          this.hostControl = payload.active;
        }
        if (!payload.active && this.#lan) return this.#relay('paused');
        this.#gate('host_paused');
        return this.#on.change();
      case 'display_state': {
        if (payload.layout_revision > 0) {
          if (payload.layout_revision <= this.#layoutRevision) return;
          this.#layoutRevision = payload.layout_revision;
        }
        this.#retryAt = this.#restartDeadline = null;
        this.#retries = 0;
        this.videoInterrupted = false;
        this.displays = payload.displays;
        this.display = payload.selected_display_id ?? this.display;
        // The same display can come back with another size or place.
        if (this.#lan) return this.#relay('display');
        this.#replacePicture();
        this.#gate('display_changed');
        return this.#on.change();
      }
      case 'error':
        this.#error = payload;
        if (payload.code === 'unauthorized') this.#end(true);
        else this.#on.change();
        return;
      default:
    }
  }

  tick() {
    if (this.#ended) return;
    const now = this.#now();
    if (now - this.#lastPing >= 2000) {
      this.#lastPing = now;
      this.#send('ping', { seq: ++this.#pings, sent_at_ms: Date.now() });
    }
    // The Host reports its state four times a second.
    if (this.#visible && now - this.#heard > 6000) return this.#end(true);
    if (this.#retryAt !== null && now >= this.#retryAt) this.#watch();
    if (this.#restartDeadline !== null && now >= this.#restartDeadline) return this.#interrupt(false);
    // An idle desktop may send nothing after the discarded key. Ask once
    // for this turn, unless a new picture or a decoder repair got there first.
    if (this.#refreshTurn && this.#health?.epoch != null && now - this.#resumedAt >= TURN_REFRESH_MS
        && !this.#picture.backlog) {
      this.#refreshTurn = false;
      if (!this.#picture.refreshPending) this.needKey(this.#health.epoch, 'awaiting_picture');
    }
    // A lost or throttled request may be the last event on a still desktop.
    // Retry against the current Host epoch even before the first presentation.
    if (!this.#lan && this.#streaming !== null && this.#health?.epoch != null && this.#picture.refreshPending) {
      this.#picture.ask(this.#health.epoch, 'waiting_for_key');
    }
    // An idle direct desktop may never send another frame. A late pair
    // from the previous Host epoch cannot satisfy a new control request.
    if (this.#lan?.active && this.#turn > 0 && this.#wanted && !this.#ready && this.hostControl
        && this.#health?.epoch != null && now - this.#resumedAt >= 400
        && (this.#shown?.turn !== this.#turn || this.#shown.epoch !== this.#health.epoch)) {
      // Each repair can advance the Host epoch faster than a slow viewer
      // can draw it. Start over on the relay with a fresh input gate.
      if (now - this.#resumedAt >= 4000) return this.#relay('stalled');
      this.#picture.ask(this.#health.epoch, 'awaiting_picture');
    }
    if (!this.#shown || !this.capabilities.video_visibility) return;
    const pending = this.#shown !== this.#acked;
    const still = this.#health?.latest === this.#shown.seq && this.#health.epoch === this.#shown.epoch;
    if (!this.#lan && still && !this.#picture.refreshPending && this.#wanted && this.hostControl && this.#shown.turn !== this.#turn
        && !this.#picture.backlog && now - this.#resumedAt >= 400) {
      this.#picture.ask(this.#shown.epoch, 'awaiting_picture');
    }
    if (now - this.#ackedAt >= (pending ? 100 : 400) && (pending || still)) this.#ack();
  }

  get #audible() {
    return this.#sound?.format && this.capabilities.audio_stream;
  }

  #startSound() {
    if (this.#audible) this.#send('start_audio_stream', { stream_id: --this.#audioStream });
  }

  /** The Host captures and sends its sound only while someone wants to hear it. */
  set listening(listening) {
    if (listening === this.#listening) return;
    this.#listening = listening;
    if (this.#lan && !this.#lan.active) return;
    if (listening) this.#startSound();
    else if (this.#audible) this.#send('stop_audio_stream', { stream_id: this.#audioStream });
  }

  /** Whether the Host sends sound: `off` if it does not share any, `failed` or `on`. */
  get hostSound() {
    if (!this.capabilities.audio_stream) return 'off';
    return ['unsupported', 'error'].includes(this.audio?.state) ? 'failed' : 'on';
  }

  get rtt() {
    return this.#lan ? this.#lan.stats.rtt : this.#link.rtt();
  }

  get route() {
    const stats = this.lanStats;
    if (!stats) return this.#link.route;
    return stats.pair && stats.frames && stats.video ? stats.route : 'checking';
  }

  get lanStats() {
    return this.#lan?.stats;
  }

  // End ----------------------------------------------------------------------

  /**
   * Ends the session on request. Held keys are released first. With `end` the
   * Host does not let this page come back.
   */
  stop({ end = false } = {}) {
    this.#end(false, end);
  }

  #end(lost, end = false) {
    if (this.#ended) return;
    this.#input.allow(null, 'disconnect');
    this.#ended = true;
    clearInterval(this.#timer);
    this.#lan?.close();
    this.#lan = null;
    this.#link.close({ end });
    this.#picture.stop({ clear: true });
    this.#sound?.reset();
    this.#on.ended({ lost, error: this.#error });
  }
}
