# DeskPane UI Design Specification

Updated 2026-12-16

This document is the basis for implementing the DeskPane desktop interface. It is written for engineers and code agents who build the UI. For current features and plans see [../roadmap.md](../roadmap.md), for the protocol see [../../protocol/schema.md](../../protocol/schema.md), for the Windows Host see [../windows-host.md](../windows-host.md) and for terminal behavior see [../terminal.md](../terminal.md).

See the [language guide](../languages.md) for the current labels in English, Simplified Chinese and Traditional Chinese. Parentheses below retain the Simplified Chinese wording from the mockups.

- **Mockup sources**: [mockups/](mockups/), one artboard per `.dc.html`. They are only a **reference for layout, sizes, colors and wording**, not code to port. Pixel values can be read from the inline `style` attributes, and interaction states are in the script at the end of each file. The Windows desktop in the pictures is a placeholder. Device names, addresses and metrics are sample data.
- **UI stack**: the client uses Rust + GPUI + `gpui-kit` (`client-gpui/`). The Windows Host uses native Win32 / GDI (`host/crates/deskpane-host/src/bin/windows/`).
- Places where the design is ahead of the code are listed in section 12.

Code comments refer to the sections of this document by number. When adding or removing content, keep the numbers of sections 1–13 unchanged.

## 1. Product Shape and Processes

| Part | Platform | Description |
| --- | --- | --- |
| Client | macOS, Windows, Linux | Main window, session window, terminal window |
| Host | Windows | App or system service with a desktop agent and tray process (panel, tray menu, floating bar, pairing review window) |
| Host | Linux | App with one-time System sharing setup on KDE Wayland, or command-line Host |

The service runs in Session 0 and shows no interface. A separate process in the session of the logged-in user provides the panel and tray, and reads status over a named pipe. windows-host.md is authoritative for processes and privilege boundaries.

## 2. Artboard Index

| Artboard | Platform | Size | Source | Section |
| --- | --- | --- | --- | --- |
| Device details | macOS | 1280 × 820 | [Main.dc.html](mockups/Main.dc.html) | 6 |
| Device settings | macOS | 1280 × 920 | [Settings.dc.html](mockups/Settings.dc.html) | 6.1 |
| Terminal window | macOS | 1120 × 768 | [Terminal.dc.html](mockups/Terminal.dc.html) | 6.2 |
| Windows Host, waiting for connections | Windows | 860 × 580 | [Local.dc.html](mockups/Local.dc.html) | 7 |
| Pairing request review | Windows | 464 × 360 | [PairReview.dc.html](mockups/PairReview.dc.html) | 7.1 |
| Session window: status on click (**adopted**) | macOS | 1440 × 900 | [Session.dc.html](mockups/Session.dc.html) | 8 |
| Session window: bottom status bar (not adopted) | macOS | 1440 × 900 | [SessionStatusBar.dc.html](mockups/SessionStatusBar.dc.html) | 8 |
| Connection states: good, unstable, disconnected | macOS | Popover width 320 | [ConnectionStates.dc.html](mockups/ConnectionStates.dc.html) | 5, 8 |
| Control center, full content | macOS | Panel width 340 | [ControlCenter.dc.html](mockups/ControlCenter.dc.html) | 8 |
| Windows Host, being controlled | Windows | 860 × 580 | [Controlled.dc.html](mockups/Controlled.dc.html) | 9 |
| Tray menu and floating bar | Windows | 560 × 720 | [Tray.dc.html](mockups/Tray.dc.html) | 10 |
| Logo and application icons | All | 1120 × 620 | [Logo.dc.html](mockups/Logo.dc.html) | 3 |

Sizes include the drawn system title bar: the content area is 860 × 548 for the Windows panel, 464 × 328 for the review window and 1120 × 740 for the terminal. The device settings artboard is extended to 920 to show all content. The real window scrolls.

## 3. Design Tokens

The overall look uses the gpui-kit light theme (the HUD of the session window is translucent dark). Prefer the colors in `cx.theme()` when implementing. The table lists the values used in the mockups, already defined in `client-gpui/src/ui/theme.rs`.

### Colors

