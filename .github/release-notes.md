Update both devices to get every change in this release.

## Before you update

- **Review paired devices before updating the Host.** A paired device can view and control this computer and use everything the Host offers, including files and the terminal. This also applies to devices you paired earlier, even if you turned off individual features. **On the Host, unpair any device that should not have this access.** See [what pairing allows](https://github.com/spacedragon/DeskPane/blob/main/docs/pairing.md).
- **Remote access is on by default.** If you turned it off, it stays off. The Host still lets you disconnect or unpair a device, or turn off remote access for everyone. The separate switches for files, terminal, gamepad and clipboard are gone. On the client you can still choose **Clipboard sync** and **Use my gamepad** for each device.
- **Update both ends** to see the Host's frame rate before the limit and to get the new nearby pairing checks on both devices. Temporary resolution changes on slow connections need an updated Windows Host and an updated Mac client.
- **Frame rate.** Update the client for the new choices and the Host to apply the limit in all modes. An rc.5 client can still use its existing choices with an updated Host.
- **Windows service.** Update the installed service and its tray together. An rc.5 client can already use pairing codes and sync images with the new service. An older service still syncs text only and may ask you to approve a code after entry.
- **Command line.** The Host no longer issues a code at startup by default. Type `pair` when you need one. Check existing Windows logon tasks for `--open-pairing` or a fixed `--pairing-code` and remove those options to stop issuing codes at every sign-in.

## Choose a frame rate for each computer

A Windows Host sends the picture at the resolution of the display you select on the Host. The frame rate limit follows the screen you use to view it on the client.

- **Follow your screen.** In the control center, set **Frame rate** to **0.5×**, **1×** (the default), **1.5×** or **2×** the refresh rate of the client screen. Move the session to another screen and the limit follows it. Choose **Custom** for a fixed limit from 15 to 480 fps.
- **Send the latest picture.** In Office, Media and Game modes, the Host sends new pictures as it renders them up to that limit. With a 60 fps limit, a game running at 45 fps sends 45 pictures a second. At 90 fps, DeskPane takes the latest picture for each of the 60 frames. The Host display's refresh rate no longer imposes a separate limit.
- **Older Hosts.** If the Host cannot change the limit while connected, the new setting takes effect the next time you open the desktop.

## When the connection slows down

A Windows Host now lowers picture quality first to keep motion smooth. The frame rate can still drop if the connection or the computer cannot keep up.

When even the lowest quality takes too much bandwidth, a Windows Host streaming to a Mac can temporarily send half the width and height. The desktop stays the same size, windows stay in place and clicks still land in the same spot. DeskPane returns to full detail when the connection recovers or the picture stays still. Other clients keep the original resolution.

## Clearer performance stats

- **Compare the rates.** In **Normal** and **Detailed**, **Host** counts picture updates before the limit, **Sent** counts frames sent and **Display** counts frames shown on the client. A dash means the measurement is unavailable. A still desktop can show zero.
- **See more of the desktop.** The background is more transparent and the white text has a black outline. The stats sit against the edge of the window in any of eight positions, including over black bars.
- **Office High-Clarity (4:4:4).** The control center now wraps long messages so you can read the whole reason when 4:4:4 is unavailable.

## Copy and paste

- **Images with the Windows service.** Copy a picture or screenshot on either computer and paste on the other. Turn on **Clipboard sync** on the client and take control. Keep the tray running on the Host with a user signed in and the desktop unlocked. Copy again after unlocking.
- **Switching windows.** If the new session takes too long to start syncing, DeskPane retries automatically while the window stays in front. After a long delay, click or press a key in the remote desktop and copy again. A view-only window or one with sync off leaves the previous session syncing in the background.
- **Linux.** On X11 and Wayland, DeskPane stops reading new text when it loses clipboard access. If access returns, pressing Paste again for a canceled copy no longer pastes older text from the Host. Make a fresh copy.

## Pair and manage devices

- **With a code.** Choose **Remote access → Create pairing code** on the Host and enter the six digits on the client. That completes pairing. Keep the code private. The first device to use it gets access. It works once for up to five minutes.
- **Nearby.** Select the Host on the client. Compare both groups of digits on the two screens and approve on the Host only if they match. Pairing needs a direct connection on the same private IPv4 network. Brief network changes can now leave the request open with the same digits. If the connection breaks, start again and compare the new digits.
- **Windows service.** An administrator must authorize creating a code or approving a nearby request.
- **Remove a saved device.** We removed the **Unpair** icon from each row in the device list. Select the device and choose **… → Unpair…** next to its name, even if it is offline. This removes it from the client only. To stop a device from connecting, unpair it on the Host.

## Linux

The Linux app now has the same device list, pairing screens and session controls as the Mac and Windows apps. A Linux Host now uses the computer's name by default.

- **Set up sharing once.** On KDE Plasma (Wayland), open **Remote access → System sharing** on the Host and click **Set up**. Devices paired nearby or with a connection code can then view and control the desktop without another prompt on reconnect or app restart. Choose **Revoke access** to stop sharing.
- **Change the frame rate while connected.** Linux Hosts now follow the client's limit, even in view-only sessions. Older clients that cannot adjust the frame rate are still limited to 30 fps.

## Leaving a virtual display

When you have control and leave the desktop, close its window or quit DeskPane, the Windows Host starts removing the virtual display right away. If the connection drops unexpectedly, the Host keeps the display for 60 seconds so you can reconnect.

## Known limitations

- **Video.** DeskPane does not support HDR. Hardware checks of the new Windows frame rate and picture quality changes are still in progress.
- **Linux Hosts.** Video is still limited to 1280 × 800 with software H.264 encoding and a fixed target of 3.5 Mbps. The app shares video, keyboard and mouse only. For audio or clipboard sync, see the [Linux Host command line options](https://github.com/spacedragon/DeskPane/blob/main/docs/linux-host.md). We tested sharing and frame rates with virtual displays. A physical display, sleep and a hardware reboot remain untested.
- **Quitting on a Mac.** On a slow connection, quitting directly from the Dock can leave the virtual display active for 60 seconds. Use **⌘Q** or quit from the app menu. We tested the exit fix with local connections and simulated desktops.
- **Clipboard.** We tested Windows image sync with a separate tray process and a private clipboard. We have not tried it through an installed service between computers, at a real lock screen or across a switch between users. Window switching used simulated clipboards and Linux paste tests used virtual desktops.
- **Pairing and stats.** We have not tested the final nearby pairing changes between physical devices or the new Windows administrator prompts. We checked the stats on simulated screens. Moving between physical screens and fitting around a Mac camera cutout still need testing.

## Installation

- **macOS** (Apple silicon, macOS 13 or later). Extract the macos-arm64 ZIP, quit the previous copy and move `DeskPane.app` to Applications. The app is ad hoc signed and has no Apple notarization. macOS may ask for permissions again.
- **Windows** (x64). Extract the windows-x86_64 ZIP into a trusted local directory and run `deskpane.exe`. To update an installed service, quit the old app, run the new executable and choose **Remote access → Update service**. Pairings are retained. The executable is unsigned and SmartScreen may show a warning. If `VCRUNTIME140.dll` is missing, install the Microsoft Visual C++ 2015–2022 x64 runtime. See `docs/windows-client.md` in the package.
- **Linux and SteamOS** (x86_64, glibc 2.31 or later). Extract the linux-x86_64 tarball and run `./deskpane` for the app or `./deskpane --host` for the headless Host as an ordinary user. See `docs/linux-host.md` for desktop sharing dependencies.

Compare the downloaded archive with `SHA256SUMS.txt` to check its integrity. Each package includes the [PolyForm Shield 1.0.0 license](https://polyformproject.org/licenses/shield/1.0.0), NOTICE and third-party notices.
