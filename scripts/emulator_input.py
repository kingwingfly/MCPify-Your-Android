"""Build permission-free Android fixtures exclusively for a fresh test AVD."""
import contextlib
import io
import json
import os
from pathlib import Path
import re
import secrets
import select
import subprocess
import sys
import tarfile
import tempfile
import time

from emulator_sdk import CACHE
from emulator_agent import agent_service
from mcp_test import BIN, INIT, ROOT, call, process, require

PACKAGE = "io.local.prisminputprobe"
APK = CACHE / "input-probe.apk"
IME = "io.local.prismimeprobe"
IME_APK = CACHE / "ime-probe.apk"
PRIMARY = "io.local.prismprimaryprobe"
PRIMARY_APK = CACHE / "primary-input-probe.apk"
TOUCH = "io.local.prismtouchprobe"
TOUCH_APK = CACHE / "touch-probe.apk"
TOP_INSET_DEX = CACHE / "top-inset-probe.dex"
CHAT = "io.local.prismchatprobe"
CHAT_APK = CACHE / "chat-probe.apk"


def probe_dex(apk, tests, helpers=()):
    archive = io.BytesIO()
    with tarfile.open(fileobj=archive, mode="w") as inputs:
        inputs.add(ROOT / "android-common/stubs", arcname="common")
        inputs.add(apk.STUBS_DIR, arcname="stubs")
        inputs.add(apk.HOST_DIR / "tests/stubs", arcname="stubs")
        for name in tests:
            inputs.add(apk.HOST_DIR / f"tests/{name}.java", arcname=f"{name}.java")
        for name in helpers:
            inputs.add(apk.SRC_DIR / f"io/local/vdhost/{name}.java", arcname=f"{name}.java")
        inputs.add(apk.R8_JAR, arcname="r8.jar")
    script = """
        cd /tmp
        tar xf -
        mkdir api app out
        javac --release 11 -d api $(find common stubs -name '*.java') >&2
        javac --release 11 -cp api -d app ./*.java >&2
        java -cp r8.jar com.android.tools.r8.D8 --release --min-api 31 --output out $(find app -name '*.class') >&2
        cat out/classes.dex
    """
    dex = subprocess.run(["podman", "run", "--rm", "-i", "--network=none", apk.PODMAN_IMAGE,
                          "sh", "-ec", script], input=archive.getvalue(), stdout=subprocess.PIPE, check=True).stdout
    require(dex.startswith(b"dex"), "Invalid input fixture")
    return dex


def build_probe(*, touch=False):
    # Use only test signing keys. No fixture belongs in a release component.
    sys.path.insert(0, str(ROOT / "phone-vd-host"))
    import build as apk

    if touch:
        # Keep the calibration app independent of the IME, display and chat fixtures.
        TOP_INSET_DEX.write_bytes(probe_dex(apk, ("FocusDisplayProbe", "TopInsetProbe"), ("TaskInset",)))
        dex = probe_dex(apk, ("TouchProbe",))
        outputs = ((TOUCH, TOUCH_APK),)
    else:
        dex = probe_dex(apk, ("InputProbe", "KeyboardProbe", "DisplayImeProbe", "FocusDisplayProbe",
                              "PasswordProbe", "ChatProbe"), ("EditorTarget", "MiniJson"))
        outputs = ((PACKAGE, APK), (PRIMARY, PRIMARY_APK), (CHAT, CHAT_APK), (IME, IME_APK))
    with tempfile.TemporaryDirectory() as temp:
        apk.SHARED_CACHE = Path(temp)
        for package, output in outputs:
            sections = probe_sections(apk, dex, package)
            output.write_bytes(apk.sign_apk_v2_v3(*sections))


