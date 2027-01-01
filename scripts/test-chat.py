"""Isolated owner handback through a real Manager, daemon, Gateway and offline AVD app."""

import argparse
import hashlib
import itertools
import json
import os
import re
import secrets
import shlex
import shutil
import subprocess
import tempfile
import time
import tomllib
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path
from xml.etree import ElementTree

from chat_client import metric, run_model, verify_flow
from emulator_agent import CLOCK
from emulator_input import CHAT, CHAT_APK
from emulator_manager import navigate
from emulator_sdk import CACHE, GuestCommandError, emulator, prepare
from mcp_test import BIN, INIT, ROOT, call, panel, process, require

PROXY = BIN / "phone-mcp-proxy"


def digest(data):
    return hashlib.sha384(data).hexdigest()


class ChatGuest:
    def __init__(self, guest, home, *, shell_owner=False):
        self.mode = "shell" if shell_owner else "root"
        self.sh = "sh -c " if shell_owner else "su 0 sh -c "
        self.service = "phone-mcpd" if shell_owner else "chat"
        self.guest = guest
        self.home = home
        self.route = "chat" + secrets.token_hex(6)
        self.base = "/data/local/tmp/prism_" + self.route

    def admin(self, command, data=b""):
        self.guest.verify()
        result = subprocess.run(
            ["adb", "-s", self.guest.serial, "shell", "-T", self.sh + shlex.quote(command)],
            timeout=20,
            input=data,
            check=False,
            capture_output=True,
        )
        require(result.returncode == 0, "Failed to configure disposable guest")
        return result.stdout

    def install_service(self, *, with_chat=True):
        g = self.guest
        g.verify()
        uid = "2000" if self.mode == "shell" else "0"
        require(self.admin("getprop ro.build.type; id -u").decode().splitlines() == ["userdebug", uid], "Unexpected AVD")
        flavor = "noroot" if self.mode == "shell" else "root"
        manager = ROOT / f"phone-bridge/dist/phone-bridge-{flavor}.apk"
        g.shell(
            "input keyevent KEYCODE_WAKEUP; wm dismiss-keyguard; input keyevent KEYCODE_HOME; "
            "settings put system screen_off_timeout 1800000; settings put global animator_duration_scale 0; "
            "settings put global transition_animation_scale 0; settings put global window_animation_scale 0"
        )
        require(b"Success" in g.adb("install", "-g", manager), "Manager install failed")
        if with_chat:
            require(b"Success" in g.adb("install", CHAT_APK), "Chat fixture install failed")
        base = self.base
        self.admin(f"""umask 077; mkdir -p {base}/bin; echo 'vdhost_package = ""' >{base}/config.toml""")
        for name, src in (
            ("phone-mcpd", CACHE / "phone-mcpd"),
            ("chat", CACHE / "chat-guest"),
            ("shell_helper.dex", ROOT / "phone-vd-host/dist/shell_helper.dex"),
        ):
            g.verify()
            g.adb("push", src, f"{base}-{name}")
            dest = f"{base}/bin/{name}"
            mode = "444" if name.endswith(".dex") else "700"
            owner = f"chown 0:0 {dest} && " if self.mode == "root" else ""
            self.admin(f"mv {base}-{name} {dest} && {owner}chmod {mode} {dest}")
        daemon = f"{base}/bin/phone-mcpd --mode {self.mode} --data-dir {base} "
        self.admin(daemon + "authority init")
        self.admin(daemon + "peer-cert --peer bridge --apk-sha384 " + digest(manager.read_bytes()))
        if self.mode == "shell":
            g.shell("am start -W -n io.local.phonebridge/.MainActivity >/dev/null")
            navigate(g, 780)
            g.shell("input tap 249 1448; sleep .5")
            self.admin(daemon + "import-noroot-key --peer bridge --from-clipboard")
            g.shell("input keyevent KEYCODE_HOME")
        return daemon

    def enroll(self, daemon, name, profile):
        require(re.fullmatch(r"[a-z][a-z0-9-]{0,31}", name), "Invalid fixture name")
        ctl = [BIN / "phone-mcp-ctl", "--pki-dir", profile / "pki", "agent"]
        subprocess.run([*ctl, "request", "--name", name], check=True, timeout=20, capture_output=True)
        req = (profile / "pki/request.json").read_bytes()
        grant = self.admin(daemon + "authority approve --name " + shlex.quote(name) + " --sha384 " + digest(req), req)
        bundle = profile / "grant.json"
        bundle.write_bytes(grant)
        subprocess.run(
            [*ctl, "install", "--grant", bundle, "--sha384", digest(grant)],
            check=True,
            timeout=20,
            capture_output=True,
        )

    def install(self, scripted, viewer):
        daemon = self.install_service()
        self.enroll(daemon, "prism-test", self.home / "chat")
        clients = tomllib.loads(self.admin(f"cat {self.base}/pki/allowed_clients.toml").decode())["clients"]
        (pin,) = [c["sha384"] for c in clients if c["role"] == "act"]
        # Exercise the app session on the scripted route. Only the owner types
        # in this fixture. The opt-in model workflow keeps its nine Act tools.
        extra = "deny" if scripted else "auto"
        rules = {
            "launch": "session" if scripted else "auto",
            "tap": "auto",
            "unidentified_tap": "session" if scripted and not viewer else "auto",
            "swipe": extra,
            "key": extra,
            "text": extra,
            "submit": "auto",
            "destroy": "auto",
        }
        policy = {
            "packages": [CHAT],
            "approval": "phone",
            "display_access": "control",
            "acknowledge": False,
            "permissions": {
                "apps": {CHAT: rules},
                "progress": "deny",
                "bindings": {},
                "viewer": "view" if viewer else "off",
                "viewer_destroy": False,
            },
        }
        self.admin(
            daemon + "authority policy --set-approval --name prism-test --sha384 " + pin,
            json.dumps(policy).encode(),
        )

    def service_pid(self):
        # A non-dumpable daemon hides /proc/PID/exe from shell. Verify the
        # absolute executable in argv[0] against this guest's random directory.
        return (f'pid=$(cat {self.base}/test.pid) && '
                f'test "$(tr \'\\000\' \'\\n\' </proc/$pid/cmdline | head -1)" = '
                f'"{self.base}/bin/{self.service}" || exit 1')

    def health(self):
        return json.loads(self.admin(f"cat {self.base}/run/health.json"))

    def start_phone(self, stack, client, *, viewer=False, forward=True):
        self.install(scripted=not client, viewer=viewer)
        return self.serve_phone(stack, forward=forward)

    def serve_phone(self, stack, *, forward=True):
        g = self.guest
        g.verify()
        cli = ["adb", "-s", g.serial, "shell", "-T"]
        if self.mode == "shell":
            # Only --chat needs the test-only protected package list. Both
            # binaries use the real shell UID, SELinux domain and app_process.
            args = ("--exact android::tests::chat_guest --ignored --nocapture"
                    if self.service == "chat" else f"--mode shell --data-dir {self.base} serve")
            cmd = f"cd {self.base} && echo $$ >test.pid && exec {self.base}/bin/{self.service} {args} >test.log 2>&1"
            daemon = stack.enter_context(process(*cli, cmd))
            worker = None
        else:
            # AOSP userdebug lacks Magisk's shell context switch. Keep the worker under
            # real adbd shell UID 2000. Only the ignored x86 test accepts these pipes.
            cmd = (
                f"cd {self.base} && echo $$ >test.pid && exec {self.base}/bin/chat --exact android::tests::chat_guest --ignored "
                "--nocapture 3<&0 4>&1 </dev/null >test.log 2>&1"
            )
            daemon = stack.enter_context(process(*cli, self.sh + shlex.quote(cmd)))
            dex = "/data/local/tmp/phone_mcpd_ro/shell_helper.dex"
            worker_cmd = (
                f"while ! test -r {dex}; do sleep .1; done; "
                f"CLASSPATH={dex} exec app_process64 /system/bin io.local.vdhost.ShellHelper worker"
            )
            worker = stack.enter_context(
                subprocess.Popen(
                    [*cli, worker_cmd], stdin=daemon.stdout, stdout=daemon.stdin, stderr=subprocess.DEVNULL
                )
            )
            stack.callback(worker.terminate)
            daemon.stdin.close()
            daemon.stdout.close()
        for _ in range(50):
            require(daemon.poll() is None and (worker is None or worker.poll() is None), "Guest service exited")
            if self.admin(f"grep -c 'phone-mcpd listening' {self.base}/test.log || true").strip() == b"1":
                break
            time.sleep(0.2)
        else:
            raise RuntimeError("Guest daemon startup timed out")
        g.shell(
            "am start -W -n io.local.phonebridge/.MainActivity >/dev/null; sleep .6; input keyevent KEYCODE_HOME"
        )
        for _ in range(30):
            if self.health()["bridge_connected"]:
                break
            time.sleep(0.4)
        else:
            raise RuntimeError("Manager not connected")
        if not forward:
            return
        port = g.adb("forward", "tcp:0", "tcp:8765").decode().strip()
        require(port.isdigit(), "Missing AVD forward")
        stack.callback(self.remove_forward, port)
        return port

    def gateway(self, stack, port):
        profile = self.home / "chat/proxy.toml"
        raw = profile.read_text()
        require("127.0.0.1:8765" in raw, "Unexpected local target")
        profile.write_text(raw.replace("127.0.0.1:8765", "127.0.0.1:" + port))
        config = self.home / "gateway.toml"
        config.write_text(
            f'[[route]]\nname="{self.route}"\nprofile="chat/proxy.toml"\naccess="act"\ntransport="direct"\n'
        )
        config.chmod(0o600)
        gateway = stack.enter_context(process(PROXY, "gateway", "--config", config, "--headless"))
        for _ in range(30):
            require(gateway.poll() is None, "Temporary Gateway exited")
            try:
                routes = panel(config)["routes"]
            except ConnectionRefusedError:
                time.sleep(0.2)
                continue
            require([row["name"] for row in routes] == [self.route], "Unexpected test route")
            break
        else:
            raise RuntimeError("Temporary Gateway not ready")
        return gateway, config

    def start(self, stack, client):
        self.service = "chat"
        self.port = self.start_phone(stack, client)
        self.gateway(stack, self.port)
        if not client:
            actions = {"manage_virtual_display", "launch_app", "handoff", "tap", "batch"}
            self.act = self.connect(stack, "act", actions)
            self.other = self.connect(stack, "act", actions)
            self.read = self.connect(stack, "readonly", {"get_screen_tree", "get_screen_image", "wait_for"})
            self.needs_approval = True
            self.pairing_alert(approve=False)
            self.pairing_alert(approve=True)

    def pairing_alert(self, *, approve):
        """Exercise the separate ADB submitter while the signed Manager is in the background."""
        name = "prism-new" if approve else "prism-candidate"
        pki = self.home / name / "pki"
        subprocess.run(
            [BIN / "phone-mcp-ctl", "--pki-dir", pki, "agent", "request", "--name", name],
            check=True, timeout=20, capture_output=True,
        )
        data = (pki / "request.json").read_bytes()
        self.decide_pairing(name, data, approve=approve)

    def decide_pairing(self, name, data, *, approve, keep=False):
        authority = f"{self.base}/bin/phone-mcpd --mode {self.mode} --data-dir {self.base} authority"
        identity = f"--name {name} --sha384 {digest(data)}"
        shell = self.guest.shell

        def wait_for_alert(present):
            for _ in range(40):
                if ("|io.local.phonebridge|0|" in shell("cmd notification list")) == present:
                    return
                time.sleep(.2)
            raise RuntimeError("Pairing alert did not follow the pending list")

        wait_for_alert(False)
        self.admin(f"{authority} submit {identity}", data)
        wait_for_alert(True)
        shell("cmd statusbar expand-notifications; sleep .7")
        rows = [(k, b) for k, pkg, b in self.items() if pkg == "com.android.systemui"]
        require(not any(name in k or digest(data)[:12] in k for k, _ in rows), "Pairing details on alert")
        cards = [bounds for k, bounds in rows if k == "pairing request"]
        require(len(cards) == 1, "Expected one private pairing alert")
        x, y, r, b = cards[0]
        require(0 <= x < r <= 900 and 0 <= y < b <= 1860, "Unexpected pairing alert bounds")
        shell(f"input tap {(x + r) // 2} {(y + b) // 2}")
        # SystemUI hands focus over before WebView publishes its accessibility
        # tree. Allow time between UiAutomation connections. Never repeat the tap.
        for _ in range(30):
            if "io.local.phonebridge" in shell("dumpsys window | grep mCurrentFocus || true"):
                break
            time.sleep(.3)
        else:
            raise RuntimeError("Pairing alert did not open Manager")
        labels = {}
        for _ in range(4):
            try:
                labels = {k: b for k, pkg, b in self.items() if pkg == "io.local.phonebridge"}
            except GuestCommandError:
                # Opening a cold WebView can outlast the first XML dump.
                time.sleep(1.5)
                continue
            if {"requests", name, "approve"} <= labels.keys() and any(
                    label.startswith("pair only") for label in labels):
                break
            time.sleep(1.5)
        else:
            raise RuntimeError("Pairing alert did not open the pending request. Visible controls " + str(
                sorted({"requests", "agents", "identities", "settings", "remote", "approve", "pair only",
                        "overview", "decline", "phone service"} & labels.keys())))

        def tap(bounds):
            x, y, right, bottom = bounds
            require(0 <= x < right <= 900 and 0 <= y < bottom <= 1860, "Invalid decision bounds")
            self.guest.verify()
            shell(f"input tap {(x + right) // 2} {(y + bottom) // 2}; sleep .7")

        # Make the decision through the real signed Manager. Re-check the
        # complete fingerprint in the confirmation sheet before tapping once.
        tap(labels["approve" if approve else "decline"])
        for _ in range(4):
            review = [(k, b) for k, pkg, b in self.items() if pkg == "io.local.phonebridge"]
            confirms = [bounds for key, bounds in review if key == "confirm"]
            if (len(confirms) == 1 and any(name in key for key, _ in review)
                    and any("".join(key.split()) == digest(data) for key, _ in review)):
                break
            time.sleep(.5)
        else:
            raise RuntimeError("Manager did not present the expected request")
        tap(confirms[0])
        wait_for_alert(False)
        clients = tomllib.loads(self.admin(f"cat {self.base}/pki/allowed_clients.toml").decode())["clients"]
        leaves = [c for c in clients if c["label"] == name]
        if approve:
            raw = self.admin(f"{authority} collect {identity}")
            grant = json.loads(raw)
            require(grant["name"] == name and grant["request_sha384"] == digest(data), "Wrong grant")
            require(len(leaves) == 2 and all(
                c["policy"]["packages"] == [] and c["policy"]["display_access"] == "off"
                and not c["policy"]["acknowledge"] and not c["policy"].get("shared_threads")
                for c in leaves), "Pair only opened access")
            (pin,) = [c["sha384"] for c in leaves if c["role"] == "act"]
            if keep:
                shell("input keyevent KEYCODE_HOME")
                return raw, pin
            self.check_app_picker(new_identity=name)
            self.check_app_request(name, raw)
            self.admin(f"{authority} decide --action revoke --name {name} --sha384 {pin}")
            remaining = tomllib.loads(self.admin(f"cat {self.base}/pki/allowed_clients.toml").decode())
            require(len(remaining["app_catalog"]["assignments"]) == 1, "Revoked assignment persisted")
            print("PASS  Manager confirmed a shared app policy. Revocation preserved the original assignment")
        else:
            require(not leaves, "Declined pairing installed an identity")
            print("PASS  ADB pairing alert opened Manager for review and cleared on rejection")
            self.check_app_picker()
        shell("input keyevent KEYCODE_HOME")

    def check_app_request(self, name, grant):
        """Only the second identity on the disposable phone can ask for DeskClock."""
        self.guest.verify()
        self.guest.shell("input keyevent KEYCODE_HOME; sleep .5")
        profile = self.home / name
        bundle = profile / "grant.json"
        bundle.write_bytes(grant)
        subprocess.run([BIN / "phone-mcp-ctl", "--pki-dir", profile / "pki", "agent", "install",
                        "--grant", bundle, "--sha384", digest(grant)], check=True, timeout=20, capture_output=True)
        config = profile / "proxy.toml"
        raw = config.read_text()
        require("127.0.0.1:8765" in raw, "Unexpected local target")
        config.write_text(raw.replace("127.0.0.1:8765", "127.0.0.1:" + self.port))
        seq = itertools.count(1)
        with ExitStack() as stack:
            def connect(role):
                client = stack.enter_context(process(PROXY, "stdio", "--config", config, "--endpoint", role,
                                                     "--preview", "silent"))
                require("result" in call(client, "initialize", INIT, next(seq)), "Request fixture initialize")
                call(client, "notifications/initialized", {})
                tools = call(client, "tools/list", {}, next(seq))["result"]["tools"]
                require(any(t["name"] == "request_app_access" for t in tools) == (role == "act"),
                        "App requests must be Act only")
                return client

            def tool(client, method, *, denied=None, **args):
                # Act connections using one certificate share the 30/minute budget.
                # Pace the fixture even when the VM answers instantly. Never replay a call.
                if client is not reader:
                    time.sleep(2.1)
                reply = call(client, "tools/call", {"name": method, "arguments": args}, next(seq), timeout=65)
                require("HTTP 429" not in json.dumps(reply), "App request fixture hit the Act rate limit")
                error = "error" in reply or reply.get("result", {}).get("isError")
                if denied:
                    require(error, f"Expected refusal for {method}")
                    require(denied in json.dumps(reply), f"Missing {denied} refusal for {method}")
                    return
                require(not error, f"Temporary access failed at {method}")
                return json.loads(reply["result"]["content"][0]["text"])

            first, other, reader = connect("act"), connect("act"), connect("readonly")
            manage, request = "manage_virtual_display", "request_app_access"
            for pkg in (CHAT, "io.local.phonebridge"):
                tool(first, request, package=pkg, actions=["launch"], reason="test", denied="APP_NOT_REQUESTABLE")
            tool(first, manage, op="create", package=CLOCK, denied="request_app_access")
            with ThreadPoolExecutor(max_workers=1) as executor:
                future = executor.submit(self.action, "allow 10 min", "temporary app access", name)
                approval = tool(first, request, package=CLOCK, actions=["launch", "destroy"], reason="Read test clock")
                future.result()
            require(approval["actions"] == ["launch", "destroy"] and not approval["launched"], "Wrong temporary actions")
            tool(other, manage, op="create", package=CLOCK, denied="request_app_access")
            launch = tool(first, manage, op="create", package=CLOCK, width=720, height=1280, dpi=300, observe="tree_or_image")
            did = launch["virtual_display"]["display_id"]
            require(did > 0, "Missing temporary display")
            status = dict(op="status", display_id=did, package=CLOCK, observe="tree_or_image")
            observed = tool(first, manage, **status)
            require(observed["launch"]["ready"], "Clock did not reach the foreground")
            require(observed.get("screen", {}).get("foreground_pkg") == CLOCK, "Temporary screen missing")
            tool(other, manage, **status, denied="TEMPORARY_APP_ACCESS_REQUIRED")
            tool(reader, "get_screen_tree", display_id=did, denied="APP_NOT_ALLOWED")
            tool(first, "press_key", display_id=did, key="back", denied="ACTION_NOT_ALLOWED")
            tool(first, manage, op="destroy", display_id=did)
            print("PASS  Scoped DeskClock request, phone approval, Act observation, other client and Readonly denied")

    def check_app_picker(self, new_identity=None):
        """Use the signed Manager on the disposable guest. Keep the primary identity unchanged."""
        shell = self.guest.shell

        def rows(*required, widget=None):
            # WebView may briefly expose the outgoing layer after a transition.
            for _ in range(4):
                labels = {
                    " ".join(key.split()): bounds for key, pkg, bounds in self.items(widget=widget)
                    if pkg == "io.local.phonebridge"
                }
                if all(key in labels for key in required):
                    return labels
                time.sleep(.7)
            raise RuntimeError("Missing Manager labels " + ", ".join(k for k in required if k not in labels))

        def bounds_for(key, widget=None):
            for attempt in range(3):
                # WebView combines a button's title, status and count.
                # In the app overview the localized label can precede
                # the package. Match the exact token, never a suffix.
                snapshot = rows(widget=widget)
                matches = [bounds for label, bounds in snapshot.items() if label == key or label.startswith(key + " ")]
                if not matches and key == CHAT:
                    matches = [bounds for label, bounds in snapshot.items() if key in label.split()]
                if len(matches) == 1:
                    x, y, r, b = matches[0]
                    require(0 <= x < r <= 900 and 0 <= y < b <= 1860, "Unexpected Manager control bounds")
                    return (x+r)//2, (y+b)//2
                time.sleep(.5)
            raise RuntimeError("Missing Manager control " + key)

        def tap(key, widget=None):
            x, y = bounds_for(key, widget)
            shell(f"input tap {x} {y}; sleep .5")

        shell("input keyevent KEYCODE_BACK; sleep .5")
        if new_identity:
            tap(new_identity)
            tap("app policies")
            # Both the summary and the checkbox contain the policy name.
            # Require the actual checkbox on the new identity's sheet.
            rows("view and edit prism-test", new_identity)
            tap("prism-test", "android.widget.CheckBox")
            # The switch and its explanatory label can both be exposed.
            key = "allow requests for unlisted apps"
            x, y, r, b = rows(key)[key]
            require(0 <= x < r <= 900 and 0 <= y < b <= 1860, "Unexpected request switch bounds")
            shell(f"input tap {(x+r)//2} {(y+b)//2}; sleep .5")
            tap("review changes")
            rows("confirm")
            tap("confirm")
            rows("new policy")
            record = tomllib.loads(self.admin(f"cat {self.base}/pki/allowed_clients.toml").decode())
            linked = record["app_catalog"]["assignments"]
            require(len(linked) == 2 and len({tuple(v["policies"]) for v in linked.values()}) == 1,
                    "Identities did not reference the same policy")
            leaves = [c for c in record["clients"] if c["label"] == new_identity]
            require(len(leaves) == 2 and all(c["policy"]["packages"] == [CHAT]
                    and c["policy"]["permissions"]["viewer"] == "off"
                    and c["policy"]["permissions"]["ask_unlisted"]
                    and not c["policy"]["acknowledge"] for c in leaves), "Unexpected effective assignment")
            require(not any(c["policy"]["permissions"].get("ask_unlisted") for c in record["clients"]
                            if c["label"] == "prism-test"), "Shared policy leaked opt-in")
            return
        tap("live access")
        rows("no temporary access")
        shell("input keyevent KEYCODE_BACK; sleep .5")
        tap("by app")
        tap(CHAT.lower())
        rows("app policy · prism-test", "manage")
        tap("manage")
        _, y = bounds_for("app policies")
        require(y < bounds_for("access is up to date")[1] - 100, "App entry hidden under the save bar")
        shell("input keyevent KEYCODE_BACK; sleep .5")
        rows("app policy · prism-test", "manage")
        shell("input keyevent KEYCODE_BACK; sleep .5")
        bounds_for(CHAT.lower())
        shell("input keyevent KEYCODE_BACK; sleep .5")
        print("PASS  Manager scoped app inventory and empty temporary access on the signed owner channel")
        tap("prism-test")
        x, y = bounds_for("app policies")
        shell(f"input swipe {x} {y} {x} {y-520} 400; sleep .5")
        x, moved = bounds_for("app policies")
        require(moved < y-100, "App summary intercepted the editor scroll")
        shell(f"input tap {x} {moved}; sleep .7")
        tap("view and edit prism-test")
        tap("choose apps")
        # Keep the target inside the actual scrollport. WebView can report
        # coordinates for rows underneath the fixed footer of a nested sheet.
        def select_app(key, count, *, applied=False):
            if applied:
                # Configured rows have moved to the first group while the
                # picker preserves the scroll anchor for the next batch.
                _, footer = bounds_for("back to permissions")
                # A package label may already be in the accessibility tree
                # while hidden under the fixed search field. Reach the
                # configured group before choosing the next batch.
                shell(f"input swipe 460 {footer-680} 460 {footer-175} 180; sleep .8")
                _, group = bounds_for("configured")
            else:
                _, footer = bounds_for("edit permissions" if count == 1 else "edit permissions (1)")
            x, y = bounds_for(key)
            if applied:
                require(group < y, "Configured app is above its group header")
            if y > footer - 145:
                shell(f"input swipe 460 {footer-190} 460 {footer-460} 550; sleep .6")
                x, y = bounds_for(key)
            require(y < footer - 90, f"App target covered by footer ({y}, {footer})")
            # Hit the row itself. Package text can have its own text
            # selection handle on WebView when it has just moved.
            shell(f"input tap 715 {y}; sleep .5")
            rows(f"edit permissions ({count})")

        select_app(CHAT.lower(), 1)
        select_app("com.android.deskclock", 2)
        picker = bounds_for("edit permissions (2)")
        shell(f"input tap {picker[0]} {picker[1]}; sleep .5")
        editor = rows("permissions for 2 apps", "tap keep existing")
        require("open navigation" not in editor, "Underlying navigation remained accessible")
        shell("input keyevent KEYCODE_BACK; sleep .5")
        rows("edit permissions (2)")
        require(bounds_for("edit permissions (2)") == picker, "App picker moved after editing permissions")
        tap("edit permissions (2)")
        rows("permissions for 2 apps")
        tap("done")
        rows("back to permissions")
        select_app("com.android.deskclock", 1, applied=True)
        shell("input keyevent KEYCODE_BACK; sleep .5")
        rows("review changes")
        shell("input keyevent KEYCODE_BACK; sleep .5")
        rows("new policy")
        shell("input keyevent KEYCODE_BACK; sleep .5")
        rows("access is up to date")
        shell("input keyevent KEYCODE_BACK")
        print("PASS  Manager launcher query, consecutive batches and nested Back without saving a policy")

    def connect(self, stack, role, expected):
        client = stack.enter_context(
            process(PROXY, "connect", "--owner-uid", str(os.getuid()), "--route", self.route, "--endpoint", role)
        )
        require("result" in call(client, "initialize", INIT, 1), "MCP initialization failed")
        call(client, "notifications/initialized", {})
        catalog = call(client, "tools/list", {}, 2)
        require("HTTP 429" not in catalog.get("error", {}).get("message", ""), "Rate limited while listing tools")
        require("result" in catalog, "Tool discovery failed")
        tools = catalog["result"]["tools"]
        require({tool["name"] for tool in tools} == expected, "Unexpected tool inventory")
        return client

    def remove_forward(self, port):
        g = self.guest
        g.verify()
        maps = g.adb("forward", "--list").decode().splitlines()
        if any(row.split() == [g.serial, "tcp:" + port, "tcp:8765"] for row in maps):
            g.adb("forward", "--remove", "tcp:" + port)

    def items(self, *, widget=None):
        # SystemUI can briefly detach the active window while opening the
        # shade. Retry the snapshot only. Never replay input or reuse old XML.
        for attempt in range(3):
            self.guest.verify()
            try:
                raw = self.guest.shell(
                    "f=/data/local/tmp/s.xml; rm -f $f && uiautomator dump $f >/dev/null && cat $f"
                )
                tree = ElementTree.fromstring(raw[raw.index("<hierarchy") :])
                break
            except (GuestCommandError, ValueError, ElementTree.ParseError):
                if attempt == 2:
                    raise
                time.sleep(.5)
        return [
            (
                node.get("text").lower(),
                node.get("package"),
                list(map(int, re.findall(r"-?\d+", node.get("bounds")))),
            )
            for node in tree.iter("node")
            if node.get("text") and (widget is None or node.get("class") == widget)
        ]

    def action(self, label, hint, identity="prism-test"):
        shell = self.guest.shell
        shell("cmd statusbar expand-notifications; sleep .65")
        for _ in range(3):
            rows = [(k, b) for k, pkg, b in self.items() if pkg == "com.android.systemui"]
            cards = [b for k, b in rows if identity in k]
            buttons = [b for k, b in rows if k == label]
            if len(cards) == len(buttons) == 1 and any(hint in k for k, _ in rows):
                x, y, r, b = buttons[0]
                require(0 <= x < r <= 900 and 0 <= y < b <= 1860, "Unexpected button bounds")
                shell(f"input tap {(x + r) // 2} {(y + b) // 2}; sleep .7; cmd statusbar collapse")
                return
            if len(cards) == 1:
                shell(f"input tap 801 {(cards[0][1] + cards[0][3]) // 2 - 21}; sleep .5")
            else:
                shell("cmd statusbar collapse; sleep .5; cmd statusbar expand-notifications; sleep .6")
        raise RuntimeError("Expected synthetic Manager notification missing")

    def flags(self):
        self.guest.verify()
        return set(self.guest.shell(f"run-as {CHAT} ls files 2>/dev/null || true").split())

    def approve_unidentified(self, display_id, change_frame=False):
        # The launch grant is already live. A canvas tap still needs a
        # separate decision in the signed Manager, with no notification Allow.
        self.action("review", "unidentified taps")
        stage = "preview tap"
        for _ in range(12):
            rows = [(k, b) for k, pkg, b in self.items() if pkg == "io.local.phonebridge"]
            if stage:
                preview = [b for k, b in rows if k == stage]
                if len(preview) == 1:
                    x, y, r, b = preview[0]
                    require(0 <= x < r <= 900 and 0 <= y < b <= 1860, "Unexpected preview bounds")
                    self.guest.verify()
                    if stage == "hide preview" and change_frame:
                        # Update only the synthetic header on this guest's
                        # private display while Manager still shows the old frame.
                        require(display_id > 0, "Refusing a main-display action")
                        self.guest.shell(f"input -d {display_id} tap 110 135; sleep .5")
                        require("updated" in self.flags(), "Fixture did not change")
                    self.guest.shell(f"input tap {(x+r)//2} {(y+b)//2}; sleep .5")
                    stage = "hide preview" if stage == "preview tap" else ""
                else:
                    time.sleep(.5)
                continue
            controls = [b for k, b in rows if k == "allow"]
            if len(controls) == 1 and any("unidentified tap" in k and CHAT in k
                                          and f"#{display_id}" in k.split() for k, _ in rows):
                x, y, r, b = controls[0]
                require(0 <= x < r <= 900 and 0 <= y < b <= 1860, "Unexpected approval bounds")
                self.guest.verify()
                self.guest.shell(f"input tap {(x+r)//2} {(y+b)//2}; sleep .8; input keyevent KEYCODE_HOME")
                return
            time.sleep(.6)
        raise RuntimeError("Missing isolated unidentified tap decision at " + (stage or "allow"))

    def assist(self, send):
        self.action("take over", "main screen")
        shell = self.guest.shell
        shell(
            f"am start -W --display 0 -a android.intent.action.MAIN -c android.intent.category.LAUNCHER "
            f"-n {CHAT}/.ChatProbe >/dev/null; sleep 1"
        )
        require(
            CHAT in shell("dumpsys window | grep -m1 mCurrentFocus || true"), "Expected fixture in foreground"
        )
        fields = {k for k, pkg, _ in self.items() if pkg == CHAT}
        require({"message", "send"} <= fields, "Unexpected chat fixture")
        shell("input tap 255 403; sleep .4; input text OK; sleep .4")
        if send:
            shell("input tap 335 520; sleep .4")
        shell("input keyevent KEYCODE_HOME; sleep .75")
        flags = self.flags()
        require(("sent" if send else "draft") in flags and ("sent" in flags) == send, "Owner step failed")
        self.action("hand back", "go home")

    def receipt(self):
        flags = self.flags()
        receipts = [f[8:] for f in flags if re.fullmatch("receipt-[0-9]{6}", f)]
        require(not {"empty", "duplicate"} & flags, "Empty or repeated send detected")
        require("sent" in flags, "No send was recorded")
        require(len(receipts) == 1, "Expected one synthetic receipt")
        return receipts[0]

    def scenario(self, client, send, *, check_editor):
        require(not self.health()["virtual_display"]["active"], "Display not idle")
        require(self.guest.shell("pm clear " + CHAT) == "Success", "Cannot reset fixture")
        self.guest.shell("cmd statusbar collapse; input keyevent KEYCODE_HOME")
        require(
            self.guest.shell("cmd notification list|grep -c io.local.phonebridge || true") == "0",
            "Pending request",
        )
        print("Owner", "sent" if send else "left a draft")
        if client:
            calls = run_model(client, self.route, self.home, lambda: self.assist(send), self.receipt,
                              check_editor=check_editor)
        else:
            calls = self.scripted(send, check_editor=check_editor)
        verify_flow(calls, send, check_editor=check_editor)
        flags = self.flags()
        require(("editor-tapped" in flags) == check_editor and "repeated-tap" not in flags,
                "Unexpected number of taps received by the empty editor")
        require(not self.health()["virtual_display"]["active"], "Leaked display")

    def scripted(self, send, *, check_editor):
        seq = itertools.count(3)
        calls = []
        start = time.monotonic()

        def tool(name, *, denied=None, **args):
            role = self.read if name in ("get_screen_tree", "wait_for") else self.act
            t = time.monotonic()
            reply = call(role, "tools/call", {"name": name, "arguments": args}, next(seq), timeout=65)
            row = metric(args.get("op", name), time.monotonic() - t, reply)
            if denied:
                require(row["outcome"] == "error" and denied in json.dumps(reply), f"Expected {denied}")
                return None
            require(row["outcome"] != "error", f"{name} failed")
            calls.append(row)
            data = reply["result"]
            return data.get("structuredContent") or json.loads(data["content"][0]["text"])

        def screen_of(result, did):
            require(result["launch"]["ready"], "Not ready")
            screen = result["screen"]
            require(screen["display_id"] == did and screen["foreground_pkg"] == CHAT, "Wrong window")
            require(calls[-1]["bytes"] and max(screen["image"]["out_size"]) == 720, "Expected compact JPEG")
            return screen

        observe = "tree_or_image"
        tool("manage_virtual_display", op="list", observe=observe, denied="observe requires")
        # Both scenarios share a connection. The second launch and both
        # reopen calls must reuse only this app's ten-minute session.
        with ThreadPoolExecutor(max_workers=1) as executor:
            approval = executor.submit(self.action, "allow 10 min", "create display") if self.needs_approval else None
            result = tool(
                "manage_virtual_display", op="create", package=CHAT, width=720, height=1280, dpi=300, observe=observe
            )
            if approval:
                approval.result()
                self.needs_approval = False
        old = result["virtual_display"]["display_id"]
        first = screen_of(result, old)
        if approval:
            # A second client using the same pair cannot inherit the first grant.
            with ThreadPoolExecutor(max_workers=1) as executor:
                refusal = executor.submit(self.action, "deny", "create display")
                reply = call(self.other, "tools/call", {
                    "name": "manage_virtual_display", "arguments": {"op": "create", "package": CHAT}
                }, 3, timeout=35)
                refusal.result()
                require("PHONE_APPROVAL_DECLINED" in json.dumps(reply), "App grant crossed MCP connections")
            reply = call(self.act, "tools/call", {"name": "batch", "arguments": {
                "display_id": old, "expected_package": CHAT, "steps": [
                    {"op": "tap", "x": 10, "y": 10, "layout_id": first.get("layout_id")},
                    {"op": "press_key", "key": "back"},
                ]}}, next(seq))
            data = reply["result"]["structuredContent"]
            require(data["reason"] == "ACTION_NOT_ALLOWED" and data["permission"] == "key"
                    and data["next"] == "review_access" and data["stopped_at"] == 2
                    and data["completed"] == 0 and not data["auto_retry"] and CHAT not in json.dumps(data),
                    "Batch did not stop before the first step or disclosed arguments")
            print("PASS  Independent app approvals and batch preflight")
        help_args = first["if_text_input_needed"]["arguments"]
        require(
            help_args == {"op": "request_help", "display_id": old, "reason": "main_screen_input"},
            "Wrong suggestion",
        )
        if check_editor:
            if approval:
                with ThreadPoolExecutor(max_workers=1) as executor:
                    review = executor.submit(self.approve_unidentified, old, True)
                    tool("tap", x=240, y=400, layout_id=first["layout_id"], display_id=old,
                         expected_package=CHAT, denied="PHONE_APPROVAL_CANCELLED")
                    review.result()
                require("editor-tapped" not in self.flags(), "Changed preview dispatched an editor tap")
                print("PASS  Changed frame cancelled the reviewed tap before dispatch")
                refreshed = call(self.read, "tools/call", {"name": "get_screen_tree", "arguments": {
                    "display_id": old, "image_if_sparse": True}}, next(seq))
                first = json.loads(refreshed["result"]["content"][0]["text"])
                require(first["display_id"] == old and first["foreground_pkg"] == CHAT, "Wrong refreshed target")
            with ThreadPoolExecutor(max_workers=1) as executor:
                review = executor.submit(self.approve_unidentified, old)
                tap = tool("tap", x=240, y=400, layout_id=first["layout_id"], display_id=old,
                           expected_package=CHAT, feedback={"condition": "editor", "wait_ms": 700})
                review.result()
            require(tap["executed"], "Initial editor tap failed")
            print("PASS  A fresh preview and grant allowed exactly one editor tap")
            probe = tool("wait_for", display_id=old, condition="editor", package=CHAT, timeout_ms=0)
            for report in (tap["feedback"], probe):
                require(not report["matched"] and report["editor_state"] == "tree_unavailable"
                        and not report["auto_retry"]
                        and report["next"] == "handoff_request_help" and report["handoff"] == help_args,
                        "Missing editor handoff or mismatched display")
            help_args = tap["feedback"]["handoff"]
        tool("handoff", **help_args, observe=observe, denied="observe is only valid")
        pending = tool("handoff", **help_args)
        tool("get_screen_tree", display_id=old, image_if_sparse=True, denied="OWNER_ASSISTANCE")
        with ThreadPoolExecutor(max_workers=1) as executor:
            owner = executor.submit(self.assist, send)
            for _ in range(3):
                pending = tool("handoff", **pending["handoff"])
                if pending.get("last_help") == "returned":
                    break
                if owner.done():
                    owner.result()
            owner.result()
        require(
            pending.get("next") == "handoff_reopen" and pending["handoff"]["display_id"] == old, "Missing return"
        )
        reopened = tool("handoff", **pending["handoff"], observe=observe)
        did = reopened["display_id"]
        require(did != old and reopened["next"] == "verify_owner_result", "Stale display after handback")
        fresh = screen_of(reopened, did)
        require("if_text_input_needed" not in fresh, "Prompted for help again")
        if check_editor:
            probe = tool("wait_for", display_id=did, condition="editor", package=CHAT, timeout_ms=0)
            require(probe.get("next") == "verify_owner_result" and "handoff" not in probe,
                    "Offered a second request after explicit handback")
        if not send:
            # A private display may still expose an empty tree after reopen.
            # Its predecessor's approval must never cover this new display.
            identified = any(e.get("clickable") and e.get("text") == "Send" for e in fresh["elements"])
            print("Synthetic control visible after handback", identified)
            with ThreadPoolExecutor(max_workers=1) as executor:
                review = None if identified else executor.submit(self.approve_unidentified, did)
                result = tool(
                    "tap",
                    x=375,
                    y=516,
                    layout_id=fresh.get("layout_id"),
                    display_id=did,
                    expected_package=CHAT,
                    feedback={"image": True},
                )
                if review:
                    review.result()
            require(calls[-1]["bytes"] and result["feedback"]["available"], "Missing post-action image")
        self.receipt()
        tool("manage_virtual_display", op="destroy", display_id=did)
        print(
            "scripted calls",
            len(calls),
            "seconds",
            round(time.monotonic() - start, 2),
            "image bytes",
            sum(r["bytes"] for r in calls),
        )
        return calls


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--shell-owner", action="store_true", help="Use the signed non-root Manager under UID 2000")
    parser.add_argument("--editor", action="store_true", help="Test a single editor tap before handing off")
    parser.add_argument("--client", choices=("codex", "agy"), help="Use a logged-in model in a temporary project")
    parser.add_argument("--viewer", action="store_true", help="Isolated GNOME viewer reconnect instead of handback")
    parser.add_argument("--wifi", action="store_true", help="Test saved Wi-Fi recovery in the disposable guest")
    parser.add_argument("--on-device", action="store_true", help="Test the Android-local stdio archive")
    parser.add_argument("--delivery", action="store_true", help="Two identities sharing a synthetic message queue")
    parser.add_argument("--soak-seconds", type=int, default=0, help="Also exercise simultaneous clients with --wifi")
    options = parser.parse_args()
    require(not options.delivery or not (options.editor or options.on_device or options.viewer or options.wifi),
            "Do not mix delivery with other scenarios")
    require(not options.on_device or not (options.wifi or options.viewer or options.client or options.editor),
            "Do not mix on-device and other scenarios")
    require(not options.wifi or not (options.editor or options.viewer or options.client), "Do not mix Wi-Fi and client scenarios")
    require(options.soak_seconds >= 0 and (options.wifi or not options.soak_seconds), "Invalid soak duration")
    require(not options.viewer or not (options.editor or options.client), "Do not mix viewer and client scenarios")
    if options.client:
        require(shutil.which(options.client), "Selected client is not installed")
    require((CACHE / "chat-guest").is_file() and CHAT_APK.is_file(), "Build with test-emulator.sh --chat first")
    os.umask(0o077)
    with tempfile.TemporaryDirectory(dir=CACHE, prefix="guest-") as temp:
        home = Path(temp)
        home.chmod(0o700)
        radio = ("PrismTest", secrets.token_hex(10)) if options.wifi else None
        with emulator(prepare(), home, "chat" + secrets.token_hex(7), wifi=radio) as guest, ExitStack() as stack:
            chat = ChatGuest(guest, home, shell_owner=options.shell_owner)
            print("Testing Manager with daemon mode", chat.mode)
            if options.delivery:
                from emulator_delivery import exercise
                exercise(chat, stack, options.client)
                return
            if options.on_device:
                from emulator_local import exercise
                exercise(chat, stack)
                return
            if radio:
                from emulator_roaming import exercise
                exercise(chat, stack, radio, options.soak_seconds)
                return
            if options.viewer:
                from emulator_viewer import exercise
                exercise(chat, stack)
                return
            chat.start(stack, options.client)
            for send in (True, False):
                chat.scenario(options.client, send, check_editor=options.editor)
            print("PASS  Two independently verified receipts, no empty or repeated sends, no live display")


if __name__ == "__main__":
    main()
