#!/usr/bin/env python3
"""Exercise the Linux binaries against a disposable shell daemon. Requires Python 3.11+."""
import argparse
import contextlib
import hashlib
import http.client
import json
import os
from pathlib import Path
import pwd
import re
import shlex
import secrets
import signal
import socket
import ssl
import subprocess
import tempfile
import time
import tomllib

from mcp_test import ROOT, BIN, INIT, call, panel, process, require

DAEMON = ROOT / "target/aarch64-unknown-linux-musl/release/phone-mcpd"
DEX = ROOT / "phone-vd-host/dist/shell_helper.dex"


def select_device():
    routes = [row.split()[0] for row in run("adb", "devices").splitlines()[1:]
              if len(row.split()) >= 2 and row.split()[1] == "device"]
    require(routes, "No authorized ADB device")
    if len(routes) > 1:
        # USB and wireless ADB can refer to the same phone. Never guess between phones.
        boots = {run("adb", "-s", route, "shell", "-n", "cat /proc/sys/kernel/random/boot_id")
                 for route in routes}
        require(len(boots) == 1 and re.fullmatch(r"[0-9a-fA-F-]{36}", next(iter(boots))),
                "Multiple devices connected. Choose one with --serial")
    return next((route for route in routes if ":" not in route), routes[0])


def run(*args):
    name = Path(args[0]).name
    try:
        result = subprocess.run(args, capture_output=True, timeout=30)
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"{name} timed out") from None
    if result.returncode:
        raise RuntimeError(f"{name} failed ({result.returncode})")
    return result.stdout.decode().strip()


def check_http(work, cfg):
    bearer = secrets.token_hex(32)
    token = work / "token"
    token.touch(mode=0o600)
    token.write_text(bearer)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    args = [BIN / "phone-mcp-proxy", "serve", "--config", cfg, "--token-file", token,
            "--listen", f"127.0.0.1:{port}"]
    with process(*args) as http_proxy:
        for _ in range(50):
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=1):
                    break
            except OSError:
                time.sleep(0.05)
        require(http_proxy.poll() is None, "HTTP proxy unavailable")
        auth = {"Authorization": "Bearer " + bearer}
        for headers, status in [({}, 401), ({**auth, "Origin": "null"}, 401),
                                ({**auth, "Host": "invalid.example"}, 401), (auth, 200)]:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
            try:
                headers.update({"Accept": "application/json, text/event-stream",
                                "Content-Type": "application/json"})
                body = json.dumps(dict(jsonrpc="2.0", method="initialize", id=1, params=INIT))
                conn.request("POST", "/mcp", body, headers)
                response = conn.getresponse()
                require(response.status == status, f"HTTP expected {status}, got {response.status}")
                response.close()
            finally:
                conn.close()
    print("Local HTTP authentication, origin and authority checks passed")


def display_result(reply, operation):
    result = reply.get("result", {})
    if "error" in reply or result.get("isError"):
        # Report actionable codes without echoing the contents of a phone reply.
        body = json.dumps(reply)
        if "LOCKSCREEN_VD_DISABLED" in body or "DEVICE_LOCKED" in body:
            raise RuntimeError(f"{operation} blocked. Keep the test phone unlocked on its home screen.")
        for code in ("APP_IN_USE", "APP_NOT_ALLOWED", "INVALID_DISPLAY_ID", "BIOMETRIC_SESSION_TIMEOUT"):
            if code in body:
                raise RuntimeError(f"{operation} failed ({code})")
        raise RuntimeError(f"{operation} failed")
    return json.loads(result["content"][0]["text"])


