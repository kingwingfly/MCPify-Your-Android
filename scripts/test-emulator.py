"""Run with test-emulator.sh. All writes target a freshly verified AOSP instance."""
import contextlib
import json
import os
import re
import secrets
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
import xml.etree.ElementTree as ET
from datetime import UTC, datetime
from pathlib import Path

from emulator_agent import CLOCK
from emulator_input import TOUCH, check_input, keyboard_panel
from emulator_manager import navigate, screen, snapshot, wait
from emulator_sdk import CACHE, SHIZUKU, emulator, prepare
from mcp_test import BIN, INIT, ROOT, call, process, require

DATA = "/data/local/tmp/phone_mcpd"


class Agent:
    def __init__(self, stack, home, port, name, role="act"):
        profile = home / name
        config = profile / "proxy.toml"
        local = profile / f"forwarded-{role}.toml"
        raw = config.read_text()
        require('target_addr = "127.0.0.1:8765"' in raw, "Unexpected test target")
        local.write_text(raw.replace('target_addr = "127.0.0.1:8765"', f'target_addr = "127.0.0.1:{port}"'))
        self.proc = stack.enter_context(process(BIN / "phone-mcp-proxy", "stdio", "--config", local,
                                               "--endpoint", role, "--preview", "silent"))
        self.seq = 0
        require("result" in self.send("initialize", INIT), "MCP initialization failed")
        call(self.proc, "notifications/initialized", {})
        names = {t["name"] for t in self.send("tools/list", {})["result"]["tools"]}
        added = {"batch", "handoff"} if role == "act" else {"wait_for"}
        require(len(names) == (9 if role == "act" else 3) and added <= names, "Unexpected tool inventory")
        require(not names.intersection({"query_notifications", "manage_capture_rules", "consume_inbox"}),
                "Scoped client discovered private tools")

    def send(self, method, params):
        self.seq += 1
        return call(self.proc, method, params, self.seq, timeout=40)

    def tool(self, method, expected_error=None, **args):
        response = self.send("tools/call", {"name": method, "arguments": args})
        result = response.get("result", {})
        failed = "error" in response or result.get("isError")
        if failed or not result.get("content"):
            if failed and expected_error and expected_error in json.dumps(response):
                return
            codes = ("HUMAN_ACTIVE_YIELD", "VD_HUMAN_LOCKED", "LOCKSCREEN_VD_DISABLED",
                     "INVALID_DISPLAY_ID", "APP_NOT_ALLOWED", "429", "ACT_PAUSED_BY_USER",
                     "LAYOUT_CHANGED", "DISPLAY_CHANGED", "BLOCKED_SENSITIVE_CONTEXT",
                     "SHELL_HELPER_TIMEOUT", "INPUT_BUSY")
            code = next((key for key in codes if key in json.dumps(response)), "unexpected response")
            raise RuntimeError(f"MCP {method} {args.get('op', '')} failed ({code})")
        require(not expected_error, f"MCP {method} succeeded despite expected {expected_error}")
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
    # A clipboard code must not authorize an unverified APK. Fail before
    # consuming that code or changing any of the three existing secrets.
    pin = f"{DATA}/peers/bridge.sha384"
    guest.shell(f"test -s {pin} && mv {pin} {pin}.hold")
    try:
        require("Deploy the non-root Manager" in ctl(guest, "shell-pair", shell=False, expect=False),
                "Unpinned Manager accepted for pairing")
    finally:
        guest.shell(f"mv {pin}.hold {pin}")
    rejected = guest.shell(
        f"cd {DATA} && if bin/phone-mcpd --mode shell peer-cert --peer bridge "
        f"--apk-sha384 {'0' * 96} >/dev/null 2>&1; then echo bad; else echo refused; fi"
    )
    require(rejected == "refused", "Wrong Manager APK digest accepted")
    ctl(guest, "agent", "init")
    # Exercise the same ADB entry point as the Gateway panel. Detect the
    # installed flavor, then make sure a pending request cannot switch modes.
    pairing = ("agent", "pair-usb", "--name", "panel-check")
    ready = ctl(guest, *pairing, profile=home / "panel", shell=False)
    fingerprint = re.search(r"^READY ([0-9a-f]{96})$", ready, re.MULTILINE)
    require(fingerprint, "Gateway could not submit a non-root pairing request")
    check = (*pairing, "--check", fingerprint[1])
    require("UNAVAILABLE" in ctl(guest, *check, profile=home / "panel", shell=False),
            "Pending request reported as approved")
    require("Manager flavor changed" in ctl(guest, *check, "--mode", "root",
            profile=home / "panel", shell=False, expect=False), "Pairing crossed Manager flavors")
    guest.shell(f"{DATA}/bin/phone-mcpd --mode shell authority decide --action reject "
                f"--name panel-check --sha384 {fingerprint[1]}")
    for name in ("alpha", "beta"):
        ctl(guest, "agent", "enroll", "--name", name, profile=home / name)
    # The two legacy fixture profiles used to rely on client elicitation.
    # Preauthorize only the fixtures needed by this scenario.
    packages = [CLOCK, TOUCH] if sys.argv[1:] == ["--touch"] else [CLOCK]
    clients = tomllib.loads(guest.shell(f"cat {DATA}/pki/allowed_clients.toml"))["clients"]
    for leaf in clients:
        if leaf["role"] != "act":
            continue
        name, pin = leaf["label"], leaf["sha384"]
        require(name in ("alpha", "beta") and re.fullmatch("[0-9a-f]{96}", pin), "Unexpected fixture")
        policy = json.dumps({"approval": "allowed_apps", "packages": packages})
        guest.shell(f"echo '{policy}' | {DATA}/bin/phone-mcpd --mode shell authority policy "
                    f"--set-approval --name {name} --sha384 {pin}")
    rule = home / "synthetic.toml"
    rule.write_text('[[rules]]\nid="isolated"\npackage="com.android.shell"\n'
                    'title_regex="^Prism test"\naction="capture_only"\n')
    guest.adb("push", rule, DATA + "/rules.toml")


