# SPDX-License-Identifier: Apache-2.0
"""Tests for scripts/check-release-notes.py."""

from __future__ import annotations

import importlib.util
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "check-release-notes.py"
SPEC = importlib.util.spec_from_file_location("check_release_notes", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
notes = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(notes)

CHANGELOG = """# Changelog

## [Unreleased]

## [1.2.0] — 2026-12-04

### Fixed

- A fix.

## [1.1.0] — 2026-12-03

- Older.
"""


class CheckReleaseNotesTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        (self.root / "rust").mkdir()
        (self.root / "rust" / "Cargo.toml").write_text('[package]\nname = "e"\nversion = "1.2.0"\n\n[dependencies]\n')
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x"],
                       cwd=self.root, check=True)
        for tag in ("v1.0.0", "v1.1.0", "v1.2.0", "v1.3.0-rc.1"):
            subprocess.run(["git", "tag", tag], cwd=self.root, check=True)

    def run_check(self, changelog: str, *args: str) -> int:
        (self.root / "CHANGELOG.md").write_text(changelog)
        return notes.main(["--root", str(self.root), *args])

    def test_extracts_the_section_up_to_the_previous_release(self) -> None:
        self.assertEqual(self.run_check(CHANGELOG), 0)
        self.assertEqual(notes.extract(CHANGELOG, "1.2.0", "1.1.0"), "### Fixed\n\n- A fix.")

    def test_missing_previous_heading_fails(self) -> None:
        # The v3.12.13 accident: the previous section was folded into the new one.
        folded = CHANGELOG.replace("## [1.1.0] — 2026-12-03", "### Also")
        self.assertEqual(self.run_check(folded), 1)
        with self.assertRaisesRegex(notes.NotesError, r"no `## \[1.1.0\]` heading"):
            notes.extract(folded, "1.2.0", "1.1.0")

    def test_missing_or_empty_current_section_fails(self) -> None:
        self.assertEqual(self.run_check(CHANGELOG.replace("## [1.2.0]", "## [1.1.9]")), 1)
        empty = CHANGELOG.replace("### Fixed\n\n- A fix.\n", "")
        self.assertEqual(self.run_check(empty), 1)

    def test_oversized_notes_fail(self) -> None:
        big = CHANGELOG.replace("- A fix.", "- x\n" * 20000)
        self.assertEqual(self.run_check(big), 1)

    def test_previous_is_the_highest_release_tag_below(self) -> None:
        tags = ["v1.0.0", "v1.1.0", "v1.2.0", "v1.3.0-rc.1", "cockpit/v1.1.5"]
        self.assertEqual(notes.previous_version("1.2.0", tags), "1.1.0")
        self.assertEqual(notes.previous_version("1.3.0", tags), "1.2.0")
        with self.assertRaises(notes.NotesError):
            notes.previous_version("1.0.0", tags)

    def test_explicit_previous_wins(self) -> None:
        self.assertEqual(self.run_check(CHANGELOG, "--previous", "1.1.0"), 0)
        self.assertEqual(self.run_check(CHANGELOG, "--previous", "1.0.0"), 1)


if __name__ == "__main__":
    unittest.main()
