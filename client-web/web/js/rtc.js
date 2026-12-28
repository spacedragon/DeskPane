// The authenticated session carries both descriptions, including ICE credentials
// and DTLS fingerprints. Only the Host offers candidates (ICE Lite). No trickle,
// discovery service, public STUN or TURN servers.
export class LanPath {
  #pc;
  #dc;
  #video;
  #tags = new Map();
  #drawn = null;
  #pending = null;
  #flush = null;
  #timer;
  #closed = false;
  #pong = 0;
  #firstFrame;
  #waitingSince = null;
  #lastRtp = null;
  #on;
  #picture;
  #sound;
  active = false;
  stats = { pair: false, rtt: null, video: 0, audio: 0, frames: 0, inputs: 0, bytes: 0 };

  constructor(picture, sound, on) {
    this.#on = on;
    this.#picture = picture;
    this.#sound = sound;
  }

  async start(audio) {
    this.#timer = setTimeout(() => this.#fail('timeout'), 3500);
    try {
      const pc = this.#pc = new RTCPeerConnection({ iceServers: [], bundlePolicy: 'max-bundle' });
      pc.onconnectionstatechange = () => {
        if (['failed', 'disconnected', 'closed'].includes(pc.connectionState)) this.#fail('connection');
      };
      pc.ontrack = ({ track, receiver }) => {
        if (this.#closed) return;
        if ('jitterBufferTarget' in receiver) receiver.jitterBufferTarget = 0;
        if (track.kind === 'audio') this.#sound?.track(track, () => this.#fail('audio'));
        else this.#play(track);
      };
      const video = pc.addTransceiver('video', { direction: 'recvonly' });
      const codecs = RTCRtpReceiver.getCapabilities('video').codecs.filter((c) =>
        c.mimeType.toLowerCase() === 'video/h264' && c.sdpFmtpLine?.includes('packetization-mode=1'));
      if (!codecs.length) return this.#fail('codec');
      video.setCodecPreferences(codecs);
      if (audio) pc.addTransceiver('audio', { direction: 'recvonly' });
      const dc = this.#dc = pc.createDataChannel('deskpane-v1', { ordered: true });
      dc.onmessage = ({ data }) => this.#message(data);
      dc.onclose = dc.onerror = () => this.#fail('channel');
      const offer = await pc.createOffer();
      await pc.setLocalDescription(offer);
      if (!this.#closed) this.#on.offer(offer.sdp);
    } catch {
      this.#fail('offer');
    }
  }

  async answer(sdp) {
    try {
      await this.#pc.setRemoteDescription({ type: 'answer', sdp });
    } catch {
      this.#fail('answer');
    }
  }

  #message(data) {
    if (this.#closed) return;
    if (data === 'ready' && !this.active) {
      clearTimeout(this.#timer);
      this.active = true;
      this.#pong = performance.now();
      this.#firstFrame = setTimeout(() => this.#fail('picture'), 5000);
      this.#timer = setInterval(() => this.#tick(), 500);
      this.#tick();
      // The first ping can close the peer synchronously. Its fallback
      // owns media startup in that case, even if queued as a microtask.
      if (!this.#closed) this.#on.ready();
      return;
    }
    if (data === 'pong') {
      this.#pong = performance.now();
      return;
    }
    const [timestamp, epoch, seq, key] = JSON.parse(data);
    if (timestamp === this.#lastRtp || this.#tags.has(timestamp)) return;
    const arrived = performance.now();
    this.#waitingSince ??= arrived;
    this.#tags.set(timestamp, { epoch, seq, key, arrived });
    if (this.#tags.size > 180) this.#tags.delete(this.#tags.keys().next().value);
    this.#present();
  }

  #play(track) {
    const video = this.#video = document.createElement('video');
    video.muted = video.playsInline = true;
    video.srcObject = new MediaStream([track]);
    const draw = (_, { rtpTimestamp }) => {
      if (this.#closed) return;
      video.requestVideoFrameCallback(draw);
      // Do not hold up drawing for a late tag. Only acknowledge the exact
      // timestamp still on the canvas, never an estimate from Host health.
      if (!this.#picture.drawTrack(video)) return;
      this.#drawn = rtpTimestamp;
      this.#present();
    };
    video.requestVideoFrameCallback(draw);
    video.play().catch(() => this.#fail('playback'));
  }

  #present() {
    const frame = this.#tags.get(this.#drawn);
    if (!frame) return;
    // Tags arrive in send order on reliable SCTP, including across RTP
    // wrap. Discard skipped frames, preserving the next pending deadline.
    for (const ts of this.#tags.keys()) {
      this.#tags.delete(ts);
      if (ts === this.#drawn) break;
    }
    this.#lastRtp = this.#drawn;
    this.#waitingSince = this.#tags.values().next().value?.arrived ?? null;
    clearTimeout(this.#firstFrame);
    this.stats.frames++;
    this.#picture.on.shown({ epoch: frame.epoch, seq: frame.seq, key: frame.key });
  }

  async #tick() {
    const now = performance.now();
    if (now - this.#pong > 2200) return this.#fail('pong');
    if (this.stats.frames && this.#waitingSince !== null && now - this.#waitingSince > 3000) return this.#fail('stalled');
    if (this.#pc.connectionState === 'closed' || this.#dc.readyState !== 'open') return this.#fail('channel');
    if (!this.#write('ping')) return;
    try {
      const reports = await this.#pc.getStats();
      if (this.#closed) return;
      for (const report of reports.values()) {
        if (report.type === 'transport') {
          const pair = reports.get(report.selectedCandidatePairId);
          const remote = reports.get(pair?.remoteCandidateId);
          this.stats.pair = pair?.state === 'succeeded' && remote?.candidateType === 'host' && remote.protocol === 'udp';
          this.stats.rtt = pair?.currentRoundTripTime == null ? null : pair.currentRoundTripTime * 1000;
        } else if (report.type === 'inbound-rtp' && ['audio', 'video'].includes(report.kind)) {
          this.stats[report.kind] = report.bytesReceived;
        }
      }
    } catch { /* Keep reporting only what we could measure. */ }
  }

  // Only adjacent absolute positions supersede one another. Flush the last
  // one before a button, key or wheel, preserving drag and click order.
  send(type, payload) {
    const text = JSON.stringify({ type, payload });
    if (type === 'input_event' && payload.event.kind === 'mouse_move_abs') {
      this.#pending = text;
      this.#flush ??= setTimeout(() => this.#move(), 4);
      return;
    }
    this.#move();
    this.#write(text, type === 'input_event');
  }

  #move() {
    clearTimeout(this.#flush);
    this.#flush = null;
    if (this.#pending) this.#write(this.#pending, true);
    this.#pending = null;
  }

  #write(text, input = false) {
    if (this.#closed) return false;
    try {
      if (this.#dc.readyState !== 'open') throw new Error();
      if (this.#dc.bufferedAmount > 16384) throw new Error();
      this.#dc.send(text);
      if (input) {
        this.stats.inputs++;
        this.stats.bytes += text.length; // DeskPane input is ASCII JSON.
      }
      return true;
    } catch {
      // Do not re-enter the input state machine from send(). Invalidate
      // the channel now, then clear held input before the next DOM event.
      this.close();
      queueMicrotask(() => this.#on.fallback('channel'));
      return false;
    }
  }

  #fail(reason) {
    if (!this.#closed) {
      this.close();
      this.#on.fallback(reason);
    }
  }

  close() {
    if (this.#closed) return;
    this.#closed = true;
    this.active = false;
    clearTimeout(this.#flush);
    clearTimeout(this.#firstFrame);
    clearInterval(this.#timer);
    this.#pc?.close();
    if (this.#video) this.#video.srcObject = null;
    this.#sound?.track(null);
  }
}
