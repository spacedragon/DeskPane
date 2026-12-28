// Only the checked number goes to the directory. Never send page data,
// cookies or a second request to a redirect target.
const failure = (code) => Object.assign(new Error(code), { code });

export class Directory {
  #cache;
  #delay = 15;
  #blocked;
  #verify;

  constructor(verify) {
    this.#verify = verify;
  }

  forget() {
    this.#cache = undefined;
  }

  async lookup(number) {
    if (this.#cache?.number === number) return this.#cache.route;
    if (this.#blocked?.until > Date.now()) throw failure(this.#blocked.code);
    if (!navigator.onLine) throw failure('network_unavailable');
    const base = document.querySelector('meta[name="directory"]').content;
    let response, body, wait;
    try {
      response = await fetch(new URL('/v1/numbers/' + number, base), {
        cache: 'no-store', credentials: 'omit', redirect: 'error', referrerPolicy: 'no-referrer',
        signal: AbortSignal.timeout(12_000),
      });
      const header = response.headers.get('Retry-After');
      if (/^\d+$/.test(header)) wait = Number(header);
      body = await response.json();
      if (response.status === 200 && typeof body?.record === 'string' && !('error' in body)) {
        const route = this.#verify(body.record);
        this.#cache = { number, route };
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
    this.#blocked = { code, until: Date.now() + (wait ?? this.#delay) * 1000 };
    this.#delay = limited ? 15 : Math.min(86_400, this.#delay * 2);
    throw failure(code);
  }
}
