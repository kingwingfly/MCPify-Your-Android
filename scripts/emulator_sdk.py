"""Pinned downloads and lifecycle of a private Android 16 AOSP guest on Linux."""
import contextlib
import hashlib
import os
import shutil
import socket
import subprocess
import tempfile
import time
from pathlib import Path

from mcp_test import ROOT, require

CACHE = ROOT / f"target/emulator-cache-{os.getuid()}"
REPO = "https://dl.google.com/android/repository/"
EMU = "emulator-linux_x64-16970787.zip"
IMAGE = "x86_64-36_r02.zip"
SHIZUKU = "shizuku-v13.6.0.r1086.2650830c-release.apk"
FILES = {
    EMU: (REPO + EMU, "a4405349d8a9c52136ab7861e5331dc40e85574bd91cb8889a298a2ff4c52e26"),
    IMAGE: (REPO + "sys-img/android/" + IMAGE,
            "e1b9d9fb665001ef27b16e57d8762a2d54aec6bff617e17506edb8676667b9da"),
    SHIZUKU: ("https://github.com/RikkaApps/Shizuku/releases/download/v13.6.0/" + SHIZUKU,
              "6e273ab0e991c4e79bc8b1bbb9b9dd739ccac1a8712a541a214078886b7b790f"),
}
SYSTEM = "system-images/android-36/default"


def prepare():
    """Verify every archive before installing it. Publish complete SDKs atomically."""
    CACHE.mkdir(parents=True, exist_ok=True, mode=0o700)
    for name, (url, digest) in FILES.items():
        path = CACHE / name
        candidate = path if path.is_file() else path.with_suffix(".part")
        if candidate != path:
            print("Downloading", name)
            subprocess.run(["curl", "--proto", "=https", "--proto-redir", "=https", "-fsSL",
                            "--retry", "3", "--max-time", "1200", "-o", candidate, url], check=True)
        with candidate.open("rb") as data:
            require(hashlib.file_digest(data, "sha256").hexdigest() == digest,
                    f"Invalid SHA-256 for {name}. Remove the damaged cache file and retry.")
        if candidate != path:
            candidate.replace(path)
    sdk = CACHE / f"sdk-{Path(EMU).stem}-{Path(IMAGE).stem}"
    if not sdk.exists():
        with tempfile.TemporaryDirectory(dir=CACHE) as stage:
            tmp = Path(stage) / "sdk"
            for archive, dest in ((EMU, tmp), (IMAGE, tmp / SYSTEM)):
                dest.mkdir(parents=True)
                subprocess.run(["unzip", "-q", CACHE / archive, "-d", dest], check=True)
            tmp.rename(sdk)
    tools = sdk / "platform-tools"
    tools.mkdir(exist_ok=True)
    if not (tools / "adb").exists():
        (tools / "adb").symlink_to(shutil.which("adb"))
    return sdk


def free_console():
    # Android uses consecutive even/odd TCP ports for the console and ADB.
    for port in range(5580, 5682, 2):
        with socket.socket() as console, socket.socket() as adb:
            try:
                console.bind(("127.0.0.1", port))
                adb.bind(("127.0.0.1", port + 1))
                return port
            except OSError:
                continue
    raise RuntimeError("No available emulator ports")


class GuestCommandError(RuntimeError):
    """ADB failed to complete a command against our guest."""


