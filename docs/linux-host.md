# Linux Host: Headless Terminal and KDE Wayland Sharing Preview

Support for this platform is a preview. The Linux build reuses DeskPane's device pairing, pinned TLS identity, iroh QUIC, LAN discovery, device revocation and independent terminal protocol. Screen sharing has been verified on KDE Wayland on Debian 13, and on SteamOS with an isolated virtual output. Sharing a real SteamOS display has not been verified yet.

In the Linux archive, `./deskpane` opens the application and enables remote access by default. On KDE Plasma (Wayland), open **Remote access → System sharing** and click **Set up** once for this computer so paired devices can view and control the desktop without a dialog on reconnect, app restart or reboot. System sharing from the application currently shares the desktop and keyboard/mouse input, not audio or clipboard. `./deskpane --host` (or the `./deskpane-host` symlink) selects the Host CLI without initializing the GUI.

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
| Terminal access | Supported | [Included in pairing](pairing.md). Checked again on open, on resume and when the policy changes |
| Process tree cleanup | Supported | Closing, shell exit, expired retention or revocation ends the processes in the same PTY session, including background jobs in their own process groups. Depends on a readable `/proc` and permission to signal the processes |
| Root shell | Refused | Privileges are not dropped automatically. Run the Host as an ordinary user |
| Display enumeration | Empty list by default | After **System sharing** is set up in the app (or after CLI portal consent), only the shared display is returned. Without a logical size, only a video canvas is provided and input is off |
| Keyboard and mouse input | Experimental | Enabled once **System sharing** is set up in the app, or with CLI `--share-input`, when both keyboard and pointer are granted through the RemoteDesktop portal. Video must be running |
| Plain text and PNG clipboard sync | Experimental | Not enabled in app mode yet. In CLI mode, requires local `--share-input --share-clipboard`, a controlling session, active video and an unlocked KDE Wayland desktop with data control. PNG also requires a negotiated image grant |
| Screen capture, video encoding | Experimental | In app mode, available to every device paired with a connection code once **System sharing** is set up; in CLI mode, for the given iroh device. PipeWire, VA-API H.264 with software fallback |
| Output mix | Experimental | Not enabled in app mode yet. In CLI mode, requires local `--share-audio` consent, 48 kHz stereo, 5 ms Opus, no single-process capture |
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

Both `deskpane --host` and `deskpane-host` default to `serve`. Starting either one leaves pairing closed, even with no stdin. Use the interactive `pair` command or explicitly start with `serve --open-pairing`. The test option `--pairing-code` also opens pairing. The compatibility options `--auto-approve-pairing`, `approve` and `deny` are unnecessary. Keep the console and its logs private.

For an old ID containing spaces or special characters, copy the exact quoted `client_id` JSON string from `devices` into the running console, for example `revoke "old device"`. This ends that device's sessions. The command never uses just the first word as the ID.

The default state directory is `$HOME/.deskpane`. Automated tests and temporary trials should always pass a new `--state-dir` so that they never touch real pairing identities.

## Trying It on Loopback

The following example only listens on the loopback address and uses a temporary state directory and a fixed test pairing code. Do not use a real pairing code on a network reachable by unauthorized devices.

```bash
STATE="$(mktemp -d)" || exit 1
# Keep the smoke test on loopback: disable iroh, relay and mDNS for this state.
printf '%s\n' '{"enabled":false}' > "$STATE/iroh.json" || exit 1
./target/debug/deskpane-host \
  --state-dir "$STATE" \
  serve --listen 127.0.0.1:39450 \
  --open-pairing --pairing-code 482913 \
  --print-ready-json
```

Enter the code on the test client to complete pairing. For everyday use, type `pair` for a fresh random code. The default and maximum lifetime is 300 seconds. `--auto-approve-pairing` remains accepted for older scripts. The device can now [use the terminal](pairing.md). Look up device IDs with:

```bash
./target/debug/deskpane-host --state-dir "$STATE" devices
```

The output of `devices` contains device tokens. Keep it secret and never paste it into logs or tickets. If the Host is running in the foreground, separate subcommands do not tell it to reload its state. Enter the commands directly in its console instead:

```text
devices
revoke <client-id>
quit
```

`revoke` immediately ends all terminals of that device, both connected and retained after a disconnect. `control off` pauses remote control and closes all terminals. After control is enabled again, existing terminals do not come back by themselves. The client has to create new ones or reconnect.

`revoke` is for paired devices. A browser that uses a [session key](web-client.md) is not paired. `session-end` ends its access, and so does `control off`.

