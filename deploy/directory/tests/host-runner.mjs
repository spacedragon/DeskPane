// Only loopback children run here. Bound startup, test execution and shutdown.
import { execFile, spawn } from "node:child_process";
import { once } from "node:events";
import { createInterface } from "node:readline";
import { promisify } from "node:util";

const exec = promisify(execFile);

export async function runIgnored(binary, name, env, args = []) {
  const { stdout, stderr } = await exec(binary, [
    ...args, "--ignored", "--exact", name, "--format", "pretty", "--color", "never",
  ], { env, timeout: 90000, killSignal: "SIGKILL" });
  if (!stdout.split(/\r?\n/).includes("test " + name + " ... ok") ||
      !/^test result: ok\. 1 passed; 0 failed; 0 ignored;/m.test(stdout)) {
    throw new Error("Expected exactly one passing test: " + name);
  }
  return stdout + stderr;
}

async function bounded(promise, ms, message) {
  let timer;
  try {
    return await Promise.race([promise, new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(message)), ms);
    })]);
  } finally {
    clearTimeout(timer);
  }
}

export async function withRelay(binary, run, args = [], deadline = 10000) {
  const relay = spawn(binary, args, { stdio: ["pipe", "pipe", "inherit"] });
  relay.stdin.on("error", () => {}); // The child may already have exited.
  const lines = createInterface({ input: relay.stdout });
  const closed = once(relay, "close");
  try {
    const [port] = await bounded(Promise.race([
      once(lines, "line"), once(lines, "close"), closed.then(() => []),
    ]), deadline, "Relay startup timed out");
    if (!/^[1-9]\d{0,4}$/.test(port) || Number(port) > 65535) {
      throw new Error("Relay exited or closed stdout without a valid port");
    }
    return await run(port);
  } finally {
    lines.close();
    relay.stdin.end();
    try {
      await bounded(closed, 1500, "Relay did not stop");
    } catch {
      relay.kill("SIGKILL");
      relay.stdout.destroy();
      relay.stdin.destroy();
      relay.unref();
    }
  }
}
