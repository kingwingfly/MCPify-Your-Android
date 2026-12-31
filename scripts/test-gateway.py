#!/usr/bin/env python3
"""Two private loopback daemons, concurrent MCP clients and simulated link loss. No ADB."""
import argparse
import hashlib
import json
import os
import secrets
import select
import socket
import subprocess
import tempfile
import time
import tomllib
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path

from mcp_test import BIN, INIT, ROOT, Relay, call, panel, process, require

DAEMON = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "debug/phone-mcpd"
TEST_THREAD = "r_" + "23" * 16


def run(*args, data=None, expect=True):
    result = subprocess.run(args, input=data, capture_output=True, timeout=15, check=False)
    require((result.returncode == 0) == expect, f"unexpected {Path(args[0]).name} result")
    return result.stdout


def prepare(root, name, agents, binaries):
    home = root / name
    daemon = [DAEMON, "--mode", "shell", "--data-dir", home]
    run(*daemon, "authority", "init")
    with socket.socket() as reserve:
        reserve.bind(("127.0.0.1", 0))
        port = reserve.getsockname()[1]
        (home / "config.toml").write_text(f'listen_addr = "127.0.0.1:{port}"\n')
        for agent in agents:
            profile = root / agent
            pki = profile / "pki"
            ctl = [binaries / "phone-mcp-ctl", "--pki-dir", pki, "agent"]
            run(*ctl, "request", "--name", agent)
            request = (pki / "request.json").read_bytes()
            grant = run(*daemon, "authority", "approve", "--name", agent, "--sha384",
                        hashlib.sha384(request).hexdigest(), data=request)
            bundle = profile / "grant.json"
            bundle.write_bytes(grant)
            run(*ctl, "install", "--grant", bundle, "--sha384", hashlib.sha384(grant).hexdigest())
    return daemon, port


def start(stack, phone):
    args, port = phone
    proc = stack.enter_context(process(*args, "serve"))
    for _ in range(80):
        require(proc.poll() is None, "loopback daemon exited")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return proc
        except OSError:
            time.sleep(.05)
    raise RuntimeError("loopback daemon startup timed out")


def check_limits(uid, name, sibling):
    """Limit one connection and one route without disrupting a different phone."""
    address = f"\0io.local.phonemcp.v2.{uid}.{uid}.{name}-observer.readonly"

    def connect():
        peer = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        peer.settimeout(4)
        peer.connect(address)
        return peer

    with connect() as oversized:
        # Without even a newline, a single sender must be bounded.
        oversized.sendall(b"x" * (4 * 1024 * 1024 + 1))
        require(not oversized.recv(1), "oversized request retained a session")
    with ExitStack() as held:
        # One initialized observer already holds the first of eight slots.
        for _ in range(7):
            held.enter_context(connect())
        with connect() as excess:
            require(not excess.recv(1), "per-route connection limit missing")
        require("result" in call(sibling, "tools/list", {}, 30), "busy route blocked another phone")
    print("Oversized input, per-route connection limit and sibling availability passed")


def check_link_loss(root, binaries):
    """Drop a reply on an existing TLS stream, leaving the phone and connector up."""
    phone = prepare(root, "link", ["wire"], binaries)
    proxy = binaries / "phone-mcp-proxy"
    route = "wire-" + secrets.token_hex(5)
    cfg = root / "link.toml"
    cfg.touch(mode=0o600)
    cfg.write_text(f'[[route]]\nname="{route}"\nprofile="wire/proxy.toml"\naccess="act"\ntransport="direct"\n')
    with ExitStack() as stack:
        start(stack, phone)
        relay = Relay(stack, ("127.0.0.1", 0), phone[1])
        profile = root / "wire/proxy.toml"
        profile.write_text(profile.read_text().replace(f"127.0.0.1:{phone[1]}",
                                                       f"127.0.0.1:{relay.server_address[1]}"))
        server = stack.enter_context(process(proxy, "gateway", "--headless", "--config", cfg))
        for _ in range(100):
            if (root / "wire/desktop-client.uid").exists():
                break
            require(server.poll() is None, "link test Gateway exited")
            time.sleep(.04)
        for role in ("readonly", "act"):
            with process(proxy, "connect", "--route", route, "--endpoint", role) as conn:
                require("result" in call(conn, "initialize", INIT, 1), "link setup failed")
                call(conn, "notifications/initialized", {})
                expected = call(conn, "tools/list", {}, 2).get("result")
                require(expected and expected["tools"], "missing initial catalog")
                relay.drop_reply.set()
                response = call(conn, "tools/list", {}, 3)
                require(not relay.drop_reply.is_set(), "link fault did not fire")
                require(response.get("result") == expected, f"{role} catalog lost with the transport")
                # Readonly detail never opens a new stream. The Act detail
                # reads only its exact existing transport and session.
                rows = panel(cfg, "clients", route, client_uid=os.geteuid())
                link = rows[-1]["link"]
                require(link["path"] == "tunnel" and link["phase"] == "online"
                        and link["last_issue"] in ("closed", "interrupted")
                        and link["setup_ms"], "reconnect diagnostics not scoped to this socket")
                if role == "act":
                    relay.drop_reply.set()
                    args = {"name": "manage_virtual_display", "arguments": {"action": "list"}}
                    lost = call(conn, "tools/call", args, 4)
                    data = lost.get("error", {}).get("data", {})
                    require(not relay.drop_reply.is_set() and data.get("uncertain") is True
                            and data.get("auto_retry") is False, "ambiguous action was retried or misreported")
                    require(call(conn, "tools/list", {}, 5).get("result") == expected,
                            "connector lost after interrupted action")
        print("Interrupted discovery recovered on both roles. Lost Act result stayed uncertain.")

        def probe_after_change():
            panel(cfg, "refresh", route)
            for _ in range(120):
                row, = panel(cfg)["routes"]
                if not row["checking"]:
                    return row
                time.sleep(.05)
            raise RuntimeError("The status probe did not finish")

        require("Online" in probe_after_change()["connection"], "new session not online")
        leaves = tomllib.loads((root / "link/pki/allowed_clients.toml").read_text())["clients"]
        pin, = [r["sha384"] for r in leaves if r["label"] == "wire" and r["role"] == "act"]
        run(*phone[0], "authority", "decide", "--action", "revoke", "--name", "wire", "--sha384", pin)
        row = probe_after_change()
        require(row["connection"] == "Offline" and row.get("issue") in {"Handshake", "Session"}
                and not row.get("adb_link") and not row["using_lan"],
                "revoked pairing retained a live route or was misreported as a missing phone")
        print("Revocation cleared the link and reported an authentication or session failure")