def system_animations(guest, enabled):
    keys = ("window_animation_scale", "transition_animation_scale", "animator_duration_scale")
    guest.shell("; ".join(f"settings put global {key} {int(enabled)}" for key in keys))


def manager(guest, report, *, first_boot):
    # Coordinates are scoped to the pinned English AOSP image at 900x1860, 360 dpi.
    # Each risky step has a separate Android or authenticated daemon postcondition.
    guest.verify()
    require("900x1860" in guest.shell("wm size") and "360" in guest.shell("wm density"),
            "Unexpected screen geometry")
    guest.shell("settings put system screen_off_timeout 1800000")
    system_animations(guest, False)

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

    def enabled_button(package, label):
        if package + "/" not in guest.shell("dumpsys window | grep mCurrentFocus || true"):
            return None
        xml = guest.shell("p=/data/local/tmp/prism-grant-$$.xml; "
                          "uiautomator dump $p >/dev/null 2>&1 && cat $p; unlink $p 2>/dev/null || true")
        if not xml:
            return None
        nodes = [node for node in ET.fromstring(xml).iter("node")
                 if node.get("package") == package and node.get("enabled") == "true"
                 and node.get("text", "").casefold() == label.casefold()]
        if len(nodes) != 1:
            return None
        left, top, right, bottom = map(int, re.findall(r"-?\d+", nodes[0].get("bounds")))
        if 0 <= left < right <= 900 and 0 <= top < bottom <= 1860:
            return (left + right) // 2, (top + bottom) // 2
        return None

    def press_starter(ready):
        # Binder attachment precedes the WebView redraw. The grant action is
        # tonal and the enabled Start button is blue. Ignore disabled buttons.
        target = (49, 87, 203) if ready else (231, 237, 255)

        started = time.monotonic()

        def visible():
            pixel = screen(guest)
            rows = [y for y in range(555, 1100, 5) if all(
                abs(channel - expected) < 8
                for x in (145, 755) for channel, expected in zip(pixel(x, y), target)
            )]
            if 12 <= len(rows) <= 25 and rows[-1] - rows[0] <= 125:
                guest.shell(f"input tap 450 {rows[len(rows) // 2]}")
                return True
            if time.monotonic() - started < 3:
                return False
            # Scroll momentum depends on guest load. If the button rested
            # outside the sampling band, require its exact label and bounds.
            label = "Start phone service" if ready else "Allow Shizuku"
            button = enabled_button("io.local.phonebridge", label)
            if button is None:
                return False
            guest.shell(f"input tap {button[0]} {button[1]}")
            return True

        wait(visible, "Manager did not render the enabled Shizuku button")

    if first_boot:
        press_starter(False)
        # The system reports focus before Shizuku has drawn its dialog.
        # Locate the real grant button on this disposable guest.
        def grant_ready():
            button = enabled_button("moe.shizuku.privileged.api", "Allow all the time")
            if button is None:
                return False
            snapshot(guest, report, "permission")
            guest.shell(f"input tap {button[0]} {button[1]}")
            return True

        wait(grant_ready, "Expected Shizuku grant button", 20)
    press_starter(True)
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


