# Bidirectional File Transfer, File Clipboard & Traffic Priority Isolation

DeskPane supports bidirectional file and directory transfers between the macOS/cross-platform client and a paired Host without opening the remote desktop, plus authorized file clipboard copy/paste alongside plain-text clipboard sync.

## Architecture & Independence

- **Standalone Connection**: Every File Transfer window establishes its own authenticated connection (`SessionRequest::FileTransfer`) over iroh QUIC or TLS/TCP. It never occupies the desktop control slot, never starts video/audio capture, and remains completely usable when no desktop session is open.
- **Protocol Backwards Compatibility**: All new capabilities (`file_transfer`, `file_clipboard`), `SessionRequest::FileTransfer`, `Welcome.file_transfer`, `ErrorCode::FileTransfer*`, and `MessageBody::FileTransfer*` / `FileClipboard*` messages are strictly optional. Older Hosts omit `welcome.file_transfer`, and clients report unsupported cleanly without disrupting desktop sessions.

## Permissions & Security Boundaries

- **Explicit Per-Device Grant**: Pairing alone does **not** grant file transfer permission (`file_transfer_enabled` defaults to `false`).
  - Grant or revoke per device in **Remote access** (Host panel UI), via CLI (`deskpane-host files allow|deny <client_id>`), or interactively in foreground `serve` (`files allow|deny <client_id>`).
  - On Windows service mode, granting requires administrator approval (`--allow-file-transfer=<client_id>`); revoking does not. Transfers run with the ordinary signed-in console user’s permissions. A grant allows that device to read and modify files accessible to that account, including files outside Downloads. Grant it only to trusted devices.
  - Revoking file transfer permission, pausing remote control, or unpairing immediately terminates active file transfer sessions and clears pending file clipboard offers.
- **Path & Symlink Safety**:
  - Full UTF-8 paths (including Chinese filenames and nested directories) are preserved end-to-end.
  - Relative manifest paths reject traversal (`..`, `.`), leading/trailing slashes, backslashes, Windows drive prefixes, control characters, and Windows reserved device names (`CON`, `NUL`, `COM1`, etc.).
  - Symbolic links are rejected in destination paths (checked per path component via `symlink_metadata`), skipped when walking source directories, and refused as direct download sources.
- **No Automatic Overwrite**:
  - Default `ConflictPolicy` is `Ask`. When a destination file already exists, transfer pauses that entry in `ConflictPending` and asks the user to choose **Keep both** (allocates a deterministic non-colliding sibling such as `report (1).pdf`), **Skip**, or explicit **Overwrite** (with optional *Apply to all*).
  - Finalization uses atomic no-clobber linking/checks so existing files are never silently overwritten.
- **Resume & Integrity Verification**:
  - In-progress data is written to `.deskpane-part-<hash>.part` with a `.meta` sidecar in the destination directory.
  - On reconnect/retry with the same `resume_token`, the receiver hashes the existing prefix with SHA-256 and advertises `(resume_offset, resume_prefix_sha256)`. The sender verifies its local file prefix matches before seeking; if the source changed, transfer restarts cleanly from byte 0.
  - Every chunk carries a per-chunk SHA-256 digest (`chunk_sha256`), and the final chunk carries the full-file SHA-256 digest (`file_sha256`). Finalization occurs only after streaming full-file SHA-256 verification succeeds; corrupt partials are discarded immediately.
- **File Clipboard Isolation**:
  - File clipboard metadata (`FileClipboardUpdate`) is exchanged only when **both** clipboard sync and file transfer permission are enabled (and remote control is active on an ordinary desktop).
  - Plain-text clipboard synchronization (`ClipboardUpdate`) remains intact and unaffected.
  - Raw Host file paths are never broadcast in clipboard updates; files are pulled on demand via authorized `FileClipboardFetch` over a dedicated file transfer connection.

## Drag and Drop

Files and folders can be dragged from Finder to a Host. Dragging copies: sources are only read. Every drop uses the per-device permission, conflict handling, verification and cancellation described above.

| Drop on | Result |
| --- | --- |
| **Remote desktop picture** | The file transfer window opens and asks for a remote folder. Nothing is sent, not even a file name, until you click **Save here**. |
| **Folder row in the remote file list** | The files go into that folder. |
| **Elsewhere in the remote file list** | The files go to the open folder. |
| **Elsewhere in the file transfer window** | The window asks for a remote folder, as above. |

- The Host does not report which folder or window lies under the pointer, so DeskPane never guesses a target from the drop position on the picture. A file drag is not forwarded as remote mouse input.
- Without permission or a connection, dropped files stay in the window as a pending choice. After access is granted, reconnect and confirm the folder. Further drops join the pending ones. If two pending items share a name, the later one stays pending until you send it separately.
- Dragging remote files to this computer is not available. Use **Download**. Single application windows do not exist in DeskPane yet, so they cannot accept drops.
- Windows and Linux clients share this window code. Dropping on them has not been tested on a real desktop.
- Verified so far: an automated drag from the real Finder to the remote file list on macOS. Dropping on the remote desktop picture, windowed and in full screen, has only been tested with simulated windows and drags.

## Traffic Priority Isolation

1. **QUIC Stream Priority**: `CONTROL_STREAM_PRIORITY (10)` > `VIDEO_KEYFRAME_STREAM_PRIORITY (5)` > `VIDEO_STREAM_PRIORITY (0)` > `FILE_STREAM_PRIORITY (-10)`.
2. **Outbound Frame Queue Priority**: `Control` (including `FileTransferCancel`) > `Input` > `Clipboard` > `FileTransfer`.
3. **Video-Aware Dynamic File Pacing**:
   - Chunk size is strictly bounded (`8 KiB ..= 48 KiB`, fitting safely inside `MAX_FRAME_BYTES = 128 KiB`).
   - A lock-free `VideoQueuePressure` monitor feeds active video queueing delay, in-flight bytes, keyframe status, and congestion events into `FileTrafficPacer`.
   - When no video is active, transfers run at full bounded chunk size (48 KiB). When video is active and queueing delay rises (`>= 8 ms`, `>= 20 ms`, `>= 40 ms`) or an IDR keyframe is in flight, file transfer dynamically shrinks chunk sizes down to 8 KiB, yields briefly, and applies AIMD backoff down to a safe 64 KiB/s floor before smoothly recovering once video drains.
   - Cancelling a transfer or dropping a file transfer connection never interrupts desktop control, video, audio, terminals, or other transfers.

## Windows-Specific Verification Notes

The following Windows-native paths are implemented cross-platform (`#[cfg(windows)]`) and should be verified on a native Windows Host:
- Win32 `CF_HDROP` clipboard read/write and `WM_CLIPBOARDUPDATE` file copy listener in `host/crates/deskpane-host/src/desktop/windows.rs` and `client-gpui/src/bridge/windows/clipboard.rs`.
- Elevated `--allow-file-transfer=<client_id>` UAC role handoff in `host/crates/deskpane-host/src/winsvc/mod.rs`.
- Native Windows NTFS symlink/junction rejection and reserved device name (`CON`, `NUL`, etc.) handling.
