#!/usr/bin/env python3
"""Verify Android icons, labels, permissions and both signer records in all local APKs."""
import base64
import hashlib
from pathlib import Path
import struct
import subprocess
import tempfile
import tomllib
import zipfile

ROOT = Path(__file__).resolve().parents[1]
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
APPS = {
    "phone-bridge": ("io.local.phonebridge", "Prism Manager", "棱镜管理"),
    "phone-capture": ("io.local.phonecapture", "Prism Capture", "棱镜采集"),
    "phone-vd-host": ("io.local.vdhost", "Prism Display", "棱镜副屏"),
}


def u32(data, offset):
    return struct.unpack_from("<I", data, offset)[0]


def field(data, offset=0):
    start = offset + 4
    end = start + u32(data, offset)
    if end > len(data):
        raise ValueError("truncated APK signer")
    return data[start:end], end


def chunks(blob):
    offset = struct.unpack_from("<H", blob, 2)[0]
    while offset < len(blob):
        kind, header, size = struct.unpack_from("<HHI", blob, offset)
        if size < header or header < 8 or offset + size > len(blob):
            raise ValueError("invalid Android resource chunk")
        yield kind, header, blob[offset:offset + size]
        offset += size


def strings(data, header):
    base = u32(data, 20)
    for index in range(u32(data, 8)):
        start = base + u32(data, header + 4 * index)
        length = struct.unpack_from("<H", data, start)[0]
        yield data[start + 2:start + 2 + length * 2].decode("utf-16-le")


def tags(xml):
    """Read the UTF-16 string pool and typed start tags emitted by build.py."""
    for kind, header, data in chunks(xml):
        if kind == 1:
            pool = list(strings(data, header))
        elif kind == 0x102:
            name = pool[u32(data, header + 4)]
            first, step, count = struct.unpack_from("<HHH", data, header + 8)
            attrs = {}
            for n in range(count):
                pos = header + first + step * n
                if data[pos + 15] == 3:
                    attrs[pool[u32(data, pos + 4)]] = pool[u32(data, pos + 16)]
                elif data[pos + 15] in (1, 0x10):
                    attrs[pool[u32(data, pos + 4)]] = u32(data, pos + 16)
                elif data[pos + 15] == 0x12:
                    attrs[pool[u32(data, pos + 4)]] = bool(u32(data, pos + 16))
            yield name, attrs


def check_icons(archive, manifest, pkg, values):
    """Resolve the actual mipmap IDs, including the Java notification icon."""
    app = next(a for tag, a in manifest if tag == "application")
    assert (app["icon"], app["roundIcon"]) == (0x7f010000, 0x7f010001)
    variants = {}
    for kind, header, data in chunks(pkg):
        if kind != 0x201 or data[8] != 1:
            continue
        density, sdk = (struct.unpack_from("<H", data, offset)[0] for offset in (34, 44))
        paths = {}
        for i in range(u32(data, 12)):
            offset = u32(data, header + 4 * i)
            if offset != 0xffffffff:
                entry = u32(data, 16) + offset
                paths[i] = values[u32(data, entry + 12)]
        variants[density, sdk] = paths

    pngs = variants[640, 0]
    assert pngs[5].endswith("/ic_notification.png")
    for index, size in enumerate((192, 192, 432, 432, 432, 96)):
        png = archive.read(pngs[index])
        assert png.startswith(b"\x89PNG\r\n\x1a\n")
        assert struct.unpack_from(">II", png, 16) == (size, size)
    for sdk in (26, 33):
        layers = [("background", {"drawable": 0x7f010002}), ("foreground", {"drawable": 0x7f010003})]
        if sdk >= 33:
            layers.append(("monochrome", {"drawable": 0x7f010004}))
        for index in (0, 1):
            xml = archive.read(variants[0xfffe, sdk][index])
            assert list(tags(xml)) == [("adaptive-icon", {}), *layers]
    return tuple(hashlib.sha256(archive.read(pngs[i])).digest() for i in range(6))


