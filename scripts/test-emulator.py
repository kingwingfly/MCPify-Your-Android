"""Run with test-emulator.sh. All writes target a freshly verified AOSP instance."""
import contextlib
import json
import os
import secrets
import signal
import subprocess
import tempfile
import time
from datetime import UTC, datetime
from pathlib import Path

from emulator_sdk import CACHE, SHIZUKU, emulator, prepare
from mcp_test import BIN, INIT, ROOT, call, process, require

CLOCK = "com.android.deskclock"
DATA = "/data/local/tmp/phone_mcpd"


def wait(check, reason, timeout=25):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        if check():
            return
        time.sleep(.5)
    raise RuntimeError(reason)


class Agent:
    def __init__(self, stack, home, port, name, role="act"):
        profile = home / name
        config = profile / "proxy.toml"
        local = profile / f"forwarded-{role}.toml"
        raw = config.read_text()
        require('target_addr = "127.0.0.1:8765"' in raw, "Unexpected test target")
        local.write_text(raw.replace('target_addr = "127.0.0.1:8765"', f'target_addr = "127.0.0.1:{port}"'))
        self.proc = stack.enter_context(process(BIN / "phone-mcp-proxy", "stdio", "--config", local,
                                               "--endpoint", role, "--preview", "silent", "--no-biometric"))
        self.seq = 0
        require("result" in self.send("initialize", INIT), "MCP initialization failed")
        call(self.proc, "notifications/initialized", {})
        names = {t["name"] for t in self.send("tools/list", {})["result"]["tools"]}
        require(len(names) == (7 if role == "act" else 2), "Unexpected tool inventory")
        require(not names.intersection({"query_notifications", "manage_capture_rules", "consume_inbox"}),
                "Scoped client discovered private tools")

    def send(self, method, params):
        self.seq += 1
        return call(self.proc, method, params, self.seq, timeout=40)

    def tool(self, method, expected_error=None, **args):
        response = self.send("tools/call", {"name": method, "arguments": args})
        result = response.get("result", {})
        failed = "error" in response or result.get("isError")
        if expected_error:
            require(failed and expected_error in json.dumps(response), f"Expected {expected_error}")
            return
        if failed or not result.get("content"):
            codes = ("HUMAN_ACTIVE_YIELD", "VD_HUMAN_LOCKED", "LOCKSCREEN_VD_DISABLED",
                     "INVALID_DISPLAY_ID", "APP_NOT_ALLOWED", "429", "ACT_PAUSED_BY_USER")
            code = next((key for key in codes if key in json.dumps(response)), "unexpected response")
            raise RuntimeError(f"MCP {method} {args.get('op', '')} failed ({code})")
        return result["content"][0]["text"]

    def display(self, op, **kw):
        return json.loads(self.tool("manage_virtual_display", op=op, **kw))


def ctl(guest, *args, profile=None, shell=True, expect=True):
    guest.verify()
    cmd = [BIN / "phone-mcp-ctl"]
    if profile:
        cmd.extend(["--pki-dir", profile / "pki"])
    cmd.extend(args)
    cmd.extend(["--serial", guest.serial])
    if shell:
        cmd.extend(["--mode", "shell"])
    result = subprocess.run(cmd, capture_output=True, timeout=120, check=False)
    require((result.returncode == 0) == expect, f"Unexpected result from {args[0]}")
    return (result.stdout + result.stderr).decode()


def snapshot(guest, report, name):
    guest.verify()
    image = guest.adb("exec-out", "screencap", "-p")
    require(image.startswith(b"\x89PNG"), "Screenshot failed")
    (report / f"{name}.png").write_bytes(image)


def screen(guest):
    # The pinned AOSP image emits a 16-byte header followed by RGBA8888.
    raw = guest.adb("exec-out", "screencap")
    require(len(raw) == 16 + 900 * 1860 * 4, "Unexpected screenshot format")

    def pixel(x, y):
        offset = 16 + 4 * (y * 900 + x)
        return raw[offset:offset + 3]
    return pixel


