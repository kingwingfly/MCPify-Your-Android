"""Manager interaction on a disposable, pinned English AOSP guest."""
import struct
import time


def wait(check, reason, timeout=25):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        if check():
            return
        time.sleep(.5)
    raise RuntimeError(reason)


def captures(guest, *options):
    # A surface change can cause a short frame or a failed exec-out.
    # Only repeat the read, after verifying the guest again.
    for delay in (0, .15, .35):
        if delay:
            time.sleep(delay)
            guest.verify()
        try:
            frame = guest.adb("exec-out", "screencap", *options)
        except RuntimeError:
            if delay == .35:
                raise
            continue
        yield frame


def snapshot(guest, report, name):
    guest.verify()
    for image in captures(guest, "-p"):
        if image.startswith(b"\x89PNG") and image.endswith(b"IEND\xaeB\x60\x82"):
            (report / f"{name}.png").write_bytes(image)
            return
    raise RuntimeError("Screenshot failed")


def screen(guest, width=900):
    # The pinned AOSP image emits a 16-byte header followed by RGBA8888.
    height = 900 if width == 1860 else 1860
    for raw in captures(guest):
        if (len(raw) == 16 + width * height * 4
                and struct.unpack_from("<III", raw) == (width, height, 1)):
            break
    else:
        raise RuntimeError(f"Expected {width}x{height} RGBA8888 screenshot, received {len(raw)} bytes")

    def pixel(x, y):
        offset = 16 + 4 * (y * width + x)
        return raw[offset:offset + 3]
    return pixel


def navigate(guest, row):
    # am start -W finishes before the WebView has drawn the navigation icon.
    def ready():
        pixel = screen(guest)
        return (all(max(pixel(67, y)) < 130 for y in (136, 148, 160))
                and min(pixel(67, 142)) > 210)

    wait(ready, "Manager did not render its navigation button")
    guest.shell("input tap 67 152")
    wait(lambda: 135 < screen(guest)(820, 1015)[0] < 200, "Navigation drawer did not open")
    guest.shell(f"sleep .4; input tap 190 {row}; sleep .7")
    wait(ready, "Navigation drawer did not close")
