# Install on a rooted phone

Use this path for ARM64 phones running Android 12 or later with `su` and `service.d` provided by Magisk, KernelSU or APatch. For a phone without root, [use Shizuku](shell.md). The two flavors share package IDs, so only one can be installed.

## First installation

[Get the files](build.md) and open a **Linux terminal** in the source tree or extracted phone archive. Connect one authorized ADB device and allow the trusted computer to run `su`. After `adb devices`, check that only your intended phone is in the `device` state before continuing.

```bash
# Identify the phone and check its state before continuing
adb devices
# Install three apps, the service, the standalone DEX and the boot script
phone-mcp-ctl deploy --repo-dir . --mode root --no-restart
# Only on a fresh installation, generate the phone's keys
phone-mcp-ctl agent init
# Run the boot script now to start the service on the phone
adb shell "su -c '/data/adb/service.d/90-phone-mcpd.sh'"
# Check the service and component connections
phone-mcp-ctl status --mode root
```

**Only run `agent init` on a phone with an empty certificate directory.** The phone generates its signing and server keys locally. By default the service listens on `127.0.0.1:8765`. USB works with LAN access off.

## Check the phone

Open **Prism Manager**, the only app with a launcher icon. Wait for Overview to finish its checks. Enable just the features you want.

| Goal | Setting |
| --- | --- |
| See approval requests | Allow Manager to post notifications. Pending requests are also under Remote |
| Watch a display on the phone | Allow notifications and bubbles for Prism Display, then enable bubbles in Manager |
| Summarize notifications | Give notification access only to Prism Capture, then [add a capture rule](inbox.md) |

Keep the phone unlocked and [try Calculator](start.md). If Android keeps suspending a component, check that component’s battery settings.

## Update an existing installation

Save your work and end active displays. Check that the APKs come from the same signing identities. Preserve phone data, computer profiles and your own signing files. In the **Linux terminal** at the source or Android bundle root, deploy the daemon, DEX and APKs from one build. The first command restarts the service. The second checks its status.

```bash
phone-mcp-ctl deploy --repo-dir . --mode root
phone-mcp-ctl status --mode root
```

Restarting interrupts connections and temporary approvals. Recheck lock-screen displays and LAN access. Then update the desktop Gateway, restart its user service and reconnect clients. Stop and check your original signing files if the installer reports a signature mismatch.

## Stop or uninstall

For a temporary stop, revoke unused identities, turn off LAN access in Manager and stop the desktop Gateway. For removal, save any data you need. Disable the project’s `/data/adb/service.d/90-phone-mcpd.sh` startup script with your root management tools. Reboot and confirm the service has stopped before uninstalling Manager, Capture and Display in Android settings. Removing the APKs alone leaves the service and its data behind. Review the retained `/data/adb/phone_mcpd` directory separately. Deleting it destroys the keys and inbox.