def show_live_preview(cfg):
    # This interactive path must use the desktop's normal authentication agent.
    with process(BIN / "phone-mcp-proxy", "stdio", "--config", cfg,
                 "--endpoint", "act", "--preview", "silent") as act:
        require("result" in call(act, "initialize", INIT, 1), "Act initialization failed")
        call(act, "notifications/initialized", {})
        print("Authorize the desktop prompt. Keep the phone unlocked on its home screen.", flush=True)
        create = dict(name="manage_virtual_display", arguments=dict(
            op="create", name="linux-test", width=720, height=1280, dpi=300,
            package="com.android.calculator2"))
        reply = call(act, "tools/call", create, 2, timeout=90)
        payload = display_result(reply, "Starting Calculator")
        require((payload["virtual_display"].get("display_id") or 0) > 0,
                "No private virtual display was created")
        print("Opening the phone's Calculator. Close the viewer to end this temporary session.", flush=True)
        subprocess.run([BIN / "phone-mcp-view", "--config", cfg], check=True)


def agent_profiles(work, ctl, target, port):
    profiles = {}
    run(*ctl, "agent", "init", *target)
    for name in ("alpha", "beta"):
        profile = work / name
        pki = profile / "pki"
        client = [BIN / "phone-mcp-ctl", "--pki-dir", pki, "agent"]
        if name == "alpha":
            run(*client, "enroll", "--name", name, *target)
        else:
            run(*client, "request", "--name", name)
            request, grant = pki / "request.json", profile / "grant.json"
            digest = hashlib.sha384(request.read_bytes()).hexdigest()
            run(*ctl, "agent", "submit", *target, "--request", request, "--name", name, "--sha384", digest)
            # Use the same owner command as Manager, on the disposable instance only.
            remote = target[target.index("--data-dir") + 1]
            serial = target[target.index("--serial") + 1]
            require(re.fullmatch(r"/data/local/tmp/pmcp-test\.[A-Za-z0-9]{8}", remote), "unexpected test dir")
            run("adb", "-s", serial, "shell", "-n", f"{remote}/bin/phone-mcpd --mode shell --data-dir {remote} "
                f"authority decide --name {name} --sha384 {digest} --action approve")
            run(*ctl, "agent", "collect", *target, "--name", name, "--sha384", digest, "--output", grant)
            run(*client, "install", "--grant", grant, "--sha384",
                hashlib.sha384(grant.read_bytes()).hexdigest())
        require(not (pki / "ca.key").exists() and not (pki / "authority.key").exists(),
                "phone CA exported to desktop")
        cfg = profile / "proxy.toml"
        require(tomllib.loads(cfg.read_text())["adb_port"] == port, "unexpected phone port")
        profiles[name] = cfg
    return profiles


