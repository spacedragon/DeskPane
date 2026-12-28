// The vectors are what the Host, the app and the browser client test against.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { validNumber } from "../src/number.js";
import { decode, encode, parse, validRelay } from "../src/record.js";
import { FILE, text } from "../scripts/vectors.mjs";
import { start } from "./directory.mjs";

const vectors = JSON.parse(readFileSync(FILE, "utf8"));

test("the file is what scripts/vectors.mjs writes", () => {
  assert.equal(readFileSync(FILE, "utf8"), text());
});

test("fields, relays and numbers are read as listed", () => {
  for (const { name, operation, time_ms, relay, message, record } of vectors.records) {
    const bytes = decode(record);
    const parsed = parse(bytes);
    assert.equal(Buffer.from(bytes.subarray(0, -64)).toString("hex"), message, name);
    assert.equal(Buffer.from(parsed.key).toString("hex"), vectors.keys[0].public, name);
    assert.deepEqual([parsed.operation, parsed.time, parsed.relay], [operation, time_ms, relay], name);
    assert.equal(encode(bytes), record, name);
  }
  for (const relay of vectors.relays.valid) assert.ok(validRelay(relay), relay);
  for (const relay of vectors.relays.invalid) assert.ok(!validRelay(relay), relay);
  for (const number of vectors.numbers.valid) assert.ok(validNumber(number), number);
  for (const number of vectors.numbers.invalid) assert.ok(!validNumber(number), number);
});

test("the service accepts the valid records and refuses the others", async (t) => {
  for (const { name, operation, time_ms, record } of vectors.records) {
    const directory = await start();
    t.after(() => directory.stop());
    await directory.at(time_ms);
    const { status, body } = await directory.put({ record });
    assert.equal(status, 200, name);
    if (operation === 3) assert.deepEqual(body, {}, name);
    else assert.ok(validNumber(body.number), name);
    const looked = await directory.fetch(`/v1/keys/${vectors.keys[0].public}`);
    assert.deepEqual(looked.body, operation === 3 ? { error: "not_found" } : { record }, name);
  }
  const directory = await start();
  t.after(() => directory.stop());
  await directory.at(vectors.records[0].time_ms);
  for (const { name, record } of vectors.invalid_records) {
    const { status, body } = await directory.put({ record });
    assert.deepEqual([status, body], [400, { error: "bad_request" }], name);
  }
  assert.deepEqual(await directory.sql("SELECT * FROM host"), []);
});
