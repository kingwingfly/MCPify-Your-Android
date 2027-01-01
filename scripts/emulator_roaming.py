"""Saved Wi-Fi and MCP lifetime checks on a disposable Android userdebug guest."""

import itertools
import json
import os
import re
import socket
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from emulator_input import CHAT
from emulator_manager import navigate
from emulator_viewer import wait_for
from mcp_test import Relay, call, panel, require

LOCAL = "0100007F"
MANAGER = "io.local.phonebridge"
UNLOCK = "input keyevent KEYCODE_WAKEUP; wm dismiss-keyguard"


class Roaming:
    def __init__(self, chat):
        self.chat = chat
        self.guest = chat.guest

    def shell(self, cmd):
        self.guest.verify()
        return self.guest.shell(cmd)

    def address(self):
        out = self.shell("ip -o -4 addr show dev wlan0")
        match = re.search(r"\binet (\d+(?:\.\d+){3})/", out)
        return match[1] if match else None

    def listeners(self):
        table = self.chat.admin("cat /proc/net/tcp").decode().splitlines()[1:]
        sockets = [r.split()[1].split(":")[0] for r in table if r.split()[3] == "0A" and r.split()[1].endswith(":223D")]
        require(LOCAL in sockets and len(set(sockets)) == len(sockets), "Missing or duplicate phone listener")
        return set(sockets) - {LOCAL}

    def online(self):
        address = self.address()
        return address and self.listeners() == {socket.inet_aton(address)[::-1].hex().upper()}

    def offline(self):
        # Wait through a complete helper heartbeat, including a fresh address.
        until = time.monotonic() + 5
        while time.monotonic() < until:
            require(not self.listeners(), "Unexpected LAN socket")
            time.sleep(0.35)

    def disconnect(self):
        self.shell("svc wifi disable")
        wait_for(lambda: not self.listeners() and not self.address(), "Listener survived Wi-Fi loss")

    def reconnect(self):
        self.shell("svc wifi enable; sleep 1; cmd wifi start-scan")
        wait_for(self.address, "Saved Wi-Fi did not reconnect", timeout=35)

    def locked_cycle(self):
        self.disconnect()
        original = self.shell("cmd lock_settings get-disabled")
        require(original in ("true", "false"), "Unexpected Keyguard state")
        self.shell("cmd lock_settings set-disabled false; input keyevent KEYCODE_SLEEP")
        wait_for(lambda: "showing=true" in self.shell("dumpsys window policy"), "Keyguard disabled")
        self.shell("input keyevent KEYCODE_WAKEUP")
        self.reconnect()
        self.offline()
        require("showing=true" in self.shell("dumpsys window policy"), "Unexpected unlock")
        self.shell(UNLOCK)
        wait_for(lambda: "showing=false" in self.shell("dumpsys window policy"), "Keyguard active")
        self.shell(f"cmd lock_settings set-disabled {original}")
        wait_for(self.online, "No automatic resume after unlock")

    def controls(self, *keys):
        for _ in range(4):
            result = {}
            for label, pkg, bounds in self.chat.items():
                if pkg != MANAGER or not label or bounds[3] <= bounds[1]:
                    continue
                # A label and its radio can both have the address. Both choose
                # the same option. Choose the text instead of the tiny control.
                result[label] = bounds
            if all(k in result for k in keys):
                return result
            time.sleep(1)
        state = {"local network", "enable", "no local address available", "settings",
                 "phone service", "resume on this wi-fi", "wi-fi", "confirm", "off", "stop"}
        raise RuntimeError(f"Missing LAN controls. Visible indicators: {sorted(state.intersection(result))}")

    def tap(self, bounds):
        x, y, r, b = bounds
        require(0 <= x < r <= 900 and 0 <= y < b <= 1860, "Unexpected Manager geometry")
        self.shell(f"input tap {(x + r) // 2} {(y + b) // 2}; sleep .5")

    def enable(self, *, resume=True):
        address = self.address() + ":8765"
        self.tap(self.controls("local network", "enable")["enable"])
        choices = self.controls(address, "confirm", "wi-fi", "resume on this wi-fi") if resume else self.controls(address, "confirm")
        self.tap(choices[address])
        if resume:
            self.tap(choices["resume on this wi-fi"])
        self.tap(choices["confirm"])
        wait_for(self.online, "Manager did not bind to selected Wi-Fi")
        return self.controls(address + (" · auto-resume" if resume else ""), "stop", "local network")

    def watcher(self):
        count = self.chat.admin(
            "ps -A -o ARGS | grep -Fxc 'app_process64 /system/bin io.local.phonemcp.WifiWatch watch' || true"
        ).strip()
        require(count in (b"0", b"1"), "Duplicate Wi-Fi monitors")
        return count == b"1"

    def stalled_monitor(self):
        # Stop only the exact watcher owned by this disposable test binary.
        # Its heartbeat must expire even with a perfectly healthy interface.
        self.enable()
        self.chat.admin(f"""{self.chat.service_pid()}
            parent=$pid
            set -- $(ps -A -o PID,PPID,ARGS | awk -v p="$parent" '
                $2==p && $3=="app_process64" && $5=="io.local.phonemcp.WifiWatch" && $6=="watch" {{print $1}}')
            test "$#" = 1 && kill -STOP "$1" """)
        wait_for(lambda: not self.listeners() and not self.watcher(), "Stalled monitor kept the network open")
        require(self.address(), "Lost Wi-Fi during heartbeat test")
        self.controls("local network", "off", "enable")
        print("PASS  Stalled monitor retired the listener and its permission.")

    def verify(self):
        require(not self.listeners() and not self.watcher(), "LAN active on boot")
        self.shell("am start -W -n io.local.phonebridge/.MainActivity")
        navigate(self.guest, 780)
        manual = self.enable(resume=False)
        require(not self.watcher(), "Manual LAN started a persistent monitor")
        self.tap(manual["stop"])
        self.tap(self.controls("stop lan access?", "confirm")["confirm"])
        wait_for(lambda: not self.listeners(), "Manual LAN survived Stop")
        print("PASS  Manual LAN started and stopped without a persistent Wi-Fi monitor")
        self.enable()
        require(self.watcher(), "Missing network monitor")
        self.locked_cycle()
        print("PASS  Only the selected address resumed after unlock. Local socket survived the outage.")
        self.disconnect()
        self.tap(self.controls("waiting for wi-fi or unlock", "stop")["stop"])
        self.tap(self.controls("stop lan access?", "confirm")["confirm"])
        wait_for(lambda: not self.watcher(), "Monitor survived Stop")
        self.reconnect()
        self.offline()
        self.controls("local network", "off", "enable")
        print("PASS  Owner cancelled while disconnected. Same Wi-Fi stayed off.")