If saving the state fails, revoking and pausing still take effect on this Host and close running terminals. The running Host tries to save them again every second, and repeating the command reports whether that works. A restart before they are saved loads the old state. Fix the storage problem and confirm that the policy was saved before restarting.

Several processes may use one state directory, for example a running `serve` and a one-shot `revoke` command. Every change is applied to the latest saved state under a short lock on `host_state.lock`, so processes do not undo each other's changes. A running Host reads the saved state for every new connection and checks it once per second. A revocation or a new pairing saved by another process therefore also ends the affected open sessions, while other devices stay connected. On-demand mode below is stricter and refuses a `revoke` from another process, and another process cannot pair an already paired device again. If the saved state cannot be read, the Host refuses new connections. All processes that share a state directory must run a version with this behavior, so update and restart a running Host first.

The shell comes from `$SHELL`, or `/bin/sh` if it is not set. It runs as the same ordinary user as the Host. This **is not operating system account isolation**: a paired device can read every file that this user may read. Do not pair devices that should only watch the screen or need other limited capabilities.

## SteamOS Desktop Mode and Gaming Mode

The required desktop components were confirmed on SteamOS 3.9.5: KWin Wayland, PipeWire/WirePlumber, XDG Desktop Portal and its KDE backend. A private KWin session on AMD integrated graphics also passed the linear DMA-BUF and VA-API path. Intel driver compatibility still needs hardware verification. The consent paths of Gaming Mode and Desktop Mode must not be mixed.

### Experimental Sharing in Desktop Mode

#### One-Time System Sharing in the Application

When you launch `./deskpane` in a KDE Plasma Wayland session, **Remote access** is on by default (unless you previously turned it off) and uses the computer's hostname.

1. In **Remote access → System sharing**, click **Set up**. DeskPane registers `io.github.spacedragon.DeskPane` with the desktop portal, grants this KDE account's remote desktop permission for that identity, and tests input access and the first encoded video frame. It closes the test session immediately. This is a persistent grant for all DeskPane profiles that use this identity.
2. Pair using a connection code or nearby discovery. Paired devices can see and control the whole desktop, which can include all monitors. An address-only pairing allows terminals and files. Pair again with a connection code for desktop access. Audio and clipboard sync remain CLI options, except that a [key for one browser session](web-client.md) can include sound.
3. On a supported KDE portal the permission survives reconnects, application restarts and reboots. For both manual and automatic connections the Host checks the identity and permission before starting a session. Missing permission gives the client instructions to finish setup locally. A refusal stops automatic reconnects until you retry manually. With automatic reconnect enabled, a lost connection gets up to four retries after delays of 4, 8, 16 and 32 seconds. The backend makes the final decision. A backend change or a revocation during startup can interrupt the session or cause KDE to ask again.
4. **Revoke access** ends sharing for this KDE account. This entry can be hidden in KDE System Settings. **Set up again** replaces and verifies the grant. If setup fails, DeskPane tries to withdraw the grant. An unfinished setup leaves a marker at `~/.local/state/deskpane/sharing.incomplete` and blocks application sharing, even after a restart. If revocation fails, **Retry revocation** only withdraws access. A failed permission check during sharing pauses input while DeskPane checks once more. A second failure ends the session. Confirmed revocation ends it immediately. Turning off remote access alone keeps a successful grant.
5. Reconnect after a display layout change. With GDK 3 available, a monitor change ends the active portal session so the next connection uses the new coordinates.

**Upgrade and rollback.** On first launch the application chooses its Host and records the choice in `~/.deskpane/Host/application-host`. A disabled application Host stays off. Otherwise, if only the CLI directory `~/.deskpane` has paired devices, the application continues to use that directory, including for future pairing and revocation. In all other cases it uses `~/.deskpane/Host`. Earlier devices in the other directory need to pair again. Removing the last device leaves the selected Host unchanged. A damaged state file stops startup until repaired. If you turned off the application Host in rc.5 after using the CLI identity in a newer version, turning it back on in the newer version selects and keeps the application Host. Pair earlier devices again.

An older `deskpane-host` portal grant and a CLI restore token do not set up sharing in the application. The current CLI also registers the new identity, so KDE may reuse its permission for `--share-input` or ask again for an older token. `forget-share` clears only the CLI credential. Use **Revoke access** to remove the KDE grant. Returning to rc.5 leaves the grant on the system. That version may prompt again and ignores the new Host selection marker. Saved pairings remain readable, but saving upgraded pairings can replace earlier per-feature restrictions with trusted-device access. Keep a private backup of both state directories before testing a rollback.

