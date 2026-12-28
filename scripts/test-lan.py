#!/usr/bin/env python3
"""Linux LAN failover in a private network namespace. No real ADB or Wi-Fi."""
import os
import runpy
import select
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import ExitStack
from pathlib import Path

from mcp_test import BIN, INIT, call, panel, process, require

gateway = runpy.run_path(str(Path(__file__).with_name("test-gateway.py")))
run, prepare, start = (gateway[k] for k in ("run", "prepare", "start"))
GROUP = ("239.255.84.77", 38765)


class Relay(socketserver.ThreadingTCPServer):
    """Forward opaque TLS streams without sharing certificates with the fixture."""
    allow_reuse_address = True
    daemon_threads = True

    def __init__(self, stack, addr, port):
        self.port = port
        self.connections = 0
        self.closed = threading.Event()
        super().__init__(addr, Pipe)
        threading.Thread(target=self.serve_forever, args=(0.05,), daemon=True).start()
        stack.callback(self.close)

    def close(self):
        if not self.closed.is_set():
            self.closed.set()
            self.shutdown()
            self.server_close()


class Pipe(socketserver.BaseRequestHandler):
    def handle(self):
        self.server.connections += 1
        try:
            with socket.create_connection(("127.0.0.1", self.server.port), timeout=3) as upstream:
                while not self.server.closed.is_set():
                    for source in select.select([self.request, upstream], [], [], .05)[0]:
                        data = source.recv(65536)
                        if not data:
                            return
                        (self.request if source is upstream else upstream).sendall(data)
        except OSError:
            pass


def announce(stack, relay, payload=b"Prism-MCP/1"):
    sock = stack.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
    sock.bind(relay.server_address)
    sock.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_IF, socket.inet_aton(relay.server_address[0]))
    sock.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_TTL, 1)

    def send():
        while not relay.closed.wait(.15):
            sock.sendto(payload, GROUP)
    worker = threading.Thread(target=send, daemon=True)
    worker.start()
    stack.callback(worker.join)
    stack.callback(relay.close)


def fixed_fallback(root, stack, binaries):
    """No ADB binary, learned hints or multicast. Each restart uses the same owner files."""
    phone = prepare(root, "phone", ["desktop"], binaries)
    other = prepare(root, "other", [], binaries)
    daemon = start(stack, phone)
    start(stack, other)
    proxy = binaries / "phone-mcp-proxy"
    port = phone[1]
    cfg = root / "gateway.toml"
    profile = root / "desktop/proxy.toml"
    original = profile.read_bytes()
    cfg.touch(mode=0o600)

    def boot(fallback):
        cfg.write_text('[[route]]\nname="fixed"\nprofile="desktop/proxy.toml"\naccess="act"\n'
                       f'transport="adb"\nlan_fallback="{fallback}"\n')
        service = stack.enter_context(process("env", "PATH=/nonexistent", proxy, "gateway",
                                              "--headless", "--config", cfg))
        for _ in range(100):
            require(service.poll() is None, "fixed fallback Gateway exited")
            try:
                panel(cfg)
                return service
            except (ConnectionRefusedError, FileNotFoundError):
                time.sleep(.05)
        raise RuntimeError("Gateway cold start timed out")

    def stop(proc):
        proc.terminate()
        proc.wait(timeout=8)

    def join(role, expect=True):
        client = stack.enter_context(process(proxy, "connect", "--route", "fixed", "--endpoint", role))
        init = call(client, "initialize", INIT, 1)
        require(("result" in init) == expect, "unexpected fixed fallback authentication")
        if expect:
            call(client, "notifications/initialized", {})
            require("result" in call(client, "tools/list", {}, 2), "tool discovery failed")
        return client

    # This address accepts TCP on the fixture, but is not on the /24 link.
    run("ip", "addr", "add", "10.96.41.9/32", "dev", "prism0")
    try:
        distant = Relay(stack, ("10.96.41.9", port), port)
        service = boot("10.96.41.9")
        join("readonly", False)
        require(distant.connections == 0, "off-link fallback contacted")
        stop(service)
        distant.close()
    finally:
        run("ip", "addr", "del", "10.96.41.9/32", "dev", "prism0")
    addr = ("10.96.40.4", port)
    wrong = Relay(stack, addr, other[1])
    service = boot(addr[0])
    join("readonly", False)
    require(wrong.connections, "wrong phone was never tested")
    wrong.close()
    print("PASS manual fallback rejects off-link addresses and a different phone")
    relay = Relay(stack, addr, port)
    join("readonly")
    stop(service)
    service = boot(addr[0])
    reader = join("readonly")
    join("act")
    for _ in range(100):
        status = panel(cfg)["routes"][0]
        if status["using_lan"]:
            break
        time.sleep(.05)
    require(status["using_lan"] and status["has_lan_fallback"] and not status.get("lan_discovery")
            and addr[0] not in str(status), "private address or misleading discovery status")
    print("PASS Gateway cold restart, both roles without USB, ADB or discovery")
    relay.close()
    time.sleep(.25)
    require("error" in call(reader, "tools/list", {}, 3), "disconnected Wi-Fi remained reachable")
    relay = Relay(stack, addr, port)
    require("result" in call(reader, "tools/list", {}, 4), "Wi-Fi reconnect failed")
    relay.close()
    stop(daemon)
    start(stack, phone)
    time.sleep(.25)
    require("error" in call(reader, "tools/list", {}, 5), "restart silently reopened the LAN path")
    old = Relay(stack, addr, port)  # Owner enables the same listening address again.
    require("result" in call(reader, "tools/list", {}, 6), "fresh daemon failed to authenticate")
    require(profile.read_bytes() == original, "fallback changed the paired profile")
    print("PASS Wi-Fi reconnect, phone process restart, explicit LAN restoration on the same MCP client")

    # Only this mount namespace sees the synthetic file. Never write to /etc/hosts.
    stop(service)
    hosts = root / "hosts"
    hosts.write_text(f"{addr[0]} lab TEST-PHONE # first address\n")
    run("mount", "-n", "--bind", hosts, "/etc/hosts")
    require(hosts.samefile("/etc/hosts"), "isolated hosts bind mount missing")
    try:
        service = boot("test-phone")
        reader = join("readonly")
        require("test-phone" not in str(panel(cfg)), "hosts alias leaked into live route info")
        previous = old.connections
        hosts.write_text("# alias removed\n")
        join("readonly", False)
        hosts.write_text(f"{addr[0]} test-phone\n10.96.40.5 test-phone\n")
        join("readonly", False)
        require(old.connections == previous, "stale or ambiguous hosts entry reused")
        hosts.write_text("10.96.40.5 test-phone\n")
        wrong = Relay(stack, ("10.96.40.5", port), other[1])
        join("act", False)
        require(wrong.connections > 0 and old.connections == previous, "alias change ignored")
        wrong.close()
        new = Relay(stack, ("10.96.40.5", port), port)
        join("act")
        require(new.connections > 0 and old.connections == previous, "did not use the new alias address")
        require("result" in call(reader, "tools/list", {}, 7), "working session interrupted by alias change")
        old.close()
        time.sleep(.25)
        require("result" in call(reader, "tools/list", {}, 8), "alias reconnect failed")
        require(profile.read_bytes() == original and 'lan_fallback="test-phone"' in cfg.read_text(),
                "resolved address persisted")
        stop(service)
        print("PASS isolated /etc/hosts cold start, deletion, conflict, wrong peer, change and reconnect")
    finally:
        run("umount", "-n", "/etc/hosts")


