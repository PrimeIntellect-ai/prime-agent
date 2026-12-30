"""Red-first tests for T-0125 (durable mid-run factory resume + admission-time
role/model resolution) and T-0175 (dead-child recovery without UNVERIFIED
re-pause loops).
"""

from __future__ import annotations

import importlib
import json
import os
import unittest
from dataclasses import replace
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any
from unittest.mock import patch

import rlm as rlm_module
from rlm.factory import FACTORY_OUTPUTS_FILE, FactoryExecutor, MachineFile
from test_factory import (
    FACTORY_VALIDATOR,
    DeleteFailsHost,
    FakeHost,
    _ExecutorTestCase,
    async_test,
)

factory_module = importlib.import_module("rlm.factory")
_VALIDATOR_PATCH = patch.object(rlm_module, "host_request_sync", FACTORY_VALIDATOR)


def setUpModule() -> None:
    _VALIDATOR_PATCH.start()


def tearDownModule() -> None:
    _VALIDATOR_PATCH.stop()


class MissingChildHost(FakeHost):
    """FakeHost where named children have completely vanished from the supervisor."""

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        self.missing_children: set[str] = set()

    async def __call__(self, request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
        payload = payload or {}
        if request_type == "rlm.collect":
            for target in payload.get("targets", []):
                if target in self.missing_children:
                    self.calls.append((request_type, payload))
                    raise RuntimeError(
                        f'No direct RLM child matches "{target}" in the current parent session'
                    )
        if request_type == "rlm.delete_subagent":
            target = payload.get("target")
            if target in self.missing_children:
                self.calls.append((request_type, payload))
                raise RuntimeError(
                    f'No direct RLM subagent matches "{target}" in the current parent session'
                )
        return await super().__call__(request_type, payload)


class _DurableResumeBase(_ExecutorTestCase):
    def setUp(self) -> None:
        super().setUp()
        self._session_tmp = TemporaryDirectory()
        self.addCleanup(self._session_tmp.cleanup)
        self.session_root = Path(self._session_tmp.name)
        self.host.session_root = self.session_root / "children"
        self.host.session_root.mkdir(parents=True, exist_ok=True)
        self.artifacts = self.session_root / "artifacts"
        self.artifacts.mkdir(parents=True, exist_ok=True)
        previous_dir = os.environ.get("RLM_SESSION_DIR")
        os.environ["RLM_SESSION_DIR"] = str(self.artifacts)

        def restore_dir() -> None:
            if previous_dir is None:
                os.environ.pop("RLM_SESSION_DIR", None)
            else:
                os.environ["RLM_SESSION_DIR"] = previous_dir

        self.addCleanup(restore_dir)

    async def settle(self, started: dict[str, Any], *, executor: FactoryExecutor | None = None) -> dict[str, Any]:
        ex = executor or self.executor
        run = ex._runs[started["run_id"]]
        if run.task is not None:
            await run.task
        return await ex.status(started["run_id"])

    def node_status(self, status: dict[str, Any], node_id: str) -> dict[str, Any]:
        for node in status["nodes"]:
            if node["id"] == node_id:
                return node
        raise AssertionError(f"missing node {node_id!r} in {status}")


class RunLifecycleEnumTest(unittest.TestCase):
    def test_run_state_enum_and_exhaustive_transition_table(self) -> None:
        RunState = factory_module.RunState
        transitions = factory_module.RUN_STATE_TRANSITIONS

        expected = {"running", "stopping", "paused", "done", "failed", "stopped"}
        self.assertEqual({state.value for state in RunState}, expected)
        self.assertEqual(set(transitions.keys()), set(RunState))
        # Wire compatibility: StrEnum equals plain string literals.
        self.assertEqual(RunState.RUNNING, "running")
        self.assertEqual(RunState.STOPPED, "stopped")
        self.assertIn(RunState.RUNNING, transitions[RunState.STOPPED])
        self.assertIn(RunState.RUNNING, transitions[RunState.PAUSED])
        self.assertNotIn(RunState.RUNNING, transitions[RunState.DONE])
        self.assertNotIn(RunState.RUNNING, transitions[RunState.FAILED])

        # Exhaustive transition guard rejects invalid transitions.
        run = factory_module.FactoryRun(run_id="r1", spec_id="s1", name=None, state=RunState.DONE)
        with self.assertRaises(ValueError):
            factory_module._transition_run_state(run, RunState.RUNNING)


class StoppedRunMidRunResumeTest(_DurableResumeBase):
    PLAN_EMIT = {"outputs": [{"name": "plan", "type": "text"}], "records": {}}
    IMPL_EMIT = {"outputs": [{"name": "patch", "type": "text"}], "records": {}}

    def _store_three_step_machine(self, spec_id: str = "pipeline") -> None:
        self.store_machine(
            {
                "run": {"budget_ms": 60_000, "max_parallel": 2},
                "states": [
                    {
                        "id": "plan",
                        "entry": True,
                        "max_entries": 1,
                        "subagent": "worker",
                        "outputs": [{"name": "plan", "type": "text"}],
                        "emit": self.PLAN_EMIT,
                    },
                    {
                        "id": "implement",
                        "max_entries": 1,
                        "subagent": "worker",
                        "inputs": [{"name": "plan", "type": "text", "from": "plan.plan"}],
                        "outputs": [{"name": "patch", "type": "text"}],
                        "emit": self.IMPL_EMIT,
                    },
                    {
                        "id": "review",
                        "max_entries": 1,
                        "subagent": "worker",
                        "inputs": [{"name": "patch", "type": "text", "from": "implement.patch"}],
                    },
                ],
                "transitions": [
                    {"from": "plan", "to": "implement"},
                    {"from": "implement", "to": "review"},
                ],
            },
            spec_id=spec_id,
        )

    @async_test
    async def test_resume_stopped_run_keeps_completed_states_and_accepted_outputs(self) -> None:
        self._store_three_step_machine()
        self.host.emitted["plan"] = {"plan": "accepted-plan-v1"}
        self.host.outcomes["implement"] = {"status": "running"}

        started = await self.start("pipeline")
        run_id = started["run_id"]
        await self.wait_until(lambda: len(self.host.spawn_calls("implement")) == 1)

        stopped = await rlm_module.rlm.factory.stop(run_id)
        self.assertEqual(stopped["state"], "stopped")
        self.assertEqual(self.host.deleted_targets(), ["child-2"])

        # Now let implement complete and resume the stopped run.
        self.host.outcomes["implement"] = {"status": "done", "answer": "impl ok"}
        self.host.emitted["implement"] = {"patch": "diff-v1"}
        resumed = await rlm_module.rlm.factory.resume(run_id)
        self.assertIn(resumed["state"], ("running", "done"))

        final = await self.settle(started)
        self.assertEqual(final["state"], "done")
        # Completed state `plan` was NOT re-run; its accepted output stayed bound.
        self.assertEqual(len(self.host.spawn_calls("plan")), 1)
        self.assertEqual(self.node_status(final, "plan")["entries_used"], 1)
        # Interrupted state `implement` resumed in the SAME entry slot (no extra max_entries).
        self.assertEqual(len(self.host.spawn_calls("implement")), 2)
        self.assertEqual(self.node_status(final, "implement")["entries_used"], 1)
        self.assertEqual(
            self.host.spawn_calls("implement")[1]["kwargs"]["factoryContract"]["inputs"]["plan"],
            "accepted-plan-v1",
        )
        # Child-2 was already deleted by stop(); resume must not double-delete it.
        self.assertEqual(self.host.deleted_targets(), ["child-2"])
        # Downstream state `review` ran once with implement's accepted output.
        self.assertEqual(len(self.host.spawn_calls("review")), 1)
        self.assertIn("diff-v1", self.host.spawn_calls("review")[0]["prompt"])

    @async_test
    async def test_resume_stopped_run_survives_kernel_restart_from_checkpoint(self) -> None:
        self._store_three_step_machine()
        self.host.emitted["plan"] = {"plan": "persisted-plan"}
        self.host.outcomes["implement"] = {"status": "running"}

        started = await self.start("pipeline")
        run_id = started["run_id"]
        await self.wait_until(lambda: len(self.host.spawn_calls("implement")) == 1)
        stopped = await rlm_module.rlm.factory.stop(run_id)
        self.assertEqual(stopped["state"], "stopped")

        # Advance clock well past the 60s budget while stopped — stopped time
        # must not burn active budget_ms upon resume.
        self.clock.advance(7200.0)

        # Simulate kernel restart with a fresh executor.
        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        rebooted.rehydrate_registry()
        # Post-restart status still answers the tombstone cleanly.
        tombstone = await rebooted.status(run_id)
        self.assertEqual(tombstone["state"], "stopped")
        self.assertTrue(tombstone["retired"])

        # Resume directly on the rebooted executor loads the durable checkpoint.
        self.host.outcomes["implement"] = {"status": "done", "answer": "impl ok"}
        self.host.emitted["implement"] = {"patch": "diff-after-restart"}
        resumed = await rebooted.resume(run_id)
        self.assertIn(resumed["state"], ("running", "done"))
        final = await self.settle(started, executor=rebooted)
        self.assertEqual(final["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("plan")), 1)
        self.assertEqual(len(self.host.spawn_calls("implement")), 2)
        self.assertEqual(len(self.host.spawn_calls("review")), 1)
        self.assertIn("diff-after-restart", self.host.spawn_calls("review")[0]["prompt"])

    @async_test
    async def test_resume_stopped_foreach_keeps_completed_siblings(self) -> None:
        self.store_machine(
            {
                "run": {"max_parallel": 1},
                "states": [
                    {
                        "id": "seed",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "items", "type": "json"}],
                    },
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "inputs": [{"name": "items", "type": "json", "from": "seed.items"}],
                        "foreach": {"over": "items", "max": 4},
                        "outputs": [{"name": "out", "type": "text"}],
                    },
                ],
                "transitions": [{"from": "seed", "to": "fan"}],
            },
            spec_id="fanout",
        )
        self.host.outcomes["seed"] = {"status": "done", "answer": '```json\n{"items": ["a", "b", "c"]}\n```'}
        # child-2 (item a) finishes; child-3 (item b) stays running; item c sits pending behind max_parallel=1.
        self.host.child_outcomes["child-2"] = {"status": "done", "answer": "done-a"}
        self.host.child_outcomes["child-3"] = {"status": "running"}

        started = await self.start("fanout")
        run_id = started["run_id"]
        run = self.executor._runs[run_id]
        await self.wait_until(
            lambda: len(self.host.spawn_calls("fan")) == 2
            and run.states["fan"].entries
            and run.states["fan"].entries[0].instances[0].status == "done"
        )
        stopped = await rlm_module.rlm.factory.stop(run_id)
        self.assertEqual(stopped["state"], "stopped")

        self.host.child_outcomes.pop("child-3", None)
        self.host.outcomes["fan"] = {"status": "done", "answer": "done-rest"}
        await rlm_module.rlm.factory.resume(run_id)
        final = await self.settle(started)
        self.assertEqual(final["state"], "done")
        # 2 spawns before stop + only 2 spawns after resume (items b and c); item a was NOT re-run!
        self.assertEqual(len(self.host.spawn_calls("fan")), 4)
        self.assertIn("done-a", run.states["fan"].entries[0].outputs["out"])

    @async_test
    async def test_resume_still_refuses_done_and_failed_runs(self) -> None:
        self.store_machine(
            {"states": [{"id": "only", "entry": True, "subagent": "worker"}]},
            spec_id="done_case",
        )
        started = await self.start("done_case")
        final = await self.settle(started)
        self.assertEqual(final["state"], "done")
        with self.assertRaisesRegex(ValueError, "not paused"):
            await rlm_module.rlm.factory.resume(started["run_id"])

        self.store_machine(
            {
                "run": {"failure_policy": "fail_fast"},
                "states": [{"id": "only", "entry": True, "subagent": "worker"}],
            },
            spec_id="fail_case",
        )
        self.host.outcomes["only"] = {"status": "error", "error": "boom"}
        started_fail = await self.start("fail_case")
        failed = await self.settle(started_fail)
        self.assertEqual(failed["state"], "failed")
        with self.assertRaisesRegex(ValueError, "not paused"):
            await rlm_module.rlm.factory.resume(started_fail["run_id"])

    @async_test
    async def test_resume_refuses_done_and_failed_runs_after_stop(self) -> None:
        # Done run with a resident child: stop() cleans up the resident and lands in
        # "stopped", but the finished run must NOT write a checkpoint or become resumable.
        self.host.outcomes["watcher"] = {"status": "running"}
        self.store_factory(
            {
                "nodes": [
                    {"id": "work", "subagent": "worker"},
                    {"id": "watcher", "subagent": "worker", "lifecycle": "resident"},
                ],
            },
            spec_id="done_with_resident",
        )
        started = await self.start("done_with_resident")
        run_id = started["run_id"]
        done_status = await self.settle(started)
        self.assertEqual(done_status["state"], "done")

        stopped = await rlm_module.rlm.factory.stop(run_id)
        self.assertEqual(stopped["state"], "stopped")
        self.assertEqual(stopped["cancelled"], ["watcher"])
        checkpoint = factory_module._runs_dir() / factory_module.CHECKPOINTS_DIR_NAME / f"{run_id}.json"
        self.assertFalse(checkpoint.exists())
        with self.assertRaisesRegex(ValueError, "already finished before stop"):
            await rlm_module.rlm.factory.resume(run_id)
        # Resident was not re-admitted.
        self.assertEqual(len(self.host.spawn_calls("watcher")), 1)

        # After a kernel restart, no checkpoint exists so resume still refuses.
        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        rebooted.rehydrate_registry()
        with self.assertRaisesRegex(ValueError, "unknown factory run"):
            await rebooted.resume(run_id)

        # Failed run stopped afterwards is also not resumable.
        self.store_machine(
            {
                "run": {"failure_policy": "fail_fast"},
                "states": [{"id": "only", "entry": True, "subagent": "worker"}],
            },
            spec_id="fail_then_stop",
        )
        self.host.outcomes["only"] = {"status": "error", "error": "boom"}
        started_fail = await self.start("fail_then_stop")
        fail_id = started_fail["run_id"]
        failed = await self.settle(started_fail)
        self.assertEqual(failed["state"], "failed")
        stopped_fail = await rlm_module.rlm.factory.stop(fail_id)
        self.assertEqual(stopped_fail["state"], "stopped")
        fail_checkpoint = factory_module._runs_dir() / factory_module.CHECKPOINTS_DIR_NAME / f"{fail_id}.json"
        self.assertFalse(fail_checkpoint.exists())
        with self.assertRaisesRegex(ValueError, "already finished before stop"):
            await rlm_module.rlm.factory.resume(fail_id)

    @async_test
    async def test_failed_checkpoint_retains_live_snapshot_and_retries(self) -> None:
        self._store_three_step_machine()
        self.host.emitted["plan"] = {"plan": "accepted-plan-v1"}
        self.host.outcomes["implement"] = {"status": "running"}

        started = await self.start("pipeline")
        run_id = started["run_id"]
        await self.wait_until(lambda: len(self.host.spawn_calls("implement")) == 1)

        runs_dir = factory_module._runs_dir()
        live_snapshot = runs_dir / f"{run_id}.json"
        checkpoints_path = runs_dir / factory_module.CHECKPOINTS_DIR_NAME
        self.assertTrue(live_snapshot.exists())

        # Force checkpoint creation to fail by placing a regular file where the
        # checkpoints directory must be created.
        checkpoints_path.write_text("blocker", encoding="utf-8")
        stopped = await rlm_module.rlm.factory.stop(run_id)
        self.assertEqual(stopped["state"], "stopped")
        # Live snapshot must NOT have been retired because checkpoint write failed.
        self.assertTrue(live_snapshot.exists())
        run = self.executor._runs[run_id]
        self.assertNotEqual(self.executor._persist_marks.get(run_id), run.revision)
        self.assertTrue(any(ev["kind"] == "persist_failed" for ev in run.events))

        # Remove the fault and retry persistence: checkpoint now succeeds and live snapshot retires.
        checkpoints_path.unlink()
        self.assertTrue(self.executor._persist_run(run))
        self.assertTrue((checkpoints_path / f"{run_id}.json").exists())
        self.assertFalse(live_snapshot.exists())
        self.assertEqual(self.executor._persist_marks.get(run_id), run.revision)

    @async_test
    async def test_resume_persists_live_snapshot_before_removing_checkpoint(self) -> None:
        import asyncio

        self._store_three_step_machine()
        self.host.emitted["plan"] = {"plan": "accepted-plan-v1"}
        self.host.outcomes["implement"] = {"status": "running"}

        started = await self.start("pipeline")
        run_id = started["run_id"]
        await self.wait_until(lambda: len(self.host.spawn_calls("implement")) == 1)

        stopped = await rlm_module.rlm.factory.stop(run_id)
        self.assertEqual(stopped["state"], "stopped")
        runs_dir = factory_module._runs_dir()
        live_snapshot = runs_dir / f"{run_id}.json"
        checkpoint = runs_dir / factory_module.CHECKPOINTS_DIR_NAME / f"{run_id}.json"
        self.assertFalse(live_snapshot.exists())
        self.assertTrue(checkpoint.exists())

        # Pause resume() inside _spawn_ready (on the next rlm.run) and verify the replacement
        # live snapshot is ALREADY persisted with state=="running" and re-admitted entries
        # before the checkpoint is removed.
        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        rebooted.rehydrate_registry()
        spawn_count_before = len(self.host.calls_of("rlm.run"))
        gate = self.host.gate("rlm.run", spawn_count_before + 1)
        entered = self.host.gate_entered("rlm.run", spawn_count_before + 1)
        self.host.outcomes["implement"] = {"status": "done", "answer": "impl ok"}
        self.host.emitted["implement"] = {"patch": "diff-v1"}
        resume_task = asyncio.create_task(rebooted.resume(run_id))
        await entered.wait()
        self.assertTrue(live_snapshot.exists())
        self.assertFalse(checkpoint.exists())
        snap_data = json.loads(live_snapshot.read_text(encoding="utf-8"))
        self.assertEqual(snap_data["state"], "running")
        self.assertEqual(snap_data["states"]["implement"]["entries"][0]["status"], "running")
        self.assertFalse(snap_data["states"]["review"]["cancelled"])
        gate.set()
        await resume_task
        final = await self.settle(started, executor=rebooted)
        self.assertEqual(final["state"], "done")

        # Separate run: if persisting the replacement live snapshot fails during resume,
        # the durable checkpoint must remain on disk.
        self.host.outcomes["implement"] = {"status": "running"}
        started2 = await self.start("pipeline")
        run_id2 = started2["run_id"]
        await self.wait_until(lambda: len(self.host.spawn_calls("implement")) == 3)
        await rlm_module.rlm.factory.stop(run_id2)
        checkpoint2 = runs_dir / factory_module.CHECKPOINTS_DIR_NAME / f"{run_id2}.json"
        self.assertTrue(checkpoint2.exists())

        rebooted_fail = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        rebooted_fail.rehydrate_registry()
        with patch.object(rebooted_fail, "_persist_run", return_value=False):
            await rebooted_fail.resume(run_id2)
            if rebooted_fail._runs[run_id2].task is not None:
                rebooted_fail._runs[run_id2].task.cancel()
                try:
                    await rebooted_fail._runs[run_id2].task
                except asyncio.CancelledError:
                    pass
        self.assertTrue(checkpoint2.exists())


