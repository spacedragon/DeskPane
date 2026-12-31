import assert from 'node:assert/strict';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, test } from 'node:test';
import { acknowledge, barcode, BROWSER, firstPicture, launch, serve, startHost, until, watch } from './fixture.mjs';

const browser = await launch();
after(() => browser.close());
const number = '482913053';
const storage = 'deskpane.visits.v1';
const records = (page) => page.evaluate((key) => JSON.parse(sessionStorage.getItem(key) ?? '[]'), storage);
const live = (page) => page.locator('#picture.live').waitFor();
const home = (page) => page.locator('#home').waitFor();
const problem = (page, text) => page.locator('#problem').filter({ hasText: text }).waitFor();

async function setup(t, { paired = false, start = true, second, persistent = false } = {}) {
  const host = await startHost({ paired });
  await host('fixture');
  let record = await host('record');
  const lookups = [];
  const site = await serve(host.relay, (req, res) => {
    lookups.push({ path: req.url, referrer: req.headers.referer });
    res.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify(record));
  }, second ? [second.relay] : []);
  const profile = persistent ? await mkdtemp(join(tmpdir(), 'deskpane-test-profile-')) : null;
  let context;
  t.after(async () => {
    await context?.close();
    if (profile) await rm(profile, { force: true, recursive: true });
    site.stop();
    await host.stop();
  });
  async function startBrowser() {
    context = profile ? await launch({ profile, locale: 'en-US' }) : await browser.newContext({ locale: 'en-US' });
    // The signed directory protocol requires HTTPS. Substitute only the
    // loopback relay's socket transport after the signature has been checked.
    for (const relayHost of [host, second].filter(Boolean)) await context.addInitScript((relay) => {
      const local = (url) => String(url).replace('wss://' + relay, 'ws://' + relay)
        .replace('https://' + relay, 'http://' + relay);
      window.WebSocket = class extends WebSocket {
        constructor(url, ...args) { super(local(url), ...args); }
      };
      const fetch = window.fetch;
      window.fetch = (url, options) => fetch(url instanceof Request ? new Request(local(url.url), url) : local(url), options);
    }, relayHost.relay);
    const page = await context.newPage();
    page.setDefaultTimeout(18_000);
    return page;
  }
  const page = await startBrowser();
  const seen = watch(page);
  if (start) {
    await page.goto(site.url);
    await home(page);
  }
  return { page, context, host, site, seen, lookups, startBrowser, route: (next) => { record = next; } };
}

async function enter(page, code, id = number) {
  await page.fill('#number', id);
  await page.fill('#code', code.toLowerCase());
  await page.click('#submit');
}

test('a temporary visit survives reload and disconnect, and ends without opening a desktop', async (t) => {
  const { page, host, lookups, seen } = await setup(t);
  const code = await host('code');
  await enter(page, code, '482 913-053');
  await live(page);
  const [visit] = await records(page);
  assert.ok(visit.token && visit.secret && visit.name === 'Test Host' && !visit.pending);
  assert.deepEqual(lookups, [{ path: '/v1/numbers/' + number, referrer: undefined }]);
  const stored = await page.evaluate(async () => {
    if ((await indexedDB.databases?.() ?? []).length) throw Error('unexpected database');
    return JSON.stringify(localStorage) + document.cookie + document.documentElement.outerHTML;
  });
  for (const value of [visit.token, visit.secret, code, code.toLowerCase()]) {
    assert.ok(![...seen, stored, await host('saved')].some((line) => line.includes(value)));
  }
  assert.ok(!JSON.stringify(visit).includes(code));
  await page.reload();
  await live(page);
  assert.ok((await records(page))[0].id === visit.id);
  await page.click('#leave');
  await page.locator('#resume').waitFor();
  await until('free desktop', async () => !await host('active'));
  await page.click('#resume');
  await live(page);
  await page.click('#leave');
  await page.click('#end');
  await page.locator('#return').waitFor({ state: 'hidden' });
  await until('Host forgot guest', async () => !(await host('sessions')).length);
  assert.equal((await records(page)).length, 0);
  assert.equal(lookups.length, 1);
});

test('a copied tab discards its credentials without touching the live relay', async (t) => {
  const { host, page, seen } = await setup(t);
  await enter(page, await host('code'));
  await live(page);
  await page.context().addInitScript(() => {
    window.socketCount = 0;
    window.WebSocket = class extends WebSocket {
      constructor(...args) { super(...args); window.socketCount++; }
    };
  });
  const sockets = () => seen.filter((event) => event.startsWith('socket ')).length;
  const before = sockets();
  const popup = page.waitForEvent('popup');
  await page.evaluate(() => { window.open(location.href); });
  const copy = await popup;
  await problem(copy, /another tab/);
  assert.equal((await records(copy)).length, 0);
  assert.equal(await copy.evaluate(() => window.socketCount), 0);
  assert.equal(sockets(), before);
  assert.ok(await host('active'));
  await copy.close();
  await live(page);
});

for (const fault of ['finish', 'result']) {
  test('retry after a lost ' + fault + ' uses only its stored attempt', async (t) => {
    const { page, host, lookups } = await setup(t);
    const code = await host('code');
    await host('fixture', fault);
    await enter(page, code);
    await page.locator('#recover').waitFor();
    const [pending] = await records(page);
    assert.ok(pending.pending && pending.secret && pending.attempt && !('token' in pending) && !('name' in pending));
    assert.ok(!JSON.stringify(pending).includes(code));
    assert.equal((await host('sessions')).length, fault === 'result' ? 1 : 0);
    await page.reload();
    await page.locator('#recover').waitFor();
    assert.ok(!(await host('active')));
    assert.equal(await page.inputValue('#code'), '');
    if (fault === 'result') {
      await enter(page, code);
      await problem(page, /Retry last connection/);
      const entries = await records(page);
      assert.ok(entries.length === 1 && entries[0].id === pending.id);
    }
    const next = await host('code');
    await page.click('#recover');
    if (fault === 'result') {
      await page.fill('#code', next);
      await page.click('#submit');
      await problem(page, /previous code/);
      assert.ok((await records(page))[0].id === pending.id);
      assert.deepEqual(await host('fixture'), [0, 0]);
    }
    await page.fill('#code', code);
    await page.click('#submit');
    if (fault === 'result') {
      await live(page);
      const [confirmed] = await records(page);
      assert.ok(confirmed.token && confirmed.name === 'Test Host' && !confirmed.pending);
      assert.ok(confirmed.attempt === pending.attempt && confirmed.secret === pending.secret);
      assert.equal((await host('sessions')).length, 1);
    } else {
      await problem(page, /cannot be recovered/);
      assert.equal((await records(page)).length, 0);
      assert.equal(lookups.length, 1);
      await enter(page, next);
      await live(page);
      const [fresh] = await records(page);
      assert.ok(fresh.id !== pending.id && fresh.attempt !== pending.attempt);
    }
  });

  test('fresh temporary code beside an unconfirmed ' + fault + ' uses a new identity', async (t) => {
    const { page, host } = await setup(t);
    await host('fixture', fault);
    await enter(page, await host('code'));
    await page.locator('#recover').waitFor();
    const [pending] = await records(page);
    const next = await host('code');
    await page.evaluate((key) => {
      const save = Storage.prototype.setItem;
      Storage.prototype.setItem = function (name, value) {
        if (name === key && JSON.parse(value).length === 2) window.both ||= JSON.parse(value).every((v) => v.pending);
        return save.call(this, name, value);
      };
    }, storage);
    await enter(page, next);
    await live(page);
    const entries = await records(page);
    assert.ok(await page.evaluate(() => window.both));
    assert.equal(entries.length, 2);
    assert.ok(entries[1].pending && entries[1].attempt === pending.attempt);
    assert.ok(entries[0].secret !== pending.secret && entries[0].attempt !== pending.attempt);
    assert.equal((await host('sessions')).length, fault === 'result' ? 2 : 1);
  });
}

test('check digits, refusal before proof, wrong code, paired and temporary storage failures', async (t) => {
  const { page, host, lookups } = await setup(t);
  const code = await host('code', 'long');
  await enter(page, '123456');
  await problem(page, /six letters and digits/);
  assert.equal(lookups.length, 0);
  await enter(page, code, '482913057');
  await problem(page, /nine digits/);
  assert.equal(lookups.length, 0);
  await enter(page, code, '100000006');
  await problem(page, /current short number/);
  await enter(page, code, '100000006');
  await problem(page, /current short number/);
  assert.equal(lookups.length, 2);
  assert.deepEqual(await host('fixture'), [0, 0]);
  await enter(page, code === 'ABC-123' ? 'CDE123' : 'ABC123');
  await problem(page, /incorrect/);
  await page.evaluate(() => { IDBObjectStore.prototype.put = () => { throw Error(); }; });
  await enter(page, code);
  await problem(page, /Browser pairing/);
  assert.equal(lookups.length, 3);
  assert.deepEqual(await host('fixture'), [2, 2]);
  assert.equal((await records(page)).length, 0);
  assert.equal(JSON.parse(await host('saved')).paired_clients.length, 0);
  const temp = await host('code');
  await page.evaluate(() => { Storage.prototype.setItem = () => { throw Error(); }; });
  await enter(page, temp);
  await problem(page, /Allow site storage/);
  assert.deepEqual(await host('fixture'), [1, 1]);
  assert.equal((await host('sessions')).length, 0);
});

const direct = ['chrome', 'chromium'].includes(BROWSER);
test(`a paired app takes over a ${direct ? 'WebRTC' : 'live'} desktop and the guest waits for a click`, async (t) => {
  const { page, host } = await setup(t, { paired: true });
  await enter(page, await host('code'));
  await live(page);
  await page.click('#more');
  await page.locator('#stats').filter({ hasText: direct ? /Direct · LAN/ : /Encrypted relay|Direct ·/ }).waitFor();
  await page.click('#more');
  await page.locator('#stage.controlling').waitFor();
  await page.focus('#stage');
  await page.keyboard.down('KeyW');
  await until('held key', async () => (await host('inputs')).join().includes('KeyW, pressed: true'));
  await page.mouse.move(330, 300);
  await page.mouse.down();
  await page.mouse.move(470, 400, { steps: 10 });
  let events = '';
  await until('drag', async () => {
    events += (await host('inputs')).join();
    return /Left, pressed: true.*MouseMove/.test(events);
  });
  assert.equal(await host('take'), true);
  await page.locator('#reason').filter({ hasText: /took over/ }).waitFor();
  await until('release on takeover', async () => {
    events += (await host('inputs')).join();
    return events.includes('KeyW, pressed: false') && events.includes('Left, pressed: false');
  });
  await page.mouse.up();
  await page.keyboard.up('KeyW');
  const [visit] = await records(page);
  await page.reload();
  await page.locator('#resume').waitFor();
  await page.click('#resume');
  await page.locator('#reason').filter({ hasText: /Another device/ }).waitFor();
  assert.equal((await records(page))[0].until, visit.until);
  await host('release');
  await until('paired app left', async () => !await host('active'));
  await page.evaluate(() => window.dispatchEvent(new Event('online')));
  await page.click('#resume');
  await live(page);
  await page.locator('#stage.controlling').waitFor();
  assert.equal((await records(page))[0].until, null);
  await page.click('#more');
  await page.click('#end-live');
  await until('visitor ended', async () => !(await host('sessions')).length);
});

