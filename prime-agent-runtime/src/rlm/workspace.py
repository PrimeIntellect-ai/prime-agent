"""Trusted PRIME_AGENT_KERNEL_PYTHON adapter. See repl.md for the isolation contract."""

from __future__ import annotations

import asyncio
import json
import logging
import signal
import subprocess
import sys
from pathlib import Path
from typing import Any

if __name__ == "__main__":
    # -I excludes both the project and the script directory. Load the trusted
    # runtime beside this script, not an rlm chosen by the working directory.
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from rlm import mcp

_KERNEL = "from rlm import mcp, repl; mcp._delegate_tools.set(True); repl.main()"
_MAX_LINE = 32 * 1024 * 1024  # pa-core's MAX_PROTOCOL_LINE_BYTES
_DISPLAY_TYPES = {
    "application/vnd.prime-agent.diff+json",
    "application/vnd.prime-agent.attachment+json",
    "application/vnd.prime-agent.bash-command+json",
}


def _frame(message: dict[str, Any]) -> bytes:
    return (json.dumps(message, separators=(",", ":"), allow_nan=False) + "\n").encode()


class _McpHost:
    def __init__(self, servers: dict[str, dict[str, Any]]):
        for config in servers.values():
            # Never launch an MCP subprocess or resolve ambient credentials.
            if config.get("type") != "http" or config.get("credentialSource") != "acp":
                raise ValueError("workspace MCP requires ACP HTTP servers")
        self.servers = {k: v for k, v in servers.items() if v.get("enabled") is not False}

    async def lookup(self, method: str, payload: dict[str, Any]) -> Any:
        """Private config resolution for the launcher's own MCP registry only."""
        if method == "mcp.config":
            return self.servers.get(payload["server"])
        if method == "mcp.list_connections":
            return {
                "connections": [
                    {"connectionId": name, "label": name, "service": name, "status": "connected"}
                    for name in self.servers
                ]
            }
        raise PermissionError

    async def request(self, data: dict[str, Any]) -> Any:
        """Dispatch untrusted frames by allowlist. Never forward them to the supervisor."""
        method = data.get("type")
        server = data.get("server")
        if method == "mcp.list_connections":
            return {"connections": await mcp.list_connections()}
        if method in ("mcp.list_plugins", "mcp.search_plugins"):
            return {"plugins": [], "nextCursor": None}
        if method == "mcp.search" and (server is None or server in self.servers):
            return await mcp.search_tools(data["query"], server, data.get("limit", 20))
        if server in self.servers:
            if method == "mcp.tools":
                return await mcp.list_tools(server)
            if method == "mcp.call":
                return await mcp.call_tool(server, data["tool"], data.get("arguments"))
            if method == "mcp.describe":
                return await mcp.describe_tool(server, data["tool"])
        raise PermissionError

    async def reply(self, message: dict[str, Any], stdin: asyncio.StreamWriter) -> None:
        envelope = {"type": "host_reply", "id": message["id"]}
        try:
            async with asyncio.timeout(630):
                result = await self.request(message["data"])
            if hasattr(result, "model_dump"):
                result = result.model_dump(mode="json", by_alias=True)
            packet = _frame({**envelope, "data": {"status": "ok", "result": result}})
        except Exception as exc:  # noqa: BLE001 - sanitize all failures at the process boundary
            # Even the text of an HTTP or tool error can contain URLs or headers.
            error = (
                "Supervisor callbacks are unavailable in split execution"
                if isinstance(exc, PermissionError)
                else f"MCP request failed: {type(exc).__name__}"
            )
            packet = _frame({**envelope, "data": {"status": "error", "error": error}})
        if not stdin.is_closing():
            stdin.write(packet)
            await stdin.drain()


async def _run(python: list[str], host: _McpHost) -> int:
    mcp._local_lookup.set(host.lookup)
    loop = asyncio.get_running_loop()
    reader = asyncio.StreamReader(limit=_MAX_LINE)
    pipe, _ = await loop.connect_read_pipe(lambda: asyncio.StreamReaderProtocol(reader), sys.stdin.buffer)
    child = await asyncio.create_subprocess_exec(
        *python,
        "-P",
        "-s",
        "-c",
        _KERNEL,
        env={},
        limit=_MAX_LINE,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
    )
    assert child.stdin is not None and child.stdout is not None
    stdin = child.stdin

    async def forward() -> None:
        # Each write queues one whole line before yielding, so even a large
        # execute frame cannot be spliced with a concurrent local host_reply.
        async for line in reader:
            stdin.write(line)
            await stdin.drain()
        stdin.close()
        # A synchronous cell may never yield to the REPL's EOF handler.
        await asyncio.wait_for(child.wait(), 4)

    try:
        launcher = asyncio.current_task()
        assert launcher is not None
        loop.add_signal_handler(signal.SIGTERM, launcher.cancel)
        async with asyncio.TaskGroup() as tasks:
            incoming = tasks.create_task(forward())
            exited = tasks.create_task(child.wait())
            calls: set[asyncio.Task[None]] = set()
            async for line in child.stdout:
                message = json.loads(line.decode("utf-8"))
                event = message["event"]
                if event == "host_request":
                    # Bound outstanding calls without making teardown wait
                    # for a blocked server when the workspace exits.
                    if len(calls) >= 16:
                        await asyncio.wait(calls | {exited}, return_when=asyncio.FIRST_COMPLETED)
                    if exited.done() or stdin.is_closing():
                        continue
                    call = tasks.create_task(host.reply(message, stdin))
                    calls.add(call)
                    call.add_done_callback(calls.discard)
                    continue
                if event == "display":
                    message["data"] = {k: v for k, v in message["data"].items() if k in _DISPLAY_TYPES}
                elif event not in ("ready", "stdout", "stderr", "result", "error", "done"):
                    raise ValueError("unknown workspace event")
                # Re-encode only the inspected object, never untrusted raw bytes.
                sys.stdout.buffer.write(_frame(message))
                sys.stdout.buffer.flush()
            incoming.cancel()
            for call in calls:
                call.cancel()
            return await asyncio.wait_for(exited, 4)
    finally:
        pipe.close()
        stdin.close()
        if child.returncode is None:
            child.kill()
            await child.communicate()
        await mcp.close()


def main() -> int:
    config = json.loads(Path(sys.argv[1]).read_bytes())
    python = config["python"]
    if not isinstance(python, list) or not python or not all(isinstance(arg, str) for arg in python):
        raise ValueError("expected workspace Python argv")
    args = sys.argv[2:]
    if args[:3] == ["-P", "-s", "-c"] and len(args) >= 4:
        return subprocess.run([*python, *args], check=False, env={}, stdin=subprocess.DEVNULL).returncode
    if args != ["-P", "-s", "-m", "rlm.repl"]:
        raise ValueError("unsupported kernel invocation")
    return asyncio.run(_run(python, _McpHost(config["mcp_servers"])))


if __name__ == "__main__":
    # Transport diagnostics can contain a private endpoint or request body.
    logging.disable(logging.CRITICAL)
    try:
        raise SystemExit(main())
    except asyncio.CancelledError:
        raise SystemExit(128 + signal.SIGTERM) from None
    except Exception as exc:  # noqa: BLE001 - never log private configuration or SDK exceptions
        raise SystemExit(f"Workspace kernel failed: {type(exc).__name__}") from None
