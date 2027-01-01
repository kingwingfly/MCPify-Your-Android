# Find settings in Prism Manager

After installing the three phone components, open **Prism Manager** from the launcher. Management, capture and display run separately. You can leave the management UI in the background.

## First launch

Allow **Prism Manager to post notifications** in Android app settings. This lets you open pairing requests, approve sessions and take over from notifications. You can leave notification access for Capture off if you only want approval alerts.

- **Root** — Wait for the boot script to start the phone service. If Manager stays disconnected, [check its status](root.md).
- **Without root** — Complete [phone component pairing](shell.md) in Settings → Manager pairing, then start the service with Shizuku or ADB. The code pairs local components only. For a computer or Termux, review each client request in Remote → Identities → Requests.

## Overview and settings

Overview shows connection progress before displaying check results. Tap the status area to retry or open Settings → Diagnostics → Environment. Today's count includes retained notifications for the phone’s local day. Notes and shared text are excluded. Tap a count to see details.

| Goal | Location |
| --- | --- |
| Allow or deny access | Remote → Identities → Requests. Check History for the outcome |
| End access for one connection | Remote → Identities → Live access. Verify the connection before ending it |
| Configure bubbles or lock-screen displays | Remote → Displays. System bubble permission is under Settings → System permissions |
| Manage notification and battery settings | Settings → System permissions. Capture reads notifications. Manager and Display post their own |
| Control LAN access | Settings → Phone service → Local network |
| Follow Android’s light or dark theme | Settings → Appearance & language → Theme → System |

Running displays while locked is off by default. Protected windows still pause video and input if you enable it. Restarting the service clears the setting. Turning off global remote control ends all running displays. To close just one window, [check the closing options](displays.md).

## Inbox

- **Messages** filters by conversation, sender, keyword and capture date. It starts with recent records and loads history as you scroll. Swipe right to pin a row or left for deletion options.
- **Unread** tracks your own reading in Manager. Messages that stay on screen are marked read. Inbox → ⋮ → Mark all as read leaves the original chat app and agent progress unchanged.
- **Storage and retention** defaults to seven days and at most 50,000 records. Confirming a shorter period or lower limit immediately removes excess records, including pending notifications.
- **Subscriptions** manages [sources and shared progress](delivery.md). **Capture rules** determine [which notifications to keep](inbox.md). They do not grant client access.

Swipe horizontally in Inbox or Remote to switch tabs. Swipe right again from the first tab to open the navigation drawer.
