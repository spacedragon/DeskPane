// Decodes the Host's picture with WebCodecs and draws it at once.

const CODECS = { 1: 'hevc', 2: 'h264' };
const HEVC = 'hev1.1.6.L153.B0';
/** Pictures inside the decoder before a new key frame is quicker. */
const MAX_BACKLOG = 30;

/** `avc1.PPCCLL` of an Annex B key frame, from its parameter set. */
export function h264Codec(data) {
  for (let i = 0; i + 6 < data.length; i++) {
    if (data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 1 && (data[i + 3] & 31) === 7) {
      const hex = [...data.subarray(i + 4, i + 7)].map((b) => b.toString(16).padStart(2, '0'));
      return `avc1.${hex.join('')}`;
    }
  }
  return null;
}

/** What this browser decodes, in the order the Host should prefer it. */
export async function videoCodecs() {
  if (typeof VideoDecoder === 'undefined') return [];
  const can = async (codec) => {
    try {
      const size = { codedWidth: 1920, codedHeight: 1080 };
      return (await VideoDecoder.isConfigSupported({ codec, ...size, optimizeForLatency: true })).supported;
    } catch {
      return false;
    }
  };
  const [h264, hevc] = await Promise.all([can('avc1.640033'), can(HEVC)]);
  return [h264 && 'h264', hevc && 'hevc'].filter(Boolean);
}

export class Picture {
  #decoder = null;
  #config = '';
  #waiting = true;
  #asked = 0;
  refreshPending = false;
  #repairKey = null;
  #inside = new Map();
  #waitForHealth = false;
  #healthEpoch = null;
  #pending = null;
  #count = 0;
  #errors = [];

  /**
   * @param canvas where to draw
   * @param on `shown(frame)`, `needKey(epoch, reason)`, `failed(codec)` and
   *   `rtt()` in milliseconds or null
   */
  constructor(canvas, on) {
    this.canvas = canvas;
    this.context = canvas.getContext('2d', { alpha: false, desynchronized: true });
    this.on = on;
    this.stats = { frames: 0, bytes: 0, keys: 0, codec: '' };
  }

  get backlog() {
    return this.#inside.size;
  }

  get waiting() {
    return this.#waiting;
  }

  // Control started before a replacement picture could be confirmed. Both
  // the held output and callbacks still in the decoder predate this turn.
  discardUnconfirmed() {
    if (!this.#waitForHealth || (!this.#pending && !this.backlog)) return false;
    this.#pending?.picture.close();
    this.#pending = null;
    // Keep the decoder references for a new delta, but ignore old output.
    this.#inside.clear();
    return true;
  }

  // Video and health can arrive in either order. An older key must
  // not silence the next request for the Host's current epoch.
  confirmRefresh(epoch) {
    if (epoch != null && epoch === this.#repairKey) this.refreshPending = false;
  }

  accept(frame, healthEpoch) {
    const codec = CODECS[frame.codec];
    if (!codec) return this.on.failed('unknown');
    this.stats.bytes += frame.data.length;
    if (this.#waiting && !frame.key) return this.ask(frame.epoch, 'waiting_for_key');
    if (frame.key) {
      const config = codec === 'h264' ? h264Codec(frame.data) : HEVC;
      if (!config) return this.ask(frame.epoch, 'no_parameters');
      // A fresh key can replace the entire pre-resume queue, even when
      // it is too short to trigger backlog recovery. Deltas need that queue.
      const stale = this.backlog > 0 && this.#inside.values().next().value.turn !== frame.turn;
      if (stale || config !== this.#config || this.#decoder?.state !== 'configured') this.#open(config, codec);
      this.stats.keys++;
      this.#waiting = false;
    } else if (this.backlog > MAX_BACKLOG) {
      // The next key must not queue behind the very pictures it replaces.
      // Closing also fences late output callbacks from the discarded decoder.
      this.#drop();
      this.lost(frame.epoch, 'decoder_backlog');
      return;
    }
    if (this.refreshPending && frame.key) {
      this.#repairKey = frame.epoch;
      this.confirmRefresh(healthEpoch);
    }
    // The timestamp only has to be unique. It finds the frame again.
    const timestamp = ++this.#count * 1000;
    this.#inside.set(timestamp, frame);
    try {
      this.#decoder.decode(new EncodedVideoChunk({
        type: frame.key ? 'key' : 'delta', timestamp, data: frame.data,
      }));
    } catch {
      this.#broken(this.#decoder, codec, frame.epoch);
    }
    frame.data = null;
  }

  #open(config, codec) {
    this.#drop();
    this.#config = config;
    this.stats.codec = codec;
    const decoder = new VideoDecoder({
      output: (picture) => this.#draw(decoder, picture),
      error: () => this.#broken(decoder, codec, null),
    });
    this.#decoder = decoder;
    decoder.configure({ codec: config, optimizeForLatency: true });
  }