def expand_bubble(guest, report, did):
    wait(lambda: has_bubble(guest, did), "Missing Display bubble")
    time.sleep(1.5)
    if report is not None:
        snapshot(guest, report, "bubble")
    # First-use SystemUI education can consume the first tap.
    for _ in range(3):
        guest.shell("input tap 62 395; sleep 1.5")
        if "io.local.vdhost/.VdBubbleActivity" in guest.shell("dumpsys activity activities"):
            break
    else:
        raise RuntimeError("Display bubble did not expand")
    guest.shell("input tap 392 1674; sleep .8")  # dismiss the first-use panel


def bubble(guest, report, did):
    expand_bubble(guest, report, did)

    def selected(x, other):
        # The selected-tab underline in DeskClock is independent of the time.
        pixel = screen(guest)
        rows = range(385, 400)

        def underline(column):
            return any(min(pixel(column, row)) > 230 for row in rows)
        return underline(x) and not underline(other)

    wait(lambda: selected(308, 491), "Clock did not appear in the bubble", 10)
    snapshot(guest, report, "clock")
    guest.shell("input tap 498 359")
    wait(lambda: selected(491, 308), "Bubble did not forward the tap to Timer", 10)
    snapshot(guest, report, "timer")
    guest.shell("input tap 308 359")
    wait(lambda: selected(308, 491), "Could not return to Clock", 10)


