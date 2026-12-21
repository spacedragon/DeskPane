# Virtual Display on Windows Hosts

A visitor with control can ask a Windows Host for a virtual display: one more display next to the others. By default it mirrors the main display; the visitor can switch it to extend the desktop with their own width, height and refresh rate. The Host adds it to the signed-in user's session, streams it and removes it again when the visit ends. It is built on [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) (VDD) by VirtualDrivers. Separate remote sign-ins and Windows Task View desktops are out of scope.

Only the system service offers virtual displays. A Host that runs inside the application does not.

**Windows on ARM is not supported in this version.** The approved driver release is built for x64 only. DeskPane reads the architecture of Windows itself (`IsWow64Process2`), never of its own process, because an x64 build runs emulated on Windows on ARM and would see x64. On Windows on ARM, or any other architecture, the Remote access page explains that virtual displays are not available and offers no download, "Use the installed driver" or "Repair". The same check runs again before anything is downloaded, before Windows is asked for approval, and in the elevated helper. If the architecture cannot be read, nothing is installed and the page says why.

## The Driver

Nothing of the driver ships with DeskPane: no files in the application, the source tree or the release packages.

The Remote access page shows a "Virtual display driver" card on Windows. If the driver is missing and the service is installed, it offers "Download and install". Nothing happens until the user clicks it and confirms a dialog. That dialog names the version, explains the Windows prompts and warns that adding a display adapter can briefly interrupt other remote desktop apps such as GameViewer. Then:

1. The application downloads one pinned release from the official GitHub release over HTTPS (WinHTTP, no redirect to plain HTTP, size limit) into a new folder of the user's temporary directory, shows progress, and can be cancelled.
2. It compares the archive's size and SHA-256 digest with the pin and discards it on any difference.
3. It asks Windows through UAC to run the installed service program as the installation helper. Declining the prompt is reported as cancelled.
4. The helper copies the archive into the protected state folder of the service and checks it again, so a change to the downloaded file after step 2 cannot reach Windows. It extracts it with the Windows `tar.exe`, requires exactly the pinned files with their pinned digests, and checks the Authenticode signature of the catalog and the DLL with `WinVerifyTrust` (no UI, cached revocation data only) and the signing certificate's thumbprint.
5. It adds the package with `pnputil /add-driver`. Windows shows its usual prompts, including whether to trust the publisher if it does not yet. DeskPane never changes certificate trust, test signing, driver signature enforcement or any other security policy.
6. It creates one `Root\MttVDD` device named "DeskPane Virtual Display", initially disabled so that no display appears before a visitor asks for one.
7. It writes a configuration only if none exists, and records the device, the driver version and the configuration's digest in `display_driver.json` in the service's state folder.

Any failure undoes what this run added. The page reports the reason (download failed, checksum mismatch, invalid signature, unexpected publisher, Windows declined, device failure, restart required), offers "Try again" where that can help, and checks the driver again afterwards.

### Approved Release

| Field | Value |
| --- | --- |
| Release | 26.12.3, driver version 26.12.3.103 (x64) |
| URL | `https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/26.12.3/VirtualDisplayDriver-x64.Driver.Only.zip` |
| Size | 189,381 bytes |
| SHA-256 | `9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066` |
| Files | `MttVDD.cat`, `MttVDD.dll`, `MttVDD.inf`, `vdd_settings.xml`, each pinned by digest in `display_driver/mod.rs` |
| Signer | SignPath Foundation, certificate thumbprint `3CF8CF26D8BA266C3A483AB7D26D4A818E317D76` |

The archive digest equals the digest GitHub publishes for the release asset and the archive tested on 2026-12-18. Changing the pin needs a new review of all these values.

### Coexisting With Other Programs

