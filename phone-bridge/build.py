#!/usr/bin/env python3
"""
Zero-bloat dual-flavor APK builder for Local Bridge (io.local.phonebridge).
- Zero Android SDK / Zero Gradle / Zero host JDK.
- Compiles Java -> classes.dex via ephemeral podman (eclipse-temurin:21-jdk-alpine, tar-over-stdio)
  + shared standalone r8.jar (<repo>/.cache/r8.jar).
- Generates binary AndroidManifest.xml (AXML), minimal resources.arsc, 4-byte-aligned ZIP,
  and APK Signature Scheme v2 + v3 (APK Sig Block 42) in pure Python + local openssl.
- Outputs:
    phone-bridge/dist/phone-bridge-root.apk   (ZERO INTERNET permission!)
    phone-bridge/dist/phone-bridge-noroot.apk (adds android.permission.INTERNET for 127.0.0.1 IPC)
"""

import hashlib
import io
import shutil
import struct
import subprocess
import sys
import tarfile
import time
import zlib
from pathlib import Path

BRIDGE_DIR = Path(__file__).resolve().parent
REPO_ROOT = BRIDGE_DIR.parent
SHARED_CACHE = REPO_ROOT / ".cache"
BUILD_DIR = BRIDGE_DIR / "build"
DIST_DIR = BRIDGE_DIR / "dist"
SRC_DIR = BRIDGE_DIR / "src"
STUBS_DIR = BRIDGE_DIR / "stubs"
ASSETS_DIR = BRIDGE_DIR / "assets"

R8_JAR = SHARED_CACHE / "r8.jar"
PODMAN_IMAGE = "docker.io/library/eclipse-temurin:21-jdk-alpine"

PKG_NAME = "io.local.phonebridge"
APP_LABEL = "Local Bridge"
ANDROID_NS = "http://schemas.android.com/apk/res/android"
THEME_TRANSLUCENT_NO_TITLE_BAR = 0x01030010

# Ordered attribute resource IDs matching RES_XML_RESOURCE_MAP_TYPE
ATTR_RES_IDS = [
    ("theme", 0x01010000),
    ("label", 0x01010001),
    ("name", 0x01010003),
    ("permission", 0x01010006),
    ("exported", 0x01010010),
    ("excludeFromRecents", 0x01010017),
    ("launchMode", 0x0101001D),
    ("mimeType", 0x01010026),
    ("minSdkVersion", 0x0101020C),
    ("versionCode", 0x0101021B),
    ("versionName", 0x0101021C),
    ("noHistory", 0x0101022D),
    ("targetSdkVersion", 0x01010270),
    ("allowBackup", 0x01010280),
    ("usesCleartextTraffic", 0x010104EC),
    ("compileSdkVersion", 0x01010572),
    ("compileSdkVersionCodename", 0x01010573),
]
ATTR_ID_MAP = dict(ATTR_RES_IDS)

TYPE_REFERENCE = 0x01
TYPE_STRING = 0x03
TYPE_INT_DEC = 0x10
TYPE_INT_BOOLEAN = 0x12


# ---------------------------------------------------------------------------
# 1. Binary AndroidManifest.xml (AXML) Encoder
# ---------------------------------------------------------------------------

