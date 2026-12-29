# Browser client

DeskPane for browsers is a preview. It opens a Host in Chrome, Edge, Safari or Firefox on a computer or phone, without installing an app there. Use a short number and code, a temporary link, a saved pairing or an older session key.

The page serves its own static assets and collects no analytics. Short numbers require the directory and a relay. A session key uses the relay directly. A saved pairing can use its last working relay without a directory lookup.

## Try it

You need the ZIP or a build of your own, Python 3 for the local server and a Host with remote access enabled.

1. Unpack the ZIP. Opening `index.html` directly does not work.
2. Run `python3 serve.py` in the folder, or `py serve.py` on Windows. It listens on `127.0.0.1` only.
3. Open <http://127.0.0.1:8788/>.
4. Choose one of the following ways to connect.

### Short number and code

On a Host with a registered number, use `number` and `code` in the console. On the page, enter the nine-digit number and the six-character code. Spaces and hyphens are optional and letter case does not matter. Select **Connect**. A temporary link opens the same form with both fields filled in. Opening the link alone does not use the code.

The Host chooses what the code allows. A temporary code admits one visitor within ten minutes. A long-term code pairs the browser. **Never enter a long-term code on a shared device.**

- Reloading the tab resumes a visit. Turn sound back on with a click. **Disconnect** keeps access in this tab for up to five minutes. Each successful reconnect clears that deadline. If someone turns remote access off and back on at the Host, you may need a new code. There is no overall time limit.
- When the desktop is in use or a paired device takes it over, wait until it is free and select **Reconnect** before the countdown ends. A visitor cannot take control from another user. During automatic recovery, the page retries a busy desktop once per second for up to twelve seconds while the old connection may be closing. The twelve seconds start at the first busy reply and include network failures, pending connections, reloads and time in the background. The tab keeps the first busy time until a successful connection or a stop. Either clock can end the window. A clock reset before the first busy time also stops automatic recovery. A hidden page waits until visible and checks the deadline before dialing, including on reload. A takeover stops recovery immediately. If more than one visit is available, select one by Host and time before reconnecting or ending it.
- **On a shared computer, select End visit before leaving.** Closing the tab normally clears its storage, but a browser may restore it from disk. If the tab cannot clear its record, close the tab. A disconnected visit or a replacement gives the end request up to five seconds before releasing the old identity. If the Host was unreachable, end the guest there too for immediate revocation.
- If confirmation was interrupted, select **Retry last connection** and enter the previous code. The tab keeps the unfinished attempt for up to 15 minutes. The Host may already have forgotten it. Entering a short number and code in the normal form always starts a new attempt. Once saved, a new confirmed visit replaces this tab’s earlier visit to the same Host and tries to end it there. Visits to other Hosts and all other unfinished attempts stay intact. If several are unfinished, choose the correct one by time.
- If number lookup fails, check the number on the Host and check connectivity. Respect any request to wait before trying again. Session keys still work without the directory. A custom relay needs a page built for that relay.

### Pair this browser

On your own device, ask the Host operator for a long-term code (console command `code long-term`). A guest must leave the desktop before the Host can create one. Enter it in the usual form. After connecting, check the Host name. The browser remembers the Host in **My Hosts**. Select **Connect** there next time. Disconnecting or restarting either side keeps the pairing.

- A guest may already be connected. Check the visitor name before selecting **Take over**. This disconnects that guest. Automatic retries always wait for your decision. Another paired device must disconnect before you can use the desktop.
- You can use different Hosts in separate tabs. For the same Host, **Open in this tab** asks the other tab to disconnect first.
- **Unpair** clears the local record first, then asks the Host to revoke this browser. Look for confirmation that both sides were cleared. If the Host did not confirm, check its device list and remove this browser there. Removing the browser on the Host ends a live session. The local record stays until you choose to remove it or pair again.
- If a pairing was interrupted, use **Retry last connection** with the original code within 15 minutes. Every attempt is separate. A confirmed new pairing replaces the saved pairing for that Host and hides older unfinished pairings for it. Review the Host’s device list for obsolete browser entries.
- If you clear site data, switch browser profiles or close a private window, you may lose access. Remove any remaining entry on the Host and pair again. Allow site storage and free space before retrying a failed save. The browser requests persistent storage, which may be denied. Safari can evict unused site data. On iPhone, add the page to your Home Screen and pair there.
- An older Host can reject the removal request. When downgrading, earlier Hosts ignore the separate browser list and may discard it on their next save. Check both device lists after upgrading again. Re-pair if needed.

