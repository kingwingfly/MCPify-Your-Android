# Install without root

Use an ARM64 phone running Android 12 or later and a trusted Linux computer. **You need ADB for initial installation.** Later, you can start the service on the phone using Shizuku. Prism Manager handles approvals, app policies, message sharing, takeover and LAN settings.

The service runs as Android shell (UID 2000). Tools with full ADB shell or equivalent Shizuku access may reach the same files. Grant those privileges only to trusted computers and apps. These steps have been tested on an Android 16 emulator. Background restrictions and bubble support vary on physical phones.

## 1 · Check the phone from Linux

[Get the software](build.md). In a **Linux terminal**, open the repository root or the extracted Android directory. Enable USB debugging, plug in the phone and verify the computer’s debugging prompt on the phone.

```bash
# Check that only the intended phone is connected and listed as device
adb devices
# Check the Android user that runs ADB commands
adb shell id -u
```

The second command should print `2000`. Stop if it prints `0`, the device is unauthorized or the phone already has the root flavor. Both flavors use the same package IDs and cannot coexist. For an existing non-root installation, see the update section below.

## 2 · Install and initialize from Linux

Use the **same Linux directory**. The installer checks the Manager APK and its signer. Only one of the three apps has a launcher icon.

```bash
# Install the three non-root apps, phone service and Android helper
phone-mcp-ctl deploy --repo-dir . --mode shell
# On a fresh phone only, generate issuer and server keys on the phone
phone-mcp-ctl agent init --mode shell
```

Check each command before continuing. If keys already exist, keep the directory and skip initialization.

## 3 · Pair the three phone components

**On the phone**, open Prism Manager → Settings → Manager pairing and copy the pairing code. Keep the phone unlocked and immediately run the command below **on Linux**. Leave the code on the phone. Never paste or share it.

```bash
# Connect Manager, Display and Capture to the phone service separately
phone-mcp-ctl shell-pair
```

Look for a successful or preserved pairing for `bridge`, `vdhost` and `capture`. Clear the phone clipboard manually if prompted. **This connects the phone components only. Your AI client still has no permissions.**

In Android app settings, allow **Prism Manager to send notifications** for pairing and approvals. You can leave notification access for Capture off. Check Display notifications and bubbles if you want to watch on the phone.

## 4 · Choose one way to start the service

### To start from the phone

Start Shizuku through wireless debugging or ADB using the [Shizuku setup guide](https://shizuku.rikka.app/guide/setup/). On the **phone**, open Manager → Settings → Shizuku, tap Allow Shizuku, approve and tap Start phone service. Wait for Overview to show a connection. **After each phone reboot, start Shizuku and the phone service again.** Existing pairings normally survive.

### To try it over USB

Start the service in the foreground from a **Linux terminal**. Keep the terminal and ADB connection open. Use another terminal for the next check. Run only one copy of the service.

```bash
adb shell /data/local/tmp/phone_mcpd/bin/phone-mcpd --mode shell serve
```

## 5 · Check status, then pair a client

In a **Linux terminal**, check that the service is running and the three components are paired and connected.

```bash
phone-mcp-ctl status --mode shell
```

Continue with [Calculator](start.md) to approve a client pairing request in Manager. For SSH, use [command-line pairing](gateway.md). For a client on the same phone, follow the `--mode shell` path for [Termux](termux.md).

## Updates and recovery

- **Update in place** after ending active displays and saving your work. Stop a foreground service with Ctrl+C. For a Shizuku launch, you can reboot the phone and leave the service stopped. On Linux repeat the `deploy` command in step 2 using a matching set of files with the same app signers. Keep your keys and data, skip `agent init` and resume at step 4.
- **Upgrading from an earlier version** may require registering the Manager signer. If the service reports unverified Manager, deploy the full set with the new computer tools. An APK update alone cannot register the signer. Check the source of any signature mismatch.
- **Repair one component** after reinstalling it or losing its pairing. For Manager, copy a fresh code on the phone and run `phone-mcp-ctl shell-pair --peer bridge` on Linux. Use `vdhost` or `capture` instead for the other components. They do not require a Manager code.
- **Missing approval notification** can mean Manager is offline or cannot post notifications. Unlock and check Remote → Identities → Requests. The computer cannot approve on your behalf if Manager disconnects.