def probe_sections(apk, dex, package):
    from apk_resources import single_xml_table

    manifest = apk.AxmlBuilder(sorted([*apk.MANIFEST_ATTR_RES_IDS, ("resource", 0x01010025)],
                                      key=lambda attr: attr[1]))
    ns = apk.ANDROID_NS
    string, number, flag = apk.TYPE_STRING, apk.TYPE_INT_DEC, apk.TYPE_INT_BOOLEAN
    manifest.start_ns("android", ns)
    manifest.start_tag("manifest", [(None, "package", string, package),
                                    (ns, "versionCode", number, 1), (ns, "versionName", string, "0.1.0")])
    manifest.start_tag("uses-sdk", [(ns, "minSdkVersion", number, 31), (ns, "targetSdkVersion", number, 37)])
    manifest.end_tag("uses-sdk")
    manifest.start_tag("application", [(ns, "allowBackup", flag, False)])
    if package != IME:
        activity = {CHAT: CHAT + ".ChatProbe", TOUCH: TOUCH + ".TouchProbe"}.get(package, PACKAGE + ".InputProbe")
        manifest.start_tag("activity", [(ns, "name", string, activity),
                                        (ns, "theme", apk.TYPE_REFERENCE, apk.THEME_MATERIAL_NO_ACTION_BAR),
                                        (ns, "exported", flag, True), (ns, "allowEmbedded", flag, True),
                                        (ns, "resizeableActivity", flag, True), (ns, "excludeFromRecents", flag, True)])
        manifest.start_tag("intent-filter", [])
        for tag, name in [("action", "android.intent.action.MAIN"), ("category", "android.intent.category.LAUNCHER")]:
            manifest.start_tag(tag, [(ns, "name", string, name)])
            manifest.end_tag(tag)
        manifest.end_tag("intent-filter")
        manifest.end_tag("activity")
        manifest.end_tag("application")
        manifest.end_tag("manifest")
        manifest.end_ns("android", ns)
        return apk.build_aligned_zip([("AndroidManifest.xml", manifest.build(), False),
                                      ("classes.dex", dex, False)])
    # Keep the test keyboard in its own process and package, independent of both test editors.
    manifest.start_tag("service", [(ns, "name", string, PACKAGE + ".KeyboardProbe"),
                                   (ns, "permission", string, "android.permission.BIND_INPUT_METHOD"),
                                   (ns, "exported", flag, True)])
    manifest.start_tag("intent-filter", [])
    manifest.start_tag("action", [(ns, "name", string, "android.view.InputMethod")])
    manifest.end_tag("action")
    manifest.end_tag("intent-filter")
    manifest.start_tag("meta-data", [(ns, "name", string, "android.view.im"),
                                     (ns, "resource", apk.TYPE_REFERENCE, 0x7f010000)])
    for tag in ("meta-data", "service", "application", "manifest"):
        manifest.end_tag(tag)
    manifest.end_ns("android", ns)
    ime = apk.AxmlBuilder([])
    ime.start_tag("input-method", [])
    ime.end_tag("input-method")
    return apk.build_aligned_zip([("AndroidManifest.xml", manifest.build(), False),
                                  ("resources.arsc", single_xml_table(IME, "ime"), False),
                                  ("res/xml/ime.xml", ime.build(), False), ("classes.dex", dex, False)])


@contextlib.contextmanager
def keyboard_panel(guest, *, animate=True):
    """Select the blank test IME only inside our disposable guest."""
    guest.verify()
    panel = IME + "/" + PACKAGE + ".KeyboardProbe"
    previous = guest.shell("settings get secure default_input_method")
    require(previous and previous in guest.shell("ime list -s").splitlines(), "No guest keyboard")
    require(b"Success" in guest.adb("install", IME_APK), "Keyboard fixture installation failed")
    try:
        guest.verify()
        require(panel in guest.shell("ime list -a -s").splitlines(), "Missing test keyboard")
        # The rest of this isolated guest runs with animations disabled.
        if animate:
            guest.shell("settings put global animator_duration_scale 1; "
                        "settings put global transition_animation_scale 1; "
                        "settings put global window_animation_scale 1")
        guest.adb("shell", "ime", "enable", panel)
        guest.adb("shell", "ime", "set", panel)
        require(guest.shell("settings get secure default_input_method") == panel, "Test keyboard not selected")
        yield
    finally:
        guest.verify()
        if animate:
            guest.shell("settings put global animator_duration_scale 0; "
                        "settings put global transition_animation_scale 0; "
                        "settings put global window_animation_scale 0")
        guest.adb("shell", "ime", "set", previous)
        require(b"Success" in guest.adb("uninstall", IME), "Keyboard fixture removal failed")
        require(previous == guest.shell("settings get secure default_input_method"), "Guest keyboard changed")