def test(root, binaries=BIN):
    uid = os.geteuid()
    require(uid != 0, "run as a non-root desktop account")
    name = "test-" + secrets.token_hex(5)
    proxy = binaries / "phone-mcp-proxy"
    one = prepare(root, "one", ["alpha", "observer"], binaries)
    two = prepare(root, "two", ["beta", "other"], binaries)
    cfg = root / "gateway.toml"
    cfg.touch(mode=0o600)
    uid2 = uid + 1
    routes = "".join(f'''[[route]]
name = "{name}-{agent}"
profile = "{agent}/proxy.toml"
client_uid = {uid2 if agent == "other" else uid}
transport = "direct"
''' + ('access = "act"\n' if agent == "alpha" else '')
        for agent in ("alpha", "observer", "beta", "other"))
    cfg.write_text(routes)
    gateway = [proxy, "gateway", "--config", cfg]
    run(*gateway, "--check")
    exports = json.loads(run(*gateway, "--print-for", str(uid)))["mcpServers"]
    require(len(exports) == 4 and not any("other" in key for key in exports), "wrong config scope")
    selection = [*gateway, "--print-for", str(uid), "--route"]
    chosen = json.loads(run(*selection, name + "-alpha", "--default-subscription", "b:" + "1"*32,
                            "--ack-after-summary"))["mcpServers"]
    require(set(chosen) == {f"phone-{name}-alpha-{role}" for role in ("act", "readonly")},
            "preferences crossed routes")
    run(*selection, name + "-other", "--default-subscription", "b:" + "1"*32, expect=False)
    require("proxy.toml" not in json.dumps(exports) and "serial" not in json.dumps(exports),
            "owner-only details leaked")
    require(not list(root.glob("*/desktop-client.uid")), "check published a binding")
    for bad in [routes.replace("beta/proxy.toml", "alpha/proxy.toml"),
                routes.replace(name + "-other", name + "-beta"),
                routes.replace('"direct"', '"public"'),
                routes.replace("transport =", "unused =")]:
        cfg.write_text(bad)
        run(*gateway, "--check", expect=False)
    cfg.write_text(routes)
    print("Offline profile validation, duplicate identities and per-UID exports passed")
    with ExitStack() as stack:
        main = start(stack, one)
        service = stack.enter_context(process(*gateway))
        for _ in range(100):
            require(service.poll() is None, "Gateway exited during startup")
            if (root / "other/desktop-client.uid").exists():
                break
            time.sleep(.03)
        else:
            raise RuntimeError("Gateway not ready")
        run(*gateway, "--headless", expect=False)
        run(proxy, "connect", "--route", name + "-observer", "--endpoint", "act", expect=False)
        # Deliberately bypass the connector to exercise server-side SO_PEERCRED.
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as rogue:
            rogue.settimeout(3)
            rogue.connect(f"\0io.local.phonemcp.v2.{uid}.{uid2}.{name}-other.readonly")
            require(not rogue.recv(1), "different kernel UID was accepted")

        def client(route, role="readonly"):
            spec = exports[f"phone-{name}-{route}-{role}"]
            conn = stack.enter_context(process(spec["command"], *spec["args"]))
            probe = {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                               "io.modelcontextprotocol/clientInfo": INIT["clientInfo"],
                               "io.modelcontextprotocol/clientCapabilities": {}}}
            response = call(conn, "server/discover", probe, 0)
            require(response["error"]["code"] == -32601, "client could not negotiate session mode")
            require("result" in call(conn, "initialize", INIT, 1), "initialize failed")
            call(conn, "notifications/initialized", {})
            require("result" in call(conn, "tools/list", {}, 2), "discovery failed")
            return conn

        alpha = client("alpha")
        act = client("alpha", "act")
        observer = client("observer")
        # The other phone was absent when the Gateway started.
        start(stack, two)
        beta = client("beta")
        alpha_name = name + "-alpha"
        for _ in range(100):
            state = panel(cfg)
            a = next(r for r in state["routes"] if r["name"] == alpha_name)
            if "Online" in a["connection"]:
                break
            time.sleep(.05)
        else:
            raise RuntimeError("panel could not read scoped phone status")
        require((a["readers"], a["controllers"]) == (1, 1), "wrong session counts")
        require(a["connection"]["Online"].get("identity") == "alpha" and a["name"] != "alpha",
                "panel confused the local route alias with the paired identity")
        scope = a["connection"]["Online"]
        require(scope["app_scope"] == "global" and scope["chat_grants"] is None
                and not scope["shared_conversations"], "shell pairing advertised phone-only chat access")
        require(not any(term in json.dumps(state) for term in ["pki/", "token", "proxy.toml", "session_id",
                                                                "127.0.0.1", "sha384", "request.json"]), "unsafe panel data")
        require(panel(cfg, "open_viewer", name + "-observer")["outcome"] == "ReadOnly", "readonly viewer allowed")
        require(panel(cfg, "pause", "unknown")["outcome"] == "UnknownRoute", "unknown route accepted")
        require(a["can_set_auto_preview"] and not any(r["auto_preview"] for r in state["routes"]),
                "automatic preview was enabled by default")
        require(panel(cfg, "set_auto_preview", name + "-observer", enabled=True)["outcome"] == "ReadOnly",
                "readonly route enabled automatic preview")
        updated = panel(cfg, "set_auto_preview", alpha_name, enabled=True)
        require(updated["outcome"] == "Ok" and [r["name"] for r in updated["routes"] if r["auto_preview"]] == [alpha_name],
                "live automatic preview change crossed routes")
        require(cfg.stat().st_mode & 0o777 == 0o600 and tomllib.loads(cfg.read_text())["route"][0]["auto_preview"],
                "route preference was not privately persisted")
        require("result" in call(act, "tools/list", {}, 100), "toggle disconnected the Act client")
        check_limits(uid, name, beta)
        require("error" in call(alpha, "resources/read", {"uri": "phone://clipboard"}, 3),
                "delegated client got owner resources")
        require("result" in call(act, "tools/list", {}, 3), "Act discovery interrupted")
        print("Concurrent roles, rejected foreign UID and cold second phone passed")
        main.terminate()
        main.wait(timeout=6)
        require("error" in call(alpha, "tools/list", {}, 4), "stopped phone still reachable")
        require("result" in call(beta, "tools/list", {}, 4), "phone failure crossed routes")
        failed = panel(cfg, "clients", alpha_name, client_uid=uid)
        require(any(s["role"] == "readonly" and s["link"]["path"] is None and
                    s["link"]["last_issue"] for s in failed), "stale link after daemon stopped")
        start(stack, one)
        # The connector, Gateway and original MCP session remain in place.
        for tag, client_proc in [("primary", alpha), ("observer", observer), ("act", act)]:
            result = call(client_proc, "tools/list", {}, 5)
            code = result.get("error", {}).get("code")
            require("result" in result, f"{tag} MCP session not recovered (RPC code {code})")
        observer.stdin.close()
        require(observer.wait(timeout=5) == 0, "EOF stranded the connector")
        require("result" in call(beta, "tools/list", {}, 6), "sibling was closed")
        require(panel(cfg, "disconnect", alpha_name)["outcome"] == "Ok", "disconnect failed")
        require(alpha.wait(timeout=5) == 0 and act.wait(timeout=5) == 0, "active endpoints not disconnected")
        alpha = client("alpha")
        require(panel(cfg, "pause", alpha_name)["outcome"] == "Ok", "pause failed")
        require(alpha.wait(timeout=5) == 0, "paused client connected")
        require("result" in call(beta, "tools/list", {}, 7), "pause crossed routes")
        require((root / "alpha/desktop-paused").exists(), "pause not persisted")
        require(panel(cfg, "resume", alpha_name)["outcome"] == "Ok", "resume failed")
        alpha = client("alpha")
        require(panel(cfg, "pause_all")["outcome"] == "Ok", "emergency stop failed")
        require(all(r["paused"] for r in panel(cfg)["routes"]), "missed an active route")
        print("Owner panel, scoped phone status, disconnect, resume and emergency stop passed")
        service.terminate()
        require(service.wait(timeout=5) == 0, "Gateway shutdown failed")
        for conn in (alpha, beta, act):
            require(conn.wait(timeout=5) == 0, "connector survived Gateway shutdown")
        print("Loss isolation, restart recovery, individual EOF and clean shutdown passed")
        service = stack.enter_context(process(*gateway))
        for _ in range(100):
            require(service.poll() is None, "Gateway restart failed")
            try:
                routes_after_restart = panel(cfg)["routes"]
                break
            except ConnectionRefusedError:
                time.sleep(.03)
        else:
            raise RuntimeError("restarted panel unavailable")
        require(len(routes_after_restart) == 4 and all(r["paused"] for r in routes_after_restart),
                "pause did not survive restart")
        require([r["name"] for r in routes_after_restart if r["auto_preview"]] == [alpha_name],
                "route preview setting did not survive restart")
        updated = panel(cfg, "set_auto_preview", alpha_name, enabled=False)
        require(updated["outcome"] == "Ok" and not any(r["auto_preview"] for r in updated["routes"]),
                "failed to disable automatic preview")
        print("Live preview preference, privacy, route isolation and persistence passed")
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as blocked:
            blocked.settimeout(3)
            blocked.connect(f"\0io.local.phonemcp.v2.{uid}.{uid}.{alpha_name}.act")
            require(not blocked.recv(1), "paused route admitted a client")
        require(panel(cfg, "resume", alpha_name)["outcome"] == "Ok", "resume after restart failed")
        client("alpha")
        require(sum(r["paused"] for r in panel(cfg)["routes"]) == 3, "resume crossed routes")
        print("Restart preserved access gates until explicitly resumed")
    cfg.write_text(routes.replace(f"client_uid = {uid2}", f"client_uid = {uid}"))
    run(*gateway, "--check", expect=False)
    print("Persistent UID binding passed")


