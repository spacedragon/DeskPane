# What Pairing Allows

**A paired device can view and control this computer, including its files and terminal.** This is the same on every operating system. Only pair devices you trust as much as someone sitting at the keyboard.

There are no further switches for control, keyboard and mouse, gamepad, terminal, files or clipboard on the Host. The device that connects decides which of them it uses, for example with **Clipboard sync** and **Use my gamepad** in its own settings.

## Pairing a Device

Choose one of two ways to pair.

- **Pairing code**. On the Host, choose **Remote access → Create pairing code** or type `pair` in the Host console. On the client, enter the six digits with the Host's connection code or address. You can also paste the entire **Copy pairing info** block into **Connection code**. Pairing finishes immediately. The Host briefly shows the device name. If it is unexpected, turn off remote access and unpair the device under **Paired devices**. Names come from clients and can repeat, so check the device ID too.
- **Nearby device**. Select the Host on the client. Compare both groups of digits on the two screens and approve on the Host only if they match. This requires a direct local connection to a Host with a review window. The console Host uses pairing codes.

Nearby pairing requires a private IPv4 address on the same Ethernet or Wi-Fi network. A brief route change can leave the request open with the same digits. If switching adapters breaks the connection, start a new request and compare the new digits.

Each device checks the selected connection against its local interface, direct route and resolved neighbor. The Host checks the same path again when saving and issuing the credential. These checks cover only the path visible to the local operating system. They cannot detect every transparent forwarder. If a direct path cannot be verified, use a connection code and a pairing code.

With the Windows system service, an administrator authorizes **creating** a code or **approving** a nearby request. After Windows elevation, review the warning in the installed program. A full administrator token, including when UAC is disabled, can create the code directly. Pairing gives access across users, including the lock screen and administrator windows where system policy allows.

Closing the administrator window leaves the code valid. The ordinary panel shows the time remaining and lets you **Invalidate code** without revealing it. The service can store 32 devices. At the limit, a correct code prompts you to unpair one on the Host. Retry with the same code before it expires. Wrong guesses still count. A manual TLS connection with six digits needs a free slot even when re-pairing. A device that has proven its key, over QUIC or with a new code over TLS, can replace its own credential.

### Protect the code

Treat the six digits like a temporary password. Anyone who sees the code on screen, in a console log or on a shared clipboard can use it first. There is no second check of their identity. Share pairing info privately, avoid clipboard history and sync, and use nearby verification if unsure. The code works once for up to five minutes. Five wrong attempts, a replacement code, turning off remote access or restarting the Host invalidates it. The Host also limits guesses across newly issued codes to ten failures in a rolling minute. A failed save consumes a matching code.

DeskPane excludes copied pairing info from its own clipboard sync. On Windows it also requests exclusion from clipboard history and cloud sync. Other local programs can still read the clipboard. Clipboard managers, screenshots, screen sharing and manually copying just the digits can expose a code.

Use a connection code received from the Host over a trusted channel. It identifies the expected QUIC peer. Pasting complete pairing info prefers that route and otherwise pins the TLS certificate by its SHA-256 fingerprint. When entering a manual address, supply the fingerprint from the Host. Without a pin, an active attacker on the network could impersonate the Host on first contact and redeem the code elsewhere. The six digits alone cannot authenticate the Host.

## What the Host Still Decides

| On the Host | Effect |
| --- | --- |
| **Remote access** | One switch for the whole computer. It is on by default. Turning it off ends every connection and refuses new ones until it is turned on again. A choice to turn it off survives restarts and updates |
| **Disconnect** | Ends the current visit of a device. It may connect again |
| **Unpair** | Ends every connection of the device at once and removes its access. It has to be paired again. In foreground mode you can still unpair devices with **Remote access** turned off |

These limits do not depend on pairing and have not changed: terminals and file transfers run with the rights of the signed-in user, the lock screen and secure desktop stay as restricted as before, only one device controls the desktop at a time, and paths in file transfers are checked.

Some features need more than pairing:

- **Gamepad** needs a virtual gamepad driver on Windows, or write access to `/dev/uinput` on Linux. Forwarding requires network video. A capture card connection cannot forward a gamepad. **Remote access** offers to install a missing Windows driver.
- **Virtual displays** need the Windows service and its [driver](virtual-display.md).
- **A Linux desktop** needs one-time setup under **Remote access → System sharing** on KDE Plasma (Wayland). Once set up, paired devices connect without further prompts. See [Linux Host](linux-host.md).

## Updating From Version 0.2.3-rc.5 or Earlier

**Windows console Host**. If you used `scripts/start-host-elevated.ps1 -InstallTask`, check the saved action in Task Scheduler (default task name `DeskPaneHost`). Remove `--open-pairing` and any fixed `--pairing-code` argument and its value to prevent issuing a code at every logon. Updating the script does not change existing tasks. New launches and tasks leave pairing closed by default. Type `pair` in the console when needed, or use `-OpenPairing` for an explicit launch.

A client running 0.2.3-rc.5 can enter a code on an updated Host. An older Host may still require approval after entry. If its response takes more than two seconds, the updated client asks you to approve only if a request appears on the Host. It keeps waiting for the same reply. A slow connection can also trigger this hint. Update the installed Windows service and its tray together to use the new code flow.

Earlier versions had separate switches for the clipboard and, for each device, for the gamepad, terminal and files. **After the update, every device that is already paired can use all of them.** Before updating, unpair devices that should not have this access. If remote access was turned off, it stays off.

- The old settings stay readable, so going back to an earlier version keeps all pairings. That version then shows its switches as allowed.
- The commands `terminal`, `files` and `gamepad` with `allow ID` still work but have nothing to do. With `deny ID` they fail and point to `revoke ID`, because a single feature can no longer be withheld.
- Devices and Hosts of different versions keep working together. A Host that has not been updated can still withhold a feature. The client then says that the Host does not allow it.
