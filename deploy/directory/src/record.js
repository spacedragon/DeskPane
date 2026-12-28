// The signed record of a Host. protocol/directory.md describes the format.

const PREFIX = new TextEncoder().encode("deskpane-directory-v1\0");
const HEAD = PREFIX.length + 1 + 32 + 8 + 2;
const SIGNATURE = 64;
const MAX_RELAY = 255;
const MAX_RECORD = HEAD + MAX_RELAY + SIGNATURE;

export const PUT = 1;
export const CHANGE = 2;
export const REMOVE = 3;

/** Strict base64url without padding, or null. Every record has one spelling. */
export function decode(text) {
  if (typeof text !== "string" || text.length > Math.ceil((MAX_RECORD * 4) / 3)) return null;
  if (!/^[A-Za-z0-9_-]+$/.test(text) || text.length % 4 === 1) return null;
  const binary = atob(text.replaceAll("-", "+").replaceAll("_", "/"));
  const bytes = Uint8Array.from(binary, (c) => c.charCodeAt(0));
  return encode(bytes) === text ? bytes : null;
}

export function encode(bytes) {
  return btoa(String.fromCharCode(...bytes))
    .replaceAll("+", "-")
    .replaceAll("/", "_")
    .replaceAll("=", "");
}

/**
 * An `https` address without user, query or fragment, spelled as the URL
 * standard writes it. That is how `RelayUrl` in the Host prints it. One
 * spelling keeps readers from disagreeing about what was signed.
 */
export function validRelay(text) {
  let url;
  try {
    url = new URL(text);
  } catch {
    return false;
  }
  // An empty user, as in "https://@host/", is not in `href`. An empty query or
  // fragment is, but not in `search` and `hash`.
  return (
    url.protocol === "https:" &&
    url.href === text &&
    !url.username &&
    !url.password &&
    !/[?#]/.test(text)
  );
}

/** Reads the fields without checking the signature. Null if anything is off. */
export function parse(bytes) {
  if (bytes.length < HEAD + SIGNATURE || bytes.length > MAX_RECORD) return null;
  if (PREFIX.some((byte, i) => bytes[i] !== byte)) return null;
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.length);
  const operation = bytes[PREFIX.length];
  const key = bytes.slice(PREFIX.length + 1, PREFIX.length + 33);
  // Above 2^53 this rounds, but such a time is refused as wrong anyway.
  const time = Number(view.getBigUint64(PREFIX.length + 33));
  const length = view.getUint16(PREFIX.length + 41);
  if (bytes.length !== HEAD + length + SIGNATURE) return null;
  let relay;
  try {
    relay = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(
      bytes.subarray(HEAD, HEAD + length),
    );
  } catch {
    return null;
  }
  if (operation === REMOVE) {
    if (length !== 0) return null;
  } else if ((operation !== PUT && operation !== CHANGE) || !validRelay(relay)) {
    return null;
  }
  return { operation, key, time, relay };
}

export async function verify(bytes, key) {
  const end = bytes.length - SIGNATURE;
  try {
    const imported = await crypto.subtle.importKey("raw", key, "Ed25519", false, ["verify"]);
    return await crypto.subtle.verify(
      "Ed25519",
      imported,
      bytes.subarray(end),
      bytes.subarray(0, end),
    );
  } catch {
    return false;
  }
}
