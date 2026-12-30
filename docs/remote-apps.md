# Remote Single-Application Sessions

DeskPane lets a paired Mac client open individual applications from a Windows Host in separate local Mac windows, without streaming or falling back to the full remote desktop.

## How It Works

- **Authorized catalog and running windows**: From a paired Host's detail page, DeskPane queries an independent `app_catalog` session to list Host-enumerated launchable applications and attachable top-level windows. Clients only ever send opaque Host-issued `app_id` or `window_id` tokens; arbitrary paths or commands are never accepted.
- **One connection per main window**: Launching a new application or attaching an existing window opens its own authenticated `remote_app` session and QUIC/TLS connection with a dedicated `stream_id` (`1..=65534`). You can run a newly launched app and an already-running app simultaneously in separate Mac windows, alongside full desktop, terminal, or file transfer sessions.
- **Menus and child dialogs**: Owned menus (`#32768`, popups) and child dialogs (`GW_OWNER` / `GA_ROOTOWNER`) stay bound to their main window's session and never create extra sessions or connections. Two independent main windows of the same application remain separate sessions.
- **Native Windows single-window capture**: Windows Hosts capture strictly the bound window using Windows Graphics Capture (`IGraphicsCaptureItemInterop::CreateForWindow`). If the window is minimized, protected (`WDA_EXCLUDEFROMCAPTURE` / `WDA_MONITOR`), elevated, closed, or capture fails, picture and input pause with a clear notice. DeskPane never falls back to full-desktop capture.
- **Process audio isolation**: Windows Hosts use WASAPI Process Loopback (`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`) for the bound process tree. If multiple independent main windows share the same process (so audio cannot be isolated to one window) or process loopback is unavailable, the session stays silent and displays the reason instead of falling back to system-wide audio.
- **Strict isolation of other features**: System-wide clipboard sync, file clipboard, gamepad forwarding, and virtual display controls are disabled in single-application sessions and reported explicitly.
- **Disconnect vs. Quit**:
  - Closing the Mac window or clicking **Disconnect** stops capture, audio, and input and releases held keys while **keeping the remote application running**.
  - Clicking **Quit App…** and confirming sends a graceful close (`WM_CLOSE`) to the remote main window so unsaved-work prompts remain visible.
- **Backward compatibility**: Capability negotiation uses optional `remote_apps` and `remote_app_audio` flags (absent means `false`). Older Hosts and older clients remain unaffected, and unsupported Hosts report that an upgrade is required.
