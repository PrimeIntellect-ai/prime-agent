from __future__ import annotations

import asyncio
import importlib.util
import os
import sys
import tempfile
import types
import unittest
from pathlib import Path

from rlm import file_guard

APPLY_PATCH_SRC = Path(__file__).parents[2] / "skills/apply-patch/src"
APPLY_PATCH_INIT = APPLY_PATCH_SRC / "apply_patch/__init__.py"


def _load_apply_patch_module():
    spec = importlib.util.spec_from_file_location("apply_patch", APPLY_PATCH_INIT)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


class ApplyPatchTestCase(unittest.TestCase):
    """Shared harness: a temp working directory and a patch runner."""

    def setUp(self) -> None:
        self.apply_patch = _load_apply_patch_module()
        self._tmpdir = tempfile.TemporaryDirectory()
        self._old_cwd = os.getcwd()
        os.chdir(self._tmpdir.name)
        self.addCleanup(os.chdir, self._old_cwd)
        self.addCleanup(self._tmpdir.cleanup)

    def write(self, name: str, content: str | bytes) -> Path:
        target = Path(name)
        if isinstance(content, str):
            target.write_text(content, encoding="utf-8")
        else:
            target.write_bytes(content)
        return target

    def apply(self, patch: str) -> str:
        return asyncio.run(self.apply_patch.run(patch))

    def apply_error(self, patch: str) -> ValueError:
        with self.assertRaises(ValueError) as caught:
            asyncio.run(self.apply_patch.run(patch))
        return caught.exception


