// Tests the packaged page against a real Host that shows test-pattern.html.
//
//   node live.mjs KEYFILE [SECONDS] [REPORT_DIR]
//
// Opens a session, measures, presses keys, cuts the network with a key held,
// comes back, leaves with a key held and tries the used key again. KEYFILE
// holds one session key of the Host. It has to be readable by this user only,
// is deleted at once and never printed. The browser keeps nothing either.
//
// WEB_BROWSER   chrome, edge, webkit or firefox
// WEB_PAGE      the unpacked package
// WEB_CONFIRM   a file. Before each cut the test waits until someone who has
//               seen the held key on the Host creates it, and then removes it.
import { mkdir, open, readFile, stat, unlink, writeFile } from 'node:fs/promises';
import http from 'node:http';
import net from 'node:net';
import path from 'node:path';
import * as playwright from 'playwright';

const BROWSER = process.env.WEB_BROWSER ?? 'chrome';
const PAGE = path.resolve(process.env.WEB_PAGE ?? '../../dist/DeskPane-Web');
const CONFIRM = process.env.WEB_CONFIRM;
const TYPES = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css', '.wasm': 'application/wasm' };

const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
async function until(what, check, limit = 20_000) {
  for (const end = Date.now() + limit; Date.now() < end; await wait(50)) {
    const value = await check();
    if (value) return value;
  }
  throw new Error(`timed out: ${what}`);
}

/** Reads the material once and removes it, also when it cannot be used. */
async function takeMaterial(file) {
  const info = await stat(file);
  // Windows has no such mode. There the folder of the file has to be private.
  const shared = process.platform !== 'win32' && (info.uid !== process.getuid() || (info.mode & 0o077) !== 0);
  if (!info.isFile() || shared) {
    throw new Error('the key file must belong to this user with mode 0600');
  }
  const text = (await readFile(file, 'utf8')).trim();
  const handle = await open(file, 'r+');
  await handle.write(Buffer.alloc(info.size));
  await handle.sync();
  await handle.close();
  await unlink(file);
  return text;
}

/**
 * Serves the page and is also the browser's proxy, so that the network can go
 * away in every browser in the same way. It cannot read what it passes on.
 */
async function start() {
  const tunnels = new Set();
  let online = true;
  const server = http.createServer(async (request, response) => {
    const to = new URL(request.url, 'http://x');
    // Only a relay for tests has no TLS. All others come as a tunnel below.
    if (to.host !== 'x' && Number(to.port) !== server.address().port) {
      if (!online) return response.destroy();
      const passed = http.request(to, { method: request.method, headers: request.headers }, (answer) => {
        response.writeHead(answer.statusCode, answer.headers);
        answer.pipe(response);
      });
      passed.on('error', () => response.destroy());
      return request.pipe(passed);
    }
    const file = path.join(PAGE, path.normalize(to.pathname).replace(/\/$/, '/index.html'));
    try {
      response.writeHead(200, { 'content-type': TYPES[path.extname(file)] ?? 'application/octet-stream' }).end(await readFile(file));
    } catch {
      response.end();
    }
  });
  const tunnel = (near, hostname, port, opened) => {
    if (!online) return near.destroy();
    const far = net.connect(Number(port), hostname, () => {
      opened(far);
      near.pipe(far).pipe(near);
    });
    for (const socket of [near, far]) {
      socket.setNoDelay(true);
      tunnels.add(socket);
      socket.on('error', () => {});
      socket.on('close', () => { tunnels.delete(socket); near.destroy(); far.destroy(); });
    }
  };
  server.on('connect', (request, near) => {
    const { hostname, port } = new URL(`http://${request.url}`);
    tunnel(near, hostname, port || 443, () => near.write('HTTP/1.1 200 OK\r\n\r\n'));
  });
  // WebKit asks for sockets without TLS like this.
  server.on('upgrade', (request, near) => {
    const { hostname, port, pathname, search } = new URL(request.url);
    const headers = request.rawHeaders.map((text, i) => text + (i % 2 ? '\r\n' : ': ')).join('');
    tunnel(near, hostname, port || 80, (far) => far.write(`GET ${pathname}${search} HTTP/1.1\r\n${headers}\r\n`));
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  const channel = { chrome: 'chrome', edge: 'msedge' }[BROWSER];
  const browser = await playwright[channel ? 'chromium' : BROWSER].launch({
    headless: !process.env.WEB_HEADED, proxy: { server: `http://127.0.0.1:${port}`, bypass: '<-loopback>' }, ...(channel && { channel }),
  });
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 }, locale: 'en-US' });
  page.setDefaultTimeout(20_000);
  await page.goto(`http://127.0.0.1:${port}/`);
  await page.locator('#home').waitFor();
  return {
    browser, page,
    network(on) {
      online = on;
      if (!on) for (const socket of tunnels) socket.destroy();
    },
    async stop() { await browser.close(); server.closeAllConnections(); server.close(); },
  };
}