def check_manager_theme(pkg, manifest, ui):
    """Check starting windows before Activity or WebView code can run."""
    theme = next(a["theme"] for tag, a in manifest
                 if tag == "activity" and a["name"] == ".MainActivity")
    assert theme == 0x7f030000
    assert next(a["theme"] for tag, a in manifest if tag == "application") == theme
    assert ui.count("__INITIAL_THEME__") == 1 and 'data-theme="__INITIAL_THEME__"' in ui
    colors, styles = {}, {}
    for kind, header, data in chunks(pkg):
        if kind != 0x201 or data[8] not in (3, 4):
            continue
        mode = data[20 + 29]  # ResTable_config.uiMode
        assert u32(data, 12) == 1
        pos = u32(data, 16) + u32(data, header)
        if data[8] == 4:
            assert data[pos + 11] == 0x1c
            colors[mode] = u32(data, pos + 12)
        else:
            assert struct.unpack_from("<HH", data, pos) == (16, 1)
            attrs = {}
            for i in range(u32(data, pos + 12)):
                key, size, _, value_type, value = struct.unpack_from("<IHBBI", data, pos + 16 + i * 12)
                assert size == 8
                attrs[key] = (value_type, value)
            styles[mode] = (u32(data, pos + 8), attrs)
    assert colors == {0: 0xfff6f9ff, 0x20: 0xff0e1422}
    assert styles.keys() == colors.keys()
    for mode, (parent, attrs) in styles.items():
        assert parent == (0x0103022e if mode else 0x01030241)
        for key in (0x01010054, 0x01010451, 0x01010452, 0x0101062c):
            assert attrs[key] == (1, 0x7f040000), "window, bars and splash must share the background"
        for key in (0x010104e0, 0x0101056c):
            assert attrs[key] == (0x12, 0 if mode else 0xffffffff)
        assert attrs[0x0101058c] == (0x12, 0), "disable Force Dark for both Manager palettes"


def check_resources(package, archive, manifest):
    """Follow the actual manifest reference through the compiled resource table."""
    app_id, english, chinese = APPS[package]
    assert manifest[0][1]["package"] == app_id
    label = next(a["label"] for tag, a in manifest if tag == "application")
    assert isinstance(label, int) and label >> 24 == 0x7f
    assert all(a.get("label", label) == label for _, a in manifest)
    (kind, header, pool), (pkg_kind, _, pkg) = chunks(archive.read("resources.arsc"))
    assert kind == 1 and pkg_kind == 0x200 and u32(pkg, 8) == label >> 24
    assert pkg[12:268].decode("utf-16-le").rstrip("\0") == app_id
    values = list(strings(pool, header))
    names = {}
    for kind, header, data in chunks(pkg):
        if kind != 0x201 or data[8] != (label >> 16) & 0xff:
            continue
        locale = data[28:30].rstrip(b"\0").decode("ascii")
        entry = u32(data, 16) + u32(data, header + 4 * (label & 0xffff))
        assert data[entry + 11] == 3 and locale not in names
        names[locale] = values[u32(data, entry + 12)]
    assert names == {"": english, "en": english, "zh": chinese}, names
    if package == "phone-bridge":
        ui = archive.read("assets/ui.html").decode()
        check_manager_theme(pkg, manifest, ui)
        for _, en, zh in APPS.values():
            assert en in ui and zh in ui
        image = (ROOT / "artwork/manager.svg").read_bytes()
        assert "data:image/svg+xml;base64," + base64.b64encode(image).decode("ascii") in ui
    return check_icons(archive, manifest, pkg, values)


def digest(sections):
    chunks = []
    for part in sections:
        for pos in range(0, len(part), 1 << 20):
            piece = part[pos:pos + (1 << 20)]
            chunks.append(hashlib.sha256(struct.pack("<BI", 0xa5, len(piece)) + piece).digest())
    return hashlib.sha256(struct.pack("<BI", 0x5a, len(chunks)) + b"".join(chunks)).digest()