| Token | Value | Use |
| --- | --- | --- |
| `background` | `#FFFFFF` | Content background |
| `sidebar` | `#FAFAFA` | Sidebar and Windows Host panel background |
| `border` | `#E4E4E7` | Cards, dividers, input outlines |
| `border.subtle` | `#F4F4F5` | Dividers between list rows |
| `foreground` | `#18181B` | Body text |
| `muted.foreground` | `#71717A` | Secondary text, group titles |
| `secondary.foreground` | `#52525B` | Icons, supporting text |
| `list.active` | `#F0F0F2` | Background of the selected sidebar item |
| `primary` | `#2563EB` | Brand color, dot of a connected device, controlled status strip (switches use `#3B82F6` when on) |
| `primary.hover` | `#1D4ED8` | Link hover, text of selected setting options |
| `primary.soft` | `#EFF6FF` / outline `#BFDBFE` | Selected setting options, hover on action buttons, status strip of a waiting Host |
| `success` | `#16A34A`; tag background `#DCFCE7` / text `#166534` | Dot of a reachable device, “online” (在线), “service running” (服务运行中) |
| `warning` | Background `#FFFBEB` / outline `#FDE68A` / text `#92400E` | Pairing requests awaiting review, unstable connection |
| `danger` | `#DC2626`; text `#B91C1C`; outline `#FECACA` | Disconnect, leave the desktop, unpair |
| `video.surface` | `#0F1420` | Video area background without a picture |
| `hud.bg` | `rgba(24,24,27,0.82)` + outline `rgba(255,255,255,0.12)` | Session HUD, tooltips |

The contrast between all text and its background is at least 4.5:1. Color only supports the expression of a state. Every state must also have text, for example “not found” (未找到) or “online” (在线).

### Fonts

- Font stack: `Inter`, with `PingFang SC` (macOS) / `Microsoft YaHei UI` (Windows) as Chinese fallback. Monospace: `Menlo` (macOS) / `Consolas` (Windows), for fingerprints, pairing codes and the terminal.
- Sizes: page titles 18–22 / 700, card titles 14–15 / 600, body 14, secondary text 12–13, pairing code 28 / 600.
- Timers, frame rates and latencies use tabular figures (tabular-nums).

### Sizes

| Item | Value |
| --- | --- |
| Sidebar width | 248 |
| Sidebar item height | 36, corner radius 6 |
| Content header height | 56; session window title bar 44 |
| Content padding | Horizontal 32, top 24–28 |
| Card | Outline 1, corner radius 12, padding 20, gap between cards 20–24 |
| Button | Small 28, medium 32, large 40–48, corner radius 6 (large buttons 8) |
| Main action row | 64, icon 21, text 16 / 600 |
| Setting option button | 31, corner radius 7 |
| Switch | 36 × 20 |
| Minimum click area | 26 × 26 |

### Logo and Application Icons

The letter D is also a screen. The pointer cut out of its middle stands for operating another computer. The files are in [`assets/brand/`](../../assets/brand/):

| File | Use |
| --- | --- |
| `DeskPane.icns` | macOS application icon at 16, 32, 128, 256 and 512 points, each at 1× and 2× |
| `DeskPane.ico` | Icon of Windows programs, windows and the uninstall entry, 9 sizes from 16 to 256 |
| `tray-idle.ico`, `tray-active.ico`, `tray-paused.ico`, `tray-warning.ico` | Tray states, see section 10 |
| `deskpane-mark.svg` | Mark inside the interface, blue, without a tile |
| `deskpane-mark-mono.svg` | Monochrome mark that follows the text color, usable with `svg()` in GPUI |
| `DeskPane-1024.png`, `deskpane-icon-*.svg` | Source and promotional images |

- Leave at least 1/8 of the shape's width free on every side. Do not stretch, rotate or recolor the mark or add a shadow.
- On dark backgrounds use the white monochrome mark or an icon with a tile, not the blue mark directly.
- To change the shape, edit `assets/brand/build.py` and run `python3 assets/brand/build.py` to export everything again (macOS only). Do not edit exported files by hand.
- Both macOS clients bundle `DeskPane.icns` in `Contents/Resources` and reference it with `CFBundleIconFile`. Run `./scripts/check-macos-app.sh dist/DeskPane.app` on Apple silicon to check the signed release bundle and all ten icon sizes.

## 4. Component Mapping

Client components are imported from `gpui_kit::component`.

