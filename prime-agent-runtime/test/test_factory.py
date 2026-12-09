
from __future__ import annotations

import asyncio
import hashlib
import importlib
import json
import os
import re
import shutil
import subprocess
import time
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any, Callable
from unittest.mock import patch

import rlm as rlm_module
import rlm.repl as repl_module
from rlm.factory import (
    ANSWER_BINDING_CAP,
    FACTORY_OUTPUTS_FILE,
    FactoryEmitError,
    ANSWER_CAPTURE_CAP,
    BACKOFF_MAX_ATTEMPTS,
    EVENT_WINDOW,
    MACHINE_SPEC_FENCE,
    NODE_OUTPUTS_CAP,
    POLL_TIMEOUT_MS,
    RUN_MAX_CHILDREN_DEFAULT,
    RUN_MAX_PARALLEL_DEFAULT,
    SUBAGENT_NAME_MAX_LENGTH,
    FactoryExecutor,
    MachineFile,
    _child_name,
    _guard_passes,
    _parse_json_output,
    _spawn_label,
    _compile_dag,
    canonicalize_factory_spec,
    export_factory_spec,
    export_machine,
    render_machine_file,
    topological_order,
)
from rlm.harness import HarnessState

factory_module = importlib.import_module("rlm.factory")


class FactoryValidatorStub:
    """The host's ``factory.validate`` on the synchronous path (harness
    writes, exports). The rules themselves are tested in Rust (pa-factory);
    this accepts every spec unless a test sets ``errors``."""

    def __init__(self) -> None:
        self.errors: list[str] = []
        self.calls: list[dict[str, Any]] = []

    def __call__(self, request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
        if request_type != "factory.validate":
            raise AssertionError(f"unexpected synchronous host request {request_type!r}")
        self.calls.append(payload or {})
        return {"errors": list(self.errors), "max_transitions": 10_000}


FACTORY_VALIDATOR = FactoryValidatorStub()
_VALIDATOR_PATCH = patch.object(rlm_module, "host_request_sync", FACTORY_VALIDATOR)


def setUpModule() -> None:
    _VALIDATOR_PATCH.start()


def tearDownModule() -> None:
    _VALIDATOR_PATCH.stop()



HOST_ANSWER_PREVIEW_CHARS = 160


def state(state_id: str, **overrides: Any) -> dict[str, Any]:
    base: dict[str, Any] = {"id": state_id, "subagent": "worker"}
    base.update(overrides)
    return base


def valid_machine() -> dict[str, Any]:
    return {
        "run": {"budget_ms": 600_000, "failure_policy": "continue", "max_parallel": 4, "max_transitions": 40},
        "states": [
            {
                "id": "collect",
                "entry": True,
                "subagent": "researcher",
                "outputs": [{"name": "findings", "type": "text"}],
            },
            {
                "id": "reviewing",
                "subagent": {"prompt": "Review the draft."},
                "inputs": [{"name": "draft", "type": "text", "from": "collect.findings"}],
                "outputs": [{"name": "verdict", "type": "json"}],
                "max_entries": 4,
                "retries": 1,
            },
            {"id": "fixing", "subagent": {"prompt": "Fix the findings."}, "max_entries": 3},
        ],
        "transitions": [
            {"from": "collect", "to": "reviewing"},
            {
                "from": "reviewing",
                "to": "fixing",
                "when": {"output": "verdict", "path": "approved", "op": "eq", "value": False},
            },
            {"from": "reviewing", "to": "reviewing", "when": {"output": "verdict", "op": "exists"}},
            {"from": "fixing", "to": "reviewing"},
        ],
    }


def node(node_id: str, **overrides: Any) -> dict[str, Any]:
    base: dict[str, Any] = {"id": node_id, "subagent": "worker"}
    base.update(overrides)
    return base


def valid_dag() -> dict[str, Any]:
    return {
        "run": {"budget_ms": 600_000, "failure_policy": "continue", "max_parallel": 4},
        "nodes": [
            {
                "id": "collect",
                "subagent": "researcher",
                "outputs": [{"name": "findings", "type": "text"}],
            },
            {
                "id": "fan-out",
                "subagent": {"prompt": "Expand each item.", "name": "expander", "model": "m1", "thinking": "low"},
                "depends_on": ["collect"],
                "inputs": [{"name": "items", "type": "text", "from": "collect.findings"}],
            },
            {
                "id": "review",
                "subagent": {"prompt": "Review the fan-out."},
                "depends_on": ["collect", "fan-out"],
                "inputs": [{"name": "draft", "type": "text", "from": "collect.findings"}],
                "retries": 2,
                "budget_ms": 100_000,
                "failure_policy": "fail_fast",
            },
        ],
    }




# ---------------------------------------------------------------------------
# Canonicalization
# ---------------------------------------------------------------------------


class CanonicalizeFactorySpecTest(unittest.TestCase):
    def test_applies_defaults(self) -> None:
        dag = {"nodes": [{"id": "a", "subagent": "worker"}]}
        self.assertEqual(
            canonicalize_factory_spec(dag),
            {
                "run": {
                    "failure_policy": "escalate",
                    "max_parallel": 8,
                    "max_transitions": 10,
                    "max_children": 10_000,
                },
                "states": [
                    {
                        "id": "a",
                        "entry": True,
                        "max_entries": 1,
                        "subagent": "worker",
                        "lifecycle": "task",
                        "retries": 0,
                        "failure_policy": "escalate",
                    }
                ],
                "transitions": [],
            },
        )

    def test_preserves_explicit_values(self) -> None:
        dag = {
            "run": {
                "budget_ms": 5000,
                "failure_policy": "continue",
                "max_parallel": 2,
                "max_transitions": 7,
                "max_children": 5,
            },
            "nodes": [
                {
                    "id": "a",
                    "subagent": {"prompt": "Work."},
                    "lifecycle": "task",
                    "retries": 3,
                    "failure_policy": "fail_fast",
                    "budget_ms": 4000,
                    "depends_on": [],
                    "outputs": [{"name": "o", "type": "text"}],
                }
            ],
        }
        self.assertEqual(
            canonicalize_factory_spec(dag),
            {
                "run": {
                    "failure_policy": "continue",
                    "max_parallel": 2,
                    "max_transitions": 7,
                    "max_children": 5,
                    "budget_ms": 5000,
                },
                "states": [
                    {
                        "id": "a",
                        "entry": True,
                        "max_entries": 1,
                        "subagent": {"prompt": "Work."},
                        "lifecycle": "task",
                        "retries": 3,
                        "failure_policy": "fail_fast",
                        "budget_ms": 4000,
                        "outputs": [{"name": "o", "type": "text"}],
                    }
                ],
                "transitions": [],
            },
        )

    def test_state_failure_policy_defaults_to_run_policy(self) -> None:
        dag = {
            "run": {"failure_policy": "continue"},
            "nodes": [{"id": "a", "subagent": "w"}, {"id": "b", "subagent": "w", "failure_policy": "escalate"}],
        }
        result = canonicalize_factory_spec(dag)
        self.assertEqual(result["states"][0]["failure_policy"], "continue")
        self.assertEqual(result["states"][1]["failure_policy"], "escalate")

    def test_max_transitions_defaults_to_ten_per_state(self) -> None:
        ten_states = {"nodes": [node(f"n{i}") for i in range(10)]}
        self.assertEqual(canonicalize_factory_spec(ten_states)["run"]["max_transitions"], 100)

    def test_deduplicates_depends_on_into_one_transition(self) -> None:
        dag = {
            "nodes": [
                {"id": "a", "subagent": "w"},
                {"id": "b", "subagent": "w", "depends_on": ["a", "a", "a"]},
            ]
        }
        result = canonicalize_factory_spec(dag)
        self.assertEqual(result["transitions"], [{"from": "a", "to": "b", "on": "settled"}])

    def test_machine_form_canonicalization(self) -> None:
        machine = {
            "run": {"failure_policy": "continue", "max_parallel": 2, "budget_ms": 5000},
            "states": [
                {"id": "seed", "entry": True, "subagent": {"prompt": "Seed."}, "outputs": [{"name": "o", "type": "json"}]},
                {
                    "id": "act",
                    "subagent": {"prompt": "Act."},
                    "inputs": [{"name": "data", "type": "json", "from": "seed.o"}],
                    "max_entries": 2,
                },
            ],
            "transitions": [
                {"from": "seed", "to": "act", "when": {"output": "o", "path": "ready", "op": "eq", "value": False}},
            ],
        }
        self.assertEqual(
            canonicalize_factory_spec(machine),
            {
                "run": {
                    "failure_policy": "continue",
                    "max_parallel": 2,
                    "max_transitions": 20,
                    "max_children": 10_000,
                    "budget_ms": 5000,
                },
                "states": [
                    {
                        "id": "seed",
                        "entry": True,
                        "max_entries": 1,
                        "lifecycle": "task",
                        "retries": 0,
                        "failure_policy": "continue",
                        "subagent": {"prompt": "Seed."},
                        "outputs": [{"name": "o", "type": "json"}],
                    },
                    {
                        "id": "act",
                        "entry": False,
                        "max_entries": 2,
                        "subagent": {"prompt": "Act."},
                        "lifecycle": "task",
                        "retries": 0,
                        "failure_policy": "continue",
                        "inputs": [{"name": "data", "type": "json", "from": "seed.o"}],
                    }
                ],
                "transitions": [
                    {
                        "from": "seed",
                        "to": "act",
                        "on": "settled",
                        "when": {"output": "o", "path": "ready", "op": "eq", "value": False},
                    }
                ],
            },
        )

    def test_does_not_mutate_input(self) -> None:
        dag = {"nodes": [{"id": "a", "subagent": {"prompt": "p"}, "outputs": [{"name": "o", "type": "json"}]}]}
        snapshot = {"nodes": [dict(dag["nodes"][0])]}
        result = canonicalize_factory_spec(dag)
        result["states"][0]["subagent"]["prompt"] = "mutated"
        result["states"][0]["outputs"][0]["type"] = "text"
        self.assertEqual(dag["nodes"][0]["subagent"]["prompt"], "p")
        self.assertEqual(dag["nodes"][0]["outputs"][0]["type"], "json")
        self.assertEqual(snapshot["nodes"][0]["id"], "a")

        machine = {
            "states": [
                state("a", entry=True, outputs=[{"name": "o", "type": "json"}]),
                state("b", inputs=[{"name": "i", "type": "json", "from": "a.o"}]),
            ],
            "transitions": [{"from": "a", "to": "b", "when": {"output": "o", "op": "exists"}}],
        }
        result = canonicalize_factory_spec(machine)
        result["states"][0]["outputs"][0]["type"] = "mutated"
        result["transitions"][0]["when"]["output"] = "mutated"
        self.assertEqual(machine["states"][0]["outputs"][0]["type"], "json")
        self.assertEqual(machine["transitions"][0]["when"]["output"], "o")




# ---------------------------------------------------------------------------
# Dag compilation: the dag sugar compiles to machine form
# ---------------------------------------------------------------------------


class CompileFactoryDagTest(unittest.TestCase):
    def test_chain_compiles(self) -> None:
        dag = {
            "nodes": [
                node("a", outputs=[{"name": "o", "type": "text"}]),
                node("b", depends_on=["a"]),
                node("c", depends_on=["b"]),
            ]
        }
        machine = _compile_dag(dag)
        self.assertEqual(
            machine,
            {
                "states": [
                    {"id": "a", "entry": True, "max_entries": 1, "subagent": "worker", "outputs": [{"name": "o", "type": "text"}]},
                    {"id": "b", "entry": False, "max_entries": 1, "subagent": "worker"},
                    {"id": "c", "entry": False, "max_entries": 1, "subagent": "worker"},
                ],
                "transitions": [
                    {"from": "a", "to": "b"},
                    {"from": "b", "to": "c"},
                ],
            },
        )

    def test_diamond_compiles_the_fan_in_to_one_join_transition(self) -> None:
        # Review finding: a fan-in node's full effective dependency set
        # compiles to ONE join transition that waits for every predecessor.
        # Per-edge transitions would let d start after only b (or c) settled
        # and then block the other transition at max_entries, so d could run
        # with a missing input.
        dag = {
            "run": {"failure_policy": "continue", "max_parallel": 3, "budget_ms": 5000},
            "nodes": [
                node("a", outputs=[{"name": "o", "type": "text"}]),
                node("b", depends_on=["a"], outputs=[{"name": "o", "type": "text"}]),
                node("c", depends_on=["a"], outputs=[{"name": "o", "type": "text"}]),
                node(
                    "d",
                    depends_on=["b", "c"],
                    inputs=[{"name": "left", "type": "text", "from": "b.o"}, {"name": "right", "type": "text", "from": "c.o"}],
                    budget_ms=4000,
                ),
            ],
        }
        machine = _compile_dag(dag)
        self.assertEqual(
            machine,
            {
                "run": {"failure_policy": "continue", "max_parallel": 3, "budget_ms": 5000},
                "states": [
                    {"id": "a", "entry": True, "max_entries": 1, "subagent": "worker", "outputs": [{"name": "o", "type": "text"}]},
                    {"id": "b", "entry": False, "max_entries": 1, "subagent": "worker", "outputs": [{"name": "o", "type": "text"}]},
                    {"id": "c", "entry": False, "max_entries": 1, "subagent": "worker", "outputs": [{"name": "o", "type": "text"}]},
                    {
                        "id": "d",
                        "entry": False,
                        "max_entries": 1,
                        "subagent": "worker",
                        "budget_ms": 4000,
                        "inputs": [
                            {"name": "left", "type": "text", "from": "b.o"},
                            {"name": "right", "type": "text", "from": "c.o"},
                        ],
                    },
                ],
                "transitions": [
                    {"from": "a", "to": "b"},
                    {"from": "a", "to": "c"},
                    {"from": ["b", "c"], "to": "d"},
                ],
            },
        )

    def test_wide_fan_in_stays_one_join_per_target(self) -> None:
        # 300 predecessors, data edges plus depends_on: the target's compiled
        # machine carries exactly ONE join transition listing them all.
        sources = [node(f"s{i}", outputs=[{"name": "o", "type": "text"}]) for i in range(300)]
        target = node(
            "t",
            depends_on=[f"s{i}" for i in range(0, 300, 2)],
            inputs=[{"name": f"i{i}", "type": "text", "from": f"s{i}.o"} for i in range(1, 300, 2)],
        )
        machine = _compile_dag({"nodes": [*sources, target]})
        self.assertEqual(len(machine["transitions"]), 1)
        join = machine["transitions"][0]
        self.assertEqual(join["to"], "t")
        self.assertEqual(set(join["from"]), {f"s{i}" for i in range(300)})

    def test_control_only_dependency_waits_too(self) -> None:
        # The join carries depends_on-only edges as well: a node with a
        # control-only parent must still wait for that parent's settle.
        dag = {
            "nodes": [
                node("b", outputs=[{"name": "o", "type": "text"}]),
                node("c"),
                node("d", depends_on=["b", "c"], inputs=[{"name": "l", "type": "text", "from": "b.o"}]),
            ]
        }
        machine = _compile_dag(dag)
        # c contributes no data (d reads nothing from it), so the join waits
        # for it as a pure control-only parent.
        self.assertEqual(machine["transitions"], [{"from": ["b", "c"], "to": "d"}])

    def test_data_edge_alone_creates_a_transition(self) -> None:
        dag = {
            "nodes": [
                node("a", outputs=[{"name": "o", "type": "text"}]),
                node("b", inputs=[{"name": "i", "type": "text", "from": "a.o"}]),
            ]
        }
        machine = _compile_dag(dag)
        self.assertEqual(machine["states"][1]["entry"], False)
        self.assertEqual(machine["transitions"], [{"from": "a", "to": "b"}])

    def test_depends_on_and_input_edge_dedupe_into_one_transition(self) -> None:
        dag = {
            "nodes": [
                node("a", outputs=[{"name": "o", "type": "text"}]),
                node("b", depends_on=["a", "a"], inputs=[{"name": "i", "type": "text", "from": "a.o"}]),
            ]
        }
        machine = _compile_dag(dag)
        self.assertEqual(machine["transitions"], [{"from": "a", "to": "b"}])

    def test_explicit_empty_depends_on_still_enters(self) -> None:
        dag = {"nodes": [node("a", depends_on=[])]}
        machine = _compile_dag(dag)
        self.assertEqual(machine["states"][0]["entry"], True)
        self.assertEqual(machine["transitions"], [])

    def test_compiled_dag_and_handwritten_machine_canonicalize_identically(self) -> None:
        dag = {
            "run": {"failure_policy": "continue", "max_parallel": 2},
            "nodes": [
                node("a", outputs=[{"name": "o", "type": "text"}]),
                node("b", depends_on=["a"], budget_ms=1000),
            ],
        }
        machine = {
            "run": {"failure_policy": "continue", "max_parallel": 2},
            "states": [
                {"id": "a", "entry": True, "subagent": "worker", "outputs": [{"name": "o", "type": "text"}]},
                {"id": "b", "subagent": "worker", "max_entries": 1, "budget_ms": 1000},
            ],
            "transitions": [{"from": "a", "to": "b"}],
        }
        self.assertEqual(canonicalize_factory_spec(dag), canonicalize_factory_spec(machine))

        # The join form compiles identically too.
        diamond_dag = {
            "nodes": [
                node("a", outputs=[{"name": "o", "type": "text"}]),
                node("b", depends_on=["a"]),
                node("c", depends_on=["a"]),
                node("d", depends_on=["b", "c"]),
            ]
        }
        diamond_machine = {
            "states": [
                {"id": "a", "entry": True, "subagent": "worker", "outputs": [{"name": "o", "type": "text"}]},
                {"id": "b", "subagent": "worker", "max_entries": 1},
                {"id": "c", "subagent": "worker", "max_entries": 1},
                {"id": "d", "subagent": "worker", "max_entries": 1},
            ],
            "transitions": [
                {"from": "a", "to": "b"},
                {"from": "a", "to": "c"},
                {"from": ["b", "c"], "to": "d"},
            ],
        }
        self.assertEqual(canonicalize_factory_spec(diamond_dag), canonicalize_factory_spec(diamond_machine))


class TopologicalOrderTest(unittest.TestCase):
    def test_happy_path_respects_effective_dependencies(self) -> None:
        nodes = [
            node("z", inputs=[{"name": "i", "type": "text", "from": "m.o"}]),
            node("a"),
            node("m", outputs=[{"name": "o", "type": "text"}], depends_on=["a"]),
        ]
        self.assertEqual(topological_order(nodes), ["a", "m", "z"])

    def test_chain(self) -> None:
        nodes = [
            node("c", depends_on=["b"]),
            node("b", depends_on=["a"]),
            node("a"),
        ]
        self.assertEqual(topological_order(nodes), ["a", "b", "c"])

    def test_cycle_raises(self) -> None:
        nodes = [node("a", depends_on=["b"]), node("b", depends_on=["a"])]
        with self.assertRaises(ValueError) as ctx:
            topological_order(nodes)
        self.assertIn("contains a cycle", str(ctx.exception))

        self_cycle = [node("a", depends_on=["a"])]
        with self.assertRaises(ValueError) as ctx:
            topological_order(self_cycle)
        self.assertIn("contains a cycle", str(ctx.exception))

    def test_missing_dependency_raises(self) -> None:
        with self.assertRaises(ValueError) as ctx:
            topological_order([node("a", depends_on=["ghost"])])
        self.assertIn("depends on unknown node 'ghost'", str(ctx.exception))

    def test_duplicate_id_raises(self) -> None:
        with self.assertRaises(ValueError) as ctx:
            topological_order([node("a"), node("a")])
        self.assertIn("duplicate node id 'a'", str(ctx.exception))

    def test_malformed_nodes_raise(self) -> None:
        with self.assertRaises(ValueError):
            topological_order(["not an object"])  # type: ignore[list-item]
        with self.assertRaises(ValueError):
            topological_order([{"subagent": "w"}])
        with self.assertRaises(ValueError):
            topological_order([node("a", depends_on="b")])  # type: ignore[arg-type]
        with self.assertRaises(ValueError):
            topological_order([node("a", inputs="b")])  # type: ignore[arg-type]
        with self.assertRaises(ValueError):
            topological_order([node("a", inputs=["not an object"])])  # type: ignore[list-item]
        with self.assertRaises(ValueError):
            topological_order([node("a", inputs=[{"name": "i", "type": "text", "from": "nodot"}])])

    def test_stable_order_uses_input_position(self) -> None:
        nodes = [node("b"), node("c"), node("a"), node("d")]
        self.assertEqual(topological_order(nodes), ["b", "c", "a", "d"])


class ChildNameTest(unittest.TestCase):
    def test_short_state_ids_keep_their_slug(self) -> None:
        name = _child_name("0123456789abcdef", "collect", 0, 1)
        self.assertEqual(name, "sw-collect-012345-i0")
        self.assertLessEqual(len(name), 64)

    def test_long_state_ids_disambiguate_with_a_digest(self) -> None:
        one = _child_name("0123456789abcdef", "collect-findings-pass-one", 0, 1)
        two = _child_name("0123456789abcdef", "collect-findings-pass-two", 0, 1)
        self.assertNotEqual(one, two)
        self.assertLessEqual(len(one), 64)
        self.assertLessEqual(len(two), 64)
        self.assertNotEqual(_child_name("r", "collect", 0, 1), _child_name("r", "collect", 1, 1))
        self.assertTrue(_child_name("r", "collect", 0, 2).endswith("-a2"))


class SpawnLabelTest(unittest.TestCase):

    def test_configured_name_labels_the_first_instance_run_scoped(self) -> None:
        self.assertEqual(
            _spawn_label("reviewer", "0123456789abcdef", "reviewing", 0, 1),
            "012345-reviewer",
        )

    def test_two_runs_of_one_machine_never_share_a_label(self) -> None:
        one = _spawn_label("impl-build", "0123456789abcdef", "implement", 0, 1)
        two = _spawn_label("impl-build", "fedcba9876543210", "implement", 0, 1)
        self.assertEqual(one, "012345-impl-build")
        self.assertEqual(two, "fedcba-impl-build")
        self.assertNotEqual(one, two)

    def test_configured_name_keeps_the_generated_suffixes_when_disambiguating(self) -> None:
        self.assertEqual(_spawn_label("reviewer", "r", "reviewing", 1, 1), "r-reviewer-i1")
        self.assertEqual(_spawn_label("reviewer", "r", "reviewing", 0, 2), "r-reviewer-a2")
        self.assertEqual(_spawn_label("reviewer", "r", "reviewing", 2, 3), "r-reviewer-i2-a3")
        self.assertNotEqual(
            _spawn_label("reviewer", "r", "reviewing", 0, 1), _spawn_label("reviewer", "r", "reviewing", 1, 1)
        )

    def test_absent_configured_name_falls_back_to_the_generated_label(self) -> None:
        self.assertEqual(
            _spawn_label(None, "0123456789abcdef", "collect", 0, 1),
            _child_name("0123456789abcdef", "collect", 0, 1),
        )

    def test_suffixed_labels_stay_within_the_host_cap(self) -> None:
        long_name = "x" * SUBAGENT_NAME_MAX_LENGTH
        prefixed_base = f"r-{long_name}"
        digest = hashlib.sha256(prefixed_base.encode("utf-8")).hexdigest()[:16]
        first = _spawn_label(long_name, "r", "a", 0, 1)
        self.assertLessEqual(len(first), SUBAGENT_NAME_MAX_LENGTH)
        self.assertIn(digest, first)
        second = _spawn_label(long_name, "r", "a", 1, 1)
        self.assertLessEqual(len(second), SUBAGENT_NAME_MAX_LENGTH)
        self.assertTrue(second.endswith("-i1"))
        self.assertIn(digest, second)
        sharing_prefix = "x" * (SUBAGENT_NAME_MAX_LENGTH - 1) + "y"
        other = _spawn_label(sharing_prefix, "r", "a", 1, 1)
        self.assertNotEqual(second, other)
        self.assertLessEqual(len(other), SUBAGENT_NAME_MAX_LENGTH)
        for instance_index, attempt in ((0, 2), (9, 12), (1000000, 99)):
            self.assertLessEqual(
                len(_spawn_label(long_name, "r", "a", instance_index, attempt)),
                SUBAGENT_NAME_MAX_LENGTH,
                (instance_index, attempt),
            )


class FactoryHelpTest(unittest.TestCase):

    def test_factory_help_returns_the_full_reference(self) -> None:
        doc = rlm_module.rlm.factory.help()
        self.assertIsInstance(doc, str)
        self.assertEqual(doc, factory_module.FACTORY_HELP)

        for heading in (
            "# Factory",
            "## Store the spec",
            "## Authoring reference",
            "## Dag form",
            "## Run and steer",
            "## Safety",
        ):
            self.assertIn(heading, doc)

        flat = " ".join(doc.split())
        self.assertIn("The factory is opt-in: it ships disabled", flat)
        self.assertIn("`/factory on` (`/factory off` disables it again, `/factory status` reports it;", flat)
        self.assertIn("the persisted setting is `factory.enabled` in the agent dir's settings.json", flat)
        self.assertIn("every `rlm.factory` call except `help()`", flat)
        self.assertIn("every factory harness write (`create_factory` and updates of factory entries)", flat)
        self.assertIn(factory_module.FACTORY_DISABLED_MESSAGE, flat)
        self.assertIn("`help()` answers while disabled", flat)
        self.assertIn("`eq`, `ne`, `gt`, `gte`, `lt`, `lte`, `exists`, `contains`", flat)
        self.assertIn("over the from-state's latest settle", flat)
        self.assertIn('**foreach**: `{"over": "<input>", "max": 1..256}`', flat)
        self.assertIn("expands one entry into one child per item of the named `json` input", flat)
        self.assertIn(
            "`run.max_parallel` (1..64, default 8) is the run's global budget of "
            "simultaneously running instances",
            flat,
        )
        self.assertIn("not a per-node limit", flat)
        self.assertIn("Dead configurations fail loudly, never wedge", flat)
        self.assertIn("nothing in flight and nothing pending", flat)
        self.assertIn("`stop(run_id)` cancels every running child of the run (idempotent)", flat)
        self.assertIn("`resume(run_id)` continues a paused run and raises on a non-paused one", flat)

        self.assertIn('result = await rlm.factory.run("pr-manager")', doc)
        self.assertIn('status = await rlm.factory.status(result["run_id"])', doc)

        self.assertIn('findings": ["at most three one-line findings"]', doc)
        self.assertIn("capped at the eight most relevant", doc)
        self.assertIn(
            "an unbounded payload truncates at the cap, fails to capture, "
            "and fails the producing state",
            flat,
        )
        self.assertIn("is retried once and then FAILS the producing", flat)
        self.assertIn("the answer stays preserved under `needs_verify`", flat)

        self.assertIn(
            "The machine library: one folder per machine, either a machine directory "
            "(`machine.toml`) or a `MACHINE.md` file (frontmatter plus one fenced "
            "`machine-spec` block), resolved from two levels — the bundled seeds "
            "shipped inside the runtime (visible in every install; "
            "`PRIME_AGENT_MACHINES_DIR` redirects the level at a team directory) "
            "first, the personal `machines/` library under the agent dir second",
            flat,
        )
        self.assertIn(
            "`prime-agent factory list | import | export` manages them: list shows "
            "what loads (broken folders print as warnings), import checks the spec "
            "like a stored one so an invalid machine never persists, and export "
            "copies a library MACHINE.md verbatim to a fresh path (an existing "
            "target is refused, never overwritten)",
            flat,
        )
        self.assertIn(
            "`rlm.factory.run('<name>')` runs a library machine directly without "
            "creating a harness entry; a machine that exists but is broken names "
            "its errors instead of pretending the name is unknown",
            flat,
        )
        self.assertIn(
            "The bundled seeds are `builder`, `pr-manager`, and `review-sweep`", flat
        )


        self.assertIn("The optional `name` labels the spawned children", flat)
        self.assertIn("the spawn label is `<run6>-name`", flat)
        self.assertIn("unique across the machine's states", flat)
        self.assertIn("a name another state's name can suffix onto, `foo` vs `foo-i1`, is rejected at write time", flat)

    def test_help_advertises_only_calls_the_namespace_has(self) -> None:
        doc = rlm_module.rlm.factory.help()
        flat = " ".join(doc.split())
        advertised = sorted(set(re.findall(r"rlm\.factory\.(\w+)\(", doc)))
        namespace = rlm_module.rlm.factory
        missing = [name for name in advertised if not hasattr(namespace, name)]
        self.assertEqual(missing, [])
        for name in ("run", "status", "stop", "graph", "watch"):
            self.assertIn(name, advertised)
        for name in ("run", "status", "stop", "resume", "help", "graph", "watch"):
            self.assertTrue(hasattr(namespace, name), name)




class FactorySettingReadTest(unittest.TestCase):

    def setUp(self) -> None:
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.settings_path = Path(temp.name) / "settings.json"
        previous = os.environ.get("PRIME_AGENT_CODING_AGENT_DIR")
        os.environ["PRIME_AGENT_CODING_AGENT_DIR"] = str(Path(temp.name))

        def restore() -> None:
            if previous is None:
                os.environ.pop("PRIME_AGENT_CODING_AGENT_DIR", None)
            else:
                os.environ["PRIME_AGENT_CODING_AGENT_DIR"] = previous

        self.addCleanup(restore)

    def write_settings(self, document: Any) -> None:
        self.settings_path.write_text(json.dumps(document), encoding="utf-8")

    def test_round_trips_the_real_settings_document_shape(self) -> None:
        document = {
            "defaultProvider": "prime-inference",
            "defaultModel": "internal/glm-5.3-fast",
            "rlmMaxDepth": 2,
            "theme": "dark",
            "agentTraces": {"enabled": False},
            "telemetry": {"enabled": None, "noticeShown": True},
            "terminal": {"showImages": True},
            "factory": {"enabled": True},
        }
        self.write_settings(document)
        self.assertTrue(factory_module.factory_enabled())
        document["factory"] = {"enabled": False}
        self.write_settings(document)
        self.assertFalse(factory_module.factory_enabled())

    def test_the_read_survives_its_first_call_and_rereads_on_a_rewrite(self):
        self.assertFalse(factory_module.factory_enabled())
        self.write_settings({"factory": {"enabled": True}})
        self.assertTrue(factory_module.factory_enabled())
        self.write_settings({"factory": {"enabled": False}})
        self.assertFalse(factory_module.factory_enabled())
        self.assertFalse(factory_module.factory_enabled())

    def test_missing_or_wrong_typed_settings_read_as_disabled(self) -> None:
        self.assertFalse(factory_module.factory_enabled())
        self.write_settings({})
        self.assertFalse(factory_module.factory_enabled())
        for document in (
            {"factory": None},
            {"factory": "enabled"},
            {"factory": {"enabled": None}},
            {"factory": {"enabled": "true"}},
            {"factory": {"enabled": 1}},
        ):
            self.write_settings(document)
            self.assertFalse(factory_module.factory_enabled(), str(document))
        self.write_settings({"factory": {"enabled": True, "extra": "ignored"}})
        self.assertTrue(factory_module.factory_enabled())
        self.settings_path.write_text("{ not json", encoding="utf-8")
        self.assertFalse(factory_module.factory_enabled())




def async_test(coroutine):

    def wrapper(self):
        return asyncio.run(coroutine(self))

    wrapper.__name__ = coroutine.__name__
    return wrapper


async def yield_loop_turn() -> None:
    resumed = asyncio.Event()
    asyncio.get_running_loop().call_soon(resumed.set)
    await resumed.wait()


class FakeClock:

    def __init__(self, start: float = 1000.0, advance_per_collect: float = 0.0) -> None:
        self.now = start
        self.advance_per_collect = advance_per_collect

    def __call__(self) -> float:
        return self.now

    def advance(self, seconds: float) -> None:
        self.now += seconds


class ClockSleep:

    def __init__(self, clock: FakeClock) -> None:
        self.clock = clock
        self.sleeps: list[float] = []

    async def __call__(self, seconds: float) -> None:
        self.sleeps.append(seconds)
        self.clock.advance(seconds)


async def turn_sleep(seconds: float) -> None:
    await asyncio.sleep(0.01)


class GatedSleep:

    def __init__(self) -> None:
        self.sleeps: list[float] = []
        self.entered = asyncio.Event()
        self.release = asyncio.Event()

    async def __call__(self, seconds: float) -> None:
        self.sleeps.append(seconds)
        self.entered.set()
        await self.release.wait()


def _node_of_name(name: str) -> str:
    parts = name.split("-")
    if parts[0] == "sw" and len(parts) > 2:
        return parts[1]
    if len(parts[0]) == 6 and all(char in "0123456789abcdef" for char in parts[0]):
        base = parts[1:]
        while len(base) > 1 and re.fullmatch(r"i[1-9][0-9]*|a[2-9][0-9]*", base[-1]):
            base = base[:-1]
        return "-".join(base)
    return name


class FakeHost:

    def __init__(self, clock: FakeClock | None = None) -> None:
        self.calls: list[tuple[str, dict[str, Any]]] = []
        self.notices: list[dict[str, Any]] = []
        self.children: dict[str, dict[str, Any]] = {}
        self.counter = 0
        self.collects = 0
        self.clock = clock
        self.advance_per_run: float = 0.0
        self.outcomes: dict[str, dict[str, Any]] = {}
        self.child_outcomes: dict[str, dict[str, Any]] = {}
        self.rate_limit_first: dict[str, int] = {}
        self.rate_limit_forever: set[str] = set()
        self.gates: dict[tuple[str, int], asyncio.Event] = {}
        self.gate_entries: dict[tuple[str, int], asyncio.Event] = {}
        self._call_indices: dict[str, int] = {}
        # factory.compile replies by machine directory path or library
        # name (the Rust loader's answer, scripted).
        self.compiled: dict[str, dict[str, Any]] = {}
        # factory.describe replies by library name (the drill-in's template).
        self.described: dict[str, dict[str, Any]] = {}
        # Emit-state children: with session_root set, each spawn gets a real
        # session dir; ``emitted[node]`` is written there as the child's
        # accepted outputs at spawn, and ``on_message`` runs on every
        # agent_message.send (a child answering a repair request).
        self.session_root: Path | None = None
        self.emitted: dict[str, dict[str, Any]] = {}
        self.on_message: Callable[[dict[str, Any]], None] | None = None
        self.check_errors: dict[str, str] = {}
        self.factory_task_busy_until_collect: dict[str, int] = {}
        self.deleted: dict[str, dict[str, Any]] = {}
        # factory.validate answers no errors and the Rust max_transitions
        # bound unless a test scripts them.
        self.validate_errors: list[str] = []
        self.max_transitions_bound = 10_000

    def gate(self, request_type: str, call_number: int) -> asyncio.Event:
        """Suspend the call_number-th call of that type on a returned event."""
        event = asyncio.Event()
        self.gates[(request_type, call_number)] = event
        self.gate_entries[(request_type, call_number)] = asyncio.Event()
        return event

    def gate_entered(self, request_type: str, call_number: int) -> asyncio.Event:
        return self.gate_entries[(request_type, call_number)]

    def calls_of(self, request_type: str) -> list[dict[str, Any]]:
        return [payload for kind, payload in self.calls if kind == request_type]

    def spawn_calls(self, node_id: str) -> list[dict[str, Any]]:
        return [p for p in self.calls_of("rlm.run") if _node_of_name(p["kwargs"]["name"]) == node_id]

    def deleted_targets(self) -> list[str]:
        return [p["target"] for p in self.calls_of("rlm.delete_subagent")]

    def notice_kinds(self) -> list[str]:
        return [notice["kind"] for notice in self.notices]

    @staticmethod
    def _entry(
        *,
        child_id: str,
        name: str,
        status: str,
        settled: bool,
        answer: str | None = None,
        error: str | None = None,
        duration_ms: int = 5,
        factory_task_busy: bool | None = False,
    ) -> dict[str, Any]:
        entry: dict[str, Any] = {
            "rlm_child_id": child_id,
            "session_name": name,
            "session_dir": f"/tmp/{child_id}",
            "status": status,
            "settled": settled,
            "tool_use_count": 1,
            "duration_ms": duration_ms,
        }
        if factory_task_busy is not None:
            entry["factory_task_busy"] = factory_task_busy
        if answer is not None:
            compact = " ".join(answer.split())
            entry["answer_preview"] = (
                compact[:HOST_ANSWER_PREVIEW_CHARS - 3] + "..."
                if len(compact) > HOST_ANSWER_PREVIEW_CHARS
                else compact
            )
            entry["answer_text"] = answer
        if error is not None:
            entry["error"] = error
        return entry

    async def __call__(self, request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
        payload = payload or {}
        gate = None
        if request_type in ("rlm.collect", "rlm.delete_subagent", "rlm.run", "factory.progress", "factory.check"):
            index = self._call_indices.get(request_type, 0) + 1
            self._call_indices[request_type] = index
            gate = self.gates.pop((request_type, index), None)
            if gate is not None:
                entry_event = self.gate_entries.pop((request_type, index), None)
                if entry_event is not None:
                    entry_event.set()
        if gate is not None:
            await gate.wait()
        if request_type == "rlm.run":
            name = payload["kwargs"]["name"]
            node_id = _node_of_name(name)
            if any(child["name"] == name for child in self.children.values()):
                raise RuntimeError(
                    f'Agent name "{name}" is unavailable: an agent of that '
                    "name already exists at depth 1 under this parent"
                )
            attempted = len(
                [
                    p
                    for kind, p in self.calls
                    if kind == "rlm.run" and _node_of_name(p["kwargs"]["name"]) == node_id
                ]
            )
            self.calls.append((request_type, payload))
            if self.clock is not None:
                self.clock.advance(self.advance_per_run)
            limit = self.rate_limit_first.get(node_id, 0) + (999 if node_id in self.rate_limit_forever else 0)
            if attempted < limit:
                raise RuntimeError("429 rate limit exceeded")
            self.counter += 1
            child_id = f"child-{self.counter}"
            self.children[child_id] = {"name": name, "node": node_id}
            session_dir = f"/tmp/{child_id}"
            if self.session_root is not None:
                session_dir = str(self.session_root / child_id)
                Path(session_dir).mkdir(parents=True, exist_ok=True)
                if node_id in self.emitted:
                    Path(session_dir, FACTORY_OUTPUTS_FILE).write_text(
                        json.dumps(self.emitted[node_id]), encoding="utf-8"
                    )
            return {
                "rlm_child_id": child_id,
                "name": name,
                "session_dir": session_dir,
                "model": "fake-model",
            }
        self.calls.append((request_type, payload))
        if request_type == "rlm.collect":
            self.collects += 1
            if self.clock is not None:
                self.clock.advance(self.clock.advance_per_collect)
            results = []
            for target in payload["targets"]:
                child = self.children.get(target)
                if target in self.deleted:
                    results.append(
                        self._entry(
                            child_id=target,
                            name=self.deleted[target]["name"],
                            status="cancelled",
                            settled=True,
                            error="deleted",
                        )
                    )
                    continue
                if child is None:
                    continue
                outcome = (
                    self.child_outcomes.get(target)
                    or self.outcomes.get(child["node"])
                    or {"status": "done", "answer": f"answer-{child['node']}"}
                )
                factory_task_busy = outcome.get(
                    "factory_task_busy",
                    self.collects <= self.factory_task_busy_until_collect.get(child["node"], 0),
                )
                if outcome["status"] == "running":
                    results.append(
                        self._entry(
                            child_id=target,
                            name=child["name"],
                            status="running",
                            settled=False,
                            factory_task_busy=factory_task_busy,
                        )
                    )
                    continue
                results.append(
                    self._entry(
                        child_id=target,
                        name=child["name"],
                        status=outcome["status"],
                        settled=True,
                        answer=outcome.get("answer"),
                        error=outcome.get("error"),
                        duration_ms=outcome.get("duration_ms", 5),
                        factory_task_busy=factory_task_busy,
                    )
                )
            return {"results": results}
        if request_type == "rlm.list_subagents":
            return {
                "subagents": [
                    {
                        "rlm_child_id": child_id,
                        "session_name": child["name"],
                        "session_dir": f"/tmp/{child_id}",
                        "status": "running",
                    }
                    for child_id, child in self.children.items()
                ]
            }
        if request_type == "rlm.delete_subagent":
            target = payload["target"]
            child = self.children.pop(target, None)
            if child is not None:
                self.deleted[target] = child
            return {
                "subagent": {
                    "rlm_child_id": target,
                    "session_name": child["name"] if child else "unknown",
                    "session_dir": f"/tmp/{target}",
                    "status": "cancelled",
                },
                "outcome": "deleted",
            }
        if request_type == "factory.progress":
            self.notices.append(payload)
            return {}
        if request_type == "factory.compile":
            key = (payload or {}).get("path") or (payload or {}).get("name")
            if key not in self.compiled:
                raise RuntimeError(f"no library machine named {key!r} (machines: none)")
            return self.compiled[key]
        if request_type == "factory.describe":
            name = (payload or {}).get("name")
            if name not in self.described:
                raise RuntimeError(f"no library machine named {name!r} (machines: none)")
            return self.described[name]
        if request_type == "factory.validate":
            return {"errors": list(self.validate_errors), "max_transitions": self.max_transitions_bound}
        if request_type == "agent_message.send":
            if self.on_message is not None:
                self.on_message(payload or {})
            return {"deliveryStatus": "delivered"}
        if request_type == "factory.check":
            error = self.check_errors.get(json.dumps((payload or {}).get("outputs"), sort_keys=True))
            if error is not None:
                raise RuntimeError(error)
            return {}
        raise AssertionError(f"unexpected host request type {request_type!r}")


class DeleteFailsHost(FakeHost):

    async def __call__(self, request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
        if request_type == "rlm.delete_subagent":
            self.calls.append((request_type, payload or {}))
            raise RuntimeError("delete_subagent: child already gone")
        return await super().__call__(request_type, payload)


class StaleCollectHost(FakeHost):

    def __init__(self, clock: "FakeClock | None" = None, *, stale_collect: int):
        super().__init__(clock=clock)
        self.stale_collect = stale_collect
        self.computed = asyncio.Event()
        self.release = asyncio.Event()

    async def __call__(self, request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
        result = await super().__call__(request_type, payload)
        if request_type == "rlm.collect" and self.collects == self.stale_collect:
            self.computed.set()
            await self.release.wait()
        return result


class LateAnswerHost(FakeHost):

    def __init__(self, clock: "FakeClock | None" = None, late_children: "set[str] | frozenset[str]" = frozenset()):
        super().__init__(clock=clock)
        self.late_children = set(late_children)
        self.collects_of: dict[str, int] = {}

    async def __call__(self, request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
        payload = payload or {}
        if request_type == "rlm.collect":
            late = [t for t in payload["targets"] if t in self.late_children and self.collects_of.get(t, 0) == 0]
            if late:
                for target in late:
                    self.collects_of[target] = self.collects_of.get(target, 0) + 1
                self.calls.append((request_type, payload))
                self.collects += 1
                if self.clock is not None:
                    self.clock.advance(self.clock.advance_per_collect)
                return {
                    "results": [
                        self._entry(
                            child_id=target,
                            name=self.children[target]["name"],
                            status="done",
                            settled=True,
                        )
                        for target in late
                    ]
                }
        return await super().__call__(request_type, payload)


class DeadNoticeHost(FakeHost):

    async def __call__(self, request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
        if request_type == "factory.progress":
            self.calls.append((request_type, payload or {}))
            raise RuntimeError("bridge dead")
        return await super().__call__(request_type, payload)




class _ExecutorTestCase(unittest.TestCase):

    def setUp(self) -> None:
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.harness = HarnessState(Path(temp.name) / "harness_state.json")
        self.harness.create_subagent("Worker", "Do the work carefully.", id="worker")
        self.clock = FakeClock()
        self.host = FakeHost(clock=self.clock)
        self.sleeps = ClockSleep(self.clock)
        self.executor = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        previous_executor = factory_module._DEFAULT_EXECUTOR
        factory_module._DEFAULT_EXECUTOR = self.executor
        self.addCleanup(lambda: setattr(factory_module, "_DEFAULT_EXECUTOR", previous_executor))
        patcher = patch.object(rlm_module, "host_request", self.host)
        patcher.start()
        self.addCleanup(patcher.stop)
        agent_temp = TemporaryDirectory()
        self.addCleanup(agent_temp.cleanup)
        self.settings_path = Path(agent_temp.name) / "settings.json"
        self.write_settings({"factory": {"enabled": True}})
        self._isolate_agent_dir(agent_temp.name)

    def write_settings(self, document: Any) -> None:
        self.settings_path.write_text(json.dumps(document), encoding="utf-8")

    def _isolate_agent_dir(self, agent_dir: str) -> None:
        previous = os.environ.get("PRIME_AGENT_CODING_AGENT_DIR")
        os.environ["PRIME_AGENT_CODING_AGENT_DIR"] = agent_dir

        def restore() -> None:
            if previous is None:
                os.environ.pop("PRIME_AGENT_CODING_AGENT_DIR", None)
            else:
                os.environ["PRIME_AGENT_CODING_AGENT_DIR"] = previous

        self.addCleanup(restore)

    def disable_factory(self) -> None:
        self.write_settings({"factory": {"enabled": False}})

    async def wait_until(self, predicate, *, max_polls: int = 50_000) -> None:
        for _ in range(max_polls):
            if predicate():
                return
            await yield_loop_turn()
        self.fail("condition never became true")


    def store_factory(self, dag: dict[str, Any], spec_id: str = "sw") -> None:
        self.harness.create_factory("Factory", "Factory content", id=spec_id, dag=dag)

    def store_machine(self, machine: dict[str, Any], spec_id: str = "sw") -> None:
        self.harness.create_factory("Factory", "Factory content", id=spec_id, machine=machine)

    def node(self, node_id: str, **overrides: Any) -> dict[str, Any]:
        base: dict[str, Any] = {"id": node_id, "subagent": "worker"}
        base.update(overrides)
        return base

    async def start(self, spec_id: str = "sw") -> dict[str, Any]:
        return await rlm_module.rlm.factory.run(spec_id)


class FactoryOptInGateTest(_ExecutorTestCase):


    @async_test
    async def test_run_proceeds_when_the_enabled_setting_is_written(self) -> None:
        self.store_factory({"nodes": [self.node("a")]}, spec_id="sw")
        result = await self.start()
        self.assertIn("run_id", result)
        self.assertEqual(result["started"], ["a"])
        self.assertTrue(self.host.calls)

    @async_test
    async def test_empty_settings_refuse_run_with_the_exact_message(self) -> None:
        self.store_factory({"nodes": [self.node("a")]}, spec_id="sw")
        self.write_settings({})
        with self.assertRaises(ValueError) as raised:
            await self.start()
        self.assertEqual(str(raised.exception), "the factory is disabled; run /factory on to enable it")
        self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)
        self.assertEqual(self.host.calls, [])
        self.settings_path.unlink()
        with self.assertRaises(ValueError) as raised:
            await self.start()
        self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)
        self.assertEqual(self.host.calls, [])

    @async_test
    async def test_status_stop_and_resume_refuse_with_the_exact_message(self) -> None:
        self.store_factory({"nodes": [self.node("a")]}, spec_id="sw")
        result = await self.start()
        run_id = result["run_id"]
        self.disable_factory()
        for call in (
            rlm_module.rlm.factory.status(run_id),
            rlm_module.rlm.factory.stop(run_id),
            rlm_module.rlm.factory.resume(run_id),
        ):
            with self.assertRaises(ValueError) as raised:
                await call
            self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)

    @async_test
    async def test_graph_and_watch_refuse_with_the_exact_message(self) -> None:
        self.store_factory({"nodes": [self.node("a")]}, spec_id="sw")
        result = await self.start()
        run_id = result["run_id"]
        self.disable_factory()
        for call in (
            rlm_module.rlm.factory.graph(run_id),
            rlm_module.rlm.factory.graph(),
            rlm_module.rlm.factory.graph("sw"),
            rlm_module.rlm.factory.watch(run_id, 0.5),
        ):
            with self.assertRaises(ValueError) as raised:
                await call
            self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)

    @async_test
    async def test_the_activity_lane_refuses_while_disabled(self) -> None:
        self.store_factory({"nodes": [self.node("a")]}, spec_id="sw")
        result = await self.start()
        run_id = result["run_id"]
        self.disable_factory()
        for action in ("graph", "watch", "status", "run", "stop", "resume"):
            request: dict[str, Any] = {"action": action}
            if action in ("graph", "watch", "status", "stop", "resume"):
                request["runId"] = run_id
            if action == "run":
                request["specId"] = "sw"
            with self.assertRaises(ValueError) as raised:
                await self.executor.activity(request)
            self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)

    def test_help_answers_while_disabled(self) -> None:
        self.disable_factory()
        doc = rlm_module.rlm.factory.help()
        self.assertEqual(doc, factory_module.FACTORY_HELP)
        self.assertIn("The factory is opt-in", doc)


    def test_create_factory_refuses_while_disabled(self) -> None:
        self.disable_factory()
        with self.assertRaises(ValueError) as raised:
            self.harness.create_factory("Factory", "Never stores.", id="sw", dag={"nodes": [self.node("a")]})
        self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)
        self.assertEqual(self.harness.list("factory"), [])
        with self.assertRaises(ValueError) as raised:
            self.harness.create_factory("Broken", "Never stores.", id="bad", dag={"nodes": []})
        self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)
        self.assertEqual(self.harness.list("factory"), [])
        with self.assertRaises(ValueError) as raised:
            self.harness.create(
                "factory",
                "Generic",
                "content",
                id="generic",
                arguments={"dag": {"nodes": [self.node("a")]}},
            )
        self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)
        self.assertEqual(self.harness.list("factory"), [])

    def test_factory_entry_updates_refuse_while_disabled(self) -> None:
        self.store_factory({"nodes": [self.node("a")]}, spec_id="sw")
        self.disable_factory()
        with self.assertRaises(ValueError) as raised:
            self.harness.update_factory("sw", "Factory", "content updated")
        self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)
        with self.assertRaises(ValueError) as raised:
            self.harness.update("factory", "sw", "Factory", "content updated")
        self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)
        with self.assertRaises(ValueError) as raised:
            self.harness.upsert(
                "factory",
                "Factory",
                "content",
                id="upserted",
                arguments={"dag": {"nodes": [self.node("a")]}},
            )
        self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)
        self.assertEqual(self.harness.get("factory", "sw").content, "Factory content")
        self.assertEqual(self.harness.list("factory"), [self.harness.get("factory", "sw")])

    def test_delete_stays_available_while_disabled(self) -> None:
        self.store_factory({"nodes": [self.node("a")]}, spec_id="sw")
        self.disable_factory()
        self.assertTrue(self.harness.delete_factory("sw"))
        self.assertIsNone(self.harness.get("factory", "sw"))


class FactoryExecutorTest(_ExecutorTestCase):


    def corrupt_stored_spec(self, spec_id: str, spec: Any, *, key: str = "dag") -> None:
        entry = self.harness.get("factory", spec_id)
        entry.arguments = {key: spec}

    def state_report(self, status: dict[str, Any], state_id: str) -> dict[str, Any]:
        return next(entry for entry in status["nodes"] if entry["id"] == state_id)

    def events_of(self, status: dict[str, Any], kind: str) -> list[dict[str, Any]]:
        return [event for event in status["events"] if event["kind"] == kind]

    def all_events_of(self, run_result: dict[str, Any], kind: str) -> list[dict[str, Any]]:
        run = self.executor._runs[run_result["run_id"]]
        return [event for event in run.events if event["kind"] == kind]

    async def settle(self, run_result: dict[str, Any], *, max_polls: int = 50_000) -> dict[str, Any]:
        run_id = run_result["run_id"]
        for _ in range(max_polls):
            run = self.executor._runs[run_id]
            if run.state != "running":
                return await rlm_module.rlm.factory.status(run_id)
            await yield_loop_turn()
        self.fail(f"run {run_id} never left the running state")

    def node_status(self, status: dict[str, Any], node_id: str) -> dict[str, Any]:
        return next(entry for entry in status["nodes"] if entry["id"] == node_id)


    @async_test
    async def test_run_rejects_invalid_dag_and_starts_nothing(self) -> None:
        self.store_factory({"nodes": [{"id": "a", "subagent": "worker"}]}, spec_id="empty")
        self.corrupt_stored_spec("empty", {"nodes": []})
        self.store_factory({"nodes": [{"id": "a", "subagent": "worker"}]}, spec_id="cyclic")
        self.corrupt_stored_spec(
            "cyclic",
            {
                "nodes": [
                    {"id": "a", "subagent": "worker", "depends_on": ["b"]},
                    {"id": "b", "subagent": "worker", "depends_on": ["a"]},
                ]
            },
        )
        self.host.validate_errors = ["factory dag must declare at least one node"]
        for spec_id in ("empty", "cyclic"):
            with self.assertRaisesRegex(ValueError, "factory"):
                await self.start(spec_id)
        self.assertEqual(self.host.calls_of("rlm.run"), [])

    @async_test
    async def test_run_lists_all_missing_subagent_references(self) -> None:
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": "ghost-a"},
                    {"id": "b", "subagent": "ghost-b"},
                ],
            }
        )
        with self.assertRaises(ValueError) as ctx:
            await self.start()
        self.assertIn("ghost-a", str(ctx.exception))
        self.assertIn("ghost-b", str(ctx.exception))
        self.assertEqual(self.host.calls_of("rlm.run"), [])

    @async_test
    async def test_run_rejects_unknown_spec(self) -> None:
        with self.assertRaisesRegex(ValueError, "unknown factory spec"):
            await self.start("missing-spec")

    @async_test
    async def test_resolves_subagent_by_id_and_title_with_model_settings(self) -> None:
        self.harness.create_subagent(
            "The Worker",
            "Template by title.",
            id="worker-md",
            metadata={"model": "pi/test-model", "thinking": "low"},
        )
        self.store_factory(
            {
                "run": {"max_parallel": 2},
                "nodes": [
                    {"id": "x", "subagent": "The Worker"},
                    {"id": "y", "subagent": "worker-md"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        for node_id in ("x", "y"):
            spawn = self.host.spawn_calls(node_id)
            self.assertEqual(len(spawn), 1, node_id)
            self.assertEqual(spawn[0]["prompt"], "Template by title.")
            self.assertEqual(spawn[0]["kwargs"]["model"], "pi/test-model")
            self.assertEqual(spawn[0]["kwargs"]["thinking"], "low")
            self.assertEqual(
                spawn[0]["kwargs"]["factory"],
                {"runId": result["run_id"], "specId": "sw", "stateId": node_id},
            )

    @async_test
    async def test_inline_subagent_name_labels_the_spawned_child(self) -> None:
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": {"prompt": "Do the review.", "name": "reviewer"}},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        label = f"{result['run_id'][:6]}-reviewer"
        self.assertEqual(
            [p["kwargs"]["name"] for p in self.host.calls_of("rlm.run")],
            [label],
        )
        self.assertEqual(
            [event["name"] for event in self.all_events_of(result, "spawned")],
            [label],
        )

    @async_test
    async def test_two_runs_of_one_machine_do_not_collide_on_child_names(self) -> None:
        self.host.outcomes["impl"] = {"status": "done", "answer": "IMPL"}
        self.host.outcomes["check"] = {"status": "done", "answer": "CHECK"}
        self.store_machine(
            {
                "run": {"failure_policy": "escalate", "max_parallel": 4},
                "states": [
                    {
                        "id": "impl",
                        "entry": True,
                        "subagent": {"prompt": "Build.", "name": "impl-build"},
                        "outputs": [{"name": "built", "type": "text"}],
                    },
                    {
                        "id": "check",
                        "subagent": "worker",
                        "inputs": [{"name": "built", "type": "text", "from": "impl.built"}],
                    },
                ],
                "transitions": [{"from": "impl", "to": "check"}],
            }
        )
        first = await self.start()
        first_status = await self.settle(first)
        self.assertEqual(first_status["state"], "done")
        second = await self.start()
        second_status = await self.settle(second)
        self.assertEqual(second_status["state"], "done")
        first_label = f"{first['run_id'][:6]}-impl-build"
        second_label = f"{second['run_id'][:6]}-impl-build"
        self.assertNotEqual(first_label, second_label)
        self.assertEqual(
            [event["name"] for event in self.all_events_of(first, "spawned") if event["node"] == "impl"],
            [first_label],
        )
        self.assertEqual(
            [event["name"] for event in self.all_events_of(second, "spawned") if event["node"] == "impl"],
            [second_label],
        )
        self.assertEqual(self.all_events_of(second, "node_error"), [])

    @async_test
    async def test_inline_subagent_name_disambiguates_reentry_and_foreach(self) -> None:
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [
                    {
                        "id": "loop",
                        "entry": True,
                        "subagent": {"prompt": "Work.", "name": "worker"},
                        "max_entries": 2,
                    },
                ],
                "transitions": [{"from": "loop", "to": "loop"}],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        run_prefix = result["run_id"][:6]
        self.assertEqual(
            [p["kwargs"]["name"] for p in self.host.calls_of("rlm.run")],
            [f"{run_prefix}-worker", f"{run_prefix}-worker-i1"],
        )

        self.host.outcomes["src"] = {
            "status": "done",
            "answer": 'Here.\n```json\n{"items": ["one", "two"]}\n```',
        }
        self.host.calls.clear()
        self.host.children.clear()
        self.host.counter = 0
        self.store_factory(
            {
                "run": {"failure_policy": "continue", "max_parallel": 8},
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "items", "type": "json"}]},
                    {
                        "id": "fan",
                        "subagent": {"prompt": "Expand item {items}.", "name": "expander"},
                        "depends_on": ["src"],
                        "inputs": [{"name": "items", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "items", "max": 4},
                    },
                ],
            },
            spec_id="fan",
        )
        fan_result = await self.start("fan")
        status = await self.settle(fan_result)
        self.assertEqual(status["state"], "done")
        fan_prefix = fan_result["run_id"][:6]
        self.assertEqual(
            [
                p["kwargs"]["name"]
                for p in self.host.calls_of("rlm.run")
                if f"-expander" in p["kwargs"]["name"]
            ],
            [f"{fan_prefix}-expander", f"{fan_prefix}-expander-i1"],
        )

    @async_test
    async def test_run_starts_ready_nodes_and_reports_counts(self) -> None:
        self.store_factory(
            {
                "run": {"max_parallel": 2},
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker", "depends_on": ["a"]},
                    {"id": "c", "subagent": "worker", "depends_on": ["b"]},
                    {"id": "d", "subagent": "worker"},
                ],
            }
        )
        result = await self.start()
        self.assertIn("run_id", result)
        self.assertEqual(result["spec_id"], "sw")
        self.assertEqual(result["nodes"], 4)
        self.assertEqual(result["max_parallel"], 2)
        self.assertEqual(result["started"], ["a", "d"])
        self.assertEqual(result["pending"], ["b", "c"])
        self.assertEqual(len(self.host.calls_of("rlm.run")), 2)
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertTrue(all(entry["status"] == "done" for entry in status["nodes"]))
        self.assertEqual(self.host.notice_kinds(), ["finished"])
        self.assertEqual(status["usage"]["spawns"], 4)
        self.assertEqual(status["usage"]["settled"], 4)


    @async_test
    async def test_propagation_binds_answer_into_prompt(self) -> None:
        self.host.outcomes["a"] = {"status": "done", "answer": "ANSWER-A"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": "worker", "outputs": [{"name": "out", "type": "text"}]},
                    {
                        "id": "b",
                        "subagent": {"prompt": "Summarize: {draft}"},
                        "depends_on": ["a"],
                        "inputs": [{"name": "draft", "type": "text", "from": "a.out"}],
                    },
                ],
            }
        )
        result = await self.start()
        self.assertEqual(result["started"], ["a"])
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        prompts = [call["prompt"] for call in self.host.spawn_calls("b")]
        self.assertEqual(prompts, ["Summarize: ANSWER-A"])
        self.assertEqual(self.node_status(status, "b")["answer_preview"], "answer-b")

    @async_test
    async def test_json_input_prefers_fenced_block(self) -> None:
        self.host.outcomes["a"] = {
            "status": "done",
            "answer": 'Verdict text.\n```json\n{"result": {"x": 1}}\n```',
        }
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": "worker", "outputs": [{"name": "result", "type": "json"}]},
                    {
                        "id": "b",
                        "subagent": {"prompt": "Process {data}."},
                        "depends_on": ["a"],
                        "inputs": [{"name": "data", "type": "json", "from": "a.result"}],
                    },
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        prompts = [call["prompt"] for call in self.host.spawn_calls("b")]
        self.assertEqual(prompts, ['Process {"x": 1}.'])

    @async_test
    async def test_json_input_falls_back_to_whole_text(self) -> None:
        self.host.outcomes["a"] = {"status": "done", "answer": '{"result": 7}'}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": "worker", "outputs": [{"name": "result", "type": "json"}]},
                    {
                        "id": "b",
                        "subagent": {"prompt": "Process {data}."},
                        "depends_on": ["a"],
                        "inputs": [{"name": "data", "type": "json", "from": "a.result"}],
                    },
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual([call["prompt"] for call in self.host.spawn_calls("b")], ["Process 7."])

    @async_test
    async def test_unparseable_output_fails_the_producer_and_never_spawns_the_dependent(self) -> None:
        self.host.outcomes["a"] = {"status": "done", "answer": "not json at all"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": "worker", "outputs": [{"name": "result", "type": "json"}]},
                    {
                        "id": "b",
                        "subagent": {"prompt": "Process {data}."},
                        "depends_on": ["a"],
                        "inputs": [{"name": "data", "type": "json", "from": "a.result"}],
                    },
                    {"id": "c", "subagent": "worker"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(self.host.spawn_calls("b"), [])
        a = self.node_status(status, "a")
        self.assertEqual(a["status"], "error")
        self.assertIn("no JSON object containing output 'result'", a["error"])
        b = self.node_status(status, "b")
        self.assertEqual(b["status"], "error")
        self.assertIn("is unavailable (latest settle status 'error')", b["error"])
        self.assertEqual(self.node_status(status, "c")["status"], "done")
        self.assertEqual(status["state"], "failed")

    @async_test
    async def test_unplaced_inputs_are_appended(self) -> None:
        self.host.outcomes["a"] = {"status": "done", "answer": "ANSWER-A"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": "worker", "outputs": [{"name": "out", "type": "text"}]},
                    {
                        "id": "b",
                        "subagent": {"prompt": "No placeholders here."},
                        "depends_on": ["a"],
                        "inputs": [{"name": "draft", "type": "text", "from": "a.out"}],
                    },
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(
            [call["prompt"] for call in self.host.spawn_calls("b")],
            ["No placeholders here.\n\n## Inputs\n- draft: ANSWER-A\n"],
        )

    @async_test
    async def test_two_parent_fan_in_binds_both_answers(self) -> None:
        self.host.outcomes["a"] = {"status": "done", "answer": "ANSWER-A"}
        self.host.outcomes["b"] = {"status": "done", "answer": "ANSWER-B"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": "worker", "outputs": [{"name": "out", "type": "text"}]},
                    {"id": "b", "subagent": "worker", "outputs": [{"name": "out", "type": "text"}]},
                    {
                        "id": "c",
                        "subagent": {"prompt": "Combine {left} and {right}."},
                        "depends_on": ["a", "b"],
                        "inputs": [
                            {"name": "left", "type": "text", "from": "a.out"},
                            {"name": "right", "type": "text", "from": "b.out"},
                        ],
                    },
                ],
            }
        )
        result = await self.start()
        self.assertEqual(result["started"], ["a", "b"])
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(
            [call["prompt"] for call in self.host.spawn_calls("c")],
            ["Combine ANSWER-A and ANSWER-B."],
        )
        self.assertEqual(self.state_report(status, "c")["entries_used"], 1)
        self.assertEqual(len(self.host.spawn_calls("c")), 1)
        self.assertEqual(self.all_events_of(result, "transition_blocked"), [])

    @async_test
    async def test_fan_in_waits_for_every_parent_across_batches(self) -> None:
        self.host.child_outcomes["child-1"] = {"status": "done", "answer": "go"}
        self.host.child_outcomes["child-2"] = {"status": "done", "answer": "ANSWER-B"}
        self.host.child_outcomes["child-3"] = {"status": "running"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {
                        "id": "b",
                        "subagent": "worker",
                        "depends_on": ["a"],
                        "outputs": [{"name": "out", "type": "text"}],
                    },
                    {"id": "c", "subagent": "worker", "depends_on": ["a"]},
                    {
                        "id": "d",
                        "subagent": {"prompt": "Combine {left}."},
                        "depends_on": ["b", "c"],
                        "inputs": [{"name": "left", "type": "text", "from": "b.out"}],
                    },
                ],
            }
        )
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        await self.wait_until(
            lambda: any(entry.is_settle for entry in run.states["b"].entries)
            and len(self.host.calls_of("rlm.collect")) >= 2
        )
        self.assertEqual(self.host.spawn_calls("d"), [])
        self.assertEqual(
            [e for e in self.all_events_of(result, "state_entry") if e.get("node") == "d"], []
        )
        self.host.child_outcomes["child-3"] = {"status": "done", "answer": "ANSWER-C"}
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(
            [call["prompt"] for call in self.host.spawn_calls("d")],
            ["Combine ANSWER-B."],
        )
        self.assertEqual(self.all_events_of(result, "transition_blocked"), [])
        self.assertEqual(self.state_report(status, "d")["entries_used"], 1)

    @async_test
    async def test_answer_capture_cap_slices_previews(self) -> None:
        long_answer = "x" * 300
        self.host.outcomes["a"] = {"status": "done", "answer": long_answer}
        self.store_factory(
            {
                "nodes": [{"id": "a", "subagent": "worker"}],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        captured = self.node_status(status, "a")["answer_preview"]
        self.assertEqual(len(captured), ANSWER_CAPTURE_CAP)
        self.assertEqual(captured, long_answer[:ANSWER_CAPTURE_CAP])

    @async_test
    async def test_json_output_longer_than_the_preview_cap_binds_from_the_full_answer(self) -> None:
        worktree = "/Users/x/Research/pa-worktrees/rp-3354-the-very-long-worktree-name"
        payload = {"worktree": worktree, "notes": "y" * 150}
        long_json = f"Intro prose.\n\n```json\n{json.dumps(payload)}\n```\n\nOutro."
        assert len(long_json) > HOST_ANSWER_PREVIEW_CHARS
        self.host.outcomes["setup"] = {"status": "done", "answer": long_json}
        self.host.outcomes["impl"] = {"status": "done", "answer": "DONE"}
        self.store_machine(
            {
                "run": {"failure_policy": "escalate", "max_parallel": 4},
                "states": [
                    {
                        "id": "setup",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "worktree", "type": "json"}],
                    },
                    {
                        "id": "impl",
                        "subagent": "worker",
                        "inputs": [{"name": "worktree", "type": "json", "from": "setup.worktree"}],
                    },
                ],
                "transitions": [{"from": "setup", "to": "impl"}],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        impl_prompt = self.host.spawn_calls("impl")[0]["prompt"]
        self.assertIn(f"- worktree: {json.dumps(worktree)}", impl_prompt)
        self.assertEqual(self.all_events_of(result, "output_capture_failed"), [])
        captured_event = self.all_events_of(result, "answer_captured")[0]
        self.assertLessEqual(len(captured_event["answer"]), ANSWER_CAPTURE_CAP)
        self.assertIn("```json\n", captured_event["answer"])
        self.assertNotIn("...", captured_event["answer"])

    @async_test
    async def test_a_fenced_json_output_at_the_binding_cap_binds(self) -> None:
        body = {"design": {"plan": "p"}}
        long_json = f"```json\n{json.dumps(body)}\n```"
        body["design"]["plan"] = "p" * (1 + 65_536 - len(long_json))
        long_json = f"```json\n{json.dumps(body)}\n```"
        assert len(long_json) == 65_536
        self.host.outcomes["design"] = {"status": "done", "answer": long_json}
        self.host.outcomes["build"] = {"status": "done", "answer": "DONE"}
        self.store_machine(
            {
                "run": {"failure_policy": "escalate", "max_parallel": 4},
                "states": [
                    {
                        "id": "design",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "design", "type": "json"}],
                    },
                    {
                        "id": "build",
                        "subagent": "worker",
                        "inputs": [{"name": "design", "type": "json", "from": "design.design"}],
                    },
                ],
                "transitions": [{"from": "design", "to": "build"}],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.all_events_of(result, "output_capture_failed"), [])
        build_prompt = self.host.spawn_calls("build")[0]["prompt"]
        self.assertIn(f"- design: {json.dumps(body['design'])}", build_prompt)

    @async_test
    async def test_json_output_binds_from_a_plain_text_tail_settle(self) -> None:
        self.host.outcomes["src"] = {
            "status": "done",
            "answer": 'Gate ran: fmt, the touched suites, and clippy are green.\n\n{"verdict": "pass", "head": "abc12345"}',
        }
        self.host.outcomes["dep"] = {"status": "done", "answer": "DONE"}
        self.store_machine(
            {
                "run": {"failure_policy": "escalate", "max_parallel": 4},
                "states": [
                    {
                        "id": "src",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "verdict", "type": "json"}],
                    },
                    {
                        "id": "dep",
                        "subagent": {"prompt": "Ship the {verdict} head."},
                        "inputs": [{"name": "verdict", "type": "json", "from": "src.verdict"}],
                    },
                ],
                "transitions": [{"from": "src", "to": "dep"}],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(
            [call["prompt"] for call in self.host.spawn_calls("dep")],
            ['Ship the "pass" head.'],
        )
        self.assertEqual(self.all_events_of(result, "output_capture_failed"), [])

    @async_test
    async def test_a_json_null_output_is_a_captured_value_not_a_failure(self) -> None:
        self.host.outcomes["src"] = {"status": "done", "answer": '```json\n{"data": null}\n```'}
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 4},
                "states": [
                    {
                        "id": "src",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "data", "type": "json"}],
                    },
                    {
                        "id": "dep",
                        "subagent": {"prompt": "Proceed."},
                        "inputs": [{"name": "data", "type": "json", "from": "src.data", "optional": True}],
                    },
                ],
                "transitions": [{"from": "src", "to": "dep"}],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.all_events_of(result, "output_capture_failed"), [])
        self.assertIn("- data: null", self.host.spawn_calls("dep")[0]["prompt"])

    @async_test
    async def test_uncaptured_output_fails_the_producing_entry_instead_of_the_dependent(self) -> None:
        self.host.outcomes["setup"] = {"status": "done", "answer": "no json here"}
        self.store_machine(
            {
                "states": [
                    {
                        "id": "setup",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "config", "type": "json"}],
                        "retries": 1,
                    },
                    {
                        "id": "build",
                        "subagent": "worker",
                        "inputs": [{"name": "config", "type": "json", "from": "setup.config"}],
                        "max_entries": 4,
                    },
                ],
                "transitions": [{"from": "setup", "to": "build"}],
            }
        )
        result = await self.start()
        paused = await self.settle(result)
        self.assertEqual(paused["state"], "paused")
        setup = self.state_report(paused, "setup")
        self.assertEqual(setup["status"], "error")
        self.assertIn("config", setup["error"])
        self.assertEqual(len(self.host.spawn_calls("setup")), 2)
        self.assertEqual(len(self.all_events_of(result, "retry")), 1)
        self.assertEqual(len(self.all_events_of(result, "output_capture_failed")), 2)
        self.assertEqual(self.state_report(paused, "build")["entries_used"], 0)
        self.assertEqual(self.host.spawn_calls("build"), [])
        self.assertEqual(self.all_events_of(result, "transition_fired"), [])
        self.assertEqual(paused["needs_verify"], ["setup"])
        self.assertIn("no json here", setup["entries"][0]["provisional_answer"])
        paused_notice = next(n for n in self.host.notices if n["kind"] == "paused")
        self.assertIn("state setup failed", paused_notice["detail"])
        self.assertIn("re-admit", paused_notice["detail"])

    @async_test
    async def test_capture_failure_names_the_binding_cap_and_records_the_event(self) -> None:
        huge = f'{{"blob": "{"z" * (ANSWER_BINDING_CAP + 50)}"}}'
        self.host.outcomes["src"] = {"status": "done", "answer": f"```json\n{huge}\n```"}
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 4},
                "states": [
                    {
                        "id": "src",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "blob", "type": "json"}],
                    },
                    {
                        "id": "dep",
                        "subagent": {"prompt": "Use {blob}."},
                        "inputs": [{"name": "blob", "type": "json", "from": "src.blob", "optional": True}],
                    },
                ],
                "transitions": [{"from": "src", "to": "dep"}],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        capture_failures = self.all_events_of(result, "output_capture_failed")
        self.assertEqual(len(capture_failures), 1)
        self.assertIn(str(ANSWER_BINDING_CAP), capture_failures[0]["error"])
        self.assertIn("keep the fenced JSON block compact", capture_failures[0]["error"])



    def store_fan_factory(self, *, policy: str) -> None:
        self.host.outcomes["src"] = {"status": "done", "answer": '{"items": ["a", "b", "c", "d", "e"]}'}
        self.store_factory(
            {
                "run": {"failure_policy": policy, "max_parallel": 8},
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "items", "type": "json"}]},
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "depends_on": ["src"],
                        "inputs": [{"name": "items", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "items", "max": 5},
                    },
                ],
            }
        )

    @async_test
    async def test_foreach_expands_clamped_instances(self) -> None:
        self.host.outcomes["src"] = {
            "status": "done",
            "answer": 'Here.\n```json\n{"items": [1, 2, 3, 4, 5]}\n```',
        }
        self.store_factory(
            {
                "run": {"failure_policy": "continue", "max_parallel": 8},
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "items", "type": "json"}]},
                    {
                        "id": "fan",
                        "subagent": {"prompt": "Expand item {items}."},
                        "depends_on": ["src"],
                        "inputs": [{"name": "items", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "items", "max": 3},
                    },
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        fan = self.node_status(status, "fan")
        self.assertEqual(fan["status"], "done")
        self.assertEqual(len(fan["instances"]), 3)
        self.assertEqual(
            sorted(call["prompt"] for call in self.host.spawn_calls("fan")),
            ["Expand item 1.", "Expand item 2.", "Expand item 3."],
        )

    @async_test
    async def test_foreach_zero_items_marks_node_done(self) -> None:
        self.host.outcomes["src"] = {"status": "done", "answer": '{"items": []}'}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "items", "type": "json"}]},
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "depends_on": ["src"],
                        "inputs": [{"name": "items", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "items", "max": 4},
                    },
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.node_status(status, "fan")["status"], "done")
        self.assertEqual(self.host.spawn_calls("fan"), [])

    @async_test
    async def test_foreach_json_output_binds_list_in_instance_order(self) -> None:
        self.host.outcomes["src"] = {
            "status": "done",
            "answer": '```json\n{"items": [1, 2, 3]}\n```',
        }
        self.host.child_outcomes["child-2"] = {"status": "done", "answer": '```json\n{"result": 10}\n```'}
        self.host.child_outcomes["child-3"] = {"status": "done", "answer": '```json\n{"result": 20}\n```'}
        self.host.child_outcomes["child-4"] = {"status": "done", "answer": '```json\n{"result": 30}\n```'}
        self.host.outcomes["report"] = {"status": "done", "answer": "ok"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue", "max_parallel": 8},
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "items", "type": "json"}]},
                    {
                        "id": "fan",
                        "subagent": {"prompt": "Item {item}."},
                        "depends_on": ["src"],
                        "inputs": [{"name": "item", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "item", "max": 3},
                        "outputs": [{"name": "result", "type": "json"}],
                    },
                    {
                        "id": "report",
                        "subagent": {"prompt": "Report {result}."},
                        "depends_on": ["fan"],
                        "inputs": [{"name": "result", "type": "json", "from": "fan.result"}],
                    },
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.host.spawn_calls("report")[0]["prompt"], "Report [10, 20, 30].")

    @async_test
    async def test_foreach_single_item_json_output_binds_one_element_list(self) -> None:
        self.host.outcomes["src"] = {
            "status": "done",
            "answer": '```json\n{"items": [1]}\n```',
        }
        self.host.child_outcomes["child-2"] = {"status": "done", "answer": '```json\n{"result": 10}\n```'}
        self.host.outcomes["report"] = {"status": "done", "answer": "ok"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "items", "type": "json"}]},
                    {
                        "id": "fan",
                        "subagent": {"prompt": "Item {item}."},
                        "depends_on": ["src"],
                        "inputs": [{"name": "item", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "item", "max": 3},
                        "outputs": [{"name": "result", "type": "json"}],
                    },
                    {
                        "id": "report",
                        "subagent": {"prompt": "Report {result}."},
                        "depends_on": ["fan"],
                        "inputs": [{"name": "result", "type": "json", "from": "fan.result"}],
                    },
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.host.spawn_calls("report")[0]["prompt"], "Report [10].")

    @async_test
    async def test_foreach_zero_items_binds_empty_list_for_json_outputs(self) -> None:
        self.host.outcomes["src"] = {"status": "done", "answer": '{"items": []}'}
        self.host.outcomes["report"] = {"status": "done", "answer": "ok"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "items", "type": "json"}]},
                    {
                        "id": "fan",
                        "subagent": {"prompt": "Item {item}."},
                        "depends_on": ["src"],
                        "inputs": [{"name": "item", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "item", "max": 3},
                        "outputs": [{"name": "result", "type": "json"}],
                    },
                    {
                        "id": "report",
                        "subagent": {"prompt": "Report {result}."},
                        "depends_on": ["fan"],
                        "inputs": [{"name": "result", "type": "json", "from": "fan.result"}],
                    },
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.host.spawn_calls("report")[0]["prompt"], "Report [].")

    @async_test
    async def test_foreach_json_capture_failure_retries_only_missing_instance(self) -> None:
        self.host.outcomes["src"] = {
            "status": "done",
            "answer": '```json\n{"items": [1, 2, 3]}\n```',
        }
        self.host.child_outcomes["child-2"] = {"status": "done", "answer": "forgot the json block"}
        self.host.child_outcomes["child-3"] = {"status": "done", "answer": '```json\n{"result": 20}\n```'}
        self.host.child_outcomes["child-4"] = {"status": "done", "answer": '```json\n{"result": 30}\n```'}
        self.host.child_outcomes["child-5"] = {"status": "done", "answer": '```json\n{"result": 10}\n```'}
        self.host.outcomes["report"] = {"status": "done", "answer": "ok"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue", "max_parallel": 8},
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "items", "type": "json"}]},
                    {
                        "id": "fan",
                        "subagent": {"prompt": "Item {item}."},
                        "depends_on": ["src"],
                        "inputs": [{"name": "item", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "item", "max": 3},
                        "retries": 1,
                        "outputs": [{"name": "result", "type": "json"}],
                    },
                    {
                        "id": "report",
                        "subagent": {"prompt": "Report {result}."},
                        "depends_on": ["fan"],
                        "inputs": [{"name": "result", "type": "json", "from": "fan.result"}],
                    },
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        fan_prompts = [call["prompt"] for call in self.host.spawn_calls("fan")]
        self.assertEqual(fan_prompts, ["Item 1.", "Item 2.", "Item 3.", "Item 1."])
        self.assertEqual(self.host.spawn_calls("report")[0]["prompt"], "Report [10, 20, 30].")

    @async_test
    async def test_foreach_mixed_instances_escalate_pauses(self) -> None:
        self.store_fan_factory(policy="escalate")
        result = await self.start()
        self.host.child_outcomes["child-2"] = {"status": "error", "error": "boom-1"}
        self.host.child_outcomes["child-3"] = {"status": "error", "error": "boom-2"}
        status = await self.settle(result)
        self.assertEqual(status["state"], "paused")
        self.assertEqual(self.host.notice_kinds(), ["paused"])
        fan = self.node_status(status, "fan")
        self.assertEqual(fan["status"], "error")
        self.assertEqual([i["status"] for i in fan["instances"]], ["error", "error", "done", "done", "done"])

    @async_test
    async def test_foreach_mixed_instances_fail_fast_cancels_siblings(self) -> None:
        self.store_fan_factory(policy="fail_fast")
        result = await self.start()
        self.host.child_outcomes["child-2"] = {"status": "error", "error": "boom"}
        for child_id in ("child-3", "child-4", "child-5", "child-6"):
            self.host.child_outcomes[child_id] = {"status": "running"}
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        self.assertEqual(self.host.notice_kinds(), ["failed"])
        fan = self.node_status(status, "fan")
        self.assertEqual(fan["status"], "error")
        self.assertEqual(
            [i["status"] for i in fan["instances"]],
            ["error", "cancelled", "cancelled", "cancelled", "cancelled"],
        )
        self.assertEqual(len(self.host.deleted_targets()), 4)

    @async_test
    async def test_foreach_mixed_instances_continue_finishes_with_node_error(self) -> None:
        self.store_fan_factory(policy="continue")
        result = await self.start()
        self.host.child_outcomes["child-2"] = {"status": "error", "error": "boom-1"}
        self.host.child_outcomes["child-3"] = {"status": "error", "error": "boom-2"}
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        self.assertEqual(self.host.notice_kinds(), ["failed"])
        fan = self.node_status(status, "fan")
        self.assertEqual(fan["status"], "error")
        self.assertEqual([i["status"] for i in fan["instances"]], ["error", "error", "done", "done", "done"])
        self.assertEqual(self.host.deleted_targets(), [])

    @async_test
    async def test_foreach_failure_never_admits_queued_siblings_and_waits_for_running_ones(self) -> None:
        self.host.outcomes["src"] = {"status": "done", "answer": '{"items": ["a", "b", "c", "d", "e"]}'}
        self.store_factory(
            {
                "run": {"failure_policy": "continue", "max_parallel": 2},
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "items", "type": "json"}]},
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "depends_on": ["src"],
                        "inputs": [{"name": "items", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "items", "max": 5},
                    },
                ],
            }
        )
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        self.host.child_outcomes["child-2"] = {"status": "error", "error": "boom"}
        self.host.child_outcomes["child-3"] = {"status": "running"}
        await self.wait_until(
            lambda: any(entry.status == "error" for entry in run.states["fan"].entries)
        )
        self.assertEqual(run.state, "running")
        self.assertEqual(len(self.host.spawn_calls("fan")), 2)
        self.host.child_outcomes["child-3"] = {"status": "done", "answer": "ok"}
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        fan = self.node_status(status, "fan")
        self.assertEqual(fan["status"], "error")
        self.assertEqual(
            [i["status"] for i in fan["instances"]],
            ["error", "done", "cancelled", "cancelled", "cancelled"],
        )
        self.assertEqual(len(self.host.spawn_calls("fan")), 2)
        self.assertEqual(self.host.deleted_targets(), [])
        cancelled = [e for e in self.all_events_of(result, "cancelled") if e.get("node") == "fan"]
        self.assertEqual(len(cancelled), 3)
        self.assertTrue(all(e.get("detail") == "entry failed before admission" for e in cancelled))

    @async_test
    async def test_foreach_sibling_failure_after_terminal_entry_settles_without_retry(self) -> None:
        self.host.outcomes["src"] = {"status": "done", "answer": '{"items": ["a", "b"]}'}
        self.store_factory(
            {
                "run": {"failure_policy": "continue", "max_parallel": 8},
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "items", "type": "json"}]},
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "depends_on": ["src"],
                        "inputs": [{"name": "items", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "items", "max": 2},
                        "retries": 1,
                    },
                ],
            }
        )
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        self.host.child_outcomes["child-2"] = {"status": "error", "error": "boom-1"}
        self.host.child_outcomes["child-4"] = {"status": "error", "error": "boom-2"}
        self.host.child_outcomes["child-3"] = {"status": "running"}
        await self.wait_until(
            lambda: any(entry.status == "error" for entry in run.states["fan"].entries)
        )
        self.assertEqual(len(self.host.spawn_calls("fan")), 3)
        self.host.child_outcomes["child-3"] = {"status": "error", "error": "boom-3"}
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        fan = self.node_status(status, "fan")
        self.assertEqual(fan["status"], "error")
        self.assertEqual([i["status"] for i in fan["instances"]], ["error", "error"])
        self.assertEqual([i["attempt"] for i in fan["instances"]], [2, 1])
        self.assertEqual(len(self.host.spawn_calls("fan")), 3)
        retries = [e for e in self.all_events_of(result, "retry") if e.get("node") == "fan"]
        self.assertEqual([e["instance"] for e in retries], [0])


    @async_test
    async def test_a_busy_owner_adds_no_poll_sleep_while_another_child_runs(self) -> None:
        # The collect of the running child already waits, so the owner's
        # background work adds no extra sleep on top of it.
        self.host.outcomes["a"] = {"status": "done", "answer": "a", "factory_task_busy": True}
        self.host.outcomes["b"] = {"status": "running"}
        self.store_factory(
            {"nodes": [{"id": "a", "subagent": "worker"}, {"id": "b", "subagent": "worker"}]}
        )
        held = self.host.gate("rlm.collect", 4)
        result = await self.start()
        await self.host.gate_entered("rlm.collect", 4).wait()
        self.host.outcomes["a"]["factory_task_busy"] = False
        self.host.outcomes["b"] = {"status": "done", "answer": "b"}
        held.set()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertNotIn(factory_module.REPAIR_POLL_SECONDS, self.sleeps.sleeps)

    @async_test
    async def test_fail_fast_cancels_running_children(self) -> None:
        self.host.outcomes["a"] = {"status": "error", "error": "boom"}
        self.host.outcomes["b"] = {"status": "running"}
        self.host.outcomes["c"] = {"status": "running"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue", "max_parallel": 8},
                "nodes": [
                    {"id": "a", "subagent": "worker", "failure_policy": "fail_fast"},
                    {"id": "b", "subagent": "worker"},
                    {"id": "c", "subagent": "worker"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        self.assertEqual(self.node_status(status, "a")["status"], "error")
        self.assertEqual(self.node_status(status, "b")["status"], "cancelled")
        self.assertEqual(self.node_status(status, "c")["status"], "cancelled")
        self.assertEqual(len(self.host.deleted_targets()), 2)
        self.assertEqual(self.host.notice_kinds(), ["failed"])

    @async_test
    async def test_continue_policy_finishes_remaining_nodes(self) -> None:
        self.host.outcomes["a"] = {"status": "error", "error": "boom"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker", "depends_on": ["a"]},
                    {"id": "c", "subagent": "worker"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(self.node_status(status, "a")["status"], "error")
        self.assertEqual(self.node_status(status, "b")["status"], "done")
        self.assertEqual(self.node_status(status, "c")["status"], "done")
        self.assertEqual(self.host.deleted_targets(), [])
        self.assertEqual(status["state"], "failed")
        self.assertEqual(self.host.notice_kinds(), ["failed"])

    @async_test
    async def test_escalate_resume_readmits_the_failed_entry(self) -> None:
        self.host.child_outcomes["child-1"] = {"status": "error", "error": "boom"}
        self.host.child_outcomes["child-2"] = {"status": "done", "answer": "impl-done"}
        self.store_machine(
            {
                "states": [
                    {
                        "id": "implement",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "result", "type": "text"}],
                    },
                    {
                        "id": "review",
                        "subagent": "worker",
                        "inputs": [{"name": "result", "type": "text", "from": "implement.result"}],
                        "max_entries": 4,
                    },
                ],
                "transitions": [{"from": "implement", "to": "review"}],
            }
        )
        result = await self.start()
        paused = await self.settle(result)
        self.assertEqual(paused["state"], "paused")
        self.assertEqual(self.node_status(paused, "implement")["status"], "error")
        self.assertEqual(self.node_status(paused, "review")["entries_used"], 0)
        self.assertIn("paused", self.host.notice_kinds())
        resumed = await rlm_module.rlm.factory.resume(result["run_id"])
        self.assertEqual(resumed["state"], "running")
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        implement = self.node_status(final, "implement")
        self.assertEqual(implement["status"], "done")
        self.assertEqual(implement["entries_used"], 1)
        self.assertEqual([entry["status"] for entry in implement["entries"]], ["done"])
        self.assertEqual(len(self.host.spawn_calls("implement")), 2)
        review = self.node_status(final, "review")
        self.assertEqual(review["status"], "done")
        self.assertEqual(review["entries_used"], 1)
        self.assertIn("impl-done", self.host.spawn_calls("review")[0]["prompt"])
        self.assertEqual(self.host.notice_kinds(), ["paused", "finished"])
        with self.assertRaisesRegex(ValueError, "not paused"):
            await rlm_module.rlm.factory.resume(result["run_id"])

    @async_test
    async def test_escalate_pause_spends_no_downstream_entry(self) -> None:
        self.host.outcomes["implement"] = {"status": "error", "error": "boom"}
        self.store_machine(
            {
                "states": [
                    {
                        "id": "implement",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "result", "type": "text"}],
                    },
                    {
                        "id": "review",
                        "subagent": "worker",
                        "inputs": [{"name": "result", "type": "text", "from": "implement.result"}],
                        "max_entries": 4,
                    },
                ],
                "transitions": [{"from": "implement", "to": "review"}],
            }
        )
        result = await self.start()
        paused = await self.settle(result)
        self.assertEqual(paused["state"], "paused")
        await rlm_module.rlm.factory.resume(result["run_id"])
        second = await self.settle(result)
        self.assertEqual(second["state"], "paused")
        self.assertEqual(second["pause_reason"], "boom")
        self.assertEqual(self.node_status(second, "review")["entries_used"], 0)
        self.assertEqual(self.all_events_of(result, "transition_fired"), [])
        implement = self.node_status(second, "implement")
        self.assertEqual(implement["entries_used"], 1)
        self.assertEqual(len(self.host.spawn_calls("implement")), 2)

    @async_test
    async def test_resume_defers_rate_limited_admissions(self) -> None:
        self.host.child_outcomes["child-1"] = {"status": "error", "error": "boom"}
        self.store_factory(
            {
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker", "depends_on": ["a"]},
                ],
            }
        )
        result = await self.start()
        paused = await self.settle(result)
        self.assertEqual(paused["state"], "paused")
        self.host.rate_limit_first["a"] = 3
        sleep_mark = len(self.sleeps.sleeps)
        resumed = await rlm_module.rlm.factory.resume(result["run_id"])
        self.assertEqual(resumed["started"], [])
        self.assertEqual(self.sleeps.sleeps[sleep_mark:], [])
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        self.assertEqual(self.node_status(final, "a")["status"], "done")
        self.assertEqual(self.node_status(final, "b")["status"], "done")
        self.assertEqual(len(self.host.spawn_calls("a")), 4)
        self.assertEqual(len(self.host.spawn_calls("b")), 1)
        self.assertEqual(self.sleeps.sleeps[sleep_mark:], [1.0])

    @async_test
    async def test_a_pause_after_resume_notifies_the_parent_again(self) -> None:
        self.host.child_outcomes["child-1"] = {"status": "error", "error": "a boom"}
        self.host.outcomes["b"] = {"status": "error", "error": "b boom"}
        self.store_machine(
            {
                "run": {"failure_policy": "escalate"},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                ],
                "transitions": [{"from": "a", "to": "b"}],
            }
        )
        result = await self.start()
        first = await self.settle(result)
        self.assertEqual(first["state"], "paused")
        self.assertEqual(len(self.events_of(first, "milestone")), 1)
        await rlm_module.rlm.factory.resume(result["run_id"])
        second = await self.settle(result)
        self.assertEqual(second["state"], "paused")
        self.assertEqual(self.executor._runs[result["run_id"]].pause_reason, "b boom")
        milestones = [event for event in second["events"] if event["kind"] == "milestone"]
        self.assertEqual([event["milestone"] for event in milestones], ["paused", "paused"])
        self.assertIn("a boom", milestones[0]["detail"])
        self.assertIn("b boom", milestones[1]["detail"])
        self.assertEqual(self.host.notice_kinds(), ["paused", "paused"])
        self.assertEqual([event["stage"] for event in milestones], ["shown", "shown"])


    @async_test
    async def test_retries_respawn_until_attempts_exhausted(self) -> None:
        self.host.outcomes["a"] = {"status": "error", "error": "boom"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [{"id": "a", "subagent": "worker", "retries": 2}],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(len(self.host.spawn_calls("a")), 3)
        self.assertEqual(self.node_status(status, "a")["attempts"], 3)
        self.assertEqual(self.node_status(status, "a")["status"], "error")
        self.assertEqual(status["state"], "failed")


    @async_test
    async def test_worker_death_respawns_once_without_spending_retries_or_max_entries(self) -> None:
        self.host.child_outcomes["child-1"] = {
            "status": "error",
            "error": "Child worker unreachable",
            "answer": "partial work",
        }
        self.store_factory({"nodes": [{"id": "work", "subagent": "worker"}]})
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.host.notice_kinds(), ["finished"])
        work = self.node_status(status, "work")
        self.assertEqual(work["status"], "done")
        self.assertEqual(work["entries_used"], 1)
        self.assertEqual(len(self.host.spawn_calls("work")), 2)
        self.assertNotIn("needs_verify", status)
        self.assertNotIn("needs_verify", work)
        self.assertIn(factory_module.INFRA_VERIFY_QUIET_SECONDS, self.sleeps.sleeps)

    @async_test
    async def test_failed_infra_retirement_blocks_resume_replacement(self) -> None:
        failing = DeleteFailsHost(clock=self.clock)
        patcher = patch.object(rlm_module, "host_request", failing)
        patcher.start()
        self.addCleanup(patcher.stop)
        failing.child_outcomes["child-1"] = {
            "status": "error",
            "error": "Child worker unreachable",
        }
        self.store_factory({"nodes": [{"id": "work", "subagent": "worker"}]})
        result = await self.start()
        paused = await self.settle(result)

        self.assertEqual(paused["state"], "paused")
        self.assertEqual(len(failing.spawn_calls("work")), 1)
        instance = self.node_status(paused, "work")["instances"][0]
        self.assertEqual(instance["child"], "child-1")
        self.assertIn("child-1", failing.children)
        self.assertEqual(len(self.all_events_of(result, "infra_respawn")), 0)

        resumed = await rlm_module.rlm.factory.resume(result["run_id"])
        self.assertEqual(resumed["state"], "paused")
        status = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(len(failing.spawn_calls("work")), 1)
        self.assertEqual(self.node_status(status, "work")["instances"][0]["child"], "child-1")
        self.assertIn("child-1", failing.children)
        self.assertEqual(len(failing.deleted_targets()), 2)

    @async_test
    async def test_second_worker_death_falls_through_retries_and_policy(self) -> None:
        self.host.outcomes["work"] = {"status": "error", "error": "Child worker unreachable"}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [{"id": "work", "subagent": "worker", "retries": 1}],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        work = self.node_status(status, "work")
        self.assertEqual(work["status"], "error")
        self.assertEqual(len(self.host.spawn_calls("work")), 3)
        self.assertEqual(work["attempts"], 3)
        self.assertEqual(len(self.all_events_of(result, "infra_respawn")), 1)
        self.assertEqual(len(self.all_events_of(result, "retry")), 1)

    @async_test
    async def test_paused_collect_batch_preserves_the_free_infra_respawn(self) -> None:
        self.host.child_outcomes["child-1"] = {"status": "error", "error": "task failed"}
        self.host.child_outcomes["child-2"] = {
            "status": "error", "error": "Child worker unreachable"
        }
        self.store_factory({"nodes": [
            {"id": "a", "subagent": "worker"},
            {"id": "b", "subagent": "worker"},
        ]})
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        await run.task
        self.assertEqual(run.state, "paused")
        instance = run.states["b"].entries[0].instances[0]
        self.assertEqual(instance.status, "pending")
        self.assertTrue(instance.infra_respawned)
        self.assertEqual(self.host.deleted_targets(), ["child-2"])
        await rlm_module.rlm.factory.resume(result["run_id"])
        status = await self.settle(result, max_polls=1000)
        self.assertEqual(status["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("b")), 2)
        self.assertEqual(self.node_status(status, "b")["entries_used"], 1)
        self.assertEqual(self.all_events_of(result, "retry"), [])
        self.assertEqual(len(self.all_events_of(result, "infra_respawn")), 1)

    @async_test
    async def test_stop_during_output_capture_preserves_cancelled_entry(self) -> None:
        self.host.outcomes["work"] = {"status": "done", "answer": "no JSON"}
        capture_gate = self.host.gate("rlm.collect", 2)
        capture_entered = self.host.gate_entered("rlm.collect", 2)
        self.store_factory({"nodes": [{
            "id": "work", "subagent": "worker",
            "outputs": [{"name": "data", "type": "json"}],
        }]})
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        await capture_entered.wait()
        await rlm_module.rlm.factory.stop(result["run_id"])
        entry = run.states["work"].entries[0]
        self.assertEqual(entry.status, "cancelled")
        capture_gate.set()
        await run.task
        self.assertEqual(run.state, "stopped")
        self.assertEqual(entry.status, "cancelled")
        self.assertFalse(entry.instances[0].provisional)
        self.assertEqual(self.all_events_of(result, "retry"), [])

    @async_test
    async def test_worker_death_recheck_adopts_a_live_settle(self) -> None:
        self.host.child_outcomes["child-1"] = {
            "status": "error",
            "error": "Child worker unreachable",
        }
        host = self.host

        class ReviveSleep(ClockSleep):

            async def __call__(self, seconds: float) -> None:
                await super().__call__(seconds)
                host.child_outcomes["child-1"] = {"status": "done", "answer": "late done"}

        self.executor._sleep_fn = ReviveSleep(self.clock)
        self.store_factory({"nodes": [{"id": "work", "subagent": "worker"}]})
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("work")), 1)
        self.assertEqual(self.all_events_of(result, "infra_respawn"), [])
        self.assertEqual(self.node_status(status, "work")["answer_preview"], "late done")

    @async_test
    async def test_resume_grants_fresh_retries_and_a_fresh_respawn(self) -> None:
        self.host.child_outcomes["child-1"] = {"status": "error", "error": "Child worker unreachable"}
        self.host.child_outcomes["child-2"] = {"status": "error", "error": "boom"}
        self.host.child_outcomes["child-3"] = {"status": "error", "error": "boom"}
        self.host.child_outcomes["child-4"] = {"status": "error", "error": "Child worker unreachable"}
        self.store_factory({"nodes": [{"id": "work", "subagent": "worker", "retries": 1}]})
        result = await self.start()
        paused = await self.settle(result)
        self.assertEqual(paused["state"], "paused")
        self.assertEqual(len(self.host.spawn_calls("work")), 3)
        self.assertEqual(len(self.all_events_of(result, "infra_respawn")), 1)
        self.assertEqual(len(self.all_events_of(result, "retry")), 1)
        await rlm_module.rlm.factory.resume(result["run_id"])
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        self.assertEqual(self.node_status(final, "work")["entries_used"], 1)
        self.assertEqual(len(self.host.spawn_calls("work")), 5)
        self.assertEqual(len(self.all_events_of(result, "infra_respawn")), 2)
        self.assertEqual(len(self.all_events_of(result, "retry")), 1)
        self.assertEqual(self.host.notice_kinds(), ["paused", "finished"])


    @async_test
    async def test_node_budget_marks_attempt_failed(self) -> None:
        self.clock.advance_per_collect = 2.0
        self.host.outcomes["a"] = {"status": "done", "duration_ms": 2000}
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": "worker", "budget_ms": 1000},
                    {"id": "b", "subagent": "worker", "depends_on": ["a"]},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        a = self.node_status(status, "a")
        self.assertEqual(a["status"], "error")
        self.assertIn("budget", a["error"])
        self.assertEqual(len(self.host.spawn_calls("a")), 1)
        self.assertEqual(self.node_status(status, "b")["status"], "done")
        self.assertEqual(status["state"], "failed")

    @async_test
    async def test_run_budget_pauses_and_notifies_then_resume_completes(self) -> None:
        self.clock.advance_per_collect = 2.0
        self.store_factory(
            {
                "run": {"failure_policy": "continue", "budget_ms": 1500},
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker", "depends_on": ["a"]},
                ],
            }
        )
        result = await self.start()
        paused = await self.settle(result)
        self.assertEqual(paused["state"], "paused")
        self.assertIn("budget_exceeded", self.host.notice_kinds())
        self.assertEqual(self.host.spawn_calls("b"), [])
        milestone = next(
            event for event in self.events_of(paused, "milestone") if event["milestone"] == "budget_exceeded"
        )
        self.assertIn("no new spawns", milestone["detail"])
        self.assertIn("2000ms", milestone["detail"])
        self.assertEqual(self.executor._runs[result["run_id"]].pause_reason, "run budget exceeded")
        await rlm_module.rlm.factory.resume(result["run_id"])
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        self.assertEqual(self.node_status(final, "b")["status"], "done")
        self.assertEqual(self.host.notice_kinds(), ["budget_exceeded", "finished"])

    @async_test
    async def test_admission_phase_stops_at_the_run_budget_boundary(self) -> None:
        self.host.advance_per_run = 2.0
        self.store_factory(
            {
                "run": {"failure_policy": "continue", "budget_ms": 3000, "max_parallel": 8},
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                    {"id": "c", "subagent": "worker"},
                ],
            }
        )
        result = await self.start()
        self.assertEqual(result["started"], ["a", "b"])
        self.assertEqual(len(self.host.calls_of("rlm.run")), 2)
        status = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(status["state"], "paused")
        self.assertIn("budget_exceeded", self.host.notice_kinds())
        c_report = self.node_status(status, "c")
        self.assertEqual(c_report["status"], "running")
        self.assertEqual(c_report["instances"][0]["status"], "pending")
        self.assertEqual(self.host.spawn_calls("c"), [])
        await rlm_module.rlm.factory.resume(result["run_id"])
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        self.assertEqual(self.node_status(final, "c")["status"], "done")
        self.assertEqual(self.host.notice_kinds(), ["budget_exceeded", "finished"])

    @async_test
    async def test_run_max_children_pauses_at_admission_then_resume_completes(self) -> None:
        self.store_factory(
            {
                "run": {"failure_policy": "continue", "max_children": 2},
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                    {"id": "c", "subagent": "worker"},
                ],
            }
        )
        result = await self.start()
        self.assertEqual(result["started"], ["a", "b"])
        self.assertEqual(len(self.host.calls_of("rlm.run")), 2)
        status = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(status["state"], "paused")
        self.assertIn("max_children_exceeded", self.host.notice_kinds())
        self.assertNotIn("budget_exceeded", self.host.notice_kinds())
        milestone = next(
            event for event in self.events_of(status, "milestone") if event["milestone"] == "max_children_exceeded"
        )
        self.assertIn("run max_children 2 exceeded after 2 children", milestone["detail"])
        self.assertIn("no new spawns", milestone["detail"])
        self.assertIn("resume with await rlm.factory.resume", milestone["detail"])
        self.assertEqual(self.executor._runs[result["run_id"]].pause_reason, "max_children exceeded")
        self.assertEqual(status["usage"]["spawns"], 2)
        self.assertEqual(status["usage"]["max_children"], 2)
        c_report = self.node_status(status, "c")
        self.assertEqual(c_report["status"], "running")
        self.assertEqual(c_report["instances"][0]["status"], "pending")
        self.assertEqual(self.host.spawn_calls("c"), [])
        await rlm_module.rlm.factory.resume(result["run_id"])
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        self.assertEqual(self.node_status(final, "c")["status"], "done")
        self.assertEqual(final["usage"]["spawns"], 3)
        self.assertEqual(self.host.notice_kinds(), ["max_children_exceeded", "finished"])

    @async_test
    async def test_foreach_children_count_against_the_run_max_children_budget(self) -> None:
        self.host.outcomes["src"] = {
            "status": "done",
            "answer": '```json\n{"items": ["w", "x", "y", "z"]}\n```',
        }
        self.store_factory(
            {
                "run": {"failure_policy": "continue", "max_children": 2, "max_parallel": 8},
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "items", "type": "json"}]},
                    {
                        "id": "fan",
                        "subagent": {"prompt": "Expand item {items}."},
                        "depends_on": ["src"],
                        "inputs": [{"name": "items", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "items", "max": 256},
                    },
                ],
            }
        )
        result = await self.start()
        paused = await self.settle(result)
        self.assertEqual(paused["state"], "paused")
        self.assertIn("max_children_exceeded", self.host.notice_kinds())
        self.assertEqual(self.executor._runs[result["run_id"]].pause_reason, "max_children exceeded")
        self.assertEqual(paused["usage"]["spawns"], 2)
        fan = self.node_status(paused, "fan")
        self.assertEqual(len(fan["instances"]), 4)
        self.assertEqual([instance["status"] for instance in fan["instances"]], ["running", "pending", "pending", "pending"])
        self.assertEqual(len(self.host.spawn_calls("fan")), 1)
        await rlm_module.rlm.factory.resume(result["run_id"])
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        self.assertEqual(self.node_status(final, "fan")["status"], "done")
        self.assertEqual(final["usage"]["spawns"], 5)
        self.assertEqual(
            sorted(call["prompt"] for call in self.host.spawn_calls("fan")),
            ["Expand item w.", "Expand item x.", "Expand item y.", "Expand item z."],
        )
        self.assertEqual(self.host.notice_kinds(), ["max_children_exceeded", "finished"])



    @async_test
    async def test_stop_cancels_children_and_pending_nodes(self) -> None:
        self.host.outcomes["a"] = {"status": "running"}
        self.store_factory(
            {
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker", "depends_on": ["a"]},
                ],
            }
        )
        result = await self.start()
        self.assertEqual(result["started"], ["a"])
        await self.wait_until(lambda: self.host.collects >= 1)
        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["run_id"], result["run_id"])
        self.assertEqual(stopped["state"], "stopped")
        self.assertEqual(stopped["cancelled"], ["a", "b"])
        self.assertEqual(self.host.deleted_targets(), ["child-1"])
        status = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(status["state"], "stopped")
        self.assertEqual(self.node_status(status, "a")["status"], "cancelled")
        self.assertEqual(self.node_status(status, "b")["status"], "cancelled")
        again = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(again, {"run_id": result["run_id"], "state": "stopped", "cancelled": []})
        run_stopped_events = [e for e in self.executor._runs[result["run_id"]].events if e["kind"] == "run_stopped"]
        self.assertEqual(len(run_stopped_events), 1)

    @async_test
    async def test_stop_delete_receipts_with_cancelled_status_complete_cleanly(self) -> None:
        self.host.outcomes["a"] = {"status": "running"}
        self.host.outcomes["b"] = {"status": "running"}
        self.store_factory(
            {
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                ],
            }
        )
        result = await self.start()
        await self.wait_until(lambda: self.host.collects >= 1)
        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["state"], "stopped")
        self.assertEqual(sorted(stopped["cancelled"]), ["a", "b"])
        self.assertEqual(self.all_events_of(result, "cancel_failed"), [])
        self.assertEqual(
            [event.get("detail") for event in self.all_events_of(result, "cancelled")],
            [None, None],
        )
        for child_id in ("child-1", "child-2"):
            deleted = await rlm_module.rlm.delete_subagent(child_id)
            self.assertEqual(deleted.status, "cancelled")

    @async_test
    async def test_concurrent_stop_runs_one_cancellation_pass(self) -> None:
        self.host.outcomes["a"] = {"status": "running"}
        self.host.outcomes["b"] = {"status": "running"}
        self.store_factory(
            {
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                ],
            }
        )
        result = await self.start()
        await self.wait_until(lambda: self.host.collects >= 1)
        delete_gate = self.host.gate("rlm.delete_subagent", 1)
        stop_one = asyncio.ensure_future(rlm_module.rlm.factory.stop(result["run_id"]))
        await self.wait_until(lambda: self.executor._runs[result["run_id"]].state == "stopping")
        stop_two = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stop_two, {"run_id": result["run_id"], "state": "stopping", "cancelled": []})
        delete_gate.set()
        stopped = await stop_one
        self.assertEqual(stopped["state"], "stopped")
        self.assertEqual(sorted(stopped["cancelled"]), ["a", "b"])
        status = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(status["state"], "stopped")
        self.assertEqual(sorted(self.host.deleted_targets()), ["child-1", "child-2"])
        self.assertEqual(len(self.host.deleted_targets()), 2)
        run_stopped_events = [e for e in self.executor._runs[result["run_id"]].events if e["kind"] == "run_stopped"]
        self.assertEqual(len(run_stopped_events), 1)

    @async_test
    async def test_stop_window_admits_no_new_spawns_and_never_finalizes(self) -> None:
        self.store_factory(
            {
                "run": {"max_parallel": 2},
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                    {"id": "c", "subagent": "worker"},
                ],
            }
        )
        collect_gate = self.host.gate("rlm.collect", 1)
        delete_gate = self.host.gate("rlm.delete_subagent", 1)
        result = await self.start()
        self.assertEqual(result["started"], ["a", "b"])
        run = self.executor._runs[result["run_id"]]
        await yield_loop_turn()
        stop_task = asyncio.ensure_future(rlm_module.rlm.factory.stop(result["run_id"]))
        for _ in range(1000):
            if run.state == "stopping":
                break
            await yield_loop_turn()
        self.assertEqual(run.state, "stopping")
        collect_gate.set()
        await run.task
        delete_gate.set()
        stopped = await stop_task
        self.assertEqual(stopped["state"], "stopped")
        status = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(status["state"], "stopped")
        self.assertEqual(self.host.notice_kinds(), [])
        self.assertEqual(len(self.host.calls_of("rlm.run")), 2)

    @async_test
    async def test_stop_during_in_flight_admission_deletes_the_child(self) -> None:
        self.host.rate_limit_first["a"] = 1
        spawn_gate = self.host.gate("rlm.run", 2)
        gate_entered = self.host.gate_entered("rlm.run", 2)
        self.store_factory({"nodes": [{"id": "a", "subagent": "worker"}]})
        result = await self.start()
        self.assertEqual(result["started"], [])
        await gate_entered.wait()
        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["state"], "stopping")
        self.assertEqual(stopped["cancelled"], [])
        spawn_gate.set()
        run = self.executor._runs[result["run_id"]]
        await run.task
        status = await rlm_module.rlm.factory.status(result["run_id"])
        instance = self.node_status(status, "a")["instances"][0]
        self.assertEqual(status["state"], "stopped")
        self.assertEqual(instance["status"], "cancelled")
        self.assertEqual(instance["child"], "child-1")
        self.assertEqual(self.host.deleted_targets(), ["child-1"])  # retracted
        self.assertEqual(status["usage"]["spawns"], 0)  # never registered
        self.assertEqual(len(self.host.spawn_calls("a")), 2)  # no re-admission
        # The child is retracted before the run can be reported stopped.
        kinds = [event["kind"] for event in status["events"]]
        self.assertLess(kinds.index("cancelled"), kinds.index("run_stopped"))
        self.assertNotIn("spawned", kinds[kinds.index("run_stopped") + 1 :])

    @async_test
    async def test_stop_during_an_in_flight_admission_that_fails_finishes_the_stop(self) -> None:
        # stop() waits for the in-flight spawn; when that spawn fails, no
        # child exists and the run must not stay stopping.
        self.host.rate_limit_first["a"] = 2
        spawn_gate = self.host.gate("rlm.run", 2)
        gate_entered = self.host.gate_entered("rlm.run", 2)
        self.store_factory({"nodes": [{"id": "a", "subagent": "worker"}]})
        result = await self.start()
        await gate_entered.wait()
        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["state"], "stopping")
        spawn_gate.set()  # the admission fails into a stopping run
        await self.executor._runs[result["run_id"]].task
        status = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(status["state"], "stopped")
        self.assertEqual(self.host.deleted_targets(), [])

    @async_test
    async def test_stop_during_admission_backoff_cancels_the_instance(self) -> None:
        # stop() lands while the loop waits out a rate-limit backoff
        # deadline: waking must not retry the spawn; the instance is
        # cancelled instead.
        self.sleeps = GatedSleep()
        self.executor = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        factory_module._DEFAULT_EXECUTOR = self.executor
        self.host.rate_limit_first["a"] = 2
        self.store_factory({"nodes": [{"id": "a", "subagent": "worker"}]})
        result = await self.start()
        self.assertEqual(result["started"], [])
        await self.sleeps.entered.wait()
        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["cancelled"], ["a"])
        self.sleeps.release.set()
        run = self.executor._runs[result["run_id"]]
        await run.task
        status = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(status["state"], "stopped")
        self.assertEqual(self.node_status(status, "a")["instances"][0]["status"], "cancelled")
        self.assertEqual(len(self.host.spawn_calls("a")), 2)
        self.assertEqual(self.host.deleted_targets(), [])
        self.assertEqual(status["usage"]["spawns"], 0)

    @async_test
    async def test_stop_cancels_an_in_flight_earlier_entry_of_a_reentered_state(self) -> None:
        self.host.child_outcomes["child-3"] = {"status": "running"}
        self.host.child_outcomes["child-4"] = {"status": "done", "answer": "x-two"}
        self.store_machine(
            {
                "run": {"max_parallel": 4},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {"id": "b", "entry": True, "subagent": "worker"},
                    {"id": "x", "subagent": "worker", "max_entries": 2},
                ],
                "transitions": [{"from": "a", "to": "x"}, {"from": "b", "to": "x"}],
            }
        )
        result = await self.start()
        self.assertEqual(result["started"], ["a", "b"])
        run = self.executor._runs[result["run_id"]]
        await self.wait_until(lambda: any(entry.status == "done" for entry in run.states["x"].entries))
        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["cancelled"], ["x"])
        status = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(status["state"], "stopped")
        node = self.node_status(status, "x")
        self.assertEqual([(e["index"], e["status"]) for e in node["entries"]], [(0, "cancelled"), (1, "done")])
        self.assertEqual([(i["index"], i["status"]) for i in node["instances"]], [(0, "cancelled"), (1, "done")])
        self.assertEqual(self.host.deleted_targets(), ["child-3"])

    @async_test
    async def test_concurrent_stop_during_fail_fast_deletes_each_child_once(self) -> None:
        self.host.outcomes["a"] = {"status": "error", "error": "boom"}
        delete_gate = self.host.gate("rlm.delete_subagent", 1)
        delete_entered = self.host.gate_entered("rlm.delete_subagent", 1)
        self.store_factory(
            {
                "run": {"failure_policy": "fail_fast"},
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                    {"id": "c", "subagent": "worker"},
                ],
            }
        )
        result = await self.start()
        await delete_entered.wait()
        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["state"], "stopping")
        delete_gate.set()
        run = self.executor._runs[result["run_id"]]
        await self.wait_until(lambda: run.task.done())
        final = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(final["state"], "stopped")
        self.assertEqual(sorted(self.host.deleted_targets()), ["child-2", "child-3"])
        self.assertEqual(
            len([event for event in self.all_events_of(result, "cancel_failed")]), 0
        )

    @async_test
    async def test_failed_delete_keeps_stop_incomplete_and_actor_owned(self) -> None:
        failing = DeleteFailsHost(clock=self.clock)
        patcher = patch.object(rlm_module, "host_request", failing)
        patcher.start()
        self.addCleanup(patcher.stop)
        failing.outcomes["a"] = {"status": "running"}
        self.store_factory({"nodes": [{"id": "a", "subagent": "worker"}]})
        result = await self.start()
        await self.wait_until(lambda: failing.collects >= 1)

        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["state"], "stopping")
        self.assertEqual(stopped["cancelled"], [])
        status = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(status["state"], "stopping")
        instance = self.node_status(status, "a")["instances"][0]
        self.assertEqual(instance["status"], "running")
        self.assertEqual(instance["child"], "child-1")
        self.assertIn("child-1", failing.children)
        kinds = [event["kind"] for event in status["events"]]
        self.assertIn("cancel_failed", kinds)
        self.assertNotIn("run_stopped", kinds)
        self.assertFalse(any(event["kind"] == "cancelled" and event.get("child") == "child-1" for event in status["events"]))

    @async_test
    async def test_rate_limit_at_admission_defers_to_backoff(self) -> None:
        self.host.rate_limit_first["a"] = 2
        self.store_factory({"nodes": [{"id": "a", "subagent": "worker"}]})
        result = await self.start()
        self.assertEqual(result["started"], [])
        self.assertEqual(self.sleeps.sleeps, [])
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("a")), 3)
        self.assertEqual(self.node_status(status, "a")["attempts"], 3)
        self.assertEqual(self.sleeps.sleeps, [1.0])

    @async_test
    async def test_rate_limit_backoff_exhaustion_fails_node(self) -> None:
        self.host.rate_limit_forever.add("b")
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker", "depends_on": ["a"]},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(BACKOFF_MAX_ATTEMPTS, 5)
        self.assertEqual(len(self.host.spawn_calls("b")), 5)
        b = self.node_status(status, "b")
        self.assertEqual(b["status"], "error")
        self.assertIn("spawn admission failed", b["error"])
        self.assertEqual(status["state"], "failed")
        self.assertTrue(self.sleeps.sleeps)
        self.assertTrue(all(delay <= POLL_TIMEOUT_MS / 1000 for delay in self.sleeps.sleeps))
        self.assertEqual(sum(self.sleeps.sleeps), 1.0 + 2.0 + 4.0 + 8.0)

    @async_test
    async def test_backoff_keeps_collecting_running_children(self) -> None:
        self.host.outcomes["a"] = {"status": "running"}
        self.host.rate_limit_first["b"] = 3
        self.store_factory(
            {
                "run": {"failure_policy": "continue"},
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                ],
            }
        )
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        self.assertEqual(result["started"], ["a"])
        await self.wait_until(lambda: any(e["kind"] == "spawn_backoff" for e in run.events))
        collects_at_backoff = self.host.collects
        self.host.outcomes["a"] = {"status": "done", "answer": "late-but-collected"}
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.node_status(status, "a")["status"], "done")
        self.assertEqual(self.node_status(status, "b")["status"], "done")
        self.assertGreater(self.host.collects, collects_at_backoff)
        settled = [e for e in self.all_events_of(result, "settled") if e.get("node") == "a" and e.get("status") == "done"]
        self.assertEqual(len(settled), 1)


    @async_test
    async def test_scale_chain_100_completes(self) -> None:
        nodes = [{"id": "n0", "subagent": {"prompt": "step"}}]
        for index in range(1, 100):
            nodes.append({"id": f"n{index}", "subagent": {"prompt": "step"}, "depends_on": [f"n{index - 1}"]})
        self.store_factory({"run": {"max_parallel": 8}, "nodes": nodes})
        started = time.monotonic()
        result = await self.start()
        status = await self.settle(result)
        elapsed = time.monotonic() - started
        self.assertEqual(status["state"], "done")
        self.assertEqual(len(status["nodes"]), 100)
        self.assertTrue(all(entry["status"] == "done" for entry in status["nodes"]))
        self.assertLess(elapsed, 10.0)

    @async_test
    async def test_scale_fan_1000_completes(self) -> None:
        nodes = [{"id": "n0", "subagent": {"prompt": "step"}}]
        for index in range(1, 1000):
            nodes.append({"id": f"n{index}", "subagent": {"prompt": "step"}, "depends_on": ["n0"]})
        self.store_factory({"run": {"max_parallel": 64}, "nodes": nodes})
        started = time.monotonic()
        result = await self.start()
        status = await self.settle(result)
        elapsed = time.monotonic() - started
        self.assertEqual(status["state"], "done")
        self.assertEqual(len(status["nodes"]), 1000)
        self.assertTrue(all(entry["status"] == "done" for entry in status["nodes"]))
        self.assertLess(elapsed, 10.0)


    @async_test
    async def test_status_marks_events_delivered_and_unknown_run_raises(self) -> None:
        self.store_factory({"nodes": [{"id": "a", "subagent": "worker"}]})
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        await self.wait_until(lambda: run.state != "running")
        stages = {event["kind"]: event["stage"] for event in run.events}
        self.assertEqual(stages["answer_captured"], "arrived")
        self.assertEqual(stages["milestone"], "shown")
        status = await rlm_module.rlm.factory.status(result["run_id"])
        after = {event["kind"]: event["stage"] for event in run.events}
        self.assertEqual(after["milestone"], "shown")
        self.assertEqual(after["answer_captured"], "delivered")
        self.assertEqual(status["events"][-1]["stage"], "shown")
        self.assertEqual(EVENT_WINDOW, 200)
        self.assertLessEqual(len(status["events"]), EVENT_WINDOW)
        self.assertEqual(self.host.notice_kinds(), ["finished"])
        for call in ("status", "stop", "resume"):
            with self.assertRaisesRegex(ValueError, "unknown factory run"):
                await getattr(rlm_module.rlm.factory, call)("no-such-run")

    @async_test
    async def test_milestone_notices_carry_validated_payloads(self) -> None:
        self.host.child_outcomes["child-1"] = {"status": "error", "error": "boom"}
        self.store_factory(
            {
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker", "depends_on": ["a"]},
                ],
            }
        )
        result = await self.start()
        paused = await self.settle(result)
        self.assertEqual(paused["state"], "paused")
        resume = await rlm_module.rlm.factory.resume(result["run_id"])
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        kinds = self.host.notice_kinds()
        self.assertEqual(kinds, ["paused", "finished"])
        paused_notice, finished_notice = self.host.notices
        self.assertEqual(paused_notice["kind"], "paused")
        self.assertEqual(paused_notice["run_id"], result["run_id"])
        self.assertIn("state a failed", paused_notice["detail"])
        self.assertIn("resume", paused_notice["detail"])
        self.assertEqual(paused_notice.get("node"), "a")
        self.assertEqual(finished_notice["kind"], "finished")
        self.assertEqual(finished_notice["run_id"], result["run_id"])
        self.assertIsNone(finished_notice.get("node"))
        self.assertEqual(set(paused_notice.keys()), {"run_id", "kind", "detail", "node"})
        self.assertEqual(set(finished_notice.keys()), {"run_id", "kind", "detail"})
        self.assertEqual(len(self.host.calls_of("factory.progress")), 2)

    @async_test
    async def test_dead_bridge_keeps_the_milestone_in_the_ledger(self) -> None:
        failing = DeadNoticeHost(clock=self.clock)
        patcher = patch.object(rlm_module, "host_request", failing)
        patcher.start()
        self.addCleanup(patcher.stop)
        failing.child_outcomes["child-1"] = {"status": "error", "error": "boom"}
        self.store_factory(
            {
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker", "depends_on": ["a"]},
                ],
            }
        )
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        await self.wait_until(lambda: run.state == "paused")
        await self.wait_until(lambda: any(event["kind"] == "milestone" for event in run.events))
        raw = [event for event in run.events if event["kind"] == "milestone"]
        self.assertEqual(len(raw), 1)
        self.assertEqual(raw[0]["stage"], "recorded")
        self.assertIn("state a failed", raw[0]["detail"])
        paused = await self.settle(result)
        self.assertEqual(paused["state"], "paused")
        milestones = [event for event in paused["events"] if event["kind"] == "milestone"]
        self.assertEqual(len(milestones), 1)
        self.assertEqual(milestones[0]["milestone"], "paused")
        self.assertEqual(milestones[0]["stage"], "delivered")
        self.assertIn("state a failed", milestones[0]["detail"])
        await rlm_module.rlm.factory.resume(result["run_id"])
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        self.assertEqual(self.node_status(final, "b")["status"], "done")



    @async_test
    async def test_machine_three_round_review_loop(self) -> None:
        self.host.child_outcomes["child-1"] = {"status": "done", "answer": "DRAFT-1"}
        self.host.child_outcomes["child-2"] = {
            "status": "done",
            "answer": '```json\n{"verdict": {"approved": false, "findings": ["AUDIT-A1"]}}\n```',
        }
        self.host.child_outcomes["child-3"] = {"status": "done", "answer": "fixed round 1"}
        self.host.child_outcomes["child-4"] = {
            "status": "done",
            "answer": '```json\n{"verdict": {"approved": false, "findings": ["AUDIT-B1"]}}\n```',
        }
        self.host.child_outcomes["child-5"] = {"status": "done", "answer": "fixed round 2"}
        self.host.child_outcomes["child-6"] = {
            "status": "done",
            "answer": '```json\n{"verdict": {"approved": true, "findings": []}}\n```',
        }
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 4},
                "states": [
                    {
                        "id": "draft",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "draft", "type": "text"}],
                    },
                    {
                        "id": "reviewing",
                        "subagent": "worker",
                        "inputs": [{"name": "draft", "type": "text", "from": "draft.draft"}],
                        "outputs": [{"name": "verdict", "type": "json"}],
                        "max_entries": 4,
                    },
                    {"id": "fixing", "subagent": "worker", "max_entries": 3},
                ],
                "transitions": [
                    {"from": "draft", "to": "reviewing"},
                    {
                        "from": "reviewing",
                        "to": "fixing",
                        "when": {"output": "verdict", "path": "approved", "op": "eq", "value": False},
                    },
                    {"from": "fixing", "to": "reviewing"},
                ],
            }
        )
        result = await self.start()
        self.assertEqual(result["started"], ["draft"])
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        reviewing = self.state_report(status, "reviewing")
        fixing = self.state_report(status, "fixing")
        self.assertEqual(reviewing["status"], "done")
        self.assertEqual(reviewing["entries_used"], 3)
        self.assertEqual(len(reviewing["entries"]), 3)
        self.assertEqual(len(reviewing["instances"]), 3)
        self.assertEqual(fixing["status"], "done")
        self.assertEqual(fixing["entries_used"], 2)
        self.assertEqual(len(self.host.spawn_calls("reviewing")), 3)
        self.assertEqual(len(self.host.spawn_calls("fixing")), 2)
        self.assertEqual(status["usage"]["transitions_fired"], 5)
        fired = self.all_events_of(result, "transition_fired")
        self.assertEqual(len(fired), 5)
        self.assertEqual(self.all_events_of(result, "transition_blocked"), [])

    @async_test
    async def test_machine_guard_switch_fires_only_the_matching_branch(self) -> None:
        self.host.outcomes["pick"] = {
            "status": "done",
            "answer": '```json\n{"pick": {"choice": "left"}}\n```',
        }
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [
                    {
                        "id": "pick",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "pick", "type": "json"}],
                    },
                    {"id": "left", "subagent": "worker"},
                    {"id": "right", "subagent": "worker"},
                ],
                "transitions": [
                    {"from": "pick", "to": "left", "when": {"output": "pick", "path": "choice", "op": "eq", "value": "left"}},
                    {"from": "pick", "to": "right", "when": {"output": "pick", "path": "choice", "op": "eq", "value": "right"}},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        left = self.state_report(status, "left")
        right = self.state_report(status, "right")
        self.assertEqual(left["status"], "done")
        self.assertEqual(left["entries_used"], 1)
        self.assertEqual(right["entries_used"], 0)
        self.assertEqual(right["status"], "pending")
        self.assertEqual(self.host.spawn_calls("right"), [])
        self.assertEqual(status["usage"]["transitions_fired"], 1)
        fired = self.all_events_of(result, "transition_fired")
        self.assertEqual(len(fired), 1)
        self.assertEqual(
            fired[0]["when"],
            {"output": "pick", "path": "choice", "op": "eq", "value": "left"},
        )
        graph = await rlm_module.rlm.factory.graph(result["run_id"])
        self.assertEqual(len(graph["last_fired"]), 1)
        self.assertEqual(
            graph["last_fired"][0]["when"],
            {"output": "pick", "path": "choice", "op": "eq", "value": "left"},
        )

    @async_test
    async def test_machine_fan_out_from_one_settle_fires_all(self) -> None:
        self.host.outcomes["fan"] = {"status": "done", "answer": "go"}
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [
                    {"id": "fan", "entry": True, "subagent": "worker", "outputs": [{"name": "go", "type": "text"}]},
                    {"id": "left", "subagent": "worker"},
                    {"id": "right", "subagent": "worker"},
                ],
                "transitions": [
                    {"from": "fan", "to": "left"},
                    {"from": "fan", "to": "right"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.state_report(status, "left")["status"], "done")
        self.assertEqual(self.state_report(status, "right")["status"], "done")
        self.assertEqual(status["usage"]["transitions_fired"], 2)
        fired = self.all_events_of(result, "transition_fired")
        self.assertEqual([event["to"] for event in fired], ["left", "right"])

    @async_test
    async def test_machine_max_entries_blocked_transition_quiesces_done(self) -> None:
        self.store_machine(
            {
                "states": [
                    {"id": "once", "entry": True, "subagent": "worker", "max_entries": 1},
                    {"id": "sink", "subagent": "worker", "max_entries": 1},
                ],
                "transitions": [
                    {"from": "once", "to": "sink"},
                    {"from": "once", "to": "sink"},
                    {"from": "once", "to": "once"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        once = self.state_report(status, "once")
        self.assertEqual(once["entries_used"], 1)
        self.assertEqual(once["max_entries"], 1)
        sink = self.state_report(status, "sink")
        self.assertEqual(sink["entries_used"], 1)
        self.assertEqual(status["usage"]["transitions_fired"], 1)
        blocked = self.all_events_of(result, "transition_blocked")
        self.assertEqual(len(blocked), 2)
        self.assertTrue(all(event["to"] in ("once", "sink") for event in blocked))

    @async_test
    async def test_machine_self_loop_reenters_until_guard_fails(self) -> None:
        self.host.child_outcomes["child-1"] = {
            "status": "done",
            "answer": '```json\n{"count": {"value": 1}}\n```',
        }
        self.host.child_outcomes["child-2"] = {
            "status": "done",
            "answer": '```json\n{"count": {"value": 2}}\n```',
        }
        self.host.child_outcomes["child-3"] = {
            "status": "done",
            "answer": '```json\n{"count": {"value": 3}}\n```',
        }
        self.store_machine(
            {
                "states": [
                    {
                        "id": "tick",
                        "entry": True,
                        "subagent": "worker",
                        "max_entries": 4,
                        "outputs": [{"name": "count", "type": "json"}],
                    }
                ],
                "transitions": [
                    {"from": "tick", "to": "tick", "when": {"output": "count", "path": "value", "op": "lt", "value": 3}},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        tick = self.state_report(status, "tick")
        self.assertEqual(tick["entries_used"], 3)
        self.assertEqual(len(self.host.spawn_calls("tick")), 3)
        self.assertEqual(status["usage"]["transitions_fired"], 2)

    @async_test
    async def test_machine_max_transitions_pauses_once_then_resumes(self) -> None:
        self.store_machine(
            {
                "run": {"max_transitions": 1, "failure_policy": "continue"},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                    {"id": "c", "subagent": "worker"},
                ],
                "transitions": [
                    {"from": "a", "to": "b"},
                    {"from": "b", "to": "c"},
                ],
            }
        )
        result = await self.start()
        paused = await self.settle(result)
        self.assertEqual(paused["state"], "paused")
        self.assertIn("max_transitions_exceeded", self.host.notice_kinds())
        self.assertNotIn("budget_exceeded", self.host.notice_kinds())
        self.assertEqual(paused["usage"]["transitions_fired"], 1)
        self.assertEqual(self.state_report(paused, "b")["status"], "done")
        self.assertEqual(self.state_report(paused, "c")["entries_used"], 0)
        resumed = await rlm_module.rlm.factory.resume(result["run_id"])
        self.assertEqual(resumed["state"], "running")
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        self.assertEqual(final["usage"]["transitions_fired"], 2)
        self.assertEqual(self.state_report(final, "c")["status"], "done")

    @async_test
    async def test_machine_max_transitions_pause_mid_settle_does_not_refire_on_resume(self) -> None:
        self.store_machine(
            {
                "run": {"max_transitions": 1, "failure_policy": "continue"},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                    {"id": "c", "subagent": "worker"},
                ],
                "transitions": [
                    {"from": "a", "to": "b"},
                    {"from": "a", "to": "c"},
                ],
            }
        )
        result = await self.start()
        paused = await self.settle(result)
        self.assertEqual(paused["state"], "paused")
        self.assertIn("max_transitions_exceeded", self.host.notice_kinds())
        self.assertEqual(self.state_report(paused, "b")["entries_used"], 1)
        self.assertEqual(self.state_report(paused, "c")["entries_used"], 0)
        self.assertEqual(paused["usage"]["transitions_fired"], 1)
        await rlm_module.rlm.factory.resume(result["run_id"])
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        self.assertEqual(self.state_report(final, "b")["entries_used"], 1)
        self.assertEqual(self.state_report(final, "c")["entries_used"], 1)
        self.assertEqual(len(self.host.spawn_calls("b")), 1)
        self.assertEqual(final["usage"]["transitions_fired"], 2)

    @async_test
    async def test_machine_join_paused_at_max_transitions_fires_after_resume(self) -> None:
        self.store_machine(
            {
                "run": {"max_transitions": 1, "failure_policy": "continue"},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {"id": "b", "entry": True, "subagent": "worker"},
                    {"id": "c", "subagent": "worker", "max_entries": 2},
                ],
                "transitions": [
                    {"from": "a", "to": "c"},
                    {"from": ["a", "b"], "to": "c"},
                ],
            }
        )
        result = await self.start()
        paused = await self.settle(result)
        self.assertEqual(paused["state"], "paused")
        self.assertIn("max_transitions_exceeded", self.host.notice_kinds())
        self.assertEqual(self.state_report(paused, "c")["entries_used"], 1)
        self.assertEqual(paused["usage"]["transitions_fired"], 1)
        await rlm_module.rlm.factory.resume(result["run_id"])
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        self.assertEqual(self.state_report(final, "c")["entries_used"], 2)
        joins = [e for e in self.all_events_of(result, "transition_fired") if e.get("from") == ["a", "b"]]
        self.assertEqual(len(joins), 1)
        self.assertEqual(len(self.host.spawn_calls("c")), 2)
        self.assertEqual(final["usage"]["transitions_fired"], 2)

    @async_test
    async def test_machine_guards_compare_json_strictly(self) -> None:
        self.host.outcomes["pick"] = {
            "status": "done",
            "answer": '```json\n{"pick": {"approved": true}}\n```',
        }
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [
                    {"id": "pick", "entry": True, "subagent": "worker", "outputs": [{"name": "pick", "type": "json"}]},
                    {"id": "boolish", "subagent": "worker"},
                    {"id": "numish", "subagent": "worker"},
                    {"id": "strish", "subagent": "worker"},
                ],
                "transitions": [
                    {"from": "pick", "to": "boolish", "when": {"output": "pick", "path": "approved", "op": "eq", "value": True}},
                    {"from": "pick", "to": "numish", "when": {"output": "pick", "path": "approved", "op": "eq", "value": 1}},
                    {"from": "pick", "to": "strish", "when": {"output": "pick", "path": "approved", "op": "eq", "value": "true"}},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.state_report(status, "boolish")["status"], "done")
        self.assertEqual(self.state_report(status, "numish")["entries_used"], 0)
        self.assertEqual(self.state_report(status, "strish")["entries_used"], 0)

        self.host.outcomes["num"] = {
            "status": "done",
            "answer": '```json\n{"num": {"value": 1.0}}\n```',
        }
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [
                    {"id": "num", "entry": True, "subagent": "worker", "outputs": [{"name": "num", "type": "json"}]},
                    {"id": "floats", "subagent": "worker"},
                ],
                "transitions": [
                    {"from": "num", "to": "floats", "when": {"output": "num", "path": "value", "op": "eq", "value": 1}},
                ],
            },
            spec_id="numeric",
        )
        result = await self.start("numeric")
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.state_report(status, "floats")["status"], "done")

        self.host.outcomes["flag"] = {
            "status": "done",
            "answer": '```json\n{"flag": {"on": true}}\n```',
        }
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [
                    {"id": "flag", "entry": True, "subagent": "worker", "outputs": [{"name": "flag", "type": "json"}]},
                    {"id": "notone", "subagent": "worker"},
                ],
                "transitions": [
                    {"from": "flag", "to": "notone", "when": {"output": "flag", "path": "on", "op": "ne", "value": 1}},
                ],
            },
            spec_id="necheck",
        )
        result = await self.start("necheck")
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.state_report(status, "notone")["status"], "done")

    def test_json_output_binds_from_the_fence_that_carries_the_port(self) -> None:
        two_fences = '```json\n{"o": 1}\n```\n\n```json\n{"summary": "s"}\n```'
        self.assertEqual(_parse_json_output(two_fences, "o"), (1, None))
        self.assertEqual(_parse_json_output(two_fences, "summary"), ("s", None))
        both = '```json\n{"o": "first"}\n```\n\n```json\n{"o": "last"}\n```'
        self.assertEqual(_parse_json_output(both, "o"), ("last", None))
        self.assertEqual(_parse_json_output('{"o": 2}', "o"), (2, None))
        value, error = _parse_json_output(two_fences, "missing")
        self.assertIsNone(value)
        self.assertIn("no JSON object containing output 'missing'", error)

    def test_json_output_binds_from_terminal_bare_and_dirty_tails(self) -> None:
        plain_tail = 'Gate ran clean on the worktree.\n\n{"verdict": "pass", "head": "abc"}'
        self.assertEqual(_parse_json_output(plain_tail, "verdict"), ("pass", None))
        unclosed = '```json\n{"verdict": "pass"}'
        self.assertEqual(_parse_json_output(unclosed, "verdict"), ("pass", None))
        dirty = '---\n{"verdict": "pass"}\n``` --'
        self.assertEqual(_parse_json_output(dirty, "verdict"), ("pass", None))
        braces = 'note: {"verdict": "pass", "detail": "quoted } and { inside"}'
        self.assertEqual(_parse_json_output(braces, "verdict"), ("pass", None))
        fenced_then_bare = '```json\n{"verdict": "fenced"}\n```\n\n{"verdict": "bare"}'
        self.assertEqual(_parse_json_output(fenced_then_bare, "verdict"), ("fenced", None))
        two_bare = '{"verdict": "stale"}\n.\n{"verdict": "last"}'
        self.assertEqual(_parse_json_output(two_bare, "verdict"), ("last", None))
        not_terminal = '{"verdict": "pass"}\n\nAll checks green, done.'
        value, error = _parse_json_output(not_terminal, "verdict")
        self.assertIsNone(value)
        self.assertIn("no JSON object containing output 'verdict'", error)
        wrong_port = 'gate done\n\n{"status": "done"}'
        value, error = _parse_json_output(wrong_port, "verdict")
        self.assertIsNone(value)
        self.assertIn("no JSON object containing output 'verdict'", error)
        prose_only = "The gate ran clean; there is nothing to bind."
        value, error = _parse_json_output(prose_only, "verdict")
        self.assertIsNone(value)
        self.assertEqual(
            error, "no JSON object containing output 'verdict' in the upstream answer"
        )

    def test_terminal_object_survives_prose_delimiters(self) -> None:
        stray_quote = 'The gate said "all green, and\n\n{"verdict": "pass"}'
        self.assertEqual(_parse_json_output(stray_quote, "verdict"), ("pass", None))
        stray_brace = 'here is the { stray brace in prose\n\n{"verdict": "pass"}'
        self.assertEqual(_parse_json_output(stray_brace, "verdict"), ("pass", None))
        between = '{"verdict": "stale"} and "so on\n\n{"verdict": "last"}'
        self.assertEqual(_parse_json_output(between, "verdict"), ("last", None))
        truncated = '{"outer": {"verdict": "x"}'
        value, error = _parse_json_output(truncated, "verdict")
        self.assertIsNone(value)
        self.assertIn("no JSON object containing output 'verdict'", error)
        not_terminal = '{"verdict": "pass"}\nAll checks green, "done."'
        value, error = _parse_json_output(not_terminal, "verdict")
        self.assertIsNone(value)
        self.assertIn("no JSON object containing output 'verdict'", error)

    def test_guard_primitives_json_strict_and_defensive(self) -> None:
        outputs = {"verdict": {"approved": True, "count": 1.0, "tags": ["a"]}}
        when = lambda **kw: {"output": "verdict", **kw}  # noqa: E731
        self.assertFalse(_guard_passes(when(path="approved", op="eq", value=1), outputs))
        self.assertFalse(_guard_passes(when(path="approved", op="eq", value=0), outputs))
        self.assertTrue(_guard_passes(when(path="approved", op="ne", value=1), outputs))
        self.assertTrue(_guard_passes(when(path="count", op="eq", value=1), outputs))
        self.assertTrue(_guard_passes(when(path="count", op="lte", value=1.5), outputs))
        self.assertTrue(_guard_passes(when(path="tags", op="contains", value=["a"]), outputs))
        self.assertFalse(_guard_passes(when(path="tags", op="contains", value=[]), outputs))
        self.assertFalse(_guard_passes(when(path="gone", op="ne", value=1), outputs))
        self.assertFalse(_guard_passes(when(path="gone", op="exists"), outputs))
        self.assertTrue(_guard_passes(when(path="approved", op="exists"), outputs))
        big = {"verdict": {"n": 9007199254740993}}
        self.assertTrue(_guard_passes(when(path="n", op="eq", value=9007199254740993), big))
        self.assertFalse(_guard_passes(when(path="n", op="eq", value=9007199254740992), big))
        self.assertTrue(_guard_passes(when(path="n", op="ne", value=9007199254740992), big))
        self.assertTrue(_guard_passes(when(path="count", op="eq", value=1.0), outputs))

    @async_test
    async def test_machine_stall_fails_with_the_pending_entry_reason(self) -> None:
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker", "outputs": [{"name": "o", "type": "text"}]},
                    {"id": "b", "subagent": "worker", "inputs": [{"name": "i", "type": "text", "from": "c.o"}]},
                    {"id": "c", "subagent": "worker", "outputs": [{"name": "o", "type": "text"}]},
                ],
                "transitions": [{"from": "a", "to": "b"}],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        b = self.state_report(status, "b")
        self.assertEqual(b["status"], "pending")
        stall_events = self.events_of(status, "executor_error")
        self.assertEqual(len(stall_events), 1)
        self.assertIn("pending entry of state 'b'", stall_events[0]["error"])
        self.assertIn("never settled", stall_events[0]["error"])
        self.assertIn("failed", self.host.notice_kinds())

    @async_test
    async def test_machine_optional_input_binds_null_then_the_real_settle(self) -> None:
        self.host.child_outcomes["child-1"] = {"status": "done", "answer": "GO"}
        self.host.child_outcomes["child-2"] = {
            "status": "done",
            "answer": '```json\n{"verdict": {"approved": false, "findings": ["AUDIT-A1"]}}\n```',
        }
        self.host.child_outcomes["child-3"] = {
            "status": "done",
            "answer": '```json\n{"fix": {"fixed": ["AUDIT-A1"]}}\n```',
        }
        self.host.child_outcomes["child-4"] = {
            "status": "done",
            "answer": '```json\n{"verdict": {"approved": true, "findings": []}}\n```',
        }
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 4},
                "states": [
                    {"id": "seed", "entry": True, "subagent": "worker", "outputs": [{"name": "go", "type": "text"}]},
                    {
                        "id": "rev",
                        "subagent": "worker",
                        "inputs": [
                            {"name": "go", "type": "text", "from": "seed.go"},
                            {"name": "fix", "type": "json", "from": "fixer.fix", "optional": True},
                        ],
                        "outputs": [{"name": "verdict", "type": "json"}],
                        "max_entries": 4,
                    },
                    {
                        "id": "fixer",
                        "subagent": "worker",
                        "inputs": [{"name": "verdict", "type": "json", "from": "rev.verdict"}],
                        "outputs": [{"name": "fix", "type": "json"}],
                        "max_entries": 2,
                    },
                ],
                "transitions": [
                    {"from": "seed", "to": "rev"},
                    {"from": "rev", "to": "fixer", "when": {"output": "verdict", "path": "approved", "op": "eq", "value": False}},
                    {"from": "fixer", "to": "rev"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        rev_prompts = [call["prompt"] for call in self.host.spawn_calls("rev")]
        self.assertEqual(len(rev_prompts), 2)
        self.assertIn("null", rev_prompts[0])
        self.assertNotIn("AUDIT-A1", rev_prompts[0])
        self.assertIn("AUDIT-A1", rev_prompts[1])
        rev = self.state_report(status, "rev")
        self.assertEqual(rev["entries_used"], 2)
        self.assertEqual(self.state_report(status, "fixer")["entries_used"], 1)
        self.assertEqual(status["usage"]["transitions_fired"], 3)

    @async_test
    async def test_machine_loop_back_into_entry_state_binds_null_then_the_real_settle(self) -> None:
        self.host.child_outcomes["child-1"] = {"status": "done", "answer": "FINDINGS-1"}
        self.host.child_outcomes["child-2"] = {
            "status": "done",
            "answer": '```json\n{"verdict": {"approved": false, "objections": ["OBJ-A1"]}}\n```',
        }
        self.host.child_outcomes["child-3"] = {"status": "done", "answer": "FINDINGS-2"}
        self.host.child_outcomes["child-4"] = {
            "status": "done",
            "answer": '```json\n{"verdict": {"approved": true, "objections": []}}\n```',
        }
        self.store_machine(
            {
                "states": [
                    {
                        "id": "investigate",
                        "entry": True,
                        "subagent": "worker",
                        "inputs": [{"name": "verdict", "type": "json", "from": "check.verdict", "optional": True}],
                        "outputs": [{"name": "findings", "type": "text"}],
                        "max_entries": 3,
                    },
                    {
                        "id": "check",
                        "subagent": "worker",
                        "inputs": [{"name": "findings", "type": "text", "from": "investigate.findings"}],
                        "outputs": [{"name": "verdict", "type": "json"}],
                        "max_entries": 3,
                    },
                ],
                "transitions": [
                    {"from": "investigate", "to": "check"},
                    {
                        "from": "check",
                        "to": "investigate",
                        "when": {"output": "verdict", "path": "approved", "op": "eq", "value": False},
                    },
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        prompts = [call["prompt"] for call in self.host.spawn_calls("investigate")]
        self.assertEqual(len(prompts), 2)
        self.assertIn("null", prompts[0])
        self.assertNotIn("OBJ-A1", prompts[0])
        self.assertIn("OBJ-A1", prompts[1])
        self.assertEqual(self.state_report(status, "check")["entries_used"], 2)

    @async_test
    async def test_machine_optional_foreach_over_expands_empty_then_the_real_settle(self) -> None:
        self.host.outcomes["src"] = {
            "status": "done",
            "answer": '```json\n{"items": ["a", "b", "c"]}\n```',
        }
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 4},
                "states": [
                    {"id": "seed", "entry": True, "subagent": "worker"},
                    {
                        "id": "fan",
                        "subagent": {"prompt": "Process item {items}."},
                        "inputs": [{"name": "items", "type": "json", "from": "src.items", "optional": True}],
                        "foreach": {"over": "items", "max": 4},
                        "max_entries": 2,
                    },
                    {
                        "id": "src",
                        "subagent": "worker",
                        "outputs": [{"name": "items", "type": "json"}],
                        "max_entries": 1,
                    },
                ],
                "transitions": [
                    {"from": "seed", "to": "fan"},
                    {"from": "fan", "to": "src"},
                    {"from": "src", "to": "fan"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        fan = self.state_report(status, "fan")
        self.assertEqual(fan["entries_used"], 2)
        self.assertEqual([entry["status"] for entry in fan["entries"]], ["done", "done"])
        self.assertEqual(self.all_events_of(result, "node_error"), [])
        self.assertEqual(
            [
                e["detail"]
                for e in self.all_events_of(result, "node_ready")
                if e.get("node") == "fan" and e.get("entry") == 0
            ],
            ["foreach expanded to zero items; nothing to run"],
        )
        self.assertEqual(
            [call["prompt"] for call in self.host.spawn_calls("fan")],
            ["Process item a.", "Process item b.", "Process item c."],
        )
        self.assertEqual(self.state_report(status, "src")["entries_used"], 1)
        self.assertEqual(status["usage"]["transitions_fired"], 3)

    @async_test
    async def test_machine_optional_input_over_an_errored_source_binds_the_null_sentinel(self) -> None:
        self.host.child_outcomes["child-1"] = {"status": "done", "answer": "GO"}
        self.host.child_outcomes["child-2"] = {
            "status": "done",
            "answer": '```json\n{"verdict": {"approved": false, "findings": ["AUDIT-A1"]}}\n```',
        }
        self.host.child_outcomes["child-3"] = {"status": "error", "error": "fixer exploded"}
        self.host.child_outcomes["child-4"] = {
            "status": "done",
            "answer": '```json\n{"verdict": {"approved": true, "findings": []}}\n```',
        }
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 4},
                "states": [
                    {"id": "seed", "entry": True, "subagent": "worker", "outputs": [{"name": "go", "type": "text"}]},
                    {
                        "id": "rev",
                        "subagent": "worker",
                        "inputs": [
                            {"name": "go", "type": "text", "from": "seed.go"},
                            {"name": "fix", "type": "json", "from": "fixer.fix", "optional": True},
                        ],
                        "outputs": [{"name": "verdict", "type": "json"}],
                        "max_entries": 4,
                    },
                    {
                        "id": "fixer",
                        "subagent": "worker",
                        "inputs": [{"name": "verdict", "type": "json", "from": "rev.verdict"}],
                        "outputs": [{"name": "fix", "type": "json"}],
                        "max_entries": 2,
                    },
                ],
                "transitions": [
                    {"from": "seed", "to": "rev"},
                    {"from": "rev", "to": "fixer", "when": {"output": "verdict", "path": "approved", "op": "eq", "value": False}},
                    {"from": "fixer", "to": "rev"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        rev = self.state_report(status, "rev")
        self.assertEqual(rev["entries_used"], 2)
        self.assertEqual([entry["status"] for entry in rev["entries"]], ["done", "done"])
        self.assertNotIn("error", rev)
        fixer = self.state_report(status, "fixer")
        self.assertEqual(fixer["entries_used"], 1)
        self.assertEqual(fixer["error"], "fixer exploded")
        rev_prompts = [call["prompt"] for call in self.host.spawn_calls("rev")]
        self.assertEqual(len(rev_prompts), 2)
        self.assertIn("- fix: null", rev_prompts[0])
        self.assertIn("- fix: null", rev_prompts[1])
        self.assertEqual(len(self.host.spawn_calls("fixer")), 1)

    @async_test
    async def test_machine_optional_foreach_over_an_errored_source_expands_empty(self) -> None:
        self.host.outcomes["src"] = {"status": "error", "error": "src exploded"}
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 4},
                "states": [
                    {"id": "seed", "entry": True, "subagent": "worker"},
                    {
                        "id": "fan",
                        "subagent": {"prompt": "Process item {items}."},
                        "inputs": [{"name": "items", "type": "json", "from": "src.items", "optional": True}],
                        "foreach": {"over": "items", "max": 4},
                        "max_entries": 2,
                    },
                    {
                        "id": "src",
                        "subagent": "worker",
                        "outputs": [{"name": "items", "type": "json"}],
                        "max_entries": 1,
                    },
                ],
                "transitions": [
                    {"from": "seed", "to": "fan"},
                    {"from": "fan", "to": "src"},
                    {"from": "src", "to": "fan"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        fan = self.state_report(status, "fan")
        self.assertEqual(fan["entries_used"], 2)
        self.assertEqual([entry["status"] for entry in fan["entries"]], ["done", "done"])
        self.assertNotIn("error", fan)
        self.assertEqual(self.host.spawn_calls("fan"), [])
        self.assertEqual(
            [e for e in self.all_events_of(result, "node_error") if e.get("node") == "fan"],
            [],
        )
        self.assertEqual(
            [e["detail"] for e in self.all_events_of(result, "node_ready") if e.get("node") == "fan"],
            ["foreach expanded to zero items; nothing to run"] * 2,
        )
        node_reply = self.executor._node_report(result["run_id"], "fan")
        self.assertEqual(node_reply["state"]["id"], "fan")
        self.assertEqual(node_reply["entry"]["status"], "done")
        self.assertIn("outputs", node_reply["entry"])
        self.assertIn("output_errors", node_reply["entry"])
        self.assertIsNone(node_reply["instance"])

    @async_test
    async def test_optional_input_waits_for_a_live_upstream_before_spawning(self) -> None:
        self.host.outcomes["impl"] = {"status": "running"}
        self.host.outcomes["validate"] = {"status": "done", "answer": "VALIDATED"}
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 4},
                "states": [
                    {"id": "seed", "entry": True, "subagent": "worker"},
                    {
                        "id": "impl",
                        "subagent": "worker",
                        "outputs": [{"name": "result", "type": "text"}],
                    },
                    {
                        "id": "validate",
                        "subagent": {"prompt": "Validate the build at {result}."},
                        "inputs": [
                            {"name": "result", "type": "text", "from": "impl.result", "optional": True}
                        ],
                    },
                ],
                "transitions": [
                    {"from": "seed", "to": "impl"},
                    {"from": "seed", "to": "validate"},
                ],
            }
        )
        result = await self.start()
        await self.wait_until(lambda: len(self.host.spawn_calls("impl")) == 1)
        await self.wait_until(lambda: self.host.collects >= 3)
        self.assertEqual(self.host.spawn_calls("validate"), [])
        self.host.outcomes["impl"] = {"status": "done", "answer": "WTREE-A1"}
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        validate_calls = self.host.spawn_calls("validate")
        self.assertEqual(len(validate_calls), 1)
        self.assertIn("WTREE-A1", validate_calls[0]["prompt"])
        self.assertNotIn("None", validate_calls[0]["prompt"])

    @async_test
    async def test_capture_retry_rebinds_a_settle_that_raced_the_answer_capture(self) -> None:
        self.host = LateAnswerHost(clock=self.clock, late_children={"child-2"})
        repatch = patch.object(rlm_module, "host_request", self.host)
        repatch.start()
        self.addCleanup(repatch.stop)
        self.host.outcomes["build"] = {
            "status": "done",
            "answer": '```json\n{"built": "BIN-A1"}\n```',
        }
        self.host.outcomes["use"] = {"status": "done", "answer": "USED"}
        self.store_machine(
            {
                "run": {"failure_policy": "escalate", "max_parallel": 4},
                "states": [
                    {"id": "seed", "entry": True, "subagent": "worker"},
                    {
                        "id": "build",
                        "subagent": "worker",
                        "outputs": [{"name": "built", "type": "json"}],
                    },
                    {
                        "id": "use",
                        "subagent": {"prompt": "Use {built}."},
                        "inputs": [{"name": "built", "type": "json", "from": "build.built"}],
                    },
                ],
                "transitions": [
                    {"from": "seed", "to": "build"},
                    {"from": "build", "to": "use"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.host.collects_of.get("child-2"), 1)
        self.assertEqual(
            [call["prompt"] for call in self.host.spawn_calls("use")],
            ['Use "BIN-A1".'],
        )
        self.assertEqual(self.all_events_of(result, "output_capture_failed"), [])

    @async_test
    async def test_missing_answer_capture_has_a_bounded_poll_window(self) -> None:
        self.host.outcomes["work"] = {"status": "done"}
        self.store_factory({"nodes": [{"id": "work", "subagent": "worker",
                                      "outputs": [{"name": "data", "type": "json"}]}]})
        before = self.clock()
        result = await self.start()
        status = await self.settle(result)
        elapsed = self.clock() - before
        self.assertEqual(status["state"], "paused")
        self.assertGreater(elapsed, 0)
        self.assertLessEqual(elapsed, factory_module.POLL_TIMEOUT_MS / 1000 + 1e-9)
        self.assertEqual(len(self.host.spawn_calls("work")), 1)
        self.assertIn("captured no value", self.node_status(status, "work")["error"])

    @async_test
    async def test_stop_during_missing_answer_poll_preserves_cancellation(self) -> None:
        self.host.outcomes["work"] = {"status": "done"}
        sleeps = GatedSleep()
        self.executor._sleep_fn = sleeps
        self.store_factory({"nodes": [{"id": "work", "subagent": "worker",
                                      "outputs": [{"name": "data", "type": "json"}]}]})
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        await self.wait_until(sleeps.entered.is_set)
        await rlm_module.rlm.factory.stop(result["run_id"])
        sleeps.release.set()
        await run.task
        entry = run.states["work"].entries[0]
        self.assertEqual(run.state, "stopped")
        self.assertEqual(entry.status, "cancelled")
        self.assertFalse(entry.instances[0].provisional)
        self.assertEqual(self.all_events_of(result, "retry"), [])
        self.assertEqual(len(self.host.spawn_calls("work")), 1)

    @async_test
    async def test_capture_waits_for_the_settled_workers_answer_handoff(self) -> None:
        handoff_requested = asyncio.Event()
        answer_ready = asyncio.Event()

        class HandoffHost(FakeHost):
            empty_reads = 0

            async def __call__(self, request_type, payload=None):
                response = await super().__call__(request_type, payload)
                if request_type == "rlm.collect" and not answer_ready.is_set():
                    for row in response["results"]:
                        if row["rlm_child_id"] == "child-1":
                            row.pop("answer_text", None)
                            row.pop("answer_preview", None)
                            self.empty_reads += 1
                            if self.empty_reads >= 2:
                                handoff_requested.set()
                return response

        class YieldingSleep(ClockSleep):
            async def __call__(self, seconds):
                await super().__call__(seconds)
                await yield_loop_turn()

        self.host = HandoffHost(clock=self.clock)
        self.host.outcomes["work"] = {"status": "done", "answer": '{"data": {"ok": true}}'}
        repatch = patch.object(rlm_module, "host_request", self.host)
        repatch.start()
        self.addCleanup(repatch.stop)
        self.executor._sleep_fn = YieldingSleep(self.clock)

        async def finish_handoff():
            await handoff_requested.wait()
            answer_ready.set()

        handoff = asyncio.create_task(finish_handoff())
        self.store_factory({"nodes": [{"id": "work", "subagent": "worker",
                                      "outputs": [{"name": "data", "type": "json"}]}]})
        result = await self.start()
        status = await self.settle(result)
        await handoff
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.node_status(status, "work")["entries_used"], 1)
        self.assertEqual(len(self.host.spawn_calls("work")), 1)
        self.assertEqual(self.all_events_of(result, "output_capture_failed"), [])

    @async_test
    async def test_child_exit_captures_a_provisional_answer_and_marks_needs_verify(self) -> None:
        self.host.child_outcomes["child-1"] = {
            "status": "error",
            "error": "worker exited mid-flight",
            "answer": "The CI gate ran clean on lane A; the report is at /tmp/report.md.",
        }
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 4},
                "states": [
                    {"id": "work", "entry": True, "subagent": "worker"},
                ],
                "transitions": [],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        self.assertEqual(status["needs_verify"], ["work"])
        work = self.state_report(status, "work")
        self.assertEqual(work["needs_verify"], True)
        entry_row = work["entries"][0]
        self.assertEqual(entry_row["status"], "error")
        self.assertEqual(entry_row["needs_verify"], True)
        self.assertIn("report is at /tmp/report.md", entry_row["provisional_answer"])
        self.assertEqual(
            [event["node"] for event in self.all_events_of(result, "needs_verify")],
            ["work"],
        )
        self.assertEqual(self.all_events_of(result, "answer_captured"), [])
        self.assertEqual(status["usage"]["settled"], 1)

    @async_test
    async def test_late_sibling_exit_after_terminal_entry_still_marks_needs_verify(self) -> None:
        self.host.outcomes["src"] = {"status": "done", "answer": '{"items": ["a", "b"]}'}
        self.store_factory(
            {
                "run": {"failure_policy": "continue", "max_parallel": 8},
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "items", "type": "json"}]},
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "depends_on": ["src"],
                        "inputs": [{"name": "items", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "items", "max": 2},
                    },
                ],
            }
        )
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        self.host.child_outcomes["child-2"] = {"status": "error", "error": "boom-1"}
        self.host.child_outcomes["child-3"] = {"status": "running"}
        await self.wait_until(
            lambda: any(entry.status == "error" for entry in run.states["fan"].entries)
        )
        self.host.child_outcomes["child-3"] = {
            "status": "error",
            "error": "worker exited mid-flight",
            "answer": "Lane B finished; results staged at /tmp/lane-b.md.",
        }
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        self.assertEqual(status["needs_verify"], ["fan"])
        fan = self.state_report(status, "fan")
        self.assertEqual(fan["needs_verify"], True)
        entry_row = fan["entries"][0]
        self.assertEqual(entry_row["status"], "error")
        self.assertEqual(entry_row["needs_verify"], True)
        self.assertIn("results staged at /tmp/lane-b.md", entry_row["provisional_answer"])
        self.assertEqual(
            [event["node"] for event in self.all_events_of(result, "needs_verify")],
            ["fan"],
        )
        self.assertEqual(len(self.host.spawn_calls("fan")), 2)
        self.assertEqual(self.all_events_of(result, "retry"), [])

    @async_test
    async def test_paused_run_status_carries_the_last_error_and_remedy(self) -> None:
        self.host.outcomes["src"] = {"status": "done", "answer": "no json here"}
        self.store_machine(
            {
                "run": {"failure_policy": "escalate", "max_parallel": 4},
                "states": [
                    {
                        "id": "src",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "data", "type": "json"}],
                    },
                    {
                        "id": "dep",
                        "subagent": "worker",
                        "inputs": [{"name": "data", "type": "json", "from": "src.data"}],
                    },
                ],
                "transitions": [{"from": "src", "to": "dep"}],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "paused")
        self.assertEqual(
            status["pause_reason"],
            "no JSON object containing output 'data' in the upstream answer",
        )
        self.assertIn("state 'src' failed", status["last_error"])
        self.assertIn("no JSON object containing output 'data'", status["last_error"])
        self.assertIn(f"rlm.factory.resume('{result['run_id']}')", status["remedy"])
        self.assertEqual(status["needs_verify"], ["src"])

    @async_test
    async def test_machine_required_input_over_an_errored_source_fails_the_dependent_entry(self) -> None:
        self.host.outcomes["src"] = {"status": "error", "error": "src exploded"}
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 4},
                "states": [
                    {"id": "seed", "entry": True, "subagent": "worker"},
                    {
                        "id": "src",
                        "subagent": "worker",
                        "outputs": [{"name": "items", "type": "json"}],
                        "max_entries": 1,
                    },
                    {
                        "id": "dep",
                        "subagent": "worker",
                        "inputs": [{"name": "items", "type": "json", "from": "src.items"}],
                        "max_entries": 1,
                    },
                ],
                "transitions": [
                    {"from": "seed", "to": "src"},
                    {"from": "src", "to": "dep"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        dep = self.state_report(status, "dep")
        self.assertEqual(dep["entries_used"], 1)
        self.assertEqual([entry["status"] for entry in dep["entries"]], ["error"])
        self.assertIn(
            "input 'items' from state 'src' is unavailable (latest settle status 'error')",
            dep["entries"][0]["error"],
        )
        self.assertEqual(self.host.spawn_calls("dep"), [])
        node = await self.executor.activity(
            {"action": "node", "runId": result["run_id"], "specId": "dep"}
        )
        self.assertEqual(node["entry"]["error"], dep["entries"][0]["error"])

    @async_test
    async def test_machine_optional_input_over_a_settled_source_with_no_captured_value_binds_the_null_sentinel(self) -> None:
        self.host.outcomes["src"] = {"status": "done", "answer": ""}
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 4},
                "states": [
                    {"id": "seed", "entry": True, "subagent": "worker"},
                    {
                        "id": "src",
                        "subagent": "worker",
                        "outputs": [{"name": "go", "type": "text"}],
                        "max_entries": 1,
                    },
                    {
                        "id": "opt",
                        "subagent": {"prompt": "Proceed."},
                        "inputs": [{"name": "go", "type": "text", "from": "src.go", "optional": True}],
                        "max_entries": 1,
                    },
                    {
                        "id": "req",
                        "subagent": {"prompt": "Proceed."},
                        "inputs": [{"name": "go", "type": "text", "from": "src.go"}],
                        "max_entries": 1,
                    },
                ],
                "transitions": [
                    {"from": "seed", "to": "src"},
                    {"from": "src", "to": "opt"},
                    {"from": "src", "to": "req"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        src = self.state_report(status, "src")
        self.assertEqual([entry["status"] for entry in src["entries"]], ["error"])
        self.assertIn("captured no value", src["entries"][0]["error"])
        opt = self.state_report(status, "opt")
        self.assertEqual(opt["entries_used"], 1)
        self.assertEqual([entry["status"] for entry in opt["entries"]], ["done"])
        self.assertIn("- go: None", self.host.spawn_calls("opt")[0]["prompt"])
        req = self.state_report(status, "req")
        self.assertEqual(req["entries_used"], 1)
        self.assertEqual([entry["status"] for entry in req["entries"]], ["error"])
        self.assertIn(
            "input 'go' from state 'src' is unavailable (latest settle status 'error')",
            req["entries"][0]["error"],
        )
        self.assertEqual(self.host.spawn_calls("req"), [])

    @async_test
    async def test_machine_optional_input_over_a_failed_json_capture_binds_the_null_sentinel(self) -> None:
        self.host.outcomes["src"] = {"status": "done", "answer": "no json here"}
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 4},
                "states": [
                    {"id": "seed", "entry": True, "subagent": "worker"},
                    {
                        "id": "src",
                        "subagent": "worker",
                        "outputs": [{"name": "data", "type": "json"}],
                        "max_entries": 1,
                    },
                    {
                        "id": "opt",
                        "subagent": {"prompt": "Proceed."},
                        "inputs": [{"name": "data", "type": "json", "from": "src.data", "optional": True}],
                        "max_entries": 1,
                    },
                    {
                        "id": "req",
                        "subagent": {"prompt": "Proceed."},
                        "inputs": [{"name": "data", "type": "json", "from": "src.data"}],
                        "max_entries": 1,
                    },
                ],
                "transitions": [
                    {"from": "seed", "to": "src"},
                    {"from": "src", "to": "opt"},
                    {"from": "src", "to": "req"},
                ],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        src = self.state_report(status, "src")
        self.assertEqual([entry["status"] for entry in src["entries"]], ["error"])
        self.assertIn("no JSON object containing output 'data'", src["entries"][0]["error"])
        self.assertEqual(status["needs_verify"], ["src"])
        self.assertIn("no json here", src["entries"][0]["provisional_answer"])
        opt = self.state_report(status, "opt")
        self.assertEqual(opt["entries_used"], 1)
        self.assertEqual([entry["status"] for entry in opt["entries"]], ["done"])
        self.assertIn("- data: null", self.host.spawn_calls("opt")[0]["prompt"])
        req = self.state_report(status, "req")
        self.assertEqual(req["entries_used"], 1)
        self.assertEqual([entry["status"] for entry in req["entries"]], ["error"])
        self.assertIn(
            "input 'data' from state 'src' is unavailable (latest settle status 'error')",
            req["entries"][0]["error"],
        )
        self.assertEqual(self.host.spawn_calls("req"), [])

    @async_test
    async def test_resident_node_spawns_stays_alive_and_stops(self) -> None:
        self.host.outcomes["watcher"] = {"status": "running"}
        self.store_factory(
            {
                "nodes": [
                    {"id": "t", "subagent": "worker"},
                    {"id": "watcher", "subagent": "worker", "lifecycle": "resident"},
                ],
            }
        )
        result = await self.start()
        self.assertEqual(result["started"], ["t", "watcher"])
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(self.node_status(status, "t")["status"], "done")
        resident = self.node_status(status, "watcher")
        self.assertEqual(resident["status"], "running")
        self.assertEqual(resident["lifecycle"], "resident")
        self.assertIn("finished", self.host.notice_kinds())
        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["cancelled"], ["watcher"])
        self.assertEqual(self.host.deleted_targets(), ["child-2"])
        self.assertEqual((await rlm_module.rlm.factory.status(result["run_id"]))["state"], "stopped")

    @async_test
    async def test_resident_queued_instance_is_admitted_before_completion(self) -> None:
        self.host.outcomes["go"] = {"status": "running"}
        self.host.outcomes["watcher"] = {"status": "running"}
        self.store_machine(
            {
                "run": {"max_parallel": 1},
                "states": [
                    {"id": "go", "entry": True, "subagent": "worker"},
                    {"id": "watcher", "entry": True, "subagent": "worker", "lifecycle": "resident"},
                ],
                "transitions": [],
            }
        )
        result = await self.start()
        self.assertEqual(result["started"], ["go"])
        run = self.executor._runs[result["run_id"]]
        await self.wait_until(lambda: self.host.collects >= 2)
        watcher = run.states["watcher"]
        self.assertEqual(watcher.entries[-1].status, "running")
        self.assertEqual(watcher.entries[-1].instances[-1].status, "pending")
        self.host.outcomes["go"] = {"status": "done", "answer": "go-done"}
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        resident = self.node_status(status, "watcher")
        self.assertEqual(resident["status"], "running")
        self.assertEqual(status["usage"]["spawns"], 2)
        self.assertEqual(len(self.host.spawn_calls("watcher")), 1)
        self.assertIn("finished", self.host.notice_kinds())
        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["cancelled"], ["watcher"])
        self.assertEqual(self.host.deleted_targets(), ["child-2"])

    @async_test
    async def test_resident_saturated_cap_fails_the_run_instead_of_wedging(self) -> None:
        self.host.outcomes["r1"] = {"status": "running"}
        self.host.outcomes["r2"] = {"status": "running"}
        self.store_machine(
            {
                "run": {"max_parallel": 1},
                "states": [
                    {"id": "r1", "entry": True, "subagent": "worker", "lifecycle": "resident"},
                    {"id": "r2", "entry": True, "subagent": "worker", "lifecycle": "resident"},
                ],
                "transitions": [],
            }
        )
        result = await self.start()
        self.assertEqual(result["started"], ["r1"])
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        errors = self.events_of(status, "executor_error")
        self.assertEqual(len(errors), 1)
        self.assertEqual(
            errors[0]["error"],
            "control loop stalled: resident instances hold every max_parallel 1 slot; "
            "queued instances can never be admitted",
        )
        self.assertIn("failed", self.host.notice_kinds())
        self.assertEqual(self.host.spawn_calls("r2"), [])
        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["cancelled"], ["r1", "r2"])
        self.assertEqual(self.host.deleted_targets(), ["child-1"])

    @async_test
    async def test_resident_in_flight_stall_fails_the_run_instead_of_wedging(self) -> None:
        self.host.outcomes["watcher"] = {"status": "running"}
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [
                    {"id": "watcher", "entry": True, "subagent": "worker", "lifecycle": "resident"},
                    {"id": "a", "entry": True, "subagent": "worker", "outputs": [{"name": "o", "type": "text"}]},
                    {"id": "b", "subagent": "worker", "inputs": [{"name": "i", "type": "text", "from": "c.o"}]},
                    {"id": "c", "subagent": "worker", "outputs": [{"name": "o", "type": "text"}]},
                ],
                "transitions": [{"from": "a", "to": "b"}],
            }
        )
        result = await self.start()
        self.assertEqual(result["started"], ["watcher", "a"])
        status = await self.settle(result)
        self.assertEqual(status["state"], "failed")
        self.assertEqual(self.state_report(status, "b")["status"], "pending")
        stall_events = self.events_of(status, "executor_error")
        self.assertEqual(len(stall_events), 1)
        self.assertIn("pending entry of state 'b'", stall_events[0]["error"])
        self.assertIn("never settled", stall_events[0]["error"])
        self.assertIn("failed", self.host.notice_kinds())
        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["cancelled"], ["watcher", "b", "c"])
        self.assertEqual(self.host.deleted_targets(), ["child-1"])

    @async_test
    async def test_resume_bumps_the_loop_generation_no_double_admission(self) -> None:
        self.host.child_outcomes["child-1"] = {"status": "error", "error": "boom"}
        progress_gate = self.host.gate("factory.progress", 1)
        progress_entered = self.host.gate_entered("factory.progress", 1)
        self.store_factory(
            {
                "nodes": [
                    {"id": "a", "subagent": "worker"},
                    {"id": "b", "subagent": "worker", "depends_on": ["a"]},
                ],
            }
        )
        result = await self.start()
        await progress_entered.wait()
        run = self.executor._runs[result["run_id"]]
        self.assertEqual(run.state, "paused")
        old_task = run.task
        self.assertIsNotNone(old_task)
        self.assertFalse(old_task.done())
        self.host.rate_limit_first["a"] = 2
        spawn_gate = self.host.gate("rlm.run", 3)
        resumed = await rlm_module.rlm.factory.resume(result["run_id"])
        self.assertEqual(resumed["state"], "running")
        self.assertEqual(resumed["started"], [])
        self.assertIsNot(run.task, old_task)
        progress_gate.set()
        await old_task
        self.assertTrue(old_task.done())
        spawn_gate.set()
        final = await self.settle(result)
        self.assertEqual(final["state"], "done")
        self.assertEqual(self.node_status(final, "b")["status"], "done")
        self.assertEqual(len(self.host.spawn_calls("a")), 3)
        self.assertEqual(self.all_events_of(result, "executor_error"), [])
        self.assertEqual(
            len([e for e in self.all_events_of(result, "state_entry") if e.get("node") == "b"]), 1
        )

    @async_test
    async def test_long_state_ids_spawn_distinct_sibling_names(self) -> None:
        self.store_machine(
            {
                "run": {"max_parallel": 8},
                "states": [
                    {"id": "collect-findings-pass-one", "entry": True, "subagent": "worker"},
                    {"id": "collect-findings-pass-two", "entry": True, "subagent": "worker"},
                ],
                "transitions": [],
            }
        )
        result = await self.start()
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        names = [call["kwargs"]["name"] for call in self.host.calls_of("rlm.run")]
        self.assertEqual(len(names), 2)
        self.assertNotEqual(names[0], names[1])
        self.assertTrue(all(name.startswith("sw-collect-findings-") for name in names))
        self.assertTrue(all(len(name) <= 64 for name in names))
        self.assertEqual(self.node_status(status, "collect-findings-pass-one")["status"], "done")
        self.assertEqual(self.node_status(status, "collect-findings-pass-two")["status"], "done")



_PYTHON_TOOLS = """
import time

def plan(inputs):
    print("planning")  # prints go to stderr, never into the outputs
    return {"items": ["a", "b"], "mode": "go"}

async def echo(inputs):
    return {"echo": inputs}

def owner(inputs):
    import os
    return {"owner": os.environ.get("PRIME_AGENT_FACTORY_OWNER_SESSION"), "rlm": sorted(k for k in os.environ if k.startswith("RLM_"))}


def boom(inputs):
    raise ValueError("boom")

def wrong_keys(inputs):
    return {"other": 1}

def slow(inputs):
    time.sleep(60)
    return {}
"""


class FactoryPythonStateTest(_ExecutorTestCase):
    def setUp(self) -> None:
        super().setUp()
        workdir = TemporaryDirectory()
        self.addCleanup(workdir.cleanup)
        Path(workdir.name, "factory_py_tools.py").write_text(_PYTHON_TOOLS, encoding="utf-8")
        previous_cwd = os.getcwd()
        os.chdir(workdir.name)
        self.addCleanup(os.chdir, previous_cwd)

    @staticmethod
    def py(callable_name: str) -> dict[str, str]:
        return {"import": "factory_py_tools", "callable": callable_name}

    async def finish(self, result: dict[str, Any]) -> dict[str, Any]:
        await self.executor._runs[result["run_id"]].task
        return await rlm_module.rlm.factory.status(result["run_id"])

    def node_status(self, status: dict[str, Any], node_id: str) -> dict[str, Any]:
        return next(entry for entry in status["nodes"] if entry["id"] == node_id)

    @async_test
    async def test_python_states_route_and_bind_like_agent_states(self) -> None:
        self.host.outcomes["work"] = {"status": "done", "answer": '```json\n{"count": 2}\n```'}
        self.store_machine(
            {
                "states": [
                    {
                        "id": "plan",
                        "entry": True,
                        "python": self.py("plan"),
                        "outputs": [{"name": "items", "type": "json"}, {"name": "mode", "type": "text"}],
                    },
                    state(
                        "work",
                        inputs=[{"name": "items", "type": "json", "from": "plan.items"}],
                        outputs=[{"name": "count", "type": "json"}],
                    ),
                    state("halt"),
                    {
                        "id": "check",
                        "python": self.py("echo"),
                        "inputs": [
                            {"name": "count", "type": "json", "from": "work.count"},
                            {"name": "mode", "type": "text", "from": "plan.mode"},
                        ],
                        "outputs": [{"name": "echo", "type": "json"}],
                    },
                ],
                "transitions": [
                    {"from": "plan", "to": "work", "when": {"output": "mode", "op": "eq", "value": "go"}},
                    {"from": "plan", "to": "halt", "when": {"output": "mode", "op": "eq", "value": "stop"}},
                    {"from": "work", "to": "check"},
                ],
            }
        )
        result = await self.start()
        status = await self.finish(result)

        self.assertEqual(status["state"], "done")
        self.assertEqual(self.host.calls_of("rlm.run"), self.host.spawn_calls("work"))
        self.assertEqual(len(self.host.spawn_calls("work")), 1)
        self.assertIn('["a", "b"]', self.host.spawn_calls("work")[0]["prompt"])
        self.assertEqual(self.node_status(status, "halt")["status"], "pending")
        run = self.executor._runs[result["run_id"]]
        self.assertEqual(run.states["check"].entries[0].outputs, {"echo": {"count": 2, "mode": "go"}})
        plan = self.node_status(status, "plan")
        self.assertIsNone(plan["instances"][0]["child"])
        self.assertEqual(plan["answer_preview"], '{"items":["a","b"],"mode":"go"}')
        graph_states = {row["id"]: row for row in self.executor.graph(result["run_id"])["machine"]["states"]}
        self.assertEqual(graph_states["plan"]["python"], "factory_py_tools.plan")
        self.assertNotIn("subagent", graph_states["plan"])

    @async_test
    async def test_a_python_state_sees_the_owner_session_and_no_rlm_env(self) -> None:
        self.store_machine(
            {
                "states": [
                    {
                        "id": "who",
                        "entry": True,
                        "python": self.py("owner"),
                        "outputs": [{"name": "owner", "type": "json"}, {"name": "rlm", "type": "json"}],
                    }
                ]
            }
        )
        with patch.dict(os.environ, {"RLM_SESSION_ID": "owner-session"}):
            result = await self.start()
            status = await self.finish(result)
        self.assertEqual(status["state"], "done")
        run = self.executor._runs[result["run_id"]]
        self.assertEqual(run.states["who"].entries[0].outputs, {"owner": "owner-session", "rlm": []})

    @async_test
    async def test_emit_python_states_pass_the_contract_check(self) -> None:
        self.host.check_errors[json.dumps({"items": ["a", "b"], "mode": "go"}, sort_keys=True)] = (
            'mode: "go" is not one of fast, slow'
        )
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [
                    {
                        "id": "plan",
                        "entry": True,
                        "python": self.py("plan"),
                        "outputs": [{"name": "items", "type": "json"}, {"name": "mode", "type": "text"}],
                        "emit": {
                            "outputs": [{"name": "items", "type": "list[text]"}, {"name": "mode", "type": "enum(fast, slow)"}],
                            "records": {},
                        },
                    }
                ],
            }
        )
        status = await self.finish(await self.start())
        self.assertEqual(status["state"], "failed")
        self.assertIn('python state output: mode: "go" is not one of fast, slow', self.node_status(status, "plan")["error"])

    @async_test
    async def test_a_stop_during_the_python_output_check_keeps_the_entry_cancelled(self) -> None:
        self.store_machine(
            {
                "states": [
                    {
                        "id": "plan",
                        "entry": True,
                        "python": self.py("plan"),
                        "outputs": [{"name": "items", "type": "json"}, {"name": "mode", "type": "text"}],
                        "emit": {
                            "outputs": [{"name": "items", "type": "list[text]"}, {"name": "mode", "type": "enum(go, stop)"}],
                            "records": {},
                        },
                    },
                    state("build", inputs=[{"name": "items", "type": "json", "from": "plan.items"}]),
                ],
                "transitions": [{"from": "plan", "to": "build"}],
            }
        )
        check_gate = self.host.gate("factory.check", 1)
        result = await self.start()
        await self.host.gate_entered("factory.check", 1).wait()  # the python call exited; its check is in flight
        stopping = asyncio.create_task(rlm_module.rlm.factory.stop(result["run_id"]))
        for _ in range(50):
            await yield_loop_turn()
        check_gate.set()
        await stopping
        status = await self.finish(result)

        self.assertEqual(status["state"], "stopped")
        self.assertEqual(self.node_status(status, "plan")["status"], "cancelled")
        self.assertEqual(self.host.spawn_calls("build"), [])

    @async_test
    async def test_a_node_file_named_like_a_loaded_stdlib_module_runs(self) -> None:
        nodes = Path(os.getcwd(), "nodes")
        nodes.mkdir()
        (nodes / "select.py").write_text("def pick(inputs):\n    return {'picked': 'a'}\n", encoding="utf-8")
        self.store_machine(
            {
                "states": [
                    {
                        "id": "pick",
                        "entry": True,
                        "python": {"import": "select", "callable": "pick", "path": str(nodes)},
                        "outputs": [{"name": "picked", "type": "text"}],
                    }
                ],
            }
        )
        result = await self.start()
        status = await self.finish(result)

        self.assertEqual(status["state"], "done")
        self.assertEqual(self.executor._runs[result["run_id"]].states["pick"].entries[0].outputs, {"picked": "a"})

    @async_test
    async def test_failed_calls_retry_then_apply_the_failure_policy(self) -> None:
        for callable_name, expected in (
            ("boom", "python state exited with code 1: "),
            ("wrong_keys", "python state returned keys ['other'] but declares outputs ['out']"),
        ):
            with self.subTest(callable_name):
                self.store_machine(
                    {
                        "run": {"failure_policy": "continue"},
                        "states": [
                            {
                                "id": "call",
                                "entry": True,
                                "python": self.py(callable_name),
                                "retries": 1,
                                "outputs": [{"name": "out", "type": "json"}],
                            }
                        ],
                    },
                    spec_id=callable_name.replace("_", "-"),
                )
                status = await self.finish(await self.start(callable_name.replace("_", "-")))
                self.assertEqual(status["state"], "failed")
                call = self.node_status(status, "call")
                self.assertEqual(call["attempts"], 2)
                self.assertIn(expected, call["error"])
                if callable_name == "boom":
                    self.assertIn("ValueError: boom", call["error"])

    @async_test
    async def test_a_call_past_its_time_limit_is_killed_without_a_retry(self) -> None:
        self.executor = FactoryExecutor(harness=self.harness)
        factory_module._DEFAULT_EXECUTOR = self.executor
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [{"id": "slow", "entry": True, "python": self.py("slow"), "retries": 2, "budget_ms": 300}],
            }
        )
        result = await self.start()
        process = self.executor._runs[result["run_id"]].states["slow"].entries[0].instances[0].process
        status = await self.finish(result)
        self.assertIsNotNone(process.proc.returncode)
        slow = self.node_status(status, "slow")
        self.assertEqual(slow["attempts"], 1)
        self.assertEqual(slow["error"], "python state time limit 300ms exceeded")

    @async_test
    async def test_stop_kills_a_running_call(self) -> None:
        self.store_machine({"states": [{"id": "slow", "entry": True, "python": self.py("slow")}]})
        result = await self.start()
        instance = self.executor._runs[result["run_id"]].states["slow"].entries[0].instances[0]
        process = instance.process
        stopped = await rlm_module.rlm.factory.stop(result["run_id"])
        self.assertEqual(stopped["state"], "stopped")
        self.assertIsNotNone(process.proc.returncode)
        self.assertEqual(instance.status, "cancelled")

    @async_test
    async def test_a_python_deadline_is_not_delayed_by_a_running_child(self) -> None:
        self.executor = FactoryExecutor(harness=self.harness)
        factory_module._DEFAULT_EXECUTOR = self.executor
        self.store_machine({
            "run": {"failure_policy": "continue"},
            "states": [
                state("work", entry=True),
                {"id": "slow", "entry": True, "python": self.py("slow"), "budget_ms": 300},
            ],
        })
        collecting = asyncio.Event()
        never_settles = asyncio.Event()

        async def collect_running_child(targets, *, timeout_ms):
            collecting.set()
            try:
                await asyncio.wait_for(never_settles.wait(), timeout_ms / 1000)
            except asyncio.TimeoutError:
                return []
            raise AssertionError("the child never settles")

        with patch.object(rlm_module, "collect", collect_running_child):
            result = await self.start()
            process = self.executor._runs[result["run_id"]].states["slow"].entries[0].instances[0].process
            try:
                await asyncio.wait_for(collecting.wait(), 1)
                await asyncio.wait_for(process.proc.wait(), 1)
                self.assertIsNotNone(process.proc.returncode)
            finally:
                await rlm_module.rlm.factory.stop(result["run_id"])

    @async_test
    async def test_executor_failure_stops_its_python_processes(self) -> None:
        self.store_machine({"states": [{"id": "slow", "entry": True, "python": self.py("slow")}]})
        with patch.object(self.executor, "_wait_python", side_effect=RuntimeError("host failed")):
            result = await self.start()
            run = self.executor._runs[result["run_id"]]
            instance = run.states["slow"].entries[0].instances[0]
            process = instance.process
            try:
                await run.task
                self.assertEqual(
                    (run.state, run.states["slow"].entries[0].status, instance.status, process.proc.returncode is not None),
                    ("failed", "cancelled", "cancelled", True),
                )
            finally:
                if process.proc.returncode is None:
                    await process.stop()




class FactoryMachineDirectoryTest(_ExecutorTestCase):

    def setUp(self) -> None:
        super().setUp()
        self.machine_dir = Path(os.environ["PRIME_AGENT_CODING_AGENT_DIR"]) / "machines" / "review"
        (self.machine_dir / "nodes").mkdir(parents=True)
        (self.machine_dir / "machine.toml").write_text("format = 1\n", encoding="utf-8")
        (self.machine_dir / "nodes" / "review_nodes.py").write_text(
            "def plan(inputs):\n    return {'items': [inputs['task'], inputs['max_loc']]}\n",
            encoding="utf-8",
        )
        self.host.compiled["review"] = {
            "name": "review",
            "path": str(self.machine_dir),
            "version": 3,
            "description": "Plan and review",
            "author": None,
            "spec": {
                "run": {},
                "params": {"task": "ship it", "max_loc": 400},
                "states": [
                    {
                        "id": "plan",
                        "entry": True,
                        "python": {
                            "import": "review_nodes",
                            "callable": "plan",
                            "path": str(self.machine_dir / "nodes"),
                        },
                        "outputs": [{"name": "items", "type": "json"}],
                    },
                    {
                        "id": "work",
                        "subagent": {"prompt": "Do {items} for {task}, at most {max_loc} lines."},
                        "inputs": [{"name": "items", "type": "json", "from": "plan.items"}],
                    },
                ],
                "transitions": [{"from": "plan", "to": "work"}],
            },
        }

    @async_test
    async def test_a_machine_directory_runs_with_its_params(self) -> None:
        self.host.outcomes["work"] = {"status": "done", "answer": "done"}
        result = await rlm_module.rlm.factory.run("review", params={"task": "ship it"})
        await self.executor._runs[result["run_id"]].task
        status = await rlm_module.rlm.factory.status(result["run_id"])

        self.assertEqual(status["state"], "done")
        self.assertEqual(result["machine_path"], str(self.machine_dir))
        compile_calls = self.host.calls_of("factory.compile")
        self.assertEqual(compile_calls[0], {"name": "review", "params": {"task": "ship it"}})
        self.assertTrue(
            all(call == {"name": "review", "params": {"task": "ship it"}} for call in compile_calls),
            compile_calls,
        )
        self.assertEqual(
            [call["prompt"] for call in self.host.spawn_calls("work")],
            ['Do ["ship it", 400] for ship it, at most 400 lines.'],
        )

    @async_test
    async def test_params_need_a_machine_directory(self) -> None:
        self.store_machine({"states": [state("a", entry=True)]})
        with self.assertRaisesRegex(ValueError, "params apply to machine directories"):
            await rlm_module.rlm.factory.run("sw", params={"task": "x"})

    @async_test
    async def test_a_run_asks_the_host_validator_before_it_starts(self) -> None:
        spec = {"run": {"max_parallel": 65}, "states": [state("a", entry=True)]}
        self.store_machine(spec)
        self.host.validate_errors = ["run max_parallel must be an integer between 1 and 64"]
        with self.assertRaisesRegex(ValueError, "run max_parallel must be an integer between 1 and 64"):
            await rlm_module.rlm.factory.run("sw")
        self.assertEqual(self.host.calls_of("factory.validate"), [{"spec": spec}])
        self.assertEqual(self.host.calls_of("rlm.run"), [])

    @async_test
    async def test_the_default_max_transitions_is_capped_at_the_host_bound(self) -> None:
        # Two states default to 20 transitions; the host's bound caps it.
        self.store_machine({"states": [state("a", entry=True), state("b")], "transitions": [{"from": "a", "to": "b"}]})
        self.host.max_transitions_bound = 15
        result = await rlm_module.rlm.factory.run("sw")
        self.assertEqual(self.executor._runs[result["run_id"]].max_transitions, 15)


class FactoryEmitTest(_ExecutorTestCase):

    EMIT = {
        "outputs": [{"name": "design", "type": "text"}, {"name": "risk", "type": "enum(low, high)"}],
        "records": {},
    }

    def setUp(self) -> None:
        super().setUp()
        root = TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.host.session_root = Path(root.name)
        self.store_machine(
            {
                "states": [
                    {
                        "id": "design",
                        "entry": True,
                        "subagent": {"prompt": "Design."},
                        "outputs": [{"name": "design", "type": "text"}, {"name": "risk", "type": "json"}],
                        "emit": self.EMIT,
                    },
                    state(
                        "build",
                        inputs=[
                            {"name": "design", "type": "text", "from": "design.design"},
                            {"name": "risk", "type": "json", "from": "design.risk"},
                        ],
                    ),
                ],
                "transitions": [{"from": "design", "to": "build"}],
            }
        )
        self.host.outcomes["design"] = {
            "status": "done",
            "answer": 'Done.\n```json\n{"design": "SCRAPED", "risk": "high"}\n```',
        }
        self.host.outcomes["build"] = {"status": "done", "answer": "built"}

    async def finish(self) -> dict[str, Any]:
        result = await self.start()
        await self.executor._runs[result["run_id"]].task
        return await rlm_module.rlm.factory.status(result["run_id"])

    async def settle(self, run_result: dict[str, Any]) -> dict[str, Any]:
        run_id = run_result["run_id"]
        for _ in range(50_000):
            if self.executor._runs[run_id].state != "running":
                return await rlm_module.rlm.factory.status(run_id)
            await yield_loop_turn()
        self.fail(f"run {run_id} never left the running state")

    def node_status(self, status: dict[str, Any], node_id: str) -> dict[str, Any]:
        return next(entry for entry in status["nodes"] if entry["id"] == node_id)

    def contract_of(self, node_id: str) -> Any:
        return [call["kwargs"].get("factoryContract") for call in self.host.spawn_calls(node_id)]

    @async_test
    async def test_outputs_come_from_emit_and_reach_the_next_state(self) -> None:
        self.host.emitted["design"] = {"design": "the design", "risk": "low"}
        status = await self.finish()

        self.assertEqual(status["state"], "done")
        self.assertEqual(self.contract_of("design"), [{**self.EMIT, "inputs": {}}])
        self.assertEqual(
            [call["prompt"] for call in self.host.spawn_calls("build")],
            ['Do the work carefully.\n\n## Inputs\n- design: the design\n- risk: "low"\n'],
        )
        self.assertEqual(self.host.calls_of("agent_message.send"), [])

    @async_test
    async def test_node_report_caps_large_outputs_without_changing_the_settle(self) -> None:
        large_output = "x" * 300_000
        self.host.emitted["report"] = {"result": large_output}
        self.store_machine(
            {
                "states": [
                    {
                        "id": "report",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "result", "type": "text"}],
                        "emit": {"outputs": [{"name": "result", "type": "text"}], "records": {}},
                    }
                ]
            },
            spec_id="node-report",
        )
        result = await self.start("node-report")
        await self.executor._runs[result["run_id"]].task
        status = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(status["state"], "done")

        run = self.executor._require_run(result["run_id"])
        stored = run.states["report"].entries[-1].outputs
        self.assertEqual(stored, {"result": large_output})
        node = self.executor._node_report(result["run_id"], "report")
        preview = node["entry"]["outputs"]
        self.assertTrue(node["entry"]["outputs_truncated"])
        self.assertEqual(len(preview.encode("utf-8")), NODE_OUTPUTS_CAP)
        self.assertLess(len(json.dumps(node).encode("utf-8")), 262_144)

    @async_test
    async def test_node_activity_caps_aggregate_previews_in_the_final_frame(self) -> None:
        backslashes = "\\" * 65_536
        self.store_machine(
            {
                "states": [
                    {
                        "id": "report",
                        "entry": True,
                        "subagent": {"prompt": backslashes},
                        "outputs": [{"name": "result", "type": "text"}],
                        "emit": {"outputs": [{"name": "result", "type": "text"}], "records": {}},
                    }
                ]
            },
            spec_id="node-frame",
        )
        self.host.emitted["report"] = {"result": backslashes}
        self.host.outcomes["report"] = {"status": "done", "answer": backslashes}
        started = await self.start("node-frame")
        await self.executor._runs[started["run_id"]].task
        entry = self.executor._require_run(started["run_id"]).states["report"].entries[-1]
        self.assertEqual(entry.outputs, {"result": backslashes})
        entry.output_errors = {"risk_score": backslashes}

        sent: list[dict[str, Any]] = []
        with patch("rlm.repl._send", sent.append):
            await factory_module._run_activity(
                {
                    "id": "node-frame",
                    "action": "node",
                    "runId": started["run_id"],
                    "specId": "report",
                }
            )
        self.assertEqual(len(sent), 1)
        frame = sent[0]
        self.assertEqual(frame["event"], "done")
        self.assertEqual(frame["id"], "node-frame")
        self.assertEqual(frame["status"], "ok")
        self.assertIn("result", frame, "the bounded Node result stays available")
        self.assertLessEqual(
            len(json.dumps(frame).encode("utf-8")),
            factory_module.FACTORY_FRAME_CAP,
            "the actual event/id/status/result frame stays under the existing cap",
        )
        self.assertTrue(
            frame["result"]["instance"]["promptTruncated"]
            or frame["result"]["instance"]["answerTruncated"]
            or frame["result"]["entry"]["outputErrorsTruncated"],
            "the aggregate preview reduction is visible",
        )
        self.assertTrue(frame["result"]["entry"]["outputsTruncated"])
        self.assertTrue(frame["result"]["entry"]["outputErrorsTruncated"])
        self.assertEqual(set(frame["result"]["entry"]["outputErrors"]), {"risk_score"})
        self.assertEqual(
            self.executor._require_run(started["run_id"]).states["report"].entries[-1].outputs,
            {"result": backslashes},
            "wire preview reduction never mutates stored outputs",
        )

    @async_test
    async def test_node_wire_preserves_output_error_port_names(self) -> None:
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [
                    {
                        "id": "report",
                        "entry": True,
                        "subagent": {"prompt": "Capture the result."},
                        "outputs": [{"name": "risk_score", "type": "json"}],
                    }
                ],
            },
            spec_id="node-errors",
        )
        self.host.outcomes["report"] = {"status": "done", "answer": "not json"}
        started = await self.start("node-errors")
        await self.executor._runs[started["run_id"]].task

        node = await self.executor.activity(
            {"action": "node", "runId": started["run_id"], "specId": "report"}
        )
        errors = node["entry"]["outputErrors"]
        self.assertEqual(set(errors), {"risk_score"})
        self.assertIn("no JSON object containing output 'risk_score'", errors["risk_score"])

    async def _run_with_a_never_entered_state(self) -> str:
        self.store_machine(
            {
                "states": [
                    {
                        "id": "report",
                        "entry": True,
                        "subagent": {"prompt": "Report."},
                        "outputs": [{"name": "verdict", "type": "json"}],
                    },
                    {"id": "fix", "subagent": {"prompt": "Fix."}},
                ],
                "transitions": [
                    {
                        "from": "report",
                        "to": "fix",
                        "when": {"output": "verdict", "path": "approved", "op": "eq", "value": False},
                    }
                ],
            },
            spec_id="node-unentered",
        )
        self.host.outcomes["report"] = {"status": "done", "answer": '{"verdict": {"approved": true}}'}
        started = await self.start("node-unentered")
        await self.executor._runs[started["run_id"]].task
        self.assertEqual(self.executor._require_run(started["run_id"]).states["fix"].entries, [])
        return started["run_id"]

    @async_test
    async def test_a_never_entered_node_state_reports_no_entry(self) -> None:
        run_id = await self._run_with_a_never_entered_state()

        node = await self.executor.activity({"action": "node", "runId": run_id, "specId": "fix"})
        self.assertIsNone(node["entry"])
        self.assertIsNone(node["instance"])
        self.assertEqual(node["state"]["instances"], [])
        with self.assertRaisesRegex(ValueError, "unknown entry 0"):
            await self.executor.activity(
                {"action": "node", "runId": run_id, "specId": "fix", "entry": 0, "instance": 0}
            )

    @async_test
    async def test_present_malformed_node_selectors_are_rejected_without_defaulting_to_latest(
        self,
    ) -> None:
        run_id = await self._run_with_a_never_entered_state()
        base = {"action": "node", "runId": run_id, "specId": "report"}
        latest = await self.executor.activity(base)
        self.assertEqual(latest["entry"]["index"], 0)
        framed = await self.executor.activity({**base, "entry": None, "instance": None})
        self.assertEqual(framed["entry"], latest["entry"])

        for selectors in (
            {"entry": 0, "instance": None},
            {"entry": True, "instance": 0},
            {"entry": "0", "instance": 0},
            {"entry": -1, "instance": 0},
            {"entry": 0},
        ):
            with self.subTest(selectors=selectors):
                with self.assertRaises(ValueError):
                    await self.executor.activity({**base, **selectors})

    @async_test
    async def test_a_successful_emit_waits_for_background_quiescence_before_dependent_writer(self) -> None:
        self.host.emitted["design"] = {"design": "the design", "risk": "low"}
        self.host.outcomes["design"]["factory_task_busy"] = True
        owner_poll = self.host.gate("rlm.collect", 2)
        started = await self.start()
        run = self.executor._runs[started["run_id"]]

        await asyncio.wait_for(self.host.gate_entered("rlm.collect", 2).wait(), 1)
        status = await rlm_module.rlm.factory.status(started["run_id"])
        self.assertEqual(status["state"], "running")
        self.assertEqual(self.node_status(status, "design")["status"], "done")
        self.assertEqual(self.node_status(status, "build")["instances"][0]["status"], "pending", status)
        self.assertEqual(self.host.spawn_calls("build"), [])
        self.assertEqual(
            self.node_status(status, "design")["instances"][0]["factory_task_activity"],
            "busy",
        )

        self.host.outcomes["design"]["factory_task_busy"] = False
        owner_poll.set()
        await run.task
        final = await rlm_module.rlm.factory.status(started["run_id"])
        self.assertEqual(final["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("build")), 1)

    @async_test
    async def test_a_background_work_hold_tells_the_parent_once_and_ends_with_the_work(self) -> None:
        self.host.emitted["design"] = {"design": "the design", "risk": "low"}
        self.host.outcomes["design"]["factory_task_busy"] = True
        owner_poll = self.host.gate("rlm.collect", 3)
        started = await self.start()
        await self.host.gate_entered("rlm.collect", 3).wait()

        held = [notice for notice in self.host.notices if notice["kind"] == factory_module.TASK_WORK_HELD]
        self.assertEqual(len(held), 1)
        [design] = self.executor._runs[started["run_id"]].states["design"].entries[0].instances
        self.assertIn(design.child_name, held[0]["detail"])
        self.assertEqual(self.host.spawn_calls("build"), [])

        self.host.outcomes["design"]["factory_task_busy"] = False
        owner_poll.set()
        status = await self.settle(started)
        self.assertEqual(status["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("build")), 1)

    @async_test
    async def test_each_settled_childs_background_work_hold_is_announced(self) -> None:
        self.store_machine(
            {
                "states": [state("a", entry=True), state("b", entry=True), state("c")],
                "transitions": [{"from": ["a", "b"], "to": "c"}],
            },
            spec_id="holds",
        )
        self.host.outcomes["a"] = {"status": "done", "answer": "a", "factory_task_busy": True}
        self.host.outcomes["b"] = {"status": "done", "answer": "b", "factory_task_busy": True}
        owner_poll = self.host.gate("rlm.collect", 3)
        started = await self.start("holds")
        await self.host.gate_entered("rlm.collect", 3).wait()
        held = [notice for notice in self.host.notices if notice["kind"] == factory_module.TASK_WORK_HELD]
        self.assertEqual(len(held), 2, held)

        self.host.outcomes["a"]["factory_task_busy"] = False
        self.host.outcomes["b"]["factory_task_busy"] = False
        owner_poll.set()
        status = await self.settle(started)
        self.assertEqual(status["state"], "done")

    @async_test
    async def test_a_repaired_child_that_keeps_background_work_is_announced(self) -> None:
        self.host.emitted["design"] = {"design": "the design"}
        self.host.outcomes["design"] = {"status": "done", "factory_task_busy": False}

        def repair(payload: dict[str, Any]) -> None:
            (self.host.session_root / "child-1" / FACTORY_OUTPUTS_FILE).write_text(
                json.dumps({"design": "the design", "risk": "high"}), encoding="utf-8"
            )
            self.host.outcomes["design"]["factory_task_busy"] = True  # a job outlives the repair

        self.host.on_message = repair
        later_poll = self.host.gate("rlm.collect", 4)
        started = await self.start()
        await self.host.gate_entered("rlm.collect", 4).wait()

        held = [notice for notice in self.host.notices if notice["kind"] == factory_module.TASK_WORK_HELD]
        self.assertEqual(len(held), 1, self.host.notices)
        self.assertEqual(self.host.spawn_calls("build"), [])
        self.host.outcomes["design"]["factory_task_busy"] = False
        later_poll.set()
        status = await self.settle(started)
        self.assertEqual(status["state"], "done")

    @async_test
    async def test_deleting_the_held_child_starts_the_next_state(self) -> None:
        self.host.emitted["design"] = {"design": "the design", "risk": "low"}
        self.host.outcomes["design"]["factory_task_busy"] = True
        owner_poll = self.host.gate("rlm.collect", 2)
        started = await self.start()
        await self.host.gate_entered("rlm.collect", 2).wait()

        await rlm_module.rlm.delete_subagent("child-1")
        owner_poll.set()
        status = await self.settle(started)

        self.assertEqual(status["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("build")), 1)

    @async_test
    async def test_a_stale_owner_poll_cannot_reopen_a_stopped_run(self) -> None:
        # stop() lands while an owner poll's busy result is in flight.
        stale = StaleCollectHost(clock=self.clock, stale_collect=3)
        stale.session_root = self.host.session_root
        stale.outcomes = self.host.outcomes
        self.host = stale
        repatch = patch.object(rlm_module, "host_request", self.host)
        repatch.start()
        self.addCleanup(repatch.stop)
        self.host.emitted["design"] = {"design": "the design", "risk": "low"}
        self.host.outcomes["design"]["factory_task_busy"] = True
        started = await self.start()
        run = self.executor._runs[started["run_id"]]
        await self.host.computed.wait()

        await rlm_module.rlm.factory.stop(started["run_id"])
        self.host.release.set()
        await run.task

        [design] = run.states["design"].entries[0].instances
        self.assertEqual(
            (run.state, design.status, design.factory_task_activity),
            ("stopped", "cancelled", "idle"),
        )

    @async_test
    async def test_valid_emit_with_unverified_activity_is_stored_but_holds_successor(self) -> None:
        self.host.emitted["design"] = {"design": "the design", "risk": "low"}
        self.host.outcomes["design"]["factory_task_busy"] = None
        started = await self.start()
        status = await self.settle(started)

        self.assertEqual(status["state"], "paused")
        self.assertIn("UNVERIFIED", status["pause_reason"])
        design = self.node_status(status, "design")
        self.assertEqual(design["status"], "done")
        run = self.executor._runs[started["run_id"]]
        self.assertEqual(run.states["design"].entries[0].outputs, {"design": "the design", "risk": "low"})
        self.assertEqual(design["instances"][0]["factory_task_activity"], "unverified")
        self.assertEqual(self.node_status(status, "build")["status"], "pending")
        self.assertEqual(self.host.spawn_calls("build"), [])
        self.assertIn("child-1", self.host.children)

    @async_test
    async def test_a_child_owing_an_output_is_steered_once_and_settles(self) -> None:
        self.host.emitted["design"] = {"design": "the design"}

        def repair(payload: dict[str, Any]) -> None:
            child_dir = self.host.session_root / "child-1"
            (child_dir / FACTORY_OUTPUTS_FILE).write_text(
                json.dumps({"design": "the design", "risk": "high"}), encoding="utf-8"
            )

        self.host.on_message = repair
        status = await self.finish()

        self.assertEqual(status["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("design")), 1)
        [message] = self.host.calls_of("agent_message.send")
        self.assertEqual(message["receiver_role"], "child")
        self.assertEqual(message["receiver_name"], self.host.children["child-1"]["name"])
        self.assertIn("await rlm.factory.emit(risk=...)", message["message"])
        kinds = [event["kind"] for event in status["events"]]
        self.assertIn("repair_requested", kinds)
        self.assertIn("repaired", kinds)

    @async_test
    async def test_output_repair_waits_for_background_task_work(self) -> None:
        self.host.emitted["design"] = {"design": "the design"}
        self.host.factory_task_busy_until_collect["design"] = 2
        repair_sent_after_collect = []
        sleeps_before_repair = []

        def repair(payload: dict[str, Any]) -> None:
            repair_sent_after_collect.append(self.host.collects)
            sleeps_before_repair.append(list(self.sleeps.sleeps))
            child_dir = self.host.session_root / "child-1"
            (child_dir / FACTORY_OUTPUTS_FILE).write_text(
                json.dumps({"design": "the design", "risk": "high"}), encoding="utf-8"
            )

        self.host.on_message = repair
        status = await self.finish()

        self.assertEqual(status["state"], "done", status)
        self.assertGreaterEqual(repair_sent_after_collect[0], 3)
        self.assertEqual(len(self.host.spawn_calls("design")), 1)
        # The settled child's collect returned at once, so the wait for its
        # background work is a poll interval, never a tight loop.
        self.assertEqual(sleeps_before_repair[0], [factory_module.REPAIR_POLL_SECONDS] * 2)

    @async_test
    async def test_unknown_task_activity_pauses_unverified_without_replacing_child(self) -> None:
        self.host.emitted["design"] = {"design": "the design"}
        self.host.outcomes["design"] = {"status": "done", "factory_task_busy": False}

        def lose_task_observation(payload: dict[str, Any]) -> None:
            self.host.outcomes["design"]["factory_task_busy"] = None

        self.host.on_message = lose_task_observation
        started = await self.start()
        status = await self.settle(started)

        self.assertEqual(status["state"], "paused")
        self.assertIn("UNVERIFIED", status["pause_reason"])
        design = self.node_status(status, "design")
        self.assertEqual(design["instances"][0]["factory_task_activity"], "unverified")
        self.assertEqual(design["instances"][0]["child"], "child-1")
        self.assertIn("child-1", self.host.children)
        self.assertEqual(len(self.host.spawn_calls("design")), 1)
        self.assertEqual(len(self.host.deleted_targets()), 0)
        self.assertEqual(len(self.host.calls_of("agent_message.send")), 1)
        self.assertIn("factory_task_activity_unverified", [event["kind"] for event in status["events"]])
        notices = self.host.calls_of("factory.progress")
        self.assertEqual([notice["kind"] for notice in notices], ["paused"])
        self.assertIn("UNVERIFIED", notices[0]["detail"])

        stopped = await rlm_module.rlm.factory.stop(started["run_id"])
        self.assertEqual(stopped["state"], "stopped")
        self.assertNotIn("child-1", self.host.children)

    @async_test
    async def test_a_repair_turn_that_runs_long_is_decided_only_when_it_ends(self) -> None:
        self.host.emitted["design"] = {"design": "the design"}
        self.host.outcomes["design"] = {"status": "done", "factory_task_busy": False}

        def repair(payload: dict[str, Any]) -> None:
            self.host.outcomes["design"]["factory_task_busy"] = True  # the repair turn runs

        self.host.on_message = repair
        started = await self.start()
        run = self.executor._runs[started["run_id"]]
        hour_later = self.clock.now + 3600
        await self.wait_until(lambda: self.clock.now >= hour_later or run.state != "running")

        self.assertEqual(run.state, "running", run.last_error)
        self.assertEqual(len(self.host.spawn_calls("design")), 1)
        self.host.outcomes["design"]["factory_task_busy"] = False  # the repair turn ended
        await run.task
        status = await rlm_module.rlm.factory.status(started["run_id"])
        self.assertEqual(status["state"], "paused")
        self.assertIn("missing_output", status["last_error"])
        self.assertEqual(len(self.host.spawn_calls("design")), 1)

    @async_test
    async def test_a_child_still_owing_after_the_repair_fails_without_a_new_child(self) -> None:
        self.host.emitted["design"] = {"design": "the design"}
        started_at = self.clock.now
        status = await self.finish()

        # The repair turn ended (the child reads idle), so the verdict
        # comes at the next read, not after a fixed wait.
        self.assertLess(self.clock.now - started_at, 2 * factory_module.REPAIR_POLL_SECONDS)

        self.assertEqual(status["state"], "paused")
        self.assertEqual(len(self.host.spawn_calls("design")), 1)
        self.assertEqual(len(self.host.calls_of("agent_message.send")), 1)
        self.assertIn(
            "missing_output: the child still owes risk after a repair request", status["last_error"]
        )

    @async_test
    async def test_resume_deletes_the_failed_emit_actor_before_replacement(self) -> None:
        self.host.emitted["design"] = {"design": "the design"}
        first = await self.finish()
        self.assertEqual(first["state"], "paused")
        self.assertIn("child-1", self.host.children)

        await rlm_module.rlm.factory.resume(first["run_id"])
        await self.executor._runs[first["run_id"]].task
        status = await rlm_module.rlm.factory.status(first["run_id"])

        self.assertEqual(status["state"], "paused")
        self.assertEqual(self.host.deleted_targets(), ["child-1"])
        self.assertNotIn("child-1", self.host.children)
        self.assertEqual(len(self.host.spawn_calls("design")), 2)


class FactoryKernelRestartTest(_ExecutorTestCase):

    EMIT = {"outputs": [{"name": "design", "type": "text"}], "records": {}}

    def setUp(self) -> None:
        super().setUp()
        root = TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.host.session_root = Path(root.name)
        self.host.emitted["design"] = {"design": "the design"}
        self.store_machine(
            {
                "run": {"budget_ms": 3_600_000},
                "states": [
                    {
                        "id": "design",
                        "entry": True,
                        "subagent": {"prompt": "Design."},
                        "outputs": [{"name": "design", "type": "text"}],
                        "emit": self.EMIT,
                    },
                    state(
                        "build",
                        inputs=[{"name": "design", "type": "text", "from": "design.design"}],
                    ),
                ],
                "transitions": [{"from": "design", "to": "build"}],
            }
        )
        artifact_temp = TemporaryDirectory()
        self.addCleanup(artifact_temp.cleanup)
        self.runs_dir = Path(artifact_temp.name) / "factory-runs"
        previous = os.environ.get("RLM_SESSION_DIR")
        os.environ["RLM_SESSION_DIR"] = str(artifact_temp.name)

        def restore() -> None:
            if previous is None:
                os.environ.pop("RLM_SESSION_DIR", None)
            else:
                os.environ["RLM_SESSION_DIR"] = previous

        self.addCleanup(restore)

    @async_test
    async def test_resume_saves_the_running_state_before_it_returns(self) -> None:
        self.host.outcomes["a"] = {"status": "error", "error": "boom"}
        self.store_machine({"states": [state("a", entry=True)]}, spec_id="resume")
        result = await self.start("resume")
        run_id = result["run_id"]
        await self.wait_until(lambda: self.executor._runs[run_id].state == "paused")
        snapshot = factory_module._runs_dir() / f"{run_id}.json"
        self.assertEqual(json.loads(snapshot.read_text())["state"], "paused")
        self.host.outcomes["a"] = {"status": "running"}
        await rlm_module.rlm.factory.resume(run_id)
        self.assertEqual(json.loads(snapshot.read_text())["state"], "running")
        self.executor._runs[run_id].task.cancel()

    @async_test
    async def test_a_restart_after_one_join_source_settled_still_fires_the_join(self) -> None:
        # The snapshot never holds a half-applied settle: a restart while
        # the join waits on its other source continues the run.
        self.store_machine(
            {
                "run": {"max_parallel": 4},
                "states": [state("a", entry=True), state("b", entry=True), state("c")],
                "transitions": [{"from": ["a", "b"], "to": "c"}],
            },
            spec_id="join",
        )
        self.host.outcomes["a"] = {"status": "done", "answer": "a"}
        self.host.outcomes["b"] = {"status": "running"}
        first = self.host.gate("rlm.collect", 1)
        second = self.host.gate("rlm.collect", 2)
        result = await self.start("join")
        run_id = result["run_id"]
        await self.host.gate_entered("rlm.collect", 1).wait()
        self.clock.advance(5.0)  # the loop sat in its collect for a while
        first.set()
        await self.host.gate_entered("rlm.collect", 2).wait()
        run = self.executor._runs[run_id]
        self.assertEqual(run.states["a"].entries[0].status, "done")
        run.task.cancel()

        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        factory_module._DEFAULT_EXECUTOR = restarted
        self.host.outcomes["b"] = {"status": "done", "answer": "b"}
        second.set()
        await rlm_module.rlm.factory.status(run_id)
        await restarted._runs[run_id].task
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("c")), 1)

    @async_test
    async def test_a_done_run_with_a_running_resident_stays_stoppable_after_a_restart(self) -> None:
        self.host.outcomes["watcher"] = {"status": "running"}
        self.store_factory(
            {
                "nodes": [
                    {"id": "t", "subagent": "worker"},
                    {"id": "watcher", "subagent": "worker", "lifecycle": "resident"},
                ],
            },
            spec_id="resident",
        )
        result = await self.start("resident")
        run_id = result["run_id"]
        await self.executor._runs[run_id].task
        self.assertEqual(self.executor._runs[run_id].state, "done")

        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        factory_module._DEFAULT_EXECUTOR = restarted
        stopped = await rlm_module.rlm.factory.stop(run_id)
        self.assertEqual(stopped["state"], "stopped")
        self.assertEqual(stopped["cancelled"], ["watcher"])
        self.assertEqual(self.host.deleted_targets(), ["child-2"])
        self.assertFalse((factory_module._runs_dir() / f"{run_id}.json").exists(), "the stopped run retires its files")

    @async_test
    async def test_a_snapshotted_run_rehydrates_and_the_childs_emit_still_routes(self) -> None:
        self.host.advance_per_run = 2.0
        gate = self.host.gate("rlm.collect", 1)
        result = await self.start()
        run_id = result["run_id"]
        await self.host.gate_entered("rlm.collect", 1).wait()
        run = self.executor._runs[run_id]
        [design] = run.states["design"].entries[0].instances
        self.assertEqual(design.status, "running")
        self.assertIsNotNone(design.child_id)
        self.assertTrue((Path(design.session_dir) / FACTORY_OUTPUTS_FILE).exists())

        run.task.cancel()
        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        factory_module._DEFAULT_EXECUTOR = restarted
        gate.set()

        [adopted] = restarted._runs[run_id].states["design"].entries[0].instances
        self.assertEqual(adopted.status, "running")
        self.assertEqual(adopted.child_id, design.child_id)
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "running")
        self.assertIsNotNone(restarted._runs[run_id].task)
        await restarted._runs[run_id].task
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "done")
        self.assertEqual(
            [call["prompt"] for call in self.host.spawn_calls("build")],
            ["Do the work carefully.\n\n## Inputs\n- design: the design\n"],
        )
        self.assertEqual(len(self.host.spawn_calls("design")), 1)

    @async_test
    async def test_an_admission_inside_the_throttle_window_survives_via_its_journal(self) -> None:
        # The frozen clock keeps the spawn's ledger touch inside the
        # persist throttle: the last snapshot predates the admission, and
        # the admissions journal is the only durable record of the child.
        gate = self.host.gate("rlm.collect", 1)
        result = await self.start()
        run_id = result["run_id"]
        await self.host.gate_entered("rlm.collect", 1).wait()
        run = self.executor._runs[run_id]
        run.task.cancel()
        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        factory_module._DEFAULT_EXECUTOR = restarted
        gate.set()

        rehydrated = restarted._runs[run_id]
        self.assertEqual(rehydrated.states["design"].entries_used, 1)
        [adopted] = rehydrated.states["design"].entries[0].instances
        self.assertEqual(adopted.status, "running")
        self.assertEqual(adopted.child_id, "child-1")
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "running")
        await rehydrated.task
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("design")), 1)

    @async_test
    async def test_a_stop_the_restart_interrupted_completes(self) -> None:
        collect_gate = self.host.gate("rlm.collect", 1)
        delete_gate = self.host.gate("rlm.delete_subagent", 1)
        result = await self.start()
        run_id = result["run_id"]
        await self.host.gate_entered("rlm.collect", 1).wait()
        stop_task = asyncio.ensure_future(rlm_module.rlm.factory.stop(run_id))
        run = self.executor._runs[run_id]
        await self.host.gate_entered("rlm.delete_subagent", 1).wait()
        self.assertEqual(run.state, "stopping")
        stop_task.cancel()
        run.task.cancel()
        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        factory_module._DEFAULT_EXECUTOR = restarted
        self.assertEqual(restarted._runs[run_id].state, "stopping")

        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "stopped")
        self.assertIn("child-1", self.host.deleted_targets())
        collect_gate.set()
        delete_gate.set()

        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "stopped")
        self.assertIn("child-1", self.host.deleted_targets())
        collect_gate.set()
        delete_gate.set()

    @async_test
    async def test_a_re_entered_states_second_entry_keeps_its_own_instance(self) -> None:
        self.store_machine(
            {
                "run": {"budget_ms": 3_600_000},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker", "max_entries": 3},
                    {"id": "b", "subagent": "worker", "max_entries": 2},
                ],
                "transitions": [{"from": "a", "to": "b"}, {"from": "b", "to": "a"}],
            },
            spec_id="cycle",
        )
        gate = self.host.gate("rlm.collect", 3)
        result = await self.start("cycle")
        run_id = result["run_id"]
        await self.host.gate_entered("rlm.collect", 3).wait()
        self.executor._runs[run_id].task.cancel()
        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        factory_module._DEFAULT_EXECUTOR = restarted
        gate.set()

        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "running")
        rehydrated = restarted._runs[run_id]
        a_entries = rehydrated.states["a"].entries
        self.assertEqual([entry.instances[0].index for entry in a_entries[:2]], [0, 1])
        self.assertEqual(a_entries[1].instances[0].status, "running")
        self.assertGreaterEqual(rehydrated.states["a"].instance_counter, 2)
        await rehydrated.task
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("a")), 3)
        self.assertEqual(len(self.host.spawn_calls("b")), 2)
        for state_id, count in (("a", 3), ("b", 2)):
            entries = restarted._runs[run_id].states[state_id].entries
            self.assertEqual(len(entries), count)
            for entry in entries:
                self.assertEqual(len(entry.instances), 1)
                self.assertEqual(entry.status, "done")

    @async_test
    async def test_a_foreachs_pending_siblings_survive_the_throttle_window(self) -> None:
        self.store_factory(
            {
                "run": {"max_parallel": 1},
                "nodes": [
                    {
                        "id": "src",
                        "subagent": "worker",
                        "outputs": [{"name": "items", "type": "json"}],
                    },
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "foreach": {"over": "item", "max": 4},
                        "inputs": [{"name": "item", "type": "json", "from": "src.items"}],
                    },
                ],
            },
            spec_id="fan",
        )
        self.host.outcomes["src"] = {"status": "done", "answer": '```json\n{"items": [1, 2, 3, 4]}\n```'}
        gate = self.host.gate("rlm.collect", 2)
        result = await self.start("fan")
        run_id = result["run_id"]
        await self.host.gate_entered("rlm.collect", 2).wait()
        self.executor._runs[run_id].task.cancel()
        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        factory_module._DEFAULT_EXECUTOR = restarted
        gate.set()

        fan = restarted._runs[run_id].states["fan"].entries[0]
        self.assertEqual(len(fan.instances), 4)
        self.assertEqual([instance.status for instance in fan.instances], ["running", "pending", "pending", "pending"])
        status = await rlm_module.rlm.factory.status(run_id)
        await restarted._runs[run_id].task
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("fan")), 4)
        self.assertTrue(all(instance.status == "done" for instance in restarted._runs[run_id].states["fan"].entries[0].instances))

    @async_test
    async def test_a_fired_join_does_not_refire_after_the_restart(self) -> None:
        self.store_machine(
            {
                "run": {"budget_ms": 3_600_000},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {"id": "b", "entry": True, "subagent": "worker"},
                    {"id": "c", "subagent": "worker", "max_entries": 1},
                ],
                "transitions": [{"from": ["a", "b"], "to": "c"}],
            },
            spec_id="joined",
        )
        gate = self.host.gate("rlm.collect", 2)
        result = await self.start("joined")
        await self.host.gate_entered("rlm.collect", 2).wait()
        run_id = result["run_id"]
        self.executor._runs[run_id].task.cancel()
        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        factory_module._DEFAULT_EXECUTOR = restarted
        self.assertTrue(restarted._runs[run_id].join_fired)
        gate.set()

        status = await rlm_module.rlm.factory.status(run_id)
        await restarted._runs[run_id].task
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("c")), 1)
        self.assertEqual(restarted._runs[run_id].states["c"].entries_used, 1)

    @async_test
    async def test_the_status_lane_rehydrates_through_the_default_executor(self) -> None:
        self.store_machine(
            {
                "run": {"budget_ms": 10_000_000_000},
                "states": [
                    {
                        "id": "design",
                        "entry": True,
                        "subagent": {"prompt": "Design."},
                        "outputs": [{"name": "design", "type": "text"}],
                        "emit": self.EMIT,
                    },
                    state(
                        "build",
                        inputs=[{"name": "design", "type": "text", "from": "design.design"}],
                    ),
                ],
                "transitions": [{"from": "design", "to": "build"}],
            },
            spec_id="lane",
        )
        self.host.advance_per_run = 2.0
        gate = self.host.gate("rlm.collect", 1)
        result = await self.start("lane")
        run_id = result["run_id"]
        await self.host.gate_entered("rlm.collect", 1).wait()
        self.executor._runs[run_id].task.cancel()
        factory_module._DEFAULT_EXECUTOR = None
        gate.set()
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "running")
        awaited = factory_module._DEFAULT_EXECUTOR._runs[run_id]
        self.assertIsNotNone(awaited.task)
        await awaited.task
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "done")

    @async_test
    async def test_a_persist_failure_is_one_ledger_row_and_never_a_wedge(self) -> None:
        blocked = TemporaryDirectory()
        self.addCleanup(blocked.cleanup)
        Path(blocked.name, "occupied").write_text("not a directory", encoding="utf-8")
        os.environ["RLM_SESSION_DIR"] = str(Path(blocked.name, "occupied"))
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        await run.task
        status = await rlm_module.rlm.factory.status(result["run_id"])
        self.assertEqual(status["state"], "done")
        failures = [event for event in status["events"] if event["kind"] == "persist_failed"]
        self.assertEqual(len(failures), 2)
        details = " ".join(event["detail"] for event in failures)
        self.assertIn("the run registry snapshot could not be written", details)
        self.assertIn("the run's mutation journal could not be written", details)

    @async_test
    async def test_an_unreadable_snapshot_is_skipped_loudly(self) -> None:
        runs_dir = Path(os.environ["RLM_SESSION_DIR"], factory_module.RUNS_DIR_NAME)
        runs_dir.mkdir(parents=True)
        (runs_dir / "not-json.json").write_text("{not json", encoding="utf-8")
        (runs_dir / "torn-rows.json").write_text(
            json.dumps({"run_id": "torn", "spec_id": "sw", "machine": {}, "pending_evaluations": [[1]]}),
            encoding="utf-8",
        )
        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        self.assertEqual(restarted._runs, {})

    @async_test
    async def test_a_python_call_lost_with_the_kernel_fails_through_its_policy(self) -> None:
        workdir = TemporaryDirectory()
        self.addCleanup(workdir.cleanup)
        Path(workdir.name, "restart_tools.py").write_text(
            "import time\n\ndef slow(inputs):\n    time.sleep(60)\n    return {}\n",
            encoding="utf-8",
        )
        previous_cwd = os.getcwd()
        os.chdir(workdir.name)
        self.addCleanup(os.chdir, previous_cwd)
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [
                    {"id": "call", "entry": True, "python": {"import": "restart_tools", "callable": "slow"}}
                ],
            },
            spec_id="pycall",
        )
        result = await self.start("pycall")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        while run.states["call"].entries[0].instances[0].process is None:
            await asyncio.sleep(0)
        process = run.states["call"].entries[0].instances[0].process
        self.addCleanup(process._kill)
        self.executor._persist_run(run)
        run.task.cancel()
        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        factory_module._DEFAULT_EXECUTOR = restarted
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "running")
        [instance] = restarted._runs[run_id].states["call"].entries[0].instances
        self.assertEqual(instance.status, "error")
        self.assertIn(factory_module.RUN_LOST_PYTHON_CALL, instance.error)
        await restarted._runs[run_id].task
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(status["state"], "failed")

    @async_test
    async def test_the_snapshot_codec_round_trips_the_run_verbatim(self) -> None:
        self.store_machine(
            {
                "run": {"budget_ms": 3_600_000},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {"id": "b", "entry": True, "subagent": "worker"},
                    {"id": "c", "subagent": "worker", "max_entries": 1},
                ],
                "transitions": [{"from": ["a", "b"], "to": "c"}],
            },
            spec_id="codec",
        )
        result = await self.start("codec")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        await run.task
        loaded = factory_module._run_from_json(json.loads(json.dumps(factory_module._run_json(run))))
        self.assertEqual(loaded.run_id, run.run_id)
        self.assertEqual(loaded.join_fired, run.join_fired)
        self.assertEqual(list(loaded.join_fired), [(0, "c")])
        self.assertEqual(loaded.transitions_fired, run.transitions_fired)
        self.assertEqual(loaded.order, run.order)
        self.assertEqual(loaded.states["c"].entries_used, run.states["c"].entries_used)
        self.assertEqual(loaded.machine, run.machine)

    @async_test
    async def test_the_peek_lane_reads_a_rehydrated_run_without_arming_it(self) -> None:
        self.host.advance_per_run = 2.0
        gate = self.host.gate("rlm.collect", 1)
        result = await self.start()
        run_id = result["run_id"]
        await self.host.gate_entered("rlm.collect", 1).wait()
        healthy = await self.executor.activity({"action": "peek"})
        self.assertIsNone(
            healthy["runs"][0].get("armed"),
            "an executing run carries no not-armed marker",
        )
        run = self.executor._runs[run_id]
        run.task.cancel()

        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        factory_module._DEFAULT_EXECUTOR = restarted
        gate.set()
        self.assertIn(run_id, restarted._rehydrated, "the run awaits its re-arm")

        peeked = await restarted.activity({"action": "peek"})
        self.assertEqual(
            [row["runId"] for row in peeked["runs"]], [run_id], "the wire row lists"
        )
        self.assertEqual(peeked["runs"][0]["state"], "running")
        self.assertEqual(peeked["runs"][0]["specId"], "sw")
        self.assertFalse(
            peeked["runs"][0]["armed"],
            "a run still queued for its re-arm is marked not armed: the "
            "overview paints the saved marker, never a live ticking age "
            "for a run no loop drives",
        )
        self.assertIn(
            run_id,
            restarted._rehydrated,
            "the peek read never drains the re-arm queue",
        )
        self.assertIsNone(
            restarted._runs[run_id].task,
            "the peek read never starts the re-armed control loop",
        )
        # Inspecting a machine's template (the machines page's drill-in)
        # never re-arms either.
        self.host.described["sweep"] = {
            "name": "sweep",
            "description": "Sweep a branch.",
            "version": 1,
            "spec": {"states": [{"id": "plan", "entry": True, "subagent": {"prompt": "Plan."}}]},
        }
        await restarted.activity({"action": "library", "specId": "sweep"})
        self.assertIn(run_id, restarted._rehydrated, "the library read never drains the re-arm queue")
        # The peek created the executor; the next executed command still
        # releases the boot arm.
        factory_module._BOOT_ARM_TASK = None
        try:
            self.assertTrue(factory_module.boot_arm_persisted_runs(), "a peek disabled the boot arm")
            await factory_module._BOOT_ARM_TASK
            self.assertNotIn(run_id, restarted._rehydrated)
            self.assertIsNotNone(restarted._runs[run_id].task)
            restarted._runs[run_id].task.cancel()
        finally:
            factory_module._BOOT_ARM_TASK = None


class FactoryEmitRetryTest(_ExecutorTestCase):
    """Typed emit outputs a child left out: the failure is the producing
    entry's, retried per instance, and resume re-admits every omitted one."""

    def setUp(self) -> None:
        super().setUp()
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.host.session_root = Path(temp.name)

    def emitted(self, child_id: str, outputs: dict[str, Any]) -> None:
        child_dir = self.host.session_root / child_id
        child_dir.mkdir(parents=True, exist_ok=True)
        (child_dir / factory_module.FACTORY_OUTPUTS_FILE).write_text(json.dumps(outputs), encoding="utf-8")

    def machine(self) -> dict[str, Any]:
        return {
            "params": {"task": "ship it"},
            "states": [
                state(
                    "plan",
                    entry=True,
                    subagent={"prompt": "Plan {task}."},
                    outputs=[{"name": "plan", "type": "json"}],
                    emit={"outputs": [{"name": "plan", "type": "plan"}], "records": {"plan": [["steps", "int"]]}},
                    retries=0,
                ),
                state(
                    "build",
                    subagent={"prompt": "Build {plan}."},
                    inputs=[{"name": "plan", "type": "json", "from": "plan.plan"}],
                    outputs=[{"name": "report", "type": "text"}],
                    emit={"outputs": [{"name": "report", "type": "text"}], "records": {}},
                    retries=0,
                ),
            ],
            "transitions": [{"from": "plan", "to": "build"}],
        }

    async def run_to_end(self) -> dict[str, Any]:
        result = await self.start()
        await self.executor._runs[result["run_id"]].task
        return await rlm_module.rlm.factory.status(result["run_id"])

    async def settle(self, run_result: dict[str, Any]) -> dict[str, Any]:
        """Yield to the control loop until the run leaves the running state."""
        run_id = run_result["run_id"]
        for _ in range(50_000):
            run = self.executor._runs[run_id]
            if run.state != "running":
                return await rlm_module.rlm.factory.status(run_id)
            await yield_loop_turn()
        self.fail(f"run {run_id} never left the running state")

    @async_test
    async def test_an_optional_output_may_be_left_out(self) -> None:
        machine = self.machine()
        machine["states"][0]["outputs"].append({"name": "note", "type": "text"})
        machine["states"][0]["emit"]["outputs"].append({"name": "note", "type": "text?"})
        self.emitted("child-1", {"plan": {"steps": 2}})
        self.emitted("child-2", {"report": "built"})
        self.store_machine(machine)
        status = await self.run_to_end()

        self.assertEqual(status["state"], "done")

    @async_test
    async def test_resume_readmits_every_foreach_instance_that_omitted_its_port(self) -> None:
        # Cursor finding: with retries=0, the first omitted instance failed
        # the entry and the other omitted instances stayed done, so resume
        # re-admitted only the first and the entry failed again on the rest.
        self.emitted("child-1", {"items": ["a", "b"]})
        self.emitted("child-4", {"report": "a"})  # fan i0 resume emit
        self.emitted("child-5", {"report": "b"})  # fan i1 resume emit
        self.store_machine(
            {
                "params": {"task": "ship it"},
                "states": [
                    state(
                        "plan",
                        entry=True,
                        subagent={"prompt": "Plan {task}."},
                        outputs=[{"name": "items", "type": "json"}],
                        emit={"outputs": [{"name": "items", "type": "json"}], "records": {}},
                    ),
                    state(
                        "fan",
                        subagent={"prompt": "Do {items}."},
                        inputs=[{"name": "items", "type": "json", "from": "plan.items"}],
                        outputs=[{"name": "report", "type": "text"}],
                        emit={"outputs": [{"name": "report", "type": "text"}], "records": {}},
                        foreach={"over": "items", "max": 2},
                        retries=0,
                    ),
                ],
                "transitions": [{"from": "plan", "to": "fan"}],
            }
        )
        result = await self.start()
        paused = await self.settle(result)

        self.assertEqual(paused["state"], "paused")
        fan = next(node for node in paused["nodes"] if node["id"] == "fan")
        self.assertEqual([instance["status"] for instance in fan["instances"]], ["error", "error"])
        resumed = await rlm_module.rlm.factory.resume(result["run_id"])
        self.assertEqual(resumed["state"], "running")
        final = await self.settle(result)

        self.assertEqual(final["state"], "done")
        names = [call["kwargs"]["name"] for call in self.host.spawn_calls("fan")]
        self.assertEqual(len(names), 4)
        self.assertEqual(sum("-i0-a2" in name for name in names), 1)
        self.assertEqual(sum("-i1-a2" in name for name in names), 1)

    @async_test
    async def test_a_python_state_output_goes_through_the_contract_check(self) -> None:
        nodes = Path(self.host.session_root) / "nodes"
        nodes.mkdir()
        (nodes / "plan_nodes.py").write_text("def plan(inputs):\n    return {'plan': {'steps': 'two'}}\n", encoding="utf-8")
        machine = self.machine()
        machine["states"][0] = {
            **machine["states"][0],
            "python": {"import": "plan_nodes", "callable": "plan", "path": str(nodes)},
        }
        del machine["states"][0]["subagent"]
        self.host.check_errors[json.dumps({"plan": {"steps": "two"}}, sort_keys=True)] = (
            "plan.steps: expected int, got text \"two\""
        )
        self.store_machine(machine)
        status = await self.run_to_end()

        plan = next(entry for entry in status["nodes"] if entry["id"] == "plan")
        self.assertEqual(plan["error"], 'python state output: plan.steps: expected int, got text "two"')

    @async_test
    async def test_a_stop_during_the_python_output_check_keeps_the_entry_cancelled(self) -> None:
        nodes = Path(self.host.session_root) / "nodes"
        nodes.mkdir()
        (nodes / "plan_nodes.py").write_text("def plan(inputs):\n    return {'plan': {'steps': 2}}\n", encoding="utf-8")
        machine = self.machine()
        machine["states"][0] = {
            **machine["states"][0],
            "python": {"import": "plan_nodes", "callable": "plan", "path": str(nodes)},
        }
        del machine["states"][0]["subagent"]
        check_gate = self.host.gate("factory.check", 1)
        self.store_machine(machine)
        result = await self.start()
        await self.host.gate_entered("factory.check", 1).wait()  # the python call exited; its check is in flight
        await rlm_module.rlm.factory.stop(result["run_id"])
        # The stop pass itself claims the call whose check is in flight.
        instance = self.executor._runs[result["run_id"]].states["plan"].entries[0].instances[0]
        self.assertEqual(instance.status, "cancelled")
        check_gate.set()
        await self.executor._runs[result["run_id"]].task
        status = await rlm_module.rlm.factory.status(result["run_id"])

        plan = next(entry for entry in status["nodes"] if entry["id"] == "plan")
        self.assertEqual(status["state"], "stopped")
        self.assertEqual(plan["status"], "cancelled")
        self.assertEqual(plan["instances"][0]["status"], "cancelled")
        cancelled = [e for e in self.executor._runs[result["run_id"]].events if e["kind"] == "cancelled"]
        self.assertEqual([(e["node"], e["instance"]) for e in cancelled], [("plan", 0)])
        self.assertEqual(self.host.spawn_calls("build"), [])


class FactoryEmitApiTest(unittest.TestCase):

    @async_test
    async def test_emit_sends_paths_as_strings_and_names_wrong_fields(self) -> None:
        sent: list[tuple[str, dict[str, Any]]] = []

        async def host(request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
            sent.append((request_type, payload or {}))
            if (payload or {}).get("outputs", {}).get("risk") == "medium":
                raise RuntimeError("risk: \"medium\" is not one of low, high")
            return {"accepted": ["design", "risk"], "missing": []}

        with patch.object(rlm_module, "host_request", host):
            reply = await rlm_module.rlm.factory.emit(design=Path("DESIGN.md"), risk="low")
            with self.assertRaisesRegex(FactoryEmitError, 'risk: "medium" is not one of low, high'):
                await rlm_module.rlm.factory.emit(risk="medium")
        self.assertEqual(reply, {"accepted": ["design", "risk"], "missing": []})
        self.assertEqual(
            sent[0], ("factory.emit", {"outputs": {"design": "DESIGN.md", "risk": "low"}, "cwd": os.getcwd()})
        )

    @async_test
    async def test_outside_a_factory_child_the_error_says_so(self) -> None:
        async def host(request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
            raise RuntimeError(f'host request type "{request_type}" is not available in this session')

        with patch.object(rlm_module, "host_request", host):
            for call in (rlm_module.rlm.factory.emit(x=1), rlm_module.rlm.factory.inputs()):
                with self.assertRaisesRegex(FactoryEmitError, "work only in a child spawned by a machine"):
                    await call

    @async_test
    async def test_emit_sends_the_kernel_current_directory(self) -> None:
        sent: list[dict[str, Any]] = []

        async def record(request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
            sent.append(payload or {})
            return {"accepted": ["design"], "missing": []}

        previous = os.getcwd()
        with TemporaryDirectory() as moved, patch.object(rlm_module, "host_request", record):
            os.chdir(moved)
            try:
                await rlm_module.rlm.factory.emit(design=Path("PLAN.md"))
            finally:
                os.chdir(previous)
            self.assertEqual(sent, [{"outputs": {"design": "PLAN.md"}, "cwd": os.path.realpath(moved)}])

    @async_test
    async def test_emit_accepts_an_output_named_self(self) -> None:
        sent: list[dict[str, Any]] = []

        async def record(request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
            sent.append(payload or {})
            return {"accepted": ["self"], "missing": []}

        with patch.object(rlm_module, "host_request", record):
            await rlm_module.rlm.factory.emit(self="ok")
        self.assertEqual(sent[0]["outputs"], {"self": "ok"})


class FactoryLibraryDrillInTest(_ExecutorTestCase):
    """The machines page's drill-in: ``library`` with a machine name answers
    the Rust loader's template in a stored spec's graph shape."""

    @async_test
    async def test_library_answers_one_machines_graph_from_the_rust_loader(self) -> None:
        self.host.described["sweep"] = {
            "name": "sweep",
            "description": "Sweep a branch.",
            "version": 2,
            "author": None,
            "params": [{"name": "task", "type": "text"}],
            "files": [{"path": "MACHINE.md \u00b7 plan", "text": "Plan {task}."}],
            "state_files": [{"state": "plan", "paths": ["MACHINE.md \u00b7 plan"]}],
            "spec": {"states": [{"id": "plan", "entry": True, "subagent": {"prompt": "Plan {task}."}}]},
        }
        graph = await self.executor.activity({"action": "library", "specId": "sweep"})
        self.assertIn(("factory.describe", {"name": "sweep"}), self.host.calls)
        self.assertIsNone(graph["runId"])
        self.assertEqual(graph["specId"], "sweep")
        self.assertEqual([state["id"] for state in graph["machine"]["states"]], ["plan"])
        self.assertEqual(graph["version"], "2")
        self.assertEqual(graph["author"], "")
        self.assertEqual(graph["params"], [{"name": "task", "type": "text"}])
        self.assertEqual(graph["stateFiles"], [{"state": "plan", "paths": ["MACHINE.md \u00b7 plan"]}])
        self.assertEqual(len(graph["files"]), 1)

    @async_test
    async def test_library_keeps_json_param_defaults_verbatim(self) -> None:
        self.host.described["sweep"] = {
            "name": "sweep",
            "description": "Sweep a branch.",
            "version": 1,
            "params": [{"name": "weights", "type": "json", "default": {"risk_score": 1}}],
            "spec": {"states": [{"id": "plan", "entry": True, "subagent": {"prompt": "Plan."}}]},
        }
        graph = await self.executor.activity({"action": "library", "specId": "sweep"})
        self.assertEqual(graph["params"][0]["default"], {"risk_score": 1})

    @async_test
    async def test_library_needs_a_machine_name(self) -> None:
        with self.assertRaises(ValueError):
            await self.executor.activity({"action": "library"})


class FactoryGraphWatchTest(_ExecutorTestCase):

    def setUp(self) -> None:
        super().setUp()
        self.harness.create_subagent("Researcher", "Collect the findings.", id="researcher")
        self.harness.create_factory("Factory", "Factory content", id="sw", machine=valid_machine())


    async def settle(self, run_result: dict[str, Any], *, max_polls: int = 50_000) -> dict[str, Any]:
        run_id = run_result["run_id"]
        for _ in range(max_polls):
            run = self.executor._runs[run_id]
            if run.state != "running":
                return await rlm_module.rlm.factory.status(run_id)
            await yield_loop_turn()
        self.fail(f"run {run_id} never left the running state")


    @async_test
    async def test_graph_fuses_structure_and_live_state(self) -> None:
        result = await self.start()
        run_id = result["run_id"]
        self.clock.advance(12.0)
        graph = await rlm_module.rlm.factory.graph(run_id)
        self.assertEqual(graph["run_id"], run_id)
        self.assertEqual(graph["spec_id"], "sw")
        self.assertEqual(graph["state"], "running")
        self.assertEqual(graph["elapsed_ms"], 12_000)
        self.assertEqual(graph["budget"], {"limit_ms": 600_000, "consumed_ms": 12_000})
        machine = graph["machine"]
        self.assertEqual(machine["order"], ["collect", "reviewing", "fixing"])
        collect = next(s for s in machine["states"] if s["id"] == "collect")
        self.assertTrue(collect["entry"])
        self.assertEqual(collect["lifecycle"], "task")
        self.assertEqual(machine["run"]["max_parallel"], 4)
        self.assertEqual(machine["run"]["failure_policy"], "continue")
        self.assertEqual(machine["run"]["budget_ms"], 600_000)
        self.assertEqual(machine["run"]["max_transitions"], 40)
        self.assertEqual(machine["run"]["max_children"], RUN_MAX_CHILDREN_DEFAULT)
        guarded = next(
            t for t in machine["transitions"] if t["to"] == "fixing"
        )
        self.assertEqual(guarded["from"], "reviewing")
        self.assertEqual(guarded["when"]["output"], "verdict")
        self.assertEqual([n["id"] for n in graph["nodes"]], ["collect", "reviewing", "fixing"])
        self.assertIn("collect", graph["active_nodes"])
        self.assertEqual(graph["usage"]["spawns"], len(result["started"]))
        self.assertTrue(graph["events"], "the ledger tail rides the snapshot")

    @async_test
    async def test_graph_machine_carries_the_declared_run_limits(self) -> None:
        self.store_machine(
            {
                "run": {"max_children": 2},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                ],
                "transitions": [{"from": "a", "to": "b"}],
            },
            spec_id="limits",
        )
        result = await self.start("limits")
        graph = await rlm_module.rlm.factory.graph(result["run_id"])
        self.assertEqual(graph["machine"]["run"]["max_children"], 2)
        self.assertEqual(
            graph["machine"]["run"]["max_parallel"], RUN_MAX_PARALLEL_DEFAULT
        )

    @async_test
    async def test_graph_nodes_carry_per_stage_agent_counts(self) -> None:
        self.host.outcomes["collect"] = {"status": "running"}
        result = await self.start()
        run_id = result["run_id"]
        graph = await rlm_module.rlm.factory.graph(run_id)
        nodes = {node["id"]: node for node in graph["nodes"]}
        self.assertEqual(nodes["collect"]["running"], 1, "the admitted instance is in flight")
        self.assertEqual(nodes["collect"]["queued"], 0)
        self.assertEqual(nodes["reviewing"]["running"], 0)
        self.assertEqual(
            nodes["reviewing"]["queued"], 0, "the state waits on its input; nothing is prepared"
        )
        listed = await factory_module.default_factory_executor().activity({"action": "graph"})
        wire_nodes = {node["id"]: node for node in listed["runs"][0]["nodes"]}
        self.assertEqual(wire_nodes["collect"]["running"], 1, "the count rides the wire")
        self.assertEqual(wire_nodes["collect"]["queued"], 0)
        self.harness.create_factory(
            "Saturated",
            "Two entry states under a one-slot cap.",
            id="sat",
            machine={
                "run": {"max_parallel": 1},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {"id": "b", "entry": True, "subagent": "worker"},
                ],
            },
        )
        self.host.outcomes["a"] = {"status": "running"}
        self.host.outcomes["b"] = {"status": "running"}
        sat = await rlm_module.rlm.factory.run("sat")
        sat_id = sat["run_id"]
        graph = await rlm_module.rlm.factory.graph(sat_id)
        nodes = {node["id"]: node for node in graph["nodes"]}
        self.assertEqual(nodes["a"]["running"], 1, "the single slot runs a's instance")
        self.assertEqual(nodes["a"]["queued"], 0)
        self.assertEqual(nodes["b"]["running"], 0)
        self.assertEqual(nodes["b"]["queued"], 1, "b's prepared instance waits for the slot")
        await rlm_module.rlm.factory.stop(sat_id)
        graph = await rlm_module.rlm.factory.graph(sat_id)
        nodes = {node["id"]: node for node in graph["nodes"]}
        for node in nodes.values():
            self.assertEqual(node["running"], 0, "a stopped run has no agent at any stage")
            self.assertEqual(node["queued"], 0)

    @async_test
    async def test_graph_transition_from_lists_are_snapshot_owned(self) -> None:
        self.harness.create_factory(
            "Join",
            "Join content",
            id="join",
            machine={
                "run": {"failure_policy": "continue"},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {"id": "b", "entry": True, "subagent": "worker"},
                    {"id": "c", "subagent": "worker"},
                ],
                "transitions": [{"from": ["a", "b"], "to": "c"}],
            },
        )
        result = await self.start("join")
        run_id = result["run_id"]
        graph = await rlm_module.rlm.factory.graph(run_id)
        join = next(t for t in graph["machine"]["transitions"] if t["to"] == "c")
        self.assertEqual(join["from"], ["a", "b"])
        join["from"].append("ghost")
        self.assertEqual(
            self.executor._runs[run_id].machine["transitions"][0]["from"], ["a", "b"]
        )
        graph_again = await rlm_module.rlm.factory.graph(run_id)
        join_again = next(
            t for t in graph_again["machine"]["transitions"] if t["to"] == "c"
        )
        self.assertEqual(join_again["from"], ["a", "b"])

    @async_test
    async def test_graph_is_status_data_plus_the_static_graph(self) -> None:
        result = await self.start()
        run_id = result["run_id"]
        status = await self.settle(result)
        graph = await rlm_module.rlm.factory.graph(run_id)
        self.assertEqual(graph["nodes"], status["nodes"])
        self.assertEqual(graph["usage"], status["usage"])
        self.assertEqual(graph["state"], status["state"])
        self.executor._runs[run_id].events[0]["stage"] = "recorded"
        graph_again = await rlm_module.rlm.factory.graph(run_id)
        self.assertEqual(graph_again["events"][0]["stage"], "recorded")
        marked = await rlm_module.rlm.factory.status(run_id)
        self.assertEqual(marked["events"][0]["stage"], "delivered")

    @async_test
    async def test_graph_lists_every_live_run_and_marks_active_nodes(self) -> None:
        first = await self.start()
        await self.settle(first)
        second = await self.start()
        listing = await rlm_module.rlm.factory.graph()
        self.assertEqual([run["run_id"] for run in listing["runs"]], [first["run_id"], second["run_id"]])
        self.assertEqual(listing["runs"][0]["active_nodes"], [])
        self.assertIn("collect", listing["runs"][1]["active_nodes"])

    @async_test
    async def test_graph_keeps_a_failed_foreach_entrys_stage_active_while_siblings_run(self) -> None:
        self.host.outcomes["src"] = {"status": "done", "answer": '{"items": ["a", "b", "c", "d", "e"]}'}
        self.store_machine(
            {
                "run": {"failure_policy": "continue", "max_parallel": 2},
                "states": [
                    {
                        "id": "src",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "items", "type": "json"}],
                    },
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "inputs": [{"name": "items", "type": "json", "from": "src.items"}],
                        "foreach": {"over": "items", "max": 5},
                    },
                ],
                "transitions": [{"from": "src", "to": "fan"}],
            },
            spec_id="fan",
        )
        result = await self.start("fan")
        run = self.executor._runs[result["run_id"]]
        self.host.child_outcomes["child-2"] = {"status": "error", "error": "boom"}
        self.host.child_outcomes["child-3"] = {"status": "running"}
        for _ in range(50_000):
            if any(entry.status == "error" for entry in run.states["fan"].entries):
                break
            await yield_loop_turn()
        else:
            self.fail("the fan entry never failed")
        graph = await rlm_module.rlm.factory.graph(result["run_id"])
        fan = next(node for node in graph["nodes"] if node["id"] == "fan")
        self.assertEqual([entry["status"] for entry in fan["entries"]], ["error"])
        self.assertEqual(fan["running"], 1, "the sibling instance is still in flight")
        self.assertEqual(fan["queued"], 0)
        self.assertEqual(graph["state"], "running")
        self.assertEqual(graph["usage"]["running"], 1)
        self.assertIn("fan", graph["active_nodes"])

    @async_test
    async def test_graph_of_a_stored_spec_returns_the_static_structure(self) -> None:
        graph = await rlm_module.rlm.factory.graph("sw")
        self.assertIsNone(graph["run_id"])
        self.assertEqual(graph["spec_id"], "sw")
        self.assertIsNone(graph["state"])
        self.assertEqual(graph["machine"]["order"], ["collect", "reviewing", "fixing"])
        self.assertEqual(graph["nodes"], [])
        self.assertEqual(graph["active_nodes"], [])
        self.assertEqual(graph["budget"], {"limit_ms": 600_000, "consumed_ms": 0})
        # a dag spec compiles to machine form for the graph too
        self.harness.create_factory("Dag factory", "content", id="dag", dag=valid_dag())
        dag_graph = await rlm_module.rlm.factory.graph("dag")
        self.assertEqual(dag_graph["machine"]["order"], ["collect", "fan-out", "review"])
        # unknown refs fail loudly
        with self.assertRaisesRegex(ValueError, "unknown factory run or spec 'missing'"):
            await rlm_module.rlm.factory.graph("missing")

    @async_test
    async def test_compact_snapshot_sheds_answers_and_carries_the_short_tail(self) -> None:
        result = await self.start()
        run_id = result["run_id"]
        await self.settle(result)
        run = self.executor._runs[run_id]
        self.assertGreaterEqual(len(run.events), 3)
        full = self.executor.graph(run_id)
        compact = self.executor.graph(run_id, compact=True)
        self.assertLessEqual(len(compact["events"]), factory_module.GRAPH_EVENTS_TAIL)
        self.assertNotIn("answer_captured", [e["kind"] for e in compact["events"]])
        self.assertIn(
            "answer_captured", [e["kind"] for e in full["events"]]
        )
        self.assertFalse(
            any("answer_preview" in node for node in compact["nodes"])
        )
        self.assertTrue(
            any("answer_preview" in node for node in full["nodes"])
        )

    @async_test
    async def test_last_fired_marks_the_recently_fired_edges(self) -> None:
        result = await self.start()
        run_id = result["run_id"]
        await self.settle(result)
        graph = await rlm_module.rlm.factory.graph(run_id)
        fired = {(tuple(e["from"]) if isinstance(e["from"], list) else e["from"], e["to"]) for e in graph["last_fired"]}
        self.assertIn(("collect", "reviewing"), fired)
        self.assertLessEqual(len(graph["last_fired"]), factory_module.LAST_FIRED_WINDOW)


    @async_test
    async def test_watch_returns_the_snapshot_when_nothing_changes(self) -> None:
        result = await self.start()
        run_id = result["run_id"]
        await self.settle(result)
        watched = await rlm_module.rlm.factory.watch(run_id, 0)
        self.assertFalse(watched["changed"])
        self.assertEqual(watched["run_id"], run_id)
        self.assertIn("machine", watched)
        self.assertIn("nodes", watched)
        graph = await rlm_module.rlm.factory.graph(run_id)
        del watched["changed"]
        self.assertEqual(watched, graph)


    @async_test
    async def test_watch_blocks_until_the_run_changes(self) -> None:
        self.executor._sleep_fn = turn_sleep
        result = await self.start_held_run()
        run_id = result["run_id"]
        async def stopper() -> None:
            for _ in range(5):
                await yield_loop_turn()
            await rlm_module.rlm.factory.stop(run_id)

        stop_task = asyncio.ensure_future(stopper())
        watched = await rlm_module.rlm.factory.watch(run_id, 30.0)
        await stop_task
        self.assertTrue(watched["changed"])
        self.assertEqual(watched["state"], "stopped")

    @async_test
    async def test_watch_times_out_without_a_change(self) -> None:
        result = await self.start_held_run()
        run_id = result["run_id"]
        watched = await rlm_module.rlm.factory.watch(run_id, 0.05)
        self.assertFalse(watched["changed"])
        self.assertEqual(watched["run_id"], run_id)
        self.assertEqual(watched["state"], "running")

    async def start_held_run(self) -> dict[str, Any]:
        self.harness.create_subagent("Sleeper", "Never settles.", id="sleeper")
        self.harness.create_factory(
            "Held",
            "content",
            id="held",
            machine={"states": [{"id": "heldstate", "entry": True, "subagent": "sleeper"}]},
        )
        self.host.outcomes["heldstate"] = {"status": "running"}
        return await rlm_module.rlm.factory.run("held")

    @async_test
    async def test_watch_rejects_unknown_runs_and_bad_timeouts(self) -> None:
        with self.assertRaisesRegex(ValueError, "unknown factory run 'nope'"):
            await rlm_module.rlm.factory.watch("nope", 1.0)
        result = await self.start()
        with self.assertRaisesRegex(ValueError, "timeout must be a non-negative number"):
            await rlm_module.rlm.factory.watch(result["run_id"], -1)
        with self.assertRaisesRegex(ValueError, "timeout must be a non-negative number"):
            await rlm_module.rlm.factory.watch(result["run_id"], "soon")
        with self.assertRaisesRegex(ValueError, "timeout must be a non-negative number"):
            await rlm_module.rlm.factory.watch(result["run_id"], float("nan"))


    @async_test
    async def test_activity_routes_every_action(self) -> None:
        result = await self.start()
        run_id = result["run_id"]
        listed = await factory_module.default_factory_executor().activity(
            {"action": "graph"}
        )
        self.assertEqual([run["runId"] for run in listed["runs"]], [run_id])
        # peek is the overview's non-arming unscoped read: the same rows,
        # with no target.
        peeked = await factory_module.default_factory_executor().activity(
            {"action": "peek"}
        )
        self.assertEqual([run["runId"] for run in peeked["runs"]], [run_id])
        one = await factory_module.default_factory_executor().activity(
            {"action": "graph", "runId": run_id}
        )
        self.assertEqual(one["runId"], run_id)
        spec_graph = await factory_module.default_factory_executor().activity(
            {"action": "graph", "specId": "sw"}
        )
        self.assertEqual(spec_graph["specId"], "sw")
        status = await factory_module.default_factory_executor().activity(
            {"action": "status", "runId": run_id}
        )
        self.assertEqual(status["runId"], run_id)
        await self.settle(result)
        with self.assertRaisesRegex(ValueError, "not paused"):
            await factory_module.default_factory_executor().activity(
                {"action": "resume", "runId": run_id}
            )
        second = await factory_module.default_factory_executor().activity(
            {"action": "run", "specId": "sw"}
        )
        self.assertIn("runId", second)
        stopped = await factory_module.default_factory_executor().activity(
            {"action": "stop", "runId": second["runId"]}
        )
        self.assertEqual(stopped["state"], "stopped")
        resumed = await factory_module.default_factory_executor().activity(
            {"action": "resume", "runId": second["runId"]}
        )
        self.assertIn(resumed["state"], ("running", "done"))
        watched = await factory_module.default_factory_executor().activity(
            {"action": "watch", "runId": second["runId"], "timeoutMs": 5}
        )
        self.assertIn("changed", watched)
        self.assertEqual(watched["runId"], second["runId"])

    @async_test
    async def test_activity_reply_carries_the_wire_keys(self) -> None:
        result = await self.start()
        run_id = result["run_id"]
        self.clock.advance(3.0)
        listed = await factory_module.default_factory_executor().activity(
            {"action": "graph"}
        )
        row = listed["runs"][0]
        self.assertEqual(row["runId"], run_id, "the wire row key is runId")
        self.assertEqual(row["specId"], "sw")
        self.assertEqual(row["state"], "running")
        self.assertEqual(row["elapsedMs"], 3_000, "elapsed_ms -> elapsedMs")
        self.assertEqual(row["budget"]["limitMs"], 600_000, "limit_ms -> limitMs")
        self.assertIn("toolUses", row["usage"], "tool_uses -> toolUses")
        self.assertIn("maxParallel", row["usage"], "max_parallel -> maxParallel")
        self.assertIn(
            "transitionsFired", row["usage"], "transitions_fired -> transitionsFired"
        )
        node = row["nodes"][0]
        self.assertIn("entriesUsed", node, "entries_used -> entriesUsed")
        self.assertIn("maxEntries", node, "max_entries -> maxEntries")
        self.assertEqual(
            row["machine"]["run"]["maxParallel"],
            4,
            "the machine run block rides the wire too",
        )
        self.assertNotIn("run_id", row, "no snake_case keys ride the wire")
        self.assertNotIn("elapsed_ms", row)
        self.assertNotIn("tool_uses", row["usage"])
        watched = await factory_module.default_factory_executor().activity(
            {"action": "watch", "runId": run_id, "timeoutMs": 0}
        )
        self.assertIn("changed", watched)
        self.assertEqual(watched["runId"], run_id)
        self.assertNotIn("run_id", watched)
        status = await factory_module.default_factory_executor().activity(
            {"action": "status", "runId": run_id}
        )
        self.assertEqual(status["runId"], run_id)
        self.assertNotIn("run_id", status)
        graph = await rlm_module.rlm.factory.graph(run_id)
        self.assertEqual(graph["run_id"], run_id)
        self.assertEqual(graph["elapsed_ms"], 3_000)
        self.assertIn("tool_uses", graph["usage"])
        self.assertNotIn("runId", graph)

    @async_test
    async def test_run_activity_caps_the_error_reply(self) -> None:
        self.harness.create_factory(
            "Good", "content", id="big-spec", machine=valid_machine()
        )
        entry = self.harness.get("factory", "big-spec")
        entry.arguments["machine"] = {
            "run": {"failure_policy": "continue"},
            "states": [{"id": "a", "entry": True, "subagent": "worker"}],
            "transitions": [{"from": "a", "to": f"missing{i}"} for i in range(6_000)],
        }
        self.host.validate_errors = [f"transitions[{i}] references unknown to-state 'missing{i}'" for i in range(6_000)]
        sent: list[dict[str, Any]] = []
        patcher = patch("rlm.repl._send", sent.append)
        patcher.start()
        self.addCleanup(patcher.stop)
        await factory_module._run_activity(
            {"id": "big", "action": "run", "specId": "big-spec"}
        )
        self.assertEqual(len(sent), 1)
        frame = sent[0]
        self.assertEqual(frame["status"], "error")
        self.assertLess(
            len(json.dumps(frame)),
            factory_module.FACTORY_FRAME_CAP,
            "the error reply stays under the wire cap",
        )
        self.assertIn("wire cap", frame["reason"])

    @async_test
    async def test_activity_reply_carries_guards_verbatim(self) -> None:
        self.harness.create_factory(
            "Guarded",
            "Guarded content",
            id="guarded",
            machine={
                "run": {"failure_policy": "continue"},
                "states": [
                    {
                        "id": "a",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "verdict", "type": "json"}],
                    },
                    {"id": "b", "subagent": "worker"},
                ],
                "transitions": [
                    {
                        "from": "a",
                        "to": "b",
                        "when": {
                            "output": "verdict",
                            "op": "contains",
                            "value": [{"snake_key": 1}],
                        },
                    },
                ],
            },
        )
        result = await self.start("guarded")
        reply = await factory_module.default_factory_executor().activity(
            {"action": "graph", "runId": result["run_id"]}
        )
        transition = reply["machine"]["transitions"][0]
        self.assertEqual(
            transition["when"],
            {"output": "verdict", "op": "contains", "value": [{"snake_key": 1}]},
            "the guard's comparison value rides the wire verbatim",
        )

    @async_test
    async def test_unscoped_graph_bounds_the_terminal_history(self) -> None:
        self.harness.create_factory(
            "Solo",
            "Solo content",
            id="solo",
            machine={
                "run": {"failure_policy": "continue"},
                "states": [{"id": "a", "entry": True, "subagent": "worker"}],
                "transitions": [],
            },
        )
        started = [await self.start("solo") for _ in range(25)]
        for result in started:
            await self.settle(result)
        listed = await factory_module.default_factory_executor().activity({"action": "graph"})
        ids = [run["runId"] for run in listed["runs"]]
        self.assertEqual(len(ids), factory_module.GRAPH_RUNS_WINDOW)
        newest = {run["run_id"] for run in started[-factory_module.GRAPH_RUNS_WINDOW:]}
        self.assertEqual(set(ids), newest, "the newest terminal runs report")
        self.host.outcomes["a"] = {"status": "running"}
        live = await self.start("solo")
        listed = await factory_module.default_factory_executor().activity({"action": "graph"})
        ids = [run["runId"] for run in listed["runs"]]
        self.assertIn(live["run_id"], ids, "every live run reports")
        self.assertEqual(len(ids), factory_module.GRAPH_RUNS_WINDOW + 1)

    @async_test
    async def test_a_done_run_with_children_in_flight_reports_live(self) -> None:
        self.harness.create_factory(
            "Resident",
            "One resident entry state.",
            id="resident",
            machine={
                "states": [
                    {"id": "watcher", "entry": True, "subagent": "worker", "lifecycle": "resident"},
                ],
                "transitions": [],
            },
        )
        self.host.outcomes["watcher"] = {"status": "running"}
        resident = await self.start("resident")
        resident_id = resident["run_id"]
        status = await self.settle(resident)
        self.assertEqual(status["state"], "done", "the resident never blocks completion")
        nodes = {node["id"]: node for node in status["nodes"]}
        self.assertEqual(nodes["watcher"]["running"], 1, "the resident child is still in flight")
        self.harness.create_factory(
            "Solo",
            "Solo content",
            id="solo",
            machine={
                "run": {"failure_policy": "continue"},
                "states": [{"id": "a", "entry": True, "subagent": "worker"}],
                "transitions": [],
            },
        )
        for _ in range(factory_module.GRAPH_RUNS_WINDOW):
            await self.settle(await self.start("solo"))
        listed = await factory_module.default_factory_executor().activity({"action": "graph"})
        ids = [run["runId"] for run in listed["runs"]]
        self.assertIn(resident_id, ids, "a run with a child in flight reports regardless of the window")
        self.assertEqual(len(ids), factory_module.GRAPH_RUNS_WINDOW + 1)
        resident_row = next(run for run in listed["runs"] if run["runId"] == resident_id)
        self.assertEqual(resident_row["state"], "done")
        wire_nodes = {node["id"]: node for node in resident_row["nodes"]}
        self.assertEqual(wire_nodes["watcher"]["running"], 1, "the in-flight count rides the wire")
        await rlm_module.rlm.factory.stop(resident_id)
        listed = await factory_module.default_factory_executor().activity({"action": "graph"})
        ids = [run["runId"] for run in listed["runs"]]
        self.assertNotIn(resident_id, ids, "a drained run outside the window leaves the reply")
        self.assertEqual(len(ids), factory_module.GRAPH_RUNS_WINDOW)

    @async_test
    async def test_activity_validates_its_request_shape(self) -> None:
        for bad in (
            {"action": "bogus"},
            {"action": "status"},
            {"action": "watch", "runId": 5},
            {"action": "watch"},
            {"action": "graph", "specId": 5},
            {"action": "watch", "runId": "x", "timeoutMs": -1},
            {"action": "watch", "runId": "x", "timeoutMs": "soon"},
            {"action": "watch", "runId": "x", "timeoutMs": 10**9},
            {"action": "run"},
        ):
            with self.assertRaises(ValueError, msg=repr(bad)):
                await factory_module.default_factory_executor().activity(bad)

    def corrupt_spec(self, spec_id: str, spec: Any) -> None:
        entry = self.harness.get("factory", spec_id)
        entry.arguments = {"dag": spec}


# ---------------------------------------------------------------------------
# The library lane: the machine list and one machine's graph payload.
# ---------------------------------------------------------------------------


class FactoryFrameCapTest(unittest.TestCase):
    """The reply frame's wire cap: event tails trim from the oldest end
    first (one reply's tail, or each run row's), the all-runs drop takes
    the oldest DROPPABLE row — never a live one — and a frame that cannot
    fit fails loudly."""

    def test_a_non_finite_frame_fails_loudly(self) -> None:
        # The belt: validation blocks non-finite guard values at the
        # machine's source; a frame that ever carries one anyway fails
        # loudly instead of emitting the non-JSON NaN/Infinity tokens
        # (every strict consumer of the reply would choke on them).
        frame = {
            "event": "done",
            "id": "r",
            "status": "ok",
            "result": {
                "machine": {
                    "transitions": [{"when": {"op": "eq", "value": float("nan")}}]
                }
            },
        }
        factory_module._cap_factory_frame(frame)
        self.assertEqual(frame["status"], "error")
        self.assertIn("non-finite", frame["reason"])
        clean = {"event": "done", "id": "r", "status": "ok", "result": {"runs": []}}
        factory_module._cap_factory_frame(clean)
        self.assertEqual(clean["status"], "ok")

    def test_an_oversized_error_frame_fails_loudly(self) -> None:
        huge_reason = "unknown factory run '" + "x" * 300_000 + "'"
        frame = {"event": "done", "id": "r", "status": "error", "reason": huge_reason}
        factory_module._cap_factory_frame(frame)
        self.assertLess(len(frame["reason"]), 10_000)
        self.assertIn("wire cap", frame["reason"])
        small = {"event": "done", "id": "r", "status": "error", "reason": "boom"}
        factory_module._cap_factory_frame(small)
        self.assertEqual(small["reason"], "boom")

    def test_an_oversized_reply_is_trimmed_then_failed(self) -> None:
        events = [
            {"kind": "settled", "seq": i, "stage": "recorded", "big": "y" * 12_000}
            for i in range(50)
        ]
        frame = {"event": "done", "id": "r", "status": "ok", "result": {"events": list(events)}}
        factory_module._cap_factory_frame(frame)
        self.assertEqual(frame["status"], "ok")
        self.assertLess(len(frame["result"]["events"]), 50)
        self.assertEqual(frame["result"]["events"][-1]["seq"], 49)
        single = {"events": [{"big": "y" * 300_000}]}
        frame = {"event": "done", "id": "r", "status": "ok", "result": dict(single)}
        factory_module._cap_factory_frame(frame)
        self.assertEqual(frame["status"], "error")
        self.assertIn("wire cap", frame["reason"])
        huge = {"result": {"machine": {"states": [{"id": "x" * 200}] * 2000}}}
        frame = {"event": "done", "id": "r", "status": "ok", **huge}
        factory_module._cap_factory_frame(frame)
        self.assertEqual(frame["status"], "error")
        self.assertIn("wire cap", frame["reason"])
        run = {"run_id": "r1", "events": [{"big": "y" * 4000}] * 20, "machine": {}}
        frame = {
            "event": "done",
            "id": "r",
            "status": "ok",
            "result": {"runs": [dict(run, run_id=f"r{i}") for i in range(40)]},
        }
        factory_module._cap_factory_frame(frame)
        self.assertEqual(frame["status"], "ok")
        rows = frame["result"]["runs"]
        self.assertEqual(len(rows), 40)
        self.assertEqual(rows[-1]["run_id"], "r39")
        self.assertTrue(all(len(row["events"]) == 1 for row in rows))

    def test_the_cap_drops_terminal_rows_before_live_ones(self) -> None:
        live = {
            "runId": "r-live",
            "state": "running",
            "usage": {"running": 1},
            "events": [{"kind": "settled"}],
            "machine": {},
        }
        terminal = {
            "runId": "t1",
            "state": "done",
            "usage": {"running": 0},
            "events": [{"kind": "settled"}],
            "machine": {"states": [{"id": "s" * 2000}] * 8},
        }
        frame = {
            "event": "done",
            "id": "r",
            "status": "ok",
            "result": {
                "runs": [live] + [
                    dict(terminal, runId=f"t{i}") for i in range(1, 31)
                ]
            },
        }
        factory_module._cap_factory_frame(frame)
        self.assertEqual(frame["status"], "ok")
        rows = frame["result"]["runs"]
        self.assertEqual(rows[0]["runId"], "r-live", "the live row survived the cap")
        self.assertEqual(rows[-1]["runId"], "t30", "the newest terminal row survived")
        self.assertLess(len(rows), 31, "terminal rows dropped oldest-first to fit")

    def test_a_live_row_never_silently_drops(self) -> None:
        live_big = {
            "runId": "r-big",
            "state": "running",
            "usage": {"running": 2},
            "events": [{"big": "y" * 300_000}],
            "machine": {},
        }
        live_small = {
            "runId": "r-small",
            "state": "paused",
            "usage": {"running": 1},
            "events": [{"kind": "settled"}],
            "machine": {},
        }
        frame = {
            "event": "done",
            "id": "r",
            "status": "ok",
            "result": {"runs": [live_big, live_small]},
        }
        factory_module._cap_factory_frame(frame)
        self.assertEqual(frame["status"], "error")
        self.assertIn("wire cap", frame["reason"])
        self.assertNotIn("result", frame)

    def _reference_cap_factory_frame(self, frame: dict[str, Any]) -> None:
        while len(json.dumps(frame)) > factory_module.FACTORY_FRAME_CAP:
            result = frame.get("result")
            events = result.get("events") if isinstance(result, dict) else None
            if isinstance(events, list) and len(events) > 1:
                events.pop(0)
                continue
            runs = result.get("runs") if isinstance(result, dict) else None
            if isinstance(runs, list):
                shed = False
                for row in runs:
                    if not isinstance(row, dict):
                        continue
                    tail = row.get("events")
                    if isinstance(tail, list) and len(tail) > 1:
                        tail.pop(0)
                        shed = True
                        break
                if not shed and len(runs) > 1:
                    for index, row in enumerate(runs):
                        if not factory_module._wire_run_row_is_live(row):
                            runs.pop(index)
                            shed = True
                            break
                if shed:
                    continue
            frame.pop("result", None)
            frame["status"] = "error"
            frame["reason"] = "factory activity reply exceeds the wire cap"
            return

    def test_cap_factory_frame_bounded_dumps_and_exact_eviction_on_100_runs(self) -> None:
        import copy

        runs = []
        for i in range(100):
            is_live = i in (0, 25, 99)
            state = "running" if i == 0 else ("paused" if i == 25 else "done")
            running_children = 1 if i == 99 else (1 if is_live else 0)
            runs.append(
                {
                    "runId": f"run-{i:03d}",
                    "state": state,
                    "usage": {"running": running_children, "total": 4},
                    "events": [
                        {"kind": "settled", "seq": j, "detail": f"r{i}-e{j}-" + "x" * 120}
                        for j in range(10)
                    ],
                    "machine": {
                        "states": [{"id": f"s{k}", "prompt": "p" * 400} for k in range(8)]
                    },
                }
            )
        frame = {"event": "done", "id": "r-100", "status": "ok", "result": {"runs": runs}}
        expected = copy.deepcopy(frame)
        self._reference_cap_factory_frame(expected)

        real_dumps = json.dumps
        dumps_calls = 0

        def counting_dumps(*args: Any, **kwargs: Any) -> str:
            nonlocal dumps_calls
            dumps_calls += 1
            return real_dumps(*args, **kwargs)

        with patch.object(factory_module.json, "dumps", side_effect=counting_dumps):
            factory_module._cap_factory_frame(frame)

        self.assertEqual(frame["status"], "ok")
        self.assertLessEqual(len(real_dumps(frame)), factory_module.FACTORY_FRAME_CAP)
        self.assertEqual(frame, expected)
        surviving_ids = [row["runId"] for row in frame["result"]["runs"]]
        for live_id in ("run-000", "run-025", "run-099"):
            self.assertIn(live_id, surviving_ids)
        self.assertLessEqual(
            dumps_calls,
            30,
            f"expected O(log N) json.dumps calls on 100-run frame, got {dumps_calls}",
        )

    def test_cap_factory_frame_bounded_dumps_for_event_tail_only_shedding(self) -> None:
        import copy

        runs = [
            {
                "runId": f"run-{i:03d}",
                "state": "done",
                "usage": {"running": 0},
                "events": [
                    {"kind": "settled", "seq": j, "detail": f"r{i}-e{j}-" + "y" * 200}
                    for j in range(18)
                ],
                "machine": {"states": [{"id": "s0"}]},
            }
            for i in range(100)
        ]
        frame = {"event": "done", "id": "r-ev", "status": "ok", "result": {"runs": runs}}
        expected = copy.deepcopy(frame)
        self._reference_cap_factory_frame(expected)

        real_dumps = json.dumps
        dumps_calls = 0

        def counting_dumps(*args: Any, **kwargs: Any) -> str:
            nonlocal dumps_calls
            dumps_calls += 1
            return real_dumps(*args, **kwargs)

        with patch.object(factory_module.json, "dumps", side_effect=counting_dumps):
            factory_module._cap_factory_frame(frame)

        self.assertEqual(frame["status"], "ok")
        self.assertLessEqual(len(real_dumps(frame)), factory_module.FACTORY_FRAME_CAP)
        self.assertEqual(len(frame["result"]["runs"]), 100)
        self.assertEqual(frame, expected)
        self.assertLessEqual(
            dumps_calls,
            30,
            f"expected O(log N) json.dumps calls for tail-only shedding, got {dumps_calls}",
        )

    def test_cap_factory_frame_bounded_dumps_for_top_level_events_list(self) -> None:
        import copy

        events = [
            {"kind": "settled", "seq": i, "payload": "z" * 3000}
            for i in range(200)
        ]
        frame = {"event": "done", "id": "r-top", "status": "ok", "result": {"events": events}}
        expected = copy.deepcopy(frame)
        self._reference_cap_factory_frame(expected)

        real_dumps = json.dumps
        dumps_calls = 0

        def counting_dumps(*args: Any, **kwargs: Any) -> str:
            nonlocal dumps_calls
            dumps_calls += 1
            return real_dumps(*args, **kwargs)

        with patch.object(factory_module.json, "dumps", side_effect=counting_dumps):
            factory_module._cap_factory_frame(frame)

        self.assertEqual(frame["status"], "ok")
        self.assertLessEqual(len(real_dumps(frame)), factory_module.FACTORY_FRAME_CAP)
        self.assertEqual(frame, expected)
        self.assertLessEqual(
            dumps_calls,
            20,
            f"expected O(log N) json.dumps calls for top-level events, got {dumps_calls}",
        )

    def test_cap_node_presentation_frame_avoids_quadratic_dumps(self) -> None:
        frame: dict[str, Any] = {
            "event": "done",
            "id": "node-perf",
            "status": "ok",
            "result": {
                "entry": {
                    "outputs": ("\\" + "\n") * 60_000,
                    "outputsTruncated": False,
                    "outputErrors": {f"port_{i}": ("\\" + "\n") * 6_000 for i in range(30)},
                    "outputErrorsTruncated": False,
                },
                "instance": {
                    "prompt": ("\\" + "\n") * 40_000,
                    "promptTruncated": False,
                    "inputs": ("\\" + "\n") * 40_000,
                    "inputsTruncated": False,
                    "answer": ("\\" + "\n") * 40_000,
                    "answerTruncated": False,
                },
            },
        }
        real_dumps = json.dumps
        dumps_calls = 0

        def counting_dumps(*args: Any, **kwargs: Any) -> str:
            nonlocal dumps_calls
            dumps_calls += 1
            return real_dumps(*args, **kwargs)

        with patch.object(factory_module.json, "dumps", side_effect=counting_dumps):
            factory_module._cap_node_presentation_frame(frame)

        self.assertLessEqual(len(real_dumps(frame)), factory_module.FACTORY_FRAME_CAP)
        self.assertTrue(frame["result"]["entry"]["outputsTruncated"])
        self.assertTrue(frame["result"]["entry"]["outputErrorsTruncated"])
        self.assertLessEqual(
            dumps_calls,
            80,
            f"expected bounded json.dumps calls in _cap_node_presentation_frame, got {dumps_calls}",
        )



# ---------------------------------------------------------------------------
# MACHINE.md render, export, the import gate's spec check, and running a
# library machine by name (the Rust scan answers through factory.compile).
# ---------------------------------------------------------------------------


def rendered_spec(text: str) -> dict[str, Any]:
    """The JSON spec inside a rendered MACHINE.md's machine-spec fence."""
    return json.loads(text.split(f"```{MACHINE_SPEC_FENCE}\n", 1)[1].rsplit("\n```", 1)[0])


class MachineFileRenderTest(unittest.TestCase):
    """render_machine_file is byte-stable (the Rust parser reads it back)."""

    def render(self, spec: dict[str, Any]) -> str:
        machine = MachineFile(
            name="sweep",
            description="A machine that sweeps.",
            version="1",
            author="Tester",
            spec=spec,
        )
        return render_machine_file(machine)

    def test_render_is_byte_stable_and_round_trips(self) -> None:
        text = self.render(valid_machine())
        self.assertEqual(text, self.render(valid_machine()))
        self.assertTrue(
            text.startswith(
                "---\nname: sweep\ndescription: A machine that sweeps.\nversion: 1\nauthor: Tester\n---\n"
            )
        )
        self.assertEqual(rendered_spec(text), valid_machine())

    def test_render_quotes_non_plain_values(self) -> None:
        machine = MachineFile(
            name="sweep",
            description="Reviews: everything, carefully.",
            version="1",
            author="Tester",
            spec={"states": [{"id": "a", "entry": True, "subagent": {"prompt": "P."}}]},
        )
        text = render_machine_file(machine)
        self.assertIn('description: "Reviews: everything, carefully."', text)

    def test_render_generates_contract_prose_from_both_forms(self) -> None:
        machine_text = self.render(valid_machine())
        self.assertIn("Run: failure_policy=continue, max_parallel=4", machine_text)
        self.assertIn("States:", machine_text)
        self.assertIn("- collect (entry)", machine_text)
        self.assertIn("  input: draft (text) <- collect.findings", machine_text)
        self.assertIn("Transitions:", machine_text)
        self.assertIn("- reviewing -> fixing when verdict.approved eq false", machine_text)
        dag_text = self.render(valid_dag())
        self.assertIn("- fan-out", dag_text)
        self.assertIn("  input: items (text) <- collect.findings", dag_text)
        self.assertIn("```machine-spec", machine_text)

    def test_render_pretty_json_is_two_space_indented(self) -> None:
        text = self.render({"run": {"failure_policy": "continue"}, "states": [
            {"id": "a", "entry": True, "subagent": {"prompt": "P."}}
        ]})
        fence = text.split("```machine-spec\n", 1)[1].rsplit("```", 1)[0]
        self.assertIn('\n  "run": {\n    "failure_policy": "continue"\n  },', fence)


# ---------------------------------------------------------------------------
# The mermaid renderer and the library graph seam (the TUI library view's
# kernel surface).
# ---------------------------------------------------------------------------


class ExportMachineTest(unittest.TestCase):

    def setUp(self) -> None:
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name).resolve()
        self.library = root / "machines"
        self.out_dir = root / "out"
        self.out_dir.mkdir(parents=True)
        self.harness = HarnessState(root / "harness_state.json")
        self.previous_executor = factory_module._DEFAULT_EXECUTOR
        self.executor = FactoryExecutor(harness=self.harness)
        factory_module._DEFAULT_EXECUTOR = self.executor
        self.addCleanup(lambda: setattr(factory_module, "_DEFAULT_EXECUTOR", self.previous_executor))
        agent_temp = TemporaryDirectory()
        self.addCleanup(agent_temp.cleanup)
        self._isolate_agent_dir(agent_temp.name)
        self.write_settings({"factory": {"enabled": True}})

    def write_settings(self, document: Any) -> None:
        settings_path = Path(os.environ["PRIME_AGENT_CODING_AGENT_DIR"]) / "settings.json"
        settings_path.write_text(json.dumps(document), encoding="utf-8")

    def _isolate_agent_dir(self, agent_dir: str) -> None:
        previous = os.environ.get("PRIME_AGENT_CODING_AGENT_DIR")
        os.environ["PRIME_AGENT_CODING_AGENT_DIR"] = agent_dir

        def restore() -> None:
            if previous is None:
                os.environ.pop("PRIME_AGENT_CODING_AGENT_DIR", None)
            else:
                os.environ["PRIME_AGENT_CODING_AGENT_DIR"] = previous

        self.addCleanup(restore)

    def test_export_refuses_a_symlinked_target_without_following_it(self) -> None:
        self.harness.create_factory("Sweep", "A machine that sweeps.", id="sweep", dag=valid_dag())
        victim = self.out_dir / "victim.txt"
        victim.write_text("keep me", encoding="utf-8")
        link = self.out_dir / "link.MACHINE.md"
        link.symlink_to(victim)
        with self.assertRaises(ValueError) as raised:
            export_machine("sweep", link)
        self.assertIn("already exists", str(raised.exception))
        self.assertEqual(victim.read_text(encoding="utf-8"), "keep me")
        self.assertTrue(link.is_symlink())

    def test_multiline_entry_content_exports_as_one_line(self) -> None:
        self.harness.create_factory(
            "multiline", "First line of prose.\nSecond line of prose.\n\nThird paragraph.",
            machine={"states": [{"id": "a", "entry": True, "subagent": {"prompt": "P."}}]},
        )
        out = self.out_dir / "multiline.MACHINE.md"
        result = export_machine("multiline", out)
        self.assertEqual(result["source"], "spec")
        rendered = out.read_text(encoding="utf-8")
        self.assertIn(
            "description: First line of prose. Second line of prose. Third paragraph.",
            rendered,
        )

    def test_spec_export_refuses_to_silently_overwrite_the_target(self) -> None:
        out = self.out_dir / "spec.MACHINE.md"
        export_factory_spec(valid_machine(), out, name="sweep", description="A machine that sweeps.")
        out.write_text("keep me", encoding="utf-8")
        with self.assertRaises(ValueError) as raised:
            export_factory_spec(valid_machine(), out, name="sweep", description="Overwrite.")
        self.assertIn("already exists", str(raised.exception))
        self.assertEqual(out.read_text(encoding="utf-8"), "keep me")
        export_factory_spec(valid_machine(), out, name="sweep", description="Overwrite.", overwrite=True)
        self.assertIn("Overwrite.", out.read_text(encoding="utf-8"))

    def test_a_spec_that_is_not_json_data_is_refused_before_the_host(self) -> None:
        calls = len(FACTORY_VALIDATOR.calls)
        tuple_dep = {"nodes": [node("a"), node("b", depends_on=("a",))]}
        self.assertEqual(
            factory_module.check_factory_spec(tuple_dep),
            ["factory spec must be JSON data: lists, objects with string keys, strings, finite numbers, booleans, null"],
        )
        self.assertEqual(len(FACTORY_VALIDATOR.calls), calls)

    def test_a_missing_export_name_reaches_the_validator(self) -> None:
        export_factory_spec_name_none = lambda: export_factory_spec(  # noqa: E731
            valid_machine(), self.out_dir / "n.MACHINE.md", name=None, description=None
        )
        FACTORY_VALIDATOR.errors = ["machine name must be a non-empty string"]
        self.addCleanup(setattr, FACTORY_VALIDATOR, "errors", [])
        with self.assertRaisesRegex(ValueError, "machine name must be a non-empty string"):
            export_factory_spec_name_none()
        self.assertEqual(FACTORY_VALIDATOR.calls[-1], {"spec": valid_machine(), "name": None, "description": None})

    def test_spec_export_refuses_with_the_validator_errors(self) -> None:
        # The spec, name, and description go to the host's validator together.
        FACTORY_VALIDATOR.errors = ["frontmatter description must be a single line"]
        self.addCleanup(setattr, FACTORY_VALIDATOR, "errors", [])
        with self.assertRaises(ValueError) as raised:
            export_factory_spec(
                valid_machine(),
                self.out_dir / "x.MACHINE.md",
                name="sweep",
                description="A machine that\nsweeps.",
            )
        self.assertEqual(str(raised.exception), "frontmatter description must be a single line")
        self.assertEqual(
            FACTORY_VALIDATOR.calls[-1],
            {"spec": valid_machine(), "name": "sweep", "description": "A machine that\nsweeps."},
        )
        self.assertFalse((self.out_dir / "x.MACHINE.md").exists())

    def test_exports_a_stored_entry_spec_byte_pretty(self) -> None:
        self.harness.create_factory("Sweep", "A machine that sweeps.", id="sweep", dag=valid_dag())
        out = self.out_dir / "sweep.MACHINE.md"
        result = export_machine("sweep", out)
        self.assertEqual(result["source"], "spec")
        text = out.read_text(encoding="utf-8")
        self.assertIn("name: sweep\n", text)
        spec = rendered_spec(text)
        self.assertEqual(canonicalize_factory_spec(spec), canonicalize_factory_spec(valid_dag()))

    def test_entry_ids_that_are_not_machine_names_are_rejected(self) -> None:
        self.harness.create_factory("Sweep", "A machine that sweeps.", id="Sweep Entry", dag=valid_dag())
        FACTORY_VALIDATOR.errors = ["machine name contains invalid characters (must be lowercase a-z, 0-9, hyphens only)"]
        self.addCleanup(setattr, FACTORY_VALIDATOR, "errors", [])
        with self.assertRaises(ValueError) as ctx:
            export_machine("Sweep Entry", self.out_dir / "x.MACHINE.md")
        self.assertIn("cannot become a machine name", str(ctx.exception))
        self.assertEqual(FACTORY_VALIDATOR.calls[-1], {"name": "Sweep Entry"})

    def test_exports_a_runs_canonical_machine(self) -> None:
        self.harness.create_factory("Sweep", "A machine that sweeps.", id="sweep", machine=valid_machine())
        run = self.executor._create_run(
            "sweep", canonicalize_factory_spec(valid_machine()), {}, name="the run"
        )
        self.executor._runs[run.run_id] = run
        self.assertEqual(run.machine, canonicalize_factory_spec(valid_machine()))
        out = self.out_dir / "run-machine.MACHINE.md"
        result = export_machine(run.run_id, out)
        self.assertEqual(result["source"], "spec")
        self.assertEqual(
            rendered_spec(out.read_text(encoding="utf-8")), canonicalize_factory_spec(valid_machine())
        )

    def test_unknown_targets_list_every_source(self) -> None:
        with self.assertRaises(ValueError) as ctx:
            export_machine("ghost", self.out_dir / "ghost.MACHINE.md")
        self.assertIn("no stored factory entry or live run 'ghost'", str(ctx.exception))


class FactoryRunFromLibraryTest(unittest.TestCase):

    def setUp(self) -> None:
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name).resolve()
        self.library = root / "machines"
        self.harness = HarnessState(root / "harness_state.json")
        self.harness.create_subagent("Worker", "Do the work carefully.", id="worker")
        self.clock = FakeClock()
        self.host = FakeHost(clock=self.clock)
        self.sleeps = ClockSleep(self.clock)
        self.executor = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        previous_executor = factory_module._DEFAULT_EXECUTOR
        factory_module._DEFAULT_EXECUTOR = self.executor
        self.addCleanup(lambda: setattr(factory_module, "_DEFAULT_EXECUTOR", previous_executor))
        patcher = patch.object(rlm_module, "host_request", self.host)
        patcher.start()
        self.addCleanup(patcher.stop)
        agent_home = root / "agent-home"
        agent_home.mkdir(parents=True, exist_ok=True)
        (agent_home / "settings.json").write_text(
            json.dumps({"factory": {"enabled": True}}), encoding="utf-8"
        )
        env = patch.dict(os.environ, {
            "PRIME_AGENT_MACHINES_DIR": str(self.library),
            "PRIME_AGENT_CODING_AGENT_DIR": str(agent_home),
        })
        env.start()
        self.addCleanup(env.stop)

    def store_machine_file(self, name: str, spec: dict[str, Any]) -> Path:
        """Script the host's library scan: ``factory.compile`` by name
        answers this MACHINE.md machine."""
        path = self.library / name / "MACHINE.md"
        self.host.compiled[name] = {
            "name": name,
            "description": "A machine that sweeps.",
            "version": "1",
            "author": "Tester",
            "spec": spec,
            "path": str(path),
        }
        return path

    @async_test
    async def test_run_resolves_machine_names_from_the_library(self) -> None:
        path = self.store_machine_file(
            "sweep",
            {
                "run": {"failure_policy": "continue", "max_parallel": 2},
                "nodes": [
                    {"id": "a", "subagent": "worker", "outputs": [{"name": "out", "type": "text"}]},
                    {
                        "id": "b",
                        "subagent": {"prompt": "Use {draft}"},
                        "depends_on": ["a"],
                        "inputs": [{"name": "draft", "type": "text", "from": "a.out"}],
                    },
                ],
            },
        )
        result = await rlm_module.rlm.factory.run("sweep")
        self.assertEqual(result["spec_id"], "sweep")
        self.assertEqual(result["machine"], "sweep")
        self.assertEqual(result["machine_path"], str(path))
        self.assertEqual(result["started"], ["a"])
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(status["spec_id"], "sweep")
        self.assertEqual(len(self.host.calls_of("rlm.run")), 2)
        compile_calls = self.host.calls_of("factory.compile")
        self.assertEqual(compile_calls[0], {"name": "sweep", "params": {}})
        self.assertTrue(
            all(call == {"name": "sweep", "params": {}} for call in compile_calls),
            compile_calls,
        )

    @async_test
    async def test_stored_entries_win_over_library_machines(self) -> None:
        self.store_machine_file(
            "sweep",
            {"nodes": [{"id": "only-a", "subagent": "worker"}]},
        )
        self.harness.create_factory(
            "Sweep", "A stored instance.", id="sweep", dag={"nodes": [
                {"id": "entry-a", "subagent": "worker"},
                {"id": "entry-b", "subagent": "worker"},
            ]}
        )
        result = await rlm_module.rlm.factory.run("sweep")
        self.assertNotIn("machine", result)
        self.assertEqual(result["nodes"], 2)
        self.assertEqual(sorted(result["started"]), ["entry-a", "entry-b"])

    @async_test
    async def test_a_stored_entry_id_that_looks_like_a_path_still_runs(self) -> None:
        self.harness.create_factory(
            "Team review", "A stored instance.", id="team/review",
            dag={"nodes": [{"id": "only", "subagent": "worker"}]},
        )
        result = await rlm_module.rlm.factory.run("team/review")
        self.assertEqual(result["started"], ["only"])

    @async_test
    async def test_unknown_names_report_the_library(self) -> None:
        with self.assertRaisesRegex(ValueError, "unknown factory spec 'missing-spec'"):
            await rlm_module.rlm.factory.run("missing-spec")
        try:
            await rlm_module.rlm.factory.run("missing-spec")
        except ValueError as error:
            self.assertIn("no stored factory entry", str(error))
            self.assertIn("no library machine named 'missing-spec'", str(error))

    @async_test
    async def test_the_opt_in_gate_refuses_library_runs_while_disabled(self) -> None:
        self.store_machine_file("sweep", {"nodes": [{"id": "a", "subagent": "worker"}]})
        agent_home = Path(os.environ["PRIME_AGENT_CODING_AGENT_DIR"])
        (agent_home / "settings.json").write_text(
            json.dumps({"factory": {"enabled": False}}), encoding="utf-8"
        )
        with self.assertRaises(ValueError) as raised:
            await rlm_module.rlm.factory.run("sweep")
        self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)
        self.assertEqual(self.host.calls, [])
        (agent_home / "settings.json").unlink()
        with self.assertRaises(ValueError) as raised:
            await rlm_module.rlm.factory.run("sweep")
        self.assertEqual(str(raised.exception), factory_module.FACTORY_DISABLED_MESSAGE)
        self.assertEqual(self.host.calls, [])

    @async_test
    async def test_run_from_library_compiles_dag_sugar(self) -> None:
        self.store_machine_file(
            "pipeline",
            {
                "nodes": [
                    {"id": "src", "subagent": "worker", "outputs": [{"name": "v", "type": "text"}]},
                    {
                        "id": "fan-in",
                        "subagent": {"prompt": "Merge {v}."},
                        "depends_on": ["src"],
                        "inputs": [{"name": "v", "type": "text", "from": "src.v"}],
                    },
                ],
            },
        )
        result = await rlm_module.rlm.factory.run("pipeline")
        self.assertEqual(result["machine"], "pipeline")
        run = self.executor._runs[result["run_id"]]
        self.assertIn("states", run.machine)
        self.assertNotIn("nodes", run.machine)
        self.assertEqual(run.machine, canonicalize_factory_spec(run.machine))


    async def settle(self, run_result: dict[str, Any], *, max_polls: int = 50_000) -> dict[str, Any]:
        run_id = run_result["run_id"]
        for _ in range(max_polls):
            run = self.executor._runs[run_id]
            if run.state != "running":
                return await rlm_module.rlm.factory.status(run_id)
            await yield_loop_turn()
        self.fail(f"run {run_id} never left the running state")



class FactoryJoinLiveSourcesTest(_ExecutorTestCase):
    """A join waits for every source's CURRENT round: no firing while a
    source state has a live entry (the review-loop shape — one fresh
    review plus stale siblings feeding the escalation)."""






class FactoryClockRebaseTest(_ExecutorTestCase):

    def setUp(self) -> None:
        super().setUp()
        artifact_temp = TemporaryDirectory()
        self.addCleanup(artifact_temp.cleanup)
        previous = os.environ.get("RLM_SESSION_DIR")

        def restore() -> None:
            if previous is None:
                os.environ.pop("RLM_SESSION_DIR", None)
            else:
                os.environ["RLM_SESSION_DIR"] = previous

        self.addCleanup(restore)
        os.environ["RLM_SESSION_DIR"] = str(artifact_temp.name)

    async def settle(self, run_result: dict[str, Any], *, max_polls: int = 50_000) -> dict[str, Any]:
        run_id = run_result["run_id"]
        for _ in range(max_polls):
            run = self.executor._runs[run_id]
            if run.state != "running":
                return await rlm_module.rlm.factory.status(run_id)
            await asyncio.sleep(0)
        return await rlm_module.rlm.factory.status(run_id)

    @async_test
    async def test_a_join_waits_for_a_source_still_running_its_round(self) -> None:
        self.store_machine(
            {
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker", "max_entries": 2},
                    {
                        "id": "b", "subagent": "worker", "max_entries": 2,
                        "outputs": [{"name": "out", "type": "text"}],
                    },
                    {
                        "id": "c", "subagent": "worker", "max_entries": 2,
                        "outputs": [{"name": "out", "type": "text"}],
                    },
                    {
                        "id": "d", "subagent": "worker", "max_entries": 2,
                        "inputs": [
                            {"name": "rb", "type": "text", "from": "b.out"},
                            {"name": "rc", "type": "text", "from": "c.out"},
                        ],
                    },
                ],
                "transitions": [
                    {"from": "a", "to": "b"},
                    {"from": "a", "to": "c"},
                    {"from": ["b", "c"], "to": "d"},
                    {"from": "d", "to": "a"},
                ],
            },
            spec_id="joinlive",
        )
        self.host.outcomes["b"] = {"status": "done", "answer": "B-ROUND-2"}
        self.host.outcomes["c"] = {"status": "done", "answer": "C-ROUND-1"}
        self.host.child_outcomes["child-7"] = {"status": "running"}
        result = await self.start("joinlive")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while True:
            b_entries = run.states["b"].entries
            if len(b_entries) >= 2 and b_entries[1].status == "done":
                break
            assert time.monotonic() < deadline, "round 2's b never settled"
            await asyncio.sleep(0)
        self.assertEqual(len(self.host.spawn_calls("d")), 1)
        self.assertEqual(run.state, "running")
        self.host.child_outcomes["child-7"] = {"status": "done", "answer": "C-ROUND-2"}
        status = await self.settle(result)
        self.assertEqual(status["state"], "done")
        self.assertEqual(len(self.host.spawn_calls("d")), 2)
        d_calls = self.host.spawn_calls("d")
        self.assertIn("B-ROUND-2", d_calls[1]["prompt"])
        self.assertIn("C-ROUND-2", d_calls[1]["prompt"])
        self.assertNotIn("C-ROUND-1", d_calls[1]["prompt"])

    @async_test
    async def test_a_rebooted_executor_rebases_pre_reboot_deadlines(self) -> None:
        self.store_machine(
            {
                "states": [{"id": "a", "entry": True, "subagent": "worker"}],
            },
            spec_id="clock",
        )
        self.host.outcomes["a"] = {"status": "error", "error": "boom"}
        result = await self.start("clock")
        run = self.executor._runs[result["run_id"]]
        status = await self.settle(result)
        self.assertEqual(status["state"], "paused")
        # The old boot's clock: 600s of real backoff remain (the deadline
        # sits 600s past the snapshot's mono moment); snapshot; then the
        # host reboots (the new clock starts at 50).
        old_mono = self.executor._runs[result["run_id"]].revision  # noqa: F841 — read for clarity
        run.admission_backoff_until = 1_600.0
        run.revision += 1
        self.executor._persist_run(run)
        # The reboot: a NEW executor with a fresh clock at 50 (the fake
        # clock's base is 1000; the wall walked ~0 since the snapshot, so
        # the deadline's real remaining is ~600s).
        rebooted = FactoryExecutor(now=FakeClock(50.0), sleep=self.sleeps, harness=self.harness)
        rebooted.rehydrate_registry()
        run_id = result["run_id"]
        rebased = rebooted._runs[run_id]
        self.assertIsNotNone(rebased)
        self.assertIsNotNone(rebased.admission_backoff_until)
        # THE PIN: the rebased deadline carries its REAL remaining time
        # (~600s past the new clock's 50), not the old boot's uptime (the
        # un-rebased deadline would read ~1,550s out — the old base).
        self.assertLess(
            (rebased.admission_backoff_until or 0) - 50.0,
            700.0,
            f"the deadline was not rebased onto the new clock: {rebased.admission_backoff_until}",
        )




class FactoryBudgetActiveTimeTest(_ExecutorTestCase):

    async def settle(self, run_result: dict[str, Any], *, max_polls: int = 50_000) -> dict[str, Any]:
        run_id = run_result["run_id"]
        for _ in range(max_polls):
            run = self.executor._runs[run_id]
            if run.state != "running":
                return await rlm_module.rlm.factory.status(run_id)
            await asyncio.sleep(0)
        return await rlm_module.rlm.factory.status(run_id)

    @async_test
    async def test_a_resume_after_a_long_pause_does_not_re_pause_on_the_budget(self) -> None:
        self.store_machine(
            {
                "run": {"budget_ms": 60_000},
                "states": [{"id": "a", "entry": True, "subagent": "worker"}],
            },
            spec_id="budgetpause",
        )
        self.host.outcomes["a"] = {"status": "error", "error": "boom"}
        result = await self.start("budgetpause")
        status = await self.settle(result)
        self.assertEqual(status["state"], "paused")
        self.clock.advance(7_200.0)
        resumed = await rlm_module.rlm.factory.resume(result["run_id"])
        self.assertEqual(
            resumed["state"],
            "running",
            f"the resume re-paused on the budget: {resumed}",
        )
        run = self.executor._runs[result["run_id"]]
        self.assertIsNone(run.pause_started_at)
        self.assertGreater(run.paused_ms, 7_000_000.0)

    @async_test
    async def test_unverified_task_activity_pause_excludes_time_from_run_budget(self) -> None:
        self.store_machine(
            {
                "run": {"budget_ms": 60_000},
                "states": [
                    {
                        "id": "design",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "design", "type": "text"}],
                    }
                ],
            },
            spec_id="budgetunverified",
        )
        self.host.emitted["design"] = {"design": "the design"}
        self.host.outcomes["design"] = {"status": "done", "factory_task_busy": False}

        def lose_task_observation(payload: dict[str, Any]) -> None:
            self.host.outcomes["design"]["factory_task_busy"] = None

        self.host.on_message = lose_task_observation
        started = await self.start("budgetunverified")
        status = await self.settle(started)
        self.assertEqual(status["state"], "paused")

        run = self.executor._runs[started["run_id"]]
        self.assertIsNotNone(run.pause_started_at)
        active_before_pause = self.executor._run_budget_active_ms(run)
        self.clock.advance(7_200.0)
        self.assertEqual(self.executor._run_budget_active_ms(run), active_before_pause)
        self.assertFalse(self.executor._run_budget_exceeded(run))

    @async_test
    async def test_a_finished_child_keeps_its_work_after_a_long_pause(self) -> None:
        self.store_machine(
            {
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {
                        "id": "b",
                        "entry": True,
                        "subagent": "worker",
                        "budget_ms": 3_600_000,
                        "outputs": [{"name": "y", "type": "text"}],
                    },
                ],
            },
            spec_id="budgetwork",
        )
        self.host.outcomes["a"] = {"status": "error", "error": "boom"}
        self.host.outcomes["b"] = {"status": "running"}
        result = await self.start("budgetwork")
        status = await self.settle(result)
        self.assertEqual(status["state"], "paused")
        self.clock.advance(7_200.0)
        self.host.outcomes["a"] = {"status": "done", "answer": "fine"}
        self.host.outcomes["b"] = {"status": "done", "answer": "done", "duration_ms": 1_200_000}
        resumed = await rlm_module.rlm.factory.resume(result["run_id"])
        status = await self.settle(result)
        run = self.executor._runs[result["run_id"]]
        b_entry = run.states["b"].entries[0]
        self.assertEqual(
            b_entry.status,
            "done",
            f"b's finished work was thrown away: {b_entry.error}",
        )
        self.assertEqual(b_entry.outputs, {"y": "done"})




class FactoryBootRearmTest(_ExecutorTestCase):

    def setUp(self) -> None:
        super().setUp()
        artifact_temp = TemporaryDirectory()
        self.addCleanup(artifact_temp.cleanup)
        previous = os.environ.get("RLM_SESSION_DIR")

        def restore() -> None:
            if previous is None:
                os.environ.pop("RLM_SESSION_DIR", None)
            else:
                os.environ["RLM_SESSION_DIR"] = previous

        self.addCleanup(restore)
        os.environ["RLM_SESSION_DIR"] = str(artifact_temp.name)

    @async_test
    async def test_persisted_runs_rearm_at_boot_without_a_factory_call(self) -> None:
        self.store_machine(
            {
                "states": [{"id": "a", "entry": True, "subagent": "worker"}],
            },
            spec_id="bootarm",
        )
        # Executor A starts the run; the child is held running.
        self.host.outcomes["a"] = {"status": "running"}
        result = await self.start("bootarm")
        run_id = result["run_id"]
        old = self.executor._runs[run_id]
        # Wait for the admission, then "restart the kernel": the old loop
        # task dies, the snapshot holds a running child.
        deadline = time.monotonic() + 30
        while not old.states["a"].entries[0].instances:
            assert time.monotonic() < deadline, "the child never admitted"
            await asyncio.sleep(0)
        old.task.cancel()
        self.executor._persist_run(old)
        # The new kernel: a FRESH executor (the module import shape) with
        # no factory call made — the boot arm alone re-arms the run.
        previous = factory_module._DEFAULT_EXECUTOR
        factory_module._DEFAULT_EXECUTOR = None
        try:
            self.assertTrue(
                factory_module.boot_arm_persisted_runs(),
                "the boot arm did not schedule (no snapshots?)",
            )
            boot_task = factory_module._BOOT_ARM_TASK
            self.assertIsNotNone(boot_task)
            await boot_task
            restarted = factory_module.default_factory_executor()
            self.assertIn(run_id, restarted._runs)
            self.assertIsNotNone(restarted._runs[run_id].task)
            self.host.outcomes["a"] = {"status": "done", "answer": "done"}
            await restarted._runs[run_id].task
            status = await rlm_module.rlm.factory.status(run_id)
            self.assertEqual(status["state"], "done")
        finally:
            factory_module._DEFAULT_EXECUTOR = previous
            factory_module._BOOT_ARM_TASK = None

    @async_test
    async def test_a_graceful_kernel_teardown_leaves_an_in_flight_run_rearmable(self) -> None:
        self.store_machine(
            {
                "states": [{"id": "a", "entry": True, "subagent": "worker"}],
            },
            spec_id="teardown",
        )
        self.host.outcomes["a"] = {"status": "running"}
        result = await self.start("teardown")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while not run.states["a"].entries[0].instances:
            assert time.monotonic() < deadline, "the child never admitted"
            await asyncio.sleep(0)
        async def closed_bridge(*_args, **_kwargs):
            raise RuntimeError(
                "host connection closed; host_request cannot be answered"
            )

        with patch.object(repl_module, "_host_closed", True), patch.object(
            rlm_module, "host_request", closed_bridge
        ):
            await self.wait_until(
                lambda: any(
                    event["kind"] == "executor_error" for event in run.events
                )
            )
        self.assertEqual(run.state, "running")
        errors = [event for event in run.events if event["kind"] == "executor_error"]
        self.assertEqual(len(errors), 1)
        run.task.cancel()
        self.executor._persist_run(run)
        previous = factory_module._DEFAULT_EXECUTOR
        factory_module._DEFAULT_EXECUTOR = None
        factory_module._BOOT_ARM_TASK = None
        try:
            self.assertTrue(factory_module.boot_arm_persisted_runs())
            await factory_module._BOOT_ARM_TASK
            restarted = factory_module.default_factory_executor()
            self.assertIn(run_id, restarted._runs)
            self.assertIsNotNone(
                restarted._runs[run_id].task,
                "the teardown-time loss must re-arm like a kill",
            )
        finally:
            factory_module._DEFAULT_EXECUTOR = previous
            factory_module._BOOT_ARM_TASK = None

    @async_test
    async def test_a_teardown_time_loss_never_neuters_an_explicit_stop(self) -> None:
        self.store_machine(
            {
                "states": [{"id": "a", "entry": True, "subagent": "worker"}],
            },
            spec_id="teardown-stop",
        )
        self.host.outcomes["a"] = {"status": "running"}
        result = await self.start("teardown-stop")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while not run.states["a"].entries[0].instances:
            assert time.monotonic() < deadline, "the child never admitted"
            await asyncio.sleep(0)

        async def closed_bridge(*_args, **_kwargs):
            raise RuntimeError(
                "host connection closed; host_request cannot be answered"
            )

        with patch.object(repl_module, "_host_closed", True), patch.object(
            rlm_module, "host_request", closed_bridge
        ):
            await self.wait_until(
                lambda: any(
                    event["kind"] == "executor_error" for event in run.events
                )
            )
        stopped = await rlm_module.rlm.factory.stop(run_id)
        self.assertEqual(stopped["state"], "stopped")


class FactoryAdmissionIntentTest(_ExecutorTestCase):

    def setUp(self) -> None:
        super().setUp()
        artifact_temp = TemporaryDirectory()
        self.addCleanup(artifact_temp.cleanup)
        previous = os.environ.get("RLM_SESSION_DIR")

        def restore() -> None:
            if previous is None:
                os.environ.pop("RLM_SESSION_DIR", None)
            else:
                os.environ["RLM_SESSION_DIR"] = previous

        self.addCleanup(restore)
        os.environ["RLM_SESSION_DIR"] = str(artifact_temp.name)

    @async_test
    async def test_a_retry_admission_replaces_the_snapshots_failed_attempt(self) -> None:
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [{"id": "a", "entry": True, "subagent": "worker", "retries": 1}],
            },
            spec_id="retryadmit",
        )
        self.host.outcomes["a"] = {"status": "error", "error": "boom"}
        retry_gate = self.host.gate("rlm.run", 2)
        result = await self.start("retryadmit")
        run = self.executor._runs[result["run_id"]]
        await self.host.gate_entered("rlm.run", 2).wait()
        instance = run.states["a"].entries[0].instances[0]
        self.assertEqual(instance.status, "pending")
        self.assertEqual(instance.attempt, 2)
        self.executor._persist_run(run)
        retry_gate.set()
        deadline = time.monotonic() + 30
        while True:
            instance = run.states["a"].entries[0].instances[0]
            if instance.status == "running" and instance.attempt == 2:
                break
            assert time.monotonic() < deadline, "the retry never admitted"
            await asyncio.sleep(0)
        run.task.cancel()
        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        instance = restarted._runs[result["run_id"]].states["a"].entries[0].instances[0]
        self.assertEqual(instance.attempt, 2)
        self.assertEqual(instance.child_id, "child-2")
        self.assertEqual(instance.status, "running")

    @async_test
    async def test_a_mid_spawn_death_orphan_is_deleted_before_the_readmission(self) -> None:
        self.store_machine(
            {
                "states": [{"id": "a", "entry": True, "subagent": "worker"}],
            },
            spec_id="midspawn",
        )
        self.host.outcomes["a"] = {"status": "running"}
        result = await self.start("midspawn")
        run = self.executor._runs[result["run_id"]]
        deadline = time.monotonic() + 30
        while not run.states["a"].entries[0].instances:
            assert time.monotonic() < deadline, "the child never admitted"
            await asyncio.sleep(0)
        import json as _json

        from rlm.factory import ADMISSIONS_JOURNAL_SUFFIX, _runs_dir

        directory = _runs_dir()
        journal = directory / f"{result['run_id']}{ADMISSIONS_JOURNAL_SUFFIX}"
        rows = [_json.loads(line) for line in journal.read_text().splitlines() if line.strip()]
        kept = [row for row in rows if row.get("kind") != "admission"]
        kept.append(
            {
                "kind": "admitting",
                "state": "a",
                "entry": 0,
                "index": 0,
                "attempt": 2,
                "label": "sw-midspawn-child-99",
            }
        )
        self.host.children["child-99"] = {"name": "sw-midspawn-child-99", "node": "a"}
        run.task.cancel()
        self.executor._persist_run(run)
        journal.write_text("\n".join(_json.dumps(row) for row in kept))
        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        previous = factory_module._DEFAULT_EXECUTOR
        factory_module._DEFAULT_EXECUTOR = restarted
        try:
            await restarted.arm_persisted_runs()
            self.assertNotIn("child-99", self.host.children, "the orphan was not deleted")
            events = await rlm_module.rlm.factory.status(result["run_id"])
        finally:
            factory_module._DEFAULT_EXECUTOR = previous
        kinds = [e["kind"] for e in events["events"]]
        self.assertIn("orphan_reclaimed", kinds)

class PerAttemptHost(FakeHost):

    async def __call__(self, request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
        if request_type == "rlm.collect":
            for target in (payload or {}).get("targets", []):
                child = self.children.get(target)
                if child is None:
                    continue
                suffix = child["name"].split("-", 1)[1]
                node = _node_of_name(child["name"])
                self.child_outcomes.setdefault(
                    target, {"status": "done", "answer": f"answer-{node}+{suffix}"}
                )
        return await super().__call__(request_type, payload)


class FactoryJoinQueuedArrivalTest(_ExecutorTestCase):

    @async_test
    async def test_a_join_waits_for_a_queued_arrival_into_its_source(self) -> None:
        self.host = PerAttemptHost(clock=self.clock)
        patcher = patch.object(rlm_module, "host_request", self.host)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.store_machine(
            {
                "states": [
                    state("a", entry=True, max_entries=4),
                    state("c", max_entries=4, outputs=[{"name": "answer", "type": "text"}]),
                    state("z", max_entries=4),
                    state("b", max_entries=4, outputs=[{"name": "answer", "type": "text"}]),
                    state(
                        "j",
                        max_entries=4,
                        inputs=[
                            {"name": "rb", "type": "text", "from": "b.answer"},
                            {"name": "rc", "type": "text", "from": "c.answer"},
                        ],
                    ),
                ],
                "transitions": [
                    {"from": "a", "to": "c"},
                    {"from": "a", "to": "z"},
                    {"from": "z", "to": "b"},
                    {"from": ["b", "c"], "to": "j"},
                    {"from": "j", "to": "a"},
                ],
            },
        )
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        deadline = time.monotonic() + 30
        while True:
            if run.state in ("done", "failed", "paused", "stopped"):
                break
            assert time.monotonic() < deadline, f"the run never settled: {await rlm_module.rlm.factory.status(result['run_id'])}"
            await asyncio.sleep(0)
        j_spawns = self.host.spawn_calls("j")
        for call in j_spawns:
            body = call["prompt"]
            rc_binding = re.findall(r"rc: (answer-c\+[^\n\s]+)", body)
            self.assertTrue(rc_binding, f"a j entry must bind rc: {body[:200]}")
            attempt = rc_binding[0].rsplit("-i", 1)[-1]
            rb_binding = re.findall(r"rb: (answer-b\+[^\n\s]+)", body)
            self.assertTrue(rb_binding, f"a j entry must bind rb: {body[:200]}")
            self.assertEqual(
                rb_binding[0].rsplit("-i", 1)[-1],
                attempt,
                f"rb must be round-{attempt}'s b answer (the queued arrival waited): {body[:200]}",
            )


def _instance_index(name: str) -> int:
    m = re.search(r"-i(\d+)(?:-a\d+)?$", name)
    return int(m.group(1)) if m else 0


class GuardedSettlesHost(FakeHost):

    def __init__(self, clock=None, delays=None, z_answer="stay"):
        super().__init__(clock=clock)
        self.delays = dict(delays or {})
        self.seen_collects = {}
        self.z_answer = z_answer

    async def __call__(self, request_type, payload=None):
        payload = payload or {}
        if request_type == "rlm.collect":
            for target in payload.get("targets", []):
                child = self.children.get(target)
                if child is None:
                    continue
                node = child["node"]
                inst = _instance_index(child["name"])
                n = self.seen_collects.get(target, 0)
                if (node, inst) in self.delays and n < self.delays[(node, inst)]:
                    self.seen_collects[target] = n + 1
                    self.child_outcomes[target] = {"status": "running"}
                elif node == "z":
                    fence = "```json\n" + json.dumps({"reentry": self.z_answer}) + "\n```"
                    self.child_outcomes[target] = {"status": "done", "answer": fence}
                else:
                    self.child_outcomes[target] = {
                        "status": "done",
                        "answer": "answer-" + node + "-i" + str(inst),
                    }
        return await super().__call__(request_type, payload)


class FactoryJoinDeferredTest(_ExecutorTestCase):

    def _install(self, host):
        self.host = host
        patcher = patch.object(rlm_module, "host_request", self.host)
        patcher.start()
        self.addCleanup(patcher.stop)

    async def _drive(self, run, settle_limit=25.0):
        deadline = time.monotonic() + settle_limit
        while True:
            if run.state in ("done", "failed", "paused", "stopped"):
                break
            assert time.monotonic() < deadline, "the run never settled"
            await asyncio.sleep(0)
        return run.state

    def _guarded_machine(self) -> dict:
        return {
            "states": [
                state("a", entry=True, max_entries=8),
                state("c", max_entries=8, outputs=[{"name": "answer", "type": "text"}]),
                state("z", max_entries=8, outputs=[{"name": "reentry", "type": "json"}]),
                state("b", max_entries=8, outputs=[{"name": "answer", "type": "text"}]),
                state(
                    "j",
                    max_entries=8,
                    inputs=[
                        {"name": "rb", "type": "text", "from": "b.answer"},
                        {"name": "rc", "type": "text", "from": "c.answer"},
                    ],
                ),
            ],
            "transitions": [
                {"from": "a", "to": "c"},
                {"from": "a", "to": "b"},
                {"from": "b", "to": "z"},
                {"from": "z", "to": "b", "when": {"output": "reentry", "op": "eq", "value": "go"}},
                {"from": ["b", "c"], "to": "j"},
                {"from": "j", "to": "a"},
            ],
        }


    @async_test
    async def test_a_pause_after_a_defer_still_escalates(self) -> None:
        self._install(GuardedSettlesHost(clock=self.clock, delays={("c", 1): 1}, z_answer="stay"))
        machine = self._guarded_machine()
        machine["states"].append(
            {"id": "d", "subagent": "worker", "max_entries": 8,
             "outputs": [{"name": "answer", "type": "text"}]}
        )
        machine["transitions"].insert(5, {"from": "c", "to": "d"})
        machine["run"] = {"max_transitions": 9}
        self.store_machine(machine)
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        pauses = 0
        state = await self._drive(run)
        while state == "paused" and pauses < 4:
            pauses += 1
            await rlm_module.rlm.factory.resume(result["run_id"])
            state = await self._drive(run)
        self.assertEqual(state, "done")
        self.assertEqual(len(run.states["a"].entries), 8)
        self.assertEqual(len(self.host.spawn_calls("j")), 8)

    @async_test
    async def test_a_guard_that_never_passes_does_not_strand_the_join(self) -> None:
        self._install(GuardedSettlesHost(clock=self.clock, delays={("c", 1): 1}, z_answer="stay"))
        self.store_machine(self._guarded_machine())
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        final = await self._drive(run)
        self.assertEqual(final, "done")
        self.assertEqual(len(run.states["a"].entries), 8)
        j_prompts = [c.get("prompt", "") for c in self.host.spawn_calls("j")]
        self.assertEqual(len(j_prompts), 8)
        for prompt in j_prompts:
            rb = re.findall(r"rb: (answer-b-\S+)", prompt)
            rc = re.findall(r"rc: (answer-c-\S+)", prompt)
            self.assertTrue(rb and rc, f"a j entry must bind both sources: {prompt[:200]}")
            self.assertEqual(rb[0][-2:], rc[0][-2:], f"rb and rc must be the same round: {prompt[:200]}")

    @async_test
    async def test_a_passing_guard_arrival_still_waits_for_the_fresh_source(self) -> None:
        self._install(GuardedSettlesHost(clock=self.clock, delays={("c", 1): 1}, z_answer="go"))
        self.store_machine(self._guarded_machine())
        result = await self.start()
        run = self.executor._runs[result["run_id"]]
        final = await self._drive(run)
        self.assertEqual(final, "done")
        self.assertEqual(len(run.states["a"].entries), 8)
        j_prompts = [c.get("prompt", "") for c in self.host.spawn_calls("j")]
        self.assertEqual(len(j_prompts), 8)
        for prompt in j_prompts:
            rb = re.findall(r"rb: (answer-b-\S+)", prompt)
            rc = re.findall(r"rc: (answer-c-\S+)", prompt)
            self.assertTrue(rb and rc, f"a j entry must bind both sources: {prompt[:200]}")


class FactoryJoinDeferredRestartTest(_ExecutorTestCase):

    def setUp(self) -> None:
        super().setUp()
        artifact_temp = TemporaryDirectory()
        self.addCleanup(artifact_temp.cleanup)
        previous = os.environ.get("RLM_SESSION_DIR")

        def restore() -> None:
            if previous is None:
                os.environ.pop("RLM_SESSION_DIR", None)
            else:
                os.environ["RLM_SESSION_DIR"] = previous

        self.addCleanup(restore)
        os.environ["RLM_SESSION_DIR"] = str(artifact_temp.name)
        self.artifacts = Path(artifact_temp.name)

    async def _drive(self, run, settle_limit: float = 25.0) -> str:
        deadline = time.monotonic() + settle_limit
        while True:
            if run.state in ("done", "failed", "paused", "stopped"):
                return run.state
            assert time.monotonic() < deadline, "the run never settled"
            await asyncio.sleep(0)

    def _deferred_machine(self) -> dict:
        machine = {
            "states": [
                {"id": "a", "entry": True, "subagent": "worker", "max_entries": 8},
                {"id": "c", "subagent": "worker", "max_entries": 8,
                 "outputs": [{"name": "answer", "type": "text"}]},
                {"id": "z", "subagent": "worker", "max_entries": 8,
                 "outputs": [{"name": "reentry", "type": "json"}]},
                {"id": "b", "subagent": "worker", "max_entries": 8,
                 "outputs": [{"name": "answer", "type": "text"}]},
                {"id": "d", "subagent": "worker", "max_entries": 8,
                 "outputs": [{"name": "answer", "type": "text"}]},
                {
                    "id": "j", "subagent": "worker", "max_entries": 8,
                    "inputs": [
                        {"name": "rb", "type": "text", "from": "b.answer"},
                        {"name": "rc", "type": "text", "from": "c.answer"},
                    ],
                },
            ],
            "transitions": [
                {"from": "a", "to": "c"},
                {"from": "a", "to": "b"},
                {"from": "b", "to": "z"},
                {"from": "z", "to": "b", "when": {"output": "reentry", "op": "eq", "value": "go"}},
                {"from": ["b", "c"], "to": "j"},
                {"from": "c", "to": "d"},
                {"from": "j", "to": "a"},
            ],
            "run": {"max_transitions": 9},
        }
        return machine

    @async_test
    async def test_the_restarted_resume_keeps_the_stashed_holds(self) -> None:
        self.host = GuardedSettlesHost(clock=self.clock, delays={("c", 1): 1}, z_answer="stay")
        patcher = patch.object(rlm_module, "host_request", self.host)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.store_machine(self._deferred_machine(), spec_id="r4r")
        result = await self.start("r4r")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        first_state = await self._drive(run)
        # THE PIN SHAPE: the pause lands with the stash non-empty (the
        # defer preceded the max_transitions pause in the same pass).
        self.assertEqual(first_state, "paused")
        self.assertTrue(run.deferred_join_rechecks, "the pause must have stashed the join holds")
        self.executor._persist_run(run)
        snapshot = self.artifacts / "factory-runs" / f"{run_id}.json"
        self.assertTrue(snapshot.exists())
        # THE STASH RIDE: the snapshot carries the holds.
        payload = json.loads(snapshot.read_text())
        self.assertTrue(payload.get("deferred_join_rechecks"), "the stash did not ride the snapshot")
        # The restart: a new executor against the same registry.
        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        rebooted.rehydrate_registry()
        reread = rebooted._runs[run_id]
        self.assertEqual(reread.state, "paused")
        self.assertTrue(reread.deferred_join_rechecks, "the stash did not survive the restart")
        # Resume on the REBOOTED executor.
        previous = factory_module._DEFAULT_EXECUTOR
        factory_module._DEFAULT_EXECUTOR = rebooted
        try:
            pauses = 0
            await rlm_module.rlm.factory.resume(run_id)
            state_ = await self._drive(reread)
            while state_ == "paused" and pauses < 4:
                pauses += 1
                await rlm_module.rlm.factory.resume(run_id)
                state_ = await self._drive(reread)
        finally:
            factory_module._DEFAULT_EXECUTOR = previous
        j_spawns = self.host.spawn_calls("j")
        self.assertEqual(
            (state_, len(reread.states["a"].entries), len(j_spawns)),
            ("done", 8, 8),
            "the restart lost the deferred-join stash: the straddled round's join never fired",
        )

class FactoryForeachTruncationEventTest(_ExecutorTestCase):

    @async_test
    async def test_a_foreach_over_max_items_emits_one_truncation_event(self) -> None:
        self.store_machine(
            {
                "run": {"failure_policy": "continue"},
                "states": [
                    {
                        "id": "src",
                        "entry": True,
                        "subagent": "worker",
                        "outputs": [{"name": "items", "type": "json"}],
                    },
                    {
                        "id": "fan",
                        "subagent": "worker",
                        "foreach": {"over": "item", "max": 3},
                        "inputs": [{"name": "item", "type": "json", "from": "src.items"}],
                    },
                ],
                "transitions": [{"from": "src", "to": "fan"}],
            },
            spec_id="trunc",
        )
        self.host.outcomes["src"] = {
            "status": "done",
            "answer": '```json\n{"items": [1, 2, 3, 4, 5, 6, 7]}\n```',
        }
        result = await self.start("trunc")
        run = self.executor._runs[result["run_id"]]
        deadline = time.monotonic() + 30
        while run.state == "running":
            assert time.monotonic() < deadline, f"the run never settled: {await rlm_module.rlm.factory.status(result['run_id'])}"
            await asyncio.sleep(0)
        status = await rlm_module.rlm.factory.status(result["run_id"])
        truncated = [e for e in status["events"] if e["kind"] == "foreach_truncated"]
        self.assertEqual(len(truncated), 1)
        self.assertIn("over 7 items", truncated[0]["detail"])
        self.assertIn("max 3", truncated[0]["detail"])
        self.assertEqual(len(self.host.spawn_calls("fan")), 3)


from rlm.factory import FactoryRun


class FactoryLedgerBoundsTest(_ExecutorTestCase):

    async def settle(self, run_result: dict[str, Any], *, max_polls: int = 50_000) -> dict[str, Any]:
        run_id = run_result["run_id"]
        for _ in range(max_polls):
            run = self.executor._runs[run_id]
            if run.state != "running":
                break
            await asyncio.sleep(0)
        else:
            return await rlm_module.rlm.factory.status(run_id)
        run = self.executor._runs[run_id]
        if run.task is not None:
            await run.task
        return await rlm_module.rlm.factory.status(run_id)

    @async_test
    async def test_the_ledger_caps_and_never_reuses_a_seq(self) -> None:
        run = FactoryRun(run_id="r", spec_id="sw", name=None, machine={"states": []})
        for i in range(factory_module.PERSISTED_EVENTS_CAP + 120):
            self.executor._event(run, "tick", detail=f"event {i}")
        self.assertLessEqual(len(run.events), factory_module.PERSISTED_EVENTS_CAP)
        seqs = [event["seq"] for event in run.events]
        self.assertEqual(seqs, sorted(seqs), "the window stays in order")
        self.assertEqual(len(set(seqs)), len(seqs), "no seq is ever reused")
        self.assertEqual(seqs[-1], factory_module.PERSISTED_EVENTS_CAP + 120)
        last_seq = seqs[-1]
        self.executor._event(run, "tick", detail="after the cap")
        self.assertEqual(run.events[-1]["seq"], last_seq + 1)
        self.assertEqual(run.events[0]["detail"], f"event {121}")

    @async_test
    async def test_terminal_runs_evict_past_the_bound_oldest_first(self) -> None:
        limit = factory_module.RETAINED_RUNS_LIMIT
        factory_module.RETAINED_RUNS_LIMIT = 2
        try:
            self.store_machine(
                {
                    "states": [{"id": "a", "entry": True, "subagent": "worker"}],
                },
                spec_id="short",
            )
            ids = []
            for _ in range(4):
                result = await self.start("short")
                status = await self.settle(result)
                self.assertEqual(status["state"], "done")
                ids.append(result["run_id"])
                self.clock.advance(1.0)
            self.assertIn(ids[3], self.executor._runs)
            self.assertIn(ids[2], self.executor._runs)
            self.assertNotIn(ids[0], self.executor._runs)
            self.assertNotIn(ids[1], self.executor._runs)
        finally:
            factory_module.RETAINED_RUNS_LIMIT = limit


class FactoryRound1PinsTest(_ExecutorTestCase):

    def setUp(self) -> None:
        super().setUp()
        artifact_temp = TemporaryDirectory()
        self.addCleanup(artifact_temp.cleanup)
        previous = os.environ.get("RLM_SESSION_DIR")

        def restore() -> None:
            if previous is None:
                os.environ.pop("RLM_SESSION_DIR", None)
            else:
                os.environ["RLM_SESSION_DIR"] = previous

        self.addCleanup(restore)
        os.environ["RLM_SESSION_DIR"] = str(artifact_temp.name)






    @async_test
    async def test_a_corrupt_marker_byte_costs_its_own_line_not_the_rehydrate(self) -> None:
        import sys
        from io import StringIO

        from rlm.factory import _runs_dir

        runs = []
        for spec_id, node in (("bootb1", "a"), ("bootb2", "b"), ("bootb3", "c")):
            self.store_machine(
                {"states": [{"id": node, "entry": True, "subagent": "worker"}]},
                spec_id=spec_id,
            )
            self.host.outcomes[node] = {"status": "running"}
            result = await self.start(spec_id)
            run = self.executor._runs[result["run_id"]]
            deadline = time.monotonic() + 30
            while not run.states[node].entries[0].instances:
                assert time.monotonic() < deadline, "the child never admitted"
                await asyncio.sleep(0)
            run.task.cancel()
            self.executor._persist_run(run)
            runs.append(result["run_id"])
        self.host.outcomes = {}
        names = sorted(p.name for p in _runs_dir().glob("*.json"))
        self.assertEqual(len(names), 3)
        middle_run = names[1][: -len(".json")]
        marker = _runs_dir() / f"{middle_run}.persist-failed"
        marker.write_bytes(b"the disk was full: \xff\xfe\n")
        stderr = StringIO()
        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        with patch.object(sys, "stderr", stderr):
            rebooted.rehydrate_registry()
        self.assertEqual(set(rebooted._runs), set(runs))
        self.assertIn("could not persist", stderr.getvalue())

    @async_test
    async def test_the_boot_arm_arms_everything_past_a_corrupt_marker(self) -> None:
        from rlm.factory import _runs_dir

        runs = []
        for spec_id, node in (("bootc1", "a"), ("bootc2", "b"), ("bootc3", "c")):
            self.store_machine(
                {"states": [{"id": node, "entry": True, "subagent": "worker"}]},
                spec_id=spec_id,
            )
            self.host.outcomes[node] = {"status": "running"}
            result = await self.start(spec_id)
            run = self.executor._runs[result["run_id"]]
            deadline = time.monotonic() + 30
            while not run.states[node].entries[0].instances:
                assert time.monotonic() < deadline, "the child never admitted"
                await asyncio.sleep(0)
            run.task.cancel()
            self.executor._persist_run(run)
            runs.append(result["run_id"])
        self.host.outcomes = {}
        names = sorted(p.name for p in _runs_dir().glob("*.json"))
        middle_run = names[1][: -len(".json")]
        (_runs_dir() / f"{middle_run}.persist-failed").write_bytes(b"\xff\n")
        factory_module._BOOT_ARM_TASK = None
        previous = factory_module._DEFAULT_EXECUTOR
        factory_module._DEFAULT_EXECUTOR = None
        try:
            self.assertTrue(factory_module.boot_arm_persisted_runs(), "the arm refused to schedule")
            task = factory_module._BOOT_ARM_TASK
            assert task is not None
            await asyncio.wait([task], timeout=10)
            executor = factory_module._DEFAULT_EXECUTOR
            assert executor is not None
            self.assertEqual(set(executor._runs), set(runs))
        finally:
            factory_module._DEFAULT_EXECUTOR = previous
            factory_module._BOOT_ARM_TASK = None

    @async_test
    async def test_the_rehydrate_surfaces_a_stale_persist_failed_marker(self) -> None:
        import sys
        from io import StringIO

        from rlm.factory import _runs_dir

        self.store_machine(
            {"states": [{"id": "a", "entry": True, "subagent": "worker"}]},
            spec_id="marker",
        )
        self.host.outcomes["a"] = {"status": "running"}
        result = await self.start("marker")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while not run.states["a"].entries[0].instances:
            assert time.monotonic() < deadline, "the child never admitted"
            await asyncio.sleep(0)
        run.task.cancel()
        self.executor._persist_run(run)
        marker = _runs_dir() / f"{run_id}.persist-failed"
        marker.write_text("the disk was full\n", encoding="utf-8")
        stderr = StringIO()
        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        with patch.object(sys, "stderr", stderr):
            rebooted.rehydrate_registry()
        self.assertIn("could not persist", stderr.getvalue())
        self.assertIn("the disk was full", stderr.getvalue())

    @async_test
    async def test_the_arm_door_survives_a_non_object_journal_line(self) -> None:
        from rlm.factory import ADMISSIONS_JOURNAL_SUFFIX, _runs_dir

        runs = []
        for spec_id, node in (("bootarm", "a"), ("bootarm2", "b")):
            self.store_machine(
                {"states": [{"id": node, "entry": True, "subagent": "worker"}]},
                spec_id=spec_id,
            )
            self.host.outcomes[node] = {"status": "running"}
            result = await self.start(spec_id)
            run = self.executor._runs[result["run_id"]]
            deadline = time.monotonic() + 30
            while not run.states[node].entries[0].instances:
                assert time.monotonic() < deadline, "the child never admitted"
                await asyncio.sleep(0)
            run.task.cancel()
            self.executor._persist_run(run)
            runs.append(result["run_id"])
        self.host.outcomes = {}
        names = sorted(p.name for p in _runs_dir().glob("*.json"))
        self.assertEqual(len(names), 2)
        first_run_file = names[0][: -len(".json")]
        journal_path = _runs_dir() / f"{first_run_file}{ADMISSIONS_JOURNAL_SUFFIX}"
        with open(journal_path, "a", encoding="utf-8") as handle:
            handle.write("12345\n")
        factory_module._BOOT_ARM_TASK = None
        previous = factory_module._DEFAULT_EXECUTOR
        factory_module._DEFAULT_EXECUTOR = None
        try:
            status = await rlm_module.rlm.factory.status(runs[0])
            self.assertEqual(status["run_id"], runs[0])
            executor = factory_module._DEFAULT_EXECUTOR
            assert executor is not None
            loaded = [rid for rid in runs if rid in executor._runs]
            self.assertEqual(len(loaded), 2, "the corrupt journal cost the OTHER run")
        finally:
            factory_module._DEFAULT_EXECUTOR = previous
            factory_module._BOOT_ARM_TASK = None

    @async_test
    async def test_a_dead_disk_leaves_a_durable_persist_failed_marker(self) -> None:
        from rlm.factory import _runs_dir

        self.store_machine(
            {"states": [{"id": "a", "entry": True, "subagent": "worker"}]},
            spec_id="disk",
        )
        self.host.outcomes["a"] = {"status": "running"}
        result = await self.start("disk")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while not run.states["a"].entries[0].instances:
            assert time.monotonic() < deadline, "the child never admitted"
            await asyncio.sleep(0)
        run.task.cancel()
        runs_dir = _runs_dir()
        blocker = runs_dir / f".{run_id}.json.tmp"
        blocker.mkdir()
        try:
            run.revision += 1
            self.executor._persist_run(run)
            kinds = [e["kind"] for e in run.events]
            self.assertIn("persist_failed", kinds, "the failure left no ledger row")
            marker = runs_dir / f"{run_id}.persist-failed"
            self.assertTrue(marker.exists(), "the failure left no durable marker")
            shutil.rmtree(blocker)
            self.executor._persist_failed.discard((run_id, "snapshot"))
            self.executor._persist_run(run)
            self.assertFalse((runs_dir / f"{run_id}.persist-failed").exists(), "the marker outlived its failure")
            self.assertTrue((runs_dir / f"{run_id}.json").exists(), "the recovered write did not land")
        finally:
            shutil.rmtree(blocker, ignore_errors=True)

    @async_test
    async def test_a_non_dict_journal_line_costs_one_run_not_the_arm(self) -> None:
        import sys
        from io import StringIO

        from rlm.factory import ADMISSIONS_JOURNAL_SUFFIX, _runs_dir

        runs = []
        for spec_id, node in (("bootd", "a"), ("bootd2", "b")):
            self.store_machine(
                {"states": [{"id": node, "entry": True, "subagent": "worker"}]},
                spec_id=spec_id,
            )
            self.host.outcomes[node] = {"status": "running"}
            result = await self.start(spec_id)
            run = self.executor._runs[result["run_id"]]
            deadline = time.monotonic() + 30
            while not run.states[node].entries[0].instances:
                assert time.monotonic() < deadline, "the child never admitted"
                await asyncio.sleep(0)
            run.task.cancel()
            self.executor._persist_run(run)
            runs.append(result["run_id"])
        self.host.outcomes = {}
        names = sorted(p.name for p in _runs_dir().glob("*.json"))
        self.assertEqual(len(names), 2)
        first_run_file = names[0][: -len(".json")]
        journal_path = _runs_dir() / f"{first_run_file}{ADMISSIONS_JOURNAL_SUFFIX}"
        with open(journal_path, "a", encoding="utf-8") as handle:
            handle.write("12345\n")
        factory_module._BOOT_ARM_TASK = None
        previous = factory_module._DEFAULT_EXECUTOR
        factory_module._DEFAULT_EXECUTOR = None
        stderr = StringIO()
        try:
            armed = factory_module.boot_arm_persisted_runs()
            self.assertTrue(armed, "the boot arm refused to schedule")
            task = factory_module._BOOT_ARM_TASK
            assert task is not None
            with patch.object(sys, "stderr", stderr):
                await asyncio.wait([task], timeout=10)
            executor = factory_module._DEFAULT_EXECUTOR
            assert executor is not None
            loaded = [rid for rid in runs if rid in executor._runs]
            self.assertEqual(len(loaded), 2)
            for rid in loaded:
                rehydrated = executor._runs[rid]
                self.assertIn(rehydrated.state, ("running", "stopped", "done"))
        finally:
            factory_module._DEFAULT_EXECUTOR = previous
            factory_module._BOOT_ARM_TASK = None

    @async_test
    async def test_a_corrupt_journal_line_costs_one_run_not_the_arm(self) -> None:
        import sys
        from io import StringIO

        runs = []
        for spec_id, node in (("bootarm", "a"), ("bootarm2", "b")):
            self.store_machine(
                {"states": [{"id": node, "entry": True, "subagent": "worker"}]},
                spec_id=spec_id,
            )
            self.host.outcomes[node] = {"status": "running"}
            result = await self.start(spec_id)
            run = self.executor._runs[result["run_id"]]
            deadline = time.monotonic() + 30
            while not run.states[node].entries[0].instances:
                assert time.monotonic() < deadline, "the child never admitted"
                await asyncio.sleep(0)
            run.task.cancel()
            self.executor._persist_run(run)
            runs.append(result["run_id"])
        self.host.outcomes = {}
        from rlm.factory import ADMISSIONS_JOURNAL_SUFFIX, _runs_dir

        journal_path = _runs_dir() / f"{runs[0]}{ADMISSIONS_JOURNAL_SUFFIX}"
        with open(journal_path, "a", encoding="utf-8") as handle:
            handle.write(
                json.dumps(
                    {
                        "kind": "batch",
                        "state": "a",
                        "entry": 0,
                        "instances": [],
                        "entries_used": "not-an-int",
                    }
                )
                + "\n"
            )
        factory_module._BOOT_ARM_TASK = None
        previous = factory_module._DEFAULT_EXECUTOR
        factory_module._DEFAULT_EXECUTOR = None
        stderr = StringIO()
        try:
            armed = factory_module.boot_arm_persisted_runs()
            self.assertTrue(armed, "the boot arm refused to schedule")
            task = factory_module._BOOT_ARM_TASK
            assert task is not None
            with patch.object(sys, "stderr", stderr):
                await asyncio.wait([task], timeout=10)
            executor = factory_module._DEFAULT_EXECUTOR
            assert executor is not None
            self.assertIn(runs[1], executor._runs)
            self.assertNotIn(runs[0], executor._runs)
            self.assertIsNotNone(executor._runs[runs[1]].task)
            self.assertIn("is unreadable", stderr.getvalue())
        finally:
            factory_module._DEFAULT_EXECUTOR = previous
            factory_module._BOOT_ARM_TASK = None

    @async_test
    async def test_the_real_kernel_arms_persisted_runs_at_boot(self) -> None:
        import sys
        import tempfile

        from rlm.harness import HarnessState

        agent_dir = Path(tempfile.mkdtemp(prefix="r1-boot-agent-"))
        session_dir = Path(tempfile.mkdtemp(prefix="r1-boot-session-"))
        (agent_dir / "settings.json").write_text(json.dumps({"factory": {"enabled": True}}))
        os.environ["PRIME_AGENT_CODING_AGENT_DIR"] = str(agent_dir)
        os.environ["RLM_SESSION_DIR"] = str(session_dir)
        harness = HarnessState(session_dir / "harness_state.json")
        harness.create_subagent("Worker", "Do the work.", id="worker")
        harness.create_factory(
            "Factory", "content", id="sw",
            machine={
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                ],
                "transitions": [{"from": "a", "to": "b"}],
            },
        )
        host = FakeHost(clock=self.clock)
        host.advance_per_run = 0.0
        host.outcomes["b"] = {"status": "running"}
        rlm_module.host_request = host
        executor = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=harness)
        factory_module._DEFAULT_EXECUTOR = executor
        try:
            result = await executor.run("sw")
            run_id = result["run_id"]
            run = executor._runs[run_id]
            deadline = time.monotonic() + 30
            while True:
                if run.states["b"].entries:
                    break
                assert time.monotonic() < deadline, "b never entered"
                await asyncio.sleep(0)
            snapshot = session_dir / "factory-runs" / f"{run_id}.json"
            self.assertTrue(snapshot.exists(), "no snapshot persisted")
            frozen = snapshot.read_text()
            run.task.cancel()
        finally:
            factory_module._DEFAULT_EXECUTOR = None
            rlm_module.host_request = self.host
        env = {
            **{k: v for k, v in os.environ.items() if k.upper().startswith("RLM_")},
            "PRIME_AGENT_CODING_AGENT_DIR": str(agent_dir),
            "RLM_SESSION_DIR": str(session_dir),
            "RLM_HARNESS_STATE_DIR": str(session_dir),
            "PATH": os.environ.get("PATH", ""),
            "PYTHONPATH": str(Path(__file__).resolve().parent.parent / "src"),
        }
        proc = subprocess.Popen(
            [sys.executable, "-m", "rlm.repl"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            cwd=str(session_dir),
            text=True,
            bufsize=1,
        )

        answered: list[str] = []

        async def read_frame() -> dict[str, Any]:
            while True:
                line = await asyncio.to_thread(proc.stdout.readline)
                if not line:
                    raise RuntimeError(f"kernel stdout closed: {proc.stderr.read()[:500]}")
                frame = json.loads(line)
                if frame.get("event") == "host_request":
                    data = frame.get("data") or {}
                    answered.append(str(data.get("type")))
                    reply_data: dict[str, Any] = {}
                    if data.get("type") == "rlm.collect":
                        targets = data.get("targets", [])
                        reply_data = {
                            "results": [
                                {
                                    "rlm_child_id": target,
                                    "session_name": f"child-{target[-4:]}",
                                    "session_dir": f"/tmp/{target}",
                                    "status": "done",
                                    "settled": True,
                                    "tool_use_count": 1,
                                    "duration_ms": 5,
                                    "answer_text": "boot arm collected me",
                                }
                                for target in targets
                            ]
                        }
                    elif data.get("type") == "rlm.list_subagents":
                        reply_data = {"subagents": []}
                    proc.stdin.write(
                        json.dumps(
                            {"type": "host_reply", "id": frame["id"],
                             "data": {"status": "ok", "result": reply_data}}
                        )
                        + "\n"
                    )
                    proc.stdin.flush()
                    continue
                return frame

        try:
            ready = await read_frame()
            self.assertEqual(ready.get("event"), "ready")

            async def drain_frames() -> None:
                while not drained.is_set():
                    await read_frame()

            drained = asyncio.Event()
            drain_task = asyncio.get_running_loop().create_task(drain_frames())
            await asyncio.sleep(4)
            self.assertTrue(snapshot.exists(), "the run snapshot vanished before any release")
            self.assertEqual(
                snapshot.read_text(),
                frozen,
                "the boot armed the persisted run before any execute or proven restore",
            )

            proc.stdin.write(json.dumps({"type": "execute", "id": "release", "code": "1 + 1"}) + "\n")
            proc.stdin.flush()
            moved = False
            retired = False
            try:
                for _ in range(300):
                    await asyncio.sleep(0.05)
                    if not snapshot.exists():
                        moved, retired = True, True
                        break
                    if snapshot.read_text() != frozen:
                        moved = True
                        break
                    if proc.poll() is not None:
                        break
            finally:
                drained.set()
                drain_task.cancel()
            proc.stdin.write(json.dumps({"type": "shutdown", "id": "bye"}) + "\n")
            proc.stdin.flush()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
            kernel_stderr = proc.stderr.read()[-500:] if proc.stderr else ""
            self.assertTrue(
                moved,
                f"the execute never released the persisted run's arm; answered: {answered}; kernel stderr: {kernel_stderr!r}",
            )
            if retired:
                return  # the run finalized and retired its snapshot
            arm_state = json.loads(snapshot.read_text())
            self.assertNotEqual(arm_state["state"], "running", "the run never advanced after the execute released the arm")
        finally:
            pass

    @async_test
    async def test_a_suspend_does_not_charge_the_budget(self) -> None:
        self.store_machine(
            {
                "run": {"budget_ms": 60_000},
                "states": [{"id": "a", "entry": True, "subagent": "worker"}],
            },
            spec_id="clock",
        )
        self.host.outcomes["a"] = {"status": "error", "error": "boom"}
        result = await self.start("clock")
        run = self.executor._runs[result["run_id"]]
        run_id = result["run_id"]
        deadline = time.monotonic() + 30
        while True:
            if run.state == "paused":
                break
            assert time.monotonic() < deadline, "the run never paused"
            await asyncio.sleep(0)
        # The paused run persisted its snapshot (with the clock pair).
        self.executor._persist_run(run)
        from rlm.factory import _runs_dir

        snapshot_path = _runs_dir() / f"{run_id}.json"
        snapshot = json.loads(snapshot_path.read_text())
        snapshot_mono = snapshot["clock"]["mono"]
        # The suspend shape at rehydrate: the wall clock reads 7200s
        # ahead of the snapshot's wall, but the new monotonic base sits
        # only 1s past the snapshot's mono (the clock paused through the
        # sleep). The wall pair is crafted: the real wall walked 7200s
        # since the snapshot moment.
        snapshot["clock"]["wall"] = time.time() - 7200.0
        snapshot_path.write_text(json.dumps(snapshot))
        resumed = FactoryExecutor(
            now=FakeClock(snapshot_mono + 1.0), sleep=self.sleeps, harness=self.harness
        )
        resumed.rehydrate_registry()
        rehydrated = resumed._runs[run_id]
        self.assertIsNotNone(rehydrated)
        self.assertAlmostEqual(rehydrated.started_at, snapshot["started_at"], delta=1.0)
        self.assertFalse(resumed._run_budget_exceeded(rehydrated), "a suspend charged the run budget")

    @async_test
    async def test_status_elapsed_excludes_paused_time(self) -> None:
        self.store_machine(
            {
                "run": {"budget_ms": 60_000},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker", "failure_policy": "escalate"},
                    {"id": "b", "subagent": "worker"},
                ],
                "transitions": [{"from": "a", "to": "b"}],
            },
        )
        self.host.outcomes["a"] = {"status": "error", "error": "needs the owner"}
        result = await self.start()
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while True:
            if run.state == "paused":
                break
            assert time.monotonic() < deadline, "the run never paused"
            await asyncio.sleep(0)
        self.clock.advance(7200.0)
        status = await rlm_module.rlm.factory.status(run_id)
        self.assertLess(status["elapsed_ms"], 60_000, "a long pause reads as elapsed budget")


class FactoryRegistryCorruptionTest(_ExecutorTestCase):

    def setUp(self) -> None:
        super().setUp()
        artifact_temp = TemporaryDirectory()
        self.addCleanup(artifact_temp.cleanup)
        previous = os.environ.get("RLM_SESSION_DIR")

        def restore() -> None:
            if previous is None:
                os.environ.pop("RLM_SESSION_DIR", None)
            else:
                os.environ["RLM_SESSION_DIR"] = previous

        self.addCleanup(restore)
        os.environ["RLM_SESSION_DIR"] = str(artifact_temp.name)
        self.artifacts = Path(artifact_temp.name)

    def _runs_dir(self) -> Path:
        from rlm.factory import _runs_dir

        directory = _runs_dir()
        assert directory is not None
        return directory

    async def _three_paused_runs(self) -> tuple[str, str, str]:
        runs = []
        for spec_id, node in (("bootp1", "a"), ("bootp2", "b"), ("bootp3", "c")):
            self.store_machine(
                {"states": [{"id": node, "entry": True, "subagent": "worker"}]},
                spec_id=spec_id,
            )
            self.host.outcomes[node] = {"status": "running"}
            result = await self.start(spec_id)
            run = self.executor._runs[result["run_id"]]
            deadline = time.monotonic() + 30
            while not run.states[node].entries[0].instances:
                assert time.monotonic() < deadline, "the child never admitted"
                await asyncio.sleep(0)
            run.task.cancel()
            self.executor._persist_run(run)
            runs.append(result["run_id"])
        self.host.outcomes = {}
        return runs[0], runs[1], runs[2]

    def _fresh(self) -> FactoryExecutor:
        return FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)


    @async_test
    async def test_a_lone_lost_run_names_the_loss_at_boot(self) -> None:
        import sys
        from io import StringIO

        from rlm.factory import _runs_dir_snapshots

        self.store_machine(
            {"states": [{"id": "a", "entry": True, "subagent": "worker"}]},
            spec_id="lone",
        )
        self.host.outcomes["a"] = {"status": "running"}
        result = await self.start("lone")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while not run.states["a"].entries[0].instances:
            assert time.monotonic() < deadline, "the child never admitted"
            await asyncio.sleep(0)
        run.task.cancel()
        blocker = self._runs_dir() / f".{run_id}.json.tmp"
        blocker.mkdir()
        for suffix in (".json", ".admissions.jsonl"):
            (self._runs_dir() / f"{run_id}{suffix}").unlink(missing_ok=True)
        run.revision += 1
        self.executor._persist_run(run)
        self.host.outcomes = {}
        self.assertTrue(_runs_dir_snapshots(), "the boot gate stayed closed on a lone marker")
        factory_module._BOOT_ARM_TASK = None
        previous = factory_module._DEFAULT_EXECUTOR
        factory_module._DEFAULT_EXECUTOR = None
        captured = StringIO()
        try:
            self.assertTrue(factory_module.boot_arm_persisted_runs(), "the arm refused to schedule")
            task = factory_module._BOOT_ARM_TASK
            assert task is not None
            with patch.object(sys, "stderr", captured):
                await asyncio.wait([task], timeout=10)
            self.assertIn("could not write its first registry snapshot", captured.getvalue())
        finally:
            factory_module._DEFAULT_EXECUTOR = previous
            factory_module._BOOT_ARM_TASK = None
            shutil.rmtree(blocker, ignore_errors=True)

    def test_the_loss_line_survives_an_undecodable_marker_name(self) -> None:
        import sys
        from io import StringIO

        from rlm.factory import _shown

        undecodable_name = "\udcb5 lone.json"
        _shown(undecodable_name).encode("utf-8")
        self.assertIn("lone.json", _shown(undecodable_name))
        with self.assertRaises(UnicodeEncodeError):
            undecodable_name.encode("utf-8")

    @async_test
    async def test_a_scan_stat_fault_costs_nothing(self) -> None:
        import errno

        first, middle, last = await self._three_paused_runs()
        (self._runs_dir() / f"{middle}.persist-failed").write_text("x\n", encoding="utf-8")
        real_exists = Path.exists

        def exists(path: Path) -> bool:
            if path.name == f"{middle}.json":
                raise OSError(errno.EIO, "Input/output error", str(path))
            return real_exists(path)

        import sys
        from io import StringIO

        captured = StringIO()
        rebooted = self._fresh()
        with patch.object(Path, "exists", exists), patch.object(sys, "stderr", captured):
            rebooted.rehydrate_registry()
        self.assertEqual(set(rebooted._runs), {first, middle, last})

    def test_an_unlistable_runs_dir_names_the_loss(self) -> None:
        import sys
        from io import StringIO

        captured = StringIO()
        rebooted = self._fresh()
        with patch.object(sys.modules["os"], "listdir", side_effect=OSError(5, "Input/output error")), \
                patch.object(sys, "stderr", captured):
            rebooted.rehydrate_registry()
        self.assertIn("could not be read", captured.getvalue())



    @async_test
    async def test_the_graph_guard_prints_once_per_run_per_boot(self) -> None:
        import sys
        from io import StringIO

        first, _, last = await self._three_paused_runs()
        self.store_machine(
            {
                "states": [state("p", entry=True), state("q"), state("r")],
                "transitions": [{"from": "p", "to": "q"}, {"from": "q", "to": "r"}],
            },
            spec_id="chainr3",
        )
        self.host.outcomes["r"] = {"status": "running"}
        result = await self.start("chainr3")
        chained = result["run_id"]
        run = self.executor._runs[chained]
        deadline = time.monotonic() + 30
        while run.transitions_fired < 2 or not run.states["r"].entries:
            assert time.monotonic() < deadline, "the chain never ran"
            await asyncio.sleep(0)
        run.task.cancel()
        self.executor._persist_run(run)
        self.host.outcomes = {}
        snapshot = self._runs_dir() / f"{chained}.json"
        raw = snapshot.read_bytes()
        at = raw.index(b'"kind": "transition_fired"') if b'"kind": "transition_fired"' in raw else raw.index(b'"kind":"transition_fired"')
        seq_at = raw.rindex(b'"seq"', 0, at)
        snapshot.write_bytes(raw[:seq_at] + b'"sep"' + raw[seq_at + 5:])
        captured = StringIO()
        rebooted = self._fresh()
        rebooted.rehydrate_registry()
        with patch.object(sys, "stderr", captured):
            for _ in range(5):
                rebooted.graph()
        line = "cannot render in the factory"
        self.assertEqual(captured.getvalue().count(line), 1, "the guard printed per poll")




    def test_the_lane_belt_refuses_a_lone_surrogate_frame(self) -> None:
        from rlm.factory import _cap_factory_frame

        frame = {"status": "ok", "result": {"runs": [{"runId": "x", "label": "\udc55"}]}}
        _cap_factory_frame(frame)
        self.assertEqual(frame["status"], "error")
        self.assertIn("lone surrogate", frame["reason"])
        clean = {"status": "ok", "result": {"runs": [{"runId": "x", "label": "fine"}]}}
        _cap_factory_frame(clean)
        self.assertEqual(clean["status"], "ok")
        key_frame = {"status": "ok", "result": {"runs": [{"\udc55key": "v"}]}}
        _cap_factory_frame(key_frame)
        self.assertEqual(key_frame["status"], "error", "the belt skipped a KEY")

    def test_the_cleaner_survives_deep_legal_json(self) -> None:
        from rlm.factory import _clean_surrogates

        deep = json.loads("[" * 500 + "1" + "]" * 500)
        self.assertIs(_clean_surrogates(deep), deep)

    def test_a_surrogate_snapshot_name_prints_safe_at_the_site(self) -> None:
        import sys
        from io import StringIO

        undecodable = "\udcb5 lone.json"
        captured = StringIO()
        with patch.object(sys.modules["os"], "listdir", return_value=[undecodable]), \
                patch.object(sys, "stderr", captured):
            from rlm.factory import FactoryExecutor
            executor = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
            executor.rehydrate_registry()
        line = captured.getvalue()
        self.assertIn("is unreadable", line)
        line.encode("utf-8")  # the site's print is protocol-safe


    @async_test
    async def test_a_childs_surrogate_json_output_binds_clean_at_the_decode_point(self) -> None:
        machine = {
            "states": [
                {
                    "id": "a",
                    "entry": True,
                    "subagent": "worker",
                    "outputs": [{"name": "sizes", "type": "json"}],
                },
                {
                    "id": "b",
                    "subagent": {"prompt": "Summarize the sizes."},
                    "inputs": [{"name": "sizes", "type": "json", "from": "a.sizes"}],
                    "outputs": [{"name": "summary", "type": "text"}],
                    "emit": {"outputs": [{"name": "summary", "type": "text"}], "records": {}},
                },
            ],
            "transitions": [{"from": "a", "to": "b"}],
        }
        key_answer = (
            "Sizes per file.\n```json\n"
            + json.dumps({"sizes": {"report\udcb5.txt": 1234, "notes.txt": 7}})
            + "\n```"
        )
        self.host.outcomes["a"] = {"status": "done", "answer": key_answer}
        self.host.outcomes["b"] = {"status": "running"}
        self.store_machine(machine, spec_id="decodepoint")
        result = await self.start("decodepoint")
        run = self.executor._runs[result["run_id"]]
        deadline = time.monotonic() + 30
        while not self.host.spawn_calls("b"):
            assert time.monotonic() < deadline, "b never spawned"
            await asyncio.sleep(0)
        run.task.cancel()
        from rlm.factory import _frame_has_lone_surrogate

        b_payload = self.host.spawn_calls("b")[0]
        self.assertFalse(
            _frame_has_lone_surrogate(b_payload),
            "a lone surrogate key rode the contract inputs into the rlm.run frame",
        )

    @async_test
    async def test_a_flipped_emoji_bit_costs_its_own_line_not_the_protocol(self) -> None:
        import sys
        from io import StringIO

        first, middle, last = await self._three_paused_runs()
        snapshot = self._runs_dir() / f"{middle}.json"
        payload = json.loads(snapshot.read_text(encoding="utf-8"))
        payload["name"] = "review 🚀 sweep"
        raw = json.dumps(payload)
        flipped = raw.replace("\\ud83d\\ude80", "\\ud83d|\\ude80", 1)
        snapshot.write_text(flipped, encoding="utf-8")
        captured = StringIO()
        rebooted = self._fresh()
        with patch.object(sys, "stderr", captured):
            rebooted.rehydrate_registry()
        self.assertEqual(set(rebooted._runs), {first, middle, last})
        status = await rebooted.status(middle)
        def _has_lone(value: Any) -> bool:
            if isinstance(value, str):
                return any(0xD800 <= ord(ch) <= 0xDFFF for ch in value)
            if isinstance(value, list):
                return any(_has_lone(item) for item in value)
            if isinstance(value, dict):
                return any(_has_lone(item) for item in value.values())
            return False

        self.assertFalse(_has_lone(status), "a lone surrogate survived the decode point")

    @async_test
    async def test_a_childs_lone_surrogate_output_binds_safely(self) -> None:
        from rlm.factory import _clean_surrogates, _frame_has_lone_surrogate

        dirty = {"\udc55finding": "cut mid \ud83d emoji"}
        self.assertTrue(_frame_has_lone_surrogate(dirty), "the belt must see the dirty shape")
        value = _clean_surrogates(dirty)
        self.assertFalse(_frame_has_lone_surrogate(value), "a lone surrogate survived the decode point (key or value)")
        self.assertIn("\\udc55finding", value, "the key rendered as escape text")

    @async_test
    async def test_an_unlistable_runs_dir_names_the_loss_at_boot(self) -> None:
        import sys
        from io import StringIO

        from rlm.factory import _runs_dir_snapshots

        captured = StringIO()
        with patch.object(sys.modules["os"], "listdir", side_effect=OSError(5, "Input/output error")):
            with patch.object(sys, "stderr", captured):
                self.assertTrue(_runs_dir_snapshots(), "the gate stayed closed on a listing fault")

    def test_the_arm_guard_row_reads_the_error_key(self) -> None:
        src_text = factory_module.__dict__.get("__file__") or __import__("inspect").getsourcefile(factory_module)
        src_text = open(src_text, encoding="utf-8").read()
        guard_at = src_text.find("could not be re-armed after a kernel")
        self.assertNotEqual(guard_at, -1, "the arm guard's row is gone")
        row_block = src_text[max(0, guard_at - 500):guard_at]
        self.assertIn('"error":', row_block)
        self.assertNotIn('"detail":', row_block)


    @async_test
    async def test_the_journal_replay_cleans_a_pending_batch(self) -> None:
        import sys
        from io import StringIO

        from rlm.factory import ADMISSIONS_JOURNAL_SUFFIX, _runs_dir

        self.store_machine(
            {"states": [{"id": "a", "entry": True, "subagent": "worker"}]},
            spec_id="replay",
        )
        self.host.outcomes["a"] = {"status": "running"}
        result = await self.start("replay")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while not run.states["a"].entries[0].instances:
            assert time.monotonic() < deadline, "the child never admitted"
            await asyncio.sleep(0)
        run.task.cancel()
        self.executor._persist_run(run)
        journal = _runs_dir() / f"{run_id}{ADMISSIONS_JOURNAL_SUFFIX}"
        row = json.dumps(
            {
                "kind": "batch",
                "state": "a",
                "entry": 0,
                "instances": [
                    {"index": 1, "status": "pending", "prompt": "plan \ud83d|\ude80 now"}
                ],
                "entries_used": 1,
            }
        )
        with open(journal, "a", encoding="utf-8") as handle:
            handle.write(row + "\n")
        self.host.outcomes = {}
        captured = StringIO()
        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        with patch.object(sys, "stderr", captured):
            rebooted.rehydrate_registry()
        reread = rebooted._runs[run_id]
        from rlm.factory import _frame_has_lone_surrogate

        for st in reread.states.values():
            for entry in st.entries:
                for inst in entry.instances:
                    self.assertFalse(
                        _frame_has_lone_surrogate(inst.prompt),
                        "a lone surrogate rode the replayed batch",
                    )

    def test_a_python_states_surrogate_output_binds_clean(self) -> None:
        from rlm.factory import _frame_has_lone_surrogate, _python_outputs

        spec = {"outputs": [{"name": "plan", "type": "text"}]}
        stdout = json.dumps({"plan": "go \ud83d|\ude80 now"})
        outputs = _python_outputs(spec, stdout)
        self.assertIsInstance(outputs, dict)
        self.assertFalse(_frame_has_lone_surrogate(outputs), "the python outputs rode the surrogate")

    @async_test
    async def test_a_marker_stat_error_costs_its_own_line(self) -> None:
        import errno
        import pathlib

        first, middle, last = await self._three_paused_runs()
        marker = self._runs_dir() / f"{middle}.persist-failed"
        marker.write_text("x\n", encoding="utf-8")

        real_exists = pathlib.Path.exists

        def exists(path: pathlib.Path) -> bool:
            if path.name == f"{middle}.persist-failed":
                raise OSError(errno.EIO, "Input/output error", str(path))
            return real_exists(path)

        import sys
        from io import StringIO

        captured = StringIO()
        rebooted = self._fresh()
        with patch.object(pathlib.Path, "exists", exists), patch.object(sys, "stderr", captured):
            rebooted.rehydrate_registry()
        self.assertEqual(set(rebooted._runs), {first, middle, last})
        self.assertIn("(the marker's text is unreadable)", captured.getvalue())

    @async_test
    async def test_an_unhashable_run_id_costs_its_run_alone(self) -> None:
        import sys
        from io import StringIO

        first, middle, last = await self._three_paused_runs()
        snapshot = self._runs_dir() / f"{middle}.json"
        payload = json.loads(snapshot.read_text(encoding="utf-8"))
        payload["run_id"] = ["x"]
        snapshot.write_text(json.dumps(payload), encoding="utf-8")
        captured = StringIO()
        rebooted = self._fresh()
        with patch.object(sys, "stderr", captured):
            rebooted.rehydrate_registry()
        self.assertEqual(set(rebooted._runs), {first, last})
        self.assertIn(f"factory run snapshot {middle}.json is unreadable", captured.getvalue())

    @async_test
    async def test_a_flipped_order_bit_costs_its_run_alone(self) -> None:
        import sys
        from io import StringIO

        first, middle, last = await self._three_paused_runs()
        snapshot = self._runs_dir() / f"{middle}.json"
        payload = json.loads(snapshot.read_text(encoding="utf-8"))
        payload["order"] = ["not-a-state"]
        snapshot.write_text(json.dumps(payload), encoding="utf-8")
        captured = StringIO()
        factory_module._BOOT_ARM_TASK = None
        previous = factory_module._DEFAULT_EXECUTOR
        factory_module._DEFAULT_EXECUTOR = None
        try:
            with patch.object(sys, "stderr", captured):
                self.assertTrue(factory_module.boot_arm_persisted_runs())
                await factory_module._BOOT_ARM_TASK
            armed = factory_module._DEFAULT_EXECUTOR
            assert armed is not None
            self.assertNotIn("factory boot arm failed", captured.getvalue())
            self.assertNotIn(middle, armed._runs)
            self.assertIn(f"factory run snapshot {middle}.json is unreadable", captured.getvalue())
            for rid in (first, last):
                self.assertIsNotNone(armed._runs[rid].task, f"{rid} not armed")
            graph = armed.graph()
            self.assertTrue({first, last} <= {row["run_id"] for row in graph["runs"]})
            lane = await armed.activity({"action": "graph"})
            self.assertTrue({first, last} <= {row["runId"] for row in lane["runs"]})
        finally:
            for run in (factory_module._DEFAULT_EXECUTOR or self.executor)._runs.values():
                if run.task is not None:
                    run.task.cancel()
            factory_module._DEFAULT_EXECUTOR = previous
            factory_module._BOOT_ARM_TASK = None

    @async_test
    async def test_a_flipped_event_key_bit_costs_its_run_alone(self) -> None:
        import sys
        from io import StringIO

        first, _, last = await self._three_paused_runs()
        self.store_machine(
            {
                "states": [state("p", entry=True), state("q"), state("r")],
                "transitions": [{"from": "p", "to": "q"}, {"from": "q", "to": "r"}],
            },
            spec_id="chain",
        )
        self.host.outcomes["r"] = {"status": "running"}
        result = await self.start("chain")
        chained = result["run_id"]
        run = self.executor._runs[chained]
        deadline = time.monotonic() + 30
        while run.transitions_fired < 2 or not run.states["r"].entries:
            assert time.monotonic() < deadline, "the chain never ran"
            await asyncio.sleep(0)
        run.task.cancel()
        self.executor._persist_run(run)
        self.host.outcomes = {}
        snapshot = self._runs_dir() / f"{chained}.json"
        raw = snapshot.read_bytes()
        at = raw.index(b'"kind": "transition_fired"') if b'"kind": "transition_fired"' in raw else raw.index(b'"kind":"transition_fired"')
        seq_at = raw.rindex(b'"seq"', 0, at)
        snapshot.write_bytes(raw[:seq_at] + b'"sep"' + raw[seq_at + 5:])
        captured = StringIO()
        rebooted = self._fresh()
        rebooted.rehydrate_registry()
        with patch.object(sys, "stderr", captured):
            graph = rebooted.graph()
        self.assertIn(first, {row["run_id"] for row in graph["runs"]})
        self.assertIn(last, {row["run_id"] for row in graph["runs"]})

    @async_test
    async def test_a_stray_json_copy_does_not_shadow_the_live_snapshot(self) -> None:
        import sys
        from io import StringIO

        first, middle, last = await self._three_paused_runs()
        snapshot = self._runs_dir() / f"{middle}.json"
        payload = json.loads(snapshot.read_text(encoding="utf-8"))
        payload["name"] = "STALE-COPY"
        (self._runs_dir() / "zz-backup.json").write_text(json.dumps(payload), encoding="utf-8")
        captured = StringIO()
        rebooted = self._fresh()
        with patch.object(sys, "stderr", captured):
            rebooted.rehydrate_registry()
        self.assertEqual(set(rebooted._runs), {first, middle, last})
        self.assertNotEqual(rebooted._runs[middle].name, "STALE-COPY")
        self.assertIn("zz-backup.json is unreadable", captured.getvalue())

    @async_test
    async def test_the_belt_names_an_unreadable_marker(self) -> None:
        import sys
        from io import StringIO

        first, middle, last = await self._three_paused_runs()
        marker = self._runs_dir() / f"{middle}.persist-failed"
        marker.mkdir()
        self.addCleanup(lambda: shutil.rmtree(marker, ignore_errors=True))
        captured = StringIO()
        rebooted = self._fresh()
        with patch.object(sys, "stderr", captured):
            rebooted.rehydrate_registry()
        self.assertEqual(set(rebooted._runs), {first, middle, last})
        self.assertIn("(the marker's text is unreadable)", captured.getvalue())

    @async_test
    async def test_a_first_write_failure_names_the_lost_run(self) -> None:
        import sys
        from io import StringIO

        self.store_machine(
            {"states": [{"id": "a", "entry": True, "subagent": "worker"}]},
            spec_id="firstwrite",
        )
        self.host.outcomes["a"] = {"status": "running"}
        result = await self.start("firstwrite")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while not run.states["a"].entries[0].instances:
            assert time.monotonic() < deadline, "the child never admitted"
            await asyncio.sleep(0)
        run.task.cancel()
        blocker = self._runs_dir() / f".{run_id}.json.tmp"
        blocker.mkdir()
        for suffix in (".json", ".admissions.jsonl"):
            path = self._runs_dir() / f"{run_id}{suffix}"
            path.unlink(missing_ok=True)
        run.revision += 1
        self.executor._persist_run(run)
        self.host.outcomes = {}
        captured = StringIO()
        rebooted = self._fresh()
        with patch.object(sys, "stderr", captured):
            rebooted.rehydrate_registry()
        self.assertNotIn(run_id, rebooted._runs)
        self.assertIn("could not write its first registry snapshot", captured.getvalue())
        shutil.rmtree(blocker, ignore_errors=True)


class FactoryCrossLanePauseBudgetTest(_ExecutorTestCase):

    @async_test
    async def test_a_max_transitions_pause_excludes_its_wait_from_the_budget(self) -> None:
        self.store_machine(
            {
                "run": {"max_transitions": 1, "budget_ms": 60_000},
                "states": [
                    {"id": "a", "entry": True, "subagent": "worker"},
                    {"id": "b", "subagent": "worker"},
                    {"id": "c", "subagent": "worker"},
                ],
                "transitions": [{"from": "a", "to": "b"}, {"from": "a", "to": "c"}],
            },
            spec_id="r3a",
        )
        result = await self.start("r3a")
        run = self.executor._runs[result["run_id"]]
        deadline = time.monotonic() + 30
        while True:
            if run.state == "paused":
                break
            assert time.monotonic() < deadline, "the run never paused"
            await asyncio.sleep(0)
        self.assertEqual(run.pause_reason, "max_transitions exceeded")
        self.assertIsNotNone(run.pause_started_at, "the pause was never marked")
        self.clock.advance(7_200.0)
        await rlm_module.rlm.factory.resume(result["run_id"])
        deadline = time.monotonic() + 30
        while True:
            if run.state in ("done", "failed", "paused", "stopped"):
                break
            assert time.monotonic() < deadline, "the run never settled"
            await asyncio.sleep(0)
        self.assertEqual(run.state, "done")


class FactoryRunTombstoneTest(_ExecutorTestCase):

    def setUp(self) -> None:
        super().setUp()
        artifact_temp = TemporaryDirectory()
        self.addCleanup(artifact_temp.cleanup)
        previous = os.environ.get("RLM_SESSION_DIR")

        def restore() -> None:
            if previous is None:
                os.environ.pop("RLM_SESSION_DIR", None)
            else:
                os.environ["RLM_SESSION_DIR"] = previous

        self.addCleanup(restore)
        os.environ["RLM_SESSION_DIR"] = str(artifact_temp.name)
        self.artifacts = Path(artifact_temp.name)

    def _runs_dir(self) -> Path:
        from rlm.factory import _runs_dir

        directory = _runs_dir()
        assert directory is not None
        return directory

    @async_test
    async def test_a_terminal_run_answers_its_tombstone_after_a_restart(self) -> None:
        self.store_machine(
            {"states": [{"id": "a", "entry": True, "subagent": "worker"}]},
            spec_id="tomb",
        )
        self.host.outcomes["a"] = {"status": "done", "answer": "ok"}
        result = await self.start("tomb")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while True:
            if run.state == "done":
                break
            assert time.monotonic() < deadline, "the run never finished"
            await asyncio.sleep(0)
        runs_dir = self.artifacts / "factory-runs"
        self.assertFalse((runs_dir / f"{run_id}.json").exists())
        ledger = runs_dir / "retired.jsonl"
        self.assertTrue(ledger.exists(), "the terminal run left no tombstone")
        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        rebooted.rehydrate_registry()
        self.assertNotIn(run_id, rebooted._runs)
        status = await rebooted.status(run_id)
        self.assertEqual(status["run_id"], run_id)
        self.assertEqual(status["state"], "done")
        self.assertTrue(status["retired"], "status did not answer the tombstone")
        with self.assertRaises(ValueError):
            await rebooted.status("no-such-run")

    @async_test
    async def test_a_stopped_run_tombstones_its_reason(self) -> None:
        self.store_machine(
            {"states": [{"id": "a", "entry": True, "subagent": "worker"}]},
            spec_id="tomb2",
        )
        self.host.outcomes["a"] = {"status": "running"}
        result = await self.start("tomb2")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while not run.states["a"].entries:
            assert time.monotonic() < deadline, "the run never started"
            await asyncio.sleep(0)
        await rlm_module.rlm.factory.stop(run_id)
        deadline = time.monotonic() + 30
        while True:
            if run.state == "stopped":
                break
            assert time.monotonic() < deadline, "the run never stopped"
            await asyncio.sleep(0)
        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        rebooted.rehydrate_registry()
        status = await rebooted.status(run_id)
        self.assertEqual(status["state"], "stopped")
        self.assertTrue(status["retired"])

    @async_test
    async def test_the_retired_ledger_stays_bounded_and_answers_the_latest(self) -> None:
        from rlm.factory import RETIRED_RUNS_READ_LIMIT

        self.store_machine(
            {"states": [{"id": "a", "entry": True, "subagent": "worker"}]},
            spec_id="ledger",
        )
        self.host.outcomes["a"] = {"status": "done", "answer": "ok"}
        result = await self.start("ledger")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while True:
            if run.state == "done":
                break
            assert time.monotonic() < deadline, "the run never finished"
            await asyncio.sleep(0)
        for i in range(RETIRED_RUNS_READ_LIMIT + 50):
            self.executor._retire_run_files(run, self.artifacts / "factory-runs")
        ledger = (self.artifacts / "factory-runs" / "retired.jsonl").read_text(encoding="utf-8")
        line_count = len([line for line in ledger.splitlines() if line.strip()])
        self.assertLessEqual(line_count, RETIRED_RUNS_READ_LIMIT, "the ledger grew past its window")
        await rlm_module.rlm.factory.stop(run_id)
        deadline = time.monotonic() + 30
        while True:
            if run.state == "stopped":
                break
            assert time.monotonic() < deadline, "the run never stopped"
            await asyncio.sleep(0)
        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        status = await rebooted.status(run_id)
        self.assertEqual(status["state"], "stopped", "the trailing tombstone must win")
        self.assertTrue(status["retired"])

    @async_test
    async def test_a_corrupt_ledger_byte_never_kills_the_retire_path(self) -> None:
        self.store_machine(
            {"states": [{"id": "a", "entry": True, "subagent": "worker"}]},
            spec_id="utf8",
        )
        self.host.outcomes["a"] = {"status": "done", "answer": "ok"}
        result = await self.start("utf8")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while True:
            if run.state == "done":
                break
            assert time.monotonic() < deadline, "the run never finished"
            await asyncio.sleep(0)
        ledger = self.artifacts / "factory-runs" / "retired.jsonl"
        ledger.write_bytes(b'{"run_id": "seed", "state": "done"}\n\xff\xfe\n')
        self.executor._retire_run_files(run, self.artifacts / "factory-runs")
        text = ledger.read_text(encoding="utf-8", errors="replace")
        self.assertIn(run_id, text, "the retire crashed or lost the tombstone")

    def test_a_midwrite_fault_keeps_the_prior_tombstones(self) -> None:
        import unittest.mock as mock_mod

        ledger = self.artifacts / "factory-runs" / "retired.jsonl"
        ledger.parent.mkdir(parents=True, exist_ok=True)
        ledger.write_text(
            "\n".join(json.dumps({"run_id": f"r{i}", "state": "done"}) for i in range(5)) + "\n",
            encoding="utf-8",
        )
        run = FactoryRun(run_id="r9", spec_id="s", name=None, machine={"states": [], "transitions": []})
        with mock_mod.patch("rlm.factory.os.replace", side_effect=OSError("disk full")):
            self.executor._retire_run_files(run, self.artifacts / "factory-runs")
        text = ledger.read_text(encoding="utf-8")
        self.assertEqual(len([l for l in text.splitlines() if l.strip()]), 5,
                         "the mid-write fault wiped the prior tombstones")

    @async_test
    async def test_a_finished_run_whose_marker_outlived_it_is_not_called_lost(self) -> None:
        import sys
        from io import StringIO

        self.store_machine(
            {"states": [{"id": "a", "entry": True, "subagent": "worker"}]},
            spec_id="outlived",
        )
        self.host.outcomes["a"] = {"status": "done", "answer": "ok"}
        result = await self.start("outlived")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while True:
            if run.state == "done":
                break
            assert time.monotonic() < deadline, "the run never finished"
            await asyncio.sleep(0)
        marker = self._runs_dir() / f"{run_id}.persist-failed"
        marker.mkdir()
        self.addCleanup(lambda: shutil.rmtree(marker, ignore_errors=True))
        captured = StringIO()
        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        with patch.object(sys, "stderr", captured):
            rebooted.rehydrate_registry()
        self.assertNotIn("is lost", captured.getvalue())
        status = await rebooted.status(run_id)
        self.assertEqual((status["state"], status["retired"]), ("done", True))

    def _runs_dir(self) -> Path:
        from rlm.factory import _runs_dir

        directory = _runs_dir()
        assert directory is not None
        return directory

    @async_test
    async def test_a_crashed_unlink_keeps_the_tombstone(self) -> None:
        import sys
        from io import StringIO

        self.store_machine(
            {"states": [{"id": "a", "entry": True, "subagent": "worker"}]},
            spec_id="crashunlink",
        )
        self.host.outcomes["a"] = {"status": "done", "answer": "ok"}
        result = await self.start("crashunlink")
        run_id = result["run_id"]
        run = self.executor._runs[run_id]
        deadline = time.monotonic() + 30
        while True:
            if run.state == "done":
                break
            assert time.monotonic() < deadline, "the run never finished"
            await asyncio.sleep(0)
        runs_dir = self._runs_dir()
        runs_dir_leg = runs_dir / "retired.jsonl"
        runs_dir_leg.unlink(missing_ok=True)
        captured = StringIO()
        os_module = __import__("os")

        def crashing_unlink(path, *args, **kwargs):
            raise KeyboardInterrupt

        with patch.object(sys, "stderr", captured), patch.object(
            os_module, "unlink", side_effect=crashing_unlink
        ):
            try:
                self.executor._retire_run_files(run, runs_dir)
            except KeyboardInterrupt:
                pass
        self.assertTrue(runs_dir_leg.exists(), "the crashed unlinks lost the tombstone")
        rebooted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        status = await rebooted.status(run_id)
        self.assertEqual((status["state"], status["retired"]), ("done", True))

    @async_test
    async def test_a_lone_surrogate_in_a_tombstone_answers_safe(self) -> None:
        from rlm.factory import RETIRED_RUNS_FILE, _runs_dir

        ledger = _runs_dir() / RETIRED_RUNS_FILE
        ledger.parent.mkdir(parents=True, exist_ok=True)
        ledger.write_text(
            json.dumps({"run_id": "lead", "spec_id": "s", "state": "done"}) + "\n"
            + json.dumps({"run_id": "lead", "spec_id": "s\udc55", "state": "done"}) + "\n",
            encoding="utf-8",
        )
        record = self.executor._retired_record("lead")
        assert record is not None
        from rlm.factory import _frame_has_lone_surrogate

        self.assertFalse(_frame_has_lone_surrogate(record), "a lone surrogate rode the status answer")


class FactoryPrintDurabilityTest(_ExecutorTestCase):
    """A daemonless (``--print``) host keeps its children in its own process,
    so ``resume`` refuses any run that process did not start and names the
    daemon as the durable path."""

    def setUp(self) -> None:
        super().setUp()
        artifact_temp = TemporaryDirectory()
        self.addCleanup(artifact_temp.cleanup)
        previous = {name: os.environ.get(name) for name in ("RLM_SESSION_DIR", "RLM_DAEMONLESS")}

        def restore() -> None:
            for name, value in previous.items():
                if value is None:
                    os.environ.pop(name, None)
                else:
                    os.environ[name] = value

        self.addCleanup(restore)
        os.environ["RLM_SESSION_DIR"] = str(artifact_temp.name)
        os.environ["RLM_DAEMONLESS"] = "1"

    async def paused_run(self) -> str:
        self.host.outcomes["implement"] = {"status": "error", "error": "boom"}
        self.store_machine({"states": [{"id": "implement", "entry": True, "subagent": "worker"}]})
        run_id = (await self.start())["run_id"]
        run = self.executor._runs[run_id]
        await self.wait_until(lambda: run.state != "running")
        self.assertEqual(run.state, "paused")
        self.executor._persist_run(run)
        return run_id

    @async_test
    async def test_a_print_run_is_never_saved_and_a_later_process_refuses_it(self) -> None:
        run_id = await self.paused_run()
        self.assertFalse((Path(os.environ["RLM_SESSION_DIR"]) / factory_module.RUNS_DIR_NAME).exists())
        restarted = FactoryExecutor(now=self.clock, sleep=self.sleeps, harness=self.harness)
        restarted.rehydrate_registry()
        factory_module._DEFAULT_EXECUTOR = restarted
        self.assertNotIn(run_id, restarted._runs)
        with self.assertRaises(ValueError) as raised:
            await rlm_module.rlm.factory.resume(run_id)
        self.assertIn("run machines under the daemon", str(raised.exception))

    @async_test
    async def test_resume_continues_a_run_this_print_process_started(self) -> None:
        run_id = await self.paused_run()
        resumed = await rlm_module.rlm.factory.resume(run_id)
        self.assertEqual(resumed["state"], "running")

    @async_test
    async def test_daemon_resume_of_an_unknown_run_is_not_a_print_refusal(self) -> None:
        os.environ["RLM_DAEMONLESS"] = ""
        with self.assertRaisesRegex(ValueError, "unknown factory run 'never-started'"):
            await rlm_module.rlm.factory.resume("never-started")


if __name__ == "__main__":
    unittest.main()
