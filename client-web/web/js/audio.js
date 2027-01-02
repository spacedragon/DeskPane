// Decodes the Host's Opus packets and plays them through a small buffer.

const FORMAT = { codec: 'opus', sampleRate: 48000, numberOfChannels: 2 };

/** The usable decoder settings, or null if this browser cannot play the sound. */
export async function audioFormat() {
  if (typeof AudioDecoder === 'undefined' || typeof AudioWorkletNode === 'undefined') return null;
  // Some browsers insist on the header that a file would carry.
  const header = new Uint8Array(19);
  header.set([...'OpusHead'].map((c) => c.charCodeAt(0)));
  header.set([1, 2, 0, 0, 0x80, 0xbb], 8);
  for (const config of [FORMAT, { ...FORMAT, description: header }]) {
    try {
      if ((await AudioDecoder.isConfigSupported(config)).supported) return config;
    } catch { /* The next form may work. */ }
  }
  return null;
}

export class Sound {
  #context = null;
  #node = null;
  #decoder = null;
  #last = null;
  #time = 0;
  #errors = 0;
  #muted = false;
  #player = null;

  // A remote Opus track needs an actual playout sink in Chrome.
  track(track, failed) {
    if (this.#player) this.#player.srcObject = null;
    this.#player = null;
    if (!track) return;
    const player = this.#player = new Audio();
    player.muted = this.#muted;
    player.srcObject = new MediaStream([track]);
    player.play().catch(() => { if (this.#player === player) failed(); });
  }

  constructor(format) {
    this.format = format;
    /** The player did not load. `unlock` tries again. */
    this.failed = false;
    this.packets = 0;
    this.buffered = 0;
  }

  /** Browsers allow sound only after a click, so call this from one. */
  async unlock() {
    if (!this.format) return;
    if (this.#context) return this.resume();
    this.failed = false;
    try {
      await this.#open();
    } catch (error) {
      this.close();
      this.failed = true;
      throw error;
    }
  }

  async #open() {
    // Without this an iPhone stays silent while its mute switch is on.
    if (navigator.audioSession) navigator.audioSession.type = 'playback';
    const context = new AudioContext({ sampleRate: 48000, latencyHint: 'interactive' });
    this.#context = context;
    this.resume();
    try {
      await context.audioWorklet.addModule(new URL('./playback.js', import.meta.url));
    } catch (error) {
      if (this.#context === context) throw error;
    }
    // Closed meanwhile, and perhaps opened again.
    if (this.#context !== context) return;
    const node = new AudioWorkletNode(context, 'playback', { numberOfInputs: 0, outputChannelCount: [2] });
    node.port.onmessage = ({ data }) => { this.buffered = data; };
    node.connect(context.destination);
    this.#node = node;
  }

  async resume() {
    // Never settles without a click in some browsers, so nothing waits for it.
    if (this.#context && this.#context.state !== 'running') this.#context.resume().catch(() => {});
  }

  get running() {
    return this.#context?.state === 'running';
  }

  set muted(muted) {
    this.#muted = muted;
    if (this.#player) this.#player.muted = muted;
    // The Host counts from the start again.
    this.#last = null;
    this.#node?.port.postMessage(null);
  }

  accept(seq, data) {
    if (!this.#node || this.#muted || !this.running) {
      // After a long pause the count may look like that of an old packet.
      this.#last = null;
      return;
    }
    const step = this.#last === null ? 1 : (seq - this.#last) & 0xffff;
    if (step === 0 || step > 0x7fff) return;
    this.#last = seq;
    this.#time += step * 5000;
    this.packets++;
    if (this.#decoder?.state !== 'configured') {
      if (this.#errors > 5) return;
      const decoder = new AudioDecoder({
        output: (sound) => this.#play(sound),
        error: () => { this.#errors++; },
      });
      decoder.configure(this.format);
      this.#decoder = decoder;
    }
    try {
      this.#decoder.decode(new EncodedAudioChunk({ type: 'key', timestamp: this.#time, data }));
    } catch {
      this.#errors++;
    }
  }

  #play(sound) {
    const planes = [0, 1].map((i) => {
      const plane = new Float32Array(sound.numberOfFrames);
      sound.copyTo(plane, { planeIndex: Math.min(i, sound.numberOfChannels - 1), format: 'f32-planar' });
      return plane;
    });
    sound.close();
    // The decoder still held this when the sound was turned off.
    if (!this.#muted) this.#node?.port.postMessage(planes, planes.map((plane) => plane.buffer));
  }

  /** A new relay stream restarts its sequence; drop the old decoder state and buffered audio, keeping any WebRTC track. */
  resetStream() {
    if (this.#decoder?.state === 'configured') this.#decoder.close();
    this.#decoder = null;
    this.#last = null;
    this.#time = 0;
    this.#errors = 0;
    this.#node?.port.postMessage(null);
  }

  /** Between two connections. The permission to play stays. */
  reset() {
    this.track(null);
    if (this.#decoder?.state === 'configured') this.#decoder.close();
    this.#decoder = null;
    this.#last = null;
    this.#errors = 0;
    this.#node?.port.postMessage(null);
  }

  close() {
    this.reset();
    this.#node?.disconnect();
    this.#node = null;
    this.#context?.close().catch(() => {});
    this.#context = null;
    this.failed = false;
  }
}