### Session key

On the Host, under **Open in a browser**, select **Create and copy session key**. On the page, expand **Use a legacy session key**, paste the key and select **Connect**.

The key works for one browser and for 5 minutes. The app never shows it, only copies it. A Host without the app offers `session-key` and `session-end` in its console. `revoke` is for paired devices and does not end a legacy session.

A key without a relay is not given out, because a browser cannot connect without one. Wait until the Host is online and try again.

On Linux the app shares the screen as set up under **System sharing**. **Create and copy session key** gives a session without sound. **Create and copy key with sound** also lets that one browser hear the default output, which mixes all apps that play there, but never the microphone. The choice belongs to the key and ends with its session. Paired devices and later keys do not get it. The Host captures sound only while the page has it turned on. If the computer lacks the parts for sound, the session starts without it and the page says so.

A Host that was started with `--share-with` limits sharing to the devices named there and refuses session keys.

### On a phone

Browsers decode video only on secure pages. `http://127.0.0.1` counts as secure, `http://192.168.…` does not. Put the folder on a static web server with HTTPS that you control. Share credentials only with the intended visitor.

Slide to move the pointer and tap to click. Two fingers scroll, a pinch zooms, and a tap with two fingers is a right click. Tap and slide drags. **More → Touch → Direct** puts the pointer under the finger instead.

## Security

- **Temporary links are sensitive.** Use the fragment format `#id=…&key=…` only. A query string would send both values to the page server. The page clears the fragment immediately, before starting any request. The browser can fetch same-origin static assets in parallel and may have already recorded the link in history. Anyone handling the message that carried the link can read it.
- **The directory sees the short number and source address.** A lookup sends the number without a referrer, cookies or code. If a paired Host becomes unreachable the browser may query its public key once per five minutes to find a new relay. Tabs share a candidate for up to five minutes. During an outage both the candidate and the saved relay remain available for subsequent attempts, including removal. A takeover click applies to a single dial. Only an accepted desktop connection replaces the saved relay. A signed record identifies a public key and relay. The encrypted code exchange authenticates the Host. Neither the code nor the short number is kept in browser storage.
- **Long-term pairings use IndexedDB.** The page creates a different device key for each Host. Before sending the final proof it commits and reads back the encrypted device key, attempt, purpose and route. Only a successful result adds the verified Host name and token. The wrapping key is a non-exportable AES-GCM key stored in the same database. This keeps raw credentials out of simple dumps. It cannot protect against same-origin scripts or anyone with access to the browser profile. The connection library uses the raw device key in memory.
- **One tab owns each visit.** Before sending its final proof the page writes a temporary identity and attempt, Host public key and relay to `sessionStorage`. Confirmation adds the verified Host name and token together. An exclusive Web Lock prevents a copied tab from using the same identity. A copy that cannot obtain the lock drops its own record. A delayed copy that can obtain it checks the current recovery window before connecting. Shared storage contains only random visit and round IDs, the first busy time, a stop flag and an expiry. A stopped round, a different round or unavailable state requires a click. Ending the visit removes this metadata. The page also clears expired records on startup. If a reload waits two seconds without acquiring the lock, it keeps the record for a later reload and opens no connection. Scripts on the page origin and anyone with access to the browser profile could read this storage. Only open a page you trust.
- **A session key works once.** The first browser that uses it gets the session, also if several try at the same moment. Creating another key withdraws an unused one.
- **For session keys only.** The Host keeps it in memory only and does not list a paired device. After a lost connection the same page can come back within 3 minutes. **Disconnect**, closing or reloading the page, a new key that is used, **End browser session** and pausing remote access on the Host all end it for good.
- **The rights are limited.** The session can see the screen, hear the sound if the Host shares it, and use the pointer and keyboard. The Host refuses it the terminal, files, the clipboard, gamepads and Host updates.
- **The Host is verified.** The session key contains its public key, and the connection fails if the other side cannot prove that it owns it. The connection is encrypted from the browser to the Host. A relay forwards it without being able to read it.
- **Session keys stay in memory.** The page makes up an identity for each legacy session and keeps it and the session key in memory only. Neither appears in the address, the log or a request to the web server, and the field is emptied at once. Only settings such as the bandwidth limit stay.
- Whoever has an unused key can control the computer. Send it only over a way that you trust, and withdraw it if it went astray. Whoever can change the files on the web server could take it as well, so use the page only from an address that you trust.
- Content security policy limits HTTP and WebSocket requests to the page origin, directory and configured relays. A WebRTC peer can also send UDP directly to the authenticated Host. Only the encrypted iroh session carries the offer, answer, ICE credentials, both peers’ candidates and DTLS fingerprints.

