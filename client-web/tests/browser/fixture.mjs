// Starts the test Host, serves the packaged page and opens a real browser.
// Everything stays on 127.0.0.1 and in temporary folders.
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { readFile } from 'node:fs/promises';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import * as playwright from 'playwright';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../..');
export const PAGE = process.env.WEB_PAGE ?? path.join(ROOT, 'dist/DeskPane-Web-Loopback');
const MEDIA = process.env.WEB_TEST_MEDIA ?? path.join(os.tmpdir(), 'deskpane-web-media');
const HOST = process.env.WEB_TEST_HOST ?? path.join(ROOT, 'client-web/target/release/web-test-host');
/** The relay that `scripts/package-web.sh --relay` allowed in the tested page. */
const PACKAGED = '127.0.0.1:3340';

async function freePort() {
  const server = net.createServer().listen(0, '127.0.0.1');
  await once(server, 'listening');
  const { port } = server.address();
  server.close();
  await once(server, 'close');
  return port;
}

export async function startHost({ size = '1280x720', codecs = ['h264'], paired = false } = {}) {
  const port = await freePort();
  const child = spawn(HOST, [MEDIA, size, String(port), ...codecs], {
    env: paired ? { ...process.env, WEB_TEST_PEER: '1' } : process.env,
    stdio: ['pipe', 'pipe', process.env.WEB_TEST_LOG ? 'inherit' : 'ignore'],
  });
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const next = async () => {
    const { value, done } = await lines.next();
    if (done) throw new Error('the test Host ended');
    return JSON.parse(value);
  };
  await next();
  let queue = Promise.resolve();
  /** Sends one command, for example `host('key')`. */
  const host = (command, argument = '') => {
    const reply = queue.then(async () => {
      child.stdin.write(`${command} ${argument}`.trim() + '\n');
      return (await next())[command];
    });
    queue = reply.catch(() => {});
    return reply;
  };
  return Object.assign(host, {
    relay: `127.0.0.1:${port}`,
    size: size.split('x').map(Number),
    async stop() {
      if (child.exitCode !== null) return;
      const exit = once(child, 'exit');
      child.stdin.write('quit\n');
      // It would wait long for a connection that a test has cut.
      const timer = setTimeout(() => child.kill(), 1000);
      await exit;
      clearTimeout(timer);
    },
  });
}

/** Passes everything on to the relay, each way later by `ms`. */
export async function slowLine(relay, ms) {
  const [host, port] = relay.split(':');
  const sockets = new Set();
  const server = net.createServer((near) => {
    const far = net.connect(Number(port), host);
    for (const [from, to] of [[near, far], [far, near]]) {
      sockets.add(from);
      from.setNoDelay(true);
      from.on('data', (data) => setTimeout(() => to.writable && to.write(data), ms));
      from.on('error', () => {});
      from.on('close', () => setTimeout(() => to.destroy(), ms));
    }
  }).listen(0, '127.0.0.1');
  await once(server, 'listening');
  const { port: entry } = server.address();
  return { port: entry, relay: `${host}:${entry}`, stop() { for (const s of sockets) s.destroy(); server.close(); } };
}

const TYPES = {
  '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css', '.wasm': 'application/wasm',
  '.svg': 'image/svg+xml', '.png': 'image/png', '.webmanifest': 'application/manifest+json',
};

export function pageFile(url, paths = path) {
  const { pathname } = new URL(url, 'http://x');
  return paths.join(PAGE, pathname.replace(/\/$/, '/index.html'));
}

/** Serves the package. Only the port of the relay changes in its policy. */
export async function serve(relay, lookup, extra = []) {
  const requests = [];
  /** Ends of addresses to refuse once each. */
  const refuse = [];
  const server = http.createServer(async (request, response) => {
    requests.push(request.url);
    if (request.url === '/sample.txt') {
      return response.writeHead(200, {
        'Content-Type': 'text/plain', 'Content-Disposition': 'attachment; filename="sample.txt"',
      }).end('sample');
    }
    if (lookup && (request.url.startsWith('/v1/numbers/') || request.url.startsWith('/v1/keys/'))) return lookup(request, response);
    const refused = refuse.findIndex((end) => request.url.endsWith(end));
    if (refused >= 0) {
      refuse.splice(refused, 1);
      return response.writeHead(503).end();
    }
    const file = pageFile(request.url);
    try {
      let data = await readFile(file);
      if (file.endsWith('index.html')) data = data.toString()
        .replaceAll('http://' + PACKAGED, [relay, ...extra].map((address) => 'http://' + address).join(' '))
        .replaceAll('ws://' + PACKAGED, [relay, ...extra].map((address) => 'ws://' + address).join(' '))
        .replaceAll(/https:\/\/id[.]deskpane[.]app|http:\/\/127[.]0[.]0[.]1:3341(?!\d)/g, `http://127.0.0.1:${server.address().port}`);
      response.writeHead(200, { 'content-type': TYPES[path.extname(file)] ?? 'text/plain' }).end(data);
    } catch {
      response.writeHead(404).end();
    }
  }).listen(0, '127.0.0.1');
  await once(server, 'listening');
  return {
    url: `http://127.0.0.1:${server.address().port}/`,
    requests,
    refuse,
    stop() { server.closeAllConnections(); server.close(); },
  };
}

export const BROWSER = process.env.WEB_BROWSER ?? 'chrome';

