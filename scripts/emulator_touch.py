"""Pixel-to-touch checks on a fresh, pinned Android guest. No real phone transport."""
import base64
import io
import json
import re
import secrets
import select
import time

from PIL import Image, ImageChops

from emulator_agent import CLOCK
from emulator_input import TOP_INSET_DEX, TOUCH, TOUCH_APK, ime_binding
from mcp_test import ROOT, process, require


COLORS = {"first": (255, 0, 255), "second": (0, 255, 255),
          "middle": (0, 255, 0), "editor": (255, 255, 0)}


def centers(image):
    """Locate the rendered targets independently of window geometry and event coordinates."""
    channels = image.convert("RGB").split()
    points = {}
    for key, color in COLORS.items():
        masks = [ch.point([255 if abs(n - v) < 16 else 0 for n in range(256)])
                 for ch, v in zip(channels, color)]
        mask = ImageChops.darker(ImageChops.darker(masks[0], masks[1]), masks[2])
        bounds = mask.getbbox()
        require(bounds, f"Missing {key} target")
        left, top, right, bottom = bounds
        w, h = right - left, bottom - top
        require(8 < w < image.width / 2 and 8 < h < image.height / 3
                and mask.histogram()[255] >= .80 * w * h, f"Ambiguous {key} target")
        points[key] = ((left + right) / 2, (top + bottom) / 2)
    return points


def markers(guest):
    log = guest.shell("logcat -d -s System.out:I | grep -F 'PRISM_TOUCH ' || true")
    return re.findall(r"PRISM_TOUCH (first|second|middle|editor|focus) (-?\d+|true|false) (-?\d+|true|false)", log)


def measure(guest, tap, points):
    start = len(markers(guest))
    for x, y in points.values():
        tap(round(x), round(y))
        time.sleep(.55)
    # Wait only for the synthetic editor's delayed focus report. Never repeat input.
    until = time.monotonic() + 3
    while True:
        hits = markers(guest)[start:]
        if len(hits) >= 5 or time.monotonic() >= until:
            break
        time.sleep(.15)
    require([p[0] for p in hits] == [*COLORS, "focus"], "Wrong or missing touch target")
    require(hits[-1][1:] == ("false", "true"), "Editor did not acquire fresh focus on tap")
    delta = max(abs(int(n)) for row in hits[:-1] for n in row[1:])
    require(delta <= 2, f"Touch missed center by {delta} pixels")
    return delta


def measure_mcp(guest, agent, reader, did):
    reply = reader.send("tools/call", {"name": "get_screen_image", "arguments": {
        "display_id": did, "max_long_edge": 1100, "som_overlay": False}})
    result = reply.get("result", {})
    require(not result.get("isError") and len(result.get("content", [])) == 2, "Missing calibration frame")
    meta, part = result["content"]
    info = json.loads(meta["text"])
    require(info["display_id"] == did and info["foreground_pkg"] == TOUCH and not info["som_overlay"],
            "Unexpected calibration display")
    with Image.open(io.BytesIO(base64.b64decode(part["data"]))) as frame:
        require(list(frame.size) == info["out_size"], "MCP image size mismatch")
        w, h = info["orig_size"]
        require(w > frame.width and h > frame.height, "Expected a scaled MCP image")
        # Round each axis independently. The two output dimensions are integers.
        points = {key: (x * w / frame.width, y * h / frame.height) for key, (x, y) in centers(frame).items()}

    def tap(x, y):
        response = agent.tool("tap", display_id=did, layout_id=info["layout_id"], x=x, y=y, expected_package=TOUCH)
        require(json.loads(response)["executed"], "Probe tap did not execute")

    return measure(guest, tap, points)


def measure_bubble(guest, landscape):
    guest.verify()
    with Image.open(io.BytesIO(guest.adb("exec-out", "screencap", "-p"))) as frame:
        require((frame.width > frame.height) == landscape, "Bubble orientation did not settle")
        points = centers(frame)
    return measure(guest, lambda x, y: guest.shell(f"input tap {x} {y}"), points)


def wait_for_release(agent, did):
    displays = agent.display("list")["virtual_displays"]
    require(len(displays) == 1 and displays[0]["display_id"] == did and not displays[0]["human_locked"],
            "Unexpected display after Bubble interaction")
    remaining = displays[0]["human_yield_remaining_ms"]
    require(0 <= remaining <= 5000, "Unexpected human control window")
    time.sleep(remaining / 1000 + .3)


