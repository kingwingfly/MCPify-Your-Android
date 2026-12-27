#!/usr/bin/env python3
"""
Build Prism and the independent phone-mcpd Android capture adapter (root and noroot).
- Zero Android SDK / Zero Gradle / Zero host JDK / Zero aapt2 / Zero checked-in binary icons.
- Generates 4x supersampled antialiased Adaptive Icon PNGs programmatically from vector SVG
  using local rsvg-convert + ImageMagick Lanczos downsampling into gitignored build/res/.
- Compiles Java -> classes.dex via ephemeral podman (eclipse-temurin:21-jdk-alpine, tar-over-stdio)
  + shared standalone r8.jar (<repo>/.cache/r8.jar).
- Generates binary AndroidManifest.xml (AXML), binary <adaptive-icon> XMLs, full aapt2-compliant
  resources.arsc (mipmap xxxhdpi + anydpi-v26), 4-byte-aligned ZIP, and APK Signature Scheme
  v2 + v3 (APK Sig Block 42) in pure Python + local openssl.
- Outputs (all versionCode=1, versionName="0.1.0"):
    phone-bridge/dist/phone-bridge-root.apk   (POST_NOTIFICATIONS for owner approvals only)
    phone-bridge/dist/phone-bridge-noroot.apk (INTERNET + moe.shizuku.manager.permission.API_V23 + ShizukuReceiverProvider)
"""
from __future__ import annotations

import hashlib
import io
import re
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
sys.path.insert(0, str(REPO_ROOT / "android-common"))
from apk_resources import app_name_id, build_arsc, encode_string_pool_utf16

SHARED_CACHE = REPO_ROOT / ".cache"
BUILD_DIR = BRIDGE_DIR / "build"
DIST_DIR = BRIDGE_DIR / "dist"
SRC_DIR = BRIDGE_DIR / "src"
SRC_ROOT_DIR = BRIDGE_DIR / "src_root"
SRC_NOROOT_DIR = BRIDGE_DIR / "src_noroot"
STUBS_DIR = BRIDGE_DIR / "stubs"
ASSETS_DIR = BRIDGE_DIR / "assets"

R8_JAR = SHARED_CACHE / "r8.jar"
PODMAN_IMAGE = "docker.io/library/eclipse-temurin:21-jdk-alpine"

PKG_NAME = "io.local.phonebridge"
CAPTURE_DIR = REPO_ROOT / "phone-capture"
CAPTURE_PKG = "io.local.phonecapture"
ANDROID_NS = "http://schemas.android.com/apk/res/android"

# Framework style IDs (immutable AOSP public.xml)
THEME_TRANSLUCENT_NO_TITLE_BAR = 0x01030010
THEME_MATERIAL_LIGHT_NO_ACTION_BAR = 0x01030241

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
    ("multiprocess", 0x01010013),
    ("excludeFromRecents", 0x01010017),
    ("authorities", 0x01010018),
    ("launchMode", 0x0101001D),
    ("configChanges", 0x0101001F),
    ("mimeType", 0x01010026),
    ("scheme", 0x01010027),
    ("host", 0x01010028),
    ("minSdkVersion", 0x0101020C),
    ("versionCode", 0x0101021B),
    ("versionName", 0x0101021C),
    ("noHistory", 0x0101022D),
    ("targetSdkVersion", 0x01010270),
    ("allowBackup", 0x01010280),
    ("usesCleartextTraffic", 0x010104EC),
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
    <linearGradient id="sunnySky" x1="12%" y1="4%" x2="90%" y2="96%">
      <stop offset="0%" stop-color="#60B9FF"/>
      <stop offset="48%" stop-color="#BBE6FF"/>
      <stop offset="82%" stop-color="#EBF7FF"/>
      <stop offset="100%" stop-color="#FFF2D2"/>
    </linearGradient>
    <radialGradient id="morningSun" cx="80%" cy="20%" r="48%">
      <stop offset="0%" stop-color="#FFFDF0" stop-opacity="0.96"/>
      <stop offset="42%" stop-color="#FDE68A" stop-opacity="0.52"/>
      <stop offset="100%" stop-color="#FDE68A" stop-opacity="0"/>
    </radialGradient>
    <radialGradient id="softMeadowMist" cx="30%" cy="88%" r="52%">
      <stop offset="0%" stop-color="#A7F3D0" stop-opacity="0.34"/>
      <stop offset="100%" stop-color="#A7F3D0" stop-opacity="0"/>
    </radialGradient>
    <radialGradient id="rainbowHalo" cx="68%" cy="54%" r="38%">
      <stop offset="0%" stop-color="#FFFFFF" stop-opacity="0.55"/>
      <stop offset="100%" stop-color="#FFFFFF" stop-opacity="0"/>
    </radialGradient>
  </defs>
  <rect width="432" height="432" fill="url(#sunnySky)"/>
  <rect width="432" height="432" fill="url(#morningSun)"/>
  <rect width="432" height="432" fill="url(#softMeadowMist)"/>
  <rect width="432" height="432" fill="url(#rainbowHalo)"/>
  <!-- Soft pastel daylight clouds tucked cleanly behind the icon foreground -->
  <g fill="#FFFFFF" opacity="0.52">
    <circle cx="96" cy="112" r="36"/>
    <circle cx="132" cy="106" r="28"/>
    <circle cx="72" cy="120" r="24"/>
    <circle cx="342" cy="316" r="42"/>
    <circle cx="304" cy="326" r="30"/>
  </g>
