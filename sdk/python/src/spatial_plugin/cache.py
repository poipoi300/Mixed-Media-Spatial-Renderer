"""Cache versioning and deterministic fingerprinting helpers for plugins."""

from __future__ import annotations

import hashlib
import json
import shutil
from pathlib import Path


def compute_cache_fingerprint(*parts: object, **named: object) -> str:
    """Computes a stable SHA-256 hex fingerprint from positional and keyword inputs."""
    payload = json.dumps(
        {"parts": list(parts), "named": named},
        sort_keys=True,
        separators=(",", ":"),
        default=str,
    ).encode("utf-8")
    return hashlib.sha256(payload).hexdigest()


def cleanup_old_cache_versions(cache_root: Path | str, current_version: str) -> int:
    """Removes direct entries in ``cache_root`` whose names differ from ``current_version``.

    Plugins own their cache layout and version invalidation. Calling this during
    startup or ``plugin.configure`` sweeps superseded version directories while
    leaving ``current_version`` intact. Symlinks are unlinked without traversing
    into targets outside ``cache_root``.

    Returns:
        Number of superseded entries removed.
    """
    if not current_version or "/" in current_version or "\\" in current_version:
        raise ValueError(f"invalid current_version: {current_version!r}")
    if current_version in {".", ".."}:
        raise ValueError(f"invalid current_version: {current_version!r}")

    root = Path(cache_root)
    if not root.exists():
        return 0
    if not root.is_dir():
        raise NotADirectoryError(f"cache_root is not a directory: {root}")

    removed = 0
    for entry in root.iterdir():
        if entry.name == current_version:
            continue
        if entry.is_symlink() or entry.is_file():
            entry.unlink()
        elif entry.is_dir():
            shutil.rmtree(entry)
        else:
            entry.unlink()
        removed += 1
    return removed
