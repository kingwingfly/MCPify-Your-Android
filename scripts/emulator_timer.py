"""Owner-only UI benchmark in a disposable AOSP guest. No access to a real device."""
import contextlib
import json
import secrets
import subprocess
import time

from emulator_sdk import CACHE
from mcp_test import BIN, INIT, ROOT, call, process, require

CLOCK = "com.android.deskclock"


class Metrics:
    def __init__(self, encoder):
        self.encoder = encoder
        self.calls = self.size = self.tokens = 0

    def record(self, request, text):
        self.calls += 1
        for data in (json.dumps(request, separators=(",", ":")), text):
            self.size += len(data.encode())
            if self.encoder is not None:
                self.tokens += len(self.encoder.encode_ordinary(data))

    def result(self, elapsed):
        stats = {"calls": self.calls, "utf8_bytes": self.size, "seconds": round(elapsed, 2)}
        if self.encoder:
            stats["o200k_base_tokens"] = self.tokens
        return stats


def encode_if_available():
    # Never download a vocabulary implicitly. The standard suite needs only
    # the Python standard library. Opt in with a preconfigured test environment.
    import os
    if os.environ.get("PRISM_TIMER_TOKENS") != "1":
        return None
    import tiktoken
    return tiktoken.get_encoding("o200k_base")


@contextlib.contextmanager
def timer_service(guest, home):
    # Android 16 excludes private virtual displays from UiAutomation. Use a
    # distinct owner identity on this blank guest before any managed pairing.
    guest.verify()
    base = "/data/local/tmp/prism_timer_" + secrets.token_hex(8)
    profile = home / "owner"
    port = 21000 + secrets.randbelow(10000)
    ctl = [BIN / "phone-mcp-ctl", "--pki-dir", profile / "pki"]
    guest.shell(f"mkdir -p {base}/bin; chmod 700 {base} {base}/bin")
    guest.adb("push", CACHE / "phone-mcpd", base + "/bin/phone-mcpd")
    guest.adb("push", ROOT / "phone-vd-host/dist/shell_helper.dex", base + "/bin/shell_helper.dex")
    guest.shell(f"chmod 700 {base}/bin/phone-mcpd; chmod 444 {base}/bin/shell_helper.dex")
    subprocess.run([*ctl, "init-ca"], check=True, capture_output=True, timeout=30)
    guest.verify()
    subprocess.run([*ctl, "pair", "--mode", "shell", "--serial", guest.serial, "--data-dir", base,
                    "--listen-port", str(port)], capture_output=True, check=True, timeout=60)
    guest.shell(f"""printf 'listen_addr = "127.0.0.1:{port}"\\nvdhost_package = ""\\n' > {base}/config.toml""")
    startup = (f"cd {base} && echo $$ >pid && exec ./bin/phone-mcpd --mode shell "
               f"--data-dir {base} serve >test.log 2>&1")
    with process("adb", "-s", guest.serial, "shell", "-n", startup) as daemon:
        try:
            for _ in range(80):
                require(daemon.poll() is None, "timer daemon exited")
                if guest.shell(f"grep -q 'phone-mcpd listening' {base}/test.log && echo ok || true"):
                    break
                time.sleep(.2)
            else:
                raise RuntimeError("timer daemon did not start")
            local = guest.adb("forward", "tcp:0", "tcp:" + str(port)).decode().strip()
            require(local.isdigit(), "timer forward failed")
            try:
                cfg = profile / "proxy.toml"
                addr = f"127.0.0.1:{port}"
                text = cfg.read_text()
                require(addr in text, "bad timer profile")
                cfg.write_text(text.replace(addr, f"127.0.0.1:{local}"))
                yield cfg
            finally:
                maps = guest.adb("forward", "--list").decode().splitlines()
                if any(row.split() == [guest.serial, "tcp:" + local, f"tcp:{port}"] for row in maps):
                    guest.adb("forward", "--remove", "tcp:" + local)
        finally:
            guest.verify()
            if daemon.poll() is None:
                guest.shell(f'kill "$(cat {base}/pid)"')
                daemon.wait(timeout=12)


