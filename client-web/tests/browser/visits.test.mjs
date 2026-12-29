import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { acknowledge, BROWSER, firstPicture, launch, serve, startHost, until, watch } from './fixture.mjs';

const browser = await launch();
after(() => browser.close());
const number = '482913053';
const storage = 'deskpane.visits.v1';
const records = (page) => page.evaluate((key) => JSON.parse(sessionStorage.getItem(key) ?? '[]'), storage);
const live = (page) => page.locator('#picture.live').waitFor();
const home = (page) => page.locator('#home').waitFor();
const problem = (page, text) => page.locator('#problem').filter({ hasText: text }).waitFor();

async function setup(t, { paired = false, start = true, second } = {}) {
  const host = await startHost({ paired });
  await host('fixture');
  let record = await host('record');
  const lookups = [];
  const site = await serve(host.relay, (req, res) => {
    lookups.push({ path: req.url, referrer: req.headers.referer });
    res.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify(record));
  }, second ? [second.relay] : []);
  const context = await browser.newContext({ locale: 'en-US' });
  t.after(async () => {
    await context.close();
    site.stop();
    await host.stop();
  });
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
  const seen = watch(page);
  if (start) {
    await page.goto(site.url);
    await home(page);
  }
  return { page, context, host, site, seen, lookups, route: (next) => { record = next; } };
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

test('check digits, refusal before proof, wrong code, unsupported pairing and storage failure', async (t) => {
  const { page, host, lookups } = await setup(t);
  const code = await host('code', 'long');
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
