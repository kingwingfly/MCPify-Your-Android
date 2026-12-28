"""Android resources shared by the SDK-free Prism APK builders."""
import struct

from apk_icons import ADAPTIVE_PATHS, ICON_KEYS, PNG_PATHS

# The application, launcher, notification listener and share target all use
# @string/app_name so Android resolves the same label in every settings pane.
APP_NAMES = {
    "io.local.phonebridge": ("Prism Manager", "棱镜管理"),
    "io.local.phonecapture": ("Prism Capture", "棱镜采集"),
    "io.local.vdhost": ("Prism Display", "棱镜副屏"),
}
TYPE_STRING = 0x03
APP_NAME_ID = 0x7F020000
MANAGER_THEME_ID = 0x7F030000
MANAGER_BACKGROUND_ID = 0x7F040000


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


def _build_res_table_config(density: int, sdk_version: int, language: str, night: bool) -> bytes:
    """Build 64-byte AOSP ResTable_config (verified byte-for-byte against aapt2)."""
    cfg = bytearray(64)
    struct.pack_into("<I", cfg, 0, 64)
    if language:
        struct.pack_into("2s", cfg, 8, language.encode("ascii"))
    struct.pack_into("<H", cfg, 14, density)
    struct.pack_into("<H", cfg, 24, sdk_version)
    if night:
        cfg[29] = 0x20  # uiMode, UI_MODE_NIGHT_YES (values-night)
    return bytes(cfg)


def _build_res_table_type(type_id: int, entries: list, *, density=0, sdk_version=0, language="", night=False) -> bytes:
    """
    entries: string references (key_idx, global_str_idx), encoded entries or None for NO_ENTRY.
    Header = 20B + 64B ResTable_config = 84B.
    """
    cfg = _build_res_table_config(density, sdk_version, language, night)
    hdr_size = 20 + len(cfg)  # 84
    ecnt = len(entries)
    entries_start = hdr_size + ecnt * 4

    offsets = []
    entry_blob = bytearray()
    for item in entries:
        if item is None:
            offsets.append(0xFFFFFFFF)
        elif isinstance(item, bytes):
            offsets.append(len(entry_blob))
            entry_blob += item
        else:
            key_idx, gstr_idx = item
            offsets.append(len(entry_blob))
            # ResTable_entry (8B: size=8, flags=0, key=key_idx) + Res_value (8B: size=8, res0=0, type=STRING, data=gstr_idx)
            entry_blob += struct.pack("<HHIHBBI", 8, 0, key_idx, 8, 0, TYPE_STRING, gstr_idx)

    total_size = entries_start + len(entry_blob)
    header = struct.pack("<HHIBBHII", 0x0201, hdr_size, total_size, type_id, 0, 0, ecnt, entries_start) + cfg
    offsets_bytes = struct.pack(f"<{ecnt}I", *offsets)
    return header + offsets_bytes + bytes(entry_blob)


def _type_spec(type_id: int, flags: list[int]) -> bytes:
    body = struct.pack(f"<{len(flags)}I", *flags)
    return struct.pack("<HHIBBHI", 0x0202, 16, 16 + len(body), type_id, 0, 0, len(flags)) + body


def _manager_theme(key: int, night: bool) -> bytes:
    """Android resolves the starting window before the app process can read preferences."""
    # Public framework IDs, Theme.Material[.Light].NoActionBar and sorted attributes.
    parent = 0x0103022E if night else 0x01030241
    light_icons_flag = 0 if night else 0xFFFFFFFF
    attrs = [
        (0x01010054, 0x01, MANAGER_BACKGROUND_ID),  # windowBackground
        (0x01010451, 0x01, MANAGER_BACKGROUND_ID),  # statusBarColor
        (0x01010452, 0x01, MANAGER_BACKGROUND_ID),  # navigationBarColor
        (0x010104E0, 0x12, light_icons_flag),       # windowLightStatusBar
        (0x0101056C, 0x12, light_icons_flag),       # windowLightNavigationBar
        (0x0101058C, 0x12, 0),                      # forceDarkAllowed: Manager supplies both palettes
        (0x0101062C, 0x01, MANAGER_BACKGROUND_ID),  # windowSplashScreenBackground
    ]
    # ResTable_map_entry (FLAG_COMPLEX) followed by ResTable_map values.
    return struct.pack("<HHIII", 16, 1, key, parent, len(attrs)) + b"".join(
        struct.pack("<IHBBI", attr, 8, 0, kind, value) for attr, kind, value in attrs
    )