#### On-Demand Sharing and Restored Consent (Host CLI)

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
3. In the Host console, `status` shows the stream states. `stop-share` stops sharing and forbids this process to start it again, but keeps the saved restore credential. `forget-share` also deletes the restore credential of this device and keeps the pairing. Restart the Host to enable sharing again. `control off` also closes terminals and pauses control persistently. After `control on`, on-demand mode still needs a restart. `revoke <iroh:full-ID>` revokes pairing, terminals and sharing. While the Host is running, revoke in its console. A `revoke` from another process is refused and saves nothing. Pairing again invalidates the old consent. If a saved consent could not be removed at once, the next Host on this state directory removes it. `quit` exits and keeps a restorable credential. KDE still manages the permission on the system side. To withdraw it completely, also revoke it in the system. If the portal closes first and unexpectedly, the Host tries to discard the credential.
4. Older clients do not send an explicit desktop request. Use the single-use mode below for them. An ordinary `serve` still does not enable the desktop.

**Consent boundary.** The helper starts only if the iroh peer public key, the pairing credential, the locally chosen identity, the global control switch, an explicit `session.kind=desktop` and the video capability all match and the single control slot has been obtained. Discovery, probing, pairing, terminals and connections that omit the desktop intent never trigger the portal. The Host waits for consent for at most 90 seconds and sends a handshake Ping with sequence number and time zero every 3 seconds. The client keeps its 6-second silence timeout and waits at most 95 seconds in total. The actual capabilities are returned in Welcome after consent.