| Mockup element | Implementation |
| --- | --- |
| Switch | `switch::Switch`, `#3B82F6` when on |
| Volume, brightness | `slider::Slider` |
| Search box, pairing inputs | `input::{Input, InputState}` |
| Icon buttons in title bar and header | `button::Button` (ghost / outline, small), must have a tooltip and an accessibility label |
| Shortcut hint ⌃ ⌥ | `Kbd` |
| Display, video source, clipboard | Shared controls in `ui/preferences.rs`, light in device settings and dark in the control center |
| Main action row, segmented buttons, popovers | Own layout, sizes in sections 3, 6 and 8 |
| Windows panel, menu, floating bar | Win32 / GDI, without GPUI |

Icons use the `LucideIcon` set that comes with gpui-kit.

## 5. State Model

The following dimensions are independent of each other. **Do not merge them into one “connection state” enum.** They are defined in `client-gpui/src/model/state.rs`.

```text
VideoSignal        = NoDevice | NoSignal | Signal { width, height, fps, … }
HostLink           = Disconnected | Connecting | Connected { quality, transport } | Error
ControlState       = ViewOnly | Controlling | Paused
ClipboardSyncState = Off | On { last_synced_at }
```

`Controlling` only takes effect when the video has a signal and the Host is connected.

`Reach` is one more dimension. It only describes a device without a connection.

```text
Reach              = Online | NotFound | Unknown        (transport/presence.rs)
```

The sidebar, the header tag and the connection card use the same words and colors. Take the first row that applies:

| Device state | Dot and text |
| --- | --- |
| Connected | Blue, “Connected” (已连接) |
| Connecting | Amber, “Connecting” (连接中) |
| The last connection failed | Red, “Connection failed” (连接失败), until dismissed or retried |
| Answers right now, not connected | Green, “Online” (在线) |
| No answer on any known route | Grey, “Not found” (未找到) |
| This computer has no network, or the only route is a relay that it cannot reach | Light grey, “Unknown” (状态未知) |
| Not asked yet | Light grey, “Checking” (检查中) |

Never write “offline” (离线): a device that does not answer may be asleep, on another network or behind a firewall. The connection card adds one sentence for the last four rows where it helps. Do not bring back “standby” (待机). It only meant “not connected” and made reachable devices look switched off.

#### Checking reachability

- The check ends after the encrypted handshake with the paired key (QUIC, or TLS with the pinned certificate for a Host paired by address). No session starts, so the Host shows no visitor, and no Wake-on-LAN packet is sent. A proxy or TUN that accepts every address fails the handshake and does not count as an answer.
- Saved addresses, current LAN announcements and the saved relay are all tried, on every network interface. A fresh identity is used, so a running session keeps its relay slot.
- Check at launch, when the main window gets the focus, when the addresses of this computer change, when a paired device announces itself and otherwise every 60 seconds. One missed answer is checked again before “Online” changes. Nothing runs while the main window cannot be seen.

### Current connection indicator

The session signal icon tracks the control connection. Opening the icon shows video, audio and Host measurements separately. A still desktop, a held frame during recovery and a missing video signal do not change the network rating. Reconnecting or switching Hosts clears the measurements.

Each heartbeat supplies one observation. Three consecutive missed replies, round trips of at least 150 ms or intervals with at least three new QUIC send losses trigger a warning. Three consecutive changes in round-trip time of at least 50 ms also trigger it. Three healthy observations clear the warning. The client counts losses on its own QUIC sender since the previous observation. This count cannot measure incoming video loss or an end-to-end loss percentage.

### Proposed media diagnostics

The following mockup describes a future combined summary. It requires additional Host data. Keep these design targets separate from the current signal indicator.

| Summary | Condition | Icon |
| --- | --- | --- |
| Good (良好) | The video has a signal and the Host is connected | Three green bars, no text |
| Unstable (不稳定) | The Host is connected, but the network loses packets, the video drops frames or quality is reduced for lack of bandwidth | Two amber bars with “unstable” (不稳定) next to them |
| Disconnected (已断开) | The Host is disconnected or the connection failed | One red bar with “disconnected” (已断开) next to it |

Viewing only a capture card without ever having connected to a Host does not count as “disconnected”.

#### Proposed criteria for “Unstable”

Look at **loss and degradation**, not at latency or frame rate themselves. Any one of these makes the connection unstable:

| Metric | Calculation (last 5 seconds) | Enter | Recover |
| --- | --- | --- | --- |
| Network packet loss | Lost packets ÷ expected packets | ≥ 2% | < 1% |
| Video frame drops | Dropped frames ÷ (dropped frames + displayed frames) | ≥ 5% | < 2% |
| Reduced quality | Host target bitrate ÷ highest target bitrate reached in this session | ≤ 60% | > 75% |

