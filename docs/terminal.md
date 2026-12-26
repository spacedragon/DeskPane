# Independent Terminal

Open the command line of a paired Host directly from the Mac, without opening the desktop and without any audio or video streams. The terminal uses the same encrypted transport and device pairing as the desktop, and needs no further permission. The following describes Windows. For building the Linux preview, trying it on loopback, its capabilities and the limits on SteamOS, see [Linux Host](linux-host.md).

## Preparation

1. Run the DeskPane service on Windows and log in a user. The Mac must be paired first, see the [pairing instructions](../README.md#gpui-pairing-over-iroh-or-tls).
2. Pairing includes the terminal, see [What Pairing Allows](pairing.md). A Windows Host of version 0.2.3-rc.5 or earlier still withholds it until you allow the device there or update the Host.

Foreground mode requests elevation by default, and an elevated Host refuses to open terminals. If you need the terminal, use `deskpane-host.exe serve --no-elevate`, at the price of not being able to control administrator windows. Service mode does not have this trade-off.

## Usage

Select a Host in DeskPane and click the terminal button in the title bar of its details. There is one terminal window per Host. Every tab has its own connection and its own shell. Tabs do not affect each other and do not take up desktop control.

| Action | Keys |
| --- | --- |
| New tab, close tab | ⌘T, ⌘W |
| Switch tabs | ⌘1 to ⌘9, ⇧⌘[, ⇧⌘] |
| Copy the selection, paste | ⌘C, ⌘V |
| Interrupt a program | Ctrl+C |
| Larger, smaller, original font size | ⌘+, ⌘-, ⌘0 |

- Drag the mouse to select text. The scroll wheel shows the last 5000 lines of history, or sends up and down arrow keys in full-screen programs.
- Option works as the Meta key, for example Option+B moves left by one word. It can therefore not be used to type special characters. Paste them instead.
- While an input method is composing, keys only go to the input method and are sent after confirmation.
- Pasting removes control characters other than line breaks and tabs. More than 1 MiB at once is refused as a whole, never sent in part. **If the program has not enabled bracketed paste mode, several lines are executed one by one.** This is usually the case for PowerShell 5.1, which ships with Windows.

Closing a tab or window immediately ends the programs in it, including child processes started by the shell.

### Reconnecting

After an unexpected disconnect the Host keeps the shell for 30 seconds. During this time the client automatically authenticates again and returns to the same shell. While disconnected:

- Programs keep running. At most 256 KiB of output is kept. Beyond that the oldest part is dropped, with a notice after reconnecting.
- Keyboard input is neither stored nor sent later.

After more than 30 seconds the shell and its child processes are ended. Click “New shell” (新建 Shell) to start again. When DeskPane quits completely there may not be time to notify Windows. The shell then ends after at most 30 seconds.

### Messages and What to Do

| Message | What to do |
| --- | --- |
| This Host still limits terminals (此主机仍限制终端使用) | Only Hosts of version 0.2.3-rc.5 or earlier show this. Update DeskPane on the Host |
| The pairing is invalid or was revoked (配对已失效或已被撤销) | Pair again |
| Remote access is turned off on the Host (主机已关闭本机被控) | Turn on remote access on the Host |
| no active console session | Log in locally on Windows first |
| refusing to run a terminal … | The current identity may not run a terminal, see the next section |
| too many open terminals | Each device can run at most 16 at the same time. Close some first |
| This Host version does not support independent terminals (此主机版本不支持独立终端) | Upgrade the Windows side |

## Security Boundaries

- **Identity**: the shell runs as the ordinary user logged in at the physical console. The service obtains that user's token through `WTSQueryUserToken`, while a foreground Host uses its own token. Tokens that belong to SYSTEM, a service account or another session, are elevated, have the administrators group enabled or have high integrity are always refused. Dropping privileges is not attempted. Administrator accounts with UAC turned off and the built-in Administrator account can therefore not use the terminal.
- **What it can do**: the terminal has all permissions of that user. Every file an ordinary user can read or write and every program the user can run is available to a paired device. If UAC is triggered from the terminal, the confirmation only appears on the secure desktop of Windows.
- **When it is checked again**: opening and resuming both check the device token and the remote control switch. Revoking the pairing or turning off remote access immediately ends open terminals. “Disconnect now” (立即断开) also closes all terminals.
- **Who can grant it**: whoever can approve a pairing. In service mode that needs an administrator. In foreground mode it is decided by the users who can operate the application or its console, or read and write its configuration.
- **Resources**: on Windows every shell runs in its own job object. On Linux, closing cleans up all process groups in the same PTY session. The whole Host runs at most 64 terminals. If the terminal window reads slowly, the Host makes the program wait and does not buffer output without limit.
- **Logs**: terminal input and output are not recorded.

For protocol details see the [control protocol](../protocol/schema.md#5-independent-terminal).

## Current Limits

- Mouse operation of programs, terminal titles, hyperlinks and images are not supported.
- On Windows the shell is always PowerShell, or `cmd.exe` if it is missing. Linux uses `$SHELL`, or `/bin/sh` if it is not set. Neither can be chosen in the client.
- When the Host stops or restarts, or the service recreates its agent because a user logs in, logs out or switches, all terminals end and cannot be resumed. New tabs use the current console user.
