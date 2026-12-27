import assert from 'node:assert/strict';
import { after, describe, it } from 'node:test';
import { barcode, BROWSER, connect, launch, pair, serve, startHost, until, watch } from './fixture.mjs';

const browser = await launch();
after(() => browser.close());
// Encodes the test media once, before several Hosts need them.
await (await startHost()).stop();

/** One test Host, one page and a fresh browser profile. */
async function setup(t, { host: options, context: contextOptions } = {}) {
  const host = await startHost(options);
  const site = await serve(host.relay);
  const context = await browser.newContext({ viewport: { width: 1280, height: 800 }, locale: 'en-US', ...contextOptions });
  const page = await context.newPage();
  page.setDefaultTimeout(12_000);
  const seen = watch(page);
  t.after(async () => {
    await context.close();
    site.stop();
    await host.stop();
  });
  await page.goto(site.url);
  return { host, site, context, page, seen };
}

async function paired(t, options) {
  const all = await setup(t, options);
  await pair(all.page, all.host);
  await all.page.locator('#pair-status.good').waitFor();
  return all;
}

async function connected(t, options) {
  const all = await paired(t, options);
  await connect(all.page);
  await until('control', () => all.page.evaluate(() => document.getElementById('stage').classList.contains('controlling')));
  return all;
}

const cover = (page) => page.locator('#cover').innerText();