Show “unstable” (不稳定) only after an enter threshold has been exceeded for 2 seconds, and return to “good” (良好) only after everything has stayed below the recovery thresholds for 5 seconds, so that the icon does not flicker. **These are initial values.** They need calibration with measured data and should be defined as constants in one place.

Data sources:

| Metric | Existing data | Still missing |
| --- | --- | --- |
| Network packet loss | The client has `lost_packets` and `rx_packets` of the audio stream | Video uses reliable streams. Lost packets are retransmitted and invisible to the client. The Host needs to report the loss count of the QUIC connection with `HostWindow`. Until then use the audio loss rate and show “—” without audio |
| Video frame drops | `pressure_skips`, `queue_full`, `expired`, `timeouts` and `send_failed` of the Host's `HostWindow`; frames dropped while decoding on the client | `skipped` mixes several reasons and can only be counted after it is split by reason |
| Reduced quality | `HostWindow.target_bps` | Nothing |

The following do **not** count as unstable:

- A very low frame rate while the desktop is still, for example 2 fps. No new picture is not a dropped frame. Do not calculate the drop rate when fewer than 30 frames should have been displayed in the window.
- A low maximum bitrate set by the user. After changing the limit, switching the display or reconnecting, record the highest target bitrate anew.
- `hold_skips` (a deliberate pause while repairing the picture) and `budget_skips` (pacing within the budget). A lower bitrate caused by them is still judged as “reduced quality”.
- High latency alone. It is displayed as usual but does not change the state.
- With a capture card the video does not cross the network, so video frame drops and quality are not calculated.

Below the title, the popover explains the reason in one line. Take the first match from top to bottom:

| Situation | Text |
| --- | --- |
| Dropped frames and reduced quality | Not enough network bandwidth, dropping frames and reducing quality (网络带宽不足，正在丢帧并降低画质) |
| Dropped frames only | Dropping frames, the picture may stutter (正在丢帧，画面可能不流畅) |
| Reduced quality only | Not enough network bandwidth, quality was reduced (网络带宽不足，已降低画质) |
| Packet loss only | Network packet loss, picture and sound may stutter (网络丢包，画面和声音可能卡顿) |

## 6. Device Details (macOS)

Source: [Main.dc.html](mockups/Main.dc.html). Sidebar 248 on the left, content on the right.

**Sidebar**, from top to bottom: 52 left free for the window buttons; logo and “DeskPane”; search box; “my devices” (我的设备) and “+” (pair a new device); device list, followed by “nearby, not paired” (附近未配对的设备) while there are any; “connect by address” (通过地址连接) in the group “connection” (连接). “Nearby” lists devices that announce themselves on the LAN and are neither paired nor this computer. A click opens the pairing sheet with the device selected. Names are unverified claims, so pairing still needs the comparison on both sides. The **Settings** (设置) entry stays at the bottom, outside the scrolling device list. It opens language, privacy and About DeskPane in the main pane. While a newer release is known, the Settings entry shows the small tag “Update” (有更新). There is no popup. The About card offers **Update and restart** (更新并重启), then shows progress, the question before interrupting a session, the failure with its reason, or the new version. See [../updates.md](../updates.md). Capture cards and device settings remain specific to the selected device.

**Header** (height 56): status tag, device name, “…” menu (copy address or connection code, unpair… — available for every saved device, including when not found or after a failed connection). On the right the notification button, and “return to session” (返回会话) while there is a session.

**Preview card**: the video area is at most 336 high and covered by a `rgba(9,11,16,0.55)` mask. In the middle “enter desktop →” (进入桌面 →), below it one line about the video source, for example “network video · 3840 × 2160 · 60 Hz” (网络视频 · 3840 × 2160 · 60 Hz). The card never opens the desktop by itself. It shows the first of these that applies:

| Situation | Picture |
| --- | --- |
| A local capture card is the video source of this device | Its live picture under the mask, read on this computer and not blurred |
| This Host is online and has sent its still | Blurred colors of the desktop from that moment, under the same mask, with the tag “Preview · today 10:41” (预览 · 今天 10:41) at the top left. Also during and after a session |
| The network desktop is open and a valid preview of the session has arrived | Blurred colors of that desktop, under the same mask, no tag |
| No preview | Background `#203453` and “No preview yet. An up-to-date Windows Host sends one while it is online” (暂无预览，最新版本的 Windows 主机在线时会自动发送) |
| Previews are off | Background `#203453` and “Open the desktop to start video” (进入桌面后开始显示画面) |