def navigate(guest, row):
    # am start -W finishes before the WebView has drawn the navigation icon.
    def ready():
        pixel = screen(guest)
        return (all(max(pixel(67, y)) < 130 for y in (136, 148, 160))
                and min(pixel(67, 142)) > 210)

    wait(ready, "Manager did not render its navigation button")
    guest.shell("input tap 67 152")
    wait(lambda: 135 < screen(guest)(820, 1015)[0] < 200, "Navigation drawer did not open")
    guest.shell(f"sleep .4; input tap 190 {row}; sleep .7")
    wait(ready, "Navigation drawer did not close")


def connected(guest, events):
    # Exact values avoid matching e.g. events=20 instead of events=2.
    status = ctl(guest, "status").split()
    return all(token in status for token in ("uid=2000", "bridge_connected=true", "capture_connected=true",
                                              "listener_connected=true", "vdhost_connected=true",
                                              "rules=1", "lockscreen_vd=false", f"events={events}"))


def check_saved_count(guest, phase):
    # Only count rows in the disposable database. Check before starting the
    # service again to distinguish persistence from IPC failures.
    guest.verify()
    count = guest.shell(f"sqlite3 -readonly {DATA}/db/events.db 'SELECT count(*) FROM events;'")
    require(count == "2", f"Synthetic inbox count mismatch {phase}")


def install(guest, home):
    guest.verify()
    guest.adb("install", CACHE / SHIZUKU, timeout=90)
    ctl(guest, "deploy", "--daemon-bin", CACHE / "phone-mcpd", "--enable-notifications")
    ctl(guest, "agent", "init")
    for name in ("alpha", "beta"):
        ctl(guest, "agent", "enroll", "--name", name, profile=home / name)
    rule = home / "synthetic.toml"
    rule.write_text('[[rules]]\nid="isolated"\npackage="com.android.shell"\n'
                    'title_regex="^Prism test"\naction="capture_only"\n')
    guest.adb("push", rule, DATA + "/rules.toml")


def manager(guest, report, *, first_boot):
    # Coordinates are scoped to the pinned English AOSP image at 900x1860, 360 dpi.
    # Each risky step has a separate Android or authenticated daemon postcondition.
    guest.verify()
    require("900x1860" in guest.shell("wm size") and "360" in guest.shell("wm density"),
            "Unexpected screen geometry")
    guest.shell("settings put system screen_off_timeout 1800000; "
                "settings put global window_animation_scale 0; settings put global transition_animation_scale 0; "
                "settings put global animator_duration_scale 0")

    def unlocked():
        if "showing=false" in guest.shell("dumpsys window policy"):
            return True
        guest.shell("input keyevent KEYCODE_WAKEUP; wm dismiss-keyguard")
        return False

    wait(unlocked, "Guest still locked")
    guest.shell("am start --user 0 -W -n io.local.phonebridge/.MainActivity >/dev/null")
    navigate(guest, 780)
    if first_boot:
        guest.shell("input tap 249 1448; sleep .5")
        ctl(guest, "shell-pair", shell=False)
    require(ctl(guest, "shell-pair", shell=False).count("kept existing pairing") == 3,
            "Pairing was replaced")
    if first_boot:
        require("bridge pairing failed" in ctl(guest, "shell-pair", "--peer", "bridge", shell=False, expect=False),
                "Manager clipboard code was reusable")
    guest.shell("input swipe 740 1380 740 340 460; "
                "dir=$(pm path moe.shizuku.privileged.api | cut -d: -f2); "
                '"${dir%/*}/lib/x86_64/libshizuku.so" > /data/local/tmp/shizuku-test.log 2>&1')
    wait(lambda: "uid=2000" in guest.shell("logcat -d -s PrismShizuku:I | grep bindApplication || true"),
         "Manager did not attach to Shizuku")
    if first_boot:
        guest.shell("sleep .7; input tap 450 777")
        wait(lambda: "moe.shizuku.privileged.api/" in guest.shell("dumpsys window | grep mCurrentFocus || true"),
             "Expected Shizuku grant dialog", 10)
        snapshot(guest, report, "permission")
        guest.shell("input tap 440 962")
    guest.shell("sleep 2; input tap 430 775")
    wait(lambda: connected(guest, 0 if first_boot else 2), "Shizuku launch or authenticated IPC failed", 50)
    snapshot(guest, report, "online" if first_boot else "restarted")