def events(guest):
    # Only the synthetic app emits these fixed markers in this fresh guest.
    output = guest.shell("logcat -d -s System.out:I | grep -F 'PRISM_PROBE ' || true")
    return re.findall(r"PRISM_PROBE ([a-zA-Z0-9 ]+)", output)


def ime_binding(guest):
    # Extract only the current fields. The transient connection identity is
    # compared in memory and never included in logs or the test report.
    lines = guest.shell("""dumpsys input_method | awk '
      /^  mInputEditorInfo:/ {editor=1;next}
      /^  m[A-Z]/ {editor=0}
      editor && /packageName=io[.]local[.]prisminputprobe([ ,]|$)/ {owner="probe"}
      editor && /packageName=io[.]local[.]prismprimaryprobe([ ,]|$)/ {owner="primary"}
      /^  mStartedInputConnection=/ {connection=$0}
      /^ +mCurTokenDisplayId=/ {split($1,a,"=");display=a[2]}
      /^ +mInputShown=true/ {shown=1}
      END {print owner ? owner : "other";print display;print shown ? "yes" : "no";print connection}'""").splitlines()
    require(len(lines) == 4 and lines[3].startswith("  mStartedInputConnection="), "Missing IME status")
    owner, display, shown, connection = lines
    if connection.endswith("=null"):
        return None, display, False, None
    return owner, display, shown == "yes", connection


def active_keyboard(guest, display, *, private=None):
    """Check system focus, per-display windows, keyboard placement and binding independently."""
    windows = guest.shell("dumpsys window displays | grep -E 'Display: mDisplayId=|mCurrentFocus='")
    focused = {}
    current = None
    for line in windows.splitlines():
        match = re.search(r"Display: mDisplayId=(\d+)", line)
        if match:
            current = int(match[1])
        elif "mCurrentFocus=" in line:
            focused[current] = line
    top = guest.shell("dumpsys input | grep 'FocusedDisplayId:'")
    expected = "control" if display else "primary"
    require(top == f"FocusedDisplayId: {display}", f"System focus missing on {expected} display")
    if private is not None:
        require(PACKAGE + "/" in focused.get(private, ""), "Prism editor lost its own window focus")
    if display:
        require(PRIMARY + "/" not in focused.get(0, ""), "Control did not move focus off the primary")
    package, owner = (PACKAGE, "probe") if display else (PRIMARY, "primary")
    require(package + "/" in focused.get(display, ""), "Test editor window lost focus")
    served, token_display, shown, connection = ime_binding(guest)
    require(served == owner and shown and token_display == str(display), "Keyboard did not follow system focus")
    return connection


def ime_policy(guest, did, *, overlay_policy=None):
    require(type(did) is int and did > 0, "Cannot probe this display")
    guest.verify()
    args = str(did) if overlay_policy is None else f"{did} {overlay_policy}"
    result = guest.shell(f"CLASSPATH=$(pm path {PACKAGE} | cut -d: -f2) "
                         f"app_process64 /system/bin {PACKAGE}.DisplayImeProbe {args}")
    require(result in ("policy=0", "policy=1"), "Unknown fixture display policy")
    return int(result[-1])


@contextlib.contextmanager
def local_keyboard_control(guest):
    # The guest starts without external displays. Only the stock Android
    # simulated display gets a temporary policy change, never Prism's display.
    guest.verify()
    require(guest.shell("settings get global overlay_display_devices") == "null", "Existing guest overlay")
    guest.shell("settings put global overlay_display_devices "
                "'720x1280/300,own_content_only,should_show_system_decorations'")
    try:
        time.sleep(1)
        displays = guest.shell("dumpsys window displays | grep 'Display: mDisplayId='")
        ids = re.findall(r"Display: mDisplayId=([1-9]\d*) ", displays)
        require(len(ids) == 1, "Expected one simulated display")
        did = int(ids[0])
        previous = ime_policy(guest, did)
        try:
            require(ime_policy(guest, did, overlay_policy=0) == 0, "Control requires local IME policy")
            yield did
        finally:
            require(ime_policy(guest, did, overlay_policy=previous) == previous, "Control policy not restored")
    finally:
        guest.verify()
        guest.shell(f"am force-stop {PACKAGE}; settings delete global overlay_display_devices")