export async function launch({ profile, ...options } = {}) {
  const chromium = BROWSER === 'chrome' || BROWSER === 'chromium';
  const args = chromium ? ['--autoplay-policy=user-gesture-required'] : [];
  // Chromium without the brand has no H.264 decoder of its own on every system.
  const channel = BROWSER === 'chrome' ? { channel: 'chrome' } : {};
  const engine = playwright[chromium ? 'chromium' : BROWSER];
  return profile ? engine.launchPersistentContext(profile, { args, ...channel, ...options })
    : engine.launch({ args, ...channel, ...options });
}

/** Records everything a page could leak, to search it later. */
export function watch(page) {
  const seen = [];
  page.on('console', (message) => seen.push(`console ${message.text()}`));
  page.on('pageerror', (error) => seen.push(`error ${error}`));
  page.on('request', (request) => seen.push(`request ${request.url()} ${request.postData() ?? ''}`));
  page.on('framenavigated', (frame) => seen.push(`url ${frame.url()}`));
  page.on('websocket', (socket) => seen.push(`socket ${socket.url()}`));
  return seen;
}

/** Pastes a session key and waits for the picture. */
export async function connect(page, key) {
  await enter(page, key);
  await firstPicture(page);
}

export async function firstPicture(page) {
  const picture = page.locator('#picture.live:visible');
  const stopped = page.locator('#cover-actions .primary:visible, '
    + ':is(#key-status, #problem, #host-status):not(:empty):visible');
  try {
    await picture.or(stopped).first().waitFor();
    if (!await picture.isVisible()) throw new Error('connection stopped before first picture');
  } catch (error) {
    const trace = await page.evaluate(() => ({
      events: window.relayStartup, hidden: document.hidden,
      session: !document.getElementById('session').hidden,
      shown: document.getElementById('picture').classList.contains('live'),
    })).catch(() => null);
    throw new Error(`First picture startup (ms) ${JSON.stringify(trace)}`, { cause: error });
  }
}

export async function enter(page, key) {
  await page.locator('#home').waitFor();
  await page.locator('#legacy').evaluate((node) => { node.open = true; });
  await page.fill('#key', key);
  await page.click('#go');
}

/** The number in the bar code of the picture on the canvas. */
export const barcode = (page) => page.evaluate(() => {
  const canvas = document.getElementById('picture');
  const context = canvas.getContext('2d');
  let value = 0;
  for (let bit = 0; bit < 16; bit++) {
    if (context.getImageData(bit * 48 + 24, 24, 1, 1).data[1] > 128) value |= 1 << bit;
  }
  return value;
});

export async function until(what, check, limit = 8000) {
  const end = Date.now() + limit;
  for (;;) {
    const value = await check();
    if (value) return value;
    if (Date.now() > end) throw new Error(`timed out: ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

/**
 * Wait for preceding messages on the relay stream only. A DataChannel has
 * independent ordering, so check its inputs at the Host separately.
 * Call this before the page connects.
 */
export const acknowledge = (page) => page.evaluate(async () => {
  const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
  const { open } = RelayTransport.prototype;
  // Only fixed stage names and elapsed times, never connection data or Host text.
  const start = performance.now();
  window.relayStartup = [];
  const mark = (stage) => {
    if (window.relayStartup.length < 32) window.relayStartup.push([Math.round(performance.now() - start), stage]);
  };
  const waiting = new Map();
  let link = null;
  let marks = 1e9;
  RelayTransport.prototype.open = async function (...options) {
    mark('open');
    const opened = await open.apply(this, options).catch((error) => {
      const known = ['host_unreachable', 'relay_unreachable', 'connection_lost', 'session_busy', 'key_spent'];
      mark(known.includes(error.code) ? error.code : 'open failed');
      throw error;
    });
    mark('welcome');
    link = opened;
    let video = false, health = false, presented = false;
    return {
      ...opened,
      send(type, payload) {
        if (['rtc_offer', 'rtc_stop', 'start_stream', 'stop_stream'].includes(type)) mark(type);
        if (type === 'request_idr') {
          const reasons = ['decode_error', 'waiting_for_key', 'decoder_backlog', 'frame_lost', 'no_parameters'];
          mark(reasons.includes(payload.reason) ? payload.reason : 'request_idr');
        }
        if (type === 'video_presented' && !presented) { presented = true; mark('presented'); }
        return opened.send(type, payload);
      },
      listen: (handlers) => opened.listen({
        ...handlers,
        video(...args) {
          if (!video) { video = true; mark('video'); }
          handlers.video(...args);
        },
        closed(reason) { mark('closed'); handlers.closed(reason); },
        message(message) {
          if (message.type === 'rtc_answer') mark('answer');
          if (!health && message.type === 'video_health') { health = true; mark('health'); }
          const done = message.type === 'pong' && waiting.get(message.payload.seq);
          if (!done) return handlers.message(message);
          waiting.delete(message.payload.seq);
          done();
        },
      }),
    };
  };
  window.flush = async () => {
    // Events of this moment first, and what they put off until the next one.
    for (let i = 0; i < 2; i++) await new Promise(requestAnimationFrame);
    await new Promise((resolve) => setTimeout(resolve));
    await new Promise((resolve, reject) => {
      const seq = ++marks;
      waiting.set(seq, resolve);
      setTimeout(() => reject(new Error('the Host did not answer')), 8000);
      link.send('ping', { seq, sent_at_ms: 0 });
    });
  };
});
