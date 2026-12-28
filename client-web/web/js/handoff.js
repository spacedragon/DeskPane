// The requester holds a unique lease while queued for the desktop. An old
// tab may wake after the move timed out or the requester navigated away.
function acquire(name, options) {
  return new Promise((resolve, reject) => {
    navigator.locks.request(name, options, (held) => {
      if (!held) return resolve(null);
      return new Promise((release) => resolve(release));
    }).catch(reject);
  });
}

export async function claim(name, move, abort) {
  if (!move) return acquire(name, { ifAvailable: true });
  const id = crypto.randomUUID();
  const until = Date.now() + 5000;
  const timer = setTimeout(() => abort.abort(), 5000);
  let channel, release;
  try {
    release = await acquire(id, { signal: abort.signal });
    if (typeof BroadcastChannel === 'function') {
      channel = new BroadcastChannel(name);
      channel.onmessage = ({ data }) => {
        if (data.id === id && data.type === 'ready' && Date.now() < until && !abort.signal.aborted) {
          channel.postMessage({ type: 'confirm', id, until });
        }
      };
      channel.postMessage({ type: 'request', id, until });
    }
    return await acquire(name, { signal: abort.signal });
  } finally {
    clearTimeout(timer);
    channel?.close();
    release?.();
  }
}

export function receiveMove(channel, disconnect) {
  let offer;
  channel.onmessage = async ({ data }) => {
    if (!data?.id || !(Date.now() < data.until)) return;
    if (data.type === 'request') {
      offer = data;
      channel.postMessage({ type: 'ready', id: data.id });
    } else if (data.type === 'confirm' && offer?.id === data.id && offer.until === data.until) {
      const lease = await acquire(data.id, { ifAvailable: true });
      if (lease) { lease(); return; }
      if (offer?.id !== data.id || Date.now() >= data.until) return;
      offer = null;
      disconnect();
    }
  };
}