- **Identity.** DeskPane's device is the instance in its record (`display_driver.json`) carrying DeskPane's owner property, a random token only the elevated installer or the service sets. Windows clears the friendly name when it installs the driver, so a name never identifies a device. The service marks a recorded device of an earlier version again when it starts. Before the adapter is started, stopped or recovered, the service checks again that the recorded instance is present and carries the recorded token, and refuses otherwise.
- **Driver binding.** Windows picks the best-ranked package for a device, which may be another installed copy of the driver. An installation or reuse is only recorded once the package the device actually runs on is the expected one (the package DeskPane just added, or for reuse any installed copy) and its catalog in the driver store is signed by the approved publisher. Otherwise the new device is removed and nothing is recorded.
- **Other virtual display drivers**, such as the adapter of GameViewer, are a different brand. DeskPane installs its own adapter next to them with full control of resolution and refresh rate. Their displays count as existing displays and must keep their mode and position.
- **The same driver installed by another program.** The driver keeps its configuration in one global place (`HKLM\SOFTWARE\MikeTheTech\VirtualDisplayDriver\VDDPATH` or `C:\VirtualDisplayDriver`), listens on one fixed control pipe whose commands rewrite that configuration and restart the driver, and all its devices share one driver host process (`DeviceGroupId = MttVDDGroup` in its INF). A second device of the same driver is therefore not independent. DeskPane offers "Use the installed driver" instead: after the local user confirms and approves, the helper checks that every copy of the driver in the driver store is signed by the approved publisher and that the configuration has one display per adapter, then adds DeskPane's own marked adapter on it. It never adds or removes a package, writes or reloads the configuration, or changes the other program's device or displays. That adapter offers only the modes the other program configured. Other requests fail with the list of available modes; nothing is substituted. **This is an accepted limitation of the first version:** next to the same driver installed by another program, DeskPane uses only that program's existing modes and does not offer resolutions or refresh rates beyond them. No other driver is pursued for this case.
- DeskPane's own configuration is written to a temporary file, synced and renamed, so a failed or interrupted write leaves no partial file; the installation then fails and is rolled back. The service's startup marking never replaces an owner mark the record does not know. When the Host adds a mode to that configuration, it replaces the file in one step and then records the new digest; if the record cannot be saved, the previous content is put back, so the file and the record always agree.
- A configuration that DeskPane did not write is never changed. DeskPane never uninstalls the driver. Uninstalling the service removes its state files but leaves the driver and the marked device; a later installation adopts the device by its owner property. Conflicting evidence stops every installation, reuse and repair without changing anything: a record that names no matching device never falls back to another marked device, and several marked devices without a record are ambiguous.
- **Lost record.** If the service's record is lost while DeskPane's marked adapter remains, the Remote access page offers "Repair". After the local user confirms and approves, the elevated helper records the adapter again, only if exactly one present adapter carries DeskPane's mark and its bound package is signed by the approved publisher. It changes no device, package or configuration, and no longer claims the configuration, so the adapter offers only the configured modes until a new installation.

### Stopping the Adapter

Desktop Window Manager vetoes stopping an adapter whose display is still part of the desktop, and Windows then keeps the device waiting for a restart. Every stop (after installation, on removal, at the end of the grace period, at service stop and after a crash) therefore first takes DeskPane's display off the desktop with a display configuration that is not saved, waits until it is gone, and then stops the adapter. This is the same for a display that mirrors: only its own path is turned off, and the others keep their modes, which is checked. Only if Windows refuses that, as when the user made the virtual display the main display, may it rearrange the rest. Success is decided by the device node: stopped, disabled, and not waiting for a restart. The next start joins the desktop as before.

## Sessions

The client's session panel offers Mirror or Extend, and sizes and refresh rates as buttons. The protocol and the Host accept any even size from 640 × 480 to 7680 × 4320 at 24 to 240 Hz, up to the pixel rate of 8K at 60 Hz. The panel uses buttons instead of a text field so that typed keys never compete with keyboard forwarding. The client remembers Mirror or Extend for each Host. While there is a display, the panel marks the layout it really has. If mirroring had to extend, that is Extend; the preference stays, and the next request tries to mirror again.

- Only the visitor with active, confirmed control may add, change or remove the display. A visitor who takes over control also takes over the display.
- Requests of one session run one after another in the order they arrived, at most four waiting; more are refused with a "try again" message. When the session loses or pauses control, or ends, waiting requests are refused and never run. A request that was already running when control ended starts its grace period at once. Pausing input while the displays change, or while the picture restarts, does not count as losing control: the display can still be changed and removed. Switching to view only does, and so does the Host pausing remote control.
- The 60-second grace period starts on every end of a session, including write errors and cancellation, not only a normal disconnect. Only the session responsible for the display (the one that set it up or last took it back after a reconnect) starts it, and a session cancelled while taking the display back still does.
- "Hz" is the refresh rate of the display. The stream frame rate (fps) is decided separately and can be lower, for example at 3440 × 1440 at 100 Hz. The Host never samples faster than the refresh rate of the display it captures, so a 100 Hz display streams at most 100 fps whatever frame rate the client asks for.
- The display is identified by its adapter's device path, never by its `DISPLAYn` name. Windows renumbers the display after a reconnect (`DISPLAY46` became `DISPLAY57` in testing) and resets its mode to 1080p at 60 Hz. The Host notices this, restores the chosen mode of a display that extends the desktop, and moves the stream to the new name. The mode is only restored while the visitor responsible for the display has control; while control is paused, handed off or the visitor is away, Windows' display state is not changed.

### Mirror and Extend

