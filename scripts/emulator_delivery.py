"""Two independent Gateways processing a shared queue on the disposable Android guest."""

import json
import secrets
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from copy import copy
from itertools import count

from mcp_test import call, require

CLAIM = "claim_shared_messages"
ACK = "ack_shared_messages"
PULL = "pull_shared_messages"
LIST = "list_message_subscriptions"
TOOLS = {"act": {CLAIM, ACK}, "readonly": {LIST, PULL, "read_shared_messages", "list_shared_conversations"}}


class Member:
    def __init__(self, chat, stack, name, daemon):
        self.chat = copy(chat)
        self.chat.route = "chat" + secrets.token_hex(6)
        self.chat.home = chat.home / name
        self.chat.home.mkdir(mode=0o700)
        self.stack = stack
        self.seq = count(3)
        self.name = name
        chat.enroll(daemon, name, self.chat.home / "chat")

    def connect(self):
        self.act = self.chat.connect(self.stack, "act", TOOLS["act"])
        self.reader = self.chat.connect(self.stack, "readonly", TOOLS["readonly"])
        self.binding = self.state()["binding_id"]

    def tool(self, name, *, denied=None, **args):
        proc = self.act if name in TOOLS["act"] else self.reader
        result = call(proc, "tools/call", {"name": name, "arguments": args}, next(self.seq))
        message = result.get("error", {}).get("message", "")
        require("HTTP 429" not in message, "Act rate limit reached")
        if denied:
            require(denied in message, "Missing expected rejection " + denied)
            return
        require("result" in result and not result["result"].get("isError"), name + " failed")
        return json.loads(result["result"]["content"][0]["text"])

    def state(self):
        rows = self.tool(LIST)["subscriptions"]
        require(
            len(rows) == 1 and rows[0]["can_claim"] and rows[0]["subscription"] == "daily", "Wrong membership"
        )
        return rows[0]

    def claim(self):
        return self.tool(CLAIM, subscription=self.binding, limit=1)

    def collect(self, expected, held=None):
        held = held or self.claim()
        require(held["status"] == "claimed" and held["binding_id"] == self.binding, "Not claimed")
        args = {"subscription": self.binding, "lease": held["lease"]}
        require(held["pull_arguments"] == args, "Wrong leased pull template")
        page = self.tool(PULL, **held["pull_arguments"])
        require(len(page["messages"]) == 1 and expected in json.dumps(page["messages"]), "Wrong delivery")
        require(page["receipt"] and page["binding_id"] == self.binding, "No receipt")
        require(page["ack_arguments"] == dict(args, conversation_id=page["conversation_id"], receipt=page["receipt"]),
                "Wrong acknowledgement template")
        return page["ack_arguments"]

    def finish(self, delivery):
        reply = self.tool(ACK, **delivery)
        require(reply["acknowledged"] and not reply["already_acknowledged"], "Missed commit")


def pending(n, *members):
    require(all(m.state()["pending"] == n for m in members), "Incorrect shared progress")


def race(a, b):
    gate = threading.Barrier(2, timeout=10)

    def claim(who):
        gate.wait()
        return who.claim()

    with ThreadPoolExecutor(max_workers=2) as pool:
        answers = list(pool.map(claim, [a, b]))
    statuses = [r["status"] for r in answers]
    require(sorted(statuses) == ["busy", "claimed"], "Expected one winner and one busy response")
    index = statuses.index("claimed")
    winner, other = (a, b) if index == 0 else (b, a)
    args = winner.collect("First delivery", answers[index])
    other.tool(PULL, denied="SUBSCRIPTION_UNAVAILABLE", subscription=other.binding, lease=args["lease"])
    other.tool(ACK, denied="ACK_UNAVAILABLE", **dict(args, subscription=other.binding))
    pending(6, a, b)
    winner.finish(args)
    duplicate = winner.tool(ACK, **args)
    require(duplicate["already_acknowledged"], "Duplicate acknowledgement changed progress")
    pending(5, a, b)
    print(
        "PASS  Two simultaneous claims, one winner. Cross-identity lease rejected, duplicate commit harmless"
    )


def exercise(chat, stack, client):
    daemon = chat.install_service(with_chat=False)
    a, b = [Member(chat, stack, "queue-" + suffix, daemon) for suffix in ("a", "b")]
    seed = chat.root(
        f"cd {chat.base} && ./bin/chat --ignored --exact storage::shared::subscriptions::tests::seed_delivery_guest"
    )
    require(b"1 passed" in seed, "Missing guest fixture")
    port = chat.serve_phone(stack)
    for member in (a, b):
        member.chat.gateway(stack, port)
        member.connect()
    require(a.binding != b.binding, "Identities must have independently scoped IDs")
    pending(6, a, b)
    preview = a.tool(PULL, subscription=a.binding, limit=1)
    require(not preview.get("receipt") and "ack_arguments" not in preview and len(preview["messages"]) == 1,
            "Preview supplied a receipt")
    pending(6, a, b)
    race(a, b)

    old = a.collect("After disconnect")
    a.act.terminate()
    a.act.wait(timeout=5)
    replacement = b.collect("After disconnect")
    # The normal Act budget includes initialize, notifications and the SSE
    # stream. Replenish it without changing policy or retrying a write.
    time.sleep(10.5)
    a.act = a.chat.connect(stack, "act", TOOLS["act"])
    a.tool(ACK, denied="ACK_UNAVAILABLE", **old)
    pending(5, b)
    b.finish(replacement)
    pending(4, a, b)
    print(
        "PASS  Act client exit released unconfirmed work. Original reader survived, replacement Act refused old receipt"
    )

    old = b.collect("After restart")
    # Kill only the test binary belonging to this verified ephemeral guest.
    chat.root(
        f'cd {chat.base} && pid=$(cat test.pid) && test "$(readlink /proc/$pid/exe)" = "{chat.base}/bin/chat" '
        '&& kill -9 "$pid" && rm -f test.log'
    )
    chat.serve_phone(stack, forward=False)
    pending(4, a, b)
    b.tool(ACK, denied="ACK_UNAVAILABLE", **old)
    a.finish(a.collect("After restart"))
    pending(3, a, b)
    print("PASS  Daemon crash preserved commits, fenced the lease and reconnected both original MCP clients")

    old = a.collect("After revocation")
    chat.root(daemon + "authority revoke --name " + a.name)
    try:
        a.tool(ACK, denied="HTTP 403", **old)
    except (BrokenPipeError, RuntimeError) as error:
        if not isinstance(error, BrokenPipeError) and str(error) != "stdio proxy exited":
            raise
    pending(3, b)
    b.finish(b.collect("After revocation"))
    pending(2, b)
    print("PASS  Revocation while holding a lease kept the other identity live and the message available")
    if client:
        from delivery_client import summarize

        time.sleep(10.5)
        try:
            summarize(client, b.chat.route, b.binding, chat.home)
        finally:
            left = b.state()["pending"]
            print("Remaining deliveries observed independently", left)
        require(left == 0, "Model left unconfirmed messages")
        require(b.claim()["status"] == "empty", "Model left work unconfirmed")
        print("PASS  The observer sees no pending work after the model's summary")
