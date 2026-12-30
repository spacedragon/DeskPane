You can now invite someone to your desktop with a short number and a one-time code. They can connect in the app or a browser.

## Before you update

- **Review paired apps on the Host.** A paired app can access files and the terminal where supported. While controlling the desktop, it can now also start a Host update without further approval on the Host. Unpair devices you no longer trust. See [what pairing allows](https://github.com/spacedragon/DeskPane/blob/main/docs/pairing.md).
- **Update the Host locally first.** A Host running rc.6 needs this update to get a short number, accept browser connections or support remote updates. On Windows, update the installed service and tray together.
- **Existing app pairings keep working.** To pair an older app with an updated Host, choose **Remote access → Older apps → Create legacy code** on the Host. This six-digit code grants long-term access.

## Pair the updated app with an rc.6 Host

- **Paste the complete pairing info.** On the rc.6 Host, open **Remote access**, choose **Create pairing code**, then **Copy pairing info**. Send it privately over a trusted channel. Paste the whole block into **Short number** in the updated app. This fills in the six-digit code and supplies the Host identity.
- **Enter the address yourself.** Under **Manual IP**, enter the Host address, port, six-digit code and full SHA-256 certificate fingerprint. Use all 64 hexadecimal characters after `SHA256` in the copied pairing info. The Host panel shows only an abbreviation. Enter the fingerprint even if the field says optional. The app requires it once it identifies that address and port as an older Host.
- **Ask for approval nearby.** On the same private IPv4 network, select the Host under **Discover** and choose **Request approval**. Compare both groups of digits on the two screens and approve on the Host only if they match. This requires a direct local connection and a Host that can show the request. No pairing code or fingerprint entry is needed.

## Invite a guest or pair a device

On an updated Host, open **Remote access**, choose the kind of access and select **Create code**. Share the nine-digit short number and six-character code privately. A short number needs the new code, which includes at least one letter. The code works once for up to ten minutes. Creating a new code cancels the previous unused one.

- **Temporary** lets one guest use the desktop. With the public directory and default relays, you can choose **Copy link**. Keep the link private because it contains the code. Opening it fills in the form. The visit starts when the guest connects. A connected visit has no time limit. After a disconnect, the guest has up to five minutes to return. Choose **Disconnect guest** on the Host to end access immediately.
- **Long-term pairing** lets one trusted app or browser return until you remove it. A paired device can choose **Take over** to disconnect a guest. If another paired device is using the desktop, wait for it to disconnect.

Short numbers require the directory and a relay. If the directory is unavailable, use **Discover** or **Manual IP** in the updated app on the same network with the same six-character code. With TCP only, use **Manual IP** with the Host address, port and a **Long-term pairing** code for terminal and file access. The new code works without entering a fingerprint.

## Browser preview

Open [deskpane.app](https://deskpane.app) in Chrome, Edge, Firefox or Safari. On a shared computer, use **Temporary** and choose **End visit** before you leave. A paired browser saves the Host in **My Hosts**. Clearing site data or downgrading the Host can require pairing again.

- **Desktop access only.** The browser cannot open a DeskPane terminal, transfer files or update the Host. Use the desktop app for clipboard sync, gamepads and virtual displays.
- **Reopening a paired desktop.** If you reconnect while your previous session is still closing, the browser can retry for up to ten seconds after you disconnected. It asks before taking over from a guest.
- **Connection path.** Authentication and signalling always use an encrypted relay connection. Video, sound and input can travel directly over WebRTC. In session details, **Direct** means the browser has displayed video received over WebRTC. The network path can still include a VPN, transparent proxy or tunnel.
- **Control.** When you switch from viewing to controlling the desktop, the browser can keep the same WebRTC video and audio streams. Input waits for a fresh picture.
- **Fallback.** If WebRTC cannot connect or stops working, the browser can use the existing relay connection for the desktop. Losing that connection ends the direct session too. The public page supports the default relays. See the [browser guide](https://github.com/spacedragon/DeskPane/blob/main/docs/web-client.md) for custom relays.

## Update a paired Host

While controlling the desktop from a paired app, open **Device settings → Host software → Check for updates**. Choose **Update Host** to install an available update. Restarting interrupts desktop and terminal sessions. The app reconnects and checks the Host identity and version.

This works with supported Windows and Linux app installations and the installed Windows service. Standalone command-line Hosts and development builds require a local update.

## Other changes

- **Reconnecting to a paired Host.** If the Host is slow to respond, the desktop app can check the directory for a new relay while it waits. If the answer arrives late, the app can try that relay on the next connection attempt.
- **Windows Hosts** capture the desktop separately from video encoding and send pointer updates with desktop frames. If Windows reserves the usual UDP port, the Host tries another port for QUIC.
- **Linux desktop sharing** remains experimental. The Host tries VA-API hardware encoding, then the system OpenH264 software encoder. The FFmpeg fallback remains limited to 1280 × 800. See [Linux Host requirements](https://github.com/spacedragon/DeskPane/blob/main/docs/linux-host.md).
- **File transfers** can now use a Downloads folder that links to another drive on the Host. DeskPane still refuses links inside that folder.
- **Maintenance.** This release includes an update to a networking library.

## Known limitations

- **Steam Deck as a Linux Host.** Testing on the Steam Deck's actual desktop is still pending for both Mac and Windows clients. After this release candidate, we plan to check that video follows the selected monitor's resolution, that hardware encoding works and that the Host falls back to software encoding when needed.
- **Linux video quality.** With VA-API or OpenH264, the Host can lower the video bitrate for both Mac and Windows clients. If bandwidth remains extremely low or the encoder cannot keep up, the Host can also temporarily reduce video resolution when streaming to a Mac. The Windows client does not yet support this automatic resolution change. The Host's display resolution stays the same.

## Installation

- **macOS** (Apple silicon, macOS 13 or later). Extract the macos-arm64 ZIP, quit the previous copy and move `DeskPane.app` to Applications. The app is ad hoc signed and has no Apple notarization. macOS may ask for permissions again.
- **Windows** (x64). Extract the windows-x86_64 ZIP into a trusted local directory and run `deskpane.exe`. To update an installed service, quit the old app, run the new executable and choose **Remote access → Update service**. Pairings are retained. The executable is unsigned and SmartScreen may show a warning. If `VCRUNTIME140.dll` is missing, install the Microsoft Visual C++ 2015–2022 x64 runtime. See `docs/windows-client.md` in the package.
- **Linux and SteamOS** (x86_64, glibc 2.31 or later). Extract the linux-x86_64 tarball and run `./deskpane` for the app or `./deskpane --host` for the headless Host as an ordinary user. See `docs/linux-host.md` for desktop sharing dependencies.

Compare the downloaded archive with `SHA256SUMS.txt` to check its integrity. Each package includes the [PolyForm Shield 1.0.0 license](https://polyformproject.org/licenses/shield/1.0.0), NOTICE and third-party notices.
