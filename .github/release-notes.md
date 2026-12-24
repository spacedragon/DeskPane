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

Grant file access on the Host. If you granted or restored access while the desktop was open, reconnect the desktop. On a Mac or Windows client, enable clipboard sync and take control. DeskPane waits for the Host to confirm permission for the current session.

- **Host to client.** Copy files on a Windows Host running as a foreground app. On the client, choose **Fetch to clipboard**, then paste locally.
- **Client to Host.** On the client, copy local files and choose **Send … copied file(s) to Host**. DeskPane saves them in the Host's default transfer folder and keeps both copies if names conflict. The Host user does not need to request the upload.

**Privacy.** DeskPane skips files already on the clipboard when sharing starts or resumes. Copying files after that can share their names and sizes automatically. The client must choose to send or fetch the contents.

Switching to view-only mode, disabling clipboard sync or turning off the Host's clipboard relay stops file sharing through the clipboard. Once the sender processes the change, it drops pending offers and cancels clipboard transfers. Data already in transit can still arrive. Transfers started in **File transfer** can continue. To stop those too, choose **Deny files** on the Host.

**Compatibility.** If an older Host cannot confirm permission, the updated client keeps file clipboard sharing off. Text sync works independently of file access. The Windows service clipboard relay supports text only. Linux does not support file clipboard sync. If either device lacks these clipboard features, use **File transfer** where supported.

## Blurred desktop previews

The device page no longer mirrors the clear network picture or shows a saved picture from the last session. While a desktop is open, an updated Windows Host can send a small preview that it blurs before sending. The session window still shows the normal picture.

- **What stays visible.** Ordinary text and icons are averaged away. The rough layout, large shapes and colors can still be recognized.
- **When it is missing.** There is no preview outside a session, from Linux Hosts or from Hosts that have not been updated. The Host also withholds it when its permission or desktop checks fail. It can disappear while the desktop is still.
- **Old pictures.** The updated client keeps previews in memory only and deletes the clear pictures saved by earlier versions at startup. A locked file can remain on disk while DeskPane retries, but the updated client does not read it. Update every client, because older ones can keep their saved pictures and still show the clear picture on the device page.
- **Turn it off.** Use **Settings → Privacy → Show blurred desktop previews**. Turning it off hides the preview immediately. Turning it on takes effect with the next connection.

Local capture cards are not blurred. Their picture stays on the client computer.

## Windows video and Office mode

- Fixed NVIDIA NVENC initialization and frame submission on Windows. With automatic encoder selection, DeskPane can fall back to Media Foundation if NVENC fails. Open **Connection details** during a stream to see the encoder, input pixel format and any reported fallback reason.
- For sharper text and colored edges, enable **Office High-Clarity (4:4:4)** for a paired device. It is off by default. This mode requires a Windows Host with compatible NVIDIA hardware and a Mac with hardware HEVC 4:4:4 decoding. Game mode and unsupported combinations use 4:2:0. Check **Connection details** for the active format.

## Known limitations

- On Windows PCs with AMD graphics, a sudden scene change under heavy load can pause the picture for several seconds. A 60 fps target does not guarantee 60 displayed frames every second.
- We have not verified dynamic bitrate changes on the GamePC test system or completed the two 10-minute 4K60 streaming tests on that system, one over Ethernet and one over Wi-Fi.
- We have not tested upgrading an installed Windows service and rolling it back on a physical PC.
- We tested preview suppression with simulated Windows lock, sign-in and administrator prompts. We have not verified on a physical PC that previews disappear and no picture is saved when the screen locks or protected content is masked and unmasked.
- We tested the Steam Deck interface on a virtual display. We have not verified it on the device’s physical desktop.
- Automatic detection may select Game for a film or presentation. Choose Media or Office manually if needed.

## Installation

- **macOS** (Apple silicon, macOS 13 or later). Extract the macos-arm64 ZIP, quit the previous copy and move `DeskPane.app` to Applications. The app is ad hoc signed and has no Apple notarization. macOS may ask for permissions again.
- **Windows** (x64). Extract the windows-x86_64 ZIP into a trusted local directory and run `deskpane.exe`. To update an installed service, quit the old app, run the new executable and choose **Remote access → Update service**. Pairings are retained. The executable is unsigned and SmartScreen may show a warning. If `VCRUNTIME140.dll` is missing, install the Microsoft Visual C++ 2015–2022 x64 runtime. See `docs/windows-client.md` in the package.
- **Linux and SteamOS** (x86_64, glibc 2.31 or later). Extract the linux-x86_64 tarball and run `./deskpane` for the app or `./deskpane --host` for the headless Host as an ordinary user. See `docs/linux-host.md` for desktop sharing dependencies.

Compare the downloaded archive with `SHA256SUMS.txt` to check its integrity. Each package includes the [PolyForm Shield 1.0.0 license](https://polyformproject.org/licenses/shield/1.0.0), NOTICE and third-party notices.