def prepare_headless(root, binaries):
    """Create a temporary phone, one identity per approval policy and the matching routes."""
    home = root / "headless"
    roles = {"limited": "allowed_apps", "report": "phone", "screen": "phone", "interruption": "phone", "refresh": "phone",
             "old": "desktop", "off": "read_only"}
    phone = prepare(root, home.name, roles, binaries)
    phone[0][2] = "root"  # Disposable local data directory. No privileged OS operations.
    cfg = home / "gateway.toml"
    cfg.touch(mode=0o600)
    prefix = "ssh-" + secrets.token_hex(4)
    routes = []
    clients = tomllib.loads((home / "pki/allowed_clients.toml").read_text())["clients"]
    for name, mode in roles.items():
        identity = next(c for c in clients if c["label"] == name and c["role"] == "act")
        fields = {"approval": mode, "packages": ["org.example.calculator"],
                  "shared_threads": [TEST_THREAD] if name in ("off", "limited", "screen", "report") else []}
        if name != "old":
            fields.update(display_access={"off":"view","report":"off"}.get(name, "control"),
                          acknowledge=name in ("limited", "report"))
        if name in ("report", "screen"):
            report = name == "report"
            rules = dict(launch="deny", tap="session", swipe="auto", key="deny",
                         text="deny", submit="deny", destroy="deny")
            fields["permissions"] = dict(
                apps={} if report else {"org.example.calculator": rules},
                bindings={}, progress="session" if report else "deny", message_packages=None,
                viewer="off" if report else "view", viewer_destroy=False)
            if report:
                fields["packages"] = []
        policy = json.dumps(fields).encode()
        run(*phone[0], "authority", "policy", "--name", name, "--sha384", identity["sha384"],
            "--set-approval", "--set-shared-threads", data=policy)
        routes.append(f'[[route]]\nname="{prefix}-{name}"\nprofile="../{name}/proxy.toml"\n'
                      'transport="direct"\naccess="act"\nauto_preview=true\n')
    cfg.write_text("".join(routes))
    return phone, cfg, prefix


