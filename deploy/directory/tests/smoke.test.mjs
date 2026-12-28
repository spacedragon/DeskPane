// scripts/smoke.mjs decides whether a deployment counts as good, so it must
// fail when something is wrong.

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { after, before, describe, test } from "node:test";
import { fileURLToPath } from "node:url";
import { start } from "./directory.mjs";

const script = fileURLToPath(new URL("../scripts/smoke.mjs", import.meta.url));

function smoke(...args) {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [script, ...args.map(String)]);
    let output = "";
    child.stdout.on("data", (data) => (output += data));
    child.stderr.on("data", (data) => (output += data));
    child.on("close", (code) => resolve({ code, output }));
  });
}

describe("deployment check", { concurrency: true }, () => {
  let directory;
  let version;
  const servers = [];
  let limited = 0;

  before(async () => {
    directory = await start();
    // The clock stands still, so every run lies within one minute of the limits.
    await directory.at(Date.now());
    version = (await directory.fetch("/")).headers.get("x-directory-version");
    assert.ok(version);
  });
  after(async () => {
    for (const server of servers) server.close();
    await directory.stop();
    // Most tests would not notice, or would even take it for the failure they expect.
    assert.equal(limited, 0, "tests used up the limit of an address");
  });

  /**
   * Passes requests on, except where `change` returns something else. Each proxy
   * is another customer, so no test uses up the limits of another one. Tests
   * must not ask `directory.url` themselves.
   */
  async function proxy(change = () => {}) {
    const address = `192.0.2.${servers.length + 1}`;
    let count = 0;
    const server = createServer(async (request, response) => {
      const chunks = await Array.fromAsync(request);
      const passed = await fetch(new URL(request.url, directory.url), {
        method: request.method,
        headers: {
          "CF-Connecting-IP": address,
          ...(request.headers.origin && { Origin: request.headers.origin }),
        },
        body: chunks.length ? Buffer.concat(chunks) : undefined,
      });
      if (passed.status === 429) limited++;
      const answer = {
        status: passed.status,
        headers: Object.fromEntries(
          [...passed.headers].filter(([name]) => /^(content-type|cache|access|x-)/.test(name)),
        ),
        body: await passed.text(),
      };
      change(answer, count++, request);
      response.writeHead(answer.status, answer.headers).end(answer.body);
    });
    servers.push(server);
    await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
    return `http://127.0.0.1:${server.address().port}/`;
  }

  test("a good service passes and stays unchanged", async () => {
    let writes = 0;
    const url = await proxy((_, __, { method, url }) => {
      if (method === "PUT" && url === "/v1/host") writes++;
    });
    const { code, output } = await smoke(url, "--expected-version", version);
    assert.equal(code, 0, output);
    assert.match(output, /mode: normal/);
    // Only the empty report, which is refused.
    assert.equal(writes, 1);
  });

  test("--write registers, finds and removes a key", async () => {
    const { code, output } = await smoke(await proxy(), "--write");
    assert.equal(code, 0, output);
    assert.match(output, /Registered, found and removed [1-9]\d{8}/);
  });

  test("--write fails if a repeated record is accepted", async () => {
    const url = await proxy((answer) => {
      if (answer.status === 409) Object.assign(answer, { status: 200, body: "{}" });
    });
    const { code, output } = await smoke(url, "--write");
    assert.equal(code, 1);
    assert.match(output, /a repeated record was accepted/);
  });

  test("an old version at the start is waited for", async () => {
    const url = await proxy((answer, count) => {
      if (count < 2) answer.headers["x-directory-version"] = "old";
    });
    const args = [url, "--expected-version", version, "--retry-interval", 0.1];
    const { code, output } = await smoke(...args, "--wait-seconds", 20);
    assert.equal(code, 0, output);
    assert.match(output, /answered by version "old"/);
  });

  test("an old version that stays, or no waiting, fails", async () => {
    const args = [await proxy(), "--expected-version", "other", "--retry-interval", 0.1];
    for (const seconds of [0, 1]) {
      const began = performance.now();
      const { code, output } = await smoke(...args, "--wait-seconds", seconds);
      assert.equal(code, 1);
      // The deadline may cut off the last attempt, which then fails for that.
      assert.match(output, /answered by version/);
      assert.match(output, /^FAILED: /m);
      assert.ok(performance.now() - began < 5_000);
    }
  });

  for (const [name, change] of [
    ["an error page instead of JSON", (a) => (a.headers["content-type"] = "text/html")],
    ["an answer that may be cached", (a) => (a.headers["cache-control"] = "public")],
    ["every page may read", (a) => (a.headers["access-control-allow-origin"] = "*")],
    ["no page may read", (a) => delete a.headers["access-control-allow-origin"]],
    ["an unknown key is found", (a, _, { url }) => url.includes("/keys/") && (a.status = 200)],
    ["a wrong check digit is accepted", (a, _, { url }) => url.includes("/numbers/1000") && (a.status = 200)],
  ]) {
    test(`fails: ${name}`, async () => {
      const { code, output } = await smoke(await proxy(change));
      assert.equal(code, 1, output);
      assert.match(output, /^FAILED: /m);
    });
  }

  // The rate rule of Cloudflare answers without the Worker. The text was seen on
  // the real service. The JSON follows the documentation of Cloudflare, and is
  // marked no-store here, so that only the content gives it away.
  for (const [name, headers, body] of [
    ["text", { "content-type": "text/plain" }, "error code: 1015"],
    [
      "JSON",
      { "content-type": "application/json; charset=utf-8", "cache-control": "no-store" },
      JSON.stringify({
        title: "Error 1015: You are being rate limited",
        status: 429,
        error_code: 1015,
        error_name: "rate_limited",
        cloudflare_error: true,
        retryable: true,
        retry_after: 7,
      }),
    ],
  ]) {
    const limited = { status: 429, headers: { ...headers, "retry-after": "7" }, body };

    test(`a 429 of Cloudflare as ${name} is not taken for an answer of the directory`, async () => {
      const { code, output } = await smoke(await proxy((answer) => Object.assign(answer, limited)));
      assert.equal(code, 1, output);
      assert.match(output, /^FAILED: .*HTTP 429/m);
    });

    test(`a 429 of Cloudflare as ${name} is waited for`, async () => {
      const url = await proxy((answer, count) => count < 2 && Object.assign(answer, limited));
      const { code, output } = await smoke(url, "--retry-interval", 0.1, "--wait-seconds", 20);
      assert.equal(code, 0, output);
      assert.match(output, /Attempt 2: .*HTTP 429/);
    });
  }

  test("an empty expected version is an error, not a skipped check", async () => {
    const { code } = await smoke(await proxy(), "--expected-version", "");
    assert.equal(code, 1);
  });

  test("read-only mode passes and is reported", async (t) => {
    const readonly = await start({ MODE: "readonly" }, "src/index.js");
    t.after(() => readonly.stop());
    const { code, output } = await smoke(readonly.url);
    assert.equal(code, 0, output);
    assert.match(output, /mode: read-only/);
  });
});