**Blurred preview**: the session window shows the desktop at normal quality. The device page never mirrors that picture. The Host reduces the desktop to 16 × 10 averaged cells, blurs them and only then sends this small color field. Ordinary text and icons are averaged away, but the rough layout, large shapes and colors remain visible.

The still is requested on a connection of its own (`session: snapshot`), once each time a paired Host comes online or has just been paired. It takes no control, starts no video and shows no visitor on the Host. The Host checks the pairing and the remote access switch before and after the capture. It sends nothing while the screen is locked or blank, and the client then asks again after 15 seconds and later once a minute while its window is visible. A still survives a hidden or closed desktop, stopped video and temporary loss of a display. The preview never wakes a physical or virtual display. Offline status, unpairing, a different pairing or key, confirmed loss of access and explicit protected desktop reports remove it. While the client is active it rechecks authorization about once a minute without taking a new picture. A local probe failure preserves the existing period and retry delay. If the Host is verifying a pairing, the client hides the preview until verification succeeds and a new still arrives. A transfer that closes unexpectedly prompts a separate permission check. Losing only file transfer access leaves the preview in place. Older Hosts and Linux Hosts do not send a still.

Clients only negotiate the session preview (`VideoHealth.preview`) after an older Host refuses the still as unsupported. The Host sends it only while remote access is on, the pairing is valid, the client confirms that it is displaying the video, and Windows reports an unlocked ordinary desktop without protected content. A sample lasts at most 3 seconds. The client hides it when a report arrives without one, after about a second without reports, and when the video pauses or the session ends. After a protected desktop, the same session can resume previews only with a fresh eligible frame. If a separate file transfer or terminal connection fails to verify the pairing, the client hides the session preview. A later successful handshake for the same pairing allows fresh fields to appear again in the open desktop. A confirmed revocation still blocks them.

Previews stay in memory and are never written to disk. Earlier versions saved a clear picture per device in `last_pictures`. The client no longer reads these files. It deletes them at startup and, if that fails, tries again every 10 seconds and on quitting. A file that stays locked can therefore remain on disk, but this version never shows it.

Settings › Privacy › “Show blurred desktop previews” (显示模糊处理的桌面预览) is on by default. Turning it off hides every preview immediately. Turning it on asks each Host that is online once more. It does not affect the session window or local capture cards.

**Main action row**: height 64, four equal parts, icon and text centered, separated by vertical lines 24 high. From left to right:

| Action | Behavior | Hover text |
| --- | --- | --- |
| View only (仅观看) | Enter the session without forwarding keyboard and mouse | Watch the picture without forwarding keyboard and mouse input (观看画面，不转发键鼠输入) |
| Terminal (终端) | Open the terminal window of this device | Open an independent multi-tab terminal for this device (打开此设备的独立多标签终端) |
| File transfer (文件传输) | Not available yet, text in `muted.foreground` | Coming soon (即将推出) |
| Device settings (设备设置) | Open 6.1 | Video source, display, audio, clipboard and remote control (视频源、显示器、音频、剪贴板和远程控制) |

The explanations **normally take no space**. They appear as a dark tooltip above the button only on hover or keyboard focus. Unavailable actions must be hoverable and focusable too, otherwise “coming soon” (即将推出) would never be seen.

**Information cards**, two columns of equal width:

- Connection details (连接信息): address, Host identity, audio, protocol and latency. If the last connection failed, a dismissible red notice is shown at the bottom of the card.
- Recent sessions (最近会话): at most 4 entries in the form “time · mode” with the duration, marked “recorded on this device” (本机记录) at the top right.

### 6.1 Device Settings

Source: [Settings.dc.html](mockups/Settings.dc.html). The title is “{device name} · device settings” (设备设置), with “back to home” (返回主页) on the right.

All options are **saved per device**. Changing one device does not affect others. If the device being viewed is not the device of the current session, show “only saved for this device, does not affect the current session” (仅保存到此设备，不影响当前会话).

