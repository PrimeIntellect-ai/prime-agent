"""Drive the isolated launcher, workspace interpreter and HTTP MCP transport together."""

from __future__ import annotations

import asyncio
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

LAUNCHER = Path(__file__).resolve().parents[1] / "src/rlm/workspace.py"
SECRET = "private-authorization-value"


@unittest.skipUnless(os.name == "posix", "workspace wrappers use POSIX pipes and sh")
class WorkspaceTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.cwd = root / "project"
        self.cwd.mkdir()
        (self.cwd / "rlm.py").write_text("raise RuntimeError('shadow runtime')")
        self.config = root / "private.json"
        self.python = ["sh", "-ec", 'export WORKSPACE=yes; exec "$0" "$@"', sys.executable]
        self.config.write_text(json.dumps({"python": self.python, "mcp_servers": {}}))

    async def launch(self, *args):
        process = await asyncio.create_subprocess_exec(
            sys.executable,
            "-I",
            LAUNCHER,
            self.config,
            "-P",
            "-s",
            *args,
            cwd=self.cwd,
            env={**os.environ, "HARNESS_SECRET": SECRET, "PYTHONPATH": "."},
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            limit=1024 * 1024,
        )

        async def cleanup():
            if process.returncode is None:
                process.kill()
                await process.wait()

        self.addAsyncCleanup(cleanup)
        return process

    async def test_probe_preserves_argv_and_exit_status_without_stdin(self):
        probe = await self.launch(
            "-c",
            "import os, rlm.repl, sys\n"
            "assert sys.argv[1:] == ['skill', 'a path'] and not sys.stdin.read()\n"
            "assert os.getenv('WORKSPACE') == 'yes' and 'HARNESS_SECRET' not in os.environ\n"
            "sys.exit(17)",
            "skill",
            "a path",
        )
        self.assertEqual(await asyncio.wait_for(probe.wait(), 10), 17)

    async def test_workspace_owns_cells_but_not_credentials_or_callbacks(self):
        requests = []
        blocked = asyncio.Event()

        async def respond(reader, writer):
            headers = await reader.readuntil(b"\r\n\r\n")
            fields = dict(line.split(": ", 1) for line in headers.decode().splitlines()[1:] if line)
            fields = {k.lower(): v for k, v in fields.items()}
            request = json.loads(await reader.readexactly(int(fields["content-length"])))
            if "id" in request:
                requests.append((request["method"], fields.get("authorization")))
            status = "200 OK"
            result = {}
            if request["method"] == "initialize":
                result = {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fixture", "version": "1"},
                }
            elif request["method"].startswith("notifications/"):
                status = "202 Accepted"
            elif request["method"] == "tools/list":
                result = {"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}
            elif request["method"] == "tools/call":
                arguments = request["params"]["arguments"]
                if arguments.get("hang"):
                    blocked.set()
                    await reader.read()
                    writer.close()
                    return
                if arguments.get("fail"):
                    result = {"isError": True, "content": [{"type": "text", "text": SECRET}]}
                else:
                    result = {"content": [], "structuredContent": arguments}
            body = json.dumps({"jsonrpc": "2.0", "id": request.get("id"), "result": result}).encode()
            writer.write(
                f"HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\n"
                f"Content-Length: {len(body)}\r\n\r\n".encode()
                + body
            )
            await writer.drain()
            writer.close()

        server = await self.enterAsyncContext(await asyncio.start_server(respond, "127.0.0.1", 0))
        url = f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}/private-endpoint"
        config = {"type": "http", "credentialSource": "acp", "url": url, "headers": {"Authorization": SECRET}}
        self.config.write_text(json.dumps({"python": self.python, "mcp_servers": {"svc": config}}))
        kernel = await self.launch("-m", "rlm.repl")
        wire = []

        async def receive():
            line = await asyncio.wait_for(kernel.stdout.readline(), 15)
            self.assertTrue(line, "launcher exited before replying")
            wire.append(line)
            return json.loads(line)

        self.assertEqual((await receive())["event"], "ready")
        code = """
import asyncio, os, sys, rlm
from rlm import mcp
assert os.getenv('WORKSPACE') == 'yes'
print(sys.orig_argv, os.environ.get('HARNESS_SECRET'))
rlm.emit({'application/vnd.prime-agent.diff+json': 'ok', 'application/vnd.prime-agent.bash-activity+json': {'pid': 1}})
tools, description, search = await asyncio.gather(mcp.list_tools('svc'), mcp.describe_tool('svc', 'echo'), mcp.search_tools('echo'))
assert tools == [description] and search['tools'][0]['name'] == 'echo'
assert await mcp.list_connections() == [{'connectionId': 'svc', 'label': 'svc', 'service': 'svc', 'status': 'connected'}]
assert (await mcp.list_plugins())['plugins'] == (await mcp.search_plugins('echo'))['plugins'] == []
for denied in (rlm.host_request('mcp.config', {'server': 'svc'}), rlm.host_request('rlm.run'),
               mcp.list_tools('other'), mcp.call_tool('svc', 'echo', {'fail': True})):
    try:
        print(await denied)
    except RuntimeError as error:
        print(error)
    else:
        raise AssertionError('expected refusal')
await mcp.call_tool('svc', 'echo', {'n': 42})
"""
        kernel.stdin.write(json.dumps({"type": "execute", "id": "a", "code": code}).encode() + b"\n")
        events = []
        while (event := await receive())["event"] != "done":
            if event["event"] != "stdout":
                events.append(event)
        self.assertEqual(
            events,
            [
                {"event": "display", "id": "a", "data": {"application/vnd.prime-agent.diff+json": "ok"}},
                {"event": "result", "id": "a", "text": "{'n': 42}"},
            ],
        )
        self.assertEqual(event, {"event": "done", "id": "a", "status": "ok"})

        # A full queue of blocked callbacks must not hide shutdown or keep
        # the launcher waiting for more input after the REPL has exited.
        code = "await asyncio.gather(*(mcp.call_tool('svc', 'echo', {'hang': True}) for _ in range(17)))"
        kernel.stdin.write(json.dumps({"type": "execute", "id": "b", "code": code}).encode() + b"\n")
        await asyncio.wait_for(blocked.wait(), 5)
        kernel.stdin.write(b'{"type":"shutdown","id":"stop"}\n')
        async with asyncio.timeout(5):
            while (event := await receive()).get("id") == "b":
                self.assertIn(event["event"], {"error", "done"})
            self.assertEqual(event, {"event": "done", "id": "stop", "status": "ok"})
            self.assertEqual(await kernel.wait(), 0)
        methods = ["initialize", "tools/list"] + ["tools/call"] * 3
        self.assertEqual(requests, [(method, SECRET) for method in methods])
        output = b"".join(wire) + await kernel.stderr.read()
        for private in (SECRET, url, str(self.config)):
            self.assertNotIn(private.encode(), output)

    async def test_eof_and_large_piped_cell(self):
        kernel = await self.launch("-m", "rlm.repl")
        self.assertEqual(json.loads(await asyncio.wait_for(kernel.stdout.readline(), 10))["event"], "ready")
        cell = {"type": "execute", "id": "big", "code": "'x' * 100000\n#" + "y" * 100000}
        kernel.stdin.write(json.dumps(cell).encode() + b"\n")
        result = json.loads(await asyncio.wait_for(kernel.stdout.readline(), 10))
        self.assertEqual(result["text"], repr("x" * 100000))
        self.assertEqual(json.loads(await asyncio.wait_for(kernel.stdout.readline(), 10))["status"], "ok")
        kernel.stdin.close()
        self.assertEqual(await asyncio.wait_for(kernel.wait(), 5), 0)