@contextlib.contextmanager
def focus_display(guest, helper, *, allow_top):
    """A separate shell process owns just this control. It cannot select an existing display."""
    guest.verify()
    mode = "allow-top" if allow_top else "keep-top"
    cmd = (f"CLASSPATH=$(pm path {PACKAGE} | cut -d: -f2):{helper} "
           f"app_process64 /system/bin {PACKAGE}.FocusDisplayProbe {mode}")
    with process("adb", "-s", guest.serial, "shell", "-T", cmd) as worker:
        require(select.select([worker.stdout], [], [], 12)[0], "Focus control startup timed out")
        line = worker.stdout.readline(48).strip()
        require(re.fullmatch(rb"ready=[1-9][0-9]*", line), "Focus display unavailable")
        did = int(line[6:])
        try:
            require(ime_policy(guest, did) == 0, "Focus control did not use local IME policy")
            yield did
        finally:
            if worker.poll() is None:
                worker.stdin.write(b"\n")
            require(worker.wait(timeout=8) == 0, "Focus display cleanup failed")


def check_ime_delivery(guest, *, primary):
    # Check receipts at the editors. A successful showSoftInput, an active
    # client, or the IME returning true from performPrivateCommand is insufficient.
    target, other = "editorPrimaryReceived", "editorReceived"
    if not primary:
        target, other = other, target
    start = len(events(guest))
    deadline = time.monotonic() + 4
    while time.monotonic() < deadline:
        time.sleep(.3)
        sample = events(guest)[start:]
        require(other not in sample, "IME traffic reached an editor outside the focused display")
        if sample.count(target) >= 3:
            return
    raise RuntimeError("Focused editor did not receive repeated test IME signals")


def check_private_focus(guest):
    """Compare two identical private displays with just the top-focus flag changed."""
    guest.verify()
    helper = f"/data/local/tmp/prism_focus_{secrets.token_hex(8)}.dex"
    guest.adb("push", ROOT / "phone-vd-host/dist/shell_helper.dex", helper)
    try:
        guest.shell(f"chmod 444 {helper}")
        with keyboard_panel(guest, animate=False):
            for allow_top in (False, True):
                guest.verify()
                guest.shell(f"am force-stop {PACKAGE}; am force-stop {PRIMARY}; "
                            f"am start -W --display 0 -n {PRIMARY}/{PACKAGE}.InputProbe >/dev/null; "
                            "sleep .6; input -d 0 tap 210 200; sleep 1")
                original = active_keyboard(guest, 0)
                check_ime_delivery(guest, primary=True)
                with focus_display(guest, helper, allow_top=allow_top) as did:
                    require(active_keyboard(guest, 0) == original, "Display creation interrupted the main IME")
                    guest.shell(f"am start -W --display {did} -n {PACKAGE}/.InputProbe >/dev/null; sleep .7")
                    if allow_top:
                        require(guest.shell("dumpsys input | grep 'FocusedDisplayId:'") == f"FocusedDisplayId: {did}",
                                "The control app did not acquire top focus at launch")
                    else:
                        require(active_keyboard(guest, 0, private=did) == original, "Launch moved the primary IME")
                    start = len(events(guest))
                    guest.shell(f"input -d {did} tap 210 200; sleep 1")
                    markers = events(guest)[start:]
                    require({"editorTapped", "editorCreated", "editorFocused", "editorAcceptedRequest",
                             "editorActive"} <= set(markers), "Editor failed to acquire local focus")
                    if allow_top:
                        active_keyboard(guest, did)
                    else:
                        require(active_keyboard(guest, 0, private=did) == original, "Tap moved the primary IME")
                    check_ime_delivery(guest, primary=not allow_top)
                    guest.shell("input -d 0 tap 210 200; sleep 1")
                    restored = active_keyboard(guest, 0, private=did)
                    require((restored != original) == allow_top, "Unexpected primary connection lifetime")
                    check_ime_delivery(guest, primary=True)
    finally:
        guest.verify()
        guest.shell(f"am force-stop {PACKAGE}; rm -f {helper}")


