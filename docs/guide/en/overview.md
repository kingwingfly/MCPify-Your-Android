# How a request reaches your phone

Suppose you ask Codex to multiply 7 by 8. Follow the left path if Codex runs on Linux, or the right path if it runs inside Termux on the phone. **You only need one path.**

![Linux clients reach Android through Gateway over ADB or LAN. Termux clients connect to the same phone service through a local proxy.](../../../artwork/connections.svg)

## What happens when you open Calculator

1. **The client asks to open an app.** On Linux, Codex starts a small connector that reaches Gateway over a local Unix socket. Gateway offers MCP tools to Codex and connects to Android with a paired identity. In Termux, Codex or agy starts a local proxy that connects to `127.0.0.1:8765`.
2. **The phone checks access.** The phone service, `phone-mcpd`, checks the identity, app, action and current window. If launching Calculator requires session approval, the request waits.
3. **You decide on the phone.** Manager posts a notification. When you tap Allow, the service checks again that the request is current, the phone is unlocked and the policy still permits the action. A refusal or timeout leaves the app closed.
4. **Calculator runs on a virtual display.** The service uses an Android helper installed alongside it to operate on that display. Watch the result in a phone bubble or the Linux viewer. Take over privately for a step such as entering a password.

Both paths use mutually authenticated, encrypted connections (mTLS). USB, wireless debugging, LAN and phone loopback carry the same requests. Session approvals end when the connection closes.

## What gets installed

| Phone component | What it does |
| --- | --- |
| **Phone service** `phone-mcpd` | Stores signing keys, permissions, the inbox and delivery progress. Checks every operation. |
| **Prism Manager** | The app you open to pair devices, manage policies and subscriptions, and review requests. It also supplies the notification buttons. |
| **Prism Display** | Shows bubbles and picture-in-picture where supported, and relays your touches. |
| **Prism Capture** | Receives Android notifications and shares with your permission. The service filters and stores them. Agents can only read conversations you share separately. |

On Linux, `phone-mcp-ctl` installs and pairs the phone. Run `phone-mcp-proxy` as a persistent Gateway or on demand. The panel and viewer are both part of `phone-mcp-view`. Closing either window can leave the phone task running.

## What changes with root

| | [Root](root.md) | [Without root](shell.md) |
| --- | --- | --- |
| Starting the service | Install with `su`. A `service.d` script runs at boot. | Use ADB or Shizuku to run as Android shell. |
| After a reboot | The service normally starts automatically. | Start the service again. Existing pairings normally survive. |
| Verifying components | Check app signatures and process identities reported by Android. | Verify Manager during deployment, pair three components individually and verify Manager again on each connection. |
| Test coverage | Main workflows tested on ARM64 hardware. | Main workflows tested on an Android 16 emulator. ARM64 phone and vendor behavior still need testing. |

Both modes let you set policies, approve requests, hand back displays, share notifications and enable LAN access in a verified Manager. **Without root, you must trust every tool with full Android shell access.** These tools may access the same service files. Authorize only trusted debugging computers and review which apps have Shizuku access.

## Pick a first task

- To control apps, [try Calculator](start.md). If bubbles are unavailable, [use MCP alone or the Linux viewer](displays.md).
- To summarize messages, [share captured notifications](inbox.md). You can leave app control off.
- To work without a computer, install the phone service and [set up Termux](termux.md).