  #draw(decoder, picture) {
    const frame = this.#inside.get(picture.timestamp);
    if (decoder !== this.#decoder || !frame) return picture.close();
    // Frames before this one were skipped by the decoder.
    for (const timestamp of this.#inside.keys()) {
      if (timestamp <= picture.timestamp) this.#inside.delete(timestamp);
    }
    // A replacement key may beat the ordered stop reply and health. Keep
    // decoding deltas, but hold only the newest output off the canvas.
    if (this.#waitForHealth && frame.epoch !== this.#healthEpoch) {
      this.#pending?.picture.close();
      this.#pending = { frame, picture };
      return;
    }
    this.#present(frame, picture);
  }

  confirmHealth(epoch) {
    this.#healthEpoch = epoch;
    if (!this.#pending || this.#pending.frame.epoch !== epoch) return;
    const { frame, picture } = this.#pending;
    this.#pending = null;
    this.#present(frame, picture);
  }

  #present(frame, picture) {
    this.#pending?.picture.close();
    this.#pending = null;
    this.#waitForHealth = false;
    const { displayWidth: width, displayHeight: height } = picture;
    if (this.canvas.width !== width || this.canvas.height !== height) {
      this.canvas.width = width;
      this.canvas.height = height;
    }
    this.context.drawImage(picture, 0, 0);
    picture.close();
    this.stats.frames++;
    this.on.shown(frame);
  }

  drawTrack(video) {
    const { videoWidth: width, videoHeight: height } = video;
    if (!width || !height || video.readyState < 2) return false;
    if (this.canvas.width !== width || this.canvas.height !== height) {
      this.canvas.width = width;
      this.canvas.height = height;
    }
    this.context.drawImage(video, 0, 0);
    this.stats.frames++;
    this.stats.codec = 'h264';
    return true;
  }

  #broken(decoder, codec, epoch) {
    if (decoder !== this.#decoder) return;
    const last = [...this.#inside.values()].at(-1);
    this.#drop();
    const now = performance.now();
    this.#errors = this.#errors.filter((at) => now - at < 10_000).concat(now);
    if (this.#errors.length > 3) this.on.failed(codec);
    else this.lost(epoch ?? last?.epoch ?? null, 'decode_error');
  }

  /** A frame is missing, so only a key frame can continue. */
  lost(epoch, reason) {
    this.#waiting = true;
    this.ask(epoch, reason);
  }

  /**
   * Asks again while waiting. Each request makes the Host discard the key frame
   * that is on its way, so the answer to the last one gets the time it needs.
   */
  ask(epoch, reason) {
    // Remember the need even if this request is throttled. The next
    // matching key cancels retries without waiting for the decoder.
    if (!this.refreshPending || this.#waiting) this.#repairKey = null;
    this.refreshPending = true;
    const now = performance.now();
    if (now - this.#asked < 500 + 2 * (this.on.rtt?.() ?? 0)) return;
    this.#asked = now;
    this.on.needKey(epoch, reason);
  }

  #drop() {
    this.#pending?.picture.close();
    this.#pending = null;
    if (this.#decoder && this.#decoder.state !== 'closed') this.#decoder.close();
    this.#decoder = null;
    this.#config = '';
    this.#inside.clear();
  }

  /** Stops decoding. The last picture stays unless `clear` is set. */
  stop({ clear = false, waitForHealth = false } = {}) {
    this.#drop();
    this.#waitForHealth = waitForHealth;
    this.#healthEpoch = null;
    this.#waiting = true;
    this.#asked = 0;
    this.refreshPending = false;
    if (clear) this.context.clearRect(0, 0, this.canvas.width, this.canvas.height);
  }
}
