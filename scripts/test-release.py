#!/usr/bin/env python3
"""Exercise the exact owner-built artifacts offline. No tags, signing or uploads."""
from pathlib import Path
import subprocess
import tarfile
import tempfile
from unittest.mock import patch

import release


def rejected(action, why):
    try:
        action()
    except ValueError as error:
        if why not in str(error):
            raise
        return
    raise RuntimeError("Check did not reject " + why)


def exercise(root):
    pins = release.local_signers()
    commit = "a" * 40
    release.assemble(root, commit, pins)
    with tarfile.open(root / release.ANDROID) as bundle:
        names = set(bundle.getnames())
        if "artwork/connections.svg" not in names:
            raise RuntimeError("Missing offline connection diagram")
        for locale in ("zh", "en"):
            for page in ("overview", "start", "termux", "root", "shell"):
                if f"docs/guide/{locale}/{page}.md" not in names:
                    raise RuntimeError("Missing offline installation instructions")
        if any("node_modules/" in name or ".vitepress/" in name for name in names):
            raise RuntimeError("Unexpected website files")
    for name in ("INSTALL.md", "INSTALL.en.md"):
        if (root / name).read_bytes() != (release.ROOT / "packaging/release" / name).read_bytes():
            raise RuntimeError("Unexpected installation notes")
    subprocess.run(["sha256sum", "--check", "--strict", "SHA256SUMS"], cwd=root, check=True)
    rejected(lambda: release.verify(root, "b" * 40, pins), "metadata mismatch")
    rejected(lambda: release.check_android(root / release.ANDROID, {**pins, "phone-bridge": "0" * 64}),
             "Unexpected APK signer")
    extra = root / "profile.toml"
    extra.write_text("synthetic")
    rejected(lambda: release.verify(root, commit, pins), "Unexpected or missing")
    extra.unlink()
    sums = root / "SHA256SUMS"
    sums.write_bytes(sums.read_bytes() + b"\n")
    rejected(lambda: release.verify(root, commit, pins), "Checksum mismatch")
    sums.write_text(release.checksums(root))
    # Exercise the draft command with a fake origin and no network-capable subprocess.
    ref = "refs/tags/" + release.TAG
    answers = [commit, "git@github.com:owner/project.git", "tag\t" + ref, "tag"]
    with patch.object(release, "run") as run, patch.object(release, "output", side_effect=answers), \
            patch.object(release, "verify", return_value=["SHA256SUMS.asc"]) as verify:
        release.draft(root, commit, pins)
        verify.assert_called_once_with(root, commit, pins, signed=True)
        expected = ("gh", "release", "create", release.TAG, "--repo", "github.com/owner/project",
                    "--draft", "--verify-tag", "--title", "Prism " + release.VERSION,
                    "--notes-file", root / "INSTALL.md", root / "SHA256SUMS.asc")
        if [call.args for call in run.call_args_list] != [("git", "verify-tag", ref), expected]:
            raise RuntimeError("Unexpected release side effects")
    with patch.object(release, "run") as run, patch.object(release, "output", side_effect=[commit, answers[1], "", "tag"]):
        rejected(lambda: release.draft(root, commit, pins), "Remote signed tag mismatch")
        run.assert_called_once_with("git", "verify-tag", ref)
    print("PASS  Release contents, versions, signers, changed files, missing remote tag and dry-run draft")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        exercise(Path(tmp))
