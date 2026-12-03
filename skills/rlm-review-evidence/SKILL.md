---
name: rlm-review-evidence
description: Opt-in evidence reporting convention for RLM review, audit, and verification workflows when inspecting large files or logs in the Python REPL. Use when reviewing, auditing, or verifying large datasets or logs to separate Python-loaded data, emitted evidence slices, and explicit programmatic scan scope.
---

# RLM Review Evidence Reporting (Opt-In)

When you inspect large files or logs in the Python REPL, keep full data in Python variables and print only bounded output to the model context.

In review and audit workflows, separate three states explicitly:

1. **Loaded into Python:** bytes or rows held in REPL variables. The model does not see them.
2. **Emitted as evidence:** bounded slices printed into tool output that survive output clipping.
3. **Programmatically scanned:** rows checked by an explicit Python predicate or query.

Loading data into Python does not send it to the model. Emitting a slice does not review the unseen rows. A programmatic scan justifies only the exact predicate it ran.

## Opt-in convention

Use this convention only for review, audit, or verification workflows. Omit it from short, non-review turns.

Report four fields in a short evidence header:

- **Source and version:** file name or dataset id plus a commit SHA, revision, or snapshot id. Avoid sensitive host paths or secrets.
- **Total size:** exact row or line count when known, or `unknown` when streaming or truncated.
- **Emitted evidence ranges:** row or line ranges printed to the model context. Count overlapping ranges once per source version. If output was truncated, state the visible range only.
- **Programmatic scan scope:** exact predicate or query, `scanned/total` count, any skipped or failed inputs, and matched items.

Example report block:

```text
run-log.jsonl @ rev-2026-12-01 | 100 source rows | preview: rows 1-20 only (rows 21-100 not shown)
query: flag == true | scanned: 100/100 (0 skipped) | matched: row 73
```

## Boundaries and uncertainty rules

- Never summarize a preview, filtered slice, or truncated output as "all rows reviewed".
- When the total count is unknown, write `total: unknown` instead of an implied denominator.
- Do not claim that earlier emitted evidence remains in model context after compaction or across subagents.
- Do not trace every variable read or dump raw secret values into evidence headers.

## Deterministic example: preview vs. full scan

This standalone Python example runs locally with no LLM calls. It shows why a 20-row preview supports only a 20-row claim, while an explicit full scan supports the predicate across all 100 rows.

```python
from dataclasses import dataclass


@dataclass(frozen=True)
class EvidenceSummary:
    source: str
    total_rows: int | None
    preview_ranges: tuple[tuple[int, int], ...]
    truncated: bool = False

    def format_preview(self) -> str:
        total = f"{self.total_rows} source rows" if self.total_rows is not None else "total: unknown"
        merged = _merge_ranges(self.preview_ranges)
        ranges = ", ".join(f"{lo}-{hi}" for lo, hi in merged) if merged else "none"
        note = " (truncated)" if self.truncated else ""
        return f"{self.source} | {total} | preview: rows {ranges} only{note}"


def _merge_ranges(ranges: tuple[tuple[int, int], ...]) -> list[tuple[int, int]]:
    if not ranges:
        return []
    ordered = sorted(ranges)
    merged = [ordered[0]]
    for lo, hi in ordered[1:]:
        prev_lo, prev_hi = merged[-1]
        if lo <= prev_hi + 1:
            merged[-1] = (prev_lo, max(prev_hi, hi))
        else:
            merged.append((lo, hi))
    return merged


rows = [{"row": i, "flag": i == 73} for i in range(1, 101)]

# Step 1: Preview only rows 1-20 (overlapping slice 10-15 merges cleanly).
preview = rows[:20]
preview_matches = [r["row"] for r in preview if r["flag"]]
summary = EvidenceSummary(
    source="run-log.jsonl @ rev-1",
    total_rows=len(rows),
    preview_ranges=((1, 20), (10, 15)),
)
preview_line = summary.format_preview()
print(preview_line)
print({"preview_matches_in_rows_1_20": preview_matches})
assert preview_matches == []
assert "rows 1-20 only" in preview_line

# Step 2: Explicit programmatic full scan across all 100 rows.
scanned = len(rows)
matched = [r["row"] for r in rows if r["flag"]]
scan_line = f"query: flag == true | scanned: {scanned}/{len(rows)} (0 skipped) | matched: {matched}"
print(scan_line)
assert matched == [73]

# Step 3: Unknown total or truncated output preserves uncertainty.
unknown_summary = EvidenceSummary(
    source="stream.jsonl @ live",
    total_rows=None,
    preview_ranges=((1, 20),),
    truncated=True,
).format_preview()
print(unknown_summary)
assert "total: unknown" in unknown_summary
assert "(truncated)" in unknown_summary
```
