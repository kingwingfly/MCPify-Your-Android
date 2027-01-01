#!/usr/bin/env python3
"""Offline Linux panel setup with disposable profiles and a local ADB stand-in."""
import hashlib
import inspect
import json
import os
import runpy
import socket
from concurrent.futures import ThreadPoolExecutor
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path
from unittest.mock import patch

from mcp_test import BIN, ROOT, require

gateway = runpy.run_path(ROOT / "scripts/test-gateway.py")
prepare, run = gateway["prepare"], gateway["run"]
PROXY = BIN / "phone-mcp-proxy"
SERIAL = "synthetic-panel-device"


def fake_adb():
    """Only submit and collect can reach the temporary shell-mode authority."""
    import json
    import os
    import shlex
    import sys
    from pathlib import Path

    args = sys.argv[1:]
    serial = os.environ["MOCK_SERIAL"]
    if args in (["get-serialno"], ["-s", serial, "get-serialno"]):
        print(os.environ.get("MOCK_RESOLVED", serial))
        return
    shell = os.environ.get("MOCK_FLAVOR") == "shell"
    if args == ["-s", serial, "shell", "dumpsys", "package", "io.local.phonebridge"]:
        print("Package [io.local.phonebridge]")
        if shell:
            print("android.permission.INTERNET")
        return
    if shell and args == ["-s", serial, "shell", "id", "-u"]:
        print(os.environ.get("MOCK_UID", "2000"))
        return
    with Path(os.environ["MOCK_CALLS"]).open("a") as log:
        log.write("shell\n")
    if len(args) != 5 or args[:4] != ["-s", serial, "shell", "-T"]:
        sys.exit(1)
    outer = shlex.split(args[4])
    if not shell and (len(outer) != 3 or outer[:2] != ["su", "-c"]):
        sys.exit(1)
    cmd = outer if shell else shlex.split(outer[2])
    home = "/data/local/tmp/phone_mcpd" if shell else "/data/adb/phone_mcpd"
    mode = "shell" if shell else "root"
    if cmd[:6] != [home + "/bin/phone-mcpd", "--mode", mode, "--data-dir", home, "authority"]:
        sys.exit(1)
    if len(cmd) != 11 or cmd[6] not in ("submit", "collect") or cmd[7:10] != ["--name", "usb", "--sha384"]:
        sys.exit(1)
    daemon = json.loads(os.environ["MOCK_DAEMON"])
    os.execv(daemon[0], daemon + cmd[5:])


