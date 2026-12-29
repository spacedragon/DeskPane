// A signed directory record is only a candidate. Keep it with this
// pairing in the encrypted vault until Welcome confirms the route.
export function candidate(entry) {
  const remaining = entry.candidate?.until - Date.now();
  if (remaining > 0 && remaining <= 300_000) return entry.candidate.relay;
}

export async function unpairHost(entry, client) {
  const relay = candidate(entry);
  if (relay && relay !== entry.relay) {
    try { return await client({ ...entry, relay }).unpair(); }
    catch { /* A stale route cannot prevent an attempt on the saved one. */ }
  }
  await client(entry).unpair();
}

const unreachable = new Set(['host_unreachable', 'relay_unreachable', 'host_timeout', 'connection_lost']);

export class PairedTransport {
  access = 'paired';
  #entry;
  #directory;
  #pairs;
  #make;
  #relay;
  #transport;
  #takeOverRelay;
  #attempt = 0;
  #ready;

  constructor(entry, { directory, pairs, make, takeOverRelay, ready }) {
    this.#entry = entry;
    this.#directory = directory;
    this.#pairs = pairs;
    this.#make = make;
    this.#ready = ready;
    this.#takeOverRelay = takeOverRelay;
  }

  abort() {
    this.#attempt++;
    this.#transport?.abort();
  }

  async open(options) {
    const attempt = ++this.#attempt;
    const entry = this.#entry;
    const approved = options.automatic ? undefined : this.#takeOverRelay;
    this.#takeOverRelay = undefined;
    const dial = async (relay, claim) => {
      if (attempt !== this.#attempt) throw { kind: 'client', code: 'connection_lost' };
      this.#relay = relay;
      this.#transport = this.#make({ ...entry, relay });
      try {
        return await this.#transport.open({ ...options, takeOver: claim });
      } catch (error) {
        if (!claim && error.code === 'session_busy' && error.holder === 'guest') {
          throw { ...error, busyRelay: relay };
        }
        throw error;
      }
    };
    const lost = (error) => attempt === this.#attempt && error.kind === 'client' && unreachable.has(error.code);
    const remember = async (route) => {
      entry.candidate = route;
      try { await this.#pairs.update(entry, { candidate: route }); }
      catch (error) { if (error.code === 'pair_missing') throw error; }
    };
    const alternate = candidate(entry);
    // A click belongs to the relay that answered. A different relay
    // must first answer an ordinary Hello and obtain its own confirmation.
    const savedFirst = !!approved && approved === entry.relay;
    const first = savedFirst ? entry.relay : alternate ?? entry.relay;
    const other = savedFirst ? alternate : entry.relay;
    try {
      return await dial(first, !!approved && approved === first);
    } catch (error) {
      if (!lost(error)) throw error;
      if (other && other !== first) return dial(other, false);
      let route;
      try {
        route = await this.#directory.lookupHost(entry.host, () => this.#pairs.reserveLookup(entry));
      } catch (lookup) {
        if (lookup.code === 'pair_missing') throw lookup;
        throw error;
      }
      if (!route || route.relay === entry.relay || attempt !== this.#attempt) throw error;
      const pending = { relay: route.relay, until: Date.now() + 300_000 };
      await remember(pending);
      // Never repeat a takeover request after an ambiguous network failure.
      return dial(route.relay, false);
    }
  }

  connected() {
    const entry = this.#entry;
    if (entry.relay !== this.#relay || entry.candidate) {
      const relay = this.#relay;
      this.#pairs.update(entry, { relay, candidate: null }).then(() => {
        entry.relay = relay;
        entry.candidate = null;
      }, () => this.#ready('pair_storage'));
    }
    this.#ready();
  }
}
