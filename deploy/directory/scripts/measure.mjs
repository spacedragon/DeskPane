// Measures the CPU time of whole requests in the local runtime. This includes
// HTTP, the router of Miniflare and the object, so the Worker alone needs less.
// Another machine than Cloudflare's: it shows the order of magnitude only.

import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { newHost, start } from "../tests/directory.mjs";
import { record } from "./vectors.mjs";

const COUNT = Number(process.argv[2] ?? 1000);
const directory = await start({ NEW_NUMBERS_PER_DAY: "1000000" });
const pid = execFileSync("ps", ["-axo", "pid=,ppid=,comm="], { encoding: "utf8" })
  .split("\n")
  .map((line) => line.trim().split(/\s+/))
  .find(([, parent, command]) => Number(parent) === process.pid && command.endsWith("workerd"))[0];

function cpu() {
  if (process.platform === "linux") {
    const fields = readFileSync(`/proc/${pid}/stat`, "utf8").split(") ")[1].split(" ");
    return (Number(fields[11]) + Number(fields[12])) * 10;
  }
  const [minutes, seconds] = execFileSync("ps", ["-o", "cputime=", "-p", pid], { encoding: "utf8" })
    .trim()
    .split(":");
  return (Number(minutes) * 60 + Number(seconds)) * 1000;
}

async function measure(name, request, status) {
  const times = [];
  const before = cpu();
  for (let i = 0; i < COUNT; i++) {
    directory.address = `2001:db8:${(i >> 8).toString(16)}:${(i & 255).toString(16)}::1`;
    const [path, options] = request(i);
    const began = performance.now();
    const answer = await directory.fetch(path, options);
    times.push(performance.now() - began);
    if (answer.status !== status) throw new Error(`${name}: ${JSON.stringify(answer.body)}`);
  }
  const used = (cpu() - before) / COUNT;
  times.sort((a, b) => a - b);
  const at = (part) => times[Math.floor(COUNT * part)].toFixed(2);
  console.log(
    `${name.padEnd(28)} CPU ${used.toFixed(2)} ms, wall time p50 ${at(0.5)} ms, p99 ${at(0.99)} ms`,
  );
}

const put = (sent) => ["/v1/host", { method: "PUT", body: JSON.stringify({ record: sent }) }];
const sign = (host, time) => record({ key: host.key, time }).toString("base64url");
const hosts = Array.from({ length: COUNT }, newHost);
const first = hosts.map((host) => sign(host, directory.time));
const second = hosts.map((host) => sign(host, directory.time + 60_000));
const wrong = first.map((sent) => sent.slice(0, -4) + (sent.endsWith("AAAA") ? "BBBA" : "AAAA"));

await measure("unknown path (HTTP only)", () => ["/"], 404);
await measure("wrong signature", (i) => put(wrong[i]), 400);
await measure("new number", (i) => put(first[i]), 200);
const numbers = (await directory.sql("SELECT number FROM host")).map(({ number }) => number);
await directory.pass(60_000);
await measure("report again", (i) => put(second[i]), 200);
await measure("look up a number", (i) => [`/v1/numbers/${numbers[i]}`], 200);
await measure("look up a key", (i) => [`/v1/keys/${hosts[i].id}`], 200);
await directory.stop();
