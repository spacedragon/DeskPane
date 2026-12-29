import assert from 'node:assert/strict';
import { createSocket } from 'node:dgram';
import { after, describe, it } from 'node:test';
import { down, undisturbed } from './attempt.mjs';
import { acknowledge, barcode, BROWSER, connect, enter, launch, serve, slowLine, startHost, until, watch } from './fixture.mjs';

const browser = await launch();
after(() => browser.close());
// Encodes the test media once, before several Hosts need them.
await (await startHost()).stop();

/** One test Host, one page and a fresh browser profile. */
async function setup(t, { host: options, context: contextOptions, from = browser, lan = false } = {}) {
  const host = await startHost(options);
  const site = await serve(host.relay);
  const context = await from.newContext({ viewport: { width: 1280, height: 800 }, locale: 'en-US', ...contextOptions });
  const page = await context.newPage();
  page.setDefaultTimeout(12_000);
  const seen = watch(page);
  // Keep the original relay and WebCodecs coverage independent of LAN support.
  await context.addInitScript((lan) => {
    if (!lan) window.RTCPeerConnection = undefined;
    else window.RTCPeerConnection = class extends RTCPeerConnection {
      constructor(...args) { super(...args); window.peer = this; }
      createDataChannel(...args) {
        const dc = super.createDataChannel(...args);
        const send = dc.send.bind(dc);
        window.dc = dc;
        window.sent = { moves: 0, keys: 0, buttons: 0, max: 0 };
        dc.send = (text) => {
          send(text);
          const counts = window.sent;
          counts.max = Math.max(counts.max, dc.bufferedAmount);
          if (text === 'ping') return;
          const kind = JSON.parse(text).payload.event?.kind;
          if (kind === 'mouse_move_abs') counts.moves++;
          if (kind === 'key') counts.keys++;
          if (kind === 'mouse_button') counts.buttons++;
        };
        return dc;
      }
    };
  }, lan);
  t.after(async () => {
    await context.close();
    site.stop();
    await host.stop();
  });
  await page.goto(site.url);
  await acknowledge(page);
  return { host, site, context, page, seen };
}

async function connected(t, options) {
  const all = await setup(t, options);
  await connect(all.page, await all.host('key'));
  await until('control', () => all.page.evaluate(() => document.getElementById('stage').classList.contains('controlling')));
  return all;
}

/** What one undisturbed `action` on the page brought to the Host. */
const attempt = (page, host, action, options) => undisturbed({
  turns: () => until('control', async () => {
    const [turn, controlling] = await page.evaluate(() => {
      const stage = document.getElementById('stage');
      if (window.turns === undefined) {
        window.turns = 0;
        new MutationObserver(() => window.turns++).observe(stage, { attributeFilter: ['class'] });
      }
      return [window.turns, stage.classList.contains('controlling')];
    });
    return controlling && `turn ${turn}`;
  }),
  read: () => host('inputs'),
  flush: () => page.evaluate(() => window.flush()),
}, action, options);

/** Ends with W down on the Host. */
async function holdW(page, host) {
  let log = await attempt(page, host, async () => {
    await page.keyboard.up('KeyW');
    await page.keyboard.down('KeyW');
  });
  // A relay pong can overtake a press on the independent SCTP stream.
  // Poll only the Host log. Never send another press while awaiting delivery.
  if (!log.includes('KeyW, pressed: true')) {
    await until('the Host receives the press', async () => {
      log += (await host('inputs')).join('\n');
      return log.includes('KeyW, pressed: true');
    });
  }
  assert.ok(down(log, 'KeyW'), log);
}

const count = (log, text) => log.split(text).length - 1;

const moves = async (page) => {
  const before = await barcode(page);
  await until('the picture moves', async () => (await barcode(page)) !== before);
};
const cover = (page) => page.locator('#cover').innerText();

