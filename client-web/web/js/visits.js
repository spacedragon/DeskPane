// One tab owns each browser identity. Never open its relay endpoint before
// acquiring the lock, even for a pending retry or an explicit End visit.
export const VISITS = 'deskpane.visits.v1';
const PENDING = 15 * 60_000;
export const GAP = 5 * 60_000;
const error = (code) => Object.assign(new Error(code), { code });

async function lock(id) {
  if (!navigator.locks) throw error('storage');
  const abort = new AbortController();
  const timer = setTimeout(() => abort.abort(), 2000);
  try {
    return await new Promise((resolve, reject) => {
      navigator.locks.request('deskpane-visit-' + id, { signal: abort.signal },
        () => new Promise((release) => resolve(release)))
        .catch(() => reject(error(abort.signal.aborted ? 'duplicate' : 'storage')));
    });
  } finally {
    clearTimeout(timer);
  }
}

export class Visits {
  #entries = [];
  #locks = new Map();
  #client;

  constructor(client) {
    this.#client = client;
  }

  #save(entries) {
    try {
      if (entries.length) {
        const data = JSON.stringify(entries);
        sessionStorage.setItem(VISITS, data);
        if (sessionStorage.getItem(VISITS) !== data) throw error('storage');
      } else sessionStorage.removeItem(VISITS);
    } catch {
      throw error('storage');
    }
    this.#entries = entries;
    for (const [id, release] of this.#locks) {
      if (entries.some((entry) => entry.id === id)) continue;
      release();
      this.#locks.delete(id);
    }
  }

  async restore() {
    let entries;
    try {
      entries = JSON.parse(sessionStorage.getItem(VISITS) ?? '[]');
      if (!Array.isArray(entries)) throw error('storage');
    } catch {
      throw error('storage');
    }
    if (!entries.length) return;
    let problem;
    const owned = await Promise.all(entries.map(async (entry) => {
      try {
        if (!entry?.secret || !entry.attempt || entry.purpose !== 'temporary'
          || entry.transport !== 'quic' || !Number.isFinite(entry.created)
          || this.#client(entry).public_key() !== entry.id) throw error('storage');
        if (this.expired(entry)) throw error(entry.pending ? 'retry_unknown' : 'expired');
        const release = await lock(entry.id);
        this.#locks.set(entry.id, release);
        return entry;
      } catch (e) {
        problem = e.code ?? 'storage';
      }
    }));
    this.#save(owned.filter(Boolean));
    return problem;
  }

  get pending() { return this.#entries.find((entry) => entry.pending); }
  get confirmed() { return this.#entries.find((entry) => !entry.pending); }

  expired(entry) {
    return entry.pending ? Date.now() - entry.created >= PENDING
      : entry.until != null && Date.now() > entry.until;
  }

  remove(entry) {
    this.#save(this.#entries.filter((other) => other !== entry));
  }

  prune() {
    const live = this.#entries.filter((entry) => !this.expired(entry));
    if (live.length !== this.#entries.length) this.#save(live);
  }

  update(entry, changes) {
    if (!this.#entries.includes(entry)) return;
    Object.assign(entry, changes);
    this.#save(this.#entries);
  }

  disconnected(entry, reason) {
    this.update(entry, { until: entry.until ?? Date.now() + GAP, reason });
  }

  async admit(route, number, code, previous) {
    if (previous && this.expired(previous)) {
      this.remove(previous);
      throw error('retry_unknown');
    }
    const client = this.#client(previous ?? route);
    const id = client.public_key();
    let pending = previous;
    if (!previous) this.#locks.set(id, await lock(id));
    try {
      const result = await client.exchange(number, code, previous?.attempt, (attempt, secret) => {
        if (previous) {
          if (!this.#entries.includes(previous) || this.expired(previous)) throw error('retry_unknown');
          return;
        }
        const entry = { ...route, id, attempt, secret, created: Date.now(), pending: true,
          purpose: 'temporary', transport: 'quic' };
        this.#save([entry, ...this.#entries]);
        pending = entry;
      });
      // Publish the verified name and token in the same write. No earlier
      // attempt for this Host is retired until this write succeeds.
      const confirmed = { ...pending, ...JSON.parse(result), until: Date.now() + GAP };
      delete confirmed.pending;
      this.#save([confirmed, ...this.#entries.filter((entry) => entry.host !== confirmed.host)]);
      return confirmed;
    } catch (e) {
      if (pending && ['retry_unknown', 'finish_refused', 'finish_busy', 'code_used'].includes(e.code)) {
        this.remove(pending);
      }
      if (!pending) {
        this.#locks.get(id)?.();
        this.#locks.delete(id);
      }
      throw e;
    }
  }
}
