import assert from "node:assert/strict";
import { test } from "node:test";
import { DAY, MINUTE, RELAY, START, newHost, start } from "./directory.mjs";

const FIRST = "482913053";
const SECOND = "223456781";
const THIRD = "100000006";

async function directoryFor(t, vars) {
  const directory = await start(vars);
  t.after(() => directory.stop());
  return directory;
}

const errorOf = ({ status, body }) => [status, body.error];

test("a Host gets a number and is found by number and by key", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  await directory.control({ draws: [FIRST] });
  const report = await directory.register(host);
  assert.equal(report.status, 200);
  assert.equal(report.number, FIRST);
  assert.deepEqual((await directory.number(FIRST)).body, { record: report.sent });
  // The number is missing here on purpose.
  assert.deepEqual((await directory.key(host)).body, { record: report.sent });

  await directory.pass(MINUTE);
  const relay = "https://other.example.org/";
  const again = await directory.register(host, { relay });
  assert.equal(again.number, FIRST);
  assert.deepEqual((await directory.number(FIRST)).body, { record: again.sent });

  assert.deepEqual(errorOf(await directory.number(SECOND)), [404, "not_found"]);
  assert.deepEqual(errorOf(await directory.key(newHost())), [404, "not_found"]);
});

test("a number that is taken or blocked is drawn again", async (t) => {
  const directory = await directoryFor(t);
  const [one, two, three] = [newHost(), newHost(), newHost()];
  await directory.control({ draws: [FIRST] });
  await directory.register(one);
  await directory.control({ draws: [FIRST, FIRST, SECOND] });
  assert.equal((await directory.register(two)).number, SECOND);

  await directory.pass(MINUTE);
  await directory.remove(two);
  await directory.control({ draws: [SECOND, FIRST, THIRD] });
  assert.equal((await directory.register(three)).number, THIRD);

  // Practically impossible with 90 million numbers, but it must not loop forever.
  await directory.control({ draws: Array(40).fill(FIRST) });
  const refused = await directory.register(newHost());
  assert.deepEqual([refused.status, refused.error], [503, "unavailable"]);
  assert.equal((await directory.control({})).left, 8);
  await directory.control({ draws: [] });
  assert.ok((await directory.register(newHost())).number);
});

test("many Hosts at once get different numbers", async (t) => {
  const directory = await directoryFor(t);
  await directory.control({ draws: Array(10).fill(FIRST) });
  const reports = await Promise.all(
    Array.from({ length: 10 }, () => directory.register(newHost())),
  );
  assert.equal(new Set(reports.map(({ number }) => number)).size, 10);
});

test("a repeated or older record is refused and does not reveal the number", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  const first = await directory.register(host);
  await directory.pass(2 * MINUTE);
  const second = await directory.register(host);

  for (const record of [first.sent, second.sent]) {
    const { status, body } = await directory.put({ record });
    assert.equal(status, 409);
    assert.deepEqual(body, { error: "conflict", time: directory.time + 1 });
  }
  const { status, body } = await directory.put({ record: second.sent, number: first.number });
  assert.deepEqual([status, Object.keys(body)], [409, ["error", "time"]]);
  assert.deepEqual((await directory.key(host)).body, { record: second.sent });
});

test("a record from before a removal does not bring the Host back", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  const report = await directory.register(host);
  await directory.pass(MINUTE);
  const removal = await directory.remove(host);
  assert.deepEqual([removal.status, removal.error], [200, undefined]);
  assert.equal((await directory.put({ record: report.sent })).body.error, "conflict");
  assert.equal((await directory.put({ record: removal.sent })).body.error, "conflict");
  assert.equal((await directory.number(report.number)).status, 404);
  assert.equal((await directory.key(host)).status, 404);

  // The protection must last as long as the clock check accepts the record.
  await directory.at(START + 10 * MINUTE);
  await directory.control({ alarm: true });
  assert.equal((await directory.put({ record: report.sent })).body.error, "conflict");
  await directory.pass(1);
  assert.equal((await directory.put({ record: report.sent })).body.error, "clock");
});

