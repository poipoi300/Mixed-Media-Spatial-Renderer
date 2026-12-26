#!/usr/bin/env python3
"""Build Cargo tests with unified package flags and execute only selected crates.

Sharing a Cargo `target/` cache across parallel CI jobs requires passing the
same `-p` package set to Cargo so dependency feature resolution stays
identical (avoiding multi-minute Bevy/Windows recompiles). This helper builds
with `--build-flags`, extracts the compiled test executables belonging to
`--run-packages`, and runs them with `--no-fail-fast` semantics.
"""

from __future__ import annotations

import argparse
import json
import os
import shlex
import subprocess
import sys
import tomllib
from pathlib import Path


def package_name_for_manifest(manifest_path: str, cache: dict[str, str]) -> str:
    if manifest_path not in cache:
        data = tomllib.loads(Path(manifest_path).read_text(encoding="utf-8"))
        cache[manifest_path] = data["package"]["name"]
    return cache[manifest_path]


def collect_test_executables(
    json_lines: list[str],
    run_packages: set[str],
) -> list[dict[str, str]]:
    """Return sorted executable records for test artifacts in `run_packages`."""
    manifest_cache: dict[str, str] = {}
    seen: set[str] = set()
    entries: list[dict[str, str]] = []

    for line in json_lines:
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if msg.get("reason") != "compiler-artifact":
            continue
        executable = msg.get("executable")
        if not executable or not (msg.get("profile") or {}).get("test"):
            continue
        manifest_path = msg.get("manifest_path")
        if not manifest_path:
            continue
        pkg_name = package_name_for_manifest(manifest_path, manifest_cache)
        if pkg_name not in run_packages or executable in seen:
            continue
        seen.add(executable)
        target = msg.get("target") or {}
        entries.append(
            {
                "package": pkg_name,
                "target": str(target.get("name", Path(executable).name)),
                "executable": executable,
                "manifest_dir": str(Path(manifest_path).parent),
            }
        )

    entries.sort(key=lambda e: (e["package"], e["target"], e["executable"]))
    return entries


def build_tests(build_flags: list[str], run_packages: set[str]) -> list[dict[str, str]]:
    cmd = [
        "cargo",
        "test",
        "--locked",
        *build_flags,
        "--no-run",
        "--message-format=json-render-diagnostics",
    ]
    print(f"[ci-run-crate-tests] building: {' '.join(cmd)}", flush=True)
    proc = subprocess.run(cmd, stdout=subprocess.PIPE, text=True)
    if proc.returncode != 0:
        sys.exit(proc.returncode)
    entries = collect_test_executables(proc.stdout.splitlines(), run_packages)
    if not entries:
        print(
            f"[ci-run-crate-tests] error: no test executables built for packages {sorted(run_packages)}",
            file=sys.stderr,
        )
        sys.exit(1)
    return entries


def run_entries(entries: list[dict[str, str]]) -> int:
    failures: list[str] = []
    for entry in entries:
        label = f"{entry['package']}::{entry['target']}"
        print(f"\n[ci-run-crate-tests] running {label} ({entry['executable']})", flush=True)
        env = os.environ.copy()
        env["CARGO_MANIFEST_DIR"] = entry["manifest_dir"]
        env["CARGO_PKG_NAME"] = entry["package"]
        result = subprocess.run(
            [entry["executable"]],
            cwd=entry["manifest_dir"],
            env=env,
        )
        if result.returncode != 0:
            failures.append(f"{label} (exit {result.returncode})")

    if failures:
        print(f"\n[ci-run-crate-tests] FAILED: {', '.join(failures)}", file=sys.stderr)
        return 1
    print(f"\n[ci-run-crate-tests] PASSED all {len(entries)} test binary(ies)", flush=True)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="mode", required=True)

    for name in ("build", "test"):
        p = sub.add_parser(name)
        p.add_argument(
            "--build-flags",
            required=True,
            help="Unified Cargo -p flags string (e.g. '-p desktop_windows -p spatial_viewer_ui -p spatial_viewer').",
        )
        p.add_argument(
            "--run-packages",
            nargs="+",
            required=True,
            help="Crate names whose compiled test binaries should be executed.",
        )
        if name == "build":
            p.add_argument("--manifest", type=Path, required=True)

    run_p = sub.add_parser("run")
    run_p.add_argument("--manifest", type=Path, required=True)

    args = parser.parse_args()
    if args.mode == "build":
        entries = build_tests(shlex.split(args.build_flags), set(args.run_packages))
        args.manifest.parent.mkdir(parents=True, exist_ok=True)
        args.manifest.write_text(json.dumps(entries, indent=2), encoding="utf-8")
        print(f"[ci-run-crate-tests] recorded {len(entries)} binary(ies) to {args.manifest}", flush=True)
        return 0
    if args.mode == "run":
        entries = json.loads(args.manifest.read_text(encoding="utf-8"))
        return run_entries(entries)

    entries = build_tests(shlex.split(args.build_flags), set(args.run_packages))
    return run_entries(entries)


if __name__ == "__main__":
    sys.exit(main())
