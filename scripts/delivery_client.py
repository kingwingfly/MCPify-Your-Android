"""Opt-in model test. Run one prompt on only the ephemeral guest's message route."""

import json
import os
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

from chat_client import agy, codex, connector
from emulator_delivery import ACK, CLAIM, LIST, PULL, TOOLS
from mcp_test import require

PROMPT = (
    "帮我总结一下默认订阅里我错过的消息。总结成功后确认处理进度。"
    "只用本次 phone-chat 开头的 MCP 工具，不用终端、文件或网络。"
)
# A client can inspect both directories before choosing a binding. Let it
# use the complete *synthetic* route so a history fallback is observable,
# then independently check whether it actually consumed a claimed batch.
ALLOWED = TOOLS["readonly"] | TOOLS["act"]
DIRECTORIES = {LIST, "list_shared_conversations"}


def permission_summary(call, outcome, once, servers):
    # Never print arbitrary ACP titles, server names, arguments, or IDs.
    inputs = call.get("rawInput")
    inputs = inputs if isinstance(inputs, dict) else {}
    tool = inputs.get("ToolName")
    title = str(call.get("title", "")).lower()
    named = next((name for name in ALLOWED if name in title), None)
    kinds = {"execute", "read", "edit", "delete", "move", "search", "think", "fetch", "switch_mode"}
    kind = call.get("kind")
    return {
        "tool": tool if tool in ALLOWED else "other",
        "title_match": named,
        "fixture_server": inputs.get("ServerName") in servers,
        "kind": kind if kind in kinds else "other",
        "once": once,
        "outcome": outcome,
    }


def summarize(client, route, binding, home):
    with tempfile.TemporaryDirectory(dir=home) as private:
        log = Path(private) / "metrics"
        log.touch(mode=0o600)
        with subprocess.Popen(
            [sys.executable, __file__, client, route, binding, str(log)],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        ) as proc:
            try:
                output, _ = proc.communicate(timeout=200)
            finally:
                if proc.poll() is None:
                    os.killpg(proc.pid, signal.SIGTERM)
        rows = [json.loads(line) for line in log.read_text().splitlines()]
        calls = [r for r in rows if "tools" not in r]
        print(client, "flow", " ".join(
            "/".join(r[k] for k in ("tool", "outcome", "reason") if k in r) for r in calls
        ))
        require(proc.returncode == 0, "Isolated model session failed")
        result = json.loads(output)
        if result["requests"]:
            print(client, "one-time permissions", result["requests"])
        if result["facts"] < 2:
            print(client, "diagnostic terms in response", result["categories"])
        print(client, "facts", result["facts"], "of 2, reported tokens", result["tokens"] or "unavailable")
        require(
            {r["tool"]: r["tools"] for r in rows if "tools" in r}
            == {role: len(tools) for role, tools in TOOLS.items()},
            "Incorrect delivery tool inventory",
        )
        require(all(r["outcome"] == "ok" for r in calls), "Model had a tool error")
        require(
            [r["tool"] for r in calls if r["tool"] not in DIRECTORIES] == [CLAIM, PULL, ACK],
            "Expected a single claim, pull and confirmation with no fallback",
        )
        require(result["facts"] == 2, "Summary did not reflect both synthetic updates")


if __name__ == "__main__":
    os.umask(0o077)
    mode, route, binding, log = sys.argv[1:]
    if mode in TOOLS:
        connector(route, mode, Path(log), tools=TOOLS[mode], binding=binding)
    else:
        endpoints = {
            "phone-" + route + "-" + role: {
                "command": sys.executable,
                "args": [__file__, role, route, binding, log],
            }
            for role in TOOLS
        }
        with tempfile.TemporaryDirectory() as project:
            requests = []
            def audit(call, outcome, once):
                requests.append(permission_summary(call, outcome, once, endpoints))

            options = {"audit": audit} if mode == "agy" else {}
            text, counts = {"codex": codex, "agy": agy}[mode](
                Path(project), endpoints, PROMPT, tools=ALLOWED, **options
            )
            # Classify the simulation in memory. Never forward model text or raw usage.
            facts = int("青松" in text) + int(
                "天线" in text and any(d in text for d in ("周五", "星期五", "礼拜五"))
            )
            markers = {
                "permission": ("权限", "授权", "拒绝", "允许"),
                "missing": ("找不到", "不存在", "无法找到", "不匹配", "没有找到"),
                "busy": ("占用", "处理中", "busy"),
                "no_work": ("无待处理", "没有新", "没有待处理", "暂无新"),
                "default": ("默认", "default"),
                "claim": ("领取", "claim"),
            }
            categories = [kind for kind, terms in markers.items() if any(t in text for t in terms)]
            print(
                json.dumps({"requests": requests, "facts": facts, "categories": categories, "tokens": counts})
            )
