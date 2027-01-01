#!/usr/bin/env python3
"""Exercise the Linux pairing helper and a shipped Termux archive without any real ADB."""
import argparse
import hashlib
import inspect
import json
import os
import runpy
import shlex
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
from contextlib import ExitStack
from pathlib import Path

from mcp_test import BIN, INIT, ROOT, call, process, require

panel = runpy.run_path(ROOT / "scripts/test-panel-setup.py")
gateway = panel["gateway"]


def mock_transfer(fake_adb):
    import hashlib
    import json
    import os
    import subprocess
    import sys
    from pathlib import Path

    # All paths and commands reaching the fake transport are allowlisted.
    args = sys.argv[1:]
    if args[:4] == ["-s", os.environ["MOCK_SERIAL"], "shell", "-T"] and len(args) == 5:
        directory = Path(os.environ["PRISM_TRANSFER"])
        request = directory / "prism-request.json"
        grant = directory / "prism-grant.json"
        if args[4] == "test ! -e /sdcard/Download/prism-grant.json":
            sys.exit(int(grant.exists()))
        if args[4] == "head -c 65537 /sdcard/Download/prism-request.json":
            sys.stdout.buffer.write(request.read_bytes()[:65537])
            return
        if args[4] == "set -C; cat > /sdcard/Download/prism-grant.json":
            with grant.open("xb") as out:
                out.write(sys.stdin.buffer.read())
            return
        if "authority collect " in args[4]:
            digest = hashlib.sha384(request.read_bytes()).hexdigest()
            subprocess.run([*json.loads(os.environ["MOCK_DAEMON"]), "authority", "decide", "--action",
                            "approve", "--name", "usb", "--sha384", digest], stdout=subprocess.DEVNULL,
                           check=True, timeout=10)
    fake_adb()


def unpack(tools, arch):
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    package = ROOT / f"target/packages/prism-termux-{version}-{arch}.tar.gz"
    digest = hashlib.sha256(package.read_bytes()).hexdigest()
    require(Path(str(package) + ".sha256").read_text() == f"{digest}  {package.name}\n", "Wrong checksum")
    with tarfile.open(package, "r:gz") as tar:
        require(tar.getnames() == ["phone-mcp-ctl", "phone-mcp-proxy", "setup.sh"], "Unexpected package content")
        for item in tar.getmembers():
            require(item.isfile() and item.mode == (0o644 if item.name == "setup.sh" else 0o755),
                    "Unexpected file type or permissions")
            path = tools / item.name
            path.write_bytes(tar.extractfile(item).read())
            path.chmod(item.mode)
            if item.name == "setup.sh":
                require(path.read_bytes() == (ROOT / "packaging/termux/setup.sh").read_bytes(), "Stale setup")
            elif arch == "aarch64":
                # Only the disposable copy gets a launcher. Keep release bytes intact.
                emulator = shutil.which("qemu-aarch64")
                require(emulator, "Add qemu-aarch64 to PATH for ARM64 testing")
                binary = path.rename(path.with_suffix(".elf"))
                path.write_text("#!/bin/sh\nexec " + shlex.join([emulator, str(binary)]) + ' "$@"\n')
                path.chmod(0o700)


