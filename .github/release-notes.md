Update both devices to get every change in this release.

## Before you update

- **Performance stats.** If you had them on, they now appear as **Normal** at **Bottom Right**. Choose **Detailed** in the control center to see all values again.
- **Clipboard sync now includes images.** The existing switch covers text and images. On a Linux Host, so does `--share-clipboard`.
- **Closing the window on Linux.** Where the new tray icon is available, closing the main window keeps DeskPane running. Choose **Quit DeskPane** in the tray menu to end it.

## Copy text and images between computers

Copy on one computer and paste on the other, in both directions. Turn on **Clipboard sync** for the Host and take control. The Host must allow clipboard sync too.

| Host | Text | Images |
| --- | --- | --- |
| Windows, DeskPane running as an app without the service | Yes | Yes |
| Windows, installed service | Yes | No |
| Linux with KDE Wayland, started with `--share-input --share-clipboard` | Experimental | Experimental, PNG only |

Mac and Windows clients support text and images. Linux clients support text and PNG images, which is experimental. Copied files are handled separately, as before.

- **Paste what you just copied.** The paste shortcut in the remote desktop now waits up to 20 seconds for the new content. If it does not arrive, DeskPane pastes nothing and tells you why.
- **Fewer lost copies on Windows.** A copy could disappear while another program was reading the clipboard. DeskPane now tries again.
- **Off means off.** After either side turns sync off, DeskPane drops waiting copies and sends no new ones. Content already on its way can still arrive. To share something you copied while sync was off, copy it again.
- **Know what you share.** While sync is active, text and images copied in any application can reach the other computer, including passwords.
- **Limits.** Text can hold up to 64 KiB. Images can have up to 33,177,600 pixels (such as 7680 × 4320), 16,384 pixels per side and 32 MiB as PNG. Rich text is not synced.

## Drop files from Finder

On a Mac, you can now drag files and folders from Finder to a Host. The Host must grant file access with **Allow files**.

- **On the remote desktop.** The file transfer window opens. Choose a remote folder and click **Save here**. Nothing is sent before that, because DeskPane cannot tell which remote folder is under the pointer.
- **In the file transfer window.** Drop on a folder in the remote list to send files there, or elsewhere in the list to use the open folder.
- **Interrupted transfers.** Transfers cut off by a reconnect no longer stay at "running" and can be resumed. Resuming a large upload is also less likely to break its connection.

Dragging remote files to your computer is not available yet. Use **Download** instead.

## Games

- **Frame rate follows the game.** In Game mode, a Windows Host now sends frames as the game produces them, up to the **Frame rate** set on the client. DeskPane no longer lowers this limit to the refresh rate of the Host display. Office and Media modes work as before.
- **The gamepad stays connected.** Opening the control center during a game no longer disconnects the virtual gamepad on the Host. It still disconnects when you leave the session window or switch to view only.

## Choose the starting bitrate

DeskPane now recommends a bitrate based on resolution, frame rate and video format, for example 20 Mbps for 1080p60 and 75 Mbps for 4K60 with HEVC. In automatic mode, the stream starts there and then adapts to your connection. Connections with high latency still start lower.

- **Change the start.** In **Auto (no cap)**, move the bitrate slider in the control center. This sets only the starting point, so the bitrate can still rise or fall.
- **Set a limit.** Choose **Manual cap** or one of the presets. Limits you saved earlier stay in place.

The slider appears only if the Host has this update too.

## Clearer performance stats

- **Three levels.** **Minimal** shows frame rate and latency. **Normal** adds the mode and connection route. **Detailed** shows everything.
- **Six positions.** Place the stats in any corner, or at the top or bottom center in a single row where space allows.
- **Easier to see through.** A translucent background replaces the nearly black box. Changing numbers no longer move the layout.

## Manage saved devices

- **Remove a device that is offline.** Every saved device in the sidebar now has its own **Unpair** button. It also works when the device is offline or its status is unknown.
- **What is removed.** Unpairing deletes the pairing and all settings for that device from this computer. It does not change the Host, where you can remove this computer separately.
- **Safer removal.** Devices with the same name are numbered. If the change cannot be saved, DeskPane tells you and leaves your sessions open.

## Linux tray icon

On desktops that support it, such as KDE Plasma, DeskPane now shows a tray icon with its status. Use the menu to open DeskPane, disconnect a remote terminal or quit. If the tray disappears while the window is hidden, the window comes back. Without a tray, closing the main window still quits DeskPane.

## Known limitations

- **Clipboard between computers.** We have not yet tested copying and pasting between two physical computers. Tests on a single Windows computer passed. They did not cover an installed service or the final change to the sync switch.
- **Older copies.** Some apps supply copied text only when they exit. If that happens after you turn sync back on, text copied while it was off can be sent.
- **Copying on both sides.** If you copy on both computers at almost the same time, either copy can win. Copy again if the wrong one did.
- **Linux clipboard.** We tested with virtual desktops and simulated permissions, not on a physical desktop. Without a clipboard manager, received content may disappear when sharing ends.
- **Finder drops.** We tested dropping on the remote desktop, in a window and in full screen, only in simulation. An automated drag from the real Finder to the remote file list passed.
- **Game frame rate.** On one AMD Host, a 4K60 stream averaged 59.6 fps. At 1440p with a limit of 120 fps, a game ran at about 64 fps and DeskPane sent the same rate. We have not measured games running at 80 to 120 fps.
- **Gamepad.** We have not retested the connection fix with a physical controller. ViGEmBus, the Windows driver, is no longer maintained, and we have not completed an installation on a PC that never had it.
- **Recommended bitrate.** The values are estimates, not the result of picture quality measurements. So far, only automated tests cover this change.
- **Performance stats.** We have not checked the new layout in a live session, on a display with a notch, or on Windows and Linux screens.
- **Linux tray.** We have not tested it in Gaming Mode. On KDE Plasma we checked the icon, menu and quitting, but not hiding and reopening the window by clicking.
- **Linux desktop sharing.** You cannot start it from the app window yet. Use the command line as described in `docs/linux-host.md`.
- **Updating from rc.4.** We have not yet tried the in-app update from rc.4 to rc.5.
- **Pauses on AMD Hosts.** We have not found the cause of two earlier pauses of about 0.5 and 1.7 seconds, so pauses can still occur.
- **AMD decoding on Windows clients.** The picture may be visibly corrupted when a Windows client decodes video with AMD graphics. We saw this with AMD's own decoder and have not yet checked it on a Windows client.
- **Encoder coverage.** We tested AMD encoding on one graphics card and driver. Since the video changes in rc.4, we have not retested NVIDIA or Media Foundation encoding or fully verified live bitrate changes on physical hardware.
- **Mac game video.** We have not retested the rc.4 change for 60 Hz Macs on a physical screen. Some pictures can still be lost during fast scene changes. A 60 fps target does not guarantee 60 displayed frames every second.
- **Low bandwidth.** If the available bandwidth drops sharply, some audio may be lost and video can take several seconds to recover.
- **Virtual display.** We have not tested the controls introduced in rc.4 against a physical Windows display setup.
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