class GrammarTest(ApplyPatchTestCase):
    def test_add_file(self) -> None:
        summary = self.apply(
            "*** Begin Patch\n"
            "*** Add File: created.md\n"
            "+# Title\n"
            "+\n"
            "+Body\n"
            "*** End Patch"
        )
        self.assertEqual(Path("created.md").read_text(encoding="utf-8"), "# Title\n\nBody\n")
        self.assertIn("added created.md", summary)
        self.assertIn("(+3)", summary)

    def test_delete_file(self) -> None:
        self.write("gone.txt", "one\ntwo\n")
        summary = self.apply(
            "*** Begin Patch\n*** Delete File: gone.txt\n*** End Patch"
        )
        self.assertFalse(Path("gone.txt").exists())
        self.assertIn("deleted gone.txt", summary)
        self.assertIn("(-2)", summary)

    def test_single_hunk_update(self) -> None:
        self.write("f.txt", "alpha\nbeta\ngamma\n")
        summary = self.apply(
            "*** Begin Patch\n"
            "*** Update File: f.txt\n"
            "@@\n"
            " alpha\n"
            "-beta\n"
            "+BETA\n"
            " gamma\n"
            "*** End Patch"
        )
        self.assertEqual(Path("f.txt").read_text(encoding="utf-8"), "alpha\nBETA\ngamma\n")
        self.assertIn("updated f.txt (+1/-1)", summary)

    def test_multi_hunk_update(self) -> None:
        self.write("multi.txt", "line1\nline2\nline3\nline4\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: multi.txt\n"
            "@@\n-line2\n+changed2\n"
            "@@\n-line4\n+changed4\n"
            "*** End Patch"
        )
        self.assertEqual(
            Path("multi.txt").read_text(encoding="utf-8"),
            "line1\nchanged2\nline3\nchanged4\n",
        )

    def test_update_with_context_hint(self) -> None:
        self.write("a.py", "def foo():\n    return 1\n\ndef bar():\n    return 2\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: a.py\n"
            "@@ def foo():\n"
            "-    return 1\n"
            "+    return 100\n"
            "*** End Patch"
        )
        self.assertEqual(
            Path("a.py").read_text(encoding="utf-8"),
            "def foo():\n    return 100\n\ndef bar():\n    return 2\n",
        )

    def test_context_hint_repeated_as_body_context_still_applies(self) -> None:
        self.write("a.py", "def foo():\n    return 1\n\ndef bar():\n    return 2\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: a.py\n"
            "@@ def foo():\n"
            " def foo():\n"
            "-    return 1\n"
            "+    return 100\n"
            "*** End Patch"
        )
        self.assertEqual(
            Path("a.py").read_text(encoding="utf-8"),
            "def foo():\n    return 100\n\ndef bar():\n    return 2\n",
        )

    def test_first_hunk_without_at_at_marker(self) -> None:
        self.write("f.py", "import foo\nbar\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: f.py\n"
            " import foo\n"
            "+bar2\n"
            "*** End Patch"
        )
        self.assertEqual(Path("f.py").read_text(encoding="utf-8"), "import foo\nbar2\nbar\n")

    def test_move_to(self) -> None:
        os.makedirs("renamed", exist_ok=True)
        self.write("name.txt", "old content\n")
        summary = self.apply(
            "*** Begin Patch\n"
            "*** Update File: name.txt\n"
            "*** Move to: renamed/name.txt\n"
            "@@\n"
            "-old content\n"
            "+new content\n"
            "*** End Patch"
        )
        self.assertEqual(Path("renamed/name.txt").read_text(encoding="utf-8"), "new content\n")
        self.assertFalse(Path("name.txt").exists())
        self.assertIn("moved name.txt -> renamed/name.txt (+1/-1)", summary)

    def test_multi_file_atomic_patch(self) -> None:
        self.write("keep.txt", "stay\n")
        self.write("edit.txt", "a\nb\nc\n")
        self.write("drop.txt", "x\n")
        summary = self.apply(
            "*** Begin Patch\n"
            "*** Add File: new.txt\n"
            "+fresh\n"
            "*** Update File: edit.txt\n"
            "@@\n-b\n+B\n"
            "*** Delete File: drop.txt\n"
            "*** End Patch"
        )
        self.assertEqual(Path("new.txt").read_text(encoding="utf-8"), "fresh\n")
        self.assertEqual(Path("edit.txt").read_text(encoding="utf-8"), "a\nB\nc\n")
        self.assertFalse(Path("drop.txt").exists())
        self.assertEqual(Path("keep.txt").read_text(encoding="utf-8"), "stay\n")
        self.assertIn("3 file(s) touched", summary)
        self.assertIn("+2/-2 lines", summary)

    def test_empty_file_update_by_pure_addition(self) -> None:
        self.write("empty.txt", "")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: empty.txt\n"
            "@@\n"
            "+first\n"
            "+second\n"
            "*** End Patch"
        )
        self.assertEqual(Path("empty.txt").read_text(encoding="utf-8"), "first\nsecond\n")

    def test_pure_addition_hunk_appends_at_end(self) -> None:
        self.write("input.txt", "line1\nline2\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: input.txt\n"
            "@@\n"
            "+added line 1\n"
            "+added line 2\n"
            "*** End Patch"
        )
        self.assertEqual(
            Path("input.txt").read_text(encoding="utf-8"),
            "line1\nline2\nadded line 1\nadded line 2\n",
        )

    def test_end_of_file_anchor(self) -> None:
        self.write("tail.txt", "first\nsecond\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: tail.txt\n"
            "@@\n"
            " first\n"
            "-second\n"
            "+second updated\n"
            "*** End of File\n"
            "*** End Patch"
        )
        self.assertEqual(Path("tail.txt").read_text(encoding="utf-8"), "first\nsecond updated\n")

    def test_end_of_file_anchor_matches_the_last_occurrence(self) -> None:
        self.write("tail.txt", "dup\nmiddle\ndup\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: tail.txt\n"
            "@@\n"
            "-dup\n"
            "+changed\n"
            "*** End of File\n"
            "*** End Patch"
        )
        self.assertEqual(Path("tail.txt").read_text(encoding="utf-8"), "dup\nmiddle\nchanged\n")

    def test_trailing_empty_context_line_stands_for_final_newline(self) -> None:
        self.write("t.txt", "alpha\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: t.txt\n"
            "@@\n"
            " alpha\n"
            "\n"
            "+beta\n"
            "*** End Patch"
        )
        self.assertEqual(Path("t.txt").read_text(encoding="utf-8"), "alpha\n\nbeta\n")

    def test_trailing_empty_context_with_added_blank_line_keeps_the_addition(self) -> None:
        # The dropped trailing-empty context sentinel must not swallow an
        # explicitly added blank line after it.
        self.write("t.txt", "alpha\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: t.txt\n"
            "@@\n"
            " alpha\n"
            "\n"
            "+beta\n"
            "+\n"
            "*** End Patch"
        )
        self.assertEqual(Path("t.txt").read_text(encoding="utf-8"), "alpha\n\nbeta\n\n")

    def test_trailing_empty_context_alone_leaves_the_file_unchanged(self) -> None:
        self.write("t.txt", "alpha\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: t.txt\n"
            "@@\n"
            " alpha\n"
            "\n"
            "*** End Patch"
        )
        self.assertEqual(Path("t.txt").read_text(encoding="utf-8"), "alpha\n")

    def test_unicode_content(self) -> None:
        self.write("u.txt", "line1\nnaïve café\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: u.txt\n"
            "@@\n"
            " line1\n"
            "-naïve café\n"
            "+naïve café ✅\n"
            "*** End Patch"
        )
        self.assertEqual(Path("u.txt").read_text(encoding="utf-8"), "line1\nnaïve café ✅\n")

    def test_unterminated_last_line_gains_a_terminator(self) -> None:
        self.write("nn.txt", b"no newline at end")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: nn.txt\n"
            "@@\n"
            "-no newline at end\n"
            "+first line\n"
            "+second line\n"
            "*** End Patch"
        )
        self.assertEqual(Path("nn.txt").read_bytes(), b"first line\nsecond line\n")

    def test_repeated_context_hint_patches_the_hinted_occurrence(self) -> None:
        # The hint line repeats as the hunk's first context line and the
        # function name appears twice; only the hinted block matches the
        # hunk, so that occurrence is patched.
        self.write("dup.py", "def foo():\n    return 1\n\ndef foo():\n    return 2\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: dup.py\n"
            "@@ def foo():\n"
            " def foo():\n"
            "-    return 1\n"
            "+    return 100\n"
            "*** End Patch"
        )
        self.assertEqual(
            Path("dup.py").read_text(encoding="utf-8"),
            "def foo():\n    return 100\n\ndef foo():\n    return 2\n",
        )

    def test_pure_move_preserves_missing_trailing_newline(self) -> None:
        self.write("src.txt", b"no newline at end")
        summary = self.apply(
            "*** Begin Patch\n"
            "*** Update File: src.txt\n"
            "*** Move to: dst.txt\n"
            "*** End Patch"
        )
        self.assertEqual(Path("dst.txt").read_bytes(), b"no newline at end")
        self.assertFalse(Path("src.txt").exists())
        self.assertIn("moved src.txt -> dst.txt", summary)

    def test_noop_hunk_move_preserves_missing_trailing_newline(self) -> None:
        self.write("src.txt", b"no newline at end")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: src.txt\n"
            "*** Move to: dst.txt\n"
            "@@\n"
            " no newline at end\n"
            "*** End Patch"
        )
        self.assertEqual(Path("dst.txt").read_bytes(), b"no newline at end")
        self.assertFalse(Path("src.txt").exists())

    def test_move_with_content_still_terminates_the_last_line(self) -> None:
        self.write("src.txt", b"no newline at end")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: src.txt\n"
            "*** Move to: dst.txt\n"
            "@@\n"
            "-no newline at end\n"
            "+renamed content\n"
            "*** End Patch"
        )
        self.assertEqual(Path("dst.txt").read_bytes(), b"renamed content\n")


