"""Prime Agent artifact skill: publish artifacts to Hugging Face Spaces.

An artifact is a shareable deliverable: an interactive HTML report, a
multi-file web app or dashboard, an image or SVG chart, or a document or
file bundle. Every publish stages the artifact safely and hosts it as a
(private by default) Hugging Face Static Space, returning a browser link.
The only external tool is the `hf` CLI; there are no extra Python
dependencies.
"""

from __future__ import annotations

import asyncio
import fnmatch
import html
import json
import os
import re
import secrets
import shutil
import tempfile
import urllib.parse
from pathlib import Path
from typing import Any, Sequence

SPACE_URL = "https://huggingface.co/spaces"
DEFAULT_MAX_MB = 100.0
MAX_SLUG_LENGTH = 64
_SLUG_SUFFIX_HEX = 6

_SIGN_IN_HINT = "Sign in to Hugging Face first (`hf auth login`)."

# A namespace (user or organization) or slug component. The leading
# alphanumeric character blocks leading-dash flags and dot-dot traversal;
# the character class blocks separators.
_REPOSITORY_PART = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,95}$")

_EXCLUDED_NAMES = frozenset({".env", ".git", "__pycache__", ".ds_store"})
_EXCLUDED_PATTERNS = (".env.*", ".secrets*", "*.pem", "*.key")

_HTML_EXTENSIONS = frozenset({".html", ".htm"})
_IMAGE_EXTENSIONS = frozenset({".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg"})
_TEXT_EXTENSIONS = frozenset({".md", ".txt", ".json"})


class ArtifactError(RuntimeError):
    """An artifact publish, list, delete, or whoami call failed."""


def _require_string(value: Any, name: str) -> str:
    if not isinstance(value, str):
        raise TypeError(f"{name} must be str, got {type(value).__name__}")
    return value


def _optional_string(value: Any, name: str) -> str | None:
    if value is None or isinstance(value, str):
        return value
    raise TypeError(f"{name} must be str or None, got {type(value).__name__}")


def _resolve_hf() -> str:
    """Return the `hf` executable, or fail with the sign-in hint."""
    found = shutil.which("hf")
    if found:
        return found
    name = "hf.exe" if os.name == "nt" else "hf"
    fallback = Path.home() / ".local" / "bin" / name
    if fallback.is_file():
        return str(fallback)
    raise ArtifactError(
        "The Hugging Face CLI (`hf`) was not found on PATH or at ~/.local/bin/hf. "
        "Install it (for example `pip install --user \"huggingface_hub[cli]\"`), then "
        + _SIGN_IN_HINT
    )


