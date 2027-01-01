from __future__ import annotations

import asyncio
import importlib
import inspect
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch


rlm_module = importlib.import_module("rlm")


class RlmSubagentRegistryTest(unittest.TestCase):
    def test_lists_parent_scoped_subagents_from_host(self) -> None:
        host_request = AsyncMock(
            return_value={
                "subagents": [
                    {
                        "rlm_child_id": "sub-a1b2c3d4",
                        "active_session_id": "active-child",
                        "session_id": "session-child",
                        "session_name": "subagent-check-api-a1b2c3d4",
                        "session_dir": "/tmp/parent/sub-a1b2c3d4",
                        "status": "completed",
                    }
                ]
            }
        )

        with patch.object(rlm_module, "host_request", host_request):
            subagents = asyncio.run(rlm_module.rlm.list_subagents())

        self.assertEqual(len(subagents), 1)
        self.assertEqual(subagents[0].rlm_child_id, "sub-a1b2c3d4")
        self.assertEqual(subagents[0].active_session_id, "active-child")
        self.assertEqual(subagents[0].session_id, "session-child")
        self.assertEqual(subagents[0].session_name, "subagent-check-api-a1b2c3d4")
        self.assertEqual(subagents[0].session_dir, Path("/tmp/parent/sub-a1b2c3d4"))
        self.assertEqual(subagents[0].status, "completed")
        host_request.assert_awaited_once_with("rlm.list_subagents")


    def test_lists_failed_subagents_from_host(self) -> None:
        host_request = AsyncMock(
            return_value={
                "subagents": [
                    {
                        "rlm_child_id": "sub-failed",
                        "active_session_id": None,
                        "session_id": None,
                        "session_name": "failed-worker",
                        "session_dir": "/tmp/parent/sub-failed",
                        "status": "error",
                    }
                ]
            }
        )

        with patch.object(rlm_module, "host_request", host_request):
            subagents = asyncio.run(rlm_module.rlm.list_subagents())

        self.assertEqual(subagents[0].status, "error")

    def test_forwards_orchestrator_chosen_name_model_and_cwd_to_host(self) -> None:
        host_request = AsyncMock(
            return_value={
                "rlm_child_id": "sub-a1b2c3d4",
                "name": "api-reviewer",
                "session_dir": "/tmp/parent/sub-a1b2c3d4",
                "model": "deepseek/deepseek-v4-flash",
            }
        )

        with patch.object(rlm_module, "host_request", host_request):
            result = asyncio.run(
                rlm_module.rlm.spawn(
                    "check the API",
                    name="api-reviewer",
                    model="deepseek/deepseek-v4-flash",
                    cwd="../api",
                )
            )

        host_request.assert_awaited_once_with(
            "rlm.run",
            {
                "prompt": "check the API",
                "kwargs": {
                    "name": "api-reviewer",
                    "model": "deepseek/deepseek-v4-flash",
                    "cwd": "../api",
                },
            },
        )
        self.assertEqual(result.rlm_child_id, "sub-a1b2c3d4")
        self.assertEqual(result.name, "api-reviewer")
        self.assertEqual(result.model, "deepseek/deepseek-v4-flash")

    def test_forwards_the_decision_kind_to_host(self) -> None:
        host_request = AsyncMock(
            return_value={
                "rlm_child_id": "sub-a1b2c3d4",
                "name": "system-1",
                "session_dir": "/tmp/parent/sub-a1b2c3d4",
                "model": "prime-inference/clef",
            }
        )

        with patch.object(rlm_module, "host_request", host_request):
            asyncio.run(rlm_module.rlm.spawn("decide", name="system-1", kind="decision"))

        host_request.assert_awaited_once_with(
            "rlm.run",
            {
                "prompt": "decide",
                "kwargs": {"name": "system-1", "kind": "decision"},
            },
        )

    def test_requires_an_explicit_child_name(self) -> None:
        host_request = AsyncMock()
        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaisesRegex(TypeError, r"missing 1 required keyword-only argument: 'name'"):
                asyncio.run(rlm_module.rlm.spawn("check the API"))
        host_request.assert_not_awaited()

    def test_rejects_calling_rlm_directly_with_spawn_guidance(self) -> None:
        for target in (rlm_module.rlm, rlm_module):
            with self.assertRaisesRegex(TypeError, r"not callable; spawn a child with: handle = await rlm\.spawn\("):
                target("check the API")
        for target in (rlm_module, rlm_module.rlm):
            with self.assertRaisesRegex(AttributeError, r"rlm\.run was renamed; spawn a child with: handle = await rlm\.spawn\("):
                target.run
            self.assertFalse(hasattr(target, "run"))

    def test_package_module_resolves_namespace_attributes(self) -> None:
        self.assertIs(rlm_module.factory, rlm_module.rlm.factory)
        self.assertTrue(inspect.iscoroutinefunction(rlm_module.factory.run))
        self.assertEqual(rlm_module.factory.help(), importlib.import_module("rlm.factory").FACTORY_HELP)
        session = object()
        with patch.object(type(rlm_module.rlm), "session", session, create=True):
            self.assertIs(rlm_module.session, session)

    def test_finds_authenticated_models_through_host(self) -> None:
        host_request = AsyncMock(
            return_value={
                "models": [
                    {
                        "provider": "anthropic",
                        "id": "claude-opus-4-7",
                        "name": "Claude Opus 4.7",
                        "selector": "anthropic/claude-opus-4-7",
                    }
                ]
            }
        )

        with patch.object(rlm_module, "host_request", host_request):
            models = asyncio.run(rlm_module.rlm.find_models("opus", limit=3))

        self.assertEqual(models[0].provider, "anthropic")
        self.assertEqual(models[0].id, "claude-opus-4-7")
        self.assertEqual(models[0].name, "Claude Opus 4.7")
        self.assertEqual(models[0].selector, "anthropic/claude-opus-4-7")
        host_request.assert_awaited_once_with(
            "rlm.find_models",
            {"query": "opus", "limit": 3},
        )

    def test_rejects_invalid_model_search_input_and_response(self) -> None:
        with self.assertRaisesRegex(TypeError, "query must be str"):
            asyncio.run(rlm_module.find_models(123))
        with self.assertRaisesRegex(TypeError, "limit must be int"):
            asyncio.run(rlm_module.find_models("opus", limit="3"))

        host_request = AsyncMock(return_value={"models": [{"provider": "anthropic"}]})
        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaisesRegex(RuntimeError, "invalid model entry"):
                asyncio.run(rlm_module.find_models("opus"))

    def test_deletes_subagent_by_name_through_host(self) -> None:
        deleted_payload = {
            "rlm_child_id": "sub-a1b2c3d4",
            "active_session_id": "active-child",
            "session_id": "session-child",
            "session_name": "api-reviewer",
            "session_dir": "/tmp/parent/sub-a1b2c3d4",
            "status": "completed",
        }
        host_request = AsyncMock(return_value={"subagent": deleted_payload})

        with patch.object(rlm_module, "host_request", host_request):
            deleted = asyncio.run(rlm_module.rlm.delete_subagent("  api-reviewer  "))

        self.assertEqual(deleted.rlm_child_id, "sub-a1b2c3d4")
        self.assertEqual(deleted.session_name, "api-reviewer")
        host_request.assert_awaited_once_with(
            "rlm.delete_subagent",
            {"target": "api-reviewer"},
        )

    def test_deletes_subagent_object_by_child_id(self) -> None:
        subagent = rlm_module.RLMSubagent(
            rlm_child_id="sub-a1b2c3d4",
            active_session_id=None,
            session_id="session-child",
            name="api-reviewer",
            session_dir=Path("/tmp/parent/sub-a1b2c3d4"),
            status="running",
        )
        host_request = AsyncMock(
            return_value={
                "subagent": {
                    "rlm_child_id": subagent.rlm_child_id,
                    "active_session_id": subagent.active_session_id,
                    "session_id": subagent.session_id,
                    "session_name": subagent.session_name,
                    "session_dir": str(subagent.session_dir),
                    "status": subagent.status,
                }
            }
        )

        with patch.object(rlm_module, "host_request", host_request):
            asyncio.run(rlm_module.delete_subagent(subagent))

        host_request.assert_awaited_once_with(
            "rlm.delete_subagent",
            {"target": "sub-a1b2c3d4"},
        )

    def test_deletes_collected_result_by_child_id(self) -> None:
        result = rlm_module.RLMChildResult(
            rlm_child_id="sub-result",
            name=None,
            session_dir=None,
            status="completed",
            settled=True,
            answer_preview=None,
        )
        host_request = AsyncMock(
            return_value={
                "subagent": {
                    "rlm_child_id": "sub-result",
                    "active_session_id": None,
                    "session_id": None,
                    "session_name": "worker-result",
                    "session_dir": "/tmp/sub-result",
                    "status": "completed",
                }
            }
        )
        with patch.object(rlm_module, "host_request", host_request):
            row = asyncio.run(rlm_module.delete_subagent(result))
        self.assertEqual(row.name, "worker-result")
        host_request.assert_awaited_once_with("rlm.delete_subagent", {"target": "sub-result"})

    def test_deletes_subagent_by_spawn_handle(self) -> None:
        handle = rlm_module.RLMSpawnHandle(
            rlm_child_id="sub-a1b2c3d4",
            name="api-reviewer",
            session_dir=Path("/tmp/parent/sub-a1b2c3d4"),
            model="deepseek/deepseek-v4-flash",
        )
        deleted_payload = {
            "rlm_child_id": handle.rlm_child_id,
            "active_session_id": None,
            "session_id": None,
            "session_name": handle.name,
            "session_dir": str(handle.session_dir),
            "status": "completed",
        }
        host_request = AsyncMock(return_value={"subagent": deleted_payload})

        with patch.object(rlm_module, "host_request", host_request):
            deleted = asyncio.run(rlm_module.rlm.delete_subagent(handle))

        self.assertEqual(deleted.rlm_child_id, handle.rlm_child_id)
        self.assertEqual(deleted.session_name, handle.name)
        host_request.assert_awaited_once_with(
            "rlm.delete_subagent",
            {"target": "sub-a1b2c3d4"},
        )

    def test_rejects_invalid_delete_response_and_target(self) -> None:
        host_request = AsyncMock(return_value={"subagent": {"status": "completed"}})

        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaisesRegex(RuntimeError, "rlm.delete_subagent entry is missing rlm_child_id"):
                asyncio.run(rlm_module.delete_subagent("api-reviewer"))

        with self.assertRaisesRegex(ValueError, "target must not be empty"):
            asyncio.run(rlm_module.delete_subagent("   "))
        with self.assertRaisesRegex(TypeError, "target must be RLMSpawnHandle, RLMSubagent, RLMChildResult, or str"):
            asyncio.run(rlm_module.delete_subagent(123))

    def test_rename_dispatches_self_and_child_selectors(self) -> None:
        handle = rlm_module.RLMSpawnHandle(
            rlm_child_id="sub-a1b2c3d4",
            name="api-reviewer",
            session_dir=Path("/tmp/parent/sub-a1b2c3d4"),
            model="deepseek/deepseek-v4-flash",
        )
        for target, expected_selector in ((None, None), (handle, handle.rlm_child_id), ("  session-child  ", "session-child")):
            host_request = AsyncMock(return_value={"name": "bench-runner"})
            with patch.object(rlm_module, "host_request", host_request):
                self.assertEqual(asyncio.run(rlm_module.rlm.rename("bench-runner", session_id=target)), "bench-runner")
            expected = {"name": "bench-runner"}
            if expected_selector is not None:
                expected["session_id"] = expected_selector
            host_request.assert_awaited_once_with("rlm.rename", expected)

        with self.assertRaisesRegex(TypeError, "session_id must be"):
            asyncio.run(rlm_module.rename("bench-runner", session_id=123))
        with self.assertRaisesRegex(TypeError, "new_name must be str"):
            asyncio.run(rlm_module.rename(5))

    def test_rename_accepts_collected_result(self) -> None:
        result = rlm_module.RLMChildResult(
            rlm_child_id="sub-result",
            name=None,
            session_dir=None,
            status="completed",
            settled=True,
            answer_preview=None,
        )
        host_request = AsyncMock(return_value={"name": "renamed"})
        with patch.object(rlm_module, "host_request", host_request):
            self.assertEqual(asyncio.run(rlm_module.rename("renamed", session_id=result)), "renamed")
        host_request.assert_awaited_once_with(
            "rlm.rename", {"name": "renamed", "session_id": "sub-result"}
        )

    def test_rejects_invalid_registry_payload(self) -> None:
        host_request = AsyncMock(return_value={"subagents": [{"status": "completed"}]})

        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaisesRegex(RuntimeError, "missing rlm_child_id"):
                asyncio.run(rlm_module.list_subagents())

    def test_requires_a_default_session_name(self) -> None:
        host_request = AsyncMock(
            return_value={
                "subagents": [
                    {
                        "rlm_child_id": "sub-a1b2c3d4",
                        "active_session_id": None,
                        "session_id": "session-child",
                        "session_dir": "/tmp/parent/sub-a1b2c3d4",
                        "status": "running",
                    }
                ]
            }
        )

        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaisesRegex(RuntimeError, "missing name"):
                asyncio.run(rlm_module.list_subagents())