class Guest:
    def __init__(self, name, port, proc):
        self.name, self.proc = name, proc
        self.serial = f"emulator-{port}"

    def adb(self, *args, timeout=25):
        require(self.proc.poll() is None, "Android Emulator exited")
        result = subprocess.run(["adb", "-s", self.serial, *args], timeout=timeout, check=False, capture_output=True)
        # Never include phone responses, clip contents or credential material in errors.
        action = args[-1].split()[0] if args[0] == "shell" else args[0]
        if result.returncode:
            raise GuestCommandError(f"Guest {action} failed ({result.returncode})")
        return result.stdout

    def shell(self, command):
        return self.adb("shell", "-n", command).decode().strip()

    def verify(self):
        # The port alone does not identify a VM. Bind each run to its random AVD name.
        # ADB can transiently fail to open a shell after a console query.
        # Repeat only these read-only probes, never a mismatch or any write.
        for attempt in range(3):
            try:
                name = self.adb("emu", "avd", "name").decode().partition("\n")[0].strip()
                require(name == self.name, "Unexpected emulator identity")
                props = self.shell("getprop ro.boot.qemu; getprop ro.build.version.sdk; id -u; getenforce")
                require(props.splitlines() == ["1", "36", "2000", "Enforcing"],
                        "Unexpected Android guest or UID")
                return
            except GuestCommandError:
                if attempt == 2:
                    raise
                time.sleep(.5)

    def shutdown(self):
        # Complete a real Android shutdown. A host SIGTERM can discard dirty
        # pages before the guest has persisted its SQLite WAL.
        self.verify()
        self.shell("sync")
        # adbd itself exits during shutdown. Wait for the emulator to exit
        # instead of using the shell's return code as proof of shutdown.
        subprocess.run(["adb", "-s", self.serial, "shell", "-n", "svc power shutdown"],
                       capture_output=True, timeout=45, check=False)
        try:
            self.proc.wait(timeout=45)
        except subprocess.TimeoutExpired:
            raise RuntimeError("Android did not power off cleanly") from None


@contextlib.contextmanager
def emulator(sdk, home, name, *, wifi=None):
    avds = home / "avd"
    avd = avds / f"{name}.avd"
    avd.mkdir(parents=True, exist_ok=True)
    (avds / f"{name}.ini").write_text(f"avd.ini.encoding=UTF-8\npath={avd}\ntarget=android-36\n")
    (avd / "config.ini").write_text(f"""AvdId={name}
avd.ini.displayname={name}
abi.type=x86_64
hw.cpu.arch=x86_64
hw.cpu.ncore=3
hw.ramSize=3072
hw.lcd.width=900
hw.lcd.height=1860
hw.lcd.density=360
hw.keyboard=yes
hw.gpu.enabled=yes
hw.audioInput=no
hw.camera.back=none
hw.camera.front=none
disk.dataPartition.size=2G
image.sysdir.1={SYSTEM}/x86_64/
tag.id=default
tag.display=Default
""")
    run = home / "run"
    run.mkdir(mode=0o700, exist_ok=True)
    port = free_console()
    env = dict(os.environ, ANDROID_SDK_ROOT=str(sdk), ANDROID_HOME=str(sdk),
               ANDROID_AVD_HOME=str(avds), ANDROID_EMULATOR_HOME=str(home),
               XDG_RUNTIME_DIR=str(run), QT_QPA_PLATFORM="offscreen")
    for key in ("DISPLAY", "WAYLAND_DISPLAY", "ANDROID_SERIAL"):
        env.pop(key, None)
    subprocess.run(["adb", "start-server"], timeout=15, check=True, capture_output=True)
    radio = []
    if wifi:
        ssid, password = wifi
        require(ssid.isascii() and ssid.isalnum() and password.isascii() and password.isalnum(),
                "Invalid disposable radio settings")
        radio = ["-netsim-args", f"--wifi-ssid {ssid} --wifi-password {password}"]
    with (home / "emulator.log").open("wb") as log:
        child = subprocess.Popen([sdk / "emulator/emulator", "-avd", name, "-port", str(port),
                                  "-accel", "on", "-gpu", "swiftshader", "-no-audio", "-no-window",
                                  "-no-snapshot", "-no-boot-anim", "-no-metrics", *radio],
                                 env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                 start_new_session=True)
        guest = Guest(name, port, child)
        try:
            until = time.monotonic() + 150
            while subprocess.run(["adb", "-s", guest.serial, "get-state"], timeout=5,
                                 check=False, capture_output=True).returncode:
                require(child.poll() is None, "Android Emulator startup failed. Check KVM and SDK files.")
                require(time.monotonic() < until, "Guest ADB timed out")
                time.sleep(1)
            while guest.shell("getprop sys.boot_completed") != "1":
                require(time.monotonic() < until, "Guest boot timed out")
                time.sleep(1)
            guest.verify()
            yield guest
        finally:
            # Terminate only our child, including when verification failed or ADB vanished.
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
