// Checks a running directory from outside:
//
//   node scripts/smoke.mjs <url> [--expected-version <id>] [--wait-seconds <n>]
//     [--retry-interval <n>] [--write]
//
// Without --write it changes nothing. With it, it registers a key that exists
// only for this run and removes it again. The number it got stays blocked for a
// year. --wait-seconds repeats the reading checks as a whole until all of them
// pass, because a new version does not reach every location at once.

import { generateKeyPairSync } from "node:crypto";
import { setTimeout as sleep } from "node:timers/promises";
import { parseArgs } from "node:util";
import { numberAt, validNumber } from "../src/number.js";
import { publicKey, record } from "./vectors.mjs";

const { values, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    "expected-version": { type: "string" },
    "wait-seconds": { type: "string", default: "0" },
    "retry-interval": { type: "string", default: "5" },
    write: { type: "boolean", default: false },
  },
});
const base = new URL(positionals[0] ?? fail("missing URL"));
const expected = values["expected-version"];
const wait = Number(values["wait-seconds"]) * 1000;
const interval = Number(values["retry-interval"]) * 1000;
if (!(wait >= 0) || !(interval > 0)) fail("wrong number of seconds");
// An empty value would silently skip the check of the version.
if (expected === "") fail("--expected-version is empty");
const deadline = performance.now() + wait;

function fail(message) {
  console.error(`FAILED: ${message}`);
  process.exit(1);
}

function check(condition, message) {
  if (!condition) throw new Error(message);
}

function limit() {
  const left = wait ? Math.ceil(deadline - performance.now()) : 10_000;
  return AbortSignal.timeout(Math.min(10_000, Math.max(1, left)));
}

async function ask(path, options = {}, signal = limit()) {
  const response = await fetch(new URL(path, base), { redirect: "error", signal, ...options });
  const type = response.headers.get("content-type") ?? "";
  check(type.startsWith("application/json"), `${path}: HTTP ${response.status} with "${type}"`);
  check(response.headers.get("cache-control") === "no-store", `${path}: not marked no-store`);
  if (expected) {
    const version = response.headers.get("x-directory-version");
    check(version === expected, `${path}: answered by version "${version}"`);
  }
  return { status: response.status, headers: response.headers, body: await response.json() };
}

function same(answer, status, body, what) {
  const got = JSON.stringify(answer.body);
  check(answer.status === status && got === JSON.stringify(body), `${what}: HTTP ${answer.status} ${got}`);
}

async function read() {
  if (base.protocol === "https:") {
    const plain = new URL("/v1/host", base);
    plain.protocol = "http:";
    const { status, headers } = await fetch(plain, { redirect: "manual", signal: limit() });
    const target = headers.get("location") ?? "";
    check(status >= 300 && status < 400 && target.startsWith(base.origin), "HTTP is not redirected to HTTPS");
  }
  same(await ask(`/v1/keys/${"0".repeat(64)}`), 404, { error: "not_found" }, "unknown key");
  const wrong = numberAt(0).slice(0, -1) + "0";
  check(!validNumber(wrong), "wrong test number");
  same(await ask(`/v1/numbers/${wrong}`), 400, { error: "bad_request" }, "wrong check digit");
  same(await ask("/"), 404, { error: "not_found" }, "unknown path");
  for (const [origin, allowed] of [
    ["https://deskpane.app", "https://deskpane.app"],
    ["https://example.org", null],
  ]) {
    const { headers } = await ask("/v1/numbers/1", { headers: { Origin: origin } });
    check(headers.get("access-control-allow-origin") === allowed, `wrong CORS answer for ${origin}`);
  }
  const { status, body } = await ask("/v1/host", { method: "PUT", body: "{}" });
  if (status === 503 && body.error === "unavailable") return "read-only";
  same({ status, body }, 400, { error: "bad_request" }, "empty report");
  return "normal";
}

async function write() {
  const { privateKey: key } = generateKeyPairSync("ed25519");
  const id = publicKey(key).toString("hex");
  const relay = "https://relay.example.org/";
  const report = async (operation, time) => {
    const sent = record({ key, operation, time }).toString("base64url");
    return { sent, answer: await ask("/v1/host", { method: "PUT", body: JSON.stringify({ record: sent }) }, AbortSignal.timeout(10_000)) };
  };
  const look = (path) => ask(path, {}, AbortSignal.timeout(10_000));
  const now = Date.now();
  const { sent, answer } = await report(1, now);
  check(answer.status === 200 && validNumber(answer.body.number), `register: ${JSON.stringify(answer.body)}`);
  const { number } = answer.body;
  try {
    same(await look(`/v1/numbers/${number}`), 200, { record: sent }, "look up the number");
    same(await look(`/v1/keys/${id}`), 200, { record: sent }, "look up the key");
    check((await report(1, now)).answer.body.error === "conflict", "a repeated record was accepted");
  } finally {
    same((await report(3, now + 1)).answer, 200, {}, "remove");
  }
  same(await look(`/v1/numbers/${number}`), 404, { error: "not_found" }, "look up the removed number");
  same(await look(`/v1/keys/${id}`), 404, { error: "not_found" }, "look up the removed key");
  console.log(`Registered, found and removed ${number} for ${relay}`);
}

for (let attempt = 1; ; attempt++) {
  try {
    console.log(`Reading checks passed, mode: ${await read()}`);
    break;
  } catch (error) {
    const reason = error.cause?.message ?? error.message;
    if (performance.now() + interval >= deadline) fail(`${reason} (attempt ${attempt})`);
    console.log(`Attempt ${attempt}: ${reason}. Again in ${interval / 1000} s`);
    await sleep(interval);
  }
}
if (values.write) await write().catch((error) => fail(error.cause?.message ?? error.message));
