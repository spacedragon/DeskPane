# Short numbers and codes for adding devices and temporary connections

Status: proposal, not implemented. Written on 2026-12-28 against `main` at `0f0ae9b`, [#80](https://github.com/spacedragon/DeskPane/pull/80) at `0d9b09b` and [#81](https://github.com/spacedragon/DeskPane/pull/81) at `48875dc`. Line numbers refer to `main`.

A Host gets a nine-digit **short number**. To connect, the user enters that number and an eight-character **code**. A **pairing code** adds the device for good. A **temporary code** admits one client to one temporary visit. This replaces the long connection code (Ticket) in the client and the session key in the browser.

Labels used below: **[source]** was read in this repository or in the source of the named dependency, **[docs]** was read in official documentation, **[inferred]** follows from those but was not tested. Nothing was compiled or run for this document.

## 1. Requirements

Fixed by the owner:

1. The short number and a code replace **Connection code** (连接码) in **Pair New Host** (配对新主机).
2. **One code, one client**, for both kinds. When a client succeeds with a code, the code is used up. Only the Host can create another one.
3. A temporary code can admit its client for 10 minutes after it was created. The admitted client may reconnect at any later time if each gap between disconnect and reconnect is at most 5 minutes. After a longer gap it needs a new code.
4. **A temporary visit has no total time limit.** Section 4.4 states the risk.
5. The browser accepts both codes. A temporary code also works as a link: `https://deskpane.app/#id=…&key=…`. A browser pairing is stored in the browser.
6. The Host can revoke a pairing code. This covers an unused code and a device that is already paired, including a browser.
7. Automatic LAN discovery with nearby approval and manual IP pairing stay as they are.

Not included: accounts, a list of online Hosts, a relay of our own, push notifications and approval on the Host after a correct code.

## 2. What exists today

### 2.1 Where it is implemented

All rows **[source]**.

| Part | Location | Plan |
| --- | --- | --- |
| Pairing dialog with three methods | [`main_window.rs:55`](../../client-gpui/src/ui/main_window.rs#L55), submit at `:467`, rendering at `:2272` | Replace the Ticket method, keep `Lan` and `Manual` |
| Pasted pairing block | [`main_window/pairing.rs:10`](../../client-gpui/src/ui/main_window/pairing.rs#L10) | Keep for the transition, then delete |
| Pairing request of the client | [`transport/client.rs:1733`](../../client-gpui/src/transport/client.rs#L1733), `:1808`, `:2019` | Keep for LAN and manual IP, add a mode for codes |
| Client connection over QUIC | [`transport/iroh.rs:34`](../../client-gpui/src/transport/iroh.rs#L34), one custom relay set per endpoint at `:74` | Reuse, add a second route lookup |
| Learning routes after Welcome | [`transport/routes.rs:33`](../../client-gpui/src/transport/routes.rs#L33) | Reuse as the only writer of routes |
| Saved Hosts | [`model/store.rs:17`](../../client-gpui/src/model/store.rs#L17) | Reuse the format unchanged |
| Ticket parsing and relay checks | [`deskpane-iroh/src/lib.rs:534`](../../host/crates/deskpane-iroh/src/lib.rs#L534), `:561` | Reuse. The saved address stays a Ticket internally |
| Device key | [`identity.rs:10`](../../host/crates/deskpane-iroh/src/identity.rs#L10), file `host_iroh.key` | Reuse to sign directory records |
| Six-digit code | [`pairing.rs:18`](../../host/crates/deskpane-host/src/pairing.rs#L18): 5 minutes, one use, 5 attempts, 10 failures a minute | Keep for manual IP only |
| Host pairing transaction | [`session.rs:1613`](../../host/crates/deskpane-host/src/session.rs#L1613) | Reuse for saving, withdrawal and the device limit |
| Session key text | [`session_key.rs`](../../host/crates/deskpane-protocol/src/session_key.rs) | Replace, then delete. Keep `END_CODE` |
| Temporary session | [`temporary.rs:21`](../../host/crates/deskpane-host/src/temporary.rs#L21) (3 minutes), `:83`, `:140`, `:162` | Rework into admitted guests |
| Local requests to the Host | [`local/mod.rs:308`](../../host/crates/deskpane-host/src/local/mod.rs#L308), [`local/host.rs:189`](../../host/crates/deskpane-host/src/local/host.rs#L189) | Add requests, keep old ones for older trays |
| Code and device cards in the app | [`local_host.rs:855`](../../client-gpui/src/ui/local_host.rs#L855), `:904`, `:979` | Redesign |
| Windows tray panel | [`winsvc/ui.rs:721`](../../host/crates/deskpane-host/src/winsvc/ui.rs#L721), elevation at [`local/windows.rs:338`](../../host/crates/deskpane-host/src/local/windows.rs#L338) | Show the number and both codes |
| Console Host | [`cli.rs:551`](../../host/crates/deskpane-host/src/cli.rs#L551) `pair`, `:569` `session-key` | Add `code`, `temp`, `code-cancel` |
| Browser identity and redemption | [`link.rs:72`](../../client-web/wasm/src/link.rs#L72), `:171` | Replace redemption, allow a restored identity |
| Browser home page | [`index.html:39`](../../client-web/web/index.html#L39), [`main.js:75`](../../client-web/web/js/main.js#L75) | Redesign |
| Unpairing on the Host | [`session.rs:902`](../../host/crates/deskpane-host/src/session.rs#L902), ends sessions through [`policy.rs:594`](../../host/crates/deskpane-host/src/policy.rs#L594) | Reuse for browsers |
| Unpairing on the client | [`main_window/unpair.rs`](../../client-gpui/src/ui/main_window/unpair.rs) | Unchanged. It only deletes the local record |

### 2.2 Corrections to the starting point

- **The two old codes are weaker once a number is public.** Today the EndpointId is only in a Ticket or a LAN announcement. A short number makes it possible for a stranger to dial a Host and try six-digit codes on the normal ALPN. Six digits must therefore stop working over QUIC once short numbers are in use, except while the user explicitly offers old pairing info (section 11).
- **The present failure budget is shared by all codes.** Ten wrong guesses in a minute also stop the Host from creating a code ([`pairing.rs:43`](../../host/crates/deskpane-host/src/pairing.rs#L43)). A stranger with the number could use that to block manual IP pairing. Codes for short numbers need their own accounting.
- **Host timers do not count sleep on every system.** Rust's `Instant` pauses during sleep on macOS and Linux. [`lan.rs`](../../host/crates/deskpane-iroh/src/lan.rs) already compares wall time for that reason, `temporary.rs` does not.
- **Browser documentation is ahead of the code.** [web-client.md](../web-client.md) says that a second tab offers to take over. No such code exists in `client-web/web/js`.
- **iroh has its own address lookup**, but DeskPane does not use it (`presets::Minimal`). It could replace "public key to relay", yet it republishes every 5 minutes, which is a heartbeat to a third party, and it cannot map short numbers. This proposal does not use it.

### 2.3 Open pull requests

- **#80** (WebRTC on the LAN) must land first. It makes a temporary identity and a pairing mutually exclusive in `temporary.rs` and `policy.rs`, which this design needs. It also enables WebRTC only for `guest` sessions. **A paired browser is not a guest, so without a change it would lose WebRTC and be treated as a full device**, including Host updates. Phase 6 replaces that Boolean by an access kind.
- **#81** (full ICE) is stacked on #80 and touches the same negotiation. Its connection details show the text `iroh · …` (`viewer.js`), which breaks the rule against library names in the interface. Its STUN requests are independent of the directory.
- Both PRs change `link.rs`, `transport.js`, `viewer.js`, `session.rs`, `temporary.rs` (#80), `messages.rs` and `web-client.md`. Phases 1 and 2 do not touch these files and can start now. Phase 3 and later should start from `main` after both PRs.
- **#83** changes the deployment workflow and verification. Phase 1 adds a separate workflow and does not conflict, but should copy its retry rules.

## 3. Short number

| Question | Decision |
| --- | --- |
| Format | Nine digits, shown as `482 913 057`. The first is 1 to 9 and the last is a Damm check digit. That leaves 90 million numbers. Spaces and hyphens are ignored |
| Why a check digit | It catches every single wrong digit and every swap of neighbors, so a typing error does not reach another Host or cost a request |
| Allocation | The directory draws a random number. A unique constraint and a retry handle collisions. The number is never derived from the key |
| When | The first time the user creates a code. Until then the Host contacts no directory. Updating DeskPane registers nobody |
| Fixed | Yes, bound to the public key in `host_iroh.key`. Registering again returns the same number |
| Replace | **Change number** (更换短号), at most 3 times a day. Unused codes become invalid. Paired devices are not affected, because they know the public key |
| Expiry | Not resolvable after 180 days without renewal. The same key gets the same number back for another 185 days. After 365 days the number may be assigned again |
| Changed or removed numbers | Blocked for 365 days |
| Reinstallation | Kept if the state directory is kept, as in an update. **Uninstall service** deletes the service state ([windows-host.md](../windows-host.md)), so the number changes and all devices must pair again, as today. The app and the Windows service have separate state and therefore separate numbers |
| Running out | The API treats the number as text. Ten digits can be added later |

A number is an address, not a secret. Even if it goes to another Host after a year, the code does not match there, and paired devices check the public key.

## 4. Codes

### 4.1 Rules

| | Temporary code | Pairing code |
| --- | --- | --- |
| Looks like | `T7K2-Q9MX` | `P4HD-8WRC` |
| Characters | First character is the kind. Seven random Crockford base32 characters follow (no I, L, O, U). Input ignores case and hyphens and reads O as 0, I and L as 1 | Same |
| Strength | 35 bits | 35 bits |
| Admits clients for | 10 minutes after creation | 10 minutes after creation (today 5) |
| Uses | One client | One client |
| Failed attempts | 10, then invalid | 10, then invalid |
| Result | A guest in memory of the Host, desktop only | A saved pairing |
| After use | The guest reconnects with its key if each gap is at most 5 minutes | Connects at any time until unpaired |
| At a time | One unused temporary code. A new one replaces it | One unused pairing code. A new one replaces it |
| Survives a Host restart | No, neither the code nor the guest | The code does not, the pairing does |

Both kinds have the same length and time so that there is one rule to explain. The first character lets one input field accept both and tells the user early when a code does not fit. Ten blind guesses against 2^35 codes succeed with a probability of 3 in 10 billion. The higher number of attempts, compared with 5 today, makes it a little harder for a stranger to use up a code on purpose.

### 4.2 States of a code

```text
             create                       verified, slot free
  (none) ───────────► ACTIVE ───────────────────────────────► CLAIMING(key)
                       │  ▲                                     │       │
       10 minutes      │  │ saving failed, still in time        │       │ saved or
       revoked         │  └─────────────────────────────────────┘       │ admitted
       10 failures     ▼                                                ▼
       replaced      VOID                                          USED(key, result)
       access off                                      kept until the 10 minutes are over
```

- **Only a verified and admitted client uses up a code.** Opening the link, a preview, looking up the number and a wrong code do not. A wrong code counts as a failed attempt.
- **The change to CLAIMING happens under the state lock of the Host**, like today's redemption. If two clients submit the right code together, one wins. The other waits for the outcome and gets `code_used`: 「此码已被使用」. If saving failed, the code is active again and the other client may take it.
- **`code_used` goes only to a client that proved the code.** Everyone else gets one answer for wrong, expired, revoked and missing codes, so a stranger cannot learn whether a code exists. This precise answer is available until the Host creates the next code of the same kind or the 10 minutes end.
- **A full device list or a busy desktop does not use up the code.** The client learns the reason after the proof and can try again. The device limit already works like this ([`pairing.rs:62`](../../host/crates/deskpane-host/src/pairing.rs#L62)).
- **Lost confirmation.** QUIC proves the client's key. If the key that used the code runs the exchange again, the Host repeats the same result with the same token. For a pairing this lasts until the 10 minutes end, but at least 5 minutes after success. For a guest it lasts as long as the guest may reconnect. The client must therefore keep its key before it sends the final proof. If the Host restarts at exactly this moment, a new code is needed.
- A pairing whose confirmation never arrives appears in the device list of the Host and can be removed there.

### 4.3 A guest and the 5 minutes

After success the Host stores the client's EndpointId, a random token, a name and the audio choice of the code in memory. The code plays no further role. Several guests can exist if the user created several codes (limit 4). **A new code does not affect clients that are already connected**, unlike today, where redeeming a new key ends the earlier session. A Host still runs only one desktop session at a time, so another guest gets "in use".

```text
  admitted ──► WAITING ── Hello accepted ──► CONNECTED
                 │  ▲                            │
     > 5 minutes │  └──── connection ended ──────┘   starts a new 5 minutes
                 ▼
               GONE ◄── disconnected or revoked by the Host, access off, restart
```

- **To reconnect**, the client opens a new QUIC connection with the same key and sends its token. iroh proves the key. The Host checks both, as `paired` does today.
- **The timer starts when the Host notices the end.** A regular close is immediate. A lost network is noticed after 6 seconds without a message (`DEFAULT_HEARTBEAT_TIMEOUT_MS`). The client sees at most these few seconds in its favor. An accepted Hello clears the timer. A guest that never opens a desktop has 5 minutes from admission.
- **Being refused because the desktop is in use does not stop the timer.**
- **Disconnect** on the client keeps the right to reconnect for 5 minutes. **End visit** (结束访问) sends `END_CODE` and removes it at once.
- WebRTC from #80 and #81 never extends a visit. Without the iroh connection the visit is disconnected.

**Sleep and clock changes.** The Host stores monotonic and wall time and uses the larger difference, both for the 10 and for the 5 minutes. Time asleep therefore counts, turning the clock back gains nothing, and turning it forward can only end something early. Clock changes do not end a live connection. If the Host slept while a guest was connected, the timer starts at the last tick before sleep. A Host that slept for an hour does not take the guest back.

### 4.4 No total limit

A guest can stay for days if it is never gone for more than 5 minutes. This is what the owner decided, and the risks have to be accepted with it:

- A temporary code gives away one visit of unknown length, not 10 minutes of access.
- An unattended browser tab stays connected until someone ends it.
- Someone who copies the guest's key and token from the browser can take over the visit while the owner is disconnected.

Measures without a limit: the Host shows every guest with its name, the duration and **Disconnect** (断开). The tray and the banner show a running visit as today. Turning off remote access and restarting the Host end all guests. The text next to the code says that the visit lasts until it is ended.

### 4.5 Temporary never becomes permanent

- The two kinds have separate states, separate names in the key exchange and separate results. A temporary code leads to a function that cannot save a device.
- A guest's key cannot pair, and a paired key cannot become a guest. #80 already contains both checks.
- Guests are stored in a field that is never saved ([`config.rs:67`](../../host/crates/deskpane-host/src/config.rs#L67)).
- Pairing after a visit needs a pairing code and a new key.
- Guests have no terminal, files, clipboard, gamepad, virtual display or Host updates.

## 5. Revoking

| Action on the Host | Effect | Session in progress |
| --- | --- | --- |
| Revoke an unused pairing code | Invalid at once. A client that is still being verified is refused | None |
| Revoke while the pairing is being saved | The pending pairing is withdrawn. The existing withdrawal mechanism already covers this race | None |
| Remove a paired device or browser | Token removed from memory at once and then from disk | All its desktops, terminals and transfers end at once |
| Revoke an unused temporary code | Invalid at once | Guests of earlier codes stay |
| Disconnect a guest, or revoke its used code | The guest loses its right to reconnect at once | Ends at once |
| Create another code | The unused code of the same kind becomes invalid | Not affected |
| Turn off remote access | Both codes and all guests end. Pairings stay but cannot connect | All end |
| Restart the Host | Both codes and all guests end. Pairings stay | All end, paired devices can return |

- If saving a removal fails, the device stays locked out and the Host retries, as today.
- Removing a device works while remote access is off, as today.
- A removed browser gets `deskpane:invalid_token` when it connects. It has verified the public key of the Host by then, so it can say 「此主机已取消配对」 and offer to delete the entry.

## 6. Key exchange

### 6.1 Choice

The code must not be sent to the other side, because a wrong answer of the directory could lead the client to someone else. A hash of a short code can be guessed offline. A PAKE solves both. Requirements: a published specification, mutual confirmation inside the protocol, binding to both identities, Rust, WebAssembly and a permissive license.

| Library | State **[source]** | Decision |
| --- | --- | --- |
| [`opaque-ke`](https://crates.io/crates/opaque-ke) 4.0.1 (2025-11) | OPAQUE, [RFC 9807](https://datatracker.ietf.org/doc/rfc9807/). MIT or Apache-2.0. Repository active in 2026-12. NCC Group audited 0.5.0 in 2021 and the fixes are in 1.2.0. **The present version was not audited again.** Has a `wasm32` configuration and is shipped as WebAssembly by `@serenity-kit/opaque`. Identities, context, mutual confirmation and an answer for unknown users are part of the API | **Recommended** |
| [`spake2`](https://crates.io/crates/spake2) 0.4.0 (2023-07) | MIT or Apache-2.0, widely used, says itself that it was never audited, based on a draft before RFC 9382. No key confirmation, which we would have to add ourselves | Fallback |
| [`pakery-cpace`](https://crates.io/crates/pakery-cpace) 0.6.3 (2026-12) | CPace draft 21, the RFC is not published yet. New library, no audit found, confirmation is left to the application | Not now |
| [`pake-cpace`](https://crates.io/crates/pake-cpace) 0.1.8 (2026-12) | ISC, WebAssembly, but an early draft of CPace | Not now |

OPAQUE is meant for accounts with a stored password record. Here the Host runs both sides of the registration in memory when it creates a code, and it deletes the record with the code. This uses more messages of the library than a symmetric PAKE would need, but nothing of the cryptography has to be written by us.

Configuration: ristretto255, SHA-512, triple Diffie-Hellman, `ksf::Identity`. A slow password hash protects a stolen record. This record lives in the memory of the Host for minutes, next to the code itself. `opaque-ke` needs `curve25519-dalek` 4, while iroh uses 5, so both end up in the binaries. Phase 2 must show that it builds for WebAssembly and measure the size. If the compressed module grows by more than 150 KB, reconsider `spake2`.

### 6.2 Messages

A new ALPN `deskpane/code/1` on the existing QUIC endpoint, with one bidirectional stream and the existing framing. Hosts offer it only while they have a short number. Older Hosts do not know it, and the client can say that the Host needs an update.

```text
Client                                                          Host
  │── look up the number: public key, relay (directory) ─►        │
  │══ QUIC to that public key, both keys proven ═════════════════►│
  │── code_start { version, kind, number, KE1 } ─────────────────►│ takes one attempt,
  │                                                               │ picks the record or a dummy
  │◄───────────────────────────────── code_reply { KE2 } ─────────│
  │ wrong code: stop, nothing more is sent                        │
  │ keep own key, then                                            │
  │── code_finish { KE3, name, "browser" or "app" } ─────────────►│ verifies, returns the attempt,
  │                                                               │ claims the code atomically,
  │                                                               │ saves or admits
  │◄── code_result { host_id, host_name, token } or a reason ─────│
  │══ new connection, normal ALPN: hello { token } ══════════════►│
```

Both sides put the following into the OPAQUE context as fields with a length in front: the protocol name and version, the kind, the short number, the EndpointIds of Host and client and 32 bytes from `export_keying_material` of this QUIC connection. The EndpointIds are also the client and server identifiers. The LAN approval already uses the exporter in this way ([`approval.rs`](../../host/crates/deskpane-iroh/src/approval.rs)). Someone in the middle has different keys and a different connection on each side, so passing messages through fails.

**Counting.** The Host takes an attempt before it answers with KE2, because a guesser learns the result from KE2 and can simply hang up. It gives the attempt back after a valid KE3. A broken network can cost an attempt. An already admitted key is not counted. At most 4 exchanges run at once and 30 start in a minute. More are refused as "busy" without using an attempt. This does not limit manual IP pairing.

**Never logged:** codes, KE messages, tokens and keys. Types that hold them print nothing in `Debug`, as `Secret` does today.

### 6.3 What an attacker can do

| Attacker | Can | Cannot |
| --- | --- | --- |
| Directory, or someone who controls it | Refuse service, return an old relay, see numbers, public keys, relays, IP addresses and times of requests. Return its own key for a number and then guess the code once for each time the user submits it | Learn the code from the traffic, connect to the Host with it, change the relay of a paired Host without being noticed, reach paired Hosts |
| Relay | Refuse or delay, see IP addresses, EndpointIds, times and amounts | Read or change content, take part in the exchange |
| Someone with the number | Reach the Host through the relay, use up the 10 attempts of an active code, cause load | Tell whether a code exists, pair without the code |
| Someone with number and code | Use the code first. The owner then sees "used" and the unknown name on the Host | Use it a second time |
| Another Host after a wrong answer | See the name and kind of the client only after guessing the code | Read the code |

The remaining weakness against strangers is availability. Whoever knows the number can use up codes as fast as the user creates them. The user can then change the number or use the LAN.

## 7. Temporary link

The link is `https://deskpane.app/#id=482913057&key=T7K2Q9MX`. The part after `#` is not sent to the server. With `?id=…&key=…`, number and code would be in every page request, in possible Cloudflare logs and in requests from preview robots, so the operator of the page and the directory could see the code. A link never contains a pairing code.

1. A small classic script `link.js` is the first script in `<head>`. It reads `location.hash`, immediately calls `history.replaceState(null, '', location.pathname)` and keeps the values in memory. It does not wait for modules or WebAssembly. The content security policy allows it, because it is a file of the same origin.
2. The same function handles `hashchange`, if someone opens a second link in the same tab.
3. The page fills in number and code and shows **Connect**. **It never connects by itself.** Preview robots and scanners that run JavaScript therefore do not use up the code. The click is also needed to allow sound.
4. Malformed values are dropped without repeating them. The page reports nothing to anyone, and `Referrer-Policy: no-referrer` stays.

What remains: the browser may record the full address in its history before the script runs, and the chat service that carries the link can read it. The code is for one client and 10 minutes, and the Host shows who used it.

The Host offers the link only if it uses a default relay, because the published page can contact no others. For other relays it offers number and code for the app, or a self-hosted page as described in [web-client.md](../web-client.md).

## 8. Browser storage

### 8.1 Temporary visit

The key, token, public key, relay and Host name go to `sessionStorage`. The page writes the key before it sends KE3 and the token as soon as it arrives. After a reload the page reconnects by itself. Sound waits for a click. The page stops after 5 minutes instead of 2 (`GIVE_UP_MS`). The desktop app keeps the same values in memory only.

| Risk | Handling |
| --- | --- |
| Script of the same origin reads key and token | It could take over the visit. The policy allows only scripts of the page itself, there is no `innerHTML`, and a service worker is not used. What is stolen stops working 5 minutes after the visit was last connected |
| Duplicated tab | It may start with a copy of `sessionStorage`. MDN documents this for pages with an opener **[docs]**, for the duplicate command it is **[inferred]**. Each page takes an exclusive [Web Lock](https://developer.mozilla.org/en-US/docs/Web/API/Web_Locks_API) named after the public key. A page that was just reloaded may find the lock still held, so it waits up to 2 seconds. If the lock stays taken, it is a copy, which deletes its values and shows the home page. Two connections with one key would otherwise push each other off the relay |
| Reopened tab or restored browser | Works within 5 minutes, then the Host refuses and the page deletes the values. Browsers may write `sessionStorage` to disk for this |
| Shared computer | **Disconnect** keeps access for 5 minutes in this tab. The page says so and offers **End visit** next to it. Closing the tab removes the values |

Today the page promises to store nothing, and a browser test checks it (`session.test.mjs:90`). Both must change together.

### 8.2 Pairing

**The device key cannot be a non-exportable WebCrypto key.** iroh 1.7 holds the raw Ed25519 key in `SecretKey` and signs in a synchronous rustls call (`iroh/src/tls/resolver.rs`), while WebCrypto only signs asynchronously and does not give the key out **[source]**. The proposal is:

- IndexedDB holds one record per Host: public key, relay, Host name, token and the device key, encrypted with a non-exportable AES-GCM key that is stored in the same database.
- This keeps the raw key out of simple dumps. **It does not protect against a script of the same origin or against someone with access to the browser profile.** The document for users must say so.
- Each Host gets its own key, so Hosts cannot recognize the same browser, and two tabs can use two Hosts.
- Possible later: a second, non-exportable signing key that the Host checks at every connection. A stolen record would then be useless elsewhere. This needs a protocol extension and is not planned for the first version.

| Case | Behavior |
| --- | --- |
| Site data deleted | The pairing is lost. The Host still lists the browser until someone removes it there |
| Safari | Deletes script storage after 7 days of use without a visit to the site. Pages on the Home Screen are exempt ([WebKit](https://webkit.org/tracking-prevention/), **[docs]**). The page asks for persistent storage and recommends the Home Screen on iPhone |
| Private window | Storage disappears with the window. Before pairing the page writes and reads a test record. If that fails, it offers only temporary codes. Private mode cannot be detected reliably, so the pairing text mentions it |
| Several tabs | One tab per Host, by Web Lock. The second one offers 「在此标签页中打开」 and asks the first through `BroadcastChannel` to close its session |
| Unpair in the browser | The page asks the Host to remove its own token, then deletes the record. If the Host is unreachable, it deletes only the record and says that the Host still lists this browser |

A paired browser gets the desktop only: no terminal, files, clipboard, gamepad or Host updates. The page offers none of these, and a browser profile is easier to steal than the key of the app. `PairedClient` gets a `kind`, and its existing flags stay off. `Snapshot::withholds` must not report such a device as restricted by an old Host. The kind is a statement of the client. Whoever holds a pairing code could claim to be the app, which is what the code permits.

## 9. Directory

### 9.1 Shape

One Worker `deskpane-directory` at `https://id.deskpane.app` with one Durable Object with SQLite for all numbers. One object makes numbers unique without coordination. **It is a separate Worker, not an addition to `deskpane-web`:**

- `deskpane.app` stays a set of files. Asset requests are free and unlimited **[docs]**. With a script in that Worker, every unknown address would start it and count.
- A new Durable Object class cannot be uploaded as a version, it needs a full deployment. No rollback can go back before it **[docs]**. That would break the present deployment and rollback of the page.
- A mistake in one does not affect the other, and the page token gets no more rights.

The page's `connect-src` gets `https://id.deskpane.app`. Self-hosted builds name their own with a new `--directory` option of `package-web.sh`.

### 9.2 API

| Request | Answer |
| --- | --- |
| `PUT /v1/host` with a signed record | `{ "number": "482913057" }` |
| `GET /v1/numbers/482913057` | The signed record, or 404 |
| `GET /v1/keys/<64 hex characters>` | The signed record without the number, or 404 |

Errors are `{ "error": "…" }` with `bad_request`, `not_found`, `clock` (contains the server time), `conflict`, `limited` or `unavailable`. `Cache-Control: no-store`. A removed and an unknown number look the same.

The signed record is binary with a fixed order, sent as base64url:

```text
"deskpane-directory-v1" 0x00 | operation (1: put, 2: change number, 3: remove)
| public key (32) | time in ms (u64) | wanted number (u32, 0 for none)
| relay length (u16) | relay in UTF-8
| Ed25519 signature (64) over everything before it
```

The signature uses the device key. The prefix cannot be confused with what TLS 1.3 signs, which starts with 64 spaces. Workers can verify Ed25519 with WebCrypto **[docs]**. The time must be later than the stored one and within 10 minutes of the server. This stops replays. After a `clock` error the Host uses the server time, so a wrong clock on the Host does no harm. The wanted number only matters if the key has no number and that number is free, see 9.7. The relay must be `https` with no user, query or fragment and at most 255 bytes.

**Clients check the signature too.** For a paired Host this proves that the relay came from that Host. For a number it proves only that the record belongs to some key. The code proves the right one.

```sql
CREATE TABLE host (
  key BLOB PRIMARY KEY, number INTEGER NOT NULL UNIQUE,
  record BLOB NOT NULL, time_ms INTEGER NOT NULL, changes INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE retired (number INTEGER PRIMARY KEY, until_day INTEGER NOT NULL);
CREATE TABLE daily (day INTEGER PRIMARY KEY, new_numbers INTEGER NOT NULL);
```

There is no name, IP address, code, device list or online state. The record contains its time, so anyone with the number can see that the Host was active at that time, at most about a week ago. Expired rows are removed by a daily alarm.

### 9.3 When a Host reports

- When the first code is created.
- When the connected home relay has been a different one for 30 seconds, at most once a minute and 24 times a day.
- Every 7 days plus a random part of a day. A Host that was off reports after it starts, if it is due.
- Before it shows a new code, if the saved report is not current. A code is shown only after the directory has accepted it.

The Host watches `Endpoint::watch_addr` and `home_relay_status` **[source]**. It sends no heartbeat and nothing when it goes offline.

### 9.4 When a client asks

- When the user submits a number. The result is not asked for again when only the code was wrong.
- When a **paired** Host does not answer on a connection that the user started or that reconnects, at most once in 5 minutes per Host. The present reachability check in [`presence.rs`](../../client-gpui/src/transport/presence.rs) never asks, or it would become a heartbeat of the client.
- If the relay is new, the client dials once more with it. It saves the route only after Welcome, through `RouteRefresh`. The browser does the same with its record.

If the directory is down, paired devices connect as long as the relay is unchanged. Discovery and manual IP do not use it. Creating and entering codes does not work, and both sides say so.

### 9.5 Limits and misuse

1. The Worker rejects wrong formats and check digits before it calls the object.
2. The one free WAF rate rule can count by IP over 10 seconds **[docs]**. Set it to 20 requests on this hostname. It should stop floods before they start the Worker **[inferred]**. Check that the zone does not already use its only rule.
3. The object limits lookups to 30 a minute and new numbers to 10 a day per address, with IPv6 by /64. It keeps only an HMAC of the address with a random key in memory. A restart of the object resets this.
4. At most 2,000 new numbers a day in total, 3 changes a day per key and one report a minute per key.
5. The Workers rate limit binding is not used. It counts separately for each location, is approximate, its documentation advises against IP addresses as keys, and it does not say whether the free plan includes it **[docs]**.
6. CORS allows `https://deskpane.app` and `http://127.0.0.1:8788`. Reading needs no preflight request.
7. Invocation logs are off. By default they would contain addresses and request headers **[docs]**.

**Someone can still use up the free daily requests on purpose.** New codes would then fail until 00:00 UTC. Paired devices, the page, discovery and manual IP are not affected.

### 9.6 Free limits

Official values, read on 2026-12-28 ([Workers](https://developers.cloudflare.com/workers/platform/limits/), [Durable Objects](https://developers.cloudflare.com/durable-objects/platform/pricing/), [assets](https://developers.cloudflare.com/workers/static-assets/billing-and-limitations/)):

| Limit per day | Free | Estimate |
| --- | --- | --- |
| Worker requests, whole account | 100,000 | The first limit to be reached |
| Durable Object requests | 100,000 | One per valid Worker request |
| Durable Object duration | 13,000 GB-s | At most about 11,060 for one object that never sleeps (86,400 s × 128 MB) |
| Rows read | 5 million | 1 to 3 per request |
| Rows written | 100,000 | About 2 per report **[inferred]** |
| Storage | 5 GB per account, plan for 1 GB per object | About 300 bytes per Host |
| CPU per request | 10 ms | One signature check, to be measured |

If a Host causes 1/7 renewal, 1 relay change, 0.5 number lookups and 0.2 lookups by key a day, that is about 1.85 requests. **The free plan would then carry roughly 50,000 Hosts.** The rates are assumptions. Alert at 50 % of the daily requests. A second object would double the duration and exceed the free limit, so stay with one.

### 9.7 Deployment, failure and rollback

- Source in `deploy/directory/`, with its own workflow and GitHub environment `deskpane-directory-production`. Pull requests test without credentials.
- **The first deployment, the custom domain and every change of the Durable Object class are made by the owner by hand.** Later code changes can use the same upload and promotion as the page. According to [web-cloudflare-deploy.md](../web-cloudflare-deploy.md), the page uses a token for one Worker. The Cloudflare permission page that was read does not describe such a token, so confirm the rights for the new Worker when creating it.
- Table changes only add things, so the previous version keeps working after a rollback.
- A variable `MODE=readonly` stops new reports without stopping lookups.
- If the data is lost, Hosts report again and ask for the number they have saved. The first valid request gets it. A stranger who takes a number that way still has no code.

## 10. Interface

Text comes from the shared catalog in English, Simplified and Traditional Chinese. No library names appear. The sketches use Simplified Chinese. Pairing takes one action on each side: create the code there, enter it here.

### 10.1 Client, 配对新主机

```text
┌─ 配对新主机 ────────────────────────────────── × ┐
│  [ 自动发现 ]  [■ 短号 ]  [ 手动 IP ]            │
│                                                  │
│  短号                                            │
│  ┌────────────────────────────────────────────┐  │
│  │ 482 913 057                                │  │
│  └────────────────────────────────────────────┘  │
│  码                                              │
│  ┌────────────────────────────────────────────┐  │
│  │ P4HD-8WRC                                  │  │
│  └────────────────────────────────────────────┘  │
│  在主机的“本机被控”页面查看短号并生成配对码。    │
│                                                  │
│                              [ 关闭 ]  [ 配对 ]  │
└──────────────────────────────────────────────────┘
```

- **自动发现** and **手动 IP** do not change. 手动 IP keeps its six digits and the optional fingerprint.
- Pasting number and code together, or a temporary link, fills both fields.
- With a code that starts with T, the button becomes **临时连接** and the hint 「仅本次使用，不会保存此主机」.
- During the transition the first field also accepts old pairing info (section 11).

| Situation | Text |
| --- | --- |
| Check digit wrong | 短号有误，请检查 |
| Number unknown | 找不到此短号，请在主机上确认 |
| Wrong, expired, revoked or missing code | 码不正确、已过期或已撤销，请在主机上重新生成 |
| Used code | 此码已被使用，请在主机上重新生成 |
| Desktop in use | 其他设备正在使用此主机，此码仍有效，请稍后重试 |
| Host does not answer | 主机没有响应，请确认它已开机、联网并开启“本机被控” |
| Directory not reachable | 暂时无法查询短号，可改用自动发现或手动 IP |
| Old Host | 此主机的版本较旧，请先更新主机 |

### 10.2 Host, 本机被控

```text
┌─ 连接此电脑 ─────────────────────────────────────┐
│  短号   482 913 057                [复制]  [···] │  ··· 更换短号 / 停用短号
│                                                  │
│  ── 配对码 · 长期使用 ────────────────────────── │
│  P4HD-8WRC                     剩余 9:41         │
│  只能配对一台设备。配对后可随时连接，直到移除。  │
│  [复制短号和码]   [重新生成]   [撤销]            │
│                                                  │
│  ── 临时码 · 仅此一次 ────────────────────────── │
│  T7K2-Q9MX                     剩余 8:05         │
│  只能接入一个客户端。连上后不限时长，            │
│  断开超过 5 分钟后需要新码。                     │
│  [复制网址]   [复制短号和码]  [重新生成] [撤销]  │
│                                                  │
│  ▸ 手动 IP 连接                                  │  地址、指纹、六位配对码
└──────────────────────────────────────────────────┘
┌─ 临时访问 ───────────────────────────────────────┐
│  Chrome · Windows    已连接 1 小时 12 分  [断开] │
│  Safari · iPhone     已断开，4:32 内可重连 [断开]│
└──────────────────────────────────────────────────┘
┌─ 已配对设备 ─────────────────────────────────────┐
│  MacBook Pro         应用     3f9a…c21e   [移除] │
│  Chrome · Windows    浏览器   81b0…77fa   [移除] │
└──────────────────────────────────────────────────┘
```

- As soon as a code is used, its area shows 「已被“Chrome · Windows”使用」 and **重新生成**. The other states are 「已过期」, 「已撤销」 and 「错误次数过多，已作废」.
- Removing asks once: 「移除“Chrome · Windows”？正在进行的连接会立即断开，之后需要新的配对码。」
- Linux keeps its choice about sound as a checkbox at the temporary code: 「允许听到此电脑的声音」.
- Relay turned off: 「此电脑已关闭中继，短号不可用。请使用自动发现或手动 IP。」 The cards for codes are hidden.
- With the Windows service, creating a code still needs an administrator, and ordinary users see only the number and the time left. The device menu, the tray and the console show the same states.
- The code and link are copied with the existing private clipboard format. `is_pairing_info` must recognize them, so that clipboard sync does not carry them.

### 10.3 Browser

```text
┌─ DeskPane ───────────────────────────── 简体中文 ┐
│  我的主机                                        │
│   办公室电脑              [ 连接 ]  [ ··· ]      │  ··· 取消配对
│                                                  │
│  连接主机                                        │
│   短号  [ 482 913 057 ]                          │
│   码    [ T7K2-Q9MX   ]                          │
│   配对码会在此浏览器中记住主机。                 │
│   请勿在公用电脑上使用配对码。                   │
│                              [ 连接 ]            │
└──────────────────────────────────────────────────┘

After 断开 in a temporary visit:
┌──────────────────────────────────────────────────┐
│  已断开“办公室电脑”                              │
│  可在 4:32 内重新连接，之后需要新的临时码。      │
│               [ 结束访问 ]   [ 重新连接 ]        │
└──────────────────────────────────────────────────┘
```

A link opens the same page with both fields filled in. Without paired Hosts the first section is missing.

## 11. Compatibility

| | New Host | Old Host |
| --- | --- | --- |
| **New app** | Everything | Discovery and manual IP. Old pairing info pasted into the number field |
| **Old app** | Discovery, manual IP, saved pairings. Over the internet with old pairing info from the Host | As today |
| **New page** | Both codes and links | Pasted session keys (`deskpanekey…`) |
| **Old page copy** | None. Load a new one | As today |

- **Paired devices keep working without any action.** File formats, tokens, keys and the normal ALPNs stay the same. The new Host fields have defaults. An old version drops them when it saves, which loses the short number until the next report returns it.
- A Host rolled back to 0.2.3-rc.5 or earlier forgets which devices are browsers, and a later update then grants them terminal and files (`trust_pairings`, [`config.rs:93`](../../host/crates/deskpane-host/src/config.rs#L93)). Remove paired browsers before such a rollback.
- The service pipe rejects unknown fields, so new data goes only into answers to new requests, as `temporary` does today. Old requests stay for old trays.
- **Six digits over QUIC.** New Hosts accept them only while a code from **手动 IP 连接 → 复制旧版配对信息** is active. The six digits of manual IP work only over TLS. Section 2.2 gives the reason. The rule applies once a Host has a number. Until phase 7 replaces the interface, the present **Create pairing code** counts as such an offer, so nothing breaks in between.
- **Removal.** The dialog no longer shows 连接码 from phase 4 on. Pasted Tickets, old pairing info and session keys are accepted for two more stable releases and at least 90 days after the Host interface of phase 7. Phase 9 then removes them.
- **Relay turned off** (`relay_url: "off"`): no number, no report. An existing number stays reserved. **Own relay:** codes work in the app, but the published page cannot contact that relay.
- The Swift client in `client-macos/` has its own Ticket dialog. It is not changed and is affected by phase 9 only for Tickets.

## 12. Phases

Each phase is one pull request that can be merged alone. No phase shows a feature before the other side supports it.

| # | Content | Main files | Done when |
| --- | --- | --- | --- |
| 1 | **Directory.** Worker, object, signature check, limits, deployment guide | `deploy/directory/`, new workflow, `docs/` | Local tests cover collisions, replay, clock errors, expiry, change, limits and CORS. CPU stays under 10 ms. The owner approves the first deployment separately |
| 2 | **Codes and key exchange.** Number, code, OPAQUE wrapper, messages, documentation of the protocol | New crate `deskpane-code`, `deskpane-protocol`, `protocol/schema.md` | Tests for wrong code, wrong key, wrong connection, wrong kind and swapped messages. Builds for all platforms and WebAssembly in CI, size recorded |
| 3 | **Host.** Reports, new ALPN, both states, guests, console commands. No new interface | `iroh_server.rs`, `session.rs`, `temporary.rs`, `pairing.rs`, `policy.rs`, `config.rs`, `cli.rs` | The tests of 12.1 pass against a local directory |
| 4 | **App.** 短号 tab, lookup for paired Hosts with a new relay | `main_window.rs`, `main_window/pairing.rs`, `transport/`, catalog | Pairs with a console Host. A changed relay is found once and saved after Welcome. No lookup from `presence.rs` |
| 5 | **Browser, temporary.** Link, both fields, `sessionStorage`, tab lock, session keys still accepted | `client-web/`, `package-web.sh`, `docs/web-client.md` | Reload continues the visit, a duplicated tab does not. The link leaves the address before any other request. A page that only loads uses up nothing |
| 6 | **Browser, pairing.** IndexedDB, list, unpairing, access kind instead of `guest` | `client-web/`, `session.rs`, `policy.rs`, `local/` | WebRTC works for paired browsers. Terminal, files and updates are refused. Removing it on the Host ends the session at once |
| 7 | **Host interface.** Cards, countdown, link, guests, devices, tray, elevation | `local_host.rs`, `local/`, `winsvc/`, catalog | All states of 10.2 on Windows, Linux and macOS in three languages. Old trays work with the new service |
| 8 | **Temporary visits in the app.** Key in memory, nothing saved | `transport/iroh.rs`, `controller.rs` | Nothing remains on disk. Reconnects within 5 minutes |
| 9 | **Removal** of Tickets in the interface, session keys and six digits over QUIC | As above | No earlier than section 11 says |

1 and 2 are independent. 3 needs both, and #80 and #81. 4 and 5 need 3 and can run in parallel. 6 needs 5. 7 needs 4 to 6. 8 needs 4.

### 12.1 Tests that decide

With a controlled clock, unless noted:

- Two clients with the right code at the same moment, repeated: exactly one succeeds, the other gets `code_used`.
- The answer to `code_finish` is dropped: the same key gets the same token, another key gets `code_used`.
- Saving fails: the code works again. 10 failures: the code is invalid. Hanging up after KE2 counts.
- Admission at 9:59 and 10:01. Reconnect after 4:59 and 5:01, repeated over several hours, with the timer cleared each time.
- Sleep during a visit and while disconnected, clock moved in both directions.
- A second code admits a second guest without touching the first.
- Each row of section 5, with a running desktop, WebRTC and a terminal of a paired app.
- Manual IP pairing works while a stranger uses up codes. Existing LAN and manual tests pass unchanged.
- A search of logs, state files, page addresses and requests finds no code, token or key.
- On real devices: Windows Host with app and Chrome in different networks, Safari on iPhone with a tab in the background, directory switched off.

## 13. Remaining risks

| Risk | Assessment |
| --- | --- |
| Temporary visits without a time limit | Accepted by the owner, see 4.4 |
| A stranger with the number can use up codes and the free daily requests | Costs availability, not access. Change the number, use the LAN |
| Hosts become reachable for strangers who know the number | They reach the key exchange and the existing refusal of unknown devices. Both need limits and tests, because this code used to be reachable only with a Ticket |
| `opaque-ke` was not audited in its present version | Small, separate wrapper, fixed version, dependency alerts. A review before phase 7 is advisable |
| Whoever controls `deskpane.app` can read codes and browser keys | True today as well, but a stored pairing makes it worse. The desktop app does not have this risk |
| Malicious browser extensions, a copied browser profile | Desktop access until removed on the Host |
| Cloudflare sees IP addresses with numbers and keys | Not stored by us. Described in the user documentation |
| The directory is one object in one region | Slower for distant users. Only for the first connection and a changed relay |

Assumptions to verify early: the size and WebAssembly build of `opaque-ke` (phase 2), CPU time on the free plan, whether WAF limits stop requests before they count, the rights of the deployment token and row counts for index updates (all phase 1).

## 14. Decisions for the owner

1. **Create the directory at Cloudflare?** Recommended: yes, as a new Worker at `id.deskpane.app` within the free plan, deployed by the owner for the first time. The alternative is to add it to the page's Worker, which saves a hostname but breaks its simple rollback.
2. **What may a paired browser do?** Recommended: desktop only. The alternative is the same rights as the app. The page would not use them, but a stolen browser profile could.