| Card | Content |
| --- | --- |
| Display and clipboard (显示与剪贴板) | Display, virtual display switch, clipboard sync. Show mode, resolution, refresh rate and actions only when the switch is on. |
| Video and audio (视频与音频) | Video source (Network video and one External input dropdown for capture cards and built-in or virtual cameras), mute, volume, mute when the window loses focus, entry “capture and audio details” (采集与音频详情) |
| Remote control (远程控制) | Hide the local cursor while controlling, forward system shortcuts, reconnect automatically |
| About this client (关于此客户端) | Name of this computer, Client ID, network transport, configuration file path |

The switches in the mockup only show their style. The code is authoritative for default values.

The same selectors appear in the control center. Turn off original display temporarily disables the original main display. Mirror (the default) can use a lower shared mode. Extend adds desktop space.

The macOS app exposes the synthetic 4K test pattern only when launched with `--test`. For example, launch the app executable with `--test --source test` to start with that pattern. A normal launch keeps it out of the device list, including after hot-plug.

### 6.2 Terminal Window

Source: [Terminal.dc.html](mockups/Terminal.dc.html). One window per device, and one independent connection per tab.

- Tab bar, height 42: status dot, title, close button, “+”, and the device name at the far right.
- Toolbar, height 38: “copy” (复制), “paste” (粘贴), notices in the middle, and when disconnected “reconnect now” (立即重连), “reconnect” (重新连接) or “new shell” (新建 Shell) on the right.
- Bottom status bar, height 25: connection state and explanation on the left, shortcuts on the right while the connection is healthy.

## 7. Windows Host Panel

Source: [Local.dc.html](mockups/Local.dc.html). A single window with a fixed size of 860 × 548. Waiting for connections and being controlled are its two states. `ui.rs` is authoritative for coordinates. Closing the window only hides it in the tray. The service keeps running.

- **Top**: logo, “local Host” (本机 Host), service status tag.
- **Status strip** (height 120): light blue while waiting, with “service running · waiting for connections” (服务运行中 · 等待连接) and “disconnect and pause control” (断开并暂停控制). When paused, the button becomes “allow remote control” (允许远程控制).
- **Pair a new device** shows the LAN address, Ticket and certificate fingerprint. With the service installed, only an administrator can create or read the six-digit code and copy the pairing information. The ordinary panel shows the countdown and lets the user invalidate the code.
- **Windows service**: install, start or stop the service, uninstall the service.
- **Pairing warning** explains the access a paired device gets. A pending nearby request replaces this warning (see section 9).

### 7.1 Pairing Request Review

Source: [PairReview.dc.html](mockups/PairReview.dc.html). Opens from “view request” (查看申请) and stays on top.

It shows in this order the requesting device, device identifier, verification code (large blue text), a warning about the scope of the authorization and the remaining seconds. The buttons are “reject” (拒绝) and “review as administrator…” (以管理员身份审核…). If already elevated, the latter reads “allow pairing” (允许配对). The request expires automatically. The scope must be spelled out: once allowed, the device can remotely control all users, the login screen and administrator desktops.

## 8. Session Window (macOS)

Source: [Session.dc.html](mockups/Session.dc.html)

The **title bar** (height 44) only holds navigation and display switching. It **does not show frame rate, bitrate, latency, audio, timer or keyboard and mouse state**. From left to right:

1. Window buttons, “← back” (← 返回, leaves the desktop and disconnects the Host), device name.
2. Signal icon. A click opens the connection status popover, rules in section 5.
3. Display tabs: all displays reported by the Host, switched by a click. There is no closing or adding.
4. Right side: full screen (⌃⌘F) and control center, icons only.

The current connection status popover is 392 pixels wide. It shows the measured receive bitrate, capture, decode and display rates, round-trip time, changes in round-trip time and local QUIC send losses when available.

The original 320-pixel mockup proposes these rows, including two percentages that need more telemetry.

| Row | Content |
| --- | --- |
| Video (视频) | Source, codec, resolution; frame rate and bitrate on the right |
| Network packet loss (网络丢包) | Percentage of the last 5 seconds, amber above the threshold |
| Video frame drops (视频丢帧) | Percentage of the last 5 seconds, amber above the threshold |
| Audio (音频) | Source, codec; latency on the right |
| Host (主机) | Transport and address; latency on the right |
| Keyboard and mouse (键鼠) | Current state; the button on the right is “switch to view only” (切到仅观看), “enable control” (开启控制) or “retry connection” (重试连接) |
| Session duration (会话时长) | `HH:MM:SS` |

The keyboard and mouse tag of the former title bar could be clicked to toggle control. The button in the “keyboard and mouse” row takes over that function, which must not be lost.