def check_gateway(target, profiles, displays=None):
    """Use the real Gateway against the two test agents, never the installed service."""
    serial = target[target.index("--serial") + 1]
    work = profiles["alpha"].parent.parent
    port = tomllib.loads(profiles["alpha"].read_text())["adb_port"]
    root = "test-" + secrets.token_hex(6)
    binary = BIN / "phone-mcp-proxy"
    cfg = work / "gateway.toml"
    cfg.touch(mode=0o600)
    cfg.write_text("".join(f'[[route]]\nname = "{root}-{name}"\nprofile = "{name}/proxy.toml"\n'
                           f'transport = "adb"\nserial = {json.dumps(serial)}\n' for name in profiles))

    def forwards():
        entries = (line.split() for line in run("adb", "forward", "--list").splitlines())
        return {local for dev, local, remote in entries if dev == serial and remote == f"tcp:{port}"}

    def observe(name):
        with process(binary, "connect", "--route", f"{root}-{name}") as reader:
            require("result" in call(reader, "initialize", INIT, 1), "Gateway initialization failed")
            call(reader, "notifications/initialized", {})
            reply = call(reader, "resources/read", {"uri": "phone://status"}, 2)
            visible = json.loads(reply["result"]["contents"][0]["text"])["virtual_displays"]
            expected = [] if displays is None else [displays[name]]
            require([v["display_id"] for v in visible] == expected, "Gateway crossed agent scope")
            reader.stdin.close()
            require(reader.wait(timeout=4) == 0, "connector did not drain")

    prior = forwards()
    # Exercise both selection modes on a single authorized USB phone.
    rows = [line.split() for line in run("adb", "devices", "-l").splitlines()[1:]]
    usb = [r[0] for r in rows if len(r) >= 2 and any(v.startswith("usb:") for v in r[2:])]
    if usb == [serial] and run("adb", "-s", serial, "shell", "-n", "getprop", "ro.serialno") == serial:
        run(binary, "gateway", "--config", cfg, "--prefer-usb", f"{root}-alpha")
        routes = {r["name"]: r for r in tomllib.loads(cfg.read_text())["route"]}
        require(routes[f"{root}-alpha"].get("usb_serial") == serial and
                "usb_serial" not in routes[f"{root}-beta"], "USB preference crossed routes")
        require(forwards() == prior, "verification leaked a forward")
        print("Verified the USB handset using the temporary read-only identity")
    with process(binary, "gateway", "--config", cfg, "--headless") as service:
        for _ in range(80):
            require(service.poll() is None, "Gateway startup failed")
            if (profiles["beta"].parent / "desktop-client.uid").exists():
                break
            time.sleep(.05)
        observe("alpha")
        new = forwards() - prior
        require(len(new) == 1, "expected a single new ADB mapping")
        observe("beta")
        require(len(forwards() - prior) == 2, "routes shared a forward")
        run("adb", "-s", serial, "forward", "--remove", next(iter(new)))
        observe("alpha")
        require(new.issubset(forwards()), "missing ADB forward did not recover")
        for _ in range(180):
            routes = panel(cfg)["routes"]
            if all("Online" in row["connection"] for row in routes):
                break
            time.sleep(.1)
        else:
            raise RuntimeError("panel failed to reach test phones")
        require({row["name"] for row in routes} == {f"{root}-{name}" for name in profiles},
                "panel did not report both profiles")
        for row in routes:
            name = row["name"].removeprefix(root + "-")
            phone = row["connection"]["Online"]
            expected = [] if displays is None else [displays[name]]
            require([v["id"] for v in phone["displays"]] == expected, "panel crossed agent scope")
            require(phone["battery_pct"] is None or 0 <= phone["battery_pct"] <= 100, "invalid battery")
        require(len(forwards() - prior) == 2, "panel opened duplicate forwards")
        print("Scoped panel status received on both routes, battery available:",
              all(row["connection"]["Online"]["battery_pct"] is not None for row in routes))
        service.terminate()
        require(service.wait(timeout=12) == 0, "Gateway did not stop cleanly")
    require(forwards() == prior, "Gateway leaked or removed unrelated ADB forwards")
    scope = "two agents with empty display lists" if displays is None else "two separate display owners"
    print(f"Gateway verified {scope}, repaired a lost ADB forward and cleaned up")


