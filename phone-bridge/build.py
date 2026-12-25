#!/usr/bin/env python3
"""
Zero-bloat dual-flavor APK builder for 棱镜 / Prism (io.local.phonebridge).
- Zero Android SDK / Zero Gradle / Zero host JDK / Zero aapt2 / Zero checked-in binary icons.
- Generates 4x supersampled antialiased Adaptive Icon PNGs programmatically from vector SVG
  using local rsvg-convert + ImageMagick Lanczos downsampling into gitignored build/res/.
- Compiles Java -> classes.dex via ephemeral podman (eclipse-temurin:21-jdk-alpine, tar-over-stdio)
  + shared standalone r8.jar (<repo>/.cache/r8.jar).
- Generates binary AndroidManifest.xml (AXML), binary <adaptive-icon> XMLs, full aapt2-compliant
  resources.arsc (mipmap xxxhdpi + anydpi-v26), 4-byte-aligned ZIP, and APK Signature Scheme
  v2 + v3 (APK Sig Block 42) in pure Python + local openssl.
- Outputs:
    phone-bridge/dist/phone-bridge-root.apk   (ONLY POST_NOTIFICATIONS — ZERO INTERNET / ZERO SYSTEM_ALERT_WINDOW!)
    phone-bridge/dist/phone-bridge-noroot.apk (POST_NOTIFICATIONS + android.permission.INTERNET for 127.0.0.1 IPC)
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
APP_LABEL = "棱镜"
SHARE_LABEL = "存入棱镜"
ANDROID_NS = "http://schemas.android.com/apk/res/android"

# Framework style IDs (immutable AOSP public.xml)
THEME_TRANSLUCENT_NO_TITLE_BAR = 0x01030010
THEME_MATERIAL_NO_ACTION_BAR = 0x0103022E

# Package 0x7f mipmap resource IDs
RES_MIPMAP_IC_LAUNCHER = 0x7F010000
RES_MIPMAP_IC_LAUNCHER_ROUND = 0x7F010001
RES_MIPMAP_IC_LAUNCHER_BG = 0x7F010002
RES_MIPMAP_IC_LAUNCHER_FG = 0x7F010003

# Ordered attribute resource IDs matching RES_XML_RESOURCE_MAP_TYPE for AndroidManifest.xml
MANIFEST_ATTR_RES_IDS = [
    ("theme", 0x01010000),
    ("label", 0x01010001),
    ("icon", 0x01010002),
    ("name", 0x01010003),
    ("permission", 0x01010006),
    ("exported", 0x01010010),
    ("taskAffinity", 0x01010012),
    ("excludeFromRecents", 0x01010017),
    ("launchMode", 0x0101001D),
    ("configChanges", 0x0101001F),
    ("mimeType", 0x01010026),
    ("minSdkVersion", 0x0101020C),
    ("versionCode", 0x0101021B),
    ("versionName", 0x0101021C),
    ("noHistory", 0x0101022D),
    ("targetSdkVersion", 0x01010270),
    ("allowBackup", 0x01010280),
    ("allowEmbedded", 0x010103F5),
    ("documentLaunchMode", 0x01010445),
    ("usesCleartextTraffic", 0x010104EC),
    ("resizeableActivity", 0x010104F6),
    ("supportsPictureInPicture", 0x010104F7),
    ("roundIcon", 0x0101052C),
    ("compileSdkVersion", 0x01010572),
    ("compileSdkVersionCodename", 0x01010573),
]

ADAPTIVE_ICON_ATTR_RES_IDS = [
    ("drawable", 0x01010199),
]

TYPE_REFERENCE = 0x01
TYPE_STRING = 0x03
TYPE_INT_DEC = 0x10
TYPE_INT_HEX = 0x11
TYPE_INT_BOOLEAN = 0x12


# ---------------------------------------------------------------------------
# 1. Programmatic 4x Supersampled 棱镜 (Prism) Adaptive Icon Generator
# ---------------------------------------------------------------------------

PRISM_BG_SVG = """<svg xmlns="http://www.w3.org/2000/svg" width="432" height="432" viewBox="0 0 432 432">
  <defs>
    <radialGradient id="obsidianGlow" cx="50%" cy="48%" r="56%">
      <stop offset="0%" stop-color="#192540"/>
      <stop offset="52%" stop-color="#0E1526"/>
      <stop offset="100%" stop-color="#090D16"/>
    </radialGradient>
    <radialGradient id="cyanNebula" cx="72%" cy="38%" r="36%">
      <stop offset="0%" stop-color="#38BDF8" stop-opacity="0.16"/>
      <stop offset="100%" stop-color="#38BDF8" stop-opacity="0"/>
    </radialGradient>
    <radialGradient id="violetNebula" cx="70%" cy="64%" r="38%">
      <stop offset="0%" stop-color="#C084FC" stop-opacity="0.15"/>
      <stop offset="100%" stop-color="#C084FC" stop-opacity="0"/>
    </radialGradient>
    <radialGradient id="leftGlow" cx="26%" cy="54%" r="30%">
      <stop offset="0%" stop-color="#E2E8F0" stop-opacity="0.09"/>
      <stop offset="100%" stop-color="#E2E8F0" stop-opacity="0"/>
    </radialGradient>
  </defs>
  <rect width="432" height="432" fill="url(#obsidianGlow)"/>
  <rect width="432" height="432" fill="url(#cyanNebula)"/>
  <rect width="432" height="432" fill="url(#violetNebula)"/>
  <rect width="432" height="432" fill="url(#leftGlow)"/>
