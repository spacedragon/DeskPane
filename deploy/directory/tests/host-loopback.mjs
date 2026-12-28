// Run the ignored Host tests with two isolated Workers and a relay-only QUIC client.
import { fileURLToPath } from "node:url";
import { start } from "./directory.mjs";
import { runIgnored, withRelay } from "./host-runner.mjs";

process.chdir(fileURLToPath(new URL("..", import.meta.url)));
const [relayPath, hostTests] = process.argv.slice(2);
if (!relayPath || !hostTests) throw new Error("expected local-relay and host test binaries");

const env = { ...process.env, DESKPANE_LOOPBACK_ONLY: "1" };
console.log(await runIgnored(hostTests, "short_id::tests::rtc_input_takeover", env));
await withRelay(relayPath, async port => {
  const workers = [];
  // Include Worker startup and disposal in the outer deadline.
  const watchdog = setTimeout(() => {
    console.error("Local directory test deadline exceeded");
    process.exit(1);
  }, 120000);
  try {
    for (let i = 0; i < 2; ++i) {
      const worker = await start();
      workers.push(worker);
      await worker.at(Date.now());
      await worker.control({ draws: i === 0 ? ["482913053", "223456781"] : ["100000006"] });
    }
    console.log(await runIgnored(hostTests, "short_id::tests::local_directory_and_number_retry", {
      ...env,
      DESKPANE_RELAY_TEST_PORT: port,
      DESKPANE_DIRECTORY_TEST_PORT: workers[0].url.port,
      DESKPANE_SECOND_DIRECTORY_TEST_PORT: workers[1].url.port,
    }));
  } finally {
    await Promise.all(workers.map(worker => worker.stop()));
    clearTimeout(watchdog);
  }
});