class LineEndingTest(ApplyPatchTestCase):
    def test_crlf_file_keeps_crlf_endings(self) -> None:
        self.write("lines.txt", b"one\r\ntwo\r\nthree\r\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: lines.txt\n"
            "@@\n"
            "-one\n"
            "+ONE\n"
            " two\n"
            "+between\n"
            " three\n"
            "*** End Patch"
        )
        self.assertEqual(
            Path("lines.txt").read_bytes(), b"ONE\r\ntwo\r\nbetween\r\nthree\r\n"
        )

    def test_mixed_endings_are_preserved_line_by_line(self) -> None:
        self.write("lines.txt", b"one\r\ntwo\rthree\nfour\r\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: lines.txt\n"
            "@@\n"
            " one\n"
            " two\n"
            "-three\n"
            "+THREE\n"
            " four\n"
            "*** End Patch"
        )
        self.assertEqual(Path("lines.txt").read_bytes(), b"one\r\ntwo\rTHREE\r\nfour\r\n")

    def test_trailing_whitespace_fallback_applies_only_when_unambiguous(self) -> None:
        # The file's line carries trailing spaces the patch omits.
        self.write("ws.txt", "value: 1  \nplain\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: ws.txt\n"
            "@@\n"
            "-value: 1\n"
            "+value: 2\n"
            "*** End Patch"
        )
        self.assertEqual(Path("ws.txt").read_text(encoding="utf-8"), "value: 2\nplain\n")


class AtomicityTest(ApplyPatchTestCase):
    def test_failed_hunk_two_of_file_two_touches_no_files(self) -> None:
        self.write("f1.txt", "aaa\nbbb\nccc\n")
        self.write("f2.txt", "xxx\nyyy\n")
        before = {
            name: Path(name).read_bytes() for name in ("f1.txt", "f2.txt")
        }
        error = self.apply_error(
            "*** Begin Patch\n"
            "*** Update File: f1.txt\n"
            "@@\n-aaa\n+AAA\n"
            "*** Update File: f2.txt\n"
            "@@\n-xxx\n+XXX\n"
            "@@\n-zzz\n+ZZZ\n"
            "*** End Patch"
        )
        self.assertIn('Update File "f2.txt" hunk 2', str(error))
        self.assertIn("'zzz'", str(error))
        for name, content in before.items():
            self.assertEqual(Path(name).read_bytes(), content, name)
        leftovers = [
            p.name
            for p in Path(".").iterdir()
            if "apply_patch" in p.name or p.name.startswith(".ap-")
        ]
        self.assertEqual(leftovers, [])

    def test_failed_patch_does_not_create_add_targets(self) -> None:
        self.write("f2.txt", "xxx\n")
        self.apply_error(
            "*** Begin Patch\n"
            "*** Add File: brand_new.txt\n"
            "+hello\n"
            "*** Update File: f2.txt\n"
            "@@\n-zzz\n+ZZZ\n"
            "*** End Patch"
        )
        self.assertFalse(Path("brand_new.txt").exists())
        self.assertEqual(Path("f2.txt").read_text(encoding="utf-8"), "xxx\n")

    def test_syntax_error_touches_no_files(self) -> None:
        error = self.apply_error("*** Begin Patch\n*** Update File: f\n@@\n-b\n")
        self.assertIn("*** End Patch", str(error))
        self.assertEqual(list(Path(".").iterdir()), [])