/** Counts pictures by the numbers that the Host gave them. */
const observe = (page) => page.evaluate(async () => {
  const main = document.querySelector('script[type=module]').src;
  const load = (name) => import(main.replace('main.js', name));
  const [{ RelayTransport }, { Desktop }] = await Promise.all([load('transport.js'), load('desktop.js')]);
  const seen = window.observed = { epochs: {}, health: [], requests: [], gaps: [], sound: { statuses: [], packets: 0 } };
  const now = () => Math.round(performance.now());
  const epoch = (id) => seen.epochs[id] ??= { from: now(), received: [], drawn: 0, keys: 0 };
  const { open } = RelayTransport.prototype;
  RelayTransport.prototype.open = async function (...options) {
    const link = await open.apply(this, options);
    const { listen, send } = link;
    seen.sound.offered = link.welcome.capabilities.audio_stream === true;
    link.listen = (on) => listen({
      ...on,
      video(frame) {
        const into = epoch(frame.epoch);
        into.received.push(frame.seq);
        into.keys += frame.key ? 1 : 0;
        into.to = now();
        on.video(frame);
      },
      gap(id, why) { seen.gaps.push({ at: now(), epoch: id, why }); on.gap(id, why); },
      audio(...packet) { seen.sound.packets++; on.audio(...packet); },
      message(message) {
        if (message.type === 'audio_stream_status') seen.sound.statuses.push([message.payload.state, message.payload.reason ?? null]);
        if (message.type === 'video_health') {
          const { epoch: id, latest, input_epoch, window: w } = message.payload;
          if (w) seen.health.push({ at: now(), rtt: Math.round(link.rtt() ?? 0), epoch: id, latest, input_epoch, window: w });
        }
        on.message(message);
      },
    });
    link.send = (type, payload) => {
      if (type === 'request_idr') seen.requests.push({ at: now(), ...payload });
      return send(type, payload);
    };
    return link;
  };
  const { shown } = Desktop.prototype;
  Desktop.prototype.shown = function (frame) { epoch(frame.epoch).drawn++; return shown.call(this, frame); };
});

/** Sums up per epoch. All times are from this browser's clock. */
const collect = (page) => page.evaluate(() => {
  const { epochs, health, requests, gaps, sound } = window.observed;
  const FIELDS = ['duration_ms', 'captured', 'encoded', 'sent', 'bytes', 'idrs', 'expired', 'skipped', 'hold_skips', 'pressure_skips',
    'capture_max_us', 'encode_max_us', 'queue_max_us', 'send_max_us', 'target_bps', 'encoder_bps', 'recovery_trigger'];
  return {
    epochs: Object.entries(epochs).map(([id, { from, to, received, drawn, keys }]) => {
      const steps = received.slice(1).map((seq, i) => (seq - received[i]) & 0xffff);
      return {
        epoch: Number(id), ms: to - from, first: received[0], last: received.at(-1), received: received.length, keys, drawn,
        not_received: steps.filter((s) => s < 0x8000).reduce((sum, s) => sum + s - 1, 0),
      };
    }),
    host: health.map(({ window: w, ...rest }) => ({ ...rest, ...Object.fromEntries(FIELDS.filter((f) => f in w).map((f) => [f, w[f]])) })),
    requests, gaps, sound,
  };
});

const quantile = (values, q) => values.toSorted((a, b) => a - b)[Math.floor((values.length - 1) * q)];
const spread = (values) => values.length
  ? { median: Math.round(quantile(values, 0.5)), p95: Math.round(quantile(values, 0.95)), min: Math.min(...values), count: values.length } : null;

async function confirmed(what) {
  console.error(`${what} is held${CONFIRM ? `, waiting for ${CONFIRM}` : ''}`);
  if (!CONFIRM) return wait(1500);
  await until('the confirmation from the Host', () => stat(CONFIRM).catch(() => null), 600_000);
  await unlink(CONFIRM);
}