class RlmProgressNoteTest(unittest.TestCase):
    def test_progress_note_round_trips_an_accepted_note(self) -> None:
        host_request = AsyncMock(return_value={"accepted": True})

        with patch.object(rlm_module, "host_request", host_request):
            result = asyncio.run(rlm_module.rlm.progress_note("building tests"))

        self.assertTrue(result.accepted)
        self.assertIsNone(result.retry_after_ms)
        host_request.assert_awaited_once_with("rlm.progress.note", {"message": "building tests"})

    def test_progress_note_returns_the_throttle_hint(self) -> None:
        host_request = AsyncMock(return_value={"accepted": False, "retry_after_ms": 7000})

        with patch.object(rlm_module, "host_request", host_request):
            result = asyncio.run(rlm_module.rlm.progress_note("second note"))

        self.assertFalse(result.accepted)
        self.assertEqual(result.retry_after_ms, 7000)

    def test_progress_note_validates_the_message(self) -> None:
        with self.assertRaisesRegex(TypeError, "message must be str"):
            asyncio.run(rlm_module.rlm.progress_note(42))
        with self.assertRaisesRegex(ValueError, "empty"):
            asyncio.run(rlm_module.rlm.progress_note("   "))
        with self.assertRaisesRegex(ValueError, "at most 512"):
            asyncio.run(rlm_module.rlm.progress_note("x" * 513))
        # At the bound the message is accepted.
        host_request = AsyncMock(return_value={"accepted": True})
        with patch.object(rlm_module, "host_request", host_request):
            result = asyncio.run(rlm_module.rlm.progress_note("x" * 512))
        self.assertTrue(result.accepted)

    def test_progress_note_measures_utf16_length_at_the_boundary(self) -> None:
        # 512 astral characters are 1024 UTF-16 code units under the host's
        # message.length measure, so they must fail validation before the call.
        with self.assertRaisesRegex(ValueError, "at most 512"):
            asyncio.run(rlm_module.rlm.progress_note("🎉" * 512))
        # A BMP character plus one astral character crosses the same bound.
        with self.assertRaisesRegex(ValueError, "at most 512"):
            asyncio.run(rlm_module.rlm.progress_note("a" * 511 + "🎉"))

        # 256 astral characters are exactly 512 UTF-16 code units: accepted.
        host_request = AsyncMock(return_value={"accepted": True})
        with patch.object(rlm_module, "host_request", host_request):
            result = asyncio.run(rlm_module.rlm.progress_note("🎉" * 256))

        self.assertTrue(result.accepted)
        host_request.assert_awaited_once_with("rlm.progress.note", {"message": "🎉" * 256})

        # Lone surrogates are valid Python strings that json.dumps escapes and
        # the host accepts, so each must count as one UTF-16 code unit, not raise.
        host_request = AsyncMock(return_value={"accepted": True})
        with patch.object(rlm_module, "host_request", host_request):
            result = asyncio.run(rlm_module.rlm.progress_note("\ud800"))
        self.assertTrue(result.accepted)
        host_request.assert_awaited_once_with("rlm.progress.note", {"message": "\ud800"})
        with self.assertRaisesRegex(ValueError, "at most 512"):
            asyncio.run(rlm_module.rlm.progress_note("\ud800" * 513))

    def test_progress_note_rejects_invalid_payloads(self) -> None:
        host_request = AsyncMock(return_value={"retry_after_ms": 1000})
        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaisesRegex(RuntimeError, "accepted"):
                asyncio.run(rlm_module.rlm.progress_note("note"))

        host_request = AsyncMock(return_value={"accepted": True, "retry_after_ms": "soon"})
        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaisesRegex(RuntimeError, "retry_after_ms"):
                asyncio.run(rlm_module.rlm.progress_note("note"))


