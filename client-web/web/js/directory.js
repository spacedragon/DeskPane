// Only the checked number goes to the directory. Never send page data,
// cookies or a second request to a redirect target.
const failure = (code) => Object.assign(new Error(code), { code });

const MAX_BYTES = 4096;
const MAX_WAIT = 3600;

// Count the decoded bytes even if the server omits Content-Length or
// reports the compressed size. Stop reading at the first excessive chunk.
async function readBody(response) {
  const reader = response.body.getReader();
  const data = new Uint8Array(MAX_BYTES);
  let length = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    if (length + value.length > MAX_BYTES) {
      reader.cancel().catch(() => {});
      throw failure('unavailable');
    }
    data.set(value, length);
    length += value.length;
  }
  return JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(data.subarray(0, length)));
}

export class Directory {
  #cache;
  #delay = 15;
  #blocked;
  #verify;
  #queries = new Map();

  constructor(verify) {
    this.#verify = verify;
  }

  forget() {
    this.#cache = undefined;
  }

  get waitSeconds() {
    if (!this.#blocked) return 0;
    const remaining = this.#blocked.until - performance.now();
    if (remaining <= 0) return 0;
    // Adding a fractional clock to a long wait can round the deadline up.
    // Correct the display only. Even a fraction of a millisecond still blocks.
    const rounding = Number.EPSILON * this.#blocked.until;
    return Math.max(1, Math.ceil((remaining - rounding) / 1000));
  }

  async lookup(number) {
    if (this.#cache?.number === number) return this.#cache.route;
    if (this.waitSeconds) throw failure(this.#blocked.code);
    const route = await this.#request('numbers/' + number);
    this.#cache = { number, route };
    return route;
  }

  // The public key is already known. A number change cannot redirect a
  // pairing. Coalesce simultaneous retries and share the cooldown across tabs.
  lookupHost(host, reserve) {
    if (this.#queries.has(host)) return this.#queries.get(host);
    const query = (async () => {
      if (!/^[0-9a-f]{64}$/.test(host) || this.waitSeconds) return;
      // A concurrent number lookup can start a cooldown during storage I/O.
      if (!await reserve() || this.waitSeconds) return;
      const route = await this.#request('keys/' + host);
      if (route.host === host) return route;
    })().finally(() => this.#queries.delete(host));
    this.#queries.set(host, query);
    return query;
  }

  async #request(path) {
    const base = document.querySelector('meta[name="directory"]').content;
    let response, body, wait;
    try {
      response = await fetch(new URL('/v1/' + path, base), {
        cache: 'no-store', credentials: 'omit', redirect: 'error', referrerPolicy: 'no-referrer',
        signal: AbortSignal.timeout(12_000),
      });
      const header = response.headers.get('Retry-After');
      if (/^\d+$/.test(header)) wait = Number(header);
      body = await readBody(response);
      if (response.status === 200 && typeof body?.record === 'string' && !('error' in body)) {
        const route = this.#verify(body.record);
        this.#delay = 15;
        return route;
      }
    } catch {
      // A blocked cross-origin response looks like a network failure. In
      // particular an edge 429 may have neither readable headers nor JSON.
      if (!navigator.onLine) throw failure('network_unavailable');
    }
    if (response?.status === 404 && body?.error === 'not_found') {
      this.#delay = 15;
      throw failure('not_found');
    }
    const limited = response?.status === 429 && body?.error === 'limited';
    const code = limited ? 'limited' : 'unavailable';
    // The hour cap applies to our own backoff. A second pending lookup
    // cannot shorten a wait the service already requested.
    const until = Math.min(Number.MAX_SAFE_INTEGER, performance.now() + (wait ?? this.#delay) * 1000);
    if (!this.#blocked || until >= this.#blocked.until) this.#blocked = { code, until };
    this.#delay = limited ? 15 : Math.min(MAX_WAIT, this.#delay * 2);
    throw failure(code);
  }
}
