from __future__ import annotations

import dataclasses
import pickle
import unittest
from pathlib import Path

from rlm import RLMChildResult, RLMMessage, RLMSubagent


def _pickle_legacy_state(cls, values):
    value = object.__new__(cls)
    vars(value).update(values)
    return pickle.loads(pickle.dumps(value))


class RlmDataclassMigrationTest(unittest.TestCase):
    def test_subagent_legacy_pickle_migrates_name_and_milliseconds(self):
        restored = _pickle_legacy_state(
            RLMSubagent,
            {
                "rlm_child_id": "sub-a",
                "active_session_id": "active-a",
                "session_id": "session-a",
                "session_name": "worker-a",
                "session_dir": Path("/tmp/sub-a"),
                "status": "done",
                "activity": None,
                "tool_use_count": 3,
                "duration_ms": 40,
                "answer_preview": "answer",
                "replied_since_task": True,
                "progress_note": None,
                "label": "task label",
                "last_activity_at": 1234,
                "activity_stale_ms": 8,
            },
        )

        self.assertEqual(restored.name, "worker-a")
        self.assertEqual(restored.session_name, "worker-a")
        self.assertEqual(restored.status, "completed")
        self.assertEqual(restored.last_activity_at_ms, 1234)
        self.assertEqual(restored.last_activity_at, 1234)
        self.assertEqual(restored.activity_stale_ms, 8)
        self.assertNotIn("session_name", restored.__dict__)
        self.assertNotIn("last_activity_at", restored.__dict__)
        self.assertEqual(dataclasses.asdict(restored)["name"], "worker-a")

    def test_child_result_legacy_pickle_migrates_fields_and_status(self):
        restored = _pickle_legacy_state(
            RLMChildResult,
            {
                "rlm_child_id": "sub-b",
                "session_name": "worker-b",
                "session_dir": None,
                "status": "done",
                "settled": True,
                "answer_preview": None,
                "answer_text": "answer",
                "error": None,
                "duration_ms": 99,
                "tool_uses": 0,
                "input_tokens": None,
                "output_tokens": None,
                "cost_usd": None,
                "board_posts": None,
                "replied_since_task": None,
                "factory_task_busy": False,
            },
        )

        self.assertEqual(restored.name, "worker-b")
        self.assertEqual(restored.session_name, "worker-b")
        self.assertEqual(restored.status, "completed")
        self.assertEqual(restored.tool_use_count, 0)
        self.assertEqual(restored.tool_uses, 0)
        self.assertNotIn("session_name", restored.__dict__)
        self.assertNotIn("tool_uses", restored.__dict__)
        self.assertEqual(dataclasses.asdict(restored)["tool_use_count"], 0)

    def test_child_result_legacy_pickle_normalizes_queued_without_changing_settled(self):
        restored = _pickle_legacy_state(
            RLMChildResult,
            {
                "rlm_child_id": "sub-queued",
                "session_name": None,
                "session_dir": None,
                "status": "queued",
                "settled": True,
                "answer_preview": None,
            },
        )

        self.assertEqual(restored.status, "running")
        self.assertTrue(restored.settled)

    def test_legacy_pickle_missing_optional_telemetry_gets_defaults(self):
        subagent = _pickle_legacy_state(
            RLMSubagent,
            {
                "rlm_child_id": "sub-old",
                "active_session_id": None,
                "session_id": None,
                "session_name": "worker-old",
                "session_dir": Path("/tmp/sub-old"),
                "status": "running",
            },
        )
        result = _pickle_legacy_state(
            RLMChildResult,
            {
                "rlm_child_id": "sub-old-result",
                "session_name": None,
                "session_dir": None,
                "status": "done",
                "settled": True,
                "answer_preview": None,
            },
        )

        self.assertIsNone(subagent.activity)
        self.assertIsNone(subagent.tool_use_count)
        self.assertIsNone(subagent.progress_note)
        self.assertIsNone(subagent.last_activity_at_ms)
        self.assertIsNone(subagent.activity_stale_ms)
        for field in (
            "answer_text",
            "error",
            "duration_ms",
            "tool_use_count",
            "input_tokens",
            "output_tokens",
            "cost_usd",
            "board_posts",
            "replied_since_task",
            "factory_task_busy",
        ):
            self.assertIsNone(getattr(result, field))

    def test_message_legacy_pickle_migrates_timestamp(self):
        restored = _pickle_legacy_state(
            RLMMessage,
            {
                "index": 2,
                "id": "entry-2",
                "role": "assistant",
                "text": "answer",
                "timestamp": 1234,
                "raw": {"role": "assistant"},
            },
        )

        self.assertEqual(restored.timestamp_ms, 1234)
        self.assertEqual(restored.timestamp, 1234)
        self.assertNotIn("timestamp", restored.__dict__)
        self.assertEqual(dataclasses.asdict(restored)["timestamp_ms"], 1234)

    def test_current_pickle_round_trip_and_aliases_are_read_only(self):
        result = RLMChildResult(
            rlm_child_id="sub-current",
            name="worker-current",
            session_dir=None,
            status="running",
            settled=False,
            answer_preview=None,
            tool_use_count=4,
        )
        restored = pickle.loads(pickle.dumps(result))
        self.assertEqual(restored, result)
        with self.assertRaises(dataclasses.FrozenInstanceError):
            restored.session_name = "changed"
        with self.assertRaises(dataclasses.FrozenInstanceError):
            restored.tool_uses = 5


if __name__ == "__main__":
    unittest.main()