def check_message_wait(phone, cfg, reader):
    """Use a synthetic empty grant. Never query a real phone or a desktop profile."""
    def read(seq, **fields):
        params = {"name": "read_shared_messages", "arguments": {"conversation_id": TEST_THREAD, **fields}}
        return call(reader, "tools/call", params, seq, timeout=8)

    def data(reply):
        return json.loads(reply["result"]["content"][0]["text"])

    subscriptions = data(call(reader, "tools/call", {"name": "list_message_subscriptions", "arguments": {}}, 10))
    require(subscriptions == {"subscriptions": []}, "sharing silently created a subscription")
    pull = call(reader, "tools/call", {"name": "pull_shared_messages",
        "arguments": {"subscription":"default","conversation_id":TEST_THREAD}}, 11)
    require("SUBSCRIPTION_UNAVAILABLE" in json.dumps(pull), "pull without owner opt-in")
    start = data(read(3))
    require(not start["messages"] and start["coverage"]["chat_history_complete"] == "unknown",
            "empty captures were treated as a complete chat")
    before = time.monotonic()
    page = data(read(4, after_cursor=start["cursor"], query="fixture", wait_ms=120))
    require(page["wait_timed_out"] and not page["messages"] and time.monotonic() - before >= .10,
            "message wait did not respect its deadline")
    with ThreadPoolExecutor(max_workers=1) as pool:
        waiting = pool.submit(read, 5, after_cursor=page["cursor"], wait_ms=20000)
        time.sleep(.3)
        require(not waiting.done(), "message wait ended before revocation")
        clients = tomllib.loads((cfg.parent / "pki/allowed_clients.toml").read_text())["clients"]
        current = next(c for c in clients if c["label"] == "off" and c["role"] == "act")
        policy = {**current["policy"], "shared_threads": []}
        run(*phone[0], "authority", "policy", "--name", "off", "--sha384", current["sha384"],
            "--set-shared-threads", data=json.dumps(policy).encode())
        try:
            reply = waiting.result(timeout=5)
        except (BrokenPipeError, EOFError):
            pass
        except RuntimeError as error:
            require(str(error) == "stdio proxy exited", "revocation failed to close the message wait")
        else:
            require("error" in reply, "message wait returned data after revocation")
    print("Bounded shared-message wait and live access revocation passed")


def set_refresh_policy(phone, cfg, *, display, share):
    clients = tomllib.loads((cfg.parent / "pki/allowed_clients.toml").read_text())["clients"]
    current = next(c for c in clients if c["label"] == "refresh" and c["role"] == "act")
    policy = current["policy"]
    policy["acknowledge"] = share
    policy["display_access"] = display
    policy["shared_threads"] = [TEST_THREAD] if share else []
    run(*phone[0], "authority", "policy", "--name", "refresh", "--sha384", current["sha384"],
        "--set-approval", "--set-shared-threads", data=json.dumps(policy).encode())


def wait_catalog(p, timeout=26):
    deadline = time.monotonic() + timeout
    while True:
        buf = getattr(p, "mcp_buffer", b"")
        while b"\n" not in buf:
            require(select.select([p.stdout], [], [], max(0, deadline - time.monotonic()))[0],
                    "no idle catalog invalidation")
            data = os.read(p.stdout.fileno(), 65536)
            require(data, "connector closed during policy change")
            buf += data
            require(len(buf) < 65536, "oversized notification")
        line, p.mcp_buffer = buf.split(b"\n", 1)
        msg = json.loads(line)
        if msg.get("method") == "notifications/tools/list_changed":
            require(msg == {"jsonrpc":"2.0", "method":"notifications/tools/list_changed"},
                    "catalog notification leaked metadata")
            return
        require("method" in msg and "id" not in msg and time.monotonic() < deadline,
                "unsolicited reply during recovery")


