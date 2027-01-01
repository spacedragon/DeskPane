# Remote applications on Mac

A paired Mac can open a Windows application in its own local window. This feature needs a Windows Host with single-window capture and a paired connection that supports network video over iroh. A legacy connection can still use its existing desktop features.

## Open a window

1. Select the paired Host and open **Remote Applications**. Refresh the list if a window has just opened. Favorites belong to the selected Host.
2. Choose **Launch** for an application in the Host catalog or **Attach** for an existing window. The Host resolves its own application and window IDs. The client cannot specify an executable, arguments or command.
3. Open a second application the same way. Each main window has its own authenticated session. The Host can assign a different stream ID from the one requested. The client routes that stream to its own local decoder and audio player.

The Host checks the foreground window and pointer location before sending input. Control is shared by sessions belonging to the same controlling client. A different client starts read-only and can request takeover. A focus request can be denied by Windows. If a window has been restored but has no focus, activate it again.

## What stays in the window

- Windows Graphics Capture targets the selected window. Owned menus and dialogs can appear within the same picture. Independent windows stay separate, including windows of the same program. Ambiguous popups are excluded.
- Moving a window changes its screen coordinates. A change in its actual size also retires the previous picture. After capture loss or a resize, the Host waits for successful local transmission of a new keyframe before accepting input. The Mac waits for a decoded picture from the matching video epoch. If the Host omits the epoch, upgrade the Host. The Mac discards gestures from a previous picture after recovery. If the target moves or resizes during activation, click again on the updated picture. The Host does not receive a decode acknowledgement.
- When capture is unavailable, the session pauses picture and input. It never substitutes the desktop. Use **Restore** for a minimized window.
- The Host must be able to isolate the application’s audio when you connect. Opening another main window in the same process can pause audio. If isolation was unavailable when you connected, close the other window and reconnect to enable audio. DeskPane never falls back to the system mix.
- Older Hosts restart packet numbering at one for a new audio request and keep counting when they reopen an audio device. The Mac checks large jumps against nearby packets. Without an explicit starting number, a delayed burst can still resemble current audio. Update the Host to make restarts more reliable.
- Clipboard synchronization, file clipboard, gamepad forwarding and virtual display controls are unavailable. Command shortcuts stay on the Mac. The Host blocks the Windows key and system chords such as Alt+Tab and Alt+F4.

## Disconnect or quit

Close the local window or choose **Disconnect** to stop media and release held input. Disconnecting alone leaves the application running on the Host. Attach to its existing window to reconnect.

Choose **Quit App** and confirm to request a graceful close of that window. The application can still prompt to save or cancel the close. Disconnecting another session or removing a pairing never sends a quit request.

While DeskPane waits for the Host to answer, **Quit App** is disabled. If no answer arrives within five seconds, the result is unknown. Disconnecting does not cancel a request already sent. You can disconnect, refresh the app list and attach to the window again if it is still open.