def check_concurrent_ime(guest, invoke):
    """Keep a primary editor active while MCP targets a different synthetic app."""
    guest.verify()
    require(b"Success" in guest.adb("install", PRIMARY_APK), "Primary editor installation failed")
    try:
        guest.shell(f"am force-stop {PACKAGE}; am start -W --display 0 -n {PRIMARY}/{PACKAGE}.InputProbe >/dev/null; "
                    "sleep 1; input -d 0 tap 210 200; sleep 1")
        require("editorPasswordTypes" in events(guest), "A revealed password field escaped classification")
        original = active_keyboard(guest, 0)
        created = invoke("manage_virtual_display", op="create", name="ime-test",
                         package=PACKAGE, width=720, height=1280, dpi=300)
        did = created["virtual_display"]["display_id"]
        require(did > 0 and created["launch"]["ready"], "IME display unavailable")
        try:
            require(ime_policy(guest, did) == 0, "Prism display did not receive local IME policy")
            require(active_keyboard(guest, 0, private=did) == original, "Display launch changed the keyboard")
            start = len(events(guest))
            invoke("tap", display_id=did, expected_package=PACKAGE, x=210, y=200)
            time.sleep(1)
            markers = events(guest)[start:]
            require({"editorTapped", "editorFocused", "editorCreated", "editorRequested"} <= set(markers),
                    "Private editor did not receive the tap, gain focus, create a connection and request the IME")
            require(active_keyboard(guest, 0, private=did) == original, "MCP displaced the primary keyboard")
            start = len(events(guest))
            guest.shell("input -d 0 tap 290 195; sleep .6")
            require("editorPrimaryTapped" in events(guest)[start:], "Primary editor missed the return tap")
            require(active_keyboard(guest, 0, private=did) == original, "Primary keyboard was rebound")
        finally:
            invoke("manage_virtual_display", op="destroy", display_id=did)

        # Positive control with the same editor, local policy and geometry.
        # The simulated display can take top focus. Only the guest driver taps it.
        with local_keyboard_control(guest) as control:
            # Android may focus the secondary launcher as soon as the display
            # appears. Establish the primary baseline after that transition.
            guest.shell(f"am force-stop {PACKAGE}; input -d 0 tap 800 190; sleep 1")
            before_control = active_keyboard(guest, 0)
            start = len(events(guest))
            guest.shell(f"am start -W --display {control} -n {PACKAGE}/.InputProbe >/dev/null; "
                        f"sleep 1; input -d {control} tap 210 200; sleep 1")
            require({"editorFocused", "editorRequested"} <= set(events(guest)[start:]),
                    "Control editor did not gain focus and request the keyboard")
            active_keyboard(guest, control)
            # The right edge of the primary editor is outside the simulated display.
            guest.shell("input -d 0 tap 800 190; sleep 1")
            require(active_keyboard(guest, 0) != before_control, "Expected a fresh connection after focus returned")
        check_private_focus(guest)
    finally:
        guest.verify()
        require(b"Success" in guest.adb("uninstall", PRIMARY), "Primary editor removal failed")


def probe_activity(guest, display):
    """Check for one live instance of the input fixture across all displays."""
    records = []
    current = None
    for line in guest.shell("dumpsys activity activities").splitlines():
        if match := re.match(r"\s*Display #(\d+)", line):
            current = int(match[1])
        if PACKAGE + "/" not in line or "isExiting" in line:
            continue
        if match := re.search(r"Hist\s+#\d+: ActivityRecord\{(\w+) .*? t(\d+)", line):
            records.append((current, match[1], match[2]))
    require(len(records) == 1 and records[0][0] == display,
            "Launcher duplicated the input activity or left it on another display")
    return records[0][1:]


