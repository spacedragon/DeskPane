# DeskPane

DeskPane shows another computer's desktop in a window on macOS, Windows or [Linux](docs/linux-client.md). You can control it with the keyboard and mouse and sync text and [images](docs/windows-client.md#image-clipboard) in both directions with a Windows Host running as an app or as the installed service. On a [Linux Host](docs/linux-host.md), desktop sharing is available in the app on KDE Wayland. Experimental text and PNG sync requires the command-line Host.

First release (**v1 MVP**) targets **Windows Host (Rust)** + **macOS Client (Swift / AppKit / AVFoundation)** with HDMI UVC capture video (up to 4K60 8-bit NV12) and TCP + TLS IP control over LAN or Tailscale. See [protocol/schema.md](protocol/schema.md) for the wire protocol.

## Repository Structure

- [Roadmap](docs/roadmap.md) — Existing features and plans for several sessions, remote applications, local MCP, file transfer and virtual desktops
- [Glossary](CONTEXT.md) and architecture decisions — [graphical input control](docs/adr/0001-concurrent-host-sessions.md), [one connection per session](docs/adr/0002-connection-per-session.md)
- [Windows unified client](docs/windows-client.md) — One application controls other devices and manages control of this computer: run modes, privilege boundaries, building and verification
- [Releasing](docs/releasing.md) — Cut a release candidate or a final release
- [Browser client](docs/web-client.md) — Preview: open a Host in Chrome, Edge, Safari or Firefox on a computer or phone with one session key, from static files
- [What pairing allows](docs/pairing.md) — A paired device can view and control the computer, including its files and terminal
- [Independent terminal](docs/terminal.md) — Open the command line of a paired Windows computer from the Mac: usage, reconnecting and security boundaries
- `protocol/` — Versioned v1 wire protocol specification (`schema.md`) and shared cross-language golden test vectors (`test-vectors/v1-messages.json`). [`directory.md`](protocol/directory.md) specifies the lookup of Hosts by short number
- `deploy/directory/` — The lookup service for short numbers, a Cloudflare Worker. Online, but not used by any Host or client yet. See [how it is run](docs/directory-cloudflare-deploy.md)
- `host/` — Rust workspace:
  - `crates/deskpane-protocol` — Wire messages, 4-byte length-prefixed framing, multi-monitor virtual desktop coordinate mapping, bounded prioritized outbound queue
  - `crates/deskpane-host` — Host core and Windows user-session helper (TLS self-signed identity & SHA-256 fingerprint, one-time codes and nearby approval, device revocation, heartbeat & stuck-key release ledger, independent terminals, bidirectional clipboard coordinator, Win32 `SendInput` / `EnumDisplayMonitors` / `WM_CLIPBOARDUPDATE` backend + mock backend for cross-platform tests). Linux supports headless independent terminals and experimental opt-in KDE Wayland sharing. See [Linux Host](docs/linux-host.md).
- `client-macos/` — Swift Package (`macOS 13+`):
  - `DeskPaneCore` — Protocol codec, `VideoSource` abstraction, AVFoundation UVC capture source (4K60 NV12 + hot-plug), synthetic NV12 test pattern source, viewport letterbox layout, `InputSessionController` (`⌘C`/`⌘V` mapping + focus/signal gating), `ClipboardSyncManager` (`NSPasteboard.changeCount` + echo suppression + sync-before-paste), and Network.framework TLS fingerprint-pinned `HostConnection`
  - `DeskPaneApp` — Native AppKit preview window (`AVSampleBufferDisplayLayer` zero-copy NV12 rendering, separate video/Host status indicators, pairing sheet, device & display pickers)
  - `DeskPaneCLI` — Headless CLI for device enumeration and end-to-end TLS smoke verification
- `scripts/package-macos.sh` — Packages the legacy AppKit client `dist/legacy/DeskPane.app` with `Info.plist` (`NSCameraUsageDescription`)
- `scripts/package-macos-gpui.sh` — Packages the current macOS client `dist/DeskPane.app` (arm64)
- `scripts/package-linux.sh` — Packages one Linux executable for the GUI and headless Host (x86_64, glibc 2.31 or later)
- `scripts/package-web.sh` — Packages the static browser client and its ZIP
- `scripts/package-windows.ps1` — Packages the single Windows program `deskpane.exe` (application, service, agent, tray and installer) and usage notes
- [Windows service and tray](docs/windows-host.md) — Extract the ZIP to a trusted local directory and launch `deskpane.exe`. To install the system service, open “Remote access” (本机被控) and click **Install as system service** (安装为系统服务), then approve the standard UAC prompt. Service and foreground mode have independent identities. Use only one listener on TCP 39450.