</svg>
"""

# Foreground layer strictly inside Adaptive Icon 66% safe zone (circle r=132 around 216,216)
PRISM_FG_SVG = """<svg xmlns="http://www.w3.org/2000/svg" width="432" height="432" viewBox="0 0 432 432">
  <defs>
    <filter id="beamBloom" x="-30%" y="-30%" width="160%" height="160%">
      <feGaussianBlur stdDeviation="5.5"/>
    </filter>
    <filter id="softGlow" x="-40%" y="-40%" width="180%" height="180%">
      <feGaussianBlur stdDeviation="10"/>
    </filter>
    <linearGradient id="inBeamGrad" x1="94" y1="240" x2="178" y2="212" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#FFFFFF" stop-opacity="0"/>
      <stop offset="28%" stop-color="#E0F2FE" stop-opacity="0.88"/>
      <stop offset="100%" stop-color="#FFFFFF" stop-opacity="1"/>
    </linearGradient>
    <linearGradient id="rayCyan" x1="242" y1="196" x2="340" y2="176" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#7DD3FC" stop-opacity="0.96"/>
      <stop offset="68%" stop-color="#38BDF8" stop-opacity="0.72"/>
      <stop offset="100%" stop-color="#38BDF8" stop-opacity="0"/>
    </linearGradient>
    <linearGradient id="rayIndigo" x1="248" y1="210" x2="344" y2="214" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#A5B4FC" stop-opacity="0.96"/>
      <stop offset="68%" stop-color="#818CF8" stop-opacity="0.76"/>
      <stop offset="100%" stop-color="#818CF8" stop-opacity="0"/>
    </linearGradient>
    <linearGradient id="rayViolet" x1="254" y1="224" x2="338" y2="254" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#E879F9" stop-opacity="0.92"/>
      <stop offset="66%" stop-color="#C084FC" stop-opacity="0.72"/>
      <stop offset="100%" stop-color="#C084FC" stop-opacity="0"/>
    </linearGradient>
    <linearGradient id="innerDispersion" x1="176" y1="212" x2="258" y2="212" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#FFFFFF" stop-opacity="0.58"/>
      <stop offset="55%" stop-color="#7DD3FC" stop-opacity="0.34"/>
      <stop offset="100%" stop-color="#A78BFA" stop-opacity="0.46"/>
    </linearGradient>
    <linearGradient id="glassBody" x1="158" y1="138" x2="278" y2="274" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#1E293B" stop-opacity="0.82"/>
      <stop offset="55%" stop-color="#0F172A" stop-opacity="0.88"/>
      <stop offset="100%" stop-color="#0B1120" stop-opacity="0.94"/>
    </linearGradient>
    <linearGradient id="leftFacet" x1="212" y1="130" x2="178" y2="264" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#FFFFFF" stop-opacity="0.30"/>
      <stop offset="55%" stop-color="#7DD3FC" stop-opacity="0.08"/>
      <stop offset="100%" stop-color="#FFFFFF" stop-opacity="0"/>
    </linearGradient>
    <linearGradient id="rightFacet" x1="212" y1="130" x2="274" y2="266" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#38BDF8" stop-opacity="0.16"/>
      <stop offset="100%" stop-color="#C084FC" stop-opacity="0.10"/>
    </linearGradient>
    <linearGradient id="prismRim" x1="142" y1="132" x2="286" y2="272" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#F8FAFC" stop-opacity="0.96"/>
      <stop offset="48%" stop-color="#38BDF8" stop-opacity="0.92"/>
      <stop offset="100%" stop-color="#C084FC" stop-opacity="0.92"/>
    </linearGradient>
  </defs>

  <!-- Soft outer spectral bloom behind outgoing rays -->
  <g filter="url(#softGlow)" opacity="0.65">
    <polygon points="242,196 336,166 340,210 250,214" fill="#38BDF8"/>
    <polygon points="248,210 342,202 340,236 254,226" fill="#818CF8"/>
    <polygon points="252,222 338,236 330,268 258,234" fill="#C084FC"/>
  </g>

  <!-- Incoming white light beam (bloom + crisp core) -->
  <line x1="94" y1="241" x2="178" y2="213" stroke="#E0F2FE" stroke-width="11" stroke-linecap="round" filter="url(#beamBloom)" opacity="0.72"/>
  <line x1="96" y1="240" x2="177" y2="213" stroke="url(#inBeamGrad)" stroke-width="5.2" stroke-linecap="round"/>

  <!-- Outgoing refracted spectrum fan (cyan -> indigo -> violet) -->
  <polygon points="242,197 338,169 341,191 247,208" fill="url(#rayCyan)"/>
  <polygon points="247,208 342,195 342,223 253,221" fill="url(#rayIndigo)"/>
  <polygon points="253,221 340,229 332,260 259,233" fill="url(#rayViolet)"/>

  <!-- Sleek dark-glass crystal prism (apex 212,130; BL 140,266; BR 284,266) -->
  <polygon points="212,130 140,266 284,266" fill="url(#glassBody)"/>

  <!-- Internal refracted light dispersion beam inside crystal -->
  <polygon points="175,210 244,197 259,233 177,216" fill="url(#innerDispersion)"/>

  <!-- 3D crystalline glass facets -->
  <polygon points="212,132 143,264 212,248" fill="url(#leftFacet)"/>
  <polygon points="212,132 281,264 212,248" fill="url(#rightFacet)"/>
  <line x1="212" y1="133" x2="212" y2="248" stroke="#FFFFFF" stroke-opacity="0.18" stroke-width="1.4"/>
  <line x1="143" y1="264" x2="212" y2="248" stroke="#38BDF8" stroke-opacity="0.22" stroke-width="1.2"/>
  <line x1="281" y1="264" x2="212" y2="248" stroke="#C084FC" stroke-opacity="0.22" stroke-width="1.2"/>

  <!-- Crisp glass rim & entry/exit specular glints -->
  <polygon points="212,130 140,266 284,266" fill="none" stroke="url(#prismRim)" stroke-width="4.2" stroke-linejoin="round"/>
  <circle cx="176" cy="213" r="4.5" fill="#FFFFFF" filter="url(#beamBloom)" opacity="0.9"/>
  <circle cx="176" cy="213" r="2.4" fill="#FFFFFF"/>
  <circle cx="212" cy="130" r="3.2" fill="#FFFFFF" opacity="0.92"/>
