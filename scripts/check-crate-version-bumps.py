#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Fail closed when a published crate changed since the last release tag but kept its version.

crates.io never replaces a published version. A workspace crate whose packaged
files changed since the previous release, but whose `[package] version` did
not move, is either skipped by the publish job (`already published`) or makes
every crate above it fail to compile against the stale registry copy. That is
how 3.12.8 missed crates.io (rc4-320: lean-ctx-protocol had 67 changed files
and stayed at 0.8.0). Run this before tagging and again in the tag's release
gate:

    python3 scripts/check-crate-version-bumps.py --tag vX.Y.Z

The base is the highest `v*` release tag below `--tag` (or `--base REF`). The
comparison is a tree diff between base and `--head`, so a tag that lives on a
release branch works as a base for main as well.

`--candidate` derives the tag from the head itself (v + the engine version in
`<workspace>/Cargo.toml`), for a release rehearsal before anything is tagged.
When that tag already exists the head is past it, so it becomes the base.
"""

from __future__ import annotations

import argparse
import fnmatch
import json
import posixpath
import re
import subprocess
import sys
from pathlib import Path, PurePosixPath
from typing import Any

SEMVER_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    # One alternative per identifier ("0" is already in the class), so no input backtracks.
    r"(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$"
)
# A TOML table header line; matched per line, so no input can make it backtrack.
TABLE_HEADER_RE = re.compile(r"\[[^\]]+\]")
VERSION_RE = re.compile(r'^version\s*=\s*"([^"]+)"\s*(?:#.*)?$', re.MULTILINE)
WORKSPACE_VERSION_RE = re.compile(
    r"^version(?:\.workspace\s*=\s*true|\s*=\s*\{\s*workspace\s*=\s*true\s*\})", re.MULTILINE
)
LIST_RE_TEMPLATE = r"^{key}\s*=\s*\[([^\]]*)\]"


class GuardError(Exception):
    """The guard cannot decide; the release must stop (fail closed)."""


def git(root: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", *args], cwd=root, check=False, capture_output=True, text=True
    )
    if result.returncode != 0:
        raise GuardError(f"git {' '.join(args)} failed: {result.stderr.strip()}")
    return result.stdout


def semver_key(version: str) -> tuple[Any, ...]:
    match = SEMVER_RE.fullmatch(version)
    if match is None:
        raise GuardError(f"{version!r} is not strict SemVer")
    major, minor, patch, pre = match.groups()
    # A release sorts after its pre-releases; pre-release identifiers compare
    # numerically when numeric, else lexically (SemVer 2.0.0 §11).
    pre_key: tuple[Any, ...] = (1,)
    if pre is not None:
        pre_key = (0, *((0, int(p), "") if p.isdigit() else (1, 0, p) for p in pre.split(".")))
    return (int(major), int(minor), int(patch), pre_key)


def remote_tags(root: Path, remote: str) -> list[str]:
    listing = git(root, "ls-remote", "--tags", "--refs", remote, "refs/tags/v*")
    names = []
    for line in listing.splitlines():
        parts = line.split("\t")
        if len(parts) != 2 or not parts[1].startswith("refs/tags/"):
            raise GuardError(f"unexpected ls-remote line: {line!r}")
        names.append(parts[1][len("refs/tags/") :])
    return names


def fetch_tag(root: Path, remote: str, name: str) -> None:
    # A tree diff needs only the tag's tip, not its history.
    git(root, "fetch", "--depth=1", "--no-tags", "--quiet", remote, f"+refs/tags/{name}:refs/tags/{name}")


def candidate_base(root: Path, workspace: Path, head: str, names: list[str]) -> str:
    """The base for the release `head` would become: its own tag when that
    already exists (the head is past it), else the highest tag below it."""
    manifest = (workspace / "Cargo.toml").relative_to(root).as_posix()
    tag = "v" + manifest_version(git(root, "show", f"{head}:{manifest}"), f"{head}:{manifest}")
    return tag if tag in names else previous_tag(root, tag, names)


def previous_tag(root: Path, tag: str, names: list[str] | None = None) -> str:
    if not tag.startswith("v"):
        raise GuardError(f"release tag {tag!r} must start with v")
    target = semver_key(tag[1:])
    candidates = []
    if names is None:
        names = git(root, "tag", "--list", "v*").split()
    for name in names:
        if SEMVER_RE.fullmatch(name[1:]) is None:
            continue
        key = semver_key(name[1:])
        if key < target:
            candidates.append((key, name))
    if not candidates:
        raise GuardError(f"no release tag below {tag}; pass --base explicitly")
    return max(candidates)[1]


def manifest_section(text: str, label: str) -> str:
    lines = text.splitlines(keepends=True)
    start = next((i for i, line in enumerate(lines) if line.rstrip() == "[package]"), None)
    if start is None:
        raise GuardError(f"{label} has no [package] section")
    end = next(
        (i for i in range(start + 1, len(lines)) if TABLE_HEADER_RE.match(lines[i])),
        len(lines),
    )
    return "".join(lines[start + 1 : end])


def manifest_version(text: str, label: str) -> str:
    package = manifest_section(text, label)
    if WORKSPACE_VERSION_RE.search(package):
        raise GuardError(f"{label}: version.workspace is not supported by this guard")
    match = VERSION_RE.search(package)
    if match is None:
        raise GuardError(f"{label} has no [package] version")
    semver_key(match.group(1))
    return match.group(1)


def manifest_list(text: str, key: str, label: str) -> list[str]:
    package = manifest_section(text, label)
    match = re.search(LIST_RE_TEMPLATE.format(key=key), package, re.MULTILINE)
    if match is None:
        return []
    return re.findall(r'"([^"]*)"', match.group(1))


def outside_readme(text: str, label: str, crate_dir: str) -> str | None:
    """Repo path of a `readme` that cargo packages from outside the crate directory."""
    match = re.search(r'^readme\s*=\s*"([^"]+)"', manifest_section(text, label), re.MULTILINE)
    if match is None:
        return None
    joined = posixpath.normpath(posixpath.join(crate_dir or ".", match.group(1)))
    if joined.startswith("../") or joined == "..":
        raise GuardError(f"{label}: readme {match.group(1)!r} points outside the repository")
    inside = crate_dir == "" or joined.startswith(f"{crate_dir}/")
    return None if inside else joined


def pattern_matches(pattern: str, relative: str) -> bool:
    pattern = pattern.lstrip("/")
    if pattern.endswith("/"):
        return relative.startswith(pattern)
    if fnmatch.fnmatchcase(relative, pattern):
        return True
    return relative.startswith(pattern.rstrip("/") + "/")


def packaged(relative: str, include: list[str], exclude: list[str]) -> bool:
    if relative == "Cargo.toml":
        return True
    if include:
        return any(pattern_matches(p, relative) for p in include)
    return not any(pattern_matches(p, relative) for p in exclude)


def publishable_members(workspace: Path) -> list[dict[str, Any]]:
    result = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=workspace,
        check=False,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        raise GuardError(result.stderr.strip() or "cargo metadata failed")
    metadata = json.loads(result.stdout)
    members = set(metadata.get("workspace_members") or [])
    packages = [p for p in metadata.get("packages") or [] if p.get("id") in members]
    if not packages:
        raise GuardError("cargo metadata returned no workspace members")
    out = []
    for package in packages:
        publish = package.get("publish", "missing")
        if publish == "missing":
            raise GuardError(f"cargo metadata package {package.get('name')} has no publish field")
        if publish is None or (isinstance(publish, list) and "crates-io" in publish):
            out.append(package)
    return sorted(out, key=lambda p: p["name"])


def nested_packages(root: Path, revs: list[str], crate_dir: str) -> set[str]:
    """Directories below the crate that hold their own Cargo.toml (cargo skips them)."""
    nested: set[str] = set()
    prefix = f"{crate_dir}/" if crate_dir else ""
    for rev in revs:
        listing = git(root, "ls-tree", "-r", "--name-only", rev, "--", crate_dir or ".")
        for path in listing.splitlines():
            relative = PurePosixPath(path[len(prefix) :])
            if relative.name == "Cargo.toml" and str(relative.parent) != ".":
                nested.add(f"{relative.parent}/")
    return nested


def show(root: Path, rev: str, path: str) -> str | None:
    result = subprocess.run(
        ["git", "show", f"{rev}:{path}"], cwd=root, check=False, capture_output=True, text=True
    )
    if result.returncode == 0:
        return result.stdout
    exists = subprocess.run(
        ["git", "cat-file", "-e", f"{rev}:{path}"], cwd=root, check=False, capture_output=True
    )
    if exists.returncode != 0:
        return None
    raise GuardError(f"cannot read {rev}:{path}: {result.stderr.strip()}")


def check(root: Path, workspace: Path, base: str, head: str) -> list[str]:
    for rev in (base, head):
        git(root, "rev-parse", "--verify", "--quiet", f"{rev}^{{commit}}")
    top = Path(git(root, "rev-parse", "--show-toplevel").strip()).resolve()
    errors: list[str] = []
    for package in publishable_members(workspace):
        manifest = Path(package["manifest_path"]).resolve()
        crate_dir = manifest.parent.relative_to(top).as_posix()
        crate_dir = "" if crate_dir == "." else crate_dir
        manifest_rel = f"{crate_dir}/Cargo.toml" if crate_dir else "Cargo.toml"
        name = package["name"]
        base_text = show(root, base, manifest_rel)
        if base_text is None:
            continue  # new crate: its first version is not on crates.io yet
        head_text = show(root, head, manifest_rel)
        if head_text is None:
            raise GuardError(f"{name}: {head}:{manifest_rel} is missing")
        head_version = manifest_version(head_text, f"{head}:{manifest_rel}")
        base_version = manifest_version(base_text, f"{base}:{manifest_rel}")
        include = manifest_list(head_text, "include", manifest_rel)
        exclude = manifest_list(head_text, "exclude", manifest_rel)
        nested = nested_packages(root, [base, head], crate_dir)
        diff = git(root, "diff", "--name-only", "--no-renames", base, head, "--", crate_dir or ".")
        changed = []
        prefix = f"{crate_dir}/" if crate_dir else ""
        for path in diff.splitlines():
            relative = path[len(prefix) :]
            if any(relative.startswith(n) for n in nested):
                continue
            if packaged(relative, include, exclude):
                changed.append(relative)
        readme = outside_readme(head_text, manifest_rel, crate_dir)
        if readme is not None and git(root, "diff", "--name-only", base, head, "--", readme).strip():
            changed.append(readme)
        if not changed:
            continue
        if semver_key(head_version) == semver_key(base_version):
            sample = ", ".join(changed[:3]) + (", …" if len(changed) > 3 else "")
            errors.append(
                f"{name} {head_version}: {len(changed)} packaged file(s) changed since "
                f"{base} ({sample}) but the version was not bumped; bump {manifest_rel} "
                "and every version requirement on it before tagging"
            )
        elif semver_key(head_version) < semver_key(base_version):
            errors.append(
                f"{name}: version went back from {base_version} ({base}) to {head_version}"
            )
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument("--tag", help="release tag being cut, e.g. v3.12.9")
    target.add_argument("--base", help="compare against this ref instead of the previous tag")
    target.add_argument(
        "--candidate",
        action="store_true",
        help="derive the tag from the head's engine version (release rehearsal)",
    )
    parser.add_argument(
        "--fetch-base",
        metavar="REMOTE",
        help="list the remote's v* tags and fetch only the chosen base tag (with --base: fetch that tag)",
    )
    parser.add_argument("--head", default="HEAD")
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("--workspace", type=Path, default=None, help="default: <root>/rust")
    args = parser.parse_args(argv)
    root = args.root.resolve()
    workspace = (args.workspace or root / "rust").resolve()
    try:
        if args.base:
            base = args.base
            if args.fetch_base:
                if not args.base.startswith("v"):
                    raise GuardError("--fetch-base with --base needs a release tag (v*)")
                fetch_tag(root, args.fetch_base, base)
        elif args.candidate:
            names = remote_tags(root, args.fetch_base) if args.fetch_base else git(root, "tag", "--list", "v*").split()
            base = candidate_base(root, workspace, args.head, names)
            if args.fetch_base:
                fetch_tag(root, args.fetch_base, base)
        elif args.fetch_base:
            base = previous_tag(root, args.tag, remote_tags(root, args.fetch_base))
            fetch_tag(root, args.fetch_base, base)
        else:
            base = previous_tag(root, args.tag)
        errors = check(root, workspace, base, args.head)
    except (GuardError, OSError, ValueError) as exc:
        print(f"crate version guard failed: {exc}", file=sys.stderr)
        return 2
    if errors:
        print(f"crate version guard: unbumped crates since {base}:", file=sys.stderr)
        for error in errors:
            print(f"- {error}", file=sys.stderr)
        return 1
    print(f"crate version guard: every changed crate was bumped since {base}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
