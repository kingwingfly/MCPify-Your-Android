# Troubleshooting

## Zero MCP tools or “not started”

Check the route, Linux user and endpoints in [Gateway](gateway.md). Compare them with the same identity’s [effective permissions](permissions.md) in Manager. Pair only can yield zero tools. Message access alone will not expose Tap. Check the client trusted the project and loaded its config. Some clients start servers on demand. Try listing tools. Reconnect after permission changes. If Codex still shows old tools, start a new session.

## Automatic still asks for approval

A screen without a usable UI tree can trigger Unidentified tap. Sending, submitting, holding, double tapping and viewer control have additional checks. Review the reason and location on the phone. Reconnection requires new session approval.

## No approval notification

Check Manager’s notification permission, Android lock-screen visibility and background restrictions. Unlock and open Remote → Requests to see pending decisions. After a timeout, check current state before trying again, especially for sends. The non-root flavor has no Manager approvals.

## Weixin is visible but typing fails

Some apps expose no verifiable editor on a virtual display. For `NO_FOCUSED_EDITOR` or `SCREEN_TREE_UNAVAILABLE`, a coordinate hit alone cannot verify an input target. Use [owner takeover](displays.md) for main-screen typing and review the content before handing back.

## Why are summarized messages still unread?

Owner unread and binding backlog are separate counts. Ordinary reading changes neither. For the next agent to continue, [join the same binding and claim and acknowledge](delivery.md). If records are missing, check notification delivery, capture rules, binding start and member scope.

## Do I need wireless debugging after unplugging?

An ADB route requires USB or wireless debugging. On a trusted Wi-Fi network a paired rooted phone can [connect directly](network.md). Run Check LAN in the panel first. LAN defaults to off after a phone service restart. [Termux](termux.md) on the phone uses loopback.

## Report an issue

Include versions, device type, root status, transport, minimum steps and error codes in [GitHub Issues](https://github.com/kingwingfly/MCPify-Your-Android/issues). Use synthetic data. Remove chat names, screens, pairing files and device identifiers. For security issues, read the [private reporting guidance](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/SECURITY.md) first.
