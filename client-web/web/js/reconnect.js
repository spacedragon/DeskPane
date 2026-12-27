// What to do when a connection fails or ends. Pure, for the tests.

/** Attempts go on this long after the last working connection. */
export const GIVE_UP_MS = 120_000;
/** The Host frees a desktop at the latest 6 s after its viewer vanished. */
const BUSY_MS = 12_000;

const TRANSIENT = new Set([
  'relay_unreachable', 'host_unreachable', 'connection_lost', 'network_unavailable', 'host_timeout',
]);

/**
 * @param error `{kind, code}` as thrown by the transport
 * @param attempt number of failures in a row, from 1
 * @param elapsed milliseconds since the first of them
 * @param resuming whether a session was running before
 * @returns milliseconds to wait before the next attempt, or null to stop
 */
export function retryDelay(error, { attempt, elapsed, resuming }) {
  // Usually this browser's own earlier session, which is about to end.
  if (error.kind === 'host' && error.code === 'session_busy') return elapsed < BUSY_MS ? 1000 : null;
  if (!resuming || error.kind !== 'client' || !TRANSIENT.has(error.code) || elapsed >= GIVE_UP_MS) return null;
  return Math.min(3000, 500 * 2 ** (attempt - 1));
}