def run_test(root, stack, binaries):
    first = prepare(root, "phone-a", ["desktop", "direct"], binaries)
    second = prepare(root, "phone-b", [], binaries)
    start(stack, first)
    start(stack, second)
    proxy = binaries / "phone-mcp-proxy"
    port = first[1]
    # Rootless user namespaces keep the host kernel UID for SO_PEERCRED.
    require(os.geteuid() != 0, "run as a regular desktop user")
    cfg = root / "gateway.toml"
    cfg.write_text('[[route]]\nname="lab"\nprofile="desktop/proxy.toml"\naccess="act"\n'
                   'transport="adb"\nserial="lab-usb"\nlan_discovery=true\n')
    cfg.chmod(0o600)
    marker = root / "usb"
    usb = Relay(stack, ("127.0.0.1", 0), port)
    marker.write_text(str(usb.server_address[1]))
    adb = root / "adb"
    adb.write_text(f"""#!/bin/sh
set -eu
test -f '{marker}' || exit 1
p=$(cat '{marker}')
case "$*" in
  'forward --list') echo "lab-usb tcp:$p tcp:{port}" ;;
  '-s lab-usb forward tcp:0 tcp:{port}') echo "$p" ;;
  *) exit 1 ;;
esac
""")
    adb.chmod(0o700)
    service = stack.enter_context(process("env", f"PATH={root}:/usr/bin", proxy, "gateway",
                                          "--headless", "--config", cfg))
    for _ in range(100):
        if (root / "desktop/desktop-client.uid").exists():
            break
        require(service.poll() is None, "test service exited")
        time.sleep(.05)

    def connect(role, route="lab"):
        client = stack.enter_context(process(proxy, "connect", "--route", route, "--endpoint", role))
        require("result" in call(client, "initialize", INIT, 1), f"{role} initialization failed")
        call(client, "notifications/initialized", {})
        require("result" in call(client, "tools/list", {}, 2), f"{role} tool discovery failed")
        return client

    reader = connect("readonly")
    require(usb.connections > 0, "USB was not selected")
    print("PASS USB primary")
    marker.unlink()
    usb.close()
    time.sleep(.25)
    wrong = Relay(stack, ("10.96.40.2", port), second[1])
    announce(stack, wrong)
    require("error" in call(reader, "tools/list", {}, 3), "different phone accepted")
    require(wrong.connections > 0, "no candidate tested")
    print("PASS authenticated rejection of another phone on the same port")
    wrong.close()
    invalid = Relay(stack, ("10.96.40.3", port), port)
    announce(stack, invalid, b"unexpected")
    phone = Relay(stack, ("10.96.40.4", port), port)
    announce(stack, phone)
    require("result" in call(reader, "tools/list", {}, 4), "LAN did not restore the same client")
    connect("act")
    require(phone.connections >= 2 and not invalid.connections, "unexpected LAN endpoint")
    for _ in range(100):
        summary = panel(cfg)["routes"][0]
        if summary["using_lan"]:
            break
        time.sleep(.08)
    require(summary["using_lan"] and summary["lan_discovery"] and "10.96." not in str(summary),
            "incorrect LAN status or leaked address")
    print("PASS same MCP client, both roles, scoped panel and malformed announcement rejection")
    phone.close()
    moved = Relay(stack, ("10.96.40.5", port), port)
    announce(stack, moved)
    time.sleep(.3)
    require("result" in call(reader, "tools/list", {}, 5), "address change not recovered")
    require(moved.connections > 0, "old address reused")
    usb = Relay(stack, usb.server_address, port)
    marker.write_text(str(usb.server_address[1]))
    connect("readonly")
    require(usb.connections > 0, "new connection did not prefer restored USB")
    print("PASS address change, USB restored and preferred on new connections")

    # Direct routes use the configured private address first. Simulate a stale
    # profile and give this Gateway no adb executable in its search path.
    profile = root / "direct/proxy.toml"
    old = profile.read_text()
    profile.write_text(old.replace(f"127.0.0.1:{port}", f"10.96.40.4:{port}"))
    require(profile.read_text() != old, "test did not set a stale address")
    cfg = root / "direct.toml"
    cfg.write_text('[[route]]\nname="plain"\nprofile="direct/proxy.toml"\naccess="act"\n'
                   'transport="direct"\nlan_discovery=true\n')
    cfg.chmod(0o600)
    direct = stack.enter_context(process("env", "PATH=/nonexistent", proxy, "gateway", "--config", cfg, "--headless"))
    for _ in range(100):
        if (root / "direct/desktop-client.uid").exists():
            break
        require(direct.poll() is None, "direct service exited")
        time.sleep(.05)
    prev = moved.connections
    connect("readonly", "plain")
    connect("act", "plain")
    require(moved.connections >= prev + 2, "did not use the current private address")
    print("PASS pure LAN without an ADB executable, stale direct profile")