for (const missing of [false, true]) {
  test('empty cache with ' + (missing ? 'missing' : 'delayed') + ' link script', async (t) => {
    const { host, site, page, lookups } = await setup(t, { start: false });
    const code = await host('code');
    const fragment = '#id=' + number + '&key=' + code.replace('-', '');
    const requests = [];
    page.on('request', (req) => requests.push(req));
    await page.addInitScript(() => {
      window.early = [];
      const fetch = window.fetch;
      window.fetch = (...args) => {
        if (location.hash) window.early.push('fetch');
        return fetch(...args);
      };
      for (const key of ['WebSocket', 'RTCPeerConnection']) {
        window[key] = class extends window[key] {
          constructor(...args) {
            if (location.hash) window.early.push(key);
            super(...args);
          }
        };
      }
    });
    const held = Promise.withResolvers();
    await page.route('**/js/link.js', (route) => held.resolve(route));
    const loaded = page.goto(site.url + fragment);
    const route = await held.promise;
    assert.ok(requests.every((req) => req.url().startsWith(site.url) && !req.url().includes('.wasm')));
    if (missing) await route.abort();
    else await route.continue();
    await loaded;
    assert.ok(page.url() === site.url);
    if (missing) {
      await page.locator('#notice-text').filter({ hasText: /Open the link again/ }).waitFor();
      assert.ok(requests.every((request) => !request.url().endsWith('.wasm')));
    } else {
      await home(page);
      assert.ok(await page.inputValue('#code') === code);
      assert.equal(await page.inputValue('#number'), '482 913 053');
      await page.evaluate(() => { location.hash = 'id=invalid&key=invalid'; });
      await problem(page, /invalid/);
      assert.ok(page.url() === site.url && !await page.inputValue('#code'));
      await page.evaluate((fragment) => { location.hash = fragment; }, fragment);
      await page.waitForFunction(() => !location.hash && !!document.getElementById('code').value);
    }
    assert.deepEqual(await page.evaluate(() => window.early), []);
    assert.equal(lookups.length, 0);
    assert.deepEqual(await host('fixture'), [0, 0]);
    assert.ok(requests.every((req) => req.url().startsWith(site.url) && !req.headers().referer
      && !req.url().includes(number) && !req.url().includes(code.replace('-', ''))));
    if (!missing) {
      await page.click('#submit');
      await live(page);
    }
  });
}

test('a missed takeover reason is recovered by automatic Hello, never by claiming the desktop', async (t) => {
  const { page, host } = await setup(t, { paired: true });
  await page.evaluate(async () => {
    const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
    const { open } = RelayTransport.prototype;
    window.attempts = [];
    RelayTransport.prototype.open = async function (options) {
      window.attempts.push(options.automatic);
      const link = await open.call(this, options);
      const { listen } = link;
      link.listen = (on) => listen({ ...on, closed: () => on.closed(false) });
      return link;
    };
  });
  await enter(page, await host('code'));
  await live(page);
  assert.equal(await host('take'), true);
  await page.locator('#reason').filter({ hasText: /took over/ }).waitFor();
  assert.deepEqual(await page.evaluate(() => window.attempts), [false, true]);
  const [entry] = await records(page);
  await host('release');
  await until('app release', async () => !await host('active'));
  await page.clock.setFixedTime(new Date(entry.until + 1000));
  await problem(page, /time has passed/);
  assert.deepEqual(await page.evaluate(() => window.attempts), [false, true]);
  assert.equal((await records(page)).length, 0);
});

test('a real occupied desktop stops automatic recovery after twelve seconds and waits for a click', async (t) => {
  const { page, host } = await setup(t, { paired: true });
  await page.evaluate(async () => {
    const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
    const { open } = RelayTransport.prototype;
    const { retryClock } = await import(new URL('./reconnect.js', document.querySelector('script[src$="main.js"]').src));
    const resume = new Promise((go) => { window.resumeNetwork = go; });
    window.retries = [];
    RelayTransport.prototype.open = async function (options) {
      if (window.cutNetwork) {
        await resume;
        window.retries.push({ automatic: options.automatic, at: performance.now() });
        if (window.retries.length === 2) throw { kind: 'client', code: 'connection_lost' };
        if (window.retries.length === 4) return new Promise(() => {});
      }
      try {
        const link = await open.call(this, options);
        const { listen } = link;
        link.listen = (on) => {
          window.cutNetwork = () => on.closed(false);
          return listen(on);
        };
        return link;
      } catch (error) {
        if (error.code === 'session_busy' && !window.firstBusy) {
          window.firstBusy = performance.now();
          window.now = window.firstBusy;
          retryClock.now = () => window.now;
          retryClock.cancel = (id) => { if (id) window[id] = null; };
          retryClock.schedule = (fn, ms) => {
            const id = ms === 12_000 ? 'deadline' : 'retry';
            if (id === 'deadline') window.due = window.now + ms;
            window[id] = fn;
            return id;
          };
        }
        throw error;
      }
    };
  });
  await enter(page, await host('code'));
  await live(page);
  await page.evaluate(() => window.cutNetwork());
  await until('guest disconnected', async () => !await host('active'));
  assert.equal(await host('take'), true);
  await page.evaluate(() => window.resumeNetwork());
  await page.waitForFunction(() => window.deadline && window.retry);
  await page.evaluate(async () => {
    window.hide = (hidden) => {
      Object.defineProperty(document, 'hidden', { value: hidden, configurable: true });
      document.dispatchEvent(new Event('visibilitychange'));
      window.dispatchEvent(new Event('online'));
    };
    window.now += 1000;
    window.retry();
    await Promise.resolve();
    await Promise.resolve();
    window.hide(true);
    window.now += 6000;
    window.retry();
  });
  assert.equal(await page.evaluate(() => window.retries.length), 2);
  await page.evaluate(() => {
    Object.defineProperty(document, 'hidden', { value: false });
    window.retry = null;
    document.dispatchEvent(new Event('visibilitychange'));
  });
  await page.waitForFunction(() => !!window.retry);
  await page.evaluate(() => {
    window.now += 1000;
    window.retry();
  });
  await page.waitForFunction(() => window.retries.length === 4);
  await page.evaluate(() => {
    document.dispatchEvent(new Event('visibilitychange'));
    window.dispatchEvent(new Event('online'));
  });
  assert.equal(await page.evaluate(() => window.retries.length), 4);
  await page.evaluate(() => { window.now = window.due; window.deadline(); });
  await page.locator('#reason').filter({ hasText: /Another device/ }).waitFor();
  const { elapsed, attempts } = await page.evaluate(() => ({
    elapsed: window.now - window.firstBusy, attempts: window.retries,
  }));
  assert.equal(elapsed, 12_000);
  assert.equal(attempts.length, 4);
  assert.ok(attempts.every((attempt) => attempt.automatic));
  await host('release');
  await until('paired device disconnected', async () => !await host('active'));
  await page.evaluate(() => window.dispatchEvent(new Event('online')));
  assert.equal(await page.evaluate(() => window.retries.length), attempts.length);
  await page.reload();
  await page.locator('#resume').waitFor();
  assert.ok(!await host('active'));
  await page.click('#resume');
  await live(page);
});

test('ending while a manual reconnect is pending still removes the guest from the Host', async (t) => {
  const { page, host } = await setup(t);
  await enter(page, await host('code'));
  await live(page);
  await page.click('#leave');
  await until('free desktop', async () => !await host('active'));
  await page.evaluate(async () => {
    const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
    RelayTransport.prototype.open = () => new Promise(() => {});
  });
  await page.click('#resume');
  await page.click('#more');
  await page.click('#end-live');
  await home(page);
  await until('disconnected guest ended', async () => !(await host('sessions')).length);
  await page.locator('#return').waitFor({ state: 'hidden' });
  assert.equal((await records(page)).length, 0);
});

test('the fifth guest is refused when four other tabs hold visits', async (t) => {
  const { page, host, context, site } = await setup(t);
  for (let i = 0; i < 4; i++) {
    const other = await context.newPage();
    await other.goto(site.url);
    await home(other);
    await enter(other, await host('code'));
    await live(other);
    await other.click('#leave');
    await until('free desktop', async () => !await host('active'));
  }
  await page.bringToFront();
  await enter(page, await host('code'));
  await problem(page, /guest list is full/);
  assert.equal((await host('sessions')).length, 4);
});

test('a replacement ends only the earlier confirmed visit to this Host', async (t) => {
  const second = await startHost();
  t.after(() => second.stop());
  await second('fixture');
  const { page, host, route } = await setup(t, { second });
  const visit = async (target) => {
    await enter(page, await target('code'));
    await live(page);
    await page.click('#leave');
    await until('free desktop', async () => !await target('active'));
  };
  await visit(host);
  const [first] = await records(page);
  await visit(host);
  await until('previous guest removed', async () => (await host('sessions')).length === 1);
  const entries = await records(page);
  assert.equal(entries.length, 1);
  assert.ok(entries[0].id !== first.id);
  route(await second('record'));
  await page.reload();
  await home(page);
  await visit(second);
  assert.equal(await page.locator('#visit-choice option').count(), 2);
  await page.selectOption('#visit-choice', { index: 1 });
  await page.click('#resume');
  await live(page);
  assert.ok(await host('active') && !await second('active'));
  await page.click('#leave');
  await page.click('#end');
  await until('only chosen visit ended', async () => (await host('sessions')).length === 0);
  assert.equal((await second('sessions')).length, 1);
  assert.equal((await records(page)).length, 1);
});

test('sharing permission can be granted later, while explicit revocation removes the visit', async (t) => {
  const { page, host } = await setup(t);
  await enter(page, await host('code'));
  await live(page);
  await page.click('#leave');
  await until('free desktop', async () => !await host('active'));
  await page.evaluate(async () => {
    const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
    const { open } = RelayTransport.prototype;
    RelayTransport.prototype.open = function (options) {
      if (window.refusal) throw { kind: 'host', code: 'unauthorized', message: window.refusal };
      return open.call(this, options);
    };
    window.refusal = 'deskpane:sharing_required';
  });
  await page.click('#resume');
  await problem(page, /Allow sharing/);
  assert.equal((await records(page)).length, 1);
  await page.evaluate(() => { window.refusal = ''; });
  await page.click('#resume');
  await live(page);
  await page.click('#leave');
  await page.evaluate(() => { window.refusal = 'deskpane:revoked'; });
  await page.click('#resume');
  await problem(page, /no longer allows/);
  assert.equal((await records(page)).length, 0);
});

test('a reload that times out waiting for its lock keeps the visit without opening a socket', async (t) => {
  const { page, host, context, site } = await setup(t);
  await enter(page, await host('code'));
  await live(page);
  const [entry] = await records(page);
  const other = await context.newPage();
  await other.goto(site.url);
  await home(other);
  await other.evaluate(async () => {
    const { held } = await navigator.locks.query();
    const { name } = held.find((lock) => lock.name.startsWith('deskpane-visit-'));
    navigator.locks.request(name, () => new Promise(() => {}));
  });
  await page.bringToFront();
  const sockets = [];
  page.on('websocket', () => sockets.push(true));
  await page.reload();
  await problem(page, /previous page is still closing/);
  assert.ok((await records(page))[0].id === entry.id);
  assert.equal(sockets.length, 0);
  await other.close();
  await page.reload();
  await live(page);
});