def check_signers(apk):
    end = apk.rindex(b"PK\x05\x06")
    cd = u32(apk, end + 16)
    assert apk[cd - 16:cd] == b"APK Sig Block 42"
    block = cd - 8 - struct.unpack_from("<Q", apk, cd - 24)[0]
    eocd = apk[end:end + 16] + struct.pack("<I", block) + apk[end + 20:]
    expected = digest([apk[:block], apk[cd:end], eocd])
    pos = block + 8
    certs = {}
    while pos < cd - 24:
        size, kind = struct.unpack_from("<QI", apk, pos)
        value = apk[pos + 12:pos + 8 + size]
        pos += 8 + size
        if kind not in (0x7109871a, 0xf05368c0):
            continue
        signer = field(field(value)[0])[0]
        signed, index = field(signer)
        if kind == 0xf05368c0:
            index += 8
        signatures, index = field(signer, index)
        sig = field(signatures)[0]
        digests, index = field(signed)
        record = field(digests)[0]
        assert u32(record, 0) == u32(sig, 0) == 0x0103
        assert field(record, 4)[0] == expected
        certs[kind] = field(field(signed, index)[0])[0]
        pub = subprocess.check_output(
            ["openssl", "x509", "-inform", "der", "-pubkey", "-noout"], input=certs[kind])
        with tempfile.TemporaryDirectory() as tmp:
            key, signature = Path(tmp) / "public", Path(tmp) / "signature"
            key.write_bytes(pub)
            signature.write_bytes(field(sig, 4)[0])
            subprocess.run(["openssl", "dgst", "-sha256", "-verify", key, "-signature", signature],
                           input=signed, check=True, stdout=subprocess.DEVNULL)
    assert len(certs) == 2 and len(set(certs.values())) == 1
    return next(iter(certs.values()))


def check_no_test_probes(dex):
    for marker in (b"ChatProbe", b"PasswordProbe", b"KeyboardProbe",
                   b"Lio/local/prisminputprobe/", b"PRISM_PROBE ", b"TouchProbe", b"PRISM_TOUCH ",
                   b"TopInsetProbe", b"PRISM_TOP "):
        assert marker not in dex, "Emulator fixture in production DEX"