test("the cleanup after midnight keeps the mark of a removal that is still needed", async (t) => {
  const directory = await directoryFor(t);
  const midnight = Math.ceil(START / DAY) * DAY;
  await directory.at(midnight - MINUTE);
  const host = newHost();
  // The clock of this Host is fast, but within what is accepted.
  const report = await directory.register(host, { time: midnight + 8 * MINUTE });
  await directory.remove(host, { time: midnight + 8 * MINUTE + 1 });
  await directory.at(midnight + 10 * MINUTE);
  await directory.control({ alarm: true });
  assert.equal((await directory.put({ record: report.sent })).body.error, "conflict");
});

test("a wrong clock is refused with a time that works", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  for (const offset of [-10 * MINUTE - 1, 10 * MINUTE + 1, -START, 2 ** 53 - 1 - START]) {
    const report = await directory.register(host, { time: START + offset });
    assert.deepEqual([report.status, report.error, report.time], [400, "clock", START]);
  }
  // The largest time that fits the format.
  const largest = await directory.register(host, { time: 2n ** 64n - 1n });
  assert.deepEqual([largest.status, largest.error], [400, "clock"]);

  assert.equal((await directory.register(newHost(), { time: START - 10 * MINUTE })).status, 200);
  assert.equal((await directory.register(host, { time: START + 10 * MINUTE })).status, 200);

  // The Host had a clock that was fast. Its clock is right now, and the time in
  // the answer still leads to an accepted record.
  await directory.pass(2 * MINUTE);
  const refused = await directory.register(host);
  assert.deepEqual([refused.status, refused.error], [409, "conflict"]);
  assert.equal(refused.time, START + 10 * MINUTE + 1);
  assert.equal((await directory.register(host, { time: refused.time })).status, 200);
});

test("a suggested time just outside the window works a moment later", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  await directory.register(host, { time: START + 10 * MINUTE });
  const time = START + 10 * MINUTE + 1;
  const refused = await directory.change(host);
  assert.deepEqual([refused.error, refused.time], ["conflict", time]);
  const early = await directory.change(host, { time });
  assert.deepEqual([early.error, early.time], ["clock", time]);
  await directory.pass(1);
  assert.equal((await directory.change(host, { time })).status, 200);
});

test("a number expires after 180 days and is kept for its Host until day 365", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  await directory.control({ draws: [FIRST] });
  await directory.register(host);

  await directory.at(START + 180 * DAY - 1);
  assert.equal((await directory.number(FIRST)).status, 200);
  assert.equal((await directory.key(host)).status, 200);
  await directory.at(START + 180 * DAY);
  assert.equal((await directory.number(FIRST)).status, 404);
  assert.equal((await directory.key(host)).status, 404);

  await directory.at(START + 365 * DAY - 1);
  await directory.control({ alarm: true, draws: [FIRST, SECOND] });
  assert.equal((await directory.register(newHost())).number, SECOND);
  assert.equal((await directory.register(host)).number, FIRST);
  assert.equal((await directory.number(FIRST)).status, 200);
});

for (const cleaned of [false, true]) {
  test(`a number is free after 365 days, ${cleaned ? "after" : "before"} the daily cleanup`, async (t) => {
    const directory = await directoryFor(t);
    const [host, other] = [newHost(), newHost()];
    await directory.control({ draws: [FIRST] });
    await directory.register(host);
    await directory.at(START + 365 * DAY);
    await directory.control({ alarm: cleaned, draws: [FIRST] });
    assert.equal((await directory.register(other)).number, FIRST);
    await directory.control({ draws: [SECOND] });
    assert.equal((await directory.register(host, { wanted: FIRST })).number, SECOND);
    assert.equal((await directory.sql("SELECT * FROM host")).length, 2);
  });
}

test("a Host that returns after its year gets its number only if it asks for it", async (t) => {
  const directory = await directoryFor(t);
  const [host, other] = [newHost(), newHost()];
  await directory.control({ draws: [FIRST, SECOND] });
  await directory.register(host);
  await directory.register(other);
  await directory.at(START + 365 * DAY);
  await directory.control({ draws: [THIRD] });
  assert.equal((await directory.register(host)).number, THIRD);
  assert.equal((await directory.register(other, { wanted: SECOND })).number, SECOND);
});