test('a saved replacement removes a locked confirmation without using its identity', async (t) => {
  const { page, host, context, site } = await setup(t);
  await enter(page, await host('code'));
  await live(page);
  const [first] = await records(page);
  await page.click('#leave');
  await until('free desktop', async () => !await host('active'));
  const other = await context.newPage();
  await other.goto(site.url);
  await home(other);
  await other.evaluate(async () => {
    const { held } = await navigator.locks.query();
    const { name } = held.find((lock) => lock.name.startsWith('deskpane-visit-'));
    navigator.locks.request(name, () => new Promise(() => {}));
  });
  await page.bringToFront();
  await page.reload();
  await problem(page, /previous page is still closing/);
  await page.evaluate(async (key) => {
    const { Client } = await import(new URL('./wasm/deskpane_web.js', document.querySelector('script[src$="main.js"]').src));
    Client.prototype.end_visit = () => { window.ended = true; };
    const save = Storage.prototype.setItem;
    Storage.prototype.setItem = function (name, value) {
      if (name === key && JSON.parse(value)[0].token) {
        Storage.prototype.setItem = save;
        throw Error();
      }
      return save.call(this, name, value);
    };
  }, storage);
  const code = await host('code');
  await enter(page, code);
  await problem(page, /Allow site storage/);
  const [pending, retained] = await records(page);
  assert.ok(pending.pending && retained.id === first.id);
  await page.click('#recover');
  await page.fill('#code', code);
  await page.click('#submit');
  await live(page);
  assert.ok(!await page.evaluate(() => window.ended));
  assert.equal((await records(page)).length, 1);
  await other.close();
  await page.reload();
  await live(page);
  const entries = await records(page);
  assert.ok(entries.length === 1 && entries[0].id === pending.id);
});

for (const retry of [false, true]) {
  test('a failed visit write at ' + (retry ? 'reconnect' : 'first Welcome') + ' restores the form', async (t) => {
    const { page, host } = await setup(t);
    await page.evaluate(async ({ key, retry }) => {
      const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
      const { open } = RelayTransport.prototype;
      RelayTransport.prototype.open = async function (options) {
        const link = await open.call(this, options);
        if (retry === options.automatic) {
          RelayTransport.prototype.open = open;
          const save = Storage.prototype.setItem;
          Storage.prototype.setItem = function (name, value) {
            if (name === key) { Storage.prototype.setItem = save; throw Error(); }
            return save.call(this, name, value);
          };
        }
        const { listen } = link;
        link.listen = (on) => { window.drop = () => on.closed(false); return listen(on); };
        return link;
      };
    }, { key: storage, retry });
    await enter(page, await host('code'));
    if (retry) {
      await live(page);
      await page.evaluate(() => window.drop());
    }
    await problem(page, /Allow site storage/);
    await until('link closed after write failure', async () => !await host('active'));
    assert.ok(await page.locator('#submit').isEnabled());
    await page.click('#resume');
    await live(page);
  });
}

for (const stage of ['lookup', 'exchange']) {
  test('a new link supersedes a pending ' + stage + ' without losing its form', async (t) => {
    const { page, host } = await setup(t);
    await page.evaluate(async (stage) => {
      const url = (path) => new URL(path, document.querySelector('script[src$="main.js"]').src);
      const { Directory } = await import(url('./directory.js'));
      const { Client, short_number } = await import(url('./wasm/deskpane_web.js'));
      const type = stage === 'lookup' ? Directory : Client;
      const original = type.prototype[stage];
      type.prototype[stage] = async function (...args) {
        const result = await original.apply(this, args);
        await new Promise((go) => { window.complete = go; });
        return result;
      };
      for (let i = 0; i < 10; i++) {
        try { window.otherNumber = short_number('48291306' + i); break; } catch {}
      }
    }, stage);
    await enter(page, await host('code'));
    await page.waitForFunction(() => !!window.complete);
    await page.evaluate(() => { location.hash = 'id=' + window.otherNumber + '&key=ABCDEF'; });
    await page.waitForFunction(() => !location.hash && document.getElementById('code').value);
    await page.evaluate(() => window.complete());
    await page.waitForFunction(() => !document.getElementById('submit').disabled);
    assert.ok(await page.evaluate(() => document.getElementById('number').value.replaceAll(' ', '') === window.otherNumber
      && document.getElementById('code').value.replace('-', '') === 'ABCDEF'));
    assert.equal((await records(page)).length, stage === 'lookup' ? 0 : 1);
    assert.ok(!await host('active'));
  });
}

test('the verified purpose reaches storage and an asynchronous failure stops the final proof', async (t) => {
  const { page, host } = await setup(t);
  await page.evaluate(async () => {
    const { Client } = await import(new URL('./wasm/deskpane_web.js', document.querySelector('script[src$="main.js"]').src));
    const { exchange } = Client.prototype;
    Client.prototype.exchange = function (number, code, attempt, save) {
      return exchange.call(this, number, code, attempt, async (...args) => {
        window.purpose = args[2];
        await new Promise((resolve) => { window.finishSave = resolve; });
        if (window.rejectSave) throw Error();
        return save(...args);
      });
    };
    window.rejectSave = true;
  });
  const code = await host('code');
  await enter(page, code);
  await page.waitForFunction(() => window.purpose === 'temporary');
  await page.evaluate(() => window.finishSave());
  await problem(page, /Allow site storage/);
  assert.equal((await host('sessions')).length, 0);
  assert.equal((await records(page)).length, 0);
  await page.evaluate(() => { window.finishSave = null; window.rejectSave = false; });
  await enter(page, code);
  await page.waitForFunction(() => !!window.finishSave);
  await page.evaluate(() => window.finishSave());
  await live(page);
});

test('a hidden tab resumes after skipping a busy retry and gets a new gap after a hidden Welcome', async (t) => {
  const { page, host } = await setup(t);
  await page.evaluate(async () => {
    const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
    const { open } = RelayTransport.prototype;
    const later = window.setTimeout;
    window.setTimeout = (fn, ms, ...args) => {
      if (!window.expectSkip || ms !== 1000) return later(fn, ms, ...args);
      window.expectSkip = false;
      return later(() => { fn(...args); window.skipped = true; }, ms);
    };
    window.hide = (hidden) => {
      Object.defineProperty(document, 'hidden', { value: hidden, configurable: true });
      document.dispatchEvent(new Event('visibilitychange'));
    };
    window.welcomes = 0;
    RelayTransport.prototype.open = async function (options) {
      if (window.skipped) {
        window.resumes++;
        if (window.resumes === 1) await new Promise((go) => { window.continueHello = go; });
      }
      if (window.refuseOnce) {
        window.refuseOnce = false;
        window.hide(true);
        window.expectSkip = true;
        throw { kind: 'host', code: 'session_busy' };
      }
      const link = await open.call(this, options);
      const { listen } = link;
      link.listen = (on) => {
        window.cut = () => on.closed(false);
        window.welcomes++;
        return listen(on);
      };
      return link;
    };
  });
  await enter(page, await host('code'));
  await live(page);
  await page.evaluate(() => { window.refuseOnce = true; window.cut(); });
  await page.waitForFunction(() => window.skipped);
  await until('old connection released', async () => !await host('active'));
  await page.evaluate(() => { window.resumes = 0; window.hide(false); });
  await page.waitForFunction(() => !!window.continueHello);
  await page.evaluate(() => {
    document.dispatchEvent(new Event('visibilitychange'));
    window.dispatchEvent(new Event('online'));
    window.continueHello();
  });
  await page.waitForFunction(() => window.welcomes === 2);
  assert.equal(await page.evaluate(() => window.resumes), 1);
  await page.locator('#cover').waitFor({ state: 'hidden' });

  // The next successful Hello is in the background and has no first frame.
  await page.evaluate(() => { window.cut(); });
  await until('first background loss', async () => !await host('active'));
  await page.evaluate(() => { window.dispatchEvent(new Event('online')); window.hide(true); });
  await page.waitForFunction(() => window.welcomes === 3);
  await page.evaluate(() => {
    const now = performance.now.bind(performance);
    const wall = Date.now;
    let offset = 200_000;
    performance.now = () => now() + offset;
    Date.now = () => wall() + offset;
    window.cut();
    offset += 110_000;
  });
  await until('second background loss', async () => !await host('active'));
  await page.evaluate(() => window.hide(false));
  await page.waitForFunction(() => window.welcomes === 4);
  await page.locator('#cover').waitFor({ state: 'hidden' });
  assert.equal((await records(page)).length, 1);
});

test('blocked history updates stop startup with localized guidance before loading the client', async (t) => {
  const { page, site, lookups } = await setup(t, { start: false });
  let wasm = false;
  page.on('request', (req) => { if (req.url().endsWith('.wasm')) wasm = true; });
  await page.addInitScript(() => {
    history.replaceState = () => { throw new DOMException('Blocked', 'SecurityError'); };
  });
  await page.goto(site.url + '#invalid');
  await page.locator('#notice-text').filter({ hasText: /Open the link again/ }).waitFor();
  assert.ok(!wasm && !lookups.length);
});

for (const replace of [false, true]) {
  for (const fail of [false, true]) {
    test(`${replace ? 'replacement' : 'ending'} holds the old visit lock until notification ${fail ? 'fails' : 'succeeds'}`, async (t) => {
      const { page, host } = await setup(t);
      await acknowledge(page);
      await enter(page, await host('code'));
      await firstPicture(page);
      await page.click('#leave');
      await until('old desktop released', async () => !await host('active'));
      const start = await delayedTab(page);
      await page.evaluate(async () => {
        const { Client } = await import(new URL('./wasm/deskpane_web.js', document.querySelector('script[src$="main.js"]').src));
        const { end_visit } = Client.prototype;
        Client.prototype.end_visit = async function () {
          const fail = await new Promise((done) => { window.settle = done; });
          if (fail) throw Error();
          await end_visit.call(this);
        };
        const { held } = await navigator.locks.query();
        const lock = held.find(({ name }) => name.startsWith('deskpane-visit-'));
        window.ownsOld = async () => (await navigator.locks.query()).held.some(({ name }) => name === lock.name);
      });
      if (replace) await enter(page, await host('code'));
      else await page.click('#end');
      await page.waitForFunction(() => !!window.settle);
      assert.equal((await records(page)).length, replace ? 1 : 0);
      const copy = await start(Date.now());
      await problem(copy, /another tab/);
      assert.equal((await records(copy)).length, 0);
      assert.equal(await copy.evaluate(() => window.sockets), 0);
      await copy.close();
      await page.bringToFront();
      await page.evaluate((fail) => window.settle(fail), fail);
      await page.waitForFunction(async () => !await window.ownsOld());
      if (replace) await firstPicture(page);
      if (!fail) await until('old visit revoked', async () => (await host('sessions')).length === Number(replace));
    });
  }
}

test('ending clears access before a stalled notification and a restored tab cannot return', async (t) => {
  const { page, host } = await setup(t);
  await enter(page, await host('code'));
  await live(page);
  await page.click('#leave');
  await page.locator('#remaining').filter({ hasText: /^Reconnect within/ }).waitFor();
  await page.evaluate(async () => {
    const { Client } = await import(new URL('./wasm/deskpane_web.js', document.querySelector('script[src$="main.js"]').src));
    Client.prototype.end_visit = () => new Promise(() => {});
  });
  await page.click('#end');
  await page.locator('#submit').filter({ hasText: /Ending visit/ }).waitFor();
  assert.equal((await records(page)).length, 0);
  await page.reload();
  await home(page);
  assert.ok(await page.locator('#resume').isHidden());
  assert.equal((await records(page)).length, 0);
});

const savedBrowsers = async (host) => JSON.parse(await host('saved')).paired_browsers ?? [];
const savedConnect = '#host-list .primary';
const savedMenu = '#host-list [aria-expanded]';
const savedRemove = '#host-list .unpair';
const hostStatus = (page, text) => page.locator('#host-status').filter({ hasText: text }).waitFor();

