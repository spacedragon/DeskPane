# Clipboard Continuity & Supported Formats

DeskPane synchronizes clipboard content between paired peers only while an active graphical session holds control, with strict echo prevention, UTF-8/UTF-16 Unicode preservation, and Windows service-mode isolation.

## Supported Format Scope

| Format | Direction & Transport | macOS Client | Windows Client | Windows Host (Foreground) | Windows Host (Service Mode) | Linux Client / Host | Legacy Swift Client (`client-macos`) |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **Plain Text** (`clipboard_text`) | Bidirectional, automatic over control stream (`ClipboardUpdate` / `ClipboardAck`), up to 64 KiB UTF-8 within the 128 KiB JSON frame limit | Supported (`NSPasteboard` `.string`) | Supported (Win32 `CF_UNICODETEXT`) | Supported (`WM_CLIPBOARDUPDATE` + `CF_UNICODETEXT`) | Supported via interactive user tray helper over authenticated `Channel::Clipboard` named pipe (`WinSta0\Default` only) | Unavailable | Supported (compatible) |
| **Files & Folders** (`file_clipboard`) | Metadata offer on control stream (`FileClipboardUpdate`), explicit on-demand transfer over standalone `SessionRequest::FileTransfer` (requires both clipboard sync and per-device file transfer grant) | Supported (`.fileURL` read/write) | Supported (`CF_HDROP` read/write) | Supported (Host -> Client `CF_HDROP` offers + Client -> Host upload) | Client -> Host upload supported; Host -> Client `CF_HDROP` listener intentionally omitted so the SYSTEM service clipboard pipe never carries file paths | Unavailable | Ignored cleanly (optional capability) |
| **Images** (PNG / DIB / TIFF) | **Not supported in v1** | Ignored safely without breaking text sync | Ignored safely without breaking text sync | Ignored safely without breaking text sync | Ignored safely without breaking text sync | Unavailable | Ignored cleanly |

### Why Images Are Deferred to a Separate Phase

- Raw screenshots and bitmap images routinely exceed the 128 KiB control frame ceiling (`MAX_FRAME_BYTES = 131_072`) and would contend with interactive keyboard/mouse input if sent inline over the control stream.
- Parsing image headers or DIB payloads inside the Windows SYSTEM service process would expand the privileged attack surface.
- Future image clipboard support should be introduced behind a dedicated optional capability (`clipboard_image`) using chunked transfer on a low-priority stream (matching `file_transfer` traffic isolation) with decoding strictly confined to the interactive user process, preserving full compatibility with existing v1 peers.

## Continuity, Ordering & Echo Prevention

- **Sync-Before-Paste Barrier**: Pressing `Cmd+V`, `Ctrl+V`, `Ctrl+Shift+V`, or `Shift+Insert` polls the local clipboard immediately, binds the paste shortcut to that update's `update_id` in `PasteSyncGate`, and defers all subsequent sequenced input (both keyboard and pointer events) behind a bounded 250 ms positive-ACK barrier. On a positive `ClipboardAck` for the bound update, the paste and trailing inputs flush in strict monotonic sequence order; on a negative ACK or timeout, the paste shortcut is cancelled (never pasting stale remote text), modifiers are safely released via `ReleaseAllInput`, and trailing non-paste inputs preserve sequence order. Any `ReleaseAllInput` transition (focus loss, HUD, display change, signal loss, view-only, pause, or disconnect) invalidates all deferred inputs. Focusing the session window or right-clicking the canvas also triggers an immediate local clipboard poll.
- **Consecutive Rapid Copies & Origin-Aware Echo Prevention**: `PrioritizedOutboundQueue` coalesces consecutive unsent `ClipboardUpdate` and `FileClipboardUpdate` frames so stale intermediate copies are superseded. On Windows foreground and service-mode Hosts where the OS listener already filters DeskPane's own writes (`GetClipboardOwner()` + `GetClipboardSequenceNumber()`), `ClipboardCoordinator` does not retain unconsumed text echo records so a genuine local re-copy of an earlier remote value is forwarded immediately; on non-self-filtering backends, pending echo records use a bounded FIFO (`MAX_PENDING_ECHOES = 8`) with a 750 ms TTL (`ECHO_SUPPRESSION_TTL`) so unmatched entries expire automatically.
- **Transition Buffer Draining**: Whenever clipboard authorization changes (view-only, takeover, Host pause, global block, per-device disable, file-transfer revocation, or client revocation), the Host drains pre-transition local clipboard buffers, clears unsent queued clipboard updates from `PrioritizedOutboundQueue`, and revalidates live policy under the state lock before emitting any text or file update.
- **Failed Write Rollback**: If an OS clipboard write fails (clipboard contention, secure desktop, or missing service helper), the Host rolls back the pending echo entry and leaves `host_seq` and duplicate tracking unchanged, returning `ClipboardAck { applied: false, reason }` without poisoning future copies.
- **Chinese, Emoji & Encoding Safety**:
  - UTF-8 strings containing CJK characters, emoji surrogate pairs (e.g., `😀`), ZWJ sequences (e.g., `👨‍👩‍👧‍👦`), regional flags, and `\r\n` / `\n` line endings are preserved verbatim.
  - Win32 readers bound `CF_UNICODETEXT` reads by `GlobalSize(handle) / 2` and decode with lossy UTF-16 conversion so malformed lone surrogates from third-party Windows apps never drop the entire copy or walk past buffer bounds.
  - Both sides validate the serialized JSON frame size (`clipboard_text_fits_frame`) before queueing so heavily escaped payloads near 64 KiB never trigger `FrameError::PayloadTooLarge` and drop the desktop session.
  - Interior NUL bytes (`\0`) are rejected consistently across platforms because Win32 `CF_UNICODETEXT` is NUL-terminated.