test("a changed number is replaced at once and blocked for 365 days", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  await directory.control({ draws: [FIRST] });
  await directory.register(host);
  await directory.control({ draws: [FIRST, SECOND] });
  // Without waiting for the minute between two reports. The wanted number is ignored.
  const changed = await directory.change(host, { time: START + 1, wanted: THIRD });
  assert.equal(changed.number, SECOND);
  assert.equal((await directory.number(FIRST)).status, 404);
  assert.deepEqual((await directory.number(SECOND)).body, { record: changed.sent });

  // Free at the first 00:00 UTC after 365 days.
  await directory.at(Math.ceil((START + 365 * DAY) / DAY) * DAY - 1);
  await directory.control({ alarm: true });
  assert.notEqual((await directory.register(newHost(), { wanted: FIRST })).number, FIRST);
  await directory.pass(1);
  await directory.control({ alarm: true });
  assert.equal((await directory.sql("SELECT * FROM retired")).length, 0);
  assert.equal((await directory.register(newHost(), { wanted: FIRST })).number, FIRST);
});

test("a Host can change its number three times a day, also by removing itself", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  const numbers = new Set([(await directory.register(host)).number]);
  const step = async (operation) => {
    await directory.pass(1000);
    return directory.report(host, operation);
  };
  numbers.add((await step(2)).number);
  numbers.add((await step(2)).number);
  assert.equal((await step(3)).status, 200);
  const third = await step(1);
  numbers.add(third.number);
  assert.equal(numbers.size, 4);

  const refused = await step(2);
  assert.deepEqual([refused.status, refused.error], [429, "limited"]);
  assert.equal(Number(refused.headers.get("retry-after")), 12 * 3600 - 5);
  assert.equal((await directory.number(third.number)).status, 200);
  await step(3);
  assert.equal((await step(1)).error, "limited");
  // Neither does the cleanup reset the count on the same day.
  await directory.pass(20 * MINUTE);
  await directory.control({ alarm: true });
  assert.equal((await step(1)).error, "limited");

  await directory.at(Math.ceil(START / DAY) * DAY);
  assert.equal((await directory.register(host)).status, 200);
  assert.equal((await directory.change(host, { time: directory.time + 1 })).status, 200);
});

for (const cleaned of [true, false]) {
  test(`the day after a removal has three changes, cleanup ${cleaned ? "done" : "late"}`, async (t) => {
    const directory = await directoryFor(t);
    const host = newHost();
    await directory.register(host);
    await directory.pass(1000);
    await directory.remove(host);
    // The first moment of the next day.
    await directory.at(Math.ceil(START / DAY) * DAY);
    if (cleaned) await directory.control({ alarm: true });
    assert.equal((await directory.register(host)).status, 200);
    for (const status of [200, 200, 200, 429]) {
      await directory.pass(1000);
      assert.equal((await directory.change(host)).status, status);
    }
  });
}

test("this version still works with columns that a later one has added", async (t) => {
  const directory = await directoryFor(t);
  for (const table of ["host", "retired", "removed", "daily"]) {
    await directory.sql(`ALTER TABLE ${table} ADD COLUMN later TEXT`);
  }
  const host = newHost();
  for (const operation of [1, 2, 3, 1]) {
    assert.equal((await directory.report(host, operation)).status, 200);
    await directory.pass(MINUTE);
  }
  assert.equal((await directory.register(host)).status, 200);
  assert.equal((await directory.key(host)).status, 200);
  await directory.control({ alarm: true });
  // Every table was written.
  for (const table of ["host", "retired", "removed", "daily"]) {
    if (table === "removed") await directory.remove(host, { time: directory.time + 1 });
    assert.notEqual((await directory.sql(`SELECT * FROM ${table}`)).length, 0, table);
  }
});

test("a client that lost the answer to a change gets the number with a put", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  await directory.control({ draws: [FIRST] });
  await directory.register(host);
  await directory.pass(5 * MINUTE);
  await directory.control({ draws: [SECOND, THIRD] });
  await directory.change(host);

  // The change counts as a report, so the first try is too early.
  await directory.pass(10_000);
  const early = await directory.register(host, { wanted: FIRST });
  assert.deepEqual([early.status, early.error, early.number], [429, "limited", undefined]);
  assert.equal(early.headers.get("retry-after"), "50");

  await directory.pass(Number(early.headers.get("retry-after")) * 1000);
  const late = await directory.register(host, { wanted: FIRST });
  assert.deepEqual([late.status, late.number], [200, SECOND]);
  assert.equal((await directory.number(SECOND)).status, 200);
  assert.equal((await directory.number(FIRST)).status, 404);
});

