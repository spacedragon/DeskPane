// Tests the packaged page against a real Host that shows test-pattern.html.
//
//   node live.mjs pair FILE    pair with the material in FILE, then delete it
//   node live.mjs run [SECONDS] [REPORT_DIR]
//                              connect, measure, press keys, take a picture
//   node live.mjs clear        delete the temporary identity
//
// FILE holds what "Copy pairing info" gives, or a ticket and a code. It has to
// be readable by this user only. Its content is never printed. WEB_BROWSER is
// chrome, edge, webkit or firefox, WEB_PAGE is the unpacked package.
import { chmod, mkdir, open, readFile, rm, stat, unlink, writeFile } from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import * as playwright from 'playwright';

const BROWSER = process.env.WEB_BROWSER ?? 'chrome';
const PAGE = path.resolve(process.env.WEB_PAGE ?? '../../dist/DeskPane-Web');
const PROFILE = path.join(os.homedir(), '.cache', 'deskpane-web-live', BROWSER);
/** Storage belongs to the address, so this has to stay the same. */
const PORT = 8789;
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
    throw new Error('the pairing file must belong to this user with mode 0600');
  }
  const text = await readFile(file, 'utf8');
  const handle = await open(file, 'r+');
  await handle.write(Buffer.alloc(info.size));
  await handle.sync();
  await handle.close();
  await unlink(file);
  return text;
}

async function start() {
  const server = http.createServer(async (request, response) => {
    const file = path.join(PAGE, path.normalize(new URL(request.url, 'http://x').pathname).replace(/\/$/, '/index.html'));
    try {
      response.writeHead(200, { 'content-type': TYPES[path.extname(file)] ?? 'application/octet-stream' }).end(await readFile(file));
    } catch {
      response.end();
    }
  });
  await new Promise((resolve) => server.listen(PORT, '127.0.0.1', resolve));
  await mkdir(PROFILE, { recursive: true, mode: 0o700 });
  await chmod(PROFILE, 0o700);
  const channel = { chrome: 'chrome', edge: 'msedge' }[BROWSER];
  const context = await playwright[channel ? 'chromium' : BROWSER].launchPersistentContext(PROFILE, {
    headless: !process.env.WEB_HEADED, viewport: { width: 1440, height: 900 }, locale: 'en-US',
    ...(channel && { channel }),
  });
  const page = context.pages()[0] ?? await context.newPage();
  page.setDefaultTimeout(20_000);
  await page.goto(`http://127.0.0.1:${PORT}/`);
  await page.locator('#home').waitFor();
  return { page, stop: async () => { await context.close(); server.closeAllConnections(); server.close(); } };
}

const quantile = (values, q) => values.toSorted((a, b) => a - b)[Math.floor((values.length - 1) * q)];

async function pair(file) {
  const text = await takeMaterial(file);
  const { page, stop } = await start();
  try {
    await page.fill('#ticket', text);
    const lines = text.trim().split(/\s+/);
    const code = lines.find((part) => /^\d{6}$/.test(part));
    // A ticket and a code without the rest of the pairing info.
    if (!text.includes('SHA256')) {
      await page.fill('#ticket', lines.find((part) => !/^\d{6}$/.test(part)));
      await page.fill('#code', code ?? '');
    }
    await page.fill('#name', `DeskPane web test (${BROWSER})`);
    await page.click('#pair-go');
    await page.locator('#pair-status.good, #pair-status.bad').first().waitFor();
    const paired = await page.locator('#hosts li').count() > 0;
    console.log(JSON.stringify({ paired, status: await page.locator('#pair-status').textContent(), device: await page.inputValue('#device-id') }));
    if (!paired) process.exitCode = 1;
  } finally {
    await stop();
  }
}

async function run(seconds, report) {
  const { page, stop } = await start();
  const result = { browser: BROWSER, version: page.context().browser()?.version() };
  try {
    const began = Date.now();
    await page.locator('#hosts .primary').first().click();
    // Someone may have to allow it on the Host.
    await until('the picture', async () => {
      if (await page.locator('#cover-spinner').isHidden() && await page.locator('#cover').isVisible()) {
        throw new Error((await page.locator('#cover').innerText()).replace(/\s+/g, ' '));
      }
      return page.locator('#picture.live').count();
    }, 120_000);
    result.first_picture_ms = Date.now() - began;
    await until('control', () => page.locator('#stage.controlling').count());
    result.size = await page.evaluate(() => [picture.width, picture.height]);
    await page.click('#more');
    const stats = [];
    for (const end = Date.now() + seconds * 1000; Date.now() < end; await wait(1000)) {
      const [rtt, rate] = await page.evaluate(() => [...stats.querySelectorAll('dd')].map((d) => d.textContent)).then((d) => [d[1], d[3]]);
      if (parseFloat(rtt)) stats.push({ rtt: parseFloat(rtt), fps: parseFloat(rate), mbps: parseFloat(rate.split('·')[1]) });
    }
    result.details = (await page.locator('#stats').innerText()).replace(/\s+/g, ' ');
    for (const key of ['rtt', 'fps', 'mbps']) {
      const values = stats.map((s) => s[key]);
      result[key] = { median: quantile(values, 0.5), p95: quantile(values, 0.95), min: Math.min(...values) };
    }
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
    if (report) {
      await mkdir(report, { recursive: true });
      await page.screenshot({ path: path.join(report, `${BROWSER}.png`) });
    }
    await page.keyboard.down('KeyW');
    await wait(200);
  } catch (error) {
    result.error = error.message;
    process.exitCode = 1;
  } finally {
    // With W still held, so that the Host has something to release.
    await page.locator('#leave').click({ timeout: 2000 }).catch(() => {});
    await wait(500);
    await stop();
  }
  console.log(JSON.stringify(result, null, 2));
  if (report) await writeFile(path.join(report, `${BROWSER}.json`), JSON.stringify(result, null, 2));
}

const [command, ...args] = process.argv.slice(2);
if (command === 'pair' && args[0]) await pair(args[0]);
else if (command === 'run') await run(Number(args[0]) || 15, args[1] && path.resolve(args[1]));
else if (command === 'clear') await rm(PROFILE, { recursive: true, force: true });
else {
  console.error('usage: live.mjs pair FILE | run [SECONDS] [REPORT_DIR] | clear');
  process.exitCode = 2;
}
