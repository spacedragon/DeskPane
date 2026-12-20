# Virtual Display on Windows Hosts

A visitor with control can ask a Windows Host for a dedicated extended display with their own width, height and refresh rate. The Host adds it to the signed-in user's session, streams it and removes it again when the visit ends. It is built on [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) (VDD) by VirtualDrivers. Separate remote sign-ins and Windows Task View desktops are out of scope.

Only the system service offers virtual displays. A Host that runs inside the application does not.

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

Desktop Window Manager vetoes stopping an adapter whose display is still part of the desktop, and Windows then keeps the device waiting for a restart. Every stop (after installation, on removal, at the end of the grace period, at service stop and after a crash) therefore first takes DeskPane's display off the desktop with a display configuration that is not saved, waits until it is gone, and then stops the adapter. Success is decided by the device node: stopped, disabled, and not waiting for a restart. The next start joins the desktop as before.

## Sessions

The client's session panel offers sizes and refresh rates as buttons. The protocol and the Host accept any even size from 640 × 480 to 7680 × 4320 at 24 to 240 Hz, up to the pixel rate of 8K at 60 Hz. The panel uses buttons instead of a text field so that typed keys never compete with keyboard forwarding.

- Only the visitor with active, confirmed control may add, change or remove the display. A visitor who takes over control also takes over the display.
- Requests of one session run one after another in the order they arrived, at most four waiting; more are refused with a "try again" message. When the session loses or pauses control, or ends, waiting requests are refused and never run. A request that was already running when control ended starts its grace period at once. Pausing input while the display itself changes the layout does not count as losing control.
- The 60-second grace period starts on every end of a session, including write errors and cancellation, not only a normal disconnect. Only the session responsible for the display (the one that set it up or last took it back after a reconnect) starts it, and a session cancelled while taking the display back still does.
- The Host enables its adapter, waits for the display, checks the layout, sets the mode with `ChangeDisplaySettingsEx`, reads the actual mode back with `QueryDisplayConfig` and selects the display for streaming. The status reports the actual mode in millihertz. A request Windows cannot satisfy fails with a clear reason and keeps the previous mode.
- "Hz" is the refresh rate of the display. The stream frame rate (fps) is decided separately and can be lower, for example at 3440 × 1440 at 100 Hz.
- The display is identified by its adapter's device path, never by its `DISPLAYn` name. Windows renumbers the display after a reconnect (`DISPLAY46` became `DISPLAY57` in testing) and resets its mode to 1080p at 60 Hz. The Host notices this, restores the chosen mode, and moves the stream to the new name. The mode is only restored while the visitor responsible for the display has control; while control is paused, handed off or the visitor is away, Windows' display state is not changed, and the mode is restored once the visitor has control again.
- The main display and the existing displays keep their mode and arrangement. If adding the display makes it the main display, mirrors another one or moves another display, the Host removes it again and reports that the layout would change. The same check runs again when a reconnecting visitor takes the display back, after a reconnect restored the display, and after every later mode change, also before a mode that did not apply is reported and when the displays cannot be read back.
- If a mode change fails but the display stays, the status keeps reporting the display and the panel keeps offering Remove.
- If removing the display fails, it stays recorded: the Host tries again every five seconds, reports `vd_cleanup_pending`, and the panel keeps offering Remove. A record (`virtual_display.json`) that cannot be read never counts as "off": the Host stops its adapter unless the adapter itself is already off, rewrites the record, and keeps the cleanup pending until both succeeded. New displays are refused while the record cannot be read.
- What the Host reports always comes from one fresh reading of the layout. A display that disappeared before its visitor reconnected, or after a mode change, is reported as starting without a display name until it is found again, and given up after 30 seconds; it is never reported as active under its old name.
- The display stays for 60 seconds after its visitor disconnects, so a reconnect finds it again. It is removed after that, when it stays missing for 30 seconds, when the visitor removes it, when the service stops, and after a crash at the next start of the service (from `virtual_display.json`), except on a computer without a monitor (below).

## Without a monitor

A computer whose monitor is switched off or unplugged can still be used through the virtual display.

- **Detection.** "Without a monitor" means Windows shows no real monitor besides DeskPane's display: no display path at all, only a fallback output without a monitor device path, or only virtual displays of other programs. Windows removes that fallback as soon as any monitor appears, the virtual display included, and does not bring it back when the display is removed. A real monitor is told apart by its adapter: virtual displays (DeskPane's, GameViewer's and similar) run on software adapters that Windows enumerates under `ROOT` or `SWD`, while monitors hang off PCI or USB adapters. The connector type does not help: Windows reports DeskPane's virtual display as HDMI. An output whose adapter cannot be read counts as a monitor when deciding whether DeskPane's display may become the main display, and as no monitor when deciding whether to remove a display that is the only one. Switching inputs or replugging a monitor briefly looks like no monitor, so the state must hold for five seconds before it counts, both when a display is added and when it would be kept.
- **Other programs' virtual displays** never end a display kept as the only display, when they appear or disappear, and are never changed: not their mode, position or state.
- **Adding.** The display may then become the only, and so the main, display; it is streamed like any other. It must still not mirror another display.
- **Keeping.** Removing the only display would leave Windows without any display and the Host without anything to show, so while it is the only display:
  - a removal requested in the panel is refused with `vd_only_display` and the display stays;
  - the grace period ends without removing it; it waits for the next visitor, who sees it and can take it over;
  - a stop of the service leaves it, and keeps it recorded in `virtual_display.json`. The next start takes it over if it is still the only display, and removes it otherwise;
  - uninstalling DeskPane always stops it, before the service's records are deleted, because nothing would remove it later.
- **A monitor comes back.** Input pauses whenever the displays change, until the visitor confirms the new layout; the visitor keeps control of the virtual display meanwhile. Once a monitor has been present for five seconds: if a visitor with control is using the display and Windows made the monitor the main display with DeskPane's display beside it, the display stays and the layout with the monitor is protected by the usual rules from then on. Otherwise the display is removed, so Windows returns to the layout it saved for that monitor alone, including its scaling. DeskPane does not change the monitor's layout or scaling itself.

## Protocol

See [section 8 of the protocol](../protocol/schema.md#8-virtual-display).

## Verification Status

Automated tests cover the four reference modes, damaged downloads, invalid signatures and publishers, cancelled prompts, reconnects with renumbering, layout protection, timeouts, cleanup, device identity and reuse of another program's driver, against a simulated driver and Windows.

`tests/real_virtual_display.rs` is an opt-in check against real Windows (`DESKPANE_REAL_VD=1`, elevated, after installing). On a Windows 11 computer with a 4K main display and a GameViewer adapter it passed: the one-click installation from the official release; 1920 × 1080 at 60 Hz, 2560 × 1440 at 120 Hz, 3440 × 1440 at 100 Hz and 3840 × 2160 at 60 Hz read back exactly with a captured frame of each size; an adapter restart renamed the display and the mode was restored; cleanup stopped the adapter without a restart and left the main display unchanged.

The behavior without a monitor is covered by automated tests against the simulated driver, which follows what was measured on that computer with its monitor switched off: a fallback output of 1024 × 768 without a device path that the display replaced, and no display path at all after the display was removed (`QueryDisplayConfig` then rejects empty buffers, which the Host reads as "no display").
