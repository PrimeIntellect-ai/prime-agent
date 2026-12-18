from __future__ import annotations

import asyncio
import contextlib
import importlib
import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SKILL_PACKAGE = Path(__file__).parents[2] / "skills" / "artifact" / "src" / "artifact"
ARTIFACT_IMPL = SKILL_PACKAGE / "artifact.py"

WHOAMI_OK = {"user": "tester", "orgs": "org-a,org-b", "endpoint": None}


def _load_artifact_module():
    spec = importlib.util.spec_from_file_location("artifact_skill_under_test", ARTIFACT_IMPL)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _load_cli_modules():
    spec = importlib.util.spec_from_file_location(
        "artifact_cli_under_test",
        SKILL_PACKAGE / "__init__.py",
        submodule_search_locations=[str(SKILL_PACKAGE)],
    )
    assert spec and spec.loader
    package = importlib.util.module_from_spec(spec)
    sys.modules["artifact_cli_under_test"] = package
    spec.loader.exec_module(package)
    cli = importlib.import_module("artifact_cli_under_test.cli")
    implementation = importlib.import_module("artifact_cli_under_test.artifact")
    return cli, implementation


def _snapshot_tree(root: Path) -> dict[str, bytes]:
    return {
        path.relative_to(root).as_posix(): path.read_bytes()
        for path in sorted(root.rglob("*"))
        if path.is_file()
    }


class _FakeHf:
    """Records `hf` invocations and serves canned responses."""

    def __init__(self, *, whoami_exit=0, whoami_json=None, ls_rows=None):
        self.calls: list[list[str]] = []
        self.staged: dict[str, bytes] = {}
        self.whoami_exit = whoami_exit
        self.whoami_json = whoami_json if whoami_json is not None else dict(WHOAMI_OK)
        self.ls_rows = ls_rows if ls_rows is not None else []

    @property
    def commands(self) -> list[str]:
        return [call[0] for call in self.calls]

    async def __call__(self, args):
        self.calls.append(list(args))
        if args[:2] == ["auth", "whoami"]:
            if self.whoami_exit != 0:
                return (self.whoami_exit, "", "Error: Not logged in.")
            return (0, json.dumps(self.whoami_json), "")
        if args[:2] == ["spaces", "ls"]:
            return (0, json.dumps(self.ls_rows), "")
        if args[0] == "upload":
            self.staged = _snapshot_tree(Path(args[2]))
        return (0, "", "")