def run_timer(guest, cfg, encoder, compact):
    guest.verify()
    guest.shell(f"pm clear --user 0 {CLOCK} >/dev/null; input keyevent KEYCODE_WAKEUP; wm dismiss-keyguard; "
                f"am start -W -n {CLOCK}/.DeskClock >/dev/null")
    # boot_completed can precede SystemUI finishing its first transition.
    for _ in range(30):
        if CLOCK in guest.shell("dumpsys window | grep mCurrentFocus || true"):
            time.sleep(1)
            if CLOCK in guest.shell("dumpsys window | grep mCurrentFocus || true"):
                break
        time.sleep(.5)
    else:
        raise RuntimeError("Clock did not gain focus")
    with contextlib.ExitStack() as stack:
        clients = {}
        for role in ("act", "readonly"):
            client = stack.enter_context(process(BIN / "phone-mcp-proxy", "stdio", "--config", cfg,
                                                 "--endpoint", role, "--preview", "silent",
                                                 "--no-biometric", "--elicitation", "passthrough"))
            init = {**INIT, "capabilities": {"elicitation": {"form": {}}}}
            require("result" in call(client, "initialize", init, 1), "timer handshake failed")
            call(client, "notifications/initialized", {})
            clients[role] = client

        metrics = Metrics(encoder)
        approved = False
        sequence = 1

        def confirm(params):
            nonlocal approved
            # The single synthetic DELETE button is the only approved action.
            msg = params.get("message", "")
            require(not approved and f"TAP on display 0 in '{CLOCK}'" in msg
                    and "delete" in msg.lower(), "unexpected approval prompt")
            approved = True
            return {"action": "accept", "content": {"confirm": True}}

        def invoke(tool, *, measure=True, error=None, **kwargs):
            nonlocal sequence
            sequence += 1
            args = {"name": tool, "arguments": {"display_id": 0, **kwargs}}
            client = clients["act" if tool == "tap" else "readonly"]
            reply = call(client, "tools/call", args, sequence, timeout=30, elicitation=confirm)
            if error:
                require(error in json.dumps(reply) and ("error" in reply or reply["result"].get("isError")),
                        f"expected {error}")
                return None
            if "error" in reply or reply.get("result", {}).get("isError"):
                known = ("SELECTOR_NOT_FOUND", "SELECTOR_AMBIGUOUS", "TOCTOU_SNAPSHOT_STALE", "429",
                         "SCREEN_TREE_INCOMPLETE", "DISPLAY_CHANGED", "SNAPSHOT_EXPIRED_OR_NOT_FOUND",
                         "TOCTOU_PACKAGE_MISMATCH", "BLOCKED_SENSITIVE_CONTEXT", "ELEMENT_DISABLED",
                         "ELICITATION_UNAVAILABLE", "SCREEN_TREE_UNAVAILABLE", "SNAPSHOT_FOREGROUND_CHANGED")
                cause = next((code for code in known if code in json.dumps(reply)), "unexpected response")
                path = "targeted" if compact else "full tree"
                raise RuntimeError(f"Timer {path} {tool} failed at call {sequence-1} ({cause})")
            text = reply["result"]["content"][0]["text"]
            if measure:
                metrics.record(args, text)
            return json.loads(text)

        def one(tree, match):
            hits = [e for e in tree["elements"] if all(e.get(k) == v for k, v in match.items())]
            require(len(hits) == 1, "unexpected timer control state")
            return hits[0]["eid"]

        def wait_for_action_row():
            # On this image the startup snackbar shifts Delete by a full button
            # height. Wait for it to leave before targeting or approving the tap.
            settled = invoke("wait_for", package=CLOCK, condition="gone",
                             selector={"res_id": "snackbar_text"}, timeout_ms=7000)
            require(settled["matched"], "timer action row did not settle")

        # Use equivalent app states and fully fresh MCP connections on both paths.
        ready = invoke("wait_for", measure=False, selector={"desc": "Timer"}, package=CLOCK)
        require(ready["matched"], "Clock did not open")
        minute = {"res_id": "timer_setup_time", "text": "00h 01m 00s"}
        start = time.monotonic()
        tree = invoke("get_screen_tree") if not compact else None
        running_tree = None
        for index, q in enumerate(({"desc": "Timer"}, {"text": "1"}, {"text": "0"}, {"text": "0"},
                                   {"desc": "Start"}, {"desc": "Delete"})):
            if compact:
                extra = {}
                if index == 3:
                    extra["feedback"] = {"selector": minute, "wait_ms": 1200}
                step = invoke("tap", expected_package=CLOCK, selector=q, **extra)
                require(step["executed"], "timer control failed")
                if index == 3:
                    require(step["feedback"]["timed_out"] is False, "timer feedback did not settle")
                    one(step["feedback"], minute)
                elif index == 4:
                    running = invoke("wait_for", selector={"desc": "Stop"}, package=CLOCK)
                    require(running["matched"], "timer did not start")
                    wait_for_action_row()
                elif index == 5:
                    ready = invoke("wait_for", selector={"res_id": "timer_setup_time"}, package=CLOCK)
                    require(ready["matched"], "timer was not cancelled")
                elif index == 0:
                    time.sleep(.6)
            else:
                step = invoke("tap", expected_package=CLOCK, snapshot_id=tree["snapshot_id"], eid=one(tree, q))
                require(step["executed"], "timer control failed")
                time.sleep(.6 if index in (0, 4, 5) else .15)
                tree = invoke("get_screen_tree")
                if index == 3:
                    one(tree, minute)
                elif index == 4:
                    one(tree, {"desc": "Stop"})
                    wait_for_action_row()
                    tree = invoke("get_screen_tree")
                    running_tree = tree
                elif index == 5:
                    one(tree, {"res_id": "timer_setup_time"})
        elapsed = time.monotonic() - start
        require(approved, "missing prompt for deleting the test timer")
        if running_tree is not None:
            # The pre-delete snapshot is still cached, but Stop is now gone.
            # The much older initial tree may already have been evicted.
            invoke("tap", measure=False, snapshot_id=running_tree["snapshot_id"],
                   eid=one(running_tree, {"desc": "Stop"}),
                   expected_package=CLOCK, error="TOCTOU_SNAPSHOT_STALE")
        return metrics.result(elapsed)


def benchmark(guest, home):
    encoder = encode_if_available()
    guest.verify()
    guest.shell("settings put system screen_off_timeout 1800000; "
                "settings put global window_animation_scale 0; settings put global transition_animation_scale 0; "
                "settings put global animator_duration_scale 0")
    with timer_service(guest, home) as cfg:
        baseline = run_timer(guest, cfg, encoder, False)
        # Allow the shared test identity's normal rate budget to recover.
        time.sleep(20)
        compact = run_timer(guest, cfg, encoder, True)
    guest.verify()
    guest.shell(f"pm clear --user 0 {CLOCK} >/dev/null; input keyevent KEYCODE_HOME")
    require(compact["calls"] < baseline["calls"] and compact["utf8_bytes"] < baseline["utf8_bytes"],
            "timer no longer saves calls or response bytes")
    return {"full_tree": baseline, "targeted": compact}
