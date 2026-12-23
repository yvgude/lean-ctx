#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Print the `--features` list a test run builds with.

Every feature of every default workspace member, except those that enable
`no-jail` directly or through other features. `no-jail` compiles PathJail
and its tests out, so a test run with `--all-features` never tests the jail.
The list is derived from the Cargo manifests, the same rule as GitLab's
`scripts/ci/mr_quick.py --print-test-features`. It refuses to print anything
when the rule no longer holds: no such feature, or a dependency that always
turns it on.

    cargo test --features "$(python3 ../.github/scripts/test_features.py)"   # from rust/
"""

from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys

UNTESTED_FEATURES = {"no-jail"}
RUST = Path(__file__).resolve().parents[2] / "rust"


def metadata() -> dict:
    return json.loads(subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        check=True, stdout=subprocess.PIPE, encoding="utf-8", cwd=RUST).stdout)


def untested(packages: list[dict]) -> set[str]:
    """`package/feature` nodes that enable an UNTESTED_FEATURES feature, directly
    or through other features of any workspace package."""
    names = {p["name"] for p in packages}
    edges: dict[str, set[str]] = {}
    for p in packages:
        for feature, values in p["features"].items():
            out = edges.setdefault(f"{p['name']}/{feature}", set())
            for value in values:
                if value.startswith("dep:"):
                    continue
                if "/" in value:
                    dep, sub = value.split("/", 1)
                    dep = dep.rstrip("?")
                    if dep in names:
                        out.add(f"{dep}/{sub}")
                else:
                    out.add(f"{p['name']}/{value}")
    bad = {n for n in edges if n.split("/", 1)[1] in UNTESTED_FEATURES}
    changed = True
    while changed:
        changed = False
        for node, outs in edges.items():
            if node not in bad and outs & bad:
                bad.add(node)
                changed = True
    return bad


def test_features(meta: dict) -> str:
    packages = meta["packages"]
    bad = untested(packages)
    if not bad:
        raise SystemExit(f"test_features: no package has a feature {sorted(UNTESTED_FEATURES)}; "
                         "if it was renamed, update UNTESTED_FEATURES")
    always = sorted(f"{p['name']} -> {d['name']}" for p in packages for d in p["dependencies"]
                    if any(f"{d['name']}/{f}" in bad for f in d["features"]))
    always += sorted(n for n in bad if n.endswith("/default"))
    if always:
        raise SystemExit(f"test_features: always compiled without the path jail: {', '.join(always)}")
    selected = set(meta["workspace_default_members"])
    return ",".join(f"{p['name']}/{f}"
                    for p in sorted(packages, key=lambda p: p["name"]) if p["id"] in selected
                    for f in sorted(p["features"])
                    if f != "default" and f"{p['name']}/{f}" not in bad)


if __name__ == "__main__":
    # No line end: `$(...)` in Git Bash on Windows would keep the "\r" of "\r\n".
    sys.stdout.write(test_features(metadata()))