class ArtifactSkillTest(unittest.TestCase):
    def setUp(self) -> None:
        self.module = _load_artifact_module()
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.addCleanup(self._tmp.cleanup)
        env = mock.patch.dict(
            os.environ,
            {
                "PRIME_ARTIFACT_NAMESPACE": "",
                "PRIME_AGENT_CODING_AGENT_DIR": str(self.tmp / "agent"),
                "PI_CODING_AGENT_DIR": str(self.tmp / "agent"),
                "PRIME_ARTIFACT_MAX_MB": "",
            },
        )
        env.start()
        self.addCleanup(env.stop)

    def _fake_hf(self, **kwargs) -> _FakeHf:
        fake = _FakeHf(**kwargs)
        patcher = mock.patch.object(self.module, "_run_hf", fake)
        patcher.start()
        self.addCleanup(patcher.stop)
        return fake

    def _write(self, relative: str, content: bytes | str) -> Path:
        target = self.tmp / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(content, str):
            target.write_text(content, encoding="utf-8")
        else:
            target.write_bytes(content)
        return target

    def _symlink(self, target: Path, link: Path) -> None:
        try:
            os.symlink(target, link)
        except OSError as error:
            self.skipTest(f"symlinks unavailable: {error}")

    def _create_call(self, fake: _FakeHf) -> list[str]:
        return next(call for call in fake.calls if call[:2] == ["repos", "create"])

    def _upload_call(self, fake: _FakeHf) -> list[str]:
        return next(call for call in fake.calls if call[0] == "upload")

    def test_publish_single_html_file(self) -> None:
        page = self._write("report.html", "<h1>Quarterly</h1>")
        fake = self._fake_hf()

        result = asyncio.run(
            self.module.publish(str(page), title="Quarterly report")
        )

        self.assertTrue(result["ok"])
        self.assertEqual(result["namespace"], "tester")
        self.assertEqual(result["title"], "Quarterly report")
        self.assertTrue(result["private"])
        self.assertEqual(result["provider"], "hf-spaces")
        self.assertEqual(
            result["url"],
            f"https://huggingface.co/spaces/{result['repo_id']}",
        )
        self.assertEqual(result["repo_id"], f"tester/{result['slug']}")
        self.assertRegex(result["slug"], r"^quarterly-report-[0-9a-f]{6}$")

        staged = fake.staged
        self.assertEqual(
            staged["index.html"], b"<h1>Quarterly</h1>"
        )
        self.assertIn(b"sdk: static", staged["README.md"])
        self.assertIn(b'app_file: index.html', staged["README.md"])
        self.assertIn(b'fullWidth: true', staged["README.md"])
        self.assertIn(b'title: "Quarterly report"', staged["README.md"])

        create = self._create_call(fake)
        self.assertEqual(create[0:2], ["repos", "create"])
        self.assertEqual(create[2], result["repo_id"])
        self.assertIn("--type", create)
        self.assertEqual(create[create.index("--type") + 1], "space")
        self.assertEqual(create[create.index("--space-sdk") + 1], "static")
        self.assertIn("--private", create)
        self.assertIn("--exist-ok", create)

        upload = self._upload_call(fake)
        self.assertEqual(upload[0], "upload")
        self.assertEqual(upload[1], result["repo_id"])
        self.assertEqual(upload[3], ".")
        self.assertEqual(
            upload[upload.index("--commit-message") + 1],
            "Publish artifact: Quarterly report",
        )

    def test_publish_single_document_wrapped_in_dark_viewer(self) -> None:
        cases = {
            "chart.png": b"\x89PNG fake bytes",
            "notes.md": "# Notes\n\n<script>alert(1)</script>",
            "data.json": '{"a":1,"b":[2,3]}',
        }
        for name, content in cases.items():
            with self.subTest(name=name):
                document = self._write(name, content)
                fake = self._fake_hf()
                result = asyncio.run(self.module.publish(str(document)))
                self.assertTrue(result["ok"])

                staged = fake.staged
                self.assertIn(name, staged)
                viewer = staged["index.html"].decode("utf-8")
                for color in ("#0F1117", "#171B24", "#D8DEE9"):
                    self.assertIn(color, viewer)
                self.assertNotIn("http://", viewer)
                self.assertNotIn("https://", viewer)
                self.assertNotIn("<script", viewer)

                if name == "chart.png":
                    self.assertIn(f'<img src="{name}"', viewer)
                elif name == "notes.md":
                    self.assertIn("<pre># Notes", viewer)
                    self.assertIn("&lt;script&gt;", viewer)
                else:
                    self.assertIn("&quot;a&quot;: 1", viewer)

    def test_image_viewer_url_encodes_special_characters(self) -> None:
        viewer = self.module._image_viewer("Report", "chart #1?50%.png")
        self.assertIn('<img src="chart%20%231%3F50%25.png"', viewer)
        self.assertNotIn('src="chart #1', viewer)

        picture = self._write("pic #1?50%.png", b"\x89PNG fake bytes")
        fake = self._fake_hf()
        asyncio.run(self.module.publish(str(picture)))
        page = fake.staged["index.html"].decode("utf-8")
        self.assertIn('src="pic%20%231%3F50%25.png"', page)
        self.assertIn("pic #1?50%.png", fake.staged)

    def test_publish_directory_bundle_keeps_user_index(self) -> None:
        bundle = self.tmp / "dashboard"
        bundle.mkdir()
        self._write("dashboard/index.html", "<h1>Custom app</h1>")
        self._write("dashboard/app.js", "console.log('hi')")
        self._write("dashboard/assets/style.css", "body {}")
        fake = self._fake_hf()

        result = asyncio.run(self.module.publish(str(bundle)))

        self.assertTrue(result["ok"])
        staged = fake.staged
        self.assertEqual(staged["index.html"], b"<h1>Custom app</h1>")
        self.assertEqual(staged["app.js"], b"console.log('hi')")
        self.assertEqual(staged["assets/style.css"], b"body {}")
        self.assertIn(b"sdk: static", staged["README.md"])
        self.assertEqual(result["title"], "dashboard")

    def test_publish_directory_without_index_generates_viewer(self) -> None:
        bundle = self.tmp / "bundle"
        bundle.mkdir()
        self._write("bundle/notes.md", "hello")
        self._write("bundle/sub/chart.png", b"png")
        self._write("bundle/weird & <name>.txt", "tricky")
        fake = self._fake_hf()

        result = asyncio.run(self.module.publish(str(bundle), title="Bundle"))

        self.assertTrue(result["ok"])
        viewer = fake.staged["index.html"].decode("utf-8")
        self.assertIn("notes.md", viewer)
        self.assertIn("sub/chart.png", viewer)
        self.assertIn("weird &amp; &lt;name&gt;.txt", viewer)
        self.assertIn('href="weird%20%26%20%3Cname%3E.txt"', viewer)
        self.assertNotIn("<script", viewer)
        # Root files group together even when a subdirectory sorts between
        # them, and every group opens and closes its list.
        self.assertEqual(viewer.count("<h2>Files</h2>"), 1)
        self.assertEqual(viewer.count("<h2>sub</h2>"), 1)
        self.assertEqual(viewer.count("<ul>"), viewer.count("</ul>"))

    def test_publish_excludes_secret_and_vcs_files(self) -> None:
        bundle = self.tmp / "app"
        bundle.mkdir()
        self._write("app/main.html", "<p>ok</p>")
        for name in (
            ".env",
            ".env.local",
            ".secrets.json",
            "server.pem",
            "id.key",
            ".DS_Store",
        ):
            self._write(f"app/{name}", "secret")
        self._write("app/.git/config", "[core]")
        self._write("app/__pycache__/main.pyc", "bytecode")
        fake = self._fake_hf()

        asyncio.run(self.module.publish(str(bundle)))

        staged_names = set(fake.staged)
        for name in (
            ".env",
            ".env.local",
            ".secrets.json",
            "server.pem",
            "id.key",
            ".DS_Store",
            ".git/config",
            "__pycache__/main.pyc",
        ):
            self.assertNotIn(name, staged_names)
        self.assertEqual(staged_names, {"main.html", "README.md", "index.html"})

        for name in (".env", ".env.local"):
            with self.subTest(case=f"single secret file refused: {name}"):
                secret = self._write(f"standalone/{name}", "TOKEN=1")
                with self.assertRaisesRegex(
                    self.module.ArtifactError, "secret/VCS exclusion list"
                ):
                    asyncio.run(self.module.publish(str(secret)))

    def test_publish_excludes_symlinks_to_secret_and_vcs_targets(self) -> None:
        bundle = self.tmp / "bundle"
        bundle.mkdir()
        self._write("bundle/index.html", "<p>ok</p>")
        self._write("bundle/.env", "TOKEN=1")
        self._write("bundle/.git/HEAD", "ref: refs/heads/main")
        self._symlink(bundle / ".env", bundle / "config.txt")
        self._symlink(bundle / ".git", bundle / "data")
        fake = self._fake_hf()

        asyncio.run(self.module.publish(str(bundle)))

        staged_names = set(fake.staged)
        self.assertNotIn("config.txt", staged_names)
        self.assertFalse(any(name.startswith("data/") for name in staged_names))
        self.assertEqual(fake.staged["index.html"], b"<p>ok</p>")

        self._symlink(bundle / ".env", self.tmp / "leaked.txt")
        with self.assertRaisesRegex(
            self.module.ArtifactError, "secret/VCS exclusion list"
        ):
            asyncio.run(self.module.publish(str(self.tmp / "leaked.txt")))

    def test_secret_exclusion_is_case_insensitive(self) -> None:
        bundle = self.tmp / "bundle"
        bundle.mkdir()
        self._write("bundle/index.html", "<p>ok</p>")
        for name in (".ENV", ".Env.Local", "Cert.PEM", "ID.KEY", ".SECRETS"):
            self._write(f"bundle/{name}", "secret")
        self._write("bundle/.GIT/config", "[core]")
        self._write("bundle/__PYCACHE__/main.pyc", "bytecode")
        fake = self._fake_hf()

        asyncio.run(self.module.publish(str(bundle)))

        staged_names = set(fake.staged)
        for name in (
            ".ENV",
            ".Env.Local",
            "Cert.PEM",
            "ID.KEY",
            ".SECRETS",
            ".GIT/config",
            "__PYCACHE__/main.pyc",
        ):
            self.assertNotIn(name, staged_names)
        self.assertEqual(staged_names, {"index.html", "README.md"})

        with self.assertRaisesRegex(
            self.module.ArtifactError, "secret/VCS exclusion list"
        ):
            asyncio.run(self.module.publish(str(bundle / ".ENV")))

    def test_publish_refuses_symlink_escaping_the_artifact_root(self) -> None:
        bundle = self.tmp / "bundle"
        bundle.mkdir()
        outside = self._write("outside.txt", "outside secret")
        self._symlink(outside, bundle / "leaked.txt")
        fake = self._fake_hf()

        with self.assertRaisesRegex(
            self.module.ArtifactError, "symlink escapes the artifact root"
        ):
            asyncio.run(self.module.publish(str(bundle)))

        self.assertEqual(fake.commands, ["auth"])
        self.assertEqual(fake.staged, {})

    def test_publish_dereferences_symlinks_inside_the_artifact_root(self) -> None:
        bundle = self.tmp / "bundle"
        bundle.mkdir()
        self._write("bundle/real.txt", "content")
        self._symlink(bundle / "real.txt", bundle / "alias.txt")
        fake = self._fake_hf()

        asyncio.run(self.module.publish(str(bundle)))

        self.assertEqual(fake.staged["alias.txt"], b"content")
        self.assertEqual(fake.staged["real.txt"], b"content")

    def test_directory_symlink_alias_keeps_real_directory_and_cycles_terminate(self) -> None:
        bundle = self.tmp / "bundle"
        bundle.mkdir()
        self._write("bundle/real/asset.txt", "content")
        # `a-link` sorts before `real`; the real directory must survive.
        self._symlink(bundle / "real", bundle / "a-link")
        fake = self._fake_hf()

        asyncio.run(self.module.publish(str(bundle)))

        self.assertEqual(fake.staged["real/asset.txt"], b"content")
        self.assertNotIn("a-link/asset.txt", fake.staged)

        nested = self.tmp / "nested"
        self._write("nested/z/real/asset.txt", "nested")
        # `a/alias` is visited before the sibling subtree holding `z/real`.
        self._write("nested/a/keep.txt", "keep")
        self._symlink(nested / "z" / "real", nested / "a" / "alias")
        fake = self._fake_hf()

        asyncio.run(self.module.publish(str(nested)))

        self.assertEqual(fake.staged["z/real/asset.txt"], b"nested")
        self.assertNotIn("a/alias/asset.txt", fake.staged)

        cyclic = self.tmp / "cyclic"
        cyclic.mkdir()
        self._write("cyclic/index.html", "<p>ok</p>")
        self._symlink(cyclic, cyclic / "self")
        fake = self._fake_hf()

        result = asyncio.run(self.module.publish(str(cyclic)))

        self.assertTrue(result["ok"])
        self.assertFalse(any(name.startswith("self/") for name in fake.staged))
        self.assertEqual(fake.staged["index.html"], b"<p>ok</p>")

    def test_publish_private_by_default_and_public_opt_out(self) -> None:
        page = self._write("page.html", "<p>x</p>")

        fake = self._fake_hf()
        asyncio.run(self.module.publish(str(page)))
        self.assertIn("--private", self._create_call(fake))
        self.assertIn("--private", self._upload_call(fake))

        fake = self._fake_hf()
        asyncio.run(self.module.publish(str(page), private=False))
        create = self._create_call(fake)
        self.assertIn("--public", create)
        self.assertNotIn("--private", create)
        self.assertNotIn("--private", self._upload_call(fake))

    def test_update_enforces_space_visibility_before_upload(self) -> None:
        page = self._write("page.html", "<p>v2</p>")

        fake = self._fake_hf()
        result = asyncio.run(
            self.module.publish(str(page), slug="My Report", update=True)
        )
        settings = next(
            call for call in fake.calls if call[:2] == ["repos", "settings"]
        )
        self.assertEqual(
            settings,
            ["repos", "settings", result["repo_id"], "--type", "space", "--private"],
        )
        create_index = next(
            i for i, call in enumerate(fake.calls) if call[:2] == ["repos", "create"]
        )
        upload_index = next(
            i for i, call in enumerate(fake.calls) if call[0] == "upload"
        )
        self.assertLess(create_index, fake.calls.index(settings))
        self.assertLess(fake.calls.index(settings), upload_index)

        fake = self._fake_hf()
        asyncio.run(
            self.module.publish(str(page), slug="My Report", update=True, private=False)
        )
        pub_settings = [
            "repos", "settings", "tester/my-report", "--type", "space", "--public"
        ]
        self.assertIn(pub_settings, fake.calls)
        pub_upload_index = next(
            i for i, call in enumerate(fake.calls) if call[0] == "upload"
        )
        self.assertGreater(fake.calls.index(pub_settings), pub_upload_index)

        # Fresh publishes can also reuse an existing Space through
        # --exist-ok, so they enforce visibility too.
        fake = self._fake_hf()
        fresh = asyncio.run(self.module.publish(str(page)))
        self.assertIn(
            ["repos", "settings", fresh["repo_id"], "--type", "space", "--private"],
            fake.calls,
        )

    def test_slug_sanitization_and_fresh_suffix(self) -> None:
        page = self._write("page.html", "<p>x</p>")

        fake = self._fake_hf()
        first = asyncio.run(
            self.module.publish(str(page), title="Weekly Report!! 2026")
        )
        self.assertRegex(first["slug"], r"^weekly-report-2026-[0-9a-f]{6}$")

        second = asyncio.run(
            self.module.publish(str(page), title="Weekly Report!! 2026")
        )
        self.assertNotEqual(first["slug"], second["slug"])

        long = asyncio.run(self.module.publish(str(page), title="x" * 100))
        self.assertEqual(len(long["slug"]), 64)
        self.assertRegex(long["slug"], r"^x{1,57}-[0-9a-f]{6}$")

    def test_update_with_slug_is_idempotent(self) -> None:
        page = self._write("page.html", "<p>v2</p>")

        fake = self._fake_hf()
        result = asyncio.run(
            self.module.publish(str(page), slug="My Report", update=True)
        )
        self.assertEqual(result["slug"], "my-report")
        self.assertEqual(result["repo_id"], "tester/my-report")
        upload = self._upload_call(fake)
        delete_at = upload.index("--delete")
        self.assertEqual(upload[delete_at + 1], "*")

        fake = self._fake_hf()
        result = asyncio.run(self.module.publish(str(page), slug="My Repo"))
        self.assertRegex(result["slug"], r"^my-repo-[0-9a-f]{6}$")
        self.assertNotIn("--delete", self._upload_call(fake))

        fake = self._fake_hf()
        result = asyncio.run(self.module.publish(str(page), update=True))
        self.assertRegex(result["slug"], r"^page-[0-9a-f]{6}$")

    def test_missing_hf_binary_fails_with_sign_in_hint(self) -> None:
        page = self._write("page.html", "<p>x</p>")

        with mock.patch.object(
            self.module.shutil, "which", return_value=None
        ), mock.patch.object(Path, "home", return_value=self.tmp):
            with self.assertRaisesRegex(
                self.module.ArtifactError,
                r"Sign in to Hugging Face first \(`hf auth login`\)\.",
            ):
                asyncio.run(self.module.publish(str(page)))

    def test_unauthenticated_fails_with_sign_in_hint(self) -> None:
        page = self._write("page.html", "<p>x</p>")
        fake = self._fake_hf(whoami_exit=1)

        with self.assertRaisesRegex(
            self.module.ArtifactError,
            r"Sign in to Hugging Face first \(`hf auth login`\)\.",
        ):
            asyncio.run(self.module.publish(str(page)))

        self.assertEqual(fake.commands, ["auth"])
        self.assertEqual(fake.staged, {})

    def test_whoami_parsing_and_default_namespace(self) -> None:
        fake = self._fake_hf()
        result = asyncio.run(self.module.whoami())
        self.assertEqual(
            result,
            {
                "ok": True,
                "user": "tester",
                "orgs": ["org-a", "org-b"],
                "default_namespace": "tester",
            },
        )

        fake = self._fake_hf(
            whoami_json={"user": "tester", "orgs": [{"name": "z-org"}, {"name": "a-org"}]}
        )
        result = asyncio.run(self.module.whoami())
        self.assertEqual(result["orgs"], ["a-org", "z-org"])

        env = mock.patch.dict(os.environ, {"PRIME_ARTIFACT_NAMESPACE": "PrimeIntellect"})
        env.start()
        self.addCleanup(env.stop)
        result = asyncio.run(self.module.whoami())
        self.assertEqual(result["default_namespace"], "PrimeIntellect")

    def test_delete_input_validation(self) -> None:
        for bad in ("noslash", "a/b/c", "-lead/ing", "../etc/passwd", "ns/..", "a b/c"):
            with self.subTest(bad=bad):
                with self.assertRaisesRegex(ValueError, "invalid artifact repo id"):
                    asyncio.run(self.module.delete(bad))

        fake = self._fake_hf()
        result = asyncio.run(self.module.delete("tester/my-artifact"))
        self.assertEqual(result, {"ok": True, "deleted": "tester/my-artifact"})
        self.assertIn(
            ["repos", "delete", "tester/my-artifact", "--type", "space", "--yes"],
            fake.calls,
        )

    def test_list_filters_static_spaces(self) -> None:
        fake = self._fake_hf(
            ls_rows=[
                {
                    "id": "tester/report-a1b2c3",
                    "created_at": "2026-12-09T10:00:00+00:00",
                    "likes": 2,
                    "private": True,
                    "sdk": "static",
                },
                {"id": "tester/gradio-app", "sdk": "gradio", "private": False},
                {"sdk": "static"},
            ]
        )

        result = asyncio.run(self.module._list_artifacts(limit=5))

        self.assertEqual(
            result,
            {
                "ok": True,
                "namespace": "tester",
                "artifacts": [
                    {
                        "repo_id": "tester/report-a1b2c3",
                        "url": "https://huggingface.co/spaces/tester/report-a1b2c3",
                        "private": True,
                        "created_at": "2026-12-09T10:00:00+00:00",
                        "likes": 2,
                    }
                ],
            },
        )
        self.assertIn(
            [
                "spaces",
                "ls",
                "--author",
                "tester",
                "--format",
                "json",
                "--limit",
                "100",
            ],
            fake.calls,
        )

        with self.assertRaises(ValueError):
            asyncio.run(self.module._list_artifacts(limit=0))

    def test_list_limit_applies_after_static_filtering(self) -> None:
        rows = [
            {"id": "tester/gradio-app", "sdk": "gradio", "private": False},
            {"id": "tester/docker-app", "sdk": "docker", "private": False},
            {
                "id": "tester/report-a",
                "sdk": "static",
                "private": True,
                "created_at": "2026-12-09T10:00:00+00:00",
                "likes": 2,
            },
            {
                "id": "tester/report-b",
                "sdk": "static",
                "private": True,
                "created_at": "2026-12-10T10:00:00+00:00",
                "likes": 3,
            },
            {
                "id": "tester/report-c",
                "sdk": "static",
                "private": True,
                "created_at": "2026-12-11T10:00:00+00:00",
                "likes": 4,
            },
        ]
        fake = self._fake_hf(ls_rows=rows)

        result = asyncio.run(self.module._list_artifacts(limit=2))

        self.assertEqual(
            [artifact["repo_id"] for artifact in result["artifacts"]],
            ["tester/report-a", "tester/report-b"],
        )
        ls_call = next(call for call in fake.calls if call[:2] == ["spaces", "ls"])
        # Non-static rows must not consume the limit: extra rows are
        # fetched and sliced to `limit` only after the static filter.
        self.assertEqual(ls_call[ls_call.index("--limit") + 1], "100")

    def test_namespace_resolution_precedence(self) -> None:
        page = self._write("page.html", "<p>x</p>")
        settings = self._write(
            "agent/settings.json", json.dumps({"artifact": {"namespace": "settings-ns"}})
        )

        fake = self._fake_hf()
        asyncio.run(self.module.publish(str(page), namespace="explicit-ns"))
        self.assertEqual(self._create_call(fake)[2].split("/")[0], "explicit-ns")

        env = mock.patch.dict(os.environ, {"PRIME_ARTIFACT_NAMESPACE": "env-ns"})
        env.start()
        fake = self._fake_hf()
        asyncio.run(self.module.publish(str(page), namespace="explicit-ns"))
        self.assertEqual(self._create_call(fake)[2].split("/")[0], "explicit-ns")

        fake = self._fake_hf()
        asyncio.run(self.module.publish(str(page)))
        self.assertEqual(self._create_call(fake)[2].split("/")[0], "env-ns")
        env.stop()

        fake = self._fake_hf()
        asyncio.run(self.module._list_artifacts())
        ls_call = next(c for c in fake.calls if c[:2] == ["spaces", "ls"])
        self.assertEqual(ls_call[ls_call.index("--author") + 1], "settings-ns")

        settings.unlink()
        fake = self._fake_hf()
        asyncio.run(self.module._list_artifacts())
        ls_call = next(c for c in fake.calls if c[:2] == ["spaces", "ls"])
        self.assertEqual(ls_call[ls_call.index("--author") + 1], "tester")

        with self.assertRaises(ValueError):
            asyncio.run(self.module.publish(str(page), namespace="bad/ns"))

    def test_publish_size_cap(self) -> None:
        page = self._write("big.html", "x" * 2048)
        cap = mock.patch.dict(os.environ, {"PRIME_ARTIFACT_MAX_MB": "0.001"})
        cap.start()
        self.addCleanup(cap.stop)
        fake = self._fake_hf()

        with self.assertRaisesRegex(self.module.ArtifactError, "staging cap"):
            asyncio.run(self.module.publish(str(page)))

        self.assertEqual(fake.commands, ["auth"])

    def test_nested_subdirectories_share_the_staging_cap(self) -> None:
        bundle = self.tmp / "bundle"
        bundle.mkdir()
        self._write("bundle/first/data.bin", b"a" * 600)
        self._write("bundle/second/data.bin", b"b" * 600)
        cap = mock.patch.dict(os.environ, {"PRIME_ARTIFACT_MAX_MB": "0.001"})
        cap.start()
        self.addCleanup(cap.stop)
        fake = self._fake_hf()

        with self.assertRaisesRegex(self.module.ArtifactError, "staging cap"):
            asyncio.run(self.module.publish(str(bundle)))

        self.assertEqual(fake.commands, ["auth"])

    def test_publish_preserves_readme_declaring_static_sdk(self) -> None:
        bundle = self.tmp / "with-readme"
        bundle.mkdir()
        self._write("with-readme/index.html", "<p>app</p>")
        original = self._write(
            "with-readme/README.md",
            "---\ntitle: Custom\nsdk: static\napp_file: index.html\n---\nCustom card.\n",
        )
        fake = self._fake_hf()
        asyncio.run(self.module.publish(str(bundle)))
        self.assertEqual(
            fake.staged["README.md"], original.read_bytes()
        )

        plain = self._write(
            "with-readme-plain/README.md", "# Not a space card\n"
        )
        bundle2 = plain.parent
        self._write("with-readme-plain/index.html", "<p>app</p>")
        fake = self._fake_hf()
        asyncio.run(self.module.publish(str(bundle2)))
        self.assertIn(b"sdk: static", fake.staged["README.md"])


    def test_publish_refuses_excluded_directory_root(self) -> None:
        secrets_dir = self.tmp / ".secrets"
        secrets_dir.mkdir()
        self._write(".secrets/token.txt", "secret")
        self._fake_hf()
        with self.assertRaises(self.module.ArtifactError):
            asyncio.run(self.module.publish(str(secrets_dir)))

        git_dir = self.tmp / ".git"
        git_dir.mkdir()
        self._write(".git/config", "[core]")
        alias = self.tmp / "repo-link"
        self._symlink(git_dir, alias)
        with self.assertRaises(self.module.ArtifactError):
            asyncio.run(self.module.publish(str(alias)))

    def test_publish_skips_staging_directory_when_inside_source(self) -> None:
        bundle = self.tmp / "parent-with-tmp"
        bundle.mkdir()
        self._write("parent-with-tmp/index.html", "<p>hi</p>")
        fake = self._fake_hf()
        with mock.patch.object(tempfile, "tempdir", str(bundle)):
            result = asyncio.run(self.module.publish(str(bundle)))
        self.assertTrue(result["ok"])
        self.assertEqual(fake.staged["index.html"], b"<p>hi</p>")
        self.assertFalse(any("prime-artifact-" in k for k in fake.staged))

    def test_publish_missing_path_and_unsupported_type(self) -> None:
        with self.assertRaises(FileNotFoundError):
            asyncio.run(self.module.publish(str(self.tmp / "nope.html")))

        binary = self._write("blob.bin", b"\x00")
        fake = self._fake_hf()
        with self.assertRaisesRegex(
            self.module.ArtifactError, "unsupported single-file artifact"
        ):
            asyncio.run(self.module.publish(str(binary)))
        self.assertEqual(fake.commands, ["auth"])


class ArtifactCliTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.addCleanup(self._tmp.cleanup)
        self.cli, self.implementation = _load_cli_modules()
        self.addCleanup(
            lambda: [
                sys.modules.pop(name, None)
                for name in ("artifact_cli_under_test",)
                + tuple(
                    f"artifact_cli_under_test.{part}"
                    for part in ("cli", "artifact")
                )
            ]
        )
        env = mock.patch.dict(
            os.environ,
            {
                "PRIME_ARTIFACT_NAMESPACE": "",
                "PRIME_AGENT_CODING_AGENT_DIR": str(self.tmp / "agent"),
                "PI_CODING_AGENT_DIR": str(self.tmp / "agent"),
                "PRIME_ARTIFACT_MAX_MB": "",
            },
        )
        env.start()
        self.addCleanup(env.stop)

    def test_cli_subcommands(self) -> None:
        fake = _FakeHf()
        page = self.tmp / "report.html"
        page.write_text("<h1>ok</h1>", encoding="utf-8")

        with mock.patch.object(self.implementation, "_run_hf", fake):
            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                exit_code = self.cli._main(["whoami"])
            self.assertEqual(exit_code, 0)
            self.assertEqual(json.loads(stdout.getvalue())["user"], "tester")

            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                exit_code = self.cli._main(
                    ["publish", str(page), "--public", "--slug", "cli-report", "--update"]
                )
            self.assertEqual(exit_code, 0)
            published = json.loads(stdout.getvalue())
            self.assertEqual(published["slug"], "cli-report")
            self.assertFalse(published["private"])
            create = next(call for call in fake.calls if call[:2] == ["repos", "create"])
            self.assertIn("--public", create)
            upload = next(call for call in fake.calls if call[0] == "upload")
            self.assertNotIn("--private", upload)
            self.assertIn("--delete", upload)

            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                exit_code = self.cli._main(["delete", "not-a-repo-id"])
            self.assertEqual(exit_code, 1)
            self.assertIn("invalid artifact repo id", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
