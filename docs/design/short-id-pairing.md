# Short numbers and one-time codes for pairing and temporary visits

Status: approved by the owner on 2026-12-28, not implemented yet. Written against `main` at `0f0ae9b`, [#80](https://github.com/spacedragon/DeskPane/pull/80) at `0d9b09b` and [#81](https://github.com/spacedragon/DeskPane/pull/81) at `48875dc`. Line numbers refer to `main`.

A Host creates a six-character **one-time code**. Whoever enters it first is let in, and the code is used up. The Host decides when it creates the code what this grants: a **temporary visit** or a **long-term pairing**. The code works in three places: together with the nine-digit **short number**, for a Host found by **automatic discovery**, and with a **manual IP** address. This replaces the long connection code (Ticket), the six-digit pairing code and the session key of the browser.

Labels used below: **[source]** was read in this repository or in the source of the named dependency, **[docs]** was read in official documentation, **[inferred]** follows from those but was not tested, **[measured]** was measured locally in phase 1. Nothing else was compiled or run for this document.

## 1. Requirements

Fixed by the owner:

1. The short number and a code replace **Connection code** (连接码) in **Pair New Host** (配对新主机).
2. **One kind of code.** Six characters, digits and letters, case does not matter. It has no prefix. It expires after 10 minutes and is used up by the first success. The Host records its purpose, temporary or long-term. The client neither knows nor sends it beforehand.
3. **One code, one client**, for both purposes. Only the Host can create another one.
4. The same code works with the short number, automatic discovery and manual IP. The LAN ways need no directory, relay or internet.
5. An admitted temporary client may reconnect without a code at any later time if each gap between disconnect and reconnect is at most 5 minutes. After a longer gap it needs a new code.
6. **A temporary visit has no total time limit.** Section 4.4 states the risk.
7. The browser accepts both purposes. A temporary code also works as a link: `https://deskpane.app/#id=…&key=…`. A browser pairing is stored in the browser. **A paired browser can only operate the desktop.**
8. The Host can revoke an unused code and remove a device that is already paired, including a browser. Revoking and disconnecting by the Host end sessions at once.
9. Nearby approval with one click stays, as an alternative to entering a code.
10. **A Host serves one desktop connection at a time**, as today. There is no shared or view-only desktop next to it. Terminals, file transfers and other sessions without a desktop work alongside it, as today.
11. A paired app or browser can take over the desktop from a temporary guest, only by an explicit click. The guest's desktop connection ends and its keys are released, but it keeps its right to reconnect within 5 minutes. Once the desktop is free, the guest can come back by clicking and has normal control again. A guest can never take over from a paired device. Between paired devices nothing changes.
12. While a guest has the desktop open, the Host creates no long-term codes. An unused one becomes invalid when a guest connects.
13. The directory is a separate Worker at `id.deskpane.app`. The owner makes the first deployment.

Not included: accounts, a list of online Hosts, a relay of our own, push notifications and approval on the Host after a correct code.

## 2. What exists today

### 2.1 Where it is implemented

All rows **[source]**.

| Part | Location | Plan |
| --- | --- | --- |
| Pairing dialog with three methods | [`main_window.rs:55`](../../client-gpui/src/ui/main_window.rs#L55), submit at `:467`, rendering at `:2272` | Replace the Ticket method by the short number. All three methods use the same code |
| Pasted pairing block | [`main_window/pairing.rs:10`](../../client-gpui/src/ui/main_window/pairing.rs#L10) | Keep for the transition, then delete |
| Pairing request of the client | [`transport/client.rs:1733`](../../client-gpui/src/transport/client.rs#L1733), `:1808`, `:2019` | Keep for nearby approval and old Hosts, add a mode for codes |
| Client connection over QUIC | [`transport/iroh.rs:34`](../../client-gpui/src/transport/iroh.rs#L34), one custom relay set per endpoint at `:74` | Reuse, add a second route lookup |
| Learning routes after Welcome | [`transport/routes.rs:33`](../../client-gpui/src/transport/routes.rs#L33) | Reuse as the only writer of routes |
| Saved Hosts | [`model/store.rs:17`](../../client-gpui/src/model/store.rs#L17) | Reuse the format unchanged |
| Ticket parsing and relay checks | [`deskpane-iroh/src/lib.rs:534`](../../host/crates/deskpane-iroh/src/lib.rs#L534), `:561` | Reuse. The saved address stays a Ticket internally |
| Device key | [`identity.rs:10`](../../host/crates/deskpane-iroh/src/identity.rs#L10), file `host_iroh.key` | Reuse to sign directory records |
| Six-digit code | [`pairing.rs:18`](../../host/crates/deskpane-host/src/pairing.rs#L18): 5 minutes, one use, 5 attempts, 10 failures a minute | Keep for old clients during the transition, then delete |
| Host pairing transaction | [`session.rs:1613`](../../host/crates/deskpane-host/src/session.rs#L1613) | Reuse for saving, withdrawal and the device limit |
| Session key text | [`session_key.rs`](../../host/crates/deskpane-protocol/src/session_key.rs) | Replace, then delete. Keep `END_CODE` |
| Temporary session | [`temporary.rs:21`](../../host/crates/deskpane-host/src/temporary.rs#L21) (3 minutes), `:83`, `:140`, `:162` | Rework into admitted guests |
| TLS listener and its client | [`server.rs:58`](../../host/crates/deskpane-host/src/server.rs#L58), [`tls.rs:91`](../../client-gpui/src/transport/tls.rs#L91) | Add `locate`, later the exchange over TLS |
| Nearby approval | [`approval.rs`](../../host/crates/deskpane-iroh/src/approval.rs), [`session.rs:1537`](../../host/crates/deskpane-host/src/session.rs#L1537) | Keep the protocol, allow it next to a code |
| Local requests to the Host | [`local/mod.rs:308`](../../host/crates/deskpane-host/src/local/mod.rs#L308), [`local/host.rs:189`](../../host/crates/deskpane-host/src/local/host.rs#L189) | Add requests, keep old ones for older trays |
| Code and device cards in the app | [`local_host.rs:855`](../../client-gpui/src/ui/local_host.rs#L855), `:904`, `:979` | Redesign |
| Windows tray panel | [`winsvc/ui.rs:721`](../../host/crates/deskpane-host/src/winsvc/ui.rs#L721), elevation at [`local/windows.rs:338`](../../host/crates/deskpane-host/src/local/windows.rs#L338) | Show number, code and purpose |
| Console Host | [`cli.rs:551`](../../host/crates/deskpane-host/src/cli.rs#L551) `pair`, `:569` `session-key` | Add `code` with `--long-term`, and `code-cancel` |
| Browser identity and redemption | [`link.rs:72`](../../client-web/wasm/src/link.rs#L72), `:171` | Replace redemption, allow a restored identity |
| Browser home page | [`index.html:39`](../../client-web/web/index.html#L39), [`main.js:75`](../../client-web/web/js/main.js#L75) | Redesign |
| Unpairing on the Host | [`session.rs:902`](../../host/crates/deskpane-host/src/session.rs#L902), ends sessions through [`policy.rs:594`](../../host/crates/deskpane-host/src/policy.rs#L594) | Reuse for browsers |
| Unpairing on the client | [`main_window/unpair.rs`](../../client-gpui/src/ui/main_window/unpair.rs) | Unchanged. It only deletes the local record |

### 2.2 Corrections to the starting point

- **The two old codes are weaker once a number is public.** Today the EndpointId is only in a Ticket or a LAN announcement. A short number makes it possible for a stranger to dial a Host and try six-digit codes on the normal ALPN. Section 11 therefore limits the old code to a short transition.
- **The six digits do not prove the Host today.** Manual IP without a fingerprint accepts any certificate ([`tls.rs:23`](../../client-gpui/src/transport/tls.rs#L23)) and then sends the code. [pairing.md](../pairing.md) says so. The new code closes this gap.
- **Manual IP has no network picture today.** A session over TLS never gets video or sound from the Host ([`session.rs:2267`](../../host/crates/deskpane-host/src/session.rs#L2267)), and a TLS pairing never learns a QUIC route ([`routes.rs:33`](../../client-gpui/src/transport/routes.rs#L33)). Such a device has terminal, files and control with a capture card.
- **A code and nearby approval exclude each other today.** While a code is active, the Host answers every nearby request with "busy" ([`session.rs:1575`](../../host/crates/deskpane-host/src/session.rs#L1575)), and creating a code cancels a waiting request ([`local/host.rs:279`](../../host/crates/deskpane-host/src/local/host.rs#L279)). Both must change, or the two ways cannot stand side by side.
- **The present failure budget is shared by all codes.** Ten wrong guesses in a minute also stop the Host from creating a code ([`pairing.rs:43`](../../host/crates/deskpane-host/src/pairing.rs#L43)). A stranger could use that to block pairing.
- **Only one desktop session is possible** ([`session.rs:2095`](../../host/crates/deskpane-host/src/session.rs#L2095)). This stays. Appendix A lists what depends on it.
- **Host timers do not count sleep on every system.** Rust's `Instant` pauses during sleep on macOS and Linux. [`lan.rs`](../../host/crates/deskpane-iroh/src/lan.rs) already compares wall time for that reason, `temporary.rs` does not.
- **Browser documentation is ahead of the code.** [web-client.md](../web-client.md) says that a second tab offers to take over. No such code exists in `client-web/web/js`.
- **iroh has its own address lookup**, but DeskPane does not use it (`presets::Minimal`). It could replace "public key to relay", yet it republishes every 5 minutes, which is a heartbeat to a third party, and it cannot map short numbers. This design does not use it.

### 2.3 Open pull requests

- **#80** (WebRTC on the LAN) must land first. It makes a temporary identity and a pairing mutually exclusive in `temporary.rs` and `policy.rs`, which this design needs. It also enables WebRTC only for `guest` sessions. **A paired browser is not a guest, so without a change it would lose WebRTC and be treated as a full device**, including Host updates. Phase 6 replaces that Boolean by an access kind.
- **#81** (full ICE) is stacked on #80 and touches the same negotiation. Its connection details show the text `iroh · …` (`viewer.js`), which breaks the rule against library names in the interface. Its STUN requests are independent of the directory.
- Both PRs change `link.rs`, `transport.js`, `viewer.js`, `session.rs`, `temporary.rs` (#80), `messages.rs` and `web-client.md`. Phase 2 does not touch these files and can start now. Phase 3 and later should start from `main` after both PRs.
- **#83** (deployment of the page) and **#85** (phase 1, the directory) are merged.

## 3. Short number

| Question | Decision |
| --- | --- |
| Format | Nine digits, shown as `482 913 053`. The first is 1 to 9 and the last is a Damm check digit ([directory.md](../../protocol/directory.md)). That leaves 90 million numbers. Spaces and hyphens are ignored |
| Why a check digit | It catches every single wrong digit and every swap of neighbors, so a typing error does not reach another Host or cost a request |
| Allocation | The directory draws a random number. A unique constraint and a retry handle collisions. The number is never derived from the key |
| When | The first time the user creates a code, in the background. The code does not wait for it. Until then the Host contacts no directory. Updating DeskPane registers nobody |
| Fixed | Yes, bound to the public key in `host_iroh.key`. Registering again returns the same number |
| Replace | **Change number** (更换短号), at most 3 times a day. An unused code stays valid, and the Host accepts it through the relay only with the new number (section 7.1). Paired devices are not affected, because they know the public key |
| Expiry | Counted from the last accepted report. Until day 180 the number can be resolved. From day 180 to 365 it cannot, but is reserved for the same key. After day 365 it may be assigned to another Host |
| Return after a pause | Before day 365 the next report brings back the same number, and it can be resolved at once. Later the Host asks for its saved number and gets it if it is still free, otherwise a new one. The Host then says 「短号已更换为 …」 |
| Changed or removed numbers | Blocked for 365 to 366 days, until the next 00:00 UTC after 365 days |
| Reinstallation | Kept if the state directory is kept, as in an update. **Uninstall service** deletes the service state ([windows-host.md](../windows-host.md)), so the number changes and all devices must pair again, as today. The app and the Windows service have separate state and therefore separate numbers |
| Running out | The API treats the number as text. Ten digits can be added later |

A number is an address, not a secret. Even if it goes to another Host after a year, the code does not match there, and paired devices check the public key.

## 4. Codes

### 4.1 One code, two purposes

A code only decides **who** gets in. Its purpose decides **what** the Host grants after success. Everything before success is the same for both.

| The code | |
| --- | --- |
| Looks like | `K7Q-2MX`, six characters, shown in two groups |
| Characters | Crockford base32: digits and letters without I, L, O and U. Input ignores case, spaces and hyphens and reads O as 0, I and L as 1 |
| Strength | All six characters are random: 32^6 = 1,073,741,824 codes, 30 bits |
| Valid | 10 minutes after creation (today 5), for one success |
| Failed attempts | 10 in total over all ways to connect, then invalid. At most 5 of them from outside the LAN, see 7.5 |
| At a time | **One unused code per Host.** A new code replaces it, whatever the purposes are. Connected clients are not affected |
| Host restart | Ends it |

| The purpose | Temporary use (临时使用) | Long-term pairing (长期配对) |
| --- | --- | --- |
| Grants | A guest in memory of the Host, desktop only | A saved pairing |
| Afterwards | Reconnects with its key if each gap is at most 5 minutes | Connects at any time until removed |
| Survives a Host restart | No | Yes |
| Link | Yes | No |

**Guessing.** Ten blind guesses against 2^30 codes succeed with a probability of about 1 in 107 million, five from outside with about 1 in 215 million. Guessing offline is impossible because of the key exchange in section 6.

**Codes with digits only are drawn again.** About 1 in 1,070 random codes has no letter. Such a code would look like an old six-digit code. Drawing again costs 0.001 bits and gives a firm rule: six digits are always an old code, and a code with a letter is never sent in the old way, which would reveal it to the other side.

**Why one unused code.** The Host does not have to be told which record an exchange is for, and it never checks one attempt against two codes. The user sees one code and one countdown.

### 4.2 States of a code

```text
             create                       verified, may enter
  (none) ───────────► ACTIVE ───────────────────────────────► CLAIMING(key)
                       │  ▲                                     │       │
       10 minutes      │  │ saving failed, not voided meanwhile │       │ saved or
       revoked         │  └─────────────────────────────────────┘       │ admitted
       10 failures     ▼                                                ▼
       replaced      VOID                                          USED(key, result)
       access off                                      kept until the 10 minutes are over
```

- The purpose, and on Linux the choice about sound, are fixed at creation and part of the record. No message can change them.
- An unused long-term code also becomes VOID when a guest connects (section 4.5).
- **VOID is final and takes precedence over a failed save.** Everything that voids an unused code also affects one that is in CLAIMING, in one of two ways, decided under the state lock:

  | During CLAIMING | Saving succeeds | Saving fails |
  | --- | --- | --- |
  | **The user withdraws it:** revokes the code or turns off access | The pairing is withdrawn and removed from disk again. The code is VOID | The code is VOID |
  | **It can only no longer be reused:** a guest connects (long-term codes only), another code replaces it, its time is over, the attempts are used up | The pairing is valid and the code USED, because the client proved the code in time | The code is VOID |

  In no case does the code become ACTIVE again. A withdrawn client gets a refusal and no token. The Host reports the revocation as done only when no pairing is left on disk. Until then the device is locked out, and the Host retries like after a failed removal (section 5.1).
- **Only a verified and admitted client uses up a code.** Opening the link, a preview, looking up the number and a wrong code do not. A wrong code counts as a failed attempt.
- **The change to CLAIMING happens under the state lock of the Host**, like today's redemption, for all ways to connect. If two clients submit the right code together, one wins, even if one uses the LAN and the other the internet. The other waits for the outcome and gets `code_used`: 「此码已被使用」. If saving failed and the code was not voided meanwhile, it is active again and the other client may take it. If it was voided, the other client gets the general answer.
- **`code_used` goes only to a client that proved the code.** Everyone else gets one answer for wrong, expired, revoked and missing codes, so a stranger cannot learn whether a code exists. This precise answer is available until the Host creates the next code or the 10 minutes end. After that, the old code is a wrong code for everybody except the client that used it: it gets the general answer and counts as an attempt on the new code.
- **A full device list does not use up the code**, as today ([`pairing.rs:62`](../../host/crates/deskpane-host/src/pairing.rs#L62)). Neither does a client that cannot use the purpose (section 7.3). The client learns the reason after the proof.
- **Lost confirmation.** If the client that used the code explicitly retries the same attempt with its code (`retry`, section 6.2), the Host repeats the same result with the same token. It uses only the kept record of that attempt, even if there is a newer code by then. For a pairing this lasts until the 10 minutes end, but at least 5 minutes after success. For a guest it lasts as long as the guest may reconnect. The client must therefore keep its key before it sends the final proof. If the Host restarts at exactly this moment, a new code is needed.
- A pairing whose confirmation never arrives appears in the device list of the Host and can be removed there.

### 4.3 A guest and the 5 minutes

After success the Host stores the client's EndpointId, a random token, a name, the audio choice of the code and whether the guest was taken over. The code plays no further role. Several guests can exist if the user created several codes (limit 4). **A new code does not affect clients that are already connected**, unlike today, where redeeming a new key ends the earlier session.

```text
                          Hello, the desktop is free
  admitted ─► DISCONNECTED ─────────────────────────► IN USE
                 │      ▲                                │
                 │      └────────────────────────────────┘
                 │        connection ended, or a paired
     > 5 minutes │        device took over
                 ▼
               GONE ◄── from both states: disconnected or revoked by the Host,
                        access off, restart
```

- A guest is either using the desktop or disconnected. There is no third state.
- After a takeover the guest is disconnected like after a lost network, but does not come back by itself (section 5.3).
- **To reconnect**, the client opens a new QUIC connection with the same key and sends its token. iroh proves the key. The Host checks both, as `paired` does today.
- **The timer starts when the Host notices the end.** A regular close is immediate. A lost network is noticed after 6 seconds without a message (`DEFAULT_HEARTBEAT_TIMEOUT_MS`). The client sees at most these few seconds in its favor. An accepted Hello clears the timer. A guest that never opens a desktop has 5 minutes from admission.
- **The timer starts with the end of the connection, not with the end of the cleanup.** The desktop itself becomes free only when the cleanup of the old session is done (section 5.2). This also holds when the Host or a takeover ends the connection.
- **Being refused because the desktop is in use does not stop the timer.**
- **Disconnect** on the client keeps the right to reconnect for 5 minutes. **End visit** (结束访问) sends `END_CODE` and removes it at once.
- WebRTC from #80 and #81 never extends a visit. Without the iroh connection the visit is disconnected.

**Sleep and clock changes.** The Host stores monotonic and wall time and uses the larger difference, both for the 10 and for the 5 minutes. Time asleep therefore counts, turning the clock back gains nothing, and turning it forward can only end something early. Clock changes do not end a live connection. If the Host slept while a guest was connected, the timer starts at the last tick before sleep. A Host that slept for an hour does not take the guest back.

### 4.4 No total limit

A guest can stay for days if it is never gone for more than 5 minutes. This is what the owner decided, and the risks have to be accepted with it:

- A temporary code gives away one visit of unknown length, not 10 minutes of access.
- An unattended browser tab stays connected until someone ends it.
- Someone who copies the guest's key and token from the browser can take over the visit while the owner is disconnected.

Measures without a limit: the Host shows every guest with its name, state, duration and **Disconnect** (断开). The tray and the banner show a running visit as today. A paired device can take over at any time. Turning off remote access and restarting the Host end all guests. The text next to the code says that the visit lasts until it is ended.

### 4.5 Temporary never becomes permanent

- **The Host reads the purpose only from its own record.** No message of the client contains a purpose, so there is nothing to forge. The temporary branch leads to a function that cannot save a device.
- A client that treats a temporary result as a pairing gains nothing. Its key is on no saved list, and its token ends with the guest.
- A guest's key cannot pair, and a paired key cannot become a guest. #80 already contains both checks. A retry can only repeat the earlier result, so it cannot change the purpose either (section 6.2).
- Guests are stored in a field that is never saved ([`config.rs:67`](../../host/crates/deskpane-host/src/config.rs#L67)).
- Pairing after a visit needs a new code with the long-term purpose and a new key.
- Guests have no terminal, files, clipboard, gamepad, virtual display or Host updates.

**A guest sees the screen of the Host**, so it could read a long-term code there, or create one itself while it has control. Nearby approval already refuses every request while a desktop session is open ([`session.rs:1574`](../../host/crates/deskpane-host/src/session.rs#L1574)), but creating a code has no such check today **[source]**. Therefore:

- **While a guest has the desktop open, the Host creates no long-term codes**, neither in the interface nor in the console nor through the service pipe. This includes old six-digit codes, which always pair for the long term. The user has to disconnect the guest first. **The rule holds until the cleanup of the guest's session is done**, also after a forced end, because until then the session may still have control or show the screen.
- **When a guest connects, also when it reconnects, an unused long-term code becomes invalid.** Both rules are checked under the state lock, in the same step that gives the guest the desktop. So either the code comes first and is voided, or the guest comes first and the code is refused. No picture is sent before.
- A pairing whose client has already proven the code (CLAIMING) is completed, unless the user revokes it. **If saving it fails, the code is void** and does not become active again while the guest watches the screen (section 4.2).
- Temporary codes can still be created. Someone who reads one gets no more than the guest already has.

This is a barrier against a careless moment, not against a guest who controls the computer and installs something else.

## 5. Ending access, control and takeover

### 5.1 Ending access

| Action | Effect | Session in progress |
| --- | --- | --- |
| Revoke the unused code | Invalid at once, for all ways to connect. A client that is still being verified is refused | None |
| Revoke while a pairing is being saved | The pending pairing is withdrawn, whether saving succeeds or fails (section 4.2). The existing withdrawal mechanism is reused | None |
| Create another code, whatever its purpose | The unused code becomes invalid | Not affected |
| Remove a paired device or browser | Token removed from memory at once and then from disk | All its desktops, terminals and transfers end at once |
| Host disconnects a guest, or revokes its used code | The guest loses its right to reconnect at once | Ends at once |
| A paired device takes over from a guest | The guest keeps its right to reconnect for 5 minutes | The guest's desktop connection ends |
| A guest connects or reconnects | An unused long-term code becomes invalid | Not affected |
| Turn off remote access in the service or desktop app | The code and all guests end. Completed pairings stay but cannot connect. One that is still being saved is withdrawn | All end |
| Run `control off` on a standalone console Host | Remote input pauses. Paired devices can still connect to view the desktop. Linux also stops screen sharing | Guests, terminals and file transfers end |
| Restart the Host | The code and all guests end. Pairings stay | All end, paired devices can return |

- If saving a removal fails, the device stays locked out and the Host retries, as today.
- Removing a device works while remote access is off, as today.
- A removed browser gets `deskpane:invalid_token` when it connects. It has verified the public key of the Host by then, so it can say 「此主机已取消配对」 and offer to delete the entry.

### 5.2 One desktop connection

| Someone wants the desktop | It is free | A guest has it | A paired device has it |
| --- | --- | --- | --- |
| Paired device, opened by the user | Gets it | "In use by a guest" with **接管** | "In use", as today |
| Paired device, automatic reconnect | Gets it | The same message. **It never takes over by itself** | "In use", retried as today |
| Guest, opened or **重新连接** clicked | Gets it with normal control | "In use" | "In use", no way to take over |
| Guest, automatic reconnect | Gets it, unless it was taken over | "In use", tried again every second for up to 12 seconds | The same |

- Terminals, file transfers and other sessions without a desktop do not take the place and are not touched by a takeover.
- The desktop is free as soon as the Host has noticed that a connection ended **and the cleanup of that session is done**. Until then it counts as in use for everybody, also if the Host ended the guest by force. There is no further grace period, as in [ADR 0001](../adr/0001-concurrent-host-sessions.md). The view-only part of that ADR is still not implemented, and this design does not change it.
- "In use" never extends the 5 minutes of a guest.
- **A guest can be blocked by its own last connection.** After a lost or changed network the Host notices only after up to 6 seconds that the old connection is gone. So an automatic reconnect of a guest that finds the desktop in use tries again every second, always with `automatic`. After 12 seconds it stops and leaves the rest of the 5 minutes to **重新连接**. After a click it does not repeat, and `taken_over` stops it at once.

### 5.3 Takeover

**Protocol.** All fields are optional and used only by clients and Hosts that announce the capability `guest_takeover`. Old paired clients get "in use" as today.

- `session_busy` contains `holder: guest` and the name of the guest if a paired device was refused because of one. A guest learns only that the desktop is in use.
- Hello contains `take_over: true` only when the user has just clicked **接管**. Each click opens exactly one connection with it.
- Hello contains `automatic: true` when the client reconnects without a click.

**Takeover names the role, not one connection.** It means "give me the desktop if a guest has it". If the request named a certain connection, a guest who reconnects again and again would make every click stale.

**On the Host:**

1. Under the state lock: check that the sender is paired, that access is on and that a guest has the desktop. A `take_over` from a guest is ignored.
2. In the same step, mark the guest as taken over and reserve the place for this one connection. From now on everybody else gets "in use".
3. End the guest's desktop connection with the reason `taken_over`. The present stop signal drops the whole session, also during a blocked write. Its cleanup releases keys, buttons and gamepad and stops picture, sound and WebRTC. **The guest is not removed.** The present "disconnect" of the Host does that in addition ([`local/host.rs:189`](../../host/crates/deskpane-host/src/local/host.rs#L189)) and must not be reused as it is.
4. When the cleanup has finished, check pairing and access again, then let the paired device in. Its input is accepted only from here on.
5. If the cleanup takes longer than 5 seconds, the reservation ends and the paired device gets "in use". The place becomes free when the cleanup is really done.

**The guest** sees 「已配对设备接管了此主机」 with the time left and **重新连接**. The 5 minutes start when its connection ends, not when the cleanup is done. The page does not reconnect by itself. The Host makes sure of it: it refuses `automatic` from a guest that was taken over with `taken_over`, so that a guest who missed the reason and takes it for a network failure also stops. A click clears the mark if the desktop is free, and the guest has normal control again. If the desktop is in use, it gets 「其他设备正在使用此主机」 and can try again until the 5 minutes are over.

### 5.4 Races

| Race | Result |
| --- | --- |
| The guest reconnects while the takeover is running | "In use", because the place is reserved |
| The guest reconnects again and again while the paired device has the desktop | "In use" every time. Its 5 minutes continue, and the paired device notices nothing |
| The guest leaves, or its connection is replaced, just before the click arrives | If the place is free, the click simply opens the desktop. If the same or another guest has it by then, the click takes over |
| Another paired device has got the desktop just before | "In use". The click does not work against paired devices |
| Two paired devices click together | The first reserves the place, the second gets "in use" |
| The new device disappears during the takeover | The reservation ends with its connection. The place is free when the cleanup of the guest's session is done, and the guest can click **重新连接** |
| The new device is removed, or access is turned off, during the takeover | Step 4 refuses it. If access is off, the guest is gone too |
| **The paired device loses its connection briefly** | The Host notices after at most 6 seconds. Until then everybody gets "in use", also the device itself, which tries again as today. Then the place is free, and the first to arrive gets it. If a guest clicks first, the automatic reconnect of the paired device finds the guest, stops and shows **接管**. It does not take the desktop back by itself |
| Guest and paired device arrive at a free desktop together | One gets it under the lock. If it is the guest, the paired device sees **接管** |
| Late input of the guest | Never applied. The session that would read it has ended before the paired device gets in, also for input over WebRTC |
| An old session ends late | It clears only its own entry. Today the cleanup clears the place of whoever is in it ([`session.rs:2158`](../../host/crates/deskpane-host/src/session.rs#L2158)), which would delete a reservation. Entry and reservation need a number of their own |
| A long-term code is created while a guest connects | Decided under the state lock, see 4.5 |

A modified guest can leave out `automatic` and thereby come back to a **free** desktop without a click. That gives it nothing that a click would not. It never gets a desktop that is in use.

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

A new ALPN `deskpane/code/1` on the existing QUIC endpoint, with one bidirectional stream and the existing framing. Older Hosts do not know it, and the client can say that the Host needs an update.

```text
Client                                                          Host
  │ knows the public key: from the number, discovery or the address (section 7)
  │ picks a fresh key and identifier for this attempt             │
  │══ QUIC to that public key, both keys proven ═════════════════►│
  │── code_start { version, entry, attempt, retry, KE1 } ────────►│ takes one attempt,
  │                                                               │ uses the one record or a dummy
  │◄───────────────────────────────── code_reply { KE2 } ─────────│
  │ checks KE2: Host proven, purpose known                        │
  │   wrong code: stop, nothing more is sent                      │
  │ stores both in the place that fits the purpose, then          │
  │── code_finish { KE3, name, "browser" or "app", device } ─────►│ verifies, returns the attempt,
  │                                                               │ claims the code atomically,
  │                                                               │ saves or admits by its record
  │◄── code_result { host_id, host_name, token } or a reason ─────│
  │ stores the token                                              │
  │══ new connection, normal ALPN: hello { token } ══════════════►│
```

Both sides put the following into the OPAQUE context as fields with a length in front: the protocol name and version, **the purpose**, the EndpointIds of Host and client and 32 bytes from `export_keying_material` of this QUIC connection. The EndpointIds are also the client and server identifiers. The LAN approval already uses the exporter in this way ([`approval.rs:327`](../../host/crates/deskpane-iroh/src/approval.rs#L327)). Someone in the middle has different keys and a different connection on each side, so passing messages through fails.

**How the client learns the purpose.** It is not a field in any message. The Host puts it into the context when it answers. KE2 contains a check value over the code and the context. The client checks KE2 for "temporary", and if that fails, for "long-term". Exactly one matches if the code is right, and none if it is wrong. In `opaque-ke`, the context is given on the client only when it checks KE2, and `ClientLogin` can be copied for the second check **[docs]**. This has three advantages:

- The client knows the purpose, proven by the Host, **before** it sends KE3. So it can store the key in the right place first, and a lost confirmation can be repeated.
- **Nobody in between can change the purpose.** The directory is not part of the exchange, the relay sees only encrypted data, and someone in the middle cannot compute a valid KE2 without the code. A changed purpose is simply a failed check.
- A guesser learns nothing about the purpose, nor whether there is a code. A visible field next to KE2 would tell anyone who tries, and a dummy answer would have to invent a believable one.

Both checks happen on the client and use one answer of the Host. They do not give anybody a second guess. A client that does not support the purpose stops before KE3. That costs one attempt, but the code stays valid.

**Which key.** The client cannot know the purpose when it connects, so **every newly entered code uses a fresh key**, even if the client still has an unconfirmed key for this Host. Only a retry uses an earlier key again.

| Client, purpose | After KE2 |
| --- | --- |
| Browser, temporary | The fresh key goes to `sessionStorage` and becomes the guest's key |
| Browser, long-term | The fresh key goes to IndexedDB and becomes the key of this pairing. Each Host gets its own anyway |
| App, temporary | The fresh key stays in memory only |
| App, long-term | The app has one saved device key, `client_iroh.key`, for all Hosts. `device` in `code_finish` contains this public key and its signature over the context. The Host saves the pairing for that key. The fresh key is dropped after success |

The Host accepts `device` only for the long-term purpose.

**New attempt or retry.** Every attempt has an identifier, `attempt`: 16 random bytes that the client draws for each newly entered code. The client stores it before KE3, and the Host keeps it with the result. `retry` is a Boolean. With `retry: true`, `attempt` is the identifier of the earlier attempt. So neither side has to guess from the Host, the code or the key which request is meant. The table describes QUIC, where the key is proven before the first message. Over TLS it is proven only with KE3, so the checks have another order (section 7.3).

| | New attempt, `retry: false` | Retry, `retry: true` |
| --- | --- | --- |
| Client key | Always fresh, never the device key of the app | The key of the earlier attempt. Only an app that was restarted during a long-term pairing uses its device key |
| The Host checks against | The one unused code, or the used one for `code_used` | **Only the kept record with this `attempt` and this key**, never another record of the same key and never another code. If it is still being saved, the Host waits for the outcome |
| Result | A new guest or a new pairing | The same result with the same token. Nothing new is created and no purpose changes |
| What allows it to start | `entry` by the rules of section 7.5: the current number, a `pass`, or nothing in the LAN | Over TLS the same `entry` as a new attempt (section 7.3). Over QUIC, from anywhere: there is a kept record with this `attempt`, and the proven key belongs to it. **The number does not matter**, so a retry also works after **Change number** |
| What allows the result | The code, proven by KE3 | The same key **and** the code of the earlier attempt, proven by KE3 |
| Attempts | Taken from the unused code (section 7.5) | **Never taken from the unused code.** Each kept record has 5 attempts of its own |
| Otherwise | A key that is already a guest or paired, or an `attempt` that is already kept, is refused before KE2 | No such record, another key, a superseded record or 5 used up attempts: `retry_unknown` before KE2. No counter of any code or of any other record changes |

- `attempt` selects the record and is no secret. **It proves nothing by itself.** The key must be the one of this attempt or, for a long-term pairing of the app, the device key that `device` proved in it. Over QUIC, a retry with an `entry` is treated like one without. Over TLS, where no key is proven before KE3, the Host checks the `entry` of a retry like that of a new attempt, and the order of section 7.3 applies. The limits for exchanges at the same time and per minute in section 7.5 apply to retries too.
- A result can be retried only over the kind of connection that created it, QUIC or TLS, because the saved pairing belongs to that kind. The client stores the kind with the attempt. The Host answers a retry over the other kind with `retry_unknown`, without counting.
- In a retry the client accepts only the purpose that it stored for the attempt. Any other stops before KE3.
- `retry_unknown` means that the Host never accepted the earlier attempt or no longer keeps it. The client cleans up as described below and shows the normal form. **It never turns a retry into a new attempt by itself.** The user submits number or address and code again, with a fresh key and under the rules for new attempts. From outside this needs the current number.

**A retry while the first request is still running.** This applies to QUIC and TLS. `retry_unknown` makes the client delete its record, so **the Host sends it only when this attempt can no longer succeed**:

- **Already in CLAIMING:** the kept record exists from the step that claims the code. The Host waits for the outcome of saving before it continues with the retry. If saving succeeds, the retry goes on with KE2 as usual. If it fails or the pairing is withdrawn, the answer is `retry_unknown`. An older pairing stays as it was.
- **Decided, but not finished:** the Host still cleans up after a pairing of this device, or could not save its removal yet. It checks the KE3 of the retry and gives the attempt back. Then it waits up to 10 seconds and looks at the kept record again. If the device is still not settled, the answer is `busy`, and the client keeps its record.
- **Not claimed yet**, for example because `code_finish` of the old connection is still on its way: in one step under the state lock the Host ends that exchange, so it can no longer claim anything, and answers `retry_unknown`.
- If the client stops waiting or loses the connection, it has no answer and **keeps its record**. The user can retry again until the 15 minutes are over.

**Two attempts with the same device key.** The app uses one device key for all its pairings, so a second pairing with the same Host has the same key as the first. Only `attempt` tells them apart:

- **The Host accepted the second one.** Its token replaces the first. In the same locked step the kept record of the first becomes superseded, and a retry of the first gets `retry_unknown`. It never returns a token that is no longer valid. If saving the second fails, the first and its record stay as they were. The same applies if the second is stopped before the Host accepted it, even when it is already in the state file: the Host puts the first back, unless the device was removed or paired again in the meantime.
- **The second `code_finish` never arrived.** A retry of the second gets `retry_unknown`, although the Host still keeps the first result. The client deletes only the second pending entry. The first pairing keeps working, and if its own result was lost too, it can still be retried with its own `attempt` and code.
- Any other new pairing of the same device, for example by approval, and removing the device also end its kept records.
- After a restart the app offers the newest pending entry of a Host first, and an earlier one only when the newer one is gone.
- **Once a newer long-term pairing with the Host is saved, no earlier long-term entry of that Host is offered any more.** Its token could only be an older one. The success does not delete the entry. It ends by itself after 15 minutes.

**What an attempt owns.** Cleaning up after `retry_unknown`, a refusal or the end of the 15 minutes deletes only this:

| Client, purpose | Belongs to the attempt | After a restart or reload |
| --- | --- | --- |
| Browser, both | Its own unconfirmed record with `attempt` and the key made for it (section 8.3) | Retry with that `attempt` and key |
| App, temporary | Key and values in memory | Nothing is left, so no retry. The user needs a new code |
| App, long-term | The fresh key in memory, and a pending entry on disk: `attempt`, public key, relay or address of the Host, QUIC or TLS, purpose and time. No code, private key or token | Retry with that `attempt` and the device key. The Host accepts the key, because `device` proved it in this attempt. The result completes the entry |

**Never deleted by an attempt:** `client_iroh.key`, which is the identity of the app for all Hosts ([`iroh.rs:144`](../../client-gpui/src/transport/iroh.rs#L144)), saved pairings with this or any other Host, and the records of other attempts. The app writes the pending entry before KE3, does not list it as a paired Host, and drops it after 15 minutes. An older pairing with the same Host stays until the new one is confirmed. If the Host had already replaced its token, that pairing gets `deskpane:invalid_token`, and the user pairs again.

**Counting.** The Host takes an attempt before it answers with KE2, because a guesser learns the result from KE2 and can simply hang up. It gives the attempt back after a valid KE3, over TLS only after the signature is checked as well. A broken network can cost an attempt. A retry takes an attempt of its kept record in the same way and never one of the unused code. Section 7.5 divides the attempts.

**Never logged:** codes, KE messages, tokens and keys. Types that hold them print nothing in `Debug`, as `Secret` does today.

### 6.3 What an attacker can do

| Attacker | Can | Cannot |
| --- | --- | --- |
| Directory, or someone who controls it | Refuse service, return an old relay, see numbers, public keys, relays, IP addresses and times of requests. Return its own key for a number and then guess the code once for each time the user submits it | Learn the code from the traffic, connect to the Host with it, learn or change the purpose, change the relay of a paired Host without being noticed, reach paired Hosts |
| Relay | Refuse or delay, see IP addresses, EndpointIds, times and amounts | Read or change content, take part in the exchange |
| Someone in the LAN | Announce a false Host with a familiar name, or answer in place of an IP address, and then guess once for each time the user submits. Use up the attempts | Learn the code, pass the exchange on to the real Host |
| Someone with the number | Reach the Host through the relay, use up the 5 attempts for outside, cause load | Tell whether a code exists or what it is for, pair without the code, block the LAN |
| Someone with a way to the Host and the code | Use the code first. The owner then sees "used" and the unknown name on the Host | Use it a second time, get more than the purpose of the code |
| A guest | Use the desktop when it is free, also after a takeover | Pair, take over from a paired device, get a desktop that is in use by reconnecting |
| Another Host after a wrong answer | See the name and kind of the client only after guessing the code | Read the code |

The remaining weakness against strangers is availability, see 7.5.

## 7. Ways to connect

All ways end in the same exchange. They differ only in how the client finds the Host and its public key. **No way has to be trusted for this**: a false key leads to a failed check, because its owner does not know the code.

| | Short number | Automatic discovery | Manual IP | Temporary link |
| --- | --- | --- | --- | --- |
| Public key from | Directory | LAN announcement | The Host itself over TLS | Directory |
| Needs internet | Yes | No | No | Yes |
| App | Yes | Yes | Yes | Pasted into the number field |
| Browser | Yes | No | No | Yes |
| Purposes | Both | Both | Both | Temporary |

**The browser cannot use the LAN ways.** Web pages can neither receive LAN announcements nor open UDP or unverified TLS connections to an IP address. It always uses the number or the link. After connecting, #80 can still carry picture and sound directly through the LAN.

### 7.1 Short number

The client looks up public key and relay (section 9), then connects. `entry` contains the number. For new attempts through the relay the Host accepts only its **current** number and otherwise refuses without counting. A retry does not depend on the number (section 6.2). The number is no secret, but this makes **Change number** effective: someone who resolved the old number still knows the public key, yet can no longer use up codes with it. The directory does not reveal a new number for a known key.

### 7.2 Automatic discovery

The announcement contains public key, name and addresses. The client connects with these addresses only and without a relay, as the present nearby request does.

Selecting a Host shows both possibilities next to each other. Each needs one action per side:

| | Enter the code (输码连接) | Request approval (请求批准) |
| --- | --- | --- |
| On the Host | Create a code | Click **Approve** after comparing the digits |
| On the client | Enter it | Click **请求批准** |
| Result | Temporary or long-term, as chosen on the Host | Always long-term |
| Condition | Host reachable | Same physical network, Host with a review window, no desktop session open, as today |

Today a click on the Host sends the request immediately ([`main_window.rs:2357`](../../client-gpui/src/ui/main_window.rs#L2357)). In future it only selects. The approval protocol does not change, but an unused code no longer blocks it and creating a code no longer cancels a waiting request (section 2.2).

### 7.3 Manual IP

The user enters an address and the code. The client has no public key at this point, and iroh cannot connect without one. TLS clients have no key of their own, so the 5 minutes of a guest could not be tied to one.

| Possibility | For | Against |
| --- | --- | --- |
| **A. Ask over TLS, then QUIC** | One protocol, one kind of guest. Picture and sound work. Fewer special cases | Needs UDP |
| B. Exchange directly over TLS | Works with TCP only | No picture and sound, no proven client key, a second kind of pairing |
| C. QUIC to the address without knowing the key | One connection | iroh does not offer it. It would need a second QUIC stack |
| D. Put the key into the code | No question needed | 52 more characters |

**Recommendation: A, with B only as a fallback for long-term pairing.**

```text
Client                                                          Host
  │══ TLS 1.3 to address:39450, certificate not yet trusted ═════►│
  │── locate {} ─────────────────────────────────────────────────►│
  │◄──────────────── location { public key, UDP port, pass } ─────│ nothing here is trusted
  │══ QUIC to the same IP address and that port, no relay ═══════►│
  │── code_start { entry: pass, KE1 } … as in 6.2 ───────────────►│
```

- The client uses the IP address that it reached over TCP, never one from the answer. The port is reported because the Host can fall back to another one ([`iroh_server.rs:201`](../../host/crates/deskpane-host/src/iroh_server.rs#L201)). If it does not answer, the client also tries the port that the user entered.
- **The key from `location` is verified by the exchange**, because it is part of the context. Someone who answers with their own key gets one guess and learns nothing else. The optional fingerprint field is no longer needed.
- `pass` is random, valid once and for one minute. It proves that the client reached the TCP port of the Host, for networks that are not recognized as LAN, for example a VPN.
- `location` contains nothing secret. The LAN announcement already publishes key and port. The Host answers whenever remote access is on, so the answer says nothing about codes.
- An old Host answers `locate` with "invalid message" ([`session.rs:1343`](../../host/crates/deskpane-host/src/session.rs#L1343)), see section 11.

**If only TCP works.** The client gives QUIC 3 seconds, including the time to list its networks and to open a socket, and then runs the same exchange on the open TLS connection. It does so at once if the system allows no UDP socket. The context then contains the word `tls`, the SHA-256 of the Host's certificate and the exporter of this TLS connection instead of the QUIC values. rustls offers the exporter **[source]**. TLS 1.3 is required, although the present configuration also allows 1.2. There is no fresh key here: the client proves its saved device key with the `device` signature.

**Order of the checks over TLS.** The messages are the same as over QUIC. TLS does not prove a client key, so **the Host decides nothing about the device before KE3**, neither for a new attempt nor for a retry:

| Step | New attempt | Retry |
| --- | --- | --- |
| `code_start` arrives | Checks `entry` and the limits for load. Refuses an `attempt` that is already kept | The same checks of `entry` and load. Then it looks for the kept record **by `attempt` alone**. If the pairing is still being saved, it waits for the outcome, as over QUIC (section 6.2). None, failed, superseded, created over QUIC or without attempts left: `retry_unknown`, nothing is counted |
| Before KE2 | Takes one attempt of the unused code | Takes one attempt of this record. **It does not wait for a proof of the device** |
| `code_finish` arrives | Checks KE3. A temporary code ends here with `direct_required` and gives the attempt back. Otherwise it checks the `device` signature over the context of this connection | Checks KE3 and the signature in the same way, then compares the proven key with the device key in the record |
| All correct | In one step under the state lock: gives the attempt back and claims the code | In one step under the state lock: checks that the record is still valid, gives the attempt back and **only now releases the stored result** |
| KE3 wrong or never arrives | The attempt stays used | The attempt of the record stays used |
| Signature missing or wrong, or another device | Refused, the code stays valid, the attempt stays used | `retry_unknown` without token or Host name, the attempt of the record stays used. The record stays valid for the right device |

- The early `retry_unknown` tells a stranger nothing, because `attempt` has 128 random bits and is sent only inside the encrypted connection.
- A new pairing may come from a device that is already paired. It replaces the old token, as over QUIC.

- **Long-term pairing works** and creates a TLS pairing as today, now with a verified certificate. The Host saves it under `tls:` and the device key that was proven, and the client sends this name later. The client names the Host by its certificate, because a false `host_id` could otherwise replace the pairing with another Host. The client says what is missing: 「已通过 TCP 配对。主机不会通过此连接发送画面和声音，可使用终端和文件」 The page of the device then leads to the terminal and files and says how to get a picture: 「要看到桌面，请在允许 UDP 的网络上用新码重新配对」. With a capture card it stays as it is.
- **Temporary use is refused** after the proof with `direct_required`, and the code stays valid: 「码正确，但此网络只允许 TCP 连接，无法显示画面。这个码仍然有效：请改用别的网络，或在此使用长期配对的码」 The client promises this only if the refusal has arrived. A guest has neither terminal nor files, so nothing useful would be left.
- An attacker can force this fallback by blocking UDP, but the exchange still protects the code and proves the certificate.

The Windows service already opens UDP in the firewall ([`installer.rs:843`](../../host/crates/deskpane-host/src/winsvc/installer.rs#L843)). For the foreground mode the README describes only a TCP rule ([`README.md:147`](../../README.md#L147)). Phase 3 adds the UDP rule there, otherwise manual IP often ends in the fallback.

### 7.4 Temporary link

The link is `https://deskpane.app/#id=482913053&key=K7Q2MX`. The part after `#` is not sent to the server. With `?id=…&key=…`, number and code would be in every page request, in possible Cloudflare logs and in requests from preview robots, so the operator of the page and the directory could see the code. **The Host creates links only for the temporary purpose.** The page cannot see the purpose before connecting. If someone builds a link with a long-term code by hand, the page treats it like the same code typed in.

1. A small classic script `link.js` is the first script in `<head>`. It reads `location.hash`, immediately calls `history.replaceState(null, '', location.pathname)` and keeps the values in memory. It does not wait for modules or WebAssembly. The content security policy allows it, because it is a file of the same origin.
   - **Allowed before the fragment is removed:** the page itself and its static files from the same origin, which the browser requests on its own: `link.js`, and what it loads ahead, such as style sheet, icons, manifest and modules. With an empty cache these requests cannot be avoided. They contain neither the fragment nor, because of `no-referrer`, the address of the page.
   - **Must wait:** every request that the code of the page starts: WebAssembly, directory, relay and WebRTC. The modules run after `link.js` and start only if it has run. If it could not be loaded, the main module removes the fragment itself, starts nothing else and asks the user to open the link again.
2. The same function handles `hashchange`, if someone opens a second link in the same tab.
3. The page fills in number and code and shows **Connect**. **It never connects by itself.** Preview robots and scanners that run JavaScript therefore do not use up the code. The click is also needed to allow sound.
4. Malformed values are dropped without repeating them. The page reports nothing to anyone, and `Referrer-Policy: no-referrer` stays.

What remains: the browser may record the full address in its history before the script runs, and the chat service that carries the link can read it. The code is for one client and 10 minutes, and the Host shows who used it.

The Host offers the link only if it has a number and uses a default relay, because the published page can contact no others. For other relays it offers number and code for the app, or a self-hosted page as described in [web-client.md](../web-client.md).

### 7.5 One counter for all ways

All ways share the code, the claim and the attempts. Nobody gets more guesses by changing the way.

**This changes an earlier conclusion.** Manual IP had its own code and was therefore safe from strangers on the internet. With one code, a stranger who knows the number could use up all attempts and thereby also block the LAN. So the attempts are divided:

| Limit | Value |
| --- | --- |
| Wrong attempts per code, all ways together | **10**, then the code is invalid |
| Of these from outside | **At most 5.** Then the code works only in the LAN. At least 5 attempts always remain there |
| Exchanges at the same time | 3 from outside and 3 in the LAN, counted separately |
| Exchanges started per minute | 20 and 20, counted separately. More are refused as "busy" without using an attempt |

- **LAN** means that the selected path is direct, and that address, network card and route belong to the same physical network. The check exists ([`interfaces.rs:193`](../../host/crates/deskpane-iroh/src/interfaces.rs#L193)) and is used for nearby approval. Everything else is outside: relay, VPN, forwarded ports, IPv6 and a path that is still undecided. The Host decides at every attempt.
- For a new attempt, `entry` must fit: the current number, a valid `pass`, or nothing, which is allowed only in the LAN. Otherwise the Host refuses before KE2 without counting. Retries follow section 6.2 and do not touch the attempts in this table.
- **A limit per address or key would not help** against strangers. Keys are free, and behind a relay the Host does not see the address.
- The Host shows 「外网尝试过多，此码现在只能在局域网内使用」 and offers a new code. Outside, the client gets the general answer for wrong codes.
- A new code starts with new attempts. Creating codes is never blocked, because every new code requires a click on the Host.

If a stranger keeps using up the outside attempts, the user can work in the LAN with the same code, approve with one click, or change the number. **Someone in the LAN can still use up all 10.** Then one-click approval remains, which uses no code. A console Host has no review window and needs a new code. If a router hides the origin of forwarded connections, they look like LAN. The limit of 10 holds in any case.

### 7.6 Without directory, relay or internet

A code is **always created and shown at once**. The Host contacts the directory in the background and shows only the state of the number:

| State | Number | Link | Code in the LAN |
| --- | --- | --- | --- |
| Normal | Shown | Offered | Works |
| Directory not reachable, no number yet | 「短号暂不可用：无法连接查询服务」, repeated in the background | Not offered | Works |
| Directory not reachable, number exists | Shown. If the relay has changed since the last report: 「短号可能暂时无法连接」 | Offered with the same note | Works |
| Relay turned off | 「中继已关闭，短号和网址不可用」 | Not offered | Works |
| No network | 「未连接网络」 | Not offered | Works as soon as there is a LAN |

A report that arrives later completes the display without changing the code. A Host whose relay is turned off never contacts the directory.

## 8. Browser storage

### 8.1 Temporary visit

The key, `attempt`, public key and relay go to `sessionStorage` when KE2 has shown the temporary purpose, before the page sends KE3. Token and Host name follow with `code_result`. Until then the record is unconfirmed (section 8.3). After a reload with a confirmed record the page reconnects by itself, but not after a takeover. Sound waits for a click. The page stops after 5 minutes instead of 2 (`GIVE_UP_MS`). The desktop app keeps the same values in memory only.

| Risk | Handling |
| --- | --- |
| Script of the same origin reads key and token | It could take over the visit. The policy allows only scripts of the page itself, there is no `innerHTML`, and a service worker is not used. What is stolen stops working 5 minutes after the visit was last connected |
| Duplicated tab | It may start with a copy of `sessionStorage`. MDN documents this for pages with an opener **[docs]**, for the duplicate command it is **[inferred]**. Each page takes an exclusive [Web Lock](https://developer.mozilla.org/en-US/docs/Web/API/Web_Locks_API) named after the public key. A page that was just reloaded may find the lock still held, so it waits up to 2 seconds. If the lock stays taken, it is a copy, which deletes its values and shows the home page. Two connections with one key would otherwise push each other off the relay |
| Reopened tab or restored browser | Works within 5 minutes, then the Host refuses and the page deletes the values. Browsers may write `sessionStorage` to disk for this |
| Shared computer | **Disconnect** keeps access for 5 minutes in this tab. The page says so and offers **End visit** next to it. Closing the tab removes the values |

Today the page promises to store nothing, and a browser test checks it (`session.test.mjs:90`). Both must change together.

### 8.2 Pairing

**The device key cannot be a non-exportable WebCrypto key.** iroh 1.7 holds the raw Ed25519 key in `SecretKey` and signs in a synchronous rustls call (`iroh/src/tls/resolver.rs`), while WebCrypto only signs asynchronously and does not give the key out **[source]**. The proposal is:

- IndexedDB holds one confirmed record per Host: public key, relay, Host name, token and the device key. Host name and token are missing until the pairing is confirmed (section 8.3). The record is encrypted with a non-exportable AES-GCM key that is stored in the same database.
- This keeps the raw key out of simple dumps. **It does not protect against a script of the same origin or against someone with access to the browser profile.** The document for users must say so.
- Each Host gets its own key, so Hosts cannot recognize the same browser, and two tabs can use two Hosts.
- Possible later: a second, non-exportable signing key that the Host checks at every connection. A stolen record would then be useless elsewhere. This needs a protocol extension and is not planned for the first version.

| Case | Behavior |
| --- | --- |
| Site data deleted | The pairing is lost. The Host still lists the browser until someone removes it there |
| Safari | Deletes script storage after 7 days of use without a visit to the site. Pages on the Home Screen are exempt ([WebKit](https://webkit.org/tracking-prevention/), **[docs]**). The page asks for persistent storage and recommends the Home Screen on iPhone |
| Private window | Storage disappears with the window. Before connecting the page writes and reads a test record. If that fails, it stops before KE3 when KE2 shows the long-term purpose, and says so. The code stays valid. Private mode cannot be detected reliably, so the page mentions it |
| Several tabs | One tab per Host, by Web Lock. The second one offers 「在此标签页中打开」 and asks the first through `BroadcastChannel` to close its session |
| Unpair in the browser | The page asks the Host to remove its own token, then deletes the record. If the Host is unreachable, it deletes only the record and says that the Host still lists this browser |

A paired browser gets the desktop only: no terminal, files, clipboard, gamepad or Host updates. It can take over from a guest like the app. The page offers none of these, and a browser profile is easier to steal than the key of the app. `PairedClient` gets a `kind`, app or browser, and for a browser its existing flags stay off. **The Host takes the kind from `code_finish` and saves it in the same write as the pairing**, from phase 3 on. It refuses a `code_finish` without a known kind, so no new pairing exists without one. Nearby approval and old codes save "app", and entries from before this field count as "app". `Snapshot::withholds` must not report such a device as restricted by an old Host. The kind is a statement of the client. Whoever holds a long-term code could claim to be the app, which is what the code permits.

### 8.3 Unconfirmed records

For both purposes the page writes the record after KE2 and before KE3. At this point it has neither a token nor a Host name, because both arrive only with `code_result`. The record is marked as unconfirmed, contains `attempt` and the purpose, and **the name is absent, not guessed**: a name from elsewhere would not be verified.

- `code_result` adds token and Host name and removes the mark in one write.
- An unconfirmed record is not listed as a paired Host, and the page never connects with it by itself.
- Every attempt has its own record. An unconfirmed one stands next to earlier records of the same Host. When it is confirmed, it replaces the confirmed record of the same purpose, but it never deletes the unconfirmed record of another attempt (section 6.2). A failed attempt therefore damages neither a working pairing nor an earlier attempt that can still be retried.
- **After a reload** the page shows the normal form and above it 「上次连接未完成」 with two choices:
  - **重试上次连接** asks for the code of that connection, because the page does not store codes. It sends `retry: true` with the stored `attempt` and key to the stored public key and relay. If the code is wrong, the page says 「请输入上次使用的码，或用新码重新连接」 and keeps the record. On `retry_unknown` it says 「上次连接已无法恢复，请重新输入短号和码」.
  - **The normal form** always starts a new attempt with a fresh key, also for the same Host. It never reads the unconfirmed record. If the answer is `code_used`, the page points to **重试上次连接**.
- While the page is open and still has the code in memory, it may retry by itself after a lost connection, also only with `retry: true` and the same `attempt`.
- Only the record of this attempt is deleted: after 15 minutes, on `retry_unknown`, or when the Host refuses the client after KE3. A lost connection does not delete it. If it outlives a temporary visit, it is useless: the Host has forgotten the guest and answers `retry_unknown`.
- **The success of another attempt deletes no record.** Once a newer long-term pairing with the same Host is confirmed, the page no longer offers earlier unconfirmed long-term records of that Host. They end by themselves after 15 minutes. Temporary and long-term records do not affect each other.

## 9. Directory

### 9.1 Shape

One Worker `deskpane-directory` at `https://id.deskpane.app` with one Durable Object with SQLite for all numbers. One object makes numbers unique without coordination. **It is a separate Worker, not an addition to `deskpane-web`**, as decided by the owner:

- `deskpane.app` stays a set of files. Asset requests are free and unlimited **[docs]**. With a script in that Worker, every unknown address would start it and count.
- A new Durable Object class cannot be uploaded as a version, it needs a full deployment. No rollback can go back before it **[docs]**. That would break the present deployment and rollback of the page.
- A mistake in one does not affect the other, and the page token gets no more rights.

The page's `connect-src` gets `https://id.deskpane.app`. Self-hosted builds name their own with a new `--directory` option of `package-web.sh`.

### 9.2 Protocol

Phase 1 is merged (#85). These documents are binding, and this section does not repeat them:

- [directory.md](../../protocol/directory.md): number and check digit, signed record, requests, errors, lifetime and limits, with [test vectors](../../protocol/test-vectors/directory-v1.json).
- [directory-cloudflare-deploy.md](../directory-cloudflare-deploy.md): deployment, rollback, rate limit, monitoring and what was measured.

What matters for the rest of this design:

- The record is signed with the device key, and its prefix cannot be confused with what TLS 1.3 signs, which starts with 64 spaces. The Worker checks the signature before it calls the object.
- The number is not part of the record and of no error. Otherwise a lookup by key would reveal it, and someone who knew the old number would learn the new one (section 7.1). For the same reason a Host sends its saved number next to the record.
- `clock` and `conflict` both contain a suggested `time`. For an ordinary put, the Host waits one second and signs once more with the suggested time.
- **Change number sends at most one change per click.** The Host never automatically signs and resends a change. On rejection, including `clock` or `conflict`, the Host reports the failure and asks the user to click again after any required wait. If the answer is lost, the Host recovers the current number with a put.
- **Clients check the signature too.** For a paired Host this proves that the relay came from that Host. For a number it proves only that the record belongs to some key. The code proves the right one.
- For each key the object stores the record, the signed time against replays, its own time of the last report (`reported_ms`), which decides about expiry, and the changes with their day (`change_day`). The table `removed` keeps signed time and changes of removed keys for a while, so an old record cannot bring a removed Host back.

There is no name, IP address, code, device list or online state. The record contains its time, so anyone with the number can see that the Host was active at that time, at most about a week ago. Expired rows are removed by a daily alarm.

### 9.3 When a Host reports

- When the first code is created, unless the relay is turned off. If it fails, again after 10 seconds, then with doubled waits up to 10 minutes while a code is active.
- When the connected home relay has been a different one for 30 seconds, at most once a minute and 24 times a day.
- At once when the user turns the relay on again, if the Host has a number.
- Every 7 days plus a random part of a day. A Host that was off reports after it starts, if it is due.
- When a new code is created, if the saved report is not current. **The code is shown at once and does not wait for the answer.** Only number and link depend on it (section 7.6).

**Change number is not a report and is never repeated later.** If the directory refuses it with `limited`, it is cancelled: the number stays, the interface says so, and only a new click tries again. The Host keeps no waiting change. The refusal does not delay or change its ordinary reports, which follow their own schedule and their own `Retry-After`.

The Host watches `Endpoint::watch_addr` and `home_relay_status` **[source]**. It sends no heartbeat and nothing when it goes offline.

### 9.4 When a client asks

- When the user submits a number. The result is not asked for again when only the code was wrong.
- When a **paired** Host does not answer on a connection that the user started or that reconnects, at most once in 5 minutes per Host. The present reachability check in [`presence.rs`](../../client-gpui/src/transport/presence.rs) never asks, or it would become a heartbeat of the client.
- If the relay is new, the client dials once more with it. It saves the route only after Welcome, through `RouteRefresh`. The browser does the same with its record.

If the directory is down, paired devices connect as long as the relay is unchanged. Discovery and manual IP do not use it and work with the same code. Only connecting by number and link does not work, and both sides say so.

### 9.5 Limits and misuse

1. The Worker rejects wrong formats, check digits and signatures before it calls the object.
2. The one free WAF rate rule counts by IP over 10 seconds. On the free plan it can match only the path, not the hostname, so it applies to `/v1/` in the whole zone **[docs]**. The deployment guide has the values.
3. The object limits lookups and assigned numbers per address, with IPv6 by /64, and puts and changes per key. It keeps only an HMAC of the address with a random key in memory. A restart of the object resets the limits per address.
4. The daily limit for all together counts **only newly registered Hosts**. Changing a number does not count towards it. The values are in [directory.md](../../protocol/directory.md#lifetime-and-limits).
5. The Workers rate limit binding is not used. It counts separately for each location, is approximate, its documentation advises against IP addresses as keys, and it does not say whether the free plan includes it **[docs]**.
6. CORS allows `https://deskpane.app` and `http://127.0.0.1:8788`. Reading needs no preflight request.
7. Invocation logs are off. By default they would contain addresses and request headers **[docs]**.

**Someone can still use up the free daily requests on purpose.** Numbers and links would then fail until 00:00 UTC. Codes in the LAN, paired devices, the page, discovery and manual IP are not affected.

### 9.6 Free limits

Official values, read on 2026-12-28 ([Workers](https://developers.cloudflare.com/workers/platform/limits/), [Durable Objects](https://developers.cloudflare.com/durable-objects/platform/pricing/), [assets](https://developers.cloudflare.com/workers/static-assets/billing-and-limitations/)):

| Limit per day | Free | Estimate |
| --- | --- | --- |
| Worker requests, whole account | 100,000 | The first limit to be reached |
| Durable Object requests | 100,000 | One per valid Worker request |
| Durable Object duration | 13,000 GB-s | At most about 11,060 for one object that never sleeps (86,400 s × 128 MB) |
| Rows read | 5 million | 1 to 3 per request |
| Rows written | 100,000 | 1 for a repeated report, 3 for a new or changed number **[measured]** |
| Storage | 5 GB per account, plan for 1 GB per object | About 300 bytes per Host |
| CPU per request | 10 ms | About 1 ms locally **[measured]**, not verified on Cloudflare |

If a Host causes 1/7 renewal, 1 relay change, 0.5 number lookups and 0.2 lookups by key a day, that is about 1.85 requests. **The free plan would then carry roughly 50,000 Hosts.** The rates are assumptions. Usage notifications exist only for paid accounts, so the metrics are read once a week, and 50 % of the daily requests is the point to act. A second object would double the duration and exceed the free limit, so stay with one.

### 9.7 Deployment, failure and rollback

- The steps are in [directory-cloudflare-deploy.md](../directory-cloudflare-deploy.md). **The first deployment, the custom domain and every change of the Durable Object class are made by the owner by hand.** Automatic deployment stays off until the owner turns it on.
- Table changes only add things, so the previous version keeps working after a rollback. `MODE=readonly` stops reports without stopping lookups.
- If the data is lost, Hosts report again and ask for the number they have saved. The first valid request gets it. A stranger who takes a number that way still has no code.

## 10. Interface

Text comes from the shared catalog in English, Simplified and Traditional Chinese. No library names appear. The sketches use Simplified Chinese. Each side needs one action: create the code there, enter it here. The button is called **连接** everywhere, because the client learns the purpose only while connecting.

### 10.1 Client, 配对新主机

```text
┌─ 配对新主机 ─────────────────────────────────────────────┐
│                                                          │
│  [ 自动发现 ]  [■ 短号 ]  [ 手动 IP ]                    │
│                                                          │
│  短号   [ 482 913 053                             ]      │
│  码     [ K7Q-2MX                                 ]      │
│                                                          │
│  在主机的“本机被控”页面生成码。                          │
│                                                          │
│                                  [ 关闭 ]  [ 连接 ]      │
└──────────────────────────────────────────────────────────┘

┌─ 配对新主机 ─────────────────────────────────────────────┐
│                                                          │
│  [■ 自动发现 ]  [ 短号 ]  [ 手动 IP ]                    │
│                                                          │
│  ● 办公室电脑      3f9a…c21e                             │
│  ○ LIVING-ROOM     81b0…77fa                             │
│                                                          │
│  码     [ K7Q-2MX             ]  [ 连接 ]                │
│                                                          │
│  没有码？让主机上的人批准，批准后长期配对。              │
│                                  [ 请求批准 ]            │
│                                              [ 关闭 ]    │
└──────────────────────────────────────────────────────────┘

┌─ 配对新主机 ─────────────────────────────────────────────┐
│                                                          │
│  [ 自动发现 ]  [ 短号 ]  [■ 手动 IP ]                    │
│                                                          │
│  地址   [ 192.0.2.20             ]  端口 [ 39450 ]       │
│  码     [ K7Q-2MX                                 ]      │
│                                                          │
│                                  [ 关闭 ]  [ 连接 ]      │
└──────────────────────────────────────────────────────────┘
```

- One code field is shared by the three tabs and keeps its content when the user changes the tab.
- Pasting number and code together, or a temporary link, fills both fields.
- **请求批准** is disabled with a reason if the Host is not in the same physical network. If the Host has no review window, the answer says 「此主机不支持批准，请输入码」.
- After a **long-term** code: 「已连接，此主机已保存到“我的设备”」. The Host appears in the list.
- After a **temporary** code: 「临时连接，不会保存此主机。断开超过 5 分钟后需要新的码」.
- During the transition the number field also accepts old pairing info (section 11).

| Situation | Text |
| --- | --- |
| Check digit wrong | 短号有误，请检查 |
| Number unknown | 找不到此短号，请在主机上确认 |
| Wrong, expired, revoked or missing code | 码不正确、已过期或已撤销，请在主机上确认或重新生成 |
| Used code | 此码已被使用，请在主机上重新生成 |
| Too many exchanges | 主机正忙，请稍后重试 |
| Host does not answer | 主机没有响应，请确认它已开机、联网并开启“本机被控” |
| Address does not answer | 无法连接此地址，请检查地址、端口和防火墙 |
| Directory not reachable | 暂时无法查询短号。在同一局域网内可用自动发现或手动 IP，码不变 |
| Only TCP, long-term | 已配对。此网络只允许 TCP 连接，因此没有画面和声音，可使用终端和文件 |
| Only TCP, temporary | 此网络只允许 TCP 连接，无法显示画面。请改用短号，或允许 UDP 39450。此码仍有效 |
| Device limit reached | 主机的已配对设备已满，请先在主机上移除一台。此码仍有效 |
| Old Host, code entered | 此主机版本较旧，请先更新主机，或输入主机上显示的 6 位数字码 |
| Six digits, new Host | 这是给旧版客户端用的码，请在主机上重新生成 |

### 10.2 Host, 本机被控

One area for the code. First the purpose, then the code:

```text
┌─ 连接此电脑 ─────────────────────────────────────────────┐
│  短号   482 913 053                    [复制]  [···]     │  ··· 更换短号 / 停用短号
│  地址   192.0.2.20:39450               [复制]            │
│                                                          │
│  用途   (●) 临时使用   ( ) 长期配对                      │
│         连上后不限时长，断开超过 5 分钟需要新码。        │
│                                          [ 生成码 ]      │
└──────────────────────────────────────────────────────────┘

┌─ 连接此电脑 ─────────────────────────────────────────────┐
│  短号   482 913 053                    [复制]  [···]     │
│  地址   192.0.2.20:39450               [复制]            │
│                                                          │
│  临时使用                               剩余 9:41        │
│                                                          │
│            K7Q-2MX                                       │
│                                                          │
│  只能接入一个客户端。短号、自动发现、手动 IP 都可用。    │
│  [复制网址]  [复制短号和码]  [重新生成]  [撤销]          │
│                                                          │
│  ▸ 连接旧版客户端                                        │  旧版 6 位数字码（第 11 节）
└──────────────────────────────────────────────────────────┘

┌─ 临时访问 ───────────────────────────────────────────────┐
│  Chrome · Windows   使用中     1 小时 12 分     [断开]   │
│  Safari · iPhone    已断开，4:32 内可重连       [断开]   │
└──────────────────────────────────────────────────────────┘
┌─ 已配对设备 ─────────────────────────────────────────────┐
│  MacBook Pro        应用     正在控制           [移除]   │
│  Chrome · Windows   浏览器   81b0…77fa          [移除]   │
└──────────────────────────────────────────────────────────┘
```

- For **长期配对** the hint is 「只能配对一台设备，配对后可随时连接，直到移除」, and **复制网址** is missing.
- The last purpose is not remembered. **临时使用** is preselected because it grants less.
- If a code is unused, creating another one says 「上一个码将作废」 next to the button, without a question. The purpose of an existing code cannot be changed.
- As soon as a code is used, the area shows 「已被“Chrome · Windows”使用」 with the purpose, and **重新生成**. The other states are 「已过期」, 「已撤销」, 「错误次数过多，已作废」 and 「外网尝试过多，此码现在只能在局域网内使用」.
- The states of number and link are in section 7.6. The code area is never hidden because of them.
- While a guest has the desktop open, **长期配对** and the old code are disabled: 「请先断开临时访客」. If a guest connects while a long-term code is unused, the area shows 「有临时访客接入，长期配对码已作废」 (section 4.5).
- Removing asks once: 「移除“Chrome · Windows”？正在进行的连接会立即断开，之后需要新的码。」
- Linux keeps its choice about sound as a checkbox for temporary use: 「允许听到此电脑的声音」.
- With the Windows service, creating a code still needs an administrator, and ordinary users see only purpose and time left. The device menu, the tray and the console show the same states.
- The code and link are copied with the existing private clipboard format. `is_pairing_info` must recognize them, so that clipboard sync does not carry them.
- The console has one command, `code`, with `--long-term`, and `code-cancel`. Temporary is the default.

### 10.3 Browser

```text
┌─ DeskPane ───────────────────────────────────────────────┐
│  我的主机                                                │
│   办公室电脑                  [ 连接 ]  [ ··· ]          │  ··· 取消配对
│                                                          │
│  连接主机                                                │
│   短号  [ 482 913 053 ]                                  │
│   码    [ K7Q-2MX     ]                                  │
│   如果主机选择了长期配对，此浏览器会记住主机。           │
│   请勿在公用电脑上使用长期配对的码。                     │
│                                      [ 连接 ]            │
└──────────────────────────────────────────────────────────┘

After a long-term code:
┌──────────────────────────────────────────────────────────┐
│  已连接，此浏览器已记住“办公室电脑”。                    │
│  这是公用电脑？                      [ 取消配对 ]        │
└──────────────────────────────────────────────────────────┘

After 断开 in a temporary visit:
┌──────────────────────────────────────────────────────────┐
│  已断开“办公室电脑”                                      │
│  可在 4:32 内重新连接，之后需要新的码。                  │
│                   [ 结束访问 ]   [ 重新连接 ]            │
└──────────────────────────────────────────────────────────┘
```

A link opens the same page with both fields filled in. Without paired Hosts the first section is missing. The warning about shared computers appears **before** connecting, because the purpose is known only afterwards. **取消配对** right after the success is the way back.

### 10.4 Desktop in use, app and browser

```text
A paired device while a guest has the desktop:
┌──────────────────────────────────────────────────────────┐
│  临时访客“Chrome · Windows”正在使用此主机。              │
│  接管后，对方会断开。                                    │
│                                  [ 取消 ]  [ 接管 ]      │
└──────────────────────────────────────────────────────────┘

The guest after a takeover:
┌──────────────────────────────────────────────────────────┐
│  已配对设备接管了此主机。                                │
│  对方离开后，可在 4:32 内重新连接，之后需要新的码。      │
│                   [ 结束访问 ]   [ 重新连接 ]            │
└──────────────────────────────────────────────────────────┘
```

| Situation | Text |
| --- | --- |
| Paired device, automatic reconnect finds a guest | The first sketch. Nothing happens without a click |
| Takeover failed or came too late | 其他设备正在使用此主机，请稍后重试 |
| Guest clicks while the desktop is in use | 其他设备正在使用此主机。4:32 内可以再试 |
| The 5 minutes are over | 重新连接的时间已过，请向主机要一个新的码 |
| Paired device finds another paired device | 其他设备正在控制, as today |

### 10.5 Keeping new and old codes apart

The new code and the old six digits have the same length. These measures prevent confusion:

- In the new interface there is **one code for all three tabs**, so there is no wrong field for it.
- New codes always contain a letter and are shown as `K7Q-2MX`. Old codes contain only digits and are shown as `482 913`.
- The Host shows an old code only after **连接旧版客户端**, with the title 「旧版 6 位数字码」 and the note 「仅用于尚未更新的 DeskPane 客户端」. It replaces an unused new code, so there are never two codes on the screen.
- The client recognizes the kind from the characters and answers with a precise text (table in 10.1).
- A code typed into the number field is recognized by its letters: 「这是码，请填在下一栏」.

## 11. Compatibility

| | New Host | Old Host |
| --- | --- | --- |
| **New app** | Everything | Manual IP with the six digits of the Host. Discovery with **请求批准**. Old pairing info pasted into the number field |
| **Old app** | Saved pairings, nearby approval. New pairing with manual IP or old pairing info, if the Host offers an old code | As today |
| **New page** | Both purposes and links | Pasted session keys (`deskpanekey…`) |
| **Old page copy** | None. Load a new one | As today |

**Paired devices keep working without any action.** File formats, tokens, keys and the normal ALPNs stay the same. The new Host fields have defaults. An old version drops them when it saves, which loses the short number until the next report returns it.

**The old six-digit code** exists only for mixed versions:

- **A new Host offers it** only after **连接旧版客户端 → 生成旧版码**. It lasts 5 minutes, allows 5 attempts and always pairs for the long term, as today. It takes the place of the one unused code: creating one kind voids the other. It works over TLS and, for pasted old pairing info, over QUIC, but only while it is active. At all other times the Host refuses six digits.
- **Until phases 7 and 8 are both in**, the present **Create pairing code** counts as this choice, and a new client accepts six digits for a new Host too, over TLS and QUIC as today. So every version in between can pair, also with TCP only. The last of the two phases to land removes this exception. The rules below apply from then on.
- **A new client uses it** only for a Host that does not know the new messages, and only if the user typed six digits. The client first tries the new way. It never sends a code with a letter in the old way, even if someone in the network pretends to be an old Host. Only for old Hosts does manual IP show the optional fingerprint field, because there the old weakness remains.
- With an old Host found by discovery, the client does not accept six digits, because the announced key would be unverified. Nearby approval compares digits and is safe.
- **Removal:** two more stable releases and at least 90 days after the first release that contains phases 1 to 8. Phase 9 then removes the six digits, Tickets in the dialog, old pairing info and session keys at both ends. An app that is older then can still use saved pairings and nearby approval, and has to be updated for a new pairing with a code.

Other points:

- Hosts predating browser pairing ignore the separate browser records. A configuration save in an old version can drop those records, requiring another pairing after upgrading. A browser never becomes a full-access app through a rollback.
- The service pipe rejects unknown fields, so new data goes only into answers to new requests, as `temporary` does today. Old requests stay for old trays.
- **Relay turned off** (`relay_url: "off"`): no report, no link, and the number is shown as unavailable. Without reports the periods in section 3 run on: an existing number is reserved for 365 days after the last report, **not without limit**. For up to 180 days others can still look it up, but the Host does not answer. When the relay is turned on again, the Host reports at once and section 3 decides whether it keeps the number. Codes work in the LAN all the time. **Own relay:** codes work in the app, but the published page cannot contact that relay.
- **QUIC turned off** (`enabled: false` in `iroh.json`): `location` contains no key, and the client uses the TLS fallback of section 7.3 at once, without waiting for QUIC. Only long-term pairing is possible.
- The Swift client in `client-macos/` has its own dialog with Ticket and six digits. It is not changed. It needs an old code from the Host and loses new pairings with phase 9.

## 12. Phases

Each phase is one pull request that can be merged alone. No phase shows a feature before the other side supports it.

| # | Content | Main files | Done when |
| --- | --- | --- | --- |
| 1 | **Directory.** Worker, object, signature check, limits, deployment guide | `deploy/directory/`, new workflow, `docs/` | Local tests cover collisions, replay, clock errors, expiry, change, limits and CORS. CPU stays under 10 ms. The owner makes the first deployment |
| 2 | **Codes and key exchange.** Number, code, OPAQUE wrapper with purpose in the context, `device` signature, messages, documentation of the protocol | New crate `deskpane-code`, `deskpane-protocol`, `protocol/schema.md` | Tests for wrong code, wrong key, wrong connection, changed purpose and swapped messages. Builds for all platforms and WebAssembly in CI, size recorded |
| 3 | **Host.** One code record, new ALPN, `locate`, divided attempts, guests, takeover, no long-term codes while a guest has the desktop, code and approval side by side, reports, console commands. No new interface | `iroh_server.rs`, `server.rs`, `session.rs`, `temporary.rs`, `pairing.rs`, `policy.rs`, `config.rs`, `cli.rs`, `README.md` | The cases for phase 3 in 12.2 pass with a test client, against a local directory, and those for the LAN without any directory |
| 4 | **App.** Three tabs with one code, both purposes, temporary key in memory, takeover, lookup for paired Hosts with a new relay | `main_window.rs`, `main_window/pairing.rs`, `transport/`, `controller.rs`, catalog | Every way works with a console Host for both purposes. Nothing of a temporary visit remains on disk. No lookup from `presence.rs`. The cases for phase 4 in 12.2 |
| 5 | **Browser, temporary.** Link, both fields, `sessionStorage`, tab lock, session keys still accepted. Stops before KE3 for long-term codes | `client-web/`, `package-web.sh`, `docs/web-client.md` | Reload continues the visit, a duplicated tab does not. The link leaves the address before the page's code starts any request, also with an empty cache (section 7.4). A page that only loads uses up nothing. The cases for phase 5 in 12.2 |
| 6 | **Browser, long-term.** IndexedDB, list, unpairing, access kind instead of `guest`, takeover | `client-web/`, `session.rs`, `policy.rs`, `local/` | WebRTC works for paired browsers. Terminal, files and updates are refused. Removing it on the Host ends the session at once. The cases for phase 6 in 12.2 |
| 7 | **Host interface.** One code area, purpose, countdown, link, guests, devices, old code, tray, elevation | `local_host.rs`, `local/`, `winsvc/`, catalog, `docs/pairing.md` | All states of 7.6 and 10.2 on Windows, Linux and macOS in three languages. Old trays work with the new service. The cases for phase 7 in 12.2 |
| 8 | **Only TCP.** The exchange over TLS for long-term pairing | `server.rs`, `session.rs`, `transport/tls.rs`, `deskpane-code` | **New** pairings of two updated sides work with UDP blocked and, as a separate test, with QUIC turned off on the Host. The certificate is saved. Reconnecting an existing pair is tested separately. Temporary codes are refused and stay valid. Retries after a restart follow the order in section 7.3 |
| 9 | **Removal** of the six digits, Tickets in the interface and session keys | As above | No earlier than section 11 says, and after phase 8 |

1 and 2 are independent. 3 needs both, and #80 and #81. 4 and 5 need 3 and can run in parallel. 6 needs 5. 7 needs 4 to 6. 8 needs 4 and can run in parallel with 5 to 7. 9 needs 7 and 8.

**The first release of short numbers needs phases 1 to 8.** Without phase 8, two updated sides could not pair on a network that allows only TCP, or with QUIC turned off. Today the six digits make this possible.

### 12.1 Tests that decide

With a controlled clock, unless noted.

Codes and purposes:

- Two clients with the right code at the same moment, repeated, also one over QUIC in the LAN and one through the relay: exactly one succeeds, the other gets `code_used`.
- The answer to `code_finish` is dropped: a retry with the same `attempt`, key and code gets the same token, before and after a newer code is created. Another key with the used code gets `code_used` before that, and afterwards the general answer for wrong codes.
- For a temporary code, a client that claims the long-term purpose, sends `device`, changes KE2 or repeats messages from another exchange never appears in the saved list. A changed purpose in the context makes the check of KE2 fail.
- The key is in its final place before KE3 leaves the client, for all four rows in 6.2. The app writes nothing to disk for a temporary code.
- Reload after KE3 and before `code_result`, for `sessionStorage` and IndexedDB, with a client that never knew a Host name: the record is read without error, has no name and no token, is not listed and does not connect by itself. **重试上次连接** with the same code keeps the key and gives the same token if the Host had accepted, and then the record has the verified name. If the Host had not accepted, the answer is `retry_unknown`, nothing starts by itself, and the next attempt has a fresh key.
- **A new code while a record is unconfirmed**, for the same Host, once from temporary to long-term and once from long-term to temporary, with the first attempt accepted and not accepted by the Host: the new attempt has a fresh key, a new `attempt` and `retry: false`, and gets only the purpose of the new code. The old key never appears in the new role on either side. The same with two codes of the same purpose.
- A retry with the new code instead of the old one fails and does not use up the new code. A changed client that retries a foreign `attempt` with its own key, uses a kept `attempt` for a new request, or starts a new attempt with the key of a guest or a paired device, is refused.
- Answers for "no code", "wrong code" and both purposes are equal in form and length.
- A new code of either purpose voids the unused one and leaves clients connected.
- Saving fails: the code works again. Hanging up after KE2 counts.
- **A guest connects while a long-term pairing is being saved**, with the write held up. If the write fails, the code is VOID, a second client with the right code is refused, and no order of events makes it active again. If it succeeds, the pairing is valid, also after a restart. The same for replacing, expiry and used up attempts. A temporary code in CLAIMING is not affected by a connecting guest.
- **The user revokes the code while the pairing is being saved**, with the write held up, once with a successful and once with a failed write. In both cases the client gets no token, the code is VOID, and after the revocation is reported as done and the Host restarted there is no usable pairing. If the removal itself fails at first, the device is locked out and the revocation is not reported as done until a retry succeeds. The same for turning off access, then restarting and turning it on again.
- A million generated codes: each has a letter, none has I, L, O or U.

Ways to connect:

- Attempts over all ways add up: 10 end the code. After 5 from outside, the sixth from outside is refused and the LAN succeeds.
- Discovery in the LAN without internet and with an **empty** `entry` succeeds with the right code. A wrong code there counts as a LAN attempt.
- From outside, a **new attempt** with an empty `entry`, an old number and a used or expired `pass` are refused before KE2, and **the number of attempts does not change**. After **Change number**, a client with the old number uses up nothing.
- **Retry through the relay after Change number**, without `entry` and with an old one, while a new unused code exists: with a kept record, the right old code returns the same token. A wrong code takes one of the 5 attempts of the record, and after the fifth the answer is `retry_unknown`. Without a kept record it is `retry_unknown` before KE2. In all these cases the attempts of the new code, inside and outside, are the same as immediately before the retry. After `retry_unknown`, a new attempt with the old number is refused and one with the current number succeeds.
- **The app is restarted between KE3 and `code_result` of a long-term pairing with Host B, while Host A is paired.** Once B had accepted: the retry with the device key returns the token, and the pending entry becomes the pairing. Once B had not: `retry_unknown` deletes only the pending entry, and all counters of B are the same as immediately before the retry. In both cases `client_iroh.key` is unchanged byte for byte, and Host A reconnects without a code. The same if B refuses, if the entry expires, and if B was already paired before.
- **Two pairings in a row of the same app with the same Host**, then a restart of the app, as two separate cases. In both, `client_iroh.key` stays the same, and the counters of the unused code and of the other record have the same values after the retry as **immediately before the retry**. The values from before the second pairing are not the baseline, because its incomplete exchange may already have used an attempt:
  - *The second `code_finish` never arrives.* The retry of the second gets `retry_unknown` and deletes only its own entry. The pairing from the first attempt still connects. If the first result was lost as well, a retry of the first with its own code returns its token.
  - *The second `code_finish` is accepted and the reply is lost.* The retry of the second returns the second token, and it connects. A retry of the first gets `retry_unknown`. If saving the second failed instead, the first token stays valid.
- With the outside places full, a LAN client is served at once.
- Directory and relay unreachable, and relay turned off: the code appears, discovery and manual IP work with both purposes. No request leaves the LAN with the relay turned off.
- A false Host in the LAN with its own key and certificate, for discovery and `location`: the client fails and sends neither KE3 nor the code.
- A Host returns after 179, 181, 364 and 366 days without a report, with its old number free and taken: number and lookup as in section 3 (phase 1 with a controlled clock, the message in phase 7).
- **Change number** is refused with `limited`: the number stays, no change is sent afterwards, also not after a restart or the next day, and the ordinary reports go on as planned.
- Nearby approval succeeds while a code is unused, and the code is still valid afterwards.
- Only TCP: a new long-term pairing with UDP blocked and another with QUIC turned off, then reconnecting an existing pair in both situations. Port 39450 taken by another program: the reported port is used.
- **Only TCP, restart of the app during a long-term pairing.** Each case with another paired Host, whose pairing and `client_iroh.key` must stay as they were. Counters are compared with the values immediately before the retry:
  - *Missing finish:* `code_finish` never arrives. The retry gets `retry_unknown` before KE2, no counter changes, and only the pending entry is deleted. An earlier pairing with this Host still connects.
  - *Missing reply:* the Host has saved the pairing, but `code_result` is lost. The retry gets KE2 without any proof of the device. The Host sends the stored token only after KE3 and signature are checked, and the pairing then connects over TLS. Afterwards the counter of the record is unchanged. If the client stops after KE2, exactly one attempt of the record is used.
  - *Wrong device:* right `attempt` and code, but the signature is missing, comes from another device key or is copied from another connection. The answer is `retry_unknown` without token or Host name, one attempt of the record is used, and nothing else changes. The right device can still retry. After the fifth failure the answer comes before KE2.
  - *Save still pending:* the write is held up after the code was claimed, the app is restarted and retries before the write continues. Until then it gets no answer and never `retry_unknown`. **The write succeeds:** the same retry continues and returns the stored token. **The write fails:** it gets `retry_unknown`, only the pending entry is deleted, and an earlier pairing with this Host still connects. If the app gives up while waiting, its entry stays, and a later retry gets the result. No unrelated counter changes. The same over QUIC in phase 3.
  - *Finish still on its way:* `code_finish` is held back and arrives after the retry. The retry gets `retry_unknown`, and the late message saves nothing. The same over QUIC in phase 3.
- Over TLS, a new attempt with the right code and a wrong signature is refused. The code stays valid and one attempt is used.
- Opening a temporary link with an empty cache and a delayed `link.js`: until the fragment is removed, only the page and static files of the same origin are requested, and no request contains number, code or referrer. WebAssembly, directory, relay and WebRTC come later. If `link.js` cannot be loaded, the fragment is removed and none of them is requested.
- Mixed versions as in section 11. A new client never sends a code with a letter to an old or pretended old Host.

Guests and control:

- Admission at 9:59 and 10:01. Reconnect after 4:59 and 5:01, repeated over several hours, with the timer cleared each time.
- Sleep during a visit and while disconnected, clock moved in both directions.
- Takeover while the guest holds a key, a mouse button or drags: they are released before the first input of the paired device. Later input of the guest has no effect, over QUIC and WebRTC. A running terminal and file transfer continue.
- After a takeover the guest is still registered. It returns after 4:59 with a click and has normal control, and is refused after 5:01. An automatic reconnect is refused, also if the reason for the end was lost.
- A guest that reconnects 100 times in a row, during a takeover and while the paired device has the desktop, never gets in, and its 5 minutes do not start again. A single click of the paired device is enough against such a guest.
- The paired device loses its network for 3, 8 and 20 seconds, with and without a guest that clicks meanwhile. Its automatic reconnects never contain `take_over`.
- `take_over` from a guest, and from a paired device against another one, has no effect.
- Every other race of 5.4. A failed takeover leaves neither a reservation nor an occupied place.
- Each row of section 5.1, with a guest in both states, WebRTC and a terminal of a paired app.
- The Host ends a guest by force, or a takeover does, while the cleanup is held up: the desktop stays in use, and long-term and old codes are refused until the cleanup is done. After a takeover the 5 minutes count from the end of the connection.
- While a guest has the desktop, the Host creates no long-term and no old code, through interface, tray, console and pipe. When a guest connects or reconnects, an unused one is void before the first picture. Both orders of creating and connecting at the same moment, repeated.

General:

- **Never anywhere:** codes, KE messages and `pass` do not appear in logs, state files, browser storage, page addresses after loading, or requests to the directory. Tokens and private keys do not appear in logs, addresses or those requests.
- **Temporary material is not saved:** after a visit, and after a restart of either side during a visit, the state files of the Host and the files of the app contain no key, token or entry of the guest. The browser has them only in the `sessionStorage` of the tab, and nothing in IndexedDB.
- **Kind of client:** a pairing as app and one as browser are saved with their kind in the first write and keep it after a restart of the Host and after a retry. A `code_finish` without a known kind saves nothing.
- **Pairings are saved and work:** a paired app and a paired browser reconnect without a code after both sides were restarted. Their tokens and keys are only in the intended places: state file of the Host, pairing file and `client_iroh.key` of the app, IndexedDB of the browser.
- On real devices: Windows Host with app and Chrome in different networks, Safari on iPhone with a tab in the background, directory switched off, a network without internet.

### 12.2 Which phase runs which test

A phase is done when its own cases pass. It does not wait for clients that are built later. Later phases repeat the cases with the real client.

| Phase | Cases of 12.1 that it must pass |
| --- | --- |
| 1 | Expiry and return of numbers |
| 2 | Generated codes, equal answers, changed purpose and messages from another exchange, on the level of the library |
| 3 | **Host only, with a test client that speaks the protocol over QUIC:** simultaneous clients, lost answer, `retry` also through the relay after a changed number, two attempts with the same device key, retries while the first request is still being saved or its finish is on its way, a new code after an unconfirmed attempt, `code_used`, all state changes including failed saves, a guest connecting and the user revoking during a save with both outcomes, one unused code, attempts and `entry`, LAN without directory and relay, `location` and another port, nearby approval next to a code, times and sleep, takeover and all races of 5.4 with input over QUIC, no long-term codes through console and pipe, section 5.1, a forced end with a delayed cleanup, **Change number** with `limited`, kind of client, restart of the Host, logs and state files |
| 4 | App: place of the key for both purposes, restart during a long-term pairing with the device key and other pairings untouched, also with two attempts at the same Host, false Host in the LAN, old Hosts, a click for takeover, short loss of network, terminal and file transfer during a takeover, restart of a paired app, nothing left of a temporary visit |
| 5 | Browser: place of the temporary key, reload and retry of an unconfirmed record in `sessionStorage`, a new code of the same purpose next to it, link with an empty cache, takeover from a guest with WebRTC, no automatic return after it, address and requests |
| 6 | Browser: place of the long-term key, reload and retry of an unconfirmed record in IndexedDB, a new code with a change of purpose in both directions, takeover by a paired browser, restart of a paired browser |
| 7 | Interface and tray: every state, no long-term and no old code while a guest has the desktop, message for a changed number |
| 8 | Only TCP: new pairing, reconnecting, and a restart with a missing finish, a missing reply, a wrong device, a save still pending and a late finish |
| First release | All cases together, mixed versions and the real devices |

## 13. Remaining risks

| Risk | Assessment |
| --- | --- |
| Temporary visits without a time limit | Accepted by the owner, see 4.4 |
| The guest gets the desktop when a paired device loses its connection | The paired device takes it back with one click. A grace period would keep the desktop occupied after every lost connection |
| A guest gets at a long-term code | Not while it has the desktop, see 4.5. No protection against a guest who installs something |
| A stranger with the number uses up the outside attempts or the free daily requests | Costs availability outside, not access. The LAN keeps 5 attempts and approval. Change the number |
| Someone in the LAN uses up all attempts | Approval by one click, or a new code. A console Host has only the latter |
| 30 bits are less than the 35 of the first draft | Enough, because guessing is only possible online and ends after 10 attempts |
| Hosts become reachable for strangers who know the number | They reach the key exchange and the existing refusal of unknown devices. Both need limits and tests, because this code used to be reachable only with a Ticket |
| `opaque-ke` was not audited in its present version | Small, separate wrapper, fixed version, dependency alerts. A review before the first release is advisable. It should include the purpose in the context |
| Whoever controls `deskpane.app` can read codes and browser keys | True today as well, but a stored pairing makes it worse. The desktop app does not have this risk |
| Malicious browser extensions, a copied browser profile | Desktop access until removed on the Host |
| Cloudflare sees IP addresses with numbers and keys | Not stored by us. Described in the user documentation |
| The directory is one object in one region | Slower for distant users. Only for the first connection and a changed relay |

Assumptions to verify early: the size and WebAssembly build of `opaque-ke` and the check of KE2 with a copied state (phase 2). What phase 1 has checked and what still needs the real service is listed in [directory-cloudflare-deploy.md](../directory-cloudflare-deploy.md#what-was-checked).

## 14. Decisions for the owner

None are open. The owner has approved this design. The last two decisions are in requirements 10 to 12: one desktop connection at a time, with takeover from a guest by a click, and no long-term codes while a guest has the desktop.

## Appendix A. If shared viewing is wanted later

Not planned, not part of any phase and not needed by anything above. This keeps what was found in the code, all **[source]** unless noted.

**What stands in the way of two desktop sessions:**

- **Windows capture.** Every stream opens its own duplication of the display ([`dxgi.rs:831`](../../host/crates/deskpane-media-win/src/capture/dxgi.rs#L831)). Windows refuses a second one of the same display in one process ([docs](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutput1-duplicateoutput), **[docs]**).
- **Linux.** The helper has one video and one audio route, and a second stream replaces the first ([`linux/mod.rs:876`](../../host/crates/deskpane-host/src/linux/mod.rs#L876)). Encoding is done in software.
- **Input.** The client itself says whether it is active ([`session.rs:3134`](../../host/crates/deskpane-host/src/session.rs#L3134)). The Host would need an owner of control.
- **Resources of the whole Host.** The end of any session clears file and image offers and the clipboard ([`session.rs:2146`](../../host/crates/deskpane-host/src/session.rs#L2146)), and every new session takes the gamepad ([`session.rs:2321`](../../host/crates/deskpane-host/src/session.rs#L2321)).
- **Encoder failures** put the encoder type on hold for the whole process ([`policy.rs:1329`](../../host/crates/deskpane-media-win/src/encode/policy.rs#L1329)).
- **WebRTC** in #80 stops when the client is not in control.

**Direction:** one shared capture and one encoding per client. The capture already keeps only the newest picture for its reader ([`capture_worker.rs:136`](../../host/crates/deskpane-media-win/src/pipeline/capture_worker.rs#L136)). A shared encoding would force codec, size and bitrate of the weaker client on both, and repairs for one receiver would disturb the other. The second encoding costs graphics or processor time and upload, which was not measured.