class RlmSubagentExtrasTest(unittest.TestCase):
    def test_lists_live_state_extras_from_host(self) -> None:
        host_request = AsyncMock(
            return_value={
                "subagents": [
                    {
                        "rlm_child_id": "sub-a1b2c3d4",
                        "active_session_id": None,
                        "session_id": "session-child",
                        "session_name": "worker-a",
                        "session_dir": "/tmp/parent/sub-a1b2c3d4",
                        "status": "running",
                        "activity": {"kind": "executing", "tool_name": "ipython"},
                        "tool_use_count": 3,
                        "duration_ms": 4321,
                        "answer_preview": "task finished cleanly",
                        "replied_since_task": False,
                        "progress_note": "halfway done",
                        "label": "slow task",
                        "last_activity_at": 1757700000000,
                        "activity_stale_ms": None,
                    }
                ]
            }
        )

        with patch.object(rlm_module, "host_request", host_request):
            subagents = asyncio.run(rlm_module.list_subagents())

        self.assertEqual(len(subagents), 1)
        entry = subagents[0]
        self.assertEqual(entry.activity.kind, "executing")
        self.assertEqual(entry.activity.tool_name, "ipython")
        self.assertEqual(entry.tool_use_count, 3)
        self.assertEqual(entry.duration_ms, 4321)
        self.assertEqual(entry.answer_preview, "task finished cleanly")
        self.assertFalse(entry.replied_since_task)
        self.assertEqual(entry.progress_note, "halfway done")
        self.assertEqual(entry.label, "slow task")
        self.assertEqual(entry.last_activity_at, 1757700000000)
        self.assertIsNone(entry.activity_stale_ms)

    def test_accepts_entries_missing_optional_extras(self) -> None:
        host_request = AsyncMock(
            return_value={
                "subagents": [
                    {
                        "rlm_child_id": "sub-old",
                        "active_session_id": None,
                        "session_id": None,
                        "session_name": "worker-old",
                        "session_dir": "/tmp/parent/sub-old",
                        "status": "completed",
                    }
                ]
            }
        )

        with patch.object(rlm_module, "host_request", host_request):
            subagents = asyncio.run(rlm_module.list_subagents())

        entry = subagents[0]
        self.assertIsNone(entry.activity)
        self.assertIsNone(entry.tool_use_count)
        self.assertIsNone(entry.duration_ms)
        self.assertIsNone(entry.answer_preview)
        self.assertIsNone(entry.replied_since_task)
        self.assertIsNone(entry.progress_note)
        self.assertIsNone(entry.label)
        self.assertIsNone(entry.last_activity_at)
        self.assertIsNone(entry.activity_stale_ms)

    def test_rejects_invalid_extras(self) -> None:
        base_entry = {
            "rlm_child_id": "sub-x",
            "active_session_id": None,
            "session_id": None,
            "session_name": "worker-x",
            "session_dir": "/tmp/parent/sub-x",
            "status": "running",
        }
        for extras, pattern in (
            ({"activity": {"kind": "nonsense"}}, "invalid activity kind"),
            ({"activity": {"kind": "executing", "tool_name": 7}}, "invalid activity tool_name"),
            ({"tool_use_count": "three"}, "invalid tool_use_count"),
            ({"replied_since_task": "no"}, "invalid replied_since_task"),
            ({"progress_note": 42}, "invalid progress_note"),
            ({"last_activity_at": "soon"}, "invalid last_activity_at"),
        ):
            with self.subTest(extras=extras):
                host_request = AsyncMock(return_value={"subagents": [{**base_entry, **extras}]})
                with patch.object(rlm_module, "host_request", host_request):
                    with self.assertRaisesRegex(RuntimeError, pattern):
                        asyncio.run(rlm_module.list_subagents())

    def test_prefers_canonical_name_and_millisecond_fields(self) -> None:
        host_request = AsyncMock(
            return_value={
                "subagents": [
                    {
                        "rlm_child_id": "sub-canonical",
                        "active_session_id": None,
                        "session_id": None,
                        "name": "worker-name",
                        "session_name": "legacy-name",
                        "session_dir": "/tmp/sub-canonical",
                        "status": "running",
                        "label": "task label",
                        "last_activity_at_ms": 0,
                        "last_activity_at": 99,
                        "activity_stale_ms": 12,
                    }
                ]
            }
        )
        with patch.object(rlm_module, "host_request", host_request):
            row = asyncio.run(rlm_module.list_subagents())[0]
        self.assertEqual(row.name, "worker-name")
        self.assertEqual(row.session_name, "worker-name")
        self.assertEqual(row.label, "task label")
        self.assertEqual(row.last_activity_at_ms, 0)
        self.assertEqual(row.last_activity_at, 0)
        self.assertEqual(row.activity_stale_ms, 12)

        for field in ("name", "last_activity_at_ms"):
            payload = {
                "rlm_child_id": "sub-invalid-canonical",
                "active_session_id": None,
                "session_id": None,
                "name": "worker",
                "session_name": "legacy-worker",
                "session_dir": "/tmp/sub-invalid-canonical",
                "status": "running",
                "last_activity_at_ms": 1,
                "last_activity_at": 2,
            }
            payload[field] = "soon" if field == "last_activity_at_ms" else 7
            host_request = AsyncMock(return_value={"subagents": [payload]})
            with patch.object(rlm_module, "host_request", host_request):
                with self.assertRaisesRegex(RuntimeError, "missing name|invalid last_activity_at_ms"):
                    asyncio.run(rlm_module.list_subagents())


