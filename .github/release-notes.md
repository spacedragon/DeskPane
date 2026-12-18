## Desktop updates

- Network video starts when you open the desktop. After a normal session exit, macOS can show a labeled still image in memory for up to 60 seconds. Hiding the main window or switching away clears it.
- Connection warnings use repeated heartbeat measurements. Slow screen updates and video recovery no longer trigger warnings on their own. Connection details show video rates and local QUIC send losses when available.
- On macOS, the app is now named `DeskPane.app` and uses the DeskPane icon. The new menus include About and Settings. Reopen the main window from the Window or Dock menu.
- On Windows, a new controller triggers a brief notice without bringing the main window forward. Double-click the tray icon to restore DeskPane or use **Disconnect now** to end the incoming desktop visit while keeping independent terminals open.

## Installation

- **macOS** (Apple silicon, macOS 13 or later): extract `DeskPane-…-macos-arm64.zip` and move `DeskPane.app` to Applications. The app is only ad-hoc signed and not notarized by Apple. If it is blocked when you first open it, go to System Settings → Privacy & Security and choose Open Anyway.
- **Windows** (x64): extract `DeskPane-…-windows-x86_64.zip` to a trusted local directory and run `deskpane.exe`. It is the only program: the application, and under “Remote access” (本机被控) also the installer of the optional system service. To update an installed service, quit DeskPane, open the new `deskpane.exe` and choose “Update service” (更新服务); pairings are kept. The program is unsigned, so SmartScreen may show a warning. If `VCRUNTIME140.dll` is reported missing, install the Microsoft Visual C++ 2015–2022 runtime (x64) first. See `docs/windows-client.md` in the package.
- **Linux / SteamOS** (x86_64, glibc 2.31 or later): extract `DeskPane-…-linux-x86_64.tar.gz` and run `./deskpane` for the GUI or `./deskpane --host` for the headless Host as an ordinary user. The dependencies for desktop sharing are listed in `docs/linux-host.md` in the package.

DeskPane now supports English, Simplified Chinese and Traditional Chinese. The app follows your system by default. Change **Device settings → Language** and restart DeskPane to override it. After downloading, you can check the files with `SHA256SUMS.txt`. DeskPane is licensed under [PolyForm Shield 1.0.0](https://polyformproject.org/licenses/shield/1.0.0). The license and third-party notices are in every package.