async function pair(page, host) {
  const code = await host('code', 'long');
  await enter(page, code);
  await live(page);
  await page.click('#remembered-close');
  return code;
}

async function desktopLocked(page) {
  return page.evaluate(async () => (await navigator.locks.query()).held
    .some(({ name }) => name.startsWith('deskpane-desktop-')));
}

for (const action of ['a cancelled navigation', 'an attachment download']) {
  test('a paired desktop stays connected through ' + action, async (t) => {
    const { page, host, site } = await setup(t);
    await pair(page, host);
    const active = await host('active');
    assert.ok(active);
    await page.evaluate(() => {
      window.departed = false;
      window.addEventListener('pagehide', () => { window.departed = true; });
    });
    if (action === 'a cancelled navigation') {
      const url = site.url + 'test-pattern.html';
      await page.route(url, (route) => route.abort('aborted'));
      await assert.rejects(page.goto(url));
    } else {
      const downloaded = page.waitForEvent('download');
      await page.evaluate((url) => { location.href = url; }, site.url + 'sample.txt');
      assert.equal((await downloaded).suggestedFilename(), 'sample.txt');
    }
    assert.equal(await page.evaluate(() => window.departed), false);
    assert.ok(await page.isVisible('#picture.live'));
    assert.ok(await desktopLocked(page));
    assert.ok(await host('active') === active);
  });
}

test('a cached paired desktop disconnects only on pagehide and can reconnect on return', async (t) => {
  const { page, host } = await setup(t);
  await pair(page, host);
  // Automation can disable the back/forward cache. Exercise its persisted
  // transitions explicitly, including the real reload on restoration.
  await page.evaluate(() => window.dispatchEvent(new Event('beforeunload')));
  assert.ok(await desktopLocked(page));
  await page.evaluate(() => window.dispatchEvent(new PageTransitionEvent('pagehide', { persisted: true })));
  assert.ok(!await desktopLocked(page));
  assert.ok(await page.isVisible(savedConnect));
  const restored = page.waitForEvent('load');
  await page.evaluate(() => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true })));
  await restored;
  await page.click(savedConnect);
  await firstPicture(page);
  assert.ok(await desktopLocked(page));
});

test('a paired desktop can reconnect immediately after going back', async (t) => {
  const { page, host, site } = await setup(t);
  await pair(page, host);
  await page.goto(site.url + 'test-pattern.html');
  await page.goBack();
  await connectAfterBusy(page);
  assert.ok(await desktopLocked(page));
});

test('a paired browser can connect immediately after reloading its live desktop', async (t) => {
  const { page, host } = await setup(t);
  await pair(page, host);
  await page.reload();
  await page.click(savedConnect);
  await firstPicture(page);
  assert.equal((await savedBrowsers(host)).length, 1);
});

async function connectAfterBusy(page) {
  await page.locator(savedConnect).waitFor();
  await page.evaluate(async () => {
    const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
    const { open } = RelayTransport.prototype;
    window.calls = [];
    RelayTransport.prototype.open = function (options) {
      window.calls.push([options.automatic, options.takeOver]);
      if (window.calls.length === 1) throw { kind: 'host', code: 'session_busy' };
      return open.call(this, options);
    };
  });
  await page.click(savedConnect);
  await firstPicture(page);
  const calls = await page.evaluate(() => window.calls);
  assert.ok(calls.length >= 2);
  assert.deepEqual(calls[0], [false, false]);
  assert.ok(calls.slice(1).every(([automatic, takeOver]) => automatic && !takeOver));
}

test('a paired reload recovers from a late close without replaying a takeover', async (t) => {
  const { page, host } = await setup(t);
  await pair(page, host);
  await page.reload();
  await connectAfterBusy(page);
});

test('another tab without a recent close immediately reports a busy paired device', async (t) => {
  const { page, host, site, context } = await setup(t, { paired: true });
  await pair(page, host);
  await page.click('#leave');
  await until('old desktop released', async () => !await host('active'));
  assert.ok(await host('take'));
  const holder = await host('active');
  const other = await context.newPage();
  await other.goto(site.url);
  await other.click(savedConnect);
  const busy = other.locator('#host-status').filter({ hasText: /Another device/ });
  await busy.or(other.locator('#cover-title').filter({ hasText: /Reconnecting/ })).first().waitFor();
  assert.ok(await busy.isVisible());
  assert.ok(await host('active') === holder);
});

test('a recent paired disconnect waits briefly for its own desktop without taking over', async (t) => {
  const { page, host } = await setup(t);
  await pair(page, host);
  await page.evaluate(() => {
    const wall = Date.now();
    Date.now = () => wall;
  });
  await page.click('#leave');
  await page.evaluate(async () => {
    const url = (file) => new URL(file, document.querySelector('script[src$="main.js"]').src);
    const { RelayTransport } = await import(url('./transport.js'));
    const { retryClock } = await import(url('./reconnect.js'));
    let now = 0;
    retryClock.now = () => now;
    const timers = new Map();
    window.elapsed = () => now;
    retryClock.cancel = (id) => timers.delete(id);
    retryClock.schedule = (fn, ms) => {
      timers.set(fn, now + ms);
      return fn;
    };
    window.tick = () => {
      const [fn, time] = [...timers].sort((a, b) => a[1] - b[1])[0];
      timers.delete(fn);
      now = time;
      fn();
    };
    window.calls = [];
    RelayTransport.prototype.open = async ({ automatic, takeOver }) => {
      window.calls.push([automatic, takeOver]);
      throw { kind: 'host', code: 'session_busy' };
    };
  });
  await page.click(savedConnect);
  const busy = page.locator('#host-status').filter({ hasText: /Another device/ });
  const recovering = page.locator('#cover-title').filter({ hasText: /Reconnecting/ });
  await recovering.or(busy).first().waitFor();
  assert.ok(await recovering.isVisible());
  for (let i = 0; i < 9; i++) {
    await page.evaluate(() => window.tick());
    assert.ok(await recovering.isVisible());
  }
  await page.evaluate(() => window.tick());
  assert.equal(await page.evaluate(() => window.elapsed()), 10_000);
  assert.match(await page.innerText('#host-status'), /previous connection may still be closing/i);
  const calls = await page.evaluate(() => window.calls);
  assert.equal(calls.length, 10);
  assert.deepEqual(calls[0], [false, false]);
  assert.ok(calls.slice(1).every(([automatic, takeOver]) => automatic && !takeOver));
  // A declined attempt cannot renew its own grace period.
  await page.click(savedConnect);
  await busy.waitFor();
  assert.equal(await page.evaluate(() => window.calls.length), calls.length + 1);
});

test('paired browser holds a desktop lock only while connected and can unpair on both sides', async (t) => {
  const { page, host, context, site } = await setup(t);
  await pair(page, host);
  const other = await context.newPage();
  await other.goto(site.url);
  await other.click(savedConnect);
  await other.locator('#host-confirm').filter({ hasText: /Open in this tab/ }).waitFor();
  await live(page);
  assert.equal((await savedBrowsers(host)).length, 1);
  await other.click('#host-confirm');
  await hostStatus(page, /another tab/);
  await live(other);
  await other.click('#leave');
  await until('free desktop', async () => !await host('active'));
  assert.ok(await other.locator(savedRemove).isHidden());
  await other.click(savedMenu);
  await other.keyboard.press('Escape');
  assert.ok(await other.locator(savedRemove).isHidden());
  await other.click(savedMenu);
  await other.click(savedRemove);
  await other.click('#host-confirm');
  await hostStatus(other, /and the Host/);
  assert.equal((await savedBrowsers(host)).length, 0);
  await page.locator(savedConnect).waitFor({ state: 'hidden' });
});

test('paired browser is disconnected on Host removal and keeps its entry until explicitly removed', async (t) => {
  const { page, host } = await setup(t);
  await pair(page, host);
  if (direct) {
    await page.click('#more');
    await until('playing sound', async () => /Audio received\s+[1-9]\d* B|Sound buffer\s+[1-9]\d* ms/
      .test(await page.innerText('#stats')));
    await page.click('#more');
  }
  await page.locator('#stage.controlling').waitFor();
  await page.focus('#stage');
  await page.keyboard.down('KeyW');
  await page.mouse.move(330, 300);
  await page.mouse.down();
  let events = '';
  await until('held key and pointer', async () => {
    events += (await host('inputs')).join();
    return events.includes('KeyW, pressed: true') && events.includes('Left, pressed: true');
  });
  assert.equal(await host('revoke-browser'), true);
  await home(page);
  await until('released both inputs', async () => {
    events += (await host('inputs')).join();
    return events.includes('KeyW, pressed: false') && events.includes('Left, pressed: false');
  });
  await until('audio stopped', async () => !(await host('sounding')));
  assert.ok(await page.evaluate(() => {
    const canvas = document.querySelector('#picture');
    const pixels = canvas.getContext('2d').getImageData(0, 0, canvas.width, canvas.height).data;
    return pixels.every((value, i) => i % 4 === 3 || !value);
  }));
  await page.mouse.up();
  await page.keyboard.up('KeyW');
  await hostStatus(page, /no longer recognizes/);
  await page.click(savedConnect);
  await hostStatus(page, /no longer recognizes/);
  await page.click(savedMenu);
  await page.locator(savedRemove).waitFor();
  assert.ok(!await host('active'));
});

// Inspect the actual committed value, independently of the page's memory.
// Assertions involving credentials return booleans to keep them out of logs.
async function vault(page) {
  return page.evaluate(async () => {
    const request = (r) => new Promise((resolve, reject) => {
      r.onsuccess = () => resolve(r.result);
      r.onerror = () => reject(Error('database request failed'));
    });
    const db = await request(indexedDB.open('deskpane.pairings.v1'));
    try {
      const sealed = await request(db.transaction('vault').objectStore('vault').get('records'));
      const { key, iv, data } = sealed;
      if (key.extractable || key.algorithm.name !== 'AES-GCM' || !(data instanceof ArrayBuffer)
          || Object.keys(sealed).sort().join() !== 'data,iv,key') throw Error('unexpected storage format');
      const clear = await crypto.subtle.decrypt({ name: 'AES-GCM', iv }, key, data);
      return JSON.parse(new TextDecoder().decode(clear));
    } finally { db.close(); }
  });
}

test('paired browser restart and Host restart retain only the encrypted pairing and require no code', async (t) => {
  const { page, context, host, startBrowser, site, lookups, seen } = await setup(t, { persistent: true });
  const code = await pair(page, host);
  const [saved] = await vault(page);
  assert.ok(saved.name === 'Test Host' && saved.secret && saved.token && !saved.pending);
  assert.ok(saved.token === (await savedBrowsers(host))[0].auth_token);
  const exposed = await page.evaluate(() => JSON.stringify([localStorage, sessionStorage, document.cookie])
    + document.documentElement.outerHTML);
  for (const value of [saved.secret, saved.token, code, code.toLowerCase()]) {
    assert.ok(![exposed, ...seen].some((line) => line.includes(value)));
  }
  assert.ok(!JSON.stringify(saved).includes(code) && !(await host('saved')).includes(saved.secret));
  await context.close();
  await until('closed desktop', async () => !await host('active'));
  await host('restart-host');
  const restarted = await startBrowser();
  await restarted.goto(site.url);
  await restarted.locator(savedConnect).waitFor();
  assert.ok(!await host('active'));
  await restarted.click(savedConnect);
  await live(restarted);
  const [again] = await vault(restarted);
  assert.ok(again.secret === saved.secret && again.token === saved.token);
  assert.equal(lookups.length, 1);
});

