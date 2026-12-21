## Game streaming and desktop updates

- Windows Hosts can recognize full-screen and windowed games from foreground activity. Game mode keeps the requested frame rate within display and encoder limits and adjusts quality under load. Saved app preferences and manual choices take priority.
- Network video adjusts bitrate to recent delivery conditions. On macOS, compatible HEVC recovery frames can reuse the decoder.
- Forward one gamepad to a Windows or Linux Host. The device home screen also shows reachability, recent pictures and available updates.
- Change the app language without restarting DeskPane.

## Known limitations

- Sudden scene changes can still cause a brief pause when a large video frame exceeds the current delivery budget. A 60 fps target does not guarantee 60 displayed frames every second. The latest sender queue limit has passed native regression tests and still needs a live gameplay comparison.
- Automatic detection favors games and may also select Game for a film or presentation. Select Media or Office manually if needed.

## Installation

- **macOS** (Apple silicon, macOS 13 or later): extract `DeskPane-…-macos-arm64.zip` and move `DeskPane.app` to Applications. The app is only ad-hoc signed and not notarized by Apple. If it is blocked when you first open it, go to System Settings → Privacy & Security and choose Open Anyway.
- **Windows** (x64): extract `DeskPane-…-windows-x86_64.zip` to a trusted local directory and run `deskpane.exe`. It is the only program: the application, and under “Remote access” (本机被控) also the installer of the optional system service. To update an installed service, quit DeskPane, open the new `deskpane.exe` and choose “Update service” (更新服务); pairings are kept. The program is unsigned, so SmartScreen may show a warning. If `VCRUNTIME140.dll` is reported missing, install the Microsoft Visual C++ 2015–2022 runtime (x64) first. See `docs/windows-client.md` in the package.
- **Linux / SteamOS** (x86_64, glibc 2.31 or later): extract `DeskPane-…-linux-x86_64.tar.gz` and run `./deskpane` for the GUI or `./deskpane --host` for the headless Host as an ordinary user. The dependencies for desktop sharing are listed in `docs/linux-host.md` in the package.

After downloading, you can check the files with `SHA256SUMS.txt`. DeskPane is licensed under [PolyForm Shield 1.0.0](https://polyformproject.org/licenses/shield/1.0.0). The license and third-party notices are in every package.
