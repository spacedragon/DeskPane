# Linux Client (Preview)

`client-gpui`, the application shared by macOS and Windows, also builds and runs on Linux. It uses GPUI's own Linux platform (`gpui_platform_linux` 0.3.0) with Wayland or X11 and draws through wgpu, normally on Vulkan.

The main window, device list, pairing, connection management, independent terminals, remote video and audio work. The local Host panel starts an optional foreground Host for pairing and independent terminals. It keeps a separate identity under the client profile in Host/. Closing DeskPane stops the Host. Desktop sharing still requires explicit consent via the Host command line. There is no Linux tray.

## Video

The client offers H.264 only and decodes it in software with [OpenH264](https://github.com/cisco/openh264), built from source by the `openh264` crate. Windows and Linux Hosts honour the offer. HEVC, AV1 and hardware decoding (VA-API) are not supported yet.

Each picture is converted from full-range BT.601, which every Host sends to this client, to BGRA on up to four threads and drawn as an ordinary GPUI image. The window drops its last picture on close. The vendored GPUI wgpu backend confirms a picture only after submitting a scene containing its atlas tile to the presentation queue. Skipped and failed draws produce no receipt. This measures submission time, not physical scanout. On a Steam Deck a 1280×800 stream at 30 fps costs about 15% of one core in a debug build, and memory stays flat.

OpenH264 built from source is not covered by Cisco's patent licence, which applies only to the binaries Cisco distributes. Check what applies where the program is distributed.

## Input

The focused session forwards GPUI key events, absolute pointer motion, scrolling and mouse buttons while control is active. Press and release Ctrl+Alt alone to return to viewing. Desktop shortcuts reserved by the compositor cannot be intercepted. Modifiers use the left-hand protocol codes and shifted punctuation assumes a US layout. The Linux backend pairs presses, repeats and releases by XKB keycode so overlapping keys retain their original mappings across layout changes. There is no global keyboard grab or relative pointer lock.

## Clipboard

The Linux text backend uses XFixes on X11 and `ext-data-control-v1` or `wlr-data-control-v1` on Wayland. Only the regular clipboard is shared. Selecting text for middle-click paste does not trigger sync. A Wayland session needs one seat and permission to use data control. Without it the backend stays off, even when Xwayland is also running. It never requests focus or injects keys to obtain access.

An authorized session starts with the next copy. While the window is unfocused, the backend tracks selection changes without requesting their contents. On return it can fetch the most recent new text. Disabling sync or losing control discards that selection. Text is limited to 64 KiB of UTF-8 and cannot contain NUL. File lists and images are unsupported. Rapid copies can supersede unfinished reads. Without a local clipboard manager, text owned by DeskPane may disappear when the session ends.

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
