#!/usr/bin/env python3
"""Determine which CI jobs and Cargo packages are affected by a set of changes.

This script computes a sound transitive closure over the workspace Cargo graph
plus explicit cross-directory file dependencies (embedded assets, bundled Wasm
plugins, and test fixtures). Anything unrecognized or global (Cargo.toml,
Cargo.lock, CI scripts, vendor/) falls back to a full run.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# Crates that pull Bevy / Linux GUI / platform capture dependencies.
VIEWER_UI_CRATES = frozenset({"desktop_windows", "spatial_viewer_ui"})
VIEWER_APP_CRATES = frozenset({"spatial_viewer"})
VIEWER_CRATES = VIEWER_UI_CRATES | VIEWER_APP_CRATES
# Crates whose release tests must run whenever they (or their deps) change.
SANDBOX_RELEASE_CRATES = frozenset({"spatial_viewer_sandbox", "spatial_thread_time"})
# Crates that drive bundled Wasm plugin packing/rebuilding.
PLUGIN_BUILD_CRATES = frozenset({"spatial_viewer_pack", "spatial_viewer_sdk"})

# Global files whose modification triggers the entire CI suite.
GLOBAL_FILES = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "clippy.toml",
        "deny.toml",
        "rust-toolchain",
        "rust-toolchain.toml",
        ".github/workflows/ci.yml",
        "scripts/check.py",
        "scripts/ci_affected.py",
        "scripts/ci_cache_mtimes.py",
        "scripts/ci_prune_cache.py",
        "scripts/ci_run_crate_tests.py",
        "scripts/setup_sdks.py",
        "scripts/ci_memory_cap.py",
    }
)
GLOBAL_PREFIXES = (".cargo/", ".config/", ".github/actions/", "vendor/")

# Explicit cross-directory inputs read via include_str!/include_bytes!/CARGO_MANIFEST_DIR.
IMPLICIT_PREFIX_PACKAGES: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("assets/", ("spatial_viewer_ui",)),
    ("crates/spatial_viewer_sandbox/wit/", ("spatial_viewer_sdk",)),
    ("docs/fixtures/", ("spatial_api", "spatial_pca")),
    ("sdk/conformance/fixtures/", ("spatial_plugin_protocol",)),
    ("tests/fixtures/", ("spatial_host", "spatial_viewer")),
    ("plugins/", ("spatial_host",)),
    ("plugins/catalog-inspector/", ("spatial_host", "spatial_viewer", "spatial_viewer_sandbox")),
    ("plugins/dimensions/", ("spatial_host",)),
    ("plugins/embeddings/", ("spatial_host",)),
    ("plugins/image-morph/", ("spatial_viewer",)),
    ("plugins/scenery/", ("spatial_viewer_sandbox", "spatial_viewer")),
    ("plugins/spatial-minimap/", ("spatial_host", "spatial_viewer", "spatial_viewer_sandbox")),
)

# Integration tests in spatial_host spawn sibling plugin binaries from target/<profile>/.
HOST_INTEGRATION_HELPER_BINS = (
    "spatial-plugin-catalog-inspector",
    "spatial-plugin-dimensions",
)


def load_workspace_graph(root: Path = ROOT) -> tuple[dict[str, str], dict[str, set[str]]]:
    """Return (member_dir -> package_name, package_name -> direct workspace dependents)."""
    cargo_toml = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    members: list[str] = cargo_toml["workspace"]["members"]

    dir_to_pkg: dict[str, str] = {}
    pkg_manifests: dict[str, tuple[Path, dict]] = {}
    for rel in members:
        member_dir = (root / rel).resolve()
        manifest = tomllib.loads((member_dir / "Cargo.toml").read_text(encoding="utf-8"))
        pkg_name = manifest["package"]["name"]
        norm_rel = Path(rel).as_posix().rstrip("/")
        dir_to_pkg[norm_rel] = pkg_name
        pkg_manifests[pkg_name] = (member_dir, manifest)

    all_pkgs = set(pkg_manifests)
    path_to_pkg = {(root / d).resolve(): pkg for d, pkg in dir_to_pkg.items()}
    rev_deps: dict[str, set[str]] = {pkg: set() for pkg in all_pkgs}

    def collect_dep_tables(manifest: dict) -> list[dict]:
        tables = []
        for section in ("dependencies", "dev-dependencies", "build-dependencies"):
            if isinstance(manifest.get(section), dict):
                tables.append(manifest[section])
        for target_cfg in (manifest.get("target") or {}).values():
            if not isinstance(target_cfg, dict):
                continue
            for section in ("dependencies", "dev-dependencies", "build-dependencies"):
                if isinstance(target_cfg.get(section), dict):
                    tables.append(target_cfg[section])
        return tables

    for pkg_name, (member_dir, manifest) in pkg_manifests.items():
        for table in collect_dep_tables(manifest):
            for key, spec in table.items():
                dep_name = spec.get("package", key) if isinstance(spec, dict) else key
                if dep_name in all_pkgs and dep_name != pkg_name:
                    rev_deps[dep_name].add(pkg_name)
                if isinstance(spec, dict) and "path" in spec:
                    dep_path = (member_dir / spec["path"]).resolve()
                    target_pkg = path_to_pkg.get(dep_path)
                    if target_pkg and target_pkg != pkg_name:
                        rev_deps[target_pkg].add(pkg_name)

    return dir_to_pkg, rev_deps


def transitive_dependents(seeds: set[str], rev_deps: dict[str, set[str]]) -> set[str]:
    visited = set(seeds)
    stack = list(seeds)
    while stack:
        cur = stack.pop()
        for dep in rev_deps.get(cur, ()):
            if dep not in visited:
                visited.add(dep)
                stack.append(dep)
    return visited


def analyze_changes(
    changed_files: list[str] | None,
    *,
    root: Path = ROOT,
    force_full: bool = False,
) -> dict[str, object]:
    dir_to_pkg, rev_deps = load_workspace_graph(root)
    all_pkgs = sorted(rev_deps)
    all_core = sorted(p for p in all_pkgs if p not in VIEWER_CRATES)
    all_viewer = sorted(p for p in all_pkgs if p in VIEWER_CRATES)
    all_viewer_ui = sorted(p for p in all_pkgs if p in VIEWER_UI_CRATES)
    all_viewer_app = sorted(p for p in all_pkgs if p in VIEWER_APP_CRATES)

    def full_result(reason: str) -> dict[str, object]:
        return {
            "full": True,
            "reason": reason,
            "run_fmt": True,
            "run_scripts": True,
            "run_plugins": True,
            "run_sdk_python": True,
            "run_sdk_go": True,
            "run_conformance": True,
            "run_core": bool(all_core),
            "run_viewer": bool(all_viewer),
            "run_viewer_ui": bool(all_viewer_ui),
            "run_viewer_app": bool(all_viewer_app),
            "run_sandbox_release": True,
            "needs_sdks": True,
            "core_packages": all_core,
            "core_build_packages": all_core,
            "viewer_packages": all_viewer,
            "viewer_build_packages": all_viewer,
            "viewer_ui_packages": all_viewer_ui,
            "viewer_app_packages": all_viewer_app,
            "all_packages": all_pkgs,
        }

    if force_full or changed_files is None:
        return full_result("full run requested or no diff base available")

    normalized = [f.replace("\\", "/").removeprefix("./") for f in changed_files if f.strip()]
    if not normalized:
        return {
            "full": False,
            "reason": "no changed files",
            "run_fmt": False,
            "run_scripts": False,
            "run_plugins": False,
            "run_sdk_python": False,
            "run_sdk_go": False,
            "run_conformance": False,
            "run_core": False,
            "run_viewer": False,
            "run_viewer_ui": False,
            "run_viewer_app": False,
            "run_sandbox_release": False,
            "needs_sdks": False,
            "core_packages": [],
            "core_build_packages": [],
            "viewer_packages": [],
            "viewer_build_packages": [],
            "viewer_ui_packages": [],
            "viewer_app_packages": [],
            "all_packages": [],
        }

    # Sort member directories longest-first so nested prefixes match accurately.
    member_dirs = sorted(dir_to_pkg.items(), key=lambda kv: len(kv[0]), reverse=True)

    seed_pkgs: set[str] = set()
    run_fmt = False
    run_scripts = False
    run_plugins = False
    run_sdk_python = False
    run_sdk_go = False
    run_conformance = False
    any_workspace_rs = False

    for path in normalized:
        if path in GLOBAL_FILES or path.startswith(GLOBAL_PREFIXES):
            return full_result(f"global file changed: {path}")
        if path.endswith("/Cargo.toml") or path == "Cargo.toml":
            # A workspace member's Cargo.toml can change features or dependencies workspace-wide.
            return full_result(f"Cargo manifest changed: {path}")

        if path.endswith(".rs"):
            run_fmt = True

        matched_member = None
        for mdir, pkg in member_dirs:
            if path == mdir or path.startswith(mdir + "/"):
                matched_member = pkg
                break
        if matched_member is not None:
            seed_pkgs.add(matched_member)
            if path.endswith(".rs"):
                any_workspace_rs = True
        elif path.endswith(".rs") and not path.startswith("plugins/"):
            # Unrecognized Rust source outside known workspace crates: fail safe.
            return full_result(f"unmapped Rust file changed: {path}")

        for prefix, extra_pkgs in IMPLICIT_PREFIX_PACKAGES:
            if path.startswith(prefix):
                seed_pkgs.update(extra_pkgs)

        if path.startswith("plugins/"):
            run_plugins = True
            if path.endswith(".rs"):
                any_workspace_rs = True

        if path in (".gitignore", "t3.json") or path.startswith(("scripts/", "tests/")):
            run_scripts = True
        if path.startswith("sdk/python/"):
            run_sdk_python = True
            run_conformance = True
        if path.startswith("sdk/go/"):
            run_sdk_go = True
            run_conformance = True
        if path.startswith("sdk/conformance/"):
            run_conformance = True
            if path.startswith("sdk/conformance/fixtures/"):
                run_sdk_go = True
                run_sdk_python = True

    affected = transitive_dependents(seed_pkgs, rev_deps)
    if any_workspace_rs and "spatial_test_support" in rev_deps:
        # spatial_test_support audits all crates/ and plugins/ .rs files for script modes,
        # without implying its dependents changed.
        affected.add("spatial_test_support")
    if "spatial_viewer" in affected and "spatial_viewer_ui" in rev_deps:
        # spatial_viewer_ui::ui_audit and gallery_stamp inspect crates/spatial_viewer/src
        # and crates/spatial_viewer/clippy.toml.
        affected.add("spatial_viewer_ui")
    if affected & PLUGIN_BUILD_CRATES:
        run_plugins = True
    if "spatial_host" in affected:
        run_conformance = True

    core_packages = sorted(p for p in affected if p not in VIEWER_CRATES)
    viewer_packages = sorted(p for p in affected if p in VIEWER_CRATES)
    viewer_ui_packages = sorted(p for p in affected if p in VIEWER_UI_CRATES)
    viewer_app_packages = sorted(p for p in affected if p in VIEWER_APP_CRATES)
    run_sandbox_release = bool(affected & SANDBOX_RELEASE_CRATES)
    needs_sdks = bool(viewer_app_packages)

    return {
        "full": False,
        "reason": f"{len(normalized)} changed file(s)",
        "run_fmt": run_fmt,
        "run_scripts": run_scripts,
        "run_plugins": run_plugins,
        "run_sdk_python": run_sdk_python,
        "run_sdk_go": run_sdk_go,
        "run_conformance": run_conformance,
        "run_core": bool(core_packages),
        "run_viewer": bool(viewer_packages),
        "run_viewer_ui": bool(viewer_ui_packages),
        "run_viewer_app": bool(viewer_app_packages),
        "run_sandbox_release": run_sandbox_release,
        "needs_sdks": needs_sdks,
        "core_packages": core_packages,
        # Always unify Cargo feature resolution across the full scope when any
        # crate in that scope runs so scoped PRs reuse the warm target/ cache
        # without triggering feature-hash recompilation of shared dependencies.
        "core_build_packages": all_core if core_packages else [],
        "viewer_packages": viewer_packages,
        "viewer_build_packages": all_viewer if viewer_packages else [],
        "viewer_ui_packages": viewer_ui_packages,
        "viewer_app_packages": viewer_app_packages,
        "all_packages": sorted(affected),
    }


def git_changed_files(base: str, head: str, root: Path = ROOT) -> list[str] | None:
    if not base or set(base) == {"0"}:
        return None
    verify_base = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", f"{base}^{{commit}}"],
        cwd=root,
        capture_output=True,
        text=True,
    )
    if verify_base.returncode != 0:
        return None
    diff = subprocess.run(
        ["git", "diff", "--name-only", "--no-renames", "-z", f"{base}..{head}"],
        cwd=root,
        capture_output=True,
        text=True,
    )
    if diff.returncode != 0:
        return None
    return [p for p in diff.stdout.split("\0") if p]


def package_flags(packages: list[str]) -> str:
    return " ".join(f"-p {pkg}" for pkg in packages)


def nextest_package_filter(packages: list[str]) -> str:
    if not packages:
        return "none()"
    return " | ".join(f"package({pkg})" for pkg in packages)


def write_github_outputs(result: dict[str, object], output_path: Path) -> None:
    lines = []
    for key in (
        "full",
        "run_fmt",
        "run_scripts",
        "run_plugins",
        "run_sdk_python",
        "run_sdk_go",
        "run_conformance",
        "run_core",
        "run_viewer",
        "run_viewer_ui",
        "run_viewer_app",
        "run_sandbox_release",
        "needs_sdks",
    ):
        lines.append(f"{key}={'true' if result[key] else 'false'}")
    lines.append(f"core_flags={package_flags(result['core_packages'])}")  # type: ignore[arg-type]
    lines.append(f"core_build_flags={package_flags(result['core_build_packages'])}")  # type: ignore[arg-type]
    lines.append(f"core_nextest_filter={nextest_package_filter(result['core_packages'])}")  # type: ignore[arg-type]
    lines.append(f"viewer_flags={package_flags(result['viewer_packages'])}")  # type: ignore[arg-type]
    lines.append(f"viewer_build_flags={package_flags(result['viewer_build_packages'])}")  # type: ignore[arg-type]
    lines.append(f"viewer_ui_flags={package_flags(result['viewer_ui_packages'])}")  # type: ignore[arg-type]
    lines.append(f"viewer_ui_packages={' '.join(result['viewer_ui_packages'])}")  # type: ignore[arg-type]
    lines.append(f"viewer_app_flags={package_flags(result['viewer_app_packages'])}")  # type: ignore[arg-type]
    lines.append(f"all_flags={package_flags(result['all_packages'])}")  # type: ignore[arg-type]
    lines.append(
        f"need_host_helper_bins={'true' if 'spatial_host' in result['core_packages'] else 'false'}"  # type: ignore[operator]
    )
    lines.append(f"reason={result['reason']}")
    with output_path.open("a", encoding="utf-8") as fh:
        fh.write("\n".join(lines) + "\n")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base", default="", help="Base commit/ref for git diff (e.g. HEAD^1)")
    parser.add_argument("--head", default="HEAD", help="Head commit/ref for git diff")
    parser.add_argument("--full", action="store_true", help="Force a full CI run")
    parser.add_argument("--files", nargs="*", help="Explicit changed file list (overrides git diff)")
    parser.add_argument("--github-output", type=Path, help="Append outputs to GITHUB_OUTPUT")
    args = parser.parse_args()

    if args.full:
        changed = None
    elif args.files is not None:
        changed = args.files
    else:
        changed = git_changed_files(args.base, args.head, ROOT)

    result = analyze_changes(changed, root=ROOT, force_full=args.full)
    if args.github_output:
        write_github_outputs(result, args.github_output)
    print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
