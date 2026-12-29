// All Host data, including names and pending attempts, stays inside the
// ciphertext. The non-exportable key is local to this browser profile.
// Same-origin scripts and anyone controlling the profile can still use it.
const DATABASE = 'deskpane.pairings.v1';
const STORE = 'vault';
const TTL = 15 * 60_000;
const error = (code) => Object.assign(new Error(code), { code });

async function open(create) {
  // A temporary visit must leave no database behind.
  if (!create && indexedDB.databases && !(await indexedDB.databases()).some((db) => db.name === DATABASE)) return;
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(DATABASE, 1);
    request.onupgradeneeded = () => {
      if (create) request.result.createObjectStore(STORE);
      else {
        request.transaction.abort();
        resolve();
      }
    };
    request.onerror = () => reject(error('pair_storage'));
    request.onsuccess = () => resolve(request.result);
  });
}

// Wait for commit. Request success alone does not imply a successful write.
function transaction(db, mode, run) {
  return new Promise((resolve, reject) => {
    const tx = db.transaction(STORE, mode, { durability: 'strict' });
    tx.onabort = () => reject(error('pair_storage'));
    const result = run(tx.objectStore(STORE));
    tx.oncomplete = () => resolve(result?.result);
  });
}

async function read(db) {
  const sealed = await transaction(db, 'readonly', (store) => store.get('records'));
  if (!sealed) return { entries: [] };
  const { key, iv, data } = sealed;
  if (key.extractable) throw error('pair_storage');
  const bytes = await crypto.subtle.decrypt({ name: 'AES-GCM', iv }, key, data);
  return { key, entries: JSON.parse(new TextDecoder().decode(bytes)) };
}

async function write(db, key, entries) {
  if (!key) key = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt']);
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const text = JSON.stringify(entries);
  const data = await crypto.subtle.encrypt({ name: 'AES-GCM', iv }, key, new TextEncoder().encode(text));
  await transaction(db, 'readwrite', (store) => store.put({ key, iv, data }, 'records'));
  // Test the actual stored CryptoKey, including the browser's cloning support.
  if (JSON.stringify((await read(db)).entries) !== text) throw error('pair_storage');
}

export class Pairings {
  #entries = [];
  #channel = typeof BroadcastChannel === 'function' ? new BroadcastChannel(DATABASE) : null;
  #changed;

  constructor(changed) {
    this.#changed = changed;
    this.#channel?.addEventListener('message', (event) => {
      if (event.data === 'changed') this.restore().then(() => changed(), () => changed('pair_storage'));
    });
  }

  get confirmed() { return this.#entries.filter((entry) => !entry.pending); }
  get unfinished() { return this.#entries.filter((entry) => entry.pending && !entry.superseded); }

  // The lock serializes read/modify/write across tabs. It never spans a
  // network request and is independent of the desktop lock for each Host.
  async #edit(change, create = false) {
    try {
      return await navigator.locks.request(DATABASE, async () => {
        const db = await open(create);
        if (!db) {
          this.#entries = [];
          if (change) throw error('pair_missing');
          return;
        }
        try {
          const { key, entries } = await read(db);
          const live = entries.filter((entry) => !entry.pending || Date.now() - entry.created < TTL);
          const result = change?.(live);
          if ((change && result !== false) || live.length !== entries.length) {
            try {
              await write(db, key, live);
              this.#channel?.postMessage('changed');
            } catch (e) {
              // Pruning an expired attempt is optional on a read-only visit.
              if (change && result !== false) throw e;
            }
          }
          this.#entries = live;
          return result;
        } finally {
          db.close();
        }
      });
    } catch (e) {
      if (['retry_unknown', 'pair_missing'].includes(e.code)) throw e;
      throw error('pair_storage');
    }
  }

  restore() { return this.#edit(); }

  prune() {
    if (this.#entries.some((entry) => entry.pending && Date.now() - entry.created >= TTL)) {
      this.restore().then(() => this.#changed(), () => this.#changed('pair_storage'));
    }
  }

  async prepare(entry, retry) {
    await this.#edit((entries) => {
      if (retry) {
        if (!entries.some((v) => v.id === entry.id && v.pending && !v.superseded
          && v.attempt === entry.attempt && v.secret === entry.secret)) throw error('retry_unknown');
      } else {
        entries.unshift(entry);
      }
    }, !retry);
    // A private browser may grant only temporary storage even on success.
    navigator.storage?.persist?.().catch(() => {});
  }

  async confirm(entry, result, retire) {
    let replaced;
    const saved = await this.#edit((entries) => {
      const index = entries.findIndex((v) => v.id === entry.id && v.pending && !v.superseded);
      if (index < 0) throw error('retry_unknown');
      const confirmed = { ...entries[index], ...result };
      delete confirmed.pending;
      entries.splice(index, 1);
      // Preserve unrelated attempts. A late earlier retry must never replace
      // a newer confirmed pairing, even if the newer one is later removed.
      for (let i = entries.length - 1; i >= 0; i--) {
        const old = entries[i];
        if (old.host !== entry.host) continue;
        if (!old.pending) {
          replaced = old;
          confirmed.lookupAfter = old.lookupAfter;
          entries.splice(i, 1);
        }
        else if (i >= index) old.superseded = true;
      }
      entries.unshift(confirmed);
      return confirmed;
    });
    if (replaced) Promise.resolve().then(() => retire(replaced)).catch(() => {});
    return saved;
  }

  remove(entry) {
    return this.#edit((entries) => {
      const index = entries.findIndex((v) => v.id === entry.id && !!v.pending === !!entry.pending);
      return index < 0 ? false : entries.splice(index, 1)[0];
    });
  }

  reserveLookup(entry) {
    return this.#edit((entries) => {
      const current = entries.find((v) => v.id === entry.id && !v.pending);
      if (!current) throw error('pair_missing');
      const left = current.lookupAfter - Date.now();
      if (left > 0 && left <= 300_000) return false;
      current.lookupAfter = Date.now() + 300_000;
      return true;
    });
  }

  update(entry, changes) {
    return this.#edit((entries) => {
      const current = entries.find((v) => v.id === entry.id && !v.pending);
      if (!current) throw error('pair_missing');
      Object.assign(current, changes);
    });
  }
}