The desktop app supports English, Simplified Chinese and Traditional Chinese. It follows your preferred system languages and falls back to English. Open **Settings** at the bottom of the sidebar to change the language immediately, even before pairing a device. The same page shows the running version and [updates DeskPane](docs/updates.md). See the [language guide and glossary](docs/languages.md).

### Device states and nearby devices

Each paired device shows **Connected**, **Online** (it answers, but you are not connected), **Not found** or **Unknown**. DeskPane checks while its main window is visible, without opening a session. Unpaired DeskPane Hosts on the same LAN appear under **Nearby, not paired**. macOS asks for local network access when DeskPane starts, because the search now begins there instead of in the pairing sheet.

### Clipboard sync with several session windows

Only one session syncs the local clipboard at a time. Switching to a view-only window or one with sync turned off leaves the current session syncing in the background. New copies can still go to that session's Host. Earlier windows waiting for access cannot take over. If the front window gains control and permission to sync, it starts with the next copy.

When you switch to another window with control and sync enabled, DeskPane retries automatically up to twice if the switch times out. After a long delay, press a key or click in the remote desktop to retry. Copies made while access was unavailable are skipped. Older clients share the same ownership records but only announce a window switch when they request access. Update all clients on this computer for consistent ordering when switching windows quickly.

### Desktop previews and connection details

Network video starts when you open a desktop and ends when you leave it.

The device page shows a blurred still of each paired computer that is online, labeled **Preview** with its time. You do not have to open the desktop first. The client asks for it once when the computer comes online or has just been paired. That starts no stream and takes no control. The Host shrinks the desktop to 16 × 10 averaged cells and blurs them before sending, so ordinary text and icons are averaged away, but the rough layout, large shapes and colors remain visible. No sharp picture is sent for the page. The session window still shows the normal picture. A local capture card also appears on the device page. That picture stays on this computer and is dimmed, not blurred.

The still remains visible when you enter or leave the desktop, hide its window or lose the display. If there is no usable display yet, the client retries after 15 seconds and then about once a minute while the window is visible or a desktop is open. Opening a desktop can make a virtual display available. Asking for a preview never creates one or wakes the screen.

Only paired apps can request previews. The client removes the still when the Host goes offline, when you unpair it, or when the Host reports revoked access, a pause or a protected desktop. While a still is shown the client checks permission about once a minute without capturing another picture. Until it hears from the Host, the client can still show the earlier blurred colors. Once the Host reports that the pairing was revoked, going offline and coming back does not restore access. Pair the device again to receive a new preview.

Previews need an updated client and an updated Windows Host. Linux Hosts and older Windows Hosts do not send this still. While a desktop on a Windows Host from 0.2.3 is open, its device page can show the blurred preview of that session instead.

The client keeps previews in memory only and shows none after a restart until the computer sends a new one. Earlier versions saved one clear picture per device in `last_pictures` in the client's data folder (`~/.deskpane`, on Windows `%LOCALAPPDATA%\DeskPane\Client`). The updated client no longer reads or writes pictures there and deletes the old ones at startup. If a file is locked, it stays on disk while DeskPane retries every 10 seconds and on quitting. Clients that have not been updated can keep their saved pictures and still show the clear picture on the device page.

**Settings → Privacy → Show blurred desktop previews** is on by default. Turning it off hides all previews immediately and stops asking. Turning it on asks each eligible online computer again. If settings cannot be read, previews stay off. If turning previews off cannot be saved, the switch shows a warning and DeskPane retries every 10 seconds. Keep the app open until the warning disappears. Recovering a damaged settings file leaves previews off until you enable them. It does not change the session window or local capture cards.

Click the signal icon in a session to inspect round-trip time, video rates and, where available, the client's QUIC send losses since the last probe. A still desktop or a picture being repaired does not lower the connection rating. Press Esc to close the details.

On macOS, use **Window → Show Main Window** or the same command in the Dock menu to reopen the device list. **DeskPane → About DeskPane** shows the packaged version. On Windows, an incoming controller triggers a brief notice without taking focus. Double-click the tray icon to restore DeskPane.

## License

DeskPane is source-available, not open source. It is licensed under the [PolyForm Shield License 1.0.0](LICENSE).

