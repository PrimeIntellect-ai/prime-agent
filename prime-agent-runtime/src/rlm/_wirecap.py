"""Shared JSON wire-cap searches."""

import json
from collections.abc import Callable
from typing import Any


def binary_shrink_list(
    max_count: int,
    excess: int,
    removed_bytes: Callable[[int], int],
) -> int:
    """Return the smallest ordered removal count covering ``excess`` bytes.

    The caller guarantees a positive ``max_count`` and a feasible upper bound.
    """
    lo, hi = 1, max_count
    while lo < hi:
        mid = (lo + hi) // 2
        if removed_bytes(mid) >= excess:
            hi = mid
        else:
            lo = mid + 1
    return lo


def binary_trim_tail_text(frame: dict[str, Any], tail: str, *, cap: int) -> str:
    """Trim the oldest text until its JSON-encoded frame fits under ``cap``."""
    size = len(json.dumps(frame))
    if size <= cap or not tail:
        return tail
    overhead = size - len(json.dumps(tail))
    max_encoded_tail = cap - overhead
    if max_encoded_tail < 2:
        return ""
    lo, hi = 0, len(tail)
    while lo < hi:
        mid = (lo + hi + 1) // 2
        if len(json.dumps(tail[-mid:])) <= max_encoded_tail:
            lo = mid
        else:
            hi = mid - 1
    return tail[-lo:] if lo else ""
