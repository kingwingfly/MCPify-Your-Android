# Decide who can do what

Open **Remote → Identities** in Manager on your phone. Pair only starts with no app, viewer or message access. A route name such as `desk` belongs to the computer. The phone recognizes the paired identity. Clients sharing it have the same scope and displays. Pair separately for independent revocation.

**Who approves requests?** The phone service holds each pending request. Manager presents a notification and returns your choice to the service for validation. You can act on the notification while the Manager screen is closed. Pairing establishes an identity. The rules below determine which actions need further approval. Your MCP client may also ask before calling tools.

## Create an app policy

Under App policies, create a policy, select apps, check their package names and choose Edit permissions. You can select multiple apps. Unchanged fields keep each app’s settings. Tap Done, return to permissions, review and save. Open the identity and link the policy under Apps & displays → App policies. Check the effective access before confirming.

| Goal | Check these permissions |
| --- | --- |
| Launch and clean up | Launch & reopen and Destroy display |
| Press buttons or scroll | Tap and Swipe & drag. Dragging requires both |
| Type and submit | Input and submit. The stricter rule applies |
| Watch or control on Linux | Grant Desktop viewer separately. App rules still apply to control |
| Read captured messages | Join a [binding](delivery.md) separately. No app control required |

An app outside the linked policies stays unavailable. Several policies can apply to an identity if their packages do not overlap. Edits affect everyone using a policy. To change just one identity, copy the policy for that identity first. Unlink all references before deleting it. Use By app to see who has access. Review existing command-line grants first, since linking a policy replaces the previous scope.

## Why Automatic can still ask

Deny blocks the action. Each time grants one request. Per session lets you select a duration on the phone, from the default ten minutes up to disconnection. Automatic skips prompts for eligible ordinary actions. Secure windows, owner takeover and recognized sensitive actions still have separate checks.

Some games and chat screens expose pixels alone. Even with automatic Tap, **Unidentified tap** defaults to asking each time. For one app, try Per session and verify the location. Approval applies to the current session, app and display. Layout changes or takeover require a new check. A blind tap could send a message or buy something. Be cautious with automatic approval. Long presses, double taps and short drags that may trigger clicks have additional checks.

## Review and revoke

Expand a pending request to see the reason and preview the tap location. A changed preview can invalidate approval. Observe the screen again first. Act connections and desktop control request separate access. End one connection in Live access. For lasting changes, pause app access, revoke message grants or revoke the pairing. [Refresh your client](faq.md) afterward.
