#!/usr/bin/env python3
"""Preserve deterministic Cargo source mtimes across GitHub Actions cache restores.

`actions/checkout` assigns the current wall-clock time to every file, which
causes Cargo to invalidate fingerprints for unchanged workspace crates even
when `target/` is restored from cache.

This script records `(git_blob_sha1, mtime_ns)` for every tracked file in
`<target-dir>/.ci_cache_mtimes.json` right before saving the cache, and on
restore:
  - Unchanged files (same git blob SHA-1) get back their exact recorded mtime.
  - Modified or newly added files get a fresh timestamp strictly newer than the
    saved cache, guaranteeing Cargo recompiles them.
  - Cold caches (no metadata file yet) stamp all tracked files to a fixed past
    epoch so subsequent builds get deterministic hits.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
META_FILENAME = ".ci_cache_mtimes.json"
# Fixed past timestamp (2020-01-01T00:00:00Z) strictly older than build outputs.
FIXED_EPOCH_NS = 1_577_836_800 * 1_000_000_000


def tracked_blobs(root: Path = ROOT) -> dict[str, str]:
    out = subprocess.check_output(
        ["git", "ls-files", "-s", "-z"],
        cwd=root,
    )
    blobs: dict[str, str] = {}
    for entry in out.split(b"\0"):
        if not entry:
            continue
        meta, _, raw_path = entry.partition(b"\t")
        parts = meta.decode("ascii").split()
        if len(parts) < 2:
            continue
        # Skip gitlinks (submodules, mode 160000) and symlinks (mode 120000).
        if parts[0] in ("160000", "120000"):
            continue
        blobs[raw_path.decode("utf-8", errors="surrogateescape")] = parts[1]
    return blobs


def _set_windows_dir_mtime(path: Path, mtime_ns: int) -> None:
    """Restore a directory's mtime on Windows using FILE_FLAG_BACKUP_SEMANTICS."""
    import ctypes
    from ctypes import wintypes

    class FileTime(ctypes.Structure):
        _fields_ = [("dwLowDateTime", wintypes.DWORD), ("dwHighDateTime", wintypes.DWORD)]

    FILE_WRITE_ATTRIBUTES = 0x0100
    FILE_SHARE_READ_WRITE_DELETE = 0x00000007
    OPEN_EXISTING = 3
    FILE_FLAG_BACKUP_SEMANTICS = 0x02000000
    INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value
    # Windows FILETIME epoch is 1601-01-01 in 100 ns intervals.
    ticks = (mtime_ns // 100) + 116_444_736_000_000_000
    ft = FileTime(ticks & 0xFFFFFFFF, (ticks >> 32) & 0xFFFFFFFF)

    kernel32 = ctypes.windll.kernel32  # type: ignore[attr-defined]
    kernel32.CreateFileW.restype = wintypes.HANDLE
    kernel32.CreateFileW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.HANDLE,
    ]
    kernel32.SetFileTime.argtypes = [
        wintypes.HANDLE,
        ctypes.POINTER(FileTime),
        ctypes.POINTER(FileTime),
        ctypes.POINTER(FileTime),
    ]
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]

    handle = kernel32.CreateFileW(
        str(path),
        FILE_WRITE_ATTRIBUTES,
        FILE_SHARE_READ_WRITE_DELETE,
        None,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS,
        None,
    )
    if handle == INVALID_HANDLE_VALUE:
        return
    try:
        kernel32.SetFileTime(handle, None, ctypes.byref(ft), ctypes.byref(ft))
    finally:
        kernel32.CloseHandle(handle)