def test_usb(root, daemon):
    pki = root / "usb/pki"
    profile = pki.parent / "proxy.toml"
    pending = pki / "usb.pending"
    calls = root / "calls"
    os.environ.update(MOCK_SERIAL=SERIAL, MOCK_CALLS=str(calls),
                      MOCK_DAEMON=json.dumps(list(map(str, daemon))))
    pair = [BIN / "phone-mcp-ctl", "--pki-dir", pki, "agent", "pair-usb", "--name", "usb"]
    run(*pair, "--check", "0" * 96, expect=False)
    require(not pki.exists() and not calls.exists(), "check created or submitted a request")
    with patch.dict(os.environ, MOCK_RESOLVED="different-handset"):
        run(*pair, "--serial", SERIAL, expect=False)
    require(not pki.exists() and not calls.exists(), "changed device received a pairing request")
    ready = run(*pair, "--serial", SERIAL)
    request = (pki / "request.json").read_bytes()
    digest = hashlib.sha384(request).hexdigest()
    require(ready.strip() == f"READY {digest}".encode(), "USB did not return the submitted digest")
    require((root / "phone/pki/pending/usb.json").read_bytes() == request, "wrong public request")
    require(pending.stat().st_mode & 0o777 == 0o600, "pending binding is not private")
    check = [*pair, "--check", digest]
    binding = pending.read_bytes()
    before = calls.read_bytes()
    run(*pair, "--check", "0" * 96, expect=False)
    run(*pair, "--collect", "--check", "0" * 96, expect=False)
    pending.unlink()
    run(*check, expect=False)
    require(calls.read_bytes() == before and not pending.exists(), "check bypassed request binding")
    pending.write_bytes(binding)
    pending.chmod(0o600)
    shell = os.environ.get("MOCK_FLAVOR") == "shell"
    with patch.dict(os.environ, MOCK_FLAVOR="root" if shell else "shell"):
        run(*check, expect=False)
        run(*pair, "--collect", expect=False)
    if shell:
        with patch.dict(os.environ, MOCK_UID="0"):
            run(*pair, expect=False)
    require(calls.read_bytes() == before, "authority changed during pairing")
    require(run(*check).strip() == b"UNAVAILABLE", "pending request was accepted")
    run(*pair, "--collect", expect=False)
    require(not profile.exists() and pending.is_file(), "unapproved pairing was installed or lost")
    run(*daemon, "authority", "decide", "--action", "reject", "--name", "usb", "--sha384", digest)
    require(run(*check).strip() == b"UNAVAILABLE" and not (root / "phone/pki/pending/usb.json").exists(),
            "check resurrected a rejected request")
    require(run(*pair, "--serial", SERIAL) == ready, "resubmission changed the request")
    run(*daemon, "authority", "decide", "--action", "approve", "--name", "usb", "--sha384", digest)

    before = calls.read_bytes()
    with patch.dict(os.environ, MOCK_SERIAL="other-device"):
        run(*check, expect=False)
        run(*check, "--collect", expect=False)
        run(*pair, "--collect", expect=False)
        run(*pair, expect=False)
    require(calls.read_bytes() == before, "request or grant sent to a different device")
    require(not profile.exists() and pending.is_file(), "device mismatch changed the pairing")
    require(run(*check).strip() == b"APPROVED", "approved grant was not recognized")
    require(not profile.exists() and pending.read_bytes() == binding, "probe installed credentials")
    run(*pair, "--collect", "--check", "0" * 96, expect=False)
    require(not profile.exists(), "wrong panel request collected the grant")
    run(*check, "--collect", "--serial", SERIAL)
    require(not pending.exists() and tomllib.loads(profile.read_text())["adb_serial"] == SERIAL,
            "approved profile was not bound to its device")
    require(not (pki / "ca.key").exists(), "phone authority key left the phone")
    original = profile.read_bytes()
    run(*pair, "--collect", expect=False)
    require(profile.read_bytes() == original, "repeated collection overwrote an installed profile")
    print("ADB submission, read-only checks, rejection, device and request binding, collection passed")