def check_clock_pip(guest, size):
    """Check actual task pixels. A pinned activity with the right VD size can still be cropped."""
    def frame(stage, landscape=False):
        windows = guest.shell("dumpsys window windows").split("Window #")
        window = next((w for w in windows if "VdPipActivity" in w.split("\n")[0]), "")
        match = re.search(r" frame=\[(\d+),(\d+)\]\[(\d+),(\d+)\]", window)
        require(match, f"Missing PiP bounds after {stage}")
        left, top, right, bottom = map(int, match.groups())
        w, h = right - left, bottom - top
        screen_w, screen_h = (1860, 900) if landscape else (900, 1860)
        require(0 <= left < right <= screen_w and 0 <= top < bottom <= screen_h,
                f"PiP outside the screen after {stage}")
        # AOSP can render correctly even if TextureView briefly makes its
        # buffer as small as the window. Check the source view as well.
        view = guest.shell("dumpsys activity io.local.vdhost/.VdPipActivity")
        child = re.search(r"(?:VdPipActivity\$FrameTexture|android\.view\.TextureView)\{[^\n]*? "
                          r"(-?\d+),(-?\d+)-(-?\d+),(-?\d+)", view)
        require(child, f"Missing PiP texture after {stage}")
        x1, y1, x2, y2 = map(int, child.groups())
        require([x2 - x1, y2 - y1] == size, f"PiP texture followed window size after {stage}")
        pixel = screen(guest, screen_w)
        scale = min(w / size[0], h / size[1])
        cx, cy = (left + right) // 2, (top + bottom) // 2
        # DeskClock's selected tab underline and globe in the same 828x1342 source
        # used by the keyboard check. Measure relative to the current PiP frame.
        x = round(cx + (270 - size[0] / 2) * scale)
        y = round(cy + (135 - size[1] / 2) * scale)
        require(any(min(pixel(x, row)) > 155 for row in range(y - 3, y + 4)),
                f"PiP lost the Clock header after {stage}")
        end = round(cy + size[1] * scale / 2)
        rows = [row for row in range(end - round(165 * scale), end)
                if pixel(cx, row)[0] > 150 and pixel(cx, row)[2] < 100]
        require(rows and abs(rows[0] - (end - 132 * scale)) <= 3
                and abs(rows[-1] - (end - 34 * scale)) <= 3,
                f"PiP cropped or stretched the bottom action after {stage}")
        return cx, cy, w

    def toggle(x, y):
        guest.shell(f"input tap {x} {y}; sleep .08; input tap {x} {y}; sleep 2")

    x, y, initial = frame("Bubble to PiP")
    toggle(x, y)
    require(frame("enlargement")[2] > initial, "PiP did not enlarge")
    try:
        guest.shell("wm user-rotation lock 1; sleep 2")
        frame("rotation", landscape=True)
    finally:
        guest.shell("wm user-rotation lock 0; sleep 2")
    x, y, _ = frame("return to portrait")
    toggle(x, y)
    x, y, final = frame("shrink")
    require(abs(final - initial) <= 2, "PiP did not return to its initial size")

    # Reuse the same pinned task. Some devices reset the texture only when it
    # becomes visible again, after the initial PiP transition looked correct.
    guest.shell("am start -W -a android.settings.SETTINGS >/dev/null; sleep 1")
    frame("opening Settings")
    guest.shell("input keyevent KEYCODE_HOME; sleep 1")
    frame("return to Home")
    guest.shell("input keyevent KEYCODE_SLEEP; sleep 2; input keyevent KEYCODE_WAKEUP; "
                "wm dismiss-keyguard; sleep 2")
    x, y, _ = frame("screen wake")
    toggle(x, y)
    x, y, enlarged = frame("second enlargement")
    require(enlarged > initial, "PiP did not enlarge after screen wake")
    toggle(x, y)
    x, y, _ = frame("second shrink")
    return x, y


