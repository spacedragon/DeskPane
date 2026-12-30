# Local MCP (AI Agent Access)

DeskPane's macOS client provides an optional local Model Context Protocol (MCP) service so local AI agents can inspect explicitly authorized Hosts and sessions and operate explicitly authorized independent terminals.

## Security Model

- **Off by default.** Local MCP is disabled until the user explicitly turns it on in **Settings → Local MCP (AI Agent Access)**.
- **Local only, no network management port.** DeskPane listens exclusively on a private Unix domain socket (`~/.deskpane/mcp.sock`, or `$DESKPANE_PROFILE_DIR/mcp.sock` in isolated profiles) with `0600` owner-only permissions and verifies the peer effective UID (`getpeereid` / `SO_PEERCRED`) on every connection. No TCP, UDP, or HTTP listener is opened.
- **Reuses existing pairing and Host permissions.** Agents cannot pair devices, bypass Host-side checks (`terminal_enabled`, remote control state, pairing revocation), or view Host credentials. Tokens, certificate fingerprints, private keys, and raw Host addresses are never returned by MCP tools.
- **Default deny with independent scopes.** Permissions are granted per `(agent, host, session, action)`:
  - Query actions (`list_devices`, `list_sessions`) never imply terminal or application actions.
  - Opening a terminal (`terminal_open`) never automatically grants `terminal_read`, `terminal_write`, or `terminal_close` on the opened tab.
  - Session grants (`terminal_read`, `terminal_write`, `terminal_close`) apply strictly to one exact `session_id`; granting write on Tab 1 leaves Tab 2 refused.
  - Query, independent terminal, remote single-application, and full-desktop control are completely separate scopes and never auto-expand. Full-desktop control is never granted through MCP.
- **Immediate revocation and one-click Stop All.**
  - Revoking a single grant cancels matching in-flight operations and immediately denies future calls for that grant. Other valid grants on the same agent continue to work. Revoking an agent, disabling MCP or clicking **Stop all agents** also drops the affected local agent connections.
  - When the client observes a Host removal or a change in effective pairing identity, it revokes that Host's grants, cancels pending operations and closes its MCP-owned terminals. Legacy TLS pairings inherit the installation's client ID. An explicit client ID overrides that default. A new route, a rename or an equivalent effective ID preserves the pairing.
  - Device and session lists check the original grants again before returning. If the pairing changes during collection, the request fails even if a new grant is issued for the same Host ID.
  - When a pairing changes, MCP removes the old desktop and user tabs from its lists and permission controls without sending a close command to user tabs. Late reports cannot publish sessions under the replacement identity. Separately, after an explicit re-pairing succeeds, DeskPane closes that Host's terminal and file transfer windows. Closing a terminal tab ends its connection.
  - **Stop all agents** latches an emergency stop so neither queued nor new calls can run until the user explicitly re-enables local MCP. Runtime shutdown completes even if policy persistence fails (any persistence error is surfaced in the UI). MCP-opened terminals are closed, while the user's own interactive sessions and terminal tabs continue uninterrupted.
- **Redacted audit log.** Every MCP call and control action is appended to `<profile_dir>/mcp_audit.jsonl` (`0600` permissions) with timestamp, hashed/redacted caller, Host, and session references, fixed action name, outcome, and machine-readable reason code. Terminal input, terminal output, keystrokes, screenshots, Host addresses, and credentials are never written to the audit log.

### Restart and storage failures

DeskPane stores a digest of each grant's effective pairing in `mcp_policy.json`. Before starting the listener, it drops session grants, legacy grants without a binding and grants without a matching current pairing. A normal shutdown saves a checkpoint so matching persistent grants can resume.

DeskPane marks the policy as running before it accepts requests. If saving a revocation fails, revoked access remains blocked in memory and Settings reports the storage error. A later successful save includes the revocation. If the app stops without a successful shutdown checkpoint, MCP starts disabled and discards saved grants. Fix profile storage, enable MCP and explicitly grant access again.