- **Win32 Contention & Self-Echo Guard**:
  - Win32 `OpenClipboard` calls retry up to 10 times with 4 ms backoff so transient clipboard locks from browsers, editors, or clipboard managers do not silently lose copies.
  - Foreground Windows Hosts bind writes to the listener window and check both `GetClipboardOwner()` and the last self-written `GetClipboardSequenceNumber()` inside `WM_CLIPBOARDUPDATE`.
  - Service-mode interactive helpers wake immediately on `WM_CLIPBOARDUPDATE`, poll at 20 ms while a clipboard session is active (250 ms when idle), ignore `CF_HDROP` file copies so Explorer filenames are not leaked as text, and keep the previous sequence baseline intact on transient `OpenClipboard` contention so copies are retried rather than discarded.

## Service Mode, Read-Only, Takeover & Revocation Boundaries

- **Read-Only (`ViewOnly`) & Host Pause**: Plain-text and file clipboard synchronization are active only when the Host allows clipboard globally, remote control is not paused, the device has clipboard sync enabled, and the session currently holds desktop control (`display_control`). Switching to **View only** or pausing remote control on the Host immediately pauses both directions, resets echo state, and clears active file clipboard offers.
- **Takeover / Reconnect Baseline**: Connecting, reconnecting, switching from **View only** to **Control**, or resuming from pause snapshots the current OS clipboard sequence/change count and advances the `ServiceClipboard` generation so pre-existing clipboard contents are never dumped across devices.
- **Service Mode Helper Liveness**: `ServiceClipboard::new_service` tracks recent polls from the interactive user tray helper (`HELPER_LIVENESS_TIMEOUT = 2 s`). If the tray has quit or the console switches to a lock screen / UAC secure desktop, `Snapshot.clipboard_active` accurately reports inactive and remote writes fail fast with a structured reason (`clipboard_helper_unavailable` / `clipboard_secure_desktop`) instead of blocking the session loop.
- **Multi-Session & Revocation**: Independent terminal sessions never access the desktop clipboard. File clipboard offers are scoped per `(client_id, update_id)` and cleared immediately on device revocation, permission withdrawal, global clipboard block, pause, view-only switch, or session disconnect.

## Open-Source Design References

The Win32 and cross-platform clipboard hardening patterns follow well-established open-source designs (implemented cleanly from scratch in DeskPane with no incompatible code ported):

- **Chromium** (`ui/base/clipboard/clipboard_win.cc`, BSD-3-Clause): `ScopedClipboard` bounded `OpenClipboard` retry loop, `GlobalSize`-bounded `CF_UNICODETEXT` reading, and `IsClipboardFormatAvailable` checks before reading clipboard data.
- **FreeRDP** (`channels/cliprdr`, Apache-2.0): `AddClipboardFormatListener` + `WM_CLIPBOARDUPDATE` monitoring paired with `GetClipboardOwner()` self-echo filtering and retry-guarded clipboard locking.
- **Deskflow / Synergy** (conceptual Win32 clipboard design reference only; zero code ported): combining clipboard owner checks with `GetClipboardSequenceNumber()` tracking and `OpenClipboard` retry backoff to eliminate cross-machine clipboard ping-pong loops.
- **Microsoft Win32 Clipboard Documentation**: `OpenClipboard`, `GetClipboardOwner`, `GetClipboardSequenceNumber`, `AddClipboardFormatListener`, `CF_UNICODETEXT`, and `CF_HDROP` ownership semantics.
