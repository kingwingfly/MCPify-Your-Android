# Decide who can do what

Open **Remote → Identities** in Manager on your phone. Pair only starts with no app, viewer or message access. A route name such as `desk` belongs to the computer. The phone recognizes the paired identity. Clients sharing it use the same app policies and display pool. Temporary approvals are scoped to the connection and session. Pair separately for independent revocation.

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

Apps outside the linked policies are blocked by default. Several policies can apply to an identity if their packages do not overlap. Edits affect everyone using a policy. To change just one identity, copy the policy for that identity first. Unlink all references before deleting it. Use By app to see who has access. Review existing command-line grants first, since linking a policy replaces the previous scope.

## Let a client ask for an extra app

Suppose an agent normally uses only Calculator, and you want it to check Clock today. Open the identity’s **Apps & displays → App policies**, turn on **Allow requests for unlisted apps**, review the change and save. The switch applies only to this identity. Pausing app access also pauses requests.

1. Ask the agent to open Clock. It requests the exact package and the actions it needs. The request itself leaves the app closed.
2. Check the identity, package and actions on your phone. For ordinary requests, choose **Allow 10 min** in the notification. Choose **Review** to read the client’s explanation, remove actions or change the duration. Requests for typing, key presses or submission require review in Manager.
3. The approved Act session can now launch and see Clock. Include **Destroy display** if you want it to clean up. Access ends on expiry, disconnect or revocation. You can close a remaining display on the phone.

The Readonly endpoint, desktop viewer and other clients cannot reuse this approval. Listed apps keep their existing restrictions. Protected apps such as banking apps and password managers remain blocked. For ongoing access, edit the app policy separately.

## Why Automatic can still ask

Deny blocks the action. Each time grants one request. Per session lets you select a duration on the phone, from the default ten minutes up to disconnection. Automatic skips prompts for eligible ordinary actions. Secure windows, owner takeover and recognized sensitive actions still have separate checks.

Some games and chat screens expose pixels alone. Even with automatic Tap, **Unidentified tap** defaults to asking each time. For one app, try Per session and verify the location. Approval applies to the current session, app and display. Layout changes or takeover require a new check. A blind tap could send a message or buy something. Be cautious with automatic approval. Long presses, double taps and short drags that may trigger clicks have additional checks.

## Review and revoke

Expand a pending request to see the reason and preview the tap location. A changed preview can invalidate approval. Observe the screen again first. Act connections and desktop control request separate access. End one connection in Live access. For lasting changes, pause app access, revoke message grants or revoke the pairing. [Refresh your client](faq.md) afterward.
