# SPDX-License-Identifier: Apache-2.0
"""The aarch64-musl release probe must build exactly what release.yml builds."""
from __future__ import annotations

import importlib.util
from pathlib import Path
import shutil
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "check-release-probe-sync.py"

try:
    import yaml  # noqa: F401
except ImportError:  # pragma: no cover - the release probe installs PyYAML itself
    yaml = None


def _load():
    spec = importlib.util.spec_from_file_location("check_release_probe_sync", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@unittest.skipIf(yaml is None, "PyYAML not installed")
class ReleaseProbeSyncTest(unittest.TestCase):
    def setUp(self):
        self.mod = _load()
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        for rel in (self.mod.RELEASE, self.mod.PROBE):
            (self.tmp / rel).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / rel, self.tmp / rel)

    def edit(self, rel: str, old: str, new: str) -> None:
        path = self.tmp / rel
        text = path.read_text(encoding="utf-8")
        self.assertIn(old, text)
        path.write_text(text.replace(old, new, 1), encoding="utf-8")

    def errors(self) -> list[str]:
        return self.mod.check(self.tmp)[0]

    def test_repository_probe_matches_release(self):
        errors, row = self.mod.check(ROOT)
        self.assertEqual(errors, [])
        self.assertEqual(row["target"], "aarch64-unknown-linux-musl")
        self.assertEqual(row["os"], "ubuntu-22.04-arm")

    def test_matrix_row_comes_from_release(self):
        # The gnu row has the same two settings: name the musl row by its wheel.
        row = ("            cargo_jobs: {}\n            swap_gb: 16\n"
               "            wheel_distribution: thinkery-leanctx-engine\n"
               "            wheel_platform: musllinux_1_2_aarch64")
        self.edit(self.mod.RELEASE, row.format(1), row.format(2))
        errors, row = self.mod.check(self.tmp)
        self.assertEqual(errors, [])
        self.assertEqual(row["cargo_jobs"], 2)

    def test_changed_release_build_step_is_drift(self):
        self.edit(self.mod.RELEASE, "sudo fallocate -l", "sudo fallocate -x -l")
        self.assertIn("step 'Add swap' differs from release.yml", self.errors())

    def test_changed_probe_build_step_is_drift(self):
        self.edit(self.mod.PROBE, "cargo build --release --locked --target ${{ matrix.target }} \"${feature_args[@]}\"\n          fi",
                  "cargo build --locked --target ${{ matrix.target }} \"${feature_args[@]}\"\n          fi")
        self.assertIn("step 'Build' differs from release.yml", self.errors())

    def test_static_matrix_is_refused(self):
        self.edit(self.mod.PROBE, "include: ${{ fromJSON(needs.sync.outputs.matrix) }}",
                  "include:\n          - target: aarch64-unknown-linux-musl")
        self.assertTrue(any("probe matrix" in e for e in self.errors()))

    def test_probe_cannot_publish(self):
        self.edit(self.mod.PROBE, "permissions:\n  contents: read", "permissions:\n  contents: write")
        self.edit(self.mod.PROBE, "save-if: false", "save-if: true")
        errors = self.errors()
        self.assertIn("probe permissions must be exactly {contents: read}", errors)
        self.assertTrue(any("save-if: false" in e for e in errors))

    def test_secrets_and_uploads_are_refused(self):
        self.edit(self.mod.PROBE, "      - name: Peak memory",
                  "      - uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02 # v4\n"
                  "        with:\n          name: x\n          path: ${{ secrets.TOKEN }}\n\n"
                  "      - name: Peak memory")
        errors = self.errors()
        self.assertTrue(any("'secrets.'" in e for e in errors))
        self.assertTrue(any("unexpected probe step" in e for e in errors))

    def test_missing_mirrored_step_is_drift(self):
        self.edit(self.mod.PROBE, "      - name: Binary size budget", "      - name: Binary budget")
        errors = self.errors()
        self.assertIn("probe lacks release.yml step 'Binary size budget'", errors)


if __name__ == "__main__":
    unittest.main()