class AdmissionTimeRoleModelResolutionTest(_DurableResumeBase):
    @async_test
    async def test_harness_subagent_model_swap_applies_at_next_child_admission(self) -> None:
        self.harness.update_subagent(
            "worker",
            "Worker",
            "Do the work carefully.",
            metadata={"model": "provider/model-v1", "thinking": "low"},
        )
        self.store_machine(
            {
                "states": [
                    {"id": "plan", "entry": True, "subagent": "worker"},
                    {"id": "implement", "subagent": "worker"},
                ],
                "transitions": [{"from": "plan", "to": "implement"}],
            },
            spec_id="swap_subagent",
        )
        self.host.outcomes["plan"] = {"status": "running"}
        started = await self.start("swap_subagent")
        await self.wait_until(lambda: len(self.host.spawn_calls("plan")) == 1)
        self.assertEqual(self.host.spawn_calls("plan")[0]["kwargs"]["model"], "provider/model-v1")
        self.assertEqual(self.host.spawn_calls("plan")[0]["kwargs"]["thinking"], "low")

        # Swap model/thinking in the harness subagent mid-run without relaunching.
        self.harness.update_subagent(
            "worker",
            "Worker",
            "Do the work carefully.",
            metadata={"model": "provider/model-v2", "thinking": "high"},
        )
        self.host.outcomes["plan"] = {"status": "done", "answer": "plan ok"}
        final = await self.settle(started)
        self.assertEqual(final["state"], "done")
        self.assertEqual(self.host.spawn_calls("implement")[0]["kwargs"]["model"], "provider/model-v2")
        self.assertEqual(self.host.spawn_calls("implement")[0]["kwargs"]["thinking"], "high")

    @async_test
    async def test_machine_toml_role_model_swap_applies_at_child_admission_and_after_stop_resume(self) -> None:
        machine_dir = self.session_root / "feature-impl"
        machine_dir.mkdir(parents=True)
        compiled_v1 = {
            "run": {"max_parallel": 1},
            "states": [
                {
                    "id": "plan",
                    "entry": True,
                    "subagent": {"prompt": "Plan it.", "model": "provider/coder-v1", "thinking": "medium"},
                },
                {
                    "id": "implement",
                    "subagent": {"prompt": "Implement it.", "model": "provider/coder-v1", "thinking": "medium"},
                },
            ],
            "transitions": [{"from": "plan", "to": "implement"}],
        }
        compiled_v2 = {
            "run": {"max_parallel": 1},
            "states": [
                {
                    "id": "plan",
                    "entry": True,
                    "subagent": {"prompt": "Plan it.", "model": "provider/coder-v2", "thinking": "xhigh"},
                },
                {
                    "id": "implement",
                    "subagent": {"prompt": "Implement it.", "model": "provider/coder-v2", "thinking": "xhigh"},
                },
            ],
            "transitions": [{"from": "plan", "to": "implement"}],
        }
        self.host.compiled[str(machine_dir)] = {
            "name": "feature-impl",
            "version": 1,
            "description": "Test machine",
            "author": "",
            "path": str(machine_dir),
            "spec": compiled_v1,
        }
        mf = MachineFile(
            name="feature-impl",
            description="Test machine",
            version="1",
            author="",
            spec=compiled_v1,
        )
        self.host.outcomes["implement"] = {"status": "running"}
        started = await self.executor.run_machine(
            mf,
            machine_path=machine_dir,
            machine_compile_target={"path": str(machine_dir)},
            machine_params={"task": "ship it"},
        )
        run_id = started["run_id"]
        await self.wait_until(lambda: len(self.host.spawn_calls("implement")) == 1)
        self.assertEqual(self.host.spawn_calls("plan")[0]["kwargs"]["model"], "provider/coder-v1")
        self.assertEqual(self.host.spawn_calls("implement")[0]["kwargs"]["model"], "provider/coder-v1")

        # Stop mid-run, swap the compiled role's model/thinking, restart kernel, and resume.
        stopped = await self.executor.stop(run_id)
        self.assertEqual(stopped["state"], "stopped")
        self.host.compiled[str(machine_dir)]["spec"] = compiled_v2

        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        rebooted.rehydrate_registry()
        self.host.outcomes["implement"] = {"status": "done", "answer": "impl ok"}
        await rebooted.resume(run_id)
        final = await self.settle(started, executor=rebooted)
        self.assertEqual(final["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("plan")), 1)
        self.assertEqual(len(self.host.spawn_calls("implement")), 2)
        self.assertEqual(self.host.spawn_calls("implement")[1]["kwargs"]["model"], "provider/coder-v2")
        self.assertEqual(self.host.spawn_calls("implement")[1]["kwargs"]["thinking"], "xhigh")
        # Verify factory.compile received the persisted machine_params across kernel restart.
        compile_calls = self.host.calls_of("factory.compile")
        self.assertGreaterEqual(len(compile_calls), 3)
        self.assertEqual(
            compile_calls[-1],
            {"path": str(machine_dir), "params": {"task": "ship it"}},
        )

    @async_test
    async def test_incomplete_live_machine_md_edit_falls_back_to_cached_settings(self) -> None:
        machine_md = self.session_root / "MACHINE.md"
        initial_spec = {
            "run": {"max_parallel": 1},
            "states": [
                {
                    "id": "plan",
                    "entry": True,
                    "subagent": {"prompt": "Plan it.", "model": "provider/cached-v1", "thinking": "low"},
                },
                {
                    "id": "implement",
                    "subagent": {"prompt": "Implement it.", "model": "provider/cached-v1", "thinking": "low"},
                },
            ],
            "transitions": [{"from": "plan", "to": "implement"}],
        }
        self.host.compiled["md-fallback"] = {
            "name": "md-fallback",
            "version": 1,
            "description": "Test MACHINE.md fallback",
            "author": "",
            "path": str(machine_md),
            "spec": initial_spec,
        }
        mf = MachineFile(
            name="md-fallback",
            description="Test MACHINE.md fallback",
            version="1",
            author="",
            spec=initial_spec,
        )
        self.host.outcomes["plan"] = {"status": "running"}
        started = await self.executor.run_machine(
            mf,
            machine_path=machine_md,
            machine_compile_target={"name": "md-fallback"},
        )
        await self.wait_until(lambda: len(self.host.spawn_calls("plan")) == 1)

        # Simulate a half-saved editor buffer / compile error on factory.compile:
        # admission falls back to the cached model/thinking without failing the run.
        del self.host.compiled["md-fallback"]
        self.host.outcomes["plan"] = {"status": "done", "answer": "plan ok"}
        final = await self.settle(started)
        self.assertEqual(final["state"], "done", final)
        self.assertEqual(len(self.host.spawn_calls("implement")), 1)
        self.assertEqual(self.host.spawn_calls("implement")[0]["kwargs"]["model"], "provider/cached-v1")
        self.assertEqual(self.host.spawn_calls("implement")[0]["kwargs"]["thinking"], "low")

    @async_test
    async def test_live_machine_md_subagent_string_reference_swap_resolves_new_harness_entry(self) -> None:
        self.harness.create_subagent(
            "Worker V1",
            "Do v1 work.",
            id="worker_v1",
            metadata={"model": "provider/v1", "thinking": "low"},
        )
        self.harness.create_subagent(
            "Worker V2",
            "Do v2 work.",
            id="worker_v2",
            metadata={"model": "provider/v2", "thinking": "high"},
        )
        machine_md = self.session_root / "MACHINE.md"
        initial_spec = {
            "run": {"max_parallel": 1},
            "states": [
                {"id": "plan", "entry": True, "subagent": "worker_v1"},
                {"id": "implement", "subagent": "worker_v1"},
            ],
            "transitions": [{"from": "plan", "to": "implement"}],
        }
        self.host.compiled["md-ref-swap"] = {
            "name": "md-ref-swap",
            "version": 1,
            "description": "Test MACHINE.md subagent ref swap",
            "author": "",
            "path": str(machine_md),
            "spec": initial_spec,
        }
        mf = MachineFile(
            name="md-ref-swap",
            description="Test MACHINE.md subagent ref swap",
            version="1",
            author="",
            spec=initial_spec,
        )
        self.host.outcomes["plan"] = {"status": "running"}
        started = await self.executor.run_machine(
            mf,
            machine_path=machine_md,
            machine_compile_target={"name": "md-ref-swap"},
        )
        await self.wait_until(lambda: len(self.host.spawn_calls("plan")) == 1)
        self.assertEqual(self.host.spawn_calls("plan")[0]["kwargs"]["model"], "provider/v1")

        # Update compiled MACHINE.md so "implement" points to a different harness subagent entry.
        self.host.compiled["md-ref-swap"]["spec"] = {
            "run": {"max_parallel": 1},
            "states": [
                {"id": "plan", "entry": True, "subagent": "worker_v1"},
                {"id": "implement", "subagent": "worker_v2"},
            ],
            "transitions": [{"from": "plan", "to": "implement"}],
        }
        self.host.outcomes["plan"] = {"status": "done", "answer": "plan ok"}
        final = await self.settle(started)
        self.assertEqual(final["state"], "done", final)
        self.assertEqual(self.host.spawn_calls("implement")[0]["kwargs"]["model"], "provider/v2")
        self.assertEqual(self.host.spawn_calls("implement")[0]["kwargs"]["thinking"], "high")
        compile_calls = self.host.calls_of("factory.compile")
        self.assertGreaterEqual(len(compile_calls), 2)
        self.assertEqual(compile_calls[-1], {"name": "md-ref-swap", "params": {}})

class DeadChildRecoveryT0175Test(_DurableResumeBase):
    TRIAGE_EMIT = {"outputs": [{"name": "verdict", "type": "text"}], "records": {}}

    def _store_triage_machine(self, spec_id: str = "triage") -> None:
        self.store_machine(
            {
                "states": [
                    {
                        "id": "thread_triage",
                        "entry": True,
                        "max_entries": 1,
                        "subagent": "worker",
                        "outputs": [{"name": "verdict", "type": "text"}],
                        "emit": self.TRIAGE_EMIT,
                    },
                    {
                        "id": "apply",
                        "max_entries": 1,
                        "subagent": "worker",
                        "inputs": [{"name": "verdict", "type": "text", "from": "thread_triage.verdict"}],
                    },
                ],
                "transitions": [{"from": "thread_triage", "to": "apply"}],
            },
            spec_id=spec_id,
        )

    async def _start_unverified_triage(self, spec_id: str) -> dict[str, Any]:
        self._store_triage_machine(spec_id)
        self.host.emitted["thread_triage"] = {"verdict": "ready"}
        self.host.outcomes["thread_triage"] = {"status": "done", "factory_task_busy": None}
        started = await self.start(spec_id)
        paused = await self.settle(started)
        self.assertEqual(paused["state"], "paused")
        self.assertIn("UNVERIFIED", paused["pause_reason"])
        return started

    async def _resume_legacy_done_triage_child(
        self, *, spec_id: str, factory_task_busy: bool
    ) -> None:
        started = await self._start_unverified_triage(spec_id)
        self.host.child_outcomes["child-1"] = {
            "status": "done",
            "factory_task_busy": factory_task_busy,
        }
        original_collect = rlm_module.collect
        direct_done_polls = 0

        async def collect_direct_done(
            targets: Any = None, *, timeout_ms: int = 0, wait_any: bool = False
        ) -> list[Any]:
            nonlocal direct_done_polls
            rows = await original_collect(targets, timeout_ms=timeout_ms, wait_any=wait_any)
            direct_done_polls += sum(row.rlm_child_id == "child-1" for row in rows)
            return [
                replace(row, status="done") if row.rlm_child_id == "child-1" else row
                for row in rows
            ]

        with patch.object(rlm_module, "collect", collect_direct_done):
            await rlm_module.rlm.factory.resume(started["run_id"])
            run = self.executor._runs[started["run_id"]]
            instance = run.states["thread_triage"].entries[0].instances[0]
            self.assertEqual(
                instance.factory_task_activity,
                "busy" if factory_task_busy else "idle",
            )
            self.assertEqual(self.host.deleted_targets(), [])
            self.assertGreaterEqual(direct_done_polls, 1)
            if factory_task_busy:
                self.assertEqual(self.host.spawn_calls("apply"), [])
                self.host.child_outcomes["child-1"] = {
                    "status": "done",
                    "factory_task_busy": False,
                }
            final = await self.settle(started)

        self.assertEqual(final["state"], "done", final)
        self.assertEqual(self.host.deleted_targets(), [])
        self.assertEqual(len(self.host.spawn_calls("apply")), 1)

    @async_test
    async def test_resume_accepts_legacy_done_for_busy_unverified_child(self) -> None:
        await self._resume_legacy_done_triage_child(
            spec_id="triage_legacy_busy", factory_task_busy=True
        )

    @async_test
    async def test_resume_accepts_legacy_done_for_idle_unverified_child(self) -> None:
        await self._resume_legacy_done_triage_child(
            spec_id="triage_legacy_idle", factory_task_busy=False
        )

    @async_test
    async def test_live_settlement_accepts_legacy_done_and_holds_missing_outputs_until_idle(self) -> None:
        self._store_triage_machine("triage_legacy_settlement")
        self.host.outcomes["thread_triage"] = {"status": "running"}
        original_collect = rlm_module.collect
        child_id: str | None = None
        direct_done_polls = 0

        async def collect_direct_done(
            targets: Any = None, *, timeout_ms: int = 0, wait_any: bool = False
        ) -> list[Any]:
            nonlocal direct_done_polls
            rows = await original_collect(targets, timeout_ms=timeout_ms, wait_any=wait_any)
            direct_done_polls += sum(
                row.rlm_child_id == child_id and row.settled for row in rows
            )
            return [
                replace(row, status="done")
                if row.rlm_child_id == child_id and row.settled
                else row
                for row in rows
            ]

        with patch.object(rlm_module, "collect", collect_direct_done):
            started = await self.start("triage_legacy_settlement")
            run = self.executor._runs[started["run_id"]]
            state = run.states["thread_triage"]
            entry = state.entries[0]
            await self.wait_until(lambda: bool(entry.instances))
            instance = entry.instances[0]
            child_id = instance.child_id
            session_dir = instance.session_dir
            if child_id is None or session_dir is None:
                self.fail("the admitted child has no supervisor identity or session directory")

            self.host.child_outcomes[child_id] = {
                "status": "done",
                "factory_task_busy": True,
            }
            await self.wait_until(
                lambda: direct_done_polls >= 1 and instance.factory_task_activity == "busy"
            )
            self.assertEqual(instance.status, "running")
            self.assertEqual(self.host.spawn_calls("apply"), [])

            Path(session_dir, FACTORY_OUTPUTS_FILE).write_text(
                json.dumps({"verdict": "ready"}), encoding="utf-8"
            )
            self.host.child_outcomes[child_id] = {
                "status": "done",
                "factory_task_busy": False,
            }
            final = await self.settle(started)

        self.assertEqual(final["state"], "done", final)
        self.assertEqual(len(self.host.spawn_calls("apply")), 1)

    @async_test
    async def test_dead_child_on_emit_state_with_unknown_task_activity_respawns_instead_of_unverified_pause(
        self,
    ) -> None:
        self._store_triage_machine()
        # Exact T-0175 trigger: child-1 dies with infra error AND factory_task_busy=None
        # before emitting outputs; child-2 succeeds and emits verdict.
        self.host.child_outcomes["child-1"] = {
            "status": "error",
            "error": "Child worker unreachable",
            "factory_task_busy": None,
        }
        orig_call = self.host.__call__

        async def emit_on_second(request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
            res = await orig_call(request_type, payload)
            if request_type == "rlm.run" and res.get("rlm_child_id") == "child-2":
                Path(res["session_dir"], FACTORY_OUTPUTS_FILE).write_text(
                    json.dumps({"verdict": "ok"}), encoding="utf-8"
                )
            return res

        with patch.object(rlm_module, "host_request", emit_on_second):
            started = await self.start("triage")
            final = await self.settle(started)

        self.assertEqual(final["state"], "done", final)
        self.assertEqual(self.host.deleted_targets(), ["child-1"])
        self.assertEqual(len(self.host.spawn_calls("thread_triage")), 2)
        self.assertEqual(self.node_status(final, "thread_triage")["entries_used"], 1)
        self.assertEqual(len(self.host.spawn_calls("apply")), 1)

    @async_test
    async def test_resume_recovers_preexisting_unverified_dead_child_instead_of_repausing_forever(
        self,
    ) -> None:
        # Reproduce the exact zombie paused state already persisted on disk in T-0175:
        # instance.status="running", child_id="child-1", factory_task_activity="unverified",
        # run.state="paused", child-1 dead with factory_task_busy=None.
        self._store_triage_machine()
        self.host.outcomes["thread_triage"] = {"status": "running"}
        started = await self.start("triage")
        run_id = started["run_id"]
        run = self.executor._runs[run_id]
        await self.wait_until(lambda: len(self.host.spawn_calls("thread_triage")) == 1)

        # Force the exact pre-fix zombie paused state.
        state = run.states["thread_triage"]
        entry = state.entries[0]
        instance = entry.instances[0]
        await self.executor._pause_for_unverified_task_activity(run, state, entry, instance)
        if run.task is not None:
            await run.task

        # Child-1 is dead with factory_task_busy=None; child-2 will succeed and emit.
        self.host.child_outcomes["child-1"] = {
            "status": "error",
            "error": "Child worker unreachable",
            "factory_task_busy": None,
        }
        self.host.outcomes["thread_triage"] = {"status": "done", "answer": "triage done"}
        self.host.emitted["thread_triage"] = {"verdict": "approved"}

        resumed = await rlm_module.rlm.factory.resume(run_id)
        self.assertIn(resumed["state"], ("running", "done"))
        final = await self.settle(started)
        self.assertEqual(final["state"], "done", final)
        self.assertEqual(self.host.deleted_targets(), ["child-1"])
        self.assertEqual(len(self.host.spawn_calls("thread_triage")), 2)
        self.assertEqual(self.node_status(final, "thread_triage")["entries_used"], 1)
        self.assertEqual(len(self.host.spawn_calls("apply")), 1)

    @async_test
    async def test_resume_recovers_unverified_done_child_and_advances_successor(self) -> None:
        self._store_triage_machine()
        self.host.emitted["thread_triage"] = {"verdict": "ready"}
        self.host.outcomes["thread_triage"] = {"status": "done", "factory_task_busy": None}

        started = await self.start("triage")
        paused = await self.settle(started)
        self.assertEqual(paused["state"], "paused")
        self.assertIn("UNVERIFIED", paused["pause_reason"])
        self.assertEqual(self.host.spawn_calls("apply"), [])

        # Resume while child-1 is still unverified retires child-1, keeps accepted outputs,
        # and starts `apply` without re-running `thread_triage`.
        await rlm_module.rlm.factory.resume(started["run_id"])
        final = await self.settle(started)
        self.assertEqual(final["state"], "done", final)
        self.assertEqual(self.host.deleted_targets(), ["child-1"])
        self.assertEqual(len(self.host.spawn_calls("thread_triage")), 1)
        self.assertEqual(len(self.host.spawn_calls("apply")), 1)

    @async_test
    async def test_resume_unverified_child_preserves_single_writer_when_delete_fails(self) -> None:
        failing = DeleteFailsHost(clock=self.clock)
        failing.session_root = self.host.session_root
        with patch.object(rlm_module, "host_request", failing):
            self._store_triage_machine()
            failing.emitted["thread_triage"] = {"verdict": "ready"}
            failing.outcomes["thread_triage"] = {"status": "done", "factory_task_busy": None}

            started = await self.start("triage")
            paused = await self.settle(started)
            self.assertEqual(paused["state"], "paused")
            self.assertIn("UNVERIFIED", paused["pause_reason"])

            resumed = await rlm_module.rlm.factory.resume(started["run_id"])
            self.assertEqual(resumed["state"], "paused")
            self.assertEqual(failing.spawn_calls("apply"), [])
            self.assertIn("child-1", failing.children)
            self.assertEqual(failing.deleted_targets(), ["child-1"])

    @async_test
    async def test_resume_recovers_repairing_child_that_lost_task_observation(self) -> None:
        self._store_triage_machine()
        self.host.outcomes["thread_triage"] = {"status": "done", "factory_task_busy": False}

        def lose_observation(payload: dict[str, Any]) -> None:
            self.host.child_outcomes["child-1"] = {
                "status": "done",
                "factory_task_busy": None,
            }

        self.host.on_message = lose_observation
        started = await self.start("triage")
        paused = await self.settle(started)
        self.assertEqual(paused["state"], "paused")
        self.assertIn("UNVERIFIED", paused["pause_reason"])

        # Now let replacement child emit valid outputs on resume.
        self.host.emitted["thread_triage"] = {"verdict": "repaired-by-replacement"}
        await rlm_module.rlm.factory.resume(started["run_id"])
        final = await self.settle(started)
        self.assertEqual(final["state"], "done", final)
        self.assertEqual(self.host.deleted_targets(), ["child-1"])
        self.assertEqual(len(self.host.spawn_calls("thread_triage")), 2)
        self.assertEqual(len(self.host.spawn_calls("apply")), 1)

    @async_test
    async def test_vanished_child_on_collect_does_not_crash_control_loop(self) -> None:
        missing_host = MissingChildHost(clock=self.clock)
        missing_host.session_root = self.host.session_root
        with patch.object(rlm_module, "host_request", missing_host):
            self._store_triage_machine()
            missing_host.missing_children.add("child-1")
            missing_host.emitted["thread_triage"] = {"verdict": "ok-after-vanish"}

            started = await self.start("triage")
            final = await self.settle(started)

        self.assertEqual(final["state"], "done", final)
        self.assertEqual(len(missing_host.spawn_calls("thread_triage")), 2)
        self.assertEqual(len(missing_host.spawn_calls("apply")), 1)

    @async_test
    async def test_resume_lifts_unverified_hold_without_delete_when_child_now_idle(self) -> None:
        self._store_triage_machine()
        self.host.emitted["thread_triage"] = {"verdict": "ready"}
        self.host.outcomes["thread_triage"] = {"status": "done", "factory_task_busy": None}

        started = await self.start("triage")
        paused = await self.settle(started)
        self.assertEqual(paused["state"], "paused")

        # Child reports idle before resume: hold lifts without deleting child-1.
        self.host.outcomes["thread_triage"] = {"status": "done", "factory_task_busy": False}
        await rlm_module.rlm.factory.resume(started["run_id"])
        final = await self.settle(started)
        self.assertEqual(final["state"], "done", final)
        self.assertEqual(self.host.deleted_targets(), [])
        self.assertEqual(len(self.host.spawn_calls("thread_triage")), 1)
        self.assertEqual(len(self.host.spawn_calls("apply")), 1)

    @async_test
    async def test_non_infra_child_error_with_unknown_task_activity_recovers_on_resume(self) -> None:
        self._store_triage_machine()
        self.host.child_outcomes["child-1"] = {
            "status": "error",
            "error": "tool execution crashed",
            "factory_task_busy": None,
        }
        started = await self.start("triage")
        paused = await self.settle(started)
        self.assertEqual(paused["state"], "paused")
        self.assertEqual(paused["pause_reason"], "tool execution crashed")

        # Resume retires the dead child-1 (clearing unverified ownership) and replaces it.
        self.host.emitted["thread_triage"] = {"verdict": "recovered"}
        self.host.outcomes["thread_triage"] = {"status": "done", "factory_task_busy": False}
        await rlm_module.rlm.factory.resume(started["run_id"])
        final = await self.settle(started)
        self.assertEqual(final["state"], "done", final)
        self.assertEqual(self.host.deleted_targets(), ["child-1"])
        self.assertEqual(len(self.host.spawn_calls("thread_triage")), 2)
        self.assertEqual(len(self.host.spawn_calls("apply")), 1)

    @async_test
    async def test_resume_unsettled_done_child_retires_before_releasing_checkout_hold(self) -> None:
        self._store_triage_machine()
        self.host.emitted["thread_triage"] = {"verdict": "ready"}
        self.host.outcomes["thread_triage"] = {"status": "done", "factory_task_busy": None}

        started = await self.start("triage")
        paused = await self.settle(started)
        self.assertEqual(paused["state"], "paused")
        self.assertIn("UNVERIFIED", paused["pause_reason"])
        self.assertEqual(self.host.spawn_calls("apply"), [])

        # Before resume, the already-done instance's child is unsettled (still running) with
        # factory_task_busy=False. resume() must NOT clear ownership and spawn "apply" while
        # child-1 is still running; it must retire child-1 first.
        self.host.child_outcomes["child-1"] = {
            "status": "running",
            "factory_task_busy": False,
        }
        await rlm_module.rlm.factory.resume(started["run_id"])
        final = await self.settle(started)
        self.assertEqual(final["state"], "done", final)
        self.assertEqual(self.host.deleted_targets(), ["child-1"])
        self.assertEqual(len(self.host.spawn_calls("thread_triage")), 1)
        self.assertEqual(len(self.host.spawn_calls("apply")), 1)

        # And if retiring that unsettled done child fails, ownership stays held and "apply"
        # is never spawned against the shared checkout.
        failing = DeleteFailsHost(clock=self.clock)
        failing.session_root = self.session_root / "children-fail"
        failing.session_root.mkdir(parents=True, exist_ok=True)
        with patch.object(rlm_module, "host_request", failing):
            self._store_triage_machine(spec_id="triage_fail_del")
            failing.emitted["thread_triage"] = {"verdict": "ready"}
            failing.outcomes["thread_triage"] = {"status": "done", "factory_task_busy": None}
            started2 = await self.start("triage_fail_del")
            paused2 = await self.settle(started2)
            self.assertEqual(paused2["state"], "paused")
            failing.child_outcomes["child-1"] = {
                "status": "running",
                "factory_task_busy": False,
            }
            resumed2 = await rlm_module.rlm.factory.resume(started2["run_id"])
            self.assertEqual(resumed2["state"], "paused")
            self.assertEqual(failing.spawn_calls("apply"), [])
            self.assertEqual(failing.deleted_targets(), ["child-1"])

    @async_test
    async def test_resume_unverified_done_foreach_sibling_preserves_emitted_outputs(self) -> None:
        self.store_machine(
            {
                "run": {"max_parallel": 2},
                "states": [
                    {
                        "id": "seed",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "items", "type": "json"}],
                    },
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "inputs": [{"name": "items", "type": "json", "from": "seed.items"}],
                        "foreach": {"over": "items", "max": 4},
                        "outputs": [{"name": "summary", "type": "text"}],
                        "emit": {"outputs": [{"name": "summary", "type": "text"}], "records": {}},
                    },
                    {
                        "id": "collect",
                        "subagent": "worker",
                        "inputs": [{"name": "summary", "type": "text", "from": "fan.summary"}],
                    },
                ],
                "transitions": [
                    {"from": "seed", "to": "fan"},
                    {"from": "fan", "to": "collect"},
                ],
            },
            spec_id="foreach_emit_unverified",
        )
        self.host.outcomes["seed"] = {"status": "done", "answer": '```json\n{"items": ["a", "b"]}\n```'}
        # child-2 (item a) completes with unverified task activity; child-3 (item b) stays running.
        self.host.child_outcomes["child-2"] = {"status": "done", "factory_task_busy": None}
        self.host.child_outcomes["child-3"] = {"status": "running"}

        orig_call = self.host.__call__

        async def emit_per_child(request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
            res = await orig_call(request_type, payload)
            if request_type == "rlm.run":
                child_id = res.get("rlm_child_id")
                if child_id == "child-2":
                    Path(res["session_dir"], FACTORY_OUTPUTS_FILE).write_text(
                        json.dumps({"summary": "result-a"}), encoding="utf-8"
                    )
                elif child_id == "child-3":
                    Path(res["session_dir"], FACTORY_OUTPUTS_FILE).write_text(
                        json.dumps({"summary": "result-b"}), encoding="utf-8"
                    )
            return res

        with patch.object(rlm_module, "host_request", emit_per_child):
            started = await self.start("foreach_emit_unverified")
            paused = await self.settle(started)
            self.assertEqual(paused["state"], "paused")
            self.assertIn("UNVERIFIED", paused["pause_reason"])
            run = self.executor._runs[started["run_id"]]
            fan_entry = run.states["fan"].entries[0]
            self.assertEqual(fan_entry.status, "running")
            self.assertEqual(fan_entry.instances[0].status, "done")
            self.assertEqual(fan_entry.instances[1].status, "running")
            done_session_dir = fan_entry.instances[0].session_dir
            self.assertIsNotNone(done_session_dir)

            # Resume retires unverified child-2 while preserving its session_dir so
            # _settle_emitted() still reads item a's accepted output when child-3 finishes.
            self.host.child_outcomes["child-3"] = {"status": "done", "factory_task_busy": False}
            await rlm_module.rlm.factory.resume(started["run_id"])
            final = await self.settle(started)

        self.assertEqual(final["state"], "done", final)
        self.assertEqual(self.host.deleted_targets(), ["child-2"])
        self.assertEqual(fan_entry.instances[0].session_dir, done_session_dir)
        self.assertEqual(len(self.host.spawn_calls("fan")), 2)
        self.assertEqual(fan_entry.outputs["summary"], "result-a\n\nresult-b")
        self.assertEqual(len(self.host.spawn_calls("collect")), 1)
        self.assertIn("result-a", self.host.spawn_calls("collect")[0]["prompt"])
        self.assertIn("result-b", self.host.spawn_calls("collect")[0]["prompt"])

    @async_test
    async def test_missing_child_error_matches_both_child_and_subagent_messages(self) -> None:
        self.assertTrue(
            factory_module._is_missing_child_error(
                RuntimeError('No direct RLM child matches "child-1" in the current parent session')
            )
        )
        self.assertTrue(
            factory_module._is_missing_child_error(
                RuntimeError('No direct RLM subagent matches "child-1" in the current parent session')
            )
        )
        self.assertFalse(factory_module._is_missing_child_error(RuntimeError("teardown refused")))

    @async_test
    async def test_resume_readmit_preserves_busy_task_activity_until_child_idle(self) -> None:
        self.store_machine(
            {
                "run": {"max_parallel": 1},
                "states": [
                    {
                        "id": "seed",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "items", "type": "json"}],
                    },
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "failure_policy": "escalate",
                        "inputs": [{"name": "items", "type": "json", "from": "seed.items"}],
                        "foreach": {"over": "items", "max": 4},
                    },
                ],
                "transitions": [{"from": "seed", "to": "fan"}],
            },
            spec_id="busy_failed_readmit",
        )
        self.host.outcomes["seed"] = {"status": "done", "answer": '```json\n{"items": ["a", "b"]}\n```'}
        # child-2 (item a) fails while still running background task work on the shared checkout.
        self.host.child_outcomes["child-2"] = {
            "status": "error",
            "error": "compile failed",
            "factory_task_busy": True,
        }

        started = await self.start("busy_failed_readmit")
        paused = await self.settle(started)
        self.assertEqual(paused["state"], "paused")
        self.assertEqual(paused["pause_reason"], "compile failed")

        run = self.executor._runs[started["run_id"]]
        fan_entry = run.states["fan"].entries[0]
        self.assertEqual(fan_entry.instances[0].status, "error")
        self.assertEqual(fan_entry.instances[0].child_id, "child-2")
        self.assertEqual(fan_entry.instances[0].factory_task_activity, "busy")
        self.assertEqual(fan_entry.instances[1].status, "cancelled")

        # While child-2 is still busy, resume() must preserve its busy ownership mark and
        # hold admission on the shared checkout until the background work finishes.
        collect_polls = 0
        orig_call = self.host.__call__

        async def finish_busy_on_second_poll(
            request_type: str, payload: dict[str, Any] | None = None
        ) -> dict[str, Any]:
            nonlocal collect_polls
            if request_type == "rlm.collect" and "child-2" in (payload or {}).get("targets", []):
                collect_polls += 1
                if collect_polls >= 2:
                    self.host.child_outcomes["child-2"] = {
                        "status": "error",
                        "error": "compile failed",
                        "factory_task_busy": False,
                    }
            return await orig_call(request_type, payload)

        with patch.object(rlm_module, "host_request", finish_busy_on_second_poll):
            resumed = await rlm_module.rlm.factory.resume(started["run_id"])
            self.assertEqual(resumed["state"], "running")
            self.assertEqual(resumed["started"], [])
            self.assertEqual(fan_entry.instances[0].factory_task_activity, "busy")
            self.assertEqual(len(self.host.spawn_calls("fan")), 1)

            final = await self.settle(started)

        self.assertEqual(final["state"], "done", final)
        self.assertGreaterEqual(collect_polls, 2)
        self.assertEqual(self.host.deleted_targets(), ["child-2"])
        self.assertEqual(len(self.host.spawn_calls("fan")), 3)

    @async_test
    async def test_resume_dead_unverified_sibling_does_not_reopen_failed_continue_entry(self) -> None:
        self.store_machine(
            {
                "run": {"max_parallel": 2},
                "states": [
                    {
                        "id": "seed",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "items", "type": "json"}],
                    },
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "failure_policy": "continue",
                        "inputs": [{"name": "items", "type": "json", "from": "seed.items"}],
                        "foreach": {"over": "items", "max": 4},
                        "outputs": [{"name": "summary", "type": "text"}],
                        "emit": {"outputs": [{"name": "summary", "type": "text"}], "records": {}},
                    },
                    {
                        "id": "after",
                        "subagent": "worker",
                    },
                ],
                "transitions": [
                    {"from": "seed", "to": "fan"},
                    {"from": "fan", "to": "after"},
                ],
            },
            spec_id="continue_unverified_sibling",
        )
        self.host.outcomes["seed"] = {"status": "done", "answer": '```json\n{"items": ["a", "b"]}\n```'}
        # child-2 fails permanently (entry settles error under continue policy), while
        # child-3 ends its emit turn without emitting and with unverified task activity.
        self.host.child_outcomes["child-2"] = {
            "status": "error",
            "error": "item a failed",
            "factory_task_busy": False,
        }
        self.host.child_outcomes["child-3"] = {
            "status": "done",
            "factory_task_busy": None,
        }

        started = await self.start("continue_unverified_sibling")
        paused = await self.settle(started)
        self.assertEqual(paused["state"], "paused")
        self.assertIn("UNVERIFIED", paused["pause_reason"])

        run = self.executor._runs[started["run_id"]]
        fan_entry = run.states["fan"].entries[0]
        self.assertEqual(fan_entry.status, "error")
        self.assertTrue(fan_entry.is_settle)
        self.assertEqual(fan_entry.instances[0].status, "error")
        self.assertEqual(fan_entry.instances[1].status, "running")
        self.assertEqual(fan_entry.instances[1].factory_task_activity, "unverified")

        # Resume retires dead/unverified child-3 without reopening the already-failed
        # continue entry or stranding instance 1 as pending; the run finishes cleanly.
        self.host.child_outcomes["child-3"] = {
            "status": "error",
            "error": "worker crashed",
            "factory_task_busy": None,
        }
        await rlm_module.rlm.factory.resume(started["run_id"])
        final = await self.settle(started)

        self.assertEqual(final["state"], "failed", final)
        self.assertEqual(fan_entry.status, "error")
        self.assertEqual(fan_entry.error, "item a failed")
        self.assertEqual(run.states["fan"].error, "item a failed")
        self.assertEqual(fan_entry.instances[1].status, "cancelled")
        self.assertEqual(self.host.deleted_targets(), ["child-3"])
        self.assertEqual(len(self.host.spawn_calls("fan")), 2)
        self.assertEqual(len(self.host.spawn_calls("after")), 1)

    @async_test
    async def test_resume_dead_unverified_sibling_on_escalate_readmits_both_siblings(self) -> None:
        self.store_machine(
            {
                "run": {"max_parallel": 2},
                "states": [
                    {
                        "id": "seed",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "items", "type": "json"}],
                    },
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "failure_policy": "escalate",
                        "inputs": [{"name": "items", "type": "json", "from": "seed.items"}],
                        "foreach": {"over": "items", "max": 4},
                        "outputs": [{"name": "summary", "type": "text"}],
                        "emit": {"outputs": [{"name": "summary", "type": "text"}], "records": {}},
                    },
                ],
                "transitions": [{"from": "seed", "to": "fan"}],
            },
            spec_id="escalate_unverified_sibling",
        )
        self.host.outcomes["seed"] = {"status": "done", "answer": '```json\n{"items": ["a", "b"]}\n```'}
        self.host.child_outcomes["child-2"] = {
            "status": "error",
            "error": "item a failed",
            "factory_task_busy": False,
        }
        self.host.child_outcomes["child-3"] = {
            "status": "done",
            "factory_task_busy": None,
        }

        started = await self.start("escalate_unverified_sibling")
        paused = await self.settle(started)
        self.assertEqual(paused["state"], "paused")

        run = self.executor._runs[started["run_id"]]
        fan_entry = run.states["fan"].entries[0]
        self.assertEqual(fan_entry.status, "error")
        self.assertFalse(fan_entry.is_settle)
        self.assertEqual(fan_entry.instances[0].status, "error")
        self.assertEqual(fan_entry.instances[1].status, "running")
        self.assertEqual(fan_entry.instances[1].factory_task_activity, "unverified")

        # Resume retires child-3, keeps entry in error so _readmit_held_entries re-admits
        # BOTH item a (error) and item b (cancelled), and finishes cleanly.
        self.host.child_outcomes["child-3"] = {
            "status": "error",
            "error": "worker crashed",
            "factory_task_busy": None,
        }
        self.host.emitted["fan"] = {"summary": "ok"}
        self.host.outcomes["fan"] = {"status": "done", "factory_task_busy": False}
        await rlm_module.rlm.factory.resume(started["run_id"])
        final = await self.settle(started)

        self.assertEqual(final["state"], "done", final)
        self.assertEqual(len(self.host.spawn_calls("fan")), 4)
        self.assertEqual(fan_entry.status, "done")
        self.assertEqual(fan_entry.outputs["summary"], "ok\n\nok")

    @async_test
    async def test_resume_collect_error_repauses_instead_of_wedging_run(self) -> None:
        self._store_triage_machine()
        self.host.emitted["thread_triage"] = {"verdict": "ready"}
        self.host.outcomes["thread_triage"] = {"status": "done", "factory_task_busy": None}

        started = await self.start("triage")
        paused = await self.settle(started)
        self.assertEqual(paused["state"], "paused")
        self.assertIn("UNVERIFIED", paused["pause_reason"])

        fail_collect = True
        orig_call = self.host.__call__

        async def flaky_collect(
            request_type: str, payload: dict[str, Any] | None = None
        ) -> dict[str, Any]:
            if request_type == "rlm.collect" and fail_collect:
                raise RuntimeError("supervisor RPC temporarily unavailable")
            return await orig_call(request_type, payload)

        with patch.object(rlm_module, "host_request", flaky_collect):
            resumed = await rlm_module.rlm.factory.resume(started["run_id"])
            self.assertEqual(resumed["state"], "paused")
            self.assertEqual(self.host.spawn_calls("apply"), [])
            self.assertEqual(self.host.deleted_targets(), [])

            run = self.executor._runs[started["run_id"]]
            self.assertEqual(run.state, factory_module.RunState.PAUSED)
            self.assertIsNotNone(run.pause_started_at)
            self.assertTrue(any(ev.get("kind") == "collect_failed" for ev in run.events))

            # Once supervisor collect recovers, a subsequent resume succeeds cleanly.
            fail_collect = False
            self.host.outcomes["thread_triage"] = {"status": "done", "factory_task_busy": False}
            await rlm_module.rlm.factory.resume(started["run_id"])
            final = await self.settle(started)

        self.assertEqual(final["state"], "done", final)
        self.assertEqual(len(self.host.spawn_calls("apply")), 1)

    @async_test
    async def test_resume_reopened_done_entry_capture_failure_retries_cleanly(self) -> None:
        self.store_machine(
            {
                "states": [
                    {
                        "id": "produce",
                        "entry": True,
                        "subagent": "worker",
                        "retries": 1,
                        "outputs": [{"name": "result", "type": "json"}],
                    },
                    {
                        "id": "finish",
                        "subagent": "worker",
                        "inputs": [{"name": "result", "type": "json", "from": "produce.result"}],
                    },
                ],
                "transitions": [{"from": "produce", "to": "finish"}],
            },
            spec_id="reopened_capture_retry",
        )
        # First attempt finishes with an answer that fails output capture; stop()
        # lands mid-capture so the stopped checkpoint holds entry.status == "cancelled"
        # while inst.status == "done".
        self.host.outcomes["produce"] = {
            "status": "done",
            "answer": "no json block here",
            "factory_task_busy": False,
        }
        orig_capture = self.executor._capture_outputs
        stop_triggered = False

        async def stop_on_first_capture(run, state, entry):
            nonlocal stop_triggered
            if not stop_triggered and state.state_id == "produce":
                stop_triggered = True
                await rlm_module.rlm.factory.stop(run.run_id)
            return await orig_capture(run, state, entry)

        with patch.object(self.executor, "_capture_outputs", side_effect=stop_on_first_capture):
            started = await self.start("reopened_capture_retry")
            stopped = await self.settle(started)
        self.assertTrue(stop_triggered)
        self.assertEqual(stopped["state"], "stopped")

        run = self.executor._runs[started["run_id"]]
        entry = run.states["produce"].entries[0]
        self.assertEqual(entry.status, "cancelled")
        self.assertEqual(entry.instances[0].status, "done")

        # On resume, _readmit_held_entries reopens the entry with its done instance
        # and _settle_reopened_done_entries hits capture_failure; it must call
        # _apply_instance_failure(..., retry=True), re-admit produce, and complete.
        self.host.child_outcomes["child-1"] = {
            "status": "done",
            "answer": "still no json block",
            "factory_task_busy": False,
        }
        self.host.outcomes["produce"] = {
            "status": "done",
            "answer": '```json\n{"result": {"ok": true}}\n```',
            "factory_task_busy": False,
        }
        self.host.outcomes["finish"] = {
            "status": "done",
            "answer": "all done",
            "factory_task_busy": False,
        }

        resumed = await rlm_module.rlm.factory.resume(started["run_id"])
        self.assertEqual(resumed["state"], "running")
        final = await self.settle(started)

        self.assertEqual(final["state"], "done", final)
        self.assertEqual(len(self.host.spawn_calls("produce")), 2)
        self.assertEqual(len(self.host.spawn_calls("finish")), 1)

    @async_test
    async def test_complete_entry_fail_fast_does_not_overwrite_cancelled_busy_sibling(self) -> None:
        self.store_machine(
            {
                "states": [
                    {
                        "id": "plan",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "items", "type": "json"}],
                    },
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "inputs": [{"name": "items", "type": "json", "from": "plan.items"}],
                        "foreach": {"over": "items", "max": 2},
                        "retries": 0,
                        "failure_policy": "fail_fast",
                        "outputs": [{"name": "result", "type": "json"}],
                    },
                ],
                "transitions": [{"from": "plan", "to": "fan"}],
            },
            spec_id="fail_fast_capture_busy",
        )
        self.host.outcomes["plan"] = {
            "status": "done",
            "answer": '```json\n{"items": ["a", "b"]}\n```',
            "factory_task_busy": False,
        }
        self.host.outcomes["fan"] = {
            "status": "done",
            "answer": "no json block here",
            "factory_task_busy": False,
        }
        orig_capture = self.executor._capture_outputs
        stopped_once = False

        async def stop_mid_capture(run, state, entry):
            nonlocal stopped_once
            if not stopped_once and state.state_id == "fan":
                stopped_once = True
                await rlm_module.rlm.factory.stop(run.run_id)
            return await orig_capture(run, state, entry)

        with patch.object(self.executor, "_capture_outputs", side_effect=stop_mid_capture):
            started = await self.start("fail_fast_capture_busy")
            stopped = await self.settle(started)
        self.assertTrue(stopped_once)
        self.assertEqual(stopped["state"], "stopped")

        run = self.executor._runs[started["run_id"]]
        entry = run.states["fan"].entries[0]
        self.assertEqual(len(entry.instances), 2)
        # Re-open both done instances; mark the second sibling busy with an active child
        # so fail_fast cancels and deletes it when the first instance fails capture.
        entry.status = "running"
        for inst in entry.instances:
            inst.status = "done"
        entry.instances[1].factory_task_activity = "busy"
        run.state = factory_module.RunState.RUNNING

        await self.executor._complete_entry(run, run.states["fan"], entry, list(entry.instances))
        self.assertEqual(run.state, factory_module.RunState.FAILED)
        self.assertEqual(entry.instances[0].status, "error")
        self.assertEqual(entry.instances[1].status, "cancelled")


if __name__ == "__main__":
    unittest.main()
