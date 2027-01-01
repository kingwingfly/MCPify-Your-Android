# Share progress across agents

Suppose the desktop agent writes the morning digest and an agent on the phone writes the lunchtime update. You want lunch to start where the morning digest finished.

| Object | Example | What it controls |
| --- | --- | --- |
| Subscription | Work chats | A list of captured conversations |
| Binding | `daily` | How far processing has been acknowledged for each conversation |
| Member | A paired identity on each device | Which conversations it can read and whether it can claim and acknowledge |

## Take turns

1. In root Manager → Inbox → Subscriptions → ＋, create “Work chats”. Select existing conversations and save.
2. Create a binding called `daily` under it. The default is From now. Include history adds retained records to the backlog. It has no members yet.
3. Use Add identity twice under the **same** `daily`. Choose the readable conversations for each device. Allow Claim & acknowledge for both, initially Per session. Members get authorized records still pending at the time they join and subsequent arrivals.
4. [Export client settings](clients.md) for both clients, select the same default binding and enable acknowledgment after a successful summary. Alternatively, ask directly.

> Claim new messages in daily. Stop if another member is working on them. Summarize by conversation and mention gaps. Acknowledge this batch only after completing the summary.

Claims last three minutes. If you disconnect, time out or exit before acknowledgment, the work may be assigned again. Only successful acknowledgment advances progress. Ordinary reads can repeat. Gateway does not schedule agents.

## Work independently

Create another binding under the same subscription for separate progress. To start at an existing position choose **⋯ → Copy binding**. The copy starts at the acknowledged position. Pending work stays pending. Add members to the copy separately. Progress is independent from then on.

## Check the scope of changes

- Joining an existing binding only requires choosing readable conversations. Adding a source to a subscription does not automatically authorize it.
- By identity shows each member’s access. By subscription shows shared backlog. Pausing one member leaves the rest active. Progress survives the last member leaving.
- Skip backlog moves the entire group to the latest position when the decision takes effect, including messages received during confirmation.
- Deleting a binding removes its progress and members. Deleting a subscription removes all its bindings. Both leave [inbox records](inbox.md) subject to the phone’s retention settings.
