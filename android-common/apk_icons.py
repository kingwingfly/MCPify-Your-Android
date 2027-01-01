"""Render the same Prism artwork for Android settings, launchers and notifications."""
import shutil
import subprocess
import xml.etree.ElementTree as ET
from pathlib import Path

ARTWORK = Path(__file__).resolve().parents[1] / "artwork"
ANDROID_NS = "http://schemas.android.com/apk/res/android"
SVG_NS = "http://www.w3.org/2000/svg"
ET.register_namespace("", SVG_NS)

# Order is the mipmap entry ID. The Java notification senders use 0x7f010005.
LAUNCHER_ID = 0x7F010000
ROUND_ID = LAUNCHER_ID + 1
ICON_KEYS = ("ic_launcher", "ic_launcher_round", "ic_launcher_background",
             "ic_launcher_foreground", "ic_launcher_monochrome", "ic_notification")
PNG_PATHS = tuple(f"res/mipmap-xxxhdpi-v4/{key}.png" for key in ICON_KEYS)
ADAPTIVE_PATHS = {
    sdk: tuple(f"res/mipmap-anydpi-v{sdk}/{key}.xml" for key in ICON_KEYS[:2])
    for sdk in (26, 33)
}


def _adaptive_xml(builder, sdk: int) -> bytes:
    ax = builder([("drawable", 0x01010199)])
    ax.start_ns("android", ANDROID_NS)
    ax.start_tag("adaptive-icon", [])
    layers = ["background", "foreground"]
    if sdk >= 33:
        layers.append("monochrome")
    for layer in layers:
        resource_id = LAUNCHER_ID + ICON_KEYS.index("ic_launcher_" + layer)
        ax.start_tag(layer, [(ANDROID_NS, "drawable", 0x01, resource_id)])
        ax.end_tag(layer)
    ax.end_tag("adaptive-icon")
    ax.end_ns("android", ANDROID_NS)
    return ax.build()


def _render(source: Path, key: str) -> bytes:
    svg = ET.parse(source).getroot()
    size = 192
    if key == "ic_launcher_round":
        svg.find(".//*[@id='tile']/{*}rect").set("rx", "36")
    elif key in ("ic_launcher_background", "ic_launcher_foreground"):
        # Android masks the central 72dp of a 108dp canvas. Keep the scenery
        # full bleed across the extra 18dp on each side for launcher motion.
        size = 432
        svg.set("viewBox", "-18 -18 108 108")
        group = svg.find("{*}g")
        del group.attrib["clip-path"]
        keep = key.removeprefix("ic_launcher_")
        for layer in list(group):
            if layer.get("id") != keep:
                group.remove(layer)
    elif key == "ic_launcher_monochrome":
        size = 432
        svg.set("viewBox", "-6 -6 36 36")
    elif key == "ic_notification":
        size = 96
    high = str(size * 4)
    png = subprocess.run(
        ["rsvg-convert", "-w", high, "-h", high],
        input=ET.tostring(svg), stdout=subprocess.PIPE, check=True,
    ).stdout
    return subprocess.run(
        [shutil.which("magick") or "convert", "png:-", "-filter", "Lanczos", "-resize", f"{size}x{size}",
         "-depth", "8", "-strip", "PNG32:-"],
        input=png, stdout=subprocess.PIPE, check=True,
    ).stdout


def build_icons(role: str, res_dir: Path, builder) -> list[tuple[str, bytes, bool]]:
    entries = []
    for sdk, paths in ADAPTIVE_PATHS.items():
        xml = _adaptive_xml(builder, sdk)
        entries.extend((path, xml, True) for path in paths)
    for key, path in zip(ICON_KEYS, PNG_PATHS):
        mono = key in ("ic_launcher_monochrome", "ic_notification")
        png = _render(ARTWORK / f"{role}{'-mono' if mono else ''}.svg", key)
        output = res_dir / path.removeprefix("res/")
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_bytes(png)
        entries.append((path, png, False))
    return entries
