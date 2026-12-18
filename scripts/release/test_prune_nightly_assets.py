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

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

import prune_nightly_assets as prune  # noqa: E402


ASSET_TEMPLATES = (
    "prime-agent-{v}-darwin-arm64.tar.gz",
    "prime-agent-{v}-linux-x64.debug.gz",
    "prime-agent-{v}-linux-x64.tar.gz",
    "prime-agent-{v}.tgz",
    "sbom-spdx-{v}-x86_64-unknown-linux-gnu.json",
)


def version_assets(*bare_versions: str) -> list[tuple[int, str]]:
    names = [tmpl.format(v=v) for v in bare_versions for tmpl in ASSET_TEMPLATES]
    return [(100 + i, name) for i, name in enumerate(names)]


def deleted_versions(stale: list[tuple[int, str]]) -> list[prune.Version]:
    return list(dict.fromkeys(prune.asset_version(name) for _, name in stale))


class PruneNightlyAssetsTest(unittest.TestCase):
    def test_keeps_newest_by_semver_not_string_order(self):
        assets = version_assets("0.9.9-beta.17", "0.10.6-beta.55", "0.10.7-beta.2", "0.10.7-beta.3", "0.10.7-beta.10")
        stale = prune.assets_to_delete(assets, set())
        self.assertEqual(deleted_versions(stale), [(0, 9, 9, 17), (0, 10, 6, 55)])
        self.assertEqual(len(stale), 2 * len(ASSET_TEMPLATES))

    def test_keeps_pinned_versions_and_unversioned_files(self):
        unversioned = [
            "beta.json",
            "manifest.json",
            "SHA256SUMS",
            "install-beta.sh",
            "prime-agent-linux.debug.gz",
            "sbom-spdx-linux.json",
            "prime-agent-0.10.7-linux-x64.tar.gz",
        ]
        assets = [(i, name) for i, name in enumerate(unversioned)]
        assets += version_assets(*(f"0.10.7-beta.{n}" for n in range(1, 8)))
        pinned = {prune.parse_beta_version("v0.10.7-beta.1"), prune.parse_beta_version("v0.10.7-beta.2")}
        stale = prune.assets_to_delete(assets, pinned)
        self.assertEqual(deleted_versions(stale), [(0, 10, 7, 3), (0, 10, 7, 4)])
        self.assertFalse({name for _, name in stale} & set(unversioned))

    def test_cli_lists_through_gh_and_dry_run_deletes_nothing(self):
        assets = [(1, "beta.json")] + version_assets(*(f"0.10.6-beta.{n}" for n in range(1, 5)))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            calls_log = root / "calls.jsonl"
            listing = root / "listing.tsv"
            listing.write_text("".join(f"{i}\t{name}\n" for i, name in assets))
            fake_gh = root / "gh"
            fake_gh.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "with open(os.environ['CALLS_LOG'], 'a') as f:\n"
                "    f.write(json.dumps(args) + '\\n')\n"
                "if args[1] == 'repos/owner/repo/releases/tags/nightly':\n"
                "    print(77)\n"
                "elif args[1].startswith('repos/owner/repo/releases/77/assets?') and '--paginate' in args:\n"
                "    print(pathlib.Path(os.environ['LISTING']).read_text(), end='')\n"
                "else:\n"
                "    sys.exit(2)\n"
            )
            fake_gh.chmod(0o755)
            env = dict(os.environ, PATH=f"{root}:{os.environ['PATH']}", CALLS_LOG=str(calls_log), LISTING=str(listing))
            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_DIR / "prune_nightly_assets.py"),
                    "--repo",
                    "owner/repo",
                    "--target-version",
                    "v0.10.6-beta.5",
                    "--current-version",
                    "v0.10.6-beta.4",
                    "--dry-run",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("would delete 10", result.stdout)
            self.assertIn("[dry-run] delete asset 100: prime-agent-0.10.6-beta.1", result.stdout)
            calls = [json.loads(line) for line in calls_log.read_text().splitlines()]
            self.assertFalse(any("DELETE" in call for call in calls))


if __name__ == "__main__":
    unittest.main()