class ErrorDiagnosticsTest(ApplyPatchTestCase):
    def test_missing_begin_marker(self) -> None:
        error = self.apply_error("just some text")
        self.assertIn("must start with", str(error))

    def test_missing_end_marker(self) -> None:
        error = self.apply_error("*** Begin Patch\n*** Add File: f\n+x\n")
        self.assertIn("missing", str(error))

    def test_empty_patch(self) -> None:
        error = self.apply_error("*** Begin Patch\n*** End Patch")
        self.assertIn("no file sections", str(error))

    def test_update_section_without_hunks(self) -> None:
        error = self.apply_error(
            "*** Begin Patch\n*** Update File: f.txt\n*** End Patch"
        )
        self.assertIn("empty", str(error))

    def test_noop_hunk_succeeds_when_context_matches_and_fails_when_missing(self) -> None:
        self.write("f.txt", "a\nb\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: f.txt\n"
            "@@\n"
            " a\n"
            "@@\n"
            "-b\n"
            "+B\n"
            "*** End Patch"
        )
        self.assertEqual(Path("f.txt").read_text(encoding="utf-8"), "a\nB\n")
        error = self.apply_error(
            "*** Begin Patch\n*** Update File: f.txt\n@@\n missing\n*** End Patch"
        )
        self.assertIn("not found", str(error))

    def test_bare_empty_lines_in_hunk_and_add_file_are_tolerated(self) -> None:
        self.write("blank.py", "def f():\n\n    return 1\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: blank.py\n"
            "@@\n"
            " def f():\n"
            "\n"
            "-    return 1\n"
            "+    return 2\n"
            "*** Add File: created.py\n"
            "+a = 1\n"
            "\n"
            "+b = 2\n"
            "*** End Patch"
        )
        self.assertEqual(
            Path("blank.py").read_text(encoding="utf-8"),
            "def f():\n\n    return 2\n",
        )
        self.assertEqual(
            Path("created.py").read_text(encoding="utf-8"),
            "a = 1\n\nb = 2\n",
        )

    def test_fuzzy_strip_and_unicode_normalization_ladder(self) -> None:
        self.write("fuzzy.py", "def greet():\n    return “hello”\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Update File: fuzzy.py\n"
            "@@\n"
            "  def greet():\n"
            '-  return "hello"\n'
            '+    return "world"\n'
            "*** End Patch"
        )
        self.assertEqual(
            Path("fuzzy.py").read_text(encoding="utf-8"),
            'def greet():\n    return "world"\n',
        )

    def test_add_existing_file(self) -> None:
        self.write("exists.txt", "old\n")
        error = self.apply_error(
            "*** Begin Patch\n*** Add File: exists.txt\n+new\n*** End Patch"
        )
        self.assertIn("already exists", str(error))
        self.assertEqual(Path("exists.txt").read_text(encoding="utf-8"), "old\n")

    def test_update_missing_file(self) -> None:
        error = self.apply_error(
            "*** Begin Patch\n*** Update File: nope.txt\n@@\n-a\n+b\n*** End Patch"
        )
        self.assertIn("does not exist", str(error))

    def test_delete_missing_file(self) -> None:
        error = self.apply_error(
            "*** Begin Patch\n*** Delete File: nope.txt\n*** End Patch"
        )
        self.assertIn("does not exist", str(error))

    def test_ambiguous_hunk_names_the_count(self) -> None:
        self.write("dup.txt", "same\nother\nsame\n")
        error = self.apply_error(
            "*** Begin Patch\n*** Update File: dup.txt\n@@\n-same\n+diff\n*** End Patch"
        )
        self.assertIn('Update File "dup.txt" hunk 1: context matches 2 places', str(error))
        self.assertIn("unambiguous", str(error))
        self.assertEqual(Path("dup.txt").read_text(encoding="utf-8"), "same\nother\nsame\n")

    def test_missing_context_lists_failing_lines(self) -> None:
        self.write("f.txt", "aaa\nbbb\n")
        error = self.apply_error(
            "*** Begin Patch\n*** Update File: f.txt\n@@\n-zzz\n+ZZZ\n*** End Patch"
        )
        message = str(error)
        self.assertIn('Update File "f.txt" hunk 1', message)
        self.assertIn("'zzz'", message)
        self.assertIn("Re-read the file", message)

    def test_missing_context_hint(self) -> None:
        self.write("a.py", "def foo():\n    return 1\n")
        error = self.apply_error(
            "*** Begin Patch\n"
            "*** Update File: a.py\n"
            "@@ def missing():\n"
            "-    return 1\n"
            "+    x\n"
            "*** End Patch"
        )
        self.assertIn("context hint 'def missing():' not found", str(error))

    def test_parent_component_refused(self) -> None:
        error = self.apply_error(
            "*** Begin Patch\n*** Add File: ../escape.txt\n+x\n*** End Patch"
        )
        self.assertIn("'..'", str(error))

    def test_symlink_target_refused(self) -> None:
        self.write("real.txt", "content\n")
        os.symlink("real.txt", "link.txt")
        error = self.apply_error(
            "*** Begin Patch\n*** Update File: link.txt\n@@\n-content\n+new\n*** End Patch"
        )
        self.assertIn("symlink", str(error))
        self.assertEqual(Path("real.txt").read_text(encoding="utf-8"), "content\n")

    def test_add_file_and_move_to_create_missing_parent_directories(self) -> None:
        self.write("src.txt", "hello\n")
        self.apply(
            "*** Begin Patch\n"
            "*** Add File: nested/deep/new.txt\n"
            "+created\n"
            "*** Update File: src.txt\n"
            "*** Move to: moved/deep/dst.txt\n"
            "@@\n"
            "-hello\n"
            "+HELLO\n"
            "*** End Patch"
        )
        self.assertEqual(Path("nested/deep/new.txt").read_text(encoding="utf-8"), "created\n")
        self.assertEqual(Path("moved/deep/dst.txt").read_text(encoding="utf-8"), "HELLO\n")
        self.assertFalse(Path("src.txt").exists())

    def test_missing_parent_symlink_escape_refused_without_creating_dirs(self) -> None:
        real_dir = Path("real_dir")
        real_dir.mkdir()
        os.symlink(real_dir, "link_dir")
        error = self.apply_error(
            "*** Begin Patch\n*** Add File: link_dir/sub/f.txt\n+x\n*** End Patch"
        )
        self.assertIn("symlink", str(error))
        self.assertFalse((real_dir / "sub").exists())

    def test_move_destination_must_not_exist(self) -> None:
        self.write("src.txt", "a\n")
        self.write("dst.txt", "b\n")
        error = self.apply_error(
            "*** Begin Patch\n"
            "*** Update File: src.txt\n"
            "*** Move to: dst.txt\n"
            "@@\n-a\n+c\n"
            "*** End Patch"
        )
        self.assertIn("already exists", str(error))
        self.assertEqual(Path("dst.txt").read_text(encoding="utf-8"), "b\n")
        self.assertTrue(Path("src.txt").exists())

    def test_path_touched_by_two_sections_refused(self) -> None:
        self.write("d.txt", "a\nb\n")
        error = self.apply_error(
            "*** Begin Patch\n"
            "*** Update File: d.txt\n@@\n-a\n+x\n"
            "*** Update File: d.txt\n@@\n-b\n+y\n"
            "*** End Patch"
        )
        self.assertIn("twice", str(error))
        self.assertEqual(Path("d.txt").read_text(encoding="utf-8"), "a\nb\n")

    def test_non_utf8_target_refused(self) -> None:
        self.write("bin.dat", b"\xff\xfe\x00bad")
        error = self.apply_error(
            "*** Begin Patch\n*** Update File: bin.dat\n@@\n-bad\n+ok\n*** End Patch"
        )
        self.assertIn("not valid UTF-8", str(error))

    def test_delete_binary_file(self) -> None:
        self.write("bin.dat", b"\xff\xfe\x00bad\r\nmore\n")
        summary = self.apply("*** Begin Patch\n*** Delete File: bin.dat\n*** End Patch")
        self.assertFalse(Path("bin.dat").exists())
        self.assertIn("deleted bin.dat (-2)", summary)

    def test_add_body_requires_plus_lines(self) -> None:
        error = self.apply_error(
            "*** Begin Patch\n*** Add File: f.txt\nplain line\n*** End Patch"
        )
        self.assertIn("must start with '+'", str(error))

    def test_repeated_context_hint_with_two_matching_blocks_is_ambiguous(self) -> None:
        # The @@ hint repeats as the hunk's first context line, and the
        # block appears twice: the patch must fail as ambiguous instead of
        # silently editing the second occurrence.
        content = "def foo():\n    return 1\n\ndef foo():\n    return 1\n"
        self.write("dup.py", content)
        error = self.apply_error(
            "*** Begin Patch\n"
            "*** Update File: dup.py\n"
            "@@ def foo():\n"
            " def foo():\n"
            "-    return 1\n"
            "+    return 100\n"
            "*** End Patch"
        )
        self.assertIn("matches 2 places", str(error))
        self.assertIn("unambiguous", str(error))
        self.assertEqual(Path("dup.py").read_text(encoding="utf-8"), content)

    def test_duplicate_sections_through_path_aliases_refused(self) -> None:
        # "f.txt" and its absolute spelling are the same file, so the
        # duplicate-section check must key on the normalized absolute path.
        self.write("f.txt", "a\n")
        error = self.apply_error(
            "*** Begin Patch\n"
            "*** Update File: f.txt\n"
            "@@\n-a\n+x\n"
            f"*** Update File: {os.path.abspath('f.txt')}\n"
            "@@\n-x\n+y\n"
            "*** End Patch"
        )
        self.assertIn("twice", str(error))
        self.assertEqual(Path("f.txt").read_text(encoding="utf-8"), "a\n")

    def test_duplicate_sections_naming_one_existing_file_refused(self) -> None:
        # Case variants on a case-insensitive filesystem (macOS APFS) name
        # one file under two spellings realpath keeps apart; a hard link
        # reproduces that on any filesystem.
        self.write("F.txt", "a\nb\n")
        os.link("F.txt", "alias.txt")
        error = self.apply_error(
            "*** Begin Patch\n"
            "*** Update File: F.txt\n@@\n-a\n+x\n"
            "*** Update File: alias.txt\n@@\n-b\n+y\n"
            "*** End Patch"
        )
        self.assertIn("twice", str(error))
        self.assertEqual(Path("F.txt").read_text(encoding="utf-8"), "a\nb\n")

    def test_ancestor_and_descendant_targets_refused(self) -> None:
        # Adding both "new" and "new/child" cannot succeed on disk; the
        # conflict must be rejected in preflight, before anything is written.
        self.write("edit.txt", "a\nb\n")
        error = self.apply_error(
            "*** Begin Patch\n"
            "*** Update File: edit.txt\n"
            "@@\n-a\n+A\n"
            "*** Add File: new\n"
            "+x\n"
            "*** Add File: new/child.txt\n"
            "+y\n"
            "*** End Patch"
        )
        self.assertIn("parent directory", str(error))
        self.assertIn('"new"', str(error))
        self.assertIn('"new/child.txt"', str(error))
        self.assertEqual(Path("edit.txt").read_text(encoding="utf-8"), "a\nb\n")
        self.assertFalse(Path("new").exists())
        self.assertFalse(Path("new/child.txt").exists())

    def test_move_destination_ancestor_of_another_target_refused(self) -> None:
        self.write("src.txt", "a\n")
        error = self.apply_error(
            "*** Begin Patch\n"
            "*** Update File: src.txt\n"
            "*** Move to: new\n"
            "@@\n-a\n+b\n"
            "*** Add File: new/child.txt\n"
            "+y\n"
            "*** End Patch"
        )
        self.assertIn("parent directory", str(error))
        self.assertEqual(Path("src.txt").read_text(encoding="utf-8"), "a\n")
        self.assertFalse(Path("new").exists())
        self.assertFalse(Path("new/child.txt").exists())


