"""Tests for scripts/ci_cache_mtimes.py."""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))

import ci_cache_mtimes  # noqa: E402


class CiCacheMtimesTests(unittest.TestCase):
    def _git(self, cwd: Path, *args: str) -> None:
        subprocess.run(
            [
                "git",
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                *args,
            ],
            cwd=cwd,
            check=True,
            capture_output=True,
        )

    def test_unchanged_files_keep_recorded_mtime_and_changed_files_advance(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            target = Path(tmp) / "target"
            repo.mkdir()
            self._git(repo, "init")
            a = repo / "a.rs"
            b = repo / "b.rs"
            a.write_text("fn a() {}\n", encoding="utf-8")
            b.write_text("fn b() {}\n", encoding="utf-8")
            self._git(repo, "add", ".")
            self._git(repo, "commit", "-m", "init")

            # Cold cache: both files stamped to FIXED_EPOCH_NS.
            s1 = ci_cache_mtimes.prepare(target, repo)
            self.assertEqual(s1["cold"], 1)
            self.assertEqual(a.stat().st_mtime_ns, ci_cache_mtimes.FIXED_EPOCH_NS)
            self.assertEqual(b.stat().st_mtime_ns, ci_cache_mtimes.FIXED_EPOCH_NS)
            ci_cache_mtimes.record(target, repo)

            # Simulate a fresh checkout touching every file, with b.rs modified.
            b.write_text("fn b() { /* changed */ }\n", encoding="utf-8")
            self._git(repo, "add", "b.rs")
            self._git(repo, "commit", "-m", "edit b")
            os.utime(a, None)
            os.utime(b, None)

            s2 = ci_cache_mtimes.prepare(target, repo)
            self.assertEqual(s2["cold"], 0)
            self.assertEqual(s2["restored"], 1)
            self.assertEqual(s2["changed"], 1)
            self.assertEqual(a.stat().st_mtime_ns, ci_cache_mtimes.FIXED_EPOCH_NS)
            self.assertGreater(b.stat().st_mtime_ns, ci_cache_mtimes.FIXED_EPOCH_NS)

            # Record generation 2; generation 3 with no further changes restores both exact mtimes.
            b_gen2_mtime = b.stat().st_mtime_ns
            ci_cache_mtimes.record(target, repo)
            os.utime(a, None)
            os.utime(b, None)
            s3 = ci_cache_mtimes.prepare(target, repo)
            self.assertEqual(s3["restored"], 2)
            self.assertEqual(s3["changed"], 0)
            self.assertEqual(a.stat().st_mtime_ns, ci_cache_mtimes.FIXED_EPOCH_NS)
            self.assertEqual(b.stat().st_mtime_ns, b_gen2_mtime)

    def test_directory_mtimes_follow_newest_tracked_child(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            target = Path(tmp) / "target"
            (repo / "crate_a" / "src").mkdir(parents=True)
            (repo / "crate_b" / "src").mkdir(parents=True)
            self._git(repo, "init")
            fa = repo / "crate_a" / "src" / "lib.rs"
            fb = repo / "crate_b" / "src" / "lib.rs"
            fa.write_text("pub fn a() {}\n", encoding="utf-8")
            fb.write_text("pub fn b() {}\n", encoding="utf-8")
            self._git(repo, "add", ".")
            self._git(repo, "commit", "-m", "init")

            ci_cache_mtimes.prepare(target, repo)
            ci_cache_mtimes.record(target, repo)
            if sys.platform != "win32":
                self.assertEqual((repo / "crate_a" / "src").stat().st_mtime_ns, ci_cache_mtimes.FIXED_EPOCH_NS)

            fb.write_text("pub fn b() { let _ = 1; }\n", encoding="utf-8")
            self._git(repo, "add", "crate_b/src/lib.rs")
            self._git(repo, "commit", "-m", "edit b")
            os.utime(fa, None)
            os.utime(fb, None)
            if sys.platform != "win32":
                os.utime(repo / "crate_a" / "src", None)
                os.utime(repo / "crate_b" / "src", None)

            ci_cache_mtimes.prepare(target, repo)
            if sys.platform != "win32":
                self.assertEqual((repo / "crate_a" / "src").stat().st_mtime_ns, ci_cache_mtimes.FIXED_EPOCH_NS)
                self.assertGreater((repo / "crate_b" / "src").stat().st_mtime_ns, ci_cache_mtimes.FIXED_EPOCH_NS)

    def test_populated_target_without_metadata_invalidates_sources(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            target = Path(tmp) / "target"
            (target / "debug").mkdir(parents=True)
            stale_bin = target / "debug" / "spatial_viewer"
            stale_bin.write_bytes(b"stale")
            stale_mtime = 1_700_000_000 * 1_000_000_000
            os.utime(stale_bin, ns=(stale_mtime, stale_mtime))

            repo.mkdir()
            self._git(repo, "init")
            src = repo / "lib.rs"
            src.write_text("pub fn f() {}\n", encoding="utf-8")
            self._git(repo, "add", ".")
            self._git(repo, "commit", "-m", "init")

            stats = ci_cache_mtimes.prepare(target, repo)
            self.assertEqual(stats["cold"], 1)
            self.assertEqual(stats["restored"], 0)
            self.assertEqual(stats["changed"], 1)
            self.assertGreater(src.stat().st_mtime_ns, stale_mtime)


if __name__ == "__main__":
    unittest.main()
