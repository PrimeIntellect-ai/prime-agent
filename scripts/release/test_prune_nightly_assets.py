#!/usr/bin/env python3
"""Unit tests for scripts/release/prune_nightly_assets.py."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from urllib.parse import parse_qs, urlparse

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

import prune_nightly_assets as prune  # noqa: E402


ASSET_TEMPLATES = (
    "prime-agent-{v}-darwin-arm64.tar.gz",
    "prime-agent-{v}-darwin-x64.tar.gz",
    "prime-agent-{v}-linux-arm64.debug.gz",
    "prime-agent-{v}-linux-arm64.tar.gz",
    "prime-agent-{v}-linux-x64.debug.gz",
    "prime-agent-{v}-linux-x64.tar.gz",
    "prime-agent-{v}-win32-x64.tar.gz",
    "prime-agent-{v}.tgz",
    "sbom-spdx-{v}-aarch64-apple-darwin.json",
    "sbom-spdx-{v}-aarch64-unknown-linux-gnu.json",
    "sbom-spdx-{v}-x86_64-apple-darwin.json",
    "sbom-spdx-{v}-x86_64-pc-windows-msvc.json",
    "sbom-spdx-{v}-x86_64-unknown-linux-gnu.json",
)


def make_version_assets(bare_version: str, start_id: int) -> list[dict]:
    return [
        {"id": start_id + idx, "name": tmpl.format(v=bare_version)}
        for idx, tmpl in enumerate(ASSET_TEMPLATES)
    ]


class PruneNightlyAssetsTest(unittest.TestCase):
    def test_semver_ordering(self):
        v_099_17 = prune.parse_beta_version("0.9.9-beta.17")
        v_0107_2 = prune.parse_beta_version("v0.10.7-beta.2")
        v_0107_10 = prune.parse_beta_version("0.10.7-beta.10")
        v_100_1 = prune.parse_beta_version("v1.0.0-beta.1")

        self.assertGreater(v_0107_10, v_0107_2)
        self.assertGreater(v_0107_2, v_099_17)
        self.assertGreater(v_100_1, v_0107_10)

        # Lexicographically "0.9.9-beta.17" > "0.10.7-beta.10" and "beta.2" > "beta.10",
        # so numeric semver sorting must beat string sorting.
        assets = []
        next_id = 1
        for bare in ("0.9.9-beta.17", "0.10.6-beta.55", "0.10.7-beta.2", "0.10.7-beta.3", "0.10.7-beta.10"):
            batch = make_version_assets(bare, next_id)
            assets.extend(batch)
            next_id += len(batch)

        plan = prune.plan_prune(assets, keep_versions=3)
        self.assertEqual(
            [v.bare for v in plan.kept_versions],
            ["0.10.7-beta.10", "0.10.7-beta.3", "0.10.7-beta.2"],
        )
        deleted_versions = {
            prune.extract_asset_beta_version(a["name"]).bare for a in plan.delete_assets
        }
        self.assertEqual(deleted_versions, {"0.9.9-beta.17", "0.10.6-beta.55"})
        self.assertEqual(len(plan.delete_assets), 2 * len(ASSET_TEMPLATES))

    def test_preserves_all_unversioned_channel_files(self):
        unversioned_names = [
            "beta.json",
            "manifest.json",
            "SHA256SUMS",
            "install.sh",
            "install-beta.sh",
            "install.ps1",
            "latest.json",
            "prime-agent-linux.debug.gz",
            "sbom-spdx-linux.json",
            "prime-agent-0.10.7-linux-x64.tar.gz",
        ]
        assets = [{"id": i + 1, "name": name} for i, name in enumerate(unversioned_names)]
        assets.extend(make_version_assets("0.10.6-beta.1", 100))
        assets.extend(make_version_assets("0.10.7-beta.1", 200))

        for name in unversioned_names:
            self.assertIsNone(prune.extract_asset_beta_version(name), name)

        plan = prune.plan_prune(
            assets,
            target_version="v0.10.7-beta.2",
            current_version="v0.10.7-beta.1",
            keep_versions=1,
        )
        kept_names = {a["name"] for a in plan.kept_assets}
        deleted_names = {a["name"] for a in plan.delete_assets}

        for name in unversioned_names:
            self.assertIn(name, kept_names)
            self.assertNotIn(name, deleted_names)

        # Even with keep_versions=1, current (0.10.7-beta.1) is pinned; 0.10.6-beta.1 is deleted.
        self.assertEqual(len(plan.delete_assets), len(ASSET_TEMPLATES))
        self.assertTrue(all("0.10.6-beta.1" in n for n in deleted_names))

    def test_preserves_current_and_target_even_when_older_than_top_n(self):
        assets = [{"id": 1, "name": "beta.json"}, {"id": 2, "name": "SHA256SUMS"}]
        next_id = 100
        for beta_num in range(1, 7):
            batch = make_version_assets(f"0.10.7-beta.{beta_num}", next_id)
            assets.extend(batch)
            next_id += len(batch)

        plan = prune.plan_prune(
            assets,
            current_version="v0.10.7-beta.2",
            target_version="v0.10.7-beta.1",
            keep_versions=3,
        )
        self.assertEqual(
            [v.bare for v in plan.kept_versions],
            [
                "0.10.7-beta.6",
                "0.10.7-beta.5",
                "0.10.7-beta.4",
                "0.10.7-beta.2",
                "0.10.7-beta.1",
            ],
        )
        deleted_versions = {
            prune.extract_asset_beta_version(a["name"]).bare for a in plan.delete_assets
        }
        self.assertEqual(deleted_versions, {"0.10.7-beta.3"})
        self.assertEqual(len(plan.delete_assets), len(ASSET_TEMPLATES))

        # Empty string current_version is treated as absent.
        plan_no_current = prune.plan_prune(
            assets,
            current_version="",
            target_version="v0.10.7-beta.1",
            keep_versions=0,
        )
        self.assertEqual([v.bare for v in plan_no_current.kept_versions], ["0.10.7-beta.1"])
        self.assertEqual(len(plan_no_current.delete_assets), 5 * len(ASSET_TEMPLATES))

    def test_self_heals_from_over_1000_assets_with_pagination(self):
        # 80 versions * 13 assets = 1,040 versioned + 4 unversioned = 1,044 assets (> 1,000 cap).
        unversioned = [
            {"id": 1, "name": "beta.json"},
            {"id": 2, "name": "manifest.json"},
            {"id": 3, "name": "SHA256SUMS"},
            {"id": 4, "name": "install-beta.sh"},
        ]
        all_assets = list(unversioned)
        next_id = 100
        for beta_num in range(1, 81):
            batch = make_version_assets(f"0.10.6-beta.{beta_num}", next_id)
            all_assets.extend(batch)
            next_id += len(batch)
        self.assertGreater(len(all_assets), 1000)

        fetched_pages: list[int] = []
        deleted_ids: list[int] = []

        def fake_runner(args: list[str]) -> str:
            if args == ["repos/owner/repo/releases/tags/nightly"]:
                return json.dumps({"id": 424242, "tag_name": "nightly"})
            if len(args) == 1 and args[0].startswith("repos/owner/repo/releases/424242/assets?"):
                query = parse_qs(urlparse(args[0]).query)
                per_page = int(query["per_page"][0])
                page = int(query["page"][0])
                fetched_pages.append(page)
                start = (page - 1) * per_page
                return json.dumps(all_assets[start : start + per_page])
            if args[:2] == ["--method", "DELETE"] and args[2].startswith("repos/owner/repo/releases/assets/"):
                deleted_ids.append(int(args[2].rsplit("/", 1)[1]))
                return ""
            raise AssertionError(f"unexpected gh api call: {args}")

        plan = prune.prune_release(
            "owner/repo",
            tag="nightly",
            target_version="v0.10.7-beta.1",
            current_version="v0.10.6-beta.80",
            keep_versions=3,
            dry_run=False,
            runner=fake_runner,
        )

        # 1,044 assets at 100/page -> 11 pages.
        self.assertEqual(fetched_pages, list(range(1, 12)))
        self.assertEqual(plan.total_assets, 1044)
        # Keep top 3 newest including target: 0.10.7-beta.1, 0.10.6-beta.80, 0.10.6-beta.79.
        self.assertEqual(
            [v.bare for v in plan.kept_versions],
            ["0.10.7-beta.1", "0.10.6-beta.80", "0.10.6-beta.79"],
        )
        # 78 older versions deleted -> 78 * 13 = 1,014 deletions.
        self.assertEqual(len(plan.delete_assets), 78 * len(ASSET_TEMPLATES))
        self.assertEqual(len(deleted_ids), 78 * len(ASSET_TEMPLATES))
        # Remaining assets before uploading target: 4 unversioned + 2 * 13 = 30 (well below 1,000).
        self.assertEqual(len(plan.kept_assets), 4 + 2 * len(ASSET_TEMPLATES))
        for item in unversioned:
            self.assertNotIn(item["id"], deleted_ids)
        # Oldest version deleted first.
        first_deleted_version = prune.extract_asset_beta_version(plan.delete_assets[0]["name"])
        self.assertEqual(first_deleted_version.bare, "0.10.6-beta.1")

    def test_dry_run_performs_no_deletions(self):
        assets = [{"id": 1, "name": "beta.json"}]
        assets.extend(make_version_assets("0.10.6-beta.1", 10))
        assets.extend(make_version_assets("0.10.6-beta.2", 30))
        assets.extend(make_version_assets("0.10.6-beta.3", 50))
        assets.extend(make_version_assets("0.10.6-beta.4", 70))

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_gh = root / "gh"
            calls_log = root / "calls.jsonl"
            assets_file = root / "assets.json"
            assets_file.write_text(json.dumps(assets))
            fake_gh.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "with open(os.environ['CALLS_LOG'], 'a') as f:\n"
                "    f.write(json.dumps(args) + '\\n')\n"
                "if args[0] == 'api' and args[1].endswith('/releases/tags/nightly'):\n"
                "    print(json.dumps({'id': 77}))\n"
                "elif args[0] == 'api' and '/releases/77/assets?' in args[1]:\n"
                "    print(pathlib.Path(os.environ['ASSETS_FILE']).read_text())\n"
                "else:\n"
                "    sys.exit(2)\n"
            )
            fake_gh.chmod(0o755)
            env = dict(
                os.environ,
                PATH=f"{root}:{os.environ['PATH']}",
                CALLS_LOG=str(calls_log),
                ASSETS_FILE=str(assets_file),
            )
            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_DIR / "prune_nightly_assets.py"),
                    "--repo",
                    "owner/repo",
                    "--tag",
                    "nightly",
                    "--target-version",
                    "v0.10.6-beta.5",
                    "--current-version",
                    "v0.10.6-beta.4",
                    "--keep-versions",
                    "3",
                    "--dry-run",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("would delete 26 asset(s)", result.stdout)
            self.assertIn("[dry-run] delete asset 10: prime-agent-0.10.6-beta.1", result.stdout)
            calls = [json.loads(line) for line in calls_log.read_text().splitlines()]
            self.assertFalse(any("DELETE" in call for call in calls))

    def test_validation_fails_closed(self):
        with self.assertRaises(ValueError):
            prune.parse_beta_version("v0.10.7")
        with self.assertRaises(ValueError):
            prune.parse_beta_version("not-a-version")
        with self.assertRaises(ValueError):
            prune.plan_prune([], keep_versions=-1)
        with self.assertRaises(ValueError):
            prune.plan_prune([{"id": "not-an-int", "name": "beta.json"}])
        with self.assertRaises(ValueError):
            prune.plan_prune([{"id": True, "name": "beta.json"}])


if __name__ == "__main__":
    unittest.main()
