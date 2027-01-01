# Your first task

Ask your agent to multiply 7 by 8 in Calculator. You can check the result on the phone. Leave notification capture and LAN access off.

## Choose a setup

New to Prism? [See the diagram and component guide](overview.md). The current phone package targets ARM64. The apps require Android 12 (API 31) or later. After installation, check whether your phone supports virtual displays.

| What you have | Start here |
| --- | --- |
| Rooted phone with boot script support | [Install the root service](root.md) |
| Phone without root | [Install the shell service and pair the phone components](shell.md) |
| Service running, client on the phone | [Termux, PRoot or chroot](termux.md). Use the phone-local identity in step 2 |
| SSH or no graphical desktop | [Pair and start Gateway from the terminal](gateway.md). Resume at step 2 |

The walkthrough below uses a **Linux desktop and USB**. It works with both phone installations. Check that Manager is connected and only one authorized ADB device is attached. Reuse your identity and route if already paired.

## 1 · Pair the computer

On the **Linux desktop**, run `phone-mcp-view --panel` as your regular user to open Gateway. Choose **Add device → ADB pairing**, select the phone and name the identity `workstation`. On the phone open Prism Manager → **Remote → Identities → Requests**. Compare the entire request fingerprint on both screens. Approve **Pair only** if they match.

Once the panel retrieves the grant, name the route `desk`. Select the Linux user that will run the client. Enable both **Readonly and Act**, review and save. [Start the Gateway](gateway.md). A paired identity with no permissions can have zero tools.

## 2 · Allow just Calculator

1. In Manager open **Remote → Identities → App policies → New policy**. Call it “Calculator practice”.
2. Choose **Select apps**, pick Calculator and open **Edit permissions**. Start with View only, then set Launch & reopen, Tap and Destroy display to **Per session**. Leave the other actions denied.
3. Tap Done, return to permissions, review and save. Under `workstation` → **Apps & displays → App policies**, select this policy. Review the effective permissions and confirm.
4. To watch on the phone, allow notifications and bubbles for Prism Display in Android, then enable bubbles in Manager. To watch on Linux, grant this identity **View** under Desktop viewer and enable auto-open in Gateway. Both are optional.

## 3 · Connect your client

Select `desk` → **MCP config** in Gateway. Choose your client and merge the output into the [project configuration](clients.md). Codex uses `.codex/config.toml` and agy uses `.agents/mcp_config.json`. Launch the client from that project, check the startup commands and inspect its MCP tools. Readonly observes the display. Act can press the keys.

> Open Calculator on a virtual display and press 7 × 8 =. Tell me the result. Keep the display open until I confirm.

Check the identity and app on the phone, then allow the session. After verifying **56**, ask the agent to end that Calculator display. If your [phone lacks bubbles](displays.md), check the result in the viewer or client. To close just the desktop window, click ×.

## Next steps

- [Find settings in Manager](manager.md)
- [Understand repeated approvals](permissions.md)
- [Summarize notifications already captured](inbox.md)
- [Troubleshoot missing tools, disconnects and typing](faq.md)
