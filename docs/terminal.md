# Independent Terminal

Open the command line of a paired Host directly from the Mac, without opening the desktop and without any audio or video streams. The terminal uses the same encrypted transport and device pairing as the desktop, but needs separate permission on the Host. The following describes Windows. For building the Linux preview, trying it on loopback, its capabilities and the limits on SteamOS, see [Linux Host](linux-host.md).

## Preparation

1. Run the DeskPane service on Windows and log in a user. The Mac must be paired first, see the [pairing instructions](../README.md#gpui-pairing-over-iroh-or-tls).
2. Allow this Mac to use the terminal on Windows. **Pairing itself does not include terminal permission. It is off by default for new and existing pairings.**

| Run mode | Allow | Withdraw |
| --- | --- | --- |
| Service and tray | “Terminal permission” (终端权限) under “access policy” (访问策略) in the panel, or “independent terminal permission” (独立终端权限) in the tray menu. Tick the device and confirm UAC | Untick it in the same menu, no administrator needed |
| Foreground `serve` of the development console Host is running | Enter `terminal allow <id>` in its console | `terminal deny <id>` |
| No foreground Host is running | `deskpane-host.exe terminal allow <id>` | `deskpane-host.exe terminal deny <id>` |

Use `devices` to look up the device ID. The subcommands only change the saved settings and do not notify a running Host.

Foreground mode requests elevation by default, and an elevated Host refuses to open terminals. If you need the terminal, use `deskpane-host.exe serve --no-elevate`, at the price of not being able to control administrator windows. Service mode does not have this trade-off.

## Usage

Select a Host in DeskPaneGPUI and click the terminal button in the title bar of its details. There is one terminal window per Host. Every tab has its own connection and its own shell. Tabs do not affect each other and do not take up desktop control.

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

After more than 30 seconds the shell and its child processes are ended. Click “new shell” (新建 Shell) to start again. When DeskPane quits completely there may not be time to notify Windows. The shell then ends after at most 30 seconds.

### Messages and What to Do

| Message | What to do |
| --- | --- |
| This Mac has no terminal permission yet (此设备尚未获得终端权限) | Allow it on Windows as described above |
| The pairing is invalid or was revoked (配对已失效或已被撤销) | Pair again |
| Windows has paused remote control (Host 已暂停远程控制) | Resume remote control on Windows |
| no active console session | Log in locally on Windows first |
| refusing to run a terminal … | The current identity may not run a terminal, see the next section |
| too many open terminals | Each device can run at most 16 at the same time. Close some first |
| This Host version does not support independent terminals (此 Host 版本不支持独立终端) | Upgrade the Windows side |

## Security Boundaries

- **Identity**: the shell runs as the ordinary user logged in at the physical console. The service obtains that user's token through `WTSQueryUserToken`, while a foreground Host uses its own token. Tokens that belong to SYSTEM, a service account or another session, are elevated, have the administrators group enabled or have high integrity are always refused. Dropping privileges is not attempted. Administrator accounts with UAC turned off and the built-in Administrator account can therefore not use the terminal.
- **What it can do**: the terminal has all permissions of that user. Every file an ordinary user can read or write and every program the user can run is available to an allowed device. If UAC is triggered from the terminal, the confirmation only appears on the secure desktop of Windows.
- **When it is checked again**: opening and resuming both check the device token, the terminal permission and the remote control switch. Withdrawing terminal permission, revoking the pairing or pausing remote control immediately ends open terminals. “Disconnect now” (立即断开) also closes all terminals.
- **Who can grant it**: in service mode, enabling terminal permission needs an administrator, withdrawing it does not. In foreground mode it is decided by the users who can operate its console or read and write its configuration.
- **Resources**: on Windows every shell runs in its own job object. On Linux, closing cleans up all process groups in the same PTY session. The whole Host runs at most 64 terminals. If the terminal window reads slowly, the Host makes the program wait and does not buffer output without limit.
- **Logs**: terminal input and output are not recorded.

For protocol details see the [control protocol](../protocol/schema.md#5-independent-terminal).

## Current Limits

- Mouse operation of programs, terminal titles, hyperlinks and images are not supported.
- On Windows the shell is always PowerShell, or `cmd.exe` if it is missing. Linux uses `$SHELL`, or `/bin/sh` if it is not set. Neither can be chosen in the client.
- When the Host stops or restarts, or the service recreates its agent because a user logs in, logs out or switches, all terminals end and cannot be resumed. New tabs use the current console user.