def test_configure(root):
    uid = os.geteuid()
    cfg = root / "gateway.toml"

    def configure(op, outcome="Ok", **fields):
        previous = cfg.read_bytes() if cfg.exists() else None
        data = json.dumps(dict(op=op, **fields)).encode() + b"\n"
        result = subprocess.run([PROXY, "configure", "--config", cfg], input=data,
                                capture_output=True, timeout=15, check=False)
        require(result.returncode == 0, f"{op} failed to answer")
        for marker in (str(root), SERIAL, "BEGIN", "invalid-profile", "client-act.key"):
            require(marker.encode() not in result.stdout + result.stderr, f"{op} leaked owner data")
        reply = json.loads(result.stdout)
        require(reply["outcome"] == outcome, f"{op} expected {outcome}, got {reply['outcome']}")
        if outcome != "Ok":
            require(reply["routes"] == [] and reply["export"] is None, "error leaked profile details")
        if outcome != "Ok" or op in ("list", "export"):
            require((cfg.read_bytes() if cfg.exists() else None) == previous, f"{op} changed config")
        return reply

    def check_export(route, roles):
        name = route["name"]
        export = json.loads(configure("export", route=name)["export"])
        servers = {f"phone-{name}-{role}": {
            "command": str(PROXY.resolve()),
            "args": ["connect", "--owner-uid", str(uid), "--route", name, "--endpoint", role],
        } for role in roles}
        require(export == {"mcpServers": servers}, "export leaked details or included wrong roles")
        cmd = [PROXY, "gateway", "--config", cfg, "--print-for", str(route["client_uid"])]
        for client in ("json", "agy", "cursor", "gemini"):
            require(json.loads(run(*cmd, "--client", client)) == export, f"wrong {client} export")
        typed = {name: dict(server, type="stdio") for name, server in servers.items()}
        for client, key in (("claude", "mcpServers"), ("vscode", "servers")):
            require(json.loads(run(*cmd, "--client", client)) == {key: typed}, f"wrong {client} export")
        local = {name: {"type": "local", "command": [server["command"], *server["args"]]}
                 for name, server in servers.items()}
        require(json.loads(run(*cmd, "--client", "opencode")) == {"mcp": {"servers": local}},
                "wrong OpenCode v2 export")
        codex = tomllib.loads(run(*cmd, "--client", "codex").decode())
        expected = {key: dict(value, tool_timeout_sec=150) if key.endswith("-act") else value
                    for key, value in servers.items()}
        require(codex == {"mcp_servers": expected}, "wrong Codex export or Act timeout")
        binding_id = "b:" + "a"*32
        selected = [*cmd, "--route", name, "--default-subscription", binding_id]
        agy = json.loads(run(*selected, "--client", "agy"))["mcpServers"]
        for key, server in servers.items():
            require(agy[key] == dict(server, args=[*server["args"], "--default-subscription", binding_id]),
                    "subscription export modified the route or opted in to confirmation")
        if route["act"]:
            opt_in = tomllib.loads(run(*selected, "--client", "codex", "--ack-after-summary").decode())
            for key, server in expected.items():
                require(opt_in["mcp_servers"][key] == dict(server, args=[*agy[key]["args"], "--ack-after-summary"]),
                        "progress opt-in must reach exactly the selected pair")
        else:
            run(*selected, "--ack-after-summary", expect=False)
        run(*cmd, "--default-subscription", "daily", expect=False)
        run(*cmd, "--route", name, "--ack-after-summary", expect=False)
        for invalid in ("wrong name", "b:bad", "offline"):
            run(*cmd, "--route", name, "--default-subscription", invalid, expect=False)

        # A name is resolved once during export. Afterwards only the stable
        # selector is given to the connector, including for non-ASCII names.
        def lookup(server, entries):
            peer, _ = server.accept()
            with peer, peer.makefile("rb") as stream:
                peer.settimeout(5)
                request = json.loads(stream.readline(1024))
                require(request == {"op":"subscriptions", "route":name, "client_uid":route["client_uid"]},
                        "binding lookup was not scoped to the selected route")
                peer.sendall(json.dumps({"subscriptions":entries}).encode() + b"\n")

        digest = hashlib.sha384(os.fsencode(cfg.resolve())).hexdigest()[:32]
        entry = dict(binding_id=binding_id, name="项目日报", paused=False, pending=0, last_ack_ms=None, gap=False)
        with socket.socket(socket.AF_UNIX) as server, ThreadPoolExecutor(1) as workers:
            server.settimeout(5)
            server.bind(f"\0io.local.phonemcp.panel.v1.{uid}.{digest}")
            server.listen()
            for entries, valid in [([entry], True), ([dict(entry, paused=True)], False),
                                   ([entry, dict(entry, name="其他")], False)]:
                check = workers.submit(lookup, server, entries)
                result = run(*cmd, "--route", name, "--default-subscription", entry["name"], expect=valid)
                check.result()
                if valid:
                    require(json.loads(result)["mcpServers"] == agy, "export retained a reusable label")
        require(json.loads(run(*cmd)) == export, "client preferences changed the base export")
        patch = run(*cmd, "--client", "dsh").decode()
        require(patch.startswith("- insert:\n") and patch.count("toolCallTimeoutMs: 150000") == route["act"],
                "wrong DSH patch or Act timeout")
        for field, values in (("serverName", list(servers)), ("command", [v["command"] for v in servers.values()]),
                              ("args", [v["args"] for v in servers.values()])):
            entries = [json.loads(line.split(": ", 1)[1]) for line in patch.splitlines()
                       if line.strip().startswith(field + ": ")]
            require(sorted(entries) == sorted(values), f"wrong DSH {field}")
        run(*cmd, "--client", "unknown", expect=False)

    usb = {"name": "usb", "profile": "usb/proxy.toml", "client_uid": uid + 1,
           "adb": True, "act": False, "auto_renew": False}
    other = {"name": "observer", "profile": "observer/proxy.toml", "client_uid": uid,
             "adb": False, "act": False, "auto_renew": False}
    require(configure("list")["routes"] == [], "initial list not empty")
    require(configure("save_route", route=usb)["routes"] == [usb], "could not create USB route")
    require(cfg.stat().st_mode & 0o777 == 0o600, "gateway config is not private")
    initial = cfg.read_text().replace('"readonly"', '"readonly" # route permission')
    cfg.write_text('# keep this comment\n' + initial + f'serial = "{SERIAL}"\n')
    configure("save_route", route=other)
    edited = dict(usb, name="paired", act=True, auto_renew=True, lan_discovery=True,
                  lan_fallback="192.168.16.42")
    configure("save_route", original="usb", route=edited)
    require(configure("list")["routes"] == [edited, other], "edit lost route details")
    raw = cfg.read_text()
    require("# keep this comment" in raw and '"act" # route permission' in raw, "edit lost comments")
    require(tomllib.loads(raw)["route"][0]["serial"] == SERIAL, "edit lost ADB serial")
    require(tomllib.loads(raw)["route"][0]["lan_fallback"] == edited["lan_fallback"],
            "owner-entered fallback missing")
    for bad in ("127.0.0.1", "203.0.113.1", "169.254.1.1", "0.0.0.0"):
        configure("save_route", "ProfileRejected", original="paired", route=dict(edited, lan_fallback=bad))
    for bad in ("localhost", "192.168.16.42:8765", "192.168.16.0/24", "::1"):
        cfg.write_text(raw.replace(edited["lan_fallback"], bad))
        run(PROXY, "gateway", "--config", cfg, "--check", expect=False)
    cfg.write_text(raw)
    run(PROXY, "gateway", "--config", cfg, "--check")
    check_export(edited, ["readonly", "act"])
    check_export(other, ["readonly"])
    alias = dict(edited, lan_fallback="test-phone.lab")
    configure("save_route", original="paired", route=alias)
    require(configure("list")["routes"] == [alias, other], "owner alias did not round-trip")
    check_export(alias, ["readonly", "act"])
    configure("save_route", original="paired", route=edited)
    run(PROXY, "gateway", "--config", cfg, "--client", "agy", expect=False)
    print("All client exports preserved UID, roles, stdio arguments and approval timeouts")
    binding = root / "usb/desktop-client.uid"
    require(not binding.exists(), "offline edits unexpectedly bound a client UID")
    binding.write_text(str(uid + 1))
    binding.chmod(0o600)
    configure("save_route", "Duplicate", route=edited)
    configure("save_route", "Duplicate", original="paired", route=dict(edited, name="observer"))
    configure("save_route", "ProfileRejected", route=dict(edited, name="duplicate-profile"))
    configure("save_route", "InvalidRoute", original="paired", route=dict(edited, client_uid=0))
    configure("save_route", "ProfileRejected", original="paired", route=dict(edited, client_uid=uid))
    configure("save_route", "ProfileRejected", original="paired",
              route=dict(edited, profile=str(root / "invalid-profile")))
    configure("save_route", "InvalidRoute", original="paired", route=dict(edited, profile="invalid-profile\n"))
    configure("export", "UnknownRoute", route="missing")
    configure("save_route", original="paired", route=dict(edited, adb=False))
    require(configure("list")["routes"][0]["lan_discovery"], "direct edit lost LAN fallback")
    require("serial" not in tomllib.loads(cfg.read_text())["route"][0], "direct route kept ADB serial")
    configure("save_route", original="paired", route=dict(edited, lan_fallback=None))
    require("lan_fallback" not in tomllib.loads(cfg.read_text())["route"][0], "fallback did not clear")
    require(configure("remove_route", route="paired")["routes"] == [other], "wrong route removed")
    configure("remove_route", "UnknownRoute", route="paired")
    require(configure("remove_route", route="observer")["routes"] == [], "last route not removed")
    require(configure("save_route", route=usb)["routes"] == [usb], "empty config could not be reused")
    print("Offline route editing, UID and profile checks, private exports and removal passed")


if __name__ == "__main__":
    require(os.geteuid() != 0, "run as a non-root desktop account")
    with tempfile.TemporaryDirectory(prefix="prism-panel-") as tmp:
        root = Path(tmp).resolve()
        mock = root / "bin"
        mock.mkdir(mode=0o700)
        adb = mock / "adb"
        adb.write_text(f"#!{sys.executable}\n" + inspect.getsource(fake_adb) + "\nfake_adb()\n")
        adb.chmod(0o700)
        # No fallback to host tools. All other executables have explicit paths.
        with patch.dict(os.environ, PATH=str(mock), HOME=str(root)):
            daemon, _ = prepare(root, "phone", ["observer"], BIN)
            test_usb(root, daemon)
            noroot = root / "noroot"
            noroot.mkdir(mode=0o700)
            with patch.dict(os.environ, MOCK_FLAVOR="shell"):
                second, _ = prepare(noroot, "phone", ["observer"], BIN)
                test_usb(noroot, second)
            test_configure(root)
