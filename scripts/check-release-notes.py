#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Fail closed when the release notes of the next tag cannot be extracted.

The release workflow (`.github/workflows/release.yml`, step `notes`) takes the
GitHub release body from CHANGELOG.md: the lines after `## [<version>]` up to
the heading of the last published release, `## [<previous>]`. When that
heading is missing, the extraction runs to the end of the changelog; v3.12.13
(run 47353453060) failed that way at "Create GitHub Release (draft)" with
"Argument list too long" after every binary was built. Run it before the cut:

    python3 scripts/check-release-notes.py --tags-remote github

The version is the engine version in rust/Cargo.toml; the previous release is
the highest `vX.Y.Z` tag below it (the workflow asks GitHub for the last
published release, which is that tag whenever releases go out in order).
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

SEMVER_RE = re.compile(r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)")
VERSION_RE = re.compile(r'^version\s*=\s*"([^"]+)"', re.MULTILINE)
# A body above this does not fit a GitHub release (125 000 characters) nor,
# far earlier, a sane changelog section; the 3.12.13 accident was 1.3 MB.
MAX_NOTES_BYTES = 64 * 1024


class NotesError(Exception):
    pass


def git(root: Path, *args: str) -> str:
    result = subprocess.run(["git", *args], cwd=root, capture_output=True, text=True)
    if result.returncode != 0:
        raise NotesError(f"git {' '.join(args)} failed: {result.stderr.strip()}")
    return result.stdout


def engine_version(root: Path) -> str:
    text = (root / "rust" / "Cargo.toml").read_text(encoding="utf-8")
    start = text.find("[package]")
    if start < 0:
        raise NotesError("rust/Cargo.toml has no [package] section")
    end = text.find("\n[", start + 1)
    match = VERSION_RE.search(text[start : end if end > 0 else len(text)])
    if match is None or SEMVER_RE.fullmatch(match.group(1)) is None:
        raise NotesError("rust/Cargo.toml has no X.Y.Z [package] version")
    return match.group(1)


def release_tags(root: Path, remote: str | None) -> list[str]:
    if remote is None:
        return git(root, "tag", "--list", "v*").split()
    names = []
    for line in git(root, "ls-remote", "--tags", "--refs", remote, "refs/tags/v*").splitlines():
        ref = line.split("\t")[-1]
        names.append(ref.removeprefix("refs/tags/"))
    return names


def key(version: str) -> tuple[int, int, int]:
    match = SEMVER_RE.fullmatch(version)
    assert match is not None
    return (int(match.group(1)), int(match.group(2)), int(match.group(3)))


def previous_version(version: str, tags: list[str]) -> str:
    older = [
        name[1:]
        for name in tags
        if name.startswith("v") and SEMVER_RE.fullmatch(name[1:]) and key(name[1:]) < key(version)
    ]
    if not older:
        raise NotesError(f"no vX.Y.Z release tag below v{version}")
    return max(older, key=key)


def extract(changelog: str, current: str, previous: str) -> str:
    """The workflow's awk: after `## [current]`, up to `## [previous]`."""
    lines = changelog.splitlines()
    try:
        start = next(i for i, line in enumerate(lines) if line.startswith(f"## [{current}]"))
    except StopIteration:
        raise NotesError(f"CHANGELOG.md has no `## [{current}]` section") from None
    for end in range(start + 1, len(lines)):
        if lines[end].startswith(f"## [{previous}]"):
            notes = "\n".join(lines[start + 1 : end]).strip()
            if not notes:
                raise NotesError(f"the `## [{current}]` section is empty")
            size = len(notes.encode("utf-8"))
            if size > MAX_NOTES_BYTES:
                raise NotesError(f"the `## [{current}]` notes are {size} bytes (limit {MAX_NOTES_BYTES})")
            return notes
    raise NotesError(
        f"CHANGELOG.md has no `## [{previous}]` heading below `## [{current}]`: the release notes "
        f"would run to the end of the changelog; keep the published {previous} section"
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=Path("."))
    parser.add_argument("--tags-remote", help="list release tags on this remote instead of locally")
    parser.add_argument("--previous", help="the last published version (default: highest tag below)")
    args = parser.parse_args(argv)
    root = args.root.resolve()
    try:
        current = engine_version(root)
        previous = args.previous or previous_version(current, release_tags(root, args.tags_remote))
        notes = extract((root / "CHANGELOG.md").read_text(encoding="utf-8"), current, previous)
    except NotesError as error:
        print(f"release notes: {error}", file=sys.stderr)
        return 1
    lines = notes.count("\n") + 1
    print(f"release notes: v{current} since v{previous}: {lines} lines, {len(notes.encode('utf-8'))} bytes")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
