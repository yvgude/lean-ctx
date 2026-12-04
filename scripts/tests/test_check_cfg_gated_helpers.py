#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Tests for scripts/check-cfg-gated-helpers.py (Windows -D dead-code, 3.12.12)."""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("cfg_gated", ROOT / "scripts/check-cfg-gated-helpers.py")
cfg_gated = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cfg_gated)

USE = """
#[cfg(unix)]
#[test]
fn end_to_end() {
    // helper() in a comment is no use
    assert!(helper().is_empty());
}
"""


class CheckFileTest(unittest.TestCase):
    def findings(self, source: str, outer: frozenset = frozenset()) -> list[str]:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "x_tests.rs"
            path.write_text(source, encoding="utf-8")
            return cfg_gated.check_file(path, lambda name: False, set(outer))

    def test_flags_only_an_ungated_helper_used_under_a_platform_cfg(self):
        cases = {
            "helper without cfg (47a6435c28)": ("fn helper() -> String { String::new() }\n" + USE, 1),
            "helper with the same cfg": ("#[cfg(unix)]\nfn helper() -> String { String::new() }\n" + USE, 0),
            "helper that allows dead code": (
                "#[cfg_attr(not(unix), allow(dead_code))]\nfn helper() -> String { String::new() }\n" + USE, 0),
            "cfg alternatives": ("#[cfg(unix)]\nfn helper() -> String { String::new() }\n"
                                 "#[cfg(windows)]\nfn helper() -> String { String::new() }\n" + USE, 0),
            "also used ungated": ("fn helper() -> String { String::new() }\n" + USE
                                  + "#[test]\nfn other() { helper(); }\n", 0),
        }
        for name, (source, expected) in cases.items():
            with self.subTest(name):
                self.assertEqual(len(self.findings(source)), expected, self.findings(source))

    def test_module_declared_under_the_cfg_is_not_flagged(self):
        self.assertEqual(self.findings("fn helper() -> String { String::new() }\n" + USE,
                                       frozenset({"unix"})), [])


if __name__ == "__main__":
    unittest.main()
