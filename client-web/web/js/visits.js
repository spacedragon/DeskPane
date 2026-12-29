import { unpairHost } from './paired-transport.js';
// One tab owns each browser identity. Never open its relay endpoint before
// acquiring the lock, even for a pending retry or an explicit End visit.
import { GAP_MS, retryClock } from './reconnect.js';
import * as recovery from './visit-recovery.js';

export const VISITS = 'deskpane.visits.v1';
const PENDING = 15 * 60_000;
const GAP = GAP_MS.guest;
const error = (code) => Object.assign(new Error(code), { code });

async function lock(id) {
  if (!navigator.locks) throw error('storage');
  // A copy must not queue ahead of its source if the source reloads.
  // A reload itself can briefly overlap the outgoing document.
  const reload = performance.getEntriesByType('navigation')[0]?.type === 'reload';
  const abort = new AbortController();
  const timer = setTimeout(() => abort.abort(), 2000);
  try {
    return await new Promise((resolve, reject) => {
      navigator.locks.request('deskpane-visit-' + id, reload ? { signal: abort.signal } : { ifAvailable: true },
        (held) => held ? new Promise((release) => resolve(release)) : reject(error('duplicate')))
        .catch(() => reject(error(reload && abort.signal.aborted ? 'lock_timeout' : 'storage')));
    });
  } finally {
    clearTimeout(timer);
  }
}

export class Visits {
  #entries = [];
  #locks = new Map();
  #client;
  #warn;
  #pairs;
  endWarning = null;

  constructor(client, warn, pairs) {
    this.#pairs = pairs;
    this.#client = client;
    this.#warn = warn;
  }

  #save(entries, { cleanup = false, ending = [], close } = {}) {
    try {
      if (entries.length) {
        const data = JSON.stringify(entries);
        sessionStorage.setItem(VISITS, data);
        if (sessionStorage.getItem(VISITS) !== data) throw error('storage');
      } else sessionStorage.removeItem(VISITS);
      // A verified rewrite resolves the local warning independently of
      // whether the previous Host could be notified.
      if (this.endWarning?.local) {
        this.endWarning = this.endWarning.result === 'end_offline'
          ? { name: this.endWarning.name, result: 'end_offline' } : null;
      }
    } catch {
      if (!cleanup) throw error('storage');
      // Quota or permission changes must not leave a stale automatic
      // reconnect after takeover, or block Disconnect and End visit.
      let cleared = false;
      try {
        sessionStorage.removeItem(VISITS);
        cleared = true;
      } catch { /* Storage was disabled. */ }
      if (!ending.length) this.#warn?.('storage');
      else if (!cleared) this.endWarning = { local: 'end_storage' };
      else if (entries.length) this.endWarning = { local: 'end_cleared' };
    }
    for (const entry of this.#entries) {
      if (entry.visit && this.#locks.has(entry.id) && !entries.some((next) => next.visit === entry.visit)) recovery.forget(entry);
    }
    this.#entries = entries;
    const notices = [];
    for (const [id, release] of this.#locks) {
      if (entries.some((entry) => entry.id === id)) continue;
      this.#locks.delete(id);
      // The identity is no longer accessible here. Keep its Web Lock
      // until the last endpoint using it has finished, even on failure.
      const entry = ending.find((old) => old.id === id);
      if (entry) notices.push(this.#notify(entry, close).finally(release));
      else release();
    }
    if (ending.length) return Promise.all(notices);
  }

  async #notify(entry, close) {
    // A live desktop can carry the end notice on its existing connection.
    if (close?.()) return;
    // Bound binding and dialing together, including replacement notices.
    // Abort before the caller releases this identity's lock.
    const client = this.#client(entry);
    let timer;
    try {
      const deadline = new Promise((_, reject) => {
        timer = retryClock.schedule(() => {
          reject(error('end_offline'));
          client.abort();
        }, 5000);
      });
      await Promise.race([client.end_visit(), deadline]);
    } finally {
      retryClock.cancel(timer);
    }
  }

