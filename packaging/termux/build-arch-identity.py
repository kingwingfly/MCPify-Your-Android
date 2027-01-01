#!/usr/bin/env python3
"""Build an optional, code-free Android UID for a root-managed Arch chroot."""
import argparse
import fcntl
import importlib.util
import io
import os
from pathlib import Path
import runpy
import secrets
import sys
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[2]
PACKAGE = "io.local.prismarch"
LABEL = "Prism Arch"
PERMISSIONS = ("android.permission.INTERNET", "android.permission.ACCESS_LOCAL_NETWORK")
OUTPUT = ROOT / "target/packages/prism-arch-identity-0.1.0.apk"


def manifest(builder):
    ns = builder.ANDROID_NS
    string, number, boolean = builder.TYPE_STRING, builder.TYPE_INT_DEC, builder.TYPE_INT_BOOLEAN
    attrs = dict(builder.MANIFEST_ATTR_RES_IDS, hasCode=0x0101000C)
    xml = builder.AxmlBuilder(sorted(attrs.items(), key=lambda item: item[1]))
    xml.start_ns("android", ns)
    xml.start_tag("manifest", [
        (None, "package", string, PACKAGE),
        (ns, "versionCode", number, 1),
        (ns, "versionName", string, "0.1.0"),
        (ns, "compileSdkVersion", number, 37),
        (ns, "compileSdkVersionCodename", string, "17"),
    ])
    xml.start_tag("uses-sdk", [(ns, "minSdkVersion", number, 31), (ns, "targetSdkVersion", number, 37)])
    xml.end_tag("uses-sdk")
    for permission in PERMISSIONS:
        xml.start_tag("uses-permission", [(ns, "name", string, permission)])
        xml.end_tag("uses-permission")
    xml.start_tag("application", [
        (ns, "label", string, LABEL),
        (ns, "hasCode", boolean, False),
        (ns, "allowBackup", boolean, False),
    ])
    xml.end_tag("application")
    xml.end_tag("manifest")
    xml.end_ns("android", ns)
    return xml.build()


def verify(apk):
    checks = runpy.run_path(str(ROOT / "scripts/check-apks.py"))
    checks["check_signers"](apk)
    with zipfile.ZipFile(io.BytesIO(apk)) as archive:
        if archive.namelist() != ["AndroidManifest.xml"]:
            raise ValueError("Unexpected APK payload")
        tags = list(checks["tags"](archive.read("AndroidManifest.xml")))
    if tags != [
        ("manifest", {"package": PACKAGE, "versionName": "0.1.0", "compileSdkVersionCodename": "17"}),
        ("uses-sdk", {}),
        *(("uses-permission", {"name": p}) for p in PERMISSIONS),
        ("application", {"label": LABEL, "hasCode": False, "allowBackup": False}),
    ]:
        raise ValueError("Unexpected manifest")


def test_guest():
    sys.path.insert(0, str(ROOT / "scripts"))
    from emulator_sdk import CACHE, emulator, prepare, require

    CACHE.mkdir(exist_ok=True, parents=True)
    with (CACHE / "test.lock").open("a") as lock, tempfile.TemporaryDirectory(dir=CACHE) as tmp:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with emulator(prepare(), Path(tmp), "archuid" + secrets.token_hex(7)) as guest:
            uid = None
            for flags in [(), ("-r",)]:
                guest.verify()
                result = guest.adb("install", *flags, "--user", "0", str(OUTPUT))
                require(b"Success" in result, "Guest install failed")
                line = guest.shell(f"cmd package list packages -U --user 0 {PACKAGE}")
                prefix = f"package:{PACKAGE} uid:"
                require(line.startswith(prefix) and line[len(prefix):].isdigit(), "Missing app UID")
                current = int(line[len(prefix):])
                require(10000 <= current < 20000 and uid in (None, current), "Unexpected UID change")
                uid = current
                pkg = guest.shell(f"dumpsys package {PACKAGE}")
                require("android.permission.INTERNET: granted=true" in pkg and
                        "targetSdk=37" in pkg and "HAS_CODE" not in pkg, "Unexpected package flags")
            guest.verify()
            require(b"Success" in guest.adb("uninstall", PACKAGE), "Guest uninstall failed")
            print("Android 16 guest passed install, manifest, UID stability and removal checks")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-emulator", action="store_true", help="Also verify in a disposable AVD")
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("APK verification requires Python assertions")
    os.umask(0o077)
    spec = importlib.util.spec_from_file_location("prism_arch_apk", ROOT / "phone-bridge/build.py")
    builder = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(builder)
    # A replacement signed with this key would run as the chroot user. Keep it
    # separate from the three phone apps and out of the shared build directory.
    key_dir = Path.home() / ".local/share/prism/arch-identity"
    key_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    if key_dir.is_symlink() or key_dir.stat().st_uid != os.geteuid() or key_dir.stat().st_mode & 0o077:
        raise PermissionError("Signing directory must be private")
    builder.SHARED_CACHE = key_dir
    with (key_dir / ".lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        materials = [key_dir / ("prism_arch_release_" + suffix)
                     for suffix in ("key.pem", "cert.der", "pub.der")]
        if any(p.exists() for p in materials) and not all(p.is_file() for p in materials):
            raise ValueError("Incomplete signing identity. Restore the original files before rebuilding.")
        sections = builder.build_aligned_zip([("AndroidManifest.xml", manifest(builder), True)])
        apk = builder.sign_apk_v2_v3(*sections, peer="prism_arch")
        verify(apk)
        OUTPUT.parent.mkdir(exist_ok=True, parents=True)
        with tempfile.NamedTemporaryFile(dir=OUTPUT.parent, delete=False) as tmp:
            tmp.write(apk)
        Path(tmp.name).replace(OUTPUT)
        OUTPUT.chmod(0o644)
    print(OUTPUT.relative_to(ROOT))
    if args.test_emulator:
        test_guest()


if __name__ == "__main__":
    main()
