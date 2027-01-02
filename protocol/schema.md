# DeskPane Control Protocol v1

## Transport & Framing

- **Transport**: TCP + TLS 1.2/1.3 or one reliable bidirectional iroh QUIC stream per connection (ALPN `deskpane/control/1`). Both transports use the same frames.
- **iroh identity**: The client verifies the ticket's EndpointId during QUIC establishment. For both `pair_request` and `hello`, the Host requires `client_id` to equal `iroh:` followed by the verified remote EndpointId in lowercase hex. TLS cannot use this namespace. Discovery and tickets convey no authorization. Pairing requires a valid one-time code or the separate nearby approval exchange. Control requires the saved token for that identity.
- **TLS certificate verification**: Host presents a self-signed X.509 certificate. Client pins the SHA-256 fingerprint of the leaf certificate DER bytes (canonicalized as 64 lowercase hexadecimal characters).
- **Framing**: Every message is framed as:
  - 4-byte unsigned big-endian integer `length` (byte length of payload).
  - `length` bytes of UTF-8 encoded JSON representing a `WireMessage` envelope.
- **Limits**:
  - `PROTOCOL_VERSION = 1`
  - `MAX_FRAME_BYTES = 131_072` (128 KiB)
  - `MAX_CLIPBOARD_TEXT_BYTES = 65_536` (64 KiB UTF-8)
  - `TERMINAL_MAX_INPUT_BYTES = 32_768` per message, before base64
  - `TERMINAL_MAX_OUTPUT_CHUNK_BYTES = 32_768`, before base64
  - `TERMINAL_REPLAY_BUFFER_BYTES = 262_144` per terminal
  - `TERMINAL_RETENTION_MS = 30_000`
  - `TERMINAL_MAX_COLS = 500`, `TERMINAL_MAX_ROWS = 200`
  - `DEFAULT_HEARTBEAT_INTERVAL_MS = 2_000`
  - `DEFAULT_HEARTBEAT_TIMEOUT_MS = 6_000`
  - `MAX_OUTBOUND_QUEUE_LEN = 256` (priority order: Control/Session > Input > Clipboard; mouse moves coalesce when queued)

## Temporary browser WebRTC

A temporary browser may request `webrtc_lan: true` and `webrtc_ice: true` in Hello. The Host negotiates these only for an authenticated temporary desktop with control, video and the independent stream path. Absence of `webrtc_lan` retains relay media. Absence of `webrtc_ice` with LAN enabled retains the private IPv4 ICE Lite exchange. A full ICE Welcome returns `webrtc_ice: true` or, in loopback isolation, `false` to suppress public discovery.

One candidate-free `rtc_offer` and one `rtc_answer` carry SDP (up to 32 KiB each) including credentials and DTLS fingerprints. Full ICE permits `rtc_candidate` in either direction on this same authenticated stream. Its `candidate` field is one SDP candidate line without the `a=` prefix (up to 512 bytes). Peers use BUNDLE, UDP and RTP component 1. The Host processes at most eight signalled candidates per peer, restricted to numeric public host or server-reflexive addresses and ports 1024–65535. Loopback isolation accepts only IPv4 localhost. No peer-supplied name is resolved. The ordered `deskpane-v1` DataChannel cannot signal candidates, renew authorization or start streams.

