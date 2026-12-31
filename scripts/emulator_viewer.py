"""A real GPUI viewer and a disposable Android guest, with two synthetic ADB paths."""
import os
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path

from emulator_input import CHAT
from mcp_test import BIN, Relay, call, panel, process, require


def wait_for(read, description, timeout=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if result := read():
            return result
        time.sleep(.2)
    raise RuntimeError(description)


def desktop(stack):
    # Do not inherit the login desktop, its user service or session bus.
    home = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="prism-wayland-")))
    session = ["env", "-u", "DISPLAY", "-u", "XAUTHORITY", "-u", "WAYLAND_DISPLAY",
               "-u", "PRISM_USER_SERVICE", "GSETTINGS_BACKEND=memory", "LIBGL_ALWAYS_SOFTWARE=1",
               f"HOME={home}", f"XDG_RUNTIME_DIR={home}", f"XDG_CONFIG_HOME={home}/config",
               f"XDG_DATA_HOME={home}/share", f"XDG_CACHE_HOME={home}/cache",
               f"DBUS_SESSION_BUS_ADDRESS=unix:path={home}/bus"]
    stack.enter_context(process(*session, "dbus-daemon", "--session", "--nofork", f"--address=unix:path={home}/bus"))
    wait_for(lambda: (home / "bus").is_socket(), "Private D-Bus startup failed")
    stack.enter_context(process(*session, "gnome-shell", "--headless", "--wayland", "--no-x11",
                                "--virtual-monitor=1280x800", "--wayland-display=wayland-test"))
    wait_for(lambda: (home / "wayland-test").is_socket(), "Virtual Wayland screen unavailable")
    return [*session, "WAYLAND_DISPLAY=wayland-test"]


def exercise(chat, stack):
    require((BIN / "phone-mcp-view").is_file(), "Build the Linux viewer first")
    port = int(chat.start_phone(stack, None, viewer=True))
    env = desktop(stack)
    root = chat.home
    proxy = BIN / "phone-mcp-proxy"
    usb = Relay(stack, ("127.0.0.1", 0), port)
    wireless = Relay(stack, ("127.0.0.1", 0), port)
    marker = root / "wireless"
    primary, alternate = usb.server_address[1], wireless.server_address[1]
    # Only Gateway sees this shim. Both relays go to the authenticated guest's
    # one forward. A recycled old port must not be reused or removed.
    fake = root / "adb"
    fake.write_text(f"""#!/bin/sh
set -eu
cd "$(dirname "$0")"
if test -e wireless; then
    s=192.0.2.2:43821; kind=product:demo; port={alternate}
else
    s=guest; kind=usb:1-1; port={primary}
fi
case "$*" in
  "devices -l") echo "$s device $kind" ;;
  "-s $s shell -n getprop ro.serialno") echo guest ;;
  "-s $s forward tcp:0 tcp:8765") echo "$port" ;;
  "forward --list")
    if test -e wireless; then echo "other tcp:{primary} tcp:8765"; fi
    echo "$s tcp:$port tcp:8765" ;;
  "-s $s forward --remove tcp:$port") exit 0 ;;
  *) exit 1 ;;
esac
""")
    fake.chmod(0o700)
    cfg = root / "gateway.toml"
    cfg.write_text(f'[[route]]\nname="{chat.route}"\nprofile="chat/proxy.toml"\n'
                   'access="act"\ntransport="adb"\nusb_serial="guest"\nauto_preview=true\n')
    cfg.chmod(0o600)
    service = stack.enter_context(process(*env, f"PATH={root}:/usr/bin", proxy, "gateway", "--config", cfg))
    wait_for(lambda: (root / "chat/desktop-client.uid").is_file(), "Test Gateway failed to start")

    def current():
        require(service.poll() is None, "Gateway exited")
        return panel(cfg)["routes"][0]

    def act_row():
        rows = panel(cfg, "clients", chat.route, client_uid=os.geteuid())
        require(len(rows) == 1 and rows[0]["role"] == "act", "Unexpected test client count")
        return rows[0]

    def separate_grants():
        rows = panel(cfg, "clients", chat.route, client_uid=os.geteuid())
        if len(rows) != 2:
            return False
        first, second = rows
        grant = first.get("grant")
        return (isinstance(grant, dict) and 0 < grant.get("seconds", 0) <= 600
                and second.get("grant") == "inactive"
                and all(c["role"] == "act" and not c["waiting"]
                        and c["link"]["path"] == {"adb": "Usb"} for c in rows))

    def idle():
        row = current()
        return not row["controllers"] and not row["readers"] and not row["checking"]

    def video(kind):
        report = current().get("viewer_report") or {}
        link = report.get("link", {})
        return report.get("video") and not report.get("control") and link.get("phase") == "online" and (
            link.get("path") == {"adb": kind}) and link.get("setup_ms", 0) > 0 and link

    expected = {"manage_virtual_display", "launch_app", "handoff", "tap", "batch"}
    with ExitStack() as clients:
        act = chat.connect(clients, "act", expected)
        args = {"op": "create", "package": CHAT, "width": 720, "height": 1280, "dpi": 300}
        with ThreadPoolExecutor(max_workers=1) as pool:
            request = {"name": "manage_virtual_display", "arguments": args}
            opening = pool.submit(call, act, "tools/call", request, 3, timeout=60)

            wait_for(lambda: act_row()["waiting"], "Phone did not request approval on the Act connection")
            # Let SystemUI finish posting the card before expanding the shade.
            chat.guest.shell("sleep 1")
            chat.action("allow 10 min", "create display")
            reply = opening.result()
        require(not reply["result"].get("isError"), "Failed to open the test display")
        wait_for(lambda: video("Usb"), "Viewer did not present a frame on the first link")
        # Same identity, different connection. Only the former may have a timer.
        chat.connect(clients, "act", expected)
        wait_for(separate_grants, "Act session timer missing or shared with a second connection")
        print("PASS  Manager approval, independent session timers and first GPUI frame over simulated USB")
    wait_for(idle, "Initial session still active")
    # No MCP connections, panel snapshots or address changes from the test
    # harness may prompt a repair. Only the live child detects its loss.
    marker.touch()
    usb.close()
    wait_for(lambda: wireless.connections >= 3, "Viewer alone did not recover its route", timeout=35)
    recovered = wait_for(lambda: video("Wireless"), "No decoded frame after reconnection")
    require(recovered["last_issue"] and not current()["controllers"], "Lost disconnect history")
    require(panel(cfg, "close_viewer", chat.route)["outcome"] == "Ok", "Closing viewer failed")
    row = current()
    require(not row["viewer"] and not row.get("viewer_report") and chat.health()["virtual_display"]["active"],
            "Stale viewer status or destroyed the phone display")
    print("PASS  Viewer recovered over simulated wireless ADB without MCP or panel. Window close preserved display")
