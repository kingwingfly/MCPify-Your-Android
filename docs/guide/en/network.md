# USB, wireless debugging and LAN

USB is enough to start. Switching transports keeps your app and message permissions. Every connection checks the existing pairing again. Temporary action grants end with the connection.

| Use case | Phone | Gateway route |
| --- | --- | --- |
| USB or Android wireless debugging | Authorize the computer for ADB, leave Prism LAN off | `transport = "adb"` |
| Unplug and use Wi-Fi without wireless debugging | Enable Prism LAN | Keep ADB and add a fallback address |
| No ADB in daily use | Enable Prism LAN | Choose `direct`, remove ADB identifiers and set a direct or fallback address |
| Client on the same phone | Both switches can stay off | [Use Termux](termux.md) |

## Test before unplugging

Both root and non-root installations support direct connections. If your non-root service is running in a foreground ADB terminal, switch to a Shizuku launch before unplugging.

1. On a trusted network open Manager on your phone → Settings → Phone service → Local network. Select the private IPv4 address reachable from the computer. Leave discovery off initially.
2. In Gateway → Edit → Fallback address enter the IP or an alias from the computer’s `/etc/hosts`, such as `my-phone`. Omit the port. The alias must point to one private IPv4 address on the local subnet. Gateway reads the file each time without DNS.
3. Review, save and restart Gateway. Choose **Check LAN**. The panel uses a separate Readonly connection to verify the paired phone while your current session stays in place. Once it works, unplug. Inspect the new path in the panel or look for a LAN badge on the identity in Manager.

With USB preference enabled for this phone, a new ADB connection tries USB, authorized wireless ADB, then the configured LAN paths. Plugging USB back in leaves existing direct sessions running. If a connection breaks mid-action, check what happened on the phone before trying again.

## When the address changes

When both ends enable discovery, the phone advertises its service on the LAN. Neighbors can see its service type and source address. No identity details are broadcast. Gateway can also learn an address over authenticated ADB and hold it until restart. Use a manual fallback if multicast is blocked.

With **Resume on this Wi-Fi** enabled, leaving the network closes direct sessions. The phone listens again when it rejoins the same supported, saved password-protected Wi-Fi and is unlocked. `WifiWatch` checks briefly when you open settings and keeps running only for automatic resume. Turning LAN off or restarting the daemon clears this choice. ADB and phone-local access remain available.