def build_arsc(package: str) -> bytes:
    """Build one consistent mipmap and localized label layout for all apps."""
    english, chinese = APP_NAMES[package]
    strings, types, keys = list(PNG_PATHS), ["mipmap", "string"], list(ICON_KEYS)
    chunks = bytearray()
    count = len(keys)
    # CONFIG_DENSITY and, for adaptive icons, CONFIG_VERSION.
    chunks += _type_spec(1, [0x500, 0x500] + [0x100] * (count - 2))
    chunks += _build_res_table_type(1, [(i, i) for i in range(count)], density=640)
    for sdk, paths in ADAPTIVE_PATHS.items():
        offset = len(strings)
        strings.extend(paths)
        entries = [(0, offset), (1, offset + 1)] + [None] * (count - 2)
        chunks += _build_res_table_type(1, entries, density=0xFFFE, sdk_version=sdk)

    string_type = APP_NAME_ID >> 16 & 0xFF
    key, value = len(keys), len(strings)
    keys.append("app_name")
    strings.extend([english, chinese])
    chunks += _type_spec(string_type, [0x04])  # CONFIG_LOCALE
    # Include English explicitly as well as the default. An en,zh locale list
    # should match the first language before Android considers Chinese.
    for language, index in [("", value), ("en", value), ("zh", value + 1)]:
        chunks += _build_res_table_type(string_type, [(key, index)], language=language)

    if package == "io.local.phonebridge":
        types.extend(["style", "color"])
        style_key = len(keys)
        keys.extend(["PrismManager", "manager_background"])
        style_type = MANAGER_THEME_ID >> 16 & 0xFF
        color_type = MANAGER_BACKGROUND_ID >> 16 & 0xFF
        chunks += _type_spec(style_type, [0x1000])  # CONFIG_UI_MODE
        for night in (False, True):
            chunks += _build_res_table_type(style_type, [_manager_theme(style_key, night)], night=night)
        chunks += _type_spec(color_type, [0x1000])
        for night, argb in [(False, 0xFFF6F9FF), (True, 0xFF0E1422)]:
            color = struct.pack("<HHIHBBI", 8, 0, style_key + 1, 8, 0, 0x1C, argb)
            chunks += _build_res_table_type(color_type, [color], night=night)

    return _resource_table(package, strings, types, keys, chunks)


def single_xml_table(package: str, name: str) -> bytes:
    """A single @xml resource at 0x7f010000 for the test APK."""
    chunks = _type_spec(1, [0]) + _build_res_table_type(1, [(0, 0)])
    return _resource_table(package, [f"res/xml/{name}.xml"], ["xml"], [name], chunks)


def _resource_table(package: str, strings: list, types: list, keys: list, chunks: bytes | bytearray) -> bytes:
    type_pool = encode_string_pool_utf16(types)
    body = type_pool + encode_string_pool_utf16(keys) + chunks
    header_size = 288
    pkg = (
        struct.pack("<HHII", 0x0200, header_size, header_size + len(body), 0x7F)
        + package.encode("utf-16le").ljust(256, b"\x00")
        + struct.pack("<IIIII", header_size, len(types), header_size + len(type_pool), len(keys), 0)
        + body
    )
    table = encode_string_pool_utf16(strings) + pkg
    return struct.pack("<HHII", 0x0002, 12, 12 + len(table), 1) + table