def exercise(root, stack, arch, proot):
    tools, downloads, project = (root / name for name in ("private tools", "downloads", "project"))
    for path in (tools, downloads, project):
        path.mkdir()
    unpack(tools, arch)
    phone = gateway["prepare"](root, "phone", [], BIN)
    fake = root / "adb"
    fake.write_text("#!/usr/bin/env python3\n" + inspect.getsource(panel["fake_adb"])
                    + "\n" + inspect.getsource(mock_transfer) + "\nmock_transfer(fake_adb)\n")
    fake.chmod(0o700)
    calls = root / "calls"
    os.environ.update(PATH=f"{root}:{os.environ['PATH']}", PRISM_TRANSFER=str(downloads), HOME=str(root),
                      MOCK_SERIAL=panel["SERIAL"], MOCK_CALLS=str(calls),
                      MOCK_DAEMON=json.dumps(list(map(str, phone[0]))))
    require(shutil.which("adb") == str(fake), "Only a test transport is permitted")

    def run(*args, data=b"", success=True):
        result = subprocess.run(args, input=data, cwd=project, capture_output=True, timeout=30, check=False)
        require((result.returncode == 0) == success, f"Unexpected result for {args[-1]}")
        return result.stdout

    setup = ["sh", tools / "setup.sh"]
    pair = ["bash", ROOT / "scripts/pair-termux.sh", "usb"]
    request = run(*setup, "request", "usb")
    run(*pair, data=b"no\n", success=False)
    require(not calls.exists(), "Submitted without owner confirmation")
    approved = run(*pair, data=b"yes\n\n")
    grant = (downloads / "prism-grant.json").read_bytes()
    digest = hashlib.sha384((downloads / "prism-request.json").read_bytes()).hexdigest().encode()
    require(digest in request and digest in approved and hashlib.sha384(grant).hexdigest().encode() in approved,
            "Owner cannot verify the request and grant")
    run(*pair, data=b"yes\n\n", success=False)
    require((downloads / "prism-grant.json").read_bytes() == grant, "Existing grant was replaced")
    require(sorted(p.name for p in downloads.iterdir()) == ["prism-grant.json", "prism-request.json"],
            "Unexpected shared files")
    run(*setup, "install", "0" * 96, success=False)
    run(*setup, "install", data=b"yes\n")
    previous = calls.read_bytes()
    fake.write_text('#!/bin/sh\necho unexpected >> "$MOCK_CALLS"\nexit 1\n')
    gateway["start"](stack, phone)
    guest = []
    if proot:
        distro = root / "linux"
        distro.mkdir()
        guest = ["proot", "-0", "-r", str(distro), "-w", "/work"]
        for source in ("/bin", "/lib", "/lib64", "/usr", "/dev", "/proc", f"{tools}:{tools}", f"{project}:/work"):
            guest.extend(["-b", source])
        run(*guest, "/bin/sh", "-ec", 'cd /work && test -x "$1/phone-mcp-proxy"', "sh", tools)
    for client, filename, parser, field in [
        ("agy", ".agents/mcp_config.json", json.loads, "mcpServers"),
        ("codex", ".codex/config.toml", tomllib.loads, "mcp_servers"),
    ]:
        run(*setup, "project", client)
        doc = (project / filename).read_text()
        run(*setup, "project", client, success=False)
        require(doc == (project / filename).read_text(), "Overwrote a project configuration")
        servers = parser(doc)[field]
        require(set(servers) == {"phone-readonly", "phone-act"}, "Missing endpoint")
        prefix = guest if client == "codex" else []
        for row in servers.values():
            require("--on-device" in row["args"], "Missing on-device flag")
            with process(*prefix, row["command"], *row["args"]) as proc:
                require("result" in call(proc, "initialize", INIT, 1), "Initialize failed")
                call(proc, "notifications/initialized", {})
                require("tools" in call(proc, "tools/list", {}, 2)["result"], "Tool listing failed")
    require(calls.read_bytes() == previous, "Local connection invoked ADB")
    print(f"PASS  {arch} archive, owner consent, pairing, hashes, both clients and both loopback MCP roles")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("arch", nargs="?", choices=["aarch64", "x86_64"], default="x86_64")
    parser.add_argument("--proot", action="store_true", help="Run the x86_64 Codex commands in a PRoot guest")
    args = parser.parse_args()
    if args.proot and args.arch != "x86_64":
        parser.error("--proot requires the native x86_64 package")
    with tempfile.TemporaryDirectory() as temp, ExitStack() as stack:
        exercise(Path(temp), stack, args.arch, args.proot)
