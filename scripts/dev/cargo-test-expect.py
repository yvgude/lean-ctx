#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Run `cargo test` / `cargo nextest run` and prove the run executed this tree's tests.

Worktrees share one Cargo target directory. Two worktrees that build the same package
write the same test binary path, so `cargo test` in one of them can run the binary the
other one just linked and report green for code it never compiled. This wrapper closes
that gap mechanically:

* every test function the diff against the base adds (`#[test]`, `#[tokio::test]`, ...)
  plus every `--expect NAME` must appear as passed in the run's output; a missing name
  means the binary was not built from this tree (exit 3);
* the run is judged by cargo's exit code, never by a tail of the log;
* tests run under umask 077, so temporary fixtures stay private.

Usage (from the directory you would run cargo in):

    scripts/dev/cargo-test-expect.py -- test --locked -p lean-ctx-server ctx_call
    scripts/dev/cargo-test-expect.py --expect my_test -- nextest run -p lean-ctx --lib

The base defaults to the merge base of HEAD and origin/main. With `-p/--package`, only
tests of those packages are expected; with a test-name filter, only tests whose guessed
path contains it.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
from pathlib import Path

TEST_ATTR = re.compile(r"^\s*#\[(?:[\w:]+::)?test\b")
OTHER_ATTR = re.compile(r"^\s*(#\[|//|$)")
FN_LINE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+(\w+)")
EXIT_MISSING = 3


def git(root: Path, *args: str) -> str:
    return subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True,
                          text=True).stdout


def default_base(root: Path) -> str:
    for ref in ("origin/main", "main"):
        probe = subprocess.run(["git", "-C", str(root), "merge-base", "HEAD", ref],
                               capture_output=True, text=True)
        if probe.returncode == 0:
            return probe.stdout.strip()
    raise SystemExit("cargo-test-expect: no origin/main or main to diff against; pass --base")


def added_tests(root: Path, base: str) -> list[tuple[str, str]]:
    """(file, fn name) of every test function whose attribute and fn line the diff adds."""
    diff = git(root, "diff", "--no-color", "--no-ext-diff", "-U0", base, "--", "*.rs")
    found: list[tuple[str, str]] = []
    path, pending = "", False
    for line in diff.splitlines():
        if line.startswith("+++ "):
            path, pending = line[6:] if line.startswith("+++ b/") else "", False
            continue
        if line.startswith("@@") or not line.startswith("+"):
            pending = False
            continue
        text = line[1:]
        if TEST_ATTR.match(text):
            pending = True
            continue
        match = FN_LINE.match(text)
        if pending and match and path:
            found.append((path, match.group(1)))
            pending = False
        elif pending and not OTHER_ATTR.match(text):
            pending = False
    return found


def package_of(root: Path, rel: str) -> tuple[str | None, Path | None]:
    here = (root / rel).parent
    while root in here.parents or here == root:
        manifest = here / "Cargo.toml"
        if manifest.is_file():
            section = re.search(r"^\[package\]\s*$(.*?)(?=^\[|\Z)",
                                manifest.read_text(encoding="utf-8"), re.M | re.S)
            name = section and re.search(r'^name\s*=\s*"([^"]+)"', section.group(1), re.M)
            if name:
                return name.group(1), here
        here = here.parent
    return None, None


def module_guess(rel: str, crate_dir: Path | None, root: Path) -> str:
    path = Path(rel)
    if crate_dir is not None:
        try:
            path = (root / rel).relative_to(crate_dir)
        except ValueError:
            pass
    parts = list(path.with_suffix("").parts)
    if parts and parts[0] in ("src", "tests"):
        parts = parts[1:]
    if parts and parts[-1] in ("mod", "lib", "main"):
        parts = parts[:-1]
    return "::".join(parts)


