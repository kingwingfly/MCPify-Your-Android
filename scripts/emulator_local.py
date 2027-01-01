"""Local stdio on an unprivileged test app UID inside a verified, disposable AVD."""
import hashlib
import json
import shlex
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

from mcp_test import INIT, ROOT, call, process, require

APP = "io.local.prismlocalprobe"


def app_fixture(path):
    # No components or code. run-as provides a private app directory and UID.
    # Match the legacy execute-from-app-data SDK of terminal environments.
    sys.path.insert(0, str(ROOT / "phone-vd-host"))
    import build as apk
    attrs = [*apk.MANIFEST_ATTR_RES_IDS, ("hasCode", 0x0101000c), ("debuggable", 0x0101000f)]
    manifest = apk.AxmlBuilder(sorted(attrs, key=lambda a: a[1]))
    ns = apk.ANDROID_NS
    string, number, flag = apk.TYPE_STRING, apk.TYPE_INT_DEC, apk.TYPE_INT_BOOLEAN
    manifest.start_ns("android", ns)
    manifest.start_tag("manifest", [(None, "package", string, APP), (ns, "versionCode", number, 1)])
    for name, attrs in [
        ("uses-sdk", [(ns, "minSdkVersion", number, 28), (ns, "targetSdkVersion", number, 28)]),
        ("uses-permission", [(ns, "name", string, "android.permission.INTERNET")]),
        ("application", [(ns, "hasCode", flag, False), (ns, "debuggable", flag, True),
                         (ns, "allowBackup", flag, False)]),
    ]:
        manifest.start_tag(name, attrs)
        manifest.end_tag(name)
    manifest.end_tag("manifest")
    manifest.end_ns("android", ns)
    with tempfile.TemporaryDirectory() as cache:
        apk.SHARED_CACHE = Path(cache)
        sections = apk.build_aligned_zip([("AndroidManifest.xml", manifest.build(), False)])
        path.write_bytes(apk.sign_apk_v2_v3(*sections))