async function run(file, seconds, report) {
  if (report) await mkdir(report, { recursive: true });
  const key = await takeMaterial(file);
  const { browser, page, network, stop } = await start();
  const result = { browser: BROWSER, version: browser.version() };
  const covered = async () => (await page.locator('#cover').innerText()).replace(/\s+/g, ' ').trim();
  const enter = async () => { await page.locator('#legacy').evaluate((node) => { node.open = true; }); await page.fill('#key', key); await page.click('#go'); };
  const live = async (limit) => {
    await until('the picture', async () => {
      // In one step, because the cover can go away at any moment.
      if (await page.evaluate(() => !document.getElementById('cover').hidden && document.getElementById('cover-spinner').hidden)) {
        throw new Error(await covered());
      }
      return page.locator('#stage.controlling').count();
    }, limit);
  };
  try {
    await observe(page);
    const began = Date.now();
    await enter();
    // Someone may have to allow it on the Host.
    await live(120_000);
    result.first_picture_ms = Date.now() - began;
    result.size = await page.evaluate(() => [picture.width, picture.height]);
    await page.click('#more');
    const rows = [];
    for (const end = Date.now() + seconds * 1000; Date.now() < end; await wait(1000)) {
      const cells = await page.evaluate(() => [...stats.querySelectorAll('dd')].map((d) => d.textContent));
      if (parseFloat(cells[1])) rows.push({ rtt: parseFloat(cells[1]), fps: parseFloat(cells[3]), mbps: parseFloat(cells[3].split('·')[1]) });
    }
    result.details = (await page.locator('#stats').innerText()).replace(/\s+/g, ' ');
    for (const name of ['rtt', 'fps', 'mbps']) result[name] = spread(rows.map((r) => r[name]));
    await page.click('#more');

    // The counter of the test pattern: which pictures arrive, and in order.
    result.pattern = await page.evaluate(async () => {
      const context = picture.getContext('2d');
      const read = () => {
        let value = 0;
        for (let bit = 0; bit < 16; bit++) {
          const x = Math.floor(((bit + 0.5) * picture.width) / 16);
          if (context.getImageData(x, Math.floor(picture.height / 24), 1, 1).data[1] > 128) value |= 1 << bit;
        }
        return value;
      };
      const seen = [read()];
      for (const end = performance.now() + 4000; performance.now() < end;) {
        await new Promise(requestAnimationFrame);
        const value = read();
        if (value !== seen.at(-1)) seen.push(value);
      }
      const steps = seen.slice(1).map((v, i) => (v - seen[i]) & 0xffff);
      return { changes: steps.length, backwards: steps.filter((s) => s > 0x7fff).length, largest_step: Math.max(0, ...steps.filter((s) => s <= 0x7fff)) };
    });

    // From a click here to its effect in the picture here.
    const box = await page.locator('#picture').boundingBox();
    await page.mouse.move(box.x + box.width * 0.6, box.y + box.height * 0.8);
    const trips = [];
    for (let i = 0; i < 20 && !(trips.length >= 3 && trips.every((ms) => ms === null)); i++) {
      const trip = page.evaluate(() => new Promise((resolve) => {
        const context = picture.getContext('2d');
        const at = [Math.floor(picture.width * 31 / 32), Math.floor(picture.height / 8), 1, 1];
        const lit = () => context.getImageData(...at).data[1] > 128;
        const before = lit();
        stage.addEventListener('pointerdown', () => {
          const start = performance.now();
          const look = () => {
            if (lit() !== before) resolve(performance.now() - start);
            else if (performance.now() - start > 2000) resolve(null);
            else requestAnimationFrame(look);
          };
          look();
        }, { once: true, capture: true });
      }));
      await wait(60);
      await page.mouse.down();
      await wait(30);
      await page.mouse.up();
      trips.push(await trip);
      await wait(100 + Math.random() * 100);
    }
    const good = trips.filter((ms) => ms !== null);
    result.click_to_picture_ms = { count: good.length, missed: trips.length - good.length,
      ...(good.length && { median: Math.round(quantile(good, 0.5)), p95: Math.round(quantile(good, 0.95)) }) };
    // The Host's log line shows both, and nothing may stay held.
    await page.keyboard.press('Shift+KeyB');
    await page.mouse.wheel(0, 200);
    await wait(700);
    if (report) await page.screenshot({ path: path.join(report, `${BROWSER}.png`) });

    await page.keyboard.down('KeyW');
    await confirmed('W');
    network(false);
    console.error('the network is gone');
    await wait(12_000);
    network(true);
    const back = Date.now();
    await live(60_000);
    result.back_after_ms = Date.now() - back;
    await page.keyboard.up('KeyW');
    await page.locator('#stage').focus();
    await page.keyboard.down('KeyE');
    await confirmed('E');
    await page.click('#leave');
    console.error('left with E held');
    await page.locator('#home').waitFor();
    await enter();
    await until('an answer to the used key', () => page.locator('#cover-spinner').isHidden(), 60_000);
    result.used_key = await covered();
  } catch (error) {
    result.error = error.message;
    process.exitCode = 1;
  } finally {
    result.pictures = await collect(page).catch(() => null);
    network(true);
    await page.locator('#leave').click({ timeout: 2000 }).catch(() => {});
    await wait(500);
    await stop();
  }
  const { pictures, ...summary } = result;
  console.log(JSON.stringify({ ...summary, epochs: pictures?.epochs, sound: pictures?.sound, requests: pictures?.requests.length, gaps: pictures?.gaps.length }, null, 2));
  if (report) await writeFile(path.join(report, `${BROWSER}.json`), JSON.stringify(result, null, 2));
}

const [file, seconds, report] = process.argv.slice(2);
if (file) await run(file, Number(seconds) || 15, report && path.resolve(report));
else {
  console.error('usage: live.mjs KEYFILE [SECONDS] [REPORT_DIR]');
  process.exitCode = 2;
}