class SymlinkPolicyTest(ApplyPatchTestCase):
    """Symlinked parents are refused below the cwd but trusted above it."""

    def _make_linked_dir(self, name: str = "link_dir") -> Path:
        real_dir = Path("real_dir")
        real_dir.mkdir()
        os.symlink("real_dir", name)
        return real_dir

    def test_update_through_symlinked_parent_refused(self) -> None:
        real_dir = self._make_linked_dir()
        (real_dir / "f.txt").write_text("content\n", encoding="utf-8")
        error = self.apply_error(
            "*** Begin Patch\n"
            "*** Update File: link_dir/f.txt\n"
            "@@\n-content\n+new\n"
            "*** End Patch"
        )
        self.assertIn("symlink", str(error))
        self.assertEqual((real_dir / "f.txt").read_text(encoding="utf-8"), "content\n")

    def test_delete_through_symlinked_parent_refused(self) -> None:
        real_dir = self._make_linked_dir()
        (real_dir / "f.txt").write_text("content\n", encoding="utf-8")
        error = self.apply_error(
            "*** Begin Patch\n*** Delete File: link_dir/f.txt\n*** End Patch"
        )
        self.assertIn("symlink", str(error))
        self.assertTrue((real_dir / "f.txt").exists())

    def test_move_destination_through_symlinked_parent_refused(self) -> None:
        real_dir = self._make_linked_dir()
        self.write("src.txt", "a\n")
        error = self.apply_error(
            "*** Begin Patch\n"
            "*** Update File: src.txt\n"
            "*** Move to: link_dir/dst.txt\n"
            "@@\n-a\n+b\n"
            "*** End Patch"
        )
        self.assertIn("symlink", str(error))
        self.assertEqual(Path("src.txt").read_text(encoding="utf-8"), "a\n")
        self.assertFalse((real_dir / "dst.txt").exists())

    def test_absolute_alias_into_cwd_still_refuses_symlinked_parents_below_cwd(self) -> None:
        # Entering the workspace through a trusted alias above the cwd must
        # not skip the symlink checks for components below the cwd: the
        # absolute alias spelling must behave like the relative one.
        outer = Path("outer")
        work = outer / "real" / "work"
        work.mkdir(parents=True)
        real_dir = Path(os.path.abspath(str(work / "real_dir")))
        real_dir.mkdir()
        os.symlink("real_dir", work / "link_dir")
        os.symlink("real", outer / "alias")
        alias_work = os.path.abspath(str(outer / "alias" / "work"))
        os.chdir(work)
        self.addCleanup(os.chdir, self._tmpdir.name)
        (real_dir / "f.txt").write_text("content\n", encoding="utf-8")

        error = self.apply_error(
            "*** Begin Patch\n"
            f"*** Update File: {alias_work}/link_dir/f.txt\n"
            "@@\n-content\n+new\n"
            "*** End Patch"
        )
        self.assertIn("symlink", str(error))
        self.assertEqual((real_dir / "f.txt").read_text(encoding="utf-8"), "content\n")

        error = self.apply_error(
            "*** Begin Patch\n"
            f"*** Add File: {alias_work}/link_dir/new.txt\n"
            "+x\n"
            "*** End Patch"
        )
        self.assertIn("symlink", str(error))
        self.assertFalse((real_dir / "new.txt").exists())

    def test_duplicate_sections_through_symlinked_prefix_above_cwd_refused(self) -> None:
        # The real and aliased spellings of one file outside the cwd must
        # collide as duplicate sections, not let an update be undone by a
        # delete through the alias.
        outer = Path("outer")
        work = outer / "real" / "work"
        work.mkdir(parents=True)
        os.symlink("real", outer / "alias")
        data = Path(os.path.abspath(str(outer / "real" / "data")))
        data.mkdir()
        (data / "f.txt").write_text("a\n", encoding="utf-8")
        real_file = os.path.abspath(str(data / "f.txt"))
        alias_file = os.path.abspath(str(outer / "alias" / "data" / "f.txt"))
        os.chdir(work)
        self.addCleanup(os.chdir, self._tmpdir.name)

        error = self.apply_error(
            "*** Begin Patch\n"
            f"*** Update File: {real_file}\n"
            "@@\n-a\n+x\n"
            f"*** Delete File: {alias_file}\n"
            "*** End Patch"
        )
        self.assertIn("twice", str(error))
        self.assertEqual((data / "f.txt").read_text(encoding="utf-8"), "a\n")

    def test_absolute_target_across_symlink_above_cwd_allowed(self) -> None:
        # Mimics macOS /tmp -> /private/tmp: a symlink above the working
        # directory is an OS-level alias, not a traversal to refuse, and the
        # absolute spelling must behave like the relative one.
        outer = Path("outer")
        work = outer / "real" / "work"
        work.mkdir(parents=True)
        os.symlink("real", outer / "alias")
        alias_work = os.path.abspath(str(outer / "alias" / "work"))
        os.chdir(work)
        self.addCleanup(os.chdir, self._tmpdir.name)
        self.assertTrue(Path(alias_work).is_dir())

        summary = self.apply(
            "*** Begin Patch\n"
            f"*** Add File: {alias_work}/abs.txt\n"
            "+content\n"
            "*** End Patch"
        )
        self.assertIn("added", summary)
        self.assertEqual(Path("abs.txt").read_text(encoding="utf-8"), "content\n")

        self.write("rel.txt", "one\n")
        self.apply(
            "*** Begin Patch\n"
            f"*** Update File: {alias_work}/rel.txt\n"
            "@@\n-one\n+ONE\n"
            "*** End Patch"
        )
        self.assertEqual(Path("rel.txt").read_text(encoding="utf-8"), "ONE\n")


