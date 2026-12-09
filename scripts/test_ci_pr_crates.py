#!/usr/bin/env python3

from __future__ import annotations

import importlib.util
import os
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS_DIR))

import ci_pr_crates  # noqa: E402  (the tool under test)

MAPPER = SCRIPTS_DIR / "ci_pr_crates.py"
REPO_ROOT = SCRIPTS_DIR.parent

INTENDED_OVER_SELECTION = {
    "pa-agent": {"pa-ai", "pa-types"},
    "pa-tui": {"pa-core"},
    "pa-cli": {"pa-models"},
}


def manifest_direct_workspace_deps(manifest: dict) -> set[str]:
    root = tomllib.loads((REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    workspace_paths = {name for name, spec in root["workspace"]["dependencies"].items()
                       if isinstance(spec, dict) and "path" in spec}
    tables = [manifest, *manifest.get("target", {}).values()]
    return {name
            for table in tables
            for kind in ("dependencies", "dev-dependencies", "build-dependencies")
            for name, spec in table.get(kind, {}).items()
            if isinstance(spec, dict)
            and ("path" in spec or (spec.get("workspace") and name in workspace_paths))}


def run_mapper(rows: list[str]) -> tuple[int, str, dict[str, str]]:
    output = Path(tempfile.mkdtemp()) / "github-output"
    env = dict(os.environ)
    env["GITHUB_OUTPUT"] = str(output)
    listing = Path(tempfile.mkdtemp()) / "pr-files.tsv"
    listing.write_text("\n".join(rows) + "\n", encoding="utf-8")
    result = subprocess.run([sys.executable, str(MAPPER), str(listing)],
                            capture_output=True, text=True, env=env, check=False)
    outputs = {}
    for line in output.read_text().splitlines():
        key, _, value = line.partition("=")
        outputs[key] = value
    return result.returncode, result.stdout, outputs


class TheMappingTestCase(unittest.TestCase):

    def test_workspace_deps_matches_the_crate_manifests(self):
        manifests = {}
        for path in sorted((REPO_ROOT / "crates").glob("*/Cargo.toml")):
            manifest = tomllib.loads(path.read_text(encoding="utf-8"))
            manifests[manifest["package"]["name"]] = manifest
        self.assertEqual(set(ci_pr_crates.WORKSPACE_DEPS), set(manifests))
        for crate, manifest in manifests.items():
            expected = (manifest_direct_workspace_deps(manifest)
                        | INTENDED_OVER_SELECTION.get(crate, set()))
            actual = ci_pr_crates.WORKSPACE_DEPS[crate]
            self.assertEqual(actual, expected,
                             f"{crate}: missing {sorted(expected - actual)}, "
                             f"extra {sorted(actual - expected)}")

    def test_a_crate_only_pr_narrows_to_those_crates(self):
        rc, out, outputs = run_mapper([
            "crates/pa-daemon/src/main.rs",
            "crates/pa-daemon/src/roster.rs",
            "crates/pa-tui/src/view/runs.rs",
        ])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "pa-cli,pa-daemon,pa-perf,pa-tui")
        self.assertIn("crates (4: pa-cli, pa-daemon, pa-perf, pa-tui)", outputs["scope"])

    def test_any_non_crate_path_fails_safe_to_the_full_selection(self):
        rc, out, outputs = run_mapper([
            "crates/pa-core/src/lib.rs",
            ".github/workflows/ci.yml",
        ])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "")
        self.assertEqual(outputs["scope"], "all")
        self.assertIn("non-crate path .github/workflows/ci.yml", out)

    def test_a_changes_fragment_never_defeats_the_narrowing(self):
        rc, out, outputs = run_mapper([
            "crates/pa-daemon/src/main.rs",
            ".changes/daemon-fix.md",
        ])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "pa-cli,pa-daemon,pa-perf")
        self.assertIn("guaranteed-metadata path .changes/daemon-fix.md", out)

    def test_documentation_changes_do_not_defeat_crate_narrowing(self):
        rc, out, outputs = run_mapper([
            "crates/pa-core/src/lib.rs",
            "docs/architecture.md",
        ])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "pa-cli,pa-core,pa-daemon,pa-perf,pa-tui")
        self.assertIn("guaranteed-metadata path docs/architecture.md", out)

    def test_documentation_only_pr_keeps_the_full_selection(self):
        rc, out, outputs = run_mapper(["docs/architecture.md"])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "")
        self.assertEqual(outputs["scope"], "all")

    def test_a_fragment_only_pr_keeps_the_full_selection(self):
        rc, out, outputs = run_mapper([".changes/fix.md"])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "")
        self.assertEqual(outputs["scope"], "all")
        self.assertIn("no crate paths in the change list", out)

    def test_a_lookalike_prefix_is_not_the_metadata_class(self):
        rc, out, outputs = run_mapper([
            "crates/pa-core/src/lib.rs",
            ".changes-archive/old.md",
        ])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "")
        self.assertIn("non-crate path .changes-archive/old.md", out)

    def test_a_metadata_crate_rename_counts_the_crate_side(self):
        rc, out, outputs = run_mapper([
            "crates/pa-tui/src/moved.rs\t.changes/old-fragment.md",
        ])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "pa-cli,pa-tui")

    def test_the_infrastructural_classes_still_fail_safe(self):
        for path in [
            ".github/workflows/ci.yml",
            "scripts/ci_test_shard.py",
            "vendor/crossterm/src/lib.rs",
            "prime-agent-runtime/src/rlm/repl.py",
            "README.md",
            "Cargo.toml",
            "install-rust.sh",
        ]:
            with self.subTest(path=path):
                rc, out, outputs = run_mapper([
                    "crates/pa-core/src/lib.rs",
                    path,
                ])
                self.assertEqual(rc, 0, out)
                self.assertEqual(outputs["crates"], "", out)
                self.assertIn(f"non-crate path {path}", out)

    def test_a_renames_removed_side_counts_too(self):
        rc, out, outputs = run_mapper([
            "crates/pa-cli/src/new.rs\tREADME.md",
        ])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "")
        self.assertIn("non-crate path README.md", out)

    def test_a_rename_within_crates_narrows_to_both_crates(self):
        rc, out, outputs = run_mapper([
            "crates/pa-tui/src/editor/selection.rs\tcrates/pa-tui/src/selection.rs",
        ])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "pa-cli,pa-tui")

    def test_pa_types_only_runs_every_crate(self):
        rc, out, outputs = run_mapper(["crates/pa-types/src/lib.rs"])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], ",".join(sorted(ci_pr_crates.WORKSPACE_DEPS)))

    def test_pa_tui_only_runs_pa_cli_too(self):
        rc, out, outputs = run_mapper(["crates/pa-tui/src/lib.rs"])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "pa-cli,pa-tui")

    def test_pa_telemetry_only_runs_all_dependents(self):
        rc, out, outputs = run_mapper(["crates/pa-telemetry/src/lib.rs"])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"],
                         "pa-cli,pa-core,pa-daemon,pa-perf,pa-telemetry,pa-tui")

    def test_an_unknown_crate_fails_safe(self):
        rc, out, outputs = run_mapper(["crates/pa-future/src/lib.rs"])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "")
        self.assertIn("unknown crate pa-future", out)

    def test_an_empty_filename_row_fails_safe(self):
        rc, out, outputs = run_mapper([
            "\tcrates/pa-core/src/lib.rs",
            "crates/pa-daemon/src/lib.rs",
        ])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "")
        self.assertEqual(outputs["scope"], "all")
        self.assertIn("empty filename", out)

    def test_a_null_field_read_also_fails_safe(self):
        rc, out, outputs = run_mapper([
            "null\tdocs/removed.md",
            "crates/pa-core/src/lib.rs",
        ])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "")

    def test_an_empty_list_fails_safe_to_the_full_selection(self):
        rc, out, outputs = run_mapper([])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "")
        self.assertEqual(outputs["scope"], "all")

    def test_a_whitespace_prefixed_path_is_a_non_crate_path(self):
        rc, out, outputs = run_mapper([
            " crates/pa-core/src/lib.rs",
            "crates/pa-tui/src/lib.rs",
        ])
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "")
        self.assertIn("non-crate path  crates/pa-core/src/lib.rs", out)

    def test_the_files_api_ceiling_fails_safe(self):
        rows = ["crates/pa-core/src/lib.rs"] * ci_pr_crates.FILES_API_CEILING
        rc, out, outputs = run_mapper(rows)
        self.assertEqual(rc, 0, out)
        self.assertEqual(outputs["crates"], "")
        self.assertIn("ceiling", out)


if __name__ == "__main__":
    unittest.main(verbosity=2)
