# Linux Host: Headless Terminal and KDE Wayland Sharing Preview

Support for this platform is a preview. The Linux build reuses DeskPane's device pairing, pinned TLS identity, iroh QUIC, LAN discovery, device revocation and independent terminal protocol. Desktop sharing is off by default. Screen sharing has been verified on KDE Wayland on Debian 13, and on SteamOS with an isolated virtual output. Sharing a real SteamOS display has not been verified yet.

In the Linux archive, `./deskpane --host` selects the Host CLI without initializing the GUI. The `./deskpane-host` symlink accepts the same options as earlier packages. Launching `./deskpane` alone opens the client. Its **Remote access** page runs a Host for as long as the application runs. On KDE Wayland it can share the desktop as well, see [Sharing from the Application](#sharing-from-the-application).

## Capability Matrix

| Capability | Current Linux build | Notes |
| --- | --- | --- |
| Run in the foreground as an ordinary user | Supported | Needs no root and installs no system service |
| Start without `DISPLAY` / `WAYLAND_DISPLAY` | Supported | The default start and the terminal path do not connect to a display server, PipeWire or capture devices |
| Direct TLS, iroh, Ticket, mDNS | Supported | Same implementation and protocol as the Windows Host |
| Pairing, device tokens, revocation | Supported | Device identities for iroh and TLS are still stored separately |
| Independent PTY terminal | Supported | One shell and one independent connection per tab, without using the graphical control slot |
| Chinese and other UTF-8 input and output | Supported | The protocol carries raw PTY bytes without converting the encoding locally |
| Resizing, reconnecting, bounded replay | Supported | Uses the existing 30-second retention and 256 KiB output buffer |
| Granting and revoking terminal access | Supported | Pairing does not include terminal permission by default. It is checked again on open, on resume and when the policy changes |
| Process tree cleanup | Supported | Closing, shell exit, expired retention or revocation ends the processes in the same PTY session, including background jobs in their own process groups. Depends on a readable `/proc` and permission to signal the processes |
| Root shell | Refused | Privileges are not dropped automatically. Run the Host as an ordinary user |
| Display enumeration | Empty list by default | After consent, only the one display chosen by the user is returned. Without a logical size, only a video canvas is provided and input is off |
| Keyboard and mouse input | Experimental | Granted per device in the application or with local `--share-input`, with both keyboard and pointer granted through the RemoteDesktop portal. Video must be running |
| Plain text and PNG clipboard sync | Experimental | Requires local `--share-input --share-clipboard`, a controlling session, active video and an unlocked KDE Wayland desktop with data control. PNG also requires a negotiated image grant |
| Screen capture, video encoding | Experimental | Only for iroh devices with a local grant, one at a time. Display chosen in the portal, PipeWire, H.264 software encoding |
| Output mix | Experimental | Only with local `--share-audio` consent, 48 kHz stereo, 5 ms Opus, no single-process capture |
| Single-application access | Not supported | Linux windows are neither enumerated nor attached |

`--mock-desktop` is only for protocol and automated tests. It simulates displays, input and clipboard in memory, does not represent real graphical control on Linux and should not be used to start an everyday Host.

## Building

By default SteamOS 3.9 does not have complete C headers or GCC. Do not turn off read-only protection or modify the system just to build. Use Rust in the user's home directory with matching SteamOS development packages, or build on an ordinary Linux machine with Rust and the GCC/libc development packages installed.

```bash
cd host
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0
export CARGO_BUILD_JOBS=2
cargo build -p deskpane-host --locked
cargo test -p deskpane-host --test terminal_integration --locked
```

Release packages are produced by [Cut Release](../README.md#releasing) with `scripts/package-linux.sh`. It links with Zig against glibc 2.31, so the result does not depend on the distribution version of the build machine. The glibc shipped with SteamOS 3.x satisfies the requirement.

To only see the capabilities declared by the current binary:

```bash
./target/debug/deskpane-host capabilities
```

Enter `status` in the running console, or call `HostRuntime::status().await` in a sharing interface, to read the control switch, the device ID of the control connection, the numbers of connected terminals and of terminals waiting to be resumed, the current capabilities and the stream states `portal_video_active` and `portal_audio_active`. A stream is marked active only after the first encoded packet has arrived. The snapshot contains no tokens, pairing codes or terminal content. `capabilities` only queries what the build and the running user can do and does not mean that a connection exists.

The default state directory is `$HOME/.deskpane`, or `DESKPANE_STATE_DIR` if it is set. The application uses the same one, so devices keep working when you switch between them. Only if that directory has no pairings and `$HOME/.deskpane/Host` of an earlier version does, the application keeps using the latter. It does not start a Host while the state cannot be read. Automated tests and temporary trials should always pass a new `--state-dir` so that they never touch real pairing identities.

## Trying It on Loopback

The following example only listens on the loopback address and uses a temporary state directory and a fixed test pairing code. Do not use a real pairing code on a network reachable by unauthorized devices.

```bash
STATE="$(mktemp -d)"
# Keep the smoke test on loopback: disable iroh, relay and mDNS for this state.
printf '%s\n' '{"enabled":false}' > "$STATE/iroh.json"
./target/debug/deskpane-host \
  --state-dir "$STATE" \
  serve --listen 127.0.0.1:39450 \
  --open-pairing --pairing-code 482913 \
  --print-ready-json
```

After a client on the same machine has started pairing, check the verification code in the Host console and enter `approve`. Then look up the device ID. If the Host is stopped, separate subcommands can grant terminal permission:

```bash
./target/debug/deskpane-host --state-dir "$STATE" devices
./target/debug/deskpane-host --state-dir "$STATE" terminal allow <client-id>
```

The output of `devices` contains device tokens. Keep it secret and never paste it into logs or tickets. If the Host is running in the foreground, separate subcommands do not tell it to reload its state. Enter the commands directly in its console instead:

```text
devices
terminal allow <client-id>
terminal deny <client-id>
revoke <client-id>
quit
```

`terminal deny` and `revoke` immediately end all terminals of that device, both connected and retained after a disconnect. `control off` pauses remote control and closes all terminals. After control is enabled again, existing terminals do not come back by themselves. The client has to create new ones or reconnect.

If saving the state fails, revoking and pausing still take effect on this Host and close running terminals. The running Host tries to save them again every second, and repeating the command reports whether that works. A restart before they are saved loads the old permissions. Fix the storage problem and confirm that the policy was saved before restarting.

Several processes may use one state directory, for example a running `serve` and a one-shot `revoke` or `terminal` command. Every change is applied to the latest saved state under a short lock on `host_state.lock`, so processes do not undo each other's changes. A running Host reads the saved state for every new connection and checks it once per second. A revocation, a new pairing or a withdrawn permission saved by another process therefore also ends the affected open sessions, while other devices stay connected. On-demand mode below is stricter and refuses a `revoke` from another process, and another process cannot pair an already paired device again. If the saved state cannot be read, the Host refuses new connections. All processes that share a state directory must run a version with this behavior, so update and restart a running Host first.

The shell comes from `$SHELL`, or `/bin/sh` if it is not set. It runs as the same ordinary user as the Host. This **is not operating system account isolation**: an allowed terminal can read every file that this user may read. Do not grant terminal permission to devices that only need to watch the screen or need other limited capabilities.

## SteamOS Desktop Mode and Gaming Mode

The required desktop components were confirmed on SteamOS 3.9.5: KWin Wayland, PipeWire/WirePlumber, XDG Desktop Portal and its KDE backend. No VA-API driver package for AMD was found, so AMD hardware encoding cannot be claimed to work. The consent paths of Gaming Mode and Desktop Mode must not be mixed.

### Experimental Sharing in Desktop Mode

#### Sharing from the Application

1. Start `./deskpane` from the KDE Wayland session, not from Gaming Mode or through Steam, and turn on **Allow remote control** under **Remote access**. Quit any other Host first. Both use TCP port 39450 and the same state directory.
2. Pair the device with a connection code or from its list of computers on the local network. Pairing alone allows nothing. Choose **Allow screen** or **Allow keyboard and mouse** for it. The second includes the first.
3. When the device opens the desktop, KDE asks which screen to share. Choose an existing one and, if you wish, allow restoring it later. Until then the device sees nothing. Without an answer the request ends after 90 seconds.

Every device has its own grants and its own saved consent. Only one device uses the desktop at a time. Removing a grant, unpairing or pausing ends an open request and a running session of that device at once. After resuming, or with the grant that is left, it can connect again. A changed grant is another combination of permissions, so KDE asks again. Pairing a device again starts without grants.

The page says why the desktop is not available, for example in Gaming Mode, on X11 or on another desktop. Terminals and file transfer do not need it. Clipboard sync, audio and choosing between several screens are not offered here yet.

**Approving once.** Someone has to be at the computer for the first consent. After that there are two ways to connect without another question, also after a reconnect, a restart of DeskPane or of the system:

- KDE can restore the consent of the last session. The Host keeps it when a connection breaks or fails on the way. Changing the grants of a device, pairing it again or declining a request needs a new consent.
- **Always allow** on the same page asks KDE not to ask at all for devices that may use keyboard and mouse. It writes one entry for DeskPane to the permission table that Plasma provides for this (`kde-authorized`), only after you confirm it. **Ask again** ends a running desktop session at once, then removes the entry and the saved consent of every device. If something could not be removed, the page says so and offers to try again. The Host also tries again by itself, once a minute and after a restart. Until everything is removed, no device can open the desktop. `flatpak permission-remove kde-authorized remote-desktop io.github.spacedragon.DeskPane` removes the entry as well. The page notices that when the next session opens or remote access is turned on again. View-only sessions do not use this table. KDE asks for them once and can restore that.

Neither replaces pairing or the grant of a device. The entry applies to the identity `io.github.spacedragon.DeskPane`, never to unidentified programs. Programs of the same user are not isolated from each other on Linux, so another one could claim this identity. With the entry, it could then share the desktop without a question.

KDE stores permissions for an application identity. Without help it derives that from the way a program was started, so a consent given to one start was unknown to the next. The Host therefore registers as `io.github.spacedragon.DeskPane` with the portal, in the application and on the command line. The portal requires a valid desktop entry of that name. If neither the system nor the user has one, the Host writes a hidden one to `~/.local/share/applications/io.github.spacedragon.DeskPane.desktop`. It names no program, so an update or a move cannot invalidate it. A `deskpane.desktop` of your own is neither used nor changed. If the portal rejects the entry, the page names the file and what to do. Without the registry (xdg-desktop-portal before 1.20) sharing works as before, but KDE may ask more often. **Always allow** is not offered then, and the page says why.

**Stop sharing** in Plasma ends the session, but to the Host that looks like a portal that failed. The saved consent stays. Remove the grant of the device or choose **Ask again** to withdraw it.

**After a start.** The application turns remote access on again if you had left it on. After you pause or stop it, it stays off until you turn it on again. If another program uses the port, DeskPane says so once and does not try again by itself. It is off at first. DeskPane does not start with the system by itself.

Behavior after locking the screen, after a restart of the system and when screens change has not been verified.

The state directory has to belong to you, and nobody else may be able to write to it. New ones are created that way. If `~/.deskpane` or `~/.deskpane/Host` of an earlier version can be changed by others, the Host makes it private at the next start. It does not change a directory that you chose with `DESKPANE_STATE_DIR` or that is a link, and says that it is not safe instead.

Earlier versions of the application kept their pairings in `~/.deskpane/Host`. They are used as long as `~/.deskpane` has none. If both have pairings, the application uses `~/.deskpane` and names the devices that have to pair again. It does not merge or remove anything.

While the application's Host runs on a supported desktop, it holds the same exclusive lock as the on-demand mode below. A `revoke` from another process is refused. Use the application instead.

#### On-Demand Sharing and Restored Consent

The Host starts first and keeps listening. It requests screen sharing only when a paired device enters the desktop. If the system allows it, the display does not have to be chosen again after a reconnect or a Host restart. Pair with an ordinary `serve` first and stop that Host. Then start on-demand mode from a terminal in the KDE Wayland session and keep the terminal open. The client must also be updated to a version that supports this feature.

```bash
python3 -I scripts/start-deck-host.py --list
python3 -I scripts/start-deck-host.py --host ./deskpane-host --share-with "$PAIRED_IROH_ID"
```

The [launcher](../scripts/start-deck-host.py) works on Steam Deck and other KDE Wayland desktops. `--list` only prints IDs and names of paired devices. Do not use the output of the ordinary `devices` command as a log, because it contains pairing credentials. By default the launcher passes `--no-relay`, so relays are not used whatever `iroh.json` in the state directory says. Add `--allow-relay` when a relay is needed. TLS only listens on loopback by default, which `--listen` can change. The launcher does not pair, does not grant terminal permission and does not change the network configuration. The equivalent direct command is:

```bash
deskpane-host serve --listen 127.0.0.1:39450 --share-with "$PAIRED_IROH_ID" --on-demand --no-relay
```

1. The default is view only. On the Mac choose **Network video** (网络视频) and **Open desktop** (进入桌面). The first time, check the request in KDE, choose an existing display and, if you wish, keep the option to allow restoring later. Do not choose a new virtual output. If control is needed, the person starting the Host also adds `--share-input`. To share the entire default output mix, add `--share-audio`. Keyboard and mouse still need the system's consent.
2. Disconnecting ends this portal session together with its media and input. The Host keeps listening. The next time the desktop is entered by hand, also after a Host restart with the same command, the Host first asks the system to restore the consent. The system may ask for confirmation again. Without a valid token, consent is requested normally. A denial, a session closed early or a timeout ends the attempt. Only the next manual click tries again. Background retries never request consent.
3. In the Host console, `status` shows the stream states. `stop-share` stops sharing and forbids this process to start it again, but keeps the saved restore credential. `forget-share` also deletes the restore credential of this device and keeps the pairing. Restart the Host to enable sharing again. `control off` also closes terminals and pauses control persistently. After `control on`, on-demand mode still needs a restart. `revoke <iroh:full-ID>` revokes pairing, terminals and sharing. While the Host is running, revoke in its console. A `revoke` from another process is refused and saves nothing. Pairing again invalidates the old consent. If a saved consent could not be removed at once, the next Host on this state directory removes it. `quit` exits and keeps a restorable credential. KDE still manages the permission on the system side. To withdraw it completely, also revoke it in the system. If the portal closes first, the credential is kept, and the next manual click can restore the session.
4. Older clients do not send an explicit desktop request. Use the single-use mode below for them. An ordinary `serve` still does not enable the desktop.

**Consent boundary.** The helper starts only if the iroh peer public key, the pairing credential, the locally chosen identity, the global control switch, an explicit `session.kind=desktop` and the video capability all match and the single control slot has been obtained. Discovery, probing, pairing, terminals and connections that omit the desktop intent never trigger the portal. The Host waits for consent for at most 90 seconds and sends a handshake Ping with sequence number and time zero every 3 seconds. The client keeps its 6-second silence timeout and waits at most 95 seconds in total. The actual capabilities are returned in Welcome after consent.

**Token.** With [ScreenCast v4+](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html), persistence is requested only in SelectSources. With control, `persist_mode=2` and the optional restore token are passed only in SelectDevices of [RemoteDesktop v2+](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html). If the version is too old or cannot be confirmed, consent is given once per use. Only a single display is requested. No restore credential is saved for an unknown source or when control was not actually granted. The idea of requesting consent on demand and restoring it was informed by the Portal instructions of [uu-remote-linux](https://github.com/VallierDev/uu-remote-linux) (GPL-3.0). The code is an independent implementation. Only **Always allow** above changes the system's permission table.

Each paired device keeps only one combination of permissions. The credential is bound to the current user, the Host identity, the pairing, the type of display source and the input/audio options. The system identifies the specific display. The first request after changing the combination discards a record that does not match. The state directory must not be writable by other users. The `portal/` directory is accessible only to its owner, locked exclusively by one process, and its files have mode 0600. The token is a local secret in plain text. Do not copy, commit or back it up. The record is handed to the helper through an anonymous pipe and stays in place until the portal has answered. Only after Start succeeded and passed validation is the token that the system explicitly returned this time written atomically, even if its bytes equal the previous one. If the system returns none or the request is declined, the record is deleted. The portal accepts every token once. An attempt that fails after the portal has taken the token may therefore still require consent again.

**Verified.** On 2026-12-17, on a Steam Deck (SteamOS 3.9.5, KWin and KDE Portal 6.7.3, xdg-desktop-portal 1.22.1) with an isolated KWin virtual output, view-only mode and mode with keyboard and mouse allowed were tested with the real KDE consent dialog and a local QUIC probe. The first approval, three reconnects and a Host restart all delivered a first frame of a still picture, and reconnects and the restart showed no dialog. An invalid token, a changed combination of permissions and `forget-share` led to a new confirmation. After `stop-share` and `revoke`, requests were refused without a dialog. When the connection was cancelled or the pairing revoked while waiting for consent, the dialog closed at once. After a client crash it closed after about 30 seconds. Not verified yet: a real display, the picture on a client on another machine, actual delivery of keyboard and mouse events, audio, and restoring after a system reboot.

#### Single-Use Sharing

Use this only on a dedicated test desktop, after iroh pairing and with permission to share. Check the `iroh:` ID of the target device, stop any existing Host and start from a KDE Wayland session. The loopback-only configuration above disables iroh and cannot carry graphical streams. `--listen` only restricts TLS. With iroh enabled, the Host also binds UDP, publishes discovery information and by default connects to a relay.

```bash
./target/debug/deskpane-host --state-dir "$STATE" serve --share-with "$PAIRED_IROH_ID"
```

- By default only one display is requested. It must be chosen and approved in the local portal. Denial, timeout, a missing pairing, a global pause, a mock backend, root or an environment other than KDE Wayland prevents sharing. Remote messages cannot start local consent. For terminals only, use an ordinary `serve`.
- `--share-input` requests keyboard and pointer permission from RemoteDesktop. Input is enabled only if both are granted and an explicit display source with a valid logical size is returned. It uses the portal's logical coordinates and evdev key codes. Device token checks, video visibility and the input release mechanism stay in place. Single windows and relative mouse are not supported.
- `--share-clipboard` allows **bidirectional plain text and PNG from the whole desktop** for this device. Add it alongside `--share-input` to either the launcher or the Host CLI. Input alone leaves sync off. There is no separate clipboard consent dialog. The peer must enable sync and both global and device permissions must allow it. Copies from other applications can expose secrets.
- The Portal Host needs active video, control, an unlocked KDE Wayland desktop, exactly one seat and a supported Wayland data-control manager. Terminal-only, headless, X11 Host and Gaming Mode sessions do not offer sync. An [X11 or Wayland client](linux-client.md#clipboard) can connect to the Wayland Host. Unavailable Wayland access leaves sync off.
- **Text** must be valid UTF-8, at most 64 KiB, without NUL. When sending text to the client, the Portal Host skips an update if its full JSON payload exceeds 128 KiB after escaping. The session stays open. This applies only to outgoing clipboard text.
- **PNG** requires both peers to negotiate image support, live clipboard permission updates and control state. A current image grant is also required. The limits are 32 MiB per PNG, 33,177,600 pixels total and 16,384 pixels per side. Use **Copy Image** to offer `image/png` without a text alternative. See [format selection on X11 and Wayland](linux-client.md#clipboard). The Host ignores file lists and the primary selection. Clipboard sync does not transfer files.
- If a peer lacks live clipboard permission updates, you may need to reconnect after permissions change.
- Losing control, stopping video, disabling sync, locking the screen or disconnecting drops clipboard access. An unknown lock state or loss of the lock service blocks access until the current service confirms that the desktop is unlocked. Revocation cancels pending work but cannot recall bytes already sent. A new grant does not replay copies made while access was off. **Copy again after access returns.** Rapid copies may supersede unfinished reads. Without a clipboard manager, content owned by DeskPane may disappear when sharing ends.
- `--share-audio` is itself the local consent to share **the entire default output mix**. It selects the `.monitor` of the output through `pactl` and shows no separate audio dialog. The mix may contain sound from other applications and cannot be filtered by process. Without the option, no audio provider is created.
- Video and audio start only after the respective stream has been requested. Sharing is valid only for a single control connection of the given iroh identity. Disconnecting, pausing, revoking, pairing again or closing the portal all end the consent. To share again, restart and confirm locally. Independent terminals connect and resume according to their own policy.
- `HostRuntime::share_linux_desktop` is the local entry point that a sharing application calls before it starts listening. The Host can run on its own without another desktop UI. The portal process communicates with the Host through anonymous pipes and opens no network port. The default headless path does not start this process.
- The environment needs `/usr/bin/python3`, PyGObject, GIO, the GStreamer components for PipeWire, video conversion, H.264 parsing and appsink, `/usr/bin/ffmpeg` and libx264. Audio also needs a Pulse compatibility layer, `pactl`, pulsesrc and opusenc. The Rust build itself does not link these desktop libraries.
- It currently uses software H.264 at up to 1280×800 and 30 fps with a target of 3.5 Mbps. HEVC recovery, adaptive bitrate, single windows and hardware encoding are not supported. Screen lock, switching outputs, scaling and reconfiguring the desktop are not verified. After the portal or media process has ended, check `status`. Other capture sources are not tried automatically.

### First Frame, Still Pictures and Backpressure

- **Still pictures.** KWin stops delivering frames while the picture does not change, and the first frame still carries the old timestamp of the last repaint. The capture pipeline therefore has no clock and limits the rate by arrival time. KWin delivers frames on a 60 Hz grid, so intervals alternate between 50 ms and 17 ms. The limiter therefore allows one late picture to catch up, while the average still does not exceed the target frame rate. `pipewiresrc` repeats the last frame every 1.5 frame periods to push out the first and last frame held in the encoder and parser. After the same picture has been encoded 10 times and its quality has settled, this drops to once every 0.4 seconds, only to keep the 1-second capture liveness lease. It returns to normal as soon as the picture changes.
- **Backpressure.** The capture helper allows at most 3 frames that are being encoded or waiting to be sent, one of which is always held by the parser. For every frame it completes or drops, the Host returns one credit through an anonymous pipe. Without credit, raw pictures are dropped **before encoding**, so the reference chain stays intact.
- **Key frames in flight.** If a queue still overflows or a later frame expires, only the tail of the chain is cut and the next key frame is awaited. A key frame being transmitted is not reset. If the client has already seen a later frame fail, the generation changes only after the key frame has been delivered. A timeout of the key frame itself, an explicit resync request from the client, a disconnect, a revocation and a desktop switch still cancel immediately as before.
- **Latency spikes.** If the external encoder loses any frame, it has to restart and change the generation. On Linux, later frames therefore have the same acknowledgement deadline as key frames, 650 ms to 1.2 s. When the flight is full, later frames and periodic key frames both wait at most another 650 ms, with the write deadline counted separately. While waiting, no credit is returned, so new pictures do not pile up. The limits for bytes and frames in flight are unchanged. A longer interruption still changes the generation and recovers from a new key frame. A late acknowledgement is not counted in the four counters such as `expired` and `timeouts`. When troubleshooting, look at generation changes instead.
- **Pacing.** Linux key frames are written over about 66 ms, with a peak no higher than the existing limit of 24 Mbps. Within a generation the client allows only 200 ms for a whole frame. Pacing derived only from the 3.5 Mbps target would make larger key frames time out.

**Gaming Mode** uses Gamescope. This backend refuses recognized Gamescope sessions and does not try XTest, virtual input devices or other ways around it. Permissions and results from Desktop Mode do not carry over to Gaming Mode.

### Locating Failures When Sharing Starts

Set `DESKPANE_PORTAL_DIAGNOSTICS=1` for the Host process only in the next test that already has local consent. The launcher should consume the two output streams separately. Standard output is only for local parsing of the ready information and must not be written to disk. From standard error, keep only the stage and result fields that start with `deskpane-portal `, and record the exit code of the process separately. Discard other lines, and do not store raw logs, request parameters, response dictionaries, pairing information, device identifiers, window content or media data. Diagnostics are off by default.

| Stage | What can be concluded |
| --- | --- |
| `CreateSession`, `SelectSources`, `Start` | According to [Request.Response](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Request.html#org-freedesktop-portal-request-response), 0 means the step succeeded, 1 means cancelled and 2 means ended otherwise. Without a result code, a closed dialog does not tell the outcome |
| `persistence` | `request` is a first request, `restore` an attempt to restore, `unsupported` means that the required version could not be confirmed, and `issued` and `none` say whether the helper has a credential to hand over. An attempt to restore does not mean that the system skipped confirmation or that writing to disk succeeded |
| `source_encoding`, `source` | Only the wrapper category and the source class are recorded. If a single stream is returned for the single-display request and its source is missing or an integer zero, only the video of the granted node is kept and keyboard and mouse are refused. Windows, virtual displays, other unknown values and wrong types are all refused. Audio always needs separate local consent |
| `session closed` | If the close signal arrives before the startup handshake, `portal_session_closed` is returned. The portal may close the session before it returns the request result, so this does not prove that the user cancelled |
| `stream video_only_canvas` | [ScreenCast.Start](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html) may omit the logical size. In that case only a 1280×800 canvas with proportional borders is used, without keyboard and mouse input. An explicitly invalid size or several streams still fail |
| `handshake` | There are fixed error classes for no packet from the helper, a truncated header or body, an invalid header, an invalid body, an abnormal size, a timeout and a failure reported by the helper itself |
| `host handshake_ok` to `host ready` | In single-use mode the first packet has been parsed, and the listeners are checked next. On-demand mode listens first, so ready does not mean that the portal has started. `tls_failed`, `iroh_failed` and `share_closed` can be told apart. Ready does not mean that video has been received |
| `pipewire`, `pipeline`, `video first_packet` | Only after a remote video request does the helper obtain the file descriptor, ask the pipeline to play and write the first encoded packet. `media failed` means a failure in the media stage. Decoding and display on the client have to be checked separately |

### Verification Without Touching a Real Desktop

CI runs the following tests on Linux. To run them yourself, change to `host/`. The first uses only a new private D-Bus and a mock portal. The others explicitly select multimedia cases that are normally skipped. They use temporary identities, an isolated HOME, synthetic GStreamer data and loopback QUIC without a relay. Do not run the portal helper script directly.

```bash
timeout 15 env -i PATH=/usr/bin:/bin /usr/bin/python3 -I crates/deskpane-host/tests/linux_portal.py
cargo test -p deskpane-host --lib --locked linux::tests::synthetic_portal_media_over_local_quic -- --ignored --exact
cargo test -p deskpane-host --lib --locked linux::tests::on_demand_reconnects_show_a_first_picture_each_time -- --ignored --exact
cargo test -p deskpane-host --lib --locked linux::tests::granted_devices_take_turns -- --ignored --exact
```

The mock portal covers consent, partial consent, cancellation, other endings, a missing optional size, an invalid size, passing file descriptors, a simulated pipeline startup failure and the method parameters for keyboard and mouse. The GStreamer and FFmpeg components listed above are required. The synthetic media test checks H.264 IDR frames, embedded parameter sets, Opus datagrams, revocation and stream states. The on-demand test checks that the first and the following frames of every reconnect belong to the same generation and that background requests do not start the helper. The last one checks that devices with a grant take turns and that one without is refused. None of these tests read a real screen, audio or clipboard or inject events into the user's desktop.

From the repository root run `scripts/test-linux-consent.sh` to check consent with the real portal of KDE. It creates a private home, runtime directory, D-Bus session, permission store and virtual KWin compositor, and starts all of them a second time to stand for a restart. It covers the first question, **Always allow**, restored consent, a failed attempt and withdrawing. The script requires KWin with virtual output support, xdg-desktop-portal 1.20 or later with its KDE backend, PipeWire and WirePlumber, and the media components above.

From the repository root run `scripts/test-linux-clipboard.sh` for native text tests. It creates a private home, runtime directory, D-Bus session, virtual KWin compositor and nested Xwayland server. It also checks a headless environment and uses a synthetic portal with a temporary pairing and simulated input and lock grants to exercise the Host over loopback QUIC. The script requires KWin with virtual output support, Xwayland, xauth, xdotool, GTK 3 with Python GI, and the synthetic media dependencies above. The GTK entry uses the Ctrl+V binding on Wayland and receives X11 key events on Xwayland. These tests do not approve any real portal requests. They are not part of CI, because the runner has no KWin with virtual outputs.

Use `scripts/test-linux-clipboard.sh --image-checks` for native PNG cases, loopback transfers with X11 and Wayland clients, lock and permission changes, text-only negotiation, and unavailable or headless client cases. The text-only case disables image support on the test client. It does not verify compatibility with older releases. The simulated portal and virtual displays do not establish behavior on physical desktops or hardware, across machines, in multiple windows or with two devices active concurrently.

## Test Scope and Remaining Risks

The terminal integration tests drive the complete protocol handling over in-memory duplex streams or real sockets. They cover a real PTY, Chinese text, sizes, isolation between tabs, reconnecting, output sequence numbers, replaced connections, explicit closing, exit, expired retention, revocation, paused control, capacity limits and process tree cleanup. TLS, iroh and LAN discovery have their own integration tests. Cases that depend on multicast, a public relay or GStreamer are skipped by default.

Not verified yet are public relays, long periods of high load, reclaiming orphaned shells after the Host is killed with `SIGKILL` or crashes, reclaiming descendants that leave the original PTY session with `setsid`, system services and user session lifecycles, and interactive acceptance of KDE screen, audio, keyboard and mouse and Gaming Mode on a real SteamOS device.

## Remote gamepad preview

The Host user needs write access to `/dev/uinput`. Check with `test -w /dev/uinput` in that user's session. If access is missing, use your distribution's input device policy. Avoid granting everyone write access or running the Host as root.

Pair the current macOS or Windows shared client. In the Host panel choose **Allow gamepad** for that device, then reconnect. For a headless installation use `deskpane --host devices` and `deskpane --host gamepad allow CLIENT_ID` with the same profile. Use `gamepad deny CLIENT_ID` to revoke access. Pairing alone never grants gamepad control.

Start a live desktop with control enabled and focus the session on the client. Check for **DeskPane Gamepad** in Steam's controller settings. Test buttons, sticks and triggers, then unplug the physical controller or switch to view-only and verify removal. The virtual device is system-wide. This preview supports one controller and does not forward rumble.
