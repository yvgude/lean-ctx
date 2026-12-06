# SPDX-License-Identifier: Apache-2.0

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "check-crate-version-bumps.py"
CARGO = shutil.which("cargo")

ROOT_MANIFEST = """[workspace]
members = [".", "crates/leaf", "crates/private"]

[package]
name = "engine"
version = "{engine}"
edition = "2021"
exclude = ["tests/", "crates/"]

[dependencies]
leaf = {{ path = "crates/leaf", version = "{leaf}" }}
"""
LEAF_MANIFEST = '[package]\nname = "leaf"\nversion = "{leaf}"\nedition = "2021"\nreadme = "../../../README.md"\n'
PRIVATE_MANIFEST = '[package]\nname = "private"\nversion = "0.1.0"\nedition = "2021"\npublish = false\n'


@unittest.skipIf(CARGO is None, "cargo not installed")
class CrateVersionBumpGuardTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.env = {
            **os.environ,
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "t",
            "GIT_AUTHOR_EMAIL": "t@example.invalid",
            "GIT_COMMITTER_NAME": "t",
            "GIT_COMMITTER_EMAIL": "t@example.invalid",
        }
        self.git("init", "-q", "-b", "main")
        self.write_manifests("1.0.0", "0.1.0")
        self.write("README.md", "# readme\n")
        for path in ("src/lib.rs", "crates/leaf/src/lib.rs", "crates/private/src/lib.rs", "tests/it.rs"):
            self.write(f"rust/{path}", "")
        self.commit("v1.0.0")
        self.git("tag", "v1.0.0")

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def write(self, relative: str, text: str) -> None:
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def write_manifests(self, engine: str, leaf: str) -> None:
        self.write("rust/Cargo.toml", ROOT_MANIFEST.format(engine=engine, leaf=leaf))
        self.write("rust/crates/leaf/Cargo.toml", LEAF_MANIFEST.format(leaf=leaf))
        self.write("rust/crates/private/Cargo.toml", PRIVATE_MANIFEST)

    def git(self, *args: str) -> None:
        subprocess.run(["git", *args], cwd=self.root, env=self.env, check=True, capture_output=True)

    def commit(self, message: str) -> None:
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message)

    def run_guard(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--root", str(self.root), *args],
            cwd=self.root,
            env=self.env,
            check=False,
            capture_output=True,
            text=True,
        )

    def test_changed_crate_without_bump_fails_and_names_it(self) -> None:
        self.write("rust/crates/leaf/src/lib.rs", "pub fn changed() {}\n")
        self.write_manifests("1.0.1", "0.1.0")
        self.commit("change leaf")
        result = self.run_guard("--tag", "v1.0.1")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("leaf 0.1.0", result.stderr)
        self.assertIn("since v1.0.0", result.stderr)
        self.assertIn("rust/crates/leaf/Cargo.toml", result.stderr)
        self.assertNotIn("- engine", result.stderr, "the engine was bumped")

    def test_bumped_crate_passes(self) -> None:
        self.write("rust/crates/leaf/src/lib.rs", "pub fn changed() {}\n")
        self.write_manifests("1.0.1", "0.2.0")
        self.commit("change and bump leaf")
        result = self.run_guard("--tag", "v1.0.1")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_excluded_nested_and_unpublished_changes_do_not_count(self) -> None:
        self.write("rust/tests/it.rs", "#[test] fn t() {}\n")  # excluded by the engine
        self.write("rust/crates/private/src/lib.rs", "pub fn p() {}\n")  # publish = false
        self.commit("tests and a private crate")
        result = self.run_guard("--tag", "v1.0.1")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_engine_change_without_bump_fails(self) -> None:
        self.write("rust/src/lib.rs", "pub fn e() {}\n")
        self.commit("engine change")
        result = self.run_guard("--tag", "v1.0.1")
        self.assertEqual(result.returncode, 1)
        self.assertIn("engine 1.0.0", result.stderr)
        self.assertIn("rust/Cargo.toml", result.stderr)

    def test_version_going_back_fails(self) -> None:
        self.write_manifests("1.0.1", "0.0.9")
        self.commit("downgrade")
        result = self.run_guard("--tag", "v1.0.1")
        self.assertEqual(result.returncode, 1)
        self.assertIn("leaf: version went back from 0.1.0", result.stderr)

    def test_new_crate_passes(self) -> None:
        text = (self.root / "rust/Cargo.toml").read_text(encoding="utf-8")
        self.write("rust/Cargo.toml", text.replace('"crates/private"]', '"crates/private", "crates/fresh"]').replace('version = "1.0.0"', 'version = "1.0.1"', 1))
        self.write("rust/crates/fresh/Cargo.toml", '[package]\nname = "fresh"\nversion = "0.1.0"\nedition = "2021"\n')
        self.write("rust/crates/fresh/src/lib.rs", "")
        self.commit("new crate")
        result = self.run_guard("--tag", "v1.0.1")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_base_is_the_highest_tag_below_and_release_branch_tags_count(self) -> None:
        # v1.0.1 on a side branch that main never merges: main's next tag compares to it.
        self.git("checkout", "-q", "-b", "release/1.0.1")
        self.write("rust/crates/leaf/src/lib.rs", "pub fn hotfix() {}\n")
        self.write_manifests("1.0.1", "0.1.1")
        self.commit("hotfix")
        self.git("tag", "v1.0.1")
        self.git("tag", "v2.0.0-rc.1")
        self.git("checkout", "-q", "main")
        self.write_manifests("1.0.2", "0.1.0")
        self.commit("main moves on")
        result = self.run_guard("--tag", "v1.0.2")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("since v1.0.1", result.stderr)
        self.assertIn("leaf: version went back from 0.1.1", result.stderr)

    def test_a_readme_outside_the_crate_counts(self) -> None:
        self.write("README.md", "# changed\n")
        self.write_manifests("1.0.1", "0.1.0")
        self.commit("readme")
        result = self.run_guard("--tag", "v1.0.1")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("leaf 0.1.0: 1 packaged file(s) changed since v1.0.0 (README.md)", result.stderr)

    def test_fetch_base_lists_the_remote_and_fetches_only_the_base_tag(self) -> None:
        self.write_manifests("1.0.1", "0.1.0")
        self.commit("bump engine")
        self.git("tag", "v0.9.0", "HEAD~1")
        self.git("tag", "vscode-v9.9.9", "HEAD~1")
        remote = Path(self.tmp.name + "-remote.git")
        subprocess.run(["git", "clone", "-q", "--bare", str(self.root), str(remote)], env=self.env, check=True)
        self.addCleanup(shutil.rmtree, remote, True)
        self.git("tag", "-d", "v1.0.0")
        self.git("tag", "-d", "v0.9.0")
        self.git("remote", "add", "origin", str(remote))
        result = self.run_guard("--tag", "v1.0.1", "--fetch-base", "origin")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("since v1.0.0", result.stdout)
        tags = subprocess.run(["git", "tag", "--list"], cwd=self.root, env=self.env, check=True, capture_output=True, text=True).stdout.split()
        self.assertIn("v1.0.0", tags, "the base tag was fetched")
        self.assertNotIn("v0.9.0", tags, "no other tag was fetched")
        self.git("tag", "-d", "v1.0.0")
        result = self.run_guard("--fetch-base", "origin", "--base", "v1.0.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("since v1.0.0", result.stdout)
        result = self.run_guard("--fetch-base", "origin", "--base", "HEAD~1")
        self.assertEqual(result.returncode, 2, "--fetch-base with --base needs a release tag")

    def test_candidate_takes_its_tag_from_the_head_engine_version(self) -> None:
        # Unreleased head (1.0.1, no tag yet): compared against v1.0.0.
        self.write("rust/crates/leaf/src/lib.rs", "pub fn changed() {}\n")
        self.write_manifests("1.0.1", "0.1.0")
        self.commit("leaf changes, engine bumped")
        result = self.run_guard("--candidate")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("leaf 0.1.0: 1 packaged file(s) changed since v1.0.0", result.stderr)
        # Released head (tag v1.0.1 exists): later changes count against v1.0.1.
        self.write_manifests("1.0.1", "0.1.1")
        self.commit("bump leaf")
        self.git("tag", "v1.0.1")
        self.write("rust/crates/leaf/src/lib.rs", "pub fn again() {}\n")
        self.commit("leaf changes after the release")
        result = self.run_guard("--candidate")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("leaf 0.1.1: 1 packaged file(s) changed since v1.0.1", result.stderr)
        result = self.run_guard("--candidate", "--head", "v1.0.1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("since v1.0.1", result.stdout)

    def test_candidate_fetch_base_lists_the_remote_tags(self) -> None:
        self.write_manifests("1.0.1", "0.1.0")
        self.commit("bump engine")
        remote = Path(self.tmp.name + "-remote.git")
        subprocess.run(["git", "clone", "-q", "--bare", str(self.root), str(remote)], env=self.env, check=True)
        self.addCleanup(shutil.rmtree, remote, True)
        self.git("tag", "-d", "v1.0.0")
        self.git("remote", "add", "origin", str(remote))
        result = self.run_guard("--candidate", "--fetch-base", "origin")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("since v1.0.0", result.stdout)

    def test_fails_closed_without_a_previous_tag_or_on_a_bad_ref(self) -> None:
        result = self.run_guard("--tag", "v0.9.0")
        self.assertEqual(result.returncode, 2)
        self.assertIn("no release tag below v0.9.0", result.stderr)
        result = self.run_guard("--base", "no-such-ref")
        self.assertEqual(result.returncode, 2)
        result = self.run_guard("--tag", "1.0.1")
        self.assertEqual(result.returncode, 2)


if __name__ == "__main__":
    unittest.main()