test("changing without a number gives one, removing without a number does nothing", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  assert.equal((await directory.remove(host)).status, 200);
  assert.deepEqual(await directory.sql("SELECT * FROM removed"), []);
  assert.ok((await directory.change(host, { wanted: FIRST })).number);
});

test("after data loss Hosts get their saved numbers back", async (t) => {
  const directory = await directoryFor(t);
  const [one, two, late] = [newHost(), newHost(), newHost()];
  await directory.control({ draws: [FIRST, SECOND] });
  await directory.register(one);
  await directory.register(two);
  await directory.pass(MINUTE);
  await directory.sql("DELETE FROM host; DELETE FROM retired; DELETE FROM daily");
  assert.equal((await directory.number(FIRST)).status, 404);

  assert.equal((await directory.register(two, { wanted: SECOND })).number, SECOND);
  assert.equal((await directory.register(one, { wanted: FIRST })).number, FIRST);
  // The first valid request wins, and a Host with a number keeps it.
  assert.notEqual((await directory.register(late, { wanted: FIRST })).number, FIRST);
  await directory.pass(MINUTE);
  assert.equal((await directory.register(one, { wanted: THIRD })).number, FIRST);
});

test("a key reports once a minute", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  await directory.register(host);
  await directory.pass(MINUTE - 1);
  const refused = await directory.register(host);
  assert.deepEqual([refused.status, refused.error], [429, "limited"]);
  assert.equal(refused.headers.get("retry-after"), "1");
  await directory.pass(1);
  assert.equal((await directory.register(host)).status, 200);
});

test("an address looks up 30 times a minute, misses included", async (t) => {
  const directory = await directoryFor(t);
  const { number } = await directory.register(newHost());
  for (let i = 0; i < 15; i++) {
    assert.equal((await directory.number(number)).status, 200);
    assert.equal((await directory.key(newHost())).status, 404);
  }
  const refused = await directory.number(number);
  assert.deepEqual(errorOf(refused), [429, "limited"]);
  assert.equal(refused.headers.get("retry-after"), "60");
  directory.address = "192.0.2.2";
  assert.equal((await directory.number(number)).status, 200);

  directory.address = "2001:db8:1:2::1";
  for (let i = 0; i < 30; i++) assert.equal((await directory.number(number)).status, 200);
  directory.address = "2001:db8:1:2:ffff::1";
  assert.equal((await directory.number(number)).status, 429);
  directory.address = "2001:db8:1:3::1";
  assert.equal((await directory.number(number)).status, 200);

  await directory.pass(MINUTE);
  directory.address = "192.0.2.1";
  assert.equal((await directory.number(number)).status, 200);
});

test("an address gets ten new numbers a day, a known Host still reports", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  await directory.register(host);
  for (let i = 0; i < 9; i++) assert.equal((await directory.register(newHost())).status, 200);
  assert.equal((await directory.register(newHost())).error, "limited");
  await directory.pass(MINUTE);
  assert.equal((await directory.register(host)).status, 200);
  directory.address = "192.0.2.2";
  assert.equal((await directory.register(newHost())).status, 200);

  // Known and accepted: the counters per address do not survive a restart.
  directory.address = "192.0.2.1";
  await directory.control({ restart: true }).catch(() => {});
  assert.equal((await directory.register(newHost())).status, 200);
});

test("the directory gives out a limited count of new numbers a day", async (t) => {
  const directory = await directoryFor(t, { NEW_NUMBERS_PER_DAY: "3" });
  const hosts = [newHost(), newHost(), newHost()];
  for (const host of hosts) {
    directory.elsewhere();
    assert.equal((await directory.register(host)).status, 200);
  }
  directory.elsewhere();
  const refused = await directory.register(newHost());
  assert.deepEqual([refused.status, refused.error], [429, "limited"]);
  // Strangers who use up this limit do not stop a Host from changing its number.
  assert.equal((await directory.change(hosts[0], { time: START + 1 })).status, 200);
  await directory.pass(DAY);
  assert.equal((await directory.register(newHost())).status, 200);
});

