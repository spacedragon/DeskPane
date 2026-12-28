// Run the ignored host test with a local directory and a relay-only QUIC client.
// Pass the local-relay executable, then the host test executable.
import { spawn } from "node:child_process";
import { once } from "node:events";
import { createInterface } from "node:readline";
import { start } from "./directory.mjs";
import { fileURLToPath } from "node:url";
process.chdir(fileURLToPath(new URL("..",import.meta.url)));

const [relayPath, hostTests] = process.argv.slice(2);
if (!relayPath || !hostTests) throw new Error("expected local-relay and host test binaries");
const worker = await start();
try {
  await worker.at(Date.now());
  const relay = spawn(relayPath, [], { stdio: ["pipe", "pipe", "inherit"] });
  try {
    const lines = createInterface({ input: relay.stdout });
    const [port] = await Promise.race([once(lines, "line"), once(relay, "error").then(([e]) => { throw e; })]);
    const test = spawn(hostTests, ["--ignored", "--exact", "short_id::tests::local_directory_and_number_retry"], {
      env: {
        ...process.env,
        DESKPANE_LOOPBACK_ONLY: "1",
        DESKPANE_RELAY_TEST_PORT: port,
        DESKPANE_DIRECTORY_TEST_PORT: worker.url.port,
      },
      timeout: 60000,
      stdio: "inherit",
    });
    const [code] = await once(test, "exit");
    process.exitCode = code ?? 1;
  } finally {
    relay.stdin.end();
  }
} finally {
  await worker.stop();
}
