# Windows Unified Client

`client-gpui` is the application shared by macOS and Windows. Interface, state, connection and session logic exist only once. It has two independent roles: controlling other devices and letting this computer be controlled.

## Two Roles

- When idle it shows the device home page. “Remote access” (本机被控) in the sidebar is for pairing, granting terminals, revoking devices, the clipboard switch and managing the service.
- A visitor never launches, activates or replaces the main window on Windows. A strip at the top shows the controller for three seconds each time control begins, including after a period of viewing. It does not take focus. A desktop disconnect applies only to that visit and leaves independent terminals open. The tray badge and tooltip remain active. Open the visitor banner to inspect the visit or disconnect.
- Minimize the main window during a desktop visit to hide its taskbar button. Double-click the tray icon or choose “Open DeskPane” to restore the same window. Outgoing sessions and terminal windows keep their own taskbar buttons. The main window stays minimized or hidden across status updates, changes of input mode and reconnections.
- If the icon is unavailable, minimizing keeps a taskbar button. If Explorer loses the icon, DeskPane retries registration and returns a minimized window if necessary. Restarting the application also asks the running copy to open.
- “Disconnect now” in the tray ends the incoming desktop session. It leaves the Host enabled, other computers being controlled and independent terminals alone. A terminal-only visit still has a separate disconnect action.

## Run Modes and Privileges

| | With the application | System service |
| --- | --- | --- |
| Privileges | Current user | LocalSystem service and agent, the interface still runs as an ordinary user |
| Lock screen, login screen, administrator windows | Not supported | Supported as far as system policy allows |
| Start | Enabled by hand in the application, stops when it quits | Starts at boot |
| Approving pairings, granting terminals, resuming control | Confirmed in the application | Confirmed each time through UAC by the protected program |
| Tray icon | The application's own icon, hidden to the tray when the window is closed | The service's user tray, a double-click opens this application |

On Windows the application, the service, its agent and tray and the elevated helper are one program, `deskpane.exe`. The first argument picks the role (`--service`, `--agent`, `--tray`, `--install`, `--upgrade` and so on). Without one it is the application. The application never elevates itself. Installing and updating the service run the started program elevated, the other operations that need an administrator run the copy in the installation directory. Identities and pairings of the two modes are not shared. When the service is installed, the application does not run a second Host of its own. Both trays share one mutex, so two icons never appear at the same time. Each user runs only one instance of the application. Starting it again brings up the existing window.

Graphical control, view only and the [terminal](terminal.md) are authorized separately. A device that is allowed to control cannot open a terminal by default.

## Audio Quality and Scenes

The control center offers the same choices on macOS and Windows. They are saved per Host.

**Audio quality** is automatic by default. When both ends confirm that the current connection stays on one physical LAN, without a gateway, VPN or relay, audio is lossless 48 kHz stereo 16-bit PCM at about 1.5 Mbps. Otherwise it is Opus at 128 kbps, and the format follows path changes. Choosing PCM has the same requirement. Opus 128 and 256 kbps can be fixed. Lossless refers to the delivered 16-bit samples, not to system mixing, packet loss, volume or device resampling. Linux cannot confirm a LAN path yet and always uses Opus.

**Sync mode** is automatic by default. A Windows Host recognizes games and media from the foreground application, system media sessions, picture changes and controller or directional-key activity. Everything else is office. Games favor frame rate and low latency, media aligns sound and picture with a bounded buffer, and office favors sharpness. A manual choice wins over detection.

While controlling, you can remember a scene for the foreground application. It applies in automatic mode only. The Host keeps these rules in `scene_preferences.json`, separately for each client, Windows user and application. The file contains digests, not application names. All tabs of a browser share one rule.

**Auto honors saved choices.** If a game stays in Office, check **Remember scene for this app · Auto only** while the game has focus. Select **Forget** to resume detection for that app. Switching from a manual mode to Auto keeps the saved choice. Detection never creates or clears a rule.

