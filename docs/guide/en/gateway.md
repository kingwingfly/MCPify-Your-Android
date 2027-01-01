# Connect from Linux

Gateway serves MCP clients on the computer and holds a phone-issued profile. Its panel, viewer and background service have separate lifetimes. For one account and one phone, an on-demand proxy also works.

## Pair once

Run these commands **on Linux** as the regular account that will hold the pairing keys. Start the [phone service](overview.md) first. On a desktop, open the panel with `phone-mcp-view --panel` and follow the [Calculator walkthrough](start.md). Select Existing config if you already have `proxy.toml`.

**Over SSH or without a desktop**, connect one authorized ADB phone. The following commands generate the local identity keys and submit a pairing request. `pair-usb` detects the installed Manager flavor automatically.

```bash
# Restrict new files to your account
umask 077
profile="$HOME/.config/phone-mcp/agents/workstation"
phone-mcp-ctl --pki-dir "$profile/pki" agent pair-usb --name workstation
```

Compare the complete fingerprint on the computer and in Manager → Remote → Identities → Requests. Approve Pair only. Keep the same ADB connection and fetch the grant in the original terminal to create `$profile/proxy.toml`.

```bash
phone-mcp-ctl --pki-dir "$profile/pki" agent pair-usb --name workstation --collect
```

### A new computer without ADB access

With the service running and Manager connected, use the panel’s QR option on a trusted local network. Open the link with a trusted scanner on the phone. Verify the name, address and full request fingerprint before approving. On the computer, enter the first 16 hex digits of the service certificate fingerprint shown in Manager. **Approval enables the phone’s LAN listener.** Keep the QR code private. Initial phone installation still requires a trusted ADB computer.

## Add a route

Skip this step if the panel saved a route. For manual setup add the following to `~/.config/phone-mcp/gateway.toml`. Paths are relative to that file. Adjust `profile` if you chose another name.

```toml
[[route]]
name = "desk"
profile = "agents/workstation/proxy.toml"
access = "act"
transport = "adb"
```

`access = "act"` supplies both Readonly and Act. Omit it for Readonly alone. By default only your account can connect. For a different user add `client_uid = 1001` with the number from `id -u USERNAME`. **Every process with that UID can use the route.** Use separate accounts, identities and profile directories for mutually untrusted clients. First launch binds a profile to the UID.

## Start Gateway

**Source builds, archives and systems without systemd** can run Gateway in the foreground. Keep that terminal open. In another terminal with the same tools on its path, [configure your client](clients.md).

```bash
cfg="$HOME/.config/phone-mcp/gateway.toml"
# Restrict access to the file and validate it before starting Gateway
chmod 600 "$cfg"
phone-mcp-proxy gateway --config "$cfg" --check
phone-mcp-proxy gateway --config "$cfg"
```

If you installed the system package, you can use the systemd user service instead. Stop the foreground instance for this route first. Run the following as your regular user. The default config directory is `$XDG_CONFIG_HOME/phone-mcp` or `~/.config/phone-mcp`.

```bash
# Reload the unit, start it now and on login, then check its status
systemctl --user daemon-reload
systemctl --user enable --now phone-mcp-gateway.service
systemctl --user status phone-mcp-gateway.service
```

After route changes run `systemctl --user restart phone-mcp-gateway.service`. Existing connections will close. Closing the panel alone leaves them running. Pause disconnects clients on this Gateway and blocks reconnections even after a restart.

## SSH and unattended tasks

Approvals appear on the phone. No GNOME session is required. For work to continue after SSH disconnects, both the client process and the user service must stay alive. Ask the administrator to consider systemd linger if the user service must run after the last logout. Linger alone does not preserve client jobs.

## Use an on-demand proxy

A client running under the profile owner can launch this command directly. Add another entry with `--endpoint act` to perform actions. Omit `--auto-adb-forward` for a reachable direct address. Use the dedicated [on-device setup](termux.md) on the phone.

```bash
phone-mcp-proxy stdio --endpoint readonly --preview silent --auto-adb-forward \
  --config "$HOME/.config/phone-mcp/agents/workstation/proxy.toml"
```