</svg>
"""


def _render_svg_supersampled(svg_text: str, target_px: int, out_png: Path):
    """Render SVG at 4x resolution via rsvg-convert and downsample via ImageMagick Lanczos."""
    hi = target_px * 4
    tmp_hi = out_png.with_suffix(".4x.png")
    subprocess.run(
        ["rsvg-convert", "-w", str(hi), "-h", str(hi), "-o", str(tmp_hi)],
        input=svg_text.encode("utf-8"),
        check=True,
    )
    subprocess.run(
        ["magick", str(tmp_hi), "-filter", "Lanczos", "-resize", f"{target_px}x{target_px}", "-strip", str(out_png)],
        check=True,
    )
    tmp_hi.unlink(missing_ok=True)


def generate_prism_icons(res_dir: Path) -> dict[str, bytes]:
    """Generate all 4 xxxhdpi PNGs into gitignored build/res/ and return {apk_path: png_bytes}."""
    xxxhdpi = res_dir / "mipmap-xxxhdpi-v4"
    xxxhdpi.mkdir(parents=True, exist_ok=True)

    bg_png = xxxhdpi / "ic_launcher_background.png"
    fg_png = xxxhdpi / "ic_launcher_foreground.png"
    sq_png = xxxhdpi / "ic_launcher.png"
    rd_png = xxxhdpi / "ic_launcher_round.png"

    _render_svg_supersampled(PRISM_BG_SVG, 432, bg_png)
    _render_svg_supersampled(PRISM_FG_SVG, 432, fg_png)

    # Composite legacy 192x192 icons cropped to Android's 72/108 adaptive viewport (288x288 center of 432x432)
    comp_hi = xxxhdpi / "_comp_288.png"
    subprocess.run(
        [
            "magick", str(bg_png), str(fg_png), "-composite",
            "-gravity", "center", "-crop", "288x288+0+0", "+repage",
            str(comp_hi),
        ],
        check=True,
    )

    # Rounded-square legacy launcher icon (192x192, corner radius 42px)
    subprocess.run(
        [
            "magick", str(comp_hi), "-filter", "Lanczos", "-resize", "192x192",
            "(", "+clone", "-alpha", "extract",
            "-draw", "fill black polygon 0,0 0,42 42,0 fill white circle 42,42 42,0",
            "(", "+clone", "-flip", ")", "-compose", "Multiply", "-composite",
            "(", "+clone", "-flop", ")", "-compose", "Multiply", "-composite",
            ")", "-alpha", "off", "-compose", "CopyOpacity", "-composite",
            "-strip", str(sq_png),
        ],
        check=True,
    )

    # Circular legacy round launcher icon (192x192)
    subprocess.run(
        [
            "magick", str(comp_hi), "-filter", "Lanczos", "-resize", "192x192",
            "(", "+clone", "-alpha", "extract", "-threshold", "100%",
            "-fill", "white", "-draw", "circle 96,96 96,2",
            ")", "-alpha", "off", "-compose", "CopyOpacity", "-composite",
            "-strip", str(rd_png),
        ],
        check=True,
    )
    comp_hi.unlink(missing_ok=True)

    return {
        "res/mipmap-xxxhdpi-v4/ic_launcher.png": sq_png.read_bytes(),
        "res/mipmap-xxxhdpi-v4/ic_launcher_round.png": rd_png.read_bytes(),
        "res/mipmap-xxxhdpi-v4/ic_launcher_background.png": bg_png.read_bytes(),
        "res/mipmap-xxxhdpi-v4/ic_launcher_foreground.png": fg_png.read_bytes(),
    }


# ---------------------------------------------------------------------------
# 2. Binary XML (AXML) Encoder (AndroidManifest.xml + <adaptive-icon> XML)
# ---------------------------------------------------------------------------

def encode_string_pool_utf16(strings: list[str]) -> bytes:
    """Encode an AOSP ResStringPool chunk in UTF-16LE."""
    if not strings:
        return struct.pack("<HHIIIIII", 0x0001, 28, 28, 0, 0, 0x0100, 0, 0)
    offsets = []
    str_blob = bytearray()
    for s in strings:
        offsets.append(len(str_blob))
        u16 = s.encode("utf-16le")
        str_blob += struct.pack("<H", len(u16) // 2) + u16 + b"\x00\x00"
    while len(str_blob) % 4 != 0:
        str_blob += b"\x00"
    hdr_size = 28
    offsets_bytes = struct.pack(f"<{len(offsets)}I", *offsets)
    strings_start = hdr_size + len(offsets_bytes)
    sp_total = strings_start + len(str_blob)
    return struct.pack(
        "<HHIIIIII",
        0x0001, hdr_size, sp_total,
        len(strings), 0, 0, strings_start, 0,
    ) + offsets_bytes + bytes(str_blob)


class AxmlBuilder:
    def __init__(self, attr_res_ids: list[tuple[str, int]]):
        self.attr_res_ids = list(attr_res_ids)
        self.attr_id_map = dict(self.attr_res_ids)
        self.strings = [name for name, _ in self.attr_res_ids]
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
            res_sort = self.attr_id_map.get(name, 0x7FFFFFFF) if ns else 0xFFFFFFFF
            if vtype == TYPE_STRING:
                sidx = self.intern(val)
                raw_val = sidx
                data = sidx
            elif vtype in (TYPE_INT_DEC, TYPE_INT_HEX, TYPE_REFERENCE):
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
        string_pool = encode_string_pool_utf16(self.strings)
        res_ids = struct.pack(f"<{len(self.attr_res_ids)}I", *[rid for _, rid in self.attr_res_ids])
        res_map = struct.pack("<HHI", 0x0180, 8, 8 + len(res_ids)) + res_ids
        body = string_pool + res_map + b"".join(self.chunks)
        return struct.pack("<HHI", 0x0003, 8, 8 + len(body)) + body


def build_adaptive_icon_xml() -> bytes:
    ax = AxmlBuilder(ADAPTIVE_ICON_ATTR_RES_IDS)
    ax.start_ns("android", ANDROID_NS)
    ax.start_tag("adaptive-icon", [])
    ax.start_tag("background", [(ANDROID_NS, "drawable", TYPE_REFERENCE, RES_MIPMAP_IC_LAUNCHER_BG)])
    ax.end_tag("background")
    ax.start_tag("foreground", [(ANDROID_NS, "drawable", TYPE_REFERENCE, RES_MIPMAP_IC_LAUNCHER_FG)])
    ax.end_tag("foreground")
    ax.end_tag("adaptive-icon")
    ax.end_ns("android", ANDROID_NS)
    return ax.build()


def build_manifest(include_internet: bool) -> bytes:
    ax = AxmlBuilder(MANIFEST_ATTR_RES_IDS)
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

    # Native Bubbles require POST_NOTIFICATIONS on Android 13+; zero SYSTEM_ALERT_WINDOW, zero INTERNET on root
    ax.start_tag("uses-permission", [
        (ANDROID_NS, "name", TYPE_STRING, "android.permission.POST_NOTIFICATIONS"),
    ])
    ax.end_tag("uses-permission")

    if include_internet:
        ax.start_tag("uses-permission", [
            (ANDROID_NS, "name", TYPE_STRING, "android.permission.INTERNET"),
        ])
        ax.end_tag("uses-permission")

    ax.start_tag("application", [
        (ANDROID_NS, "name", TYPE_STRING, ".BridgeApp"),
        (ANDROID_NS, "label", TYPE_STRING, APP_LABEL),
        (ANDROID_NS, "icon", TYPE_REFERENCE, RES_MIPMAP_IC_LAUNCHER),
        (ANDROID_NS, "roundIcon", TYPE_REFERENCE, RES_MIPMAP_IC_LAUNCHER_ROUND),
        (ANDROID_NS, "allowBackup", TYPE_INT_BOOLEAN, False),
        (ANDROID_NS, "usesCleartextTraffic", TYPE_INT_BOOLEAN, False),
    ])

    # 1. Offline WebView Control UI Activity (dark Material NoActionBar from frame 0)
    ax.start_tag("activity", [
        (ANDROID_NS, "name", TYPE_STRING, ".MainActivity"),
        (ANDROID_NS, "label", TYPE_STRING, APP_LABEL),
        (ANDROID_NS, "theme", TYPE_REFERENCE, THEME_MATERIAL_NO_ACTION_BAR),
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
        (ANDROID_NS, "label", TYPE_STRING, SHARE_LABEL),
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

    # 3. Native Bubble Floating Console Activity (allowEmbedded, resizeableActivity, documentLaunchMode=always)
    ax.start_tag("activity", [
        (ANDROID_NS, "name", TYPE_STRING, ".BubbleActivity"),
        (ANDROID_NS, "label", TYPE_STRING, APP_LABEL),
        (ANDROID_NS, "theme", TYPE_REFERENCE, THEME_MATERIAL_NO_ACTION_BAR),
        (ANDROID_NS, "allowEmbedded", TYPE_INT_BOOLEAN, True),
        (ANDROID_NS, "resizeableActivity", TYPE_INT_BOOLEAN, True),
        (ANDROID_NS, "documentLaunchMode", TYPE_INT_DEC, 2),  # always
        (ANDROID_NS, "configChanges", TYPE_INT_HEX, 0x0D80),  # orientation|screenLayout|screenSize|smallestScreenSize
        (ANDROID_NS, "exported", TYPE_INT_BOOLEAN, False),
    ])
    ax.end_tag("activity")

    # 4. Sibling Picture-in-Picture Preview Activity (singleTask, dedicated .pip affinity, 9:19 portrait PiP)
    ax.start_tag("activity", [
        (ANDROID_NS, "name", TYPE_STRING, ".PipPreviewActivity"),
        (ANDROID_NS, "label", TYPE_STRING, APP_LABEL),
        (ANDROID_NS, "theme", TYPE_REFERENCE, THEME_MATERIAL_NO_ACTION_BAR),
        (ANDROID_NS, "supportsPictureInPicture", TYPE_INT_BOOLEAN, True),
        (ANDROID_NS, "resizeableActivity", TYPE_INT_BOOLEAN, True),
        (ANDROID_NS, "launchMode", TYPE_INT_DEC, 2),  # singleTask
        (ANDROID_NS, "taskAffinity", TYPE_STRING, PKG_NAME + ".pip"),
        (ANDROID_NS, "excludeFromRecents", TYPE_INT_BOOLEAN, True),
        (ANDROID_NS, "configChanges", TYPE_INT_HEX, 0x0D80),
        (ANDROID_NS, "exported", TYPE_INT_BOOLEAN, False),
    ])
    ax.end_tag("activity")

    # 5. Non-exported BroadcastReceiver for native PiP RemoteAction buttons
    ax.start_tag("receiver", [
        (ANDROID_NS, "name", TYPE_STRING, ".PipActionReceiver"),
        (ANDROID_NS, "exported", TYPE_INT_BOOLEAN, False),
    ])
    ax.end_tag("receiver")

    # 6. Silent Capture NotificationListenerService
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
# 3. Full aapt2-Compliant resources.arsc (mipmap xxxhdpi + anydpi-v26)
# ---------------------------------------------------------------------------

def _build_res_table_config(density: int, sdk_version: int) -> bytes:
    """Build 64-byte AOSP ResTable_config (verified byte-for-byte against aapt2)."""
    cfg = bytearray(64)
    struct.pack_into("<I", cfg, 0, 64)
    struct.pack_into("<H", cfg, 14, density)
    struct.pack_into("<H", cfg, 24, sdk_version)
    return bytes(cfg)


def _build_res_table_type(type_id: int, density: int, sdk_version: int, entries: list) -> bytes:
    """
    entries: list of (key_idx, global_str_idx) or None for NO_ENTRY.
    Header = 20B + 64B ResTable_config = 84B.
    """
    cfg = _build_res_table_config(density, sdk_version)
    hdr_size = 20 + len(cfg)  # 84
    ecnt = len(entries)
    entries_start = hdr_size + ecnt * 4

    offsets = []
    entry_blob = bytearray()
    for item in entries:
        if item is None:
            offsets.append(0xFFFFFFFF)
        else:
            key_idx, gstr_idx = item
            offsets.append(len(entry_blob))
            # ResTable_entry (8B: size=8, flags=0, key=key_idx) + Res_value (8B: size=8, res0=0, type=STRING, data=gstr_idx)
            entry_blob += struct.pack("<HHIHBBI", 8, 0, key_idx, 8, 0, TYPE_STRING, gstr_idx)

    total_size = entries_start + len(entry_blob)
    header = struct.pack("<HHIBBHII", 0x0201, hdr_size, total_size, type_id, 0, 0, ecnt, entries_start) + cfg
    offsets_bytes = struct.pack(f"<{ecnt}I", *offsets)
    return header + offsets_bytes + bytes(entry_blob)


def build_prism_arsc() -> bytes:
    global_strings = [
        "res/mipmap-xxxhdpi-v4/ic_launcher.png",
        "res/mipmap-xxxhdpi-v4/ic_launcher_round.png",
        "res/mipmap-xxxhdpi-v4/ic_launcher_background.png",
        "res/mipmap-xxxhdpi-v4/ic_launcher_foreground.png",
        "res/mipmap-anydpi-v26/ic_launcher.xml",
        "res/mipmap-anydpi-v26/ic_launcher_round.xml",
    ]
    global_sp = encode_string_pool_utf16(global_strings)

    type_sp = encode_string_pool_utf16(["mipmap"])
    key_sp = encode_string_pool_utf16([
        "ic_launcher",
        "ic_launcher_round",
        "ic_launcher_background",
        "ic_launcher_foreground",
    ])

    # RES_TABLE_TYPE_SPEC_TYPE (0x0202): tid=1, ecnt=4
    # Flags: CONFIG_DENSITY (0x100) | CONFIG_VERSION (0x400) = 0x500 for adaptive-icon entries
    spec_flags = struct.pack("<4I", 0x0500, 0x0500, 0x0100, 0x0100)
    type_spec = struct.pack("<HHIBBHI", 0x0202, 16, 16 + len(spec_flags), 1, 0, 0, 4) + spec_flags

    # Config 1: xxxhdpi (density=640, sdk=0) -> PNGs for all 4 mipmaps
    type_xxxhdpi = _build_res_table_type(
        type_id=1,
        density=640,
        sdk_version=0,
        entries=[(0, 0), (1, 1), (2, 2), (3, 3)],
    )

    # Config 2: anydpi-v26 (density=0xfffe, sdk=26) -> <adaptive-icon> XMLs for ic_launcher & ic_launcher_round
    type_anydpi_v26 = _build_res_table_type(
        type_id=1,
        density=0xFFFE,
        sdk_version=26,
        entries=[(0, 4), (1, 5), None, None],
    )

    pkg_name_u16 = PKG_NAME.encode("utf-16le").ljust(256, b"\x00")[:256]
    pkg_hdr_size = 288
    type_strings_off = pkg_hdr_size
    key_strings_off = pkg_hdr_size + len(type_sp)
    pkg_body = type_sp + key_sp + type_spec + type_xxxhdpi + type_anydpi_v26
    pkg_total = pkg_hdr_size + len(pkg_body)

    pkg_chunk = (
        struct.pack("<HHI", 0x0200, pkg_hdr_size, pkg_total)
        + struct.pack("<I", 0x7F)
        + pkg_name_u16
        + struct.pack("<IIIII", type_strings_off, 1, key_strings_off, 4, 0)
        + pkg_body
    )

    table_body = global_sp + pkg_chunk
    return struct.pack("<HHII", 0x0002, 12, 12 + len(table_body), 1) + table_body


# ---------------------------------------------------------------------------
# 4. 4-Byte-Aligned ZIP + APK Signature Scheme v2/v3 Signer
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

    v2_digests = lp(lp(struct.pack("<I", alg_id) + lp(digest)))
    v2_certs = lp(lp(cert_der))
    v2_attrs = lp(lp(struct.pack("<II", 0xBEEFF00D, 3)))
    v2_signed_data = v2_digests + v2_certs + v2_attrs
    v2_sig = rsa_sha256_sign(key_pem, v2_signed_data)
    v2_sigs = lp(lp(struct.pack("<I", alg_id) + lp(v2_sig)))
    v2_signer = lp(v2_signed_data) + v2_sigs + lp(pub_der)
    v2_val = lp(lp(v2_signer))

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
# 5. Ephemeral Podman javac + D8 Compilation (tar-over-stdio, zero bind mounts)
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
        "res",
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
javac -encoding UTF-8 --release 11 -d build/cls_stubs $(find stubs -name '*.java') >&2

# 2. Compile root flavor -> classes.dex
javac -encoding UTF-8 --release 11 -cp build/cls_stubs -d build/cls_root \
  $(find src -name '*.java') \
  build/gen_root/io/local/phonebridge/BuildFlavor.java >&2
java -cp r8.jar com.android.tools.r8.D8 --release --min-api 31 \
  --output build/dex_root $(find build/cls_root -name '*.class') >&2

# 3. Compile noroot flavor -> classes.dex
javac -encoding UTF-8 --release 11 -cp build/cls_stubs -d build/cls_noroot \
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


def package_flavor(include_internet: bool, dex_path: Path, icon_pngs: dict[str, bytes],
                   adaptive_xml: bytes, arsc: bytes, out_apk: Path) -> tuple[float, int, int]:
    t0 = time.monotonic()
    manifest = build_manifest(include_internet=include_internet)
    dex = dex_path.read_bytes()
    ui_html = (ASSETS_DIR / "ui.html").read_bytes()

    entries = [
        ("AndroidManifest.xml", manifest, True),
        ("resources.arsc", arsc, False),
        ("classes.dex", dex, False),
        ("assets/ui.html", ui_html, True),
        ("res/mipmap-anydpi-v26/ic_launcher.xml", adaptive_xml, True),
        ("res/mipmap-anydpi-v26/ic_launcher_round.xml", adaptive_xml, True),
    ]
    for path_in_apk, png_bytes in icon_pngs.items():
        entries.append((path_in_apk, png_bytes, False))

    entries_sec, cd_sec, eocd = build_aligned_zip(entries)
    signed_apk = sign_apk_v2_v3(entries_sec, cd_sec, eocd)
    out_apk.parent.mkdir(parents=True, exist_ok=True)
    out_apk.write_bytes(signed_apk)
    return time.monotonic() - t0, len(dex), len(signed_apk)


def main():
    t_total = time.monotonic()
    t_compile = compile_dex_in_podman()

    t_icon0 = time.monotonic()
    icon_pngs = generate_prism_icons(BUILD_DIR / "res")
    adaptive_xml = build_adaptive_icon_xml()
    arsc = build_prism_arsc()
    t_icons = time.monotonic() - t_icon0

    root_apk = DIST_DIR / "phone-bridge-root.apk"
    noroot_apk = DIST_DIR / "phone-bridge-noroot.apk"
    t_r, dex_r, sz_r = package_flavor(False, BUILD_DIR / "dex_root/classes.dex", icon_pngs, adaptive_xml, arsc, root_apk)
    t_n, dex_n, sz_n = package_flavor(True, BUILD_DIR / "dex_noroot/classes.dex", icon_pngs, adaptive_xml, arsc, noroot_apk)

    print(f"PODMAN_JAVAC_D8_TIME : {t_compile:.2f}s (both flavors)")
    print(f"ICON_4X_GEN_TIME     : {t_icons:.2f}s (4 PNGs={sum(len(v) for v in icon_pngs.values())}B, arsc={len(arsc)}B, adaptive_xml={len(adaptive_xml)}B)")
    print(f"ROOT_APK             : {root_apk} ({sz_r} bytes, classes.dex={dex_r} bytes, pkg+sign={t_r:.2f}s)")
    print(f"NOROOT_APK           : {noroot_apk} ({sz_n} bytes, classes.dex={dex_n} bytes, pkg+sign={t_n:.2f}s)")
    print(f"TOTAL_BUILD_TIME     : {time.monotonic() - t_total:.2f}s")


if __name__ == "__main__":
    main()
