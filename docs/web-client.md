# Browser client

DeskPane for browsers is a preview. It opens a Host in Chrome, Edge, Safari or Firefox on a computer or phone, without installing or pairing anything there. The Host gives out one session key, and the browser needs nothing else.

The client is a folder of static files. It has no server part, loads nothing from other sites and collects nothing.

## Try it

You need the ZIP or a build of your own, Python 3 for the local server, and a Host that offers session keys.

1. Unpack the ZIP. Opening `index.html` directly does not work.
2. Run `python3 serve.py` in the folder, or `py serve.py` on Windows. It listens on `127.0.0.1` only.
3. Open <http://127.0.0.1:8788/>.
4. On the Host, turn on remote access. Under **Open in a browser**, select **Create and copy session key**.
5. Paste it into the page and select **Connect**.

The key works for one browser and for 5 minutes. The app never shows it, only copies it. A Host without the app offers `session-key` and `session-end` in its console. `revoke` is for paired devices and does not end a browser session.

A key without a relay is not given out, because a browser cannot connect without one. Wait until the Host is online and try again.

On Linux the app shares the screen as set up under **System sharing**. **Create and copy session key** gives a session without sound. **Create and copy key with sound** also lets that one browser hear the default output, which mixes all apps that play there, but never the microphone. The choice belongs to the key and ends with its session. Paired devices and later keys do not get it. The Host captures sound only while the page has it turned on. If the computer lacks the parts for sound, the session starts without it and the page says so.

A Host that was started with `--share-with` limits sharing to the devices named there and refuses session keys.

### On a phone

Browsers decode video only on secure pages. `http://127.0.0.1` counts as secure, `http://192.168.…` does not. Put the folder on a static web server with HTTPS that you control. Nobody can reach a Host through it without a key.

Slide to move the pointer and tap to click. Two fingers scroll, a pinch zooms, and a tap with two fingers is a right click. Tap and slide drags. **More → Touch → Direct** puts the pointer under the finger instead.

## Security

- **A key works once.** The first browser that uses it gets the session, also if several try at the same moment. Creating another key withdraws an unused one.
- **The session is temporary.** The Host keeps it in memory only and does not list a paired device. After a lost connection the same page can come back within 3 minutes. **Disconnect**, closing or reloading the page, a new key that is used, **End browser session** and pausing remote access on the Host all end it for good.
- **The rights are limited.** The session can see the screen, hear the sound if the Host shares it, and use the pointer and keyboard. The Host refuses it the terminal, files, the clipboard and gamepads.
- **The Host is verified.** The key contains its public key, and the connection fails if the other side cannot prove that it owns it. The connection is encrypted from the browser to the Host. A relay forwards it without being able to read it.
- **The browser stores no key.** The page makes up an identity for each session and keeps it and the key in memory only. Neither appears in the address, the log or a request to the web server, and the field is emptied at once. Only settings such as the bandwidth limit stay.
- Whoever has an unused key can control the computer. Send it only over a way that you trust, and withdraw it if it went astray. Whoever can change the files on the web server could take it as well, so use the page only from an address that you trust.
- Content security policy limits HTTP and WebSocket requests to the page origin and the configured relays. A WebRTC peer can also send UDP directly to the authenticated Host. Only the encrypted iroh session carries the offer, answer, ICE credentials, both peers’ candidates and DTLS fingerprints.

## Limits

| | |
| --- | --- |
| Path | Signalling and authorization require a relay. The browser prefers direct WebRTC on the LAN, then tries public IPv4 or native IPv6. If either end lacks support, or UDP is unavailable, the relay carries the desktop. |
| Keyboard | Physical keys only, in the US arrangement. For Chinese and other input methods, use the one on the Host. Outside full screen the browser keeps shortcuts such as Ctrl+W. In full screen, Chrome and Edge pass them on. |
| Not included | Clipboard, files, terminal, gamepad, relative mouse movement for games, and virtual displays |
| Tabs | One at a time. A second tab offers to take over. |
| Background | A hidden page stops the picture and releases all keys. It continues when it is shown again. |
| iPhone | Safari has no full screen for pages. The button hides the bar. Add the page to the Home Screen for more room. |
| Sound | Needs Safari 26, Chrome, Edge or Firefox. Older browsers show the picture without sound. On a slow connection parts of the sound are left out rather than played late. |

