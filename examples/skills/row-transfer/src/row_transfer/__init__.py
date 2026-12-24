"""Opt-in Prime Agent skill for the local TGR-READOUT-05 JSON-lines worker."""

import asyncio
import json
import os
from pathlib import Path
from typing import Literal

_ROOT = Path.home() / ".local/share/prime-agent/row-transfer"
_MODES = {"checked": ("--shadow-every", "1"), "transfer": (), "stock": ("--stock",)}
_BATCH_SECONDS = 600
_EOS = {151643, 151645}
_busy = asyncio.Lock()


async def run(
    prompts: list[str],
    *,
    max_tokens: int = 96,
    mode: Literal["checked", "transfer", "stock"] = "checked",
) -> list[dict]:
    """Decode 1–16 independent table prompts in order, loading the local model once.

    Checked mode compares every result with stock greedy generation. Inspect
    finish, route, reason and stats before using the text. A matching token
    sequence can still contain incorrect fields. Validate the rows separately.
    """
    if not isinstance(prompts, list) or not 1 <= len(prompts) <= 16:
        raise ValueError("Pass a list of 1–16 table prompts")
    if type(max_tokens) is not int or not 1 <= max_tokens <= 256:
        raise ValueError("max_tokens must be an integer from 1 to 256")
    if not isinstance(mode, str) or mode not in _MODES:
        raise ValueError("Choose checked, transfer or stock")
    records = []
    for index, text in enumerate(prompts):
        if not isinstance(text, str) or not text.strip() or len(text) > 8192:
            raise ValueError(f"Invalid text at index {index}")
        record = json.dumps({"text": text, "max_tokens": max_tokens}, ensure_ascii=False)
        line = (record + "\n").encode("utf-8")
        if len(line) > 32768:
            raise ValueError(f"Encoded request at index {index} exceeds 32 KiB")
        records.append(line)

    # No shell, command supplied by the caller, project imports or provider secrets.
    python = _ROOT / "venv/bin/python"
    worker = _ROOT / "readout05/worker.py"
    checkpoint = _ROOT / "qwen"
    if not all(path.is_file() for path in (python, worker, checkpoint / "oci.json")):
        raise RuntimeError("Install the local row-transfer worker as described in SKILL.md")
    if _busy.locked():
        raise RuntimeError("This kernel already has an active row-transfer batch")
    async with _busy, asyncio.timeout(_BATCH_SECONDS):
        child = await asyncio.create_subprocess_exec(
            python,
            "-BEsu",
            worker,
            "--checkpoint",
            checkpoint,
            *_MODES[mode],
            cwd=worker.parent,
            env={
                "PATH": os.defpath,
                "HF_HUB_OFFLINE": "1",
                "TOKENIZERS_PARALLELISM": "false",
                "OMP_NUM_THREADS": "4",
                "MKL_NUM_THREADS": "4",
                "OPENBLAS_NUM_THREADS": "4",
            },
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
        )
        try:
            results = []
            for index, line in enumerate(records):
                child.stdin.write(line)
                await child.stdin.drain()
                reply = await child.stdout.readline()
                if not reply:
                    raise RuntimeError(
                        f"Worker stopped before reply {index}. Check the local installation"
                    )
                try:
                    item = json.loads(reply)
                except ValueError:
                    raise RuntimeError(f"Invalid worker JSON at index {index}") from None
                if not isinstance(item, dict) or "error" in item:
                    raise RuntimeError(
                        f"Worker rejected request {index}. Check the prompt and token limit"
                    )
                ids = item.get("ids")
                route = item.get("route")
                if (
                    not isinstance(item.get("text"), str)
                    or not isinstance(ids, list)
                    or not 1 <= len(ids) <= max_tokens
                    or any(type(t) is not int or not 0 <= t < 151936 for t in ids)
                    or _EOS.intersection(ids[:-1])
                    or (len(ids) < max_tokens and ids[-1] not in _EOS)
                    or route not in ("transfer", "stock")
                    or (mode == "stock" and route != "stock")
                    or (mode == "checked" and route == "transfer" and item.get("shadow") is not True)
                ):
                    raise RuntimeError(f"Inconsistent worker reply at index {index}")
                item["finish"] = "eos" if ids[-1] in _EOS else "length"
                results.append(item)
            child.stdin.close()
            if await child.stdout.read(1) or await child.wait() != 0:
                raise RuntimeError("Worker returned extra output or exited unsuccessfully")
            return results
        finally:
            # A cancelled cell must not leave a model resident or feed a stale
            # reply to the next cell. Drain the bounded pipe after stopping it.
            if child.returncode is None:
                try:
                    child.kill()
                except ProcessLookupError:
                    pass  # It exited between the returncode check and kill.
                await child.stdout.read()
                await child.wait()
