"""Exercise the example skill over real pipes without a model or network."""

import asyncio
import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SKILL = (
    Path(__file__).resolve().parents[2] / "examples/skills/row-transfer/src/row_transfer/__init__.py"
)
WORKER = """
import json, os, sys
assert "PARENT_ONLY" not in os.environ
for index, line in enumerate(sys.stdin):
    prompt = json.loads(line)["text"]
    stock = "--stock" in sys.argv or prompt == "mismatch"
    reply = dict(
        text=prompt, ids=[index, 151645], route="stock" if stock else "transfer",
        shadow="--shadow-every" in sys.argv, reason="shadow_mismatch" if prompt == "mismatch" else "",
    )
    if prompt == "limit":
        reply["ids"] = [index, 42]
    if prompt == "bad":
        reply["ids"] = [151645, 0]
    if prompt == "unchecked":
        reply["shadow"] = False
    if prompt == "extra":
        print(json.dumps(reply))
    if prompt == "block":
        sys.stdin.read()
    print(json.dumps(reply), flush=True)
"""


@unittest.skipUnless(sys.platform == "linux", "the optional inference worker targets Linux")
class RowTransferTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        spec = importlib.util.spec_from_file_location("row_transfer", SKILL)
        self.skill = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.skill)
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = self.skill._ROOT = Path(folder.name)
        for sub in ("venv/bin", "readout05", "qwen"):
            (self.root / sub).mkdir(parents=True)
        (self.root / "venv/bin/python").symlink_to(sys.executable)
        (self.root / "qwen/oci.json").touch()
        (self.root / "readout05/worker.py").write_text(WORKER)

    async def test_one_worker_keeps_order_and_surfaces_stock_fallback(self):
        with patch.dict("os.environ", {"PARENT_ONLY": "must stay in the kernel"}):
            replies = await self.skill.run(["A\nB 🍐", "mismatch"], max_tokens=2)
        self.assertEqual(
            replies,
            [
                {
                    "text": "A\nB 🍐",
                    "ids": [0, 151645],
                    "route": "transfer",
                    "shadow": True,
                    "reason": "",
                    "finish": "eos",
                },
                {
                    "text": "mismatch",
                    "ids": [1, 151645],
                    "route": "stock",
                    "shadow": True,
                    "reason": "shadow_mismatch",
                    "finish": "eos",
                },
            ],
        )
        for mode in ("stock", "transfer"):
            self.assertEqual(
                await self.skill.run(["limit"], max_tokens=2, mode=mode),
                [
                    {
                        "text": "limit",
                        "ids": [0, 42],
                        "route": mode,
                        "shadow": False,
                        "reason": "",
                        "finish": "length",
                    },
                ],
            )

    async def test_validate_entire_batch_before_launch(self):
        with patch("asyncio.create_subprocess_exec") as start:
            for prompts in ([], "abc", ["ok", " "], ["a"] * 17, ["🍐" * 8192]):
                with self.assertRaises(ValueError):
                    await self.skill.run(prompts)
            with self.assertRaises(ValueError):
                await self.skill.run(["ok"], max_tokens=True)
            with self.assertRaises(ValueError):
                await self.skill.run(["ok"], mode="other")
            start.assert_not_called()

    async def test_reject_inconsistent_and_unsolicited_replies(self):
        for text in ("bad", "unchecked", "extra"):
            with self.assertRaises(RuntimeError):
                await self.skill.run([text])

    async def test_cancel_reaps_worker_and_releases_kernel_slot(self):
        spawned = asyncio.get_running_loop().create_future()
        start = asyncio.create_subprocess_exec

        async def capture(*args, **kwargs):
            process = await start(*args, **kwargs)
            spawned.set_result(process)
            return process

        with patch("asyncio.create_subprocess_exec", capture):
            pending = asyncio.create_task(self.skill.run(["block"]))
            process = await asyncio.wait_for(spawned, timeout=10)
            with self.assertRaisesRegex(RuntimeError, "active"):
                await self.skill.run(["ok"])
            pending.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await pending
            self.assertIsNotNone(process.returncode)
        self.assertEqual((await self.skill.run(["ok"]))[0]["text"], "ok")