class AxmlBuilder:
    def __init__(self):
        self.strings = [name for name, _ in ATTR_RES_IDS]
        self.str_map = {s: i for i, s in enumerate(self.strings)}
        self.chunks = []
        self.line = 1

    def intern(self, s: str) -> int:
        if s not in self.str_map:
            self.str_map[s] = len(self.strings)
            self.strings.append(s)
        return self.str_map[s]

    def _chunk(self, ctype: int, header_extra: bytes, payload: bytes) -> bytes:
        hdr_size = 8 + len(header_extra)
        total = hdr_size + len(payload)
        return struct.pack("<HHI", ctype, hdr_size, total) + header_extra + payload

    def start_ns(self, prefix: str, uri: str):
        self.line += 1
        p = self.intern(prefix)
        u = self.intern(uri)
        self.chunks.append(
            self._chunk(0x0100, struct.pack("<II", self.line, 0xFFFFFFFF), struct.pack("<II", p, u))
        )

    def end_ns(self, prefix: str, uri: str):
        self.line += 1
        p = self.intern(prefix)
        u = self.intern(uri)
        self.chunks.append(
            self._chunk(0x0101, struct.pack("<II", self.line, 0xFFFFFFFF), struct.pack("<II", p, u))
        )

    def start_tag(self, tag: str, attrs: list):
        self.line += 1
        tag_idx = self.intern(tag)
        encoded_attrs = []
        for ns, name, vtype, val in attrs:
            ns_idx = self.intern(ns) if ns else 0xFFFFFFFF
            name_idx = self.intern(name)
            res_sort = ATTR_ID_MAP.get(name, 0x7FFFFFFF) if ns else 0xFFFFFFFF
            if vtype == TYPE_STRING:
                sidx = self.intern(val)
                raw_val = sidx
                data = sidx
            elif vtype in (TYPE_INT_DEC, TYPE_REFERENCE):
                raw_val = 0xFFFFFFFF
                data = val & 0xFFFFFFFF
            elif vtype == TYPE_INT_BOOLEAN:
                raw_val = 0xFFFFFFFF
                data = 0xFFFFFFFF if val else 0
            else:
                raise ValueError(f"Unsupported attr type {vtype}")
            encoded_attrs.append((
                res_sort,
                name_idx,
                struct.pack("<IIIHBBI", ns_idx, name_idx, raw_val, 8, 0, vtype, data),
            ))
        encoded_attrs.sort(key=lambda x: (x[0], x[1]))
        attr_bytes = b"".join(a[2] for a in encoded_attrs)
        body = struct.pack(
            "<IIHHHHHH",
            0xFFFFFFFF,
            tag_idx,
            20,
            20,
            len(encoded_attrs),
            0, 0, 0,
        ) + attr_bytes
        self.chunks.append(self._chunk(0x0102, struct.pack("<II", self.line, 0xFFFFFFFF), body))

    def end_tag(self, tag: str):
        self.line += 1
        tag_idx = self.intern(tag)
        self.chunks.append(
            self._chunk(0x0103, struct.pack("<II", self.line, 0xFFFFFFFF), struct.pack("<II", 0xFFFFFFFF, tag_idx))
        )

    def build(self) -> bytes:
        offsets = []
        str_blob = bytearray()
        for s in self.strings:
            offsets.append(len(str_blob))
            u16 = s.encode("utf-16le")
            str_blob += struct.pack("<H", len(u16) // 2) + u16 + b"\x00\x00"
        while len(str_blob) % 4 != 0:
            str_blob += b"\x00"

        hdr_size = 28
        offsets_bytes = struct.pack(f"<{len(offsets)}I", *offsets)
        strings_start = hdr_size + len(offsets_bytes)
        sp_total = strings_start + len(str_blob)
        string_pool = struct.pack(
            "<HHIIIIII",
            0x0001, hdr_size, sp_total,
            len(self.strings), 0, 0, strings_start, 0,
        ) + offsets_bytes + bytes(str_blob)

        res_ids = struct.pack(f"<{len(ATTR_RES_IDS)}I", *[rid for _, rid in ATTR_RES_IDS])
        res_map = struct.pack("<HHI", 0x0180, 8, 8 + len(res_ids)) + res_ids

        body = string_pool + res_map + b"".join(self.chunks)
        return struct.pack("<HHI", 0x0003, 8, 8 + len(body)) + body


def build_manifest(include_internet: bool, flavor_label: str) -> bytes:
    ax = AxmlBuilder()
    ax.start_ns("android", ANDROID_NS)
    ax.start_tag("manifest", [
        (None, "package", TYPE_STRING, PKG_NAME),
        (ANDROID_NS, "versionCode", TYPE_INT_DEC, 1),
        (ANDROID_NS, "versionName", TYPE_STRING, "0.1.0"),
        (ANDROID_NS, "compileSdkVersion", TYPE_INT_DEC, 37),
        (ANDROID_NS, "compileSdkVersionCodename", TYPE_STRING, "17"),
    ])
    ax.start_tag("uses-sdk", [
        (ANDROID_NS, "minSdkVersion", TYPE_INT_DEC, 31),
        (ANDROID_NS, "targetSdkVersion", TYPE_INT_DEC, 37),
    ])
    ax.end_tag("uses-sdk")

    if include_internet:
        ax.start_tag("uses-permission", [
            (ANDROID_NS, "name", TYPE_STRING, "android.permission.INTERNET"),
        ])
        ax.end_tag("uses-permission")

    ax.start_tag("application", [
        (ANDROID_NS, "name", TYPE_STRING, ".BridgeApp"),
        (ANDROID_NS, "label", TYPE_STRING, APP_LABEL),
        (ANDROID_NS, "allowBackup", TYPE_INT_BOOLEAN, False),
        (ANDROID_NS, "usesCleartextTraffic", TYPE_INT_BOOLEAN, False),
    ])

    # 1. Offline WebView Control UI Activity
    ax.start_tag("activity", [
        (ANDROID_NS, "name", TYPE_STRING, ".MainActivity"),
        (ANDROID_NS, "label", TYPE_STRING, APP_LABEL),
        (ANDROID_NS, "exported", TYPE_INT_BOOLEAN, True),
        (ANDROID_NS, "launchMode", TYPE_INT_DEC, 1),  # singleTop
    ])
    ax.start_tag("intent-filter", [])
    ax.start_tag("action", [(ANDROID_NS, "name", TYPE_STRING, "android.intent.action.MAIN")])
    ax.end_tag("action")
    ax.start_tag("category", [(ANDROID_NS, "name", TYPE_STRING, "android.intent.category.LAUNCHER")])
    ax.end_tag("category")
    ax.end_tag("intent-filter")
    ax.end_tag("activity")

    # 2. Translucent Share Intent Receiver Activity
    ax.start_tag("activity", [
        (ANDROID_NS, "name", TYPE_STRING, ".ShareReceiverActivity"),
        (ANDROID_NS, "label", TYPE_STRING, "Save to Inbox"),
        (ANDROID_NS, "theme", TYPE_REFERENCE, THEME_TRANSLUCENT_NO_TITLE_BAR),
        (ANDROID_NS, "exported", TYPE_INT_BOOLEAN, True),
        (ANDROID_NS, "excludeFromRecents", TYPE_INT_BOOLEAN, True),
        (ANDROID_NS, "noHistory", TYPE_INT_BOOLEAN, True),
    ])
    ax.start_tag("intent-filter", [])
    ax.start_tag("action", [(ANDROID_NS, "name", TYPE_STRING, "android.intent.action.SEND")])
    ax.end_tag("action")
    ax.start_tag("category", [(ANDROID_NS, "name", TYPE_STRING, "android.intent.category.DEFAULT")])
    ax.end_tag("category")
    ax.start_tag("data", [(ANDROID_NS, "mimeType", TYPE_STRING, "text/plain")])
    ax.end_tag("data")
    ax.end_tag("intent-filter")
    ax.start_tag("intent-filter", [])
    ax.start_tag("action", [(ANDROID_NS, "name", TYPE_STRING, "android.intent.action.SEND_MULTIPLE")])
    ax.end_tag("action")
    ax.start_tag("category", [(ANDROID_NS, "name", TYPE_STRING, "android.intent.category.DEFAULT")])
    ax.end_tag("category")
    ax.start_tag("data", [(ANDROID_NS, "mimeType", TYPE_STRING, "text/plain")])
    ax.end_tag("data")
    ax.end_tag("intent-filter")
    ax.end_tag("activity")

    # 3. Route A NotificationListenerService
    ax.start_tag("service", [
        (ANDROID_NS, "name", TYPE_STRING, ".BridgeNotificationService"),
        (ANDROID_NS, "label", TYPE_STRING, APP_LABEL),
        (ANDROID_NS, "exported", TYPE_INT_BOOLEAN, True),
        (ANDROID_NS, "permission", TYPE_STRING, "android.permission.BIND_NOTIFICATION_LISTENER_SERVICE"),
    ])
    ax.start_tag("intent-filter", [])
    ax.start_tag("action", [(ANDROID_NS, "name", TYPE_STRING, "android.service.notification.NotificationListenerService")])
    ax.end_tag("action")
    ax.end_tag("intent-filter")
    ax.end_tag("service")

    ax.end_tag("application")
    ax.end_tag("manifest")
    ax.end_ns("android", ANDROID_NS)
    return ax.build()


# ---------------------------------------------------------------------------
# 2. Minimal resources.arsc
# ---------------------------------------------------------------------------

def build_empty_arsc() -> bytes:
    empty_sp = struct.pack("<HHIIIIII", 0x0001, 28, 28, 0, 0, 0x0100, 0, 0)
    pkg_name_u16 = PKG_NAME.encode("utf-16le").ljust(256, b"\x00")[:256]
    pkg_hdr_size = 288
    pkg_total = pkg_hdr_size + len(empty_sp) * 2
    pkg_chunk = (
        struct.pack("<HHI", 0x0200, pkg_hdr_size, pkg_total)
        + struct.pack("<I", 0x7F)
        + pkg_name_u16
        + struct.pack("<IIIII", pkg_hdr_size, 0, pkg_hdr_size + len(empty_sp), 0, 0)
        + empty_sp
        + empty_sp
    )
    table_body = empty_sp + pkg_chunk
    return struct.pack("<HHII", 0x0002, 12, 12 + len(table_body), 1) + table_body


# ---------------------------------------------------------------------------
# 3. 4-Byte-Aligned ZIP + APK Signature Scheme v2/v3 Signer
# ---------------------------------------------------------------------------

def build_aligned_zip(entries: list) -> tuple[bytes, bytes, bytes]:
    entries_buf = bytearray()
    cd_buf = bytearray()
    for name, raw, compress in entries:
        name_b = name.encode("utf-8")
        crc = zlib.crc32(raw) & 0xFFFFFFFF
        if compress:
            comp_obj = zlib.compressobj(9, zlib.DEFLATED, -15)
            data = comp_obj.compress(raw) + comp_obj.flush()
            method = 8
            extra = b""
        else:
            data = raw
            method = 0
            base_end = len(entries_buf) + 30 + len(name_b)
            pad = (-base_end) % 4
            extra = b"\x00" * pad

        lfh_off = len(entries_buf)
        entries_buf += struct.pack(
            "<IHHHHHIIIHH",
            0x04034B50, 20, 0, method, 0, 0x5A21,
            crc, len(data), len(raw), len(name_b), len(extra),
        ) + name_b + extra + data

        cd_buf += struct.pack(
            "<IHHHHHHIIIHHHHHII",
            0x02014B50, 20, 20, 0, method, 0, 0x5A21,
            crc, len(data), len(raw), len(name_b), 0, 0, 0, 0, 0, lfh_off,
        ) + name_b

    cd_off = len(entries_buf)
    eocd = struct.pack(
        "<IHHHHIIH",
        0x06054B50, 0, 0, len(entries), len(entries), len(cd_buf), cd_off, 0,
    )
    return bytes(entries_buf), bytes(cd_buf), eocd


def lp(b: bytes) -> bytes:
    return struct.pack("<I", len(b)) + b


def chunked_sha256(sections: list[bytes]) -> bytes:
    chunk_size = 1024 * 1024
    chunk_digests = []
    for sec in sections:
        for i in range(0, len(sec), chunk_size):
            c = sec[i:i + chunk_size]
            h = hashlib.sha256()
            h.update(b"\xa5" + struct.pack("<I", len(c)) + c)
            chunk_digests.append(h.digest())
    top = hashlib.sha256()
    top.update(b"\x5a" + struct.pack("<I", len(chunk_digests)))
    for d in chunk_digests:
        top.update(d)
    return top.digest()


def ensure_persistent_signing_key() -> tuple[Path, bytes, bytes]:
    SHARED_CACHE.mkdir(parents=True, exist_ok=True)
    key_pem = SHARED_CACHE / "bridge_release_key.pem"
    cert_der = SHARED_CACHE / "bridge_release_cert.der"
    pub_der = SHARED_CACHE / "bridge_release_pub.der"
    if not key_pem.exists():
        subprocess.run(
            ["openssl", "genrsa", "-out", str(key_pem), "2048"],
            check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        key_pem.chmod(0o600)
    if not cert_der.exists():
        subprocess.run([
            "openssl", "req", "-new", "-x509", "-key", str(key_pem),
            "-outform", "DER", "-out", str(cert_der),
            "-days", "3650", "-subj", "/CN=LocalBridge",
        ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if not pub_der.exists():
        subprocess.run([
            "openssl", "pkey", "-in", str(key_pem), "-pubout",
            "-outform", "DER", "-out", str(pub_der),
        ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return key_pem, cert_der.read_bytes(), pub_der.read_bytes()


def rsa_sha256_sign(key_pem: Path, data: bytes) -> bytes:
    proc = subprocess.run(
        ["openssl", "dgst", "-sha256", "-sign", str(key_pem)],
        input=data, capture_output=True, check=True,
    )
    return proc.stdout


def sign_apk_v2_v3(entries_sec: bytes, cd_sec: bytes, eocd: bytes) -> bytes:
    key_pem, cert_der, pub_der = ensure_persistent_signing_key()
    alg_id = 0x0103  # RSA PKCS#1 v1.5 with SHA-256

    digest = chunked_sha256([entries_sec, cd_sec, eocd])

    # APK Signature Scheme v2 (0x7109871a) with v3 anti-stripping attr (0xbeeff00d -> 3)
    v2_digests = lp(lp(struct.pack("<I", alg_id) + lp(digest)))
    v2_certs = lp(lp(cert_der))
    v2_attrs = lp(lp(struct.pack("<II", 0xBEEFF00D, 3)))
    v2_signed_data = v2_digests + v2_certs + v2_attrs
    v2_sig = rsa_sha256_sign(key_pem, v2_signed_data)
    v2_sigs = lp(lp(struct.pack("<I", alg_id) + lp(v2_sig)))
    v2_signer = lp(v2_signed_data) + v2_sigs + lp(pub_der)
    v2_val = lp(lp(v2_signer))

    # APK Signature Scheme v3 (0xf05368c0), minSdk=28, maxSdk=0x7fffffff
    min_sdk, max_sdk = 28, 0x7FFFFFFF
    v3_signed_data = v2_digests + v2_certs + struct.pack("<II", min_sdk, max_sdk) + lp(b"")
    v3_sig = rsa_sha256_sign(key_pem, v3_signed_data)
    v3_sigs = lp(lp(struct.pack("<I", alg_id) + lp(v3_sig)))
    v3_signer = lp(v3_signed_data) + struct.pack("<II", min_sdk, max_sdk) + v3_sigs + lp(pub_der)
    v3_val = lp(lp(v3_signer))

    def pair(pid: int, val: bytes) -> bytes:
        return struct.pack("<QI", 4 + len(val), pid) + val

    pairs = pair(0x7109871A, v2_val) + pair(0xF05368C0, v3_val)
    base_total = 8 + len(pairs) + 8 + 16
    rem = base_total % 4096
    if rem != 0:
        pad_needed = 4096 - rem
        if pad_needed < 12:
            pad_needed += 4096
        pairs += pair(0x42726577, b"\x00" * (pad_needed - 12))

    size_field = len(pairs) + 8 + 16
    sig_block = struct.pack("<Q", size_field) + pairs + struct.pack("<Q", size_field) + b"APK Sig Block 42"
    assert len(sig_block) % 4096 == 0

    new_cd_off = len(entries_sec) + len(sig_block)
    patched_eocd = eocd[:16] + struct.pack("<I", new_cd_off) + eocd[20:]
    return entries_sec + sig_block + cd_sec + patched_eocd


# ---------------------------------------------------------------------------
# 4. Ephemeral Podman javac + D8 Compilation (tar-over-stdio, zero bind mounts)
# ---------------------------------------------------------------------------

def compile_dex_in_podman() -> float:
    if not R8_JAR.exists():
        raise SystemExit(f"Missing shared r8.jar at {R8_JAR}")

    if BUILD_DIR.exists():
        shutil.rmtree(BUILD_DIR)
    for d in [
        "gen_root/io/local/phonebridge",
        "gen_noroot/io/local/phonebridge",
        "dex_root",
        "dex_noroot",
    ]:
        (BUILD_DIR / d).mkdir(parents=True, exist_ok=True)

    (BUILD_DIR / "gen_root/io/local/phonebridge/BuildFlavor.java").write_text(
        "package io.local.phonebridge;\n"
        "public final class BuildFlavor { public static final boolean IS_ROOT = true; public static final String NAME = \"root\"; }\n"
    )
    (BUILD_DIR / "gen_noroot/io/local/phonebridge/BuildFlavor.java").write_text(
        "package io.local.phonebridge;\n"
        "public final class BuildFlavor { public static final boolean IS_ROOT = false; public static final String NAME = \"noroot\"; }\n"
    )

    script = r"""
set -eu
mkdir -p /work/build/cls_stubs /work/build/cls_root /work/build/cls_noroot \
         /work/build/dex_root /work/build/dex_noroot
tar xf - -C /work
cd /work

# 1. Compile minimal compile-time Android SDK stubs
javac --release 11 -d build/cls_stubs $(find stubs -name '*.java') >&2

# 2. Compile root flavor -> classes.dex
javac --release 11 -cp build/cls_stubs -d build/cls_root \
  $(find src -name '*.java') \
  build/gen_root/io/local/phonebridge/BuildFlavor.java >&2
java -cp r8.jar com.android.tools.r8.D8 --release --min-api 31 \
  --output build/dex_root $(find build/cls_root -name '*.class') >&2

# 3. Compile noroot flavor -> classes.dex
javac --release 11 -cp build/cls_stubs -d build/cls_noroot \
  $(find src -name '*.java') \
  build/gen_noroot/io/local/phonebridge/BuildFlavor.java >&2
java -cp r8.jar com.android.tools.r8.D8 --release --min-api 31 \
  --output build/dex_noroot $(find build/cls_noroot -name '*.class') >&2

tar cf - -C /work/build dex_root/classes.dex dex_noroot/classes.dex
"""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tf:
        tf.add(STUBS_DIR, arcname="stubs")
        tf.add(SRC_DIR, arcname="src")
        tf.add(BUILD_DIR / "gen_root", arcname="build/gen_root")
        tf.add(BUILD_DIR / "gen_noroot", arcname="build/gen_noroot")
        tf.add(R8_JAR, arcname="r8.jar")

    t0 = time.monotonic()
    proc = subprocess.run(
        [
            "podman", "run", "--rm", "-i", "--platform", "linux/arm64",
            PODMAN_IMAGE, "sh", "-c", script,
        ],
        input=buf.getvalue(),
        capture_output=True,
        check=True,
    )
    if proc.stderr:
        sys.stderr.write(proc.stderr.decode("utf-8", errors="replace"))
    with tarfile.open(fileobj=io.BytesIO(proc.stdout), mode="r:") as tf:
        tf.extractall(BUILD_DIR, filter="data")
    return time.monotonic() - t0


def package_flavor(flavor: str, include_internet: bool, dex_path: Path, out_apk: Path) -> tuple[float, int, int]:
    t0 = time.monotonic()
    manifest = build_manifest(include_internet=include_internet, flavor_label=flavor)
    arsc = build_empty_arsc()
    dex = dex_path.read_bytes()
    ui_html = (ASSETS_DIR / "ui.html").read_bytes()

    entries_sec, cd_sec, eocd = build_aligned_zip([
        ("AndroidManifest.xml", manifest, True),
        ("resources.arsc", arsc, False),
        ("classes.dex", dex, False),
        ("assets/ui.html", ui_html, True),
    ])
    signed_apk = sign_apk_v2_v3(entries_sec, cd_sec, eocd)
    out_apk.parent.mkdir(parents=True, exist_ok=True)
    out_apk.write_bytes(signed_apk)
    return time.monotonic() - t0, len(dex), len(signed_apk)


def main():
    t_total = time.monotonic()
    t_compile = compile_dex_in_podman()

    root_apk = DIST_DIR / "phone-bridge-root.apk"
    noroot_apk = DIST_DIR / "phone-bridge-noroot.apk"
    t_r, dex_r, sz_r = package_flavor("root", False, BUILD_DIR / "dex_root/classes.dex", root_apk)
    t_n, dex_n, sz_n = package_flavor("noroot", True, BUILD_DIR / "dex_noroot/classes.dex", noroot_apk)

    print(f"PODMAN_JAVAC_D8_TIME : {t_compile:.2f}s (both flavors)")
    print(f"ROOT_APK             : {root_apk} ({sz_r} bytes, classes.dex={dex_r} bytes, pkg+sign={t_r:.2f}s)")
    print(f"NOROOT_APK           : {noroot_apk} ({sz_n} bytes, classes.dex={dex_n} bytes, pkg+sign={t_n:.2f}s)")
    print(f"TOTAL_BUILD_TIME     : {time.monotonic() - t_total:.2f}s")


if __name__ == "__main__":
    main()
