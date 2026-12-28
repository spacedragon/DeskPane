// Writes protocol/test-vectors/directory-v1.json. The keys are published test
// keys. Ed25519 is deterministic, so the output never changes on its own.

import { createPrivateKey, createPublicKey, sign } from "node:crypto";
import { writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { numberAt } from "../src/number.js";

export const FILE = fileURLToPath(
  new URL("../../../protocol/test-vectors/directory-v1.json", import.meta.url),
);

const PREFIX = Buffer.from("deskpane-directory-v1\0");
// RFC 8032, section 7.1, tests 1 and 2.
const SEEDS = [
  "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
  "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
];
const TIME = 1_800_000_000_000;
const RELAY = "https://relay.example.org/";

export function privateKey(seed) {
  const pkcs8 = Buffer.concat([
    Buffer.from("302e020100300506032b657004220420", "hex"),
    Buffer.from(seed),
  ]);
  return createPrivateKey({ key: pkcs8, format: "der", type: "pkcs8" });
}

export function publicKey(key) {
  return createPublicKey(key).export({ format: "der", type: "spki" }).subarray(-32);
}

/** The signed part of a record. Accepts wrong values, for tests. */
export function message({ operation = 1, key, time = TIME, relay = operation === 3 ? "" : RELAY }) {
  const text = Buffer.from(relay);
  const head = Buffer.alloc(8 + 2);
  head.writeBigUInt64BE(BigInt(time));
  head.writeUInt16BE(text.length, 8);
  return Buffer.concat([PREFIX, Buffer.from([operation]), publicKey(key), head, text]);
}

export function record(fields) {
  const signed = message(fields);
  return Buffer.concat([signed, sign(null, signed, fields.key)]);
}

export function vectors() {
  const [first, second] = SEEDS.map((seed) => privateKey(Buffer.from(seed, "hex")));
  const long = `https://relay.example.org/${"a".repeat(255 - RELAY.length)}`;
  const valid = [
    ["put", { operation: 1, relay: RELAY }],
    ["put_later", { operation: 1, relay: RELAY, time: TIME + 60_000 }],
    ["put_relay_with_trailing_dot_and_port", { operation: 1, relay: "https://relay.example.org.:8443/" }],
    ["put_longest_relay", { operation: 1, relay: long }],
    ["change_number", { operation: 2, relay: RELAY, time: TIME + 120_000 }],
    ["remove", { operation: 3, relay: "", time: TIME + 180_000 }],
  ].map(([name, { operation, relay, time = TIME }]) => {
    const fields = { operation, relay, time, key: first };
    return {
      name,
      operation,
      time_ms: time,
      relay,
      message: message(fields).toString("hex"),
      record: record(fields).toString("base64url"),
    };
  });

  const good = record({ key: first });
  const flip = (index) => {
    const bytes = Buffer.from(good);
    bytes[index] ^= 1;
    return bytes;
  };
  const resigned = (change) => {
    const bytes = change(Buffer.from(message({ key: first })));
    return Buffer.concat([bytes, sign(null, bytes, first)]);
  };
  const foreign = message({ key: first });
  const invalid = [
    ["signature_changed", flip(good.length - 1)],
    ["relay_changed_after_signing", flip(good.length - 66)],
    ["time_changed_after_signing", flip(61)],
    ["signed_by_another_key", Buffer.concat([foreign, sign(null, foreign, second)])],
    ["other_prefix", resigned((b) => ((b[20] = 0x32), b))],
    ["unknown_operation", record({ key: first, operation: 4, relay: RELAY })],
    ["put_without_relay", record({ key: first, relay: "" })],
    ["remove_with_relay", record({ key: first, operation: 3, relay: RELAY })],
    ["relay_too_long", record({ key: first, relay: `${long}a` })],
    ["relay_length_wrong", resigned((b) => (b.writeUInt16BE(RELAY.length - 1, 63), b))],
    ["relay_not_utf8", resigned((b) => ((b[b.length - 2] = 0xff), b))],
    ["relay_http", record({ key: first, relay: "http://relay.example.org/" })],
    ["byte_after_signature", Buffer.concat([good, Buffer.from([0])])],
    ["cut_off", good.subarray(0, -1)],
  ].map(([name, bytes]) => ({ name, record: bytes.toString("base64url") }));

  return {
    description:
      "Records and numbers of the DeskPane directory, see protocol/directory.md. The secret keys are the published test keys of RFC 8032.",
    keys: SEEDS.map((seed) => ({
      secret: seed,
      public: publicKey(privateKey(Buffer.from(seed, "hex"))).toString("hex"),
    })),
    records: valid,
    invalid_records: invalid,
    relays: {
      valid: [
        RELAY,
        "https://relay.example.org./",
        "https://relay.example.org:8443/path",
        "https://relay.example.org/@path",
        "https://192.0.2.1/",
        "https://[2001:db8::1]/",
        "https://xn--bcher-kva.example/",
      ],
      invalid: [
        "",
        "relay.example.org",
        "http://relay.example.org/",
        "wss://relay.example.org/",
        "https://relay.example.org",
        "https://RELAY.example.org/",
        "https://relay.example.org:443/",
        "https://user@relay.example.org/",
        "https://@relay.example.org/",
        "https://user:secret@relay.example.org/",
        "https://relay.example.org/?a=b",
        "https://relay.example.org/?",
        "https://relay.example.org/#a",
        "https://relay.example.org/#",
        " https://relay.example.org/",
        "https://relay.example.org/\n",
        "https://relay.example.org\\",
        "https://bücher.example/",
      ],
    },
    numbers: {
      valid: [0, 1, 12_345_678, 38_291_305, 89_999_999].map(numberAt),
      invalid: [
        "",
        "482913057",
        "428913053",
        "082913053",
        "48291305",
        "4829130530",
        "482 913 053",
        "４８２９１３０５３",
      ],
    },
  };
}

export const text = () => `${JSON.stringify(vectors(), null, 2)}\n`;

if (process.argv[1] === fileURLToPath(import.meta.url)) writeFileSync(FILE, text());