def check(package, flavor):
    apk = ROOT / package / "dist" / f"{package}-{flavor}.apk"
    cert = check_signers(apk.read_bytes())
    with zipfile.ZipFile(apk) as archive:
        manifest = list(tags(archive.read("AndroidManifest.xml")))
        header = next(attrs for tag, attrs in manifest if tag == "manifest")
        assert header["versionName"] == VERSION and header["versionCode"] == 1, apk.name
        assert header["package"] == APPS[package][0], apk.name
        icons = check_resources(package, archive, manifest)
        launcher = any(a.get("name") == "android.intent.category.LAUNCHER" for _, a in manifest)
        assert launcher == (package == "phone-bridge")
        permissions = [a["name"] for tag, a in manifest if tag.startswith("uses-permission")]
        approvals = package == "phone-bridge"
        expected = ["android.permission.POST_NOTIFICATIONS"] if package == "phone-vd-host" or approvals else []
        if flavor == "noroot":
            expected.append("android.permission.INTERNET")
            if package == "phone-bridge":
                expected.append("moe.shizuku.manager.permission.API_V23")
        assert sorted(permissions) == sorted(expected), apk.name
        if flavor == "root":
            assert all(tag != "queries" for tag, _ in manifest)
        dex = archive.read("classes.dex")
        check_no_test_probes(dex)
        assert not any(tag == "service" and attrs.get("permission") == "android.permission.BIND_INPUT_METHOD"
                       for tag, attrs in manifest), apk.name
        assert b"LauncherCatalog" not in dex
        assert b"WifiWatch" not in dex
        assert (b"prism_session" in dex) == (package == "phone-bridge" and flavor == "noroot")
        receivers = [a for tag, a in manifest if tag == "receiver" and a.get("name") == ".ApprovalReceiver"]
        assert len(receivers) == int(approvals)
        assert all(a.get("exported") is False for a in receivers)
        assert (b"prism_approvals_v1" in dex) == approvals
        if approvals:
            assert b"setAuthenticationRequired" in dex and b"getBroadcast" in dex
            assert b"setPublicVersion" in dex
        links = [a for tag,a in manifest if tag=="data" and a.get("scheme")=="prism-mcp"]
        if approvals:
            assert len(links)==1 and links[0].get("host")=="pair"
        else:
            assert not links
        if package in ("phone-capture", "phone-vd-host"):
            authority = "io.local.phonecapture.pair" if package == "phone-capture" else "io.local.vdhost.pair"
            providers = [a for tag, a in manifest if tag == "provider" and a.get("authorities") == authority]
            assert len(providers) == int(flavor == "noroot"), apk.name
            assert all(p.get("exported") is True and p.get("permission") ==
                       "android.permission.INTERACT_ACROSS_USERS_FULL" for p in providers), apk.name
            assert (b"get_secret" in dex) == (flavor == "noroot")
        for cmd in (b"list_agents", b"list_launcher_apps", b"manage_app_policies", b"decide_agent", b"decide_operation", b"end_temporary_grants", b"end_temporary_connection", b"list_temporary_grants", b"list_approval_history",
                    b"clear_approval_history", b"set_agent_policy", b"rotate_server", b"pair_agent",
                    b"inspect_wifi", b"preview_tap", b"start_lan", b"stop_lan", b"set_retention", b"manage_subscriptions", b"set_inbox_read"):
            assert (cmd in dex) == (package == "phone-bridge"), (apk.name, cmd)
        listeners = [a for tag, a in manifest if tag == "service" and
                     a.get("permission") == "android.permission.BIND_NOTIFICATION_LISTENER_SERVICE"]
        shares = [a for tag, a in manifest if tag == "action" and a.get("name","").startswith("android.intent.action.SEND")]
        if package == "phone-capture":
            assert len(listeners) == 1 and listeners[0]["name"] == ".CaptureService"
            assert len(shares) == 2
            assert b"AndroidKeyStore" in dex and b"notif_posted" in dex
            assert b"isIgnoringBatteryOptimizations" in dex
            assert b"android.os.action.POWER_SAVE_WHITELIST_CHANGED" in dex
            assert not any(name in dex for name in (b"ui_rpc", b"list_inbox", b"vd_human_input", b"android/webkit/WebView"))
            assert "assets/ui.html" not in archive.namelist()
            assert (b"CapturePairProvider" in dex) == (flavor == "noroot")
        else:
            assert not listeners and not shares
        if package == "phone-bridge":
            assert b"revealPairingSecret" not in dex
            assert (b"DaemonStarterUserService" in dex) == (flavor == "noroot")
            starters = [a for tag, a in manifest if tag == "provider" and
                        a.get("authorities") == "io.local.phonebridge.shizuku"]
            assert len(starters) == int(flavor == "noroot")
            assert all(p.get("exported") is True and p.get("permission") ==
                       "android.permission.INTERACT_ACROSS_USERS_FULL" for p in starters)
            assert b"isIgnoringBatteryOptimizations" not in dex
            assert not any(name in dex for name in (b"notif_posted", b"share_ingested", b"ShareQueue", b"NotificationListenerService", b"AndroidKeyStore"))
            assert b"list_inbox" in dex
        if package == "phone-vd-host":
            assert b"agent-edit" in dex
            assert not any(cmd in dex for cmd in [b"list_inbox", b"delete_event", b"clear_inbox"])
        elif package == "phone-bridge" and flavor == "root":
            html = archive.read("assets/ui.html").lower()
            assert b"pairingcard" not in html and b"shizuku" not in html
    print(f"{apk.name} passed v2/v3, icons, en/zh labels and manifest checks ({len(expected)} permissions)")
    return cert, icons


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O to keep assertions enabled")
    signers, artwork = set(), set()
    helper = (ROOT / "phone-vd-host/dist/shell_helper.dex").read_bytes()
    check_no_test_probes(helper)
    assert b"Lio/local/phonemcp/LauncherCatalog;" in helper
    assert b"Lio/local/phonemcp/WifiWatch;" in helper
    for package in ("phone-bridge", "phone-capture", "phone-vd-host"):
        signer, icons = check(package, "root")
        assert (signer, icons) == check(package, "noroot")
        assert artwork.isdisjoint(icons), "Components must have distinct icons"
        artwork.update(icons)
        assert signer not in signers
        signers.add(signer)