def check_input(guest, home):
    guest.verify()
    require(b"Success" in guest.adb("install", APK), "Probe installation failed")
    try:
        with tempfile.TemporaryDirectory(dir=home) as temp, agent_service(guest, Path(temp)) as cfg:
            with contextlib.ExitStack() as stack:
                def connect(role="act"):
                    client = stack.enter_context(process(BIN / "phone-mcp-proxy", "stdio", "--config", cfg,
                                                         "--endpoint", role, "--preview", "silent"))
                    require("result" in call(client, "initialize", INIT, 1), "Input test handshake failed")
                    call(client, "notifications/initialized", {})
                    return client

                client = connect()
                reader = connect("readonly")
                ids = iter(range(2, 40))

                def editor(*, blocked=False):
                    query = {"name": "wait_for", "arguments": {
                        "display_id": did, "condition": "editor", "package": PACKAGE, "timeout_ms": 0}}
                    reply = call(reader, "tools/call", query, next(ids), timeout=30)
                    result = reply.get("result", {})
                    failed = "error" in reply or result.get("isError")
                    if blocked:
                        require(failed and "BLOCKED_SENSITIVE_CONTEXT" in json.dumps(reply),
                                "Protected window allowed a focus probe")
                        return
                    require(not failed and len(result["content"]) == 1, "Editor check failed")
                    status = json.loads(result["content"][0]["text"])
                    require(status["display_id"] == did and status["foreground_pkg"] == PACKAGE
                            and not status["elements"] and "snapshot_id" not in status
                            and status["timed_out"] != status["matched"]
                            and status["matched"] == (status["editor_state"] == "focused"),
                            "Focus probe returned fabricated controls or a different display")
                    return status["editor_state"]

                def tree(*, blocked=False, **opts):
                    query = {"name": "get_screen_tree", "arguments": {"display_id": did, **opts}}
                    reply = call(reader, "tools/call", query, next(ids), timeout=30)
                    result = reply.get("result", {})
                    content = result.get("content", [])
                    failed = "error" in reply or result.get("isError")
                    if failed and not blocked and not opts and "SCREEN_TREE_UNAVAILABLE" in json.dumps(reply):
                        require(not any(part.get("type") == "image" for part in content),
                                "Unexpected frame on missing tree")
                        return {"tree_status": "unavailable"}, []
                    if blocked:
                        require(failed and "BLOCKED_SENSITIVE_CONTEXT" in json.dumps(reply)
                                and not any(part.get("type") == "image" for part in content),
                                "Protected surface did not block observation")
                        return
                    require(content and not failed, "Screen tree request failed")
                    info = json.loads(content[0]["text"])
                    require(info["display_id"] == did and info["display"] == [720, 1280],
                            "Tree escaped the fixture")
                    return info, content[1:]

                def invoke(name, /, expected=None, **args):
                    reply = call(client, "tools/call", {"name": name, "arguments": args}, next(ids), timeout=30)
                    result = reply.get("result", {})
                    failed = "error" in reply or result.get("isError")
                    if expected:
                        require(failed and expected in json.dumps(reply), f"Expected {expected}")
                        return
                    if failed or not result.get("content"):
                        known = ("GESTURE_INTERRUPTED", "RATE_LIMIT_EXCEEDED", "429", "INPUT_BUSY",
                                 "DISPLAY_CHANGED", "VD_APP_EXITED", "TOCTOU_PACKAGE_MISMATCH",
                                 "INVALID_DISPLAY_ID", "BLOCKED_SENSITIVE_CONTEXT")
                        code = next((v for v in known if v in json.dumps(reply)), "unknown")
                        raise RuntimeError(f"Input probe {name} failed ({code})")
                    if name in ("manage_virtual_display", "launch_app") and args.get("observe") != "tree_or_image":
                        require(len(result["content"]) == 1, "Unrequested launch image")
                    return json.loads(result["content"][0]["text"])

                # A plain component launch can stack an extra Activity when Android
                # moves an existing launcher task from the primary display.
                guest.verify()
                guest.shell("am start -W --display 0 -a android.intent.action.MAIN "
                            "-c android.intent.category.LAUNCHER -f 0x10200000 "
                            f"-n {PACKAGE}/.InputProbe >/dev/null")
                original = probe_activity(guest, 0)
                guest.shell("input keyevent KEYCODE_HOME; sleep 1")
                created = invoke("manage_virtual_display", op="create", name="input-test",
                                 package=PACKAGE, width=720, height=1280, dpi=300)
                did = created["virtual_display"]["display_id"]
                require(did > 0 and created["launch"]["ready"] and "screen" not in created,
                        "Expected a ready display without automatic observation")
                require(probe_activity(guest, did) == original, "Background launcher task was replaced")
                launched = invoke("launch_app", display_id=did, package=PACKAGE, observe="tree")
                require(probe_activity(guest, did) == original, "Relaunch replaced the active input task")
                require(launched["executed"] and launched["launch"]["ready"], "Expected foreground app")
                if "screen" in launched:
                    screen = launched["screen"]
                    require(screen["display_id"] == did and screen["foreground_pkg"] == PACKAGE
                            and "image" not in screen, "Unexpected tree-only launch observation")
                else:
                    require(launched["launch"].get("observation_unavailable")
                            and launched["launch"].get("do_not_relaunch"), "Uncertain observation lost launch result")
                args = {"display_id": did, "expected_package": PACKAGE}
                time.sleep(.7)
                start = len(events(guest))
                edit_tap = invoke("tap", x=210, y=200, **args, feedback={"condition": "editor", "wait_ms": 700})
                time.sleep(.8)
                markers = events(guest)[start:]
                require(markers.count("editorTapped") == 1 and "editorFocused" in markers,
                        "Private display missed or repeated the tap, or failed to gain app focus")
                vd_ime = ime_binding(guest)[0] == "probe"
                tapped = events(guest).count("editorTapped")
                focus = editor()
                feedback = edit_tap["feedback"]
                require(edit_tap["executed"] and feedback["available"] and feedback["editor_state"] == focus
                        and feedback["matched"] == (focus == "focused")
                        and feedback["timed_out"] != feedback["matched"]
                        and "snapshot_id" not in feedback, "Tap feedback disagreed with a fresh editor check")
                if not feedback["matched"]:
                    require(feedback["next"] == "inspect_result_do_not_replay", "Unsafe advice after a tap")
                require(events(guest).count("editorTapped") == tapped and (ime_binding(guest)[0] == "probe") == vd_ime,
                        "Focus check tapped or redirected the keyboard")
                info, images = tree(image_if_sparse=True)
                if info["tree_status"] == "unavailable":
                    require(focus == "tree_unavailable", "No private root but the focus check reported an editor")
                    require(info["snapshot_id"] is None and not info["elements"] and len(images) == 1,
                            "Missing root yielded a usable snapshot")
                    invoke("input_text", text="probe", **args, expected="EDITOR_TREE_UNAVAILABLE")
                else:
                    require(focus == "focused", "Live private editor not recognized")
                    require(info["tree_status"] == "ready" and not images and "image" not in info,
                            "Normal editor should not trigger a screenshot")
                    require(invoke("input_text", text="probe", clear_first=True, **args)["executed"],
                            "Focused edit failed")

                path = dict(x1=130, y1=780, x2=130, y2=810, hold_ms=320, duration_ms=1650,
                            via=[dict(x=600, y=790, at_ms=650), dict(x=130, y=795, at_ms=955),
                                 dict(x=590, y=805, at_ms=1290)])
                bad = {**path, "op": "swipe", "via": [{"x": 720, "y": 610}]}
                invoke("batch", **args, steps=[dict(op="tap", x=150, y=660), bad], expected="out of bounds")
                result = invoke("swipe", **args, **path)
                require(result["executed"] and result["resolved_xy"] == [130, 810], "Wrong gesture endpoint")
                time.sleep(.35)
                trace = [e for e in events(guest) if not e.startswith("editor")]
                require(len(trace) == 2 and trace[0] == "down" and trace[1].startswith("up "),
                        "Partial batch or extra pointer events")
                _, moves, turns, same, elapsed, first, x = trace[1].split()
                require(int(moves) >= 20 and int(turns) == 3 and same == "true" and int(x) == 130
                        and 1600 <= int(elapsed) <= 2000 and int(first) >= 300,
                        f"Gesture continuity failed (moves={moves}, turns={turns}, same={same}, "
                        f"duration={elapsed}, hold={first}, end={x})")

                other = connect()
                # End the MCP transport with a pointer down. Never replay it.
                request = {"name": "swipe", "arguments": {
                    **args, **path, "duration_ms": 4200, "via": [{"x": 610, "y": 710}]}}
                other.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": request}).encode() + b"\n")
                for _ in range(30):
                    if events(guest).count("down") == 2:
                        break
                    time.sleep(.1)
                else:
                    raise RuntimeError("Second gesture did not start")
                other.kill()
                other.wait(timeout=5)
                time.sleep(1)
                trace = [e for e in events(guest) if not e.startswith("editor")]
                require(len(trace) == 4 and trace[2] == "down" and trace[3].startswith("cancel "),
                        "Missing cancellation on disconnect")
                # One MCP double tap must be recognized by Android's own
                # GestureDetector, with a distinct pointer lifetime per tap.
                # Both connections share one Act budget. Reserve headroom
                # for invalid and valid plans, a standalone tap and teardown.
                time.sleep(8)
                twice = dict(x=250, y=600, count=2)
                invoke("batch", **args, steps=[dict(op="tap", x=150, y=660),
                       dict(op="tap", **twice, long_press_ms=250)], expected="long_press_ms")
                intervals = []
                for batch in (False, True):
                    if batch:
                        result = invoke("batch", **args, steps=[dict(op="tap", **twice)])
                        require(result["completed"] == 1, "Double tap did not complete in batch")
                    else:
                        result = invoke("tap", **args, **twice)
                        require(result["executed"] and result["action"] == "double_tap",
                                "Double tap was downgraded to a single tap")
                    time.sleep(.4)
                    markers = [e for e in events(guest) if not e.startswith("editor")]
                    taps = markers[len(trace):]
                    require([e.split()[0] for e in taps] == ["down", "up", "double", "down", "up"],
                            "Android did not recognize exactly one double tap")
                    require(all(taps[i].endswith(" 250") and " true " in taps[i] for i in (1, 4)),
                            "Double tap changed location or pointer identity")
                    intervals.append(int(taps[2].split()[1]))
                    trace = markers
                # Switch our local fixture to a drawing surface. A screenshot
                # should be opt-in, tied to this display, and never permit a blind edit.
                guest.verify()
                guest.shell(f"input -d {did} tap 180 420; sleep .5")
                require(editor() in ("unverified", "tree_unavailable"), "Canvas retained a stale editor")
                sparse, images = tree()
                require(sparse["tree_status"] in ("empty", "no_targets", "unavailable") and not images
                        and "image" not in sparse, "Unrequested frame or unexpected controls")
                frame, images = tree(image_if_sparse=True)
                require(frame["tree_status"] == sparse["tree_status"] and frame["layout_id"] == info["layout_id"]
                        and frame["image"]["orig_size"] == [720, 1280] and frame["image"]["out_size"] == [576, 1024]
                        and len(images) == 1 and images[0]["type"] == "image" and images[0]["mimeType"] == "image/jpeg"
                        and images[0]["data"].startswith("/9j/"), "Missing or misaligned sparse frame")
                invoke("input_text", **args, text="probe", expected=(
                    "EDITOR_TREE_UNAVAILABLE" if frame["tree_status"] == "unavailable" else "NO_FOCUSED_EDITOR"))
                guest.shell(f"input -d {did} tap 540 420; sleep 1")
                editor(blocked=True)
                tree(image_if_sparse=True, blocked=True)
                guest.shell(f"input -d {did} tap 180 420; sleep 1")
                invoke("manage_virtual_display", op="destroy", display_id=did)
                check_concurrent_ime(guest, invoke)
        guest.verify()
        previous_taps = events(guest).count("editorTapped")
        guest.shell(f"am force-stop {PACKAGE}; am start -W --display 0 -n {PACKAGE}/.InputProbe >/dev/null; "
                    "sleep 1; input tap 210 200; sleep 1")
        require(events(guest).count("editorTapped") == previous_taps + 1, "Physical display missed editor")
        return {"launcher_task_reused": True, "virtual_ime_bound": vd_ime, "primary_ime_bound": ime_binding(guest)[0] == "probe",
                "editor_probe": focus, "editor_tree": info["tree_status"], "canvas_tree": frame["tree_status"],
                "double_tap_ms": intervals, "moves": int(moves), "reversals": int(turns), "elapsed_ms": int(elapsed)}
    finally:
        guest.verify()
        require(b"Success" in guest.adb("uninstall", PACKAGE), "Probe removal failed")


if __name__ == "__main__":
    os.umask(0o077)
    CACHE.mkdir(mode=0o700, parents=True, exist_ok=True)
    build_probe(touch=sys.argv[1:] == ["--touch"])
