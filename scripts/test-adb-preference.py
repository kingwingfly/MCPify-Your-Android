#!/usr/bin/env python3
"""Exercise Gateway USB preference with fake ADB, real mTLS and two loopback phones."""
import inspect
import json
import os
import runpy
import secrets
import sys
import tempfile
import time
import tomllib
from contextlib import ExitStack
from pathlib import Path
from unittest.mock import patch

from mcp_test import BIN, INIT, ROOT, Relay, call, panel, process, require

helpers = runpy.run_path(ROOT / "scripts/test-gateway.py")
prepare, run, start = (helpers[key] for key in ("prepare", "run", "start"))
USB = "synthetic-handset"
WIFI = "192.0.2.8:44001"


def fake_adb():
    import json
    import sys
    from pathlib import Path

    path = Path(__file__).with_name("devices.json")
    state = json.loads(path.read_text())
    ports, devices, mappings = state["ports"], state["devices"], state["mappings"]
    args = sys.argv[1:]
    if args == ["-d", "get-serialno"]:
        choices = [s for s in devices if ":" not in s]
        if len(choices) != 1:
            sys.exit(1)
        print(choices[0])
    elif args == ["devices", "-l"]:
        print("List of devices attached")
        for serial in devices:
            print(serial, "device", "usb:2-1" if ":" not in serial else "product:demo")
    elif args == ["forward", "--list"]:
        for port, (serial, remote) in mappings.items():
            print(serial, "tcp:" + port, remote)
    elif args[0] == "-s" and args[1] in devices:
        serial = args[1]
        if args[2:] == ["shell", "-n", "getprop", "ro.serialno"]:
            print(devices[serial])
        elif args[2] == "forward":
            if args[3] == "--remove":
                port = args[4].removeprefix("tcp:")
                if mappings[port][0] != serial:
                    sys.exit(1)
                del mappings[port]
            else:
                if args[3] == "--no-rebind":
                    port = args[4].removeprefix("tcp:")
                elif args[3] == "tcp:0":
                    port = next(p for p in ports if p not in mappings)
                    print(port)
                else:
                    sys.exit(1)
                if port in mappings or port not in ports or serial != state["expected"]:
                    sys.exit(1)
                mappings[port] = [serial, args[-1]]
            path.write_text(json.dumps(state))
        else:
            sys.exit(1)
    else:
        sys.exit(1)


def test(root, stack):
    require(os.geteuid() != 0, "run as a desktop account")
    good = prepare(root, "phone", ["primary"], BIN)
    other = prepare(root, "other", ["sibling"], BIN)
    for daemon in (good, other):
        start(stack, daemon)
    relay = Relay(stack, ("127.0.0.1", 0), good[1])

    adb = root / "adb"
    adb.write_text(f"#!{sys.executable}\n" + inspect.getsource(fake_adb) + "\nfake_adb()\n")
    adb.chmod(0o700)
    stack.enter_context(patch.dict(os.environ, PATH=str(root) + os.pathsep + os.environ["PATH"]))
    state = root / "devices.json"
    ports = [str(good[1]), str(relay.server_address[1])]
    unrelated = {"1200": ["other", "tcp:1234"]}

    def select_devices(devices, expected, *, wrong=False, mappings=unrelated):
        state.write_text(json.dumps(dict(devices=devices, expected=expected, mappings=mappings,
                                         ports=[str(other[1])] if wrong else ports)))

    def forwarded():
        return json.loads(state.read_text())["mappings"]

    name = "usb-" + secrets.token_hex(5)
    proxy = BIN / "phone-mcp-proxy"
    cfg = root / "gateway.toml"
    cfg.touch(mode=0o600)
    cfg.write_text(f'''[[route]]
name = "{name}"
profile = "primary/proxy.toml"
transport = "adb"
serial = "{WIFI}"
access = "act"
# Preserve sibling
[[route]]
name = "{name}-other"
profile = "sibling/proxy.toml"
transport = "direct"
''')
    gateway = [proxy, "gateway", "--config", cfg]
    command = [*gateway, "--prefer-usb", name]
    before = cfg.read_text()
    exports = run(*gateway, "--print-for", str(os.geteuid()))
    select_devices({USB: USB, "extra": "extra"}, USB)
    run(*command, expect=False)
    select_devices({USB: USB}, USB, wrong=True)
    run(*command, expect=False)
    require(cfg.read_text() == before and forwarded() == unrelated, "failed binding changed state")
    both = {WIFI: USB, USB: USB}
    select_devices(both, USB)
    run(*command)
    after = cfg.read_text()
    expected = tomllib.loads(before)
    expected["route"][0]["usb_serial"] = USB
    require(tomllib.loads(after) == expected and "# Preserve sibling" in after, "wrong route edit")
    require(cfg.stat().st_mode & 0o777 == 0o600 and forwarded() == unrelated, "unsafe binding")
    require(exports == run(*gateway, "--print-for", str(os.geteuid())), "client export changed")

    def connect(expected, role):
        with process(proxy, "connect", "--route", name, "--endpoint", role) as conn:
            require("result" in call(conn, "initialize", INIT, 1), "MCP connection failed")
            call(conn, "notifications/initialized", {})
            require("result" in call(conn, "tools/list", {}, 2), "MCP discovery failed")
            rows = panel(cfg, "clients", name, client_uid=os.geteuid())
            link = rows[-1]["link"]
            require(rows[-1]["role"] == role and link["phase"] == "online"
                    and link["path"] == {"adb": "Usb" if expected == USB else "Wireless"}
                    and link["setup_ms"] > 0 and USB not in str(rows) and "192.0.2." not in str(rows),
                    "incorrect or identifying link on the live MCP session")
        active = forwarded()
        require(len(active) == 2 and active["1200"] == unrelated["1200"], "unrelated forward changed")
        port = next(p for p in active if p != "1200")
        require(active[port][0] == expected, "wrong transport selected")
        return port

    def check_link(expected, issue=None):
        panel(cfg, "refresh", name)
        for _ in range(100):
            row = next(r for r in panel(cfg)["routes"] if r["name"] == name)
            if not row["checking"]:
                break
            time.sleep(.05)
        require(row["usb_preferred"] and not row["checking"] and row.get("adb_link") == expected
                and not row["using_lan"] and row.get("issue") == issue,
                "wrong ADB link on the authenticated status probe")
        require(USB not in str(row) and "192.0.2." not in str(row), "ADB target leaked into panel status")

    with process(*gateway, "--headless") as service:
        for _ in range(100):
            require(service.poll() is None, "Gateway exited")
            if (root / "primary/desktop-client.uid").exists():
                break
            time.sleep(.03)
        first = connect(USB, "readonly")
        check_link("Usb")
        # Unplugging removes the USB mapping. A recycled address belongs to a different phone.
        new = "192.0.2.9:44002"
        select_devices({WIFI: "different", new: USB}, new)
        require(connect(new, "act") == first, "vacant local port was not reused")
        check_link("Wireless")
        # Plug USB back in with the wireless forward still present.
        select_devices({new: USB, USB: USB}, USB, mappings=forwarded())
        second = connect(USB, "readonly")
        require(second != first, "live forward was rebound")
        require(connect(USB, "act") == second, "route did not share the verified mapping")
        saved = forwarded()
        select_devices({}, None, mappings=saved)
        check_link(None, "Adb")
        select_devices(both, USB, mappings=saved)
        check_link("Usb")
    require(forwarded() == unrelated, "shutdown leaked a forward")
    print("USB priority, wireless fallback, changed address, pin rejection and cleanup passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="prism-adb-") as tmp, ExitStack() as stack:
        test(Path(tmp), stack)
