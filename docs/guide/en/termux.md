# Use a client on the phone

Start the [root](root.md) or [non-root](shell.md) service on your ARM64 phone first. Run agy directly in Termux, or Codex in PRoot or chroot. The client starts a local stdio proxy. You need a trusted computer with administrative ADB access once to relay the public pairing files. Once paired and running independently, you can unplug USB and turn off both wireless debugging and Prism LAN access. Without root, start through Shizuku and restart the service after a phone reboot.

```text
agy or Codex → stdio → phone-mcp-proxy → local mTLS → phone-mcpd
                                                  127.0.0.1:8765
```

`--on-device` accepts only phone loopback and disables ADB forwarding and desktop preview. The daemon still verifies the identity and each action. No Rust toolchain or desktop Gateway is needed on the phone.

## 1 · Install in the private Termux home

Obtain the ARM64 archive and its `.sha256` from your trusted build, or [build them on Linux](#build-on-linux). Verify the expected digest and place both in Download. Adjust the version as needed. Run `termux-setup-storage` if necessary. For a fresh installation run the following in Termux.

```sh
umask 077
pkg=prism-termux-0.1.0-aarch64.tar.gz
kit="$HOME/.local/share/prism"
mkdir -p "$HOME/.local/share" &&
mkdir -m 700 "$kit" &&
cd "$kit" &&
cp "$HOME/storage/downloads/$pkg" . &&
sha256sum -c "$HOME/storage/downloads/$pkg.sha256" &&
tar -xzf "$pkg" &&
sh setup.sh request
```

The default name is `termux-agy`. To request a different identity use a fresh directory and `sh setup.sh request termux-codex`, then pass the same name to the computer script. Private keys stay in `profile/pki`. Keep the profile out of shared storage and projects.

## 2 · Relay and approve

In the source root or extracted Android bundle on Linux, use an installed `phone-mcp-ctl` or a [local build](build.md). For multiple ADB devices set `ANDROID_SERIAL` first.

Run **one command on Linux** to relay the public request. The script defaults to root.

| Phone service | Linux command |
| --- | --- |
| Without root | `./scripts/pair-termux.sh --mode shell` |
| Root | `./scripts/pair-termux.sh --mode root` |

1. Compare the full request SHA-384 and identity on the computer and in Termux. Enter `yes` only if they match.
2. Verify the same request in Manager → Remote → Identities → Requests. Approve Pair only. Press Enter on the computer.
3. Once the computer shows Grant SHA-384, run the following on the phone. Compare the entire grant digest before confirming.

```sh
sh "$HOME/.local/share/prism/setup.sh" install
```

After success remove this request’s `prism-request.json` and `prism-grant.json` from Download. The relay stops if an earlier grant is still there.

## 3 · Grant access and start agy

In Manager → Remote → Identities, open `termux-agy`. Pair only can show zero tools or `ACT_UNAVAILABLE`. Assign an [app policy](permissions.md) for Calculator or join a [binding](delivery.md) for notifications. Leave Desktop viewer off.

Back in **Termux**, create a project, write its agy configuration and launch agy.

```sh
mkdir -p "$HOME/phone" &&
cd "$HOME/phone" &&
sh "$HOME/.local/share/prism/setup.sh" project agy &&
agy
```

Check `/mcp` for `phone-readonly` and `phone-act`. Keep only Readonly if appropriate. The script refuses to overwrite an existing project config. Use `sh "$HOME/.local/share/prism/setup.sh" config agy` and merge it into `.agents/mcp_config.json`.

## 4 · Codex in PRoot

For an existing Debian guest with Codex, generate the config once in Termux. Bind the kit to its exact absolute path and the project to `/work`.

```sh
kit=$(cd "$HOME/.local/share/prism" && pwd -P)
cd "$HOME/phone" &&
sh "$kit/setup.sh" project codex
proot-distro login --bind "$kit:$kit" --bind "$HOME/phone:/work" debian
```

In Debian run `cd /work && codex`. Verify the project before trusting it. For an existing `.codex/config.toml` use `sh "$kit/setup.sh" config codex` and merge manually. The guest must be able to execute the exact path in the config.

**Sharing the kit shares credentials, permissions and displays.** Only mount it in trusted guests. Temporary approvals stay separate per connection. Processes within Termux still share its Android UID.

## 5 · A separate Arch chroot

As the ordinary chroot user, extract the ARM64 archive into `$HOME/.local/share/prism/termux-arch` and repeat steps 1 and 2 with `sh setup.sh request termux-arch` and the corresponding Linux command, `./scripts/pair-termux.sh --mode root termux-arch` or `./scripts/pair-termux.sh --mode shell termux-arch`. If Download is unavailable, set `PRISM_TRANSFER` to the directory used to exchange the two public files. Keep keys in the private chroot home. After installing the grant, run these commands inside the chroot to configure both clients in one project.

```sh
mkdir -p "$HOME/phone" &&
cd "$HOME/phone" &&
sh "$HOME/.local/share/prism/termux-arch/setup.sh" project agy &&
sh "$HOME/.local/share/prism/termux-arch/setup.sh" project codex
```

Test loopback and outbound LAN separately as the chroot user. A chroot shares numeric UIDs with the host in the same user namespace. Avoid Android system UIDs or borrowing another app’s UID. Android may restrict outbound LAN access independently of the inbound Prism listener. See the [optional Arch network identity](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/docs/reference/chroot.md).

## Update and renew

Stop clients before replacing `phone-mcp-ctl`, `phone-mcp-proxy` and `setup.sh`. Preserve `profile`. If the owner has allowed remote renewal and the certificates are in the renewal window, run the following and restart clients.

```sh
kit="$HOME/.local/share/prism"
"$kit/phone-mcp-ctl" --pki-dir "$kit/profile/pki" agent sync
```

## Build on Linux

Install stable Rust, Zig, GNU tar and binutils. In the repository root run the following for ARM64 hardware. Substitute `x86_64` for emulator testing. Transfer the archive and checksum from `target/packages/`.

```sh
rustup target add aarch64-unknown-linux-musl
cargo install --locked --version 0.25.1 cargo-zigbuild
./scripts/package-termux.sh aarch64
```
