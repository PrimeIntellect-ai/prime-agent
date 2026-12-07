#!/usr/bin/env python3
"""Prune old versioned beta assets from the rolling GitHub ``nightly`` release.

GitHub enforces a hard limit of 1,000 assets per release. Each nightly beta
refresh uploads ~13 uniquely named versioned assets that ``gh release upload
--clobber`` never removes. Running this helper before uploading keeps the
rolling release bounded and self-heals releases already near or at the cap.

Retention policy:
  * Never delete unversioned channel files (``beta.json``, ``manifest.json``,
    ``SHA256SUMS``, ``install*.sh``, etc.).
  * Parse versioned beta asset filenames (``prime-agent-<X.Y.Z-beta.N>...`` and
    ``sbom-spdx-<X.Y.Z-beta.N>...``) and order versions by semantic version
    tuple ``(major, minor, patch, beta_num)``.
  * Keep the union of ``{current_beta_json_version, target_release_version}``
    (for whichever are provided) plus the top ``keep_versions`` (default 3)
    newest beta versions.
  * Delete every versioned beta asset whose version is not in that keep set.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import json
import os
import re
import subprocess
import sys
from typing import Any, Callable, Iterable

BETA_VERSION_RE = re.compile(r"^v?(?P<major>\d+)\.(?P<minor>\d+)\.(?P<patch>\d+)-beta\.(?P<beta>\d+)$")

# Matches versioned beta release artifacts only. Unversioned channel files
# (beta.json, manifest.json, SHA256SUMS, install*.sh, unversioned debug/sbom
# files) and stable release artifacts never match.
VERSIONED_BETA_ASSET_RE = re.compile(
    r"^(?:prime-agent|sbom-spdx)-"
    r"(?P<major>\d+)\.(?P<minor>\d+)\.(?P<patch>\d+)-beta\.(?P<beta>\d+)"
    r"(?:(?:-[A-Za-z0-9_]+)+)?"
    r"\.(?:tar\.gz|tgz|debug\.gz|debug|json)$"
)

DEFAULT_KEEP_VERSIONS = 3
DEFAULT_PER_PAGE = 100


@dataclass(frozen=True, order=True)
class BetaVersion:
    major: int
    minor: int
    patch: int
    beta: int

    @property
    def bare(self) -> str:
        return f"{self.major}.{self.minor}.{self.patch}-beta.{self.beta}"

    @property
    def tag(self) -> str:
        return f"v{self.bare}"

    def __str__(self) -> str:
        return self.tag


@dataclass(frozen=True)
class PrunePlan:
    total_assets: int
    unversioned_assets: list[dict[str, Any]]
    kept_versions: list[BetaVersion]
    kept_assets: list[dict[str, Any]]
    delete_assets: list[dict[str, Any]]


GhRunner = Callable[[list[str]], str]


def parse_beta_version(value: str) -> BetaVersion:
    match = BETA_VERSION_RE.fullmatch(value.strip())
    if match is None:
        raise ValueError(f"invalid beta version: {value!r}")
    return BetaVersion(
        major=int(match.group("major")),
        minor=int(match.group("minor")),
        patch=int(match.group("patch")),
        beta=int(match.group("beta")),
    )


def extract_asset_beta_version(name: str) -> BetaVersion | None:
    match = VERSIONED_BETA_ASSET_RE.fullmatch(name)
    if match is None:
        return None
    return BetaVersion(
        major=int(match.group("major")),
        minor=int(match.group("minor")),
        patch=int(match.group("patch")),
        beta=int(match.group("beta")),
    )


def _coerce_optional_version(value: BetaVersion | str | None) -> BetaVersion | None:
    if value is None:
        return None
    if isinstance(value, BetaVersion):
        return value
    stripped = value.strip()
    if not stripped:
        return None
    return parse_beta_version(stripped)


def plan_prune(
    assets: Iterable[dict[str, Any]],
    *,
    target_version: BetaVersion | str | None = None,
    current_version: BetaVersion | str | None = None,
    keep_versions: int = DEFAULT_KEEP_VERSIONS,
) -> PrunePlan:
    if keep_versions < 0:
        raise ValueError(f"keep_versions must be >= 0, got {keep_versions}")

    asset_list = list(assets)
    for asset in asset_list:
        if not isinstance(asset, dict):
            raise ValueError(f"asset entry must be a dict, got {type(asset).__name__}")
        asset_id = asset.get("id")
        asset_name = asset.get("name")
        if isinstance(asset_id, bool) or not isinstance(asset_id, int):
            raise ValueError(f"asset missing integer id: {asset!r}")
        if not isinstance(asset_name, str) or not asset_name:
            raise ValueError(f"asset missing string name: {asset!r}")

    pinned: set[BetaVersion] = set()
    parsed_current = _coerce_optional_version(current_version)
    parsed_target = _coerce_optional_version(target_version)
    if parsed_current is not None:
        pinned.add(parsed_current)
    if parsed_target is not None:
        pinned.add(parsed_target)

    unversioned: list[dict[str, Any]] = []
    versioned: list[tuple[BetaVersion, dict[str, Any]]] = []
    existing_versions: set[BetaVersion] = set()

    for asset in asset_list:
        version = extract_asset_beta_version(asset["name"])
        if version is None:
            unversioned.append(asset)
        else:
            existing_versions.add(version)
            versioned.append((version, asset))

    all_versions = existing_versions | pinned
    newest = sorted(all_versions, reverse=True)[:keep_versions]
    kept_set = pinned | set(newest)

    kept_assets: list[dict[str, Any]] = list(unversioned)
    delete_pairs: list[tuple[BetaVersion, str, int, dict[str, Any]]] = []

    for version, asset in versioned:
        if version in kept_set:
            kept_assets.append(asset)
        else:
            delete_pairs.append((version, asset["name"], asset["id"], asset))

    # Delete oldest versions first for deterministic output and safest partial progress.
    delete_pairs.sort(key=lambda item: (item[0], item[1], item[2]))
    delete_assets = [item[3] for item in delete_pairs]

    return PrunePlan(
        total_assets=len(asset_list),
        unversioned_assets=unversioned,
        kept_versions=sorted(kept_set, reverse=True),
        kept_assets=kept_assets,
        delete_assets=delete_assets,
    )


def default_gh_runner(args: list[str]) -> str:
    result = subprocess.run(
        ["gh", "api", *args],
        check=False,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or f"exit status {result.returncode}"
        raise RuntimeError(f"gh api {' '.join(args)} failed: {detail}")
    return result.stdout


def resolve_release_id(repo: str, tag: str, *, runner: GhRunner = default_gh_runner) -> int:
    raw = runner([f"repos/{repo}/releases/tags/{tag}"])
    payload = json.loads(raw)
    if not isinstance(payload, dict):
        raise RuntimeError(f"unexpected release response shape for {repo}@{tag}")
    release_id = payload.get("id")
    if isinstance(release_id, bool) or not isinstance(release_id, int) or release_id <= 0:
        raise RuntimeError(f"release {repo}@{tag} response missing positive integer id: {release_id!r}")
    return release_id


def fetch_release_assets(
    repo: str,
    release_id: int,
    *,
    per_page: int = DEFAULT_PER_PAGE,
    runner: GhRunner = default_gh_runner,
) -> list[dict[str, Any]]:
    if per_page <= 0 or per_page > 100:
        raise ValueError(f"per_page must be in 1..100, got {per_page}")

    assets: list[dict[str, Any]] = []
    seen_ids: set[int] = set()
    page = 1

    while True:
        endpoint = f"repos/{repo}/releases/{release_id}/assets?per_page={per_page}&page={page}"
        raw = runner([endpoint])
        page_items = json.loads(raw)
        if not isinstance(page_items, list):
            raise RuntimeError(f"unexpected assets page shape on page {page}")

        added = 0
        for item in page_items:
            if not isinstance(item, dict):
                raise RuntimeError(f"unexpected asset item on page {page}: {item!r}")
            asset_id = item.get("id")
            if isinstance(asset_id, bool) or not isinstance(asset_id, int):
                raise RuntimeError(f"asset missing integer id on page {page}: {item!r}")
            if asset_id not in seen_ids:
                seen_ids.add(asset_id)
                assets.append(item)
                added += 1

        if len(page_items) < per_page or added == 0:
            break
        page += 1

    return assets


def delete_release_asset(
    repo: str,
    asset_id: int,
    *,
    runner: GhRunner = default_gh_runner,
) -> None:
    runner(["--method", "DELETE", f"repos/{repo}/releases/assets/{asset_id}"])


def prune_release(
    repo: str,
    *,
    tag: str = "nightly",
    release_id: int | None = None,
    target_version: BetaVersion | str | None = None,
    current_version: BetaVersion | str | None = None,
    keep_versions: int = DEFAULT_KEEP_VERSIONS,
    dry_run: bool = False,
    runner: GhRunner = default_gh_runner,
) -> PrunePlan:
    resolved_id = release_id if release_id is not None else resolve_release_id(repo, tag, runner=runner)
    assets = fetch_release_assets(repo, resolved_id, runner=runner)
    plan = plan_prune(
        assets,
        target_version=target_version,
        current_version=current_version,
        keep_versions=keep_versions,
    )
    if not dry_run:
        for asset in plan.delete_assets:
            delete_release_asset(repo, asset["id"], runner=runner)
    return plan


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Prune old versioned beta assets from a rolling GitHub release."
    )
    parser.add_argument(
        "--repo",
        default=os.environ.get("GH_REPO") or os.environ.get("GITHUB_REPOSITORY") or "",
        help="GitHub repository in owner/name form (defaults to GH_REPO / GITHUB_REPOSITORY).",
    )
    parser.add_argument(
        "--tag",
        default="nightly",
        help="Release tag to inspect when --release-id is not given (default: nightly).",
    )
    parser.add_argument(
        "--release-id",
        type=int,
        default=None,
        help="Numeric GitHub release ID (skips tag lookup when provided).",
    )
    parser.add_argument(
        "--target-version",
        default=None,
        help="Target beta version being uploaded (e.g. v0.10.7-beta.5); always kept.",
    )
    parser.add_argument(
        "--current-version",
        default=None,
        help="Current beta.json version on the release, if any; always kept.",
    )
    parser.add_argument(
        "--keep-versions",
        type=int,
        default=DEFAULT_KEEP_VERSIONS,
        help=f"Number of newest semver beta versions to retain (default: {DEFAULT_KEEP_VERSIONS}).",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print what would be deleted without deleting any release assets.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    repo = args.repo.strip()
    if not repo or "/" not in repo:
        parser.error("--repo must be set in owner/name form (or via GH_REPO / GITHUB_REPOSITORY)")

    plan = prune_release(
        repo,
        tag=args.tag,
        release_id=args.release_id,
        target_version=args.target_version,
        current_version=args.current_version,
        keep_versions=args.keep_versions,
        dry_run=args.dry_run,
    )

    kept_label = ", ".join(v.tag for v in plan.kept_versions) or "(none)"
    action = "would delete" if args.dry_run else "deleted"
    print(
        f"nightly prune ({repo}@{args.tag}): scanned {plan.total_assets} assets "
        f"({len(plan.unversioned_assets)} unversioned preserved); "
        f"keeping beta versions [{kept_label}]; "
        f"{action} {len(plan.delete_assets)} asset(s)"
    )
    if args.dry_run:
        for asset in plan.delete_assets:
            print(f"  [dry-run] delete asset {asset['id']}: {asset['name']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
