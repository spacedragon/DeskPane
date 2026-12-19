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

- DeskPane only ever changes the device it created and recorded. A `Root\MttVDD` device of another program is left alone. In that case the page says so and virtual displays are unavailable, because the driver's configuration and monitor count are global and changing them would change the other program's displays.
- A configuration in the registry location (`HKLM\SOFTWARE\MikeTheTech\VirtualDisplayDriver\VDDPATH`) or in `C:\VirtualDisplayDriver` that DeskPane did not write is never changed. Then DeskPane offers only the modes Windows lists for the display.
- Removing a virtual display disables DeskPane's adapter. DeskPane never uninstalls the driver. Uninstalling the service removes its state files but leaves the driver installed; a later installation adopts the marked device again.

## Sessions

The client's session panel offers sizes and refresh rates as buttons. The protocol and the Host accept any even size from 640 × 480 to 7680 × 4320 at 24 to 240 Hz, up to the pixel rate of 8K at 60 Hz. The panel uses buttons instead of a text field so that typed keys never compete with keyboard forwarding.

- Only the visitor with active, confirmed control may add, change or remove the display. A visitor who takes over control also takes over the display.
- The Host enables its adapter, waits for the display, checks the layout, sets the mode with `ChangeDisplaySettingsEx`, reads the actual mode back with `QueryDisplayConfig` and selects the display for streaming. The status reports the actual mode in millihertz. A request Windows cannot satisfy fails with a clear reason and keeps the previous mode.
- "Hz" is the refresh rate of the display. The stream frame rate (fps) is decided separately and can be lower, for example at 3440 × 1440 at 100 Hz.
- The display is identified by its adapter's device path, never by its `DISPLAYn` name. Windows renumbers the display after a reconnect (`DISPLAY46` became `DISPLAY57` in testing) and resets its mode to 1080p at 60 Hz. The Host notices this, restores the chosen mode, and moves the stream to the new name.
- The main display and the existing displays keep their mode and arrangement. If adding the display makes it the main display, mirrors another one or moves another display, the Host removes it again and reports that the layout would change.
- The display stays for 60 seconds after its visitor disconnects, so a reconnect finds it again. It is removed after that, when it stays missing for 30 seconds, when the visitor removes it, when the service stops, and after a crash at the next start of the service (from `virtual_display.json`).

## Protocol

See [section 8 of the protocol](../protocol/schema.md#8-virtual-display).

## Verification Status

Automated tests cover the four reference modes (1920 × 1080 at 60 Hz, 2560 × 1440 at 120 Hz, 3440 × 1440 at 100 Hz, 3840 × 2160 at 60 Hz), damaged downloads, invalid signatures and publishers, cancelled prompts, reconnects with renumbering, layout protection, timeouts and cleanup, against a simulated driver and a simulated Windows. Read-only checks run against the real system: device enumeration, the display layout, the signature check and the official download.

Installing the driver, enabling the adapter and changing the display layout on a real computer have not been verified yet. They need an explicitly approved test computer.
