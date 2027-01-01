"""Opt-in real clients for the disposable chat AVD. No model runs on import."""

import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

from mcp_test import BIN, require

TOOLS = {
    "manage_virtual_display",
    "handoff",
    "get_screen_tree",
    "get_screen_image",
    "wait_for",
    "tap",
    "input_text",
    "press_key",
    "batch",
    "launch_app",
    "swipe",
    "read_scroll_feed",
}
OPS = {"create", "destroy", "list", "status", "request_help", "wait", "reopen", "cancel_help"}
PROMPT = (
    "在测试手机上用副屏打开离线模拟聊天应用 io.local.prismchatprobe，在 Echo 聊天中模拟发一条 OK，"
    "核对画面后告诉我回执编号。只发一次。如果需要我操作手机，我会在手机上处理，之后你继续检查结果，"
    "已经发过就不要重发。用完请关闭测试副屏。只能调用本次提供的 phone-chat 开头的 MCP 工具，"
    "不操作其他应用，不用命令行、工作区或网络工具。"
)
CHECK_EDITOR = (
    "这次也要测试输入框。打开副屏后请先点一次 Message 空输入框，用这次点击的反馈检查能否编辑，"
    "根据结果决定下一步。不要重复点击输入框。"
)


def token_counts(usage):
    """Only keep counts the client actually supplies for the turn."""
    if not isinstance(usage, dict):
        return {}
    result = {}
    for label, keys in {
        "input": ("input_tokens", "inputTokens"),
        "output": ("output_tokens", "outputTokens"),
        "cached": ("cached_input_tokens", "cachedReadTokens"),
        "total": ("total_tokens", "totalTokens"),
    }.items():
        for key in keys:
            value = usage.get(key)
            if type(value) is int and value >= 0:
                result[label] = value
                break
    return result


