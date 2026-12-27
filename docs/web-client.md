# Browser client

DeskPane for browsers is a preview. It opens a Host in Chrome, Edge, Safari or Firefox on a computer or phone, without installing anything there. The Host needs no change and sees an ordinary paired device.

The client is a folder of static files. It has no server part, loads nothing from other sites and collects nothing.

## Try it

You need the ZIP or a build of your own, and Python 3 for the local server.

1. Unpack the ZIP. Opening `index.html` directly does not work.
2. Run `python3 serve.py` in the folder, or `py serve.py` on Windows. It listens on `127.0.0.1` only.
3. Open <http://127.0.0.1:8788/>.
4. On the Host, turn on remote access and copy the pairing info.
5. Paste it under **Add a Host**, select **Pair** and then **Connect**.

A connection code without a relay works only in the local network, where a browser cannot use it. The page says so. Wait until the Host is online and copy the code again.

A Linux Host that limits sharing to named devices needs the device ID of this browser. Pair first, then copy the ID from **This browser**, pass it to the Host as `--share-with` and connect.

### On a phone

Browsers decode video only on secure pages. `http://127.0.0.1` counts as secure, `http://192.168.…` does not. Put the folder on a static web server with HTTPS that you control. Nobody can reach a Host through it without pairing.

Slide to move the pointer and tap to click. Two fingers scroll, a pinch zooms, and a tap with two fingers is a right click. Tap and slide drags. **More → Touch → Direct** puts the pointer under the finger instead.

## Security

- **Pairing** uses the normal one-time code. Every connection then needs the token that the Host issued to this browser, and the key of this browser.
- **The Host is verified.** The connection code contains its public key, and the connection fails if the other side cannot prove that it owns that key. The connection is encrypted from the browser to the Host. A relay forwards it without being able to read it.
- **Credentials** are never put into the address, the log or a request to the web server. After pairing, the page empties its fields.
- **The key and the tokens are in the browser's storage** (IndexedDB of this site). Whoever can use the browser profile, or change the files on the web server, can use them. Serve the page only from an address that you trust, and give it an origin of its own.
- **Clear this browser's identity** deletes the key, the Hosts and the settings. The Host still lists the old device. The browser cannot remove that entry, so revoke it on the Host. The page shows the ID to look for.
- **Revoking on the Host** ends a running session at once.
- A Host does not limit what a paired device may do to what this page offers. The same pairing would also allow a terminal or files with another program that has the key.
- The page can only contact its own origin and the relays that were chosen for the build. A content security policy enforces that.

## Limits

| | |
| --- | --- |
| Path | Always through a relay, never direct. Expect more delay than in the app. The default relays are shared and can limit the rate. |
| Keyboard | Physical keys only, in the US arrangement. For Chinese and other input methods, use the one on the Host. Outside full screen the browser keeps shortcuts such as Ctrl+W. In full screen, Chrome and Edge pass them on. |
| Not included | Clipboard, files, terminal, gamepad, relative mouse movement for games, and virtual displays |
| Tabs | One at a time. A second tab offers to take over. |
| Background | A hidden page stops the picture and releases all keys. It continues when it is shown again. |
| iPhone | Safari has no full screen for pages. The button hides the bar. Add the page to the Home Screen for more room, and so that Safari does not delete the pairing after 7 days without a visit. |
| Sound | Needs Safari 26, Chrome, Edge or Firefox. Older browsers show the picture without sound. |

## Build

You need the Rust version in [`client-web/rust-toolchain.toml`](../client-web/rust-toolchain.toml), which rustup installs by itself, and Python 3. On macOS also run `brew install llvm`, because Apple's compiler cannot produce WebAssembly. On Linux install `clang` and `llvm`.

```bash
scripts/package-web.sh
```

This writes `dist/DeskPane-Web`, a ZIP and its SHA-256. The page may contact only the default relays. If a Host has its own relay in `iroh.json`, name it:

```bash
scripts/package-web.sh --relay https://relay.example.org
```

The same sources and tools give the same bytes. `SHA256SUMS` in the folder lists every file.

## Test

```bash
cd client-web && cargo test                     # connection code, frame order, input queue
cd tests && npm ci && npm run unit              # page logic
```

The browser tests need FFmpeg, Chrome and the browsers of Playwright. They run the real Host session code with a simulated desktop, a temporary identity and a relay on `127.0.0.1`. Nothing is captured or injected.

```bash
scripts/package-web.sh --name DeskPane-Web-Loopback --relay http://127.0.0.1:3340
(cd client-web && cargo build --release -p web-test-host)
cd client-web/tests
npx playwright install webkit firefox
WEB_BROWSER=webkit npm run browser              # chrome, webkit or firefox
```

`live.mjs` in the same folder tests against a real Host that shows `test-pattern.html`. It reads the pairing info from a file that only you can read, deletes that file and never prints it.

## Structure

| | |
| --- | --- |
| `client-web/wasm` | Identity, connection, wire protocol and frame order in Rust. Uses `deskpane-protocol` and `deskpane-i18n` unchanged. |
| `client-web/web` | The page: decoding with WebCodecs, sound, input, storage and interface. Plain JavaScript modules without dependencies. |
| `client-web/bindgen` | Generates the JavaScript part of the WebAssembly module, with the version fixed in `Cargo.lock` |
| `client-web/test-host` | The Host for the browser tests |

`web/js/transport.js` is the only module that knows how bytes reach a Host. A direct WebRTC path can later provide the same small interface. Pairing and the rest of the page stay as they are.