- **Mirror** (the default). The display shows the main display, the one at the origin, at its resolution. Another resolution for the virtual display would change the main display, so the panel says that it mirrors; the chosen size and refresh rate are kept and apply when the visitor switches to Extend.
  - *Size first.* DeskPane first gives its own display the size of the main display, if needed by adding that mode to its own configuration. Windows picks a size every mirrored display supports when it has a choice: measured with an 800 × 600 virtual display, it reported success and shrank a 3840 × 2160 main display to 1280 × 720 and its scale from 150% to 100%.
  - *Every mode is named.* `SetDisplayConfig` then moves the source of DeskPane's display to the place of the main display's, with the same size and format. The display keeps the source of its own adapter, because Windows refuses a path from the GPU's source to another adapter's display (error 87). The other displays are passed back exactly as they were read. The configuration is validated first, is not saved to the display database, and never sets `SDC_ALLOW_CHANGES`.
  - *Success is not trusted.* The Host reads the other displays back at once and again a moment later: resolution, refresh rate, position, scale and which one is the main display. If anything changed, it puts the previous configuration back, checks that too, and the display extends the desktop instead. The status says that mirroring was not possible (`vd_mirror_unavailable`), or that another display could not be put back completely (`vd_restore_failed`).
  - *The stream* captures the main display's part of the desktop, under whichever `DISPLAYn` name Windows gives it.
  - Windows' own Duplicate (`SDC_TOPOLOGY_CLONE`) is never used, because it picks a common mode for all displays.
- **Extend.** The display gets its own part of the desktop to the right of the others, in the chosen mode (`ChangeDisplaySettingsEx` on its own source, read back with `QueryDisplayConfig`). A request Windows cannot satisfy fails with a clear reason and keeps the previous mode.
- **No other display.** With nothing to mirror, the display is simply used on its own in the chosen mode, as the main display, and the status says so.

### What the Host leaves to Windows and the user

The virtual display is one more display. The Host never changes the resolution, refresh rate or position of another display, nor which display is the main display. Whatever Windows or the user does afterwards, the Host follows and reports, and never undoes: a monitor that is connected, disconnected or changes its resolution, another main display, sleep and wake. None of it removes the virtual display. If Windows takes it off the desktop, for example while waking up or because another program or the user did, it stays added; the status says so (`vd_detached`) until Windows shows it again. The Host does not put it back by force or stop its adapter.

### When the display goes

- The display stays for 60 seconds after its visitor disconnects, so a reconnect finds it again in its mode. After that it is removed, whether or not there are other displays.
- It is also removed when the visitor removes it, when the service stops or the agent exits, and after a crash at the next start of the service (from `virtual_display.json`). Only DeskPane's own adapter is stopped. Uninstalling DeskPane stops it too, before the service's records are deleted, in case a stop failed.
- A removal requested in the panel while it is the only display is refused with `vd_only_display`: the Host would show nothing. Disconnecting still removes it a minute later.
- A Host left without any display still accepts visitors. Its session reports no displays, the visitor can take control, open the panel, add the display again and stream it as soon as Windows shows it.
- If removing the display fails, it stays recorded: the Host tries again every five seconds, reports `vd_cleanup_pending`, and the panel keeps offering Remove. A record (`virtual_display.json`) that cannot be read never counts as "off": the Host stops its adapter unless the adapter itself is already off, rewrites the record, and keeps the cleanup pending until both succeeded. New displays are refused while the record cannot be read.
- What the Host reports always comes from one fresh reading. A display that disappeared before its visitor reconnected, or after a mode change, is reported without a display name until it is back; it is never reported under its old name. If a mode change fails but the display stays, the status keeps reporting the display and the panel keeps offering Remove.

## Protocol

See [section 8 of the protocol](../protocol/schema.md#8-virtual-display).

## Verification Status

Automated tests cover the four reference modes, mirroring and extending, mirroring that Windows refuses or that would change other displays, a Host without other displays, monitors and layout changes, sleep with no display path at all, a display taken off the desktop, damaged downloads, invalid signatures and publishers, cancelled prompts, Windows on ARM and an unreadable architecture, reconnects with renumbering, timeouts, cleanup, a Host left without any display, device identity and reuse of another program's driver, against a simulated driver and Windows. The planning of the display configuration for Mirror and Extend is tested on constructed paths and modes.

`tests/real_virtual_display.rs` is an opt-in check against real Windows (`DESKPANE_REAL_VD=1`, elevated, after installing). On a Windows 11 computer with a 4K main display and a GameViewer adapter it passed with the earlier, extend-only design: the one-click installation from the official release; 1920 × 1080 at 60 Hz, 2560 × 1440 at 120 Hz, 3440 × 1440 at 100 Hz and 3840 × 2160 at 60 Hz read back exactly with a captured frame of each size; an adapter restart renamed the display and the mode was restored; cleanup stopped the adapter without a restart and left the main display unchanged. Without a monitor, the display replaced Windows' fallback output of 1024 × 768 and, once removed, Windows showed no display path at all (`QueryDisplayConfig` then rejects empty buffers, which the Host reads as "no display").

Mirroring is measured on a computer with an AMD GPU and a 3840 × 2160 monitor. Sharing the GPU's source is refused (error 87). A clone group without modes is accepted but shrinks the main display, see above. The way described here, with every mode named, is not proven on real hardware yet. Until it is, the Host does not use it: `MIRROR_PROVEN` in `virtual_display/windows.rs` is off, and Mirror extends the desktop and says so.
