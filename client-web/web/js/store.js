// Everything this browser remembers. It stays in IndexedDB on this origin and
// is never part of a URL, a log message or a request.
const NAME = 'deskpane';
const ENTRIES = 'entries';

const settled = (request) => new Promise((resolve, reject) => {
  request.onsuccess = () => resolve(request.result);
  request.onerror = () => reject(request.error);
  request.onblocked = () => reject(new Error('blocked'));
});

let opened = null;

function database() {
  if (!opened) {
    const request = indexedDB.open(NAME, 1);
    request.onupgradeneeded = () => request.result.createObjectStore(ENTRIES);
    opened = settled(request);
    opened.then((db) => { db.onversionchange = () => { db.close(); opened = null; }; }, () => { opened = null; });
  }
  return opened;
}

async function entries(mode) {
  return (await database()).transaction(ENTRIES, mode, { durability: 'strict' });
}

export async function read(key) {
  return settled((await entries('readonly')).objectStore(ENTRIES).get(key));
}

/** Resolves once the value is stored, not only queued. */
export async function write(key, value) {
  const transaction = await entries('readwrite');
  transaction.objectStore(ENTRIES).put(value, key);
  await new Promise((resolve, reject) => {
    transaction.oncomplete = resolve;
    transaction.onabort = transaction.onerror = () => reject(transaction.error);
  });
}

/** Deletes the identity, all Hosts and all settings. */
export async function clear() {
  if (opened) (await opened).close();
  opened = null;
  await settled(indexedDB.deleteDatabase(NAME));
}

/** Asks the browser not to evict the pairing when space runs out. */
export const keep = () => navigator.storage?.persist?.().catch(() => false);

/**
 * Two pages with one identity would push each other off the relay. Resolves to
 * false if another page is open, unless `takeOver` is set. `lost` is called
 * when another page takes over later.
 */
export function claim({ takeOver = false, lost }) {
  if (!navigator.locks) return Promise.resolve(true);
  return new Promise((resolve) => {
    navigator.locks.request(NAME, takeOver ? { steal: true } : { ifAvailable: true }, (lock) => {
      resolve(lock !== null);
      return lock && new Promise(() => {});
    }).catch(lost);
  });
}
