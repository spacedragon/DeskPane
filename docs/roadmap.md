# DeskPane Roadmap

From a Mac, Windows or Linux client, choose a paired Host and open its desktop, a terminal or a specific application as needed. This document lists existing features and the direction after that.
Plans are not promises. There are no release dates, and order and scope may change.

## Current State

| Feature | State | Missing |
| --- | --- | --- |
| Desktop video | Windows Hosts stream the selected display to Mac, Windows and Linux clients over iroh. The frame rate follows the client's limit. On slow connections to a Mac the Host can temporarily reduce video resolution | Single-window capture, further work for weak public networks |
| Desktop audio | Windows system mix. Lossless PCM when both ends are on one confirmed LAN, Opus otherwise. See [Windows Unified Client](windows-client.md#audio-quality-and-scenes) | Capturing the sound of one application. Linux Hosts always use Opus |
| Scenes | Windows Hosts recognize office, games and media and adjust the stream. A scene can be remembered per application | Detection on Linux Hosts |
| Independent terminal | Available on Windows and Linux Hosts, survives reconnects, included in [pairing](pairing.md). See [Independent Terminal](terminal.md) | A Linux service managed by systemd |
| Linux Host | Runs without a desktop. KDE Wayland screen sharing is experimental and uses software encoding. Set up **System sharing** once in the app or request consent on demand from the command line. See [Linux Host](linux-host.md) | Hardware encoding, X11, single windows, verification with a real SteamOS display |
| macOS Host | The macOS client is available. Hosting on a Mac is not implemented | [Viewing and controlling a Mac desktop from another paired device](#macos-host) |
| Clipboard | Bidirectional plain-text sync with Windows Hosts and [image sync](windows-client.md#image-clipboard) with Windows Hosts in the foreground or as a service. Experimental bidirectional plain-text and PNG sync with an authorized [Linux Portal Host](linux-host.md) | Rich text, files. Verification of service-mode images with an installed service. Verification on physical Linux desktops. Verification of the Windows client with the real system clipboard |
| Several clients | A Host accepts only one control session at a time. Terminals can run alongside it | Read-only viewing and takeover |
| Virtual display | Windows Hosts with the system service add a dedicated display in the signed-in session on request, using a driver downloaded on demand. See [Virtual Display](virtual-display.md) | Verification on a real computer, macOS and Linux Hosts |
| File transfer | Upload and download with conflict handling, resume and verification. Local files can also be dropped on a remote folder or the remote desktop. See [File Transfer](file-transfer.md) | Dragging remote files to this computer. Verification of drops on a live remote desktop and on real Windows and Linux desktops |
| Remote applications, local MCP, independent remote sessions | Not implemented | See below |

P0 to P5 below are suggested implementation phases. The terminal and headless Linux Host of P1 and the KDE screen sharing of P5 have partly been implemented ahead of time. The rules of P0 for several sessions and control are still to be implemented.
M1, M2 and M4 in code comments and error messages are early numbers for full-screen video, system audio and single-window capture.

## P0 Design and Target Experience

The rules for takeover and disconnects are in two architecture decisions, [graphical input control](adr/0001-concurrent-host-sessions.md) and [one connection per session](adr/0002-connection-per-session.md).

The cross-platform Rust Host Core is responsible for identity and pairing, transport, capability negotiation and session management.
The Windows and Linux platform backends are responsible for display enumeration, capturing and processing audio and video, and keyboard and mouse input. Headless Hosts may leave these capabilities off.
Session, connection, media stream and graphical input control are defined in the [glossary](../CONTEXT.md).

For example, first open the terminal of a Windows Host on the Mac to look at a build log, then open the editor from the favorites, and open the desktop only when system settings have to be changed.
Each of these three sessions has its own connection. While holding graphical input control, the editor can still be operated after the full-screen session is closed, and the log keeps scrolling.
After the editor session is disconnected, the terminal still accepts input. Leaving the terminal session releases its own connection.

```mermaid
flowchart LR
    desktop["Mac desktop window"] --> sessions["Mac session manager"]
    terminal["Terminal tab"] --> sessions
    app["Main window of one application"] --> sessions
    agent["Local agent"] --> mcp["Local MCP authorization"] --> sessions
    sessions <-->|"One connection per session · iroh or manual direct TLS"| core["Rust Host Core"]
    core --> windows["Windows backend"]
    core --> linux["Linux backend"]
```

- **[One connection per session](adr/0002-connection-per-session.md).** Sessions never share a connection, even if client, paired identity, Host and transport are the same.
  Several media streams within one session may use the connection of that session. Every session has its own number, permissions, data channels and cleanup logic, and only releases its own input and resources when it closes.
  Deliberately disconnecting a whole Host or revoking a device ends all sessions of that client on that Host.
- **Client and Host are upgraded together.** P0 does not support mixing old and new sides. With an incompatible old protocol, the session is refused, and the newer side should say that the other side needs an upgrade.
  [LAN discovery, short numbers, manual IP and pairing approval](../README.md) stay as they are, and iroh and TLS keep their separate paired identities.
  After confirming that the protocols are compatible, both sides go on to negotiate transport and Host backend capabilities, and the Host checks each permission.
  Existing network audio and video require iroh. A manual direct TLS connection does not gain media capabilities automatically.
- **[Graphical input control is exclusive per desktop](adr/0001-concurrent-host-sessions.md).** At most one remote client controls a given remote desktop.
  The client holding control sends keyboard and mouse input only to the currently focused target, and releases keys and mouse buttons of the old target before switching.
  When a graphical session disconnects, the keys and mouse buttons it left pressed are released. If the same client still has another graphical session on that desktop, the disconnect itself does not affect its control.
  Control is released as soon as the holder's last graphical session on that desktop closes or is confirmed lost. Independent terminals do not count as graphical sessions.
  Independent terminals can be used at the same time. Input is written only to the pseudo terminal of its own tab.

## Suggested Phases and Acceptance

| Phase | Depends on | Acceptance steps and expected results |
| --- | --- | --- |
| P0 Cross-platform Rust Host Core and session management | Existing pairing, transport and desktop control | Several clients are only tested in simulation. On real machines only the single-client desktop is tested for regressions after both sides were upgraded. |
| P1 Headless Linux Host and independent terminal | Capability negotiation and session isolation of P0 | Cold-start on Linux without a desktop, discover and pair. Open two tabs each on Linux and Windows, type Chinese, paste several lines, change rows and columns, and confirm that the outputs do not interfere and there are no audio or video streams. After a network interruption, verify reconnecting and cleanup after the timeout. |
| P2 Local MCP queries and terminal | Permission checks of P0, terminal of P1 | Calls are impossible by default. With only query permission, devices and sessions can be listed while writing is refused. After approving writes for one tab, other tabs are still refused. After revocation, the original tab is refused too. |
| P3 Windows remote applications | P0, the existing video and audio channels, and the window target reserved in the protocol | Start an application from the favorites, then attach another window that is already open. Switch focus, resize, use menus and dialogs, and check that picture, cursor, input and sound never end up in another window. Simulate a capture failure and confirm that there are no frames of the whole desktop. |
| P4 MCP applications, screenshots, keyboard and mouse | Authorization and audit of P2, window targeting of P3 | Grant permission for screenshots of a given window and confirm that another window and keyboard and mouse actions are refused. Grant clicks separately, then move the focus away. An expired click must not hit the new target. After stopping everything with one action, neither new calls nor queued actions may run. |
| P5 Linux graphical sessions | Linux Host of P1, session interface of P0 and the existing media channels | Verify audio and video, input, hardware encoding and single windows on real Wayland and X11 machines. The terminal still works after graphical permission was denied. Capabilities that were not verified are not announced. |

### P0 Acceptance Plan

The following scenarios are to be verified on Windows and Linux with the same set of mock backend tests. Scenarios with several clients are only tested in simulation. No real-machine test with two clients is required.

- **Protocol compatibility.** Simulate a client and a Host with an incompatible old protocol in turn, and confirm that no session can be established and the newer side says that the other side needs an upgrade.
  After both sides were upgraded, verify that the supported capabilities can still be negotiated when the protocols are compatible.
- **Concurrency and fault isolation.** Connect several clients to one Host and verify that desktop control and independent terminals work side by side and that input and output of several terminals never mix.
  If one client opens two sessions with the same paired identity and transport, two separate connections should be established.
  Close either session normally and interrupt only one of the connections. In each case the other session should keep sending and receiving over its original connection. After the last session is closed, its connection should be released as well.
- **Read-only state and takeover.** Verify first entry, simultaneous entry, read-only viewing while online and reconnecting of the former controller according to the scenario table in [ADR 0001](adr/0001-concurrent-host-sessions.md).
  While A is in control, B should start read-only when opening the desktop or an existing application window. Ordinary keyboard and mouse actions must not take control. After B clicks takeover, A should be notified and keep playing audio and video read-only.
- **Releasing control.** Let A hold control on a desktop with two graphical sessions and one independent terminal online.
  Disconnect one graphical session, confirm that the keys and mouse buttons it left pressed were released and that A can still control.
  After the last graphical session is closed or confirmed lost, control should be released immediately while the terminal keeps working. If B has taken over, a late disconnect of A's old connection must not release B's control.

**Regression tests on real machines** only cover the single-client desktop flow with upgraded client and Host: entering the desktop, audio and video playback, keyboard and mouse actions and leaving the desktop.

### P1 Headless Host and Independent Terminal

On a headless Linux Host, systemd manages a process of an ordinary user. It is reached through mDNS discovery, a short number or a manual address. The local Host console issues one-time pairing codes and lets you list and revoke devices.
Pairings should survive a restart of the service, and revoked devices cannot reconnect.

A maintainer who wants to read the log of a Linux build machine from the Mac simply opens a terminal. Every remote terminal tab has its own independent terminal session and connection.
Each tab corresponds to one Linux PTY or Windows ConPTY, does not depend on SSH and does not initialize desktop, capture, codecs or audio devices.
Both Hosts run the shell as an allowed ordinary user. It must not inherit SYSTEM or administrator privileges from the [Windows service](windows-host.md).

After an unexpected disconnect, the pseudo terminal and a bounded amount of output are kept for a limited time. When the original identity reconnects, it is authenticated again and returns to the same process and recent output, without replaying input. Verify this with a steadily growing log. Then simulate exceeding the retention time, explicit closing and revocation, and check that the child processes, handles and buffers were all reclaimed. Retention time and output limit still have to be measured.

### P2 and P4: From Queries to Controlled Actions

The Mac client provides a local Model Context Protocol (MCP) service that is **off by default** and only accepts local agents. Permission is granted separately per agent, device, session and action. Querying, reading output, writing to the terminal, screenshots and input never imply each other. Every call checks authorization and target again, and the Host still performs its own permission checks. The tool names below are only examples.

| Phase | Example calls |
| --- | --- |
| P2 | An agent finds the log tab of the build machine with `list_devices` and `list_sessions` and reads the failure with `terminal_read`. Only after being granted write access to that tab can it start a retry with `terminal_write`. |
| P4 | An agent opens an allowed application with `list_apps` and `launch_app` or attaches an existing window with `attach_window`. It checks a dialog with `capture_window` and, after separate approval, operates the window with `mouse_click` and `key_press`. |

The user can withdraw permission at any time or stop all agent actions at once. This cancels queued tasks and releases keys, while sessions of the user continue. The audit only records the time, redacted identifiers of caller and target, the type of action and the result. Use terminal output and screenshots with test markers to verify that the log contains no text, images, key content or credentials.

### P3: Attaching Only Selected Windows Applications

All clients that are paired and authenticated by the Host may access all remote applications. Clients do not need to authorize each other.
The Host provides a catalog of applications and a list of open windows. The Mac supports favorites, starting new instances and attaching existing windows.
Choosing a window only decides what is viewed or streamed. Not all windows are transmitted automatically. On first entry, a new client obtains control automatically only if control of the desktop is free.
MCP calls still need separate authorization.

Windows Graphics Capture (WGC) is planned for capturing by window, binding capture target, stream number and input target to a separate Mac window.
Disconnecting a single-application session stops its stream and input while the remote application keeps running. Only after explicitly choosing and confirming to quit the application is the remote side asked to quit normally, so prompts to save are kept.

In single-application mode, every attached independent main window has its own session and connection. Menus and dialogs follow their main window and do not create another session or connection.
For acceptance, attach two project windows of the same editor, open a menu and a dialog belonging to one of them, and confirm that there are still two sessions and two connections.
Disconnect one of them and the other should keep working. When only the full screen is streamed, windows visible in the picture do not create additional sessions or connections.

Pay special attention to coordinates, cursor, menus, child dialogs and focus changes with several displays and different DPI. If a window disappears, its ownership is unclear or capture is restricted, pause picture and input and say so. **Never fall back to the whole desktop automatically.** Test process audio isolation with two applications that make sound at the same time. If several windows of one process cannot be separated reliably, stay silent and do not switch to the system mix.

Perform the overall acceptance with the build log scenario above. Let the desktop, the terminal and the application each be the first session opened and the last one closed.
Check that three sessions running at the same time have three separate connections, and that closing them one by one releases only the matching connection without the others having to reconnect.

### P5: Enabling Capabilities per Linux Graphical Environment

Record the combinations of distribution, desktop environment, graphics card and driver for Wayland and X11 separately. Verify full-screen capture, system audio, keyboard and mouse input, hardware encoding and single-window capture for each combination. Play a video with sound while dragging windows, and record the encoder actually chosen, frame rate, latency and audio/video sync. Then test screen lock, revocation, reconnecting and closing windows, and confirm that capture stops, input is released and the scope of the consent does not grow. A working full screen does not mean that single windows work. Single windows need separate tests for occlusion, dialogs and content isolation.

## macOS Host

**Suggested scope.** A macOS Host is planned with no assigned phase. It would let another paired device view and control the Mac desktop. The Mac user must grant Screen Recording permission to share the screen and Accessibility permission to allow remote keyboard and mouse input.
If Screen Recording is denied or revoked, block both capture and remote input. If Accessibility is denied or revoked, block remote input. In either case, explain which permission is missing.

**Acceptance.** With both permissions granted, open the Mac desktop from a paired device, drag a window and type in a text editor. Check that the picture updates and that clicks and keystrokes reach the intended target. Disconnect while holding a key or mouse button and confirm that it is released.
Test each permission separately by denying it before connecting and revoking it during a session. Reconnect to verify that the restrictions still apply. Restore both permissions and reconnect to confirm that the picture and input work again.

Implementation notes are in [macOS Host](macos-host.md). The paired-device acceptance above is still manual and has not been run.

## File Transfer, Drag and Drop, Virtual Desktops and Clipboard

The following requirements build on the [session and permission design of P0](#p0-design-and-target-experience). They are not scheduled and do not change the order of P0–P5 or the acceptance scope of P0. Except for the current state of the clipboard and of drag and drop, everything below is a plan or the original scope.

### Bidirectional File Transfer

**Dependencies and suggested scope.** Depends on the separate connections, authentication and capability negotiation of P0. It is suggested to open a file transfer session directly from a paired device, without starting the desktop, audio and video or a terminal.
The Host checks read permission on the source directory and write permission on the target directory as an allowed ordinary user. Start with uploading and downloading files and directories, show progress per item and allow cancelling. For equal names, offer skipping, renaming or confirming to overwrite.
Write to a temporary file first. After a disconnect, authenticate again and compare the source file and the received blocks before resuming. Commit to the target path only after the digest of the whole file matches.

**Acceptance.** Without opening the desktop, transfer a directory with Chinese names, empty files and large files in both directions. Open and close the desktop midway while progress keeps updating. Cancel one item and confirm that the remaining tasks continue and no partial file is left at the target. Skip, rename and decline to overwrite in turn, and check that the original files are unchanged.
After an interruption and reconnect, only missing or damaged blocks are sent again, and the final digests match on both sides. Then change the source file, damage a block or withdraw permission, and confirm that different versions are never spliced together, damaged files are never published and nothing is resumed without permission.

### Bidirectional Drag and Drop

**Available so far.** Local files can be dropped on the remote desktop, which asks for a remote folder first, or on the remote file list. See [Drag and Drop](file-transfer.md#drag-and-drop). Still open: finding the folder or window under the pointer on the Host, dragging remote files to this computer, and single windows.

**Dependencies and suggested scope.** Reuses the sessions, authorization, progress and conflict handling of file transfer. Connect the system drag and drop interfaces of Finder and the remote desktop first, and determine the target from display, scaling and drop point. Copying is the default and keeps the source files.
Drag and drop for single windows later depends on the window ownership and input targeting of P3. If the target does not accept files or cannot be confirmed, cancel the drop and explain why.

**Acceptance.** Drag several files from Finder to the remote desktop, and back from the remote file manager to a given directory in Finder. Check target, number of files and digests across displays and with different DPI. Pressing Esc, equal names or a read-only target directory must not write by mistake or delete source files.
For single windows, test with two windows of the same application. If the target window is closed during the drag, the file must not land in another window or on the desktop.

### Virtual Desktops

Feasibility of the following two items is verified separately. Record the results by Host platform, system version and available driver, login and concurrent session capabilities. Where support is missing, explain the limit before connecting. A shared desktop must not stand in for an independent login. Switching workspaces on Windows only changes the group of visible windows and is out of scope here.

#### Virtual Display

The Windows part is implemented, see [Virtual Display on Windows Hosts](virtual-display.md).

**Dependencies and suggested scope.** Depends on virtual display support of the platform, target validation of P0, capture per display and mapping of input coordinates. On connecting, record the original layout, add one display with its own resolution to the same login session and stream only that display. Local and remote user still share keyboard and mouse focus, so actions on one side may affect the other.

**Acceptance.** The local computer keeps its original display. After connecting from the Mac, change the resolution of the virtual display and move windows across displays. Check both pictures, click positions and the shared focus. After a normal exit or cleanup following an abnormal disconnect, the display created this time is removed, the original main display, arrangement and resolution are restored and windows can still be found.

#### Independent Remote Login Session

**Dependencies and suggested scope.** Depends on the system allowing local and remote logins at the same time, on starting user processes per login session, and on P0 binding session identity, capture source and input target. The goal is that both sides can work at the same time without taking focus from each other. It may only be enabled after isolation of picture and input has been verified. A separate connection alone does not guarantee isolation.

**Acceptance.** Open editors with different markers locally and remotely, type, click and switch windows at the same time, and confirm that each side only sees its own session, input only reaches its own session and the local user was not locked out.
A remote disconnect does not affect the local side. The original identity returns to its remote session after reconnecting within the retention time and authenticating again, while other identities cannot attach. If the session has ended or the system does not allow concurrency, say so clearly and do not switch to the local desktop.

### Bidirectional Clipboard

#### Current State

Unicode plain text, including Chinese, emoji and line breaks, can be synced in both directions between Mac, Windows or [Linux clients](linux-client.md#clipboard) and Windows Hosts.

Linux clients can sync plain text and PNG on X11 with XFixes or on Wayland with data control. The experimental [Linux Portal Host](linux-host.md) requires local consent (`--share-input --share-clipboard`), control and active video on an unlocked KDE Wayland desktop with data control. X11 Hosts and headless sessions do not offer sync. PNG requires negotiated image support and a current image grant.

- **Clipboard sync.** The client saves this setting per device. Change it in the device settings or the control center of a session. New pairings have it on by default. The Windows Host has no separate switch.
- **When it syncs.** A connected control session is required. Copy again after connecting or enabling sync. Turning sync off cannot recall content already sent. Terminal sessions do not take part.
- **When it is unavailable.** In service mode there is no sync while the tray has quit, the screen is locked or the UAC secure desktop is active.
- **Limits.** One text may have at most 65,536 bytes of UTF-8. Longer texts are skipped. For image limits and paste confirmation, see [Image clipboard](windows-client.md#image-clipboard).

#### Suggested Extensions and Acceptance

**Dependencies and suggested scope.** Depends on session authorization, graphical input control and capability negotiation of P0. Only one graphical session explicitly chosen by the current controller may sync in both directions. On switching the target, takeover or revocation, stop the old subscription and drop old updates in flight. The new target gets a new baseline. Read-only sessions and terminals do not subscribe automatically.
Later, negotiate rich text formats and size limits and keep an optional fallback to plain text. Copying files only passes authorized file references. Pasting reuses the file transfer session with its conflict handling, progress and cancellation.

**Acceptance.** Copy Chinese, emoji and multi-line text on both sides and confirm that each is written once without an echo. Paste immediately after a simulated delay, and the old value must not appear. Test 65,536 and 65,537 bytes, disabled sync, refused writes and reconnecting, and confirm that nothing is silently truncated and old content does not flow back.
Simulate A in control and B read-only, then let B take over while an update from A arrives late. Confirm that the read-only side neither sends nor receives and that content from before the takeover does not enter the new session. After the extension, check image pixels, rich text styles and the fallback result in both directions. If pasting is cancelled after copying files, no partial files appear in the target directory.