def main():
    if len(sys.argv) == 1:
        os.execvp("unshare", ["unshare", "--net", "--mount", "--propagation", "private",
                             "--map-current-user", "--keep-caps", sys.executable, "-u", __file__,
                             "--isolated", str(os.stat("/proc/self/ns/net").st_ino),
                             str(os.stat("/proc/self/ns/mnt").st_ino)])
    require(sys.argv[1:2] == ["--isolated"] and len(sys.argv) == 4 and socket.if_nameindex() == [(1, "lo")]
            and os.stat("/proc/self/ns/net").st_ino != int(sys.argv[2])
            and os.stat("/proc/self/ns/mnt").st_ino != int(sys.argv[3]),
            "private network and mount namespaces required")
    run("ip", "link", "set", "lo", "up")
    run("ip", "link", "add", "prism0", "type", "dummy")
    for i in range(1, 6):
        run("ip", "addr", "add", f"10.96.40.{i}/24", "dev", "prism0")
    run("ip", "link", "set", "prism0", "multicast", "on", "up")
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        fixed_fallback(Path(tmp), stack, Path(os.environ.get("PRISM_BIN", BIN)))
    with tempfile.TemporaryDirectory() as tmp:
        # Close every announcer and relay before the no-multicast test, but
        # retain its disposable phone and client certificates until it exits.
        with ExitStack() as stack:
            run_test(Path(tmp), stack, Path(os.environ.get("PRISM_BIN", BIN)))
        subprocess.run(["cargo", "test", "--locked", "--offline", "-p", "phone-mcp-proxy",
                        "gateway::lan::tests::usb_hint_without_multicast", "--", "--ignored", "--exact"],
                       check=True, env=dict(os.environ, PRISM_TEST_PARENT_NET=sys.argv[2], PRISM_LAN_FIXTURE=tmp))
    # Run the real phone listener code on the private interface. The test
    # removes its own address last to exercise automatic shutdown.
    env = dict(os.environ, PRISM_TEST_PARENT_NET=sys.argv[2])
    subprocess.run(["cargo", "test", "--locked", "--offline", "-p", "phone-mcp-daemon",
                    "--bin", "phone-mcpd", "lan::tests::isolated_lan_listener_and_announcement",
                    "--", "--ignored", "--exact"], check=True, env=env)
    if "PRISM_BIN" not in env:
        subprocess.run(["cargo", "test", "--locked", "--offline", "-p", "phone-mcp-daemon",
                        "--test", "renewal", "gateway_renews", "--", "--ignored"], check=True, env=env)


if __name__ == "__main__":
    main()
