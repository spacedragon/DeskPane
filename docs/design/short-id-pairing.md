# Short numbers and one-time codes for pairing and temporary visits

Status: proposal, not implemented. Written on 2026-12-28 against `main` at `0f0ae9b`, [#80](https://github.com/spacedragon/DeskPane/pull/80) at `0d9b09b` and [#81](https://github.com/spacedragon/DeskPane/pull/81) at `48875dc`. Line numbers refer to `main`.

A Host creates a six-character **one-time code**. Whoever enters it first is let in, and the code is used up. The Host decides when it creates the code what this grants: a **temporary visit** or a **long-term pairing**. The code works in three places: together with the nine-digit **short number**, for a Host found by **automatic discovery**, and with a **manual IP** address. This replaces the long connection code (Ticket), the six-digit pairing code and the session key of the browser.

Labels used below: **[source]** was read in this repository or in the source of the named dependency, **[docs]** was read in official documentation, **[inferred]** follows from those but was not tested. Nothing was compiled or run for this document.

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
10. **At most one client controls a desktop.** A client that opens a desktop while someone controls it watches first and takes over only by clicking. When the controller leaves or loses its connection, control is free at once, and those watching keep watching until they click.
11. A paired app or browser can take over from a temporary guest. The guest is not disconnected. It keeps picture and sound, loses keyboard and mouse at once and is told so. It keeps its right to reconnect, but comes back watching. A guest cannot take over from a paired device. It can take control when nobody has it.
12. The directory is a separate Worker at `id.deskpane.app`. The owner makes the first deployment.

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
- **Only one desktop session is possible.** Section 5.4 lists what depends on it.
- **Host timers do not count sleep on every system.** Rust's `Instant` pauses during sleep on macOS and Linux. [`lan.rs`](../../host/crates/deskpane-iroh/src/lan.rs) already compares wall time for that reason, `temporary.rs` does not.
- **Browser documentation is ahead of the code.** [web-client.md](../web-client.md) says that a second tab offers to take over. No such code exists in `client-web/web/js`.
- **iroh has its own address lookup**, but DeskPane does not use it (`presets::Minimal`). It could replace "public key to relay", yet it republishes every 5 minutes, which is a heartbeat to a third party, and it cannot map short numbers. This proposal does not use it.

### 2.3 Open pull requests

- **#80** (WebRTC on the LAN) must land first. It makes a temporary identity and a pairing mutually exclusive in `temporary.rs` and `policy.rs`, which this design needs. It also enables WebRTC only for `guest` sessions. **A paired browser is not a guest, so without a change it would lose WebRTC and be treated as a full device**, including Host updates. Phase 6 replaces that Boolean by an access kind. #80 also stops WebRTC as soon as the client is not in control, so watching needs a change (phase 9).
- **#81** (full ICE) is stacked on #80 and touches the same negotiation. Its connection details show the text `iroh · …` (`viewer.js`), which breaks the rule against library names in the interface. Its STUN requests are independent of the directory.
- Both PRs change `link.rs`, `transport.js`, `viewer.js`, `session.rs`, `temporary.rs` (#80), `messages.rs` and `web-client.md`. Phases 1 and 2 do not touch these files and can start now. Phase 3 and later should start from `main` after both PRs.
- **#83** changes the deployment workflow and verification. Phase 1 adds a separate workflow and does not conflict, but should copy its retry rules.

## 3. Short number

| Question | Decision |
| --- | --- |
| Format | Nine digits, shown as `482 913 057`. The first is 1 to 9 and the last is a Damm check digit. That leaves 90 million numbers. Spaces and hyphens are ignored |
| Why a check digit | It catches every single wrong digit and every swap of neighbors, so a typing error does not reach another Host or cost a request |
| Allocation | The directory draws a random number. A unique constraint and a retry handle collisions. The number is never derived from the key |
| When | The first time the user creates a code, in the background. The code does not wait for it. Until then the Host contacts no directory. Updating DeskPane registers nobody |
| Fixed | Yes, bound to the public key in `host_iroh.key`. Registering again returns the same number |
| Replace | **Change number** (更换短号), at most 3 times a day. An unused code stays valid, and the Host accepts it through the relay only with the new number (section 7.1). Paired devices are not affected, because they know the public key |
| Expiry | Not resolvable after 180 days without renewal. The same key gets the same number back for another 185 days. After 365 days the number may be assigned again |
| Changed or removed numbers | Blocked for 365 days |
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
       10 minutes      │  │ saving failed, still in time        │       │ saved or
       revoked         │  └─────────────────────────────────────┘       │ admitted
       10 failures     ▼                                                ▼
       replaced      VOID                                          USED(key, result)
       access off                                      kept until the 10 minutes are over
```

- The purpose, and on Linux the choice about sound, are fixed at creation and part of the record. No message can change them.
- **Only a verified and admitted client uses up a code.** Opening the link, a preview, looking up the number and a wrong code do not. A wrong code counts as a failed attempt.
- **The change to CLAIMING happens under the state lock of the Host**, like today's redemption, for all ways to connect. If two clients submit the right code together, one wins, even if one uses the LAN and the other the internet. The other waits for the outcome and gets `code_used`: 「此码已被使用」. If saving failed, the code is active again and the other client may take it.
- **`code_used` goes only to a client that proved the code.** Everyone else gets one answer for wrong, expired, revoked and missing codes, so a stranger cannot learn whether a code exists. This precise answer is available until the Host creates the next code or the 10 minutes end.
- **A full device list does not use up the code**, as today ([`pairing.rs:62`](../../host/crates/deskpane-host/src/pairing.rs#L62)). Neither does a client that cannot use the purpose (section 7.3). The client learns the reason after the proof.
- **Lost confirmation.** If the client that used the code runs the exchange again, the Host repeats the same result with the same token. It recognizes the client by its proven key and uses the kept record, even if there is a newer code by then. For a pairing this lasts until the 10 minutes end, but at least 5 minutes after success. For a guest it lasts as long as the guest may reconnect. The client must therefore keep its key before it sends the final proof. If the Host restarts at exactly this moment, a new code is needed.
- A pairing whose confirmation never arrives appears in the device list of the Host and can be removed there.

### 4.3 A guest and the 5 minutes

After success the Host stores the client's EndpointId, a random token, a name, the audio choice of the code and whether the guest may only watch. The code plays no further role. Several guests can exist if the user created several codes (limit 4). **A new code does not affect clients that are already connected**, unlike today, where redeeming a new key ends the earlier session.

```text
              Hello, control is free        a paired device takes over
  admitted ─────────► CONTROLLING ────────────────────────► WATCHING
                       ▲       │  ◄────────────────────────  ▲     │
                       │       │   clicks 接管, control free │     │
     Hello, nobody else│       │ connection            Hello │     │ connection
     had control since │       ▼ ended                       │     ▼ ended
                      AWAY, may control              AWAY, may only watch
                               │                                   │
                               │ > 5 minutes           > 5 minutes │
                               └──────────────► GONE ◄─────────────┘

  To GONE from every state: disconnected or revoked by the Host, access off, restart
```

- Both AWAY states are the same 5 minutes. The difference is the remembered role: whoever was taken over comes back watching, and so does a guest if someone else had control while it was away.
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
- **A guest that was taken over still sees and hears everything** the paired user does on that desktop.

Measures without a limit: the Host shows every guest with its name, role, duration and **Disconnect** (断开). The tray and the banner show a running visit as today. A paired client that controls the desktop sees 「1 位访客正在观看」 all the time. Turning off remote access and restarting the Host end all guests. The text next to the code says that the visit lasts until it is ended.

### 4.5 Temporary never becomes permanent

- **The Host reads the purpose only from its own record.** No message of the client contains a purpose, so there is nothing to forge. The temporary branch leads to a function that cannot save a device.
- A client that treats a temporary result as a pairing gains nothing. Its key is on no saved list, and its token ends with the guest.
- A guest's key cannot pair, and a paired key cannot become a guest. #80 already contains both checks.
- Guests are stored in a field that is never saved ([`config.rs:67`](../../host/crates/deskpane-host/src/config.rs#L67)).
- Pairing after a visit needs a new code with the long-term purpose and a new key.
- Guests have no terminal, files, clipboard, gamepad, virtual display or Host updates.

**One gap remains outside the protocol.** A guest sees the screen of the Host. It could read a long-term code that someone creates there, or create one itself while it controls the desktop. Nearby approval already refuses every request while a desktop session is open ([`session.rs:1574`](../../host/crates/deskpane-host/src/session.rs#L1574)), but creating a code has no such check today **[source]**. Proposal: as long as a guest has the desktop open, the Host creates no long-term codes and voids an unused one when the guest connects. The user has to disconnect the guest first. This is a barrier against a careless moment, not against a guest who controls the computer and installs something else. It is the second question in section 14.

## 5. Ending access, control and takeover

### 5.1 Ending access

| Action | Effect | Session in progress |
| --- | --- | --- |
| Revoke the unused code | Invalid at once, for all ways to connect. A client that is still being verified is refused | None |
| Revoke while a pairing is being saved | The pending pairing is withdrawn. The existing withdrawal mechanism already covers this race | None |
| Create another code, whatever its purpose | The unused code becomes invalid | Not affected |
| Remove a paired device or browser | Token removed from memory at once and then from disk | All its desktops, terminals and transfers end at once |
| Host disconnects a guest, or revokes its used code | The guest loses its right to reconnect at once | Ends at once, whether controlling or watching |
| A paired device takes over from a guest | The guest keeps its right to reconnect, but only to watch | **Continues without input** |
| Turn off remote access | The code and all guests end. Pairings stay but cannot connect | All end |
| Restart the Host | The code and all guests end. Pairings stay | All end, paired devices can return |

- If saving a removal fails, the device stays locked out and the Host retries, as today.
- Removing a device works while remote access is off, as today.
- A removed browser gets `deskpane:invalid_token` when it connects. It has verified the public key of the Host by then, so it can say 「此主机已取消配对」 and offer to delete the entry.

### 5.2 Who has control

These rules follow [ADR 0001](../adr/0001-concurrent-host-sessions.md). Guests add the last three rows. The ADR should be extended with them when phase 9 is built.

| Situation | Result |
| --- | --- |
| A client opens the desktop, control is free | It gets control |
| Several open it at the same moment | One gets control, the others watch |
| A client opens the desktop while someone has control | It watches and sees **接管** |
| A paired client clicks **接管** | It gets control. The former controller watches |
| The controller leaves, switches to view only or loses its connection | Control is free as soon as the Host notices. Held keys and buttons are released. Those watching keep watching and can click **接管** |
| The former controller reconnects by itself | It gets control back if control is free, unless it had been taken over. For a guest, also unless anyone else had control meanwhile |
| A guest is watching, a paired device has control | **接管** is not offered. The Host refuses a request anyway |
| A guest is watching, control is free | The guest can click **接管** |
| A guest that was taken over reconnects | It watches, even if control is free, until it clicks **接管** |

**A takeover is always a click.** Automatic reconnects never contain the request. This applies to the app and to paired browsers alike.

### 5.3 Protocol and races

The new capability is `shared_desktop`. Hello also says whether the user opened the desktop or whether this is a reconnect of a client that was controlling or watching.

- Host to client: `desktop_control { role, holder: none, guest or device, can_take, revision }`, after Welcome and at every change. A guest does not learn the name of a paired device.
- Client to Host: `take_control { revision }`, only after a click. `revision` is the state the user saw.

The Host keeps **one owner per desktop**: the session and a number that grows with every change. Takeover runs under one lock in the order of the ADR: mark the old owner as watching, release its keys, buttons and gamepad, then enter the new owner, then inform both. Every input is checked against owner and number under the same lock, also input that arrives through WebRTC. If releasing fails, input stays off and an error is shown.

| Race | Result |
| --- | --- |
| Two paired devices click together | The first wins. The second has an old `revision`, sees the new holder and can click again |
| The guest leaves just before the click arrives | Control is free, and the click takes it |
| Another client got control just before | Old `revision`: refused, the new state is shown |
| Input of the old controller arrives late | Dropped, because its number is old. It does not become valid if it gets control again |
| The new controller is removed, or access is turned off, during takeover | The pairing is checked again under the state lock. Control stays free. The guest keeps watching |
| The guest reconnects during takeover | It comes back watching. The role is stored with the guest, not with the connection |
| An old session ends late | It clears only its own entry. Today the cleanup clears the slot of whoever is in it ([`session.rs:2158`](../../host/crates/deskpane-host/src/session.rs#L2158)), which is safe only because nobody else can enter before |

A client without the capability cannot watch and gets "in use" as today. If such a client is taken over, the Host stops its input and sends the existing `control_state` with `active: false` ([`session.rs:3807`](../../host/crates/deskpane-host/src/session.rs#L3807)). It then looks like a pause by the Host.

### 5.4 What assumes a single session today

All rows **[source]** unless noted.

| Area | Today | Needed |
| --- | --- | --- |
| Admission | One ID and one `DesktopSession` for the Host ([`session.rs:2095`](../../host/crates/deskpane-host/src/session.rs#L2095), [`:757`](../../host/crates/deskpane-host/src/session.rs#L757)) | A list of sessions and a separate owner of control. Status, tray, `DisconnectDesktop`, `end_when_gone` and the nearby check read these fields |
| Input | Every session holds its own keys, and the client itself says whether it is active ([`session.rs:3134`](../../host/crates/deskpane-host/src/session.rs#L3134)). The only limit is that there is one session | The Host decides who may send input |
| End of a session | Clears file and image offers, clipboard and Linux sharing of the whole Host ([`session.rs:2146`](../../host/crates/deskpane-host/src/session.rs#L2146)) | Only the owner's resources, or a watcher that leaves would break the controller |
| Gamepad | A session claims it when it starts and thereby takes it from the previous one ([`session.rs:2321`](../../host/crates/deskpane-host/src/session.rs#L2321), [`gamepad.rs:94`](../../host/crates/deskpane-host/src/gamepad.rs#L94)) | Claim it with control |
| Clipboard | One source per desktop ([`session.rs:1162`](../../host/crates/deskpane-host/src/session.rs#L1162)) | Belongs to the owner. Watchers get none |
| Virtual display | Belongs to the controlling client | Stays with the owner. Watchers follow layout changes |
| **Capture, Windows** | Every stream starts its own duplication of the display ([`dxgi.rs:831`](../../host/crates/deskpane-media-win/src/capture/dxgi.rs#L831)). Windows refuses a second one of the same display in one process with `E_INVALIDARG` ([docs](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutput1-duplicateoutput), **[docs]**). **A second session would get no picture** | One capture per display for all sessions |
| Encoder, Windows | One pipeline per stream, with its own bitrate, repair and picture size. But a failure puts the encoder type on hold for the whole process ([`policy.rs:1329`](../../host/crates/deskpane-media-win/src/encode/policy.rs#L1329)) | Own pipeline is right. A failure of a watcher must not affect the controller |
| Capture and encoder, Linux | One helper process with one video and one audio route, encoding in software. A second stream replaces the first ([`linux/mod.rs:876`](../../host/crates/deskpane-host/src/linux/mod.rs#L876), [`:76`](../../host/crates/deskpane-host/src/linux/mod.rs#L76)) | Several routes in the helper |
| Sound, Windows | One recording and one Opus encoder per stream. The documentation says nothing against several recordings **[docs]** | Test two. If it fails, share the recording |
| WebRTC, #80 | The peer belongs to its session, so several can exist. But it is **stopped when the client is not in control**, and it is offered only to guests | Keep it for watching. Only the input channel closes |
| Pressure on file transfers | One value for the Host, written by the current stream ([`session.rs:3419`](../../host/crates/deskpane-host/src/session.rs#L3419)) | Only the controller's stream writes it |

### 5.5 One encoding for all, or one for each

| | One shared encoding | One encoding per client |
| --- | --- | --- |
| Codec | The common one. The WebRTC path of #80 needs H.264, so the controller's app would lose HEVC and 4:4:4 | Each its own |
| Size, frame rate | The same for all | Each its own. A phone gets 1080p, the controller its full size |
| Bitrate | The slowest client decides, or it drops frames | Each its own |
| Lost packets | Every repair request changes the stream of all. Repair with older reference frames follows what **one** receiver has | Each its own, as in the code today |
| Weak guest | Its new key frames cause peaks for the controller | Its own queue drops frames. The controller notices nothing on the network side |
| Cost | Hardly more than today | One color conversion and one hardware session more |
| Change to the code | Rate control, repair and presentation in `video_stream.rs` would need a new design | The pipeline stays. Only capture is taken out and shared |

**Recommendation: one shared capture, one encoding per client.** The capture thread already hands pictures over through a mailbox that keeps only the newest one ([`capture_worker.rs:136`](../../host/crates/deskpane-media-win/src/pipeline/capture_worker.rs#L136)), so a slow reader does not hold it up. It needs one mailbox per client, and the frame rate, cursor and preview settings must move from the capture ([`capture_worker.rs:189`](../../host/crates/deskpane-media-win/src/pipeline/capture_worker.rs#L189)) to the readers.

**The controller comes first:**

- A watcher gets at most 1080p, 30 frames a second and 8 Mbit/s. It does not raise the capture rate.
- Each client has its own connection ([ADR 0002](../adr/0002-connection-per-session.md)), queue and rate control. If the controller's rate control reports congestion, watchers go down to 2 Mbit/s first.
- If the encoder is overloaded or no hardware session is free, the watcher loses its picture and is told so. The controller never falls back to a slower encoder because of a watcher.
- **At most two desktop sessions at first, and at most one of them a guest.** One place thus always remains for a paired device. Raise the number after measurements.

**Performance risks.** All of these need measuring on real machines, nothing was measured:

- Both encoders and the capture use one graphics context with a lock. A long conversion for the watcher can delay the controller by part of a frame. If so, the watcher needs its own device with a shared texture, which is more work.
- Weak integrated graphics may not manage a 4K stream at 60 or 120 frames together with a second one.
- NVIDIA lists 12 simultaneous encoder sessions for current GeForce cards ([table](https://developer.nvidia.com/video-encode-decode-support-matrix), **[docs]**). No limits were found for Intel, AMD and old drivers.
- A second software encoder on Linux costs about as much processor time as the first. On a Steam Deck this is probably too much **[inferred]**. There, only a small and slow second picture, or sharing one encoding, will work.
- Both streams share the upload of the Host.

**Size.** This is the largest phase of the plan. It splits into four pull requests: sessions and owner of control without pictures (medium), shared capture and second encoder on Windows (large), app and browser including WebRTC while watching (medium), Linux (medium to large, can follow later). Until its part is done, a Linux Host behaves as described in 5.6. Most of the risk is in the second part and in testing on NVIDIA, AMD and Intel.

### 5.6 Before shared desktops exist

**Shared desktops are not required for the first release of short numbers.** Codes, pairing, links and reconnecting work without them. Only takeover behaves differently, because the Host can serve one desktop. Proposal for that time:

- A paired device that finds a guest in the desktop sees 「临时访客“Chrome · Windows”正在使用此主机」 and **接管**. `session_busy` gets the optional fields `holder` and `visit` for this, sent only to clients that announce support. The click opens one new connection whose Hello contains `take_over` with this visit.
- The Host checks under the state lock that the pairing is valid and the same guest is still there. It marks the guest as "may only watch", ends its desktop connection, which releases its keys, waits up to 5 seconds until the slot is empty and gives it to the paired device. The slot is reserved meanwhile. If the wait fails, the paired device gets "in use" and can try again.
- **The guest loses the picture but keeps its 5 minutes.** Its page says 「已配对设备接管了此主机，暂时无法观看」. It does not reconnect by itself. If the desktop becomes free within the 5 minutes, **重新连接** brings it back watching, and it can then click **接管**. After that it needs a new code.
- The Host already enforces the role, so nothing changes for the guest later except that the picture continues.
- Between paired devices nothing changes until phase 9: the second one gets "in use".

This differs from requirement 11 in one point, the lost picture, and therefore needs the owner's consent. It is the first question in section 14.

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
  │ picks a fresh key for this attempt                            │
  │══ QUIC to that public key, both keys proven ═════════════════►│
  │── code_start { version, entry, KE1 } ────────────────────────►│ takes one attempt,
  │                                                               │ uses the one record or a dummy
  │◄───────────────────────────────── code_reply { KE2 } ─────────│
  │ checks KE2: Host proven, purpose known                        │
  │   wrong code: stop, nothing more is sent                      │
  │ stores its key in the place that fits the purpose, then       │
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

**Which key.** The client cannot know the purpose when it connects, so every attempt with a new code uses a fresh key.

| Client, purpose | After KE2 |
| --- | --- |
| Browser, temporary | The fresh key goes to `sessionStorage` and becomes the guest's key |
| Browser, long-term | The fresh key goes to IndexedDB and becomes the key of this pairing. Each Host gets its own anyway |
| App, temporary | The fresh key stays in memory only |
| App, long-term | The app has one saved device key, `client_iroh.key`, for all Hosts. `device` in `code_finish` contains this public key and its signature over the context. The Host saves the pairing for that key. The fresh key is dropped after success |

The Host accepts `device` only for the long-term purpose. For a retry it recognizes the fresh key, and for an app also the device key.

**Counting.** The Host takes an attempt before it answers with KE2, because a guesser learns the result from KE2 and can simply hang up. It gives the attempt back after a valid KE3. A broken network can cost an attempt. A key that is already admitted is not counted. Section 7.5 divides the attempts.

**Never logged:** codes, KE messages, tokens and keys. Types that hold them print nothing in `Debug`, as `Secret` does today.

### 6.3 What an attacker can do

| Attacker | Can | Cannot |
| --- | --- | --- |
| Directory, or someone who controls it | Refuse service, return an old relay, see numbers, public keys, relays, IP addresses and times of requests. Return its own key for a number and then guess the code once for each time the user submits it | Learn the code from the traffic, connect to the Host with it, learn or change the purpose, change the relay of a paired Host without being noticed, reach paired Hosts |
| Relay | Refuse or delay, see IP addresses, EndpointIds, times and amounts | Read or change content, take part in the exchange |
| Someone in the LAN | Announce a false Host with a familiar name, or answer in place of an IP address, and then guess once for each time the user submits. Use up the attempts | Learn the code, pass the exchange on to the real Host |
| Someone with the number | Reach the Host through the relay, use up the 5 attempts for outside, cause load | Tell whether a code exists or what it is for, pair without the code, block the LAN |
| Someone with a way to the Host and the code | Use the code first. The owner then sees "used" and the unknown name on the Host | Use it a second time, get more than the purpose of the code |
| A guest | Take control when nobody has it, watch and listen | Pair, take over from a paired device, get control by reconnecting |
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

The client looks up public key and relay (section 9), then connects. `entry` contains the number. For attempts through the relay the Host accepts only its **current** number and otherwise refuses without counting. The number is no secret, but this makes **Change number** effective: someone who resolved the old number still knows the public key, yet can no longer use up codes with it. The directory does not reveal a new number for a known key.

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

- The client uses the IP address that it reached over TCP, never one from the answer. The port is reported because the Host can fall back to another one ([`iroh_server.rs:194`](../../host/crates/deskpane-host/src/iroh_server.rs#L194)). If it does not answer, the client also tries the port that the user entered.
- **The key from `location` is verified by the exchange**, because it is part of the context. Someone who answers with their own key gets one guess and learns nothing else. The optional fingerprint field is no longer needed.
- `pass` is random, valid once and for one minute. It proves that the client reached the TCP port of the Host, for networks that are not recognized as LAN, for example a VPN.
- `location` contains nothing secret. The LAN announcement already publishes key and port. The Host answers whenever remote access is on, so the answer says nothing about codes.
- An old Host answers `locate` with "invalid message" ([`session.rs:1343`](../../host/crates/deskpane-host/src/session.rs#L1343)), see section 11.

**If only TCP works.** The client waits 3 seconds for QUIC and then runs the same exchange on the open TLS connection. The context then contains the word `tls`, the SHA-256 of the Host's certificate and the exporter of this TLS connection instead of the QUIC values. rustls offers the exporter **[source]**. TLS 1.3 is required, although the present configuration also allows 1.2. The client proves its key with the `device` signature.

- **Long-term pairing works** and creates the same TLS pairing as today, now with a verified certificate. The client says what is missing: 「已配对。此网络只允许 TCP 连接，因此没有画面和声音，可使用终端和文件。」 A capture card continues to work.
- **Temporary use is refused** after the proof with `direct_required`, and the code stays valid: 「此网络只允许 TCP 连接，无法显示画面。请改用短号，或允许 UDP 39450。」 A guest has neither terminal nor files, so nothing useful would be left.
- An attacker can force this fallback by blocking UDP, but the exchange still protects the code and proves the certificate.

The Windows service already opens UDP in the firewall ([`installer.rs:843`](../../host/crates/deskpane-host/src/winsvc/installer.rs#L843)). For the foreground mode the README describes only a TCP rule ([`README.md:147`](../../README.md#L147)). Phase 3 adds the UDP rule there, otherwise manual IP often ends in the fallback.

### 7.4 Temporary link

The link is `https://deskpane.app/#id=482913057&key=K7Q2MX`. The part after `#` is not sent to the server. With `?id=…&key=…`, number and code would be in every page request, in possible Cloudflare logs and in requests from preview robots, so the operator of the page and the directory could see the code. **The Host creates links only for the temporary purpose.** The page cannot see the purpose before connecting. If someone builds a link with a long-term code by hand, the page treats it like the same code typed in.

1. A small classic script `link.js` is the first script in `<head>`. It reads `location.hash`, immediately calls `history.replaceState(null, '', location.pathname)` and keeps the values in memory. It does not wait for modules or WebAssembly. The content security policy allows it, because it is a file of the same origin.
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
- `entry` must fit: the current number, a valid `pass`, or nothing in the LAN. Otherwise the Host refuses without counting.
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

The key, public key, relay and Host name go to `sessionStorage` when KE2 has shown the temporary purpose, before the page sends KE3. The token follows as soon as it arrives. After a reload the page reconnects by itself, with the role that the Host remembers. Sound waits for a click. The page stops after 5 minutes instead of 2 (`GIVE_UP_MS`). The desktop app keeps the same values in memory only.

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
| Private window | Storage disappears with the window. Before connecting the page writes and reads a test record. If that fails, it stops before KE3 when KE2 shows the long-term purpose, and says so. The code stays valid. Private mode cannot be detected reliably, so the page mentions it |
| Several tabs | One tab per Host, by Web Lock. The second one offers 「在此标签页中打开」 and asks the first through `BroadcastChannel` to close its session |
| Unpair in the browser | The page asks the Host to remove its own token, then deletes the record. If the Host is unreachable, it deletes only the record and says that the Host still lists this browser |

The page writes the record as soon as KE2 has shown the long-term purpose, before KE3, and marks it as unconfirmed until the token arrives. An unconfirmed record is not listed. It is deleted after 15 minutes.

A paired browser gets the desktop only: no terminal, files, clipboard, gamepad or Host updates. It can take over from a guest like the app. The page offers none of these, and a browser profile is easier to steal than the key of the app. `PairedClient` gets a `kind`, and its existing flags stay off. `Snapshot::withholds` must not report such a device as restricted by an old Host. The kind is a statement of the client. Whoever holds a long-term code could claim to be the app, which is what the code permits.

## 9. Directory

### 9.1 Shape

One Worker `deskpane-directory` at `https://id.deskpane.app` with one Durable Object with SQLite for all numbers. One object makes numbers unique without coordination. **It is a separate Worker, not an addition to `deskpane-web`**, as decided by the owner:

- `deskpane.app` stays a set of files. Asset requests are free and unlimited **[docs]**. With a script in that Worker, every unknown address would start it and count.
- A new Durable Object class cannot be uploaded as a version, it needs a full deployment. No rollback can go back before it **[docs]**. That would break the present deployment and rollback of the page.
- A mistake in one does not affect the other, and the page token gets no more rights.

The page's `connect-src` gets `https://id.deskpane.app`. Self-hosted builds name their own with a new `--directory` option of `package-web.sh`.

### 9.2 API

| Request | Answer |
| --- | --- |
| `PUT /v1/host` with a signed record and optionally a wanted number | `{ "number": "482913057" }` |
| `GET /v1/numbers/482913057` | The signed record, or 404 |
| `GET /v1/keys/<64 hex characters>` | The signed record without the number, or 404 |

Errors are `{ "error": "…" }` with `bad_request`, `not_found`, `clock` (contains the server time), `conflict`, `limited` or `unavailable`. `Cache-Control: no-store`. A removed and an unknown number look the same.

The signed record is binary with a fixed order, sent as base64url:

```text
"deskpane-directory-v1" 0x00 | operation (1: put, 2: change number, 3: remove)
| public key (32) | time in ms (u64)
| relay length (u16) | relay in UTF-8
| Ed25519 signature (64) over everything before it
```

The signature uses the device key. The prefix cannot be confused with what TLS 1.3 signs, which starts with 64 spaces. Workers can verify Ed25519 with WebCrypto **[docs]**. The time must be later than the stored one and within 10 minutes of the server. This stops replays. After a `clock` error the Host uses the server time, so a wrong clock on the Host does no harm. The wanted number only matters if the key has no number and that number is free, see 9.7. It is sent next to the signed record, not inside. Otherwise a lookup by key would reveal the number, and someone who knew the old one would learn the new one (section 7.1). The relay must be `https` with no user, query or fragment and at most 255 bytes.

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

- When the first code is created, unless the relay is turned off. If it fails, again after 10 seconds, then with doubled waits up to 10 minutes while a code is active.
- When the connected home relay has been a different one for 30 seconds, at most once a minute and 24 times a day.
- Every 7 days plus a random part of a day. A Host that was off reports after it starts, if it is due.
- When a new code is created, if the saved report is not current. **The code is shown at once and does not wait for the answer.** Only number and link depend on it (section 7.6).

The Host watches `Endpoint::watch_addr` and `home_relay_status` **[source]**. It sends no heartbeat and nothing when it goes offline.

### 9.4 When a client asks

- When the user submits a number. The result is not asked for again when only the code was wrong.
- When a **paired** Host does not answer on a connection that the user started or that reconnects, at most once in 5 minutes per Host. The present reachability check in [`presence.rs`](../../client-gpui/src/transport/presence.rs) never asks, or it would become a heartbeat of the client.
- If the relay is new, the client dials once more with it. It saves the route only after Welcome, through `RouteRefresh`. The browser does the same with its record.

If the directory is down, paired devices connect as long as the relay is unchanged. Discovery and manual IP do not use it and work with the same code. Only connecting by number and link does not work, and both sides say so.

### 9.5 Limits and misuse

1. The Worker rejects wrong formats and check digits before it calls the object.
2. The one free WAF rate rule can count by IP over 10 seconds **[docs]**. Set it to 20 requests on this hostname. It should stop floods before they start the Worker **[inferred]**. Check that the zone does not already use its only rule.
3. The object limits lookups to 30 a minute and new numbers to 10 a day per address, with IPv6 by /64. It keeps only an HMAC of the address with a random key in memory. A restart of the object resets this.
4. At most 2,000 new numbers a day in total, 3 changes a day per key and one report a minute per key.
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

Text comes from the shared catalog in English, Simplified and Traditional Chinese. No library names appear. The sketches use Simplified Chinese. Each side needs one action: create the code there, enter it here. The button is called **连接** everywhere, because the client learns the purpose only while connecting.

### 10.1 Client, 配对新主机

```text
┌─ 配对新主机 ─────────────────────────────────────────────┐
│                                                          │
│  [ 自动发现 ]  [■ 短号 ]  [ 手动 IP ]                    │
│                                                          │
│  短号   [ 482 913 057                             ]      │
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
│  地址   [ 192.168.1.20           ]  端口 [ 39450 ]       │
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
│  短号   482 913 057                    [复制]  [···]     │  ··· 更换短号 / 停用短号
│  地址   192.168.1.20:39450             [复制]            │
│                                                          │
│  用途   (●) 临时使用   ( ) 长期配对                      │
│         连上后不限时长，断开超过 5 分钟需要新码。        │
│                                          [ 生成码 ]      │
└──────────────────────────────────────────────────────────┘

┌─ 连接此电脑 ─────────────────────────────────────────────┐
│  短号   482 913 057                    [复制]  [···]     │
│  地址   192.168.1.20:39450             [复制]            │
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
│  Chrome · Windows   只读观看   1 小时 12 分     [断开]   │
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
- While a guest has the desktop open, **长期配对** is disabled: 「请先断开临时访客」 (section 4.5).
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
│   短号  [ 482 913 057 ]                                  │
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

### 10.4 Control bar, app and browser

```text
A guest after a takeover:
┌──────────────────────────────────────────────────────────┐
│  只读观看 · 已配对设备正在控制                           │
└──────────────────────────────────────────────────────────┘

Nobody has control:
┌──────────────────────────────────────────────────────────┐
│  只读观看 · 当前无人控制                    [ 接管 ]     │
└──────────────────────────────────────────────────────────┘

A paired device while a guest has control:
┌──────────────────────────────────────────────────────────┐
│  “访客 Chrome · Windows”正在控制            [ 接管 ]     │
└──────────────────────────────────────────────────────────┘
```

| Situation | Text |
| --- | --- |
| The guest was taken over | 已配对设备接管了控制。你可以继续观看，键盘和鼠标已停用 |
| A paired device was taken over by another | “MacBook Pro”接管了控制。你可以继续观看，或再次接管 |
| The controller has left | 当前无人控制，点“接管”开始控制 |
| Click came too late | 控制权刚刚发生变化，请重试 |
| Before phase 9, guest | 已配对设备接管了此主机，暂时无法观看。4:32 内可重新连接，之后需要新的码 |
| No place left | 观看人数已满，请稍后重试 |
| Watcher without a picture for lack of capacity | 主机性能不足，暂时无法观看 |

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
- Until phase 7 replaces the interface, the present **Create pairing code** counts as this choice, so nothing breaks in between.
- **A new client uses it** only for a Host that does not know the new messages, and only if the user typed six digits. The client first tries the new way. It never sends a code with a letter in the old way, even if someone in the network pretends to be an old Host. Only for old Hosts does manual IP show the optional fingerprint field, because there the old weakness remains.
- With an old Host found by discovery, the client does not accept six digits, because the announced key would be unverified. Nearby approval compares digits and is safe.
- **Removal:** two more stable releases and at least 90 days after the new Host interface of phase 7. Phase 10 then removes the six digits, Tickets in the dialog, old pairing info and session keys at both ends. An app that is older then can still use saved pairings and nearby approval, and has to be updated for a new pairing with a code.

Other points:

- A Host rolled back to 0.2.3-rc.5 or earlier forgets which devices are browsers, and a later update then grants them terminal and files (`trust_pairings`, [`config.rs:93`](../../host/crates/deskpane-host/src/config.rs#L93)). Remove paired browsers before such a rollback.
- The service pipe rejects unknown fields, so new data goes only into answers to new requests, as `temporary` does today. Old requests stay for old trays. An old tray sees the first desktop session only.
- **Relay turned off** (`relay_url: "off"`): no number, no report, no link. An existing number stays reserved. Codes work in the LAN. **Own relay:** codes work in the app, but the published page cannot contact that relay.
- **QUIC turned off** (`enabled: false` in `iroh.json`): only the TLS fallback of section 7.3 is left, for long-term pairing.
- The Swift client in `client-macos/` has its own dialog with Ticket and six digits. It is not changed. It needs an old code from the Host and loses new pairings with phase 10.

## 12. Phases

Each phase is one pull request that can be merged alone, except phase 9. No phase shows a feature before the other side supports it.

| # | Content | Main files | Done when |
| --- | --- | --- | --- |
| 1 | **Directory.** Worker, object, signature check, limits, deployment guide | `deploy/directory/`, new workflow, `docs/` | Local tests cover collisions, replay, clock errors, expiry, change, limits and CORS. CPU stays under 10 ms. The owner makes the first deployment |
| 2 | **Codes and key exchange.** Number, code, OPAQUE wrapper with purpose in the context, `device` signature, messages, documentation of the protocol | New crate `deskpane-code`, `deskpane-protocol`, `protocol/schema.md` | Tests for wrong code, wrong key, wrong connection, changed purpose and swapped messages. Builds for all platforms and WebAssembly in CI, size recorded |
| 3 | **Host.** One code record, new ALPN, `locate`, divided attempts, guests with roles, takeover as in 5.6, code and approval side by side, reports, console commands. No new interface | `iroh_server.rs`, `server.rs`, `session.rs`, `temporary.rs`, `pairing.rs`, `policy.rs`, `config.rs`, `cli.rs`, `README.md` | The tests of 12.1 pass against a local directory, and those for the LAN without any directory |
| 4 | **App.** Three tabs with one code, both purposes, temporary key in memory, takeover, lookup for paired Hosts with a new relay | `main_window.rs`, `main_window/pairing.rs`, `transport/`, `controller.rs`, catalog | Every way works with a console Host for both purposes. Nothing of a temporary visit remains on disk. No lookup from `presence.rs` |
| 5 | **Browser, temporary.** Link, both fields, `sessionStorage`, tab lock, session keys still accepted. Stops before KE3 for long-term codes | `client-web/`, `package-web.sh`, `docs/web-client.md` | Reload continues the visit, a duplicated tab does not. The link leaves the address before any other request. A page that only loads uses up nothing |
| 6 | **Browser, long-term.** IndexedDB, list, unpairing, access kind instead of `guest`, takeover | `client-web/`, `session.rs`, `policy.rs`, `local/` | WebRTC works for paired browsers. Terminal, files and updates are refused. Removing it on the Host ends the session at once |
| 7 | **Host interface.** One code area, purpose, countdown, link, guests with roles, devices, old code, tray, elevation | `local_host.rs`, `local/`, `winsvc/`, catalog, `docs/pairing.md` | All states of 7.6 and 10.2 on Windows, Linux and macOS in three languages. Old trays work with the new service |
| 8 | **Only TCP.** The exchange over TLS for long-term pairing | `server.rs`, `session.rs`, `transport/tls.rs`, `deskpane-code` | With UDP blocked, pairing works and the certificate is saved. Temporary codes are refused and stay valid |
| 9 | **Shared desktop**, sections 5.2 to 5.5, in four pull requests: 9a sessions and owner of control, 9b shared capture and second encoder on Windows, 9c app and browser, 9d Linux | 9a `session.rs`, `gamepad.rs`, `local/`, `capabilities.rs`. 9b `deskpane-media-win/src/pipeline*`, `video_stream.rs`, `audio_stream.rs`. 9c `client-gpui/`, `client-web/`, `webrtc.rs`. 9d `linux/` | The tests for shared desktops in 12.1 and the limits below on real machines with NVIDIA, AMD and Intel |
| 10 | **Removal** of the six digits, Tickets in the interface and session keys | As above | No earlier than section 11 says, and after phase 8 |

1 and 2 are independent. 3 needs both, and #80 and #81. 4 and 5 need 3 and can run in parallel. 6 needs 5. 7 needs 4 to 6. **The first release of short numbers is complete with phase 7.** 8 needs 4. 9a needs 3, 9c needs 9a and 9b, 4 and 6. **Phase 9 is not required for the first release**, if the owner accepts section 5.6.

**Limits for phase 9**, compared with one client on the same machine: with one watcher, the controller's median and 95th percentile of the time from capture to sending grow by at most 2 ms, its frame rate drops by at most 2 %, and its bitrate stays the same if the upload has room. A watcher with 5 % packet loss and 1 Mbit/s makes no measurable difference for the controller. These numbers are proposals. If a machine misses them, it does not offer watching.

### 12.1 Tests that decide

With a controlled clock, unless noted.

Codes and purposes:

- Two clients with the right code at the same moment, repeated, also one over QUIC in the LAN and one through the relay: exactly one succeeds, the other gets `code_used`.
- The answer to `code_finish` is dropped: the same key gets the same token, also after a newer code was created. Another key gets `code_used`.
- For a temporary code, a client that claims the long-term purpose, sends `device`, changes KE2 or repeats messages from another exchange never appears in the saved list. A changed purpose in the context makes the check of KE2 fail.
- The key is in its final place before KE3 leaves the client, for all four rows in 6.2. The app writes nothing to disk for a temporary code.
- Answers for "no code", "wrong code" and both purposes are equal in form and length.
- A new code of either purpose voids the unused one and leaves clients connected.
- Saving fails: the code works again. Hanging up after KE2 counts.
- A million generated codes: each has a letter, none has I, L, O or U.

Ways to connect:

- Attempts over all ways add up: 10 end the code. After 5 from outside, the sixth from outside is refused and the LAN succeeds.
- An old number, a used `pass` or a missing `entry` is refused and does not count. After **Change number**, a client with the old number uses up nothing.
- With the outside places full, a LAN client is served at once.
- Directory and relay unreachable, and relay turned off: the code appears, discovery and manual IP work with both purposes. No request leaves the LAN with the relay turned off.
- A false Host in the LAN with its own key and certificate, for discovery and `location`: the client fails and sends neither KE3 nor the code.
- Nearby approval succeeds while a code is unused, and the code is still valid afterwards.
- UDP blocked: phase 8. Port 39450 taken by another program: the reported port is used.
- Mixed versions as in section 11. A new client never sends a code with a letter to an old or pretended old Host.

Guests and control:

- Admission at 9:59 and 10:01. Reconnect after 4:59 and 5:01, repeated over several hours, with the timer cleared each time.
- Sleep during a visit and while disconnected, clock moved in both directions.
- Takeover while the guest holds a key, a mouse button or drags: they are released before the first input of the new controller. Later input of the guest has no effect, over QUIC and WebRTC.
- A guest that was taken over reconnects 100 times, also with changed messages: always watching. With free control, a click gives it control.
- Every race of 5.3. Automatic reconnects never contain a takeover.
- Before phase 9: takeover leaves the guest its 5 minutes. A failed takeover leaves no occupied slot.
- Each row of section 5.1, with a controlling and a watching guest, WebRTC and a terminal of a paired app.
- While a guest has the desktop, the Host creates no long-term code.
- Shared desktop: a watcher that comes, goes, stalls or crashes does not interrupt picture, sound, clipboard, gamepad, files and virtual display of the controller. Different sizes, frame rates and codecs at the same time. Lock screen, change of resolution and removed displays with two clients.

General:

- A search of logs, state files, page addresses and requests finds no code, token or key.
- On real devices: Windows Host with app and Chrome in different networks, Safari on iPhone with a tab in the background, directory switched off, a network without internet.

## 13. Remaining risks

| Risk | Assessment |
| --- | --- |
| Temporary visits without a time limit | Accepted by the owner, see 4.4 |
| A guest that was taken over sees what the paired user does | Follows from requirement 11. The controller sees that someone is watching, the Host can disconnect the guest |
| A guest reads a long-term code from the screen or creates one | Barrier in 4.5, needs a decision. No protection against a guest who installs something |
| A stranger with the number uses up the outside attempts or the free daily requests | Costs availability outside, not access. The LAN keeps 5 attempts and approval. Change the number |
| Someone in the LAN uses up all attempts | Approval by one click, or a new code. A console Host has only the latter |
| 30 bits are less than the 35 of the first draft | Enough, because guessing is only possible online and ends after 10 attempts |
| Hosts become reachable for strangers who know the number | They reach the key exchange and the existing refusal of unknown devices. Both need limits and tests, because this code used to be reachable only with a Ticket |
| `opaque-ke` was not audited in its present version | Small, separate wrapper, fixed version, dependency alerts. A review before phase 7 is advisable. It should include the purpose in the context |
| Whoever controls `deskpane.app` can read codes and browser keys | True today as well, but a stored pairing makes it worse. The desktop app does not have this risk |
| Malicious browser extensions, a copied browser profile | Desktop access until removed on the Host |
| Cloudflare sees IP addresses with numbers and keys | Not stored by us. Described in the user documentation |
| The directory is one object in one region | Slower for distant users. Only for the first connection and a changed relay |
| Watching slows down the controller | Limits in section 12, first with two sessions only |

Assumptions to verify early: the size and WebAssembly build of `opaque-ke` and the check of KE2 with a copied state (phase 2), CPU time on the free plan, whether WAF limits stop requests before they count, the rights of the deployment token and row counts for index updates (all phase 1), and for phase 9 a small experiment with one capture and two encoders on the three graphics vendors before 9b starts.

## 14. Decisions for the owner

1. **How does takeover work until shared desktops exist (phase 9)?**
   - **Recommended:** release short numbers without waiting. If a paired device takes over, the guest loses the picture for that time but keeps its 5 minutes, and comes back watching (section 5.6). If the paired device stays longer than 5 minutes, the guest needs a new code.
   - Alternative: wait with the first release until phase 9 is done. Everything then behaves as required from the start, but the largest and least certain phase delays the rest.
   - Alternative: no takeover until phase 9. The paired device sees "in use", and someone has to disconnect the guest at the Host. This is the least work, but the owner of the computer can be locked out by a guest.
2. **May long-term codes be created while a guest has the desktop open?** Recommended: no, because the guest could read the code from the screen (section 4.5). The user has to disconnect the guest first. The alternative is to allow it with a warning.