if __name__ == "__main__":
    unittest.main()

class RlmCollectTest(unittest.TestCase):
    def test_collect_all_children_returns_typed_results(self) -> None:
        host_request = AsyncMock(
            return_value={
                "results": [
                    {
                        "rlm_child_id": "sub-a1b2c3d4",
                        "session_name": "worker-a",
                        "session_dir": "/tmp/parent/sub-a1b2c3d4",
                        "status": "done",
                        "settled": True,
                        "answer_preview": "task finished cleanly",
                        "error": None,
                        "duration_ms": 4321,
                        "tool_uses": 3,
                        "replied_since_task": False,
                    },
                    {
                        "rlm_child_id": "sub-b2c3d4e5",
                        "session_name": "worker-b",
                        "session_dir": "/tmp/parent/sub-b2c3d4e5",
                        "status": "running",
                        "settled": False,
                        "answer_preview": None,
                        "error": None,
                        "duration_ms": None,
                        "tool_uses": None,
                        "replied_since_task": None,
                    },
                ]
            }
        )

        with patch.object(rlm_module, "host_request", host_request):
            results = asyncio.run(rlm_module.rlm.collect())

        self.assertEqual(len(results), 2)
        done = results[0]
        self.assertEqual(done.rlm_child_id, "sub-a1b2c3d4")
        self.assertEqual(done.session_name, "worker-a")
        self.assertEqual(done.session_dir, Path("/tmp/parent/sub-a1b2c3d4"))
        self.assertEqual(done.status, "completed")
        self.assertTrue(done.settled)
        self.assertEqual(done.answer_preview, "task finished cleanly")
        self.assertIsNone(done.error)
        self.assertEqual(done.duration_ms, 4321)
        self.assertEqual(done.tool_use_count, 3)
        self.assertEqual(done.tool_uses, 3)
        self.assertIsNone(done.input_tokens)
        self.assertIsNone(done.output_tokens)
        self.assertIsNone(done.cost_usd)
        self.assertIsNone(done.board_posts)
        self.assertFalse(done.replied_since_task)
        running = results[1]
        self.assertEqual(running.status, "running")
        self.assertFalse(running.settled)
        self.assertIsNone(running.answer_preview)
        host_request.assert_awaited_once_with("rlm.collect", {"targets": [], "timeout_ms": 0})

    def test_collect_parses_telemetry_fields(self) -> None:
        host_request = AsyncMock(
            return_value={
                "results": [
                    {
                        "rlm_child_id": "sub-tel-1",
                        "session_name": "worker-a",
                        "session_dir": "/tmp/parent/sub-tel-1",
                        "status": "done",
                        "settled": True,
                        "tool_uses": 7,
                        "duration_ms": 91_000,
                        "input_tokens": 12_345,
                        "output_tokens": 678,
                        "cost_usd": 0.42,
                        "board_posts": 3,
                    }
                ]
            }
        )

        with patch.object(rlm_module, "host_request", host_request):
            results = asyncio.run(rlm_module.rlm.collect())

        done = results[0]
        self.assertEqual(done.tool_use_count, 7)
        self.assertEqual(done.tool_uses, 7)
        self.assertEqual(done.duration_ms, 91_000)
        self.assertEqual(done.input_tokens, 12_345)
        self.assertEqual(done.output_tokens, 678)
        self.assertEqual(done.cost_usd, 0.42)
        self.assertEqual(done.board_posts, 3)
        # An integer cost stays a float-shaped value.
        host_request = AsyncMock(
            return_value={
                "results": [
                    {
                        "rlm_child_id": "sub-tel-2",
                        "status": "done",
                        "settled": True,
                        "cost_usd": 1,
                    }
                ]
            }
        )
        with patch.object(rlm_module, "host_request", host_request):
            results = asyncio.run(rlm_module.rlm.collect())
        self.assertEqual(results[0].cost_usd, 1.0)

    def test_collect_prefers_canonical_result_fields(self) -> None:
        host_request = AsyncMock(
            return_value={
                "results": [
                    {
                        "rlm_child_id": "sub-canonical",
                        "name": None,
                        "session_name": "legacy-worker",
                        "status": "completed",
                        "settled": True,
                        "tool_use_count": 0,
                        "tool_uses": 5,
                    }
                ]
            }
        )
        with patch.object(rlm_module, "host_request", host_request):
            row = asyncio.run(rlm_module.collect())[0]
        self.assertIsNone(row.name)
        self.assertIsNone(row.session_name)
        self.assertEqual(row.tool_use_count, 0)
        self.assertEqual(row.tool_uses, 0)

    def test_collect_normalizes_legacy_queued_status_without_changing_settled(self) -> None:
        host_request = AsyncMock(
            return_value={
                "results": [
                    {
                        "rlm_child_id": "sub-queued",
                        "status": "queued",
                        "settled": True,
                    }
                ]
            }
        )
        with patch.object(rlm_module, "host_request", host_request):
            row = asyncio.run(rlm_module.collect())[0]
        self.assertEqual(row.status, "running")
        self.assertTrue(row.settled)

    def test_collect_parses_legacy_payloads_missing_telemetry(self) -> None:
        # This payload has the canonical count key and omits optional telemetry.
        host_request = AsyncMock(
            return_value={
                "results": [
                    {
                        "rlm_child_id": "sub-old-1",
                        "session_name": "worker-old",
                        "session_dir": "/tmp/parent/sub-old-1",
                        "status": "done",
                        "settled": True,
                        "tool_use_count": 2,
                    }
                ]
            }
        )

        with patch.object(rlm_module, "host_request", host_request):
            results = asyncio.run(rlm_module.rlm.collect())

        done = results[0]
        self.assertEqual(done.tool_use_count, 2)
        self.assertEqual(done.tool_uses, 2)
        self.assertIsNone(done.duration_ms)
        self.assertIsNone(done.input_tokens)
        self.assertIsNone(done.output_tokens)
        self.assertIsNone(done.cost_usd)
        self.assertIsNone(done.board_posts)

    def test_collect_rejects_invalid_telemetry(self) -> None:
        for bad in ("soon", True):
            host_request = AsyncMock(
                return_value={
                    "results": [
                        {
                            "rlm_child_id": "sub-bad",
                            "status": "done",
                            "settled": True,
                            "input_tokens": bad,
                        }
                    ]
                }
            )
            with patch.object(rlm_module, "host_request", host_request):
                with self.assertRaisesRegex(RuntimeError, "invalid input_tokens"):
                    asyncio.run(rlm_module.rlm.collect())
        host_request = AsyncMock(
            return_value={
                "results": [
                    {
                        "rlm_child_id": "sub-bad",
                        "status": "done",
                        "settled": True,
                        "cost_usd": "cheap",
                    }
                ]
            }
        )
        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaisesRegex(RuntimeError, "invalid cost_usd"):
                asyncio.run(rlm_module.rlm.collect())

    def test_collect_normalizes_spawn_handles_and_names(self) -> None:
        host_request = AsyncMock(return_value={"results": []})
        handle = rlm_module.RLMSpawnHandle(
            rlm_child_id="sub-h1",
            name="worker-h",
            session_dir=Path("/tmp/parent/sub-h1"),
            model="anthropic/claude-sonnet-4-5",
        )

        with patch.object(rlm_module, "host_request", host_request):
            results = asyncio.run(rlm_module.rlm.collect([handle, "worker-b"], timeout_ms=250))

        self.assertEqual(results, [])
        host_request.assert_awaited_once_with(
            "rlm.collect", {"targets": ["sub-h1", "worker-b"], "timeout_ms": 250}
        )

    def test_collect_accepts_single_spawn_handle_and_subagent_row(self) -> None:
        handle = rlm_module.RLMSpawnHandle(
            rlm_child_id="sub-h1",
            name="worker-h",
            session_dir=Path("/tmp/parent/sub-h1"),
            model="anthropic/claude-sonnet-4-5",
        )
        subagent = rlm_module.RLMSubagent(
            rlm_child_id="sub-r1",
            active_session_id=None,
            session_id="session-child",
            name="worker-r",
            session_dir=Path("/tmp/parent/sub-r1"),
            status="running",
        )

        for target, expected_selector in ((handle, "sub-h1"), (subagent, "sub-r1")):
            host_request = AsyncMock(return_value={"results": []})
            with patch.object(rlm_module, "host_request", host_request):
                results = asyncio.run(rlm_module.rlm.collect(target))

            self.assertEqual(results, [])
            host_request.assert_awaited_once_with(
                "rlm.collect", {"targets": [expected_selector], "timeout_ms": 0}
            )

    def test_collect_accepts_result_row_without_name(self) -> None:
        result = rlm_module.RLMChildResult(
            rlm_child_id="sub-result",
            name=None,
            session_dir=None,
            status="running",
            settled=False,
            answer_preview=None,
        )
        host_request = AsyncMock(return_value={"results": []})
        with patch.object(rlm_module, "host_request", host_request):
            asyncio.run(rlm_module.collect(result))
        host_request.assert_awaited_once_with(
            "rlm.collect", {"targets": ["sub-result"], "timeout_ms": 0}
        )

    def test_collect_validates_arguments(self) -> None:
        with self.assertRaisesRegex(TypeError, "timeout_ms"):
            asyncio.run(rlm_module.rlm.collect(timeout_ms=-1))
        with self.assertRaisesRegex(TypeError, "timeout_ms"):
            asyncio.run(rlm_module.rlm.collect(timeout_ms="soon"))
        with self.assertRaisesRegex(TypeError, "targets must be"):
            asyncio.run(rlm_module.rlm.collect(42))
        with self.assertRaisesRegex(TypeError, "collect target"):
            asyncio.run(rlm_module.rlm.collect(["ok", ""]))

    def test_collect_rejects_invalid_payloads(self) -> None:
        host_request = AsyncMock(return_value={"results": [{"rlm_child_id": "sub-x", "status": "nonsense"}]})

        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaisesRegex(RuntimeError, "invalid status"):
                asyncio.run(rlm_module.rlm.collect())

    def test_collect_forwards_wait_any_only_when_true(self) -> None:
        for wait_any, expected_payload in (
            (False, {"targets": [], "timeout_ms": 500}),
            (True, {"targets": [], "timeout_ms": 500, "wait_any": True}),
        ):
            host_request = AsyncMock(return_value={"results": []})

            with patch.object(rlm_module, "host_request", host_request):
                asyncio.run(rlm_module.rlm.collect(timeout_ms=500, wait_any=wait_any))

            host_request.assert_awaited_once_with("rlm.collect", expected_payload)

    def test_collect_rejects_non_bool_wait_any(self) -> None:
        for bad in ("yes", 1, None):
            with self.assertRaisesRegex(TypeError, "wait_any"):
                asyncio.run(rlm_module.rlm.collect(wait_any=bad))