`rtc_stop` ends this media path and releases input before relay recovery. The iroh connection owns the peer lifetime, including after path selection. See [browser path verification](../docs/web-client.md#checking-the-selected-path).

## Envelope

```json
{
  "version": 1,
  "type": "<message_type>",
  "payload": { ... }
}
```

## Message Types

### 1. Pairing & Session Handshake

- `pair_request`: A browser requests a temporary session over QUIC with the secret of a [session key](#temporary-session-keys).
  - `client_id`: string (verified iroh identity)
  - `client_name`: string
  - `pairing_code`: string (`session:` followed by the encoded secret)
- `pair_response`: Host accepts or rejects a temporary session or nearby pairing request.
  - `approved`: bool
  - `host_id`: string
  - `host_name`: string
  - `auth_token`: optional string (present when approved, saved only for nearby pairing)
  - `reason`: optional string (present when rejected)
- `hello`: Paired client initiates a control session.
  - `client_id`: string
  - `client_name`: string
  - `auth_token`: string
  - `capabilities`: `Capabilities` (`keyboard`, `mouse_absolute`, `mouse_relative`, `clipboard_text`, `terminal`, and the optional ones described in sections 2, 6 and 7)
  - `session`: optional. Absent or `{ "kind": "desktop" }` starts the control session, `{ "kind": "terminal", ... }` an [independent terminal](#5-independent-terminal), `{ "kind": "snapshot" }` asks for one [blurred desktop preview](#11-desktop-snapshot).
- `welcome`: Host authenticates client and establishes a new session.
  - `session_id`: string
  - `host_id`: string
  - `host_name`: string
  - `capabilities`: `Capabilities`
  - `heartbeat_interval_ms`: u32
  - `heartbeat_timeout_ms`: u32
  - `control_enabled`: bool
  - `clipboard_enabled`: bool
  - `selected_display`: optional `DisplayInfo`
  - `displays`: array of `DisplayInfo`
  - `terminal`: present only for an independent terminal
- `error`: Protocol/auth/session error.
  - `code`: string (`unsupported_version`, `unauthorized`, `session_busy`, `invalid_message`, `payload_too_large`, `control_disabled`, `unsupported`, `terminal_unavailable`, `terminal_permission_denied`, `terminal_session_not_found`, `terminal_session_expired`, `terminal_closed`)
  - `message`: string
  - `fatal`: bool

#### Temporary session keys

A Host can give out one key that opens one session, for a client that is not paired, such as the [browser client](../docs/web-client.md). The text is `deskpanekey` followed by unpadded lowercase base32 of:

| Bytes | |
| --- | --- |
| 1 | Version, `1` |
| 32 | EndpointId of the Host |
| 1 | Length of the relay URL |
| 0–255 | Relay URL in UTF-8 |
| 16 | Random secret |

1. The client connects to that EndpointId with an identity made up for this session and sends `pair_request` with `pairing_code` = `session:` and the secret in the same base32.
2. The first identity to present an unexpired secret within 5 minutes gets an `auth_token`. The same identity may ask again if the answer was lost. A key works for no other identity afterwards.
3. The client opens the session with an ordinary `hello`. It may come back with the same token within 3 minutes after a connection was lost. The Host keeps the token in memory only.
4. Closing the QUIC connection with application code `0x20` ends the session for good. So do another key that is redeemed, pausing remote access and ending it on the Host.

A temporary session has no `terminal`, `clipboard_text`, file or gamepad rights and cannot update the Host, whatever its `hello` asks for. Hosts without this feature answer with the usual rejection of a wrong code.

#### Updating a Host

A desktop client requests `capabilities.host_update` with an empty string and `control_state` enabled. The Host answers with its running version in `capabilities.host_update`. Absence means no negotiation. Neither peer sends update messages to an older peer.

- `host_update` has a single string payload, either `"check"` or `"install"`. The Host selects the release again for installation. There are no client-supplied installation parameters.
- `host_update_status` has a `phase` of `checking`, `current`, `available`, `downloading`, `verifying`, `restarting`, `committed` or `failed`. Available through restarting carry the target `version`. The `committed` phase carries the installed `version`. Downloading includes a nullable integer `percent`. A failure carries a stable `reason` from `UpdateFailure`.
- Only an authenticated, paired desktop with confirmed control and keyboard and pointer support can initiate an operation. Preparation is scoped to that visit. After flushing `restarting`, the Host sends a fresh `ping` and requires the matching `pong` on that stream within the heartbeat timeout. The client replies automatically. The Host processes queued commands and checks the live connection, current control and saved pairing again before passing the installer to a waiting worker. A pause, withdrawal or disconnect before that transfer cancels installation. A disconnect after transfer cannot cancel replacement or rollback.
- During recovery, reconnect with the original pairing and set `capabilities.host_update_commit` to `true` in the desktop Hello alongside `host_update` and `control_state`. The Host echoes the flag in Welcome. The flag defaults to false. Only a session that negotiated it receives `HostUpdateStatus::Committed` (wire phase `committed`), once the watchdog or service installer commits, or immediately after Welcome if already committed.
- A matching Welcome is provisional. Report success only after a matching `committed` version on that same authenticated session with the original Host ID and expected Welcome version. Reject a changed Host ID before accepting routes or status. Keep retrying interrupted verification with the original bounded deadline even when ordinary automatic reconnect is off. The outgoing Host may still accept connections while staging the replacement. Its Welcome and `committed` describe the outgoing version only. Keep the original verification deadline and saved routes until the target version commits. At expiry report a version mismatch if the original Host is still connected with a known different version. Otherwise report an unverified result.

### 2. Heartbeat & Display State

- `ping`: `{ "seq": u64, "sent_at_ms": u64 }`
- `pong`: `{ "seq": u64, "sent_at_ms": u64 }`
- `display_state`: Host publishes updated display layout / active target display.
  - `displays`: array of `DisplayInfo`
  - `selected_display_id`: optional string
  - `layout_revision`: u64
- `select_display`: Client or Host requests binding session to a specific display ID.
  - `display_id`: string
- `control_state`: Bidirectional session control gate notification (e.g. Host toggled remote control, Client paused/blurred/lost video signal).
  - `active`: bool
  - `reason`: string (`user_toggle`, `window_blur`, `signal_lost`, `display_changed`, `host_paused`, `ready`, `awaiting_picture`)
  - `awaiting_picture` from the client, with `active: false`: the visitor took control, but there is no picture yet. Input stays paused. The visitor may already manage the virtual display. Older Hosts treat it as watching. This message cannot transfer graphical control from another client. After a takeover, display management requires the desktop client to regain the graphical grant.
  - `display_changed` from the Host pauses input for the old layout only. It lasts until the client confirms control with `active: true` or selects a display; the Host sends nothing when it ends.
  - A client with the optional capability `control_state` (absent means false) sends this after every `welcome` from a Host that accepts input, also when it only watches. Until then, or until it sends accepted input, the Host shows the visit as watching and announces no control. Clients with `desktop_input` or a negotiated `virtual_display` are treated the same. The Host assumes that any other client controls from the start. The initial control indication does not change which input is accepted. Virtual display requests always require confirmed control.

### 3. Input Events & State Safety

- `input_event`: Client sends keyboard/mouse event (only accepted when session is active and control is enabled).
  - `seq`: u64
  - `event`: tagged union:
    - `{ "kind": "key", "key": "<KeyCode>", "pressed": bool, "repeat": bool }`
    - `{ "kind": "mouse_move_abs", "x": f64, "y": f64 }` (`x`, `y` normalized in `[0.0, 1.0]` across effective frame)
    - `{ "kind": "mouse_button", "button": "left"|"right"|"middle"|"x1"|"x2", "pressed": bool }`
    - `{ "kind": "mouse_wheel", "delta_x": i32, "delta_y": i32 }` (standard wheel notches or scaled pixels; positive `delta_y` scrolls up)
- `release_all_input`: Client explicitly requests Host to release every currently held key and mouse button.
  - `reason`: string (`window_blur`, `control_paused`, `signal_lost`, `display_changed`, `disconnect`)

### 4. Bidirectional Plain-Text Clipboard

#### Text control after a Host pause

- A desktop client requesting `control_state`, keyboard, absolute mouse, text and live clipboard policy can offer `capabilities.text_control_epoch = 0` in `hello`. Only an accepting Host returns this optional u64 in `welcome.capabilities`. Zero means control is paused. A positive value identifies the current permission on this connection. Omit the field on other sessions.
- After negotiation, a Host control withdrawal immediately invalidates the text grant. The Host sends `control_state` with `active: false`, `reason: "host_paused"` and `text_control_epoch: 0`. On resume it sends `active: true`, `reason: "ready"` and a new positive epoch. Every withdrawal counts even when several changes are queued. Repeated notices for the same permission keep its epoch. Never reuse an epoch on a connection. On exhaustion suspend text. Display layout pauses retain their existing rules and carry no epoch.
- After applying that specific Welcome or control notice, a client that still controls a live picture includes its epoch in the active `control_state` it queues. A visible controller reconfirms immediately on resume. Otherwise it waits for a valid picture and user control. Never stamp an older queued declaration with the latest received value. The confirmation precedes new uploads on the same ordered stream, independent of the device switch, clipboard policy echo and image/file permissions. A dropped activation cannot start text.
- The Host requires the matching active declaration before sending or applying text. Missing, zero, past or future values cannot start it. Repeating the current declaration does not restart synchronization. Only an existing controller can continue text through `awaiting_picture`. View-only mode and signal loss end that control. A clipboard-only change keeps the control epoch. Each new grant starts at a fresh baseline in both directions. Input, virtual displays, file offers and images use their own existing rules.
- Without negotiation, omit the extension in control messages. An initially enabled connection keeps legacy behavior until control is withdrawn. On an initially paused connection or after withdrawal, updated peers disable text for the rest of that connection. Reconnect with control enabled to resume. An old peer can still transmit. Local rejection cannot prevent its transmission. Both peers need the extension for safe automatic recovery. Each side acts on withdrawal when it observes it. Bytes already submitted and writes already handed to the desktop cannot be recalled.

#### Clipboard permission and updates

- Desktop clients request live Host permission with `capabilities.clipboard_policy = 0` in `hello`. When negotiated, `welcome` returns this optional u64 with zero for blocked or a positive generation for allowed. Current Hosts always allow it. The switch of earlier Hosts applies to all devices. The existing `clipboard_enabled` reports effective sync and can be false even when this device prefers sync on.
- Only peers that negotiated this field exchange `clipboard_policy` messages with `{ generation }`. The Host changes the generation on withdrawal, including a close and reopen observed together. The client discards queued copies, ends previous grants and echoes the generation on the same ordered stream before new copies. The Host rejects old echoes and accepts text after reopening only once it has the matching echo. A new grant starts with the current clipboard as its baseline. The generation never authorizes file or image metadata by itself.
- A withdrawal takes effect at the client when its transport processes the notification. Bytes already sent cannot be recalled. An older Host cannot notify clients. An older client may keep sending after withdrawal. The updated Host suppresses text support for a blocked legacy connection and requires legacy peers to reconnect after withdrawal to resume text sync.
- `clipboard_toggle`: Client notifies Host of per-device clipboard sync enable/disable.
  - `enabled`: bool
- `clipboard_update`: Either side publishes newly copied plain text (UTF-8, `<= 65536` bytes, preserves Unicode & newlines).
  - `update_id`: string (UUID)
  - `source_device_id`: string
  - `host_seq`: optional u64 (null when sent from Client; monotonic positive integer when broadcast by Host)
  - `text`: string
- `clipboard_ack`: Confirms receipt/application of a clipboard update (used for cross-device sync-before-paste and conflict ordering).
  - `update_id`: string
  - `host_seq`: u64
  - `applied`: bool
  - `reason`: optional string

### 5. Independent Terminal

Each terminal uses its own connection. It carries no media, does not count as a control session and never takes graphical control. See [the usage guide](../docs/terminal.md) for permissions and identity rules.

- `hello.session` with `kind = "terminal"`:
  - `cols`, `rows`: u16, initial size
  - `resume`: optional `{ "session_id": string, "after_output_seq": u64 }`. Continue an existing shell, sending output after that sequence number.
- `welcome.terminal`:
  - `session_id`: string
  - `resumed`: bool
  - `cols`, `rows`: u16
  - `retention_ms`: u64, how long the Host keeps the shell after the connection is lost
  - `buffer_start_seq`: u64, oldest output still available
  - `next_output_seq`: u64
- `terminal_input` (client): `data` is base64 of 1 to 32768 raw bytes.
- `terminal_resize` (client): `cols`, `rows`.
- `terminal_close` (client): `reason`. Ends the shell and its process tree.
- `terminal_output` (Host):
  - `session_id`: string
  - `seq`: u64, increasing from 1 for the lifetime of the shell
  - `data`: base64 of at most 32768 raw bytes. A UTF-8 character or escape sequence may span messages.
  - `replay`: bool, produced before this connection attached
  - `truncated`: bool, earlier output was dropped. The client resets its screen before applying this chunk.
- `terminal_exit` (Host): `session_id`, optional `exit_code` (i32), `reason`. Sent after the shell exits and output drains, including after `terminal_close`. Only this frame for the attached terminal confirms termination. Older Hosts may disconnect without sending it. EOF, transport failure and timeout leave termination unconfirmed.

Rules:

- The Host checks the saved device token, the per-device terminal permission and the remote control switch on every `hello`, including resumes. Current Hosts give the terminal permission to every paired device, see [What Pairing Allows](../docs/pairing.md). Earlier ones can withhold it. It checks them again while connected when any of them changes, and ends the shell if one is withdrawn.
- A shell belongs to the `client_id` that opened it. Resuming from another device reports `terminal_session_not_found`.
- A shell has one connection. Resuming it replaces the previous one, which receives `terminal_closed`.
- Input is written only while its connection owns the shell. Clients do not queue input while offline or send it again.
- A connection that ends without `terminal_close` detaches. The shell keeps running until `retention_ms` has passed, then its process tree is ended.
- A Host that predates terminals ignores `session` and answers without `welcome.terminal`, or with `session_busy`. Clients treat both as unsupported and disconnect.

### 6. Negotiated Network Audio

Both peers advertise the optional capability `pcm_s16le` (absent means false).

- `pcm_available` (Host): bool. Sent when the Host's own check of the current path changes.
- `start_audio_stream.codec`: `opus` or `pcm_s16le`. The client requests PCM only while its own check and `pcm_available` both hold. Automatic quality and explicit PCM otherwise use Opus at 128 kbps. Explicit Opus is 128 or 256 kbps.
- Every start uses a new stream ID, so late datagrams and status of the previous stream are recognizable. Running status describes the actual format.
- A Host that can no longer confirm the path answers a PCM request with Opus and `pcm_available = false`. The client then starts again with Opus.

Path rules:

- Each end checks the IP path that QUIC currently uses: room for a 976-byte datagram, a physical interface, a direct route without a gateway and a resolved neighbor. It repeats the check at least once per second.
- Private IPv4, IPv6 ULA, scoped link-local IPv6 and global unicast IPv6 in the same physical on-link prefix are eligible. Relays, routed addresses, known virtual interfaces, missing evidence and timeouts are not.
- A changed peer address immediately invalidates the sender's earlier result, and it stops sending PCM.
- The check is implemented on Windows and macOS. Other systems always report false and use Opus.
- If a ticket also lists addresses that are not on-link, the client dials the on-link addresses and the relays first for at most 350 ms. This is only a preference and does not enable PCM.

PCM datagrams use kind 5 and codec 2, only the end-of-frame flag, and shard fields 0/1/0. Each has the 16-byte header and 240 interleaved left/right sample pairs (48 kHz S16LE, 5 ms, 1536 kbps). Sequence and end-of-frame QPC microseconds wrap at 16 and 32 bits. The receiver waits up to 8 ms for reordering, drops late packets and fills at most five lost packets with silence.

Delivered S16LE samples are exact. Windows mixing, conversion from Float32, packet loss, volume, drift correction and device resampling are outside that guarantee.

### 7. Video Bitrate and Frame Rate

`set_video_policy` (client, with the `video_policy` capability) and `start_stream.policy` carry:

- `game`: bool. True keeps the frame rate and lowers quality when bandwidth is short, false keeps quality and lowers the frame rate.
- `max_mbps`: null for automatic, or a manual maximum of at least 2. A value above the Host's maximum has no effect beyond that maximum.
- `max_fps`: optional u16, a new frame rate for the running stream. Absent keeps `start_stream.max_fps`.

The Host reports in `welcome.capabilities`:

- `video_max_mbps`: highest manual maximum it accepts. If absent, the client sends at most 45, because such a Host ends the session on a higher value.
- `video_max_fps`: highest frame rate. If absent, the client never sends `max_fps` and keeps `start_stream.max_fps` at 120 or less.

`video_health.window` echoes the policy in force. Its `target_fps` is the current sampling target. Capture, encoding and delivery can each run below it. The refresh rate of the remote display and level 5.2 of the codec at the current size are hard upper bounds. Outside `game` mode, sustained encoder overload can also step it down by whole divisors. In `game` mode the Host keeps the negotiated hard-capped target rate, lowers bits per frame first when bandwidth is short, and prioritizes the newest frame over stale queued inputs.

At startup and when QUIC selects a different path, a Host with recovery feedback briefly paces selected real video deltas up to 50% faster within a frame. The test lasts up to four seconds and covers at most 32 frames or 4 MiB, with at least 45 ms between bursts. Rapid route changes share that allowance. No bytes or streams are added. Input, audio, flight limits and delivery deadlines keep their usual priority. A static screen may provide too little traffic to measure.

The Host checks QUIC delivery receipts against valid `video_presented` progress, RTT, delivery jitter and packet loss. With at least four clean bursts, it may increase the target by up to half after 600 ms. The estimate allows 5% for transport and audio (at least 1.76 Mbps to cover PCM with headers) and another 5% for repairs. The independent manual limit reserves the greater of 5% or the active PCM allowance once, subject to the existing 2 Mbps video floor. Extremely low caps cannot cover both that floor and PCM.

Host `video_feedback` logs report acknowledged delta bytes per window and the slowest burst's lower bound (`burst_lower_bps`, including the return trip). The separate `estimate_bps` subtracts baseline RTT from each burst duration before combining them. Neither value establishes sustained capacity. Existing Mac clients can compare `send_mbps`, `rx_mbps`, `ping_rtt_ms`, `host.target_bps` and `host.encoder_bps` in stream logs. No new client fields are required.

Automatic bitrate continues rising in small steps while real frames fill at least three quarters of the target and arrive without a queue or notable loss. It falls on queueing delay, on 10 % packet loss and when frames expire. Below a bottleneck it has found, it waits 8 to 32 seconds before testing again, unless frames already cross it measurably faster. The upper limit is the High tier limit of the lowest HEVC level that fits size and frame rate, for example 50 Mbps for 1080p60, 160 for 4K60 and 240 for 4K120. H.264 may use half as much again within its own level.

In game mode the Windows Host can set a hardware encoder below the path budget to preserve frame rate. It leaves room for bursts at startup, combines small bitrate increases, and reduces the encoder target after repeated oversized samples and budget skips. Each five percentage point increase requires at least 30 consecutive half-second windows with no budget skips and room for the projected output. If a new setting causes overshoot and skips within eight windows, the Host returns to the last stable setting and waits longer before retrying. The network budget, congestion response and user limit still apply to actual encoded bytes.

A game HEVC delta from the Windows hardware MFT may exceed the usual in-flight byte window only as a single frame. The exception requires recent presentation progress, RTT below 12 ms and four recent delivery receipts. It uses the normal frame deadline capped at the 60 Hz deadline, reserving two RTTs up to one refresh for jitter. The lower of the measured and paced rates determines the byte allowance, bounded by the maximum flight window. The sender checks again before writing. The normal byte charge, congestion response and expiry still apply.

With automatic bitrate, a healthy hardware HEVC game stream can sample a normally sized delta every 125 ms at a higher packet rate. This adds no frames. Four matching receipts younger than one second provide a burst estimate. Use 90% of the slowest observed transfer rate after baseline RTT correction, capped by the sampled pace. Ordinary delivery and display progress must remain healthy. A path change, congestion or stale evidence removes the extra allowance. The extra allowance must also drain at the capped measured pace within the sender queue duration after the RTT reserve. The larger isolated window is bounded by 200 ms of the average budget and 4,000,000 bytes. Above the previous window the encoder also requires saved byte credit, which expires across gaps longer than four periods. All bytes still count toward the observed encoder rate.

Optional window fields `game_burst_mbps` and `game_spike_pace_mbps` report the most recent eligible estimate and actual configured large-delta pacing rate in decimal Mbps, respectively. Neither represents sustained throughput. On the AMD hardware HEVC CBR path, `game_buffer` is the raw verified buffer value, zero for unavailable, or absent outside this path. The Host checks live mutability, range, step and readback, never increases the initial setting and attempts restoration on leaving Game. HEVC units are driver-specific. If the mutability query returns `E_NOTIMPL`, only the tested AMD range (0 to 500000000, step 1) with a byte-aligned initial value qualifies. The Host first requests one average frame in bits, capped at the original setting. An exact eightfold readback with a byte-aligned original selects byte writes and bit readbacks. Subsequent writes round up to whole bytes and restoration uses the original divided by eight. The driver may still produce larger frames.

When a local size check cuts a delta on a healthy game path with no outstanding frames, the Host can restart encoding as soon as QUIC acknowledges the replacement compact IDR. The receipt must match the new epoch and sequence, cover at most 350,000 payload bytes, arrive within one frame of transmission and report RTT below 12 ms. Route changes, congestion and retries disable this shortcut. The receipt grants no presentation or input credit. Only a real `video_presented` can establish display progress for the new generation.

Optional `video_health.window.delta_spike` records the largest game delta above the smaller of the current flight window and 1 MiB, or a preflight rejection. `count` counts such deltas and `cuts` counts preflight rejections. The sample includes epoch, sequence, payload bytes, previous payload and capture gap, LTR marking, current and previous encoder settings, target rate, RTT, conservative receipt rate and in-flight bytes. Window and single-frame allowances include the header. `changed_permille` is the latest available foreground dirty-area fraction at the poll, not guaranteed to correspond to asynchronous encoder output. A pass through preflight does not guarantee delivery. Correlate with `recovery_trigger` and presentation by epoch and sequence.

#### Office High-Clarity 4:4:4 Chroma Mode

`office_chroma_444` is an optional capability (absent means false). Each peer advertises it only after probing real 4:4:4 support on the local machine:

- Client (`hello.capabilities.office_chroma_444`): true only when the local decoder and renderer have been probed and verified to decode HEVC Main 4:4:4 (`chroma_format_idc = 3`) and present full-chroma surfaces without per-frame CPU copies (e.g. macOS VideoToolbox `444f` IOSurface + Metal).
- Host (`welcome.capabilities.office_chroma_444`): true only when the client advertised it and the Host has probed and verified real hardware HEVC 4:4:4 encoding and GPU 4:4:4 conversion (currently Windows NVENC `NV_ENC_CAPS_SUPPORT_YUV444_ENCODE`, `NV_ENC_HEVC_PROFILE_FREXT_GUID`, `NV_ENC_BUFFER_FORMAT_AYUV`, and D3D11 `DXGI_FORMAT_AYUV` UAV).

Policy and status extensions (all optional and omitted when off/absent for full backward compatibility):

- `VideoPolicy.office_chroma_444`: optional bool (default false). Sent by the client only when both peers negotiated `office_chroma_444`. Default off per device.
- `VideoStreamStatus.chroma`: optional `"yuv420"` or `"yuv444"`, reporting the actual effective chroma of the running stream. Absent from older Hosts.
- `VideoStreamStatus.encoder_diagnostics` is optional. It reports the selected backend, preference, encoder input `pixel_format` (`nv12` or `ayuv`), fallback and recovery retry flags, last failure and at most 16 attempts. Each attempt includes the backend, codec, stage, reason, optional numeric code and a localizable diagnostic ID. Driver text and paths stay on the Host. Older clients ignore this object.
- `VideoStreamStatus.chroma_reason`: optional `deskpane:chroma_*` diagnostic ID when 4:4:4 was requested but the stream is running in 4:2:0 (for example `deskpane:chroma_game_mode`, `deskpane:chroma_encoder_unsupported`, `deskpane:chroma_converter_unsupported`, `deskpane:chroma_init_failed`).

Game mode (`policy.game = true`), unsupported adapters/encoders, and older peers always stay in 4:2:0. Clients also cross-check the actual decoded pixel buffer format (`444f` vs `420f`) so the UI never mislabels a 4:2:0 stream as 4:4:4.

### 8. Host Scenes

`host_scene` is an optional capability that also requires `video_policy`.

- `scene_lock` (client): null for automatic, or the scene chosen by hand. Sent before starting video and when the choice changes.
- `scene_changed` (Host): `office`, `game` or `media`, at the start of a stream and on every change. Everything that is neither a game nor media is `office`.

The Host applies frame-rate priority for `game` itself and ignores `set_video_policy.game`. The user's bitrate cap still applies. The client uses bounded A/V pacing for `media` and flushes it when leaving. Without `host_scene`, for example with a Linux Host or an older version, the client decides from its own signals as before and the Host follows `set_video_policy.game`. No pointer lock, window title, application name or playback metadata is sent.

`app_scene` is a further optional capability for rules per application:

- `app_scene` (Host): `{ "token": u64, "mode": scene or null }` for the visible foreground application. Token 0 means there is nothing to edit.
- `set_app_scene` (client): the current nonzero token and a scene to save, or null to forget the rule. Accepted only while control is active.

Tokens are random and expire when the foreground application changes or the client disconnects. The Host stores rules under a digest of client identity, local user and application. It never sends a stable application identifier. A manual lock wins over a saved rule and never edits it. A saved rule wins over detection.

Detection runs in the interactive Windows session and considers the visible foreground window on the captured display. A temporary window identifier keeps detection working when Windows denies access to the executable path. Saving a preference requires an application identity. Detection never creates a saved rule. When the client omits `app_scene`, existing rules remain stored and do not participate in that session.

A full-screen window can qualify for Game after a short delay, sooner when the screen is moving. Windowed games can qualify through high foreground 3D utilization, rapid picture changes, or controller or directional input together with motion or 3D activity. The Host samples foreground 3D engines in the background and ignores stale samples and video engines. Missing GPU counters do not prevent detection. A focus change clears accumulated evidence. Brief gaps can keep Game active for up to three seconds while the same window remains visible.

Game evidence takes precedence over browser and playback hints. Full-screen films, presentations and busy desktop applications can therefore trigger Game. A manual choice or a saved rule can override detection. When no game evidence applies, media detection uses playback state, scrolling and foreground motion. All tabs of one browser share a saved rule.

### 9. Virtual Display

`virtual_display` is an optional capability (absent means false). Both peers advertise it, and the Host only when it can offer a dedicated display and accepts desktop input. Shared test vectors do not use these messages yet, because older clients reject unknown message types. See [Virtual Display on Windows Hosts](../docs/virtual-display.md).

- `virtual_display` (client): `{ "mode": { "width": u32, "height": u32, "refresh_hz": u32 }, "layout": "replace" | "replace_only" | "mirror" | "extend" }` to add the display or change its mode or layout, `{ "mode": null }` to remove it. Optional `exit: true` with `mode: null` ends the visit and removes its display immediately, even if it is the only one. Omission means an ordinary panel request. A refused removal preserves the 60-second grace period after a transport loss. Older Hosts ignore the flag. `layout` is optional and defaults to `replace`: replaces the original main display by mirroring when it supports the exact requested mode, otherwise temporarily turning off the original main display while running the virtual display as main at the requested mode. Width and height are even, 640–7680 × 480–4320, refresh 24–240 Hz, at most the pixel rate of 7680 × 4320 at 60 Hz. Accepted only from the client with confirmed control. `control_state` with `active: false` ends that, except with reason `signal_lost`, which leaves it as it was, and `awaiting_picture`, which confirms it; so does a Host that pauses input with `display_changed`. Other clients get a `failed` status with reason `deskpane:vd_controller_only`.
- `virtual_display_status` (Host): sent after each request, after `welcome` when a display exists, and on every change.
  - `state`: `unavailable`, `off`, `starting`, `active` or `failed`.
  - `requested`: the last requested mode, optional. A failed start or change reports the requested mode even if physical display restoration is still pending. Older Hosts can omit the mode during cleanup.
  - `requested_layout` (optional): the layout requested for the current lease. An active report can echo it even when the resulting `layout` differs. Older Hosts omit it.
  - `actual`: `{ "width", "height", "refresh_millihz" }` as Windows reports it, optional. While the display extends or replaces the main display it matches the request within 0.5 Hz; while it mirrors, it is the main display's resolution.
  - `display_id`: the current `DisplayInfo.id` of the display, optional. It can change after a reconnect, so clients follow the newest status and never store it. The Host already selects this display for the session that asked.
  - `reason`: a `deskpane:vd_*` identifier when unavailable or failed, optional (including `deskpane:vd_replace_unavailable` when primary replacement could not be applied without disturbing other displays). While active it can explain the state: `deskpane:vd_mirror_unavailable` (it extends because Windows could not mirror without changing the main display), `deskpane:vd_restore_failed` (the same, and another display could not be put back completely) or `deskpane:vd_detached` (Windows took it off the desktop; `display_id` and `actual` are absent until it is back).
  - `modes`: modes the client may offer, optional.
  - `layout`: `replace`, `replace_only`, `mirror` or `extend`, how the display is part of the desktop now, optional.
  - `alone`: true when there is no other display, so nothing to replace or mirror, optional (absent means false). With `off` or `unavailable`, the Host has made sure that it has no display at all, and the client may add the virtual one. The Host reports an absence at most once until a monitor returns, and only to a visitor with confirmed control. While it is absent, nothing is known.

`refresh_hz` is the display's refresh rate, not the stream frame rate.

### 10. File Transfer, File Clipboard & Traffic Priority Isolation

Both `file_transfer` and `file_clipboard` are optional capabilities in `Capabilities` (absent means `false`). Existing peers omit these fields and remain fully compatible.

- **Independent File Transfer Session**: Uses its own authenticated connection (`hello.session = { "kind": "file_transfer", "root_hint": optional string }`) and never occupies the desktop control slot or requires video/audio streams.
  - `welcome.file_transfer`: `{ "session_id", "default_dir", "max_chunk_bytes", "max_concurrent_transfers", "supports_resume", "platform_separator" }`. Older Hosts omit `welcome.file_transfer` or respond with `session_busy`; clients treat both as unsupported and disconnect cleanly.
  - **Permissions**: Current Hosts set `file_transfer_enabled = true` for every paired device. Earlier ones default to `false`. The Host checks the device token, per-device file transfer permission, and remote control switch on open and whenever policy changes. Revocation immediately aborts active sessions and clears file clipboard offers.
  - **Directory browsing**: `file_transfer_list_dir` / `file_transfer_dir_listing`, `file_transfer_mkdir` / `file_transfer_mkdir_result`.
  - **Bidirectional transfer**: `file_transfer_start` (`direction`: `upload` | `download`, `conflict_policy`: `ask` [default] | `keep_both` | `skip` | `overwrite`, optional `resume_token`), `file_transfer_manifest`, `file_transfer_accept` (`action`: `write` | `resume` | `rename` | `skip` | `conflict_pending`, optional `resume_offset` + `resume_prefix_sha256`), `file_transfer_conflict_resolve`, `file_transfer_chunk` (bounded to `<= 48 KiB` raw bytes, with `chunk_sha256` and `file_sha256` on `eof`), `file_transfer_ack`, `file_transfer_cancel`, `file_transfer_complete`.
  - **Safety**: Relative paths use forward slashes, preserve full UTF-8 (including CJK/Chinese paths), and reject `..`, `.`, drive prefixes, control chars, and Windows reserved names. Symbolic links are never followed or overwritten. Destinations are never overwritten automatically unless explicitly resolved with `overwrite`.
- **Authorized File Clipboard**:
  - Updated desktop clients request `file_clipboard_state` instead of the legacy `file_clipboard` bit. Only a Host returning both capabilities can confirm sharing. Old Hosts ignore the request. Clients without a confirmation keep file clipboard off. Independent file sessions still use the existing capabilities.
  - The Host sends `file_clipboard_state` with `{ revision, enabled }` after each control or clipboard toggle and when effective permission changes. Revision counts client `control_state` and `clipboard_toggle` frames on this desktop stream. A client invalidates its grant on either local request and accepts only the current revision while controlling. A dropped request prevents confirmation until reconnect. Each grant starts a new clipboard baseline, including after a relay generation change.
  - A remote withdrawal takes effect at the sender when processed. Frames already in transit can arrive later. The Host independently checks incoming offers and fetches.
  - `file_clipboard_update` / `file_clipboard_ack` carry item metadata (`update_id`, `item_id`, name, `is_dir`, `size_bytes`) without exposing raw Host paths. Plain-text `clipboard_update` continues unchanged.
  - Only exchanged when both `clipboard_enabled` and `file_transfer_enabled` (plus `control_enabled` and ordinary desktop state) hold.
  - `file_clipboard_fetch` pulls offered clipboard items over an authorized `file_transfer` session.
- **Image Clipboard** (optional capability `clipboard_image`, absent means `false`):
  - Needs clipboard permission and control, but not file transfer permission. It is negotiated separately from `clipboard_text`. Neither side sends any message below before both have announced the capability.
  - `clipboard_image_state` with `{ revision, enabled }` works like `file_clipboard_state` and uses the same revision.
  - `clipboard_image_offer` announces a copy: `update_id`, `source_device_id`, `host_seq` (set by the Host, from the same sequence as `clipboard_update`), `width`, `height`, `size_bytes`, `sha256`. The control stream never carries pixels.
  - `clipboard_image_ack` answers with `update_id`, `host_seq`, `stage` and an optional `reason`. The Host sends `accepted` when it expects the upload. Either side sends `applied` once the image is on its clipboard, or `rejected`.
  - Each image uses its own authenticated connection at `FILE_STREAM_PRIORITY`: `hello.session = { "kind": "clipboard_image", "update_id", "direction": "upload" | "download" }`, seen from the client. After `welcome` the sender writes exactly `size_bytes` bytes of PNG. The Host only accepts an `update_id` that the running desktop session of the same client registered.
  - Limits: 32 MiB encoded, 33,177,600 pixels, 16,384 pixels per side.
  - A newer copy of any kind, lost control, withdrawn permission or a disconnect cancels an image that is still under way.
  - Images also need the negotiated `clipboard_policy`. Without it the Host does not offer the capability. `clipboard_policy` precedes the `clipboard_image_state` that belongs to it. A new generation ends every image offered, confirmed or in transfer under the previous one, and nothing is sent again. The Host answers `not_allowed` to an offer that arrives before the client has echoed the present generation.
- **Traffic Priority & Dynamic Pacing**:
  - QUIC stream priority order: `CONTROL_STREAM_PRIORITY (10) > VIDEO_KEYFRAME_STREAM_PRIORITY (5) > VIDEO_STREAM_PRIORITY (0) > FILE_STREAM_PRIORITY (-10)`.
  - Outbound control queue priority order: `Control` (including `file_transfer_cancel`) > `Input` > `Clipboard` > `FileTransfer`.
  - Bulk file transfer chunks stay strictly bounded (`8..=48 KiB`) and dynamically reduce chunk size and send rate (with AIMD recovery) whenever active video queueing delay rises or a keyframe (IDR) is in flight. Cancelling a transfer or dropping a file-transfer connection does not affect desktop control, video, audio, terminals, or other transfers.

### 11. Desktop Snapshot

`hello.session = { "kind": "snapshot" }` asks for one blurred still of the display that a session would show first. There is no `welcome`. The Host answers with one message and ends the connection:

- `desktop_snapshot`: `{ "preview", "image" }`, where `preview` is always a `frost1:` string (16 × 10 RGB444 color field for backward compatibility with older clients) and optional `image` is a lightly-frosted PNG (`{ "width", "height", "png_base64" }`, up to 480 × 300 and 64 KiB) sent when the client advertises `capabilities.desktop_preview_image`. The Host applies a single light blur before sending; clients render it without a second blur. Older Hosts omit `image`.
- `error` with `snapshot_unavailable` (the ordinary desktop is locked, blank or not shown, or this device asked less than 10 seconds ago), `control_disabled` (remote access is off), `unauthorized` (unverified or unpaired) or `unsupported`.

A client with a still uses `hello.session = { "kind": "check_snapshot" }` to recheck authorization about once a minute while the window is visible. The Host answers `snapshot_allowed` or an error. A client can also send this check when a transfer disconnects before the final refusal is read. This check cannot acquire an image and does not consume the capture allowance.

During pairing verification, both requests return `unauthorized` with `deskpane:pairing_verification_failed`. Discard the still and retry after 15 seconds, then once a minute. A confirmed `deskpane:invalid_token` or `deskpane:revoked` ends eligibility for the pairing, including across offline transitions. Losing file transfer permission alone leaves preview access unchanged.

Both requests need a permanent app pairing. Guests and browsers cannot use them. QUIC uses the authenticated endpoint identity. TLS uses the saved device ID for a code exchange or the installation ID for an older pairing. It takes no control slot, starts no video or audio, injects no input and wakes no display, and an open desktop session does not prevent it. The Host checks the saved pairing and the remote access switch before and after the capture. Clients ask once each time the Host comes online and keep the answer in memory only. After transient failures, including temporary refusals, they wait 15 seconds and then at least 60 seconds between attempts. A definitive revocation, including the QUIC close reason `revoked`, invalidates the image and in-flight replies for that pairing across connectivity and session changes. Losing only terminal or file permissions does not revoke the pairing. Hosts without this feature reject the unknown `kind` with `invalid_message`. Clients then stop asking.

## One-time code exchange v1

The Host accepts one exchange on the first bidirectional QUIC stream with
ALPN `deskpane/code/1`, or on a TLS connection as described in "Exchange over
TLS". The exchange has a 30-second deadline. Never send
a one-time code in `pair_request`. Diagnostics must omit attempts,
passes, codes, handshake material and tokens.

Manual IP starts with the version 1 TLS control frame `locate` and an
empty object payload. The Host replies with `location` and a payload
containing `key` (EndpointId), `port` (actual bound UDP port) and, when
available, `pass` (32 bytes in unpadded base64url, single use, one minute).
Use the UDP port for the TLS peer's address family. If QUIC is not listening
on that family, the payload contains only `pass`. Connect to the original IP.
Authenticate the returned identity through the code exchange.

The normal desktop Hello may set `capabilities.guest_takeover`. The Host
echoes support in Welcome. A paired client with this capability can receive
`session_busy` with `holder` set to `guest` and a display `name`. Only a
fresh user action sets `take_over` on one Hello. Set `automatic` for automatic
reconnects. A displaced guest must stop automatic retries on `taken_over`.
A guest whose automatic reconnect gets `session_busy` may meet its own last
connection, which the Host keeps for up to one heartbeat timeout. It repeats
the reconnect every second with `automatic`, and stops after 12 seconds.
Both flags default to false. The reservation lasts up to five seconds and
never allows input before the old desktop has finished cleanup.

On a new authenticated QUIC control stream, a paired browser can send
`unpair_browser` as its first frame with the usual version 1 envelope and
`payload.auth_token`. The Host derives the only possible device ID from the
authenticated peer, requires the matching browser credential and withdraws
only that token. It answers `browser_unpaired` with an empty payload only
after the removal is saved. No desktop opens. A missing acknowledgment leaves
the Host's state unconfirmed. An older Host can reject the unknown frame.

A paired browser has a paired desktop slot, including explicit guest takeover,
and the browser media and input capabilities. Its saved kind forbids app
services even if it advertises them. This includes terminal, file and image
sessions, clipboard, gamepad, virtual display and Host updates.

A number has the canonical form in [directory.md](directory.md). User input
may include ASCII spaces and hyphens. Codes have six random characters from
`0123456789ABCDEFGHJKMNPQRSTVWXYZ`, displayed as two groups of three.
Redraw all-digit results. Ignore ASCII spaces and hyphens, uppercase ASCII,
map O to 0 and I or L to 1, and reject all-digit results. Both inputs are
limited to 64 bytes before normalization.

### Meaning of a refusal

The same `reason` means different things before and after `code_reply`.
Clients have to keep the two apart and must not call a code wrong because
of a `code_error`. Only a KE2 that fails its check says that the code is
wrong, expired, revoked or missing.

| `reason` | Before `code_reply`: the code was not looked at | After `code_finish`: the code is right |
| --- | --- | --- |
| `refused` | Not admitted: the path is not in the LAN, the number has changed, the pass has expired, or remote access was just turned off. A client that used a number asks the directory again before the next attempt | The Host did not complete the pairing, for example because remote access was turned off or saving failed |
| `busy` | The Host works on too many exchanges. Try again later | The Host has no room for another device or guest. For a `retry`, the result is not available yet |
| `code_used` | Not sent | Another client, or an earlier attempt of this one, has used the code |
| `retry_unknown` | The attempt to repeat is unknown | The result is no longer current. Over TLS also: the finish does not prove the device of the original pairing |
| `direct_required` | Not sent | Only over TLS: a temporary code needs a picture and therefore QUIC. The code stays valid. If this answer is missing, the client does not say so |

A `location` without `key` means that the Host has no QUIC listener. The
client then uses the exchange over TLS at once. It also uses it, on the
connection that is still open, if it cannot open a UDP socket, or if it has no
QUIC connection to the reported port within 3 seconds. That time includes
listing its own networks and opening the socket. Once the client has sent
`code_start` over QUIC, or the Host has refused, it does not change over. A Host
that closes this connection without an answer does not know the exchange over
TLS. The client then says that the Host has no listener, or names the port,
because it cannot know the reason.
A `location` without `pass` means that the Host has no free pass. Outside the
LAN the client then stops before it connects and tries again later.

### Frames

Use the four-byte big-endian length prefix with exactly one UTF-8 JSON
object per payload. Check the 1 to 2048 byte bound before allocation.
Each object has one member named below whose value is an object.
Reject unknown fields, positional arrays and explicit nulls. Binary fields use unpadded base64url without JSON
escapes. Sizes below are decoded bytes. Text is nonblank, measured in UTF-8 bytes. Reject Unicode control characters
(category Cc) and bidirectional controls (U+061C, U+200E, U+200F, U+202A
through U+202E and U+2066 through U+2069). Allow U+200C and U+200D in names
for script shaping and joined emoji. Before sending `name` or `host_name`,
remove forbidden characters and truncate at a UTF-8 character boundary
within 128 bytes. Each name must contain a Unicode letter, number, punctuation
character or symbol other than a default-ignorable code point or the blank
Braille pattern U+2800. Use `DeskPane` if no such character remains. Receivers reject
invalid text. Omit absent optional fields.

| Member | Fields |
| --- | --- |
| `code_start` | `version` integer 1, optional `entry`, `attempt` (16), `retry` (Boolean), `ke1` (96) |
| `code_reply` | `ke2` (320) |
| `code_finish` | `ke3` (64), `name` (text up to 128), `kind` (`browser` or `app`), optional `device` |
| `code_result` | `host_id` and `host_name` (text up to 128 each), `token` (text up to 512) |
| `code_error` | `reason` of `refused`, `busy`, `code_used`, `retry_unknown` or `direct_required` |

Draw a fresh key and a cryptographically random 16-byte `attempt` for
every newly entered code. Set `retry` to false. Refuse an already kept
identifier or an already admitted client key before KE2. For a fresh key,
`entry` is an object with one member, either `number`
(the current nine-digit string with a valid Damm digit) or `pass` (32 random
bytes from manual location). Only LAN admission allows omission. Check
admission and charge an attempt before replying. A missing code uses the
OPAQUE dummy response. Both purposes and wrong codes have the same reply
shape and length. Never log codes, KE messages, keys, passes or tokens.

### Authentication

Use opaque-ke 4.0.1 with Ristretto255, TripleDH, SHA-512 and Identity KSF.
The credential identifier is the ASCII string `deskpane/code/1`. Both
OPAQUE identifiers are the corresponding raw 32-byte EndpointIds. The Host
performs registration locally for each attempt once the authenticated client
key is known. Registration messages never leave the Host.

Concatenate the following fields in order, each prefixed by its unsigned
16-bit big-endian byte length.

1. ASCII `deskpane/code/1`
2. ASCII `temporary` or `long-term` from the Host record
3. Host EndpointId
4. Client EndpointId
5. Canonical ASCII number for a number entry, otherwise the empty string
6. 32 bytes exported from this connection using label
   `EXPORTER-deskpane-code-1` and empty exporter context
7. The 16 raw bytes of `attempt`
8. One byte for `retry` (0 for false, 1 for true)

Use this byte string as the OPAQUE context. The client checks KE2 first
with temporary, then long-term using a copy of its state. Stop before KE3
if neither matches or the purpose is unsupported. Store the identity, attempt, transport and
authenticated purpose before sending KE3. A fresh long-term app pairing requires
`device`, an object with `key` (32-byte Ed25519 public key) and
`signature` (64-byte Ed25519 signature of the same context by that key).
Require a key distinct from the fresh transport identity. Verify KE3 and
the device signature before saving the pairing for that persistent key.
All other exchanges omit `device`. Browser and temporary admissions use the
authenticated client EndpointId.

### QUIC retry

Set `retry` to true and reuse the stored `attempt`. Over QUIC ignore `entry`
and use the empty number field, even after a number change. The identifier is
public. Require a current QUIC record matching **both** the attempt and
the authenticated key before KE2. Accept the original transport key or
the persistent device key proven in that long-term app attempt. A restarted
app uses the latter. Use only the stored purpose and the earlier code.

A missing, superseded, exhausted, wrong-transport or wrong-key record returns
`retry_unknown` before KE2 without charging any record. Each kept record
has five attempts independent of the unused code. Never fall back to another
record for the same device or automatically start a fresh attempt. The
client removes only the failed attempt's pending entry on `retry_unknown`.

Return the original result for a successful retry. Under the same lock that
commits a new pairing for a device, replace its previous kept record. An old
attempt then gets `retry_unknown`. A lost finish or failed save leaves the
previous record valid. Removal or pairing by approval also invalidates the
old record. Before returning a token recheck that the result is current.
Storage, locking, counters and token issuance belong to Host integration.

### Exchange over TLS

Only for a long-term pairing where QUIC does not get through or the Host has
none. After the Host has answered `locate` on a TLS 1.3 connection, it waits
up to 30 seconds for `code_start` on the same connection. The frames are the
same as over QUIC. TLS 1.2 and connections without `locate` never reach the
exchange.

TLS proves no client key. These parts differ from QUIC:

- The OPAQUE identifiers and fields 3 and 4 of the context are the raw SHA-256
  of the Host's DER certificate and the ASCII string `tls`. Field 6 comes from
  the exporter of this TLS connection, with the same label and an empty but
  present context.
- `device` is required for every long-term finish, also in a retry. It signs
  the context of this connection. A temporary finish omits it.
- `entry` is checked in a retry like in a new attempt, together with the limits
  for load. Field 5 holds the number for both. So a client asks `locate` again
  before every retry and sends the new `pass`. Refuse before saying anything
  about the attempt.
- The Host then finds the kept result by `attempt` alone. If the pairing is
  still being saved, it waits for the outcome. A result that is missing, failed,
  superseded, exhausted or was made over QUIC returns `retry_unknown` before
  KE2 without charging anything. A QUIC retry never finds a result made over TLS.
- The attempt is charged before KE2 and given back only when KE3 **and** the
  signature are valid. In a retry the signing key must also be the one of the
  original pairing. Otherwise the answer is `retry_unknown` without token or
  Host name, and the attempt stays used. Compare the device, give the attempt
  back and release the result in one step under the state lock.
- A temporary code answers `direct_required` after a valid KE3 and gives the
  attempt back.

The pairing belongs to the client ID `tls:` followed by the 64 hexadecimal
digits of the device key. Later TLS connections send this ID in Hello with the
token, and pin the certificate. The ID is apart from the one that the same key
has over QUIC. The client saves the certificate only after KE2 has proven it,
and names the Host by it, never by the `host_id` that it is told. Previously
saved identities retain their IDs and tokens. A Host that is full lets a
device replace its own pairing only if an exchange, or
QUIC, has proven the key behind its ID.

### 11. Remote Single-Application Sessions

Both `remote_apps`, `remote_app_audio`, and `remote_app_snapshots` are optional capabilities in `Capabilities` (absent means `false`). Existing peers omit these fields and remain fully compatible. Only paired app clients (`Access::App`) are authorized; temporary guests and paired browsers are refused.

- **Catalog session** (`hello.session = { "kind": "app_catalog" }`):
  - Uses its own authenticated connection without occupying the desktop control slot.
  - `welcome.app_catalog`: `{ "session_id", "apps": [RemoteAppEntry], "windows": [RemoteWindowInfo] }`.
  - Clients refresh the catalog and running window list with `list_remote_apps`, answered by `remote_apps_list`.
  - When `welcome.capabilities.remote_app_snapshots` is `true`, clients may send `capture_remote_app_snapshots` (`{ "window_ids": [...] }`, capped at 16 opaque window IDs) to receive one lightly-frosted static PNG (`remote_app_snapshot`: `{ "window_id", "image": optional PreviewImage }`, up to 280 × 180 and 32 KiB) per window, followed by `remote_app_snapshots_done`. Capture concurrency is bounded to one batch at a time on the Host, skips minimized/protected/elevated windows cleanly (`image: null`) without bypassing OS protection, and re-verifies authorization before and after each capture. Older Hosts omit `remote_app_snapshots`; clients skip snapshot requests and render placeholders.
  - `RemoteAppEntry.app_id` and `RemoteWindowInfo.window_id` are opaque Host-issued identifiers. Clients never supply raw file paths, executable names, or command-line arguments.
- **Single-application session** (`hello.session = { "kind": "remote_app", "target": { "mode": "launch", "app_id" } | { "mode": "attach", "window_id" }, "stream_id": optional u16 }`):
  - Every attached or launched independent main window uses its own connection and session (ADR-0002), with a unique `stream_id` in `1..=65534`.
  - Owned menus and child dialogs belong to their main window's session and never create an additional session or connection.
  - `welcome.remote_app`: `{ "session_id", "stream_id", "window", "audio_isolation", "disabled_features", "read_only" }`.
  - Video uses `start_stream` with `CaptureTarget::Window { hwnd, pid, include_popups }` and the bound `stream_id`. The Host validates `hwnd`, `pid`, and `stream_id` against the bound window and never falls back to full-desktop capture.
  - Desktop and window sessions negotiate the optional `local_synced_cursor` capability independently in Hello and Welcome. It defaults to false. A controlling client can request `start_stream.cursor_mode = "local_synced"` when the capture backend can hide its pointer. Viewers, game and relative input, and peers without support use the default `"remote_only"`. After negotiation, send `set_cursor_mode` with `stream_id` and `cursor_mode` on the control channel to update the existing stream. This preserves the encoder, input epoch and scene state. A picture-ready notification never requests takeover.
  - On whole video frames, flag bit 3 marks capture with the Host cursor enabled for desktop (ID 0) and window streams (IDs 1–65534). Audio packets use this bit independently. With `local_synced_cursor` negotiated, hide the local pointer only after a marked frame from the current generation is presented. A queued request, a decoded frame or a `video_stream_status.cursor_mode` report can precede presentation or describe a dropped frame. Missing or unconfirmed cursor metadata keeps the local pointer visible.
  - A running stream can report its effective `video_stream_status.cursor_mode`. A backend that rejects suppression reports `"remote_only"`. Single windows additionally require this mode for the displayed `window_epoch` before hiding the local pointer.
  - A running window stream can carry `video_stream_status.window_epoch` after the Host has locally sent the new keyframe. This optional field confirms local send only. The Client must independently decode a frame from that epoch before displaying it or sending input with the matching `video_epoch`. Older readers ignore the field. Desktop streams omit it.
  - A move with unchanged extent updates the coordinate mapping. A resize retires the prior capture until a new keyframe is sent. The Host discards a click if activation or cursor placement changes its mapping.
  - Input uses `input_event` with `InputTarget::Window { stream_id }`. Coordinates map strictly within the bound window (and active owned popups/dialogs), verified against focus and occlusion before injection.
  - Audio uses `start_audio_stream` with `AudioCaptureMode::ProcessLoopback { pid }` and the bound `stream_id` only when the Host confirms `audio_isolation = { "status": "available", "pid" }`. If several independent main windows share the same process or process loopback is unavailable, the Host stays silent (`audio_isolation = { "status": "unavailable", "reason" }`) and never falls back to `SystemAll`.
  - Unisolatable capabilities (text/file/image clipboard, gamepad, virtual display) are disabled and reported in `disabled_features`.
  - Lifecycle messages: `remote_app_state` (Host push), `remote_app_focus`, `remote_app_resize`, `remote_app_move`, `remote_app_takeover`, `remote_app_quit` (requires `confirm: true`; sends graceful close to preserve save prompts), and `remote_app_quit_result`.
  - Disconnecting stops media streams and releases held input while keeping the remote application running.

### 12. Remote Power and Wake-on-LAN
- `capabilities.power` (absent means `false`) is negotiated independently in Hello and Welcome. The Host returns it only for a long-term paired app client when this Host can attempt power actions; temporary guests and paired browsers never see it. Older Hosts omit it and clients hide the control.
- A power request is a one-shot connection: Hello with `session: { "kind": "power", "action": "shutdown" | "sleep" }`. The Host authorizes the credential against its saved paired app clients only (never temporary sessions or paired browsers), pre-flights the system call, and answers once with `power_result: { "accepted": bool, "reason": optional string }`. `accepted: true` is sent before the Host acts, so the disconnect that follows is expected. A refusal carries a stable reason code: `power_permission_denied`, `power_unsupported`, or `power_failed`. Sleep follows the Host's sleep configuration on macOS (`pmset`) and Linux (`systemctl suspend`); on Windows it requests S3 sleep only (`SetSuspendState`) and may fail on modern-standby-only machines.
- Physical network interfaces are reported in `welcome.physical_interfaces` and `pair_response.physical_interfaces` as `{ "name", "mac_address", "kind" }` (`ethernet` | `wireless` | `other`), with `mac_address` as lowercase colon-separated hex. Only physical adapters are included: loopback, tunnel/VPN and virtual interfaces are excluded. Clients record them at pairing and refresh them on every connection, then use them for wake-on-LAN (a magic packet sent from the client's own physical interfaces to their subnet-directed broadcasts). Older Hosts omit the field and clients treat it as unknown.
