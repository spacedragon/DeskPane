// Session keys expire sooner than guests. The Host enforces both deadlines.
export const GAP_MS = { legacy: 180_000, guest: 300_000, paired: Infinity };
export const BUSY_MS = 12_000;
export const retryClock = {
  now: () => performance.now(),
  schedule: (fn, ms) => setTimeout(fn, ms),
  cancel: (timer) => clearTimeout(timer),
};
const TRANSIENT = new Set([
  'relay_unreachable', 'host_unreachable', 'connection_lost', 'network_unavailable', 'host_timeout',
]);

/** A lost socket can still own the desktop while the Host cleans it up. */
export function retryDelay(error, { access, attempt, elapsed, resuming, automatic, busyElapsed }) {
  if (elapsed >= GAP_MS[access] || error.message === 'taken_over' || error.holder === 'guest') return null;
  if (error.kind === 'host' && error.code === 'session_busy') {
    return automatic && busyElapsed < BUSY_MS ? Math.min(1000, BUSY_MS - busyElapsed) : null;
  }
  if ((!resuming && access !== 'guest') || error.kind !== 'client' || !TRANSIENT.has(error.code)) return null;
  return Math.min(3000, 500 * 2 ** (attempt - 1), GAP_MS[access] - elapsed);
}