for (const fault of ['finish', 'result']) {
  test('paired browser retries after a lost ' + fault + ' using the original identity', async (t) => {
    const { page, host } = await setup(t);
    const code = await host('code', 'long');
    await host('fixture', fault);
    await enter(page, code);
    await page.locator('#recover').waitFor();
    await page.reload();
    await page.locator('#recover').waitFor();
    const [pending] = await vault(page);
    assert.ok(pending.pending && pending.purpose === 'paired' && pending.secret && pending.attempt
      && !('name' in pending) && !('token' in pending) && !JSON.stringify(pending).includes(code));
    assert.equal((await records(page)).length, 0);
    assert.equal(await page.locator(savedConnect).count(), 0);
    assert.ok(!await host('active'));
    const accepted = await savedBrowsers(host);
    assert.equal(accepted.length, fault === 'result' ? 1 : 0);
    if (accepted.length) {
      await enter(page, code);
      await problem(page, /Retry last connection/);
    }
    const next = await host('code', 'long');
    await page.click('#recover');
    if (accepted.length) {
      await page.fill('#code', next);
      await page.click('#submit');
      await problem(page, /previous code/);
      assert.deepEqual(await host('fixture'), [0, 0]);
    }
    if (accepted.length) {
      await page.evaluate(() => {
        const put = IDBObjectStore.prototype.put;
        IDBObjectStore.prototype.put = function () {
          IDBObjectStore.prototype.put = put;
          throw Error();
        };
      });
      await page.fill('#code', code);
      await page.click('#submit');
      await problem(page, /Browser pairing storage/);
      assert.doesNotMatch(await page.locator('#problem').textContent(), /not used|unused/i);
      const [retained] = await vault(page);
      assert.ok(retained.pending && retained.secret === pending.secret && retained.attempt === pending.attempt);
      // The original save is still settling. Busy after proof is not final.
      await host('fixture', 'retry_busy');
      await page.fill('#code', code);
      await page.click('#submit');
      await problem(page, /Host is busy/);
      await page.reload();
      await page.locator('#recover').waitFor();
      const [waiting] = await vault(page);
      assert.ok(waiting.pending && waiting.secret === pending.secret && waiting.attempt === pending.attempt);
      await page.click('#recover');
    }
    await page.fill('#code', code);
    await page.click('#submit');
    if (!accepted.length) {
      await problem(page, /cannot be recovered/);
      assert.equal((await vault(page)).length, 0);
      await enter(page, next);
    }
    await live(page);
    const [confirmed] = await vault(page);
    assert.ok(!confirmed.pending && confirmed.name === 'Test Host' && confirmed.token);
    assert.ok((confirmed.secret === pending.secret) === !!accepted.length);
    assert.ok((confirmed.attempt === pending.attempt) === !!accepted.length);
    if (accepted.length) assert.ok(confirmed.token === accepted[0].auth_token);
  });

  for (const [first, next] of [['temporary', 'paired'], ['paired', 'temporary'], ['paired', 'paired']]) {
    test('new code from ' + first + ' to ' + next + ' after lost ' + fault, async (t) => {
      const { page, host } = await setup(t);
      const read = (purpose) => purpose === 'paired' ? vault(page) : records(page);
      const generate = (purpose) => host('code', purpose === 'paired' ? 'long' : '');
      const code = await generate(first);
      await host('fixture', fault);
      await enter(page, code);
      await page.locator('#recover').waitFor();
      const [pending] = await read(first);
      await page.reload();
      await page.locator('#recover').waitFor();
      await enter(page, await generate(next));
      await live(page);
      const [fresh] = await read(next);
      assert.ok(fresh.purpose === next && !fresh.pending && fresh.secret !== pending.secret
        && fresh.id !== pending.id && fresh.attempt !== pending.attempt);
      const old = (await read(first)).find((entry) => entry.id === pending.id);
      assert.ok(old?.pending && old.attempt === pending.attempt && old.purpose === first);
      assert.equal(!!old.superseded, first === next);
      const accepted = fault === 'result';
      assert.equal((await savedBrowsers(host)).length, Number(next === 'paired') + Number(first === 'paired' && accepted));
      assert.equal((await host('sessions')).length, Number(next === 'temporary') + Number(first === 'temporary' && accepted));
      await page.click('#leave');
      assert.equal(await page.isVisible('#recover'), first !== next);
    });
  }
}

test('paired browser automatic recovery waits for an explicit takeover of a guest', async (t) => {
  const { page, host, context, site } = await setup(t, { paired: true });
  await page.evaluate(async () => {
    const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
    const { open } = RelayTransport.prototype;
    window.claims = [];
    RelayTransport.prototype.open = async function (options) {
      window.claims.push([options.automatic, options.takeOver]);
      if (options.automatic) await new Promise((resolve) => { window.restoreNetwork = resolve; });
      const link = await open.call(this, options);
      const { listen } = link;
      link.listen = (on) => {
        window.disconnect = () => on.closed(false);
        return listen(on);
      };
      return link;
    };
  });
  await pair(page, host);
  await page.evaluate(() => window.disconnect());
  await page.waitForFunction(() => !!window.restoreNetwork);
  await until('free desktop', async () => !await host('active'));
  const guest = await context.newPage();
  await guest.goto(site.url);
  await home(guest);
  await enter(guest, await host('code'));
  await live(guest);
  const guestId = await host('active');
  await page.bringToFront();
  await page.evaluate(() => window.restoreNetwork());
  const takeover = page.locator('#host-confirm').filter({ hasText: /Take over/ });
  await takeover.waitFor();
  assert.match(await page.innerText('#host-question'), /Guest .+Test Host/);
  assert.ok(guestId === await host('active'));
  assert.deepEqual(await page.evaluate(() => window.claims), [[false, false], [true, false]]);
  await page.click('#host-cancel');
  await page.click(savedConnect);
  await takeover.waitFor();
  assert.ok(guestId === await host('active'));
  await takeover.click();
  await live(page);
  await guest.locator('#reason').filter({ hasText: /took over/ }).waitFor();
  assert.deepEqual(await page.evaluate(() => window.claims.slice(-2)), [[false, false], [false, true]]);
  if (direct) {
    await page.click('#more');
    await page.locator('#stats').filter({ hasText: /Direct · LAN/ }).waitFor();
    await page.click('#more');
  }
  assert.equal(await host('take'), false);
  await page.click('#leave');
  await until('free desktop', async () => !await host('active'));
  assert.equal(await host('take'), true);
  await page.click(savedConnect);
  await hostStatus(page, /previous connection may still be closing/i);
  assert.equal(await takeover.isVisible(), false);
  await host('release');
});

test('paired browser refuses a failed readback before proof and distinguishes local-only unpair', async (t) => {
  const { page, host } = await setup(t);
  const code = await host('code', 'long');
  await page.evaluate(() => {
    const get = IDBObjectStore.prototype.get;
    IDBObjectStore.prototype.get = function (...args) {
      if (window.written) throw Error();
      return get.apply(this, args);
    };
    const put = IDBObjectStore.prototype.put;
    IDBObjectStore.prototype.put = function (...args) {
      window.written = true;
      return put.apply(this, args);
    };
  });
  await enter(page, code);
  await problem(page, /Browser pairing storage/);
  assert.equal((await savedBrowsers(host)).length, 0);
  assert.deepEqual(await host('fixture'), [1, 1]);
  await page.reload();
  await page.locator('#recover').waitFor();
  await enter(page, code);
  await live(page);
  await page.click('#unpair-live');
  await page.evaluate(async () => {
    const { Client } = await import(new URL('./wasm/deskpane_web.js', document.querySelector('script[src$="main.js"]').src));
    Client.prototype.unpair = async () => { throw { code: 'unpair_offline' }; };
  });
  await page.click('#host-confirm');
  await hostStatus(page, /did not confirm/);
  assert.equal((await vault(page)).filter((entry) => !entry.pending).length, 0);
  assert.equal((await savedBrowsers(host)).length, 1);
});

for (const paired of [false, true]) {
  test((paired ? 'paired browser' : 'guest') + ' keeps manual access when remote access is turned off', async (t) => {
    const { page, host } = await setup(t);
    await acknowledge(page);
    await page.evaluate(async () => {
      const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
      const { open } = RelayTransport.prototype;
      window.attempts = [];
      RelayTransport.prototype.open = async function (options) {
        window.attempts.push(options.automatic);
        if (options.automatic) throw { kind: 'host', code: 'control_disabled', message: 'host_paused' };
        const link = await open.call(this, options);
        const { listen } = link;
        link.listen = (on) => { window.drop = () => on.closed(false); return listen(on); };
        return link;
      };
    });
    if (paired) await pair(page, host);
    else {
      await enter(page, await host('code'));
      await firstPicture(page);
    }
    const read = paired ? vault : records;
    const [before] = await read(page);
    await page.evaluate(() => window.drop());
    if (paired) await hostStatus(page, /Remote control is paused.*pairing is still valid/);
    else {
      await problem(page, /Remote control is paused.*remaining time/);
      assert.match(await page.innerText('#problem'), /new code/);
    }
    await until('old session released', async () => !await host('active'));
    await page.evaluate(() => window.dispatchEvent(new Event('online')));
    const [after] = await read(page);
    assert.ok(before.id === after.id && before.token === after.token);
    await page.click(paired ? savedConnect : '#resume');
    // Distinguish a second refusal from waiting for the decoder after Welcome.
    await page.waitForFunction(() => window.attempts.length >= 3 && (
      document.querySelector('#session:not([hidden]) #host-name:not(:empty)') ||
      document.querySelector('#home:not([hidden]) :is(#problem, #host-status):not(:empty)')
    ));
    assert.deepEqual(await page.evaluate(() => window.attempts), [false, true, false]);
    assert.ok(await host('active'), 'the Host accepted a manual reconnect');
    await firstPicture(page);
  });
}

test('turning control off and on invalidates a guest but preserves a paired browser', async (t) => {
  const { page, host } = await setup(t);
  await pair(page, host);
  const paired = await host('active');
  await page.click('#leave');
  await until('free desktop', async () => !await host('active'));
  await enter(page, await host('code'));
  await live(page);
  await page.click('#leave');
  await until('guest disconnected', async () => !await host('active'));
  assert.equal((await host('sessions')).length, 1);
  assert.ok(await host('control', 'off'));
  assert.equal((await host('sessions')).length, 0);
  assert.ok(await host('control', 'on'));
  await page.click('#resume');
  await problem(page, /Request a new code/);
  assert.equal((await records(page)).length, 0);
  await page.click(savedConnect);
  await live(page);
  assert.ok(paired && await host('active') === paired);
});

test('paired browser keeps authorization failures and refuses credentials after site data is cleared', async (t) => {
  const { page, host } = await setup(t);
  await pair(page, host);
  await page.click('#leave');
  await page.evaluate(async () => {
    const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
    RelayTransport.prototype.open = async () => { throw { kind: 'host', code: 'unauthorized', message: 'deskpane:sharing_required' }; };
  });
  await page.click(savedConnect);
  await hostStatus(page, /Allow sharing/);
  assert.equal((await vault(page)).length, 1);
  await page.evaluate(() => new Promise((resolve, reject) => {
    const deletion = indexedDB.deleteDatabase('deskpane.pairings.v1');
    deletion.onsuccess = () => resolve();
    deletion.onerror = () => reject(Error('deletion failed'));
  }));
  await page.click(savedConnect);
  await hostStatus(page, /saved pairing is gone/);
  assert.equal(await page.locator(savedConnect).count(), 0);
  assert.equal((await savedBrowsers(host)).length, 1);
});