**Token.** With [ScreenCast v4+](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html), persistence is requested only in SelectSources. With control, `persist_mode=2` and the optional restore token are passed only in SelectDevices of [RemoteDesktop v2+](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html). If the version is too old or cannot be confirmed, consent is given once per use. Only a single display is requested. No restore credential is saved for an unknown source or when control was not actually granted. The idea of requesting consent on demand and restoring it was informed by the Portal instructions of [uu-remote-linux](https://github.com/VallierDev/uu-remote-linux) (GPL-3.0). The code is an independent implementation and does not modify the system's permission table.

Each paired device keeps only one combination of permissions. The credential is bound to the current user, the Host identity, the pairing, the type of display source and the input/audio options. The system identifies the specific display. The first request after changing the combination discards a record that does not match. The state directory must not be writable by other users. The `portal/` directory is accessible only to its owner, locked exclusively by one process, and its files have mode 0600. The token is a local secret in plain text. Do not copy, commit or back it up. The old record is deleted and synced first and then handed to the helper through an anonymous pipe. Only after Start succeeded and passed validation is the token that the system explicitly returned this time written atomically, even if its bytes equal the previous one. Quitting midway or a storage failure may require consent again.

**Verified.** On 2026-12-17, on a Steam Deck (SteamOS 3.9.5, KWin and KDE Portal 6.7.3, xdg-desktop-portal 1.22.1) with an isolated KWin virtual output, view-only mode and mode with keyboard and mouse allowed were tested with the real KDE consent dialog and a local QUIC probe. The first approval, three reconnects and a Host restart all delivered a first frame of a still picture, and reconnects and the restart showed no dialog. An invalid token, a changed combination of permissions and `forget-share` led to a new confirmation. After `stop-share` and `revoke`, requests were refused without a dialog. When the connection was cancelled or the pairing revoked while waiting for consent, the dialog closed at once. After a client crash it closed after about 30 seconds. Not verified yet: a real display, the picture on a client on another machine, actual delivery of keyboard and mouse events, audio, and restoring after a system reboot.

#### Single-Use Sharing

Use this only on a dedicated test desktop, after iroh pairing and with permission to share. Check the `iroh:` ID of the target device, stop any existing Host and start from a KDE Wayland session. The loopback-only configuration above disables iroh and cannot carry graphical streams. `--listen` only restricts TLS. With iroh enabled, the Host also binds UDP, publishes discovery information and by default connects to a relay.

```bash
./target/debug/deskpane-host --state-dir "$STATE" serve --share-with "$PAIRED_IROH_ID"
```

- By default only one display is requested. It must be chosen and approved in the local portal. Denial, timeout, a missing pairing, a global pause, a mock backend, root or an environment other than KDE Wayland prevents sharing. Remote messages cannot start local consent. For terminals only, use an ordinary `serve`.
- `--share-input` requests keyboard and pointer permission from RemoteDesktop. Input is enabled only if both are granted and an explicit display source with a valid logical size is returned. It uses the portal's logical coordinates and evdev key codes. Device token checks, video visibility and the input release mechanism stay in place. Single windows and relative mouse are not supported.
- `--share-clipboard` allows **bidirectional plain text and PNG from the whole desktop** for this device. Add it alongside `--share-input` to either the launcher or the Host CLI. Input alone leaves sync off. There is no separate clipboard consent dialog. The paired client must enable sync and have control of the desktop. Copies from other applications can expose secrets.
- The Portal Host needs active video, control, an unlocked KDE Wayland desktop, exactly one seat and a supported Wayland data-control manager. Terminal-only, headless, X11 Host and Gaming Mode sessions do not offer sync. An [X11 or Wayland client](linux-client.md#clipboard) can connect to the Wayland Host. Unavailable Wayland access leaves sync off.
- **Text** must be valid UTF-8, at most 64 KiB, without NUL. When sending text to the client, the Portal Host skips an update if its full JSON payload exceeds 128 KiB after escaping. The session stays open. This applies only to outgoing clipboard text.
- **PNG** requires both peers to negotiate image support, live clipboard permission updates and control state. A current image grant is also required. The limits are 32 MiB per PNG, 33,177,600 pixels total and 16,384 pixels per side. Use **Copy Image** to offer `image/png` without a text alternative. See [format selection on X11 and Wayland](linux-client.md#clipboard). The Host ignores file lists and the primary selection. Clipboard sync does not transfer files.
- If a peer lacks live clipboard permission updates, you may need to reconnect after permissions change.
- Losing control, stopping video, disabling sync, locking the screen or disconnecting drops clipboard access. An unknown lock state or loss of the lock service blocks access until the current service confirms that the desktop is unlocked. Revocation cancels pending work but cannot recall bytes already sent. A new grant does not replay copies made while access was off. **Copy again after access returns.** Rapid copies may supersede unfinished reads. Without a clipboard manager, content owned by DeskPane may disappear when sharing ends.
- `--share-audio` is itself the local consent to share **the entire default output mix**. It selects the `.monitor` of the output through `pactl` and shows no separate audio dialog. The mix may contain sound from other applications and cannot be filtered by process. Without the option, no audio provider is created.
- Video and audio start only after the respective stream has been requested. Sharing is valid only for a single control connection of the given iroh identity. Disconnecting, pausing, revoking, pairing again or closing the portal all end the consent. To share again, restart and confirm locally. Independent terminals connect and resume according to their own policy.
- `HostRuntime::share_linux_desktop` is the local entry point that a sharing application calls before it starts listening. The Host can run on its own without another desktop UI. The portal process communicates with the Host through anonymous pipes and opens no network port. The default headless path does not start this process.
- The environment needs `/usr/bin/python3`, PyGObject, GIO, the GstVideo introspection bindings, the GStreamer components for PipeWire, video conversion and appsink, `/usr/bin/ffmpeg` and libx264. Audio also needs a Pulse compatibility layer, `pactl`, pulsesrc and opusenc. The Rust build itself does not link these desktop libraries.
- On 64-bit little-endian Linux, the Host first tries the selected output at its actual PipeWire pixel dimensions. The helper requires linear XR24 DMA-BUFs, GstAllocators, a readable and writable DRM render node, VA-API 1.17 or newer, VPP conversion to NV12 and H.264 High encoding with CBR and packed headers. The current limit is 4096 per axis, even dimensions and High 5.2 limits of 36,864 macroblocks per picture and 2,073,600 per second. No driver, codec or development headers are installed or downloaded by DeskPane.
- The same executable runs a private encoder process. Only the portal helper receives the authorized PipeWire connection. It passes a single DMA-BUF over an inherited socket and retains the source sample through synchronization. The encoder loads the system libva and DRM libraries at runtime. Its first output must be an IDR. A key exceeding the 2 MiB wire limit gets one higher-QP retry before fallback. Failure at negotiation, the trial IDR, a deadline or during encoding moves to the next backend on the same grant. Failed backends stay disabled for this session.
- When VA-API is unavailable, the same isolated helper tries a system OpenH264 2.6 or 2.7 library at the captured dimensions. The Host uses dynamic bindings only. It neither bundles nor downloads the codec. GStreamer converts to full-range I420 with one thread. Only selected frames cross the process boundary via a reusable anonymous file. The codec uses half the available logical CPUs, rounded down and limited to one to three threads, to leave room for the foreground application.
- A missing or incompatible OpenH264 library or a failed software encoder falls back to system FFmpeg at up to 1280×800 and 3.5 Mbps. A stream without known logical bounds keeps the padded video-only path.
- VA-API and OpenH264 follow the shared bandwidth estimate, including the client policy and recovery after pressure. Both update rate control in place. OpenH264 gets the target multiplied by the codec-reported frame rate divided by the requested cap. This preserves the per-frame budget even if the codec clamps 120 to 60. Encoder timing uses the slower of parallel color conversion and encoding, excluding transport credits, pacing and idle capture. Each frame gets the longer of the client period and the recent source interval. Two consecutive one-second work windows averaging over budget flag sustained overload.
- All three paths select the lowest H.264 level from 4.0 through 5.2 that covers the coded dimensions and current macroblock rate. A cap increase across a level boundary requires new headers and an IDR. High entropy can exceed the target even at QP 51.
- With negotiated `adaptive_encoding`, VA-API and OpenH264 use the Windows quality and resolution policy. Sustained byte debt after exhausting compression can halve both dimensions. Sustained encoder overload can also trigger a reduction. With `adaptive_encoding_steps`, the first overload step fits inside 2560×1440 up to 60 fps or 1920×1080 above 60 fps, rotated for portrait displays. If the picture already fits, or the peer only supports halving, use half size. As on Windows, the source must be at least 720 pixels on the short side and both dimensions divisible by four.
- Only a successful replacement IDR commits a new video epoch. Capture, input, desktop geometry and the sampling cap stay unchanged. VA-API scales in VPP. OpenH264 scales selected I420 samples before passing them to the helper. A failed trial retains the previous chain with retry backoff. Stable headroom or an idle desktop allows a full-size trial. After encoder overload, an active trial needs a new sample with at least 20% projected spare time at native size. The estimate scales work by pixel count and uses the longer of the actual arrival interval and the client frame period. A missed budget or insufficient headroom restarts the shared recovery backoff. An idle second clears stale overload before selection while preserving recovery evidence. FFmpeg and sessions without adaptive encoding keep their original sizes.
- Clients that negotiate video policy can change the frame cap from 15 to 480 fps while connected. Only clients without that negotiation retain the 30 fps ceiling. Earlier GPUI builds that already negotiate the policy also get their requested cap. The Host keeps the newest pending picture and excludes capture-layer resends from the source count. The compositor may retain the initial refresh ceiling after a mode switch. Throughput also depends on encoder capacity.
- On a single surviving output, the native helper restarts with a fresh epoch and IDR after a mode change. Held buttons and keys are released immediately. Input stays paused until logical bounds are known and the client confirms a fresh picture. Absolute input remains relative to the original logical viewport and is mapped to the current logical bounds. A changed output arrangement with ambiguous coordinates still ends sharing. The Host never changes the selected portal node to find another monitor.

### First Frame, Still Pictures and Backpressure

- **Still pictures.** Sampling follows arrival time because a first repaint timestamp can be old. Each new update replaces the pending picture until its slot. FFmpeg reports the length of each encoded picture so the last one can be sent without waiting for another update. Writing a picture and reading its packet share a five-second deadline for a new encoder and two seconds thereafter. PipeWire keepalives every 200 ms renew capture liveness without consuming a frame slot. If sequence and timestamp are both missing, the helper compares the visible BGR channels.
- **Backpressure.** At most two pictures can be encoding or waiting for transport. The Host returns a credit for each completed or dropped frame. While blocked, the helper retains only the latest raw picture and leaves the encoded reference chain intact. Live cap changes are coalesced independently of input commands. The sampling interval changes before the encoder restarts at the settled rate.
- **Key frames in flight.** If a queue still overflows or a later frame expires, only the tail of the chain is cut and the next key frame is awaited. A key frame being transmitted is not reset. If the client has already seen a later frame fail, the generation changes only after the key frame has been delivered. A timeout of the key frame itself, an explicit resync request from the client, a disconnect, a revocation and a desktop switch still cancel immediately as before.
- **Latency spikes.** A lost reference can require a new key frame and generation. On Linux, later frames therefore have the same acknowledgement deadline as key frames, 650 ms to 1.2 s. When the flight is full, later frames and periodic key frames both wait at most another 650 ms, with the write deadline counted separately. While waiting, no credit is returned, so new pictures do not pile up. The limits for bytes and frames in flight are unchanged. A longer interruption still changes the generation and recovers from a new key frame. A late acknowledgement is not counted in the four counters such as `expired` and `timeouts`. When troubleshooting, look at generation changes instead.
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

Run the following tests in `host/`. The first uses only a new private D-Bus and a mock portal. The other three explicitly select multimedia cases that are normally skipped. They use temporary identities, an isolated HOME, synthetic GStreamer data and loopback QUIC without a relay. Do not run the portal helper script directly.

```bash
timeout 60 env -i PATH=/usr/bin:/bin /usr/bin/python3 -I crates/deskpane-host/tests/linux_portal.py
cargo test -p deskpane-host --lib --locked linux::tests::synthetic_portal_media_over_local_quic -- --ignored --exact
cargo test -p deskpane-host --lib --locked linux::tests::on_demand_reconnects_show_a_first_picture_each_time -- --ignored --exact
cargo test -p deskpane-host --lib --locked linux::tests::system_sharing_serves_multiple_paired_devices_in_turn -- --ignored --exact
```

From the repository root, run `scripts/test-linux-consent.sh` to check the real KDE portal on a private bus with a virtual KWin output and a temporary home. It tests two paired devices, reconnects, revocation and setup again. To simulate a reboot, it restarts the bus, compositor and portal with the same temporary home.

We also tested two copies of the application on separate virtual KDE desktops in an isolated network. Starting with fresh profiles, we paired with a connection code, verified the refusal before setup, clicked **Set up** once and used the remote keyboard and mouse. The client reconnected without another prompt after disconnecting, restarting the application and recreating both desktop sessions. A physical screen, a separate client computer and a hardware reboot still need a manual check.

The mock portal covers consent, partial consent, cancellation, other endings, a missing optional size, an invalid size, passing file descriptors, a simulated pipeline startup failure and the method parameters for keyboard and mouse. The GStreamer and FFmpeg components listed above are required. The synthetic media test checks H.264 IDR frames, embedded parameter sets, Opus datagrams, revocation and stream states. The on-demand test checks that the first and the following frames of every reconnect belong to the same generation and that background requests do not start the helper. None of these tests read a real screen, audio or clipboard or inject events into the user's desktop.

From the repository root run `scripts/test-linux-clipboard.sh` for native text tests. It creates a private home, runtime directory, D-Bus session, virtual KWin compositor and nested Xwayland server. It also checks a headless environment and uses a synthetic portal with a temporary pairing and simulated input and lock grants to exercise the Host over loopback QUIC. The script requires KWin with virtual output support, Xwayland, xauth, xdotool, GTK 3 with Python GI, and the synthetic media dependencies above. The GTK entry uses the Ctrl+V binding on Wayland and receives X11 key events on Xwayland. These tests do not approve any real portal requests.

Use `scripts/test-linux-clipboard.sh --image-checks` for native PNG cases, loopback transfers with X11 and Wayland clients, lock and permission changes, text-only negotiation, and unavailable or headless client cases. The text-only case disables image support on the test client. It does not verify compatibility with older releases. The simulated portal and virtual displays do not establish behavior on physical desktops or hardware, across machines, in multiple windows or with two devices active concurrently.

## Test Scope and Remaining Risks

The terminal integration tests drive the complete protocol handling over in-memory duplex streams or real sockets. They cover a real PTY, Chinese text, sizes, isolation between tabs, reconnecting, output sequence numbers, replaced connections, explicit closing, exit, expired retention, revocation, paused control, capacity limits and process tree cleanup. TLS, iroh and LAN discovery have their own integration tests. Cases that depend on multicast, a public relay or GStreamer are skipped by default.

Not verified yet are public relays, long periods of high load, reclaiming orphaned shells after the Host is killed with `SIGKILL` or crashes, reclaiming descendants that leave the original PTY session with `setsid`, system services and user session lifecycles, and interactive acceptance of KDE screen, audio, keyboard and mouse and Gaming Mode on a real SteamOS device.

## Remote gamepad preview

The Host user needs write access to `/dev/uinput`. Check with `test -w /dev/uinput` in that user's session. If access is missing, use your distribution's input device policy. Avoid granting everyone write access or running the Host as root.

Pair the current macOS or Windows shared client. [Pairing](pairing.md) includes the gamepad. The client can turn it off with **Use my gamepad**.

Start a live desktop with control enabled and focus the session on the client. Check for **DeskPane Gamepad** in Steam's controller settings. Test buttons, sticks and triggers, then unplug the physical controller or switch to view-only and verify removal. The virtual device is system-wide. This preview supports one controller and does not forward rumble.