def check_touch(guest, agent, reader, expand_bubble):
    guest.verify()
    guest.shell("input keyevent KEYCODE_HOME; sleep 1")
    require(b"Success" in guest.adb("install", TOUCH_APK), "Touch probe installation failed")
    try:
        created = agent.display("create", name="touch", package=TOUCH, width=992, height=1748, dpi=420)
        did = created["virtual_display"]["display_id"]
        require(did > 0 and created["launch"]["ready"], "Touch probe launch failed")
        time.sleep(1)
        require(guest.shell("logcat -d -s System.out:I | grep -F 'PRISM_INSETS ' | tail -1")
                .endswith("PRISM_INSETS 0 0"), "The daemon applied an inset to an unlisted package")
        errors = {"mcp": measure_mcp(guest, agent, reader, did)}
        expand_bubble(guest, None, did)
        time.sleep(1.2)
        errors["portrait"] = measure_bubble(guest, False)
        wait_for_release(agent, did)
        errors["resized_mcp"] = measure_mcp(guest, agent, reader, did)
        guest.shell("wm set-ignore-orientation-request true; wm fixed-to-user-rotation enabled; "
                    "wm user-rotation lock 1; sleep 2.8")
        try:
            errors["landscape"] = measure_bubble(guest, True)
        finally:
            guest.shell("wm user-rotation lock 0; sleep 2.2")
        wait_for_release(agent, did)
        agent.display("destroy", display_id=did)
        return errors
    finally:
        guest.verify()
        require(b"Success" in guest.adb("uninstall", TOUCH), "Touch probe removal failed")


def primary_geometry(guest, *, startup=False):
    """Use only the pinned guest's display-0 frame, system bars and focus."""
    windows = guest.shell("dumpsys window displays")
    primary = next((block for block in windows.split("Display: mDisplayId=")[1:]
                    if block.split()[0] == "0"), "")
    launcher = "launcher" in next((line for line in primary.splitlines() if "mCurrentFocus=" in line), "")
    if startup and not launcher:
        return None
    require(launcher, "Primary launcher lost focus")
    # Provider dumps later in this block repeat the same bar frames. Only
    # compare the live InsetsState for the pinned guest's main display.
    state = primary.partition("WindowInsetsStateController")[2]
    bars = set(re.findall(r"^ +InsetsSource id=\S+ type=(statusBars|navigationBars) "
                          r"frame=(\[-?\d+,-?\d+\]\[-?\d+,-?\d+\])", state, re.MULTILINE))
    frame = re.search(r"mDisplayFrame=Rect\(0, 0 - (\d+), (\d+)\)", state)
    complete = frame and len(bars) == 2 and {name for name, _ in bars} == {"statusBars", "navigationBars"}
    if startup and not complete:
        return None
    require(complete, "Missing primary geometry in the disposable guest")
    require(guest.shell("dumpsys input | grep 'FocusedDisplayId:'") == "FocusedDisplayId: 0",
            "Control stole primary focus")
    return frame.groups(), bars


def probe_line(worker, command=None):
    if command:
        worker.stdin.write(command)
    require(select.select([worker.stdout], [], [], 10)[0], "Timed out waiting for the inset control")
    return worker.stdout.readline(96).strip()


