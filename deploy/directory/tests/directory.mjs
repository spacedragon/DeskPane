// Runs the Worker in workerd, the runtime of Cloudflare, without any account.

import { generateKeyPairSync, randomBytes } from "node:crypto";
import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { Miniflare } from "miniflare";
import config from "../cloudflare.config.ts";
import { publicKey, record } from "../scripts/vectors.mjs";

export const MINUTE = 60_000;
export const DAY = 24 * 60 * MINUTE;
/** Noon, so that minutes and hours do not cross a day by accident. */
export const START = Date.UTC(2027, 0, 15, 12);
export const RELAY = "https://relay.example.org/";

const root = fileURLToPath(new URL("..", import.meta.url));

/** Uses the settings of cloudflare.config.ts, with `vars` changed. */
export async function start(vars = {}, mainModule = "tests/worker.js") {
  const { entrypoint, domains, ...worker } = config.worker;
  const env = { ...worker.env };
  for (const [name, value] of Object.entries(vars)) env[name] = { type: "text", value };
  const files = readdirSync(`${root}src`).map((name) => `src/${name}`);
  const modules = Object.fromEntries(
    [mainModule, ...files].map((name) => [
      name,
      { type: "esm", contents: readFileSync(root + name, "utf8") },
    ]),
  );
  const mf = new Miniflare({
    workers: [{ config: { ...worker, env, manifest: { mainModule, modulesRoot: root, modules } } }],
  });
  const directory = new TestDirectory(mf, await mf.ready);
  if (mainModule === "tests/worker.js") await directory.at(START);
  return directory;
}

class TestDirectory {
  constructor(mf, url) {
    this.mf = mf;
    this.url = url;
    this.address = "192.0.2.1";
  }

  async fetch(path, options = {}) {
    const response = await this.mf.dispatchFetch(new URL(path, this.url), {
      ...options,
      headers: { "CF-Connecting-IP": this.address, ...options.headers },
    });
    const body = await response.json();
    return { status: response.status, headers: response.headers, body };
  }

  put(body, options) {
    return this.fetch("/v1/host", {
      method: "PUT",
      body: typeof body === "string" ? body : JSON.stringify(body),
      ...options,
    });
  }

  number(number, options) {
    return this.fetch(`/v1/numbers/${number}`, options);
  }

  key(host) {
    return this.fetch(`/v1/keys/${host.id}`);
  }

  async control(request) {
    const response = await this.mf.dispatchFetch(new URL("/control", this.url), {
      method: "POST",
      body: JSON.stringify(request),
    });
    return response.json();
  }

  async at(now) {
    this.time = now;
    await this.control({ now });
  }

  pass(duration) {
    return this.at(this.time + duration);
  }

  async sql(sql) {
    return (await this.control({ sql })).rows;
  }

  /** Sends a record signed now, unless `fields` say otherwise. */
  async report(host, operation, { wanted, ...fields } = {}) {
    const bytes = record({ key: host.key, operation, time: this.time, ...fields });
    const sent = bytes.toString("base64url");
    const { status, headers, body } = await this.put({ record: sent, number: wanted });
    return { ...body, status, headers, sent };
  }

  register(host, fields) {
    return this.report(host, 1, fields);
  }
  change(host, fields) {
    return this.report(host, 2, fields);
  }
  remove(host, fields) {
    return this.report(host, 3, fields);
  }

  /** Every call comes from another customer, so limits per address stay out of the way. */
  elsewhere() {
    this.address = `2001:db8:${randomBytes(2).toString("hex")}:${randomBytes(2).toString("hex")}::1`;
  }

  stop() {
    return this.mf.dispose();
  }
}

export function newHost() {
  const { privateKey } = generateKeyPairSync("ed25519");
  return { key: privateKey, id: publicKey(privateKey).toString("hex") };
}
