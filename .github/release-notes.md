You can now invite someone to your desktop with a short number and a one-time code. They can connect in the app or a browser.

## Before you update

- **Review paired apps on the Host.** A paired app can access files and the terminal where supported. While controlling the desktop, it can now also start a Host update without further approval on the Host. Unpair devices you no longer trust. See [what pairing allows](https://github.com/spacedragon/DeskPane/blob/main/docs/pairing.md).
- **Update the Host locally first.** A Host running rc.6 needs this update to get a short number, accept browser connections or support remote updates. On Windows, update the installed service and tray together.
- **Existing app pairings keep working.** To pair an older app with an updated Host, choose **Remote access → Older apps → Create legacy code**. This six-digit code grants long-term access. To use an older Host from the updated app, enter its address and six-digit code or request approval nearby.

## Invite a guest or pair a device

On the Host, open **Remote access**, choose the kind of access and select **Create code**. Share the nine-digit number and six-character code privately. The code works once for up to ten minutes. Creating a new code cancels the previous unused one.

- **Temporary** lets one guest use the desktop. **Copy link** includes the code. Opening the link fills in the form. The visit starts when the guest connects. A connected visit has no time limit. After a disconnect, the guest has up to five minutes to return. Choose **Disconnect guest** on the Host to end access immediately.
- **Long-term pairing** lets one trusted app or browser return until you remove it. A paired device can choose **Take over** to disconnect a guest. If another paired device is using the desktop, wait for it to disconnect.

Short numbers require the directory and a relay. If the directory is unavailable, use discovery or a manual IP address in the app on the same network. With TCP only, use the Host address and a long-term code in the app for terminal and file access.

## Browser preview

Open [deskpane.app](https://deskpane.app) in Chrome, Edge, Firefox or Safari. On a shared computer, use **Temporary** and choose **End visit** before you leave. A paired browser saves the Host in **My Hosts**. Clearing site data or downgrading the Host can require pairing again.

- **Desktop access only.** The browser cannot open a DeskPane terminal, transfer files or update the Host. Use the desktop app for clipboard sync, gamepads and virtual displays.
- **Connection path.** Authentication and signalling always use an encrypted relay connection. Video, sound and input can travel directly over WebRTC. In session details, **Direct** means the browser has displayed video received over WebRTC. The network path can still include a VPN, transparent proxy or tunnel.
- **Fallback.** If WebRTC cannot connect or stops working, the browser can use the existing relay connection for the desktop. Losing that connection ends the direct session too. The public page supports the default relays. See the [browser guide](https://github.com/spacedragon/DeskPane/blob/main/docs/web-client.md) for custom relays.

## Update a paired Host

While controlling the desktop from a paired app, open **Device settings → Host software → Check for updates**. Choose **Update Host** to install an available update. Restarting interrupts desktop and terminal sessions. The app reconnects and checks the Host identity and version.

This works with supported Windows and Linux app installations and the installed Windows service. Standalone command-line Hosts and development builds require a local update.

## Other changes

- **Windows Hosts** capture the desktop separately from video encoding and send pointer updates with desktop frames. If Windows reserves the usual UDP port, the Host tries another port for QUIC.
- **Linux desktop sharing** remains experimental. The Host tries VA-API hardware encoding, then the system OpenH264 library. With a compatible client, either can reduce video resolution when bandwidth or encoder capacity runs low. The FFmpeg fallback remains limited to 1280 × 800. See [Linux Host requirements](https://github.com/spacedragon/DeskPane/blob/main/docs/linux-host.md).
- **File transfers** can now use a Downloads folder that links to another drive on the Host. DeskPane still refuses links inside that folder.

## Installation

- **macOS** (Apple silicon, macOS 13 or later). Extract the macos-arm64 ZIP, quit the previous copy and move `DeskPane.app` to Applications. The app is ad hoc signed and has no Apple notarization. macOS may ask for permissions again.
- **Windows** (x64). Extract the windows-x86_64 ZIP into a trusted local directory and run `deskpane.exe`. To update an installed service, quit the old app, run the new executable and choose **Remote access → Update service**. Pairings are retained. The executable is unsigned and SmartScreen may show a warning. If `VCRUNTIME140.dll` is missing, install the Microsoft Visual C++ 2015–2022 x64 runtime. See `docs/windows-client.md` in the package.
- **Linux and SteamOS** (x86_64, glibc 2.31 or later). Extract the linux-x86_64 tarball and run `./deskpane` for the app or `./deskpane --host` for the headless Host as an ordinary user. See `docs/linux-host.md` for desktop sharing dependencies.

Compare the downloaded archive with `SHA256SUMS.txt` to check its integrity. Each package includes the [PolyForm Shield 1.0.0 license](https://polyformproject.org/licenses/shield/1.0.0), NOTICE and third-party notices.
