// Run the ignored test of the desktop client with an isolated Worker. The test
// brings its own Hosts and relay, all on loopback.
import { fileURLToPath } from "node:url";
import { start } from "./directory.mjs";
import { runIgnored } from "./host-runner.mjs";

const [clientTests] = process.argv.slice(2);
if (!clientTests) throw new Error("expected the test binary of client-gpui");
process.chdir(fileURLToPath(new URL("..", import.meta.url)));

const watchdog = setTimeout(() => {
  console.error("Local directory test deadline exceeded");
  process.exit(1);
}, 120000);
const worker = await start();
try {
  await worker.at(Date.now());
  const name = "transport::code::tests::a_local_directory_leads_to_hosts_by_number_and_by_key";
  console.log(await runIgnored(clientTests, name, {
    ...process.env,
    DESKPANE_LOOPBACK_ONLY: "1",
    DESKPANE_DIRECTORY_TEST_PORT: worker.url.port,
  }));
} finally {
  await worker.stop();
  clearTimeout(watchdog);
}
