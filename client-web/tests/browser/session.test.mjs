import assert from 'node:assert/strict';
import { after, describe, it } from 'node:test';
import { barcode, BROWSER, connect, enter, launch, serve, slowLine, startHost, until, watch } from './fixture.mjs';

const browser = await launch();
after(() => browser.close());
// Encodes the test media once, before several Hosts need them.
await (await startHost()).stop();

/** One test Host, one page and a fresh browser profile. */
async function setup(t, { host: options, context: contextOptions, from = browser } = {}) {
  const host = await startHost(options);
  const site = await serve(host.relay);
  const context = await from.newContext({ viewport: { width: 1280, height: 800 }, locale: 'en-US', ...contextOptions });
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

async function connected(t, options) {
  const all = await setup(t, options);
  await connect(all.page, await all.host('key'));
  await until('control', () => all.page.evaluate(() => document.getElementById('stage').classList.contains('controlling')));
  return all;
}

/**
 * A busy computer rebuilds the picture now and then, which pauses control for a
 * moment and rightly drops what is pressed meanwhile. Repeats `action` only if
 * that happened during it.
 */
async function undisturbed(page, action) {
  const turns = () => page.evaluate(() => {
    const stage = document.getElementById('stage');
    if (window.turns === undefined) {
      window.turns = 0;
      new MutationObserver(() => window.turns++).observe(stage, { attributeFilter: ['class'] });
    }
    return [window.turns, stage.classList.contains('controlling')].join();
  });
  for (let i = 0; i < 10; i++) {
    let before;
    await until('control', async () => (before = await turns()).endsWith('true'));
    await action();
    // Whatever was sent has arrived by then.
    await page.waitForTimeout(250);
    if (await turns() === before) return;
  }
  throw new Error('control never lasted');
}

async function holdW(page, host) {
  await undisturbed(page, async () => { await page.keyboard.up('KeyW'); await page.keyboard.down('KeyW'); });
  await until('W is held', async () => (await host('inputs')).join().includes('KeyW, pressed: true'));
}

const moves = async (page) => {
  const before = await barcode(page);
  await until('the picture moves', async () => (await barcode(page)) !== before);
};
const cover = (page) => page.locator('#cover').innerText();

// Every test has its own Host, relay and browser profile.
describe(BROWSER, { concurrency: 4 }, () => {
  it('one pasted key shows the picture and is kept nowhere', async (t) => {
    const { host, page, seen, site } = await setup(t);
    const key = await host('key');
    await page.locator('#home').waitFor();
    assert.equal(await page.locator('#home input').count(), 1, 'nothing else to fill in');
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
    await undisturbed(page, async () => {
      await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
      await page.mouse.down({ button: 'right' });
      await page.mouse.up({ button: 'right' });
      await page.mouse.wheel(0, 100);
      await page.keyboard.press('Shift+KeyB');
    });
    let inputs = '';
    await until('the key', async () => (inputs += (await host('inputs')).join('\n')).includes('KeyB, pressed: false'));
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
    let seen = '';
    const sent = async (text) => (seen += (await host('inputs')).join('\n')).includes(text);
    await undisturbed(page, async () => {
      await page.mouse.move(...bar);
      await sent('');
      seen = '';
      await page.mouse.down();
      await page.mouse.move(...middle, { steps: 3 });
      await until('the pointer', () => sent('desktop_x: 640'));
      await page.mouse.up();
      await page.mouse.down();
      await page.mouse.move(...bar, { steps: 3 });
      await page.mouse.up();
    });
    await until('the release', () => sent('Left, pressed: false'));
    await page.waitForTimeout(200);
    await sent('');
    assert.equal(seen.split('Left, pressed: true').length, 2, 'pressed once');
    assert.equal(seen.split('Left, pressed: false').length, 2, 'let go once');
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
    let seen = '';
    const sent = async (text) => (seen += (await host('inputs')).join('\n')).includes(text);
    const presses = () => seen.split('pressed: true').length - 1;

    await page.mouse.move(x, y);
    for (const first of ['paused', 'controlling']) {
      if (first === 'paused') {
        await pause();
        await page.mouse.down();
      } else {
        await undisturbed(page, async () => { await page.mouse.up(); await sent(''); seen = ''; await page.mouse.down(); });
        assert.ok(await sent('Left, pressed: true'));
        await pause();
      }
      await resume();
      await sent('');
      seen = '';
      await undisturbed(page, async () => { await page.mouse.move(x, y); await page.mouse.move(x + 40, y, { steps: 4 }); });
      assert.ok(await sent('desktop_x'));
      await page.mouse.up();
      await page.waitForTimeout(200);
      await sent('');
      assert.equal(presses(), 0, seen);
      await undisturbed(page, async () => { await sent(''); seen = ''; await page.mouse.click(x, y); });
      assert.ok(await sent('Left, pressed: false'));
      assert.equal(presses(), 1);
      seen = '';
    }

    // Only Chrome lets a test hold a finger down.
    if (BROWSER !== 'chrome') return;
    await page.locator('#more').click();
    await page.locator('#touch').selectOption('direct');
    await page.locator('#more').click();
    const cdp = await context.newCDPSession(page);
    const touch = (type, ...points) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints: points.map(([px, py], id) => ({ x: px, y: py, id })) });
    for (const move of [false, true]) {
      await pause();
      await touch('touchStart', [x, y]);
      await resume();
      await sent('');
      seen = '';
      if (move) for (const way of [20, 40, 60]) await touch('touchMove', [x + way, y]);
      await touch('touchEnd');
      await page.waitForTimeout(700);
      await sent('');
      assert.equal(presses(), 0, seen);
      await undisturbed(page, async () => { await sent(''); seen = ''; await touch('touchStart', [x, y]); await touch('touchEnd'); });
      assert.ok(await sent('Left, pressed: false'));
      assert.equal(presses(), 1);
    }

    // Both fingers of one event arrive one after the other.
    await undisturbed(page, async () => {
      await sent('');
      seen = '';
      await touch('touchStart', [x, y - 60], [x, y]);
      for (const way of [20, 40, 60]) await touch('touchMove', [x, y - 60 + way], [x, y + way]);
      await touch('touchEnd');
    });
    assert.ok(await sent('Wheel'));
    assert.deepEqual(await page.locator('#picture').boundingBox(), picture, 'the picture was not zoomed');
    await touch('touchStart', [x, y - 60], [x, y]);
    for (const way of [20, 40, 60]) await touch('touchMove', [x, y - 60], [x, y + way]);
    await touch('touchEnd');
    assert.ok((await page.locator('#picture').boundingBox()).width > picture.width * 1.5, 'one finger at rest still zooms');
  });

  it('a key held in the typing field does not type on after a pause', async (t) => {
    const { host, page, context } = await connected(t);
    const click = (id) => page.evaluate((name) => document.getElementById(name).click(), id);
    const controlling = (on) => until(`control ${on}`, () => page.evaluate(
      (wanted) => document.getElementById('stage').classList.contains('controlling') === wanted, on));
    await click('keyboard');
    let seen = '';
    const sent = async (text) => (seen += (await host('inputs')).join('\n')).includes(text);
    for (const [key, name] of [['a', 'KeyA'], ['Backspace', 'Backspace']]) {
      const count = () => seen.split(`${name}, pressed: true`).length - 1;
      const twice = async () => {
        await page.keyboard.up(key);
        await sent('');
        seen = '';
        await page.keyboard.down(key);
        await page.keyboard.down(key);
      };
      await undisturbed(page, twice);
      await sent('');
      assert.equal(count(), 2, 'the key and its repeat');
      await click('control');
      await controlling(false);
      await page.keyboard.down(key);
      await click('control');
      await controlling(true);
      await sent('');
      seen = '';
      await page.keyboard.down(key);
      await page.keyboard.down(key);
      await page.waitForTimeout(200);
      await sent('');
      assert.equal(count(), 0, seen);
      assert.ok(await page.locator('#typing').evaluate((node) => node === document.activeElement));
      await undisturbed(page, twice);
      await page.keyboard.up(key);
      await sent('');
      assert.equal(count(), 2, 'a new press and its repeat');
      seen = '';
    }
    // Only Chrome lets a test compose text like an input method.
    if (BROWSER !== 'chrome') return;
    const cdp = await context.newCDPSession(page);
    await undisturbed(page, async () => {
      await sent('');
      seen = '';
      await cdp.send('Input.imeSetComposition', { text: 'x', selectionStart: 1, selectionEnd: 1 });
      await cdp.send('Input.imeSetComposition', { text: 'xy', selectionStart: 2, selectionEnd: 2 });
      await page.waitForTimeout(100);
      await sent('');
      assert.equal(seen, '', 'nothing is typed while composing');
      await cdp.send('Input.insertText', { text: 'xy' });
    });
    await sent('');
    assert.deepEqual([...seen.matchAll(/(\w+), pressed: true/g)].map(([, name]) => name), ['KeyX', 'KeyY']);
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
    await page.locator('#keys [data-key=meta_left]').click();
    await page.keyboard.type('r');
    let seen = '';
    await until('Win+R', async () => (seen += (await host('inputs')).join('\n')).includes('MetaLeft, pressed: false'));
    assert.deepEqual([...seen.matchAll(/(\w+), pressed: (\w+)/g)].map(([, key, down]) => `${key} ${down}`),
      ['MetaLeft true', 'KeyR true', 'KeyR false', 'MetaLeft false']);
    await page.locator('#keyboard').click();

    await page.locator('#more').click();
    await page.locator('#touch').selectOption('direct');
    const picture = await page.locator('#picture').boundingBox();
    await page.locator('#more').click();
    await undisturbed(page, async () => {
      await host('inputs');
      await page.touchscreen.tap(stage.x + 100, picture.y - 20);
      await page.touchscreen.tap(picture.x + picture.width / 2, picture.y + picture.height / 2);
    });
    seen = (await host('inputs')).join('\n');
    assert.ok(seen.includes('Left, pressed: false'));
    assert.equal(seen.split('Left, pressed: true').length, 2, seen);
    assert.match(seen, /desktop_x: 6[34]\d/);
  });
});
