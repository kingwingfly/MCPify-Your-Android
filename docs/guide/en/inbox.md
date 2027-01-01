# Summarize captured notifications

Prism Capture receives notifications that Android delivers to it. Muted chats, summaries and bundled notifications can leave gaps. The agent can work without opening the chat app. Both installations let you manage sharing in Manager.

## Check one record first

1. Grant notification access to **Prism Capture** in Android settings. Manager uses a separate permission to post approvals.
2. In Manager → Inbox → Capture rules, add a rule for the app. Start with Capture only. Only matching notifications will be collected.
3. Wait for a new notification. Verify the source and conversation under Messages. Existing app history is not imported. Try a non-sensitive conversation first.

## Share read-only access

Under Inbox → Subscriptions, create a [subscription and binding](delivery.md). When adding an identity, select only the chats you want to share. Choose Include history at binding creation if you want retained records. In Remote → Identities → Captured messages, deny Claim & acknowledge for that binding. The Readonly endpoint is sufficient.

> Use captured notifications only. Summarize today's decisions and action items for the project group. State the covered time range and possible gaps. If there are no records, tell me and leave the app closed.

Senders and direct chat titles use pseudonyms. Group names and redacted text remain visible. The text itself may still include names or addresses. Personal notes, shared items and capture rules stay private. Consider where your AI client sends tool results.

## Revoke or clean up

Open a conversation under Messages and tap its title. Check identities with read access and subscriptions using that source.

- **Revoke** stops that identity reading the conversation and keeps records and progress.
- **Remove source** clears grants and progress for this source in that subscription. For the last source the UI offers to delete the entire subscription.
- **Clear history only** deletes records present at the last refresh, including hidden and pending messages. Permissions still apply to future records.

Search, preview and successful agent summaries leave the owner’s unread count unchanged.