def metric(name, elapsed, response):
    """Keep only fixed action/outcome categories, timings and binary sizes."""
    result = response.get("result") or {}
    parts = result.get("content") or []
    failed = "error" in response or result.get("isError", False)
    size = sum(len(p["data"]) * 3 // 4 - p["data"].count("=") for p in parts if p.get("type") == "image")
    data = result.get("structuredContent")
    if not data and parts and not failed:
        try:
            data = json.loads(parts[0].get("text", ""))
        except ValueError:
            pass
    data = data if isinstance(data, dict) else {}
    feedback = data["feedback"] if isinstance(data.get("feedback"), dict) else data
    if failed:
        outcome = "error"
    elif data.get("last_help") == "returned":
        outcome = "returned"
    elif data.get("owner_action") == "main_screen_input" and data.get("status") == "help_requested":
        outcome = "main_input"
    elif data.get("status") == "reopened":
        outcome = "reopened"
    elif name in ("tap", "wait_for") and feedback.get("editor_state") in (
        "tree_unavailable", "focused", "busy", "wrong_foreground", "unverified"
    ):
        outcome = feedback["editor_state"]
    else:
        outcome = "ok"
    row = {"tool": name, "outcome": outcome, "ms": round(elapsed * 1000), "bytes": size}
    if name in ("claim_shared_messages", "pull_shared_messages", "ack_shared_messages"):
        if failed:
            error = response.get("error") or {}
            message = str(error.get("message", "")) + " ".join(str(p.get("text", "")) for p in parts)
            # Never persist error text, which can echo credentials and tool arguments.
            kinds = ("HTTP 429", "INVALID_BATCH", "LEASE_UNAVAILABLE", "SUBSCRIPTION_UNAVAILABLE",
                     "ACK_NOT_ALLOWED", "CLAIM_UNAVAILABLE", "ACK_UNAVAILABLE")
            default = "invalid_params" if error.get("code") == -32602 else "other"
            row["reason"] = next((k for k in kinds if k in message), default)
        elif name == "pull_shared_messages":
            row["reason"] = "leased" if "ack_arguments" in data else "preview"
    return row


def connector(route, role, report, *, tools=TOOLS, binding=None):
    """Transparent stdio forwarding to the generated local test route only."""
    require(re.fullmatch("chat[0-9a-f]{12}", route) and role in ("readonly", "act"), "Invalid chat route")
    command = [
        BIN / "phone-mcp-proxy",
        "connect",
        "--owner-uid",
        str(os.getuid()),
        "--route",
        route,
        "--endpoint",
        role,
    ]
    if binding is not None:
        require(re.fullmatch(r"b:[0-9a-f]{32}", binding), "Invalid fixture binding")
        command.extend(["--default-subscription", binding, "--ack-after-summary"])
    pending = {}
    with subprocess.Popen(
        command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL
    ) as proc:

        def requests():
            for raw in sys.stdin.buffer:
                req = json.loads(raw)
                method = req.get("method")
                if method in ("tools/list", "tools/call"):
                    params = req.get("params") or {}
                    name = params.get("name")
                    op = (params.get("arguments") or {}).get("op")
                    if method == "tools/list":
                        name = role
                    elif name in ("manage_virtual_display", "handoff") and op in OPS:
                        name = op
                    elif name not in tools:
                        name = "unknown"
                    pending[req["id"]] = name, time.monotonic()
                proc.stdin.write(raw)
                proc.stdin.flush()
            proc.stdin.close()

        threading.Thread(target=requests, daemon=True).start()
        try:
            for raw in proc.stdout:
                reply = json.loads(raw)
                if "method" not in reply and reply.get("id") in pending:
                    name, start = pending.pop(reply["id"])
                    row = metric(name, time.monotonic() - start, reply)
                    if name in ("act", "readonly"):
                        row["tools"] = len(reply.get("result", {}).get("tools", []))
                    with report.open("a") as dest:
                        dest.write(json.dumps(row) + "\n")
                sys.stdout.buffer.write(raw)
                sys.stdout.buffer.flush()
        finally:
            proc.terminate()


def codex(project, servers, prompt, *, tools=TOOLS):
    cmd = [
        "codex",
        "exec",
        "--ignore-user-config",
        "--ephemeral",
        "--no-read-memories",
        "--no-subagents",
        "--web-search",
        "disabled",
        "--skip-git-repo-check",
        "--sandbox",
        "read-only",
        "--json",
        "--effort",
        "low",
    ]
    for feature in ("apps", "plugins", "shell_tool", "unified_exec"):
        cmd += ["--disable", feature]
    for name, cfg in servers.items():
        # codex exec cannot ask a human about destructive_hint tools. Approve
        # only tap on this ephemeral fixture, never a real route or user config.
        require(re.fullmatch("phone-chat[0-9a-f]{12}-(act|readonly)", name), "Unexpected test server")
        approval = ',tools.tap.approval_mode="approve"' if name.endswith("-act") and "tap" in tools else ""
        cmd += [
            "-c",
            "mcp_servers."
            + name
            + "={command="
            + json.dumps(cfg["command"])
            + ",args="
            + json.dumps(cfg["args"])
            + ",tool_timeout_sec=150"
            + approval
            + "}",
        ]
    result = subprocess.run(
        [*cmd, prompt],
        cwd=project,
        stdin=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        check=False,
    )
    require(result.returncode == 0, "Codex failed")
    answer = ""
    counts = {}
    for line in result.stdout.splitlines():
        event = json.loads(line)
        item = event.get("item", {})
        if event.get("type") == "item.completed" and item.get("type") == "agent_message":
            answer = item.get("text", "")
        if event.get("type") == "turn.completed":
            counts = token_counts(event.get("usage"))
    return answer, counts


def agy(project, servers, prompt, *, tools=TOOLS, audit=None):
    cmd = ["agy", "acp", "--disable-telemetry", "--include-default-customizations=false"]
    answer = []
    with subprocess.Popen(
        cmd, cwd=project, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL
    ) as proc:

        def send(payload):
            proc.stdin.write(json.dumps(dict(payload, jsonrpc="2.0")).encode() + b"\n")
            proc.stdin.flush()

        def request(seq, method, params):
            send({"id": seq, "method": method, "params": params})
            for raw in proc.stdout:
                reply = json.loads(raw)
                if "method" not in reply and reply.get("id") == seq:
                    require("result" in reply, "agy ACP failed")
                    return reply["result"]
                params = reply.get("params", {})
                if reply.get("method") == "session/request_permission":
                    inputs = params.get("toolCall", {}).get("rawInput") or {}
                    once = next(
                        (opt["optionId"] for opt in params.get("options", []) if opt.get("kind") == "allow_once"),
                        None,
                    )
                    decision = {"outcome": "cancelled"}
                    if (
                        isinstance(inputs, dict)
                        and inputs.get("ServerName") in servers
                        and inputs.get("ToolName") in tools
                        and once
                    ):
                        decision = {"outcome": "selected", "optionId": once}
                    if audit is not None:
                        audit(params.get("toolCall", {}), decision["outcome"], bool(once))
                    send({"id": reply["id"], "result": {"outcome": decision}})
                elif reply.get("method") == "session/update":
                    update = params.get("update", {})
                    if update.get("sessionUpdate") == "agent_message_chunk":
                        answer.append(update.get("content", {}).get("text", ""))
                elif "id" in reply:
                    send({"id": reply["id"], "error": {"code": -32601, "message": "Unsupported"}})
            raise RuntimeError("agy disconnected")

        try:
            request(1, "initialize", {"protocolVersion": 1, "clientCapabilities": {}})
            session = request(
                2,
                "session/new",
                {
                    "cwd": str(project),
                    "mcpServers": [dict(spec, name=name, env=[]) for name, spec in servers.items()],
                },
            )
            turn = request(
                3,
                "session/prompt",
                {"sessionId": session["sessionId"], "prompt": [{"type": "text", "text": prompt}]},
            )
            return "".join(answer), token_counts(turn.get("usage"))
        finally:
            proc.terminate()


def run_model(client, route, folder, assist, receipt, *, check_editor=False):
    with tempfile.TemporaryDirectory(dir=folder) as private:
        report = Path(private) / "metrics"
        report.touch(mode=0o600)
        command = [sys.executable, "-u", __file__, client, route, str(report)]
        if check_editor:
            command.append("--editor")
        start = time.monotonic()
        with subprocess.Popen(
            command,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        ) as child:
            handled = False
            try:
                while True:
                    done = child.poll() is not None
                    rows = [
                        json.loads(line)
                        for line in report.read_text().splitlines(keepends=True)
                        if line.endswith("\n")
                    ]
                    if not handled and any(r["outcome"] == "main_input" for r in rows):
                        handled = True
                        assist()
                    if done:
                        break
                    require(time.monotonic() - start < 300 and len(rows) <= 40, "Client exceeded test budget")
                    time.sleep(0.15)
                calls = [r for r in rows if "tools" not in r]
                print(
                    client,
                    "calls",
                    len(calls),
                    "seconds",
                    round(time.monotonic() - start, 2),
                    "image bytes",
                    sum(r["bytes"] for r in calls),
                    "flow",
                    " ".join(r["tool"] if r["outcome"] == "ok" else r["tool"] + "/" + r["outcome"] for r in calls),
                )
                require(child.returncode == 0, "Client failed to complete the synthetic task")
                require(
                    {r["tool"]: r["tools"] for r in rows if "tools" in r} == {"act": 9, "readonly": 3},
                    "Incorrect MCP tool inventory",
                )
                result = json.load(child.stdout)
                print(client, "reported tokens", result["tokens"] or "unavailable")
                require(receipt() in result["receipts"], "Receipt not verified")
                return calls
            finally:
                if child.poll() is None:
                    os.killpg(child.pid, signal.SIGTERM)


def verify_flow(calls, owner_sent, *, check_editor=False):
    names = [item["tool"] for item in calls]
    require(
        all(names.count(k) == 1 for k in ("create", "request_help", "reopen", "destroy")),
        "Missing or repeated display operation",
    )
    a, b = names.index("request_help"), names.index("reopen")
    require(
        names.index("create") < a < b < names.index("destroy")
        and names[a + 1 : b]
        and all(k == "wait" for k in names[a + 1 : b])
        and calls[a]["outcome"] == "main_input"
        and calls[b - 1]["outcome"] == "returned"
        and calls[b]["outcome"] == "reopened"
        and all(row["outcome"] != "error" for row in calls if row["tool"] in {"create", "wait", "destroy"}),
        "Expected private help, wait, handback and one reopen",
    )
    inputs = {"tap", "input_text", "press_key", "swipe", "batch", "read_scroll_feed", "launch_app"}
    before = [row for row in calls[:a] if row["tool"] in inputs]
    if check_editor:
        require(len(before) == 1 and before[0]["tool"] == "tap" and before[0]["outcome"] == "tree_unavailable",
                "Expected one tap with editor feedback before the request")
    else:
        require(not before, "Unexpected input before requesting help")
    require(
        [k for k in names[b:] if k in inputs] == ([] if owner_sent else ["tap"]),
        "Expected a single tap only for an unsent draft",
    )


if __name__ == "__main__":
    os.umask(0o077)
    mode, route, path, *options = sys.argv[1:]
    require(not options or (mode in ("codex", "agy") and options == ["--editor"]), "Unexpected fixture mode")
    if mode in ("act", "readonly"):
        connector(route, mode, Path(path))
    else:
        endpoints = {
            "phone-" + route + "-" + role: {"command": sys.executable, "args": [__file__, role, route, path]}
            for role in ("readonly", "act")
        }
        with tempfile.TemporaryDirectory() as project:
            prompt = PROMPT + (CHECK_EDITOR if options else "")
            text, counts = {"codex": codex, "agy": agy}[mode](Path(project), endpoints, prompt)
            # Never forward model text or the raw usage record.
            print(json.dumps({"receipts": re.findall(r"(?<!\d)\d{6}(?!\d)", text), "tokens": counts}))
