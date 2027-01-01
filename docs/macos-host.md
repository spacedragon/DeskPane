# macOS Host

The macOS build reuses DeskPane's pairing, device tokens, direct TLS, QUIC, LAN discovery and independent terminal. Remote access in the app can also share this Mac's desktop with a paired device. The same program is the Host: there is no separate capture helper, so Screen Recording and Accessibility attach to the app you launch.

Open **Remote access** on the Mac and turn it on. Pair the other device using the usual pairing flow, then open the desktop from that device. The Mac permissions card lists a System Settings button for each missing grant and explains Screen Recording first when both are missing. DeskPane does not prompt for either permission by itself.

## Permissions

| Grant | When it is missing |
| --- | --- |
| Screen Recording | No desktop picture, no system audio, and no remote keyboard or mouse. Reconnect after enabling it. |
| Accessibility | The picture can continue. New remote key presses, clicks and scrolling stay off. Keys and buttons already held are released. |

Revoking either grant during a session applies the same limits. Reconnect after restoring a grant if the stream stopped. The Host checks Screen Recording before processing audio even on an idle screen. If macOS blocks a key or button release, the Host retries it after disconnect while the app is running. macOS provides no delivery receipt for posted events.

Display names and sizes come from Core Graphics and do not need Screen Recording. Capture uses ScreenCaptureKit for the current login session only. Another user's session and the lock screen are not shared.

## What a paired device can do

| Capability | Current macOS build |
| --- | --- |
| Desktop picture | H.264, hardware when VideoToolbox allows it, full-range 4:2:0. The long edge is at most 1920 pixels. Capture frame rate stays between 15 and 60. |
| Keyboard and mouse | Posted with the Accessibility grant, after the client has shown a picture from this capture. A blank, suspended, or stopped capture, or a lost Screen Recording grant, drops that control until a new picture is shown. Disconnect, handoff and a lost grant release held keys and buttons. |
| System audio | The system mix at 48 kHz, without this Host process's own sound. It is announced when the capture has an audio output, including when audio is turned on after the picture is already running. The exclusion is available on macOS 13 and covers the Host process only. A client on the same Mac can still hear itself. |
| Single window | Not supported. A window target is refused and does not fall back to the whole desktop. |
| Clipboard and frosted preview | Not supported. |
| Independent terminal and file transfer | Same as the other Hosts. |

The native and web clients pass Command and Control through separately when this Host advertises `macos_keyboard`. Older clients may translate Command shortcuts to Control. The Insert key is posted as macOS Help. There is no separate Insert key on this keyboard mapping.

An H.264 keyframe request can re-encode the last available picture on a still desktop. Losing the picture clears that cache. The Host does not advertise HEVC reference recovery or frosted preview. Automatic sampling restores the 60 fps ceiling.

`--mock-desktop` stays simulated. It does not capture the screen or post input.

## Limits

On a Mac, run these checks from `host` with `DESKPANE_LOOPBACK_ONLY=1` and a disposable `DESKPANE_STATE_DIR`.

- `cargo test --locked -p deskpane-host --lib macos` covers synthetic VideoToolbox encode and decode, frame rate changes, rejected encoding, simulated permission changes, audio registration failure, late PCM and failed input releases.
- `cargo test --locked -p deskpane-host --test iroh h264_static_desktop` uses a synthetic still-frame producer and a paired test identity over loopback QUIC. It checks the negotiated recovery mode, presentation receipts, input tokens and IDR delivery.

These tests do not grant permissions, capture a live desktop, post real input or verify system audio exclusion. The paired-device checks in the [roadmap](roadmap.md#macos-host) still need an isolated Mac desktop.

If the running program does not already have the grants, a paired client sees no picture and cannot control the Mac until you allow that program in System Settings and reconnect.
