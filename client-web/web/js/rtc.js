// Only the authenticated desktop session carries SDP and trickled candidates.
// Legacy Hosts remain passive. Full ICE adds public UDP, never a TURN relay.
const DEFAULT_STUN = 'stun:stun.cloudflare.com:3478';
const MAX_STUN_SERVERS = 4;

function ipv6Segments(address) {
  if (!/^[\da-f:]+$/i.test(address) || !address.includes(':')) return null;
  const halves = address.split('::');
  if (halves.length > 2) return null;
  const left = halves[0] ? halves[0].split(':') : [];
  const right = halves.length === 2 && halves[1] ? halves[1].split(':') : [];
  const missing = halves.length === 2 ? 8 - (left.length + right.length) : 0;
  if ((halves.length === 1 && left.length !== 8) || (halves.length === 2 && missing < 1)) return null;
  const parts = [...left, ...Array(missing).fill('0'), ...right];
  if (parts.length !== 8 || parts.some((p) => !/^[\da-f]{1,4}$/i.test(p))) return null;
  return parts.map((p) => parseInt(p, 16));
}

export function scope(address = '') {
  if (typeof address !== 'string') return 'unknown';
  if (address.includes(':')) {
    const segs = ipv6Segments(address);
    if (!segs) return 'unknown';
    const [a, b] = segs;
    if (a >= 0xfc00 && a <= 0xfdff) return 'overlay';
    if (a < 0x2000 || a >= 0x4000) return 'unknown';
    // Native global unicast only; exclude special-use, documentation, Teredo and 6to4.
    if ((a === 0x2001 && (b <= 0x01ff || b === 0x0db8)) || a === 0x2002 || (a === 0x3fff && b <= 0x0fff)) {
      return 'unknown';
    }
    return 'public6';
  }
  if (!/^(0|[1-9]\d{0,2})(\.(0|[1-9]\d{0,2})){3}$/.test(address)) return 'unknown';
  const parts = address.split('.').map(Number);
  if (parts.some((n) => n > 255)) return 'unknown';
  const [a, b, c] = parts;
  // Shared CGNAT/Tailscale (100.64/10) and RFC 2544 / Fake-IP TUN (198.18/15).
  if ((a === 100 && b >= 64 && b < 128) || (a === 198 && (b === 18 || b === 19))) return 'overlay';
  if (a === 10 || a === 127 || (a === 172 && b >= 16 && b < 32) || (a === 192 && b === 168)) return 'lan';
  if (!a || a >= 224 || (a === 169 && b === 254)
      || (a === 192 && b === 0 && (c === 0 || c === 2))
      || (a === 192 && b === 88 && c === 99)
      || (a === 198 && b === 51 && c === 100)
      || (a === 203 && b === 0 && c === 113)) return 'unknown';
  return 'public4';
}