## Limits

| | |
| --- | --- |
| Path | Signalling and authorization require a relay. The browser prefers direct WebRTC on the LAN, then tries public IPv4 or native IPv6. If either end lacks support, or UDP is unavailable, the relay carries the desktop. |
| Keyboard | Physical keys only, in the US arrangement. For Chinese and other input methods, use the one on the Host. Outside full screen the browser keeps shortcuts such as Ctrl+W. In full screen, Chrome and Edge pass them on. |
| Not included | Clipboard, files, terminal, gamepad, relative mouse movement for games, and virtual displays |
| Tabs | One tab per temporary identity. One open desktop per paired Host in a browser profile. |
| Background | A hidden page stops the picture and releases all keys. It continues when it is shown again. |
| iPhone | Safari has no full screen for pages. The button hides the bar. Add the page to the Home Screen for more room. |
| Sound | Needs Safari 26, Chrome, Edge or Firefox. Older browsers show the picture without sound. On a slow connection parts of the sound are left out rather than played late. |

## Direct sessions

After browser authentication, both peers negotiate `webrtc_lan` and optionally `webrtc_ice` over encrypted iroh. Without the latter the Host stays on [ICE Lite](https://www.rfc-editor.org/rfc/rfc8445.html#section-2.5) and private IPv4. With full ICE, the browser gives private Host candidates a 250 ms head start after applying the answer. The Host binds physical Ethernet and Wi-Fi sockets. It learns on-link private peers from authenticated checks without resolving browser mDNS names. Public host or server-reflexive candidates allow both ends to send checks. Native IPv6 requires global unicast connectivity and a permitted UDP path. Neither side requires port forwarding. Some NATs allocate a different mapping for each destination, and restrictive networks may block UDP. In those cases the existing relay remains available. There is no TURN service.

**External dependency and privacy.** A static page load makes no ICE requests. After authentication with full ICE, either endpoint can query the configured STUN server over UDP — by default [Cloudflare's public STUN service](https://developers.cloudflare.com/realtime/turn/faq/) at `stun.cloudflare.com:3478`. This can happen on a LAN too. The resolver sees the service name. STUN sees the source IP, port and timing, with no DeskPane session key, SDP, input or media. Peers learn each other's connection addresses. The Host obtains IPv4 mappings on the same sockets used for traffic. DNS or STUN failure does not prevent LAN checks. Self-hosted deployments can point both sides at their own STUN server (`scripts/package-web.sh --stun stun:stun.example.org:3478` and `"stun_server": "stun:stun.example.org:3478"` in Host `iroh.json`), or disable external STUN with `--stun off` / `"stun_server": "off"` while keeping LAN and native IPv6 host checks intact. STUN configuration comes only from trusted local deployment config (`<meta name="stun">` and `iroh.json`), never from visit links or remote peers; an explicit invalid browser `<meta name="stun">` fails closed to `off` rather than silently contacting the default third-party server, and an invalid Host `stun_server` rejects starting the iroh listener (leaving TLS intact) instead of falling back. Host `stun_server` expects a DNS hostname or public IPv4 literal (not a bracketed IPv6 literal, because Host IPv6 uses native host candidates directly). Disabling STUN on one side does not disable it on the other. The isolated test Host disables external discovery.

**Dual-stack IPv6/IPv4, proxy split-routing and relay roles.** DeskPane keeps both native browser IPv6 and IPv4 enabled and never modifies system routes, VPNs, proxies or firewalls.

- *Browser ICE control boundary:* The browser is the ICE controlling agent (`RTCPeerConnection`) and nominates candidate pairs by RFC 8445 priority (for example, `host` over `srflx`). DeskPane does not guess peer-to-peer latency from STUN round-trip times because an overseas STUN server can answer faster through a proxy than over a domestic ISP while domestic peer-to-peer latency is the reverse. Once one family reaches DataChannel readiness, DeskPane stops trickling additional public candidates; while both families remain active, the browser controls pair nomination.
- *Proxy TUN and split-routing:*
  - On dual-stack ISPs running a TUN proxy (such as Clash/Mihomo or Surge), disabling proxy TUN IPv6 capture while keeping real DNS `AAAA` answers intact allows native physical IPv6 to connect directly without maintaining static peer IP rules.
  - Splitting only IPv4 out of a dual-stack TUN while leaving IPv6 inside the TUN can cause Chromium to promote the slower tunneled IPv6 path (`host` over `srflx`) over a faster physical IPv4 path. Split-routing rules must keep STUN and both IPv4 and IPv6 peer traffic consistent.
  - Fake-IP TUN mode (`198.18.0.0/15`) rewrites DNS and inbound UDP peer addresses into `198.18.0.0/15`, breaking direct UDP traversal. DeskPane classifies `198.18.0.0/15` as an overlay range and never trickles or labels it as public IPv4.
  - Because residential peer public IPs change dynamically, static per-IP bypass lists do not scale; prefer native non-proxied IPv6, process/UDP-direct proxy rules, or a regional relay.
- *Domestic STUN vs self-hosted iroh relay vs TURN:*
  - **Domestic dual-stack STUN** (`--stun` + `iroh.json` `stun_server`) speeds up candidate discovery and keeps STUN lookups aligned with domestic ISP egress; it does not carry media or bypass symmetric NAT or UDP blocks.
  - **Self-hosted domestic iroh relay** (`--relay` + `iroh.json` `relay_url`) reduces signalling and authentication latency and provides low-latency encrypted fallback when direct UDP is blocked or behind symmetric NAT.
  - **TURN** is not included: adding a second media-relay service overlaps with the existing encrypted iroh relay fallback while adding credential lifecycle and bandwidth surface.

Windows installation includes a Private-profile UDP rule for the installed Host program. An [explicit block takes precedence](https://learn.microsoft.com/en-us/windows/security/operating-system-security/network-security/windows-firewall/rules). Keep local policy intact and use the relay where necessary.

The existing encoders supply H.264 and Opus to native WebRTC tracks. One reliable ordered DataChannel (`deskpane-v1`) carries input, frame tags, presentation feedback and liveness checks. Adjacent absolute pointer moves coalesce for up to 4 ms and flush before other events. Backpressure over 16 KiB triggers fallback. A late tag never delays drawing. Only a tag matching the RTP timestamp still displayed can acknowledge that frame.

- The browser allows 5.5 seconds with Internet discovery or 3.5 seconds otherwise from starting negotiation to channel readiness (`timeout`), then 5 seconds for the first matched picture (`picture`). Once displaying, it allows 3 seconds for a pending update (`stalled`). An unchanged screen needs no new picture. Missing pongs for over 2.2 seconds also trigger fallback (`pong`).
- The Host independently abandons an unready peer after 8 seconds and expires it 3 seconds after the last ping. Losing just WebRTC releases held input and starts relay streams in the existing session. Input resumes on a new picture. Events are never replayed.
- Losing iroh ends the direct peer even if media still flows. The same page may reconnect under the rules for its access type after network loss. Explicit withdrawal or ending the visit closes the session and prevents return.
- A video restart can change the video epoch while the Host still confirms the same input desktop. An already active browser keeps that input token so a physical release during the gap reaches the Host. A missing or changed token, loss of control or a path switch still releases held input. A new desktop requires a matching picture.

### Checking the selected path

In session details, **Signalling** stays on encrypted iroh while **Media path** reports the active media transport and **STUN** reports only this browser's configured mode (`Default`, `Custom` or `Off`, never raw addresses or the Host's setting). A **Direct** media path label requires a successful selected UDP pair for the inbound video transport, received bytes and a matched canvas presentation. **Address types** shows browser and Host candidate types, and **Path switches** appears if the browser observed `selectedcandidatepairchange` transitions after channel readiness. **LAN** means a private Host address or isolated loopback. **Public IPv4** and **Public IPv6** describe the selected Host address scope only. A reported VPN interface or shared/unique-local/Fake-IP (`100.64.0.0/10`, `198.18.0.0/15`, `fc00::/7`) address gets the VPN/shared label. Hidden or special-use addresses remain unclassified. Neither a **Public IPv4/IPv6** label nor low RTT alone proves physical direct egress, because transparent proxy TUNs can present public IPs and NAT hairpinning can look low-latency. To establish physical Internet traversal independently, verify distinct networks and the absence of overlays at both ends, confirm the same address family and public peer at the Host, and observe progressing RTP, canvas, DataChannel and physical NIC counters with no corresponding relay or tunnel media delta. Keep addresses local to that check. Compare the audio and video bytes with `inbound-rtp` in `RTCPeerConnection.getStats()`. The `transport.selectedCandidatePairId` links to the nominated pair. **Input queued** counts only input events accepted by the browser channel. DataChannel totals also include heartbeats and feedback.

At info level, filter Host logs to `deskpane_host::webrtc`. Match the random session ID across progress and closing reports. Each socket has an index, adapter type, inbound STUN Binding request count, on-subnet count and successful UDP reply count. `stun_mode` (`default`, `custom` or `off`), `stun_probes` and `stun_mapped` describe the Host's configured public discovery without logging STUN hostnames or IPs; `remote_candidates` counts accepted signalled candidates, `outbound_checks` counts sent ICE requests and `pair_changes` counts sampled transitions between selected `(socket, family, remote_public)` tuples (not directly comparable with browser `selectedcandidatepairchange` counts). Only read `family`, `remote_public`, `socket`, `rtt_ms` and `selected_replies` when `pair_selected=true`. These fields clear on loss of the pair or ICE connectivity. Discovery, socket, media and input counters remain cumulative across pair changes within the same peer. Requests alone do not prove authentication. ICE state and pair selection, channel readiness, media submitted, sampled outgoing RTP payload bytes, presentation reports and input counts are separate measures. `presentation_reports` counts received feedback messages. The browser can batch updates or confirm the same still picture every 400 ms. Use **Frames shown** in the browser to count canvas presentations matched to RTP timestamps. Pair and byte samples may be absent on very short sessions. Compare `input_received` (parsed events) with `input_applied` (successful desktop input calls). Only collect aggregate fields. Never save raw descriptions, candidate addresses, keys, input or media.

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

To use your own STUN server(s) (for example a domestic dual-stack STUN service) or disable external STUN, pass `--stun` (repeatable up to 4 servers, or `--stun off`):

```bash
scripts/package-web.sh --relay https://relay.example.org --stun stun:stun.example.org:3478
scripts/package-web.sh --stun off
```

Pair this with `"stun_server": "stun:stun.example.org:3478"` (or `"off"`) in the Host's `iroh.json`. To use a self-hosted directory, add `--directory https://directory.example.org`. Supply one HTTPS origin without a path. This changes both the lookup address and the content security policy. Local tests may also use HTTP on loopback. The client reads up to 4,096 bytes per response and caps its own lookup backoff at one hour. It honors longer waits requested by the directory and shows how much time remains. Only a new click retries the lookup.

The same sources and tools give the same bytes. `SHA256SUMS` in the folder lists every file.

## Test

```bash
cd client-web && cargo test                     # key, frame order, input queue
cd tests && npm ci && npm run unit              # page logic
```

The browser tests need FFmpeg, Chrome and the browsers of Playwright. They run the real Host session code with a simulated desktop, a temporary identity and a relay on `127.0.0.1`. Nothing is captured or injected. For short number tests the local server replaces the directory origin with its own and serves a record signed by the test Host. The browser fixture maps its verified relay to a loopback socket. The Host can discard a finish or a result, revoke a live pairing and reload its saved state. A paired test peer can take over the desktop. The restart test closes and reopens a temporary browser profile. These fixtures are only enabled in the test build.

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

`web/js/link.js` clears fragments synchronously. `web/js/join.js` coordinates the form, `directory.js` handles lookups and `visits.js` owns per-tab storage and locks. `wasm/src/visit.rs` verifies signed routes and uses `deskpane-code` for the exchange.

`web/js/transport.js` owns the iroh link. `web/js/rtc.js` owns the optional WebRTC peer. `web/js/desktop.js` selects one path per event and manages fallback.
