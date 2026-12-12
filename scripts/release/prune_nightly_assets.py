#!/usr/bin/env python3
"""Prune old versioned beta assets from the rolling GitHub ``nightly`` release.

GitHub caps a release at 1,000 assets, and every beta refresh uploads ~13 new
versioned assets that ``gh release upload --clobber`` never removes. Run before
each upload, this deletes every versioned beta asset except those of the
current beta.json version, the version being uploaded, and the newest
``KEEP_VERSIONS`` versions. Unversioned channel files (beta.json,
manifest.json, SHA256SUMS, ...) never match and are never deleted.
"""

from __future__ import annotations

import argparse
import re
import subprocess

KEEP_VERSIONS = 3

BETA_VERSION_RE = re.compile(r"v?(\d+)\.(\d+)\.(\d+)-beta\.(\d+)")

VERSIONED_BETA_ASSET_RE = re.compile(
    r"(?:prime-agent|sbom-spdx)-"
    r"(\d+)\.(\d+)\.(\d+)-beta\.(\d+)"
    r"(?:-[A-Za-z0-9_]+)*"
    r"\.(?:tar\.gz|tgz|debug\.gz|debug|json)"
)

Version = tuple[int, int, int, int]


def parse_beta_version(value: str) -> Version:
    match = BETA_VERSION_RE.fullmatch(value)
    if match is None:
        raise ValueError(f"invalid beta version: {value!r}")
    return tuple(map(int, match.groups()))


def asset_version(name: str) -> Version | None:
    match = VERSIONED_BETA_ASSET_RE.fullmatch(name)
    return tuple(map(int, match.groups())) if match else None


def assets_to_delete(assets: list[tuple[int, str]], pinned: set[Version]) -> list[tuple[int, str]]:
    """Return the (id, name) assets to delete, oldest version first."""
    versioned = [(version, asset) for asset in assets if (version := asset_version(asset[1]))]
    newest = sorted({version for version, _ in versioned} | pinned, reverse=True)[:KEEP_VERSIONS]
    keep = pinned | set(newest)
    return [asset for version, asset in sorted(versioned) if version not in keep]


def gh_api(*args: str) -> str:
    return subprocess.run(["gh", "api", *args], check=True, capture_output=True, text=True).stdout


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--repo", required=True, help="owner/name")
    parser.add_argument("--target-version", required=True, help="beta version being uploaded")
    parser.add_argument("--current-version", default="", help="beta.json version on the release, if any")
    parser.add_argument("--dry-run", action="store_true", help="print the plan without deleting")
    args = parser.parse_args()

    pinned = {parse_beta_version(v) for v in (args.target_version, args.current_version) if v}
    release_id = gh_api(f"repos/{args.repo}/releases/tags/nightly", "--jq", ".id").strip()
    listing = gh_api(
        f"repos/{args.repo}/releases/{release_id}/assets?per_page=100",
        "--paginate",
        "--jq",
        r'.[] | "\(.id)\t\(.name)"',
    )
    assets = [(int(asset_id), name) for asset_id, name in (line.split("\t", 1) for line in listing.splitlines())]
    stale = assets_to_delete(assets, pinned)
    for asset_id, name in stale:
        if args.dry_run:
            print(f"  [dry-run] delete asset {asset_id}: {name}")
        else:
            gh_api("--method", "DELETE", f"repos/{args.repo}/releases/assets/{asset_id}")
    action = "would delete" if args.dry_run else "deleted"
    print(f"nightly prune ({args.repo}): scanned {len(assets)} assets; {action} {len(stale)}")


if __name__ == "__main__":
    main()