// Every test has its own Host, relay and browser profile.
describe(BROWSER, { concurrency: 4 }, () => {
  const chrome = { skip: BROWSER !== 'chrome' };

  it('keeps relay ports starting with the directory port in the page policy', async (t) => {
    const relay = '127.0.0.1:33417';
    const site = await serve(relay);
    t.after(() => site.stop());
    const html = await (await fetch(site.url)).text();
    const sources = html.match(/connect-src ([^;]+)/)[1].split(' ');
    assert.ok(sources.includes('http://' + relay));
    assert.ok(sources.includes('ws://' + relay));
    assert.ok(sources.includes(new URL(site.url).origin));
  });

  it('full ICE opens both UDP mappings before either side can receive checks', chrome, async (t) => {
    const { host, page, seen } = await setup(t, { lan: true });
    assert.equal(await page.evaluate(() => !!window.peer), false);
    // Two independent loopback mappings. Drop unsolicited traffic until
    // BOTH peers have sent a Binding request to the other side's mapping.
    const lan = createSocket('udp4');
    let opened = 0, privateChecks = 0, privateFirst = false;
    await new Promise((ready) => lan.bind(0, '127.0.0.1', ready));
    t.after(() => lan.close());
    lan.on('message', (bytes) => {
      if (bytes.length >= 20 && bytes.readUInt16BE() === 1 && bytes.readUInt32BE(4) === 0x2112a442) {
        if (!privateChecks) privateFirst = opened === 0;
        privateChecks++;
      }
    });
    const sockets = [createSocket('udp4'), createSocket('udp4')];
    const ports = [];
    for (const [i, s] of sockets.entries()) {
      await new Promise((ready) => s.bind(0, '127.0.0.1', ready));
      t.after(() => s.close());
      s.on('message', (bytes, from) => {
        if (!ports[i] && bytes.length >= 20 && bytes.readUInt16BE() === 1 && bytes.readUInt32BE(4) === 0x2112a442) {
          ports[i] = from.port;
          opened++;
        }
        if (opened === 2 && from.port === ports[i]) sockets[1 - i].send(bytes, ports[1 - i], '127.0.0.1');
      });
    }
    await page.evaluate(async ([client, server, privatePort]) => {
      const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
      const { open } = RelayTransport.prototype;
      const candidate = (port) => `candidate:1 1 udp 1686052607 203.0.113.10 ${port} typ srflx raddr 0.0.0.0 rport 0`;
      const loopback = (s) => s.replace('203.0.113.10', '127.0.0.1');
      // Replace the mapping service and the public addresses only. Never
      // contact an external service from the isolated browser or test Host.
      window.RTCPeerConnection = class extends RTCPeerConnection {
        constructor(options) {
          super({ ...options, iceServers: [] });
          window.discovery = options.iceServers[0]?.urls === 'stun:stun.cloudflare.com:3478';
        }
        async setRemoteDescription(answer) {
          await super.setRemoteDescription(answer);
          window.applied = performance.now();
          this.onicecandidate({ candidate: { candidate: candidate(client) } });
        }
        addIceCandidate(init) {
          window.incomingAt = performance.now() - window.applied;
          return super.addIceCandidate({ ...init, candidate: loopback(init.candidate) });
        }
      };
      RelayTransport.prototype.open = async function (...args) {
        const link = await open.apply(this, args);
        if (link.welcome.capabilities.webrtc_ice !== false) throw new Error('expected isolated full ICE');
        link.welcome.capabilities.webrtc_ice = true;
        const { send, listen } = link;
        link.send = (type, body) => {
          if (type === 'rtc_candidate') {
            if (body.candidate !== candidate(client)) return;
            window.outgoingAt = performance.now() - window.applied;
            return send(type, { candidate: loopback(body.candidate) });
          }
          return send(type, body);
        };
        link.listen = (on) => listen({
          ...on,
          message(msg) {
            if (msg.type === 'rtc_answer') {
              // Keep an actual private candidate with a silent destination.
              msg.payload.sdp = msg.payload.sdp.replace(/^(a=candidate:.* 127\.0\.0\.1 )\d+ /gm, (_, prefix) => `${prefix}${privatePort} `);
              on.message(msg);
              on.message({ type: 'rtc_candidate', payload: { candidate: candidate(server) } });
            } else on.message(msg);
          },
        });
        return link;
      };
    }, [...sockets, lan].map((s) => s.address().port));
    const key = await host('key');
    await connect(page, key);
    assert.equal(opened, 2, JSON.stringify({ host: !!ports[0], browser: !!ports[1] }));
    assert.ok(privateFirst && privateChecks > 0);
    const grace = await page.evaluate(() => [window.outgoingAt, window.incomingAt]);
    t.diagnostic(JSON.stringify({ privateChecks, grace }));
    assert.ok(grace.every((ms) => ms >= 245 && ms < 2000));
    assert.ok(await page.evaluate(() => window.discovery && window.dc.readyState === 'open'));
    await until('control on direct media', () => page.locator('#stage.controlling').count());
    await holdW(page, host);
    await page.keyboard.up('KeyW');
    await until('key release', async () => (await host('inputs')).some((e) => /KeyW, pressed: false/.test(e)));
    assert.ok(!seen.some((s) => s.includes(key) || /candidate:|203\.0\.113\.10|a=ice-|a=fingerprint:|rtc_offer|rtc_answer/.test(s)));
    assert.ok(!seen.some((s) => s.startsWith('request ') && !/^request http:\/\/127\.0\.0\.1:\d+\/[^?# ]* $/.test(s)));
  });

  it('a watcher starts control without replacing direct audio or video', chrome, async (t) => {
    const { host, page } = await setup(t, { lan: true });
    await page.evaluate(() => localStorage.setItem('deskpane', JSON.stringify({ control: false })));
    await page.reload();
    await acknowledge(page);
    await connect(page, await host('key'));
    assert.equal(await page.locator('#stage.controlling').count(), 0);
    await page.evaluate(() => {
      window.original = window.peer;
      window.received = async () => {
        const reports = [...(await window.original.getStats()).values()].filter((r) => r.type === 'inbound-rtp');
        return [reports.find((r) => r.kind === 'video')?.framesDecoded, reports.find((r) => r.kind === 'audio')?.totalSamplesReceived];
      };
    });
    const before = await until('direct sound and picture', () => page.evaluate(async () => {
      const counts = await window.received();
      return counts.every((n) => n > 0) && counts;
    }));
    await page.click('#control');
    await until('watcher gains control', () => page.locator('#stage.controlling').count());
    assert.ok(await page.evaluate(() => window.original === window.peer && window.dc.readyState === 'open'));
    await until('same tracks advance', () => page.evaluate(async (before) =>
      (await window.received()).every((n, i) => n > before[i]), before));
    await page.locator('#stage').focus();
    await holdW(page, host);
    await page.keyboard.up('KeyW');
  });

  it('WebRTC carries H.264, Opus and input, then releases on fallback', chrome, async (t) => {
    const { host, page } = await connected(t, { lan: true });
    await page.click('#more');
    const details = () => page.locator('#stats').innerText();
    await until('direct media', async () => /Direct · LAN/.test(await details()));
    await until('native sound', async () => /Audio received\s+[1-9]\d* B/.test(await details()));
    await until('Opus playback', () => page.evaluate(async () => [...(await window.peer.getStats()).values()]
      .some((r) => r.type === 'inbound-rtp' && r.kind === 'audio' && r.totalSamplesReceived > 0 && r.totalAudioEnergy > 0)));
    assert.match(await details(), /Frames shown\s+[1-9]/);
    await moves(page);
    await page.click('#more');
    await page.locator('#stage').focus();
    await host('inputs');
    await page.evaluate(() => {
      const stage = document.getElementById('stage');
      const move = (i) => stage.dispatchEvent(new PointerEvent('pointermove', {
        bubbles: true, pointerType: 'mouse', clientX: 200 + (i % 400), clientY: 300,
      }));
      for (let i = 0; i < 5000; i++) move(i);
      stage.dispatchEvent(new KeyboardEvent('keydown', { code: 'KeyW', key: 'w' }));
      stage.dispatchEvent(new KeyboardEvent('keyup', { code: 'KeyW', key: 'w' }));
    });
    const inputs = [];
    await until('press and release after a pointer burst', async () => {
      inputs.push(...await host('inputs'));
      return inputs.some((e) => /KeyW, pressed: false/.test(e));
    });
    assert.equal(inputs.filter((e) => e.includes('KeyW')).length, 2);
    assert.match(inputs[0], /MouseMove/);
    const counts = await page.evaluate(() => window.sent);
    assert.ok(counts.moves < 10 && counts.moves > 0);
    assert.equal(counts.keys, 2);
    assert.ok(counts.max < 16384);
    await page.mouse.move(330, 300);
    await page.mouse.down();
    await page.mouse.move(470, 400, { steps: 10 });
    await page.mouse.up();
    await until('release after drag', async () => {
      inputs.push(...await host('inputs'));
      return inputs.some((e) => /Left, pressed: false/.test(e));
    });
    assert.equal(await page.evaluate(() => window.sent.buttons), 2);
    assert.match(inputs.join(' '), /Left, pressed: true.*MouseMove.*Left, pressed: false/);
    await holdW(page, host);
    await page.evaluate(() => window.peer.close());
    await until('held key released', async () => (await host('inputs')).some((e) => /KeyW, pressed: false/.test(e)));
    await page.keyboard.up('KeyW');
    await until('control over relay', () => page.locator('#stage.controlling').count());
    await page.click('#more');
    await until('relay', async () => /Encrypted relay/.test(await details()));
    await moves(page);
    assert.equal((await host('sessions')).length, 1);
  });

  it('revocation closes WebRTC and releases held input', chrome, async (t) => {
    const { host, page } = await connected(t, { lan: true });
    assert.equal(await page.evaluate(() => window.dc.readyState), 'open');
    await holdW(page, host);
    await host('end');
    await until('release', async () => (await host('inputs')).some((e) => /KeyW, pressed: false/.test(e)));
    await until('closed peer', () => page.evaluate(() => window.peer.connectionState === 'closed'));
    await until('withdrawn key', async () => (await cover(page)).includes('was used, withdrawn or has expired'));
    assert.equal((await host('sessions')).length, 0);
  });

  it('a failed first WebRTC ping starts media only once over the relay', chrome, async (t) => {
    const { host, page } = await setup(t, { lan: true });
    await page.evaluate(async () => {
      const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
      const { open } = RelayTransport.prototype;
      const starts = window.starts = { failures: 0, video: 0, audio: 0, stops: 0, frames: 0, packets: 0 };
      RelayTransport.prototype.open = async function (...args) {
        const link = await open.apply(this, args);
        const { send, listen } = link;
        link.send = (type, payload) => {
          if (type === 'start_stream') starts.video++;
          if (type === 'start_audio_stream') starts.audio++;
          if (type === 'rtc_stop') starts.stops++;
          return send(type, payload);
        };
        link.listen = (on) => listen({
          ...on,
          video(frame) { starts.frames++; on.video(frame); },
          audio(...args) { starts.packets++; on.audio(...args); },
        });
        return link;
      };
      const { send } = RTCDataChannel.prototype;
      RTCDataChannel.prototype.send = function (text) {
        if (text === 'ping' && !starts.failures) {
          starts.failures++;
          throw new Error('simulated send failure');
        }
        return send.call(this, text);
      };
    });
    await connect(page, await host('key'));
    await until('relay control', () => page.locator('#stage.controlling').count());
    await until('relay media', () => page.evaluate(() => window.starts.packets > 0 && window.starts.frames > 1));
    const { failures, stops, video, audio } = await page.evaluate(() => window.starts);
    assert.deepEqual({ failures, stops, video, audio }, { failures: 1, stops: 1, video: 1, audio: 1 });
    assert.equal((await host('starts')).length, 1);
    assert.equal((await host('sessions')).length, 1);
  });

  it('restarts only video after a relay stream error and offers manual recovery', chrome, async (t) => {
    const { host, page } = await setup(t, { lan: true });
    await page.evaluate(async () => {
      // Force fallback before gathering candidates. Only the fault signals
      // are synthetic. The Host, relay, stream restarts and decoder are real.
      window.RTCPeerConnection = class { constructor() { throw new Error('no peer'); } };
      const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
      const { open } = RelayTransport.prototype;
      const counts = window.mediaCounts = { stops: 0, sound: 0, packets: 0 };
      RelayTransport.prototype.open = async function (...args) {
        const link = await open.apply(this, args);
        const { send, listen } = link;
        link.send = (type, payload) => {
          if (type === 'rtc_stop') counts.stops++;
          if (type === 'start_audio_stream') counts.sound++;
          return send(type, payload);
        };
        link.listen = (on) => {
          window.failVideo = () => on.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'error' } });
          listen({ ...on, audio(...args) { counts.packets++; on.audio(...args); } });
        };
        return link;
      };
    });
    await connect(page, await host('key'));
    const ready = () => until('control on the new picture', () => page.locator('#stage.controlling').count());
    await ready();
    await holdW(page, host);
    const before = await page.evaluate(() => {
      window.failVideo();
      window.failVideo();
      return window.mediaCounts.packets;
    });
    await until('release on interruption', async () => (await host('inputs')).some((e) => /KeyW, pressed: false/.test(e)));
    await page.keyboard.up('KeyW');
    await ready();
    await moves(page);
    assert.equal((await host('starts')).length, 2);
    await until('sound continues', () => page.evaluate((n) => window.mediaCounts.packets > n, before));
    await page.evaluate(() => window.failVideo());
    await ready();
    await page.evaluate(() => window.failVideo());
    await page.getByText('Video interrupted', { exact: true }).waitFor();
    assert.equal(await page.locator('#stage.controlling').count(), 0);
    assert.equal((await host('starts')).length, 3);
    await page.getByRole('button', { name: 'Restart video' }).click();
    await ready();
    await moves(page);
    await holdW(page, host);
    await page.keyboard.up('KeyW');
    await until('release after recovery', async () => (await host('inputs')).some((e) => /KeyW, pressed: false/.test(e)));
    assert.equal((await host('starts')).length, 4);
    assert.equal((await host('sessions')).length, 1);
    const { stops, sound } = await page.evaluate(() => window.mediaCounts);
    assert.deepEqual({ stops, sound }, { stops: 1, sound: 1 });
  });

  it('asks for a fresh key when control starts after a still restart key decoded', chrome, async (t) => {
    const { host, page } = await setup(t);
    await host('still', 'on');
    await page.evaluate(async () => {
      const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
      const { open } = RelayTransport.prototype;
      const state = window.repair = { starts: 0, requests: 0, presented: 0 };
      window.VideoDecoder = class extends VideoDecoder {
        constructor(options) {
          super({ ...options, output(frame) {
            options.output(frame);
            if (state.key) state.decoded = true;
          } });
        }
      };
      RelayTransport.prototype.open = async function (...args) {
        const link = await open.apply(this, args);
        const { listen, send } = link;
        link.send = (type, payload) => {
          if (type === 'start_stream') state.starts++;
          if (state.starts === 2 && type === 'request_idr') state.requests++;
          if (state.starts === 2 && type === 'video_presented') state.presented++;
          return send(type, payload);
        };
        link.listen = (on) => {
          window.failVideo = () => on.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'error' } });
          listen({
            ...on,
            video(frame) {
              if (state.starts === 2 && !state.requests) {
                if (state.key || !frame.key) return;
                state.key = frame.epoch;
              }
              on.video(frame);
            },
            message(m) {
              if (state.starts === 2 && m.type === 'video_health' && !state.resume) {
                state.health = m.payload.epoch;
                return;
              }
              on.message(m);
            },
          });
        };
        return link;
      };
    });
    await connect(page, await host('key'));
    await until('initial control', () => page.locator('#stage.controlling').count());
    await page.click('#control');
    await page.evaluate(() => window.failVideo());
    await page.waitForFunction(() => window.repair.decoded && window.repair.key === window.repair.health);
    await page.evaluate(() => {
      document.getElementById('control').click();
      window.repair.resume = true;
    });
    assert.equal(await page.locator('#stage.controlling').count(), 0);
    await until('control on the fresh IDR', () => page.locator('#stage.controlling').count());
    const { starts, requests, presented } = await page.evaluate(() => window.repair);
    assert.equal(starts, 2);
    assert.equal(requests, 1);
    assert.ok(presented > 0);
    await page.locator('#stage').focus();
    await holdW(page, host);
    await page.keyboard.up('KeyW');
    await until('key released', async () => (await host('inputs')).some((e) => /KeyW, pressed: false/.test(e)));
  });

  it('offers recovery after hiding during backoff and during manual restart', chrome, async (t) => {
    const { host, page } = await setup(t);
    await page.evaluate(async () => {
      const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
      const { open } = RelayTransport.prototype;
      RelayTransport.prototype.open = async function (...args) {
        const link = await open.apply(this, args);
        const { listen } = link;
        link.listen = (on) => {
          let stall = false;
          window.interrupt = () => {
            stall = true;
            on.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'error' } });
          };
          window.foreground = () => {
            window.reports = 0;
            for (const hidden of [true, false]) {
              Object.defineProperty(document, 'hidden', { configurable: true, value: hidden });
              document.dispatchEvent(new Event('visibilitychange'));
            }
          };
          listen({
            ...on,
            video(frame) { if (!stall) on.video(frame); },
            message(m) {
              if (stall && m.type === 'video_health') window.reports++;
              on.message(m);
            },
          });
        };
        return link;
      };
    });
    await connect(page, await host('key'));
    const restart = page.getByRole('button', { name: 'Restart video' });
    for (const manual of [false, true]) {
      if (manual) await restart.click();
      await page.evaluate((manual) => {
        if (!manual) window.interrupt();
        window.foreground();
      }, manual);
      await page.getByText('Video interrupted', { exact: true }).waitFor({ timeout: 15_000 });
      assert.ok(await restart.isVisible());
      assert.ok(await page.locator('#cover').getByRole('button', { name: 'Disconnect' }).isVisible());
      assert.ok(await page.evaluate(() => window.reports > 1));
      assert.equal(await page.locator('#stage.controlling').count(), 0);
    }
    assert.equal((await host('sessions')).length, 1);
  });

  for (const discovery of [false, true]) {
    it(`silent ICE after slow authentication still brings up the relay desktop (${discovery ? 'full' : 'local'})`,
      chrome, (t) => silent(t, discovery));
  }

  async function silent(t, discovery) {
    const host = await startHost();
    const line = await slowLine(host.relay, 300);
    const site = await serve(line.relay);
    const page = await browser.newPage({ locale: 'en-US' });
    // Terminate checks at a silent loopback UDP socket. No mock PeerConnection
    // or application shortcut. Only the destination port in the answer changes.
    const sink = createSocket('udp4');
    let checks = 0;
    t.after(async () => {
      sink.close();
      await page.context().close();
      site.stop();
      line.stop();
      await host.stop();
    });
    sink.on('message', (packet) => {
      if (packet.length >= 20 && packet.readUInt16BE() === 1 && packet.readUInt32BE(4) === 0x2112a442) checks++;
    });
    await new Promise((ready) => sink.bind(0, '127.0.0.1', ready));
    await page.goto(site.url);
    await acknowledge(page);
    await page.evaluate(async ({ port, discovery }) => {
      const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
      const data = window.progress = { offers: 0, answers: 0, stops: 0, frames: 0, packets: 0, connected: false };
      const { open } = RelayTransport.prototype;
      const now = () => Math.round(performance.now() - data.start);
      document.querySelector('#go').addEventListener('click', () => { data.start = performance.now(); }, true);
      RelayTransport.prototype.open = async function (...args) {
        const link = await open.apply(this, args);
        data.auth = now();
        link.welcome.capabilities.webrtc_ice = discovery;
        const { send, listen } = link;
        link.send = (type, payload) => {
          if (type === 'rtc_offer') { data.offers++; data.offer = now(); }
          if (type === 'rtc_stop') { data.stops++; data.stop = now(); data.timeout = payload.reason === 'timeout'; }
          return send(type, payload);
        };
        link.listen = (on) => listen({
          ...on,
          audio(...args) { data.packets++; on.audio(...args); },
          video(frame) { data.first ??= now(); data.frames++; on.video(frame); },
          closed(...args) { data.closed = now(); on.closed(...args); },
        });
        return link;
      };
      // Keep production discovery timing and block external DNS/UDP.
      window.RTCPeerConnection = class extends RTCPeerConnection {
        constructor(options) {
          super({ ...options, iceServers: [] });
          data.discovery = options.iceServers[0]?.urls === 'stun:stun.cloudflare.com:3478';
        }
      };
      const { setRemoteDescription } = RTCPeerConnection.prototype;
      RTCPeerConnection.prototype.setRemoteDescription = async function (description) {
        this.oniceconnectionstatechange = () => {
          if (['connected', 'completed'].includes(this.iceConnectionState)) data.connected = true;
        };
        const sdp = description.sdp.replace(/^(a=candidate:.* 127\.0\.0\.1 )\d+ /gm, (_, prefix) => `${prefix}${port} `);
        await setRemoteDescription.call(this, { type: description.type, sdp });
        data.answers++; data.answer = now();
      };
    }, { port: sink.address().port, discovery });
    const progress = () => page.evaluate(() => window.progress);
    await enter(page, await host('key', line.port));
    try {
      await until('control after silent ICE', () => page.locator('#stage.controlling').count(), 25_000);
      await page.evaluate(() => { window.progress.control = Math.round(performance.now() - window.progress.start); });
      await page.locator('#picture.live').waitFor();
      await moves(page);
      await until('relay audio', async () => (await progress()).packets >= 150);
      await holdW(page, host);
      await page.keyboard.up('KeyW');
      await until('relay release', async () => (await host('inputs')).some((e) => /KeyW, pressed: false/.test(e)));
      await moves(page);
      const p = await progress();
      assert.equal(p.offers, 1);
      assert.equal(p.answers, 1);
      assert.equal(p.stops, 1);
      assert.ok(p.timeout && !p.connected && checks > 0);
      assert.equal(p.discovery, discovery);
      const deadline = discovery ? 5500 : 3500;
      assert.ok(p.auth >= 3000 && p.stop - p.auth >= deadline - 50 && p.stop - p.offer < deadline + 1500);
      assert.ok(p.first > p.stop && p.frames > 1);
      assert.equal(p.closed, undefined);
      assert.equal((await host('sessions')).length, 1);
    } finally {
      t.diagnostic(JSON.stringify({ checks, ...await progress() }));
    }
  }

  it('WebRTC cannot sustain a session when only signalling is cut', chrome, async (t) => {
    const host = await startHost();
    const line = await slowLine(host.relay, 5);
    const site = await serve(line.relay);
    const page = await browser.newPage({ locale: 'en-US' });
    t.after(async () => {
      line.stop();
      await page.context().close();
      site.stop();
      await host.stop();
    });
    await page.goto(site.url);
    await page.evaluate(() => {
      window.RTCPeerConnection = class extends RTCPeerConnection {
        constructor(...args) { super(...args); window.peer = this; }
      };
      // Hold the press past the relay pong and the first Host log read.
      // The signalling cut must wait for its actual arrival, without retrying it.
      const { send } = RTCDataChannel.prototype;
      window.presses = 0;
      RTCDataChannel.prototype.send = function (text) {
        const event = text !== 'ping' && JSON.parse(text).payload.event;
        if (event?.kind !== 'key' || !event.pressed) return send.call(this, text);
        window.presses++;
        window.deliver = () => {
          delete window.deliver;
          send.call(this, text);
        };
      };
    });
    await acknowledge(page);
    await connect(page, await host('key', line.port));
    await until('control', () => page.locator('#stage.controlling').count());
    const peer = await page.evaluateHandle(() => window.peer);
    assert.equal(await peer.evaluate((pc) => pc.connectionState), 'connected');
    await holdW(page, async (command) => {
      const lines = await host(command);
      await page.evaluate(() => window.deliver?.());
      return lines;
    });
    assert.equal(await page.evaluate(() => window.presses), 1);
    // A fallback during the wait would already have closed the peer and
    // released the key, satisfying both assertions below before the cut.
    assert.ok(await peer.evaluate((pc) => pc === window.peer && pc.connectionState === 'connected'));
    assert.doesNotMatch((await host('inputs')).join('\n'), /KeyW, pressed: false/);
    line.stop();
    await until('release on lost heartbeat', async () =>
      (await host('inputs')).some((e) => /KeyW, pressed: false/.test(e)), 12000);
    await until('closed peer', () => peer.evaluate((pc) => pc.connectionState === 'closed'));
  });

  it('one pasted key shows the picture and is kept nowhere', async (t) => {
    const { host, page, seen, site } = await setup(t);
    const key = await host('key');
    await page.locator('#home').waitFor();
    await page.click('#legacy summary');
    assert.equal(await page.locator('#connect input').count(), 1);
    await page.fill('#key', key);
    assert.equal(await page.locator('#key').evaluate((node) => getComputedStyle(node).webkitTextSecurity), 'disc');
    await page.keyboard.press('Enter');
    await page.locator('#picture.live').waitFor();
    await moves(page);
    assert.ok((await barcode(page)) < 240, 'the bar code is a number that the Host sent');
    const [[id, name]] = await host('sessions');
    assert.match(id, /^iroh:[0-9a-f]{64}$/);
    assert.match(name, / · /);

    assert.deepEqual(JSON.parse(await host('saved')).paired_clients, []);
    const kept = await page.evaluate(async () => [
      JSON.stringify({ ...localStorage, ...sessionStorage }), document.cookie, location.href, document.documentElement.outerHTML,
      JSON.stringify(await indexedDB.databases?.() ?? []), document.getElementById('key').value,
    ].join('\n'));
    const text = seen.join('\n') + site.requests.join('\n') + kept + (await host('saved'));
    for (const secret of [key, key.slice(-26), id, id.slice(5)]) assert.ok(!text.includes(secret));
    for (const line of seen.filter((l) => /^(request|socket) /.test(l))) {
      // Besides the page itself only the relay of the Host is contacted.
      const relay = [`socket ws://${host.relay}/relay`, `request http://${host.relay}/ping`];
      assert.ok(line.startsWith(`request ${site.url}`) || relay.includes(line.trim()), line);
    }
    assert.deepEqual(seen.filter((l) => l.startsWith('error ')), []);
  });

  it('explains unusable, withdrawn, replaced and used keys', async (t) => {
    const { host, page, site } = await setup(t);
    await page.locator('#home').waitFor();
    const key = await host('key');
    await page.click('#legacy summary');
    const problem = () => page.locator('#key-status').textContent();
    for (const [text, reason] of [
      ['hello', /not a complete session key/], [key.slice(0, -1), /not a complete session key/],
      ['endpointabc', /for pairing the DeskPane app/], [`123456 192.168.1.5:39400`, /for pairing the DeskPane app/],
    ]) {
      await page.fill('#key', text);
      assert.match(await problem(), reason);
    }
    await page.selectOption('#language', 'zh-Hans');
    assert.match(await problem(), /用于配对 DeskPane 应用/);
    await page.selectOption('#language', 'en');
    await page.fill('#key', '');
    await page.click('#go');
    assert.match(await problem(), /Paste the session key first/);

    const refused = async (text) => {
      await enter(page, text);
      await until('the reason', async () => /was used, withdrawn or has expired/.test(await cover(page)));
      assert.equal(await page.getByRole('button', { name: 'Try again' }).count(), 0);
      await page.getByRole('button', { name: 'Enter a new key' }).click();
    };
    const newer = await host('key');
    await refused(key);
    await host('withdraw');
    await refused(newer);
    const used = await host('key');
    await connect(page, used);
    const other = await (await browser.newContext({ locale: 'en-US' })).newPage();
    t.after(() => other.context().close());
    await other.goto(site.url);
    await enter(other, used);
    await until('the reason', async () => /was used, withdrawn or has expired/.test(await cover(other)));
    await moves(page);
  });

  it('says before a key is spent that the browser cannot decode the picture', async (t) => {
    const { page, site } = await setup(t);
    await page.addInitScript(() => { VideoDecoder.isConfigSupported = async (config) => ({ config, supported: false }); });
    await page.goto(site.url);
    await page.getByText('This browser cannot decode the Host’s picture').waitFor();
    assert.ok(await page.locator('#home').isHidden());
  });

  it('of several browsers with the same key only one gets in', async (t) => {
    const { host, site, page } = await setup(t);
    const key = await host('key');
    const pages = [page];
    for (let i = 0; i < 2; i++) {
      const context = await browser.newContext({ locale: 'en-US' });
      t.after(() => context.close());
      pages.push(await context.newPage());
      await pages.at(-1).goto(site.url);
    }
    await Promise.all(pages.map((p) => enter(p, key)));
    const outcomes = await Promise.all(pages.map((p) => until('an outcome', async () => {
      if (await p.locator('#picture.live').count()) return 'in';
      return /was used/.test(await cover(p)) && 'out';
    }, 12_000)));
    assert.deepEqual(outcomes.sort(), ['in', 'out', 'out']);
    assert.equal((await host('sessions')).length, 1);
  });

  it('keyboard, mouse and wheel reach the Host, and nothing sticks', async (t) => {
    const { host, page } = await connected(t);
    await host('inputs');
    const box = await page.locator('#picture').boundingBox();
    const inputs = await attempt(page, host, async () => {
      await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
      await page.mouse.down({ button: 'right' });
      await page.mouse.up({ button: 'right' });
      await page.mouse.wheel(0, 100);
      await page.keyboard.press('Shift+KeyB');
    });
    assert.match(inputs, /KeyB, pressed: false/);
    assert.match(inputs, /desktop_x: (639|640), desktop_y: (359|360)/);
    assert.match(inputs, /button: Right, pressed: true/);
    assert.match(inputs, /Wheel.*-120/);
    assert.match(inputs, /ShiftLeft, pressed: true/);

    await holdW(page, host);
    await page.locator('#control').click();
    await until('W is released', async () => (await host('inputs')).join().includes('KeyW, pressed: false'));
    await page.keyboard.up('KeyW');
    await page.locator('#stage').click();
    await page.keyboard.press('KeyX');
    await new Promise((resolve) => setTimeout(resolve, 300));
    assert.deepEqual(await host('inputs'), [], 'watching sends nothing');
  });

  it('a mouse button is pressed only on the picture, but let go anywhere', async (t) => {
    const { host, page } = await connected(t);
    const stage = await page.locator('#stage').boundingBox();
    const picture = await page.locator('#picture').boundingBox();
    const wide = picture.x - stage.x > 5;
    assert.ok(wide || picture.y - stage.y > 5, 'there is a bar beside the picture');
    const bar = wide ? [stage.x + 2, stage.y + 300] : [stage.x + 300, stage.y + 2];
    const middle = [picture.x + picture.width / 2, picture.y + picture.height / 2];
    const log = await attempt(page, host, async (seen) => {
      await page.mouse.move(...bar);
      await page.mouse.down();
      await page.mouse.move(...middle, { steps: 3 });
      assert.doesNotMatch(await seen(), /MouseButton/, 'a press in the bar is none');
      await page.mouse.up();
      await page.mouse.down();
      await page.mouse.move(...bar, { steps: 3 });
      await page.mouse.up();
    });
    assert.match(log, /desktop_x: 640/);
    assert.equal(count(log, 'Left, pressed: true'), 1, 'pressed once');
    assert.equal(count(log, 'Left, pressed: false'), 1, 'let go once');
  });

  it('a press from before a pause does nothing after it', async (t) => {
    const phone = BROWSER !== 'firefox' && { context: { hasTouch: true } };
    const { host, page, context } = await connected(t, phone || {});
    const picture = await page.locator('#picture').boundingBox();
    const [x, y] = [Math.round(picture.x + picture.width / 2), Math.round(picture.y + picture.height / 2)];
    const controlling = (on) => until(`control ${on}`, () => page.evaluate(
      (wanted) => document.getElementById('stage').classList.contains('controlling') === wanted, on));
    // Not a real click, which would let go of the button that is held.
    const toggle = () => page.evaluate(() => document.getElementById('control').click());
    const pause = async () => { await toggle(); await controlling(false); };
    const resume = async () => { await toggle(); await controlling(true); };
    // The rest of a gesture from before the pause, up to its release. It may
    // move the pointer, but neither press nor scroll.
    const stale = (prepare, action) => attempt(page, host, action, { prepare, forbidden: /pressed: true|Wheel/ });
    const clicked = (log) => assert.deepEqual([count(log, 'Left, pressed: true'), count(log, 'Left, pressed: false')], [1, 1], log);

    await page.mouse.move(x, y);
    for (const first of ['paused', 'controlling']) {
      const log = await stale(async () => {
        if (first === 'paused') {
          await pause();
          await page.mouse.down();
        } else {
          const held = await attempt(page, host, async () => { await page.mouse.up(); await page.mouse.down(); });
          assert.ok(down(held, 'Left'), held);
          await pause();
        }
        await resume();
      }, async () => {
        await page.mouse.move(x, y);
        await page.mouse.move(x + 40, y, { steps: 4 });
        await page.mouse.up();
      });
      assert.match(log, /desktop_x/);
      clicked(await attempt(page, host, () => page.mouse.click(x, y)));
    }

    // Only Chrome lets a test hold a finger down.
    if (BROWSER !== 'chrome') return;
    const cdp = await context.newCDPSession(page);
    const touch = (type, ...points) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints: points.map(([px, py], id) => ({ x: px, y: py, id })) });
    const both = (way) => [[x, y - 60 + way], [x, y + way]];
    for (const mode of ['touchpad', 'direct']) {
      await page.locator('#more').click();
      await page.locator('#touch').selectOption(mode);
      await page.locator('#more').click();
      for (const move of [false, true]) {
        await stale(async () => {
          await pause();
          await touch('touchStart', [x, y]);
          await resume();
        }, async () => {
          if (move) for (const way of [20, 40, 60]) await touch('touchMove', [x + way, y]);
          else await page.waitForTimeout(600);
          await touch('touchEnd');
        });
        clicked(await attempt(page, host, async () => { await touch('touchStart', [x, y]); await touch('touchEnd'); }));
        // Not a tap and drag with what follows.
        await page.waitForTimeout(300);
      }

      // Two fingers that began to scroll while paused, and go on after it.
      await stale(async () => {
        await pause();
        await touch('touchStart', ...both(0));
        for (const way of [20, 40]) await touch('touchMove', ...both(way));
        await resume();
      }, async () => {
        for (const way of [60, 80]) await touch('touchMove', ...both(way));
        await touch('touchEnd');
      });

      // Both fingers of one event arrive one after the other.
      const scrolled = await attempt(page, host, async () => {
        await touch('touchStart', ...both(0));
        for (const way of [20, 40, 60]) await touch('touchMove', ...both(way));
        await touch('touchEnd');
      }, { forbidden: /MouseButton/ });
      assert.match(scrolled, /Wheel/);
      assert.deepEqual(await page.locator('#picture').boundingBox(), picture, 'the picture was not zoomed');
    }
    await touch('touchStart', [x, y - 60], [x, y]);
    for (const way of [20, 40, 60]) await touch('touchMove', [x, y - 60], [x, y + way]);
    await touch('touchEnd');
    assert.ok((await page.locator('#picture').boundingBox()).width > picture.width * 1.5, 'one finger at rest still zooms');
  });

  it('a small pinch zooms, and only a tap of two fingers clicks right', async (t) => {
    if (BROWSER !== 'chrome') return t.skip('only Chrome lets a test hold a finger down');
    const { host, page, context } = await connected(t, { context: { hasTouch: true } });
    const width = async () => (await page.locator('#picture').boundingBox()).width;
    const picture = await page.locator('#picture').boundingBox();
    const [x, y] = [Math.round(picture.x + picture.width / 2), Math.round(picture.y + picture.height / 2)];
    const cdp = await context.newCDPSession(page);
    const touch = (type, ...points) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints: points.map(([px, py], id) => ({ x: px, y: py, id })) });
    /** Each finger goes this far outwards, and both this far down. */
    const fingers = (out, down = 0, forbidden = undefined) => attempt(page, host, async () => {
      await touch('touchStart', [x - 50, y], [x + 50, y]);
      for (const part of [0.5, 1]) await touch('touchMove', [x - 50 - out * part, y + down * part], [x + 50 + out * part, y + down * part]);
      await touch('touchEnd');
    }, { prepare: () => page.evaluate(() => document.getElementById('fit').click()), forbidden });
    for (const mode of ['touchpad', 'direct']) {
      await page.locator('#more').click();
      await page.locator('#touch').selectOption(mode);
      await page.locator('#more').click();
      for (const out of [9, -9]) {
        await fingers(out, 0, /pressed|Wheel/);
        // Closing cannot make the picture smaller than the page.
        if (out > 0) assert.ok(Math.abs(await width() / picture.width - 1.18) < 0.01, `${mode}: ${await width()}`);
      }
      for (const out of [0, 8, -8]) {
        const tap = await fingers(out, 0, /Wheel|button: Left/);
        assert.deepEqual([count(tap, 'Right, pressed: true'), count(tap, 'Right, pressed: false')], [1, 1], `${mode} ${out}: ${tap}`);
        assert.equal(await width(), picture.width);
      }
      assert.match(await fingers(0, 40, /pressed/), /Wheel/);
      assert.equal(await width(), picture.width);
    }
  });

  it('a key held in the typing field does not type on after a pause', async (t) => {
    const { host, page, context } = await connected(t);
    const click = (id) => page.evaluate((name) => document.getElementById(name).click(), id);
    const controlling = (on) => until(`control ${on}`, () => page.evaluate(
      (wanted) => document.getElementById('stage').classList.contains('controlling') === wanted, on));
    await click('keyboard');
    for (const [key, name] of [['a', 'KeyA'], ['Backspace', 'Backspace']]) {
      const twice = async () => {
        await page.keyboard.up(key);
        await page.keyboard.down(key);
        await page.keyboard.down(key);
      };
      await attempt(page, host, async () => {
        await page.keyboard.down(key);
        await page.keyboard.down(key);
      }, {
        prepare: async () => {
          assert.equal(count(await attempt(page, host, twice), `${name}, pressed: true`), 2, 'the key and its repeat');
          // Still down during the pause and after it.
          await click('control');
          await controlling(false);
          await page.keyboard.down(key);
          await click('control');
          await controlling(true);
        },
        forbidden: /pressed: true/,
      });
      assert.ok(await page.locator('#typing').evaluate((node) => node === document.activeElement));
      assert.equal(count(await attempt(page, host, twice), `${name}, pressed: true`), 2, 'a new press and its repeat');
      await page.keyboard.up(key);
    }
    // Only Chrome lets a test compose text like an input method.
    if (BROWSER !== 'chrome') return;
    const cdp = await context.newCDPSession(page);
    const typed = await attempt(page, host, async (seen) => {
      await cdp.send('Input.imeSetComposition', { text: 'x', selectionStart: 1, selectionEnd: 1 });
      await cdp.send('Input.imeSetComposition', { text: 'xy', selectionStart: 2, selectionEnd: 2 });
      assert.equal(await seen(), '', 'nothing is typed while composing');
      await cdp.send('Input.insertText', { text: 'xy' });
    });
    assert.deepEqual([...typed.matchAll(/(\w+), pressed: true/g)].map(([, name]) => name), ['KeyX', 'KeyY']);
  });

  it('disconnecting releases a held key and frees the Host at once', async (t) => {
    const { host, page } = await connected(t);
    await holdW(page, host);
    await page.locator('#leave').click();
    await until('W is released', async () => (await host('inputs')).join().includes('KeyW, pressed: false'), 1500);
    await until('the Host is free', async () => (await host('active')) === null, 1500);
    assert.ok(await page.locator('#home').isVisible());
    await page.keyboard.up('KeyW');
    await until('the session is forgotten', async () => (await host('sessions')).length === 0, 1500);
    await connect(page, await host('key'));
  });

  it('closing the page releases a held key', async (t) => {
    const { host, page } = await connected(t);
    await holdW(page, host);
    await page.close();
    await until('W is released', async () => (await host('inputs')).join().includes('KeyW, pressed: false'), 9000);
  });

  it('sound is decoded and played', async (t) => {
    const { host, page } = await connected(t);
    assert.ok(await page.locator('#sound').isEnabled());
    await page.locator('#more').click();
    await until('buffered sound', async () => /Sound buffer\s+[1-9]\d* ms/.test(await page.locator('#stats').innerText()));
    await page.locator('#more').click();
    await page.locator('#sound').click();
    assert.equal(await page.locator('#sound').getAttribute('aria-label'), 'Muted. Turn sound on');
    await until('the Host stops its sound', async () => !(await host('sounding')));
    // The choice stays, so a muted page does not even ask for sound.
    await page.locator('#leave').click();
    await connect(page, await host('key'));
    await moves(page);
    assert.equal(await host('sounding'), false);
    await page.locator('#sound').click();
    await until('the Host sends sound again', () => host('sounding'));
    await page.locator('#more').click();
    const buffered = (ms) => until(`${ms} ms buffered`, async () => new RegExp(`Sound buffer\\s+${ms} ms`).test(await page.locator('#stats').innerText()));
    await buffered('[1-9]\\d*');
    await page.locator('#sound').click();
    await buffered(0);
    await until('the Host stops again', async () => !(await host('sounding')));
    await page.locator('#sound').click();
    await buffered('[1-9]\\d*');
  });

  it('sound that did not load can be tried again in the same session', async (t) => {
    const { host, page, site } = await setup(t);
    site.refuse.push('/playback.js');
    await connect(page, await host('key'));
    await page.getByText('The sound could not be loaded').waitFor();
    assert.equal(await page.locator('#sound').getAttribute('aria-label'), 'Muted. Turn sound on');
    await until('the Host stops its sound', async () => !(await host('sounding')));
    await page.locator('#sound').click();
    await page.locator('#more').click();
    await until('buffered sound', async () => /Sound buffer\s+[1-9]\d* ms/.test(await page.locator('#stats').innerText()));
    assert.equal(site.requests.filter((url) => url.endsWith('/playback.js')).length, 2);
    assert.equal((await host('sessions')).length, 1);
  });

  it('says that a Host shares no sound', async (t) => {
    const { host, page } = await connected(t, { host: { codecs: ['h264', 'silent'] } });
    assert.ok(await page.locator('#sound').isDisabled());
    assert.equal(await host('sounding'), false);
    assert.equal(await page.locator('#sound').getAttribute('aria-label'), 'The Host does not share its sound');
    await page.locator('#more').click();
    await until('the reason', async () => /Sound\s+The Host does not share/.test(await page.locator('#stats').innerText()));
  });

  it('a damaged picture is replaced by a new key frame', async (t) => {
    const { host, page } = await connected(t);
    const asked = await host('keys');
    await host('corrupt');
    await new Promise((resolve) => setTimeout(resolve, 1500));
    const before = await barcode(page);
    await until('the picture goes on', async () => (await barcode(page)) !== before);
    assert.ok((await host('keys')) >= asked);
    assert.ok(await page.locator('#cover').isHidden());
  });

  for (const lan of [true, false]) {
    it(`a media restart keeps the input desktop on ${lan ? 'WebRTC' : 'relay'}`, chrome, async (t) => {
      const { page, host } = await setup(t, { lan });
      await page.evaluate(async () => {
        const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
        // Record fixed milestones only. Never log a key, SDP, URL or Host text.
        const started = performance.now();
        window.startup = [];
        const mark = (name) => window.startup.push([Math.round(performance.now() - started), name]);
        const picture = document.getElementById('picture');
        const shown = new MutationObserver(() => {
          if (!picture.classList.contains('live')) return;
          shown.disconnect();
          mark('first picture');
        });
        shown.observe(picture, { attributeFilter: ['class'] });
        const { open } = RelayTransport.prototype;
        RelayTransport.prototype.open = async function (...args) {
          mark('open');
          const link = await open.apply(this, args).catch((error) => {
            const known = ['host_unreachable', 'relay_unreachable', 'connection_lost', 'session_busy', 'key_spent'];
            mark(known.includes(error.code) ? error.code : 'open failed');
            throw error;
          });
          mark('welcome');
          const { listen, send } = link;
          link.send = (type, payload) => {
            if (['rtc_offer', 'rtc_stop', 'start_stream', 'request_idr'].includes(type)) mark(type);
            if (type === 'rtc_offer') window.dc?.addEventListener('open', () => mark('channel open'), { once: true });
            return send(type, payload);
          };
          link.listen = (on) => listen({
            ...on,
            message(msg) {
              if (msg.type === 'rtc_answer') mark('answer');
              if (msg.type === 'video_health' && !window.health) mark('first health');
              on.message(msg);
              if (msg.type === 'video_health') {
                const { epoch, input_epoch, latest } = msg.payload;
                window.health = { epoch, input: input_epoch, gap: latest == null };
              }
            },
          });
          return link;
        };
      });
      await enter(page, await host('key'));
      try {
        // A rejected connection cannot produce a frame. Stop on the viewer's
        // terminal actions instead of reporting a misleading picture timeout.
        const picture = page.locator('#picture.live:visible');
        const stopped = page.locator('#cover-actions .primary:visible, #key-status:not(:empty):visible');
        await picture.or(stopped).first().waitFor();
        assert.ok(await picture.isVisible(), 'connection stopped before first picture');
        await until('control', () => page.locator('#stage.controlling').count());
      } finally {
        const startup = await page.evaluate(async () => {
          const reports = await window.peer?.getStats().catch(() => null);
          const video = reports && [...reports.values()].find((r) => r.type === 'inbound-rtp' && r.kind === 'video');
          return {
            events: window.startup, hidden: document.hidden, channel: window.dc?.readyState,
            received: video?.framesReceived, decoded: video?.framesDecoded,
            shown: document.getElementById('picture').classList.contains('live'),
          };
        }).catch(() => 'page unavailable');
        t.diagnostic(`Media startup (ms) ${JSON.stringify(startup)}`);
      }
      const current = () => page.evaluate(() => window.health);
      const before = await current();
      await holdW(page, host);
      await host('restart', 'on');
      await until('new video epoch without a picture', async () => {
        const h = await current();
        return h.epoch !== before.epoch && h.gap;
      });
      assert.equal((await current()).input, before.input);
      assert.equal(await page.locator('#stage.controlling').count(), 1);
      assert.equal((await host('inputs')).length, 0);
      await page.keyboard.up('KeyW');
      await until('physical release during restart', async () => (await host('inputs')).some((e) => /KeyW, pressed: false/.test(e)));
      assert.ok((await current()).gap);
      await host('restart', 'off');
      await moves(page);
      if (lan) assert.equal(await page.evaluate(() => window.dc.readyState), 'open');
      await holdW(page, host);
      await host('switch');
      await until('automatic release on real switch', async () => (await host('inputs')).some((e) => /KeyW, pressed: false/.test(e)));
      await page.keyboard.up('KeyW');
    });
  }

  it('a protected desktop stops input until it is shown', async (t) => {
    const { host, page } = await connected(t);
    await holdW(page, host);
    await host('switch');
    await until('W is released', async () => (await host('inputs')).join().includes('KeyW, pressed: false'));
    await page.keyboard.up('KeyW');
    await until('input works again', async () => {
      await page.keyboard.press('KeyQ');
      return (await host('inputs')).join().includes('KeyQ, pressed: true');
    });
  });

  it('another display can be chosen', async (t) => {
    const { host, page } = await connected(t);
    await page.locator('#more').click();
    await page.selectOption('#display', { index: 1 });
    await until('the second display', async () => (await host('starts')).at(-1).target.display_id === 'DISPLAY2');
    await page.locator('#more').click();
    await moves(page);
    await host('inputs');
    await until('input goes to it', async () => {
      const box = await page.locator('#picture').boundingBox();
      await page.mouse.move(box.x + 5, box.y + 50);
      await page.mouse.move(box.x + 9, box.y + 50);
      return /desktop_x: 12[89]\d/.test((await host('inputs')).join());
    });
  });

  it('the Host can end the session for good', async (t) => {
    const { host, page } = await connected(t);
    await holdW(page, host);
    await host('end');
    await until('the reason', async () => (await cover(page)).includes('was used, withdrawn or has expired'));
    await until('W is released', async () => (await host('inputs')).join().includes('KeyW, pressed: false'));
    await page.keyboard.up('KeyW');
    await page.getByRole('button', { name: 'Enter a new key' }).click();
    await connect(page, await host('key'));
  });

  it('a new key moves the session to another page, also after a reload', async (t) => {
    const { host, page, site } = await connected(t);
    const other = await (await browser.newContext({ locale: 'en-US' })).newPage();
    t.after(() => other.context().close());
    await other.goto(site.url);
    await connect(other, await host('key'));
    await until('the first page is told', async () => (await cover(page)).includes('was used, withdrawn or has expired'));
    await moves(other);
    await other.reload();
    await other.locator('#home').waitFor();
    assert.equal(await other.inputValue('#key'), '');
    await connect(other, await host('key'));
    assert.equal((await host('sessions')).length, 1);
  });

  it('automatically resumes a legacy session while the previous socket is closing', async (t) => {
    const { page, host } = await setup(t);
    await page.evaluate(async () => {
      const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
      const { open } = RelayTransport.prototype;
      window.recovery = [];
      RelayTransport.prototype.open = async function (options) {
        if (options.automatic) {
          try {
            const next = await open.call(this, options);
            window.recovery.push('connected');
            return next;
          } catch (error) {
            window.recovery.push(error.code);
            window.releaseOldSocket();
            throw error;
          }
        }
        const link = await open.call(this, options);
        const { close, listen } = link;
        // Report a local loss first, but keep the old Host slot occupied
        // until the new Hello receives its first reply.
        link.listen = (on) => {
          window.loseSocket = () => on.closed(false);
          return listen(on);
        };
        link.close = () => { window.releaseOldSocket = close; };
        return link;
      };
    });
    await connect(page, await host('key'));
    await page.evaluate(() => window.loseSocket());
    await page.waitForFunction(() => window.recovery.includes('session_busy'));
    await page.waitForFunction(() => window.recovery.includes('connected')
      || document.querySelectorAll('#cover-actions button').length > 1);
    const events = await page.evaluate(() => window.recovery);
    assert.equal(events[0], 'session_busy');
    assert.equal(events.at(-1), 'connected');
    await page.locator('#cover').waitFor({ state: 'hidden' });
    await moves(page);
  });

  it('a session comes back by itself after the network was gone', async (t) => {
    // Chrome also disturbs the other pages of a browser that has one offline.
    const own = await launch();
    t.after(() => own.close());
    const { host, page, context } = await connected(t, { from: own });
    await context.setOffline(true);
    const cut = await until('the loss is noticed', async () => (await cover(page).catch(() => '')).includes('Reconnecting'), 9000)
      .catch(() => false);
    // Several reasons to hurry at once start attempts that overtake each other.
    await page.evaluate(() => window.dispatchEvent(new Event('online')));
    await context.setOffline(false);
    for (const ms of [30, 60, 200]) {
      await page.evaluate(() => window.dispatchEvent(new Event('online')));
      await page.waitForTimeout(ms);
    }
    if (!cut) return t.skip(`${BROWSER} keeps open sockets while offline`);
    await until('the picture is back', async () => page.locator('#cover').isHidden(), 20_000);
    assert.equal((await host('sessions')).length, 1);
    await moves(page);
  });

  it('a slow line delays the picture but neither breaks it nor drops input', async (t) => {
    const host = await startHost();
    const line = await slowLine(host.relay, 300);
    const site = await serve(line.relay);
    const context = await browser.newContext({ viewport: { width: 1280, height: 800 }, locale: 'en-US' });
    t.after(async () => {
      await context.close();
      site.stop();
      line.stop();
      await host.stop();
    });
    const page = await context.newPage();
    await page.goto(site.url);
    await acknowledge(page);
    await page.evaluate(() => { window.RTCPeerConnection = undefined; });
    await enter(page, await host('key', line.port));
    await page.locator('#picture.live').waitFor({ timeout: 20_000 });
    await until('control', () => page.locator('#stage.controlling').count());
    const stats = async () => {
      await page.waitForTimeout(1100);
      return page.locator('#stats').innerText();
    };
    await page.locator('#more').click();
    assert.ok(Number(/Round trip\s+(\d+) ms/.exec(await stats())[1]) > 500);
    await page.locator('#stage').focus();

    // Input counts when it arrives, however late the picture shows the effect.
    await holdW(page, host);
    const asked = await host('keys');
    const seen = new Set();
    for (const end = Date.now() + 7000; Date.now() < end;) {
      seen.add(await barcode(page));
      await page.waitForTimeout(15);
    }
    assert.equal(await host('keys'), asked, 'late pictures are not taken for lost ones');
    assert.ok(seen.size > 60, `${seen.size} pictures`);
    assert.deepEqual(await host('inputs'), [], 'the key stays down all the time');
    await page.keyboard.up('KeyW');
    await until('W is released', async () => (await host('inputs')).join().includes('KeyW, pressed: false'), 3000);
  });

  it('a phone can point, type and scroll', async (t) => {
    if (BROWSER === 'firefox') return t.skip('Playwright has no phones in Firefox');
    const { host, page } = await connected(t, {
      context: { viewport: { width: 390, height: 780 }, hasTouch: true, isMobile: true, deviceScaleFactor: 2 },
    });
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 390);
    const stage = await page.locator('#stage').boundingBox();
    assert.match(await attempt(page, host, () => page.touchscreen.tap(stage.x + 100, stage.y + 200)), /Left, pressed: false/);
    await page.locator('#keyboard').click();
    await page.locator('#keys').waitFor();
    assert.match(await attempt(page, host, () => page.keyboard.type('Hi')), /KeyI, pressed: false/);
    const bar = (name) => page.locator(`#keys [data-key=${name}]`);
    const escape = await attempt(page, host, async () => {
      await bar('control_left').click();
      assert.equal(await bar('control_left').getAttribute('aria-pressed'), 'true');
      await bar('escape').click();
    });
    assert.match(escape, /ControlLeft, pressed: true[^]*Escape, pressed: true[^]*ControlLeft, pressed: false/);
    const run = await attempt(page, host, async () => {
      await bar('meta_left').click();
      await page.keyboard.type('r');
    });
    assert.deepEqual([...run.matchAll(/(\w+), pressed: (\w+)/g)].map(([, key, pressed]) => `${key} ${pressed}`),
      ['MetaLeft true', 'KeyR true', 'KeyR false', 'MetaLeft false']);
    await page.locator('#keyboard').click();

    await page.locator('#more').click();
    await page.locator('#touch').selectOption('direct');
    const picture = await page.locator('#picture').boundingBox();
    await page.locator('#more').click();
    const taps = await attempt(page, host, async (seen) => {
      await page.touchscreen.tap(stage.x + 100, picture.y - 20);
      assert.doesNotMatch(await seen(), /MouseButton/, 'a tap in the bar is none');
      await page.touchscreen.tap(picture.x + picture.width / 2, picture.y + picture.height / 2);
    });
    assert.equal(count(taps, 'Left, pressed: true'), 1, taps);
    assert.equal(count(taps, 'Left, pressed: false'), 1, taps);
    assert.match(taps, /desktop_x: 6[34]\d/);
  });
});
