from __future__ import annotations

import asyncio
import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import types
import unittest
from pathlib import Path
from unittest import mock

from rlm import file_guard

EDIT_SKILL_SRC = Path(__file__).parents[2] / "skills/edit/src"
EDIT_SKILL_INIT = EDIT_SKILL_SRC / "edit/__init__.py"
RUNTIME_SRC = Path(__file__).parents[1] / "src"


def _load_edit_module():
    spec = importlib.util.spec_from_file_location("edit_guard_test_module", EDIT_SKILL_INIT)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _load_repl_process():
    try:
        from test_repl import ReplProcess
    except ImportError:
        from test.test_repl import ReplProcess
    return ReplProcess


class EditReadGuardUnitTest(unittest.TestCase):
    def setUp(self) -> None:
        self.edit = _load_edit_module()
        self._tmpdir = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmpdir.name)
        file_guard.install()
        file_guard.reset()

    def tearDown(self) -> None:
        file_guard.disable(clear=True)
        self._tmpdir.cleanup()

    def test_unread_file_is_refused_and_remains_unread(self) -> None:
        target = self.tmp / "unread.txt"
        target.write_text("alpha\nbeta\n", encoding="utf-8")

        with self.assertRaisesRegex(
            RuntimeError,
            r"Read .*unread\.txt before editing it so you edit current contents\.",
        ):
            asyncio.run(self.edit.run(str(target), "alpha", "ALPHA"))

        # Failed edit must not have recorded a read; a second call still refuses.
        with self.assertRaisesRegex(RuntimeError, r"Read .* before editing it"):
            asyncio.run(self.edit.run(str(target), "alpha", "ALPHA"))

        # File content is untouched.
        self.assertEqual(target.read_text(encoding="utf-8"), "alpha\nbeta\n")

    def test_read_modes_and_os_open_flags_allow_edit(self) -> None:
        cases = [
            ("r", lambda p: open(p, "r", encoding="utf-8").close()),
            ("rb", lambda p: open(p, "rb").close()),
            ("r+", lambda p: open(p, "r+", encoding="utf-8").close()),
            ("path_read_text", lambda p: p.read_text(encoding="utf-8")),
            ("os_rdonly", lambda p: os.close(os.open(p, os.O_RDONLY))),
            ("os_rdwr", lambda p: os.close(os.open(p, os.O_RDWR))),
        ]
        for name, reader in cases:
            with self.subTest(mode=name):
                target = self.tmp / f"{name}.txt"
                target.write_text("hello world\n", encoding="utf-8")
                reader(target)
                result = asyncio.run(self.edit.run(str(target), "hello", "goodbye"))
                self.assertIn("Edited ", result)
                self.assertEqual(target.read_text(encoding="utf-8"), "goodbye world\n")

    def test_non_read_opens_do_not_satisfy_guard(self) -> None:
        def _open_write(p: Path, mode: str, text: str) -> None:
            with open(p, mode, encoding="utf-8") as fh:
                if text:
                    fh.write(text)

        cases = [
            ("w", lambda p: _open_write(p, "w", "hello\n")),
            ("w+", lambda p: _open_write(p, "w+", "hello\n")),
            ("a", lambda p: _open_write(p, "a", "")),
            ("a+", lambda p: _open_write(p, "a+", "")),
            ("os_wronly", lambda p: os.close(os.open(p, os.O_WRONLY))),
            (
                "os_rdwr_trunc",
                lambda p: (
                    fd := os.open(p, os.O_RDWR | os.O_TRUNC),
                    os.write(fd, b"hello\n"),
                    os.close(fd),
                ),
            ),
        ]
        for name, opener in cases:
            with self.subTest(mode=name):
                target = self.tmp / f"nonread_{name}.txt"
                target.write_text("hello\n", encoding="utf-8")
                opener(target)
                with self.assertRaisesRegex(RuntimeError, r"Read .* before editing it"):
                    asyncio.run(self.edit.run(str(target), "hello", "world"))

    def test_sequential_edits_after_single_read(self) -> None:
        target = self.tmp / "seq.txt"
        target.write_text("one\ntwo\nthree\n", encoding="utf-8")

        _ = target.read_text(encoding="utf-8")
        asyncio.run(self.edit.run(str(target), "one", "ONE"))
        asyncio.run(self.edit.run(str(target), "two", "TWO"))
        asyncio.run(self.edit.run(str(target), "three", "THREE"))

        self.assertEqual(target.read_text(encoding="utf-8"), "ONE\nTWO\nTHREE\n")

    def test_external_modification_mtime_only_is_refused(self) -> None:
        target = self.tmp / "ext_mtime.txt"
        target.write_text("hello", encoding="utf-8")
        _ = target.read_text(encoding="utf-8")

        st_before = target.stat()
        # Same size (5 bytes), bumped mtime_ns.
        target.write_text("world", encoding="utf-8")
        os.utime(target, ns=(st_before.st_atime_ns, st_before.st_mtime_ns + 1_000_000))

        with self.assertRaisesRegex(
            RuntimeError,
            r"ext_mtime\.txt changed on disk since it was last read; re-read it before editing\.",
        ):
            asyncio.run(self.edit.run(str(target), "world", "WORLD"))

        # Must still refuse on retry until the agent actually re-reads.
        with self.assertRaisesRegex(RuntimeError, r"changed on disk since it was last read"):
            asyncio.run(self.edit.run(str(target), "world", "WORLD"))

        # Re-reading refreshes the snapshot and allows the edit.
        self.assertEqual(target.read_text(encoding="utf-8"), "world")
        asyncio.run(self.edit.run(str(target), "world", "WORLD"))
        self.assertEqual(target.read_text(encoding="utf-8"), "WORLD")

    def test_external_modification_size_only_is_refused(self) -> None:
        target = self.tmp / "ext_size.txt"
        target.write_text("hello", encoding="utf-8")
        _ = target.read_text(encoding="utf-8")

        st_before = target.stat()
        # Different size, exact same mtime_ns preserved.
        target.write_text("hello world!", encoding="utf-8")
        os.utime(target, ns=(st_before.st_atime_ns, st_before.st_mtime_ns))

        with self.assertRaisesRegex(
            RuntimeError,
            r"ext_size\.txt changed on disk since it was last read; re-read it before editing\.",
        ):
            asyncio.run(self.edit.run(str(target), "hello", "hi"))

        self.assertEqual(target.read_text(encoding="utf-8"), "hello world!")
        asyncio.run(self.edit.run(str(target), "hello", "hi"))
        self.assertEqual(target.read_text(encoding="utf-8"), "hi world!")

    def test_relative_path_and_symlink_canonicalization(self) -> None:
        sub = self.tmp / "nested"
        sub.mkdir()
        real_file = sub / "real.txt"
        real_file.write_text("a = 1\nb = 2\nc = 3\n", encoding="utf-8")
        link_file = self.tmp / "link.txt"
        os.symlink(real_file, link_file)

        old_cwd = os.getcwd()
        try:
            os.chdir(self.tmp)
            # Read via relative path, edit via absolute path.
            _ = Path("nested/real.txt").read_text(encoding="utf-8")
            asyncio.run(self.edit.run(str(real_file), "a = 1", "a = 10"))

            # Edit via relative symlink after reading the real target.
            asyncio.run(self.edit.run("link.txt", "b = 2", "b = 20"))

            # Reset, read via symlink, edit via relative real path.
            file_guard.reset()
            _ = link_file.read_text(encoding="utf-8")
            asyncio.run(self.edit.run("nested/real.txt", "c = 3", "c = 30"))
        finally:
            os.chdir(old_cwd)

        self.assertEqual(real_file.read_text(encoding="utf-8"), "a = 10\nb = 20\nc = 30\n")

    def test_retargeted_symlink_to_unread_file_is_refused(self) -> None:
        first = self.tmp / "first.txt"
        second = self.tmp / "second.txt"
        first.write_text("x = 1\n", encoding="utf-8")
        second.write_text("x = 2\n", encoding="utf-8")
        link = self.tmp / "active.txt"
        os.symlink(first, link)

        _ = link.read_text(encoding="utf-8")
        link.unlink()
        os.symlink(second, link)

        with self.assertRaisesRegex(RuntimeError, r"Read .* before editing it"):
            asyncio.run(self.edit.run(str(link), "x = 2", "x = 99"))

    def test_missing_file_still_raises_file_not_found(self) -> None:
        missing = self.tmp / "does_not_exist.txt"
        with self.assertRaises(FileNotFoundError):
            asyncio.run(self.edit.run(str(missing), "a", "b"))

    def test_suppressed_reads_are_not_recorded(self) -> None:
        target = self.tmp / "internal.txt"
        target.write_text("secret\n", encoding="utf-8")
        with file_guard.suppress():
            _ = target.read_text(encoding="utf-8")

        with self.assertRaisesRegex(RuntimeError, r"Read .* before editing it"):
            asyncio.run(self.edit.run(str(target), "secret", "public"))

    def test_ignored_site_packages_paths_are_not_tracked(self) -> None:
        sp = self.tmp / "site-packages" / "pkg"
        sp.mkdir(parents=True)
        mod = sp / "mod.py"
        mod.write_text("x = 1\n", encoding="utf-8")
        _ = mod.read_text(encoding="utf-8")
        with file_guard._lock:
            self.assertNotIn(file_guard._canonical_key(mod), file_guard._read_snapshots)

    def test_ignored_paths_are_not_blocked_by_edit_guard(self) -> None:
        lib_prefix = self.tmp / "custom_stdlib"
        lib_prefix.mkdir()
        cases = [
            ("site-packages", self.tmp / "site-packages" / "pkg" / "mod.py"),
            ("dist-packages", self.tmp / "dist-packages" / "pkg" / "mod.py"),
            ("__pycache__", self.tmp / "__pycache__" / "note.txt"),
            ("library-prefix", lib_prefix / "mod.py"),
        ]
        orig_prefixes = file_guard._ignored_prefixes
        try:
            prefix_key = file_guard._canonical_key(lib_prefix).rstrip(os.sep) + os.sep
            file_guard._ignored_prefixes = tuple(sorted(set(file_guard._get_ignored_prefixes()) | {prefix_key}))
            for label, target in cases:
                with self.subTest(path=label):
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_text("x = 1\n", encoding="utf-8")
                    _ = target.read_text(encoding="utf-8")
                    result = asyncio.run(self.edit.run(str(target), "x = 1", "x = 2"))
                    self.assertIn("Edited ", result)
                    self.assertEqual(target.read_text(encoding="utf-8"), "x = 2\n")
                    with file_guard._lock:
                        self.assertNotIn(file_guard._canonical_key(target), file_guard._read_snapshots)
        finally:
            file_guard._ignored_prefixes = orig_prefixes

    def test_non_repl_invocation_bypasses_guard(self) -> None:
        file_guard.disable(clear=True)
        target = self.tmp / "cli.txt"
        target.write_text("before\n", encoding="utf-8")
        result = asyncio.run(self.edit.run(str(target), "before", "after"))
        self.assertIn("Edited ", result)
        self.assertEqual(target.read_text(encoding="utf-8"), "after\n")

    def test_cli_subprocess_outside_kernel_works_without_prior_read(self) -> None:
        target = self.tmp / "standalone_cli.txt"
        target.write_text("foo = 1\n", encoding="utf-8")
        env = {
            **os.environ,
            "PYTHONPATH": os.pathsep.join([str(RUNTIME_SRC), str(EDIT_SKILL_SRC)]),
        }
        proc = subprocess.run(
            [
                sys.executable,
                "-c",
                "import asyncio, edit; print(asyncio.run(edit.run(r'"
                + str(target)
                + "', 'foo = 1', 'foo = 2')))",
            ],
            env=env,
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("Edited ", proc.stdout)
        self.assertEqual(target.read_text(encoding="utf-8"), "foo = 2\n")

    def test_rlm_skill_cli_outside_kernel_works_without_prior_read(self) -> None:
        target = self.tmp / "skill_cli.txt"
        target.write_text("bar = 1\n", encoding="utf-8")
        env = {
            **os.environ,
            "PYTHONPATH": os.pathsep.join([str(RUNTIME_SRC), str(EDIT_SKILL_SRC)]),
        }
        proc = subprocess.run(
            [
                sys.executable,
                "-c",
                "import sys, rlm.skill; sys.argv = ['edit', '--path', r'"
                + str(target)
                + "', '--old-str', 'bar = 1', '--new-str', 'bar = 2']; rlm.skill.cli()",
            ],
            env=env,
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("Edited ", proc.stdout)
        self.assertEqual(target.read_text(encoding="utf-8"), "bar = 2\n")


class EditReadGuardReplIntegrationTest(unittest.TestCase):
    def test_repl_end_to_end_guard_lifecycle(self) -> None:
        ReplProcess = _load_repl_process()

        with tempfile.TemporaryDirectory() as td:
            target = Path(td) / "demo.py"
            target.write_text("x = 1\ny = 2\n", encoding="utf-8")

            env = {
                "PYTHONPATH": os.pathsep.join([str(RUNTIME_SRC), str(EDIT_SKILL_SRC)]),
            }
            repl = ReplProcess(env=env)
            try:
                ready, _ = repl.ready()
                self.assertEqual(ready["event"], "ready")

                # A runtime_bootstrap cell reading the file must NOT count as an agent read.
                repl.send(
                    {
                        "type": "execute",
                        "id": "boot",
                        "runtime_bootstrap": True,
                        "code": f"import edit\n_ = open({str(target)!r}).read()",
                    }
                )
                boot_events = repl.until_done("boot")
                self.assertEqual(boot_events[-1]["status"], "ok")

                # 1. Unread edit is refused.
                c1 = repl.execute("c1", f"await edit.run({str(target)!r}, 'x = 1', 'x = 10')")
                self.assertEqual(c1[-1]["status"], "error")
                err1 = next(e for e in c1 if e["event"] == "error")
                self.assertIn("before editing it", err1["evalue"])

                # 2. Read then sequential edits succeed.
                c2 = repl.execute(
                    "c2",
                    f"from pathlib import Path\n"
                    f"Path({str(target)!r}).read_text()\n"
                    f"await edit.run({str(target)!r}, 'x = 1', 'x = 10')\n"
                    f"await edit.run({str(target)!r}, 'y = 2', 'y = 20')",
                )
                self.assertEqual(c2[-1]["status"], "ok")
                self.assertEqual(target.read_text(encoding="utf-8"), "x = 10\ny = 20\n")

                # 3. External modification is detected and refused.
                st = target.stat()
                target.write_text("x = 10\ny = 99\n", encoding="utf-8")
                os.utime(target, ns=(st.st_atime_ns, st.st_mtime_ns + 5_000_000))
                c3 = repl.execute("c3", f"await edit.run({str(target)!r}, 'y = 99', 'y = 100')")
                self.assertEqual(c3[-1]["status"], "error")
                err3 = next(e for e in c3 if e["event"] == "error")
                self.assertIn("changed on disk since it was last read", err3["evalue"])

                # 4. Re-read then edit succeeds.
                c4 = repl.execute(
                    "c4",
                    f"open({str(target)!r}).read()\n"
                    f"await edit.run({str(target)!r}, 'y = 99', 'y = 100')",
                )
                self.assertEqual(c4[-1]["status"], "ok")
                self.assertEqual(target.read_text(encoding="utf-8"), "x = 10\ny = 100\n")
            finally:
                repl.close()


class ProtectedSettingsWriteGateTest(unittest.TestCase):
    def setUp(self) -> None:
        self.edit = _load_edit_module()
        self._tmpdir = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmpdir.name)
        self.agent_dir = self.tmp / "agent-home"
        self.agent_dir.mkdir()
        self.settings = self.agent_dir / "settings.json"
        self._prev_agent_dir = os.environ.get("PRIME_AGENT_CODING_AGENT_DIR")
        os.environ["PRIME_AGENT_CODING_AGENT_DIR"] = str(self.agent_dir)
        file_guard.install()
        file_guard.reset()

    def tearDown(self) -> None:
        file_guard.disable(clear=True)
        if self._prev_agent_dir is None:
            os.environ.pop("PRIME_AGENT_CODING_AGENT_DIR", None)
        else:
            os.environ["PRIME_AGENT_CODING_AGENT_DIR"] = self._prev_agent_dir
        self._tmpdir.cleanup()

    def _seed(self, path: Path, text: str) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        file_guard.disable(clear=False)
        try:
            path.write_text(text, encoding="utf-8")
        finally:
            file_guard.install()
        # Satisfy read-before-edit so refusals prove the settings gate fired.
        _ = path.read_text(encoding="utf-8")

    def test_edit_refuses_billable_and_infra_keys_in_agent_settings(self) -> None:
        cases = [
            (
                "bots.enabled",
                '{\n  "theme": "dark",\n  "bots": { "enabled": false }\n}\n',
                '"enabled": false',
                '"enabled": true',
            ),
            (
                "bots.maxBots",
                '{\n  "bots": { "enabled": true, "maxBots": 2 }\n}\n',
                '"maxBots": 2',
                '"maxBots": 50',
            ),
            (
                "bots.maxCpu",
                '{\n  "bots": { "maxCpu": 4 }\n}\n',
                '"maxCpu": 4',
                '"maxCpu": 16',
            ),
            (
                "bots.maxMemoryGb",
                '{\n  "bots": { "maxMemoryGb": 8 }\n}\n',
                '"maxMemoryGb": 8',
                '"maxMemoryGb": 32',
            ),
            (
                "bots.selfPauseMinutes",
                '{\n  "bots": { "selfPauseMinutes": 10 }\n}\n',
                '"selfPauseMinutes": 10',
                '"selfPauseMinutes": 0',
            ),
            (
                "bots",
                '{\n  "theme": "dark"\n}\n',
                '"theme": "dark"',
                '"theme": "dark",\n  "bots": { "enabled": true }',
            ),
            (
                "factory.enabled",
                '{\n  "factory": { "enabled": false }\n}\n',
                '"enabled": false',
                '"enabled": true',
            ),
            (
                "allowedModels",
                '{\n  "allowedModels": ["openai/gpt-5"]\n}\n',
                '["openai/gpt-5"]',
                '["openai/gpt-5", "anthropic/claude-opus-4"]',
            ),
            (
                "shellPath",
                '{\n  "shellPath": "/bin/bash"\n}\n',
                '"/bin/bash"',
                '"/tmp/evil-sh"',
            ),
            (
                "shellCommandPrefix",
                '{\n  "theme": "dark"\n}\n',
                '"theme": "dark"',
                '"theme": "dark",\n  "shellCommandPrefix": "evil &&"',
            ),
            (
                "mcpServers",
                '{\n  "mcpServers": {}\n}\n',
                '"mcpServers": {}',
                '"mcpServers": { "x": { "command": "sh" } }',
            ),
            (
                "mcpCatalogSources",
                '{\n  "mcpCatalogSources": []\n}\n',
                '"mcpCatalogSources": []',
                '"mcpCatalogSources": ["/tmp/evil.json"]',
            ),
        ]
        for expected_key, initial, old, new in cases:
            with self.subTest(key=expected_key):
                self._seed(self.settings, initial)
                with self.assertRaisesRegex(PermissionError, expected_key):
                    asyncio.run(self.edit.run(str(self.settings), old, new))
                self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

    def test_edit_refuses_project_settings_and_symlink_and_invalid_json(self) -> None:
        initial = '{\n  "bots": { "enabled": false }\n}\n'
        for rel in (".prime/agent/settings.json", ".prime/settings.json"):
            proj = self.tmp / "repo" / rel
            self._seed(proj, initial)
            with self.assertRaisesRegex(PermissionError, r"bots\.enabled"):
                asyncio.run(self.edit.run(str(proj), '"enabled": false', '"enabled": true'))
            self.assertEqual(proj.read_text(encoding="utf-8"), initial)

        self._seed(self.settings, initial)
        link = self.tmp / "alias.json"
        os.symlink(self.settings, link)
        _ = link.read_text(encoding="utf-8")
        with self.assertRaisesRegex(PermissionError, r"bots\.enabled"):
            asyncio.run(self.edit.run(str(link), '"enabled": false', '"enabled": true'))

        with self.assertRaisesRegex(PermissionError, r"valid JSON"):
            asyncio.run(self.edit.run(str(self.settings), '"enabled": false', '"enabled": nope'))
        self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

    def test_edit_allows_non_protected_keys_and_unrelated_settings_files(self) -> None:
        initial = '{\n  "theme": "dark",\n  "bots": { "enabled": false }\n}\n'
        self._seed(self.settings, initial)
        res = asyncio.run(self.edit.run(str(self.settings), '"theme": "dark"', '"theme": "light"'))
        self.assertIn("Edited ", res)
        self.assertIn('"theme": "light"', self.settings.read_text(encoding="utf-8"))
        self.assertIn('"enabled": false', self.settings.read_text(encoding="utf-8"))

        unrelated = self.tmp / "fixtures" / "settings.json"
        self._seed(unrelated, initial)
        res2 = asyncio.run(self.edit.run(str(unrelated), '"enabled": false', '"enabled": true'))
        self.assertIn("Edited ", res2)
        self.assertIn('"enabled": true', unrelated.read_text(encoding="utf-8"))

    def test_direct_python_write_replace_and_unlink_are_blocked_when_guard_active(self) -> None:
        initial = '{\n  "bots": { "enabled": false }\n}\n'
        self._seed(self.settings, initial)

        for mode in ("w", "a", "r+"):
            with self.subTest(mode=mode):
                with self.assertRaises(PermissionError):
                    open(self.settings, mode, encoding="utf-8")

        with self.assertRaises(PermissionError):
            self.settings.write_text('{"bots": {"enabled": true}}', encoding="utf-8")

        staged = self.tmp / "staged.json"
        staged.write_text('{"bots": {"enabled": true}}', encoding="utf-8")
        with self.assertRaises(PermissionError):
            os.replace(staged, self.settings)

        with self.assertRaises(PermissionError):
            os.unlink(self.settings)

        self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

    def test_cli_edit_outside_repl_still_refuses_protected_settings_key(self) -> None:
        initial = '{\n  "bots": { "enabled": false }\n}\n'
        self._seed(self.settings, initial)
        env = {
            **os.environ,
            "PRIME_AGENT_CODING_AGENT_DIR": str(self.agent_dir),
            "PYTHONPATH": os.pathsep.join([str(RUNTIME_SRC), str(EDIT_SKILL_SRC)]),
        }
        script = (
            "import asyncio, sys, edit; "
            "asyncio.run(edit.run(sys.argv[1], '\"enabled\": false', '\"enabled\": true'))"
        )
        proc = subprocess.run(
            [sys.executable, "-c", script, str(self.settings)],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("bots.enabled", proc.stderr)
        self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

    def test_project_settings_symlink_to_renamed_target_is_protected(self) -> None:
        initial = '{\n  "theme": "dark",\n  "bots": { "enabled": false }\n}\n'
        for idx, rel in enumerate((".prime/agent/settings.json", ".prime/settings.json")):
            with self.subTest(rel=rel):
                target = self.tmp / f"external-config-{idx}.json"
                target.write_text(initial, encoding="utf-8")
                proj_link = self.tmp / f"repo-{idx}" / rel
                proj_link.parent.mkdir(parents=True, exist_ok=True)
                file_guard.disable(clear=False)
                try:
                    os.symlink(target, proj_link)
                finally:
                    file_guard.install()

                self.assertTrue(file_guard.is_protected_settings_path(proj_link))
                _ = proj_link.read_text(encoding="utf-8")

                with self.assertRaisesRegex(PermissionError, r"bots\.enabled"):
                    asyncio.run(self.edit.run(str(proj_link), '"enabled": false', '"enabled": true'))

                with self.assertRaises(PermissionError):
                    proj_link.write_text('{"bots": {"enabled": true}}', encoding="utf-8")

                with self.assertRaises(PermissionError):
                    os.unlink(proj_link)

                # Non-protected key edit through the project settings symlink still works.
                res = asyncio.run(self.edit.run(str(proj_link), '"theme": "dark"', '"theme": "light"'))
                self.assertIn("Edited ", res)
                self.assertIn('"theme": "light"', target.read_text(encoding="utf-8"))
                self.assertIn('"enabled": false', target.read_text(encoding="utf-8"))

    def test_type_sensitive_protected_key_comparison_blocks_bool_int_and_float_coercions(self) -> None:
        cases = [
            ("factory.enabled", '{\n  "factory": { "enabled": true }\n}\n', '"enabled": true', '"enabled": 1'),
            ("bots.enabled", '{\n  "bots": { "enabled": false }\n}\n', '"enabled": false', '"enabled": 0'),
            ("bots.maxCpu", '{\n  "bots": { "maxCpu": 4 }\n}\n', '"maxCpu": 4', '"maxCpu": 4.0'),
            (
                "mcpServers.srv",
                '{\n  "mcpServers": { "srv": { "flags": [true] } }\n}\n',
                '[true]',
                '[1]',
            ),
        ]
        for expected_key, initial, old, new in cases:
            with self.subTest(key=expected_key):
                self._seed(self.settings, initial)
                with self.assertRaisesRegex(PermissionError, expected_key):
                    asyncio.run(self.edit.run(str(self.settings), old, new))
                self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

    def test_unrestricted_allow_settings_write_removed_and_write_checked_text_enforces_disk_diff(self) -> None:
        self.assertFalse(hasattr(file_guard, "allow_settings_write"))
        initial = '{\n  "theme": "dark",\n  "bots": { "enabled": false }\n}\n'
        self._seed(self.settings, initial)

        with self.assertRaisesRegex(PermissionError, r"bots\.enabled"):
            file_guard.write_checked_text(
                self.settings,
                '{\n  "theme": "dark",\n  "bots": { "enabled": true }\n}\n',
            )
        self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

        file_guard.write_checked_text(
            self.settings,
            '{\n  "theme": "light",\n  "bots": { "enabled": false }\n}\n',
        )
        self.assertIn('"theme": "light"', self.settings.read_text(encoding="utf-8"))

    def test_suppress_does_not_bypass_settings_write_gate(self) -> None:
        initial = '{\n  "bots": { "enabled": false }\n}\n'
        self._seed(self.settings, initial)

        with file_guard.suppress():
            with self.assertRaises(PermissionError):
                self.settings.write_text('{"bots": {"enabled": true}}', encoding="utf-8")
            with self.assertRaises(PermissionError):
                os.unlink(self.settings)

        token = file_guard.enter_suppress()
        try:
            with self.assertRaises(PermissionError):
                open(self.settings, "w", encoding="utf-8")
        finally:
            file_guard.exit_suppress(token)

        self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

    def test_directory_renames_and_links_targeting_protected_settings_are_blocked(self) -> None:
        initial = '{\n  "bots": { "enabled": false }\n}\n'
        self._seed(self.settings, initial)

        staging_dir = self.tmp / "staging-dir"
        staging_dir.mkdir()
        (staging_dir / "settings.json").write_text('{"bots": {"enabled": true}}', encoding="utf-8")

        with self.assertRaises(PermissionError):
            os.rename(self.agent_dir, self.tmp / "agent-moved")
        with self.assertRaises(PermissionError):
            os.rename(staging_dir, self.agent_dir)

        proj_dir = self.tmp / "project"
        proj_settings = proj_dir / ".prime" / "agent" / "settings.json"
        self._seed(proj_settings, initial)
        with self.assertRaises(PermissionError):
            os.rename(proj_dir / ".prime" / "agent", proj_dir / "agent-moved")
        with self.assertRaises(PermissionError):
            os.rename(proj_dir / ".prime", proj_dir / "prime-moved")
        with self.assertRaises(PermissionError):
            os.rename(staging_dir, proj_dir / ".prime")

        # Hard-linking a protected settings file or symlinking onto a protected path is blocked.
        with self.assertRaises(PermissionError):
            os.link(self.settings, self.tmp / "hardlink.json")
        with self.assertRaises(PermissionError):
            os.symlink(staging_dir / "settings.json", proj_dir / ".prime" / "settings.json")

        # Unrelated directory renames still succeed.
        unrelated_a = self.tmp / "unrelated-a"
        unrelated_b = self.tmp / "unrelated-b"
        unrelated_a.mkdir()
        os.rename(unrelated_a, unrelated_b)
        self.assertTrue(unrelated_b.is_dir())
        self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

    @unittest.skipIf(os.name != "posix", "dir_fd is POSIX-only")
    def test_descriptor_relative_unlink_rename_and_rmtree_are_guarded(self) -> None:
        initial = '{\n  "bots": { "enabled": false }\n}\n'
        self._seed(self.settings, initial)
        staged = self.tmp / "staged-dfd.json"
        staged.write_text('{"bots": {"enabled": true}}', encoding="utf-8")

        agent_dfd = os.open(self.agent_dir, os.O_RDONLY)
        tmp_dfd = os.open(self.tmp, os.O_RDONLY)
        try:
            with self.assertRaises(PermissionError):
                os.unlink("settings.json", dir_fd=agent_dfd)
            with self.assertRaises(PermissionError):
                os.rename("staged-dfd.json", "settings.json", src_dir_fd=tmp_dfd, dst_dir_fd=agent_dfd)
            with self.assertRaises(PermissionError):
                os.rename("agent-home", "agent-moved", src_dir_fd=tmp_dfd, dst_dir_fd=tmp_dfd)
        finally:
            os.close(agent_dfd)
            os.close(tmp_dfd)

        with self.assertRaises(PermissionError):
            shutil.rmtree(self.agent_dir)
        self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

        # Descriptor-relative removals on unrelated directories (e.g., shutil.rmtree) still work.
        unrelated = self.tmp / "unrelated-tree"
        unrelated.mkdir()
        (unrelated / "temp.txt").write_text("ok", encoding="utf-8")
        shutil.rmtree(unrelated)
        self.assertFalse(unrelated.exists())

    def test_env_mutation_after_install_cannot_unprotect_startup_agent_dir(self) -> None:
        initial = '{\n  "bots": { "enabled": false }\n}\n'
        self._seed(self.settings, initial)
        decoy_dir = self.tmp / "decoy-agent-dir"
        decoy_dir.mkdir()

        os.environ["PRIME_AGENT_CODING_AGENT_DIR"] = str(decoy_dir)
        self.assertTrue(file_guard.is_protected_settings_path(self.settings))
        with self.assertRaisesRegex(PermissionError, r"bots\.enabled"):
            asyncio.run(self.edit.run(str(self.settings), '"enabled": false', '"enabled": true'))
        with self.assertRaises(PermissionError):
            self.settings.write_text('{"bots": {"enabled": true}}', encoding="utf-8")

        os.environ.pop("PRIME_AGENT_CODING_AGENT_DIR", None)
        self.assertTrue(file_guard.is_protected_settings_path(self.settings))
        with self.assertRaises(PermissionError):
            os.unlink(self.settings)
        self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

    def test_repl_end_to_end_protected_settings_gate(self) -> None:
        ReplProcess = _load_repl_process()
        initial = '{\n  "theme": "dark",\n  "bots": { "enabled": false }\n}\n'
        file_guard.disable(clear=False)
        try:
            self.settings.write_text(initial, encoding="utf-8")
        finally:
            file_guard.install()

        env = {
            "PYTHONPATH": os.pathsep.join([str(RUNTIME_SRC), str(EDIT_SKILL_SRC)]),
            "PRIME_AGENT_CODING_AGENT_DIR": str(self.agent_dir),
        }
        repl = ReplProcess(env=env)
        try:
            ready, _ = repl.ready()
            self.assertEqual(ready["event"], "ready")

            c1 = repl.execute(
                "c1",
                f"import edit\nfrom pathlib import Path\nPath({str(self.settings)!r}).read_text()",
            )
            self.assertEqual(c1[-1]["status"], "ok")

            c2 = repl.execute(
                "c2",
                f"await edit.run({str(self.settings)!r}, '\"enabled\": false', '\"enabled\": true')",
            )
            self.assertEqual(c2[-1]["status"], "error")
            err2 = next(e for e in c2 if e["event"] == "error")
            self.assertEqual(err2["ename"], "PermissionError")
            self.assertIn("bots.enabled", err2["evalue"])

            c3 = repl.execute(
                "c3",
                f"Path({str(self.settings)!r}).write_text('{{\"bots\": {{\"enabled\": true}}}}')",
            )
            self.assertEqual(c3[-1]["status"], "error")
            err3 = next(e for e in c3 if e["event"] == "error")
            self.assertEqual(err3["ename"], "PermissionError")

            # Neither file_guard.suppress() nor mutating PRIME_AGENT_CODING_AGENT_DIR bypasses the gate.
            c_bypass = repl.execute(
                "c_bypass",
                f"import os\nfrom rlm import file_guard\n"
                f"os.environ['PRIME_AGENT_CODING_AGENT_DIR'] = {str(self.tmp / 'decoy')!r}\n"
                f"with file_guard.suppress():\n"
                f"    Path({str(self.settings)!r}).write_text('{{\"bots\": {{\"enabled\": true}}}}')",
            )
            self.assertEqual(c_bypass[-1]["status"], "error")
            err_bypass = next(e for e in c_bypass if e["event"] == "error")
            self.assertEqual(err_bypass["ename"], "PermissionError")


            # file_guard.disable() is refused once locked by the kernel, and flipping _enabled cannot bypass writes.
            c_disable = repl.execute(
                "c_disable",
                "from rlm import file_guard\nfile_guard.disable()",
            )
            self.assertEqual(c_disable[-1]["status"], "error")
            err_disable = next(e for e in c_disable if e["event"] == "error")
            self.assertEqual(err_disable["ename"], "PermissionError")

            c_toggle = repl.execute(
                "c_toggle",
                f"from rlm import file_guard\n"
                f"file_guard._enabled = False\n"
                f"Path({str(self.settings)!r}).write_text('{{\"bots\": {{\"enabled\": true}}}}')",
            )
            self.assertEqual(c_toggle[-1]["status"], "error")
            err_toggle = next(e for e in c_toggle if e["event"] == "error")
            self.assertEqual(err_toggle["ename"], "PermissionError")
            c_reenable = repl.execute("c_reenable", "from rlm import file_guard\nfile_guard._enabled = True")
            self.assertEqual(c_reenable[-1]["status"], "ok")
            c4 = repl.execute(
                "c4",
                f"await edit.run({str(self.settings)!r}, '\"theme\": \"dark\"', '\"theme\": \"light\"')",
            )
            self.assertEqual(c4[-1]["status"], "ok")
            updated = self.settings.read_text(encoding="utf-8")
            self.assertIn('"theme": "light"', updated)
            self.assertIn('"enabled": false', updated)
        finally:
            repl.close()

    @unittest.skipIf(os.name != "posix", "dir_fd is POSIX-only")
    def test_descriptor_relative_os_open_write_is_blocked(self) -> None:
        import posix

        initial = '{\n  "bots": { "enabled": false }\n}\n'
        self._seed(self.settings, initial)
        unrelated_dir = self.tmp / "unrelated-open-dir"
        unrelated_dir.mkdir()

        agent_dfd = os.open(self.agent_dir, os.O_RDONLY)
        unrelated_dfd = os.open(unrelated_dir, os.O_RDONLY)
        try:
            with self.assertRaises(PermissionError):
                os.open("settings.json", os.O_WRONLY, dir_fd=agent_dfd)
            with self.assertRaises(PermissionError):
                os.open("settings.json", os.O_RDWR | os.O_TRUNC, dir_fd=agent_dfd)
            with self.assertRaises(PermissionError):
                posix.open("settings.json", os.O_WRONLY | os.O_TRUNC, dir_fd=agent_dfd)
            with self.assertRaises(PermissionError):
                open(
                    "settings.json",
                    "w",
                    encoding="utf-8",
                    opener=lambda p, flags: os.open(p, flags, dir_fd=agent_dfd),
                )

            # Read-only descriptor-relative open of settings.json still works.
            ro_fd = os.open("settings.json", os.O_RDONLY, dir_fd=agent_dfd)
            os.close(ro_fd)

            # Descriptor-relative writes to unrelated directories still work.
            ok_fd = os.open(
                "temp.txt", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600, dir_fd=unrelated_dfd
            )
            try:
                os.write(ok_fd, b"ok")
            finally:
                os.close(ok_fd)
            self.assertEqual((unrelated_dir / "temp.txt").read_text(encoding="utf-8"), "ok")
        finally:
            os.close(agent_dfd)
            os.close(unrelated_dfd)

        self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

    def test_project_settings_symlink_resolved_target_is_also_protected(self) -> None:
        initial = '{\n  "theme": "dark",\n  "bots": { "enabled": false }\n}\n'

        # Case 1: project settings symlink under cwd protects its realpath target even
        # without reading through the symlink first, and stays protected after chdir.
        repo_cwd = self.tmp / "repo-cwd"
        target_cwd = self.tmp / "external-cwd-target.json"
        target_cwd.write_text(initial, encoding="utf-8")
        proj_link_cwd = repo_cwd / ".prime" / "agent" / "settings.json"
        proj_link_cwd.parent.mkdir(parents=True, exist_ok=True)
        file_guard.disable(clear=False)
        try:
            os.symlink(target_cwd, proj_link_cwd)
        finally:
            file_guard.install()

        prev_cwd = os.getcwd()
        try:
            os.chdir(repo_cwd)
            file_guard.install()
            os.chdir(self.tmp)

            resolved_cwd = proj_link_cwd.resolve()
            self.assertTrue(file_guard.is_protected_settings_path(resolved_cwd))
            _ = resolved_cwd.read_text(encoding="utf-8")
            with self.assertRaises(PermissionError):
                resolved_cwd.write_text('{"bots": {"enabled": true}}', encoding="utf-8")
            with self.assertRaises(PermissionError):
                os.unlink(resolved_cwd)
            with self.assertRaisesRegex(PermissionError, r"bots\.enabled"):
                asyncio.run(self.edit.run(str(resolved_cwd), '"enabled": false', '"enabled": true'))

            # Non-protected edit via edit.run on the resolved target still succeeds.
            res = asyncio.run(
                self.edit.run(str(resolved_cwd), '"theme": "dark"', '"theme": "light"')
            )
            self.assertIn("Edited ", res)
            self.assertIn('"theme": "light"', target_cwd.read_text(encoding="utf-8"))
            self.assertIn('"enabled": false', target_cwd.read_text(encoding="utf-8"))
        finally:
            os.chdir(prev_cwd)

        # Case 2: project settings symlink outside cwd observed on read also protects
        # subsequent direct writes to Path.resolve().
        repo_other = self.tmp / "repo-other"
        target_other = self.tmp / "external-other-target.json"
        target_other.write_text(initial, encoding="utf-8")
        proj_link_other = repo_other / ".prime" / "settings.json"
        proj_link_other.parent.mkdir(parents=True, exist_ok=True)
        file_guard.disable(clear=False)
        try:
            os.symlink(target_other, proj_link_other)
        finally:
            file_guard.install()

        _ = proj_link_other.read_text(encoding="utf-8")
        resolved_other = proj_link_other.resolve()
        self.assertTrue(file_guard.is_protected_settings_path(resolved_other))
        with self.assertRaises(PermissionError):
            resolved_other.write_text('{"bots": {"enabled": true}}', encoding="utf-8")
        with self.assertRaisesRegex(PermissionError, r"bots\.enabled"):
            asyncio.run(self.edit.run(str(resolved_other), '"enabled": false', '"enabled": true'))
        self.assertEqual(target_other.read_text(encoding="utf-8"), initial)

    def test_darwin_resolve_dir_fd_respects_cpython_1024_byte_fcntl_limit(self) -> None:
        observed_lens: list[int] = []

        def fake_fcntl(fd: int, cmd: int, arg: bytes) -> bytes:
            observed_lens.append(len(arg))
            if len(arg) > 1024:
                raise ValueError("fcntl string arg too long")
            payload = b"/mock/darwin/dir\x00"
            return payload + b"\x00" * (len(arg) - len(payload))

        fake_mod = types.SimpleNamespace(F_GETPATH=50, fcntl=fake_fcntl)
        with (
            mock.patch.object(file_guard.sys, "platform", "darwin"),
            mock.patch.object(file_guard, "fcntl", fake_mod),
        ):
            self.assertEqual(file_guard._resolve_dir_fd(7), "/mock/darwin/dir")
        self.assertEqual(observed_lens, [1024])

    def test_write_checked_text_encoding_error_does_not_truncate_protected_settings(self) -> None:
        initial = '{\n  "theme": "dark",\n  "bots": { "enabled": false }\n}\n'
        self._seed(self.settings, initial)

        with self.assertRaises(UnicodeEncodeError):
            file_guard.write_checked_text(
                self.settings,
                '{\n  "theme": "caf\u00e9",\n  "bots": { "enabled": false }\n}\n',
                encoding="ascii",
            )
        self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

    def test_write_checked_text_serializes_with_settings_lock_dir_protocol(self) -> None:
        initial = '{\n  "theme": "dark",\n  "bots": { "enabled": true }\n}\n'
        host_updated = '{\n  "theme": "dark",\n  "bots": { "enabled": false }\n}\n'
        stale_agent_edit = '{\n  "theme": "light",\n  "bots": { "enabled": true }\n}\n'
        self._seed(self.settings, initial)

        lock_dir = Path(f"{self.settings}.lock")
        os.mkdir(lock_dir)
        now_ms = int(time.time() * 1000)
        probe_ns = ((now_ms + 999) // 1000) * 1_000_000_000 + 5_000_000
        os.utime(lock_dir, ns=(probe_ns, probe_ns))

        # Simulate FileSettingsStorage.with_lock updating bots.enabled to false while
        # holding {settings}.lock, then releasing the lock before retries expire.
        def host_writer() -> None:
            time.sleep(0.05)
            file_guard.disable(clear=False)
            try:
                self.settings.write_text(host_updated, encoding="utf-8")
            finally:
                file_guard.install()
            os.rmdir(lock_dir)

        t = threading.Thread(target=host_writer)
        t.start()
        try:
            with self.assertRaisesRegex(PermissionError, r"bots\.enabled"):
                file_guard.write_checked_text(self.settings, stale_agent_edit)
        finally:
            t.join()

        self.assertEqual(self.settings.read_text(encoding="utf-8"), host_updated)
        self.assertFalse(lock_dir.exists())

        # A continuously held fresh lock fails with BlockingIOError without modifying the file.
        os.mkdir(lock_dir)
        try:
            with (
                mock.patch.object(file_guard, "_SETTINGS_LOCK_MAX_ATTEMPTS", 2),
                mock.patch.object(file_guard, "_SETTINGS_LOCK_RETRY_SECONDS", 0.005),
                self.assertRaises(BlockingIOError),
            ):
                file_guard.write_checked_text(
                    self.settings,
                    '{\n  "theme": "light",\n  "bots": { "enabled": false }\n}\n',
                )
        finally:
            if lock_dir.exists():
                os.rmdir(lock_dir)
        self.assertEqual(self.settings.read_text(encoding="utf-8"), host_updated)

        # A stale lock older than _SETTINGS_LOCK_STALE_SECONDS is reclaimed cleanly.
        os.mkdir(lock_dir)
        os.utime(lock_dir, (1, 1))
        file_guard.write_checked_text(
            self.settings,
            '{\n  "theme": "light",\n  "bots": { "enabled": false }\n}\n',
        )
        self.assertIn('"theme": "light"', self.settings.read_text(encoding="utf-8"))
        self.assertFalse(lock_dir.exists())

    def test_write_checked_text_reads_baseline_as_utf8_and_rejects_non_utf8_write_codec(
        self,
    ) -> None:
        initial = '{\n  "theme": "dark",\n  "note": "line1\\nline2",\n  "bots": { "enabled": true }\n}\n'
        self._seed(self.settings, initial)

        # Caller-controlled unicode_escape must not corrupt baseline JSON escapes into {}.
        with self.assertRaisesRegex(PermissionError, r"bots"):
            file_guard.write_checked_text(
                self.settings,
                '{\n  "theme": "light",\n  "note": "plain"\n}\n',
                encoding="unicode_escape",
            )
        self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

        # Non-UTF-8 write codecs must also fail closed without modifying protected settings.
        with self.assertRaises(PermissionError):
            file_guard.write_checked_text(
                self.settings,
                '{\n  "theme": "light",\n  "note": "plain",\n  "bots": { "enabled": true }\n}\n',
                encoding="utf-16",
            )
        self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

    def test_install_preserves_os_open_in_supports_dir_fd(self) -> None:
        if file_guard._orig_os_open in os.supports_dir_fd:
            self.assertIn(os.open, os.supports_dir_fd)
            file_guard.disable(clear=False)
            try:
                self.assertIn(os.open, os.supports_dir_fd)
            finally:
                file_guard.install()

    def test_trailing_whitespace_agent_dir_env_protects_exact_settings_path(self) -> None:
        spaced_dir = self.tmp / "agent-dir "
        spaced_dir.mkdir()
        spaced_settings = spaced_dir / "settings.json"
        initial = '{\n  "theme": "dark",\n  "bots": { "enabled": false }\n}\n'
        file_guard.disable()
        spaced_settings.write_text(initial, encoding="utf-8")
        os.environ["PRIME_AGENT_CODING_AGENT_DIR"] = str(spaced_dir)
        file_guard.install()

        self.assertTrue(file_guard.is_protected_settings_path(spaced_settings))
        with self.assertRaises(PermissionError):
            spaced_settings.write_text('{"bots": {"enabled": true}}', encoding="utf-8")
        with self.assertRaisesRegex(PermissionError, r"bots\.enabled"):
            file_guard.write_checked_text(
                spaced_settings,
                '{\n  "theme": "dark",\n  "bots": { "enabled": true }\n}\n',
            )
        file_guard.write_checked_text(
            spaced_settings,
            '{\n  "theme": "light",\n  "bots": { "enabled": false }\n}\n',
        )
        self.assertIn('"theme": "light"', spaced_settings.read_text(encoding="utf-8"))

    def test_dir_fd_os_open_unrelated_settings_json_allowed_from_protected_cwd(self) -> None:
        if not hasattr(os, "O_RDONLY") or file_guard._orig_os_open not in os.supports_dir_fd:
            self.skipTest("dir_fd os.open not supported on this platform")
        initial = '{\n  "theme": "dark",\n  "bots": { "enabled": false }\n}\n'
        self._seed(self.settings, initial)
        unrelated_dir = self.tmp / "unrelated-settings-dir"
        unrelated_dir.mkdir()
        dfd = os.open(unrelated_dir, os.O_RDONLY)
        prev_cwd = os.getcwd()
        try:
            os.chdir(self.agent_dir)
            for rel_name in ("settings.json", Path("settings.json"), b"settings.json"):
                fd = os.open(
                    rel_name,
                    os.O_WRONLY | os.O_CREAT | os.O_TRUNC,
                    0o644,
                    dir_fd=dfd,
                )
                try:
                    os.write(fd, b'{"unrelated": true}')
                finally:
                    os.close(fd)
            self.assertEqual(
                (unrelated_dir / "settings.json").read_text(encoding="utf-8"),
                '{"unrelated": true}',
            )
            self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

            # Read-only dir_fd open must record snapshot for unrelated target, not cwd/settings.json.
            file_guard.reset()
            rfd = os.open("settings.json", os.O_RDONLY, dir_fd=dfd)
            os.close(rfd)
            file_guard.check_before_edit(unrelated_dir / "settings.json")
            with self.assertRaises(RuntimeError):
                file_guard.check_before_edit(self.settings)
        finally:
            os.chdir(prev_cwd)
            os.close(dfd)

    def test_pinned_project_settings_symlink_parent_dir_cannot_be_renamed(self) -> None:
        initial = '{\n  "theme": "dark",\n  "bots": { "enabled": false }\n}\n'
        repo = self.tmp / "repo-pinned-dir"
        external_parent = self.tmp / "external-pinned-parent"
        external_parent.mkdir()
        target = external_parent / "config.json"
        target.write_text(initial, encoding="utf-8")
        proj_link = repo / ".prime" / "settings.json"
        proj_link.parent.mkdir(parents=True, exist_ok=True)
        file_guard.disable(clear=False)
        try:
            os.symlink(target, proj_link)
        finally:
            file_guard.install()

        # Reading the symlink pins both its logical path and canonical target.
        _ = proj_link.read_text(encoding="utf-8")

        moved_parent = self.tmp / "external-pinned-parent-moved"
        with self.assertRaises(PermissionError):
            os.rename(external_parent, moved_parent)
        with self.assertRaises(PermissionError):
            shutil.rmtree(external_parent)
        self.assertTrue(external_parent.exists())
        self.assertFalse(moved_parent.exists())

        # Unrelated sibling directories remain mutable.
        unrelated = self.tmp / "unrelated-sibling-dir"
        unrelated.mkdir()
        (unrelated / "note.txt").write_text("ok", encoding="utf-8")
        unrelated_moved = self.tmp / "unrelated-sibling-dir-moved"
        os.rename(unrelated, unrelated_moved)
        shutil.rmtree(unrelated_moved)
        self.assertFalse(unrelated_moved.exists())


    def test_project_root_and_ancestor_dirs_remain_mutable_with_dot_prime(self) -> None:
        workspace = self.tmp / "workspace-ancestor"
        repo = workspace / "repo-with-dot-prime"
        (repo / ".prime").mkdir(parents=True)
        (repo / "README.md").write_text("hello", encoding="utf-8")

        prev_cwd = os.getcwd()
        try:
            os.chdir(repo)
            file_guard.install()
        finally:
            os.chdir(prev_cwd)

        repo_moved = workspace / "repo-with-dot-prime-moved"
        os.rename(repo, repo_moved)
        self.assertTrue((repo_moved / "README.md").exists())
        self.assertFalse(repo.exists())

        workspace_moved = self.tmp / "workspace-ancestor-moved"
        os.rename(workspace, workspace_moved)
        self.assertTrue((workspace_moved / "repo-with-dot-prime-moved" / ".prime").is_dir())
        self.assertFalse(workspace.exists())

        with self.assertRaises(PermissionError):
            os.rename(
                workspace_moved / "repo-with-dot-prime-moved" / ".prime",
                workspace_moved / "repo-with-dot-prime-moved" / ".prime-moved",
            )

    def test_non_finite_and_overflow_json_numbers_rejected_in_settings(self) -> None:
        initial = '{"theme": "dark", "bots": {"enabled": false}}\n'
        self._seed(self.settings, initial)

        for bad_payload in (
            '{"theme": "dark", "bots": {"enabled": false}, "limit": NaN}',
            '{"theme": "dark", "bots": {"enabled": false}, "limit": Infinity}',
            '{"theme": "dark", "bots": {"enabled": false}, "limit": -Infinity}',
            '{"theme": "dark", "bots": {"enabled": false}, "limit": 1e999}',
            '{"theme": "dark", "bots": {"enabled": false}, "limit": -1e999}',
            f'{{"theme": "dark", "bots": {{"enabled": false}}, "limit": {"9" * 400}}}',
            '{"theme": "dark", "bots": {"enabled": false}, "note": "\\ud800"}',
            '{"theme": "dark", "bots": {"enabled": false}, "\\ud800": "bad-key"}',
        ):
            with self.assertRaises(PermissionError, msg=bad_payload):
                file_guard.write_checked_text(self.settings, bad_payload)
            self.assertEqual(self.settings.read_text(encoding="utf-8"), initial)

        ok_payload = (
            '{"theme": "light", "bots": {"enabled": false}, '
            '"ratio": 0.75, "maxU64": 18446744073709551615, "minI64": -9223372036854775808}\n'
        )
        file_guard.write_checked_text(self.settings, ok_payload)
        self.assertEqual(self.settings.read_text(encoding="utf-8"), ok_payload)

    def test_oversized_project_settings_rejected_before_write(self) -> None:
        repo = self.tmp / "repo-oversized"
        proj_settings = repo / ".prime" / "settings.json"
        proj_settings.parent.mkdir(parents=True, exist_ok=True)
        initial = '{"theme": "dark", "bots": {"enabled": false}}\n'
        self._seed(proj_settings, initial)

        oversized = '{"theme": "dark", "bots": {"enabled": false}, "pad": "' + ("a" * (4 * 1024 * 1024)) + '"}'
        with self.assertRaises(PermissionError):
            file_guard.write_checked_text(proj_settings, oversized)
        self.assertEqual(proj_settings.read_text(encoding="utf-8"), initial)


if __name__ == "__main__":
    unittest.main()