def parse_cargo_args(args: list[str]) -> tuple[set[str], list[str]]:
    """Packages named with -p/--package and the free test-name filters before `--`."""
    packages: set[str] = set()
    filters: list[str] = []
    takes_value = {"-p", "--package", "--features", "-F", "--target", "--profile", "--cargo-profile",
                   "-j", "--jobs", "--test", "--bench", "--example", "--bin", "--exclude",
                   "--manifest-path", "--target-dir", "--config", "--color", "--message-format",
                   "-E", "--filterset", "--partition", "--retries", "--test-threads", "-Z"}
    rest = args[2:] if args[:2] == ["nextest", "run"] else args[1:]
    skip = False
    for i, arg in enumerate(rest):
        if skip:
            skip = False
            continue
        if arg == "--":
            break
        if arg in ("-p", "--package"):
            packages.add(rest[i + 1] if i + 1 < len(rest) else "")
            skip = True
        elif arg.startswith("--package="):
            packages.add(arg.split("=", 1)[1])
        elif arg in takes_value:
            skip = True
        elif not arg.startswith("-"):
            filters.append(arg)
    return packages, filters


def passed_names(log: str) -> tuple[set[str], set[str]]:
    passed, ignored = set(), set()
    for line in log.splitlines():
        line = line.strip()
        libtest = re.match(r"^test (\S+) \.\.\. (ok|ignored)", line)
        if libtest:
            (passed if libtest.group(2) == "ok" else ignored).add(libtest.group(1).split("::")[-1])
            continue
        nextest = re.match(r"^PASS \[[^\]]*\]\s+(?:\(\s*\d+/\d+\)\s+)?\S+\s+(\S+)$", line)
        if nextest:
            passed.add(nextest.group(1).split("::")[-1])
    return passed, ignored


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--expect", action="append", default=[], metavar="NAME",
                        help="test function that must pass (repeatable)")
    parser.add_argument("--base", help="diff base for new tests (default: merge base with origin/main)")
    parser.add_argument("--no-diff", action="store_true", help="expect only the --expect names")
    parser.add_argument("--log", type=Path, help="also write the full output here")
    parser.add_argument("cargo", nargs=argparse.REMAINDER, help="-- test|nextest run ARGS")
    opts = parser.parse_args()
    cargo_args = opts.cargo[1:] if opts.cargo[:1] == ["--"] else opts.cargo
    if not cargo_args or not (cargo_args[0] == "test" or cargo_args[:2] == ["nextest", "run"]):
        parser.error("pass `-- test ...` or `-- nextest run ...`")

    # Quiet output prints dots instead of names, which this check reads.
    dropped = [a for a in cargo_args if a in ("-q", "--quiet")]
    cargo_args = [a for a in cargo_args if a not in ("-q", "--quiet")]
    if dropped:
        print("cargo-test-expect: dropped -q/--quiet (test names are needed)", file=sys.stderr)

    root = Path(git(Path.cwd(), "rev-parse", "--show-toplevel").strip())
    expected = {name: "--expect" for name in opts.expect}
    if not opts.no_diff:
        packages, filters = parse_cargo_args(cargo_args)
        for rel, name in added_tests(root, opts.base or default_base(root)):
            package, crate_dir = package_of(root, rel)
            if packages and package not in packages:
                continue
            guess = f"{module_guess(rel, crate_dir, root)}::tests::{name}"
            if filters and not any(f in guess for f in filters):
                print(f"cargo-test-expect: not expected (filter): {rel}::{name}", file=sys.stderr)
                continue
            expected.setdefault(name, rel)

    os.umask(0o077)
    proc = subprocess.Popen(["cargo", *cargo_args], stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                            text=True, errors="replace")
    chunks = []
    assert proc.stdout is not None
    for line in proc.stdout:
        sys.stdout.write(line)
        chunks.append(line)
    code = proc.wait()
    log = "".join(chunks)
    if opts.log:
        opts.log.write_text(log, encoding="utf-8")

    passed, ignored = passed_names(log)
    missing = sorted(n for n in expected if n not in passed and n not in ignored)
    for name in sorted(n for n in expected if n in ignored):
        print(f"cargo-test-expect: ignored, not run: {name}", file=sys.stderr)
    print(f"cargo-test-expect: cargo exit={code}; expected {len(expected)} test(s), "
          f"{len(expected) - len(missing)} seen", file=sys.stderr)
    if code != 0:
        return code
    if missing:
        for name in missing:
            print(f"cargo-test-expect: MISSING {name} ({expected[name]}): the binary that ran was not "
                  "built from this tree (shared target) or the filter excludes it", file=sys.stderr)
        return EXIT_MISSING
    return 0


if __name__ == "__main__":
    sys.exit(main())