test("the daily cleanup removes what nothing needs any more", async (t) => {
  const directory = await directoryFor(t);
  const [kept, removed] = [newHost(), newHost()];
  await directory.register(kept);
  await directory.register(removed);
  await directory.pass(MINUTE);
  await directory.remove(removed);
  const counts = async () =>
    (
      await directory.sql(`SELECT (SELECT COUNT(*) FROM host) AS host,
        (SELECT COUNT(*) FROM retired) AS retired,
        (SELECT COUNT(*) FROM removed) AS removed, (SELECT COUNT(*) FROM daily) AS daily`)
    )[0];
  await directory.control({ alarm: true });
  assert.deepEqual(await counts(), { host: 1, retired: 1, removed: 1, daily: 1 });
  await directory.pass(DAY);
  const { alarm } = await directory.control({ alarm: true });
  assert.deepEqual(await counts(), { host: 1, retired: 1, removed: 0, daily: 0 });
  // 00:10 UTC on the next day.
  assert.equal(alarm, Date.UTC(2027, 0, 17, 0, 10));
  await directory.at(START + 367 * DAY);
  await directory.control({ alarm: true });
  assert.deepEqual(await counts(), { host: 0, retired: 0, removed: 0, daily: 0 });
});

test("an object without an alarm sets one when it starts", async (t) => {
  const directory = await directoryFor(t);
  assert.ok((await directory.control({})).alarm);
});

test("read-only mode refuses reports, answers lookups and keeps the data", async (t) => {
  const directory = await directoryFor(t, { MODE: "readonly" });
  const host = newHost();
  const refused = await directory.register(host);
  assert.deepEqual([refused.status, refused.error], [503, "unavailable"]);
  await directory.sql(
    `INSERT INTO host VALUES (x'${host.id}', ${FIRST}, x'01', ${START}, ${START}, 0, 0)`,
  );
  assert.deepEqual((await directory.number(FIRST)).body, { record: "AQ" });
  assert.deepEqual((await directory.key(host)).body, { record: "AQ" });
  await directory.at(START + 400 * DAY);
  await directory.control({ alarm: true });
  assert.equal((await directory.sql("SELECT * FROM host")).length, 1);
});

test("only the listed pages may read answers, errors included", async (t) => {
  const directory = await directoryFor(t);
  const { number } = await directory.register(newHost());
  const allowed = async (path, Origin) =>
    (await directory.fetch(path, { headers: { Origin } })).headers.get("access-control-allow-origin");
  for (const origin of ["https://deskpane.app", "http://127.0.0.1:8788"]) {
    for (const path of [`/v1/numbers/${number}`, `/v1/numbers/${THIRD}`, "/v1/numbers/1", "/"]) {
      assert.equal(await allowed(path, origin), origin);
    }
  }
  for (const origin of [
    "https://example.org",
    "http://deskpane.app",
    "https://deskpane.app.example.org",
    "http://127.0.0.1:8789",
    "null",
  ]) {
    assert.equal(await allowed(`/v1/numbers/${number}`, origin), null);
  }
  const { headers } = await directory.number(number);
  assert.equal(headers.get("access-control-allow-origin"), null);
  assert.equal(headers.get("access-control-expose-headers"), null);
  assert.equal(headers.get("vary"), "Origin");
  assert.equal(headers.get("cache-control"), "no-store");
  // Pages only read, which needs no preflight request.
  const preflight = await directory.fetch("/v1/host", {
    method: "OPTIONS",
    headers: { Origin: "https://deskpane.app", "Access-Control-Request-Method": "PUT" },
  });
  assert.equal(preflight.headers.get("access-control-allow-methods"), null);
  assert.equal(preflight.status, 400);
});

