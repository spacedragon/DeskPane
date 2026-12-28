// A signed directory record is only a candidate. Keep it with this
// pairing in the encrypted vault until Welcome confirms the route.
function candidate(entry) {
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
    const dial = (relay, claim) => {
      if (attempt !== this.#attempt) throw { kind: 'client', code: 'connection_lost' };
      this.#relay = relay;
      this.#transport = this.#make({ ...entry, relay });
      return this.#transport.open({ ...options, takeOver: claim });
    };
    const lost = (error) => attempt === this.#attempt && error.kind === 'client' && unreachable.has(error.code);
    const remember = async (route) => {
      entry.candidate = route;
      try { await this.#pairs.update(entry, { candidate: route }); }
      catch (error) { if (error.code === 'pair_missing') throw error; }
    };
    const alternate = candidate(entry);
    if (alternate && alternate !== entry.relay) {
      try { return await dial(alternate, takeOver); }
      catch (error) {
        if (!lost(error)) throw error;
        await remember(null);
      }
    }
    try {
      return await dial(entry.relay, takeOver && !alternate);
    } catch (error) {
      if (!lost(error)) throw error;
      let route;
      try {
        route = await this.#directory.lookupHost(entry.host, () => this.#pairs.reserveLookup(entry));
      } catch (lookup) {
        if (lookup.code === 'pair_missing') throw lookup;
        throw error;
      }
      if (!route || route.relay === entry.relay || route.relay === alternate || attempt !== this.#attempt) throw error;
      const pending = { relay: route.relay, until: Date.now() + 300_000 };
      await remember(pending);
      // Never repeat a takeover request after an ambiguous network failure.
      try { return await dial(route.relay, false); }
      catch (failure) {
        if (lost(failure)) await remember(null);
        throw failure;
      }
    }
  }

  connected() {
    const entry = this.#entry;
    if (entry.relay !== this.#relay) {
      const relay = this.#relay;
      this.#pairs.update(entry, { relay, candidate: null }).then(() => {
        entry.relay = relay;
        entry.candidate = null;
      }, () => this.#ready('pair_storage'));
    }
    this.#ready();
  }
}
