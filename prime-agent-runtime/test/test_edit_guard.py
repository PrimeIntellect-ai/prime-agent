from __future__ import annotations

import asyncio
import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest
import errno
import stat
from unittest import mock
from pathlib import Path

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
            r"ext_mtime\.txt changed on disk since it was last read; re-read it",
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
            r"ext_size\.txt changed on disk since it was last read; re-read it",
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



class AtomicWriteEditSkillTest(unittest.TestCase):
    def setUp(self) -> None:
        self._dir = tempfile.TemporaryDirectory()
        self.tmp = Path(self._dir.name)
        self.edit_mod = _load_edit_module()
        file_guard.reset()

    def tearDown(self) -> None:
        file_guard.reset()
        self._dir.cleanup()

    def _run_edit(self, path: Path, old: str, new: str) -> str:
        return asyncio.run(self.edit_mod.run(str(path), old, new))

    def test_edit_preserves_mode_bits(self) -> None:
        script = self.tmp / "run.sh"
        script.write_text("#!/bin/sh\necho before\n", encoding="utf-8")
        if os.name != "nt":
            os.chmod(script, 0o755)
            self.assertEqual(stat.S_IMODE(os.stat(script).st_mode), 0o755)

        self._run_edit(script, "before", "after")
        self.assertEqual(script.read_text(encoding="utf-8"), "#!/bin/sh\necho after\n")
        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(os.stat(script).st_mode), 0o755)

    def test_edit_preserves_symlinks_and_updates_target(self) -> None:
        if os.name == "nt":
            self.skipTest("symlink creation requires elevated privileges on Windows")
        real_dir = self.tmp / "real"
        link_dir = self.tmp / "links"
        real_dir.mkdir()
        link_dir.mkdir()
        target = real_dir / "config.txt"
        target.write_text("value=one\n", encoding="utf-8")
        os.chmod(target, 0o740)
        link = link_dir / "config.txt"
        os.symlink(target, link)

        self._run_edit(link, "one", "two")
        self.assertTrue(link.is_symlink(), "edit must not replace symlink with regular file")
        self.assertEqual(link.resolve(), target.resolve())
        self.assertEqual(target.read_text(encoding="utf-8"), "value=two\n")
        self.assertEqual(stat.S_IMODE(os.stat(target).st_mode), 0o740)

    def test_replace_failure_preserves_original_and_cleans_up_temp_files(self) -> None:
        target = self.tmp / "important.txt"
        original = "original intact content\n"
        target.write_text(original, encoding="utf-8")

        def fail_replace(*args: object, **kwargs: object) -> None:
            raise OSError("simulated replace failure")

        with mock.patch.object(self.edit_mod, "_replace_file", side_effect=fail_replace):
            with self.assertRaises(OSError):
                self._run_edit(target, "intact", "corrupted")
        self.assertEqual(target.read_text(encoding="utf-8"), original)
        self.assertEqual([p.name for p in self.tmp.iterdir()], ["important.txt"])

    def test_write_failure_mid_stream_preserves_original_and_cleans_up_temp_files(self) -> None:
        target = self.tmp / "midwrite.txt"
        original = "keep me safe\n"
        target.write_text(original, encoding="utf-8")

        class FailingStream:
            def __init__(self, fd: int) -> None:
                self._fd = fd

            def __enter__(self) -> "FailingStream":
                return self

            def __exit__(self, *args: object) -> None:
                os.close(self._fd)

            def write(self, data: str) -> int:
                raise OSError(errno.ENOSPC, "No space left on device")

        with mock.patch("os.fdopen", side_effect=lambda fd, *a, **kw: FailingStream(fd)):
            with self.assertRaises(OSError):
                self._run_edit(target, "safe", "lost")
        self.assertEqual(target.read_text(encoding="utf-8"), original)
        self.assertEqual([p.name for p in self.tmp.iterdir()], ["midwrite.txt"])

    def test_fsync_failure_preserves_original_and_cleans_up_temp_files(self) -> None:
        target = self.tmp / "fsync-fail.txt"
        original = "durable original\n"
        target.write_text(original, encoding="utf-8")

        with mock.patch("os.fsync", side_effect=OSError(errno.EIO, "I/O error")):
            with self.assertRaises(OSError):
                self._run_edit(target, "original", "lost")
        self.assertEqual(target.read_text(encoding="utf-8"), original)
        self.assertEqual([p.name for p in self.tmp.iterdir()], ["fsync-fail.txt"])

    def test_read_only_target_file_raises_permission_error(self) -> None:
        target = self.tmp / "readonly.txt"
        original = "do not overwrite\n"
        target.write_text(original, encoding="utf-8")
        if os.name != "nt" and getattr(os, "geteuid", lambda: 1)() != 0:
            os.chmod(target, 0o444)
            try:
                with self.assertRaises(PermissionError):
                    self._run_edit(target, "overwrite", "touch")
            finally:
                os.chmod(target, 0o644)
        else:
            with mock.patch("os.access", return_value=False):
                with self.assertRaises(PermissionError):
                    self._run_edit(target, "overwrite", "touch")
        self.assertEqual(target.read_text(encoding="utf-8"), original)
        self.assertEqual([p.name for p in self.tmp.iterdir()], ["readonly.txt"])

    def test_hard_linked_file_preserves_inode_and_updates_both_links(self) -> None:
        first = self.tmp / "first.txt"
        second = self.tmp / "second.txt"
        first.write_text("shared=before\n", encoding="utf-8")
        os.link(first, second)
        before_ino = os.stat(first).st_ino

        self._run_edit(first, "before", "after")
        self.assertEqual(os.stat(first).st_ino, before_ino)
        self.assertEqual(os.stat(second).st_ino, before_ino)
        self.assertEqual(second.read_text(encoding="utf-8"), "shared=after\n")

    def test_extended_acl_file_preserves_inode(self) -> None:
        target = self.tmp / "acl.txt"
        target.write_text("acl=old\n", encoding="utf-8")
        before_ino = os.stat(target).st_ino
        if hasattr(os, "listxattr"):
            with mock.patch("os.listxattr", return_value=["system.posix_acl_access"]):
                self._run_edit(target, "old", "new")
            self.assertEqual(os.stat(target).st_ino, before_ino)
            self.assertEqual(target.read_text(encoding="utf-8"), "acl=new\n")

    def test_writable_file_in_readonly_dir_falls_back_to_in_place_write(self) -> None:
        sub = self.tmp / "ro-dir"
        sub.mkdir()
        target = sub / "editable.txt"
        target.write_text("mode=before\n", encoding="utf-8")
        before_ino = os.stat(target).st_ino
        orig_access = os.access

        def deny_dir_write(path: object, mode: int) -> bool:
            if os.fspath(path) == str(sub) and mode == os.W_OK:
                return False
            return orig_access(path, mode)

        with (
            mock.patch("os.access", side_effect=deny_dir_write),
            mock.patch("tempfile.mkstemp", side_effect=AssertionError("must write in place")),
        ):
            self._run_edit(target, "before", "after")
        self.assertEqual(os.stat(target).st_ino, before_ino)
        self.assertEqual(target.read_text(encoding="utf-8"), "mode=after\n")

    def test_non_acl_xattr_and_foreign_owner_preserve_inode(self) -> None:
        if os.name == "nt":
            self.skipTest("POSIX xattr and uid/gid checks apply on POSIX")
        target = self.tmp / "meta.txt"
        target.write_text("meta=one\n", encoding="utf-8")
        before_ino = os.stat(target).st_ino
        current = "one"
        if hasattr(os, "listxattr"):
            with (
                mock.patch("os.listxattr", return_value=["user.mime_type"]),
                mock.patch("tempfile.mkstemp", side_effect=AssertionError("must write in place")),
            ):
                self._run_edit(target, current, "two")
            current = "two"
            self.assertEqual(os.stat(target).st_ino, before_ino)
            self.assertEqual(target.read_text(encoding="utf-8"), "meta=two\n")

            # A parent directory default ACL must also trigger in-place write.
            def parent_default_acl(path: object) -> list[str]:
                if os.fspath(path) == str(self.tmp):
                    return ["system.posix_acl_default"]
                return []

            with (
                mock.patch("os.listxattr", side_effect=parent_default_acl),
                mock.patch("tempfile.mkstemp", side_effect=AssertionError("must write in place")),
            ):
                self._run_edit(target, current, "two_b")
            current = "two_b"
            self.assertEqual(os.stat(target).st_ino, before_ino)

        with (
            mock.patch("os.geteuid", return_value=os.stat(target).st_uid + 1),
            mock.patch("tempfile.mkstemp", side_effect=AssertionError("must write in place")),
        ):
            self._run_edit(target, current, "three")
        self.assertEqual(os.stat(target).st_ino, before_ino)
        self.assertEqual(target.read_text(encoding="utf-8"), "meta=three\n")

if __name__ == "__main__":
    unittest.main()
