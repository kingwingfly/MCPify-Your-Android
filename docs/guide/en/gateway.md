# Connect from Linux

Gateway serves MCP clients on the computer and holds a phone-issued profile. Its panel, viewer and background service have separate lifetimes. For one account and one phone, an on-demand proxy also works.

## Pair once

As your regular user, run `phone-mcp-view --panel` and follow the [Calculator walkthrough](start.md) to pair and save a route. Choose Existing config if you already have `proxy.toml`. Without a desktop, connect one authorized ADB phone and submit a request to the root Manager.

```bash
umask 077
profile="$HOME/.config/phone-mcp/agents/workstation"
phone-mcp-ctl --pki-dir "$profile/pki" agent pair-usb --name workstation
```

Compare the complete fingerprint on the computer and in Manager → Remote → Identities → Requests. Approve Pair only. Keep the same ADB connection and fetch the grant in the original terminal.

```bash
phone-mcp-ctl --pki-dir "$profile/pki" agent pair-usb --name workstation --collect
```

## Add a route

Skip this step if the panel saved a route. For manual setup add the following to `~/.config/phone-mcp/gateway.toml`. Paths are relative to that file. For a non-root phone, substitute the [enrolled profile path](shell.md).

```toml
[[route]]
name = "desk"
profile = "agents/workstation/proxy.toml"
access = "act"
transport = "adb"
```

`access = "act"` supplies both Readonly and Act. Omit it for Readonly alone. By default only your account can connect. For a different user add `client_uid = 1001` with the number from `id -u USERNAME`. **Every process with that UID can use the route.** Use separate accounts, identities and profile directories for mutually untrusted clients. First launch binds a profile to the UID.

## Start Gateway

For a source build, run in the foreground as the profile owner. Open another terminal to [configure your client](clients.md).

```bash
cfg="$HOME/.config/phone-mcp/gateway.toml"
chmod 600 "$cfg"
phone-mcp-proxy gateway --config "$cfg" --check
phone-mcp-proxy gateway --config "$cfg"
```

If you installed the system package, you can use the systemd user service instead. Stop the foreground instance for this route first. Run the following as your regular user. The default config directory is `$XDG_CONFIG_HOME/phone-mcp` or `~/.config/phone-mcp`.

```bash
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
