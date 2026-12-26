# What Pairing Allows

**A paired device can view and control this computer, including its files and terminal.** This is the same on every operating system. Only pair devices you trust as much as someone sitting at the keyboard.

There are no further switches for control, keyboard and mouse, gamepad, terminal, files or clipboard on the Host. The device that connects decides which of them it uses, for example with **Clipboard sync** and **Use my gamepad** in its own settings.

## Pairing a Device

A new device needs one of these. Nothing is ever paired automatically.

- A one-time pairing code created on the Host. It is valid for five minutes and works once. The Host still asks for confirmation. After five wrong attempts the code is withdrawn.
- A request from a nearby device that is approved on the Host after comparing the two groups of digits.

With the Windows system service, approving always needs an administrator.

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

Earlier versions had separate switches for the clipboard and, for each device, for the gamepad, terminal and files. **After the update, every device that is already paired can use all of them.** Before updating, unpair devices that should not have this access. If remote access was turned off, it stays off.

- The old settings stay readable, so going back to an earlier version keeps all pairings. That version then shows its switches as allowed.
- The commands `terminal`, `files` and `gamepad` with `allow ID` still work but have nothing to do. With `deny ID` they fail and point to `revoke ID`, because a single feature can no longer be withheld.
- Devices and Hosts of different versions keep working together. A Host that has not been updated can still withhold a feature. The client then says that the Host does not allow it.