def check_agents(ctl, target, profiles, viewer):
    def tool(proc, method, args, i):
        return call(proc, "tools/call", dict(name=method, arguments=args), i, timeout=30)

    def display(proc, op, i, **args):
        response = tool(proc, "manage_virtual_display", dict(op=op, **args), i)
        return display_result(response, op)

    with contextlib.ExitStack() as stack:
        def open_agent(name, endpoint):
            proc = stack.enter_context(process(BIN / "phone-mcp-proxy", "stdio", "--config",
                                              profiles[name], "--endpoint", endpoint, "--preview",
                                              "silent", "--no-biometric"))
            require("result" in call(proc, "initialize", INIT, 1), "agent initialization failed")
            call(proc, "notifications/initialized", {})
            names = {t["name"] for t in call(proc, "tools/list", {}, 2)["result"]["tools"]}
            require(not names.intersection({"consume_inbox", "manage_capture_rules", "query_notifications"}),
                    "agent has access to the inbox or global policy")
            return proc

        alpha = open_agent("alpha", "act")
        beta = open_agent("beta", "act")
        observer = open_agent("beta", "readonly")
        args = dict(name="default", width=480, height=800, dpi=240)
        a = display(alpha, "create", 3, **args)["virtual_display"]["display_id"]
        require(not display(beta, "list", 3)["virtual_displays"], "Beta saw Alpha's display")
        if viewer:
            status = subprocess.run([BIN / "phone-mcp-view", "--config", profiles["beta"],
                                     "--auto-exit-when-empty"], timeout=20)
            require(status.returncode == 42, "viewer disclosed another agent's display")
        b = display(beta, "create", 4, **args)["virtual_display"]["display_id"]
        require(a > 0 and b > 0 and a != b, "same-name display collision")
        check_gateway(target, profiles, {"alpha": a, "beta": b})
        for proc, own in [(alpha, a), (beta, b)]:
            listing = display(proc, "list", 5)["virtual_displays"]
            require([(v["display_id"], v["name"]) for v in listing] == [(own, "default")],
                    "unscoped display list")
        for i, did in enumerate([0, a], 6):
            blocked = tool(observer, "get_screen_tree", {"display_id": did}, i)
            require("INVALID_DISPLAY_ID" in json.dumps(blocked), "foreign display readable")
        status = call(observer, "resources/read", {"uri": "phone://status"}, 8)
        visible = json.loads(status["result"]["contents"][0]["text"])["virtual_displays"]
        require([v["display_id"] for v in visible] == [b], "readonly and Act not paired correctly")
        require("error" in call(observer, "resources/read", {"uri": "phone://clipboard"}, 9),
                "global clipboard available")
        # Renewal must preserve the display, the keys and this temporary ADB route.
        pki = profiles["alpha"].parent / "pki"
        client = [BIN / "phone-mcp-ctl", "--pki-dir", pki, "agent", "renew", *target]
        cert = pki / "client-act-cert.pem"
        unchanged = [profiles["alpha"], pki / "client-act.key", pki / "client-readonly.key", pki / "ca-cert.pem"]
        before = [path.read_bytes() for path in unchanged]
        old = cert.read_bytes()
        run(*client, "--if-due")
        require(cert.read_bytes() == old, "unnecessary renewal")
        run(*client)
        require(cert.read_bytes() != old, "renewal did not replace certificate")
        require(before == [path.read_bytes() for path in unchanged], "renewal changed keys or routing")
        time.sleep(1.2)
        require("error" in call(alpha, "tools/list", {}, 10), "old leaf retained access")
        alpha = open_agent("alpha", "act")
        require([v["display_id"] for v in display(alpha, "list", 11)["virtual_displays"]] == [a],
                "renewed agent lost its original display")
        renewed_reader = open_agent("alpha", "readonly")
        own = call(renewed_reader, "resources/read", {"uri": "phone://status"}, 3)
        visible = json.loads(own["result"]["contents"][0]["text"])["virtual_displays"]
        require([v["display_id"] for v in visible] == [a], "renewed reader lost display scope")
        print("Staged approval and certificate renewal preserved the display and retired the old session")
        blocked = tool(beta, "manage_virtual_display", dict(op="destroy", display_id=a), 10)
        require("INVALID_DISPLAY_ID" in json.dumps(blocked), "cross-agent destroy accepted")
        display(beta, "destroy_all", 11)
        require([v["display_id"] for v in display(alpha, "list", 12)["virtual_displays"]] == [a],
                "destroy_all crossed agent boundary")
        run(*ctl, "agent", "revoke", *target, "--name", "beta")
        time.sleep(1.2)
        for proc in [beta, observer]:
            require("error" in call(proc, "tools/list", {}, 13), "revoked agent retained access")
        display(alpha, "destroy_all", 14)
        print("Two agents, equal display names, isolation, paired roles and live revocation passed")
        remote = target[target.index("--data-dir") + 1]
        serial = target[target.index("--serial") + 1]
        require(re.fullmatch(r"/data/local/tmp/pmcp-test\.[A-Za-z0-9]{8}", remote), "bad test dir")

        def closed_connections():
            return int(run("adb", "-s", serial, "shell", "-n",
                           f"grep -c 'closing connection after client authorization change' {remote}/test.log || :"))

        prior = closed_connections()
        pin = hashlib.sha384(ssl.PEM_cert_to_DER_cert(cert.read_text())).hexdigest()
        run(*ctl, "agent", "policy", *target, "--name", "alpha", "--sha384", pin,
            "--package", "com.android.calculator2")
        time.sleep(1.2)
        # Same credentials can reconnect transparently. Check transport retirement
        # independently of whether the stdio proxy recovered its upstream.
        require(closed_connections() > prior, "previous TLS connection was not retired")
        # Refill the 30/min Act bucket after the previous display and renewal calls.
        # Never retry a write just because a response was lost.
        time.sleep(12)
        for i in (15, 16):
            if i == 16:
                alpha = open_agent("alpha", "act")
            denied = tool(alpha, "manage_virtual_display", dict(op="create", package="org.example.disallowed"), i)
            require("APP_NOT_ALLOWED" in json.dumps(denied), "expected APP_NOT_ALLOWED for a mock package")
        require(not display(alpha, "list", 17)["virtual_displays"], "denied launch created a display")
        config = tomllib.loads(profiles["alpha"].read_text())
        pin = config["server_cert_sha384"]
        new = run(*ctl, "agent", "rotate-server", *target, "--sha384", pin).split()[-1]
        require(new != pin and re.fullmatch(r"[a-f0-9]{96}", new), "server certificate did not rotate")
        time.sleep(1.2)
        run(BIN / "phone-mcp-ctl", "--pki-dir", pki, "agent", "trust-server", "--sha384", new)
        config["server_cert_sha384"] = new
        require(tomllib.loads(profiles["alpha"].read_text()) == config, "other connection settings changed")
        open_agent("alpha", "readonly")
        print("Live app restriction and manual server pin rotation passed")


