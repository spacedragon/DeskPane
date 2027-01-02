// One desktop session: which messages follow from what the Host reports. No DOM
// here, so tests can drive it with a fake link and a fake clock.

import { LanPath } from './rtc.js';

/** The first sound stream. Each further one counts down. */
const AUDIO_STREAM = 65535;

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
  #invalidated = false;
  #pendingRecoveryFrame = null;
  #recoveryHealth = null;
  #blockedEpoch = null;
  #awaitingRecoveryKey = false;
  #recoveryAsked = false;
  #recoveredAt = 0;
  #audioRestartPending = false;
  #shown = null;
  #acked = null;
  #ackedAt = 0;
  #ready = false;
  #wanted;
  #turn = 0;
  #resumedAt = 0;
  #visible = true;
  #stopsPending = 0;
  #streaming = null;
  #listening;
  #audioStream = AUDIO_STREAM;
  #requestedAudioStream = null;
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
    this.#input.macosHost = !!this.capabilities.macos_keyboard;
    // A new connection binds a fresh epoch history to the shared picture.
    this.#picture.resetHistory?.();
    /** What the Host last said about its picture and sound. */
    this.video = null;
    this.audio = null;
    this.undecodable = false;
    this.#heard = now();
  }

  start({ visible = true } = {}) {
    this.#visible = visible;
    this.#link.listen({
      message: (message) => this.#receive(message),
      video: (frame) => this.#frame(frame),
      gap: (epoch) => this.#streaming && this.#picture.lost(epoch, 'frame_lost'),
      // Packets of a stream that was stopped can still be on their way.
      audio: (stream, seq, data) => stream === this.#requestedAudioStream && this.#sound?.accept(seq, data),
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
    if (this.#listening) {
      // The replacement capture may not be ready yet; start sound once
      // the stream reports running instead of racing its startup.
      this.#audioRestartPending = true;
      this.#startSound();
    }
  }

  #relay(reason) {
    if (!this.#lan || this.#ended) return;
    this.#stopSound();
    this.video = null;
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
    if (!this.#visible || !this.#wanted || !this.hostControl || this.#streaming === null
        || epoch === null || this.#health.epoch == null || this.#acked?.turn !== this.#turn) return null;
    // As in the native client, a new video epoch can repair the same
    // confirmed desktop. Keep its input token so a physical key-up can
    // arrive during the gap. Never acquire a token through this exception.
    const continuing = this.capabilities.desktop_input && this.#ready && this.#input.epoch === epoch;
    return continuing || this.#acked.epoch === this.#health.epoch ? epoch : null;
  }

  #gate(reason) {
    const epoch = this.#confirmed();
    const before = this.#input.epoch;
    if (epoch !== null && (!this.#ready || before !== epoch)) {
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
    this.display = id;
    this.#send('select_display', { display_id: id });
    this.#on.change();
  }

  #watch() {
    const target = this.target;
    if (!this.#visible || !target || !this.capabilities.video_stream || !this.codecs.length) return;
    this.#picture.stop();
    this.#shown = this.#acked = null;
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
      // The Host ends audio with the video it stopped while hidden, so
      // rebuild both media paths, not just the picture.
      this.#startMedia();
    } else {
      this.#input.allow(null, 'window_blur');
      this.#relay('hidden');
      this.#announce(false);
      // Health and stop replies share the ordered control stream. A quick
      // foreground return can race both the last health and the last key.
      this.#health = null;
      this.#stopsPending++;
      this.#stopSound();
      this.video = null;
      this.#send('stop_stream', { stream_id: 0 });
      this.#streaming = null;
      this.#picture.stop();
    }
    this.#on.change();
  }

  /** The decoder gave up on a codec. */
  decoderFailed(codec) {
    this.codecs = this.codecs.filter((c) => c !== codec);
    this.#picture.stop();
    if (this.codecs.length) this.#watch();
    else {
      this.undecodable = true;
      this.#streaming = null;
      this.#send('stop_stream', { stream_id: 0 });
      this.#gate('signal_lost');
    }
    this.#on.change();
  }

  needKey(epoch, reason) {
    if (this.#streaming !== null) this.#send('request_idr', { stream_id: 0, reason, ...(epoch && { epoch }) });
  }

  // A key frame may recover a cleared picture only when it matches the
  // health report that announced the Host's return: same epoch and a
  // sequence at least as new as that health's latest. An old key frame
  // racing the recovery has a smaller sequence, and an epoch alone
  // cannot tell it apart because the Host reuses epochs after a Blank.
  #isRecoveryFrame(frame) {
    const health = this.#recoveryHealth;
    if (!health || !frame.key || frame.epoch !== health.epoch) return false;
    if (health.latest != null) return frame.seq >= health.latest;
    return this.#blockedEpoch === null || frame.epoch > this.#blockedEpoch;
  }

  #frame(frame) {
    this.#heard = this.#now();
    if (this.#invalidated) {
      if (this.#isRecoveryFrame(frame)) {
        this.#invalidated = false;
        this.#recoveryHealth = null;
        this.#awaitingRecoveryKey = false;
        if (this.#streaming !== null) {
          frame.turn = this.#turn;
          this.#picture.accept(frame, this.#health?.epoch);
        }
      } else if (frame.key) {
        // Hold only the newest key frame until a health report can say
        // whether it belongs to the recovered stream. Dropping it
        // instead would ask for another key that may again beat health.
        this.#pendingRecoveryFrame = frame;
      }
      return;
    }
    if (this.#streaming !== null) {
      frame.turn = this.#turn;
      this.#picture.accept(frame, this.#health?.epoch);
    }
  }

  /** The picture is gone: clear it at once, drop the input token, and wait
   *  for a health report showing the Host is back before any frame can be
   *  shown or controlled again. */
  #invalidate(reason) {
    this.#invalidated = true;
    this.#pendingRecoveryFrame = null;
    this.#recoveryHealth = null;
    this.#blockedEpoch = this.#health?.epoch ?? null;
    this.#awaitingRecoveryKey = false;
    this.#recoveryAsked = false;
    this.#shown = this.#acked = null;
    this.#ready = false;
    this.#input.allow(null, reason);
    this.#picture.stop({ clear: true });
    this.#on.change();
  }

  /** Called once the canvas holds the frame. */
  shown({ epoch, seq, key, turn = this.#turn }) {
    if (this.#invalidated) return;
    if (key) this.#awaitingRecoveryKey = false;
    const first = this.#shown === null;
    const urgent = key || this.#acked?.epoch !== epoch || this.#acked.turn !== turn;
    this.#shown = { epoch, seq, turn };
    if (urgent || this.#now() - this.#ackedAt >= 100) this.#ack();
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
        if (this.#stopsPending) return;
        this.#health = payload;
        // The Host may be back when a health report after the clear
        // carries an input token, when the page only watches, or when
        // the Host never negotiated desktop input at all (for example
        // Screen Recording without Accessibility): such a Host never
        // issues a token, and waiting for one would black the picture
        // forever. Recovery is read-only in that case; no input is
        // granted without a token either way.
        if (this.#invalidated && (!this.#wanted || payload.input_epoch != null || !this.capabilities.desktop_input)) {
          // Only the first recovery health starts the wait clock. The
          // Host's regular health heartbeat must not postpone the
          // repair request forever.
          if (this.#recoveryHealth === null) this.#recoveredAt = this.#now();
          else if (payload.epoch !== this.#recoveryHealth.epoch || payload.latest !== this.#recoveryHealth.latest) {
            this.#recoveryAsked = false;
          }
          this.#recoveryHealth = payload;
          if (!this.#recoveryAsked) this.#awaitingRecoveryKey = true;
          // A key frame may already be waiting for this report.
          const pending = this.#pendingRecoveryFrame;
          this.#pendingRecoveryFrame = null;
          if (pending && this.#isRecoveryFrame(pending)) {
            this.#invalidated = false;
            this.#recoveryHealth = null;
            this.#awaitingRecoveryKey = false;
            if (this.#streaming !== null) {
              pending.turn = this.#turn;
              this.#picture.accept(pending, this.#health?.epoch);
            }
          }
        }
        if (this.#picture.refreshPending) this.#picture.confirmRefresh(payload.epoch);
        return this.#gate();
      case 'video_stream_status':
        if (payload.stream_id !== 0) return;
        if (this.#lan && ['unsupported', 'error', 'secure_desktop_protected'].includes(payload.state)) {
          this.video = payload;
          this.#invalidate('video_unavailable');
          return this.#relay('codec');
        }
        if (this.#stopsPending && payload.state === 'stopped' && payload.reason === 'stopped_by_client') {
          this.#stopsPending--;
        }
        // An answer to an earlier request can arrive after a new one.
        if (payload.state === 'stopped' && this.#streaming !== null) return;
        this.video = payload;
        if (payload.state === 'running') this.#startSound();
        if (['secure_desktop_protected', 'error', 'unsupported'].includes(payload.state)) {
          this.#audioRestartPending = true;
        }
        if (['secure_desktop_protected', 'error'].includes(payload.state)) {
          this.#invalidate(payload.state);
        } else {
          this.#on.change();
        }
        return;
      case 'audio_stream_status':
        if (payload.stream_id !== this.#requestedAudioStream) return;
        this.audio = payload;
        // A terminal state ends this request: a later mute must not stop
        // a stream that already failed or stopped, and the next running
        // video may request a fresh one. Stale IDs never reach here.
        if (['error', 'unsupported', 'stopped'].includes(payload.state)) {
          this.#requestedAudioStream = null;
        }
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
        this.displays = payload.displays;
        this.display = payload.selected_display_id ?? this.display;
        // The same display can come back with another size or place.
        if (this.#lan) return this.#relay('display');
        // Stop any outstanding relay audio stream before discarding its ID
        // (Windows and non-macOS hosts keep audio running independently of
        // video), then restart once the new capture reports running.
        this.#stopSound();
        this.#audioRestartPending = true;
        this.video = null;
        if (this.target) this.#watch();
        else this.#streaming = null;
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
    const now = this.#now();
    if (now - this.#lastPing >= 2000) {
      this.#lastPing = now;
      this.#send('ping', { seq: ++this.#pings, sent_at_ms: Date.now() });
    }
    // The Host reports its state four times a second.
    if (this.#visible && now - this.#heard > 6000) return this.#end(true);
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
    if (this.#awaitingRecoveryKey && this.#pendingRecoveryFrame === null && this.#health?.epoch != null && now - this.#recoveredAt >= 400) {
      this.#awaitingRecoveryKey = false;
      this.#recoveryAsked = true;
      this.#picture.ask?.(this.#health.epoch, 'awaiting_picture');
    }
    if (!this.#shown) return;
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
    if (!this.#audible || !this.#listening || this.#requestedAudioStream !== null || !this.#visible) return;
    if (this.#audioRestartPending && this.video?.state !== 'running') return;
    this.#audioRestartPending = false;
    const stream_id = this.#audioStream;
    this.#audioStream = stream_id > 1 ? stream_id - 1 : AUDIO_STREAM;
    this.#requestedAudioStream = stream_id;
    this.audio = null;
    // The new stream restarts its sequence; the callback above already
    // filters packets from the previous stream ID.
    this.#sound?.resetStream?.();
    this.#send('start_audio_stream', { stream_id });
  }

  #stopSound() {
    if (this.#requestedAudioStream === null) return;
    // Only an outstanding request has a valid u16 ID to stop.
    const stream_id = this.#requestedAudioStream;
    this.#requestedAudioStream = null;
    this.#send('stop_audio_stream', { stream_id });
  }

  /** The Host captures and sends its sound only while someone wants to hear it. */
  get listening() {
    return this.#listening;
  }

  set listening(listening) {
    if (listening === this.#listening) return;
    this.#listening = listening;
    if (this.#lan && !this.#lan.active) return;
    if (listening) this.#startSound();
    else this.#stopSound();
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
