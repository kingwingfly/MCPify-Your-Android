#!/usr/bin/env python3
"""Assemble release files locally. Only the explicit draft command contacts GitHub."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
PACKAGES = ROOT / "target/packages"
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
TAG = "v" + VERSION
DAEMON = Path("target/aarch64-unknown-linux-musl/release/phone-mcpd")
DEX = Path("phone-vd-host/dist/shell_helper.dex")
SIGNERS = {"phone-bridge": "bridge", "phone-capture": "capture", "phone-vd-host": "vdhost"}
ANDROID = f"prism-android-{VERSION}-aarch64.tar.gz"
INSTALL_NOTES = ("INSTALL.md", "INSTALL.en.md")
# Keep the Android bundle independent of site build output and local files.
GUIDES = ("overview", "start", "build", "root", "shell", "gateway", "network", "clients", "termux",
          "manager", "permissions", "displays", "inbox", "delivery", "faq")


def require(ok, error):
    if not ok:
        raise ValueError(error)


def output(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def run(*args):
    subprocess.run(args, cwd=ROOT, check=True)


def digest(path):
    with path.open("rb") as src:
        return hashlib.file_digest(src, "sha256").hexdigest()


def check_daemon():
    binary = ROOT / DAEMON
    require(binary.is_file() and not binary.is_symlink(), "Missing ARM64 daemon")
    elf = output("env", "LC_ALL=C", "readelf", "-hlWd", binary)
    require(re.search(r"Machine:\s+AArch64", elf) and not re.search(r"INTERP|NEEDED", elf),
            "Expected a static ARM64 daemon")


def packages():
    view = tomllib.loads((ROOT / "crates/phone-mcp-view/Cargo.toml").read_text())
    spec = (ROOT / "packaging/arch/PKGBUILD").read_text()
    rel = re.search(r"^pkgrel=([1-9][0-9]*)$", spec, re.M)
    require(rel and f"pkgver={VERSION}" in spec.splitlines() and
            view["package"]["version"] == VERSION and re.fullmatch(r"\d+\.\d+\.\d+", VERSION),
            "Inconsistent release versions")
    base = f"phone-mcp-gateway-{VERSION}"
    names = [f"{base}-linux-x86_64.tar.gz", f"{base}-linux-x86_64-desktop.tar.gz",
             f"{base}-{rel[1]}-x86_64.pkg.tar.zst"]
    for arch in ("aarch64", "x86_64"):
        name = f"prism-termux-{VERSION}-{arch}.tar.gz"
        names.extend([name, name + ".sha256"])
    return names


def offline_docs():
    return [
        Path("README.md"), Path("README.en.md"),
        *(Path("artwork") / f"{name}.svg" for name in ("manager", "capture", "display", "meadow", "connections")),
        *(Path("docs/guide") / lang / f"{page}.md" for lang in ("zh", "en") for page in GUIDES),
    ]


def android_files():
    return [
        DAEMON, DEX, Path("scripts/90-phone-mcpd.sh"), Path("scripts/pair-termux.sh"),
        *offline_docs(),
        *(Path(app) / "dist" / f"{app}-{flavor}.apk" for app in SIGNERS for flavor in ("root", "noroot")),
    ]


def local_signers():
    # Never let an accidental first build create new formal identities.
    pins = {}
    for app, base in SIGNERS.items():
        for suffix in ("key.pem", "pub.der", "cert.der"):
            path = ROOT / ".cache" / f"{base}_release_{suffix}"
            require(path.is_file() and not path.is_symlink() and path.stat().st_size > 0,
                    f"Restore the local signing files for {app} before building")
        pins[app] = digest(ROOT / ".cache" / f"{base}_release_cert.der")
    require(len(set(pins.values())) == len(SIGNERS), "Signing identities must be distinct")
    return pins


def check_android(bundle, pins):
    checks = runpy.run_path(str(ROOT / "scripts/check-apks.py"))
    expected = android_files()
    with tarfile.open(bundle, "r:gz") as archive:
        require(archive.getnames() == list(map(str, expected)), "Unexpected Android archive entries")
        for item, path in zip(archive, expected, strict=True):
            require(item.isfile() and item.mode == file_mode(path), "Unexpected Android file type or mode")
            with archive.extractfile(item) as src:
                data = src.read()
            if path.suffix == ".apk":
                der = checks["check_signers"](data)
                require(hashlib.sha256(der).hexdigest() == pins[path.parts[0]], "Unexpected APK signer")
            elif path != DAEMON and path != DEX:
                require(data == (ROOT / path).read_bytes(), "Wrong installation files")


def file_mode(path):
    return 0o755 if path == DAEMON or path.suffix == ".sh" else 0o644


def android_archive(destination):
    with tarfile.open(destination, "w:gz") as archive:
        for path in android_files():
            src = ROOT / path
            require(src.is_file() and not src.is_symlink(), f"Invalid file {path}")
            item = tarfile.TarInfo(str(path))
            item.mode = file_mode(path)
            item.size = src.stat().st_size
            with src.open("rb") as stream:
                archive.addfile(item, stream)


def check_packages(directory):
    # Only owner-built archives reach this step. Verify the desktop files
    # against the actual binaries, desktop entries, icons and user service.
    check_package = runpy.run_path(str(ROOT / "scripts/test-gateway.py"))["check_package"]
    for name in packages():
        if name.startswith("phone-mcp-gateway"):
            with tempfile.TemporaryDirectory() as tmp:
                check_package(directory / name, Path(tmp))
        elif name.endswith(".tar.gz"):
            arch = name.removesuffix(".tar.gz").split("-")[-1]
            binaries = ROOT / "target" / (arch + "-unknown-linux-musl") / "release"
            files = [binaries / "phone-mcp-ctl", binaries / "phone-mcp-proxy", ROOT / "packaging/termux/setup.sh"]
            with tarfile.open(directory / name) as archive:
                require(archive.getnames() == [p.name for p in files], "Unexpected mobile client files")
                for item, src in zip(archive, files, strict=True):
                    require(item.isfile() and item.mode == (0o644 if src.suffix else 0o755),
                            "Unexpected mobile client permissions")
                    with archive.extractfile(item) as stream:
                        require(stream.read() == src.read_bytes(), "Stale mobile client")


def inputs():
    return [*packages(), ANDROID, *INSTALL_NOTES]


def metadata(directory, commit, pins):
    return {
        "version": VERSION,
        "commit": commit,
        "android_version_code": 1,
        "apk_signer_sha256": pins,
        "files": {name: {"sha256": digest(directory / name), "bytes": (directory / name).stat().st_size}
                  for name in inputs()},
    }


def checksums(directory):
    return "".join(f"{digest(directory / name)}  {name}\n" for name in sorted(inputs() + ["manifest.json"]))


def signing_key(commit):
    key = output("git", "log", "-1", "--format=%GP", commit)
    require(re.fullmatch("[A-F0-9]{40,64}", key), "Expected a GPG-signed commit")
    run("git", "verify-commit", commit)
    return key


def verify(directory, commit, pins, signed=False):
    names = set(inputs() + ["manifest.json", "SHA256SUMS"])
    if signed:
        names.add("SHA256SUMS.asc")
    require(not directory.is_symlink() and {p.name for p in directory.iterdir()} == names,
            "Unexpected or missing release files")
    for name in names:
        path = directory / name
        require(path.is_file() and not path.is_symlink() and path.stat().st_size, "Invalid release file")
    if signed:
        signature = output("gpg", "--status-fd=1", "--verify", directory / "SHA256SUMS.asc",
                           directory / "SHA256SUMS")
        signers = [line.split()[-1] for line in signature.splitlines() if line.startswith("[GNUPG:] VALIDSIG ")]
        require(signers == [signing_key(commit)], "Checksums must be signed by the release commit signer")
    require((directory / "SHA256SUMS").read_text() == checksums(directory), "Checksum mismatch")
    require(json.loads((directory / "manifest.json").read_bytes()) == metadata(directory, commit, pins),
            "Release metadata mismatch")
    for name in packages():
        if name.endswith(".sha256"):
            package = name.removesuffix(".sha256")
            require((directory / name).read_text() == f"{digest(directory / package)}  {package}\n",
                    "Termux checksum mismatch")
    check_android(directory / ANDROID, pins)
    return sorted(names)


def assemble(directory, commit, pins):
    check_daemon()
    require(local_signers() == pins, "Signing identities changed during build")
    run(sys.executable, "scripts/check-apks.py")
    for name in packages():
        src = PACKAGES / name
        require(src.is_file() and not src.is_symlink(), f"Invalid package {name}")
        shutil.copyfile(src, directory / name)
    check_packages(directory)
    android_archive(directory / ANDROID)
    for name in INSTALL_NOTES:
        shutil.copyfile(ROOT / "packaging/release" / name, directory / name)
    (directory / "manifest.json").write_text(json.dumps(metadata(directory, commit, pins),
                                                       indent=2, sort_keys=True) + "\n")
    (directory / "SHA256SUMS").write_text(checksums(directory))
    verify(directory, commit, pins)


def clean_commit():
    require(not output("git", "status", "--porcelain=v1", "--untracked-files=normal"),
            "Use a clean working tree")
    return output("git", "rev-parse", "HEAD")


def build(destination, commit, pins):
    require(not destination.exists(), "Use a new output directory")
    signer = signing_key(commit)
    run(sys.executable, "scripts/prepare-r8.py")
    for project in ("phone-vd-host", "phone-bridge"):
        run(sys.executable, f"{project}/build.py")
    run("./scripts/build-android.sh")
    run("./scripts/package-linux.sh")
    run("./scripts/package-linux.sh", "--with-view")
    run("./scripts/package-linux.sh", "--with-view", "--arch")
    for arch in ("aarch64", "x86_64"):
        run("./scripts/package-termux.sh", arch)
    require(clean_commit() == commit, "Source changed during the build")
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as tmp:
        stage = Path(tmp)
        assemble(stage, commit, pins)
        run("gpg", "--local-user", signer, "--armor", "--detach-sign", stage / "SHA256SUMS")
        verify(stage, commit, pins, signed=True)
        require(clean_commit() == commit, "Source changed during signing")
        stage.rename(destination)
    print(destination)


def draft(directory, commit, pins):
    tag = "refs/tags/" + TAG
    run("git", "verify-tag", tag)
    require(output("git", "rev-parse", tag + "^{commit}") == commit, "Tag is not at HEAD")
    repo = re.fullmatch(r"(?:https://github\.com/|git@github\.com:)([\w.-]+/[\w.-]+?)(?:\.git)?",
                        output("git", "remote", "get-url", "origin"))
    require(repo, "Expected the GitHub origin")
    remote = output("git", "ls-remote", "--refs", "origin", tag)
    require(remote == output("git", "rev-parse", tag) + "\t" + tag, "Remote signed tag mismatch")
    names = verify(directory, commit, pins, signed=True)
    run("gh", "release", "create", TAG, "--repo", "github.com/" + repo[1], "--draft", "--verify-tag",
        "--title", "Prism " + VERSION, "--notes-file", directory / "INSTALL.md",
        *(directory / name for name in names))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("check-daemon", "build", "verify", "draft"))
    parser.add_argument("--directory", type=Path, default=ROOT / "target/releases" / TAG)
    args = parser.parse_args()
    require(__debug__, "Do not use -O for release checks")
    if args.action == "check-daemon":
        return check_daemon()
    require(not os.environ.get("CI"), "Release signing and staging stay on the owner's machine")
    commit, pins = clean_commit(), local_signers()
    directory = args.directory.absolute()
    if args.action == "build":
        build(directory, commit, pins)
    elif args.action == "verify":
        verify(directory, commit, pins, signed=True)
        print(f"Verified {TAG} at {commit}")
    else:
        draft(directory, commit, pins)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        raise SystemExit(str(error)) from error