def _sync_directory_mtimes(root: Path, file_mtimes: dict[str, int]) -> None:
    """Set tracked subdirectory mtimes to the newest tracked file underneath them.

    Build scripts using `cargo:rerun-if-changed=<dir>` (such as `spatial_viewer/build.rs`)
    check the directory's own mtime; restoring it prevents fresh checkouts from
    spuriously re-running build scripts and invalidating downstream crates.
    """
    dir_mtimes: dict[Path, int] = {}
    for rel, mtime_ns in file_mtimes.items():
        cur = Path(rel).parent
        while cur != Path(".") and cur != cur.parent:
            prev = dir_mtimes.get(cur)
            if prev is None or mtime_ns > prev:
                dir_mtimes[cur] = mtime_ns
            cur = cur.parent

    for rel_dir in sorted(dir_mtimes, key=lambda p: len(p.parts), reverse=True):
        target = root / rel_dir
        if not target.is_dir() or target.is_symlink():
            continue
        mtime_ns = dir_mtimes[rel_dir]
        if sys.platform == "win32":
            try:
                _set_windows_dir_mtime(target, mtime_ns)
            except OSError:
                pass
        else:
            try:
                os.utime(target, ns=(mtime_ns, mtime_ns))
            except OSError:
                pass


def prepare(target_dir: Path, root: Path = ROOT) -> dict[str, int]:
    meta_path = target_dir / META_FILENAME
    blobs = tracked_blobs(root)
    restored = 0
    marked_changed = 0
    applied_mtimes: dict[str, int] = {}

    if not meta_path.is_file():
        # If target_dir already holds restored build artifacts without our mtime
        # metadata, stamp sources with the current time so Cargo never mistakes
        # stale binaries for up-to-date outputs.
        has_existing_artifacts = target_dir.is_dir() and any(target_dir.iterdir())
        stamp_ns = time.time_ns() if has_existing_artifacts else FIXED_EPOCH_NS
        for rel in blobs:
            path = root / rel
            if path.is_file() and not path.is_symlink():
                os.utime(path, ns=(stamp_ns, stamp_ns))
                applied_mtimes[rel] = stamp_ns
                if has_existing_artifacts:
                    marked_changed += 1
                else:
                    restored += 1
        _sync_directory_mtimes(root, applied_mtimes)
        return {"restored": restored, "changed": marked_changed, "cold": 1}

    data = json.loads(meta_path.read_text(encoding="utf-8"))
    saved_at_ns = int(data.get("saved_at_ns", 0))
    cached_files: dict[str, list] = data.get("files", {})
    # Strictly newer than any artifact written during the cached build, yet
    # still before the upcoming `cargo` invocation creates new build outputs.
    now_ns = time.time_ns()
    changed_ns = max(now_ns, saved_at_ns + 2_000_000_000)

    for rel, sha in blobs.items():
        path = root / rel
        if not path.is_file() or path.is_symlink():
            continue
        cached = cached_files.get(rel)
        if cached and len(cached) == 2 and cached[0] == sha:
            mtime_ns = int(cached[1])
            os.utime(path, ns=(mtime_ns, mtime_ns))
            applied_mtimes[rel] = mtime_ns
            restored += 1
        else:
            os.utime(path, ns=(changed_ns, changed_ns))
            applied_mtimes[rel] = changed_ns
            marked_changed += 1

    _sync_directory_mtimes(root, applied_mtimes)
    return {"restored": restored, "changed": marked_changed, "cold": 0}


def record(target_dir: Path, root: Path = ROOT) -> dict[str, int]:
    target_dir.mkdir(parents=True, exist_ok=True)
    blobs = tracked_blobs(root)
    files: dict[str, list[object]] = {}
    max_mtime_ns = FIXED_EPOCH_NS
    for rel, sha in blobs.items():
        path = root / rel
        if not path.is_file() or path.is_symlink():
            continue
        mtime_ns = path.stat().st_mtime_ns
        if mtime_ns > max_mtime_ns:
            max_mtime_ns = mtime_ns
        files[rel] = [sha, mtime_ns]

    payload = {
        "saved_at_ns": max(time.time_ns(), max_mtime_ns),
        "files": files,
    }
    (target_dir / META_FILENAME).write_text(json.dumps(payload, separators=(",", ":")), encoding="utf-8")
    return {"recorded": len(files)}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("action", choices=("prepare", "record"))
    parser.add_argument("--target-dir", type=Path, default=ROOT / "target")
    args = parser.parse_args()

    if args.action == "prepare":
        stats = prepare(args.target_dir, ROOT)
    else:
        stats = record(args.target_dir, ROOT)
    print(f"[ci-cache-mtimes] {args.action}: {stats}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
