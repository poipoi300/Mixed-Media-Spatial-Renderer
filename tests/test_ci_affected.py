"""Tests for scripts/ci_affected.py."""

from __future__ import annotations

import re
import sys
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
        self.assertFalse(result["run_viewer_ui"])
        self.assertTrue(result["run_viewer_app"])
        self.assertTrue(result["needs_sdks"])
        self.assertEqual(result["viewer_packages"], ["spatial_viewer"])
        self.assertEqual(
            result["viewer_build_packages"],
            ["desktop_windows", "spatial_viewer", "spatial_viewer_ui"],
        )
        self.assertEqual(result["viewer_ui_packages"], [])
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
        """Guard against new include_str!/include_bytes! paths escaping IMPLICIT_PREFIX_PACKAGES."""
        include_re = re.compile(r'include_(?:str|bytes)!\(\s*"(\.\./[^"]+)"')
        dir_to_pkg, _ = ci_affected.load_workspace_graph(ROOT)
        known_prefixes = tuple(p for p, _ in ci_affected.IMPLICIT_PREFIX_PACKAGES)
        for base_dir in ("crates", "plugins"):
            for rs in (ROOT / base_dir).rglob("*.rs"):
                text = rs.read_text(encoding="utf-8", errors="replace")
                for match in include_re.finditer(text):
                    resolved = (rs.parent / match.group(1)).resolve()
                    try:
                        rel = resolved.relative_to(ROOT).as_posix()
                    except ValueError:
                        continue
                    # Ignore includes within the same crate directory.
                    src_rel = rs.relative_to(ROOT).as_posix()
                    same_crate = any(
                        src_rel.startswith(d + "/") and rel.startswith(d + "/")
                        for d in dir_to_pkg
                    )
                    if same_crate:
                        continue
                    # Ignore includes referencing another crate's source (covered by workspace graph).
                    in_another_crate = any(rel.startswith(d + "/") for d in dir_to_pkg)
                    if in_another_crate and not rel.startswith("plugins/"):
                        continue
                    self.assertTrue(
                        any(rel.startswith(prefix) for prefix in known_prefixes),
                        f"{src_rel} includes {rel}, which is not in IMPLICIT_PREFIX_PACKAGES",
                    )


if __name__ == "__main__":
    unittest.main()
