"""Tests for scripts/ci_affected.py."""

from __future__ import annotations

import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))

import ci_affected  # noqa: E402


class CiAffectedTests(unittest.TestCase):
    def test_viewer_leaf_change_scopes_only_viewer_and_audit(self) -> None:
        result = ci_affected.analyze_changes(
            [
                "crates/spatial_viewer/src/billboard_menu.rs",
                "crates/spatial_viewer/src/main.rs",
            ],
            root=ROOT,
        )
        self.assertFalse(result["full"])
        self.assertTrue(result["run_fmt"])
        self.assertTrue(result["run_viewer"])
        self.assertTrue(result["run_viewer_ui"])
        self.assertTrue(result["run_viewer_app"])
        self.assertTrue(result["needs_sdks"])
        self.assertEqual(result["viewer_packages"], ["spatial_viewer", "spatial_viewer_ui"])
        self.assertEqual(
            result["viewer_build_packages"],
            ["desktop_windows", "spatial_viewer", "spatial_viewer_ui"],
        )
        self.assertEqual(result["viewer_ui_packages"], ["spatial_viewer_ui"])
        self.assertEqual(result["viewer_app_packages"], ["spatial_viewer"])
        self.assertEqual(result["core_packages"], ["spatial_test_support"])
        self.assertIn("spatial_host", result["core_build_packages"])
        self.assertEqual(
            ci_affected.nextest_package_filter(result["core_packages"]),
            "package(spatial_test_support)",
        )
        self.assertFalse(result["run_sandbox_release"])
        self.assertFalse(result["run_plugins"])
        self.assertFalse(result["run_conformance"])
        self.assertFalse(result["run_sdk_go"])
        self.assertFalse(result["run_sdk_python"])
        self.assertFalse(result["run_scripts"])

    def test_docs_or_makefile_change_skips_heavy_jobs(self) -> None:
        result = ci_affected.analyze_changes(["Makefile", "README.md"], root=ROOT)
        self.assertFalse(result["full"])
        self.assertFalse(result["run_fmt"])
        self.assertFalse(result["run_core"])
        self.assertFalse(result["run_viewer"])
        self.assertFalse(result["run_conformance"])
        self.assertFalse(result["run_plugins"])
        self.assertFalse(result["run_scripts"])

    def test_go_sdk_change_runs_go_and_conformance_only(self) -> None:
        result = ci_affected.analyze_changes(["sdk/go/plugin.go"], root=ROOT)
        self.assertFalse(result["full"])
        self.assertTrue(result["run_sdk_go"])
        self.assertTrue(result["run_conformance"])
        self.assertFalse(result["run_sdk_python"])
        self.assertFalse(result["run_core"])
        self.assertFalse(result["run_viewer"])

    def test_spatial_api_change_propagates_transitively(self) -> None:
        result = ci_affected.analyze_changes(["crates/spatial_api/src/lib.rs"], root=ROOT)
        self.assertFalse(result["full"])
        self.assertIn("spatial_host", result["core_packages"])
        self.assertIn("spatial_viewer_sandbox", result["core_packages"])
        self.assertIn("spatial_viewer_ui", result["viewer_packages"])
        self.assertIn("spatial_viewer", result["viewer_packages"])
        self.assertTrue(result["run_conformance"])
        self.assertTrue(result["run_sandbox_release"])

    def test_global_files_trigger_full_run(self) -> None:
        for path in (
            "Cargo.lock",
            "Cargo.toml",
            "clippy.toml",
            ".github/workflows/ci.yml",
            ".cargo/config.toml",
            "crates/spatial_host/Cargo.toml",
        ):
            with self.subTest(path=path):
                result = ci_affected.analyze_changes([path], root=ROOT)
                self.assertTrue(result["full"])
                self.assertTrue(result["run_core"])
                self.assertTrue(result["run_viewer"])
                self.assertTrue(result["run_conformance"])
                self.assertTrue(result["run_plugins"])
                self.assertTrue(result["run_sandbox_release"])

    def test_implicit_cross_directory_assets_and_plugins(self) -> None:
        assets = ci_affected.analyze_changes(["assets/icons/menu.svg"], root=ROOT)
        self.assertEqual(assets["viewer_packages"], ["spatial_viewer", "spatial_viewer_ui"])
        self.assertTrue(assets["run_viewer_ui"])
        self.assertTrue(assets["run_viewer_app"])
        self.assertEqual(assets["viewer_ui_packages"], ["spatial_viewer_ui"])
        self.assertTrue(assets["needs_sdks"])

        scenery = ci_affected.analyze_changes(["plugins/scenery/viewer/src/lib.rs"], root=ROOT)
        self.assertTrue(scenery["run_plugins"])
        self.assertTrue(scenery["run_sandbox_release"])
        self.assertIn("spatial_viewer_sandbox", scenery["core_packages"])
        self.assertIn("spatial_viewer", scenery["viewer_packages"])

        golden_frames = ci_affected.analyze_changes(
            ["sdk/conformance/fixtures/golden_frames.json"], root=ROOT
        )
        self.assertTrue(golden_frames["run_conformance"])
        self.assertTrue(golden_frames["run_sdk_go"])
        self.assertTrue(golden_frames["run_sdk_python"])
        self.assertIn("spatial_plugin_protocol", golden_frames["core_packages"])

        pca_fixture = ci_affected.analyze_changes(["docs/fixtures/v1/pca/sample.json"], root=ROOT)
        self.assertIn("spatial_pca", pca_fixture["core_packages"])
        self.assertIn("spatial_api", pca_fixture["core_packages"])

        morph = ci_affected.analyze_changes(["plugins/image-morph/viewer/image-morph.wasm"], root=ROOT)
        self.assertTrue(morph["run_plugins"])
        self.assertIn("spatial_viewer", morph["viewer_packages"])
        self.assertIn("spatial_host", morph["core_packages"])

        for wasm_path in (
            "plugins/spatial-minimap/viewer/spatial-minimap.wasm",
            "plugins/catalog-inspector/viewer/catalog-lens.wasm",
        ):
            with self.subTest(path=wasm_path):
                res = ci_affected.analyze_changes([wasm_path], root=ROOT)
                self.assertTrue(res["run_sandbox_release"])
                self.assertIn("spatial_viewer_sandbox", res["core_packages"])
                self.assertIn("spatial_viewer", res["viewer_packages"])

        for script_cfg in (".gitignore", "t3.json"):
            with self.subTest(path=script_cfg):
                res = ci_affected.analyze_changes([script_cfg], root=ROOT)
                self.assertTrue(res["run_scripts"])

        wit = ci_affected.analyze_changes(
            ["crates/spatial_viewer_sandbox/wit/spatial-viewer.wit"], root=ROOT
        )
        self.assertTrue(wit["run_plugins"])
        self.assertTrue(wit["run_sandbox_release"])
        self.assertIn("spatial_viewer_sdk", wit["core_packages"])
        self.assertIn("spatial_viewer_sandbox", wit["core_packages"])
        self.assertIn("spatial_viewer", wit["viewer_packages"])

    def test_git_changed_files_reports_both_sides_of_a_rename(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            git = lambda *args: subprocess.run(  # noqa: E731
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
                cwd=repo,
                check=True,
                capture_output=True,
            )
            git("init")
            (repo / "crates" / "a").mkdir(parents=True)
            (repo / "docs").mkdir()
            (repo / "crates" / "a" / "x.rs").write_text("pub fn moved() {}\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "init")
            git("mv", "crates/a/x.rs", "docs/x.txt")
            git("commit", "-m", "rename")

            changed = ci_affected.git_changed_files("HEAD~1", "HEAD", root=repo)
            self.assertEqual(changed, ["crates/a/x.rs", "docs/x.txt"])

    def test_viewer_ui_always_implies_viewer_app_for_shared_clippy(self) -> None:
        """rust-viewer-ui-* relies on rust-viewer-* shard 1 to run unified clippy."""
        dir_to_pkg, _ = ci_affected.load_workspace_graph(ROOT)
        for member_dir in dir_to_pkg:
            result = ci_affected.analyze_changes([f"{member_dir}/src/lib.rs"], root=ROOT)
            if result["run_viewer_ui"]:
                self.assertTrue(
                    result["run_viewer_app"],
                    f"{member_dir} triggered run_viewer_ui without run_viewer_app",
                )
                self.assertEqual(
                    result["viewer_build_packages"],
                    sorted(ci_affected.VIEWER_CRATES),
                )

    def test_all_cross_directory_includes_are_covered(self) -> None:
        """Guard against new cross-directory include/path/fixture reads escaping IMPLICIT_PREFIX_PACKAGES."""
        path_patterns = (
            re.compile(r'include_(?:str|bytes)!\(\s*"(\.\./[^"]+)"'),
            re.compile(r'include_(?:str|bytes)!\(\s*concat!\(\s*"(\.\./[^"]+)"'),
            re.compile(r'#\[path\s*=\s*"(\.\./[^"]+)"\]'),
            re.compile(r'\bpath\s*:\s*"(\.\./[^"]+)"'),
            re.compile(r'"(\.\./\.\./(?:assets|docs/fixtures|plugins|sdk/conformance|tests/fixtures)[^"]*)"'),
        )
        dir_to_pkg, rev_deps = ci_affected.load_workspace_graph(ROOT)
        sorted_dirs = sorted(dir_to_pkg, key=len, reverse=True)
        known_prefixes = tuple(p for p, _ in ci_affected.IMPLICIT_PREFIX_PACKAGES)
        for base_dir in ("crates", "plugins"):
            for rs in (ROOT / base_dir).rglob("*.rs"):
                text = rs.read_text(encoding="utf-8", errors="replace")
                src_rel = rs.relative_to(ROOT).as_posix()
                src_dir = next((d for d in sorted_dirs if src_rel.startswith(d + "/")), None)
                src_pkg = dir_to_pkg.get(src_dir, "") if src_dir else ""
                for pattern in path_patterns:
                    for match in pattern.finditer(text):
                        rel_target = match.group(1)
                        # CARGO_MANIFEST_DIR-relative paths (`../../...`) and wit-bindgen `path:`
                        # resolve from the crate root (or src/ for wit-bindgen); check crate root
                        # first and fall back to rs.parent when needed.
                        if pattern in (path_patterns[-1], path_patterns[-2]) and src_dir:
                            candidate = (ROOT / src_dir / rel_target).resolve()
                            base = ROOT / src_dir if candidate.exists() else rs.parent
                        else:
                            base = rs.parent
                        resolved = (base / rel_target).resolve()
                        try:
                            rel = resolved.relative_to(ROOT).as_posix()
                        except ValueError:
                            continue
                        same_crate = bool(src_dir and rel.startswith(src_dir + "/"))
                        if same_crate:
                            continue
                        target_dir = next((d for d in sorted_dirs if rel.startswith(d + "/")), None)
                        target_pkg = dir_to_pkg.get(target_dir, "") if target_dir else ""
                        # If the target lives in another workspace crate that already triggers src_pkg
                        # transitively via Cargo's dependency graph, no implicit mapping is needed.
                        if target_pkg and not rel.startswith("plugins/"):
                            if src_pkg and src_pkg in ci_affected.transitive_dependents({target_pkg}, rev_deps):
                                continue
                        self.assertTrue(
                            any(rel.startswith(prefix) or (rel + "/") == prefix for prefix in known_prefixes),
                            f"{src_rel} references {rel}, which is not in IMPLICIT_PREFIX_PACKAGES",
                        )


if __name__ == "__main__":
    unittest.main()