def serve_preview(work, uid, serial):
    """Delegate only the temporary agent. The Rust Gateway owns the sockets and viewer."""
    route = "preview-" + secrets.token_hex(5)
    cfg = work / "gateway.toml"
    cfg.touch(mode=0o600)
    cfg.write_text(f'[[route]]\nname = "{route}"\nprofile = "proxy.toml"\n'
                   f'client_uid = {uid}\naccess = "act"\ntransport = "adb"\nserial = {json.dumps(serial)}\n')
    cmd = [BIN / "phone-mcp-proxy", "gateway", "--config", cfg]
    exports = json.loads(run(*cmd, "--print-for", str(uid)))["mcpServers"]
    with process(*cmd, "--preview") as service:
        for _ in range(100):
            require(service.poll() is None, "Gateway failed to start")
            if (work / "desktop-client.uid").exists():
                break
            time.sleep(.05)
        else:
            raise RuntimeError("Gateway startup timed out")
        print(f"Temporary MCP ready for UID {uid}. Press Ctrl+C to stop.", flush=True)
        for spec in exports.values():
            print(shlex.join([spec["command"], *spec["args"]]), flush=True)
        try:
            require(service.wait() == 0, "Gateway stopped unexpectedly")
        finally:
            if service.poll() is None:
                service.terminate()
                service.wait(timeout=12)


