## Installation

- **macOS** (Apple silicon, macOS 13 or later): extract `DeskPane-…-macos-arm64.zip` and move `DeskPaneGPUI.app` to Applications. The app is only ad-hoc signed and not notarized by Apple. If it is blocked when you first open it, go to System Settings → Privacy & Security and choose Open Anyway.
- **Windows** (x64): extract `DeskPaneHost-…-windows-x86_64.zip` to a trusted local directory. Run `deskpane-gpui.exe` for the unified client, or `deskpane.exe` to install the Host service. The programs are unsigned, so SmartScreen may show a warning. If `VCRUNTIME140.dll` is reported missing, install the Microsoft Visual C++ 2015–2022 runtime (x64) first. Uninstall the old service before updating, see `docs/windows-host.md` in the package.
- **Linux / SteamOS** (x86_64, glibc 2.31 or later): extract `DeskPane-…-linux-x86_64.tar.gz` and run `./deskpane` for the GUI or `./deskpane --host` for the headless Host as an ordinary user. The dependencies for desktop sharing are listed in `docs/linux-host.md` in the package.

The interface is currently in Simplified Chinese. After downloading, you can check the files with `SHA256SUMS.txt`. DeskPane is licensed under [PolyForm Shield 1.0.0](https://polyformproject.org/licenses/shield/1.0.0). The license and third-party notices are in every package.
