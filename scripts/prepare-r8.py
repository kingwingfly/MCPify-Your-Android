#!/usr/bin/env python3
"""Fetch the shared D8 jar once and verify it before each APK build."""
import hashlib
import os
from pathlib import Path
import tempfile
import urllib.request

VERSION = "8.9.35"
URL = f"https://storage.googleapis.com/r8-releases/raw/{VERSION}/r8.jar"
SHA256 = "e93ac1c06e99ae5dbdcc835bd97bae406f2b4140be3daa523ef71e5a548927fc"
JAR = Path(__file__).resolve().parents[1] / ".cache" / "r8.jar"


def verify(path):
    digest = hashlib.sha256()
    with path.open("rb") as src:
        for chunk in iter(lambda: src.read(1024 * 1024), b""):
            digest.update(chunk)
    if digest.hexdigest() != SHA256:
        raise SystemExit(f"Unexpected R8 checksum. Move {path} aside and retry with R8 {VERSION}.")


if __name__ == "__main__":
    JAR.parent.mkdir(parents=True, exist_ok=True)
    if JAR.exists():
        verify(JAR)
    else:
        with tempfile.NamedTemporaryFile(dir=JAR.parent, delete=False) as dst:
            tmp = Path(dst.name)
            try:
                with urllib.request.urlopen(URL, timeout=120) as src:
                    for chunk in iter(lambda: src.read(1024 * 1024), b""):
                        dst.write(chunk)
                dst.close()
                verify(tmp)
                os.replace(tmp, JAR)
            finally:
                tmp.unlink(missing_ok=True)