def check_headless(root, binaries, wait_for_expiry=False):
    """Use disposable credentials without a display server or a desktop authorization agent."""
    phone, cfg, prefix = prepare_headless(root, binaries)
    proxy = binaries / "phone-mcp-proxy"
    with ExitStack() as stack:
        daemon = start(stack, phone)
        gateway = stack.enter_context(process("env", "-u", "DISPLAY", "-u", "WAYLAND_DISPLAY", "-u", "PRISM_USER_SERVICE",
                                               proxy, "gateway", "--config", cfg))
        for _ in range(80):
            require(gateway.poll() is None, "headless Gateway exited")
            if (root / "off/desktop-client.uid").exists():
                break
            time.sleep(.04)

        require(all(r["auto_preview"] and not r["viewer"] for r in panel(cfg)["routes"]),
                "desktop-free preview setting must not start a viewer")

        def client(name, role="act", allowed=True, subscription=None, ack=False, fmt="codex"):
            route = prefix + "-" + name
            if subscription:
                # Launch the exported stdio command directly. No model, global client configuration
                # or observation wrapper that could change an omitted arguments field.
                exported = run(proxy, "gateway", "--config", cfg, "--print-for", str(os.geteuid()),
                               "--route", route, "--client", fmt, "--default-subscription", subscription,
                               *(["--ack-after-summary"] if ack else []))
                servers = (json.loads(exported)["mcpServers"] if fmt == "agy"
                           else tomllib.loads(exported.decode())["mcp_servers"])
                spec = servers[f"phone-{route}-{role}"]
                require(Path(spec["command"]).samefile(proxy), "unexpected connector in config")
                p = stack.enter_context(process(spec["command"], *spec["args"]))
            else:
                p = stack.enter_context(process(proxy, "connect", "--route", route, "--endpoint", role))
            if subscription and fmt == "codex":
                probe = call(p, "server/discover", {}, 0)
                require(probe["error"]["code"] == -32601, "discovery failed with preferences")
            init = {**INIT, "clientInfo": {"name": "codex-mcp-client" if fmt == "codex" else "agy", "version": "1"}}
            reply = call(p, "initialize", init, 1)
            require(("result" in reply) == allowed, "unexpected Act access")
            if allowed:
                require(reply["result"]["capabilities"]["tools"]["listChanged"] is True, "catalog capability missing")
                call(p, "notifications/initialized", {})
                tools = call(p, "tools/list", {}, 2)["result"]["tools"]
                if route == "screen":
                    # Use the initial catalog so the denial tests keep their full Act budget.
                    method = "wait_for" if role == "readonly" else "tap"
                    schema = next(t["inputSchema"] for t in tools if t["name"] == method)
                    values = {"unique", "editor"} if role == "readonly" else {"unique", "editor", "appeared", "gone"}
                    require(all(json.dumps(v) in json.dumps(schema) for v in values), f"{method} conditions missing")
                    if role == "readonly":
                        require("stable_ms" in schema["properties"], "Missing stability budget")
                if subscription:
                    guidance = reply["result"]["instructions"]
                    require(subscription in guidance and ("after a successful summary" in guidance) == ack,
                            "client did not get its own progress preference")
                    targets = {"ack_shared_messages"} if role == "act" else {
                        "list_message_subscriptions", "pull_shared_messages"}
                    require({t["name"] for t in tools if subscription in t["description"]} == targets,
                            "client hints missing or attached to unrelated tools")
                    if role == "readonly":
                        pull = next(t for t in tools if t["name"] == "pull_shared_messages")
                        schema = pull["inputSchema"]
                        field = schema["properties"]["conversation_id"]
                        require(schema["required"] == ["subscription"] and field["type"] == "string"
                                and "default" not in field, "invalid optional conversation schema")
                        require(schema["properties"]["conversation_ids"]["maxItems"] == 8 and
                                "conversation_ids" in pull["description"], "missing multi-chat pull guidance")
                        example = json.dumps({"subscription": subscription}, ensure_ascii=False, separators=(",", ":"))
                        require(example in pull["description"] and "choose_conversation" in pull["description"],
                                "named pull instructions missing")
                else:
                    require(all(value not in json.dumps([reply, tools]) for value in (binding_a, binding_b)), "preference leaked to another client")
            return p

        params = {"name": "manage_virtual_display", "arguments": {"op": "list"}}
        binding_a, binding_b = "b:" + "1"*32, "b:" + "2"*32
        client("off", allowed=False)
        check_message_wait(phone, cfg, client("off", "readonly"))
        first = client("limited", "readonly", subscription=binding_a, ack=True)
        second = client("limited", "readonly", subscription=binding_b, fmt="agy")
        direct = call(second, "tools/call", {"name": "pull_shared_messages",
                      "arguments": {"subscription": binding_b}}, "named")
        require("SUBSCRIPTION_UNAVAILABLE" in direct.get("error", {}).get("message", ""),
                "binding ID pull must reach the phone and respect missing owner opt-in")
        for reader, expected, other in ((first, binding_a, binding_b), (second, binding_b, binding_a)):
            discovery = json.dumps(call(reader, "tools/list", {}, 3), ensure_ascii=False)
            require(expected in discovery and other not in discovery, "preferences crossed clients")
            observed = call(reader, "tools/call", {"name":"list_message_subscriptions","arguments":{}}, 4)
            require(json.loads(observed["result"]["content"][0]["text"]) == {"subscriptions":[]},
                    "client preferences must not create subscriptions or change results")
        print("Codex and agy exports launched with independent defaults, ID pull respected owner opt-in")
        for seq, fields in enumerate(({}, {"arguments": {}}), 21):
            result = call(second, "tools/call", {"name": "list_message_subscriptions", **fields}, seq)
            require("result" in result and not result["result"].get("isError")
                    and json.loads(result["result"]["content"][0]["text"]) == {"subscriptions":[]},
                    f"empty subscription arguments failed for variant {seq}")
        invalid = call(second, "tools/call", {"name":"list_message_subscriptions","arguments":None}, 23)
        require(invalid.get("error", {}).get("code") == -32602, "null arguments must fail validation")
        print("Subscription listing accepts omitted or empty arguments and rejects null")
        route = prefix + "-limited"
        def browse(uid=os.geteuid()):
            try:
                return panel(cfg, "subscriptions", route, client_uid=uid)
            except (ConnectionError, json.JSONDecodeError):
                return None
        require(browse() == {"subscriptions": []}, "panel could not load a scoped empty list")
        require(browse(os.geteuid()+1) is None, "panel queried a different client account")
        def connections(route, uid=os.geteuid()):
            try:
                return panel(cfg, "clients", route, client_uid=uid)
            except (ConnectionError, json.JSONDecodeError):
                return None
        rows = connections(route)
        require(len(rows) == 2 and {(r["client"], r["role"], r["binding"]) for r in rows} == {
            ("codex", "readonly", binding_a), ("agy", "readonly", binding_b)},
            "client names, roles or binding IDs crossed sockets")
        require(connections(route, os.geteuid()+1) is None, "client lookup crossed accounts")
        require(all(c.get("grant") is None for c in rows), "reads inherited a temporary Act grant")
        require(all(x not in json.dumps(panel(cfg)) for x in ("subscriptions", binding_a, binding_b, "codex", "agy")),
                "regular snapshots leaked client details")
        run(proxy, "gateway", "--config", cfg, "--print-for", str(os.geteuid()),
            "--route", route, "--default-subscription", "missing", expect=False)
        require(panel(cfg, "pause", route)["outcome"] == "Ok", "pause failed")
        require(connections(route) is None, "paused route exposed clients")
        require(browse() is None, "paused route allowed a subscription probe")
        require(panel(cfg, "resume", route)["outcome"] == "Ok", "resume failed")
        require(browse() == {"subscriptions":[]}, "resume did not restore the catalog")
        print("Scoped on-demand subscriptions, UID and local pause passed")
        limited = client("limited", subscription=binding_a, ack=True)
        require("result" in call(limited, "tools/call", params, 3), "limited app access blocked")
        report = client("report")
        def names(p):
            return {t["name"] for t in call(p, "tools/list", {}, 8)["result"]["tools"]}
        require(names(report) == {"ack_shared_messages"}, "message-only Act leaked screen control")
        require(names(client("report", "readonly")) == {"list_message_subscriptions", "pull_shared_messages",
                "list_shared_conversations", "read_shared_messages"}, "message-only reader leaked screen access")
        def denied(reply, permission, identity):
            error = reply.get("error", {})
            data = error.get("data") or {}
            require(data.get("permission") == permission and data.get("next") == "review_access"
                    and data.get("auto_retry") is False and data.get("uncertain") is False
                    and f"Identities > {identity} >" in data.get("manager_path", "")
                    and data["manager_path"] in error["message"] and "private-fixture" not in json.dumps(reply),
                    f"missing or unsafe guidance for {permission}")
            return data
        denied(call(report, "tools/call", params, 9), "display", "report")
        gestures = client("screen")
        screen = names(gestures)
        require({"tap", "swipe", "batch", "read_scroll_feed"} <= screen and
                not screen.intersection({"input_text", "press_key", "launch_app", "ack_shared_messages"}),
                "capability-specific tools were not filtered")
        for seq, (name, permission) in enumerate([("input_text", "text"), ("ack_shared_messages", "progress")], 9):
            denied(call(gestures, "tools/call", {"name": name, "arguments": {"text": "private-fixture"}}, seq),
                   permission, "screen")
        unknown = call(gestures, "tools/call", {"name": "unknown_tool", "arguments": {}}, 11)
        require("error" in unknown and "review_access" not in json.dumps(unknown), "unknown tool suggests a grant")
        request = {"name": "manage_virtual_display", "arguments": {"op": "create", "package": "org.private-fixture"}}
        denied(call(gestures, "tools/call", request, 12), "apps", "screen")
        reader = client("screen", "readonly")
        check = {"name": "wait_for", "arguments": {"display_id": 0, "condition": "editor",
                                                   "package": "org.example.calculator", "timeout_ms": 0}}
        require("INVALID_DISPLAY_ID" in json.dumps(call(reader, "tools/call", check, 8)),
                "Editor readiness escaped to the main display")
        status = call(reader, "resources/read", {"uri": "phone://status"}, 9)
        summary = json.loads(status["result"]["contents"][0]["text"])
        require(summary["available_actions"] == ["tap", "swipe"] and summary["manager_path"].endswith(" > screen")
                and "org.example.calculator" not in json.dumps(summary), "wrong status projection")
        blocked = call(gestures, "tools/call", {"name":"manage_virtual_display",
                       "arguments":{"op":"create","package":"org.example.calculator"}}, 13)
        require("org.example.calculator > Launch & reopen" in denied(blocked, "launch", "screen")["manager_path"]
                and "ACTION_NOT_ALLOWED" in json.dumps(blocked), "create bypassed the app launch policy")
        print("Independent conversation, progress and display permissions passed")
        act = client("refresh")
        viewer = client("refresh", "readonly")
        before = names(act), names(viewer)
        require("tap" in before[0] and "read_shared_messages" not in before[1], "wrong initial tools")
        for display, shared in (("view", True), ("view", False), ("control", False)):
            set_refresh_policy(phone, cfg, display=display, share=shared)
            for p in (act, viewer):
                wait_catalog(p)
            current = names(act)
            require(("tap" in current) == (display == "control") and ("ack_shared_messages" in current) == shared
                    and bool(current) == (display == "control" or shared),
                    "Act tools survived revocation or failed to return")
            updated = names(viewer)
            require(("read_shared_messages" in updated) == shared, "Readonly catalog is stale")
        require((current, updated) == before, "catalog did not recover")
        require(not select.select([report.stdout], [], [], .3)[0], "policy notification crossed identities")
        print("Live Act and Readonly catalogs, full Act disable, re-enable and sibling isolation passed")
        # Legacy computer policies must now trigger phone confirmation on root.
        waiting = client("old")
        waiting.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "tools/call", "id": 3,
                                            "params": params}).encode() + b"\n")
        time.sleep(.4)
        other = client("old", fmt="agy")
        reply = call(other, "tools/call", params, 4, timeout=5)
        require("PHONE_APPROVAL_PENDING" in json.dumps(reply), "unanswered request did not wait on the phone")
        require("result" in call(limited, "tools/call", params, 4), "phone prompt blocked unrelated route")
        for _ in range(80):
            state = panel(cfg)
            route = next(r for r in state["routes"] if r["name"] == prefix + "-old")
            require(all(not r["current"] for r in state["routes"] if r is not route),
                    "in-flight request crossed routes")
            if (route["current"] and route["current"]["action"] == "Display"
                    and isinstance(route["connection"], dict)
                    and route["connection"].get("Online", {}).get("approval_pending")):
                break
            time.sleep(.1)
        else:
            raise RuntimeError("panel did not reflect pending phone approval")
        rows = connections(prefix + "-old")
        report_status = next(r for r in state["routes"] if r["name"] == prefix + "-report")
        policy = report_status["connection"]["Online"]
        require(policy["app_scope"] == {"listed": 0} and policy["chat_grants"] == 1
                and policy["shared_conversations"] and policy["acknowledge"]
                and policy["display_access"] == "off" and policy["actions"] == [],
                "independent access flags missing from panel")
        gestures_status = next(r for r in state["routes"] if r["name"] == prefix + "-screen")
        caps = gestures_status["connection"]["Online"]
        require(caps["actions"] == ["tap","swipe"] and caps["viewer_access"] == "view"
                and not caps["viewer_destroy"], "scoped action and viewer summary was incorrect")
        require(all(secret not in json.dumps(state) for secret in (
            TEST_THREAD, "org.example.calculator", "mcp-session-id", "until_disconnect", '"grant"')),
            "route snapshot included private policy or session data")
        require([c["client"] for c in rows if c.get("grant") == "inactive"] == ["agy"]
                and all(c.get("grant") is None for c in rows if c["waiting"]),
                "one Act session inherited another client's approval state")
        require(len(rows) == 2 and [c["client"] for c in rows if c["waiting"]] == ["codex"]
                and [c["client"] for c in rows if c["current"]] == ["codex"]
                and all(c["role"] == "act" and not c["binding"] for c in rows),
                "approval must match exactly the waiting Act connection")
        print("Scoped client defaults and per-connection phone approval passed")
        require(panel(cfg, "pause", prefix + "-old")["outcome"] == "Ok", "pause failed")
        require(all(not r["current"] for r in panel(cfg)["routes"]), "cancelled task survived")
        require(waiting.wait(timeout=4) == 0, "pending access not cancelled")
        print("No desktop: delegated control, phone approval, read-only and legacy limits passed")
        if wait_for_expiry:
            require(panel(cfg, "resume", prefix + "-old")["outcome"] == "Ok", "resume failed")
            # Two clients just used this certificate's burst. Allow five signed
            # requests for initialize, the SSE stream, initialized, list and call.
            time.sleep(10.5)
            fresh = client("old")
            before = time.monotonic()
            reply = call(fresh, "tools/call", params, 3, timeout=70)
            require("PHONE_APPROVAL_TIMEOUT" in json.dumps(reply) and time.monotonic() - before >= 54,
                    "unanswered phone approval did not expire safely")
            require("result" in call(limited, "tools/call", params, 5), "timeout blocked another route")
            print("Fresh connection after cancellation and real phone approval timeout passed")

        ack = call(limited, "tools/call", {"name":"ack_shared_messages","arguments":{
            "subscription":"default","conversation_id":TEST_THREAD,"receipt":"0"*88}}, 12)
        require("ACK_UNAVAILABLE" in json.dumps(ack), "signed Act accepted an unknown subscription")
        print("Explicit subscription opt-in and refusal of invalid signed acknowledgements passed")

        # A transport loss while the phone is waiting for consent must finish the
        # original RPC promptly, even if the local stdio connection is still open.
        interrupted = client("interruption")
        with ThreadPoolExecutor(max_workers=1) as workers:
            pending = workers.submit(call, interrupted, "tools/call", params, 7, timeout=9)
            for _ in range(45):
                route = next(r for r in panel(cfg)["routes"] if r["name"] == prefix + "-interruption")
                connection = route["connection"]
                if isinstance(connection, dict) and connection.get("Online", {}).get("approval_pending"):
                    break
                time.sleep(.1)
            else:
                raise RuntimeError("interrupted call did not reach the phone")
            daemon.kill()
            daemon.wait(timeout=3)
            reply = pending.result(timeout=4)
            data = reply.get("error", {}).get("data", {})
            require(reply.get("id") == 7 and data.get("reason") == "UPSTREAM_INTERRUPTED"
                    and data.get("auto_retry") is False and data.get("uncertain") is True,
                    "lost Act response did not report an uncertain outcome for the original request")
        print("Phone disconnect during approval returned a correlated error with no automatic replay")