def notifications(guest, report):
    guest.shell('cmd notification post -t "Excluded" ignore "Not selected" >/dev/null')
    time.sleep(2)
    require(connected(guest, 0), "Excluded message was captured")
    for i in (1, 2):
        guest.shell(f'cmd notification post -t "Prism test {i}" sample{i} "Synthetic only" >/dev/null')
        wait(lambda count=i: connected(guest, count), "Synthetic notification did not reach the inbox")
    navigate(guest, 519)
    time.sleep(.8)
    snapshot(guest, report, "inbox")


@contextlib.contextmanager
def forward(guest):
    port = guest.adb("forward", "tcp:0", "tcp:8765").decode().strip()
    require(port.isdigit(), "Missing temporary ADB forward")
    try:
        yield port
    finally:
        mappings = guest.adb("forward", "--list").decode().splitlines()
        if any(line.split() == [guest.serial, f"tcp:{port}", "tcp:8765"] for line in mappings):
            guest.adb("forward", "--remove", "tcp:" + port)


def has_bubble(guest, did):
    records = guest.shell("dumpsys notification | grep NotificationRecord || true")
    return any("pkg=io.local.vdhost " in line and f"shortcut=vd_{did} " in line and "BUBBLE" in line
               for line in records.splitlines())


def bubble(guest, report, did):
    wait(lambda: has_bubble(guest, did), "Missing Display bubble")
    time.sleep(1.5)
    snapshot(guest, report, "bubble")
    # First-use SystemUI education can consume the first tap.
    for _ in range(3):
        guest.shell("input tap 62 395; sleep 1.5")
        if "io.local.vdhost/.VdBubbleActivity" in guest.shell("dumpsys activity activities"):
            break
    else:
        raise RuntimeError("Display bubble did not expand")
    guest.shell("input tap 392 1674; sleep .8")  # dismiss the first-use panel

    def selected(x, other):
        # The selected-tab underline in DeskClock is independent of the time.
        pixel = screen(guest)

        def underline(column):
            return any(min(pixel(column, row)) > 230 for row in range(400, 425))
        return underline(x) and not underline(other)

    wait(lambda: selected(308, 491), "Clock did not appear in the bubble", 10)
    snapshot(guest, report, "clock")
    guest.shell("input tap 498 359")
    wait(lambda: selected(491, 308), "Bubble did not forward the tap to Timer", 10)
    snapshot(guest, report, "timer")
    guest.shell("input tap 308 359")
    wait(lambda: selected(308, 491), "Could not return to Clock", 10)


def lock_test(guest, agent):
    # This isolated image starts with keyguard disabled. Use its swipe lock.
    original = guest.shell("cmd lock_settings get-disabled")
    require(original in ("true", "false"), "Unexpected lock setting")
    guest.shell("cmd lock_settings set-disabled false; input keyevent KEYCODE_SLEEP")
    try:
        wait(lambda: "showing=true" in guest.shell("dumpsys window policy"), "No Keyguard")
        agent.tool("manage_virtual_display", expected_error="LOCKSCREEN_VD_DISABLED",
                   op="create", package=CLOCK)
    finally:
        guest.shell("input keyevent KEYCODE_WAKEUP; wm dismiss-keyguard; "
                    f"cmd lock_settings set-disabled {original}")
    wait(lambda: "showing=false" in guest.shell("dumpsys window policy"), "Keyguard still active")
    require(not agent.display("list")["virtual_displays"], "Locked creation left a display")