def test(serial, work, viewer, live_preview=False, mcp_for=None, agents=False, gateway_only=False):
    adb = ["adb", "-s", serial]
    managed = agents or gateway_only or mcp_for is not None
    if live_preview or mcp_for:
        require(os.geteuid() != 0 and (os.getenv("WAYLAND_DISPLAY") or os.getenv("DISPLAY")),
                "Run as the signed-in desktop user, without sudo")
        require(DEX.is_file(), "Build the standalone helper with python3 phone-vd-host/build.py")
        if mcp_for:
            try:
                uid = pwd.getpwnam(mcp_for).pw_uid
            except KeyError:
                raise ValueError("Unknown client account") from None
            require(uid != 0, "Choose an unprivileged client account")
        else:
            require(run(*adb, "shell", "-n", "pm path com.android.calculator2").startswith("package:"),
                    "The test app com.android.calculator2 is not installed")
        print("Temporary test only. Phone Bubble and lockscreen access are disabled. Existing pairings stay in place.", flush=True)
    pki = work / "pki"
    ctl = [BIN / "phone-mcp-ctl", "--pki-dir", pki]
    cfg = work / "proxy.toml"
    if not managed:
        run(*ctl, "init-ca")
    remote = run(*adb, "shell", "-n", "mktemp -d /data/local/tmp/pmcp-test.XXXXXXXX")
    require(re.fullmatch(r"/data/local/tmp/pmcp-test\.[A-Za-z0-9]{8}", remote), "bad temporary path")
    forward = None
    try:
        port = 20500 + secrets.randbelow(9000)
        run(*adb, "shell", "-n", f"mkdir -m 700 {remote}/bin")
        run(*adb, "push", DAEMON, remote + "/bin/phone-mcpd")
        run(*adb, "shell", "-n", f"chmod 700 {remote}/bin/phone-mcpd")
        target = ["--mode", "shell", "--serial", serial, "--data-dir", remote]
        if not managed:
            run(*ctl, "pair", *target, "--listen-port", str(port))
        run(*adb, "shell", "-n", f"""echo 'listen_addr = "127.0.0.1:{port}"' > {remote}/config.toml""")
        if mcp_for:
            run(*ctl, "agent", "init", *target)
            run(*ctl, "agent", "enroll", "--name", "preview", *target)
        elif managed:
            profiles = agent_profiles(work, ctl, target, port)
        if agents or live_preview or mcp_for:
            # Select the sibling DEX without binding or waking the installed VD host.
            run(*adb, "push", DEX, remote + "/bin/shell_helper.dex")
            run(*adb, "shell", "-n", f"""chmod 444 {remote}/bin/shell_helper.dex && """
                f"""echo 'vdhost_package = ""' >> {remote}/config.toml""")
        start = (f"cd {remote} && echo $$ >pid && export RUST_LOG=info && exec ./bin/phone-mcpd --mode shell "
                 f"--data-dir {remote} serve >test.log 2>&1")
        with process(*adb, "shell", "-n", start) as daemon:
            try:
                for _ in range(40):
                    if run(*adb, "shell", "-n",
                           f"if grep -q 'phone-mcpd listening' {remote}/test.log; then echo up; fi"):
                        break
                    time.sleep(0.1)
                else:
                    raise RuntimeError("temporary daemon startup timed out")
                require(daemon.poll() is None, "temporary daemon exited")
                if mcp_for:
                    serve_preview(work, uid, serial)
                    return
                forward = run(*adb, "forward", "tcp:0", f"tcp:{port}")
                require(forward.isdigit(), "bad forwarding port")
                for config in profiles.values() if managed else [cfg]:
                    config.write_text(config.read_text().replace(f"127.0.0.1:{port}", f"127.0.0.1:{forward}"))
                time.sleep(0.3)
                if gateway_only:
                    check_gateway(target, profiles)
                    return
                if agents:
                    check_agents(ctl, target, profiles, viewer)
                    return
                if live_preview:
                    show_live_preview(cfg)
                    return
                run(*ctl, "pause", "--auto-adb-forward=false", "--config", cfg)
                require(json.loads(run(*adb, "shell", "-n", f"cat {remote}/pauses.json"))["act_paused"],
                        "pause was not persisted")
                # This proxy uses only the disposable credentials generated above.
                # Keep the real desktop authentication prompt out of automated tests.
                with process(BIN / "phone-mcp-proxy", "stdio", "--config", cfg,
                             "--endpoint", "act", "--preview", "silent", "--no-biometric") as act:
                    require("result" in call(act, "initialize", INIT, 1), "Act initialization failed")
                    call(act, "notifications/initialized", {})
                    listing = dict(name="manage_capture_rules", arguments={"op": "list"})
                    blocked = call(act, "tools/call", listing, 2)
                    require("ACT_PAUSED_BY_USER" in json.dumps(blocked),
                            "paused Act session did not enforce the kill switch")
                    run(*ctl, "resume", "--auto-adb-forward=false", "--config", cfg)
                    reply = call(act, "tools/call", listing, 3)
                    require(reply.get("result", {}).get("content") and not reply["result"].get("isError"),
                            "Act session did not recover after resume")
                print("Isolated ADB pairing and signed pause/resume on a live Act session passed")
                check_http(work, cfg)
                if viewer:
                    status = subprocess.run([BIN / "phone-mcp-view", "--config", cfg,
                                             "--auto-exit-when-empty"], timeout=25)
                    require(status.returncode == 42, f"unexpected viewer exit {status.returncode}")
                    print("Native viewer detected the empty VD pool and exited with 42")
                with process(BIN / "phone-mcp-proxy", "stdio", "--config", cfg,
                             "--endpoint", "readonly") as proxy:
                    require("result" in call(proxy, "initialize", INIT, 1), "initialize failed")
                    call(proxy, "notifications/initialized", {})
                    tools = call(proxy, "tools/list", {}, 2)
                    require(tools.get("result", {}).get("tools"), "empty tool list")
                    clients = tomllib.loads((pki / "allowed_clients.toml").read_text())["clients"]
                    pin = next(c["sha384"] for c in clients if c["label"] == "client-readonly")
                    run(*ctl, "revoke", pin, *target, "--push")
                    time.sleep(1.2)
                    require("error" in call(proxy, "tools/list", {}, 3), "revoked session retained access")
                    run(*adb, "shell", "-n",
                        f"grep -q 'closing connection after client authorization change' {remote}/test.log")
                    run(*ctl, "resume", "--auto-adb-forward=false", "--config", cfg)
                    print("Live stdio revocation passed and the independent Act certificate still works")
            finally:
                if daemon.poll() is None:
                    run(*adb, "shell", "-n", f"cd {remote} && test -s pid && kill -TERM $(cat pid)")
                    daemon.wait(timeout=10)
    finally:
        try:
            if (forward and forward.isdigit()
                    and any(line.split() == [serial, f"tcp:{forward}", f"tcp:{port}"]
                            for line in run("adb", "forward", "--list").splitlines())):
                run(*adb, "forward", "--remove", "tcp:" + forward)
        finally:
            run(*adb, "shell", "-n", f"rm -rf {remote} && test ! -e {remote}")
            print("Temporary device data removed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--serial", default=os.environ.get("ANDROID_SERIAL"))
    parser.add_argument("--agents", action="store_true",
                        help="Test two independent agents on an isolated instance. Keep the phone unlocked")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--gateway-only", action="store_true",
                       help="Check two Gateway routes and ADB recovery without creating displays or unlocking")
    modes.add_argument("--viewer", action="store_true", help="Test viewer auto-exit on X11 or Wayland")
    modes.add_argument("--live-preview", action="store_true",
                       help="Open Calculator on a temporary private display with normal desktop authorization")
    modes.add_argument("--mcp-for", metavar="CLIENT_USER",
                       help="Run a temporary Act MCP session for a specific local Linux user")
    args = parser.parse_args()
    if args.mcp_for == "":
        parser.error("--mcp-for needs a client account")
    if args.agents and (args.live_preview or args.mcp_for or args.gateway_only):
        parser.error("--agents can only be combined with --viewer and --serial")

    def stop(*_):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGHUP, stop)
    try:
        with tempfile.TemporaryDirectory(prefix="pmcp-test-") as temp:
            test(args.serial or select_device(), Path(temp), args.viewer, args.live_preview,
                 args.mcp_for, args.agents, args.gateway_only)
    except KeyboardInterrupt:
        raise SystemExit(130)
    except (RuntimeError, OSError, ValueError, subprocess.SubprocessError) as error:
        raise SystemExit(str(error))