class RlmSpawnManyTest(unittest.TestCase):
    @staticmethod
    def _handle(payload_kwargs: dict) -> dict:
        name = payload_kwargs["name"]
        return {
            "rlm_child_id": f"sub-{name}",
            "name": name,
            "session_dir": f"/tmp/parent/sub-{name}",
            "model": payload_kwargs.get("model", "mock/mock-1"),
        }

    def test_spawns_every_spec_in_input_order(self) -> None:
        host_request = AsyncMock(
            side_effect=lambda request_type, payload=None: self._handle(payload["kwargs"])
        )

        with patch.object(rlm_module, "host_request", host_request):
            handles = asyncio.run(
                rlm_module.spawn_many(
                    [
                        {"prompt": "task 0", "name": "worker-0"},
                        {"prompt": "task 1", "name": "worker-1", "model": "deepseek/deepseek-v4-flash"},
                        {"prompt": "task 2", "name": "worker-2", "cwd": "../api"},
                    ]
                )
            )

        self.assertEqual([handle.name for handle in handles], ["worker-0", "worker-1", "worker-2"])
        self.assertEqual(handles[1].model, "deepseek/deepseek-v4-flash")
        forwarded = [call.args[1]["kwargs"] for call in host_request.await_args_list]
        self.assertEqual(
            forwarded,
            [
                {"name": "worker-0"},
                {"name": "worker-1", "model": "deepseek/deepseek-v4-flash"},
                {"name": "worker-2", "cwd": "../api"},
            ],
        )

    def test_bounds_in_flight_spawns_to_the_concurrency_limit(self) -> None:
        in_flight = 0
        max_in_flight = 0

        async def host_request(request_type: str, payload: dict | None = None) -> dict:
            nonlocal in_flight, max_in_flight
            assert request_type == "rlm.run"
            in_flight += 1
            max_in_flight = max(max_in_flight, in_flight)
            await asyncio.sleep(0.01)
            in_flight -= 1
            return self._handle(payload["kwargs"])

        specs = [{"prompt": f"task {index}", "name": f"worker-{index}"} for index in range(10)]

        with patch.object(rlm_module, "host_request", host_request):
            handles = asyncio.run(rlm_module.spawn_many(specs, max_concurrency=3))

        self.assertEqual(len(handles), 10)
        self.assertLessEqual(max_in_flight, 3)
        self.assertGreater(max_in_flight, 1)

    def test_validates_specs_before_any_spawn_runs(self) -> None:
        host_request = AsyncMock()
        bad_specs = [
            [],
            "worker-0",
            {"prompt": "task 0", "name": "worker-0"},
            ["worker-0"],
            [{"name": "worker-0"}],
            [{"prompt": "task 0"}],
            [{"prompt": "task 0", "name": ""}],
            [{"prompt": 5, "name": "worker-0"}],
            [{"prompt": "task 0", "name": "worker-0", "unknown": True}],
        ]
        for specs in bad_specs:
            with self.subTest(specs=specs):
                if not isinstance(specs, list) or not specs:
                    with self.assertRaises((TypeError, ValueError)):
                        asyncio.run(rlm_module.spawn_many(specs))
                else:
                    with self.assertRaisesRegex(TypeError, "specs\[0\]"):
                        asyncio.run(rlm_module.spawn_many(specs))
        host_request.assert_not_awaited()

    def test_rejects_invalid_max_concurrency(self) -> None:
        for bad in (0, -1, True, "4", 2.0):
            with self.assertRaisesRegex(TypeError, "max_concurrency"):
                asyncio.run(
                    rlm_module.spawn_many([{"prompt": "task 0", "name": "worker-0"}], max_concurrency=bad)
                )

    def test_propagates_a_failed_spawn(self) -> None:
        async def host_request(request_type: str, payload: dict | None = None) -> dict:
            if payload["kwargs"]["name"] == "worker-1":
                raise RuntimeError("spawn refused")
            return self._handle(payload["kwargs"])

        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaisesRegex(RuntimeError, "spawn refused"):
                asyncio.run(
                    rlm_module.spawn_many(
                        [
                            {"prompt": "task 0", "name": "worker-0"},
                            {"prompt": "task 1", "name": "worker-1"},
                        ]
                    )
                )

    def test_preflights_optional_kwargs_before_any_spawn_runs(self) -> None:
        # With max_concurrency=1 an invalid later spec must fail the whole
        # batch before the earlier child is ever admitted. These are the
        # shape checks only: host policy (thinking levels, name limits,
        # the decision child's model) surfaces from spawn itself.
        bad_specs = [
            [{"prompt": "task 0", "name": "worker-0"}, {"prompt": "task 1", "name": "worker-1", "cwd": 123}],
            [{"prompt": "task 0", "name": "worker-0"}, {"prompt": "task 1", "name": "worker-1", "model": 7}],
            [{"prompt": "task 0", "name": "worker-0"}, {"prompt": "task 1", "name": "worker-1", "thinking": 3}],
            [{"prompt": "task 0", "name": "worker-0"}, {"prompt": "task 1", "name": "worker-1", "kind": ["decision"]}],
            [{"prompt": "task 0", "name": "worker-0"}, {"prompt": "task 1", "name": "   "}],
        ]
        for specs in bad_specs:
            with self.subTest(specs=specs):
                host_request = AsyncMock()
                with patch.object(rlm_module, "host_request", host_request):
                    with self.assertRaisesRegex(TypeError, r"specs\[1\]"):
                        asyncio.run(rlm_module.spawn_many(specs, max_concurrency=1))
                host_request.assert_not_awaited()

    def test_rejects_duplicate_names_before_any_spawn_runs(self) -> None:
        host_request = AsyncMock()
        specs = [
            {"prompt": "task 0", "name": "worker-0"},
            {"prompt": "task 1", "name": "worker-0"},
        ]

        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaisesRegex(ValueError, "duplicates the spawn name"):
                asyncio.run(rlm_module.spawn_many(specs, max_concurrency=1))

        host_request.assert_not_awaited()

    def test_cancels_waiting_spawns_after_a_failure(self) -> None:
        # max_concurrency=1 keeps the order deterministic: worker-0 is
        # admitted, worker-1 fails, and the semaphore-waiting worker-2
        # must never issue another rlm.run request.
        calls: list[str] = []

        async def host_request(request_type: str, payload: dict | None = None) -> dict:
            name = payload["kwargs"]["name"]
            calls.append(name)
            if name == "worker-1":
                raise RuntimeError("spawn refused")
            await asyncio.sleep(0.01)
            return self._handle(payload["kwargs"])

        async def scenario() -> list[str]:
            specs = [{"prompt": f"task {index}", "name": f"worker-{index}"} for index in range(4)]
            with patch.object(rlm_module, "host_request", host_request):
                with self.assertRaisesRegex(RuntimeError, "spawn refused"):
                    await rlm_module.spawn_many(specs, max_concurrency=1)
            # Give any surviving coroutine a chance to (wrongly) admit
            # another child after the failure surfaced.
            await asyncio.sleep(0.05)
            return list(calls)

        observed = asyncio.run(scenario())
        self.assertEqual(observed, ["worker-0", "worker-1"])


