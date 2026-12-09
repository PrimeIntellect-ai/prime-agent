from __future__ import annotations

import asyncio
import importlib
import unittest
from unittest.mock import AsyncMock, patch


rlm_module = importlib.import_module("rlm")
board_module = importlib.import_module("rlm.board")


class RlmBoardValidationTest(unittest.TestCase):
    def test_post_rejects_empty_topic_and_non_dict_metadata(self) -> None:
        with self.assertRaisesRegex(ValueError, "topic must not be empty"):
            asyncio.run(board_module.post("  ", "message"))
        with self.assertRaisesRegex(TypeError, "topic must be a str"):
            asyncio.run(board_module.post(1, "message"))
        with self.assertRaisesRegex(ValueError, "message must be a non-empty str"):
            asyncio.run(board_module.post("ops", " "))
        with self.assertRaisesRegex(TypeError, "metadata must be a dict or None"):
            asyncio.run(board_module.post("ops", "m", metadata=[1]))

    def test_read_rejects_bad_since_seq_and_limit(self) -> None:
        with self.assertRaisesRegex(TypeError, "since_seq must be a non-negative int"):
            asyncio.run(board_module.read(since_seq=-1))
        with self.assertRaisesRegex(TypeError, "since_seq must be a non-negative int"):
            asyncio.run(board_module.read(since_seq=True))
        with self.assertRaisesRegex(ValueError, "limit must be an int between 1 and 500"):
            asyncio.run(board_module.read(limit=0))
        with self.assertRaisesRegex(ValueError, "limit must be an int between 1 and 500"):
            asyncio.run(board_module.read(limit=501))
        with self.assertRaisesRegex(ValueError, "limit must be an int between 1 and 500"):
            asyncio.run(board_module.read(limit="100"))

    def test_claim_release_vote_and_tally_validate_their_arguments(self) -> None:
        with self.assertRaisesRegex(ValueError, "key must not be empty"):
            asyncio.run(board_module.claim(""))
        with self.assertRaisesRegex(ValueError, "ttl_s must be a positive number"):
            asyncio.run(board_module.claim("lane", ttl_s=0))
        with self.assertRaisesRegex(ValueError, "ttl_s must be a positive number"):
            asyncio.run(board_module.claim("lane", ttl_s=True))
        with self.assertRaisesRegex(ValueError, "key must not be empty"):
            asyncio.run(board_module.release(" "))
        with self.assertRaisesRegex(ValueError, "proposal_id must not be empty"):
            asyncio.run(board_module.vote("", "yes"))
        with self.assertRaisesRegex(ValueError, "choice must not be empty"):
            asyncio.run(board_module.vote("p", ""))
        with self.assertRaisesRegex(ValueError, "quorum must be an int"):
            asyncio.run(board_module.tally("p", quorum=0))
        with self.assertRaisesRegex(TypeError, "rationale must be a str"):
            asyncio.run(board_module.vote("p", "yes", rationale=1))

    def test_validation_never_reaches_the_host(self) -> None:
        host_request = AsyncMock()
        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaises(ValueError):
                asyncio.run(board_module.post("", "message"))
        host_request.assert_not_awaited()


class RlmBoardForwardingTest(unittest.TestCase):
    def test_post_forwards_the_payload_and_key(self) -> None:
        host_request = AsyncMock(
            return_value={
                "post": {"seq": 1, "topic": "ops", "message": "hello", "author": "root"},
                "updated": False,
            }
        )
        with patch.object(rlm_module, "host_request", host_request):
            result = asyncio.run(
                board_module.post("ops", "hello", key="status", metadata={"n": 1})
            )
        host_request.assert_awaited_once_with(
            "rlm.board.post",
            {"topic": "ops", "message": "hello", "key": "status", "metadata": {"n": 1}},
        )
        self.assertEqual(result["post"]["seq"], 1)

    def test_post_omits_the_metadata_key_when_none(self) -> None:
        host_request = AsyncMock(
            return_value={"post": {"seq": 1}, "updated": False}
        )
        with patch.object(rlm_module, "host_request", host_request):
            asyncio.run(board_module.post("ops", "hello"))
        # An omitted metadata must preserve the stored row's metadata on a
        # keyed upsert, so the key never rides the payload as null.
        host_request.assert_awaited_once_with(
            "rlm.board.post",
            {"topic": "ops", "message": "hello", "key": None},
        )

    def test_read_forwards_filters_and_defaults(self) -> None:
        host_request = AsyncMock(return_value={"posts": [], "latest_seq": 0})
        with patch.object(rlm_module, "host_request", host_request):
            asyncio.run(board_module.read("ops", since_seq=4, limit=10))
        host_request.assert_awaited_once_with(
            "rlm.board.read",
            {"topic": "ops", "since_seq": 4, "limit": 10},
        )

    def test_claim_converts_ttl_seconds_to_milliseconds(self) -> None:
        host_request = AsyncMock(
            return_value={"acquired": True, "claim": {"key": "lane", "owner": "root"}}
        )
        with patch.object(rlm_module, "host_request", host_request):
            asyncio.run(board_module.claim("lane", ttl_s=1.5, note="working"))
        host_request.assert_awaited_once_with(
            "rlm.board.claim",
            {"key": "lane", "ttl_ms": 1500, "note": "working"},
        )

    def test_claim_never_rounds_a_positive_ttl_down_to_zero(self) -> None:
        host_request = AsyncMock(
            return_value={"acquired": True, "claim": {"key": "lane", "owner": "root"}}
        )
        with patch.object(rlm_module, "host_request", host_request):
            asyncio.run(board_module.claim("lane", ttl_s=0.0004))
        host_request.assert_awaited_once_with(
            "rlm.board.claim",
            {"key": "lane", "ttl_ms": 1, "note": ""},
        )

    def test_release_vote_and_tally_forward(self) -> None:
        host_request = AsyncMock(return_value={"released": True})
        with patch.object(rlm_module, "host_request", host_request):
            asyncio.run(board_module.release("lane"))
        host_request.assert_awaited_once_with("rlm.board.release", {"key": "lane"})

        host_request = AsyncMock(return_value={"vote": {}, "tally": {}})
        with patch.object(rlm_module, "host_request", host_request):
            asyncio.run(board_module.vote("p", "yes", rationale="cheap"))
        host_request.assert_awaited_once_with(
            "rlm.board.vote",
            {"proposal_id": "p", "choice": "yes", "rationale": "cheap"},
        )

        host_request = AsyncMock(return_value={"counts": {}})
        with patch.object(rlm_module, "host_request", host_request):
            asyncio.run(board_module.tally("p", quorum=3))
        host_request.assert_awaited_once_with(
            "rlm.board.tally",
            {"proposal_id": "p", "quorum": 3},
        )

    def test_namespace_methods_forward(self) -> None:
        host_request = AsyncMock(return_value={"posts": [], "latest_seq": 0})
        with patch.object(rlm_module, "host_request", host_request):
            asyncio.run(rlm_module.rlm.board.read("ops"))
        host_request.assert_awaited_once_with(
            "rlm.board.read",
            {"topic": "ops", "since_seq": 0, "limit": 100},
        )


if __name__ == "__main__":
    unittest.main()