class FileModeTest(ApplyPatchTestCase):
    def test_update_preserves_the_existing_file_mode(self) -> None:
        self.write("mode.txt", "a\n")
        os.chmod("mode.txt", 0o755)
        self.apply(
            "*** Begin Patch\n*** Update File: mode.txt\n@@\n-a\n+b\n*** End Patch"
        )
        self.assertEqual(os.stat("mode.txt").st_mode & 0o777, 0o755)

    def test_added_file_gets_the_usual_creation_mode(self) -> None:
        self.apply("*** Begin Patch\n*** Add File: fresh.txt\n+x\n*** End Patch")
        self.assertEqual(os.stat("fresh.txt").st_mode & 0o777, 0o644)

    def test_crlf_authored_patch_applies_to_lf_file(self) -> None:
        self.write("lf.txt", "alpha\nbeta\n")
        patch = (
            "*** Begin Patch\r\n"
            "*** Update File: lf.txt\r\n"
            "@@\r\n"
            "-alpha\r\n"
            "+ALPHA\r\n"
            "*** End Patch"
        )
        self.apply(patch)
        self.assertEqual(Path("lf.txt").read_text(encoding="utf-8"), "ALPHA\nbeta\n")


class LongNameTest(ApplyPatchTestCase):
    # Near NAME_MAX: a temp prefix built from the target name would exceed
    # the 255-byte filename limit.
    NAME = "l" * 240 + ".txt"

    def test_update_of_long_filename_succeeds(self) -> None:
        self.write(self.NAME, "one\n")
        self.apply(
            "*** Begin Patch\n"
            f"*** Update File: {self.NAME}\n"
            "@@\n-one\n+ONE\n"
            "*** End Patch"
        )
        self.assertEqual(Path(self.NAME).read_text(encoding="utf-8"), "ONE\n")

    def test_add_of_long_filename_succeeds(self) -> None:
        self.apply(
            "*** Begin Patch\n"
            f"*** Add File: {self.NAME}\n"
            "+fresh\n"
            "*** End Patch"
        )
        self.assertEqual(Path(self.NAME).read_text(encoding="utf-8"), "fresh\n")