def check_resources(root, binaries, seconds, rapid):
    """Sample only the two disposable Linux processes under steady MCP traffic."""
    phone = prepare(root, "soak", ["sampler"], binaries)
    name = "soak-" + secrets.token_hex(5)
    cfg = root / "soak/gateway.toml"
    cfg.touch(mode=0o600)
    cfg.write_text(f'[[route]]\nname="{name}"\nprofile="../sampler/proxy.toml"\ntransport="direct"\n')
    proxy = binaries / "phone-mcp-proxy"
    reads, read_gap, drain_gap = (1, .04, .10) if rapid else (15, 1, .25)

    def sample(child):
        require(child.poll() is None, "process exited during resource test")
        proc = Path("/proc") / str(child.pid)
        status = dict(line.split(":", 1) for line in (proc / "status").read_text().splitlines())
        ticks = sum(map(int, (proc / "stat").read_text().split()[13:15]))
        # The daemon disables ptrace access to /proc/<pid>/fd. FDSize is table
        # capacity, not the number of open handles. Keep both metrics distinct.
        row = {"rss_kib": int(status["VmRSS"].split()[0]), "threads": int(status["Threads"]),
               "fd_capacity": int(status["FDSize"]), "cpu_ticks": ticks}
        try:
            row["fds"] = len(list((proc / "fd").iterdir()))
        except PermissionError:
            pass
        return row

    with ExitStack() as stack:
        daemon = start(stack, phone)
        gateway = stack.enter_context(process(proxy, "gateway", "--config", cfg, "--headless"))
        for _ in range(100):
            if (root / "sampler/desktop-client.uid").is_file():
                break
            time.sleep(.05)
        started = time.monotonic()
        next_report = started + 30
        samples = {"daemon": [], "gateway": []}
        count = sessions = 0
        while time.monotonic() - started < seconds:
            with process(proxy, "connect", "--route", name, "--endpoint", "readonly") as client:
                require("result" in call(client, "initialize", INIT, 1), "sample handshake failed")
                call(client, "notifications/initialized", {})
                sessions += 1
                for i in range(reads):
                    reply = call(client, "resources/read", {"uri": "phone://status"}, i + 2)
                    require(reply.get("result", {}).get("contents"), "status polling failed")
                    count += 1
                    time.sleep(read_gap)
                    if time.monotonic() - started >= seconds:
                        break
                client.stdin.close()
                require(client.wait(timeout=5) == 0, "sample client did not drain")
            time.sleep(drain_gap)
            for label, child in (("daemon", daemon), ("gateway", gateway)):
                samples[label].append(sample(child))
            if time.monotonic() >= next_report:
                print("Connections", sessions, "RSS in KiB",
                      {key: rows[-1]["rss_kib"] for key, rows in samples.items()}, flush=True)
                next_report += 30
        elapsed = time.monotonic() - started
        print(f"Resource test ran {elapsed:.1f}s with {count} reads and {sessions} connections")
        for label, rows in samples.items():
            peak = {key: max(row[key] for row in rows if key in row) for key in rows[0] if key != "cpu_ticks"}
            cpu = rows[-1]["cpu_ticks"] / os.sysconf("SC_CLK_TCK")
            print(label, json.dumps({"first": rows[0], "last": rows[-1], "peak": peak, "cpu_seconds": cpu}))
            if "fds" in rows[0] and "fds" in rows[-1]:
                require(rows[-1]["fds"] <= rows[0]["fds"] + 4, f"{label} file descriptors grew")