def exercise(chat, stack, radio, seconds):
    phone = Roaming(chat)
    ssid, password = radio
    phone.shell(f"cmd wifi connect-network {ssid} wpa2 {password}; cmd wifi start-scan")
    port = int(chat.start_phone(stack, None))
    wait_for(phone.address, "No private address on the disposable radio", timeout=35)
    phone.verify()
    phone.stalled_monitor()
    if seconds:
        phone.enable()
        phone.shell("input keyevent KEYCODE_HOME; sleep .6")
        soak(chat, stack, port, phone, seconds)


def soak(chat, stack, port, phone, seconds):
    # The Android radio checks the bound LAN socket. Independently interrupt the
    # opaque tunnel carrying real TLS on the AVD forward, keeping all clients up.
    uid = os.geteuid()
    relay = Relay(stack, ("127.0.0.1", 0), port)
    gateway, config = chat.gateway(stack, str(relay.server_address[1]))
    actions = {"manage_virtual_display", "launch_app", "handoff", "tap", "batch"}
    reads = {"get_screen_tree", "get_screen_image", "wait_for"}
    act, other = (chat.connect(stack, "act", actions) for _ in range(2))
    reader = chat.connect(stack, "readonly", reads)
    pool = stack.enter_context(ThreadPoolExecutor(max_workers=2))
    seq = itertools.count(3)
    first = time.monotonic()
    samples = []
    approved = denied = cycles = cuts = 0

    def clients():
        return panel(config, "clients", chat.route, client_uid=uid)

    def grants():
        return [c["grant"] for c in clients() if c["role"] == "act"]

    def identities():
        for proxy, allowed in ((act, actions), (other, actions), (reader, reads)):
            result = call(proxy, "tools/list", {}, next(seq))["result"]
            require({tool["name"] for tool in result["tools"]} == allowed, "Tool inventory changed")

    def sample():
        require(gateway.poll() is None, "Gateway exited")
        proc = Path("/proc") / str(gateway.pid)
        status = dict(line.split(":", 1) for line in (proc / "status").read_text().splitlines())
        row = chat.admin(f"""{chat.service_pid()}
            p=$pid
            grep VmRSS /proc/$p/status; ls -1 /proc/$p/fd | wc -l""").split()
        rss, fds = int(row[1]), int(row[3])
        require(fds > 0 and phone.watcher() and phone.online(), "Unexpected guest state")
        g_rss = int(status["VmRSS"].split()[0])
        g_fds = len(list((proc / "fd").iterdir()))
        samples.append((rss, fds, g_rss, g_fds))
        print(
            f"{time.monotonic() - first:.0f}s  cycles={cycles} allow={approved} deny={denied} cuts={cuts} "
            f"guest={rss}KiB/{fds}fd gateway={g_rss}KiB/{g_fds}fd"
        )

    def display(conn, *, decision=None, **args):
        payload = {"name": "manage_virtual_display", "arguments": args}
        if decision:
            reply = pool.submit(call, conn, "tools/call", payload, next(seq), timeout=65)
            wait_for(lambda: any(c["waiting"] for c in clients()) or reply.done(), "Missing phone request")
            require(not reply.done(), "Expected a fresh approval")
            time.sleep(1)
            chat.action(decision, "create display")
            result = reply.result()
        else:
            result = call(conn, "tools/call", payload, next(seq), timeout=30)
        if decision == "deny":
            require("PHONE_APPROVAL_DECLINED" in json.dumps(result), "Independent client inherited a grant")
            return
        require("result" in result and not result["result"].get("isError"), "Display operation failed")
        return json.loads(result["result"]["content"][0]["text"])

    def observe(did):
        payload = {"name": "get_screen_image", "arguments": {"display_id": did, "max_long_edge": 480}}
        reply = call(reader, "tools/call", payload, next(seq))
        blocks = reply.get("result", {}).get("content", [])
        require(
            len(blocks) == 2
            and blocks[1]["type"] == "image"
            and json.loads(blocks[0]["text"])["foreground_pkg"] == CHAT,
            "Lost the offline app",
        )

    def no_display():
        return not chat.health()["virtual_display"]["active"]

    create = {"op": "create", "package": CHAT, "width": 720, "height": 1280, "dpi": 300, "observe": "tree_or_image"}
    due = first
    while not cycles or time.monotonic() - first < seconds:
        needs_approval = time.monotonic() >= due
        if approved and needs_approval:
            # The same Act connection outlived its ten-minute grant.
            display(act, decision="deny", **create)
            denied += 1
            require(no_display(), "Expired grant created a display")
            phone.locked_cycle()
            relay.close()
            time.sleep(0.6)
            relay = Relay(stack, relay.server_address, port)
            identities()
            cuts += 1
        created = display(act, decision="allow 10 min" if needs_approval else None, **create)
        if needs_approval:
            due = time.monotonic() + 605
            approved += 1
            display(other, decision="deny", **create)
            denied += 1
        did = created["virtual_display"]["display_id"]
        if not created["launch"]["ready"]:
            require(created["launch"].get("next") == "wait_for", "Missing launch wait instruction")
            print("Waiting on the original display for the offline app")
            args = {"condition": "foreground", "package": CHAT, "display_id": did, "timeout_ms": 5000}
            response = call(reader, "tools/call", {"name": "wait_for", "arguments": args}, next(seq))
            require("result" in response and not response["result"].get("isError"), "Foreground query failed")
            ready = json.loads(response["result"]["content"][0]["text"])
            require(
                ready["matched"] and ready["display_id"] == did and ready["foreground_pkg"] == CHAT,
                "Original display did not become ready",
            )
        observed = pool.submit(observe, did)
        require("result" in call(other, "tools/list", {}, next(seq)), "Second client lost")
        observed.result()
        display(act, op="destroy", display_id=did)
        wait_for(no_display, "Leaked virtual display")
        cycles += 1
        time.sleep(1)
        require(len(clients()) == 3 and grants().count("inactive") == 1, "Session grant accounting changed")
        sample()
        # Never start a write on the expiry boundary. Wake just after expiry.
        now = time.monotonic()
        wake = due if due - now < 115 else now + 85
        while (remaining := min(wake, first + seconds) - time.monotonic()) > 0:
            time.sleep(min(remaining, 15))
            identities()
    for label, values in zip(("guest RSS KiB", "guest FDs", "Gateway RSS KiB", "Gateway FDs"), zip(*samples)):
        print(label, "first", values[0], "last", values[-1], "peak", max(values))
        if label.endswith("FDs"):
            require(values[-1] <= values[0] + 4, "FD growth after cleanup")
    print("PASS  Repeated reads, grants, lock state, independent clients and virtual display cleanup")