async def _run_hf(args: Sequence[str]) -> tuple[int, str, str]:
    """Run one `hf` command and return (exit code, stdout, stderr)."""
    proc = await asyncio.create_subprocess_exec(
        _resolve_hf(),
        *args,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    try:
        stdout, stderr = await proc.communicate()
    except asyncio.CancelledError:
        proc.kill()
        await proc.communicate()
        raise
    return (
        proc.returncode if proc.returncode is not None else 1,
        stdout.decode("utf-8", errors="replace"),
        stderr.decode("utf-8", errors="replace"),
    )


async def _hf_output(args: Sequence[str]) -> str:
    """Run one `hf` command, return its stdout, and raise on failure."""
    code, stdout, stderr = await _run_hf(args)
    if code != 0:
        detail = " ".join((stderr or stdout).split())
        raise ArtifactError(
            f"`hf {' '.join(args)}` failed with exit code {code}"
            + (f": {detail}" if detail else "")
        )
    return stdout


async def _whoami() -> dict[str, Any]:
    """Return the parsed `hf auth whoami` account, or fail with the hint."""
    code, stdout, stderr = await _run_hf(["auth", "whoami", "--format", "json"])
    if code != 0:
        detail = " ".join(stderr.split())
        raise ArtifactError(
            "Not logged in to Hugging Face"
            + (f" ({detail})" if detail else "")
            + ". "
            + _SIGN_IN_HINT
        )
    try:
        account = json.loads(stdout)
    except ValueError as error:
        raise ArtifactError(
            f"`hf auth whoami` returned unparseable output: {stdout.strip()!r}"
        ) from error
    if not isinstance(account, dict) or not account.get("user"):
        raise ArtifactError(f"`hf auth whoami` returned no user: {stdout.strip()!r}")
    return account


def _org_names(raw: Any) -> list[str]:
    """Normalize whoami `orgs` (comma string, name list, or object list)."""
    if isinstance(raw, str):
        candidates: Sequence[Any] = raw.split(",")
    elif isinstance(raw, list):
        candidates = raw
    else:
        return []
    names = []
    for candidate in candidates:
        name = candidate.get("name") if isinstance(candidate, dict) else candidate
        if isinstance(name, str) and name.strip() and name.strip() not in names:
            names.append(name.strip())
    return sorted(names)


def _agent_dir() -> Path:
    """Resolve the Prime Agent config dir the same way the runtime does."""
    raw = (
        os.environ.get("PRIME_AGENT_CODING_AGENT_DIR")
        or os.environ.get("PI_CODING_AGENT_DIR")
        or str(Path.home() / ".prime" / "agent")
    )
    return Path(raw).expanduser()


def _settings_namespace() -> str | None:
    """Read `artifact.namespace` from the Prime Agent settings, if set."""
    try:
        settings = json.loads((_agent_dir() / "settings.json").read_text())
    except (OSError, ValueError):
        return None
    artifact = settings.get("artifact") if isinstance(settings, dict) else None
    if isinstance(artifact, dict):
        namespace = artifact.get("namespace")
        if isinstance(namespace, str) and namespace.strip():
            return namespace.strip()
    return None


def _configured_namespace() -> str | None:
    """The namespace from `PRIME_ARTIFACT_NAMESPACE` or settings, if any."""
    from_env = os.environ.get("PRIME_ARTIFACT_NAMESPACE", "").strip()
    if from_env:
        return from_env
    return _settings_namespace()


def _require_namespace(value: str) -> str:
    namespace = value.strip()
    if not _REPOSITORY_PART.match(namespace):
        raise ValueError(
            f"invalid Hugging Face namespace {value!r}: "
            "expected a username or organization name"
        )
    return namespace


async def _resolve_namespace(
    explicit: str | None, account: dict[str, Any] | None = None
) -> str:
    """Explicit argument, env, settings, then the logged-in username."""
    for candidate in (explicit, _configured_namespace()):
        if candidate:
            return _require_namespace(candidate)
    if account is None:
        account = await _whoami()
    return _require_namespace(str(account["user"]))


def _sanitize_slug(value: str) -> str:
    """Reduce a string to a clean Space slug: `[a-z0-9-]`, max 64 chars."""
    slug = re.sub(r"[^a-z0-9-]+", "-", value.lower())
    slug = re.sub(r"-{2,}", "-", slug).strip("-")
    return slug[:MAX_SLUG_LENGTH].rstrip("-")


def _resolve_title(source: Path, title: str | None) -> str:
    if title and title.strip():
        return title.strip()
    if source.is_dir():
        return source.name or "artifact"
    return source.stem or "artifact"


def _publish_slug(base: str, *, update: bool, slug_given: bool) -> str:
    """The Space slug: exact when updating by slug, suffixed otherwise.

    Fresh publishes append `-<6-hex>` so they never silently overwrite
    another artifact; `update=True` with an explicit `slug` keeps the
    sanitized slug for an idempotent in-place update.
    """
    sanitized = _sanitize_slug(base) or "artifact"
    if update and slug_given:
        return sanitized
    room = MAX_SLUG_LENGTH - _SLUG_SUFFIX_HEX - 1
    return f"{sanitized[:room].rstrip('-')}-{secrets.token_hex(_SLUG_SUFFIX_HEX // 2)}"


def _max_staging_bytes() -> int:
    """The staging size cap; `PRIME_ARTIFACT_MAX_MB` overrides the default."""
    try:
        megabytes = float(os.environ.get("PRIME_ARTIFACT_MAX_MB", ""))
    except ValueError:
        megabytes = DEFAULT_MAX_MB
    if megabytes <= 0:
        megabytes = DEFAULT_MAX_MB
    return int(megabytes * 1024 * 1024)


def _is_excluded(name: str) -> bool:
    """Secret and VCS file names that never get staged.

    Names are matched case-insensitively so case-insensitive filesystems
    (default macOS and Windows) cannot sneak `.ENV` or `Cert.PEM` through.
    """
    lowered = name.lower()
    return lowered in _EXCLUDED_NAMES or any(
        fnmatch.fnmatchcase(lowered, pattern) for pattern in _EXCLUDED_PATTERNS
    )


def _is_within(path: Path, root: Path) -> bool:
    try:
        path.relative_to(root)
        return True
    except ValueError:
        return False


def _resolved_is_excluded(resolved: Path, root: Path) -> bool:
    """Whether a resolved path touches an excluded name below `root`.

    Catches symlinks with ordinary names that resolve to a secret or VCS
    path inside the artifact root, such as `config.txt -> .env` or
    `data -> .git`; `_is_excluded` on the entry name alone misses those.
    """
    try:
        relative = resolved.relative_to(root)
    except ValueError:
        return False
    return any(_is_excluded(part) for part in relative.parts)


def _charge(total: int, path: Path, limit: int) -> int:
    total += path.stat().st_size
    if total > limit:
        raise ArtifactError(
            f"artifact exceeds the {limit / (1024 * 1024):.1f} MiB staging cap "
            f"at {path.name}; set PRIME_ARTIFACT_MAX_MB to raise it"
        )
    return total


def _copy_tree(
    source: Path,
    destination: Path,
    root: Path,
    limit: int,
    total: int,
    seen_dirs: set[Path],
    staging_root: Path,
) -> int:
    """Copy an artifact directory, refusing symlinks that escape `root`.

    `total` threads through every recursive call so nested subdirectories share
    one size cap. Real directories are visited before symlinks and tracked in
    `seen_dirs`, preventing both symlink cycles and directory-alias expansion
    bombs without ever dropping a real directory behind an earlier symlink.
    `staging_root` is skipped when publishing a parent of the temp directory.
    """
    for entry in sorted(source.iterdir(), key=lambda item: (item.is_symlink(), item.name)):
        if _is_excluded(entry.name):
            continue
        resolved = entry.resolve()
        if resolved == staging_root:
            continue
        if entry.is_symlink():
            if not _is_within(resolved, root):
                raise ArtifactError(
                    f"refusing to stage {entry}: the symlink escapes the artifact root {root}"
                )
            if _resolved_is_excluded(resolved, root):
                continue
        target = destination / entry.name
        if entry.is_dir():
            if resolved in seen_dirs:
                continue
            seen_dirs.add(resolved)
            target.mkdir()
            total = _copy_tree(
                entry, target, root, limit, total, seen_dirs, staging_root
            )
        elif entry.is_file():
            total = _charge(total, entry, limit)
            shutil.copy2(entry, target)
    return total


def _read_text(path: Path) -> str:
    text = path.read_text(encoding="utf-8", errors="replace")
    if path.suffix.lower() == ".json":
        try:
            text = json.dumps(json.loads(text), indent=2, ensure_ascii=False)
        except ValueError:
            pass
    return text


def _copy_single_file(source: Path, staging: Path, title: str, limit: int) -> None:
    if _is_excluded(source.name):
        raise ArtifactError(
            f"refusing to publish {source.name}: it matches the artifact "
            "secret/VCS exclusion list"
        )
    root = source.parent.resolve()
    if source.is_symlink():
        resolved = source.resolve()
        if not _is_within(resolved, root):
            raise ArtifactError(
                f"refusing to stage {source}: the symlink escapes the artifact root {source.parent}"
            )
        if _resolved_is_excluded(resolved, root):
            raise ArtifactError(
                f"refusing to publish {source.name}: it is a symlink to "
                f"{resolved.name}, which matches the artifact secret/VCS "
                "exclusion list"
            )
    suffix = source.suffix.lower()
    if suffix in _HTML_EXTENSIONS:
        _charge(0, source, limit)
        shutil.copy2(source, staging / "index.html")
        return
    if suffix in _IMAGE_EXTENSIONS or suffix in _TEXT_EXTENSIONS:
        _charge(0, source, limit)
        shutil.copy2(source, staging / source.name)
        if suffix in _IMAGE_EXTENSIONS:
            body = _image_viewer(title, source.name)
        else:
            body = _text_viewer(title, source.name, _read_text(source))
        (staging / "index.html").write_text(
            _viewer_document(title, body), encoding="utf-8"
        )
        return
    raise ArtifactError(
        "unsupported single-file artifact: publish an .html/.htm page, an image "
        "(.png/.jpg/.jpeg/.gif/.webp/.svg), a .md/.txt/.json document, or a "
        "directory bundle"
    )


_VIEWER_STYLE = """\
:root { color-scheme: dark; }
* { box-sizing: border-box; }
body { margin: 0; background: #0F1117; color: #D8DEE9; font-family: ui-sans-serif, system-ui, -apple-system, "Segoe UI", sans-serif; line-height: 1.5; }
main { max-width: 1080px; margin: 0 auto; padding: 40px 24px 64px; }
h1 { font-size: 20px; font-weight: 600; margin: 0 0 24px; }
h2 { font-size: 13px; font-weight: 600; text-transform: uppercase; letter-spacing: 0.08em; color: #8892A6; margin: 28px 0 8px; }
figure { margin: 0; background: #171B24; border-radius: 12px; padding: 24px; }
img { display: block; max-width: 100%; height: auto; margin: 0 auto; border-radius: 8px; }
pre { margin: 0; background: #171B24; border-radius: 12px; padding: 20px 24px; overflow-x: auto; font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: 13px; line-height: 1.6; white-space: pre-wrap; word-break: break-word; }
ul { list-style: none; margin: 0; padding: 0; }
li { display: flex; justify-content: space-between; gap: 16px; padding: 10px 16px; background: #171B24; border-radius: 8px; margin-bottom: 6px; }
a { color: #7AA2F7; text-decoration: none; }
a:hover { text-decoration: underline; }
.size { color: #8892A6; font-variant-numeric: tabular-nums; white-space: nowrap; }
p.empty { color: #8892A6; }
"""


def _viewer_document(title: str, body: str) -> str:
    return (
        "<!doctype html>\n"
        '<html lang="en">\n'
        "<head>\n"
        '<meta charset="utf-8">\n'
        '<meta name="viewport" content="width=device-width, initial-scale=1">\n'
        f"<title>{html.escape(title)}</title>\n"
        f"<style>\n{_VIEWER_STYLE}</style>\n"
        "</head>\n"
        "<body>\n"
        "<main>\n"
        f"{body}\n"
        "</main>\n"
        "</body>\n"
        "</html>\n"
    )


def _image_viewer(title: str, filename: str) -> str:
    # Percent-encode the src (the directory viewer already does for links)
    # so `#`, `?`, `%`, and spaces in filenames request the right path;
    # visible text stays HTML-escaped only.
    source = html.escape(urllib.parse.quote(filename), quote=True)
    return (
        f"<h1>{html.escape(title)}</h1>\n"
        f'<figure><img src="{source}" alt="{html.escape(title, quote=True)}"></figure>'
    )


def _text_viewer(title: str, filename: str, text: str) -> str:
    return f"<h1>{html.escape(title)}</h1>\n<pre>{html.escape(text)}</pre>"


def _human_size(size: int) -> str:
    value = float(size)
    for unit in ("B", "kB", "MB", "GB", "TB"):
        if value < 1000 or unit == "TB":
            return f"{value:.0f} {unit}" if unit == "B" else f"{value:.1f} {unit}"
        value /= 1000
    raise AssertionError("unreachable")


def _directory_viewer(staging: Path, title: str) -> str:
    """A dark viewer linking every file in the staged bundle."""
    files = sorted(
        (
            (path.relative_to(staging).as_posix(), path.stat().st_size)
            for path in staging.rglob("*")
            if path.is_file()
        ),
        key=lambda item: (item[0].rpartition("/")[0], item[0]),
    )
    sections = [f"<h1>{html.escape(title)}</h1>"]
    if not files:
        sections.append('<p class="empty">This artifact bundle is empty.</p>')
    current_dir: str | None = None
    for relative, size in files:
        parent = relative.rpartition("/")[0]
        if parent != current_dir:
            if current_dir is not None:
                sections.append("</ul>")
            current_dir = parent
            label = html.escape(parent) if parent else "Files"
            sections.append(f"<h2>{label}</h2>\n<ul>")
        href = html.escape(urllib.parse.quote(relative), quote=True)
        sections.append(
            f'<li><a href="{href}">{html.escape(relative)}</a>'
            f'<span class="size">{_human_size(size)}</span></li>'
        )
    if files:
        sections.append("</ul>")
    return _viewer_document(title, "\n".join(sections))


def _space_readme(title: str) -> str:
    """The Hugging Face Static Space README frontmatter for an artifact."""
    return (
        "---\n"
        f"title: {json.dumps(title)}\n"
        "sdk: static\n"
        "app_file: index.html\n"
        "fullWidth: true\n"
        "---\n"
    )


def _readme_declares_static_sdk(readme: Path) -> bool:
    """Whether an existing bundle README already configures a static Space."""
    try:
        lines = readme.read_text(encoding="utf-8", errors="replace").splitlines()
    except OSError:
        return False
    if not lines or lines[0].strip() != "---":
        return False
    for line in lines[1:]:
        if line.strip() == "---":
            return False
        if re.match(r"^sdk:\s*static\s*$", line):
            return True
    return False


def _stage_artifact(source: Path, staging: Path, title: str, limit: int) -> None:
    """Stage the artifact: copy, generate viewers, write Space metadata."""
    if source.is_dir():
        root = source.resolve()
        if _is_excluded(source.name) or _is_excluded(root.name):
            raise ArtifactError(f"refusing to publish excluded directory {source.name}")
        staging_root = staging.resolve()
        _copy_tree(source, staging, root, limit, 0, {root}, staging_root)
        index = staging / "index.html"
        if not index.exists():
            index.write_text(_directory_viewer(staging, title), encoding="utf-8")
    else:
        _copy_single_file(source, staging, title, limit)
    readme = staging / "README.md"
    if not _readme_declares_static_sdk(readme):
        readme.write_text(_space_readme(title), encoding="utf-8")


async def publish(
    path: str,
    *,
    title: str | None = None,
    slug: str | None = None,
    namespace: str | None = None,
    private: bool = True,
    update: bool = False,
) -> dict[str, Any]:
    """Publish a file or directory as an artifact on a Hugging Face Space.

    Args:
        path: Artifact to publish: a single ``.html``/``.htm`` page, image
            (``.png``/``.jpg``/``.jpeg``/``.gif``/``.webp``/``.svg``), or
            ``.md``/``.txt``/``.json`` document, or a directory bundle.
        title: Space title; defaults to the file or directory name.
        slug: Space slug. Fresh publishes append a ``-<6-hex>`` suffix so
            they never silently overwrite another artifact; with
            ``update=True`` the sanitized slug is kept exactly.
        namespace: Hugging Face user or organization. Resolution order:
            this argument, ``PRIME_ARTIFACT_NAMESPACE``,
            ``artifact.namespace`` in the agent settings, then the
            ``hf auth whoami`` username.
        private: Host the Space privately (the default). An existing
            Space is switched to this visibility before any upload.
        update: With ``slug``, update that Space in place instead of
            publishing a fresh one.

    Returns:
        ``{"ok": True, "url", "repo_id", "namespace", "slug", "title",
        "private", "provider": "hf-spaces"}``.

    Raises:
        FileNotFoundError: If ``path`` does not exist.
        ValueError: If the namespace or slug is invalid.
        ArtifactError: If `hf` is missing or not logged in, the path is
            not publishable, or staging or upload fails.
    """
    _require_string(path, "path")
    title = _optional_string(title, "title")
    slug = _optional_string(slug, "slug")
    namespace = _optional_string(namespace, "namespace")
    if not isinstance(private, bool):
        raise TypeError(f"private must be bool, got {type(private).__name__}")
    if not isinstance(update, bool):
        raise TypeError(f"update must be bool, got {type(update).__name__}")
    if not path.strip():
        raise ValueError("path must not be empty")

    source = Path(path).expanduser()
    if not source.exists():
        raise FileNotFoundError(f"artifact path does not exist: {source}")

    # Fail with the sign-in hint before any staging work.
    account = await _whoami()

    resolved_namespace = await _resolve_namespace(namespace, account)
    resolved_title = _resolve_title(source, title)
    resolved_slug = _publish_slug(
        slug if slug else resolved_title, update=update, slug_given=bool(slug)
    )
    repo_id = f"{resolved_namespace}/{resolved_slug}"

    staging = Path(tempfile.mkdtemp(prefix="prime-artifact-"))
    try:
        _stage_artifact(source, staging, resolved_title, _max_staging_bytes())
        await _hf_output(
            [
                "repos",
                "create",
                repo_id,
                "--type",
                "space",
                "--sdk",
                "static",
                "--private" if private else "--public",
                "--exist-ok",
            ]
        )
        # `repos create --exist-ok` ignores --private/--public when reusing an
        # existing Space. Make the Space private BEFORE upload when private=True
        # (so private bytes never touch a public Space), and switch to public
        # ONLY AFTER upload succeeds when private=False (so a failed upload
        # never exposes prior private content).
        if private:
            await _hf_output(
                ["repos", "settings", repo_id, "--type", "space", "--private"]
            )
        upload_args = [
            "upload",
            repo_id,
            str(staging),
            ".",
            "--type",
            "space",
            "--commit-message",
            f"Publish artifact: {resolved_title}",
        ]
        if private:
            upload_args.append("--private")
        if update:
            upload_args += ["--delete", "*"]
        await _hf_output(upload_args)
        if not private:
            await _hf_output(
                ["repos", "settings", repo_id, "--type", "space", "--public"]
            )
    finally:
        shutil.rmtree(staging, ignore_errors=True)

    return {
        "ok": True,
        "url": f"{SPACE_URL}/{repo_id}",
        "repo_id": repo_id,
        "namespace": resolved_namespace,
        "slug": resolved_slug,
        "title": resolved_title,
        "private": private,
        "provider": "hf-spaces",
    }


async def _list_artifacts(*, namespace: str | None = None, limit: int = 20) -> dict[str, Any]:
    """List published artifact Spaces for a namespace.

    Exposed as ``artifact.list`` by the skill package.

    Args:
        namespace: Hugging Face user or organization; resolved like
            ``publish`` (argument, env, settings, logged-in username).
        limit: Maximum static Spaces to return; extra rows are fetched so
            non-static Spaces never consume the limit.

    Returns:
        ``{"ok": True, "namespace", "artifacts": [{"repo_id", "url",
        "private", "created_at", "likes"}]}`` covering static Spaces only.
    """
    namespace = _optional_string(namespace, "namespace")
    if not isinstance(limit, int) or isinstance(limit, bool) or limit < 1:
        raise ValueError(f"limit must be a positive integer, got {limit!r}")

    resolved = await _resolve_namespace(namespace)
    # Non-static Spaces must not consume the limit: `hf spaces ls` cannot
    # filter by SDK, so fetch extra rows, keep `sdk == "static"` only, and
    # slice to `limit` after that filter.
    stdout = await _hf_output(
        [
            "spaces",
            "ls",
            "--author",
            resolved,
            "--format",
            "json",
            "--limit",
            str(max(limit * 4, 100)),
        ]
    )
    try:
        rows = json.loads(stdout)
    except ValueError as error:
        raise ArtifactError(
            f"`hf spaces ls` returned unparseable output: {stdout.strip()!r}"
        ) from error
    artifacts = []
    for row in rows if isinstance(rows, list) else []:
        if not isinstance(row, dict) or row.get("sdk") != "static":
            continue
        repo_id = str(row.get("id") or "")
        if not repo_id:
            continue
        artifacts.append(
            {
                "repo_id": repo_id,
                "url": f"{SPACE_URL}/{repo_id}",
                "private": bool(row.get("private")),
                "created_at": row.get("created_at"),
                "likes": row.get("likes") or 0,
            }
        )
    return {"ok": True, "namespace": resolved, "artifacts": artifacts[:limit]}


async def delete(repo_id: str) -> dict[str, Any]:
    """Delete a published artifact Space.

    Args:
        repo_id: Artifact repo id in ``namespace/slug`` form.

    Returns:
        ``{"ok": True, "deleted": repo_id}``.

    Raises:
        ValueError: If ``repo_id`` is not a strict ``namespace/slug``.
    """
    _require_string(repo_id, "repo_id")
    parts = repo_id.split("/")
    if len(parts) != 2 or not all(_REPOSITORY_PART.match(part) for part in parts):
        raise ValueError(
            f"invalid artifact repo id {repo_id!r}: expected namespace/slug "
            "(no path traversal, no leading dashes)"
        )
    await _hf_output(["repos", "delete", repo_id, "--type", "space", "--yes"])
    return {"ok": True, "deleted": repo_id}


async def whoami() -> dict[str, Any]:
    """Report the Hugging Face account behind artifact publishing.

    Returns:
        ``{"ok": True, "user", "orgs": [...], "default_namespace"}`` where
        ``default_namespace`` is what ``publish`` would use by default.
    """
    account = await _whoami()
    user = str(account["user"])
    return {
        "ok": True,
        "user": user,
        "orgs": _org_names(account.get("orgs")),
        "default_namespace": _configured_namespace() or user,
    }
