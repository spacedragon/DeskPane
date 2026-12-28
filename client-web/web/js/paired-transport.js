// A busy response can precede the first Welcome on a replacement relay.
// Keep the candidate in this tab for the user's next click. Persist it only
// when the Host accepts the desktop.
const candidates = new Map();
const unreachable = new Set(['host_unreachable', 'relay_unreachable', 'host_timeout', 'connection_lost']);

export class PairedTransport {
  access = 'paired';
  #entry;
  #directory;
  #pairs;
  #make;
  #relay;
  #transport;
  #takeOver;
  #attempt = 0;
  #ready;

  constructor(entry, { directory, pairs, make, takeOver, ready }) {
    this.#entry = entry;
    this.#directory = directory;
    this.#pairs = pairs;
    this.#make = make;
    this.#ready = ready;
    this.#takeOver = takeOver;
    for (const [id, route] of candidates) {
      if (route.until <= Date.now()) candidates.delete(id);
    }
    const candidate = candidates.get(entry.id);
    this.#relay = candidate?.until > Date.now() ? candidate.relay : entry.relay;
  }

  abort() {
    this.#attempt++;
    this.#transport?.abort();
  }

  async open(options) {
    const attempt = ++this.#attempt;
    const entry = this.#entry;
    const takeOver = this.#takeOver && !options.automatic;
    this.#takeOver = false;
    const dial = (claim) => {
      if (attempt !== this.#attempt) throw { code: 'connection_lost' };
      this.#transport = this.#make({ ...entry, relay: this.#relay });
      return this.#transport.open({ ...options, takeOver: claim });
    };
    try {
      return await dial(takeOver);
    } catch (error) {
      if (attempt !== this.#attempt || error.kind !== 'client' || !unreachable.has(error.code)) throw error;
      let route;
      try {
        route = await this.#directory.lookupHost(entry.host, () => this.#pairs.reserveLookup(entry));
      } catch (lookup) {
        // Missing directory data cannot invalidate a saved Host. During
        // recovery, keep trying the existing relay through a network loss.
        if (lookup.code === 'pair_missing' || lookup.code === 'pair_storage') throw lookup;
        throw error;
      }
      if (!route || route.relay === this.#relay || attempt !== this.#attempt) throw error;
      this.#relay = route.relay;
      candidates.set(entry.id, { relay: this.#relay, until: Date.now() + 300_000 });
      // Never repeat a takeover request after an ambiguous network failure.
      return dial(false);
    }
  }

  connected() {
    const entry = this.#entry;
    if (entry.relay !== this.#relay) {
      const relay = this.#relay;
      this.#pairs.update(entry, { relay }).then(() => {
        entry.relay = relay;
        candidates.delete(entry.id);
      }, () => this.#ready('pair_storage'));
    }
    this.#ready();
  }
}