def check_package(archive, root):
    """Verify our own release archive in a disposable install root without a running user bus."""
    stage = root / "stage"
    stage.mkdir()
    # Compare the package's actual modes even under a restrictive caller umask.
    run("bsdtar", "-xpf", archive, "-C", stage, "usr")
    unit = "phone-mcp-gateway.service"
    unit_dir = stage / "usr/lib/systemd/user"
    files = {
        "usr/bin/phone-mcp-ctl": BIN / "phone-mcp-ctl",
        "usr/bin/phone-mcp-proxy": BIN / "phone-mcp-proxy",
        f"usr/lib/systemd/user/{unit}": ROOT / "packaging/linux" / unit,
        "usr/share/doc/phone-mcp-gateway/gateway.example.toml": ROOT / "packaging/linux/gateway.example.toml",
    }
    if (stage / "usr/bin/phone-mcp-view").exists():
        files["usr/bin/phone-mcp-view"] = BIN / "phone-mcp-view"
        assets = ROOT / "packaging/linux"
        for app, source in (
            ("io.local.phonemcp.Gateway", assets / "io.local.phonemcp.Gateway.svg"),
            ("io.local.phonemcp.Viewer", ROOT / "artwork/display.svg"),
        ):
            files[f"usr/share/applications/{app}.desktop"] = assets / f"{app}.desktop"
            files[f"usr/share/icons/hicolor/scalable/apps/{app}.svg"] = source
            entry = (assets / f"{app}.desktop").read_text().splitlines()
            require(f"Icon={app}" in entry and f"StartupWMClass={app}" in entry,
                    "desktop icon and window identity differ")
            require(("NoDisplay=true" in entry) == app.endswith(".Viewer"),
                    "only the Gateway panel should appear in the application menu")
    payload = {str(p.relative_to(stage)) for p in stage.rglob("*") if not p.is_dir()}
    require(payload == files.keys(), "unexpected package contents")
    for path, source in files.items():
        dest = stage / path
        mode = 0o755 if path.startswith("usr/bin/") else 0o644
        require(not dest.is_symlink() and dest.stat().st_mode & 0o777 == mode, f"bad mode on {path}")
        require(dest.read_bytes() == source.read_bytes(), f"stale package file {path}")
    # systemd-analyze --user needs the executable at its final location.
    # Change only its path in the verification copy.
    service = (unit_dir / unit).read_text()
    require("ExecStart=/usr/bin/phone-mcp-proxy gateway " in service, "invalid Gateway command")
    require("--preview" not in service and "--headless" not in service, "service overrides route settings")
    (root / unit).write_text(service.replace("/usr/bin/", f"{stage}/usr/bin/"))
    run("env", f"XDG_RUNTIME_DIR={root}", "systemd-analyze", "--user", "--generators=no",
        "--man=no", "verify", root / unit)
    require("graphical-session.target" not in service, "SSH login still depends on GNOME")
    target = "default.target"
    (unit_dir / target).write_bytes((Path("/usr/lib/systemd/user") / target).read_bytes())
    command = ["systemctl", f"--root={stage}", "--global", "--no-reload"]
    link = stage / "etc/systemd/user" / f"{target}.wants" / unit
    run(*command, "enable", unit)
    require(link.readlink() == Path("/usr/lib/systemd/user") / unit, "wrong login target")
    run(*command, "disable", unit)
    require(not link.is_symlink(), "disable did not remove the link")
    print("Package contents, service validation and isolated enable/disable passed")
    return stage / "usr/bin"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--package", type=Path, help="test a trusted local build from scripts/package-linux.sh")
    parser.add_argument("--approval-timeout", action="store_true", help="also wait 55s for a phone request to expire")
    parser.add_argument("--soak-seconds", type=int, help="sample Linux daemon and Gateway after reconnects")
    parser.add_argument("--rapid-reconnect", action="store_true",
                        help="open a new client for every read in the resource test")
    args = parser.parse_args()
    if args.soak_seconds is not None and args.soak_seconds < 30:
        parser.error("--soak-seconds requires at least 30 seconds")
    if args.rapid_reconnect and not args.soak_seconds:
        parser.error("--rapid-reconnect requires --soak-seconds")
    with tempfile.TemporaryDirectory(prefix="prism-gateway-") as tmp:
        root = Path(tmp)
        binaries = check_package(args.package, root) if args.package else BIN
        test(root, binaries)
        check_link_loss(root, binaries)
        check_headless(root, binaries, args.approval_timeout)
        if args.soak_seconds:
            check_resources(root, binaries, args.soak_seconds, args.rapid_reconnect)
