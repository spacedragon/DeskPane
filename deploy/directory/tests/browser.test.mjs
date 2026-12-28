// A page can only read what CORS allows, and only a browser enforces that. Node
// shows every header. Set CHROME to the program to run this test, as CI does.

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { start } from "./directory.mjs";

const chrome = process.env.CHROME;

const page = (url) => `<!doctype html><script type="module">
  const look = () => fetch("${url}v1/keys/${"0".repeat(64)}");
  const answer = {};
  try {
    for (let i = 0; i < 30; i++) answer.before = (await look()).status;
    const limited = await look();
    answer.status = limited.status;
    answer.error = (await limited.json()).error;
    answer.retryAfter = limited.headers.get("Retry-After");
    answer.version = limited.headers.get("X-Directory-Version");
  } catch (error) {
    answer.failed = String(error);
  }
  await fetch("/result", { method: "POST", body: JSON.stringify(answer) });
</script>`;

test(
  "a page reads Retry-After of a limited lookup",
  { skip: chrome ? false : "CHROME is not set", timeout: 60_000 },
  async (t) => {
    const directory = await start();
    t.after(() => directory.stop());
    // 20 seconds into a minute of the stopped test clock.
    await directory.pass(20_000);

    const result = Promise.withResolvers();
    const server = createServer(async (request, response) => {
      if (request.url === "/result") {
        result.resolve(JSON.parse(Buffer.concat(await Array.fromAsync(request)).toString()));
        response.end();
      } else {
        response.setHeader("Content-Type", "text/html");
        response.end(page(directory.url));
      }
    });
    // One of the allowed origins.
    server.listen(8788, "127.0.0.1");
    await once(server, "listening");
    t.after(() => server.close());

    const profile = await mkdtemp(join(tmpdir(), "directory-chrome-"));
    const browser = spawn(
      chrome,
      ["--headless", "--no-first-run", `--user-data-dir=${profile}`, "http://127.0.0.1:8788/"],
      { stdio: "ignore" },
    );
    const closed = once(browser, "close");
    closed.then(([code]) => result.reject(new Error(`Chrome ended with ${code}`)), result.reject);
    t.after(async () => {
      browser.kill();
      await closed.catch(() => {});
      server.closeAllConnections();
      await rm(profile, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
    });

    assert.deepEqual(await result.promise, {
      before: 404,
      status: 429,
      error: "limited",
      retryAfter: "40",
      // Not exposed. This shows that the browser really filters.
      version: null,
    });
  },
);