def bubble_control(guest, report, agent, reader, did):
    def display():
        item = agent.display("list")["virtual_displays"][0]
        require(item["display_id"] == did and item["dpi"] == 300 and item.get("layout_id"),
                "Reflow lost the Clock display, density or layout identity")
        return item

    def viewport(landscape):
        # SystemUI rotation and the daemon's debounced resize settle separately.
        # Re-read a mismatched pair once, after one Act list credit refills.
        for attempt in range(2):
            if attempt:
                time.sleep(2.1)
            windows = guest.shell("dumpsys window windows").split("Window #")
            bubble = next((w for w in windows if "VdBubbleActivity" in w.split("\n")[0]), "")
            frame = re.search(r" frame=\[(\d+),(\d+)\]\[(\d+),(\d+)\]", bubble)
            if not frame:
                continue
            x, y, right, bottom = map(int, frame.groups())
            size = [(right - x) & ~1, (bottom - y) & ~1]
            item = display()
            actual = [item["width"], item["height"]]
            if (size[0] > size[1]) == landscape and size == actual:
                break
        else:
            require(frame, "Missing Bubble window geometry")
            raise RuntimeError(f"Bubble viewport mismatch ({landscape=}, host={size}, display={actual})")
        meta = check_image(reader, "get_screen_image", display_id=did, max_long_edge=480, size=size)
        require(item["layout_id"] == meta.get("layout_id"), "MCP image uses a stale layout")
        return meta["layout_id"]

    args = dict(display_id=did, expected_package=CLOCK, x=235, y=75)
    portrait = viewport(False)
    # Submit a current layout so only active human control should stop this tap.
    agent.tool("tap", **args, layout_id=portrait, expected_error="HUMAN_ACTIVE_YIELD")
    guest.shell("wm set-ignore-orientation-request true; wm fixed-to-user-rotation enabled; "
                "wm user-rotation lock 1; sleep 1.5")
    try:
        snapshot(guest, report, "landscape")
        wide = viewport(True)
        require(wide != portrait, "Rotation did not change layout identity")

        def selected(x, other):
            pixel = screen(guest, 1860)
            return (any(min(pixel(x, y)) > 230 for y in range(172, 183))
                    and all(min(pixel(other, y)) <= 230 for y in range(172, 183)))

        guest.shell("input tap 1090 133; sleep .6")
        wait(lambda: selected(1090, 710), "Landscape Timer touch missed the display", 6)
        require(display()["human_yield_remaining_ms"] > 0, "Landscape touch did not yield control")
        guest.shell("input tap 710 132; sleep .6")
        wait(lambda: selected(710, 1090), "Landscape Clock touch missed the display", 6)
    finally:
        guest.shell("wm user-rotation lock 0; sleep 1.5")
    restored = viewport(False)
    require(restored not in (portrait, wide), "Returning to portrait reused a stale layout")

    def keyboard_transition(seconds):
        # Sample the actual TaskView while moving. A correct final resolution
        # alone misses the old 546px-wide letterboxed frame.
        until = time.monotonic() + seconds
        while True:
            pixel = screen(guest)
            for x in (55, 845):
                red, green, blue = pixel(x, 420)
                require(blue > 85 and max(red, green) < 65, "Clock lost a Bubble edge during IME change")
            require(any(min(pixel(308, y)) > 230 for y in range(385, 400)),
                    "Clock header moved while the keyboard changed")
            if time.monotonic() >= until:
                return pixel
            time.sleep(.04)

    def check_clock_button(pixel, height):
        # At full resolution the globe spans 99 rows, with its bottom edge
        # 34px above the task's usable bottom. Check both edges for clipping.
        end = 255 + height
        rows = [y for y in range(end - 165, end)
                if pixel(433, y)[0] > 150 and pixel(433, y)[2] < 100]
        require(rows and abs(min(rows) - (end - 132)) <= 3 and abs(max(rows) - (end - 34)) <= 3,
                "Clock did not move its full bottom action above the keyboard")

    # TaskView starts at y=255. SystemUI clips at the initial IME top
    # minus the 108px navigation inset. The taller panel overtakes this clip.
    size = [828, 1342]
    check_clock_button(screen(guest), size[1])
    with keyboard_panel(guest):
        seen = {portrait, wide, restored}
        for index, height in enumerate((776, 724, 776)):
            if index:
                guest.shell("input tap 590 1412")  # change the blank keyboard's height
            pixel = keyboard_transition(1.15 if index else 1.95)
            require("mInputShown=true" in guest.shell("dumpsys input_method | grep mInputShown="),
                    "Test keyboard did not stay open")
            # Check the actual panel edge independently of the reported insets.
            # A misplaced keyboard can hide the Clock despite a correct VD size.
            keyboard_top = 980 if index == 1 else 1140
            color = bytes.fromhex("258c76" if index == 1 else "27b385")
            require(pixel(433, keyboard_top - 4) != color and pixel(433, keyboard_top + 4) == color,
                    "Test keyboard painted at the wrong height")
            check_clock_button(pixel, height)
            item = display()
            require([item["width"], item["height"]] == size and item["layout_id"] not in seen,
                    "Keyboard reflow resized the display or retained stale coordinates")
            meta = check_image(reader, "get_screen_image", display_id=did, max_long_edge=480, size=size)
            require(meta["layout_id"] == item["layout_id"], "Keyboard and MCP layouts diverged")
            seen.add(item["layout_id"])
        guest.shell("input keyevent KEYCODE_BACK")
        check_clock_button(keyboard_transition(1.3), size[1])
        restored = viewport(False)
        require(restored not in seen, "Dismissing the keyboard reused an old layout")

    guest.shell("input tap 310 295; input tap 310 295; sleep .35; input tap 559 334; sleep .5")
    require(display()["human_locked"], "Manual lock did not engage")
    agent.tool("tap", **args, expected_error="VD_HUMAN_LOCKED")
    # The center of the expanded controls opens the desktop viewer. Only
    # tap the lock badge after the six-second toolbar timeout.
    time.sleep(6.4)
    guest.shell("input tap 450 306; sleep .35; input tap 557 336; sleep .5; input tap 340 334; sleep 1.5")
    unlocked = display()
    require(not unlocked["human_locked"], "Manual lock did not release")
    snapshot(guest, report, "pip")
    require("mode=pinned" in guest.shell("dumpsys activity activities"), "Missing picture in picture")
    # The old texture could survive one cycle and then crop the top-left
    # after the second screen wake with normal system animations.
    check_clock_pip(guest, size)
    try:
        system_animations(guest, True)
        cx, cy = check_clock_pip(guest, size)
        snapshot(guest, report, "pip-restored")
    finally:
        system_animations(guest, False)
    require(unlocked["layout_id"] == display()["layout_id"] == restored, "PiP changed the guest layout")
    agent.tool("tap", **args, layout_id=portrait, expected_error="LAYOUT_CHANGED")
    agent.tool("tap", **args, layout_id=restored)
    guest.shell(f"input swipe {cx} {cy} 450 1700 600; sleep 1")
    return display()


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