## Direct sessions

After temporary authentication, both peers negotiate `webrtc_lan` and optionally `webrtc_ice` over encrypted iroh. Without the latter the Host stays on [ICE Lite](https://www.rfc-editor.org/rfc/rfc8445.html#section-2.5) and private IPv4. With full ICE, the browser gives private Host candidates a 250 ms head start after applying the answer. The Host binds physical Ethernet and Wi-Fi sockets. It learns on-link private peers from authenticated checks without resolving browser mDNS names. Public host or server-reflexive candidates allow both ends to send checks. Native IPv6 requires global unicast connectivity and a permitted UDP path. Neither side requires port forwarding. Some NATs allocate a different mapping for each destination, and restrictive networks may block UDP. In those cases the existing relay remains available. There is no TURN service.

**External dependency and privacy.** A static page load makes no ICE requests. After authentication with full ICE, either endpoint can query [Cloudflare's public STUN service](https://developers.cloudflare.com/realtime/turn/faq/) at `stun.cloudflare.com:3478` over UDP. This can happen on a LAN too. The resolver sees the service name. STUN sees the source IP, port and timing, with no DeskPane session key, SDP, input or media. Peers learn each other's connection addresses. The Host obtains IPv4 mappings on the same sockets used for traffic. DNS or STUN failure does not prevent LAN checks. The isolated test Host disables external discovery.

Windows installation includes a Private-profile UDP rule for the installed Host program. An [explicit block takes precedence](https://learn.microsoft.com/en-us/windows/security/operating-system-security/network-security/windows-firewall/rules). Keep local policy intact and use the relay where necessary.

The existing encoders supply H.264 and Opus to native WebRTC tracks. One reliable ordered DataChannel (`deskpane-v1`) carries input, frame tags, presentation feedback and liveness checks. Adjacent absolute pointer moves coalesce for up to 4 ms and flush before other events. Backpressure over 16 KiB triggers fallback. A late tag never delays drawing. Only a tag matching the RTP timestamp still displayed can acknowledge that frame.

- The browser allows 5.5 seconds with Internet discovery or 3.5 seconds otherwise from starting negotiation to channel readiness (`timeout`), then 5 seconds for the first matched picture (`picture`). Once displaying, it allows 3 seconds for a pending update (`stalled`). An unchanged screen needs no new picture. Missing pongs for over 2.2 seconds also trigger fallback (`pong`).
- The Host independently abandons an unready peer after 8 seconds and expires it 3 seconds after the last ping. Losing just WebRTC releases held input and starts relay streams in the existing session. Input resumes on a new picture. Events are never replayed.
- Losing iroh ends the direct peer even if media still flows. The same page may reconnect under the existing temporary session rules after network loss. Explicit withdrawal or ending the visit closes the session and prevents return.
- A video restart can change the video epoch while the Host still confirms the same input desktop. An already active browser keeps that input token so a physical release during the gap reaches the Host. A missing or changed token, loss of control or a path switch still releases held input. A new desktop requires a matching picture.

### Checking the selected path

In session details, **Signalling** stays on encrypted iroh. A WebRTC path label requires a successful selected UDP pair for the inbound video transport, received bytes and a matched canvas presentation. ICE shows browser/Host candidate types. **LAN** means a private Host address or isolated loopback. **Public IPv4** and **Public IPv6** describe the selected Host address. A reported VPN interface or shared/unique-local address gets a separate label. Hidden addresses remain unclassified. Browser stats cannot exclude transparent tunnels or NAT hairpinning. To establish Internet traversal independently, verify distinct networks and the absence of overlays at both ends, confirm the same address family and public peer at the Host, and observe progressing RTP, canvas and DataChannel counts with no corresponding relay media. Keep addresses local to that check. Compare the audio and video bytes with `inbound-rtp` in `RTCPeerConnection.getStats()`. The `transport.selectedCandidatePairId` links to the nominated pair. **Input queued** counts only input events accepted by the browser channel. DataChannel totals also include heartbeats and feedback.

At info level, filter Host logs to `deskpane_host::webrtc`. Match the random session ID across progress and closing reports. Each socket has an index, adapter type, inbound STUN Binding request count, on-subnet count and successful UDP reply count. `stun_probes` and `stun_mapped` count public discovery, `remote_candidates` counts accepted signalled candidates and `outbound_checks` counts sent ICE requests. Only read `family`, `remote_public`, `socket`, `rtt_ms` and `selected_replies` when `pair_selected=true`. These fields clear on loss of the pair or ICE connectivity. Discovery, socket, media and input counters remain cumulative across pair changes within the same peer. Requests alone do not prove authentication. ICE state and pair selection, channel readiness, media submitted, sampled outgoing RTP payload bytes, presentation reports and input counts are separate measures. `presentation_reports` counts received feedback messages. The browser can batch updates or confirm the same still picture every 400 ms. Use **Frames shown** in the browser to count canvas presentations matched to RTP timestamps. Pair and byte samples may be absent on very short sessions. Compare `input_received` (parsed events) with `input_applied` (successful desktop input calls). Only collect aggregate fields. Never save raw descriptions, candidate addresses, keys, input or media.

For a relay comparison use the same ZIP in a new Playwright context with `await context.addInitScript(() => { window.RTCPeerConnection = undefined; });` before navigation and a fresh Session Key. Check the selected codec and encoder as well as the path. A relay may negotiate HEVC. Keep the same display, workload and H.264 capability on both runs when comparing transport performance. The automated tests use a simulated desktop and loopback sockets. They cannot establish physical LAN reachability or Windows hardware encoder performance.

On Windows, correlate the `desktop invalidated` warning with the browser's video and input epoch transitions. `duplication_lost` indicates a DXGI duplication loss, `encoder_failure` indicates a recorded encoder failure, and `input_preserved` identifies a media restart that passed the Host's desktop check. Compare source updates, encoded and sent counts in video health windows with browser RTP reception, decoding and presentation over the same time interval. A configured frame rate alone does not measure throughput.

## Build

You need the Rust version in [`client-web/rust-toolchain.toml`](../client-web/rust-toolchain.toml), which rustup installs by itself, and Python 3. On macOS also run `brew install llvm`, because Apple's compiler cannot produce WebAssembly. On Linux install `clang` and `llvm`.

```bash
scripts/package-web.sh
```

This writes `dist/DeskPane-Web`, a ZIP and its SHA-256. The build includes the default signalling relays. If a Host has its own relay in `iroh.json`, name it:

```bash
scripts/package-web.sh --relay https://relay.example.org
```

The same sources and tools give the same bytes. `SHA256SUMS` in the folder lists every file.

## Test

```bash
cd client-web && cargo test                     # key, frame order, input queue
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

`live.mjs` in the same folder tests against a real Host that shows `test-pattern.html`. It reads a key from a file that only you can read, deletes that file and never prints the key. It also cuts the network with a key held down and reports the pictures by the numbers that the Host gave them.

## Structure

| | |
| --- | --- |
| `client-web/wasm` | Identity, connection, wire protocol and frame order in Rust. Shares `deskpane-protocol` and `deskpane-i18n` with the Host, including the format of the key. |
| `client-web/web` | The page: decoding with WebCodecs, sound, input and interface. Plain JavaScript modules without dependencies. |
| `client-web/bindgen` | Generates the JavaScript part of the WebAssembly module, with the version fixed in `Cargo.lock` |
| `client-web/test-host` | The Host for the browser tests |

`web/js/transport.js` owns the iroh link. `web/js/rtc.js` owns the optional WebRTC peer. `web/js/desktop.js` selects one path per event and manages fallback.