class SummaryTest(ApplyPatchTestCase):
    def test_summary_lists_every_action_with_counts(self) -> None:
        self.write("edit.txt", "a\nb\nc\n")
        self.write("drop.txt", "x\ny\n")
        summary = self.apply(
            "*** Begin Patch\n"
            "*** Add File: new.txt\n"
            "+fresh\n"
            "+lines\n"
            "*** Update File: edit.txt\n"
            "@@\n-b\n+B\n"
            "*** Delete File: drop.txt\n"
            "*** End Patch"
        )
        lines = summary.splitlines()
        self.assertEqual(lines[0], "Applied patch: 3 file(s) touched, +3/-3 lines")
        self.assertEqual(lines[1], "  added new.txt (+2)")
        self.assertEqual(lines[2], "  updated edit.txt (+1/-1)")
        self.assertEqual(lines[3], "  deleted drop.txt (-2)")


class ReadGuardTest(ApplyPatchTestCase):
    def setUp(self) -> None:
        super().setUp()
        file_guard.install()
        file_guard.reset()
        self.addCleanup(lambda: file_guard.disable(clear=True))

    def test_bash_read_unread_in_python_target_is_patched(self) -> None:
        self.write("bash_read.txt", "alpha\nbeta\n")
        summary = self.apply(
            "*** Begin Patch\n*** Update File: bash_read.txt\n@@\n-alpha\n+ALPHA\n*** End Patch"
        )
        self.assertIn("updated bash_read.txt", summary)
        self.assertEqual(Path("bash_read.txt").read_text(encoding="utf-8"), "ALPHA\nbeta\n")

    @unittest.skipUnless(
        hasattr(file_guard, "is_protected_settings_path"),
        "protected settings guard not present in this runtime",
    )
    def test_protected_settings_write_and_delete_remain_enforced(self) -> None:
        settings_dir = Path(".prime")
        settings_dir.mkdir()
        settings_file = settings_dir / "settings.json"
        file_guard.disable()
        try:
            settings_file.write_text('{"allowedModels": ["a"]}\n', encoding="utf-8")
            self.write("sibling.txt", "before\n")
        finally:
            file_guard.install()
        with self.assertRaises(PermissionError):
            self.apply(
                "*** Begin Patch\n"
                "*** Update File: sibling.txt\n"
                "@@\n"
                "-before\n"
                "+after\n"
                "*** Update File: .prime/settings.json\n"
                "@@\n"
                '-{"allowedModels": ["a"]}\n'
                '+{"allowedModels": ["b"]}\n'
                "*** End Patch"
            )
        self.assertEqual(Path("sibling.txt").read_text(encoding="utf-8"), "before\n")
        self.assertEqual(
            settings_file.read_text(encoding="utf-8"), '{"allowedModels": ["a"]}\n'
        )
        with self.assertRaises(PermissionError):
            self.apply(
                "*** Begin Patch\n"
                "*** Delete File: .prime/settings.json\n"
                "*** End Patch"
            )
        self.assertTrue(settings_file.exists())

    def test_add_target_needs_no_prior_read(self) -> None:
        summary = self.apply(
            "*** Begin Patch\n*** Add File: fresh.txt\n+content\n*** End Patch"
        )
        self.assertIn("added fresh.txt", summary)


class ModuleContractTest(unittest.TestCase):
    def test_run_is_the_public_async_entrypoint(self) -> None:
        module = _load_apply_patch_module()
        self.assertTrue(asyncio.iscoroutinefunction(module.run))
        public_functions = sorted(
            name
            for name, value in vars(module).items()
            if not name.startswith("_")
            and isinstance(value, types.FunctionType)
            and getattr(value, "__module__", None) == module.__name__
        )
        self.assertEqual(public_functions, ["run"])
        self.assertIn("patch:", module.run.__doc__ or "")


if __name__ == "__main__":
    unittest.main()