## Delivery Status

### P2 — Host queries and independent terminals

P2 reuses DeskPane's existing `TerminalConnection` and `TerminalEmulator` pipeline and exposes both user-opened terminal tabs and MCP-opened independent terminals under explicit per-session authorization:

| Tool | Required Grant Scope | Behavior |
| --- | --- | --- |
| `list_devices` | `(agent, host, QueryDevices, Host)` | Returns credential-free metadata for authorized paired Hosts only. |
| `list_sessions` | `(agent, host, QuerySessions, Host)` | Lists active sessions on authorized Hosts. |
| `terminal_open` | `(agent, host, TerminalOpen, Host)` | Opens a new independent remote terminal on an authorized Host. Does not auto-grant read, write, or close. |
| `terminal_read` | `(agent, host, TerminalRead, Session(session_id))` | Reads visible text and recent output from one authorized terminal session (optional bounded wait interrupted immediately on revocation). |
| `terminal_write` | `(agent, host, TerminalWrite, Session(session_id))` | Sends input or resize to one authorized online terminal session. Refused while disconnected; never buffers input across reconnects. |
| `terminal_close` | `(agent, host, TerminalClose, Session(session_id))` | Requests termination of one authorized shell. Returns `closed: true` only after a matching Host `terminal_exit`. |

A tab can disappear locally before the Host confirms termination. An error, a lost connection, an incomplete frame or an older Host disconnecting without confirmation yields `close_unconfirmed`. A stalled close yields `terminal_timeout`. In either case the shell may still be running. Check it on the Host before retrying the work.

For incremental reads, pass the previous `outputSeq` as `after_seq`. A UTF-8 character split across frames appears once in `recentOutput`, at the sequence that completes it. The cursor can advance even when a frame contains only part of a character. A sequence gap or a truncation discards the incomplete bytes and marks the history as truncated.

Each read returns a snapshot. Output may wake a read before the Host reports exit. That snapshot has `status: "online"` and no exit code, even if the shell exits immediately afterward. A later exit code is not guaranteed. When a managed shell exits naturally, its session and grants disappear immediately. An authorized read already waiting on that shell that resumes after cleanup can still receive its final output and reported exit code. A new read cannot retrieve them.

Revocation, cancellation and Stop All prevent a pending read from returning its snapshot when observed by the dispatcher before its final authorization check. The dispatcher completes before the IPC writer delivers the response. A cancellation notification cannot retract a completed response, even if the agent has yet to read the full line.

### P4 — Authorization Boundary Ready, Remote Single-Application Backend Pending

P4 tools (`list_apps`, `launch_app`, `attach_window`, `capture_window`, `mouse_click`, `key_press`) enforce independent per-app and per-window authorization, `target_generation` focus validation (expired clicks or keys after a focus change never hit another window or the desktop), in-flight cancellation, and key release on Stop All.

In this PR, the production client wires `UnavailableRemoteAppProvider`, which fails closed with `single_app_unavailable` because the P3 remote single-application client service (`client-gpui/src/remote_app/`) is being developed in parallel and has not landed yet. Simulated single-application capability is never reported as delivered. Once `client-gpui/src/remote_app/` lands, it will plug directly into the coordinated `RemoteAppProvider` trait in `client-gpui/src/mcp/remote_app.rs`.

## Connecting a Local MCP Client (Stdio Bridge)

1. Open DeskPane and enable **Settings → Local MCP (AI Agent Access)**.
2. Register an agent ID (for example `local-agent`) and grant only the specific Host and session permissions it needs.
3. Configure your local MCP client to launch DeskPane's stdio bridge (no GUI window is opened):

```bash
/Applications/DeskPane.app/Contents/MacOS/DeskPaneGPUI --mcp-stdio --agent local-agent
```

For isolated testing, set `DESKPANE_PROFILE_DIR` or pass `--socket /path/to/mcp.sock` so test state never touches your personal DeskPane profile or sessions.