  async restore() {
    recovery.sweep();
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
          || (entry.pending ? 'token' in entry || 'name' in entry : !entry.token || !entry.name)
          || entry.transport !== 'quic' || !Number.isFinite(entry.created)
          || this.#client(entry).public_key() !== entry.id) throw error('storage');
        if (this.expired(entry)) throw error(entry.pending ? 'retry_unknown' : 'expired');
        const release = await lock(entry.id);
        this.#locks.set(entry.id, release);
        if (!entry.pending) {
          // Read only after the previous owner has released the lock.
          const state = recovery.read(entry);
          if (state) entry.until = state.expires;
          if (state && !state.stopped) {
            entry.busySince = state.busySince;
            entry.reason = state.busySince == null ? null : 'busy';
          } else {
            entry.reason ||= 'disconnected';
            entry.busySince = null;
            entry.until ??= Date.now() + GAP;
          }
        }
        return entry;
      } catch (e) {
        problem = e.code ?? 'storage';
        // The outgoing document can still be shutting down. Retain the
        // record, but never expose it to the UI without owning the lock.
        if (problem === 'lock_timeout') return entry;
      }
    }));
    this.#save(owned.filter(Boolean));
    return problem;
  }

  get unfinished() { return this.#entries.filter((entry) => entry.pending && this.#locks.has(entry.id)); }
  get available() { return this.#entries.filter((entry) => !entry.pending && this.#locks.has(entry.id)); }
  get pending() { return this.unfinished[0]; }
  get confirmed() { return this.available[0]; }
  get automatic() {
    const entry = this.#entries[0];
    if (!entry || entry.pending || !this.#locks.has(entry.id)) return null;
    if (entry.reason && !(entry.reason === 'busy' && Number.isFinite(entry.busySince))) return null;
    return this.canRetry(entry) ? entry : null;
  }

  canRetry(entry) {
    const state = recovery.read(entry);
    return !!state && !state.stopped && state.expires >= Date.now();
  }

  expired(entry) {
    return entry.pending ? Date.now() - entry.created >= PENDING
      : entry.until != null && Date.now() > entry.until;
  }

  remove(entry) {
    this.#save(this.#entries.filter((other) => other !== entry), { cleanup: true });
  }

  async end(entry, close) {
    this.endWarning = null;
    try {
      await this.#save(this.#entries.filter((other) => other !== entry), { cleanup: true, ending: [entry], close });
      if (this.endWarning) this.endWarning.result = 'end_sent';
    } catch {
      this.endWarning = { local: this.endWarning?.local ?? 'end_removed', name: entry.name, result: 'end_offline' };
    }
  }

  prune() {
    for (const entry of this.available) {
      if (entry.until == null) recovery.renew(entry);
    }
    const live = this.#entries.filter((entry) => !this.expired(entry));
    if (live.length !== this.#entries.length) this.#save(live, { cleanup: true });
  }

  update(entry, changes) {
    if (!this.#entries.includes(entry)) return;
    Object.assign(entry, changes);
    recovery.publish(entry, changes.until === null);
    const entries = changes.until === null ? [entry, ...this.#entries.filter((other) => other !== entry)] : this.#entries;
    this.#save(entries, { cleanup: changes.until != null });
  }

  disconnected(entry, reason, busySince = null) {
    if (entry.until != null && entry.reason === reason && entry.busySince === busySince) return;
    this.update(entry, { until: entry.until ?? Date.now() + GAP, reason, busySince });
  }

  async admit(route, number, code, previous) {
    if (previous && this.expired(previous)) {
      if (previous.purpose === 'paired') await this.#pairs.remove(previous);
      else this.remove(previous);
      throw error('retry_unknown');
    }
    const client = this.#client(previous ?? route);
    const id = client.public_key();
    let pending = previous, paired = previous?.purpose === 'paired';
    // A pending pairing can be offered in several tabs. One tab at a
    // time may retry its exchange, before any desktop lock is needed.
    const release = previous && !paired ? null : await lock(id);
    try {
      const result = await client.exchange(number, code, previous?.attempt, async (attempt, secret, purpose) => {
        if (previous && purpose !== previous.purpose) throw error('storage');
        if (purpose === 'paired') {
          paired = true;
          const entry = previous ?? { ...route, id, attempt, secret, created: Date.now(), pending: true,
            purpose, transport: 'quic' };
          await this.#pairs.prepare(entry, !!previous);
          pending = entry;
          return;
        }
        if (purpose !== 'temporary') throw error('storage');
        if (previous) {
          if (!this.#entries.includes(previous) || this.expired(previous)) throw error('retry_unknown');
          this.#save(this.#entries);
          return;
        }
        const entry = { ...route, id, attempt, secret, created: Date.now(), pending: true,
          purpose, transport: 'quic' };
        this.#save([entry, ...this.#entries]);
        this.#locks.set(id, release);
        pending = entry;
      }, previous?.purpose);
      if (paired) return await this.#pairs.confirm(pending, JSON.parse(result), (old) => unpairHost(old, this.#client));
      // Publish name and token together, replacing only this attempt.
      if (!this.#entries.includes(pending)) throw error('retry_unknown');
      const confirmed = { ...pending, ...JSON.parse(result), until: Date.now() + GAP };
      delete confirmed.pending;
      // Replace the old grant in the same successful storage write. A
      // different attempt or Host is never part of this replacement.
      const replaced = this.#entries.filter((entry) => !entry.pending && entry.host === confirmed.host);
      recovery.publish(confirmed, true);
      try {
        const entries = [confirmed, ...this.#entries.filter((entry) => entry !== pending && !replaced.includes(entry))];
        this.#save(entries, { ending: replaced })?.catch(() => {});
      } catch (e) {
        recovery.forget(confirmed);
        throw e;
      }
      return confirmed;
    } catch (e) {
      if (pending && ['retry_unknown', 'finish_refused', 'finish_busy', 'exchange_busy_finish', 'code_used'].includes(e.code)) {
        if (paired) await this.#pairs.remove(pending);
        else this.remove(pending);
      }
      if (e.code === 'exchange_busy_finish') throw error('exchange_busy');
      if (paired && e.code === 'storage') throw error(previous ? 'pair_storage' : 'pair_prepare');
      throw e;
    } finally {
      if (paired || !pending) release?.();
    }
  }
}