**Alternative that was not adopted** ([SessionStatusBar.dc.html](mockups/SessionStatusBar.dc.html)): no signal icon in the title bar, and the same information permanently in a status bar 28 high at the bottom. It would always take away picture height and was therefore rejected. The mockup is only kept for comparison. Do not implement it.

**Video area**: fitted to the window in proportion. Black bars are not part of the picture.

**Control center**: top right, 16 from the edges, width 340, corner radius 12, `hud.bg`. Full content in [ControlCenter.dc.html](mockups/ControlCenter.dc.html).

1. Title and close button. In full screen the close button is replaced by “leave full screen” (退出全屏).
2. Display, virtual display switch and clipboard sync.
3. Network video and the External input dropdown, as in Device Settings.
4. Picture: fit to window or 1 : 1 original pixels, brightness.
5. Audio: mute, volume. For network video only, audio quality (automatic, PCM, Opus 128, Opus 256) and the actual current format.
6. Sync mode: automatic, game, media. While controlling, and if the Host recognized the foreground application, office, game or media can be remembered for that application, or the memory removed. Maximum video bitrate: automatic, 6, 12, 25, 50, 100, −, +, up to 240 Mbps. The steps are 1 Mbps below 20, 5 below 60 and 10 above. An older Host accepts 45 at most, so 45 replaces 50 and 100. Frame rate can follow the client screen at 0.5×, 1× (default), 1.5× or 2× its refresh rate, or use a custom limit of 15–480 fps. The heading shows the active limit. Both settings are saved per Host. Hosts without live adjustment use the new frame rate at the next stream start. Network video only.
7. Input: forward system shortcuts, hide the local cursor, relative mouse.
8. Performance statistics overlay for network video (Off / Minimal / Normal / Detailed). Outlined text on a translucent background sits in any corner or at the center of any edge. Top and bottom center use a horizontal layout. The overlay moves below overlapping hints. Ctrl + Alt + Del is available only while controlling.
9. “Leave the desktop and disconnect the Host” (退出桌面并断开主机), **fixed at the bottom**, does not scroll with the content.

If the content is taller than the window, only the middle part scrolls. Mouse events inside the panel are not forwarded to the Host, nor is the click outside the panel that closes it. In full screen the control center entry docks at the window edge.

**Release hint**: after control starts, “press ⌃ ⌥ to return mouse and keyboard to the Mac” (按 ⌃ ⌥ 把鼠标键盘交还给 Mac) is shown centered at the bottom and disappears after 3 seconds.

**Input rules**: keyboard and mouse are forwarded only when the window has focus, the video has a signal, the Host is connected and control is active. ⌃⌥ releases control. On loss of focus, signal or connection, all keys are released immediately.

## 9. Being Controlled (Windows)

Source: [Controlled.dc.html](mockups/Controlled.dc.html). The same window as in section 7. Only these areas change:

- The status strip becomes white on blue: “this computer is being controlled” (本机被控中) with a timer, and on the next line “{device} · {this computer} · keyboard, mouse and clipboard” (键鼠与剪贴板).
- The status strip offers “Hide in tray”, “Disconnect now” and “Disconnect and pause”. “Disconnect now” ends the incoming desktop session and keeps independent terminals open. The device may reconnect. “Disconnect and pause” rejects new connections until they are allowed again.
- While there is a pairing request, an amber card appears at the bottom right: requesting device, remaining seconds, “reject” (拒绝) and “view request” (查看申请).

## 10. Windows Tray and Floating Bar

Source: [Tray.dc.html](mockups/Tray.dc.html)

Double-click the tray icon to open DeskPane or restore the existing window. Right-click to open the native system menu. Windows decides how the menu looks. The service tray offers these actions:

```text
DeskPane                                             disabled
Being controlled (本机被控中)                          disabled, dynamic state
Network connection · … (网络连接 · …)                  disabled, shown when enabled
──────────
Open DeskPane (打开 DeskPane)                         default item
Copy pairing code (复制配对码)                         when the code is visible to this user
Create pairing code (生成配对码)                       requires administrator approval in service mode
Invalidate code                                      while a code is active
Copy pairing information / address / Ticket          hidden when unavailable
  (复制配对信息 / 复制地址 / 复制 Ticket)
──────────
✓ Allow remote control (允许远程控制)
Disconnect now                                      Disconnect all for terminal-only visits
──────────
Stop service (停止服务)                                depending on state: start service (启动服务) or
                                                     install and start service (安装并启动服务)
Uninstall service (卸载服务)                           hidden when not installed
──────────
Quit tray (退出托盘)
```