def sessions(guest, home, report, passed):
    with forward(guest) as port, contextlib.ExitStack() as stack:
        alpha = Agent(stack, home, port, "alpha")
        reader = Agent(stack, home, port, "alpha", "readonly")
        beta = Agent(stack, home, port, "beta")
        observer = Agent(stack, home, port, "beta", "readonly")
        lock_test(guest, alpha)
        passed("Keyguard blocks creation, unlock restores access")
        args = {"name": "shared", "width": 720, "height": 1280, "dpi": 300}
        did = alpha.display("create", package=CLOCK, **args)["virtual_display"]["display_id"]
        require(did > 0, "Invalid Clock display")
        wait(lambda: CLOCK in reader.tool("get_screen_tree", display_id=did), "Clock not visible")
        bubble(guest, report, did)
        # A tap in the Bubble temporarily gives the human control. Never
        # resend a destroy request. Wait out the advertised yield interval.
        clock = alpha.display("list")["virtual_displays"][0]
        require(clock["display_id"] == did and not clock["human_locked"], "Unexpected human lock")
        remaining = clock["human_yield_remaining_ms"]
        require(0 <= remaining <= 5000, "Unexpected human control window")
        time.sleep(remaining / 1000 + .25)
        passed("Clock, Timer and interactive Bubble")
        require(not beta.display("list")["virtual_displays"], "Foreign display visible")
        observer.tool("get_screen_tree", expected_error="INVALID_DISPLAY_ID", display_id=did)
        second = beta.display("create", **args)["virtual_display"]["display_id"]
        require(second > 0 and did != second, "Shared name collided")
        for agent, own in ((alpha, did), (beta, second)):
            displays = agent.display("list")["virtual_displays"]
            require([d["display_id"] for d in displays] == [own], "Incorrect display scope")
        passed("Two agents, separate same-name displays and scoped readonly access")
        alpha.display("destroy", display_id=did)
        beta.display("destroy", display_id=second)
        wait(lambda: not has_bubble(guest, did), "Bubble survived display teardown")
        ctl(guest, "agent", "revoke", "--name", "beta")
        time.sleep(2)
        for peer in (beta, observer):
            reply = peer.send("tools/list", {})
            require("error" in reply, "Revoked certificate retained access")
        require("result" in reader.send("tools/list", {}), "Unrelated agent lost access")
        require(connected(guest, 2), "Unexpected capture or connection state")
        passed("Live revocation of both roles without interrupting the other agent")


def main():
    os.umask(0o077)
    report = ROOT / "target/emulator-reports" / datetime.now(UTC).strftime("%Y%m%dT%H%M%S.%fZ")
    report.mkdir(mode=0o700, parents=True)
    print("Report:", report.relative_to(ROOT))
    started = time.monotonic()
    summary = {"android": 36, "arch": "x86_64", "checks": [], "success": False}

    def passed(label):
        summary["checks"].append(label)
        print("PASS", label)

    def interrupted(*_):
        # A user service can receive SIGTERM again while the emulator is
        # shutting down. Let ExitStack and TemporaryDirectory finish once.
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        raise KeyboardInterrupt

    signal.signal(signal.SIGINT, interrupted)
    signal.signal(signal.SIGTERM, interrupted)
    try:
        sdk = prepare()
        with tempfile.TemporaryDirectory(dir=CACHE, prefix="guest-") as work:
            home = Path(work)
            name = "prism_" + secrets.token_hex(8)
            with emulator(sdk, home, name) as guest:
                passed("Fresh Android 16 AOSP, SELinux enforcing, shell UID 2000")
                install(guest, home)
                passed("Deploy, local CA and two enrolled agents")
                manager(guest, report, first_boot=True)
                passed("Three peer pairings and Shizuku launch from Manager")
                notifications(guest, report)
                passed("Two included and one excluded synthetic notification")
                sessions(guest, home, report, passed)
                check_saved_count(guest, "before shutdown")
                guest.shutdown()
            with emulator(sdk, home, name) as guest:
                check_saved_count(guest, "after cold boot")
                manager(guest, report, first_boot=False)
                with forward(guest) as port, contextlib.ExitStack() as stack:
                    Agent(stack, home, port, "alpha", "readonly")
                passed("Cold reboot preserves pairing, Shizuku permission, agent access and inbox count")
        summary["success"] = True
    except KeyboardInterrupt:
        summary["failure"] = "Interrupted"
        raise SystemExit(130) from None
    except RuntimeError as error:
        summary["failure"] = str(error)
        raise SystemExit("FAIL " + str(error)) from None
    except (subprocess.SubprocessError, OSError, ValueError, KeyError) as error:
        summary["failure"] = type(error).__name__
        raise SystemExit("FAIL " + type(error).__name__) from None
    finally:
        summary["seconds"] = round(time.monotonic() - started, 2)
        (report / "result.json").write_text(json.dumps(summary, indent=2) + "\n")


if __name__ == "__main__":
    main()
