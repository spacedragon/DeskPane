Update both devices to get every change in this release.

## Install the gamepad driver from the app (Windows Host)

To use a remote gamepad, a Windows Host needs the third-party ViGEmBus driver. You can now install it from DeskPane.

1. On the Windows PC running the game, open **Remote access** and find **Virtual gamepad driver**.
2. If the driver is missing, choose **Install gamepad driver**. DeskPane downloads ViGEmBus 1.22.0 and checks the file and its signature before opening the installer.
3. Approve the Windows prompt and finish setup. Restart Windows if DeskPane asks you to.
4. Choose **Allow gamepad** for a trusted device, then reconnect. Installing the driver does not give any device access.

## Share copied text with a Linux Host

You can now copy and paste plain text in both directions between a Mac or Windows client and a Linux Host running KDE Wayland. This is experimental and off by default.

- **Turn it on.** Add `--share-input --share-clipboard` when you start desktop sharing on the Host. See `docs/linux-host.md` in the Linux package for the full command. On the client, turn on **Clipboard sync** for that Host and take control.
- **Know what you share.** While sync is active, the controlling device receives text copied in any application on the Host desktop, which can include passwords. There is no separate clipboard prompt.
- **When it works.** The client must have control, video must be running and the desktop must be unlocked. Sharing starts with the next copy, so text already on the clipboard is not sent.
- **Limits.** Each copy can hold up to 64 KiB of UTF-8 text. The Host also skips text that exceeds 128 KiB once encoded for sending, which can happen with many escaped characters. Images, files and the middle-click selection are not shared. X11 Hosts, Gaming Mode and terminal-only sessions are not supported.

## Smoother video

- **Games on a 60 Hz Mac.** In Game mode, the Mac client now drops fewer pictures that it has already decoded. In a test with an earlier build at 4K60, losses fell from 2.94 to 0.31 pictures per second.
- **Windows Hosts with AMD graphics.** DeskPane now uses AMD's own encoder (AMF) automatically on supported hardware and falls back to Media Foundation if it is unavailable. It also limits the data bursts caused by sudden scene changes. Open **Connection details** during a stream to see the encoder in use.
- **Short network interruptions.** Windows Hosts now look for more evidence of congestion before lowering the bitrate, so a brief interruption is less likely to reduce picture quality for long.
- **Slow disks.** A slow log write on the Host no longer holds up capturing and sending video.

## Simpler virtual display and video source settings

These controls look the same in **Device settings** and the control center of a session.

- **Virtual display.** Mode, size and refresh rate appear only when **Enable virtual display** is on. Choose **Mirror**, **Extend** or **Turn off original display**.
- **Check your saved mode.** Mirror is now the default and replaces the earlier **Replace main** setting. It can use a lower resolution or refresh rate. To use the virtual display as the main display instead, choose **Turn off original display**. The original display returns when you disconnect.
- **External input.** Capture cards, built-in cameras and virtual cameras are now in one **External input** menu, separate from **Network video**.
- **Test pattern.** The Mac app lists the 4K test pattern only when started with `--test`. Quit DeskPane, then run `/Applications/DeskPane.app/Contents/MacOS/DeskPaneGPUI --test`.

## Known limitations

- **Gamepad driver.** ViGEmBus is no longer maintained. We have not completed an installation on a PC that never had the driver, or tested with a physical controller.
- **Pauses on AMD Hosts.** A 120-second FurMark run on an AMD Host with the merged changes showed no further pauses. We have not found the cause of two earlier pauses of about 0.5 and 1.7 seconds, so pauses can still occur.
- **AMD decoding on Windows clients.** The picture may be visibly corrupted when a Windows client decodes video with AMD graphics. We saw this with AMD's own decoder and have not yet checked it on a Windows client.
- **Encoder coverage.** We tested AMF on one AMD graphics card and driver. Since the video changes in this release, we have not retested NVIDIA or Media Foundation encoding or fully verified live bitrate changes on physical hardware.
- **Mac game video.** We have not retested the merged change on a physical screen. Some pictures can still be lost during fast scene changes, and latency may rise slightly. A 60 fps target does not guarantee 60 displayed frames every second.
- **Low bandwidth.** If the available bandwidth drops sharply, some audio may be lost and video can take several seconds to recover.
- **Linux clipboard.** We tested with a virtual KDE desktop and simulated permissions, not with interactive approval on a real desktop. Without a clipboard manager, text received from the client may disappear from the Host when sharing ends.
- **Virtual display.** We have not tested the new controls against a physical Windows display setup.
- **Long streams.** We have not completed the planned 10-minute 4K60 streaming tests over Ethernet and Wi-Fi.
- **Windows service.** We have not tested upgrading an installed service and rolling it back on a physical PC.
- **Blurred previews.** We tested hiding previews with simulated Windows lock, sign-in and administrator prompts. We have not verified on a physical PC that previews disappear and no picture is saved when the screen locks or protected content is masked and unmasked.
- **Steam Deck.** We tested the interface on a virtual display, not on the device’s physical desktop.
- **Scene detection.** Automatic detection may select Game for a film or presentation. Choose Media or Office manually if needed.

## Installation

- **macOS** (Apple silicon, macOS 13 or later). Extract the macos-arm64 ZIP, quit the previous copy and move `DeskPane.app` to Applications. The app is ad hoc signed and has no Apple notarization. macOS may ask for permissions again.
- **Windows** (x64). Extract the windows-x86_64 ZIP into a trusted local directory and run `deskpane.exe`. To update an installed service, quit the old app, run the new executable and choose **Remote access → Update service**. Pairings are retained. The executable is unsigned and SmartScreen may show a warning. If `VCRUNTIME140.dll` is missing, install the Microsoft Visual C++ 2015–2022 x64 runtime. See `docs/windows-client.md` in the package.
- **Linux and SteamOS** (x86_64, glibc 2.31 or later). Extract the linux-x86_64 tarball and run `./deskpane` for the app or `./deskpane --host` for the headless Host as an ordinary user. See `docs/linux-host.md` for desktop sharing dependencies.

Compare the downloaded archive with `SHA256SUMS.txt` to check its integrity. Each package includes the [PolyForm Shield 1.0.0 license](https://polyformproject.org/licenses/shield/1.0.0), NOTICE and third-party notices.
