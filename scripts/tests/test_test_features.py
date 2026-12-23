#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Test runs keep the path jail compiled in, and filtered runs run something.

`no-jail` compiles PathJail and its tests out, so `--all-features` in a test
command silently drops them (#2214; lost again with the 3.12.3 export).
"""

import importlib.util
from pathlib import Path
import re
import subprocess
import sys
import unittest

ROOT = Path(__file__).resolve().parents[2]
GITHUB_SCRIPTS = ROOT / ".github/scripts"
CI = ROOT / ".github/workflows/ci.yml"

# Records of the past, not instructions; and third-party sources.
HISTORY = re.compile(r"(^|/)CHANGELOG|^changelog\.d/|^rust/crates/vendor/")
COMMAND_FILE = re.compile(
    r"\.(ya?ml|sh|py|toml|md|mdx|mdc|json|ps1|js|mjs|cjs|ts)$|(^|/)(Makefile|justfile|Dockerfile[^/]*)$"
    r"|^\.githooks/|^scripts/[^.]+$")
CARGO_TEST = re.compile(
    r"\bcargo\b[^;|&]*?[\s\"',](test|t|nextest|tarpaulin|llvm-cov|miri|mutants)(?=[\s\"',`]|$)"
    r"[^;|&`]*", re.IGNORECASE)
JAIL_OUT = re.compile(r"""--all-features\b|(?:--features|-F)[\s=,"']+(?:(?<=")[^"]*|[^\s"']*)(?<![\w-])no-jail\b""")
PACKAGE = re.compile(r"(?:-p|--package)[\s\"',=]+([\w-]+)")
TAKES_VALUE = {"-p", "--package", "--features", "-F", "--target", "--profile", "-j", "--jobs", "--test",
               "--bench", "--example", "--bin", "--exclude", "--manifest-path", "--target-dir", "--config",
               "--color", "--message-format", "--test-threads", "--skip"}


def load(path: Path):
    spec = importlib.util.spec_from_file_location(path.stem, path)
    module = importlib.util.module_from_spec(spec)
    # Dataclasses look their module up by name.
    sys.modules[path.stem] = module
    spec.loader.exec_module(module)
    return module


def commands(text: str) -> list[str]:
    """Logical lines: shell continuations and folded YAML blocks joined."""
    text = re.sub(r"\\\r?\n\s*", " ", text)
    text = re.sub(r"^( *)(- )?[\w-]+: >[-+]?\n((?:\1 +\S.*\n?|\s*\n)+)",
                  lambda m: re.sub(r"\n\s*", " ", m.group(0)) + "\n", text, flags=re.M)
    return text.splitlines()


def jailless_tests(text: str, jailed: set[str]) -> list[str]:
    """Test commands that compile the path jail out. `jailed`: the packages that have it."""
    found = []
    for line in commands(text):
        for match in CARGO_TEST.finditer(line):
            packages = set(PACKAGE.findall(match.group(0)))
            if JAIL_OUT.search(match.group(0)) and not (packages and packages.isdisjoint(jailed)):
                found.append(line.strip())
    return found


def unguarded_filters(text: str) -> list[str]:
    """`cargo test` commands with a test-name filter outside filtered_tests.py."""
    found = []
    for line in commands(text):
        # Not the "(cargo test ...)" in a step title.
        match = re.search(r"(?<![(`])\bcargo\s+(?:\+\S+\s+)?test\s([^;|&]*)", line)
        if line.lstrip().startswith("#") or not match or "filtered_tests.py" in line[:match.start()]:
            continue
        skip = False
        for token in match.group(1).split():
            if skip:
                skip = False
            elif token in TAKES_VALUE:
                skip = True
            elif re.match(r"[\w:]+$", token):
                found.append(line.strip())
                break
    return found


class TestFeatureListTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.tool = load(GITHUB_SCRIPTS / "test_features.py")
        cls.meta = cls.tool.metadata()

    def test_the_list_is_every_feature_that_keeps_the_jail(self) -> None:
        printed = subprocess.run([sys.executable, str(GITHUB_SCRIPTS / "test_features.py")], check=True,
                                 capture_output=True).stdout.decode()
        self.assertEqual(printed, printed.strip())
        listed = set(printed.split(","))
        default = [p for p in self.meta["packages"] if p["id"] in self.meta["workspace_default_members"]]
        every = {f"{p['name']}/{f}" for p in default for f in p["features"] if f != "default"}
        self.assertEqual(every - listed, every & self.tool.untested(self.meta["packages"]))
        self.assertLessEqual(listed, every)
        self.assertIn("lean-ctx-engine/no-jail", every - listed)

    def test_it_is_the_list_gitlab_tests_with(self) -> None:
        mr_quick = ROOT / "scripts/ci/mr_quick.py"
        if not mr_quick.is_file():
            self.skipTest("mr_quick.py is private")
        # GitLab names every workspace member; `cargo test` here builds the default ones.
        members = {p["name"] for p in self.meta["packages"]
                   if p["id"] in self.meta["workspace_default_members"]}
        gitlab = [f for f in load(mr_quick).test_features(self.meta["packages"]).split(",")
                  if f.split("/")[0] in members]
        self.assertEqual(self.tool.test_features(self.meta).split(","), gitlab)

    def test_features_that_reach_no_jail_are_left_out_or_refused(self) -> None:
        def package(name, features, dependencies=()):
            return {"name": name, "id": name, "features": features,
                    "dependencies": [{"name": d, "features": f} for d, f in dependencies]}

        def listed(*packages):
            return self.tool.test_features({"packages": list(packages),
                                            "workspace_default_members": [p["name"] for p in packages]})

        engine = package("engine", {"default": ["tree"], "tree": ["dep:tree"], "no-jail": []})
        self.assertEqual(
            listed(engine, package("app", {"open": ["wide"], "wide": ["engine?/no-jail"], "tree": ["engine/tree"]})),
            "app/tree,engine/tree")
        for broken in (
            [package("engine", {"tree": []})],
            [package("engine", {"default": ["no-jail"], "no-jail": []})],
            [engine, package("app", {}, [("engine", ["no-jail"])])],
        ):
            with self.subTest(broken), self.assertRaises(SystemExit):
                listed(*broken)


class TestCommandsTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        tool = load(GITHUB_SCRIPTS / "test_features.py")
        cls.jailed = {node.split("/")[0] for node in tool.untested(tool.metadata()["packages"])}

    def test_no_test_command_compiles_the_path_jail_out(self) -> None:
        for bad in ('cargo test --lib --all-features --locked "$@"',
                    '"$CARGO" test --no-fail-fast --all-features',
                    'mold -run "${CARGO}" test --all-features',
                    "cargo +stable nextest run \\\n  -p lean-ctx-engine \\\n  --all-features",
                    "cargo tarpaulin --engine llvm --all-features --lib",
                    "cargo --locked test --features lean-ctx/no-jail",
                    'cargo test --features "tree-sitter no-jail"',
                    "        run: >-\n          cargo test --lib\n          --all-features\n",
                    'subprocess.run(["cargo", "test", "--all-features"])'):
            with self.subTest(bad):
                self.assertTrue(jailless_tests(bad, self.jailed))
        for good in ("cargo clippy --all-features --tests -- -D warnings",
                     "cargo nextest run --features <every feature except no-jail>",
                     "cargo check --all-features --test engine",
                     "cargo clippy --all-features && cargo test --lib",
                     "cargo test -p commercial-core --all-features"):
            with self.subTest(good):
                self.assertEqual(jailless_tests(good, self.jailed), [])

        tracked = subprocess.run(["git", "-C", str(ROOT), "ls-files", "-z"], check=True,
                                 capture_output=True).stdout.decode().split("\0")
        found, scanned = [], set()
        for name in filter(COMMAND_FILE.search, tracked):
            path = ROOT / name
            if HISTORY.search(name) or path == Path(__file__).resolve() or not path.is_file():
                continue
            scanned.add(name)
            found += [f"{name}: {line}" for line in
                      jailless_tests(path.read_text(encoding="utf-8", errors="replace"), self.jailed)]
        self.assertLessEqual({".github/workflows/ci.yml", ".github/workflows/release.yml", "Makefile",
                              "scripts/preflight.sh", "CONTRIBUTING.md"}, scanned)
        self.assertEqual(found, [], "use --features from .github/scripts/test_features.py")

    def test_filtered_runs_fail_when_the_filter_matches_nothing(self) -> None:
        for bad in ("cargo test --lib -- --test-threads=1 a::gone", "cargo test --features x --lib gone",
                    "cargo test -p a --test server gone"):
            with self.subTest(bad):
                self.assertTrue(unguarded_filters(bad))
        for good in ('cargo test --lib --features "$F" --locked "$@"', "cargo test -p a --test server",
                     "python3 .github/scripts/filtered_tests.py cargo test --lib name"):
            with self.subTest(good):
                self.assertEqual(unguarded_filters(good), [])
        files = [*sorted((ROOT / ".github/workflows").glob("*.yml")), ROOT / "scripts/preflight.sh"]
        found = [f"{path.name}: {line}" for path in files
                 for line in unguarded_filters(path.read_text(encoding="utf-8"))]
        self.assertEqual(found, [], "run it through .github/scripts/filtered_tests.py")

    def test_the_filter_wrapper(self) -> None:
        empty = "test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 9 filtered out"
        one = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out"
        for output, code, expected in ((f"{empty}\n{one}", 0, 0), (f"{empty}\n{empty}", 0, 3), ("", 0, 3),
                                       (one, 101, 101), (empty, 101, 101)):
            with self.subTest(output=output, code=code):
                run = subprocess.run(
                    [sys.executable, str(GITHUB_SCRIPTS / "filtered_tests.py"), sys.executable, "-c",
                     f"import sys; print({output!r}); sys.exit({code})"], capture_output=True, text=True)
                self.assertEqual(run.returncode, expected, run.stderr)
                self.assertIn(output, run.stdout)


class CiGreenTest(unittest.TestCase):
    def test_every_ci_job_is_required_by_ci_green(self) -> None:
        jobs = CI.read_text(encoding="utf-8").split("\njobs:\n", 1)[1]
        names = set(re.findall(r"^  ([\w-]+):\s*$", jobs, re.M))
        gate = re.split(r"^  ci-green:\s*$", jobs, flags=re.M)[1]
        needs = re.search(r"^    needs:\n((?:      - [\w-]+\n)+)", gate, re.M)
        self.assertEqual(names - {"ci-green"}, set(re.findall(r"- ([\w-]+)", needs.group(1))))


if __name__ == "__main__":
    unittest.main()