“Quit tray” (退出托盘) drops the current connection and stops clipboard sync and the notice about being controlled. An installed service keeps running. It requires confirmation.

**Tray icon**:

| State | File |
| --- | --- |
| Service running, waiting for connections | `tray-idle.ico` |
| Being controlled or a terminal in use | `tray-active.ico` (green dot) |
| Remote control paused, service stopped or not installed | `tray-paused.ico` (grey) |
| Service cannot be queried, waiting for the desktop agent | `tray-warning.ico` (amber dot) |

The icon must not be the only sign of a state. The tooltip has to spell out the current state.

The 504 × 40 floating bar appears at the top of the screen for three seconds each time control begins, including when a visitor switches from viewing to control. It shows the device name, timer and a disconnect button without taking focus. Drag it sideways or click the text to open DeskPane. The tray icon and tooltip continue to show the visit after the bar disappears.

## 11. Wording

- Use all three translations in the shared catalog. The client calls the other side the Host (主机), and the title of the Windows panel stays “local Host” (本机 Host). Technical terms such as Ticket and TLS stay in their original form.
- Buttons use verbs and state the consequence, for example “leave the desktop and disconnect the Host” (退出桌面并断开主机) or “disconnect and pause control” (断开并暂停控制).
- Session timers use `HH:MM:SS`. Durations in lists use “1 hour 12 minutes” (1 小时 12 分), times use “today 13:48” (今天 13:48) and “yesterday 22:05” (昨天 22:05).
- Write addresses as `IP:port · transport`, for example `192.168.1.20:39450 · LAN` (局域网).

## 12. Design Changes Still to Implement

These are the differences between the mockups and the code. The mockups take precedence:

1. Session title bar (`ui/session_window.rs`): remove the video, Host, audio, timer and keyboard and mouse tags. The control center button keeps only its icon. Add the signal icon and the connection status popover.
2. Control center (same file): remove the status tags and telemetry line at the top. That information moves to the popover. The reason for a failed connection has to move to the popover too and must not simply be deleted. “Leave the desktop and disconnect the Host” (退出桌面并断开主机) is fixed at the bottom.
3. Main action row (`ui/main_window.rs`): change the order to view only, terminal, file transfer, device settings. Add the unavailable “file transfer” (文件传输). Show the explanations on both hover and keyboard focus.

4. Connection status: summarize as good, unstable and disconnected according to section 5. The Host reports QUIC packet loss and splits the reasons of `skipped`.
5. Remaining application icon work:
   - Windows: `host/crates/deskpane-host/build.rs` compiles `DeskPane.ico` into the executable as a resource, and the window class uses the same icon.
   - Tray: `notify_icon` in `ui.rs` currently draws the icon pixel by pixel. Load `tray-*.ico` by state and DPI instead.
   - Mark inside the interface: replace `deskpane_logo` in `ui/theme.rs` and the two rectangles in `paint` of the Windows panel.

## 13. Acceptance Checklist

- [ ] Layout, spacing, colors and wording match `mockups/`.
- [ ] The session title bar only has back, device name, signal icon, display tabs, full screen and control center.
- [ ] The signal icon and control center stay usable in a narrow window.
- [ ] Video and Host status are shown in separate rows of the popover and do not influence each other. When either gets worse or disconnects, there is a visible hint without opening the popover.
- [ ] Sustained poor heartbeat measurements trigger “Unstable”. Three healthy measurements restore “Good”.
- [ ] A still desktop, a manually limited bitrate, video recovery and a single latency spike leave a healthy connection green.
- [ ] View only and control can be switched in the popover. `⌃⌥` releases control.
- [ ] Explanations of the main action row normally take no space and appear on hover and keyboard focus.
- [ ] Changing the settings of one device does not affect other devices or the current session.
- [ ] However long the control center content is, “leave the desktop and disconnect the Host” (退出桌面并断开主机) is always visible.
- [ ] After the Windows panel is closed, the tray remains and the service keeps running.
- [ ] Pairing requests expire automatically and the countdown is correct.
- [ ] The macOS Dock, Windows taskbar and tray show the new icon, and the tray icon follows the state.
- [ ] Icon buttons have tooltips and accessibility labels, and text contrast is at least 4.5:1.