test('paired browser keeps a pending route refresh across consecutive wake events', async (t) => {
  const { page, host, lookups } = await setup(t);
  await pair(page, host);
  await page.click('#leave');
  await until('free desktop', async () => !await host('active'));
  const [original] = await vault(page);
  await page.evaluate(async () => {
    const url = (name) => new URL(name, document.querySelector('script[src$="main.js"]').src);
    const { Pairings } = await import(url('./pairings.js'));
    const { RelayTransport } = await import(url('./transport.js'));
    const { Directory } = await import(url('./directory.js'));
    const { Client } = await import(url('./wasm/deskpane_web.js'));
    const { retryClock } = await import(url('./reconnect.js'));
    const pairs = new Pairings(() => {});
    await pairs.restore();
    const [entry] = pairs.confirmed;
    await pairs.update(entry, { relay: 'https://127.0.0.1:1/' });
    // The initial session works. Its saved relay then goes offline.
    const visit = Client.visit;
    Client.visit = (host, _, ...rest) => {
      Client.visit = visit;
      return visit(host, entry.relay, ...rest);
    };
    const lookup = Directory.prototype.lookupHost;
    Directory.prototype.lookupHost = async function (...args) {
      const route = await lookup.apply(this, args);
      await new Promise((go) => { window.finishLookup = go; });
      return route;
    };
    const schedule = retryClock.schedule;
    window.deadlines = 0;
    retryClock.schedule = (fn, ms) => {
      if (ms === 12000) window.deadlines++;
      return schedule(fn, ms);
    };
    window.dials = [];
    const { open } = RelayTransport.prototype;
    RelayTransport.prototype.open = async function (options) {
      window.dials.push([options.automatic, !!options.takeOver]);
      if (window.dials.length === 2) throw { kind: 'host', code: 'session_busy' };
      if (window.dials.length === 3) throw { kind: 'client', code: 'host_unreachable' };
      const link = await open.call(this, options);
      const { listen } = link;
      link.listen = (on) => { window.drop = () => on.closed(false); return listen(on); };
      return link;
    };
  });
  await page.click(savedConnect);
  await live(page);
  await page.evaluate(() => window.drop());
  await page.waitForFunction(() => !!window.finishLookup);
  await until('old connection released', async () => !await host('active'));
  await page.evaluate(() => {
    document.dispatchEvent(new Event('visibilitychange'));
    window.dispatchEvent(new Event('online'));
    window.finishLookup();
  });
  await until('refreshed relay saved', async () => (await vault(page))[0].relay === original.relay);
  await live(page);
  assert.deepEqual(await page.evaluate(() => window.dials), [[false, false], [true, false], [true, false], [true, false]]);
  assert.equal(await page.evaluate(() => window.deadlines), 1);
  assert.equal(lookups.filter(({ path }) => path.startsWith('/v1/keys/')).length, 1);
});

test('paired browser keeps the responding relay for one takeover after a candidate write fails', async (t) => {
  const { page, host, lookups } = await setup(t);
  await pair(page, host);
  await page.click('#leave');
  await until('free desktop', async () => !await host('active'));
  const [original] = await vault(page);
  await page.evaluate(async () => {
    const url = (name) => new URL(name, document.querySelector('script[src$="main.js"]').src);
    const { Pairings } = await import(url('./pairings.js'));
    const { Client } = await import(url('./wasm/deskpane_web.js'));
    const pairs = new Pairings(() => {});
    await pairs.restore();
    const stale = 'https://127.0.0.1:1/';
    await pairs.update(pairs.confirmed[0], { relay: stale });
    const update = Pairings.prototype.update;
    Pairings.prototype.update = function (entry, changes) {
      if (changes.candidate) {
        Pairings.prototype.update = update;
        const put = IDBObjectStore.prototype.put;
        IDBObjectStore.prototype.put = function () {
          IDBObjectStore.prototype.put = put;
          throw Error();
        };
      }
      return update.call(this, entry, changes);
    };
    window.calls = [];
    const visit = Client.visit;
    Client.visit = function (host, relay, ...args) {
      const client = visit(host, relay, ...args);
      const open = client.open.bind(client);
      client.open = async (sound, automatic, claim) => {
        window.calls.push([relay === stale, automatic, claim]);
        if (relay === stale) throw { kind: 'client', code: 'host_unreachable' };
        if (window.calls.length === 2) throw { kind: 'host', code: 'session_busy', holder: 'guest' };
        return open(sound, automatic, claim);
      };
      return client;
    };
  });
  await page.click(savedConnect);
  await page.locator('#host-confirm').filter({ hasText: /Take over/ }).waitFor();
  const [busy] = await vault(page);
  assert.ok(busy.lookupAfter && !busy.candidate && busy.relay !== original.relay);
  await page.click('#host-confirm');
  await live(page);
  await until('confirmed relay saved', async () => (await vault(page))[0].relay === original.relay);
  assert.deepEqual(await page.evaluate(() => window.calls),
    [[true, false, false], [false, false, false], [false, false, true]]);
  assert.equal(lookups.filter(({ path }) => path.startsWith('/v1/keys/')).length, 1);
});

test('paired browser refreshes a stale relay through the local directory once per five minutes', async (t) => {
  const { page, host, lookups } = await setup(t);
  await pair(page, host);
  await page.click('#leave');
  await until('free desktop', async () => !await host('active'));
  const [original] = await vault(page);
  await page.evaluate(async () => {
    const url = (name) => new URL(name, document.querySelector('script[src$="main.js"]').src);
    const { Pairings } = await import(url('./pairings.js'));
    const { RelayTransport } = await import(url('./transport.js'));
    const pairs = new Pairings(() => {});
    await pairs.restore();
    await pairs.update(pairs.confirmed[0], { relay: 'https://127.0.0.1:1/' });
    let first = true;
    RelayTransport.prototype.open = async function () {
      if (first) {
        first = false;
        throw { kind: 'client', code: 'host_unreachable' };
      }
      throw { kind: 'host', code: 'session_busy', holder: 'guest' };
    };
  });
  await page.click(savedConnect);
  await page.locator('#host-confirm').filter({ hasText: /Take over/ }).waitFor();
  const [busy] = await vault(page);
  assert.ok(busy.relay !== original.relay && busy.candidate.relay === original.relay);
  await page.reload();
  await page.click(savedConnect);
  await live(page);
  await until('new relay saved', async () => (await vault(page))[0].relay === original.relay);
  assert.ok(lookups.length === 2 && lookups[1].path === '/v1/keys/' + original.host && !lookups[1].referrer);
  await page.click('#leave');
  const [{ lookupAfter }] = await vault(page);
  const reserve = () => page.evaluate(async () => {
    const { Pairings } = await import(new URL('./pairings.js', document.querySelector('script[src$="main.js"]').src));
    const pairs = new Pairings(() => {});
    await pairs.restore();
    return pairs.reserveLookup(pairs.confirmed[0]);
  });
  await page.clock.setFixedTime(new Date(lookupAfter - 1));
  assert.equal(await reserve(), false);
  await page.clock.setFixedTime(new Date(lookupAfter));
  assert.equal((await Promise.all([reserve(), reserve()])).filter(Boolean).length, 1);
  await page.clock.setFixedTime(new Date(lookupAfter - 86400_000));
  assert.equal(await reserve(), true);
});

test('paired browser preserves a working pairing through a failed confirmation write', async (t) => {
  const { page, host } = await setup(t);
  await pair(page, host);
  const [original] = await vault(page);
  await page.click('#leave');
  await until('free desktop', async () => !await host('active'));
  await page.evaluate(() => {
    const put = IDBObjectStore.prototype.put;
    let writes = 0;
    IDBObjectStore.prototype.put = function (...args) {
      if (++writes === 2) throw Error();
      return put.apply(this, args);
    };
  });
  const next = await host('code', 'long');
  await enter(page, next);
  await problem(page, /Browser pairing storage/);
  const [pending, confirmed] = await vault(page);
  assert.ok(pending.pending && pending.id !== original.id && !('token' in pending));
  assert.ok(confirmed.id === original.id && confirmed.token === original.token);
  await page.reload();
  await page.click(savedConnect);
  await live(page);
  await page.click('#leave');
  await until('free desktop', async () => !await host('active'));
  await page.click('#recover');
  await page.fill('#code', next);
  await page.click('#submit');
  await live(page);
  const after = await vault(page);
  assert.ok(after.length === 1 && !after[0].pending && after[0].id === pending.id);
  await until('replaced browser retired', async () => (await savedBrowsers(host)).length === 1);
});

test('paired browser can use two Hosts in different tabs with separate identities', async (t) => {
  const second = await startHost();
  t.after(() => second.stop());
  await second('fixture');
  const { page, host, context, site, route } = await setup(t, { second });
  await pair(page, host);
  await page.click('#leave');
  await until('first desktop free', async () => !await host('active'));
  route(await second('record'));
  await page.reload();
  await home(page);
  await pair(page, second);
  const [latest, first] = await vault(page);
  assert.ok(first.host !== latest.host && first.secret !== latest.secret && first.id !== latest.id);
  const other = await context.newPage();
  await other.goto(site.url);
  const names = other.locator('#host-list bdi');
  await names.nth(1).waitFor();
  const [secondName, firstName] = await names.allTextContents();
  assert.notEqual(firstName, secondName);
  assert.ok([firstName, secondName].every((label) => /^Test Host · [0-9a-f]{4}(-[12])?$/.test(label)));
  const row = (label) => other.locator('#host-list > div').filter({ has: other.getByText(label, { exact: true }) });
  await row(firstName).locator('.primary').click();
  await live(other);
  assert.ok(await host('active') && await second('active'));
  await other.click('#leave');
  await until('first desktop free again', async () => !await host('active'));
  route(await host('record'));
  await pair(other, host);
  await other.click('#leave');
  await until('reordered hosts', async () => (await names.first().textContent()) === firstName);
  assert.deepEqual(await names.allTextContents(), [firstName, secondName]);
  await row(secondName).locator('[aria-expanded]').click();
  await row(secondName).locator('.unpair').click();
  assert.ok((await other.locator('#host-question').textContent()).includes(secondName));
  await other.click('#host-confirm');
  await hostStatus(other, /and the Host/);
  assert.deepEqual(await names.allTextContents(), ['Test Host']);
  assert.ok((await vault(other))[0].host === first.host);
  assert.equal((await savedBrowsers(second)).length, 0);
  assert.equal((await savedBrowsers(host)).length, 1);
});

test('paired browser reports a saved Host even when first access is denied and clears it before notifying', async (t) => {
  const { page, host } = await setup(t);
  await page.evaluate(async () => {
    const url = (name) => new URL(name, document.querySelector('script[src$="main.js"]').src);
    const { RelayTransport } = await import(url('./transport.js'));
    const { Client } = await import(url('./wasm/deskpane_web.js'));
    RelayTransport.prototype.open = async () => {
      throw { kind: 'host', code: 'unauthorized', message: 'deskpane:system_sharing_required' };
    };
    Client.prototype.unpair = () => new Promise(() => { window.notifying = true; });
  });
  await enter(page, await host('code', 'long'));
  // Check the actual refusal first, so a failed code exchange cannot
  // surface as a timeout waiting for an unrelated saved-name label.
  await page.locator('#host-status:not(:empty), #problem:not(:empty)').first().waitFor();
  assert.match(await page.innerText('#host-status'), /Allow sharing/);
  assert.ok(await page.isVisible('#saved-text'));
  assert.match(await page.innerText('#saved-text'), /remembers “Test Host”/);
  await page.click('#saved-unpair');
  await page.click('#host-confirm');
  await page.waitForFunction(() => window.notifying);
  assert.equal((await vault(page)).length, 0);
  await page.reload();
  await home(page);
  assert.equal((await vault(page)).length, 0);
});