class SpawnWorktreeTest(unittest.TestCase):
    def test_spawn_worktree_true_forwards_kwarg_and_parses_handle_path(self) -> None:
        recorded: list[tuple[str, dict | None]] = []

        async def host_request(request_type: str, payload: dict | None = None) -> dict:
            recorded.append((request_type, payload))
            return {
                "rlm_child_id": "sub-wt-1",
                "name": "worker-wt",
                "session_dir": "/tmp/sub-wt-1",
                "model": "p/m",
                "worktree": "/tmp/sub-wt-1/worktree",
            }

        with patch.object(rlm_module, "host_request", host_request):
            handle = asyncio.run(
                rlm_module.spawn("edit code", name="worker-wt", worktree=True)
            )

        self.assertEqual(recorded[0][0], "rlm.run")
        self.assertEqual(recorded[0][1]["kwargs"], {"name": "worker-wt", "worktree": True})
        self.assertEqual(handle.worktree, Path("/tmp/sub-wt-1/worktree"))

    def test_spawn_omits_worktree_when_false_or_omitted(self) -> None:
        recorded: list[dict] = []

        async def host_request(request_type: str, payload: dict | None = None) -> dict:
            recorded.append(payload["kwargs"])
            return {
                "rlm_child_id": "sub-1",
                "name": payload["kwargs"]["name"],
                "session_dir": "/tmp/sub-1",
                "model": "p/m",
            }

        with patch.object(rlm_module, "host_request", host_request):
            h1 = asyncio.run(rlm_module.spawn("task", name="w1"))
            h2 = asyncio.run(rlm_module.spawn("task", name="w2", worktree=False))

        self.assertEqual(recorded, [{"name": "w1"}, {"name": "w2"}])
        self.assertIsNone(h1.worktree)
        self.assertIsNone(h2.worktree)

    def test_spawn_and_spawn_many_reject_non_bool_worktree(self) -> None:
        host_request = AsyncMock()
        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaisesRegex(TypeError, "worktree must be bool"):
                asyncio.run(rlm_module.spawn("task", name="w1", worktree="yes"))  # type: ignore[arg-type]
            with self.assertRaisesRegex(TypeError, r"specs\[0\] worktree must be bool"):
                asyncio.run(
                    rlm_module.spawn_many([{"prompt": "task", "name": "w3", "worktree": 1}])
                )
            with self.assertRaisesRegex(TypeError, r"specs\[1\] worktree must be bool"):
                asyncio.run(
                    rlm_module.spawn_many(
                        [
                            {"prompt": "task 0", "name": "w-ok"},
                            {"prompt": "task 1", "name": "w-none", "worktree": None},
                        ]
                    )
                )
        host_request.assert_not_awaited()

    def test_spawn_many_with_worktree_returns_disjoint_worktrees_in_order(self) -> None:
        async def host_request(request_type: str, payload: dict | None = None) -> dict:
            name = payload["kwargs"]["name"]
            self.assertTrue(payload["kwargs"].get("worktree"))
            return {
                "rlm_child_id": f"id-{name}",
                "name": name,
                "session_dir": f"/tmp/{name}",
                "model": "p/m",
                "worktree": f"/tmp/{name}/worktree",
            }

        specs = [
            {"prompt": "edit a", "name": "w-a", "worktree": True},
            {"prompt": "edit b", "name": "w-b", "worktree": True},
        ]
        with patch.object(rlm_module, "host_request", host_request):
            handles = asyncio.run(rlm_module.spawn_many(specs, max_concurrency=2))

        self.assertEqual([h.name for h in handles], ["w-a", "w-b"])
        self.assertEqual(
            [h.worktree for h in handles],
            [Path("/tmp/w-a/worktree"), Path("/tmp/w-b/worktree")],
        )

    def test_list_subagents_parses_worktree_path(self) -> None:
        async def host_request(request_type: str, payload: dict | None = None) -> dict:
            return {
                "subagents": [
                    {
                        "rlm_child_id": "sub-wt",
                        "active_session_id": "live-1",
                        "session_id": "s-1",
                        "session_name": "wt-child",
                        "session_dir": "/tmp/sub-wt",
                        "status": "completed",
                        "worktree": "/tmp/sub-wt/worktree",
                    }
                ]
            }

        with patch.object(rlm_module, "host_request", host_request):
            entries = asyncio.run(rlm_module.list_subagents())

        self.assertEqual(len(entries), 1)
        self.assertEqual(entries[0].worktree, Path("/tmp/sub-wt/worktree"))
