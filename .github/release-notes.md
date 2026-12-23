## Send files without opening the remote desktop

Open **File transfer** on a paired device to send or download files and folders, including nested folders with Chinese names. Update both ends first. If the Host still runs RC.2, DeskPane prompts you to update the Host and reconnect. Your desktop session can stay open.

- **Grant access on the Host.** Under **Remote access**, turn on **Allow files** only for devices you trust. File access is off by default, even for previously paired devices. A grant lets the device read and modify files the signed-in user can access, including files outside Downloads. Granting access through the Windows service requires administrator approval. Revoking access stops active transfers.
- **Resolve name conflicts.** Choose **Keep both**, **Skip** or **Overwrite** when a file already exists.
- **Resume after a disconnect.** In the same transfer window, choose **Reconnect**, then **Resume**. DeskPane checks the saved portion against the source. Progress includes verified bytes once. If the contents no longer match, that file starts again from zero. DeskPane verifies the completed file with SHA-256.
- **Keep working during transfers.** Files use a separate connection. Transfers slow down when video queues grow. Cancelling a transfer leaves desktop control connected.
- **Share files through the clipboard.** During desktop control, enable both clipboard sync and file access to offer copied files. The recipient requests the contents separately. Text sync still works without file access.

## Windows video and Office mode

- Fixed NVIDIA NVENC initialization and frame submission on Windows. With automatic encoder selection, DeskPane can fall back to Media Foundation if NVENC fails. Open **Connection details** during a stream to see the encoder, input pixel format and any reported fallback reason.
- For sharper text and colored edges, enable **Office High-Clarity (4:4:4)** for a paired device. It is off by default. This mode requires a Windows Host with compatible NVIDIA hardware and a Mac with hardware HEVC 4:4:4 decoding. Game mode and unsupported combinations use 4:2:0. Check **Connection details** for the active format.

## Known limitations

- A 60 fps target does not guarantee 60 displayed frames every second. Sudden scene changes can still cause a brief pause. Actual performance depends on both devices and the network.
- Automatic detection may select Game for a film or presentation. Choose Media or Office manually if needed.

## Installation

- **macOS** (Apple silicon, macOS 13 or later). Extract the macos-arm64 ZIP, quit the previous copy and move `DeskPane.app` to Applications. The app is ad hoc signed and has no Apple notarization. macOS may ask for permissions again.
- **Windows** (x64). Extract the windows-x86_64 ZIP into a trusted local directory and run `deskpane.exe`. To update an installed service, quit the old app, run the new executable and choose **Remote access → Update service**. Pairings are retained. The executable is unsigned and SmartScreen may show a warning. If `VCRUNTIME140.dll` is missing, install the Microsoft Visual C++ 2015–2022 x64 runtime. See `docs/windows-client.md` in the package.
- **Linux and SteamOS** (x86_64, glibc 2.31 or later). Extract the linux-x86_64 tarball and run `./deskpane` for the app or `./deskpane --host` for the headless Host as an ordinary user. See `docs/linux-host.md` for desktop sharing dependencies.

Compare the downloaded archive with `SHA256SUMS.txt` to check its integrity. Each package includes the [PolyForm Shield 1.0.0 license](https://polyformproject.org/licenses/shield/1.0.0), NOTICE and third-party notices.
