"""Disposable phone-issued Agent for Android input tests."""
import contextlib
import secrets
import subprocess
import time

from emulator_sdk import CACHE
from mcp_test import BIN, ROOT, process, require

CLOCK = "com.android.deskclock"


@contextlib.contextmanager
def agent_service(guest, home):
    guest.verify()
    base = "/data/local/tmp/prism_input_" + secrets.token_hex(8)
    profile = home / "input"
    port = 21000 + secrets.randbelow(10000)
    ctl = [BIN / "phone-mcp-ctl", "--pki-dir", profile / "pki"]
    guest.shell(f"mkdir -p {base}/bin; chmod 700 {base} {base}/bin")
    guest.adb("push", CACHE / "phone-mcpd", base + "/bin/phone-mcpd")
    guest.adb("push", ROOT / "phone-vd-host/dist/shell_helper.dex", base + "/bin/shell_helper.dex")
    guest.shell(f"chmod 700 {base}/bin/phone-mcpd; chmod 444 {base}/bin/shell_helper.dex")
    guest.shell(f"""printf 'listen_addr = "127.0.0.1:{port}"\\nvdhost_package = ""\\n' > {base}/config.toml""")
    target = ["--mode", "shell", "--serial", guest.serial, "--data-dir", base]
    for op in (["init"], ["enroll", "--name", "input"]):
        guest.verify()
        subprocess.run([*ctl, "agent", *op, *target], capture_output=True, check=True, timeout=60)
    startup = (f"cd {base} && echo $$ >pid && exec ./bin/phone-mcpd --mode shell "
               f"--data-dir {base} serve >test.log 2>&1")
    with process("adb", "-s", guest.serial, "shell", "-n", startup) as daemon:
        try:
            for _ in range(80):
                require(daemon.poll() is None, "input daemon exited")
                if guest.shell(f"grep -q 'phone-mcpd listening' {base}/test.log && echo ok || true"):
                    break
                time.sleep(.2)
            else:
                raise RuntimeError("input daemon did not start")
            local = guest.adb("forward", "tcp:0", "tcp:" + str(port)).decode().strip()
            require(local.isdigit(), "input forward failed")
            try:
                cfg = profile / "proxy.toml"
                addr = f"127.0.0.1:{port}"
                text = cfg.read_text()
                require(addr in text, "bad input profile")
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
