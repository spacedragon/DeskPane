# macOS Host

The macOS build reuses DeskPane's pairing, device tokens, direct TLS, QUIC, LAN discovery and independent terminal. Remote access in the app can also share this Mac's desktop with a paired device. The same program is the Host: there is no separate capture helper, so Screen Recording and Accessibility attach to the app you launch.

Open **Remote access**. The Mac permissions card shows Screen Recording and Accessibility separately. Each missing grant has a button that opens its System Settings pane. DeskPane does not prompt for either permission by itself.

## Permissions

| Grant | When it is missing |
| --- | --- |
| Screen Recording | No desktop picture, no system audio, and no remote keyboard or mouse. Reconnect after enabling it. |
| Accessibility | The picture can continue. New remote key presses, clicks and scrolling stay off. Keys and buttons already held are released. |

Revoking either grant during a session applies the same limits. Restoring a grant does not resume a stream that already stopped; reconnect.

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

The Insert key is posted as macOS Help. There is no separate Insert key on this keyboard mapping.

`--mock-desktop` stays simulated. It does not capture the screen or post input.

## Limits

A live paired-device session was not part of the automated checks. Those checks cover the permission decision, geometry, key mapping, release order, a failed release that stays pending, modifier flags, a click with no remote point, picture confirmation before remote input, audio start and stop without a live capture, a synthetic VideoToolbox round trip, and an isolated Host that does not claim a real desktop. They do not grant Screen Recording or Accessibility, and they do not click, type, or record the desktop.

If the running program does not already have the grants, a paired client sees no picture and cannot control the Mac until you allow that program in System Settings and reconnect.
