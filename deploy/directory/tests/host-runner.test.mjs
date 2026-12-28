import assert from "node:assert/strict";
import test from "node:test";
import { runIgnored, withRelay } from "./host-runner.mjs";

const script = source => ["-e", source, "--"];
test("relay startup handles exit, EOF and missing port deadline", async () => {
  const start = source => withRelay(process.execPath, assert.fail, script(source), 1000);
  await assert.rejects(start("process.exit(0)"), /without a valid port/);
  await assert.rejects(start("process.stdout.end();setInterval(()=>{},1000)"), /without a valid port/);
  await assert.rejects(start("setInterval(()=>{},1000)"), /timed out/);
});

test("an ignored test must pass once under its exact name", async () => {
  const run = output => runIgnored(process.execPath, "expected", process.env,
    script("console.log(" + JSON.stringify(output) + ")"));
  const summary = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured";
  await assert.rejects(run("test result: ok. 0 passed; 0 failed; 0 ignored;"), /exactly one/);
  await assert.rejects(run("test other ... ok\n" + summary), /exactly one/);
  await run("test expected ... ok\n" + summary);
});
