#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Fail when .github/workflows/release-probe.yml drifts from release.yml.

The probe builds only the aarch64-unknown-linux-musl release target, early, so
an out-of-memory release build shows on main instead of burning a tag
(v3.12.12). It is only worth something while it builds exactly what the
release builds:

* its matrix is release.yml's aarch64-musl row, handed over at run time
  (`--github-output` writes it as the `matrix` output of the sync job);
* every build step it mirrors equals release.yml's build step of that name;
* it can publish nothing: `contents: read`, no secrets, no upload or release
  steps, and the dependency cache is restored but never saved.

Requires PyYAML (the workflow installs a pinned copy).
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

import yaml

ROOT = Path(__file__).resolve().parents[1]
RELEASE = ".github/workflows/release.yml"
PROBE = ".github/workflows/release-probe.yml"
TARGET = "aarch64-unknown-linux-musl"
MATRIX_EXPR = "${{ fromJSON(needs.sync.outputs.matrix) }}"

# Build steps the probe mirrors; each must equal release.yml's step verbatim.
MIRRORED = (
    "Install Rust toolchain",
    "Configure optional production runtime channel",
    "Add swap",
    "Install musl tools",
    "Build jemalloc (Windows GNU target)",
    "Build",
    "Binary size budget",
)
# Unnamed steps mirrored by their action (rust-cache differs only in save-if).
MIRRORED_ACTIONS = ("actions/setup-python@", "Swatinem/rust-cache@")
# Probe-only steps that cannot publish anything.
PROBE_ONLY = ("Peak memory",)
FORBIDDEN_TEXT = ("secrets.", "upload-artifact", "download-artifact", "gh release",
                  "softprops/action-gh-release", "id-token")


def load(root: Path, rel: str) -> dict:
    with open(root / rel, encoding="utf-8") as handle:
        return yaml.safe_load(handle)


def release_row(release: dict) -> dict:
    rows = [row for row in release["jobs"]["build"]["strategy"]["matrix"]["include"]
            if row.get("target") == TARGET and "artifact" not in row]
    if len(rows) != 1:
        raise SystemExit(f"{RELEASE}: expected one build row for {TARGET}, found {len(rows)}")
    return rows[0]


def check(root: Path) -> tuple[list[str], dict]:
    release, probe = load(root, RELEASE), load(root, PROBE)
    row = release_row(release)
    build = release["jobs"]["build"]
    errors: list[str] = []

    if probe.get("permissions") != {"contents": "read"}:
        errors.append("probe permissions must be exactly {contents: read}")
    if probe.get("env", {}).get("CARGO_BUILD_JOBS") != release.get("env", {}).get("CARGO_BUILD_JOBS"):
        errors.append("workflow env CARGO_BUILD_JOBS differs from release.yml")
    text = (root / PROBE).read_text(encoding="utf-8")
    for needle in FORBIDDEN_TEXT:
        if needle in text:
            errors.append(f"probe must not reference {needle!r}")

    job = probe.get("jobs", {}).get("probe")
    if not job:
        return errors + ["probe has no `probe` job"], row
    if job.get("runs-on") != build.get("runs-on"):
        errors.append(f"runs-on {job.get('runs-on')!r} differs from release.yml {build.get('runs-on')!r}")
    if job.get("strategy", {}).get("matrix") != {"include": MATRIX_EXPR}:
        errors.append(f"probe matrix must be `include: {MATRIX_EXPR}` (release.yml's row)")

    release_steps = {step["name"]: step for step in build["steps"] if "name" in step}
    probe_steps = job.get("steps", [])
    seen = set()
    for step in probe_steps:
        name, uses = step.get("name"), str(step.get("uses", ""))
        if name in MIRRORED:
            seen.add(name)
            if step != release_steps.get(name):
                errors.append(f"step {name!r} differs from release.yml")
        elif name in PROBE_ONLY:
            if "uses" in step:
                errors.append(f"probe-only step {name!r} must not use an action")
        elif name is None and uses.startswith("actions/checkout@"):
            if step.get("with", {}).get("persist-credentials") is not False:
                errors.append("checkout must set persist-credentials: false")
        elif name is None and uses.startswith(MIRRORED_ACTIONS):
            ref = next((s for s in build["steps"] if s.get("uses") == uses), None)
            if ref is None:
                errors.append(f"{uses} is not used by release.yml's build job")
                continue
            ours, theirs = dict(step.get("with", {})), dict(ref.get("with", {}))
            if uses.startswith("Swatinem/rust-cache@"):
                if ours.pop("save-if", None) is not False:
                    errors.append("rust-cache must set save-if: false (the cache stays release.yml's)")
                theirs.pop("save-if", None)
            if {**step, "with": ours} != {**ref, "with": theirs}:
                errors.append(f"step {uses} differs from release.yml")
        else:
            errors.append(f"unexpected probe step {name or uses!r}")
    for name in MIRRORED:
        if name not in seen:
            errors.append(f"probe lacks release.yml step {name!r}")
    order = [s.get("name") for s in probe_steps if s.get("name") in MIRRORED]
    if order != [s.get("name") for s in build["steps"] if s.get("name") in MIRRORED]:
        errors.append("mirrored steps are not in release.yml's order")
    return errors, row


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--github-output", type=Path,
                        help="append `matrix=<release.yml's row as JSON>` to this file")
    args = parser.parse_args()
    errors, row = check(args.root)
    if errors:
        for error in errors:
            print(f"release-probe drift: {error}", file=sys.stderr)
        return 1
    matrix = json.dumps([row], sort_keys=True, separators=(",", ":"))
    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as handle:
            handle.write(f"matrix={matrix}\n")
    print(f"release-probe matches release.yml ({TARGET}): {matrix}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
