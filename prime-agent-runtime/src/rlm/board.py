"""The tree-scoped shared swarm board.

Every session of one tree — the root and each descendant, daemon worker or
inline child alike — resolves the same durable board, so siblings and
parent/child workers coordinate without racing: a capped post log with keyed
upserts, atomic cross-process claims with expiring leases, and one vote per
session per proposal with live tallies (voters per proposal and retained
proposals both capped).
"""

from __future__ import annotations

from typing import Any

_READ_LIMIT_MAX = 500
_TTL_S_MAX = 2_592_000.0
_QUORUM_MAX = 1_000_000


def _required_str(value: Any, name: str) -> str:
    if not isinstance(value, str):
        raise TypeError(f"{name} must be a str, got {type(value).__name__}")
    if not value.strip():
        raise ValueError(f"{name} must not be empty")
    return value


def _optional_str(value: Any, name: str) -> str | None:
    if value is None:
        return None
    if not isinstance(value, str):
        raise TypeError(f"{name} must be a str or None, got {type(value).__name__}")
    return value


async def post(
    topic: str,
    message: str,
    *,
    key: str | None = None,
    metadata: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Post to the shared board; every session of the tree reads it.

    A ``key`` matching an existing post in the same ``topic`` updates that
    post in place (a fresh ``seq``, so ``since_seq`` pollers observe the
    revision); otherwise a new post appends. An omitted ``metadata``
    preserves the stored post's metadata on update. Returns the stored post
    (``seq``, ``author``, ``author_session_id``, ``created_at_ms``) and
    whether it updated an existing row.
    """
    topic = _required_str(topic, "topic")
    if not isinstance(message, str) or not message.strip():
        raise ValueError("message must be a non-empty str")
    if key is not None:
        key = _required_str(key, "key")
    if metadata is not None and not isinstance(metadata, dict):
        raise TypeError(f"metadata must be a dict or None, got {type(metadata).__name__}")
    from . import host_request

    payload: dict[str, Any] = {"topic": topic, "message": message, "key": key}
    if metadata is not None:
        payload["metadata"] = metadata
    return await host_request("rlm.board.post", payload)


async def read(
    topic: str | None = None,
    *,
    since_seq: int = 0,
    limit: int = 100,
) -> dict[str, Any]:
    """Read one page of posts in ``seq`` order.

    ``topic`` filters, ``since_seq`` is exclusive, and ``limit`` is bounded
    to ``[1..500]``. Returns ``{"posts": [...], "latest_seq": n}``.
    ``latest_seq`` is the board-wide high-water mark, not the last post of
    this page: when the page is full (``len(posts) == limit``), paginate
    with the last returned post's ``seq`` (``posts[-1]["seq"]``) as the next
    call's ``since_seq`` until the remaining pages are drained, then use
    ``latest_seq`` as the next call's ``since_seq`` to poll for new posts.
    """
    if topic is not None:
        topic = _required_str(topic, "topic")
    if not isinstance(since_seq, int) or isinstance(since_seq, bool) or since_seq < 0:
        raise TypeError("since_seq must be a non-negative int")
    if not isinstance(limit, int) or isinstance(limit, bool) or not 1 <= limit <= _READ_LIMIT_MAX:
        raise ValueError(f"limit must be an int between 1 and {_READ_LIMIT_MAX}")
    from . import host_request

    return await host_request(
        "rlm.board.read",
        {"topic": topic, "since_seq": since_seq, "limit": limit},
    )


async def claim(key: str, *, ttl_s: float = 300.0, note: str = "") -> dict[str, Any]:
    """Atomically claim ``key`` across the whole session tree.

    Acquires when free or expired, renews when this session already owns
    it, and otherwise returns ``{"acquired": false, "claim": ...}`` with the
    current owner's claim. Only the owning session can release it.
    """
    key = _required_str(key, "key")
    if not isinstance(note, str):
        raise TypeError(f"note must be a str, got {type(note).__name__}")
    if (
        isinstance(ttl_s, bool)
        or not isinstance(ttl_s, (int, float))
        or not 0 < ttl_s <= _TTL_S_MAX
    ):
        raise ValueError(f"ttl_s must be a positive number of seconds up to {_TTL_S_MAX}")
    from . import host_request

    return await host_request(
        "rlm.board.claim",
        # A positive TTL below 0.5 ms must still serialize to at least 1 ms:
        # the host rejects a non-positive ttl_ms outright.
        {"key": key, "ttl_ms": max(1, round(ttl_s * 1000)), "note": note},
    )


async def release(key: str) -> dict[str, Any]:
    """Release this session's claim on ``key``; another session's claim is
    never released. Returns ``{"released": bool}``."""
    key = _required_str(key, "key")
    from . import host_request

    return await host_request("rlm.board.release", {"key": key})


async def vote(proposal_id: str, choice: str, *, rationale: str = "") -> dict[str, Any]:
    """Record or update this session's vote on a proposal (one vote per
    session per proposal). The vote store is bounded: one proposal refuses
    new voters past its voter cap, and the board retains a capped number
    of proposals (the least-recently-voted evicted first). Returns the
    stored vote with the live tally."""
    proposal_id = _required_str(proposal_id, "proposal_id")
    choice = _required_str(choice, "choice")
    if not isinstance(rationale, str):
        raise TypeError(f"rationale must be a str, got {type(rationale).__name__}")
    from . import host_request

    return await host_request(
        "rlm.board.vote",
        {"proposal_id": proposal_id, "choice": choice, "rationale": rationale},
    )


async def tally(proposal_id: str, *, quorum: int | None = None) -> dict[str, Any]:
    """Read one proposal's tally: per-choice ``counts``, ``total_voters``,
    ``quorum_met`` (against the optional ``quorum``), the ``leader`` (``None``
    when the top is ``tied``), and every recorded vote."""
    proposal_id = _required_str(proposal_id, "proposal_id")
    if quorum is not None and (
        isinstance(quorum, bool) or not isinstance(quorum, int) or not 1 <= quorum <= _QUORUM_MAX
    ):
        raise ValueError(f"quorum must be an int between 1 and {_QUORUM_MAX}")
    from . import host_request

    return await host_request("rlm.board.tally", {"proposal_id": proposal_id, "quorum": quorum})


class _RLMBoardNamespace:
    """The tree-scoped shared swarm board: posts, claims, and votes."""

    async def post(
        self,
        topic: str,
        message: str,
        *,
        key: str | None = None,
        metadata: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        return await post(topic, message, key=key, metadata=metadata)

    async def read(
        self,
        topic: str | None = None,
        *,
        since_seq: int = 0,
        limit: int = 100,
    ) -> dict[str, Any]:
        return await read(topic, since_seq=since_seq, limit=limit)

    async def claim(self, key: str, *, ttl_s: float = 300.0, note: str = "") -> dict[str, Any]:
        return await claim(key, ttl_s=ttl_s, note=note)

    async def release(self, key: str) -> dict[str, Any]:
        return await release(key)

    async def vote(self, proposal_id: str, choice: str, *, rationale: str = "") -> dict[str, Any]:
        return await vote(proposal_id, choice, rationale=rationale)

    async def tally(self, proposal_id: str, *, quorum: int | None = None) -> dict[str, Any]:
        return await tally(proposal_id, quorum=quorum)


board = _RLMBoardNamespace()
