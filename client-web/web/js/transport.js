// The only module that knows how bytes reach a Host. `desktop.js` needs an
// object with `welcome`, `route`, `send`, `listen`, `rtt` and `close`. A direct
// WebRTC path can provide the same one from the same session key.
import init, { check_key, Client, host_message } from './wasm/deskpane_web.js';

export const load = () => init({ module_or_path: new URL('./wasm/deskpane_web_bg.wasm', import.meta.url) });
export const hostMessage = (language, text) => host_message(language, text);
/** Throws `{kind, code}` without repeating the text. */
export const checkKey = (text) => check_key(text);

/** One temporary session. What it was opened with never comes back to the page. */
export class RelayTransport {
  #client;

  constructor(key, name) {
    this.#client = new Client(key, name);
  }

  /** Ends a connection attempt that is still running. */
  abort() {
    this.#client.abort();
  }

  /** Also used to come back after the connection was lost. */
  async open({ sound }) {
    const session = await this.#client.open(sound);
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
      /** With `end` the Host forgets this browser as well. */
      close: ({ end = false } = {}) => session.close(end),
    };
  }
}
