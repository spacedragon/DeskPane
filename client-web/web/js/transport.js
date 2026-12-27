// The only module that knows how bytes reach a Host. `desktop.js` needs an
// object with `welcome`, `route`, `send`, `listen`, `rtt` and `close`. A direct
// WebRTC path can provide the same one, with the pairing below unchanged.
import init, { Client, generate_key, host_message, parse_pairing } from './wasm/deskpane_web.js';

export const load = () => init({ module_or_path: new URL('./wasm/deskpane_web_bg.wasm', import.meta.url) });
export const newKey = () => generate_key();
export const hostMessage = (language, text) => host_message(language, text);

/** Throws `{kind, code}` without repeating the text, which may hold a code. */
export function parsePairing(text) {
  const [ticket, id, relay, code] = parse_pairing(text);
  return { ticket, id, relay, code };
}

export class RelayTransport {
  #client;

  constructor(key, name) {
    this.#client = new Client(key, name);
  }

  get deviceId() {
    return this.#client.device_id();
  }

  /** Ends a connection attempt or a pairing request that is still running. */
  abort() {
    this.#client.abort();
  }

  async pair(ticket, code) {
    return JSON.parse(await this.#client.pair(ticket, code));
  }

  async open({ ticket, token }, { sound }) {
    const session = await this.#client.open(ticket, token, sound);
    return {
      route: 'relay',
      welcome: JSON.parse(session.welcome()),
      send: (type, payload) => session.send(JSON.stringify({ type, payload })),
      listen: ({ message, video, gap, audio, closed }) =>
        session.listen(
          (json) => message(JSON.parse(json)),
          (epoch, seq, key, codec, capturedUs, data) => video({ epoch, seq, key, codec, capturedUs, data }),
          gap, audio, closed),
      rtt: () => session.rtt_ms(),
      close: () => session.close(),
    };
  }
}
