# What Pairing Allows

**Only pair a device you trust as much as someone sitting at the keyboard.** A paired app can use the desktop, clipboard, gamepad, files and terminal where the system supports them. The connecting app controls which features it uses. A paired browser can control the desktop and use supported desktop sound and clipboard features. It cannot open a terminal, transfer files or update the Host.

## Connect to this computer

Open **Remote access** on the Host. Give the other person the short number and a code over a private channel. The Host chooses what the code permits. The person connecting enters the number and six letters and digits in the app or [browser](web-client.md). Letter case and grouping do not matter.

| Choose | What happens |
| --- | --- |
| **Temporary** | One guest gets desktop access. **Copy link** includes the code. Opening the link fills in the fields. The guest must still connect. A visit can continue indefinitely, with up to five minutes to reconnect after each interruption. On Linux, choose whether to share sound before creating the code. |
| **Long-term pairing** | One app or browser can return without a code until removed. A guest using the desktop must disconnect first. **Disconnect guest** ends that guest’s access, including reconnects. |
| **Older apps** | Creates a separate six-digit code for an older app. Use the address and legacy code or copy the pairing information. This grants long-term access. |

Select **Create code**. A new code invalidates the previous unused code, including one issued for another purpose. A new-format code lasts up to ten minutes. Check the countdown, the purpose and the name shown after use. Select **Invalidate** to stop an unwanted attempt. If pairing is being saved, wait for confirmation. If removal fails, check free disk space and select **Retry removal** before restarting. A guest connecting also cancels an unused long-term code.

The app can use the code on the same network while the number service is unavailable or the relay is off. If a saved number may be out of date, its link might also fail. On a new installation, create a code to request a number. If you generate a code before the relay connects, the Host waits for the network and requests the number automatically. While a code is active the Host retries failed requests. A custom relay requires the app for short numbers and codes. The public web link is unavailable. If the computer is offline, reconnect both devices to the same network first.

If only TCP is available, choose **Long-term pairing** and **Copy code**. Enter the Host address and code in the app. You can use the terminal and files. Temporary visits, desktop video and audio require UDP.

**Change number** asks for confirmation. The old number stops working immediately on success. Share the new number or link. Existing pairings keep working. If the change is limited, wait for the displayed interval. If the result is uncertain, check the number before asking for another change.

**Temporary visits** lists active guests and those who may still reconnect. **Paired devices** identifies apps and browsers separately. Use the device’s **…** menu to remove it. Removal ends its connections and requires a new pairing. Names come from clients and can repeat. Check the distinguishing suffix before removing one. If cleanup stalls, the Windows service can restart its desktop agent after pending changes are saved. An open terminal or ongoing file transfer postpones recovery. Close it or restart the Host program when prompted.

### Console

The service and desktop app disconnect everyone when you turn off remote access. The standalone console command `control off` pauses input and ends guest visits, terminals and file transfers. **Paired devices can still view the desktop** unless the Host runs Linux, where screen sharing also stops. Run `control on` to resume control and issue new codes or session keys. To stop all viewing, quit the console Host.

| Command | Action |
| --- | --- |
| `number`, `code-status` | Show the short number, availability or current code state without repeating the code |
| `code`, `code temporary audio` | Create a temporary code, optionally sharing sound on Linux |
| `code --long-term`, `pair` | Create a long-term code or a legacy six-digit code respectively |
| `code-cancel` | Invalidate the code |
| `change-number` | Review the effect before entering `change-number confirm` once |
| `guests`, `guest-end <id>` | List visits with elapsed or remaining seconds, or end one visit |
| `devices`, `revoke <id>` | List paired apps and browsers, or remove one using its displayed ID |

### Nearby pairing

Select the Host on the client. Compare both groups of digits on the two screens and approve on the Host only if they match. This requires a direct local connection to a Host with a review window. The console Host uses codes.

Nearby pairing requires a private IPv4 address on the same Ethernet or Wi-Fi network. A brief route change can leave the request open with the same digits. If switching adapters breaks the connection, start a new request and compare the new digits.

Each device checks the selected connection against its local interface, direct route and resolved neighbor. The Host checks the same path again when saving and issuing the credential. These checks cover only the path visible to the local operating system. They cannot detect every transparent forwarder. If a direct path cannot be verified, use a short number and a code.

With the Windows system service, an administrator authorizes **creating** a code or **approving** a nearby request. After Windows elevation, review the warning in the installed program. A full administrator token, including when UAC is disabled, can create the code directly. Pairing gives access across users, including the lock screen and administrator windows where system policy allows.

The app checks the purpose and identity of the code again after approval. If a different code appeared while a menu or prompt was open, reopen it and try again. Wait for the Host to confirm invalidation before quitting. If a save fails, check disk space and retry. A slow or disconnected service does not enable older controls.

An older Windows service can still issue and invalidate six-digit codes. With two older interfaces open, either can invalidate the other’s newly generated six-digit code. Generate another one if this happens. On a current service, an invalidate request from an older interface only affects six-digit codes.

Closing the administrator window leaves the code valid. The ordinary panel shows the time remaining and lets you **Invalidate** without revealing it. The service can store 32 devices. At the limit, a correct code prompts you to unpair one on the Host. Retry with the same code before it expires. Wrong guesses still count. A manual TLS connection with six digits needs a free slot even when re-pairing. A device that has proven its key, over QUIC or with a new code over TLS, can replace its own credential.

### Protect the code

Treat the code and temporary link like a password. Anyone who sees the code on screen, in a console log or on a shared clipboard can use it first. There is no second check of their identity. Share pairing info privately, avoid clipboard history and sync, and use nearby verification if unsure. The legacy six-digit code works once for up to five minutes. Five wrong attempts, a replacement code, turning off remote access or restarting the Host invalidates it. The Host also limits guesses across newly issued codes to ten failures in a rolling minute. A failed save consumes a matching code.

DeskPane excludes copied pairing info from its own clipboard sync. On Windows it also requests exclusion from clipboard history and cloud sync. Other local programs can still read the clipboard. Clipboard managers, screenshots, screen sharing and manually copying just the digits can expose a code.

For legacy pairing, use the Host address information received over a trusted channel. It identifies the expected QUIC peer. Pasting complete pairing info prefers that route and otherwise pins the TLS certificate by its SHA-256 fingerprint. When entering a manual address, supply the fingerprint from the Host. Without a pin, an active attacker on the network could impersonate the Host on first contact and redeem the code elsewhere. The six digits alone cannot authenticate the Host.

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

Earlier versions had separate switches for the clipboard and, for each device, for the gamepad, terminal and files. **After the update, every previously paired app can use all of them.** Before updating, unpair devices that should not have this access. If remote access was turned off, it stays off.

- An older version retains app pairings and treats their switches as allowed. It ignores the separate browser list and may discard it when saving settings. Older Windows trays only list apps. Use the updated tray or application to manage browsers.
- The commands `terminal`, `files` and `gamepad` with `allow ID` still work but have nothing to do. With `deny ID` they fail and point to `revoke ID`, because a single feature can no longer be withheld.
- Devices and Hosts of different versions keep working together. A Host that has not been updated can still withhold a feature. The client then says that the Host does not allow it.

## Clipboard protection

Windows marks copies made by the Host to exclude them from clipboard sharing and history. On all platforms DeskPane also recognizes its exact displayed code format, two-line number and code, and invitation URL. An isolated uppercase word in the exact code format may be excluded as a precaution. Ordinary paragraphs ending in similar text still sync.