def exercise(chat, stack):
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    package = ROOT / f"target/packages/prism-termux-{version}-x86_64.tar.gz"
    checksum = Path(str(package) + ".sha256").read_text().split()[0]
    data = package.read_bytes()
    require(hashlib.sha256(data).hexdigest() == checksum, "Local package checksum changed")
    g = chat.guest
    chat.start_phone(stack, None, forward=False)
    fixture = chat.home / "local.apk"
    app_fixture(fixture)
    g.verify()
    require(b"Success" in g.adb("install", fixture), "Local app fixture installation failed")
    # ADB is only the test runner's terminal. No adb forward and no Gateway.
    cli = ["adb", "-s", g.serial, "shell", "-T"]

    def terminal(script):
        return [*cli, f"run-as {APP} /system/bin/sh -c " + shlex.quote(
            'set -eu; umask 077; export HOME="$(pwd)" PRISM_TRANSFER="$(pwd)/transfer"; ' + script)]

    def run(script, stdin=b"", success=True):
        g.verify()
        result = subprocess.run(terminal(script), input=stdin, timeout=20, capture_output=True, check=False)
        require((result.returncode == 0) == success, f"Unexpected local command result ({result.returncode})")
        return result.stdout

    require(int(run("id -u")) >= 10000, "Expected a guest app UID")
    if chat.mode == "shell":
        # Consume the provider response entirely inside the test app.
        # No key or Android exception may escape the guest.
        denial = run("content call --user 0 --uri content://io.local.phonebridge.shizuku "
                     "--method prism_session 2>&1 | grep -Ec 'Permission Denial|SecurityException' || true")
        require(int(denial) > 0, "An ordinary app reached Manager's shell-only Binder provider")
        print("PASS  App UID cannot request the Manager process key")
    run("mkdir tools transfer project; cd tools; tar -xzf -", data)
    run("sh tools/setup.sh request prism-local")
    require(run("ls transfer").splitlines() == [b"prism-request.json"], "Non-public export")
    req = run("cat transfer/prism-request.json")
    if chat.mode == "shell":
        # Evict the background process without disabling the application.
        # The pairing alert must wake the verified provider and authenticate
        # a new process before it can open the pending request.
        g.verify()
        g.shell("cmd activity stop-app --user 0 io.local.phonebridge")
        require(not g.shell("pidof io.local.phonebridge || true"), "Manager still running")
    grant, pin = chat.decide_pairing("prism-local", req, approve=True, keep=True)
    run("cat >transfer/prism-grant.json", grant)
    run("sh tools/setup.sh install " + "0" * 96, success=False)
    run("sh tools/setup.sh install", b"no\n", success=False)
    run("sh tools/setup.sh install", b"yes\n")
    run("cd project; sh ../tools/setup.sh project agy; sh ../tools/setup.sh project codex")
    run("cd project; sh ../tools/setup.sh project agy", success=False)
    agy = json.loads(run("cat project/.agents/mcp_config.json"))["mcpServers"]
    codex = tomllib.loads(run("cat project/.codex/config.toml").decode())["mcp_servers"]
    require(set(agy) == set(codex) == {"phone-readonly", "phone-act"}, "Wrong MCP roles")
    for name, row in agy.items():
        require(row["args"] == codex[name]["args"] and row["command"] == codex[name]["command"]
                and "--on-device" in row["args"] and "--auto-adb-forward" not in row["args"],
                "Expected the same on-device profile")
    print("PASS  Private app UID, local key generation, Manager approval, grant and project exports")

    def tools(row, *, expect_disabled=False):
        g.verify()
        with process(*terminal("exec " + shlex.join([row["command"], *row["args"]]))) as proc:
            reply = call(proc, "initialize", INIT, 1)
            if expect_disabled:
                require("ACT_UNAVAILABLE: check phone permissions" in reply.get("error", {}).get("message", ""),
                        "Expected an explicit denial from the paired phone")
                return set()
            require("result" in reply, "Local initialize failed")
            call(proc, "notifications/initialized", {})
            return {t["name"] for t in call(proc, "tools/list", {}, 2)["result"]["tools"]}

    require(not tools(agy["phone-readonly"]), "Pair only granted read-only tools")
    tools(agy["phone-act"], expect_disabled=True)
    authority = f"{chat.base}/bin/phone-mcpd --mode {chat.mode} --data-dir {chat.base} authority"
    chat.admin(f"{authority} decide --action revoke --name prism-local --sha384 {pin}")
    print("PASS  Pair only had an empty Readonly catalog and explicitly refused Act initialization")

    # A Manager-scoped identity cannot be widened by a command-line policy
    # edit. Use a separate disposable identity for the two authorized endpoints.
    run("mkdir extra; cp tools/phone-mcp-* tools/setup.sh extra/; mkdir extra/transfer")
    b = 'export PRISM_TRANSFER="$(pwd)/extra/transfer"; '
    run(b + "sh extra/setup.sh request prism-tools")
    req = run("cat extra/transfer/prism-request.json")
    grant = chat.admin(f"{authority} approve --name prism-tools --sha384 {hashlib.sha384(req).hexdigest()}", req)
    run("cat >extra/transfer/prism-grant.json", grant)
    run(b + "sh extra/setup.sh install " + hashlib.sha384(grant).hexdigest())
    clients = tomllib.loads(chat.admin(f"cat {chat.base}/pki/allowed_clients.toml").decode())["clients"]
    policy = next(row["policy"] for row in clients if row["label"] == "prism-test")
    pin = next(row["sha384"] for row in clients if row["label"] == "prism-tools" and row["role"] == "act")
    chat.admin(f"{authority} policy --set-approval --name prism-tools --sha384 {pin}", json.dumps(policy).encode())
    agy = json.loads(run("sh extra/setup.sh config agy"))["mcpServers"]
    codex = tomllib.loads(run("sh extra/setup.sh config codex").decode())["mcp_servers"]
    require("get_screen_tree" in tools(agy["phone-readonly"]), "Missing local read-only tools")
    require("tap" in tools(codex["phone-act"]), "Missing local Act tools")
    require(not chat.health().get("virtual_displays"), "Local login created a display")
    print("PASS  Local loopback mTLS and both stdio roles without a Gateway, LAN, preview or ADB tunnel")

    pki = "extra/profile/pki"
    ctl = f"extra/phone-mcp-ctl --pki-dir {pki} agent"
    stable = f"sha384sum extra/profile/proxy.toml {pki}/ca-cert.pem {pki}/client-*.key"
    unchanged = run(stable)
    run(f"touch {pki}/renewal.pending")
    run(f"{ctl} rename-request --name prism-renamed", success=False)
    run(f"rm {pki}/renewal.pending")
    receipt = run(f"{ctl} rename-request --name prism-renamed")
    rename = run(f"cat {pki}/rename.pending")
    digest = hashlib.sha384(rename).hexdigest()
    require(pin.encode() in receipt and digest.encode() in receipt, "Missing rename fingerprints")
    run(f"{ctl} rename-request --name another", success=False)
    run(f"{ctl} sync", success=False)
    chat.admin(f"{authority} rename --name prism-tools --new-name prism-renamed "
              f"--sha384 {pin} --request-sha384 {digest}", rename)
    # Emulate a lost response. Only the public result may be fetched again.
    grant = chat.admin(f"{authority} collect --name prism-renamed --sha384 {digest}")
    run("cat >extra/transfer/prism-grant.json", grant)
    install = f"{ctl} install --grant extra/transfer/prism-grant.json --sha384 "
    checksum = hashlib.sha384(grant).hexdigest()
    run(install + checksum + " --renewal", success=False)
    run(install + "0" * 96 + " --rename", success=False)
    run(install + checksum + " --rename")
    run(install + checksum + " --rename", success=False)
    require(unchanged == run(stable) and run(f"cat {pki}/request.json") == rename, "Profile changed on rename")
    clients = tomllib.loads(chat.admin(f"cat {chat.base}/pki/allowed_clients.toml").decode())["clients"]
    current = next(row for row in clients if row["label"] == "prism-renamed" and row["role"] == "act")
    require(current["sha384"] != pin and current["enrollment_id"] == pin, "Wrong identity after rename")
    require("get_screen_tree" in tools(agy["phone-readonly"]) and "tap" in tools(codex["phone-act"]),
            "Reconnecting the original clients after rename failed")
    chat.admin(f"{authority} decide --action revoke --name prism-renamed --sha384 {current['sha384']}")
    print("PASS  Same keys, owner rename, lost response, both original clients and stable identity")