def check_image(client, method, *, size=(720, 1280), **args):
    reply = client.send("tools/call", {"name": method, "arguments": args})
    blocks = reply.get("result", {}).get("content", [])
    if "error" in reply or reply.get("result", {}).get("isError"):
        codes = ("BLOCKED_SENSITIVE_CONTEXT", "FLAG_SECURE", "secure_layer_check_unavailable",
                 "DISPLAY_CHANGED", "SHELL_HELPER_TIMEOUT", "SNAPSHOT_FOREGROUND_CHANGED",
                 "image processing failed", "screencap failed", "429")
        cause = next((code for code in codes if code in json.dumps(reply)), "unexpected response")
        raise RuntimeError(f"{method} capture failed ({cause})")
    require(len(blocks) == 2 and blocks[1]["type"] == "image" and blocks[1]["data"].startswith("/9j/"),
            f"{method} did not return a JPEG")
    result = json.loads(blocks[0]["text"])
    if method == "tap":
        require(result["executed"] and result["feedback"]["available"], "Post-action image unavailable")
        result = result["feedback"]
    require(result["orig_size"] == list(size) and result["foreground_pkg"] == CLOCK,
            "Captured the wrong display")
    return result


def check_batch(agent, did):
    # Clock and Timer tabs of the fixed test image. Bubble checks the final Clock tab.
    timer = {"op": "tap", "x": 410, "y": 75}
    clock = {"op": "tap", "x": 235, "y": 75}
    args = {"display_id": did, "expected_package": CLOCK}
    result = json.loads(agent.tool("batch", **args, steps=[{**timer, "settle_ms": 500}, clock]))
    require(result["completed"] == 2 and result["stopped_at"] is None, "Batch did not finish")
    missing = {"op": "tap", "selector": {"desc": "Not present on this display"}}
    reply = agent.send("tools/call", {"name": "batch", "arguments": {**args, "steps": [clock, missing, timer]}})
    outcome = reply.get("result", {})
    require(outcome.get("isError"), "Failed batch did not stop")
    progress = outcome.get("structuredContent") or json.loads(outcome["content"][0]["text"])
    require(progress["completed"] == 1 and progress["stopped_at"] == 2 and not progress["uncertain"]
            and progress["reason"] in ("SCREEN_TREE_UNAVAILABLE", "SELECTOR_NOT_FOUND"),
            "Incorrect batch progress")


def check_clock_launch(reader, reply, did, *, reopened=False):
    launch = reply["launch"]
    require(did > 0 and launch["package"] == CLOCK and isinstance(launch["ready"], bool),
            "Launch did not identify the expected Clock target")
    if launch["ready"]:
        require(launch["source"] == "foreground", "Launch readiness lacks a checked foreground")
    else:
        require(launch["next"] == "wait_for" and launch["condition"] == "foreground"
                and launch["do_not_relaunch"] is True, "Delayed launch lacks a safe wait instruction")
        print("Clock launch pending, checking the same display without relaunching")
    if reopened:
        expected = "refresh_screen_before_continuing" if launch["ready"] else "wait_for"
        require(reply["next"] == expected, "Reopen did not preserve the required next step")
    # Probe immediately. Waiting for the Bubble first hides the window startup race.
    visible = json.loads(reader.tool("wait_for", condition="foreground", package=CLOCK, display_id=did))
    require(visible["matched"] and not visible["timed_out"] and visible["display_id"] == did
            and visible["foreground_pkg"] == CLOCK, "Clock missing on the requested display")


