---
name: artifact
description: Publish artifacts to private Hugging Face Spaces and manage them from the Python REPL. Use when the user asks to publish, share, or host an artifact - an interactive report, dashboard, multi-file web app, chart, image, or file bundle - at a link, or to list or delete published artifacts.
---

# Artifacts

An artifact is a shareable deliverable: an interactive HTML report, a
multi-file web app or dashboard, an image or SVG chart, or a document or
file bundle. `artifact.publish` stages it safely and hosts it as a private
Hugging Face Static Space, returning a link that renders in any browser.
The only external tool is the `hf` CLI; no extra Python packages and no
other hosting service are involved.

## Setup

1. Install the Hugging Face CLI if missing:
   `pip install --user "huggingface_hub[cli]"`
   (or `uv tool install huggingface_hub`).
2. Sign in: `hf auth login`.

`await artifact.whoami()` reports the account, organizations, and the
default namespace publishes will use. Every call that reaches the Hub
fails with `Sign in to Hugging Face first (`hf auth login`).` when the
CLI is missing or not logged in.

## Usage

```python
result = await artifact.publish("report.html", title="Weekly report")
print(result["url"])

await artifact.publish("dashboard/", title="Launch dashboard")
result = await artifact.publish("chart.png")
await artifact.list()
await artifact.delete("milkkarten/weekly-report-9f2a1c")
```

Shell form (same operations, JSON output):

```bash
artifact publish report.html --title "Weekly report"
artifact publish dashboard/ --update --slug launch-dashboard
artifact list --namespace PrimeIntellect
artifact delete milkkarten/weekly-report-9f2a1c
artifact whoami
```

## publish

```python
await artifact.publish(
    path,                # single file or directory
    title=None,          # Space title; defaults to the file/dir name
    slug=None,           # Space slug; see suffix rule below
    namespace=None,      # user/org; see resolution order below
    private=True,        # private unless private=False
    update=False,        # with slug, update that Space in place
) -> dict
```

Returns `{"ok": True, "url", "repo_id", "namespace", "slug", "title",
"private", "provider": "hf-spaces"}`.

What gets staged:

- A single `.html`/`.htm` file becomes the Space's `index.html`.
- A single image (`.png`, `.jpg`, `.jpeg`, `.gif`, `.webp`, `.svg`) or
  `.md`/`.txt`/`.json` document is copied next to a self-contained dark
  viewer page (no external CDNs, all content escaped).
- A directory is copied as a bundle; without a root `index.html` a dark
  directory viewer linking every file is generated.
- Every publish writes a Hugging Face `README.md` with Static Space
  frontmatter unless the bundle already carries one declaring
  `sdk: static`.

Staging rules:

- Symlinks that escape the artifact root are refused, and symlinks that
  resolve to an excluded secret or VCS path are excluded too.
- Secret and VCS files are excluded (names match case-insensitively):
  `.env`, `.env.*`, `.secrets*`, `.git`, `__pycache__`, `*.pem`,
  `*.key`, `.DS_Store`. Publishing such a file by name is refused.
- The requested visibility is always enforced: an existing Space is
  switched to private (or public) before any file is uploaded.
- Total staged size is capped at 100 MiB across all nested
  subdirectories; `PRIME_ARTIFACT_MAX_MB` overrides the cap.
- Fresh publishes append a `-<6-hex>` suffix to the sanitized slug
  (`[a-z0-9-]`, max 64 chars) so they never silently overwrite another
  artifact. `update=True` with `slug` keeps the exact sanitized slug and
  replaces the Space's contents in place.

## Namespace resolution

Explicit `namespace` argument, then `PRIME_ARTIFACT_NAMESPACE`, then
`artifact.namespace` in `~/.prime/agent/settings.json`, then the
`hf auth whoami` username.

## list / delete / whoami

- `await artifact.list(namespace=None, limit=20)` returns
  `{"ok", "namespace", "artifacts": [{"repo_id", "url", "private",
  "created_at", "likes"}]}` and keeps static Spaces only;
  `limit` applies after that filter.
- `await artifact.delete(repo_id)` permanently deletes `namespace/slug`.
- `await artifact.whoami()` returns `{"ok", "user", "orgs",
  "default_namespace"}`.
