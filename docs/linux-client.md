# Linux Client (Preview)

`client-gpui`, the application shared by macOS and Windows, also builds and runs on Linux. It uses GPUI's own Linux platform (`gpui_platform_linux` 0.3.0) with Wayland or X11 and draws through wgpu, normally on Vulkan.

The main window, device list, pairing, connection management, independent terminals, remote video and audio work. Remote access runs in the application by default so paired devices can connect as soon as DeskPane is open. On KDE Plasma (Wayland), setting up **System sharing** once under **Remote access** lets paired devices view and control this desktop across reconnects, app restarts and reboots (audio and clipboard sync are not yet included in app mode). When a StatusNotifierWatcher with an active tray host is available (for example KDE Plasma), DeskPane shows a system tray icon with open, status, disconnect (while a remote session or terminal is connected) and quit actions; closing the main window hides it to the tray while the icon is available, and restores or keeps it reachable if the tray disappears. Without a tray service, closing the main window quits the app and ends any sessions and terminals.

## Video

The client offers H.264 only and decodes it in software with [OpenH264](https://github.com/cisco/openh264), built from source by the `openh264` crate. Windows and Linux Hosts honour the offer. HEVC, AV1 and hardware decoding (VA-API) are not supported yet.

Each picture is converted from full-range BT.601, which every Host sends to this client, to BGRA on up to four threads and drawn as an ordinary GPUI image. The window drops its last picture on close. The vendored GPUI wgpu backend confirms a picture only after submitting a scene containing its atlas tile to the presentation queue. Skipped and failed draws produce no receipt. This measures submission time, not physical scanout. On a Steam Deck a 1280×800 stream at 30 fps costs about 15% of one core in a debug build, and memory stays flat.

OpenH264 built from source is not covered by Cisco's patent licence, which applies only to the binaries Cisco distributes. Check what applies where the program is distributed.

## Input

The focused session forwards GPUI key events, absolute pointer motion, scrolling and mouse buttons while control is active. Press and release Ctrl+Alt alone to return to viewing. Desktop shortcuts reserved by the compositor cannot be intercepted. Modifiers use the left-hand protocol codes and shifted punctuation assumes a US layout. The Linux backend pairs presses, repeats and releases by XKB keycode so overlapping keys retain their original mappings across layout changes. There is no global keyboard grab or relative pointer lock.

## Clipboard

Copying an address and using copy or paste in the terminal work without a remote session. These actions use GPUI's existing window connection. On Wayland, pasting requires keyboard focus and copying requires a focused window and a keyboard or pointer press.

For bidirectional desktop sync, enable clipboard sync, take control and wait for the Host to allow sharing. The [Linux Portal Host](linux-host.md) also requires local consent and active video. Only the regular clipboard is shared. Selecting text for middle-click paste does not trigger sync.

- **X11 client** — DeskPane uses XFixes to track clipboard ownership.
- **Wayland client** — DeskPane needs an independent connection, exactly one seat and permission to use `ext-data-control-v1` or `wlr-data-control-v1`. If Wayland access fails, DeskPane leaves sync off even if Xwayland is available. It never requests focus or injects keys to obtain access.
- **No display** — Neither text nor image sync is available.

Copy plain UTF-8 text (up to 64 KiB, without NUL) or use **Copy Image** to copy `image/png`. PNG requires image support on both ends and a current image grant. Copying a file in a file manager does not transfer it. File lists are unsupported.

When an app offers several formats, supported plain text takes priority over PNG.

- **X11** prefers `UTF8_STRING`, then `text/plain;charset=utf-8`, then `text/plain`. The targets `TEXT`, `STRING` and `text/html` also block PNG. If the only choices are `text/rtf` and `image/png`, X11 can use the PNG.
- **Wayland** prefers `text/plain;charset=utf-8`, then `UTF8_STRING`, then `text/plain`. Any `text/*` format (including `text/rtf`), `TEXT` or `STRING` blocks PNG.

If a peer cannot receive live clipboard permission updates, you may need to reconnect after permissions change.

Start with a fresh copy after authorization. While the window is unfocused, DeskPane can track changes without requesting their contents and read a recent selection on return if authorization still holds. Disabling sync, losing control or reconnecting invalidates pending work. Copies made without authorization are not replayed. **Copy again after access returns.** Rapid copies can supersede unfinished reads. Without a clipboard manager, content owned by DeskPane may disappear when sharing ends.

`scripts/test-linux-clipboard.sh --client` exercises the client on private displays. In addition to the [Host test requirements](linux-host.md), it opens a GPUI window with wgpu in a second KWin compositor nested on the private X server. The separate `--image-checks` mode covers PNG and text-only negotiation over loopback with a simulated portal. The text-only case disables image support on the test client. It does not verify compatibility with older releases.

## Audio

Opus and PCM play through the system default output. PulseAudio or PipeWire with PulseAudio compatibility provides libpulse.so.0 at runtime. Without it, the rest of the application still starts. Select the output in desktop settings.

## Window System Libraries

The program links only glibc. libxkbcommon, libwayland-client, libxcb, Vulkan and fontconfig are opened at run time, so the same program also starts where they are missing, for example on a headless server, over SSH or in Steam Deck Gaming Mode. Without a window system the application says so and exits:

```text
deskpane: cannot open a window: neither WAYLAND_DISPLAY nor DISPLAY is set. Use deskpane-host for a Host without a desktop.
```

Setting `GPUI_HEADLESS`, or its older name `ZED_HEADLESS`, to any value including an empty one also makes the application exit this way, even when a display is available. It never runs with an invisible window.

Two dependencies were changed for this. `client-gpui/vendor/xkbcommon` is the `xkbcommon` crate with its functions loaded by `dlopen` (see `DESKPANE.md` there), and the build enables x11rb's `dl-libxcb` and fontconfig's `RUST_FONTCONFIG_DLOPEN` (in `client-gpui/.cargo/config.toml`). After a dependency update, check that nothing else is linked:

```bash
readelf -d target/debug/deskpane-gpui | grep NEEDED
```

Only `libc.so.6`, `libm.so.6`, `libdl.so.2`, `libpthread.so.0`, `libutil.so.1` and `ld-linux-x86-64.so.2` may appear.

## Building

Any x86_64 Linux with Rust and a C compiler builds it. No development packages for Wayland, X11 or fontconfig are needed.

```bash
cd client-gpui
export CARGO_PROFILE_DEV_DEBUG=0
cargo build --locked
cargo test --locked
```

SteamOS has no C compiler or headers. Do not unlock the read-only system for this. Use [Zig](https://ziglang.org) with [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) in the home directory, at the versions pinned in `.github/workflows/release.yml`, and a `cc` on `PATH` that runs `zig cc` for build scripts:

```bash
cargo zigbuild --locked --target x86_64-unknown-linux-gnu.2.31
cargo-zigbuild test --locked --target x86_64-unknown-linux-gnu.2.31
```

GPUI is large. A debug build with its tests needs about 5 GB of disk. Point `CARGO_TARGET_DIR` at a volume with room if the home partition is small.

## Running

The Linux archive contains one executable. Use `./deskpane` for the GUI, `./deskpane --host --help` for Host options, or the compatible `./deskpane-host` symlink. Host selection happens before display initialization. The CLI uses the existing Host state directory by default, separate from the Host started in the GUI. Run only one Host on a given port and state directory.

Start it from the graphical session. To keep a trial apart from real pairings, give it its own profile:

```bash
DESKPANE_PROFILE_DIR="$(mktemp -d)" ./target/debug/deskpane-gpui
```

Pairings, preferences and history are kept in `$HOME/.deskpane`, as on macOS. Verified on a Steam Deck (SteamOS 3.9, KDE Plasma 6 on Wayland, RADV Vulkan) in Desktop Mode.
