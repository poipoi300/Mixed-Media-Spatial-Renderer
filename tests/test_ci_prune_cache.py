"""Tests for scripts/ci_prune_cache.py."""

from __future__ import annotations

import os
import stat
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))

import ci_prune_cache  # noqa: E402


class CiPruneCacheTests(unittest.TestCase):
    def test_prunes_executables_examples_and_small_crate_incrementals(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "target"
            debug = target / "debug"
            deps = debug / "deps"
            examples = debug / "examples"
            inc_small = debug / "incremental" / "spatial_api-abc" / "s-1"
            inc_big_old = debug / "incremental" / "spatial_viewer-abc" / "s-old"
            inc_big_new = debug / "incremental" / "spatial_viewer-abc" / "s-new"
            for d in (deps, examples, inc_small, inc_big_old, inc_big_new):
                d.mkdir(parents=True)

            rlib = deps / "libfoo-123.rlib"
            rmeta = deps / "libfoo-123.rmeta"
            so = deps / "libproc-123.so"
            pdb = deps / "foo-123.pdb"
            win_exe = deps / "foo-123.exe"
            unix_exe = deps / "foo-123"
            ex_bin = examples / "demo"
            for p in (rlib, rmeta, so, pdb, win_exe, unix_exe, ex_bin):
                p.write_bytes(b"x" * 16)
            unix_exe.chmod(stat.S_IRWXU)
            os.utime(inc_big_old, (1000, 1000))
            os.utime(inc_big_new, (2000, 2000))

            stats = ci_prune_cache.prune_target(target, keep_incremental=True)
            self.assertGreater(stats["removed_files"], 0)
            self.assertTrue(rlib.exists())
            self.assertTrue(rmeta.exists())
            self.assertTrue(so.exists())
            self.assertFalse(pdb.exists())
            self.assertFalse(win_exe.exists())
            self.assertFalse(unix_exe.exists())
            self.assertFalse(examples.exists())
            self.assertFalse(inc_small.parent.exists())
            self.assertFalse(inc_big_old.exists())
            self.assertTrue(inc_big_new.exists())

    def test_keep_executables_preserves_test_binaries_while_dropping_debug_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "target"
            deps = target / "debug" / "deps"
            deps.mkdir(parents=True)

            pdb = deps / "foo-123.pdb"
            dwp = deps / "foo-123.dwp"
            win_exe = deps / "foo-123.exe"
            unix_exe = deps / "foo-123"
            for p in (pdb, dwp, win_exe, unix_exe):
                p.write_bytes(b"x" * 16)
            unix_exe.chmod(stat.S_IRWXU)

            ci_prune_cache.prune_target(target, keep_incremental=True, keep_executables=True)
            self.assertFalse(pdb.exists())
            self.assertFalse(dwp.exists())
            self.assertTrue(win_exe.exists())
            self.assertTrue(unix_exe.exists())


if __name__ == "__main__":
    unittest.main()
