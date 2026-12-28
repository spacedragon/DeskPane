// The public side of the directory. It refuses everything malformed or badly
// signed before it calls the one object that holds all numbers.

import { Directory } from "./directory.js";
import { validNumber } from "./number.js";
import { decode, encode, parse, verify } from "./record.js";

export { Directory };

const MAX_BODY = 1024;
const STATUS = {
  bad_request: 400,
  clock: 400,
  not_found: 404,
  conflict: 409,
  limited: 429,
  unavailable: 503,
};

export default {
  async fetch(request, env, ctx) {
    let answer;
    try {
      answer = await route(request, env, ctx);
    } catch {
      // Without any detail: the message could contain request data.
      answer = { error: "unavailable" };
    }
    return respond(request, env, answer);
  },
};

async function route(request, env, ctx) {
  const { pathname } = new URL(request.url);
  const [, kind, value] = /^\/v1\/(numbers|keys)\/([^/]+)$/.exec(pathname) ?? [];
  const directory = () => ctx.exports.Directory.getByName("all");
  const address = request.headers.get("cf-connecting-ip") ?? "";

  if (kind) {
    if (request.method !== "GET") return { error: "bad_request" };
    if (kind === "numbers") {
      if (!validNumber(value)) return { error: "bad_request" };
      return directory().byNumber(value, address);
    }
    if (!/^[0-9a-f]{64}$/.test(value)) return { error: "bad_request" };
    return directory().byKey(Uint8Array.from(value.match(/../g), (hex) => parseInt(hex, 16)), address);
  }

  if (pathname !== "/v1/host") return { error: "not_found" };
  if (request.method !== "PUT") return { error: "bad_request" };
  if (env.MODE === "readonly") return { error: "unavailable" };
  const body = await readJson(request);
  const bytes = decode(body?.record);
  const record = bytes && parse(bytes);
  const wanted = body?.number;
  if (!record || (wanted !== undefined && !(typeof wanted === "string" && validNumber(wanted)))) {
    return { error: "bad_request" };
  }
  if (!(await verify(bytes, record.key))) return { error: "bad_request" };
  return directory().report({ ...record, bytes, wanted }, address);
}

/** The JSON body, or undefined if it is too long or not JSON. */
async function readJson(request) {
  if (!request.body) return undefined;
  const body = new Uint8Array(MAX_BODY);
  let length = 0;
  for await (const chunk of request.body) {
    if (length + chunk.length > MAX_BODY) return undefined;
    body.set(chunk, length);
    length += chunk.length;
  }
  try {
    return JSON.parse(new TextDecoder().decode(body.subarray(0, length)));
  } catch {
    return undefined;
  }
}

function respond(request, env, { retryAfter, ...answer }) {
  if (answer.record) answer.record = encode(answer.record);
  const headers = new Headers({
    "Cache-Control": "no-store",
    "X-Content-Type-Options": "nosniff",
    // Lets the deployment check see which version answered.
    "X-Directory-Version": env.VERSION?.id ?? "",
    Vary: "Origin",
  });
  if (retryAfter) headers.set("Retry-After", String(retryAfter));
  const origin = request.headers.get("origin");
  if (origin && env.ALLOWED_ORIGINS.split(" ").includes(origin)) {
    headers.set("Access-Control-Allow-Origin", origin);
    // Pages do not see this header otherwise.
    headers.set("Access-Control-Expose-Headers", "Retry-After");
  }
  return Response.json(answer, { status: answer.error ? STATUS[answer.error] : 200, headers });
}
