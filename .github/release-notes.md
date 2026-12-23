## Send files without opening the remote desktop

Update both devices first. If the Host still runs RC.2, DeskPane prompts you to update the Host and reconnect.

**On the Host**, file access is off by default, including for devices paired before this update. In **Remote access**, find the trusted device, choose **Allow files** and confirm. The Windows service requires administrator approval and uses the signed-in console user's file permissions.

**Access persists across sessions.** The device can browse folders, download files and write to locations the Host can access, including folders outside Downloads. The Host user does not approve individual transfers. Choose **Deny files** to stop that device's active transfers and revoke access.

**On the client**, open **File transfer** for the paired Host. If you tried before access was granted, choose **Reconnect**. You can transfer files and nested folders, including those with Chinese names.

- **Send or download.** In the transfer window, open the remote destination folder and choose **Send files…** or **Send folder…**. To download, select a remote item, check the local destination and choose **Download**.
- **Resolve name conflicts.** The client asks by default. Choose **Keep both**, **Skip** or **Overwrite** when a file already exists.
- **Resume after a disconnect.** In the same transfer window, choose **Reconnect**, then **Resume**. DeskPane checks the saved portion against the source. Progress includes verified bytes once. If the contents no longer match, that file starts again from zero. DeskPane verifies the completed file with SHA-256.
- **Keep working during transfers.** Files use a separate connection. Transfers slow down when video queues grow. Cancelling a transfer leaves desktop control connected.

## Share copied files during desktop control

On a Mac or Windows client, enable clipboard sync with file access granted. If the desktop was already open when you granted access, reconnect it first. Text sync works independently of file access.

- **Host to client.** Copy files on a Windows Host running as a foreground app. On the client, choose **Fetch to clipboard**, then paste locally.
- **Client to Host.** On the client, copy local files and choose **Send … copied file(s) to Host**. DeskPane saves them in the Host's default transfer folder and keeps both copies if names conflict. The Host user does not need to request the upload.

The Windows service clipboard relay supports text only. Linux does not support file clipboard sync. Use **File transfer** in either case.

**Privacy.** With file access and clipboard sync enabled, copying files can share their names and sizes before you send them. Turn off clipboard sync on the client before copying sensitive files, even if the Host's clipboard relay is off.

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