def check_handoff(guest, agent, other, reader, did, size):
    # Simulate the owner opening Clock from the launcher's icon. Only the
    # guest shell interacts with the main display, never a delegated agent.
    guest.verify()
    guest.shell(f"input keyevent KEYCODE_HOME; am start -W --display 0 -a android.intent.action.MAIN "
                f"-c android.intent.category.LAUNCHER -f 0x10200000 -n {CLOCK}/.DeskClock >/dev/null")
    wait(lambda: not has_bubble(guest, did), "Taking Clock did not remove its Bubble")
    other.tool("handoff", op="status", display_id=did, expected_error="INVALID_DISPLAY_ID")
    other.tool("handoff", op="wait", display_id=did, timeout_ms=100, expected_error="INVALID_DISPLAY_ID")
    status = json.loads(agent.tool("handoff", op="status", display_id=did))
    require(status["status"] == "on_phone" and status["can_reopen"], "No recoverable Clock handoff")
    require(json.loads(agent.tool("handoff", op="wait", display_id=did, timeout_ms=100)) == status,
            "Waiting on a retired display changed the handoff")
    key = {"op": "reopen", "display_id": did, "closed_at_ms": status["closed_at_ms"]}
    agent.tool("handoff", **key, expected_error="FOREGROUND_CONFLICT")
    require(CLOCK in guest.shell("dumpsys window | grep mCurrentFocus || true"), "Agent moved user's app")
    guest.shell("input keyevent KEYCODE_HOME; sleep 1")
    new = json.loads(agent.tool("handoff", **key))
    fresh = new["display_id"]
    require(new["status"] == "reopened" and fresh > 0 and fresh != did, "Reopen reused the retired display")
    check_clock_launch(reader, new, fresh, reopened=True)
    wait(lambda: has_bubble(guest, fresh), "Reopen did not restore the Bubble")
    agent.tool("tap", display_id=fresh, x=235, y=75, expected_error="SCREEN_REFRESH_REQUIRED")
    check_image(reader, "get_screen_image", display_id=fresh, max_long_edge=480, size=size)
    agent.tool("handoff", **key, expected_error="HANDOFF_EXPIRED")
    return fresh