def exercise_insets(guest, worker, primary):
    start = re.fullmatch(rb"ready=([1-9]\d*)", probe_line(worker))
    require(start, "Missing private control display")
    did = int(start[1])
    guest.shell(f"am start -W --display {did} -n {TOUCH}/.TouchProbe >/dev/null; sleep 1")
    baseline = None
    results = []
    for top, bottom in ((0, 0), (1, 0), (1, 566), (1, 0), (45, 0), (90, 0), (135, 0), (0, 0)):
        require(probe_line(worker, b"n") == f"top={top} bottom={bottom}".encode(), "Inset transaction failed")
        # Wait for the application to report what Android actually dispatched.
        deadline = time.monotonic() + 4
        while True:
            insets = guest.shell("logcat -d -s System.out:I | grep -F 'PRISM_INSETS ' | tail -1")
            if insets.endswith(f"PRISM_INSETS {top} {bottom}"):
                break
            require(time.monotonic() < deadline, "Application did not receive both expected inset heights")
            time.sleep(.1)
        time.sleep(.3)
        row = probe_line(worker, b"f")
        require(re.fullmatch(rb"points(?: \d+){8}", row), "Missing rendered marker positions")
        coords = list(map(int, row.split()[1:]))
        if baseline is None:
            baseline = coords
        offsets = [v - initial for v, initial in zip(coords, baseline)]
        require(offsets == [0, 0, 0, top, 0, (top - bottom) // 2, 0, -bottom],
                "Insets failed to reflow fitted content or moved a fixed target")
        points = dict(zip(COLORS, zip(coords[::2], coords[1::2])))
        guest.verify()
        delta = measure(guest, lambda x, y: guest.shell(f"input -d {did} tap {x} {y}"), points)
        actual = primary_geometry(guest)
        require(actual == primary, f"Primary geometry changed at {top}/{bottom} px from {primary} to {actual}")
        _, token_display, shown, _ = ime_binding(guest)
        require(token_display != str(did) and not shown, "System keyboard moved to the control")
        results.append({"top": top, "bottom": bottom, "center_y": coords[1::2], "max_error_px": delta})
    return results


def check_package_switch(guest, root):
    """Exercise the shipping worker on its own guest-only VD with a synthetic allowlist."""
    guest.verify()
    cmd = f"CLASSPATH={root}/helper.dex app_process64 /system/bin io.local.vdhost.ShellHelper worker"
    with process("adb", "-s", guest.serial, "shell", "-T", cmd) as worker:
        def receive(event=None):
            until = time.monotonic() + 8
            while time.monotonic() < until:
                require(select.select([worker.stdout], [], [], 8)[0], "Missing task layout event")
                row = json.loads(worker.stdout.readline())
                if row.get("event") == event:
                    return row
            raise RuntimeError("Timed out waiting for task layout")

        def request(command, **args):
            worker.stdin.write(json.dumps(dict(cmd=command, **args)).encode() + b"\n")
            reply = receive()
            require(reply.get("ok"), "Task layout command failed")
            return reply

        require(receive().get("ready"), "Control worker did not start")
        did = request("vd-create", name="package-check", width=992, height=1748, dpi=420,
                      top_inset_packages=[TOUCH])["display_id"]
        require(did > 0, "Unexpected control display")
        try:
            for pkg, activity in ((TOUCH, "TouchProbe"), (CLOCK, "DeskClock"), (TOUCH, "TouchProbe")):
                guest.shell(f"am start -W --display {did} -n {pkg}/.{activity} >/dev/null")
                require(receive("vd_top_inset_needed")["display_id"] == did, "Wrong layout target")
                require(request("vd-sync-top", display_id=did)["changed"], "Missing task change")
                require(not request("vd-sync-top", display_id=did)["changed"], "Repeated layout change")
                time.sleep(.5)
                if pkg == TOUCH:
                    require(guest.shell("logcat -d -s System.out:I | grep -F 'PRISM_INSETS ' | tail -1")
                            .endswith("PRISM_INSETS 1 0"), "Selected task missed its one-pixel inset")
        finally:
            request("vd-destroy", display_id=did, remove_task=True)
            worker.stdin.write(b"quit\n")
            require(worker.wait(timeout=8) == 0, "Package control cleanup failed")


def check_top_insets(guest):
    """Only the shell control owns this VD. No daemon, Manager or personal device is involved."""
    guest.verify()
    guest.shell("input keyevent KEYCODE_WAKEUP; wm dismiss-keyguard; "
                "settings put system screen_off_timeout 1800000; input keyevent KEYCODE_HOME; sleep 1")
    root = "/data/local/tmp/prism_insets_" + secrets.token_hex(8)
    require(b"Success" in guest.adb("install", TOUCH_APK), "Control installation failed")
    try:
        guest.shell(f"mkdir -m 700 {root}")
        guest.adb("push", TOP_INSET_DEX, root + "/probe.dex")
        guest.adb("push", ROOT / "phone-vd-host/dist/shell_helper.dex", root + "/helper.dex")
        guest.shell(f"chmod 444 {root}/*.dex")
        # Boot can finish before the launcher and system bars settle. Wait
        # only before creating a display. Never reset the baseline mid-test.
        deadline = time.monotonic() + 25
        primary, stable_since = None, time.monotonic()
        while True:
            sample = primary_geometry(guest, startup=True)
            if sample is None or sample != primary:
                primary, stable_since = sample, time.monotonic()
            elif time.monotonic() - stable_since >= 1:
                break
            require(time.monotonic() < deadline, "Guest launcher and system bars did not settle")
            time.sleep(.3)
        cmd = (f"CLASSPATH={root}/probe.dex:{root}/helper.dex "
               "app_process64 /system/bin io.local.vdhost.TopInsetProbe")
        with process("adb", "-s", guest.serial, "shell", "-T", cmd) as worker:
            try:
                results = exercise_insets(guest, worker, primary)
            finally:
                if worker.poll() is None:
                    worker.stdin.write(b"q")
                require(worker.wait(timeout=8) == 0, "Inset control cleanup failed")
        require(primary_geometry(guest) == primary, "Primary changed after releasing the control")
        check_package_switch(guest, root)
        return results
    finally:
        guest.verify()
        guest.shell(f"rm -f {root}/probe.dex {root}/helper.dex; rmdir {root}")
        require(b"Success" in guest.adb("uninstall", TOUCH), "Control removal failed")
