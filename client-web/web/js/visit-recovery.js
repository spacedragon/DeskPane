// A popup can inherit a snapshot of sessionStorage long before it starts.
// Only the owner of the visit lock publishes recovery decisions. Use opaque
// random IDs unrelated to the Host, the client's key or the code exchange.
import { GAP_MS } from './reconnect.js';

const PREFIX = 'deskpane.recovery.v1.';
const key = (entry) => PREFIX + entry.visit;
const gap = GAP_MS.guest;

export function forget(entry) {
  if (!entry.visit) return;
  try { localStorage.removeItem(key(entry)); } catch { /* Storage is disabled. */ }
}

export function sweep() {
  try {
    for (const name of Object.keys(localStorage)) {
      if (!name.startsWith(PREFIX)) continue;
      try {
        const state = JSON.parse(localStorage.getItem(name));
        if (Number.isFinite(state?.expires) && state.expires >= Date.now()) continue;
      } catch { /* Invalid records cannot authorize automatic recovery. */ }
      localStorage.removeItem(name);
    }
  } catch { /* The user can still reconnect manually. */ }
}

export function read(entry) {
  if (!entry.visit || !entry.round) return null;
  try {
    const state = JSON.parse(localStorage.getItem(key(entry)));
    if (state?.round === entry.round && typeof state.stopped === 'boolean'
      && Number.isFinite(state.expires)
      && (state.busySince === null || Number.isFinite(state.busySince))) return state;
  } catch { /* The user can still reconnect manually. */ }
  return null;
}

export function publish(entry, fresh = false) {
  if (fresh) {
    entry.visit ??= crypto.randomUUID();
    entry.round = crypto.randomUUID();
  } else if (!read(entry)) return;
  const busySince = entry.busySince ?? null;
  const stopped = !!entry.reason && busySince === null;
  const expires = entry.until ?? Date.now() + gap;
  try {
    localStorage.setItem(key(entry), JSON.stringify({ round: entry.round, busySince, stopped, expires }));
  } catch {
    // Quota failures must not leave an older permission to retry.
    forget(entry);
  }
}

// Bound orphaned metadata after a crash without limiting a live session.
export function renew(entry) {
  const state = read(entry);
  if (state && !state.stopped && state.expires - Date.now() < gap / 2) publish(entry);
}