test("malformed requests are refused before they reach the object", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  const { sent } = await directory.register(host);
  await directory.control({});
  const bad = [
    ["GET", "/v1/numbers/482913054"],
    ["GET", "/v1/numbers/082913053"],
    ["GET", "/v1/numbers/48291305"],
    ["GET", "/v1/numbers/482%20913%20053"],
    ["GET", `/v1/keys/${host.id.toUpperCase()}`],
    ["GET", `/v1/keys/${host.id.slice(2)}`],
    ["GET", `/v1/keys/${host.id}00`],
    ["GET", "/v1/host"],
    ["POST", `/v1/numbers/${FIRST}`],
    ["DELETE", `/v1/keys/${host.id}`],
    ["POST", "/v1/host"],
  ];
  for (const [method, path] of bad) {
    const answer = await directory.fetch(path, { method });
    assert.deepEqual([answer.status, answer.body], [400, { error: "bad_request" }], path);
  }
  for (const path of ["/", "/v1", "/v1/numbers", `/v1/numbers/${FIRST}/`, "/v2/host"]) {
    const answer = await directory.fetch(path);
    assert.deepEqual([answer.status, answer.body], [404, { error: "not_found" }], path);
  }
  const bodies = [
    undefined,
    "",
    "{",
    "null",
    "[]",
    "{}",
    { record: 1 },
    { record: "" },
    { record: `${sent}=` },
    { record: `${sent} ` },
    { record: sent.replaceAll("_", "/").replaceAll("-", "+") + "/" },
    { record: "A".repeat(513) },
    { record: sent, number: Number(FIRST) },
    { record: sent, number: null },
    { record: sent, number: "482913054" },
    JSON.stringify({ record: sent, more: "x".repeat(1024) }),
  ];
  for (const body of bodies) {
    const answer = await directory.fetch("/v1/host", {
      method: "PUT",
      body: typeof body === "object" ? JSON.stringify(body) : body,
    });
    assert.deepEqual([answer.status, answer.body], [400, { error: "bad_request" }], String(body));
  }
  const { read, written } = await directory.control({});
  assert.deepEqual([read, written], [0, 0]);
});

test("base64url with leftover bits is refused, so a record has one spelling", async (t) => {
  const directory = await directoryFor(t);
  // 65 + 26 + 64 bytes leave two bits at the end that say nothing.
  const { sent } = await directory.register(newHost(), { relay: RELAY });
  assert.equal(sent.length % 4, 3);
  const digits = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
  const last = digits[digits.indexOf(sent.at(-1)) + 1];
  const { body } = await directory.put({ record: sent.slice(0, -1) + last });
  assert.equal(body.error, "bad_request");
});

// tests/browser.test.mjs checks the same in a real browser.
test("the wait after a limited lookup is exposed to allowed pages only", async (t) => {
  const directory = await directoryFor(t);
  const look = (Origin) => directory.number(FIRST, { headers: { Origin } });
  for (let i = 0; i < 30; i++) await look("https://deskpane.app");
  for (const [origin, exposed] of [
    ["https://deskpane.app", "Retry-After"],
    ["http://127.0.0.1:8788", "Retry-After"],
    ["https://example.org", null],
  ]) {
    const { status, headers } = await look(origin);
    assert.equal(status, 429);
    assert.equal(headers.get("retry-after"), "60");
    assert.equal(headers.get("access-control-expose-headers"), exposed);
  }
});

// The free plan allows 100,000 written and 5 million read rows a day.
test("rows written stay within the estimate", async (t) => {
  const directory = await directoryFor(t);
  const host = newHost();
  const rows = async (action) => {
    await directory.control({});
    assert.ok(!(await action()).error);
    const { read, written } = await directory.control({});
    t.diagnostic(`${action.toString().slice(6)}: ${read} read, ${written} written`);
    return written;
  };
  let number;
  assert.ok((await rows(async () => ({ number } = await directory.register(host)))) <= 3);
  await directory.pass(MINUTE);
  assert.equal(await rows(() => directory.register(host)), 1);
  assert.equal(await rows(() => directory.number(number)), 0);
  assert.equal(await rows(() => directory.key(host)), 0);
  await directory.pass(MINUTE);
  assert.ok((await rows(() => directory.change(host))) <= 4);
  await directory.pass(MINUTE);
  assert.ok((await rows(() => directory.remove(host))) <= 4);
});