test('paired browser can revoke on the Host even if the browser cannot clear storage', async (t) => {
  const { page, host } = await setup(t);
  await enter(page, await host('code', 'long'));
  await live(page);
  await page.click('#unpair-live');
  await page.evaluate(() => { IDBObjectStore.prototype.put = () => { throw Error(); }; });
  await page.click('#host-confirm');
  await hostStatus(page, /Could not clear/);
  assert.equal((await savedBrowsers(host)).length, 0);
  assert.equal((await vault(page)).length, 1);
});

async function busyReload(t, beforeBusy) {
  const { page, host } = await setup(t, { paired: true });
  await enter(page, await host('code'));
  await live(page);
  const start = await page.evaluate(() => {
    sessionStorage.wall = Date.now();
    return +sessionStorage.wall;
  });
  await page.route('**/js/main.js', async (route) => {
    const response = await route.fetch();
    const body = `
      import { retryClock } from './reconnect.js';
      Date.now = () => +sessionStorage.wall;
      retryClock.now = () => 0;
      retryClock.schedule = (fn, ms) => {
        if (ms > 1000) window.deadline = ms;
        else window.retry = fn;
      };
      window.hide = (hidden) => {
        Object.defineProperty(document, 'hidden', { value: hidden, configurable: true });
        document.dispatchEvent(new Event('visibilitychange'));
      };
      window.hide(true);
      window.dials = [];
      const open = RelayTransport.prototype.open;
      RelayTransport.prototype.open = function (options) {
        window.dials.push(options.automatic);
        return open.call(this, options);
      };
    ` + await response.text();
    await route.fulfill({ response, body });
  });
  await page.reload();
  await page.locator('#session').waitFor();
  assert.deepEqual(await page.evaluate(() => window.dials), []);
  await until('free desktop', async () => !await host('active'));
  assert.equal(await host('take'), true);
  await beforeBusy?.(page);
  await page.evaluate(() => window.hide(false));
  await page.waitForFunction(() => !!window.retry);
  const [entry] = await records(page);
  assert.equal(entry.reason, 'busy');
  assert.equal(entry.busySince, start);
  return { page, host, start };
}

test('a hidden reload at ten seconds cannot return when the holder leaves at thirteen', async (t) => {
  const { page, host, start } = await busyReload(t);
  await page.evaluate(() => { sessionStorage.wall = +sessionStorage.wall + 10_000; });
  await page.reload();
  await page.locator('#session').waitFor();
  assert.equal(await page.evaluate(() => window.deadline), 2000);
  assert.equal((await records(page))[0].busySince, start);
  await page.evaluate(() => { sessionStorage.wall = +sessionStorage.wall + 3000; });
  await host('release');
  await until('holder left', async () => !await host('active'));
  await page.evaluate(() => window.hide(false));
  await page.locator('#resume').waitFor();
  assert.deepEqual(await page.evaluate(() => window.dials), []);
  assert.equal((await records(page))[0].busySince, null);
  await page.reload();
  await page.locator('#resume').waitFor();
  await page.evaluate(() => window.hide(false));
  await page.click('#resume');
  await live(page);
  assert.deepEqual(await page.evaluate(() => window.dials), [false]);
});

for (const offset of [-1, 12_000]) {
  test('a frozen monotonic clock cannot extend recovery when wall time changes by ' + offset, async (t) => {
    const { page } = await busyReload(t);
    await page.evaluate((delta) => {
      sessionStorage.wall = +sessionStorage.wall + delta;
      window.retry();
    }, offset);
    await page.locator('#resume').waitFor();
    assert.deepEqual(await page.evaluate(() => window.dials), [true]);
  });
}

test('a successful recovery allows a new twelve-second window on the next disconnect', async (t) => {
  const { page, host, start } = await busyReload(t);
  await host('release');
  await until('holder left', async () => !await host('active'));
  await page.evaluate(() => {
    sessionStorage.wall = +sessionStorage.wall + 10_000;
    window.retry();
  });
  await live(page);
  assert.equal((await records(page))[0].busySince, null);
  await page.reload();
  await page.locator('#session').waitFor();
  await until('free desktop', async () => !await host('active'));
  assert.equal(await host('take'), true);
  await page.evaluate(() => window.hide(false));
  await page.waitForFunction(() => !!window.retry);
  assert.equal((await records(page))[0].busySince, start + 10_000);
  assert.equal(await page.evaluate(() => window.deadline), 12_000);
});

for (const reason of ['revoked', 'taken_over']) {
  test('authenticated close before Welcome stops automatic recovery on ' + reason, async (t) => {
    const { page, host } = await setup(t);
    await page.evaluate(async () => {
      const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
      const { open } = RelayTransport.prototype;
      window.dials = [];
      RelayTransport.prototype.open = async function (options) {
        window.dials.push(options.automatic);
        const link = await open.call(this, options);
        const { listen } = link;
        link.listen = (on) => {
          window.cut = () => on.closed(false);
          return listen(on);
        };
        return link;
      };
    });
    if (reason === 'revoked') await pair(page, host);
    else {
      await enter(page, await host('code'));
      await live(page);
    }
    await host('fixture', reason);
    await page.evaluate(() => window.cut());
    if (reason === 'revoked') {
      await hostStatus(page, /no longer recognizes/);
      await page.locator(savedConnect).waitFor();
    } else {
      await page.locator('#reason').filter({ hasText: /took over/ }).waitFor();
      await page.locator('#resume').waitFor();
    }
    await page.evaluate(() => window.dispatchEvent(new Event('online')));
    assert.deepEqual(await page.evaluate(() => window.dials), [false, true]);
  });
}

// The popup already has a copy of sessionStorage, but has not started
// DeskPane yet. Hold its navigation until after the owner releases the lock.
async function delayedTab(page) {
  const popup = page.waitForEvent('popup');
  await page.evaluate(() => { window.open('about:blank'); });
  const copy = await popup;
  const original = (await records(page))[0];
  assert.ok((await records(copy))[0]?.id === original.id);
  await page.bringToFront();
  const url = page.url();
  // Hold evaluation inside the popup. WebKit can share an in-flight
  // script fetch with the original tab when that tab reloads.
  await copy.route('**/js/main.js', async (route) => {
    const response = await route.fetch();
    const body = `
      const now = await new Promise((start) => { window.startCopy = start; });
      Date.now = () => now;
      window.sockets = 0;
      window.WebSocket = class extends WebSocket {
        constructor(...args) { super(...args); window.sockets++; }
      };
    ` + await response.text();
    await route.fulfill({ response, body });
  });
  await copy.goto(url, { waitUntil: 'commit' });
  await copy.waitForFunction(() => !!window.startCopy, null, { polling: 50 });
  await page.bringToFront();
  return async (wall) => {
    await copy.bringToFront();
    await copy.evaluate((time) => window.startCopy(time), wall);
    return copy;
  };
}

for (const when of ['before busy', 'after busy', 'during a later busy round', 'during a previous busy round']) {
  test('a delayed tab copied ' + when + ' checks the last owner before dialing', async (t) => {
    let startCopy;
    const { page, host, start } = await busyReload(t, async (owner) => {
      if (when === 'before busy') startCopy = await delayedTab(owner);
    });
    if (when === 'after busy' || when === 'during a previous busy round') startCopy = await delayedTab(page);
    const later = when.includes('round');
    if (later) {
      await host('release');
      await until('holder left', async () => !await host('active'));
      await page.evaluate(() => {
        sessionStorage.wall = +sessionStorage.wall + 10_000;
        window.retry();
      });
      await live(page);
      await page.reload();
      await page.locator('#session').waitFor();
      await until('free desktop', async () => !await host('active'));
      assert.equal(await host('take'), true);
      await page.evaluate(() => window.hide(false));
      await page.waitForFunction(() => !!window.retry);
      if (!startCopy) startCopy = await delayedTab(page);
    }
    const stopped = when === 'before busy' || when === 'during a later busy round';
    if (stopped) {
      await page.evaluate(() => {
        sessionStorage.wall = +sessionStorage.wall + 12_000;
        window.retry();
      });
      await page.locator('#resume').waitFor();
    }
    await page.close();
    await host('release');
    await until('holder left', async () => !await host('active'));
    // The copy from the preceding round has a different version even
    // though the new recovery window has only just begun.
    const copy = await startCopy(start + (later ? 10_000 : 0) + (when === 'during a previous busy round' ? 1000 : 13_000));
    await copy.locator('#resume:visible, #picture.live').waitFor();
    assert.equal(await copy.evaluate(() => window.sockets), 0);
    assert.ok(await copy.locator('#resume').isVisible());
    await copy.click('#resume');
    await live(copy);
  });
}

test('unavailable shared storage leaves manual reconnect usable after a refresh', async (t) => {
  const { page, host } = await setup(t);
  await enter(page, await host('code'));
  await live(page);
  await page.addInitScript(() => {
    Object.defineProperty(window, 'localStorage', { get() { throw new Error(); } });
  });
  const sockets = [];
  page.on('websocket', () => sockets.push(true));
  await page.reload();
  await page.locator('#resume').waitFor();
  await until('old desktop released', async () => !await host('active'));
  assert.equal(sockets.length, 0);
  await page.click('#resume');
  await live(page);
});
test('rapid foreground returns regain control with a live Host', async (t) => {
  const { page, host } = await setup(t);
  await enter(page, await host('code'));
  const stage = page.locator('#stage.controlling');
  await stage.waitFor();
  await page.evaluate(() => {
    for (const value of [true, false, true, false]) {
      Object.defineProperty(document, 'hidden', { configurable: true, value });
      document.dispatchEvent(new Event('visibilitychange'));
    }
    if (document.querySelector('#stage.controlling')) throw Error('stale input');
  });
  await stage.waitFor();
});

for (const replace of [false, true]) {
  test(`${replace ? 'replacement' : 'ending'} aborts a stalled end notice before releasing the lock`, async (t) => {
    const { page, host } = await setup(t);
    await enter(page, await host('code'));
    await live(page);
    await page.click('#leave');
    await until('old desktop released', async () => !await host('active'));
    await page.evaluate(async () => {
      const { Client } = await import(new URL('./wasm/deskpane_web.js', document.querySelector('script[src$="main.js"]').src));
      const { held } = await navigator.locks.query();
      const { name } = held.find((lock) => lock.name.startsWith('deskpane-visit-'));
      window.ownsOld = async () => (await navigator.locks.query()).held.some((lock) => lock.name === name);
      const { retryClock } = await import(new URL('./reconnect.js', document.querySelector('script[src$="main.js"]').src));
      const schedule = retryClock.schedule;
      retryClock.schedule = (fn, ms) => {
        if (ms === 5000) { window.deadline = fn; return; }
        return schedule(fn, ms);
      };
      Client.prototype.end_visit = function () {
        this.abort = () => { window.aborted = true; };
        window.started = true;
        return new Promise(() => {});
      };
    });
    if (replace) await enter(page, await host('code'));
    else await page.click('#end');
    await page.waitForFunction(() => window.started);
    assert.ok(await page.evaluate(() => window.ownsOld()));
    assert.equal(await page.evaluate(() => typeof window.deadline), 'function');
    await page.evaluate(() => window.deadline());
    await page.waitForFunction(async () => window.aborted && !await window.ownsOld());
    if (replace) {
      await live(page);
      await page.click('#leave');
    } else await problem(page, /Visit removed from this tab.*could not notify the Host/);
    assert.ok(await page.isEnabled('#submit'));
    assert.equal((await records(page)).length, replace ? 1 : 0);
  });
}