def sessions(guest, home, report, passed):
    with forward(guest) as port, contextlib.ExitStack() as stack:
        alpha = Agent(stack, home, port, "alpha")
        reader = Agent(stack, home, port, "alpha", "readonly")
        beta = Agent(stack, home, port, "beta")
        observer = Agent(stack, home, port, "beta", "readonly")
        lock_test(guest, alpha)
        passed("Keyguard blocks creation, unlock restores access")
        args = {"name": "shared", "width": 720, "height": 1280, "dpi": 300}
        created = alpha.display("create", package=CLOCK, **args)
        did = created["virtual_display"]["display_id"]
        check_clock_launch(reader, created, did)
        info = reader.send("resources/read", {"uri": "phone://status"})
        status = json.loads(info["result"]["contents"][0]["text"])
        require(status.get("manager_path") and status["approval"] == "allowed_apps"
                and not status["shared_conversations"], "Unexpected shell permissions")
        passed("Manager-backed shell policy, preapproved Clock and no message sharing")
        check_image(reader, "get_screen_image", display_id=did, max_long_edge=480)
        tree = reader.send("tools/call", {"name": "get_screen_tree", "arguments": {"display_id": did}})
        if "SCREEN_TREE_UNAVAILABLE" in json.dumps(tree):
            reader.tool("wait_for", display_id=did, condition="gone", selector={"text": "Clock"},
                        expected_error="SCREEN_TREE_UNAVAILABLE")
            alpha.tool("input_text", display_id=did, expected_package=CLOCK, text="test",
                       expected_error="EDITOR_TREE_UNAVAILABLE")
            passed("Missing private tree proves neither absence nor a writable editor")
        else:
            require(json.loads(tree["result"]["content"][0]["text"])["elements"], "Empty tree reported as valid")
            passed("Private display exposes real controls")
        check_image(alpha, "tap", display_id=did, expected_package=CLOCK, x=235, y=75, feedback={"image": True})
        # A batch consumes one rate-limit credit per step, even when stopped early.
        time.sleep(6)
        check_batch(alpha, did)
        passed("Foreground wait, private JPEG, action feedback and batch stop before step three")
        bubble(guest, report, did)
        clock = bubble_control(guest, report, alpha, reader, did)
        # A tap in the Bubble temporarily gives the human control. Never
        # resend a destroy request. Wait out the advertised yield interval.
        require(clock["display_id"] == did and not clock["human_locked"], "Unexpected human lock")
        remaining = clock["human_yield_remaining_ms"]
        require(0 <= remaining <= 5000, "Unexpected human control window")
        # The handoff test makes several Act calls, including rejected ones.
        # Let two credits refill (30/min) even if the user has already released.
        time.sleep(max(remaining / 1000, 4) + .25)
        passed("Clock, Timer, Bubble rotation and keyboard reflow, stale coordinates and manual takeover")
        passed("Full PiP frame and stable layout through zoom, rotation, app switching and screen wake")
        did = check_handoff(guest, alpha, beta, reader, did, (clock["width"], clock["height"]))
        passed("Phone takeover, explicit reopen, fresh-read requirement and stale handoff rejection")
        require(not beta.display("list")["virtual_displays"], "Foreign display visible")
        observer.tool("get_screen_tree", expected_error="INVALID_DISPLAY_ID", display_id=did)
        observer.tool("get_screen_tree", expected_error="INVALID_DISPLAY_ID", display_id=did, image_if_sparse=True)
        observer.tool("wait_for", expected_error="INVALID_DISPLAY_ID", display_id=did,
                      condition="foreground", package=CLOCK)
        observer.tool("wait_for", expected_error="INVALID_DISPLAY_ID", display_id=did,
                      condition="editor", package=CLOCK, timeout_ms=0)
        second = beta.display("create", **args)["virtual_display"]["display_id"]
        require(second > 0 and did != second, "Shared name collided")
        for agent, own in ((alpha, did), (beta, second)):
            displays = agent.display("list")["virtual_displays"]
            require([d["display_id"] for d in displays] == [own], "Incorrect display scope")
        passed("Two agents, separate same-name displays and scoped readonly access")
        # Reserve one fresh credit per identity before the single teardown.
        time.sleep(2.1)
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
                if sys.argv[1:] == ["--touch"]:
                    from emulator_touch import check_top_insets, check_touch
                    summary["top_insets"] = check_top_insets(guest)
                    passed("Task-local top insets reflowed content and restored it without moving primary focus")
                    install(guest, home)
                    manager(guest, report, first_boot=True)
                    with forward(guest) as port, contextlib.ExitStack() as stack:
                        agent = Agent(stack, home, port, "alpha")
                        reader = Agent(stack, home, port, "alpha", "readonly")
                        summary["max_error_px"] = check_touch(guest, agent, reader, expand_bubble)
                    passed("MCP, portrait and landscape Bubble hit all targets and focused the editor")
                    summary["success"] = True
                    return
                summary["input"] = check_input(guest, home)
                passed("Continuous path, double tap, invalid batch and client disconnect")
                passed("Private editor checks preserved the primary keyboard connection and both empty fields")
                passed("Empty text, visible, web and numeric password fields remain protected after unmasking")
                passed("Optional sparse image, no blind text entry and secure window rejection")
                install(guest, home)
                passed("Deploy, local CA and two enrolled agents")
                manager(guest, report, first_boot=True)
                passed("Three peer pairings and Shizuku launch from Manager")
                guest.verify()
                guest.shell("am force-stop io.local.phonebridge")
                wait(lambda: "bridge_connected=false" in ctl(guest, "status"), "Stale Manager connection")
                guest.shell("am start -W -n io.local.phonebridge/.MainActivity >/dev/null")
                wait(lambda: connected(guest, 0), "Manager failed to authenticate after process replacement")
                passed("Manager signer pin, process restart and fresh Binder-bound session")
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