function validStunUrl(token) {
  if (!token || token.length > 265 || /[\s@/?#%]/.test(token)) return null;
  if (!/^stun:/i.test(token)) return null;
  const rest = token.slice(5);
  if (!rest) return null;
  let host, portText;
  if (rest.startsWith('[')) {
    const close = rest.indexOf(']');
    if (close < 2) return null;
    host = rest.slice(1, close).toLowerCase();
    if (scope(host) !== 'public6') return null;
    const after = rest.slice(close + 1);
    if (after) {
      if (!after.startsWith(':')) return null;
      portText = after.slice(1);
    }
    host = `[${host}]`;
  } else {
    const colon = rest.indexOf(':');
    if (colon !== -1 && rest.indexOf(':', colon + 1) !== -1) return null;
    host = (colon === -1 ? rest : rest.slice(0, colon)).toLowerCase();
    portText = colon === -1 ? undefined : rest.slice(colon + 1);
    if (!host || host.length > 253) return null;
    if (/^\d+(\.\d+)*$/.test(host)) {
      if (scope(host) !== 'public4') return null;
    } else {
      const labels = host.split('.');
      if (labels.some((l) => !l || l.length > 63 || !/^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/.test(l))) return null;
      if (/^\d+$/.test(labels[labels.length - 1])) return null;
    }
  }
  if (portText !== undefined) {
    if (!/^[1-9]\d{0,4}$/.test(portText)) return null;
    const port = Number(portText);
    if (port < 1 || port > 65535) return null;
    return `stun:${host}:${port}`;
  }
  return `stun:${host}:3478`;
}

/**
 * Parses the trusted deployment-configured `<meta name="stun">` value.
 * Never accept STUN addresses from URL fragments, query strings, or remote peers.
 * Missing or empty config uses the default STUN service; explicit invalid values
 * fail closed (`off`) so a misconfigured self-hosted deployment never silently
 * contacts the default third-party STUN server.
 */
export function parseStunMeta(raw) {
  if (raw == null || (typeof raw === 'string' && !raw.trim())) {
    return { urls: [DEFAULT_STUN], mode: 'default' };
  }
  if (typeof raw !== 'string') return { urls: [], mode: 'off' };
  const trimmed = raw.trim();
  if (trimmed.toLowerCase() === 'off') return { urls: [], mode: 'off' };
  const tokens = trimmed.split(/\s+/);
  if (tokens.length > MAX_STUN_SERVERS) return { urls: [], mode: 'off' };
  const urls = [];
  for (const token of tokens) {
    const normalized = validStunUrl(token);
    if (!normalized) return { urls: [], mode: 'off' };
    if (!urls.includes(normalized)) urls.push(normalized);
  }
  const mode = urls.length === 1 && urls[0] === DEFAULT_STUN ? 'default' : 'custom';
  return { urls, mode };
}

function configuredStun() {
  const meta = globalThis.document?.querySelector?.('meta[name="stun"]');
  return parseStunMeta(meta?.content);
}

export function selectedPath(reports) {
  const video = [...reports.values()].find((r) => r.type === 'inbound-rtp' && r.kind === 'video');
  const transport = reports.get(video?.transportId);
  const pair = reports.get(transport?.selectedCandidatePairId);
  const remote = reports.get(pair?.remoteCandidateId);
  const local = reports.get(pair?.localCandidateId);
  if (!video?.bytesReceived || pair?.state !== 'succeeded' || pair.nominated === false
      || remote?.protocol !== 'udp' || local?.protocol !== 'udp'
      || ![remote, local].every((c) => ['host', 'srflx', 'prflx'].includes(c.candidateType))) {
    return { route: 'checking', pair: null, rtt: null };
  }
  let route = scope(remote.address);
  if ([remote, local].some((c) => c.networkType === 'vpn' || scope(c.address) === 'overlay')) route = 'overlay';
  if (route === 'lan' && remote.candidateType !== 'host') route = 'unknown';
  return {
    route,
    pair: `${local.candidateType}/${remote.candidateType} UDP`,
    rtt: pair.currentRoundTripTime == null ? null : pair.currentRoundTripTime * 1000,
  };
}

function publicCandidate(line) {
  const [, component, protocol, , address, port, typ, kind] = line.split(/\s+/);
  return component === '1' && protocol?.toLowerCase() === 'udp' && typ === 'typ'
    && ['host', 'srflx'].includes(kind) && Number(port) >= 1024 && scope(address).startsWith('public');
}

function lanCandidate(line) {
  const [, component, protocol, , address, port, typ, kind] = line.split(/\s+/);
  return component === '1' && protocol?.toLowerCase() === 'udp' && typ === 'typ'
    && kind === 'host' && Number(port) >= 1024 && scope(address) === 'lan';
}

const LOCAL_DEADLINE = 3500;
const INTERNET_DEADLINE = 5500;
const LAN_GRACE = 250;
const PUBLIC_CHECK_WINDOW = 3000;
const MAX_INTERNET_DEADLINE = 7500;

export class LanPath {
  #internet = false;
  #local = new Set();
  #remote = new Set();
  #grace;
  #trickle = false;
  #pc;
  #dc;
  #video;
  #tags = new Map();
  #drawn = null;
  #drawTurn;
  #pending = null;
  #flush = null;
  #timer;
  #started = 0;
  #deadline = 0;
  #answered = false;
  #closed = false;
  #pong = 0;
  #firstFrame;
  #waitingSince = null;
  #lastRtp = null;
  #iceTransport = null;
  #on;
  #picture;
  #sound;
  active = false;
  stats = { pair: false, rtt: null, stun: 'off', pairChanges: 0, video: 0, audio: 0, frames: 0, inputs: 0, bytes: 0 };

  constructor(picture, sound, on) {
    this.#on = on;
    this.#picture = picture;
    this.#sound = sound;
  }

  async start(audio, internet = false) {
    this.#internet = internet;
    this.#started = performance.now();
    const budget = internet ? INTERNET_DEADLINE : LOCAL_DEADLINE;
    this.#deadline = this.#started + budget;
    this.#timer = setTimeout(() => this.#fail('timeout'), budget);
    try {
      const stun = internet ? configuredStun() : { urls: [], mode: 'off' };
      this.stats.stun = stun.mode;
      const iceServers = stun.urls.map((urls) => ({ urls }));
      const pc = this.#pc = new RTCPeerConnection({ iceServers, bundlePolicy: 'max-bundle' });
      if (internet) pc.onicecandidate = ({ candidate }) => {
        const line = candidate?.candidate;
        if (!line || this.#closed || this.active || this.#local.size >= 8 || this.#local.has(line)
            || line.length > 512 || !publicCandidate(line)) return;
        this.#local.add(line);
        if (this.#trickle) this.#on.candidate(line);
      };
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

  candidate(line) {
    if (!this.#internet || this.#closed || this.active || this.#remote.size >= 8 || this.#remote.has(line)
        || line.length > 512 || !publicCandidate(line)) return;
    this.#remote.add(line);
    if (this.#trickle) this.#add(line);
  }

  #add(candidate) {
    // One unsupported candidate must not end checks on the other interfaces.
    this.#pc.addIceCandidate({ candidate, sdpMLineIndex: 0 }).catch(() => {});
  }

  #expired() {
    return !this.active && performance.now() >= this.#deadline;
  }

  #ensureWindow(minRemaining) {
    if (!this.#internet || this.#closed || this.active) return;
    const now = performance.now();
    if (now >= this.#deadline) return;
    const target = Math.min(this.#started + MAX_INTERNET_DEADLINE, now + minRemaining);
    if (target <= this.#deadline) return;
    this.#deadline = target;
    clearTimeout(this.#timer);
    this.#timer = setTimeout(() => this.#fail('timeout'), Math.max(0, target - now));
  }

  async answer(sdp) {
    if (this.#closed || this.#answered || !this.#pc) return;
    if (this.#expired()) return this.#fail('timeout');
    this.#answered = true;
    if (this.#internet) {
      // Reserve the bounded public checking window before awaiting SDP apply
      // so a slow setRemoteDescription cannot trip the initial 5500ms timer.
      this.#ensureWindow(LAN_GRACE + PUBLIC_CHECK_WINDOW);
    }
    try {
      // Start with private LAN Host addresses only. Defer public host and
      // reflexive addresses in both directions until the LAN has had a head
      // start, and drop non-LAN/non-public ranges (such as Fake-IP 198.18/15).
      if (this.#internet) sdp = sdp.replace(/^a=(candidate:[^\r\n]+)\r?\n/gm, (row, line) => {
        if (lanCandidate(line)) return row;
        if (publicCandidate(line)) this.candidate(line);
        return '';
      });
      await this.#pc.setRemoteDescription({ type: 'answer', sdp });
      if (this.#closed || this.active) return;
      if (this.#expired()) return this.#fail('timeout');
      if (this.#internet && !this.#trickle) {
        // Slow signalling must not starve public ICE checks after the answer
        // arrives, while keeping total negotiation bounded on silence.
        this.#ensureWindow(LAN_GRACE + PUBLIC_CHECK_WINDOW);
        clearTimeout(this.#grace);
        this.#grace = setTimeout(() => {
          if (this.#closed || this.active) return;
          if (this.#expired()) return this.#fail('timeout');
          this.#ensureWindow(PUBLIC_CHECK_WINDOW);
          this.#trickle = true;
          for (const line of this.#local) this.#on.candidate(line);
          for (const line of this.#remote) this.#add(line);
        }, LAN_GRACE);
      }
    } catch {
      this.#fail('answer');
    }
  }

  #message(data) {
    if (this.#closed) return;
    if (data === 'ready' && !this.active) {
      if (this.#expired()) return this.#fail('timeout');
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
    this.#tags.set(timestamp, { epoch, seq, key, arrived, turn: this.#on.turn?.() });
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
      this.#drawTurn = this.#on.turn?.();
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
    // Either half can cross a control click. Acknowledge the picture but
    // never attribute a split pair to the new control turn.
    const turn = frame.turn === this.#drawTurn ? frame.turn : null;
    this.#picture.on.shown({ epoch: frame.epoch, seq: frame.seq, key: frame.key, turn });
  }

  async #tick() {
    const now = performance.now();
    if (now - this.#pong > 2200) return this.#fail('pong');
    if (this.stats.frames && this.#waitingSince !== null && now - this.#waitingSince > 3000) return this.#fail('stalled');
    if (this.#pc.connectionState === 'closed' || this.#dc.readyState !== 'open') return this.#fail('channel');
    if (!this.#write('ping')) return;
    const ice = this.#pc.sctp?.transport?.iceTransport;
    if (ice && ice !== this.#iceTransport) {
      this.#iceTransport = ice;
      ice.addEventListener?.('selectedcandidatepairchange', () => {
        if (!this.#closed) this.stats.pairChanges++;
      });
    }
    try {
      const reports = await this.#pc.getStats();
      if (this.#closed) return;
      Object.assign(this.stats, selectedPath(reports));
      for (const report of reports.values()) {
        if (report.type === 'inbound-rtp' && ['audio', 'video'].includes(report.kind)) {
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
    clearTimeout(this.#grace);
    this.#local.clear();
    this.#remote.clear();
    this.active = false;
    clearTimeout(this.#flush);
    clearTimeout(this.#firstFrame);
    clearInterval(this.#timer);
    this.#pc?.close();
    if (this.#video) this.#video.srcObject = null;
    this.#sound?.track(null);
  }
}