</svg>
"""

# Foreground layer strictly inside Adaptive Icon 66% safe zone (circle r=132 around 216,216)
PRISM_FG_SVG = """<svg xmlns="http://www.w3.org/2000/svg" width="432" height="432" viewBox="0 0 432 432">
  <defs>
    <filter id="beamBloom" x="-30%" y="-30%" width="160%" height="160%">
      <feGaussianBlur stdDeviation="4.5"/>
    </filter>
    <filter id="softShadow" x="-30%" y="-30%" width="160%" height="160%">
      <feGaussianBlur stdDeviation="8"/>
    </filter>
    <linearGradient id="inSunbeam" x1="94" y1="238" x2="176" y2="210" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#FFFFFF" stop-opacity="0"/>
      <stop offset="28%" stop-color="#FFFBEB" stop-opacity="0.92"/>
      <stop offset="100%" stop-color="#FFFFFF" stop-opacity="1"/>
    </linearGradient>
    <linearGradient id="rayRed" x1="240" y1="190" x2="334" y2="152" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#EA4335" stop-opacity="0.95"/>
      <stop offset="72%" stop-color="#EA4335" stop-opacity="0.72"/>
      <stop offset="100%" stop-color="#EA4335" stop-opacity="0"/>
    </linearGradient>
    <linearGradient id="rayYellow" x1="244" y1="199" x2="338" y2="180" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#FBBC04" stop-opacity="0.96"/>
      <stop offset="72%" stop-color="#FBBC04" stop-opacity="0.76"/>
      <stop offset="100%" stop-color="#FBBC04" stop-opacity="0"/>
    </linearGradient>
    <linearGradient id="rayGreen" x1="248" y1="209" x2="340" y2="208" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#34A853" stop-opacity="0.94"/>
      <stop offset="72%" stop-color="#34A853" stop-opacity="0.74"/>
      <stop offset="100%" stop-color="#34A853" stop-opacity="0"/>
    </linearGradient>
    <linearGradient id="rayBlue" x1="252" y1="219" x2="338" y2="236" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#4285F4" stop-opacity="0.95"/>
      <stop offset="72%" stop-color="#4285F4" stop-opacity="0.74"/>
      <stop offset="100%" stop-color="#4285F4" stop-opacity="0"/>
    </linearGradient>
    <linearGradient id="rayViolet" x1="256" y1="229" x2="330" y2="262" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#A855F7" stop-opacity="0.94"/>
      <stop offset="70%" stop-color="#A855F7" stop-opacity="0.72"/>
      <stop offset="100%" stop-color="#A855F7" stop-opacity="0"/>
    </linearGradient>
    <linearGradient id="crystalBody" x1="154" y1="130" x2="280" y2="274" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#FFFFFF" stop-opacity="0.92"/>
      <stop offset="48%" stop-color="#E0F2FE" stop-opacity="0.76"/>
      <stop offset="100%" stop-color="#BAE6FD" stop-opacity="0.82"/>
    </linearGradient>
    <linearGradient id="crystalLeft" x1="210" y1="128" x2="152" y2="266" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#FFFFFF" stop-opacity="0.96"/>
      <stop offset="60%" stop-color="#F0F9FF" stop-opacity="0.58"/>
      <stop offset="100%" stop-color="#E0F2FE" stop-opacity="0.32"/>
    </linearGradient>
    <linearGradient id="crystalRight" x1="210" y1="128" x2="276" y2="266" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#7DD3FC" stop-opacity="0.44"/>
      <stop offset="55%" stop-color="#60A5FA" stop-opacity="0.30"/>
      <stop offset="100%" stop-color="#A855F7" stop-opacity="0.22"/>
    </linearGradient>
    <linearGradient id="crystalInner" x1="172" y1="212" x2="256" y2="212" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#FFFFFF" stop-opacity="0.95"/>
      <stop offset="45%" stop-color="#FEF08A" stop-opacity="0.62"/>
      <stop offset="100%" stop-color="#93C5FD" stop-opacity="0.56"/>
    </linearGradient>
    <linearGradient id="crystalRim" x1="140" y1="128" x2="286" y2="272" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#FFFFFF" stop-opacity="1"/>
      <stop offset="52%" stop-color="#38BDF8" stop-opacity="0.92"/>
      <stop offset="100%" stop-color="#4285F4" stop-opacity="0.92"/>
    </linearGradient>
  </defs>

  <!-- Soft buoyant sky shadow beneath crystal prism -->
  <ellipse cx="212" cy="276" rx="68" ry="12" fill="#0284C7" opacity="0.18" filter="url(#softShadow)"/>

  <!-- Incoming morning sunlight beam -->
  <line x1="94" y1="238" x2="176" y2="211" stroke="#FEF9C3" stroke-width="13" stroke-linecap="round" filter="url(#beamBloom)" opacity="0.82"/>
  <line x1="96" y1="238" x2="175" y2="211" stroke="url(#inSunbeam)" stroke-width="6" stroke-linecap="round"/>

  <!-- Outgoing 5-band Google-inspired luminous rainbow fan (strictly within safe circle) -->
  <polygon points="240,191 334,151 337,171 244,199" fill="url(#rayRed)"/>
  <polygon points="244,199 337,171 339,195 248,208" fill="url(#rayYellow)"/>
  <polygon points="248,208 339,195 339,219 252,217" fill="url(#rayGreen)"/>
  <polygon points="252,217 339,219 336,243 256,226" fill="url(#rayBlue)"/>
  <polygon points="256,226 336,243 328,266 260,235" fill="url(#rayViolet)"/>

  <!-- Luminous Sunny Sky Crystal Prism (apex 210,126; BL 138,266; BR 282,266) -->
  <polygon points="210,126 138,266 282,266" fill="url(#crystalBody)"/>

  <!-- Internal golden-white refraction band -->
  <polygon points="172,209 242,191 260,235 174,215" fill="url(#crystalInner)"/>

  <!-- Bright 3D crystalline facets -->
  <polygon points="210,128 141,264 210,245" fill="url(#crystalLeft)"/>
  <polygon points="210,128 279,264 210,245" fill="url(#crystalRight)"/>
  <line x1="210" y1="129" x2="210" y2="245" stroke="#FFFFFF" stroke-opacity="0.72" stroke-width="2"/>
  <line x1="141" y1="264" x2="210" y2="245" stroke="#FFFFFF" stroke-opacity="0.58" stroke-width="1.6"/>
  <line x1="279" y1="264" x2="210" y2="245" stroke="#38BDF8" stroke-opacity="0.45" stroke-width="1.6"/>

  <!-- Crisp sunlit crystal rim & starlight glints -->
  <polygon points="210,126 138,266 282,266" fill="none" stroke="url(#crystalRim)" stroke-width="4.5" stroke-linejoin="round"/>
  <circle cx="174" cy="211" r="6" fill="#FFFFFF" filter="url(#beamBloom)" opacity="0.95"/>
  <circle cx="174" cy="211" r="3" fill="#FFFFFF"/>
  <circle cx="210" cy="126" r="4" fill="#FFFFFF" opacity="0.98"/>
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


