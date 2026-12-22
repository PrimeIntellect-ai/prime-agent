---
name: apply-patch
description: Apply a whole Codex / DeepSeek V4A patch (*** Begin Patch ... *** End Patch) with multi-file Add / Update / Move / Delete support. Use for multi-hunk or multi-file edits with whole-patch preflight validation before anything is written; use edit for quick single-occurrence replacements.
---

# Apply Patch

Apply a complete V4A patch (`*** Begin Patch` ... `*** End Patch`, the
Codex / DeepSeek grammar) after validating the whole patch:

```python
await apply_patch(patch)          # or await apply_patch.run(patch)
```

`patch` is the full patch text. Sections, in any order and mix:

```
*** Begin Patch
*** Add File: path/new.py
+first line
+second line
*** Update File: path/old.py
@@ def enclosing():
 unchanged line
-removed line
+added line
*** Update File: path/move.me
*** Move to: path/moved.py
@@
-old contents
+new contents
*** Delete File: path/gone.py
*** End Patch
```

## Grammar

- `*** Add File:` takes a body of `+` lines (one per file line).
- `*** Update File:` takes an optional `*** Move to: <new path>`
  (hunks apply, the result is written to the new path, the old one is
  removed) and one or more `@@` hunks of ` ` (context), `-` (delete),
  and `+` (add) lines. The first hunk may omit `@@`.
- Text after `@@ ` is a seek hint (usually the enclosing function or
  class line), not a matched line: the hunk's own context/delete lines
  must appear after it. A hunk of only `+` lines appends at the end of
  the file; `*** End of File` at the end of a hunk anchors it to the
  file's last line.
- Empty lines inside a hunk are empty context lines; a trailing empty
  context line stands for the file's final newline.

## Safety

- The entire patch goes through whole-patch preflight validation before
  anything is written. Every hunk must match its file at exactly one
  place. Matching tries four tiers in order: exact, ignoring trailing
  whitespace, ignoring leading/trailing whitespace, then after Unicode
  punctuation/space normalization; the first tier with any match decides,
  and several matches there are rejected as ambiguous. On a preflight error
  nothing is written and the diagnostic names the file, hunk index, and
  failing context lines; a commit-time failure can leave earlier writes in
  place, so inspect repository state after it.
- Add targets must not exist; Update / Delete targets must exist and be
  regular files. Paths may be relative, absolute, or `~`-prefixed, must
  not contain `..`, and may not traverse symlinks that resolve into or
  below the working directory (symlinked prefixes above it, such as macOS
  `/tmp -> /private/tmp`, are fine); missing parent
  directories for `*** Add File:` and `*** Move to:` are created
  automatically on commit (existing destinations are never overwritten).
  A path may be touched by only one section per patch.
- Each file's line endings are preserved exactly (CRLF, LF, or mixed);
  context lines keep their original endings, added lines use the file's
  first ending. Each file write is atomic (temp file in the same directory
  + `os.replace`); the patch as a whole is not.

Returns a compact summary: `Applied patch: N file(s) touched, +A/-D
lines` with one line per added / updated / moved / deleted file.