for (const fail of [false, true]) {
  test(`ending preserves the local cleanup warning when notification ${fail ? 'fails' : 'succeeds'}`, async (t) => {
    const { page, host } = await setup(t);
    await enter(page, await host('code'));
    await live(page);
    await page.click('#leave');
    await page.evaluate(async ({ storage, fail }) => {
      const { Client } = await import(new URL('./wasm/deskpane_web.js', document.querySelector('script[src$="main.js"]').src));
      const remove = Storage.prototype.removeItem;
      Storage.prototype.removeItem = function (key) {
        if (key === storage) throw Error();
        return remove.call(this, key);
      };
      Client.prototype.end_visit = async () => { if (fail) throw Error(); };
    }, { storage, fail });
    await page.click('#end');
    await page.waitForFunction(() => !document.querySelector('#submit').disabled);
    const check = async () => {
      const text = await page.innerText('#problem');
      assert.match(text, /could not remove the visit/);
      assert.match(text, fail ? /could not notify the Host/ : /sent to the Host/);
      assert.doesNotMatch(text, /forgot the visit/);
    };
    await check();
    await page.evaluate(() => { location.hash = 'id=482913053&key=ABCDEF'; });
    await page.waitForFunction(() => !location.hash && document.querySelector('#code').value);
    await check();
  });
}

for (const offline of [false, true]) {
  test('ending warns when the fallback clears the entire visit list with the Host ' + (offline ? 'offline' : 'online'), async (t) => {
    const second = await startHost();
    t.after(() => second.stop());
    await second('fixture');
    const { page, host, route } = await setup(t, { second });
    for (const target of [host, second]) {
      if (target === second) {
        await page.evaluate((key) => {
          const saved = JSON.parse(sessionStorage.getItem(key));
          saved[0].name = 'Remaining Host';
          sessionStorage.setItem(key, JSON.stringify(saved));
        }, storage);
        route(await second('record'));
        await page.reload();
        await home(page);
      }
      await enter(page, await target('code'));
      await live(page);
      await page.click('#leave');
      await until('desktop released', async () => !await target('active'));
    }
    assert.equal((await records(page)).length, 2);
    await page.evaluate(async ({ key, offline }) => {
      if (offline) {
        const { Client } = await import(new URL('./wasm/deskpane_web.js', document.querySelector('script[src$="main.js"]').src));
        Client.prototype.end_visit = async () => { throw Error(); };
      }
      const set = Storage.prototype.setItem;
      Storage.prototype.setItem = function (k, v) {
        if (k === key) {
          Storage.prototype.setItem = set;
          throw Error('quota');
        }
        return set.call(this, k, v);
      };
    }, { key: storage, offline });
    await page.click('#end');
    await page.waitForFunction(() => !document.querySelector('#submit').disabled);
    assert.deepEqual(await records(page), []);
    assert.match(await page.innerText('#problem'), /visit list was cleared.*other visits.*reload/i);
    assert.match(await page.innerText('#problem'), offline ? /could not notify the Host/ : /sent to the Host/);
    assert.equal((await host('sessions')).length, 1);
    await page.click('#resume');
    await live(page);
    await page.click('#leave');
    assert.equal((await records(page))[0].name, 'Remaining Host');
    const text = await page.innerText('#problem');
    if (offline) {
      assert.match(text, /could not notify the Host.*Test Host/);
      assert.doesNotMatch(text, /Remaining Host|reload|cleared|removed/i);
    } else assert.equal(text, '');
  });
}

test('an unanswered end notice survives a new link until dismissed', async (t) => {
  const { page, host } = await setup(t);
  await enter(page, await host('code'));
  await live(page);
  await page.click('#leave');
  await page.evaluate(async () => {
    const { Client } = await import(new URL('./wasm/deskpane_web.js', document.querySelector('script[src$="main.js"]').src));
    Client.prototype.end_visit = async () => { throw Error(); };
  });
  await page.click('#end');
  await problem(page, /could not notify the Host/);
  await page.evaluate(() => { location.hash = 'id=482913053&key=ABCDEF'; });
  await page.waitForFunction(() => !location.hash && document.querySelector('#code').value);
  assert.match(await page.innerText('#problem'), /could not notify the Host/);
  await page.click('#end-dismiss');
  assert.equal(await page.textContent('#problem'), '');
  assert.equal((await page.inputValue('#code')).replace('-', ''), 'ABCDEF');
});

test('a directory cooldown counts down without shortening the requested wait or retrying', async (t) => {
  const { page } = await setup(t);
  await page.evaluate(() => {
    let now = 4500;
    performance.now = () => now;
    window.advance = (ms) => { now += ms; };
    window.calls = 0;
    window.fetch = async () => {
      window.calls++;
      return Response.json({ error: 'limited' }, { status: 429, headers: { 'Retry-After': '3661' } });
    };
  });
  await enter(page, 'ABCDEF');
  await problem(page, /Too many lookups/);
  assert.match(await page.innerText('#problem'), /1:01:01/);
  const onReturn = await page.evaluate(() => {
    const wall = Date.now();
    Date.now = () => wall + 7_200_000;
    window.advance(3660999);
    Object.defineProperty(document, 'hidden', { configurable: true, value: false });
    document.dispatchEvent(new Event('visibilitychange'));
    return document.querySelector('#problem').textContent;
  });
  assert.match(onReturn, /0:01/);
  await enter(page, 'ABCDEF');
  assert.equal(await page.evaluate(() => window.calls), 1);
  await page.evaluate(() => window.advance(1));
  await page.waitForFunction(() => !document.querySelector('#problem').textContent.includes('0:01'));
  assert.equal(await page.evaluate(() => window.calls), 1);
  await enter(page, 'ABCDEF');
  await problem(page, /1:01:01/);
  assert.equal(await page.evaluate(() => window.calls), 2);
});

test('an interrupted guest sees when a fresh code may be needed during recovery', async (t) => {
  const { page, host } = await setup(t);
  await page.evaluate(async () => {
    const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
    const { open } = RelayTransport.prototype;
    RelayTransport.prototype.open = async function (options) {
      if (options.automatic) return new Promise(() => {});
      const link = await open.call(this, options);
      const { listen } = link;
      link.listen = (on) => { window.drop = () => on.closed(false); return listen(on); };
      return link;
    };
  });
  await enter(page, await host('code'));
  await live(page);
  await page.evaluate(() => window.drop());
  assert.match(await page.innerText('#cover-text'), /remote access.*new code/);
});

test('paired browser releases held input on WebRTC fallback and short-id visit works with STUN disabled', async (t) => {
  if (!direct) return t.skip('direct WebRTC browser check runs on Chrome');
  const { page, host } = await setup(t, { paired: true });
  await page.evaluate(async () => {
    window.iceServersSeen = [];
    window.enableFullIce = false;
    window.fallbackStats = { stops: 0, relayFrames: 0 };
    const Orig = window.RTCPeerConnection;
    window.RTCPeerConnection = class extends Orig {
      constructor(opts) {
        window.iceServersSeen.push(opts?.iceServers ?? []);
        // Always isolate the test peer from external STUN even if config regresses.
        super({ ...opts, iceServers: [] });
        window.lastPeer = this;
      }
    };
    const { RelayTransport } = await import(new URL('./transport.js', document.querySelector('script[src$="main.js"]').src));
    const { open } = RelayTransport.prototype;
    RelayTransport.prototype.open = async function (...args) {
      const link = await open.apply(this, args);
      if (window.enableFullIce) {
        if (link.welcome.capabilities.webrtc_ice !== false) throw new Error('expected isolated full ICE');
        link.welcome.capabilities.webrtc_ice = true;
      }
      const { send, listen } = link;
      link.send = (type, payload) => {
        if (type === 'rtc_stop') window.fallbackStats.stops++;
        return send(type, payload);
      };
      link.listen = (on) => listen({
        ...on,
        video(frame) {
          window.fallbackStats.relayFrames++;
          return on.video(frame);
        },
      });
      return link;
    };
  });
  const mediaPath = () => page.evaluate(() => {
    const terms = [...document.querySelectorAll('#stats dt')];
    const row = terms.find((dt) => dt.textContent.trim() === 'Media path');
    return row?.nextElementSibling?.textContent?.trim() ?? '';
  });
  const stunRow = () => page.evaluate(() => {
    const terms = [...document.querySelectorAll('#stats dt')];
    const row = terms.find((dt) => dt.textContent.trim() === 'STUN');
    return row?.nextElementSibling?.textContent?.trim() ?? '';
  });

  // 1) Paired browser upgrades to WebRTC Direct LAN, gates & releases held key on fallback,
  //    delivers real relay video frames and input after fallback, and keeps pairing intact.
  await pair(page, host);
  await page.click('#more');
  await until('paired direct media path', async () => (await mediaPath()) === 'Direct · LAN');
  await page.click('#more');
  await page.locator('#stage.controlling').waitFor();
  await page.focus('#stage');
  await page.keyboard.down('KeyW');
  await until('paired direct key down', async () => (await host('inputs')).join().includes('KeyW, pressed: true'));
  await page.evaluate(() => { window.fallbackStats = { stops: 0, relayFrames: 0 }; window.lastPeer.close(); });
  await until('paired key released on fallback', async () => (await host('inputs')).join().includes('KeyW, pressed: false'));
  await page.keyboard.up('KeyW');
  await page.locator('#stage.controlling').waitFor();
  await page.click('#more');
  await until('paired relay media path and frames', async () => (await mediaPath()) === 'Encrypted relay'
    && (await page.evaluate(() => window.fallbackStats.stops >= 1 && window.fallbackStats.relayFrames >= 2)));
  const beforePaired = await barcode(page);
  await until('paired relay canvas moves', async () => (await barcode(page)) !== beforePaired);
  await page.click('#leave');
  await until('paired left cleanly', async () => !await host('active'));
  assert.equal((await savedBrowsers(host)).length, 1);

  // 2) Short-id temporary visit with full ICE enabled + deployment meta stun=off passes empty
  //    iceServers while preserving Direct LAN, real relay video fallback, input recovery, and cleanup.
  await page.evaluate(() => {
    window.enableFullIce = true;
    const meta = document.querySelector('meta[name="stun"]');
    if (meta) meta.setAttribute('content', 'off');
  });
  await enter(page, await host('code'));
  await live(page);
  await page.click('#more');
  await until('guest direct media path and stun off', async () => (await mediaPath()) === 'Direct · LAN' && (await stunRow()) === 'Off');
  assert.deepEqual(await page.evaluate(() => window.iceServersSeen.at(-1)), []);
  await page.evaluate(() => { window.fallbackStats = { stops: 0, relayFrames: 0 }; window.lastPeer.close(); });
  await until('guest relay media path and frames', async () => (await mediaPath()) === 'Encrypted relay'
    && (await page.evaluate(() => window.fallbackStats.stops >= 1 && window.fallbackStats.relayFrames >= 2)));
  const beforeGuest = await barcode(page);
  await until('guest relay canvas moves', async () => (await barcode(page)) !== beforeGuest);
  await page.click('#more');
  await page.locator('#stage.controlling').waitFor();
  await page.focus('#stage');
  await page.keyboard.press('KeyA');
  await until('guest relay input reaches host', async () => (await host('inputs')).join().includes('KeyA, pressed: false'));
  await page.click('#more');
  await page.click('#end-live');
  await until('guest ended cleanly', async () => !(await host('sessions')).length && !await host('active'));
});