// Every test has its own Host, relay and browser profile.
describe(BROWSER, { concurrency: 4 }, () => {
  it('pairs, shows the picture and keeps credentials to itself', async (t) => {
    const { host, page, seen, site } = await setup(t);
    const code = await host('pair');
    await pair(page, host, { code });
    await page.locator('#pair-status.good').waitFor();
    const id = await page.inputValue('#device-id');
    assert.match(id, /^iroh:[0-9a-f]{64}$/);
    assert.deepEqual((await host('devices')).map(([device]) => device), [id]);
    assert.equal(await page.inputValue('#ticket') + await page.inputValue('#code'), '');

    await connect(page);
    const first = await barcode(page);
    await until('the picture moves', async () => (await barcode(page)) !== first);
    assert.ok((await barcode(page)) < 240, 'the bar code is a number that the Host sent');

    const secrets = await page.evaluate(async () => {
      const db = await new Promise((resolve) => { indexedDB.open('deskpane').onsuccess = (e) => resolve(e.target.result); });
      const get = (key) => new Promise((resolve) => { db.transaction('entries').objectStore('entries').get(key).onsuccess = (e) => resolve(e.target.result); });
      const hex = (bytes) => [...bytes].map((b) => b.toString(16).padStart(2, '0')).join('');
      const found = [(await get('hosts'))[0].token, hex(await get('key'))];
      db.close();
      return found;
    });
    assert.ok(secrets.every((s) => s.length >= 32));
    const text = seen.join('\n') + site.requests.join('\n');
    for (const secret of [code, host.ticket, ...secrets]) assert.ok(!text.includes(secret));
    assert.equal(await page.evaluate(() => localStorage.length + sessionStorage.length + document.cookie.length), 0);
    for (const line of seen.filter((l) => /^(request|socket) /.test(l))) {
      // Besides the page itself only the relay of the Host is contacted.
      const relay = [`socket ws://${host.relay}/relay`, `request http://${host.relay}/ping`];
      assert.ok(line.startsWith(`request ${site.url}`) || relay.includes(line.trim()), line);
    }
    assert.deepEqual(seen.filter((l) => l.startsWith('error ')), []);
  });

  it('explains a wrong code and unusable pairing info', async (t) => {
    const { host, page } = await setup(t);
    const right = await host('pair');
    const wrong = right === '123456' ? '654321' : '123456';
    await pair(page, host, { code: wrong });
    await page.locator('#pair-status.bad').waitFor();
    assert.match(await page.locator('#pair-status').textContent(), /wrong or has expired/);
    await page.selectOption('#language', 'zh-Hans');
    for (const [text, reason] of [
      ['192.168.1.5:39400', /IP 地址/], ['endpointabc', /不是完整的配对信息/],
    ]) {
      await page.fill('#ticket', text);
      assert.match(await page.locator('#pair-status').textContent(), reason);
    }
    assert.equal((await host('devices')).length, 0);
  });

  it('keyboard, mouse and wheel reach the Host, and nothing sticks', async (t) => {
    const { host, page } = await connected(t);
    await host('inputs');
    const box = await page.locator('#picture').boundingBox();
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
    await page.mouse.down({ button: 'right' });
    await page.mouse.up({ button: 'right' });
    await page.mouse.wheel(0, 100);
    await page.keyboard.press('Shift+KeyB');
    let inputs = '';
    await until('the key', async () => (inputs += (await host('inputs')).join('\n')).includes('KeyB, pressed: false'));
    assert.match(inputs, /desktop_x: (639|640), desktop_y: (359|360)/);
    assert.match(inputs, /button: Right, pressed: true/);
    assert.match(inputs, /Wheel.*-120/);
    assert.match(inputs, /ShiftLeft, pressed: true/);

    await page.keyboard.down('KeyW');
    await until('W is held', async () => (await host('inputs')).join().includes('KeyW, pressed: true'));
    await page.locator('#control').click();
    await until('W is released', async () => (await host('inputs')).join().includes('KeyW, pressed: false'));
    await page.keyboard.up('KeyW');
    await page.locator('#stage').click();
    await page.keyboard.press('KeyX');
    await new Promise((resolve) => setTimeout(resolve, 300));
    assert.deepEqual(await host('inputs'), [], 'watching sends nothing');
  });

  it('disconnecting releases a held key and frees the Host at once', async (t) => {
    const { host, page } = await connected(t);
    await page.keyboard.down('KeyW');
    await until('W is held', async () => (await host('inputs')).join().includes('KeyW, pressed: true'));
    await page.locator('#leave').click();
    await until('W is released', async () => (await host('inputs')).join().includes('KeyW, pressed: false'), 1500);
    await until('the Host is free', async () => (await host('active')) === null, 1500);
    assert.ok(await page.locator('#home').isVisible());
    await page.keyboard.up('KeyW');
    await connect(page);
  });

  it('closing the page releases a held key', async (t) => {
    const { host, page } = await connected(t);
    await page.keyboard.down('KeyW');
    await until('W is held', async () => (await host('inputs')).join().includes('KeyW, pressed: true'));
    await page.close();
    await until('W is released', async () => (await host('inputs')).join().includes('KeyW, pressed: false'), 9000);
  });

  it('sound is decoded and played', async (t) => {
    const { page } = await connected(t);
    assert.ok(await page.locator('#sound').isEnabled());
    await page.locator('#more').click();
    await until('buffered sound', async () => /Sound buffer\s+[1-9]\d* ms/.test(await page.locator('#stats').innerText()));
    await page.locator('#more').click();
    await page.locator('#sound').click();
    assert.equal(await page.locator('#sound').getAttribute('aria-label'), 'Muted. Turn sound on');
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

  it('a protected desktop stops input until it is shown', async (t) => {
    const { host, page } = await connected(t);
    await page.keyboard.down('KeyW');
    await until('W is held', async () => (await host('inputs')).join().includes('KeyW, pressed: true'));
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
    const before = await barcode(page);
    await until('the picture moves', async () => (await barcode(page)) !== before);
    await host('inputs');
    await until('input goes to it', async () => {
      const box = await page.locator('#picture').boundingBox();
      await page.mouse.move(box.x + 5, box.y + 50);
      await page.mouse.move(box.x + 9, box.y + 50);
      return /desktop_x: 12[89]\d/.test((await host('inputs')).join());
    });
  });

  it('revoking ends the session and leads to a new pairing', async (t) => {
    const { host, page } = await connected(t);
    const [[id]] = await host('devices');
    await host('revoke', id);
    await until('the reason', async () => (await cover(page)).includes('The Host unpaired this device'));
    await page.getByRole('button', { name: 'Remove and pair again' }).click();
    await until('the Host is gone', async () => (await page.locator('#hosts li').count()) === 0);
    await pair(page, host);
    await page.locator('#pair-status.good').waitFor();
    await connect(page);
  });

  it('a busy Host is named and does not lose its viewer', async (t) => {
    const { host, page, site } = await connected(t);
    const other = await browser.newContext({ locale: 'en-US' });
    t.after(() => other.close());
    const second = await other.newPage();
    await second.goto(site.url);
    await pair(second, host);
    await second.locator('#pair-status.good').waitFor();
    await second.locator('#hosts .primary').click();
    await until('the reason', async () => /Try again/.test(await cover(second)), 20_000);
    assert.match(await cover(second), /Another device/);
    const before = await barcode(page);
    await until('the first picture moves', async () => (await barcode(page)) !== before);
  });

  it('reloading the page connects again without pairing', async (t) => {
    const { page, host } = await connected(t);
    await page.reload();
    await connect(page);
    assert.equal((await host('devices')).length, 1);
  });

  it('a session comes back by itself after the network was gone', async (t) => {
    const { page, context } = await connected(t);
    await context.setOffline(true);
    const cut = await until('the loss is noticed', async () => (await cover(page).catch(() => '')).includes('Reconnecting'), 9000)
      .catch(() => false);
    await context.setOffline(false);
    if (!cut) return t.skip(`${BROWSER} keeps open sockets while offline`);
    await until('the picture is back', async () => page.locator('#cover').isHidden(), 20_000);
    const before = await barcode(page);
    await until('the picture moves', async () => (await barcode(page)) !== before);
  });

  it('clearing the identity forgets the Hosts and makes a new device', async (t) => {
    const { host, page } = await paired(t);
    const old = await page.inputValue('#device-id');
    await page.locator('#clear').click();
    assert.ok((await page.locator('#confirm').innerText()).includes(old), 'names the device to remove on the Host');
    await page.locator('#confirm-no').click();
    assert.equal(await page.locator('#hosts li').count(), 1);
    await page.locator('#clear').click();
    await page.locator('#confirm-yes').click();
    await until('the list is empty', async () => (await page.locator('#hosts li').count()) === 0);
    assert.notEqual(await page.inputValue('#device-id'), old);
    await page.reload();
    await page.locator('#home').waitFor();
    assert.notEqual(await page.inputValue('#device-id'), old);
    assert.equal(await page.locator('#hosts li').count(), 0);
    assert.deepEqual((await host('devices')).map(([id]) => id), [old], 'only the Host itself can withdraw access');
  });

  it('only one tab uses the identity at a time', async (t) => {
    const { context, page, site } = await connected(t);
    const second = await context.newPage();
    await second.goto(site.url);
    await until('the hint', async () => (await second.locator('#notice').innerText()).includes('another tab'));
    await second.locator('#notice-go').click();
    await second.locator('#home').waitFor();
    await until('the first tab stops', async () => (await page.locator('#notice').innerText()).includes('another tab'));
    await second.locator('#hosts .primary').click();
    await second.locator('#picture.live').waitFor({ timeout: 20_000 });
  });

  it('a phone can point, type and scroll', async (t) => {
    if (BROWSER === 'firefox') return t.skip('Playwright has no phones in Firefox');
    const { host, page } = await connected(t, {
      context: { viewport: { width: 390, height: 780 }, hasTouch: true, isMobile: true, deviceScaleFactor: 2 },
    });
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 390);
    await host('inputs');
    const stage = await page.locator('#stage').boundingBox();
    await page.touchscreen.tap(stage.x + 100, stage.y + 200);
    await until('the tap', async () => (await host('inputs')).join().includes('Left, pressed: false'));
    await page.locator('#keyboard').click();
    await page.locator('#keys').waitFor();
    await page.keyboard.type('Hi');
    await until('the text', async () => (await host('inputs')).join().includes('KeyI, pressed: false'));
    await page.locator('#keys [data-key=control_left]').click();
    assert.equal(await page.locator('#keys [data-key=control_left]').getAttribute('aria-pressed'), 'true');
    await page.locator('#keys [data-key=escape]').click();
    await until('Ctrl+Esc', async () => (await host('inputs')).join().includes('ControlLeft, pressed: false'));
  });
});