- **Allowed**: use it for any purpose, including at work, read and change the source, and share copies or modified versions together with the license terms and the [required notice](NOTICE).
- **Not allowed**: use it to provide a product that competes with DeskPane, even free of charge.

This is only a summary. The [license text](LICENSE) applies. Third-party components keep their own licenses, see [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

## Quick Start

### 1. Build & Test Rust Host + Protocol

```bash
cd host
cargo test
cargo clippy --all-targets -- -D warnings

# Cross-check Windows target (requires x86_64-pc-windows-msvc rustup target)
cargo check --target x86_64-pc-windows-msvc
```

#### Linux / SteamOS

Run `./deskpane` on a desktop or `./deskpane --host capabilities` without one. The packaged `deskpane-host` link selects the same Host CLI. See the [Linux client guide](docs/linux-client.md) for Wayland, X11, video, audio and input.

The Linux Host runs as an ordinary user and supports headless independent terminals, pairing, TLS, iroh, discovery and reconnect. On KDE Plasma (Wayland), open **Remote access → System sharing** in `./deskpane` and click **Set up** once for this computer so paired devices can view and control the desktop without repeated prompts (audio and clipboard sync are not yet enabled in app mode; CLI opt-ins remain available). See [Linux Host](docs/linux-host.md) for the build, loopback tests, and SteamOS Desktop Mode limits.

```bash
cd host
cargo build -p deskpane-host --locked
./target/debug/deskpane-host capabilities
```

Run the Windows Host helper on Windows (or with `--mock-desktop` for explicit simulated-desktop protocol testing):

```bash
cd host
cargo run -p deskpane-host -- serve --listen 0.0.0.0:39450 --open-pairing
```

Starting the Host without a subcommand behaves like `serve`. To issue a code, type `pair` in the console or pass `serve --open-pairing` explicitly. Keep console output private.

Interactive console commands while serving
`ticket` | `pair` | `session-key` | `session-end` | `displays` | `select <id>` | `control on|off` | `devices` | `revoke <id>` | `quit`

On a standalone console Host, `control off` pauses remote input. Paired devices can still view the desktop except on Linux, where screen sharing also stops. Use `control on` to resume or `quit` to stop all access. See [console commands](docs/pairing.md#console).

#### One-time codes on the console Host

These commands need a client that speaks [the one-time code protocol](protocol/schema.md#one-time-code-exchange-v1). For released clients, keep using `pair`, nearby approval or a session key.

| Command | Effect |
| --- | --- |
| `code temporary` or `code temporary audio` | Allow one guest to view and control the desktop. Add `audio` to allow system sound when available. |
| `code long-term` | Pair one device. Paired browsers have desktop access only. |
| `code-revoke` | Withdraw the current code. A pending withdrawal still needs a disk check or save. |
| `guests` and `guest-end <id>` | List visits and end a visit including its reconnect permission. |
| `devices` and `revoke <id>` | List saved devices and remove a pairing. |
| `number` and `change-number` | Show the confirmed short number or request a replacement once. If the result is uncertain, check the number again before sharing it. |

A new code lasts ten minutes. Generating another code, including a legacy six-digit code, replaces the unused one. Short number, nearby discovery and manual IP share the same code and attempt counts. A guest can reconnect for five minutes after disconnecting. Only one desktop can be open. A paired device can explicitly take over from a guest. Automatic reconnect cannot take over. Wait for guest cleanup before creating a long-term code.

The Host reports its public key and home relay to `https://id.deskpane.app` when registering or maintaining a number. Configure `directory_url` in `iroh.json` and restart to use another HTTPS service. Set it to `"off"` to disable reporting. Disabling the relay also stops reporting. LAN pairing remains available during directory outages. Remove paired browsers before downgrading to a version that discards device types.

#### GPUI pairing over iroh or TLS

The Windows Host also runs an iroh listener by default. In DeskPane, click **+** to add a Host. Choose **Discover** (自动发现) to select a nearby Host and compare its EndpointId with the Host console, **Connection code** (连接码) to paste an `endpoint…` string received through a trusted channel, or **Manual IP** (手动 IP) to use the existing TLS address, port and optional certificate pin. On macOS, allow local network access for discovery.

For Windows and Linux Hosts running the app on a directly connected private IPv4 LAN, selecting a nearby Host sends a pairing request. Compare both groups of digits on the two screens and approve on the Host only if they match. The request expires after 30 seconds and can stay open across a brief network change. If the connection breaks, compare the new digits when you try again. With the Windows service, approval requires an administrator and grants access across users, including login and elevated desktops where Windows permits it.

For manual addresses and tickets, run `pair` on the Host and enter the six digits on the client. No further approval is needed on updated Hosts. Prefer a trusted ticket or a pinned certificate. See [Pairing](docs/pairing.md) for the five-minute limit, security and older Hosts.

Run `ticket` for fresh routes. Copy just the `ticket` value, never the ready JSON containing the pairing code. The ticket includes the public EndpointId and network addresses, which can reveal LAN addresses. For remote access check that `relay_url` is populated. The Host may still be joining a relay when it first prints the banner. The default QUIC UDP port follows the TCP listen port (normally 39450). An explicit `bind_port` in the Host configuration overrides it. Zero selects an ephemeral port. If the fixed UDP port is in use or the system denies it, the Host selects a free port and logs the actual UDP port for each address family in a startup warning. Permit UDP traffic on the intended private network.

**Discovery and reconnect.** Both ends use `_deskpane-v2._udp` DNS-SD on available IPv4 and IPv6 interfaces. They also support the original `_deskpane._udp` announcements. Only IP hints are accepted from multicast. Automatic announcements exclude recognized tunnels and the 198.18.0.0/15 benchmark range used by some proxies. Manual routes and trusted VPN addresses remain usable.

Entering the desktop starts one connection for the paired identity. It tries the saved addresses and known relays while LAN discovery runs. QUIC prefers direct paths. Closing the session cancels the dial. Successful authentication refreshes the saved routes using the working direct address and, with upgraded Hosts, an optional Ticket in `Welcome`. This can add a relay for later remote use. If the saved Ticket lacks a relay and the Host is unreachable on all other paths, obtain a current Ticket through a trusted channel. The client never guesses a relay from the public pool.

Configure iroh separately by placing `iroh.json` next to `host_state.json` in the Host state directory (normally `%APPDATA%\DeskPane`) and restarting the Host.

| File content | Effect |
| --- | --- |
| No file or `{}` | Enable iroh, mDNS and the default public relay pool |
| `{"relay_url":"off"}` | Use direct UDP without relay access |
| `{"relay_url":"https://relay.example.org"}` | Use the specified iroh relay |
| `{"enabled":false}` | Disable iroh and mDNS, keep TLS/TCP |

The private keys are `host_iroh.key` in the Host state directory and `~/.deskpane/client_iroh.key` on macOS. Keep them private. Windows uses current-account DPAPI, so run the Host under the same account across restarts. Changing or losing a key requires pairing again. Old `client_hosts.json` files load without migration.

To test GPUI, run `cargo test --locked` in `client-gpui` with its pinned toolchain. Use `bash scripts/package-macos-gpui.sh` from the repository root to build and ad-hoc sign `dist/DeskPane.app`. For opt-in multicast and public relay smoke tests, run `cargo test --test iroh -- --ignored` in `host`. These tests create local temporary endpoints. For a LAN-only check, run `cargo test --locked -p deskpane-iroh dns_sd_without_legacy_announcements -- --ignored` in `host` and `cargo test --locked --test multipath -- --include-ignored --test-threads=1` in `client-gpui`. The latter uses a local relay and needs an IPv4 multicast-capable interface for the stale-address test.

#### Windows Host Elevation (UIPI), Per-Monitor DPI & Firewall

This section is about the console Host `deskpane-host.exe`, which is built from source for development (`cargo build --release -p deskpane-host` in `host`) and is not part of the Windows package.

On Windows, **User Interface Privilege Isolation (UIPI)** prevents standard (Medium integrity) processes from injecting keyboard/mouse input (`SendInput`) into Administrator (High integrity) windows such as Task Manager, elevated PowerShell/Terminal windows, installers, or games running as Administrator.

- **Default Administrator auto-elevation**: Running `deskpane-host.exe` or `deskpane-host.exe serve` from a standard Windows session automatically prompts once via Windows UAC (`ShellExecuteW("runas")`) and relaunches in an elevated Administrator window. The startup banner reports the active privilege level (`Elevation:   Administrator (High integrity)`).
- **Already elevated terminal**: If launched from an Administrator PowerShell/Terminal or a highest-privilege Scheduled Task, `deskpane-host.exe serve` runs inline in the same terminal without popping a new window or UAC prompt.
- **Non-elevated / CI mode**: Subcommands such as `--version`, `--help`, `displays`, `devices`, and `revoke` never trigger UAC (the embedded application manifest uses `asInvoker` + `PerMonitorV2` DPI awareness). To explicitly run `serve` without elevation (e.g., automated tests or standard-user troubleshooting), pass `--no-elevate`:
  ```powershell
  .\deskpane-host.exe serve --listen 0.0.0.0:39450 --no-elevate
  ```
  When running non-elevated, DeskPane Host logs rate-limited `WARN` diagnostics if the foreground window belongs to an elevated/protected process blocked by UIPI.
- **Foreground mode only**. To manually open TCP and UDP `39450` for this executable on Private networks, run in an Administrator PowerShell in its folder. The service installer manages its own program-specific Private rule.
  ```powershell
  New-NetFirewallRule -DisplayName "DeskPane Foreground (TCP 39450)" -Program (Resolve-Path .\deskpane-host.exe).Path -Direction Inbound -Protocol TCP -LocalPort 39450 -Action Allow -Profile Private
  New-NetFirewallRule -DisplayName "DeskPane Foreground (UDP 39450)" -Program (Resolve-Path .\deskpane-host.exe).Path -Direction Inbound -Protocol UDP -LocalPort 39450 -Action Allow -Profile Private
  ```
  If UDP `39450` is busy or the system denies it, check the startup warning for the replacement IPv4 and IPv6 ports, which can differ. On Private networks, allow UDP for this program by omitting `-LocalPort 39450` from the UDP rule or specify the actual ports shown in the warning.

### 2. Build & Test the macOS Client

On Apple silicon, run these commands from the repository root to build and check the current client:

```bash
./scripts/package-macos-gpui.sh
./scripts/check-macos-app.sh dist/DeskPane.app
open dist/DeskPane.app
```

The release ZIP contains the same `DeskPane.app`. Quit any earlier copy before opening it. The bundle identifier (`com.deskpane.client`), pairings and preferences stay the same.

#### Legacy AppKit preview

To test the Swift client separately:

```bash
cd client-macos
swift test --disable-xctest
swift build
```

Launch the macOS AppKit preview window:

```bash
cd client-macos
swift run DeskPaneApp
```

Or package a standalone macOS `.app` bundle (recommended so macOS grants UVC capture permissions cleanly via `NSCameraUsageDescription`):

```bash
./scripts/package-macos.sh
./scripts/check-macos-app.sh dist/legacy/DeskPane.app --legacy
open dist/legacy/DeskPane.app
```

### 3. End-to-End Local TLS Smoke Test (Rust Host <-> Swift Client)

Terminal 1 (start Rust Host in mock desktop mode on localhost):
```bash
cd host
STATE="$(mktemp -d)" || exit 1
printf '%s\n' '{"enabled":false}' > "$STATE/iroh.json" || exit 1
cargo run -p deskpane-host -- --state-dir "$STATE" --mock-desktop serve \
  --listen 127.0.0.1:39450 --pairing-code 482913 --print-ready-json
```

Terminal 2 (pair, connect over TLS with SHA-256 certificate pinning, test ping/input/release/clipboard):
```bash
cd client-macos
swift run DeskPaneCLI smoke --host 127.0.0.1 --port 39450 --fingerprint <cert_fingerprint_from_json> --code 482913
```

## Releasing

Releases are built by GitHub Actions on GitHub-hosted macOS, Windows and Linux runners.

1. Open **Actions → Cut Release → Run workflow** and keep the branch on `main`.
2. Enter the version, for example `0.2.0`. Tick **Release candidate** to publish the next `0.2.0-rc.N` tag, or enter a suffix such as `0.2.0-beta.1` directly. Any version with a suffix is always a pre-release.
3. Tick **Dry run** to build and check the packages without a tag or release. They are attached to the run for 7 days. Dry runs also work on other branches.

See [docs/releasing.md](docs/releasing.md) for the release candidate flow and CLI command.

The version comes from this input and is compiled into the packages, so no version commit is needed. `0.1.0` in the Cargo files only labels development builds. An existing tag or release is never overwritten. The tag, which points at the built commit, and the public release appear only after every platform succeeded. If the publish job is killed, delete the leftover draft on the Releases page, and the `v…` tag if it exists, before trying again.

The macOS app is ad-hoc signed and not notarized. The Windows program is unsigned.

Every package contains `LICENSE`, `NOTICE` and `THIRD-PARTY-NOTICES.txt`. After changing a dependency, install [cargo-about](https://github.com/EmbarkStudios/cargo-about) 0.9.3 and run `scripts/third-party-notices.py`. CI fails if the file is out of date.
