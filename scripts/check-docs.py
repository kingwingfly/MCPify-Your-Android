#!/usr/bin/env python3
"""Validate repository links and the standalone Android handbook without building APKs."""
from pathlib import Path
import re
from urllib.parse import unquote

from release import GUIDES, ROOT, offline_docs

BLOB = "https://github.com/kingwingfly/MCPify-Your-Android/blob/main/"
FENCE = re.compile(r"^```[^\n]*\n(.*?)^```[ \t]*$", re.M | re.S)
LINK = re.compile(r'\]\(([^)\s]+)\)|(?:href|src)="([^"]+)"')


def anchors(document):
    for title in re.findall(r"^#+ (.+)$", document, re.M):
        yield re.sub(r"[^\w -]", "", title.lower()).replace(" ", "-")


def main():
    sources = set(ROOT.glob("*.md"))
    for directory in ["docs/guide", "docs/decisions", "docs/reference", "docs/development", "packaging"]:
        sources.update((ROOT / directory).rglob("*.md"))
    errors = []
    for language in ("zh", "en"):
        folder = ROOT / "docs/guide" / language
        names = {p.stem for p in folder.glob("*.md")} - {"index"}
        if names != set(GUIDES):
            errors.append(f"{language} guide mismatch: {names ^ set(GUIDES)}")
    offline = {ROOT / path for path in offline_docs()}
    for path in offline:
        if not path.is_file() or path.is_symlink():
            errors.append(f"Missing or unsafe archive member: {path.relative_to(ROOT)}")

    for file in sorted(sources):
        name = file.relative_to(ROOT)
        contents = file.read_text()
        body = FENCE.sub("", contents)
        if "```" in body:
            errors.append(f"{name}: unclosed code block")
        if any(suffix != "Android" for suffix in re.findall(r"MCPify-Your-([A-Za-z]+)", contents)):
            errors.append(f"{name}: obsolete repository name")
        for match in LINK.finditer(body):
            url = unquote(match[1] or match[2])
            internal = url.startswith(BLOB)
            if not internal and url.startswith(("https://", "http://", "mailto:")):
                continue
            path, _, anchor = url.removeprefix(BLOB).partition("#")
            target = ((ROOT if internal else file.parent) / path).resolve() if path else file
            if not target.is_relative_to(ROOT) or not target.exists():
                errors.append(f"{name}: missing {url}")
            elif file in offline and not internal and target not in offline:
                errors.append(f"{name}: missing from Android archive: {url}")
            elif anchor and target.suffix == ".md" and anchor not in anchors(FENCE.sub("", target.read_text())):
                errors.append(f"{name}: unknown heading {url}")
    if errors:
        raise SystemExit("\n".join(errors))
    print(f"Checked {len(sources)} Markdown files, {len(GUIDES)} bilingual guide pairs and {len(offline)} offline files")


if __name__ == "__main__":
    main()