Windows Hosts favor catching games early. A visible full-screen window on the captured monitor can trigger Game on its own, especially when the picture is moving. A windowed game can qualify through heavy foreground 3D work, sustained rapid picture changes, or movement with controller or directional input. A browser or a playing or paused media session can still host a game. This means a full-screen film, a presentation or a busy desktop app can also trigger Game. Choose Media or Office manually or save a rule if needed.

The Host uses a background probe in the user's session. If Windows denies access to the executable path, the probe can still track the foreground window with a temporary identifier. Saving a rule requires a known application. Missing GPU counters or incomplete capture metadata do not disable detection. Brief menu pauses can keep Game active for up to three seconds after the last signal. Switching to another window resets the evidence.

Older Hosts and Linux Hosts do not detect scenes. The client uses relative mouse mode for Game and sustained video with sound for Media.

## Where Platforms Differ

| Location | Content |
| --- | --- |
| `src/bridge` | Decoding, picture, audio, keyboard capture, cursor, clipboard. Swift/Metal on macOS; Media Foundation, D3D11, WASAPI and a low-level keyboard hook on Windows; an empty implementation on other systems |
| `src/platform` | File locations, access to the local Host function, tray and single instance |
| `src/ui/chrome.rs` | Title bar, shortcuts, fonts and some wording |
| `host/crates/deskpane-host/src/local` | Controlled state, request approval and pipe client shared by the service agent, the old tray and this application |

While controlling from Windows, all keys are forwarded. Press and release Ctrl+Alt on its own to release control. Afterwards F11 toggles full screen, Ctrl+Alt+T the control center and Ctrl+Shift+M mute.

## Building and Isolated Runs

Run `cargo build --locked --bin deskpane-gpui` in `client-gpui`. Release packages are produced by `scripts\package-windows.ps1`, which ships this program as `deskpane.exe`. Debug builds are console programs so that logs are visible. The service starts its agent and tray without a console.

The default tests make no sound. `cargo test --lib -- --ignored silence_on` plays 3 seconds of encoded silence on the real output device, muted, first as Opus and then as PCM, and checks the playback clock.

`cargo test --test discovery` checks pairing, view only, reconnecting on the same port and revocation on 127.0.0.1. With `DESKPANE_TEST_DISCOVERY=1` it instead discovers a temporary Host on the LAN and is approved without a pairing code. It then listens on all network interfaces, and the firewall may show a prompt.

The following variables are for development and testing. They separate a run from the user's configuration, service, desktop and network:

| Variable | Effect |
| --- | --- |
| `DESKPANE_PROFILE_DIR=<directory>` | Use a separate configuration and identity, do not access the installed service |
| `DESKPANE_LOOPBACK_ONLY=1` | Listen on and connect to 127.0.0.1 only, turn off LAN discovery |
| `DESKPANE_MOCK_DESKTOP=1` | Mock desktop, synthetic video and private clipboard. Captures no screen or sound and injects no input |
| `DESKPANE_HIDDEN_WINDOWS=1` | Create windows without showing them, take no focus and show no tray icon |

## Two-Machine LAN Audio Test

`lan_probe::synthetic_lan` in `deskpane-host` uses temporary identities, a mock desktop and synthetic audio. Between two computers on one LAN it checks PCM negotiation, sample-exact delivery and the Opus fallback. It is skipped by default. Run it in `host`:

```sh
cargo test -p deskpane-host --lib lan_probe::synthetic_lan -- --ignored --nocapture
```

On the receiver, first set `DESKPANE_TEST_IP` to its LAN address and `DESKPANE_TEST_OUT` to a new ticket file. On the sender, set `DESKPANE_TEST_TICKET` to the content of that file. Use a ticket once, then delete it.

The parts of scene detection that need an interactive desktop are checked by `cargo test -p deskpane-host --lib interactive_api_smoke -- --ignored --nocapture` in a logged-in Windows user session. It queries only the test process and the number of system media sessions.