def build_capture_manifest(include_internet: bool) -> bytes:
    ax = AxmlBuilder(MANIFEST_ATTR_RES_IDS)
    ax.start_ns("android", ANDROID_NS)
    ax.start_tag("manifest", [
        (None, "package", TYPE_STRING, CAPTURE_PKG),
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
        (ANDROID_NS, "name", TYPE_STRING, ".CaptureApp"),
        (ANDROID_NS, "label", TYPE_REFERENCE, app_name_id(CAPTURE_PKG)),
        (ANDROID_NS, "allowBackup", TYPE_INT_BOOLEAN, False),
        (ANDROID_NS, "usesCleartextTraffic", TYPE_INT_BOOLEAN, False),
    ])

    # 2. Translucent Share Intent Receiver Activity
    ax.start_tag("activity", [
        (ANDROID_NS, "name", TYPE_STRING, ".ShareReceiverActivity"),
        (ANDROID_NS, "label", TYPE_REFERENCE, app_name_id(CAPTURE_PKG)),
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

    # The OS alone binds this service.
    ax.start_tag("service", [
        (ANDROID_NS, "name", TYPE_STRING, ".CaptureService"),
        (ANDROID_NS, "label", TYPE_REFERENCE, app_name_id(CAPTURE_PKG)),
        (ANDROID_NS, "exported", TYPE_INT_BOOLEAN, False),
        (ANDROID_NS, "permission", TYPE_STRING, "android.permission.BIND_NOTIFICATION_LISTENER_SERVICE"),
    ])
    ax.start_tag("intent-filter", [])
    ax.start_tag("action", [(ANDROID_NS, "name", TYPE_STRING, "android.service.notification.NotificationListenerService")])
    ax.end_tag("action")
    ax.end_tag("intent-filter")
    ax.end_tag("service")

    if include_internet:
        ax.start_tag("provider", [
            (ANDROID_NS, "name", TYPE_STRING, ".CapturePairProvider"),
            (ANDROID_NS, "authorities", TYPE_STRING, CAPTURE_PKG + ".pair"),
            (ANDROID_NS, "exported", TYPE_INT_BOOLEAN, True),
            (ANDROID_NS, "multiprocess", TYPE_INT_BOOLEAN, False),
            (ANDROID_NS, "permission", TYPE_STRING, "android.permission.INTERACT_ACROSS_USERS_FULL"),
        ])
        ax.end_tag("provider")

    ax.end_tag("application")
    ax.end_tag("manifest")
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

    if not include_internet:
        ax.start_tag("uses-permission", [
            (ANDROID_NS, "name", TYPE_STRING, "android.permission.POST_NOTIFICATIONS"),
        ])
        ax.end_tag("uses-permission")
    else:
        ax.start_tag("uses-permission", [
            (ANDROID_NS, "name", TYPE_STRING, "android.permission.INTERNET"),
        ])
        ax.end_tag("uses-permission")
        ax.start_tag("uses-permission", [
            (ANDROID_NS, "name", TYPE_STRING, "moe.shizuku.manager.permission.API_V23"),
        ])
        ax.end_tag("uses-permission")

    ax.start_tag("application", [
        (ANDROID_NS, "name", TYPE_STRING, ".BridgeApp"),
        (ANDROID_NS, "label", TYPE_REFERENCE, app_name_id(PKG_NAME)),
        (ANDROID_NS, "icon", TYPE_REFERENCE, RES_MIPMAP_IC_LAUNCHER),
        (ANDROID_NS, "roundIcon", TYPE_REFERENCE, RES_MIPMAP_IC_LAUNCHER_ROUND),
        (ANDROID_NS, "allowBackup", TYPE_INT_BOOLEAN, False),
        (ANDROID_NS, "usesCleartextTraffic", TYPE_INT_BOOLEAN, False),
    ])

    # 1. Offline WebView Control UI Activity (adaptive Material 3 Day/Night from frame 0)
    ax.start_tag("activity", [
        (ANDROID_NS, "name", TYPE_STRING, ".MainActivity"),
        (ANDROID_NS, "label", TYPE_REFERENCE, app_name_id(PKG_NAME)),
        (ANDROID_NS, "theme", TYPE_REFERENCE, THEME_MATERIAL_LIGHT_NO_ACTION_BAR),
        (ANDROID_NS, "exported", TYPE_INT_BOOLEAN, True),
        (ANDROID_NS, "launchMode", TYPE_INT_DEC, 1),  # singleTop
        (ANDROID_NS, "configChanges", TYPE_INT_HEX, 0x0F84),  # uiMode|locale|orientation|screenLayout|screenSize|smallestScreenSize
    ])
    ax.start_tag("intent-filter", [])
    ax.start_tag("action", [(ANDROID_NS, "name", TYPE_STRING, "android.intent.action.MAIN")])
    ax.end_tag("action")
    ax.start_tag("category", [(ANDROID_NS, "name", TYPE_STRING, "android.intent.category.LAUNCHER")])
    ax.end_tag("category")
    ax.end_tag("intent-filter")
    if not include_internet:
        # System scanner hands over an untrusted invitation, never automatic approval.
        ax.start_tag("intent-filter", [])
        ax.start_tag("action", [(ANDROID_NS, "name", TYPE_STRING, "android.intent.action.VIEW")])
        ax.end_tag("action")
        for category in ("DEFAULT", "BROWSABLE"):
            ax.start_tag("category", [(ANDROID_NS, "name", TYPE_STRING, "android.intent.category." + category)])
            ax.end_tag("category")
        ax.start_tag("data", [(ANDROID_NS,"scheme",TYPE_STRING,"prism-mcp"),(ANDROID_NS,"host",TYPE_STRING,"pair")])
        ax.end_tag("data")
        ax.end_tag("intent-filter")
    ax.end_tag("activity")

    if not include_internet:
        ax.start_tag("receiver", [
            (ANDROID_NS, "name", TYPE_STRING, ".ApprovalReceiver"),
            (ANDROID_NS, "exported", TYPE_INT_BOOLEAN, False),
        ])
        ax.end_tag("receiver")

    # 4. NoRoot flavor ONLY: Shizuku v13 binder receiver ContentProvider
    if include_internet:
        ax.start_tag("provider", [
            (ANDROID_NS, "name", TYPE_STRING, ".ShizukuReceiverProvider"),
            (ANDROID_NS, "authorities", TYPE_STRING, PKG_NAME + ".shizuku"),
            (ANDROID_NS, "exported", TYPE_INT_BOOLEAN, True),
            (ANDROID_NS, "multiprocess", TYPE_INT_BOOLEAN, False),
            (ANDROID_NS, "permission", TYPE_STRING, "android.permission.INTERACT_ACROSS_USERS_FULL"),
        ])
        ax.end_tag("provider")

    ax.end_tag("application")
    ax.end_tag("manifest")
    ax.end_ns("android", ANDROID_NS)
    return ax.build()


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


def ensure_persistent_signing_key(peer: str) -> tuple[Path, bytes, bytes]:
    SHARED_CACHE.mkdir(parents=True, exist_ok=True)
    key_pem = SHARED_CACHE / f"{peer}_release_key.pem"
    cert_der = SHARED_CACHE / f"{peer}_release_cert.der"
    pub_der = SHARED_CACHE / f"{peer}_release_pub.der"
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
            "-days", "3650", "-subj", f"/CN=Local{peer.title()}",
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


def sign_apk_v2_v3(entries_sec: bytes, cd_sec: bytes, eocd: bytes, peer: str = "bridge") -> bytes:
    key_pem, cert_der, pub_der = ensure_persistent_signing_key(peer)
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
    subprocess.run([sys.executable, str(REPO_ROOT / "scripts/prepare-r8.py")], check=True)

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
javac -encoding UTF-8 --release 11 -d build/cls_stubs $(find stubs shared_stubs -name '*.java') >&2

# 2. Compile root flavor -> classes.dex (src + src_root ONLY — ZERO Shizuku bytecode!)
javac -encoding UTF-8 --release 11 -cp build/cls_stubs -d build/cls_root \
  $(find src src_root -name '*.java') \
  build/gen_root/io/local/phonebridge/BuildFlavor.java >&2
java -cp r8.jar com.android.tools.r8.D8 --release --min-api 31 \
  --output build/dex_root $(find build/cls_root -name '*.class') >&2

# 3. Compile noroot flavor -> classes.dex (src + src_noroot incl. Shizuku v13)
javac -encoding UTF-8 --release 11 -cp build/cls_stubs -d build/cls_noroot \
  $(find src src_noroot -name '*.java') \
  build/gen_noroot/io/local/phonebridge/BuildFlavor.java >&2
java -cp r8.jar com.android.tools.r8.D8 --release --min-api 31 \
  --output build/dex_noroot $(find build/cls_noroot -name '*.class') >&2

# Separate DEX inputs. No Prism activity, WebView, or management RPCs in capture.
for flavor in root noroot; do
  mkdir -p build/capture_cls_$flavor build/capture_dex_$flavor
  extra=""
  if [ "$flavor" = noroot ]; then extra=capture_noroot; fi
  javac -encoding UTF-8 --release 11 -cp build/cls_stubs -d build/capture_cls_$flavor \
    $(find capture $extra src/io/local/phonemcp -name '*.java') \
    src/io/local/phonebridge/HardDenyList.java src/io/local/phonebridge/MiniJson.java \
    build/gen_$flavor/io/local/phonebridge/BuildFlavor.java >&2
  java -cp r8.jar com.android.tools.r8.D8 --release --min-api 31 \
    --output build/capture_dex_$flavor $(find build/capture_cls_$flavor -name '*.class') >&2
done
tar cf - -C /work/build dex_root/classes.dex dex_noroot/classes.dex capture_dex_root/classes.dex capture_dex_noroot/classes.dex
"""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tf:
        tf.add(REPO_ROOT / "android-common/stubs", arcname="shared_stubs")
        tf.add(STUBS_DIR, arcname="stubs")
        tf.add(SRC_DIR, arcname="src")
        tf.add(BRIDGE_DIR / "transport/io", arcname="src/io")
        tf.add(CAPTURE_DIR / "src", arcname="capture")
        tf.add(CAPTURE_DIR / "src_noroot", arcname="capture_noroot")
        tf.add(SRC_DIR.parent.parent / "android-common/src/io", arcname="src/io")
        tf.add(SRC_ROOT_DIR, arcname="src_root")
        tf.add(SRC_NOROOT_DIR, arcname="src_noroot")
        tf.add(BUILD_DIR / "gen_root", arcname="build/gen_root")
        tf.add(BUILD_DIR / "gen_noroot", arcname="build/gen_noroot")
        tf.add(R8_JAR, arcname="r8.jar")

    t0 = time.monotonic()
    proc = subprocess.run(
        [
            "podman", "run", "--rm", "-i",
            PODMAN_IMAGE, "sh", "-c", script,
        ],
        input=buf.getvalue(),
        capture_output=True,
    )
    if proc.stderr:
        sys.stderr.write(proc.stderr.decode("utf-8", errors="replace"))
    if proc.returncode != 0:
        raise SystemExit(f"podman compile failed with exit {proc.returncode}")
    with tarfile.open(fileobj=io.BytesIO(proc.stdout), mode="r:") as tf:
        tf.extractall(BUILD_DIR)
    return time.monotonic() - t0


def prepare_ui_html(include_internet: bool) -> bytes:
    html = (ASSETS_DIR / "ui.html").read_text(encoding="utf-8")
    if not include_internet:
        html = re.sub(r"<!--\s*NOROOT_ONLY_START\s*-->.*?<!--\s*NOROOT_ONLY_END\s*-->", "", html, flags=re.S)
        html = re.sub(r"/\*\s*NOROOT_ONLY_START\s*\*/.*?/\*\s*NOROOT_ONLY_END\s*\*/", "", html, flags=re.S)
    return html.encode("utf-8")


def package_flavor(include_internet: bool, dex_path: Path, icon_pngs: dict[str, bytes],
                   adaptive_xml: bytes, arsc: bytes, out_apk: Path) -> tuple[float, int, int]:
    t0 = time.monotonic()
    manifest = build_manifest(include_internet=include_internet)
    dex = dex_path.read_bytes()
    ui_html = prepare_ui_html(include_internet=include_internet)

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

    capture_arsc = build_arsc(CAPTURE_PKG)
    for flavor in ("root", "noroot"):
        apk = CAPTURE_DIR / "dist" / f"phone-capture-{flavor}.apk"
        apk.parent.mkdir(parents=True, exist_ok=True)
        entries = [
            ("AndroidManifest.xml", build_capture_manifest(flavor == "noroot"), True),
            ("resources.arsc", capture_arsc, False),
            ("classes.dex", (BUILD_DIR / f"capture_dex_{flavor}/classes.dex").read_bytes(), False),
        ]
        apk.write_bytes(sign_apk_v2_v3(*build_aligned_zip(entries), peer="capture"))
        print(f"CAPTURE {flavor} APK: {apk} ({apk.stat().st_size} bytes)")

    t_icon0 = time.monotonic()
    icon_pngs = generate_prism_icons(BUILD_DIR / "res")
    adaptive_xml = build_adaptive_icon_xml()
    arsc = build_arsc(PKG_NAME)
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
