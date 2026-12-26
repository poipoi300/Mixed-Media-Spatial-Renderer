"""Tests for scripts/ci_run_crate_tests.py."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))

import ci_run_crate_tests  # noqa: E402


class CiRunCrateTests(unittest.TestCase):
    def test_collect_test_executables_filters_packages_and_sorts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for crate in ("desktop_windows", "spatial_viewer_ui", "spatial_viewer"):
                d = root / crate
                d.mkdir()
                (d / "Cargo.toml").write_text(f'[package]\nname = "{crate}"\n', encoding="utf-8")

            lines = [
                "not json",
                json.dumps(
                    {
                        "reason": "compiler-artifact",
                        "manifest_path": str(root / "spatial_viewer" / "Cargo.toml"),
                        "profile": {"test": True},
                        "target": {"name": "spatial_viewer"},
                        "executable": "/tmp/spatial_viewer-123",
                    }
                ),
                json.dumps(
                    {
                        "reason": "compiler-artifact",
                        "manifest_path": str(root / "spatial_viewer_ui" / "Cargo.toml"),
                        "profile": {"test": True},
                        "target": {"name": "spatial_viewer_ui"},
                        "executable": "/tmp/spatial_viewer_ui-456",
                    }
                ),
                json.dumps(
                    {
                        "reason": "compiler-artifact",
                        "manifest_path": str(root / "desktop_windows" / "Cargo.toml"),
                        "profile": {"test": False},
                        "target": {"name": "desktop_windows"},
                        "executable": "/tmp/desktop_windows-bin",
                    }
                ),
                json.dumps(
                    {
                        "reason": "compiler-artifact",
                        "manifest_path": str(root / "desktop_windows" / "Cargo.toml"),
                        "profile": {"test": True},
                        "target": {"name": "desktop_windows"},
                        "executable": "/tmp/desktop_windows-789",
                    }
                ),
            ]

            entries = ci_run_crate_tests.collect_test_executables(
                lines,
                {"desktop_windows", "spatial_viewer_ui"},
            )
            self.assertEqual(
                [e["package"] for e in entries],
                ["desktop_windows", "spatial_viewer_ui"],
            )
            self.assertEqual(
                [e["executable"] for e in entries],
                ["/tmp/desktop_windows-789", "/tmp/spatial_viewer_ui-456"],
            )

    def test_run_entries_continues_after_failure_no_fail_fast(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ok_script = Path(tmp) / "ok.py"
            fail_script = Path(tmp) / "fail.py"
            marker = Path(tmp) / "ran.txt"
            # Execute python directly as the "test executable" isn't possible without args,
            # so write minimal POSIX/shell scripts only on Unix; otherwise verify return code.
            if sys.platform == "win32":
                self.skipTest("shell script helper test is POSIX-only")
            fail_script.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
            ok_script.write_text(f"#!/bin/sh\necho ran > {marker}\nexit 0\n", encoding="utf-8")
            fail_script.chmod(0o755)
            ok_script.chmod(0o755)

            rc = ci_run_crate_tests.run_entries(
                [
                    {
                        "package": "crate_a",
                        "target": "a",
                        "executable": str(fail_script),
                        "manifest_dir": tmp,
                    },
                    {
                        "package": "crate_b",
                        "target": "b",
                        "executable": str(ok_script),
                        "manifest_dir": tmp,
                    },
                ]
            )
            self.assertEqual(rc, 1)
            self.assertTrue(marker.is_file())


if __name__ == "__main__":
    unittest.main()
