"""Android resources shared by the SDK-free Prism APK builders."""
import struct

# The application, launcher, notification listener and share target all use
# @string/app_name so Android resolves the same label in every settings pane.
APP_NAMES = {
    "io.local.phonebridge": ("Prism Manager", "棱镜管理"),
    "io.local.phonecapture": ("Prism Capture", "棱镜采集"),
    "io.local.vdhost": ("Prism Display", "棱镜副屏"),
}
TYPE_STRING = 0x03


def app_name_id(package: str) -> int:
    # Keep mipmap ID 0x7f010000 stable for notifications. Capture has no mipmaps.
    return 0x7F010000 if package == "io.local.phonecapture" else 0x7F020000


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


def _build_res_table_config(density: int, sdk_version: int, language: str) -> bytes:
    """Build 64-byte AOSP ResTable_config (verified byte-for-byte against aapt2)."""
    cfg = bytearray(64)
    struct.pack_into("<I", cfg, 0, 64)
    if language:
        struct.pack_into("2s", cfg, 8, language.encode("ascii"))
    struct.pack_into("<H", cfg, 14, density)
    struct.pack_into("<H", cfg, 24, sdk_version)
    return bytes(cfg)


def _build_res_table_type(type_id: int, entries: list, *, density=0, sdk_version=0, language="") -> bytes:
    """
    entries: list of (key_idx, global_str_idx) or None for NO_ENTRY.
    Header = 20B + 64B ResTable_config = 84B.
    """
    cfg = _build_res_table_config(density, sdk_version, language)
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


def _type_spec(type_id: int, flags: list[int]) -> bytes:
    body = struct.pack(f"<{len(flags)}I", *flags)
    return struct.pack("<HHIBBHI", 0x0202, 16, 16 + len(body), type_id, 0, 0, len(flags)) + body


def build_arsc(package: str) -> bytes:
    """Build the app label and, where present, the original adaptive icons."""
    english, chinese = APP_NAMES[package]
    strings, types, keys = [], [], []
    chunks = bytearray()
    string_type = (app_name_id(package) >> 16) & 0xFF
    if string_type == 2:
        types.append("mipmap")
        keys.extend(["ic_launcher", "ic_launcher_round", "ic_launcher_background", "ic_launcher_foreground"])
        strings.extend(f"res/mipmap-xxxhdpi-v4/{key}.png" for key in keys)
        strings.extend(f"res/mipmap-anydpi-v26/{key}.xml" for key in keys[:2])
        # CONFIG_DENSITY and, for adaptive icons, CONFIG_VERSION.
        chunks += _type_spec(1, [0x500, 0x500, 0x100, 0x100])
        chunks += _build_res_table_type(1, [(i, i) for i in range(4)], density=640)
        chunks += _build_res_table_type(1, [(0, 4), (1, 5), None, None], density=0xFFFE, sdk_version=26)

    types.append("string")
    key, value = len(keys), len(strings)
    keys.append("app_name")
    strings.extend([english, chinese])
    chunks += _type_spec(string_type, [0x04])  # CONFIG_LOCALE
    # Include English explicitly as well as the default. An en,zh locale list
    # should match the first language before Android considers Chinese.
    for language, index in [("", value), ("en", value), ("zh", value + 1)]:
        chunks += _build_res_table_type(string_type, [(key, index)], language=language)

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
