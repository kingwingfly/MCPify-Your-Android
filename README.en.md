<p align="right"><a href="README.md">简体中文</a> · English</p>

# Prism · MCPify Your Android

**Give your AI agent an Android phone.** Assign tasks from Linux or Termux. On the phone, choose which apps the agent can open, which actions it can take and which notifications it can read.

[User guide](https://kingwingfly.github.io/MCPify-Your-Android/en/) · [First task](docs/guide/en/start.md) · [Get Prism](docs/guide/en/build.md) · [Troubleshooting](docs/guide/en/faq.md)

## How it connects

<p align="center"><img src="artwork/connections.svg" width="580" alt="Linux clients use Gateway over ADB or LAN. Termux connects locally. The phone service coordinates permissions, virtual displays and notifications."></p>

**On Linux**, Gateway offers MCP tools to clients like Codex and agy. It reaches the phone over USB, wireless debugging or the local network. The panel and viewer are optional.

**On the phone**, a Termux client starts a local proxy on demand. Once paired, it can work with the computer disconnected.

**The phone decides what to allow.** `phone-mcpd` checks identity and permissions. Manager handles settings and approvals, Display shows bubbles and picture-in-picture, and Capture receives notifications with your consent. Only Manager has a launcher icon.

[See how the components work together](docs/guide/en/overview.md)

## Try these two requests

> Open Calculator on a virtual display and multiply 7 by 8. Let me check the result before closing it.

> Use only shared notifications to summarize today’s decisions and next steps in the project group. Mention any gaps. Leave the chat app closed.

The first task needs only Calculator access. The second needs only the notifications you choose to share. You can use either feature on its own.

## What you can do

- **Run apps.** An agent can observe, tap, swipe and type on a virtual display while you use the main screen.
- **Take over.** Check progress in a bubble on the phone. Take over privately for a step that needs you, then hand back from a notification.
- **Watch from Linux.** View or control the display. Closing the viewer window can leave the task running on your phone.
- **Catch up on notifications.** Choose apps and conversations, search retained messages or wait for new ones.
- **Coordinate multiple agents.** The lunchtime report can pick up where the morning report ended. Separate tasks can also keep independent progress.
- **Control access.** Pair users and devices separately. Reuse common app permissions with policies.

## Get started

**Both modes support phone approvals, app policies and sharing notifications.** Root uses a boot script. Without root, start the service through ADB or Shizuku after each reboot. Grant full Android shell access only to trusted devices and apps.

Prism is in development. Check [Releases](https://github.com/kingwingfly/MCPify-Your-Android/releases) for available packages. If there is no matching release, [build on Linux](docs/guide/en/build.md).

| Your setup | Where to start |
| --- | --- |
| Rooted Android phone | [Install or update](docs/guide/en/root.md) |
| Android without root | [ADB and Shizuku](docs/guide/en/shell.md) |
| Linux desktop, server or SSH | [Start Gateway](docs/guide/en/gateway.md) · [Choose a transport](docs/guide/en/network.md) |
| Client on the phone | [Native Termux, PRoot and chroot](docs/guide/en/termux.md) |
| Already paired | [Set up Codex, agy, Claude Code, dsh and other clients](docs/guide/en/clients.md) |

**Start with USB and Calculator.** Once the phone service is installed, add the device in Prism Gateway. Compare fingerprints and approve Pair only on the phone. Allow just launch, tap and display destruction for Calculator. Export the MCP config and try the first request above.

[Follow the steps to get 56 →](docs/guide/en/start.md)

## Permissions and privacy

- **Virtual displays separate interactions. App data stays shared.** Opening a chat app can expose other conversations in that account. For summaries, consider sharing only [captured notifications](docs/guide/en/inbox.md).
- **Clients with the same identity share access and displays.** Pair separately for independent revocation. You can [end temporary access](docs/guide/en/permissions.md) or revoke a pairing on the phone.
- **Notifications can have gaps.** Text can still contain names and other identifying information. Check where your AI client sends tool results. [Agent progress](docs/guide/en/delivery.md) is independent of the owner’s unread count.
- **LAN starts off.** Choose USB, wireless ADB or an authorized direct LAN connection. For local Termux, daily use works with debugging and LAN disabled after pairing.

## Compatibility

| Environment | Verification |
| --- | --- |
| Rooted ARM64 Android 17 | Pairing, approvals, displays, bubbles and capture tested on hardware |
| Android 16 without root | Phone approvals, message sharing, takeover, viewer and LAN tested on an emulator. ARM64 hardware testing is still pending |
| Linux x86_64 | Tested on GNOME Wayland and headless Linux. The viewer also supports X11 |
| Termux and Linux guests | Native agy and Arch chroot tested on hardware. PRoot connection commands tested in isolation |
| macOS | Build scripts available. This round of testing covered Linux only |

Bubble support and background behavior vary by phone. [Use the viewer or MCP alone](docs/guide/en/displays.md) if bubbles are missing. Some apps expose no verifiable editor. Weixin text input can fail on a virtual display. Use [owner takeover](docs/guide/en/displays.md) if necessary. Protected windows pause remote video.

## Further reading

[Troubleshooting](docs/guide/en/faq.md) · [Report a bug](https://github.com/kingwingfly/MCPify-Your-Android/issues) · [Changelog](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/CHANGELOG.md) · [Security reports](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/SECURITY.md) · [Contribute](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/CONTRIBUTING.md) · [MCP reference](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/docs/reference/mcp.md)
