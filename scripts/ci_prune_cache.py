#!/usr/bin/env python3
"""Prune low-value Cargo artifacts from target/ before saving a GitHub Actions cache.

Keeping every linked integration test executable, example binary, debug symbol
file, and incremental session for small crates inflates `target/` to multi-GB
caches (slow to download and risking GitHub's 10 GB repo cache eviction cap).

This script removes:
  - `target/*/examples/`
  - `.pdb`, `.dwp`, `.dwo` debug files in `deps/`
  - Linked test executables in `deps/` (re-linked in ~0.5-2s by mold/lld-link
    from the kept `.rlib`/`.rmeta` and incremental caches)
  - `incremental/` directories for small crates (keeping incremental sessions
    only for the large crates where incremental CGUs save >10s: spatial_viewer,
    spatial_viewer_ui, spatial_host)
"""

from __future__ import annotations

import argparse
import os
import shutil
import stat
import sys
from pathlib import Path

KEEP_INCREMENTAL_PREFIXES = (
    "spatial_viewer-",
    "spatial_viewer_ui-",
    "spatial_host-",
)
DROP_DEBUG_SUFFIXES = (".pdb", ".dwp", ".dwo")
DROP_EXE_SUFFIXES = (".exe",)


def dir_size(path: Path) -> int:
    total = 0
    for root, _, files in os.walk(path):
        for name in files:
            try:
                total += (Path(root) / name).stat().st_size
            except OSError:
                pass
    return total


def is_unix_executable_without_ext(path: Path) -> bool:
    if path.suffix:
        return False
    try:
        st = path.stat()
    except OSError:
        return False
    return stat.S_ISREG(st.st_mode) and bool(st.st_mode & 0o111)


def prune_target(
    target_dir: Path,
    *,
    keep_incremental: bool = True,
    keep_executables: bool = False,
) -> dict[str, float]:
    if not target_dir.is_dir():
        return {"before_mb": 0.0, "after_mb": 0.0, "removed_files": 0}

    before = dir_size(target_dir)
    removed = 0

    for profile_dir in target_dir.iterdir():
        if not profile_dir.is_dir():
            continue

        examples = profile_dir / "examples"
        if examples.is_dir():
            shutil.rmtree(examples, ignore_errors=True)
            removed += 1

        deps = profile_dir / "deps"
        if deps.is_dir():
            for entry in deps.iterdir():
                if not entry.is_file():
                    continue
                drop = entry.suffix in DROP_DEBUG_SUFFIXES or (
                    not keep_executables
                    and (
                        entry.suffix in DROP_EXE_SUFFIXES
                        or is_unix_executable_without_ext(entry)
                    )
                )
                if drop:
                    try:
                        entry.unlink()
                        removed += 1
                    except OSError:
                        pass

        inc = profile_dir / "incremental"
        if inc.is_dir():
            if not keep_incremental:
                shutil.rmtree(inc, ignore_errors=True)
                removed += 1
            else:
                for crate_dir in inc.iterdir():
                    if not crate_dir.is_dir():
                        continue
                    if not crate_dir.name.startswith(KEEP_INCREMENTAL_PREFIXES):
                        shutil.rmtree(crate_dir, ignore_errors=True)
                        removed += 1
                    else:
                        # Keep only the newest incremental session directory per crate.
                        sessions = sorted(
                            (p for p in crate_dir.iterdir() if p.is_dir()),
                            key=lambda p: p.stat().st_mtime,
                            reverse=True,
                        )
                        for stale in sessions[1:]:
                            shutil.rmtree(stale, ignore_errors=True)
                            removed += 1

    after = dir_size(target_dir)
    return {
        "before_mb": round(before / (1024 * 1024), 1),
        "after_mb": round(after / (1024 * 1024), 1),
        "removed_files": removed,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--target-dir", type=Path, default=Path("target"))
    parser.add_argument("--no-incremental", action="store_true")
    parser.add_argument("--keep-executables", action="store_true")
    args = parser.parse_args()
    stats = prune_target(
        args.target_dir,
        keep_incremental=not args.no_incremental,
        keep_executables=args.keep_executables,
    )
    print(f"[ci-prune-cache] {stats}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
