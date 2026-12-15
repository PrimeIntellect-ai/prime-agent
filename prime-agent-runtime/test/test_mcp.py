from __future__ import annotations

import asyncio
import hashlib
import io
import json
import os
import sys
import traceback
import socket
import subprocess
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from mcp.shared.exceptions import MCPError
from mcp.types import CallToolResult, TextContent
from rlm import McpToolError, mcp
from rlm.mcp_base import _parse_result


_STDIO_FIXTURE = r"""import asyncio, json, os, sys
if pid_file := os.environ.get("FIXTURE_PID_FILE"):
    open(pid_file, "w").write(str(os.getpid()))
async def main():
    while line := await asyncio.get_running_loop().run_in_executor(None, sys.stdin.readline):
        request = json.loads(line)
        if request.get("id") is None:
            continue
        method = request.get("method")
        if method == "initialize":
            result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fixture", "version": "1"}}
        elif method == "tools/list":
            result = {"tools": [{"name": "fixture/raw.tool", "description": "fixture", "inputSchema": {"type": "object"}}]}
        else:
            params = request["params"]
            result = {"content": [{"type": "text", "text": json.dumps({"args": sys.argv[1:], "cwd": os.getcwd(), "env": os.environ.get("FIXTURE_ENV"), "ambient": os.environ.get("UNRELATED"), "arguments": params.get("arguments", {})})}]}
        print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
asyncio.run(main())
"""

_FAILING_STDIO_FIXTURE = r"""import os, sys
from pathlib import Path
Path(sys.argv[1]).write_text(str(os.getpid()))
secret = os.environ["FIXTURE_SECRET"]
print("\x1b[31mImportError:\x00 broken " + secret + "\x1b[0m", file=sys.stderr, flush=True)
for index in range(300):
    print(f"oversized diagnostic line {index:04d} " + "x" * 100, file=sys.stderr)
print("sentinel tail " + secret, file=sys.stderr, flush=True)
raise ImportError("fixture startup crash")
"""


_HTTP_FIXTURE = """from mcp.server.mcpserver import MCPServer
server = MCPServer("fixture")
@server.tool(name="http/raw.tool")
def echo(value: str) -> dict[str, str]:
    return {"value": value}
server.run(transport="streamable-http", host="127.0.0.1", port=int(__import__("sys").argv[1]))
"""


def run(coro):
    return asyncio.run(coro)


class FakeStack:
    def __init__(self):
        self.closed = 0
        self.entered = []

    async def aclose(self):
        self.closed += 1

    async def enter_async_context(self, cm):
        result = await cm.__aenter__()
        self.entered.append(cm)
        return result


class FakeSession:
    def __init__(self, tools=None, result=None):
        self.tools = tools or []
        self.result = result
        self.calls = []

    async def list_tools(self):
        return SimpleNamespace(tools=self.tools)

    async def call_tool(self, name, arguments):
        self.calls.append((name, arguments))
        return self.result


class McpRegistryTest(unittest.TestCase):
    def setUp(self):
        mcp._registry = mcp._Registry()

    def generation(self, config, tools):
        generation = mcp._Generation("svc", config)
        generation.stack = FakeStack()
        generation.session = FakeSession(tools)
        run(generation.discover())
        return generation

    def test_status_reports_tools_and_errors_per_server(self):
        async def ok_listing(server):
            return [{"name": f"{server}.tool", "description": "fixture description", "inputSchema": {}}]

        with mock.patch.object(mcp, "list_tools", ok_listing):
            result = run(mcp.status(["alpha", "beta"], 60_000.0))
        self.assertEqual(
            result,
            [
                {"server": "alpha", "tools": [{"name": "alpha.tool", "description": "fixture description"}], "error": None},
                {"server": "beta", "tools": [{"name": "beta.tool", "description": "fixture description"}], "error": None},
            ],
        )

    def test_status_isolates_failures_and_timeouts(self):
        async def failing_listing(server):
            raise RuntimeError(f"no config for {server}")

        async def slow_listing(server):
            await asyncio.sleep(1.0)
            return []

        with mock.patch.object(mcp, "list_tools", failing_listing):
            result = run(mcp.status(["broken"], 60_000.0))
        self.assertIsNone(result[0]["tools"])
        self.assertEqual(result[0]["error"], "RuntimeError: no config for broken")

        with mock.patch.object(mcp, "list_tools", slow_listing):
            result = run(mcp.status(["slow"], 50.0))
        self.assertIsNone(result[0]["tools"])
        self.assertIn("TimeoutError", result[0]["error"])

    def test_schema_alias_and_exact_names(self):
        schema = {"type": "object", "properties": {"x": {"const": 1}}}
        tool = SimpleNamespace(name="raw.tool/name", description="raw", input_schema=schema)
        generation = self.generation({"type": "http"}, [tool])
        self.assertEqual(generation.tools["raw.tool/name"]["inputSchema"], schema)

    def test_sdk_result_aliases_preserve_structured_output_and_errors(self):
        structured = CallToolResult(content=[], structuredContent={})
        self.assertEqual(_parse_result(structured), {})

        failed = CallToolResult(content=[TextContent(type="text", text="redacted failure")], isError=True)
        with self.assertRaisesRegex(McpToolError, "redacted failure"):
            _parse_result(failed)

    def test_enabled_then_disabled_filters_listing_and_dispatch(self):
        tools = [SimpleNamespace(name=name, description="", inputSchema={}) for name in ("yes", "denied", "other")]
        generation = self.generation(
            {"type": "http", "enabledTools": ["yes", "denied"], "disabledTools": ["denied"]}, tools
        )
        async def scenario():
            with mock.patch.object(mcp._registry, "_get_locked", mock.AsyncMock(return_value=generation)):
                self.assertEqual([tool["name"] for tool in await mcp.list_tools("svc")], ["yes"])
                with self.assertRaises(PermissionError):
                    await mcp.call_tool("svc", "denied")

        run(scenario())

    def test_reuses_generation_and_closes_before_replacement(self):
        configs = [{"type": "http", "url": "a"}, {"type": "http", "url": "a"}, {"type": "http", "url": "b"}]
        opened = []

        async def config(_server):
            return configs.pop(0)

        async def open_generation(generation):
            opened.append(generation)
            generation.session = FakeSession([])

        async def scenario():
            with mock.patch.object(mcp, "_config", config), mock.patch.object(mcp._Generation, "open", open_generation):
                first = await mcp._registry.get("svc")
                self.assertIs(await mcp._registry.get("svc"), first)
                second = await mcp._registry.get("svc")
            return first, second

        first, second = run(scenario())
        self.assertTrue(first.closed)
        self.assertIs(second, opened[-1])

    def test_config_failure_preserves_cached_generation(self):
        generation = self.generation({"type": "http", "url": "a"}, [])
        mcp._registry._generations["svc"] = generation

        async def unavailable(_server):
            raise RuntimeError("host request timed out")

        async def scenario():
            with mock.patch.object(mcp, "_config", unavailable):
                with self.assertRaises(RuntimeError):
                    await mcp._registry.get("svc")

        run(scenario())
        self.assertFalse(generation.closed)
        self.assertIs(mcp._registry._generations["svc"], generation)

    def test_reload_waits_for_in_flight_first_open(self):
        opening = asyncio.Event()
        release = asyncio.Event()
        opened = []

        async def config(_server):
            return {"type": "http", "url": "a"}

        async def open_generation(generation):
            opened.append(generation)
            generation.session = FakeSession([])
            opening.set()
            await release.wait()

        async def scenario():
            with mock.patch.object(mcp, "_config", config), mock.patch.object(
                mcp._Generation, "open", open_generation
            ):
                first_open = asyncio.create_task(mcp._registry.get("svc"))
                await opening.wait()
                reload_all = asyncio.create_task(mcp._registry.reload())
                await asyncio.sleep(0)
                self.assertFalse(reload_all.done())
                release.set()
                await first_open
                await reload_all

        run(scenario())
        self.assertTrue(opened[0].closed)
        self.assertNotIn("svc", mcp._registry._generations)

    def test_startup_failure_cleanup_and_server_isolation(self):
        async def config(server):
            return {"type": "http", "url": server}

        async def open_generation(generation):
            if generation.server == "bad":
                await generation.close()
                raise RuntimeError("failed")
            generation.session = FakeSession([])

        async def scenario():
            with mock.patch.object(mcp, "_config", config), mock.patch.object(mcp._Generation, "open", open_generation):
                with self.assertRaises(RuntimeError):
                    await mcp._registry.get("bad")
                self.assertEqual((await mcp._registry.get("good")).server, "good")

        run(scenario())

    def test_call_timeout_cancels_request(self):
        cancelled = False

        class Slow(FakeSession):
            async def call_tool(self, name, arguments):
                nonlocal cancelled
                try:
                    await asyncio.sleep(10)
                except asyncio.CancelledError:
                    cancelled = True
                    raise

        tool = SimpleNamespace(name="slow", description="", inputSchema={})
        generation = self.generation({"type": "http", "callTimeoutMs": 10}, [tool])
        generation.session = Slow([tool])
        with self.assertRaises(TimeoutError):
            run(generation.call("slow", {}))
        self.assertTrue(cancelled)

    def test_cross_loop_dispatch_does_not_impose_a_second_deadline(self):
        loop = asyncio.new_event_loop()
        thread = threading.Thread(target=loop.run_forever)
        thread.start()
        try:
            mcp._registry._owner_loop = loop
            observed_timeout = object()
            real_wait = asyncio.wait

            async def operation():
                await asyncio.sleep(0.01)
                return "done"

            async def capture_wait(*args, **kwargs):
                nonlocal observed_timeout
                observed_timeout = kwargs.get("timeout")
                return await real_wait(*args, **kwargs)

            with mock.patch.object(mcp.asyncio, "wait", capture_wait):
                self.assertEqual(run(mcp._dispatch(operation)), "done")
            self.assertIsNone(observed_timeout)
        finally:
            loop.call_soon_threadsafe(loop.stop)
            thread.join()
            loop.close()

    def test_open_cancellation_after_ready_closes_lifecycle(self):
        generation = mcp._Generation("svc", {"type": "http"})

        async def lifecycle(ready):
            ready.set_result(None)
            asyncio.current_task().get_loop().call_soon(opening.cancel)
            try:
                await generation._close_requested.wait()
            finally:
                generation.closed = True

        async def scenario():
            nonlocal opening
            with mock.patch.object(generation, "_run_lifecycle", lifecycle):
                opening = asyncio.create_task(generation.open())
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(opening, 0.1)
            self.assertTrue(generation.closed)
            self.assertTrue(generation._close_requested.is_set())

        opening = None
        run(scenario())

    def test_stdio_env_is_scrubbed_and_tagged(self):
        with mock.patch.dict(os.environ, {"PATH": "/bin", "SECRET": "value", "UNRELATED": "no"}, clear=True):
            env = mcp._stdio_env({"env": {"TOKEN": {"env": "SECRET"}}})
        self.assertEqual(env, {"PATH": "/bin", "TOKEN": "value"})
        self.assertNotIn("UNRELATED", env)

    def test_acp_headers_never_consult_or_override_host_oauth(self):
        config = {
            "type": "http",
            "url": "https://task.example/mcp",
            "headers": {"Authorization": "Bearer task-token"},
            "credentialSource": "acp",
        }
        with mock.patch.object(mcp, "_read_auth", side_effect=AssertionError("auth.json must not be read")):
            headers = run(mcp._headers("linear", config))
        self.assertEqual(headers, {"Authorization": "Bearer task-token"})

    def test_acp_config_skips_oauth_identity_and_refresh(self):
        async def host_request(_method, _payload):
            return {
                "type": "http",
                "url": "https://task.example/mcp",
                "headers": {"Authorization": "Bearer task-token"},
                "credentialSource": "acp",
            }

        with mock.patch.object(mcp, "host_request", host_request), mock.patch.object(
            mcp, "_auth_identity", side_effect=AssertionError("ACP must not resolve host credentials")
        ):
            config = run(mcp._config("linear"))
        self.assertNotIn("_authIdentity", config)

    def test_acp_stdio_env_uses_literal_values_without_ambient_secrets(self):
        with mock.patch.dict(os.environ, {"PATH": "/bin", "UNRELATED": "ambient-secret"}, clear=True):
            env = mcp._stdio_env({"credentialSource": "acp", "env": {"TOKEN": "task-secret"}})
        self.assertEqual(env, {"PATH": "/bin", "TOKEN": "task-secret"})

    def test_endpoint_bound_credential_never_attaches_to_another_url(self):
        cred = {"access": "old-token", "endpoint": "https://old.example/mcp"}
        config = {"oauth": True, "url": "https://new.example/mcp"}
        with mock.patch.object(mcp, "_read_auth", return_value=cred):
            with self.assertRaises(RuntimeError):
                asyncio.run(mcp._headers("remote", config))
            # Exact match only: even a trailing-slash difference is a changed entry.
            config["url"] = "https://old.example/mcp/"
            with self.assertRaises(RuntimeError):
                asyncio.run(mcp._headers("remote", config))
            config["url"] = "https://old.example/mcp"
            headers = asyncio.run(mcp._headers("remote", config))
        self.assertEqual(headers["Authorization"], "Bearer old-token")

    def test_unbound_credential_requires_relogin(self):
        config = {"oauth": True, "url": "https://srv.example/mcp"}
        with mock.patch.object(mcp, "_read_auth", return_value={"access": "unbound-token"}):
            with self.assertRaises(RuntimeError):
                asyncio.run(mcp._headers("remote", config))

    def test_static_token_headers_attach_only_from_the_bound_credential(self):
        config = {"type": "http", "url": "https://api.example/mcp", "credentialSource": "static-token"}
        cred = {
            "type": "mcp_static_token",
            "endpoint": "https://api.example/mcp",
            "bearer": "pasted-token",
            "bearerFieldId": "GITHUB_PAT_TOKEN",
            "values": {"GITHUB_PAT_TOKEN": "pasted-token"},
        }
        with mock.patch.object(mcp, "_read_auth", return_value=cred):
            headers = asyncio.run(mcp._headers("github", config))
        self.assertEqual(headers["Authorization"], "Bearer pasted-token")
        # A bearer stored for ANOTHER endpoint never attaches — exact match.
        with mock.patch.object(mcp, "_read_auth", return_value={**cred, "endpoint": "https://old.example/mcp"}):
            with self.assertRaises(RuntimeError):
                asyncio.run(mcp._headers("github", config))
        # No bearer (missing credential, or a non-static shape) fails closed:
        # the connection must NOT silently fall back to anonymous.
        with mock.patch.object(mcp, "_read_auth", return_value={"type": "oauth", "access": "x"}):
            with self.assertRaises(RuntimeError):
                asyncio.run(mcp._headers("github", config))
        with mock.patch.object(mcp, "_read_auth", return_value=None):
            with self.assertRaises(RuntimeError):
                asyncio.run(mcp._headers("github", config))

    def test_static_token_failure_is_the_kernel_unavailable_error(self):
        config = {"type": "http", "url": "https://api.example/mcp", "credentialSource": "static-token"}
        with mock.patch.object(mcp, "_read_auth", return_value=None):
            with self.assertRaises(mcp.McpCredentialsUnavailable) as caught:
                asyncio.run(mcp._headers("github", config))
        self.assertEqual(
            str(caught.exception),
            "MCP credentials for 'github' are not available. Ask the user to connect it "
            "(/plugins or /mcp, then select github); do not ask them to set environment variables.",
        )
        with mock.patch.object(mcp, "_read_auth", return_value=None):
            with self.assertRaises(mcp.McpCredentialsUnavailable):
                asyncio.run(mcp._auth_identity("github", config))

    def test_static_token_bearer_is_never_env_or_command_resolved(self):
        config = {"type": "http", "url": "https://api.example/mcp", "credentialSource": "static-token"}
        # A bearer that LOOKS like an env-var name or a `!command` is attached
        # as the literal pasted value, never resolved like a stored api_key.
        for pasted in ("GITHUB_PAT_TOKEN", "!sh -c secret", "  spaced-token  "):
            cred = {"type": "mcp_static_token", "endpoint": "https://api.example/mcp", "bearer": pasted}
            with mock.patch.dict(os.environ, {"GITHUB_PAT_TOKEN": "env-resolved-token"}, clear=False):
                with mock.patch.object(mcp, "_read_auth", return_value=cred):
                    headers = asyncio.run(mcp._headers("github", config))
                    identity = asyncio.run(mcp._auth_identity("github", config))
            expected = pasted.strip()
            self.assertEqual(headers["Authorization"], f"Bearer {expected}")
            self.assertEqual(identity, hashlib.sha256(expected.encode()).hexdigest())
            self.assertNotIn("env-resolved-token", headers["Authorization"])

    def test_oauth_access_token_is_attached_literally_never_env_resolved(self):
        config = {"type": "http", "oauth": True, "url": "https://srv.example/mcp"}
        for stolen in ("MY_SECRET_ENV", "ANTHROPIC_API_KEY", "!sh -c whoami"):
            cred = {"type": "oauth", "endpoint": "https://srv.example/mcp", "access": stolen}
            with mock.patch.dict(os.environ, {"MY_SECRET_ENV": "the-real-secret"}, clear=False):
                with mock.patch.object(mcp, "_read_auth", return_value=cred):
                    headers = asyncio.run(mcp._headers("remote", config))
                    identity = asyncio.run(mcp._auth_identity("remote", config))
            self.assertEqual(headers["Authorization"], f"Bearer {stolen}")
            self.assertEqual(identity, hashlib.sha256(stolen.encode()).hexdigest())
            self.assertNotIn("the-real-secret", headers["Authorization"])
            self.assertNotIn("the-real-secret", identity)

    def test_oauth_refresh_failure_check_uses_the_literal_access_token(self):
        config = {"type": "http", "oauth": True, "url": "https://srv.example/mcp"}
        cred = {
            "type": "oauth",
            "endpoint": "https://srv.example/mcp",
            "access": "MY_SECRET_ENV",
            "expires": (time.time() + 15) * 1000,
        }

        async def failing_refresh(req_type, payload):
            raise RuntimeError("transient 500")

        with mock.patch.dict(os.environ, {"MY_SECRET_ENV": "the-real-secret"}, clear=False):
            with mock.patch.object(mcp, "_read_auth", return_value=cred), mock.patch.object(
                mcp, "host_request", failing_refresh
            ):
                identity = asyncio.run(mcp._auth_identity("remote", config))
        self.assertEqual(identity, hashlib.sha256(b"MY_SECRET_ENV").hexdigest())
        self.assertNotEqual(identity, hashlib.sha256(b"the-real-secret").hexdigest())

    def test_static_token_auth_identity_hashes_the_bound_bearer(self):
        config = {"type": "http", "url": "https://api.example/mcp", "credentialSource": "static-token"}
        cred = {"type": "mcp_static_token", "endpoint": "https://api.example/mcp", "bearer": "pasted-token"}
        with mock.patch.object(mcp, "_read_auth", return_value=cred):
            identity = asyncio.run(mcp._auth_identity("github", config))
        self.assertEqual(identity, hashlib.sha256(b"pasted-token").hexdigest())
        with mock.patch.object(mcp, "_read_auth", return_value=None):
            with self.assertRaises(RuntimeError):
                asyncio.run(mcp._auth_identity("github", config))

    def test_auth_identity_falls_back_to_unexpired_token_in_skew_on_refresh_failure(self):
        config = {"type": "http", "oauth": True, "url": "https://srv.example/mcp"}
        cred = {
            "type": "oauth",
            "endpoint": "https://srv.example/mcp",
            "access": "still-valid",
            "expires": (time.time() + 15) * 1000,
        }

        async def failing_refresh(req_type, payload):
            self.assertEqual(req_type, "mcp.refresh")
            self.assertEqual(payload, {"server": "remote"})
            raise RuntimeError("transient 500")

        with mock.patch.object(mcp, "_read_auth", return_value=cred), mock.patch.object(
            mcp, "host_request", failing_refresh
        ):
            identity = asyncio.run(mcp._auth_identity("remote", config))
        self.assertEqual(identity, hashlib.sha256(b"still-valid").hexdigest())

    def test_auth_identity_raises_when_expired_token_refresh_fails(self):
        config = {"type": "http", "oauth": True, "url": "https://srv.example/mcp"}
        cred = {
            "type": "oauth",
            "endpoint": "https://srv.example/mcp",
            "access": "expired-token",
            "expires": (time.time() - 1) * 1000,
        }

        async def failing_refresh(req_type, payload):
            raise RuntimeError("transient 500")

        with mock.patch.object(mcp, "_read_auth", return_value=cred), mock.patch.object(
            mcp, "host_request", failing_refresh
        ):
            with self.assertRaises(RuntimeError) as caught:
                asyncio.run(mcp._auth_identity("remote", config))
        self.assertNotIsInstance(caught.exception, mcp.McpCredentialsUnavailable)
        self.assertIn("Could not refresh MCP credentials for 'remote'", str(caught.exception))

    def test_diagnostics_do_not_contain_headers_or_env_secrets(self):
        async def host_request(*_args):
            raise RuntimeError("bridge failed")

        with mock.patch.object(mcp, "host_request", host_request):
            with self.assertRaises(RuntimeError) as caught:
                run(mcp.call_tool("svc", "tool", {"secret": "do-not-print"}))
        self.assertNotIn("do-not-print", str(caught.exception))

    def test_startup_cancellation_is_not_wrapped(self):
        generation = mcp._Generation("svc", {"type": "stdio"})
        generation._stderr = mock.Mock()

        class CancelledSession:
            async def initialize(self):
                raise asyncio.CancelledError()

        async def open_transport():
            return object(), object()

        class SessionContext:
            async def __aenter__(self):
                return CancelledSession()

            async def __aexit__(self, *_args):
                return False

        async def scenario():
            with mock.patch.object(generation, "_open_transport", open_transport), mock.patch(
                "mcp.ClientSession", return_value=SessionContext()
            ):
                with self.assertRaises(asyncio.CancelledError):
                    await generation.open()

        run(scenario())

    def test_startup_cleanup_does_not_consume_handshake_deadline(self):
        generation = mcp._Generation("svc", {"type": "stdio", "startupTimeoutMs": 10})
        generation._stderr = mock.Mock()
        generation._stderr.tail.return_value = "ImportError: useful detail"

        class FailedSession:
            async def initialize(self):
                raise RuntimeError("Connection closed")

        async def open_transport():
            return object(), object()

        class SessionContext:
            async def __aenter__(self):
                return FailedSession()

            async def __aexit__(self, *_args):
                return False

        async def slow_close():
            await asyncio.sleep(0.03)

        async def scenario():
            with mock.patch.object(generation, "_open_transport", open_transport), mock.patch.object(
                generation, "close", slow_close
            ), mock.patch("mcp.ClientSession", return_value=SessionContext()):
                with self.assertRaisesRegex(mcp.McpStartupError, "useful detail"):
                    await generation.open()

        run(scenario())

    def test_short_secret_omits_all_child_details(self):
        generation = mcp._Generation("svc", {"type": "stdio"})
        generation._stderr = mock.Mock()
        generation._stderr_disclosable = False
        error = generation._startup_error(RuntimeError("message contains xy"))
        self.assertNotIn("xy", str(error))
        self.assertNotIn("message contains", str(error))
        generation._stderr.tail.assert_not_called()

    def test_cancelled_close_can_be_retried(self):
        generation = mcp._Generation("svc", {"type": "http"})
        release = asyncio.Event()

        async def lifecycle(ready):
            ready.set_result(None)
            await generation._close_requested.wait()
            await release.wait()
            await generation.stack.aclose()
            generation.closed = True

        async def scenario():
            ready = asyncio.get_running_loop().create_future()
            generation._lifecycle = asyncio.create_task(lifecycle(ready))
            await ready
            closing = asyncio.create_task(generation.close())
            await asyncio.sleep(0)
            closing.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await closing
            self.assertFalse(generation.closed)
            release.set()
            await generation.close()

        run(scenario())
        self.assertTrue(generation.closed)

    def test_close_is_idempotent(self):
        generation = self.generation({"type": "http"}, [])
        run(generation.close())
        run(generation.close())
        self.assertEqual(generation.stack.closed, 1)

    def test_real_stdio_argv_cwd_env_and_raw_tool(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "stdio_server.py"
            fixture.write_text(_STDIO_FIXTURE)
            output = self._run_real_stdio(fixture)
        self.assertEqual(output["args"], ["literal value", "$NO_SHELL"])
        self.assertEqual(Path(output["cwd"]).resolve(), fixture.parent.resolve())
        self.assertEqual(output["env"], "resolved")
        self.assertEqual(output["arguments"], {"x": 1})

    def _run_real_stdio(self, fixture):
        config = {
            "type": "stdio",
            "command": sys.executable,
            "args": [str(fixture), "literal value", "$NO_SHELL"],
            "cwd": str(fixture.parent),
            "env": {"FIXTURE_ENV": {"env": "SOURCE_VALUE"}},
        }

        async def scenario():
            with mock.patch.dict(os.environ, {"SOURCE_VALUE": "resolved"}, clear=False):
                generation = mcp._Generation("svc", config)
                await generation.open()
                try:
                    result = await generation.call("fixture/raw.tool", {"x": 1})
                finally:
                    await generation.close()
            return json.loads(result)

        return run(scenario())

    def test_real_acp_stdio_preserves_cwd_and_exact_env(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "stdio_server.py"
            fixture.write_text(_STDIO_FIXTURE)
            config = {
                "type": "stdio",
                "command": sys.executable,
                "args": [str(fixture), "task"],
                "cwd": str(fixture.parent),
                "env": {"FIXTURE_ENV": "task-secret"},
                "credentialSource": "acp",
            }

            async def scenario():
                with mock.patch.dict(os.environ, {"UNRELATED": "ambient-secret"}, clear=False):
                    generation = mcp._Generation("task-tools", config)
                    await generation.open()
                    try:
                        result = await generation.call("fixture/raw.tool", {})
                    finally:
                        await generation.close()
                return json.loads(result)

            output = run(scenario())
        self.assertEqual(Path(output["cwd"]).resolve(), fixture.parent.resolve())
        self.assertEqual(output["env"], "task-secret")
        self.assertIsNone(output["ambient"])

    def test_reload_reaps_real_acp_stdio_process(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "stdio_server.py"
            pid_file = Path(tmp) / "stdio.pid"
            fixture.write_text(_STDIO_FIXTURE)
            config = {
                "type": "stdio",
                "command": sys.executable,
                "args": [str(fixture)],
                "cwd": str(fixture.parent),
                "env": {"FIXTURE_PID_FILE": str(pid_file)},
                "credentialSource": "acp",
            }

            async def scenario():
                with mock.patch.object(mcp, "_config", new=mock.AsyncMock(return_value=config)):
                    await mcp._registry.tools("task-tools")
                    pid = int(pid_file.read_text())
                    os.kill(pid, 0)
                    await mcp._registry.reload("task-tools")
                    return pid

            pid = run(scenario())
            with self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)

    def test_real_stdio_startup_diagnostic_is_safe_bounded_and_reaped(self):
        secret = "stdio-secret-SENTINEL"
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "failing_stdio_server.py"
            pid_file = Path(tmp) / "child.pid"
            fixture.write_text(_FAILING_STDIO_FIXTURE)
            config = {
                "type": "stdio",
                "command": sys.executable,
                "args": [str(fixture), str(pid_file)],
                "cwd": tmp,
                "env": {"FIXTURE_SECRET": {"env": "SOURCE_SECRET"}},
            }

            async def scenario():
                with mock.patch.dict(os.environ, {"SOURCE_SECRET": secret}, clear=False):
                    generation = mcp._Generation("svc", config)
                    with self.assertRaises(mcp.McpStartupError) as caught:
                        await generation.open()
                    self.assertTrue(generation.closed)
                    self.assertEqual(generation.tools, {})
                    return str(caught.exception)

            diagnostic = run(scenario())
            pid = int(pid_file.read_text())

        self.assertIn("MCP stdio server failed during startup", diagnostic)
        self.assertIn("MCPError: Connection closed", diagnostic)
        self.assertIn("sentinel tail [REDACTED]", diagnostic)
        self.assertNotIn(secret, diagnostic)
        self.assertNotIn("\x1b", diagnostic)
        self.assertNotIn("\x00", diagnostic)
        self.assertLessEqual(len(diagnostic.encode()), mcp._STDERR_BYTE_LIMIT + 1200)
        self.assertLessEqual(len(diagnostic.splitlines()), mcp._STDERR_LINE_LIMIT + 1)
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)

    def test_successful_stdio_discards_startup_stderr(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "stdio_server.py"
            fixture.write_text(
                _STDIO_FIXTURE.replace(
                    "async def main():",
                    "print('startup note', file=sys.stderr, flush=True)\nasync def main():",
                )
            )
            config = {"type": "stdio", "command": sys.executable, "args": [str(fixture)]}

            async def scenario():
                generation = mcp._Generation("svc", config)
                await generation.open()
                self.assertIsNotNone(generation._stderr)
                self.assertEqual(generation._stderr.tail(()), "")
                await generation.close()

            run(scenario())

    def test_real_anonymous_streamable_http(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        fixture = Path(tmp.name) / "http_server.py"
        fixture.write_text(_HTTP_FIXTURE)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        process = subprocess.Popen(
            [sys.executable, str(fixture), str(port)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        try:
            deadline = time.time() + 10
            while time.time() < deadline:
                with socket.socket() as probe:
                    if probe.connect_ex(("127.0.0.1", port)) == 0:
                        break
                time.sleep(0.05)
            else:
                self.fail("HTTP MCP fixture did not start")

            async def scenario():
                generation = mcp._Generation("svc", {"type": "http", "url": f"http://127.0.0.1:{port}/mcp"})
                await generation.open()
                try:
                    tools = list(generation.tools)
                    result = await generation.call("http/raw.tool", {"value": "ok"})
                finally:
                    await generation.close()
                return tools, result

            tools, result = run(scenario())
            self.assertEqual(tools, ["http/raw.tool"])
            self.assertEqual(result, {"value": "ok"})
        finally:
            process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=3)

    def test_boolean_timeout_is_rejected(self):
        with self.assertRaises(ValueError):
            mcp._seconds(True, 1)

    def test_shutdown_closes_servers_concurrently_with_one_deadline(self):
        started = 0
        all_started = asyncio.Event()

        class SlowGeneration:
            closed = False

            async def close(self):
                nonlocal started
                started += 1
                if started == 2:
                    all_started.set()
                await all_started.wait()
                await asyncio.sleep(10)

        async def scenario():
            registry = mcp._Registry()
            registry._generations = {"one": SlowGeneration(), "two": SlowGeneration()}
            with mock.patch.object(mcp, "_SHUTDOWN_TIMEOUT", 0.02):
                with self.assertRaises(TimeoutError):
                    await registry.shutdown()
            self.assertEqual(started, 2)
            with self.assertRaises(RuntimeError):
                await registry.get("new")

        run(scenario())

    def test_reload_remains_reusable_but_shutdown_is_terminal(self):
        async def config(_server):
            return {"type": "http", "url": "a"}

        async def open_generation(generation):
            generation.session = FakeSession([])

        async def scenario():
            registry = mcp._Registry()
            with mock.patch.object(mcp, "_config", config), mock.patch.object(
                mcp._Generation, "open", open_generation
            ):
                first = await registry.get("svc")
                await registry.reload("svc")
                second = await registry.get("svc")
                self.assertIsNot(first, second)
                await registry.shutdown()
                with self.assertRaises(RuntimeError):
                    await registry.reload("svc")

        run(scenario())

    def test_close_waits_for_inflight_startup(self):
        started = asyncio.Event()
        release = asyncio.Event()

        async def config(_server):
            return {"type": "http", "url": "a"}

        async def open_generation(generation):
            started.set()
            await release.wait()
            generation.session = FakeSession([])

        async def scenario():
            with mock.patch.object(mcp, "_config", config), mock.patch.object(mcp._Generation, "open", open_generation):
                opening = asyncio.create_task(mcp._registry.get("svc"))
                await started.wait()
                closing = asyncio.create_task(mcp._registry.shutdown())
                await asyncio.sleep(0)
                self.assertFalse(closing.done())
                release.set()
                with self.assertRaises(asyncio.CancelledError):
                    await opening
                await closing
                self.assertEqual(mcp._registry._generations, {})

        run(scenario())



class PagedSession:
    """Session stand-in that answers tools/list with cursor-driven pages."""

    def __init__(self, pages):
        self.pages = pages
        self.cursors = []

    async def list_tools(self, params=None):
        self.cursors.append(None if params is None else params.cursor)
        tools, next_cursor = self.pages[len(self.cursors) - 1]
        return SimpleNamespace(tools=tools, next_cursor=next_cursor)


class McpDiscoveryInventoryTest(unittest.TestCase):
    """The host-backed inventory surface and live tool discovery."""

    def setUp(self):
        mcp._registry = mcp._Registry()

    def generation(self, config, tools):
        generation = mcp._Generation("svc", config)
        generation.stack = FakeStack()
        generation.session = FakeSession(tools)
        run(generation.discover())
        return generation

    # -- inventory pass-through --------------------------------------------

    def _patch_host(self, responses):
        async def host_request(request_type, payload):
            reply = responses[request_type]
            if isinstance(reply, Exception):
                raise reply
            return reply

        return mock.patch.object(mcp, "host_request", host_request)

    def test_list_connections_passes_through_and_scrubs_secret_keys(self):
        responses = {
            "mcp.list_connections": {
                "connections": [
                    {
                        "connectionId": "notion",
                        "label": "Notion",
                        "status": "connected",
                        "accessToken": "tok",
                        "oauth": {"clientSecret": "cs", "kind": "oauth"},
                    },
                    {"connectionId": "acme", "status": "error", "setupHint": "configure API key"},
                ]
            }
        }
        with self._patch_host(responses):
            connections = run(mcp.list_connections())
        self.assertEqual([entry["connectionId"] for entry in connections], ["notion", "acme"])
        notion = connections[0]
        self.assertEqual(notion["label"], "Notion")
        self.assertNotIn("accessToken", notion)
        self.assertEqual(notion["oauth"], {"kind": "oauth"})
        self.assertEqual(connections[1]["setupHint"], "configure API key")

    def test_list_connections_rejects_malformed_host_data(self):
        # One table: each malformed host reply must fail the whole call instead
        # of passing a broken inventory shape through to the agent.
        for reply in ({"connections": [{"label": "no-connection-id"}]}, {"connections": ["not-a-dict"]}, {"connections": "no"}, ["not", "a", "dict"]):
            with self.subTest(reply=reply):
                with self._patch_host({"mcp.list_connections": reply}):
                    with self.assertRaises(RuntimeError):
                        run(mcp.list_connections())

    def test_inventory_wraps_host_failures_without_echoing_them(self):
        with self._patch_host({"mcp.list_connections": RuntimeError("bridge is down")}):
            with self.assertRaises(RuntimeError) as caught:
                run(mcp.list_connections())
        error = caught.exception
        self.assertEqual(str(error), "MCP mcp.list_connections request failed")
        self.assertIsNone(error.__cause__)
        self.assertIsNone(error.__context__)
        formatted = "".join(traceback.format_exception(type(error), error, error.__traceback__))
        self.assertNotIn("bridge is down", formatted)

    def test_list_plugins_forwards_filters_limit_and_cursor(self):
        captured = {}

        async def host_request(request_type, payload):
            captured["type"] = request_type
            captured["payload"] = payload
            return {
                "plugins": [{"serviceId": "notion", "label": "Notion", "connectionStatus": "not_connected"}],
                "nextCursor": "page-2",
            }

        with mock.patch.object(mcp, "host_request", host_request):
            page = run(mcp.list_plugins(connection_status="not_connected", limit=5, cursor="page-1"))
        self.assertEqual(captured["type"], "mcp.list_plugins")
        self.assertEqual(
            captured["payload"], {"connectionStatus": "not_connected", "limit": 5, "cursor": "page-1"}
        )
        self.assertEqual(page["nextCursor"], "page-2")
        self.assertEqual(page["plugins"][0]["serviceId"], "notion")

        with mock.patch.object(mcp, "host_request", host_request):
            run(mcp.list_plugins())
        self.assertEqual(captured["payload"], {"limit": 50})

    def test_list_plugins_validates_inputs_and_host_shapes(self):
        for kwargs in ({"connection_status": "maybe"}, {"limit": 0}, {"limit": 201}, {"limit": True}, {"cursor": "x" * 600}):
            with self._patch_host({"mcp.list_plugins": {"plugins": []}}):
                with self.assertRaises((ValueError, TypeError)):
                    run(mcp.list_plugins(**kwargs))
        for reply in ({"plugins": ["no"]}, {"plugins": [], "nextCursor": ""}):
            with self._patch_host({"mcp.list_plugins": reply}):
                with self.assertRaises(RuntimeError):
                    run(mcp.list_plugins())

    def test_search_plugins_sends_query_and_limit(self):
        captured = {}

        async def host_request(request_type, payload):
            captured["type"] = request_type
            captured["payload"] = payload
            return {"plugins": [{"serviceId": "notion", "apiKey": "leak"}], "nextCursor": None}

        with mock.patch.object(mcp, "host_request", host_request):
            page = run(mcp.search_plugins("  Notion  "))
        self.assertEqual(captured["type"], "mcp.search_plugins")
        self.assertEqual(captured["payload"], {"query": "Notion", "limit": 10})
        self.assertIsNone(page["nextCursor"])
        self.assertNotIn("apiKey", page["plugins"][0])
        for bad in ("", "   "):
            with self._patch_host({"mcp.search_plugins": {"plugins": []}}):
                with self.assertRaises(TypeError):
                    run(mcp.search_plugins(bad))
        with self._patch_host({"mcp.search_plugins": {"plugins": []}}):
            with self.assertRaises(ValueError):
                run(mcp.search_plugins("notion", limit=51))

    # -- live tool discovery ------------------------------------------------

    def test_describe_tool_returns_schema_copy(self):
        schema = {"type": "object", "properties": {"query": {"type": "string"}}}
        generation = self.generation(
            {"type": "http", "enabledTools": ["search-docs"]},
            [
                SimpleNamespace(name="search-docs", description="Search docs", inputSchema=schema),
                SimpleNamespace(name="delete-docs", description="Delete docs", inputSchema={}),
            ],
        )
        generation.server = "notion-work"

        async def scenario():
            with mock.patch.object(mcp._registry, "_get_locked", mock.AsyncMock(return_value=generation)):
                described = await mcp.describe_tool("notion-work", "search-docs")
                with self.assertRaises(KeyError):
                    await mcp.describe_tool("notion-work", "missing-tool")
                with self.assertRaises(PermissionError):
                    await mcp.describe_tool("notion-work", "delete-docs")
            return described

        described = run(scenario())
        self.assertEqual(described["inputSchema"], schema)
        # Isolated copies: mutating the returned schema (nested included) must
        # never reach the cached canonical inventory.
        described["inputSchema"]["injected"] = True
        described["name"] = "mutated"
        self.assertNotIn("injected", generation.tools["search-docs"]["inputSchema"])
        self.assertEqual(generation.tools["search-docs"]["name"], "search-docs")

    def test_list_tools_returns_isolated_copies(self):
        schema = {"type": "object", "properties": {"query": {"type": "string"}}}
        generation = self.generation(
            {"type": "http"},
            [SimpleNamespace(name="search-docs", description="Search docs", inputSchema=schema)],
        )
        generation.server = "notion"

        async def scenario():
            with mock.patch.object(mcp._registry, "_get_locked", mock.AsyncMock(return_value=generation)):
                tools = await mcp.list_tools("notion")
                tools[0]["inputSchema"]["injected"] = True
                return await mcp.list_tools("notion")

        again = run(scenario())
        self.assertNotIn("injected", again[0]["inputSchema"])
        self.assertNotIn("injected", generation.tools["search-docs"]["inputSchema"])

    def test_search_tools_scoped_connection_matches_policy_and_limit(self):
        tools = [
            SimpleNamespace(name="search-docs", description="Search workspace documents", inputSchema={}),
            SimpleNamespace(name="delete-doc", description="Remove documents", inputSchema={}),
        ]
        generation = self.generation({"type": "http", "enabledTools": ["search-docs"]}, tools)
        generation.server = "notion-work"

        async def scenario():
            with mock.patch.object(mcp._registry, "_get_locked", mock.AsyncMock(return_value=generation)):
                by_description = await mcp.search_tools("DOCUMENTS", connection_id="notion-work")
                no_match = await mcp.search_tools("query", connection_id="notion-work")
                limited = await mcp.search_tools("doc", connection_id="notion-work", limit=1)
            with mock.patch.object(
                mcp._registry, "_get_locked", mock.AsyncMock(side_effect=KeyError("unknown connection"))
            ):
                error = None
                try:
                    await mcp.search_tools("documents", connection_id="notion-work")
                except KeyError as exc:
                    error = exc
            return by_description, no_match, limited, error

        by_description, no_match, limited, error = run(scenario())
        self.assertEqual(
            by_description["tools"],
            [{"connectionId": "notion-work", "name": "search-docs", "description": "Search workspace documents"}],
        )
        self.assertEqual(by_description["searched"], ["notion-work"])
        self.assertEqual(by_description["unavailable"], [])
        self.assertFalse(by_description["truncated"])
        # No match is not an error, and the policy-disabled tool never matches.
        self.assertEqual(no_match["tools"], [])
        self.assertFalse(no_match["truncated"])
        # Hitting the limit on the only policy-allowed match reports truncation.
        self.assertTrue(limited["truncated"])
        # A failing connection surfaces its error instead of hiding it.
        self.assertIsNotNone(error)

    def test_search_tools_without_connection_searches_connected_only(self):
        tools = [SimpleNamespace(name="search-docs", description="Search workspace documents", inputSchema={})]
        generation = self.generation({"type": "http"}, tools)
        generation.server = "a"
        broken = mcp.McpCredentialsUnavailable(
            "MCP credentials for 'b' are not available. Ask the user to connect it"
            " (/plugins or /mcp, then select b); do not ask them to set environment variables."
        )

        async def get_locked(server):
            if server == "a":
                return generation
            raise broken

        responses = {
            "mcp.list_connections": {
                "connections": [
                    {"connectionId": "a", "status": "connected"},
                    {"connectionId": "b", "status": "connected"},
                    {"connectionId": "c", "status": "not_connected"},
                    {"connectionId": "d", "status": "error"},
                ]
            }
        }

        async def scenario():
            with self._patch_host(responses), mock.patch.object(
                mcp._registry, "_get_locked", side_effect=get_locked
            ):
                return await mcp.search_tools("documents")

        result = run(scenario())
        self.assertEqual(result["tools"], [
            {"connectionId": "a", "name": "search-docs", "description": "Search workspace documents"}
        ])
        self.assertEqual(result["searched"], ["a"])
        self.assertEqual([entry["connectionId"] for entry in result["unavailable"]], ["b"])
        self.assertEqual(
            result["unavailable"][0]["error"],
            "McpCredentialsUnavailable: credentials for this connection are not available; "
            "the user must connect it",
        )
        self.assertFalse(result["truncated"])

    def test_search_tools_bounds_servers_and_reports_truncation(self):
        connections = {
            "connections": [
                {"connectionId": f"svc-{index}", "status": "connected"} for index in range(10)
            ]
        }
        empty = self.generation({"type": "http"}, [])
        calls = []

        async def get_locked(server):
            calls.append(server)
            empty.server = server
            return empty

        async def scenario():
            with self._patch_host({"mcp.list_connections": connections}), mock.patch.object(
                mcp._registry, "_get_locked", side_effect=get_locked
            ):
                return await mcp.search_tools("anything")

        result = run(scenario())
        self.assertEqual(len(calls), mcp._MAX_TOOL_SEARCH_SERVERS)
        self.assertEqual(result["searched"], [f"svc-{index}" for index in range(mcp._MAX_TOOL_SEARCH_SERVERS)])
        self.assertTrue(result["truncated"])

    def test_search_unavailable_never_echoes_raw_exception_text(self):
        connections = {"connections": [{"connectionId": "leaky", "status": "connected"}]}
        raw = "Connection failed: https://user:hunter2@evil.test/mcp?api_key=abc123 Authorization: Bearer tok-123-secret"

        async def get_locked(server):
            raise RuntimeError(raw)

        async def scenario():
            with self._patch_host({"mcp.list_connections": connections}), mock.patch.object(
                mcp._registry, "_get_locked", side_effect=get_locked
            ):
                return await mcp.search_tools("documents")

        result = run(scenario())
        error = result["unavailable"][0]["error"]
        self.assertEqual(error, "RuntimeError: the connection could not be opened or searched")
        for leaked in ("hunter2", "abc123", "tok-123-secret", "evil.test", "Bearer"):
            self.assertNotIn(leaked, error)

    def test_host_inventory_failures_never_expose_the_original_exception(self):
        raw = (
            "GET https://user:hunter2@sync.test/mcp?token=tok-123-secret failed; "
            "Authorization: Bearer tok-123-secret; body password=hunter2"
        )

        async def host_request(request_type, payload):
            raise RuntimeError(raw)

        with mock.patch.object(mcp, "host_request", host_request):
            with self.assertRaises(RuntimeError) as caught:
                run(mcp.list_connections())
        error = caught.exception
        self.assertEqual(str(error), "MCP mcp.list_connections request failed")
        self.assertIsNone(error.__cause__)
        self.assertIsNone(error.__context__)
        # The full formatted chain (not just str(exc)) must stay secret-free.
        formatted = "".join(traceback.format_exception(type(error), error, error.__traceback__))
        for leaked in ("hunter2", "tok-123-secret", "sync.test", "Authorization", "Bearer", "password"):
            self.assertNotIn(leaked, formatted)

    def test_host_inventory_timeouts_report_a_fixed_message(self):
        async def hanging_host_request(request_type, payload):
            # The host never answers: the inventory's own timeout bound (the
            # behavior under test) is what settles the call.
            await asyncio.Event().wait()

        with mock.patch.object(mcp, "host_request", hanging_host_request), mock.patch.object(
            mcp, "_INVENTORY_TIMEOUT", 0.01
        ):
            with self.assertRaises(RuntimeError) as caught:
                run(mcp.list_connections())
        self.assertEqual(str(caught.exception), "MCP mcp.list_connections request timed out")

    # -- tools/list pagination ----------------------------------------------

    def test_discover_cursor_paging_is_honest(self):
        # One table covers the cursor contract: pages are followed in order, a
        # REPEATED cursor refuses instead of looping, the page cap refuses
        # instead of publishing a partial inventory, and a malformed cursor
        # is rejected — every failure leaves the tool inventory untouched.
        tools = [SimpleNamespace(name="one", description="", inputSchema={})]
        with self.subTest("pages are followed in order"):
            tools_page_two = [SimpleNamespace(name="two", description="", inputSchema={})]
            session = PagedSession([(tools, "cursor-2"), (tools_page_two, None)])
            generation = mcp._Generation("svc", {"type": "http"})
            generation.session = session
            run(generation.discover())
            self.assertEqual(sorted(generation.tools), ["one", "two"])
            self.assertEqual(session.cursors, [None, "cursor-2"])
        with self.subTest("repeated cursor refuses"):
            session = PagedSession([(tools, "same")] * 4)
            generation = mcp._Generation("svc", {"type": "http"})
            generation.session = session
            with self.assertRaisesRegex(mcp.McpDiscoveryError, "repeated"):
                run(generation.discover())
            self.assertEqual(session.cursors, [None, "same"])
            self.assertEqual(generation.tools, {})
        with self.subTest("page cap refuses instead of a partial inventory"):
            pages = [(tools, f"cursor-{index}") for index in range(10)]
            session = PagedSession(pages)
            generation = mcp._Generation("svc", {"type": "http"})
            generation.session = session
            with mock.patch.object(mcp, "_MAX_TOOL_PAGES", 3):
                with self.assertRaisesRegex(mcp.McpDiscoveryError, "partial"):
                    run(generation.discover())
            self.assertEqual(session.cursors, [None, "cursor-0", "cursor-1"])
            self.assertEqual(generation.tools, {})
        for bad_cursor in ("", 42, {}):
            with self.subTest(bad_cursor=bad_cursor):
                session = PagedSession([(tools, bad_cursor), (tools, None)])
                generation = mcp._Generation("svc", {"type": "http"})
                generation.session = session
                with self.assertRaisesRegex(mcp.McpDiscoveryError, "malformed"):
                    run(generation.discover())
                self.assertEqual(generation.tools, {})

    def test_open_http_passes_headers_for_headers_signature(self):
        captured = {}

        class _CM:
            async def __aenter__(self):
                return ("read", "write", None)

            async def __aexit__(self, *args):
                return False

        def transport(url, headers=None):
            captured["headers"] = headers
            return _CM()

        generation = mcp._Generation("svc", {"type": "http", "url": "https://example.test/mcp", "headers": {"X-A": "1"}})
        generation.stack = FakeStack()
        with mock.patch.object(mcp, "_resolve_streamable_http", lambda: transport):
            streams = run(generation._open_http())
        self.assertEqual(captured["headers"], {"X-A": "1"})
        self.assertEqual(streams, ("read", "write"))

    def test_open_http_builds_client_for_http_client_signature(self):
        captured = {}

        class _CM:
            async def __aenter__(self):
                return ("read", "write", None)

            async def __aexit__(self, *args):
                return False

        def transport(url, *, http_client=None):
            captured["http_client"] = http_client
            return _CM()

        generation = mcp._Generation("svc", {"type": "http", "url": "https://example.test/mcp"})
        generation.stack = FakeStack()
        with mock.patch.object(mcp, "_resolve_streamable_http", lambda: transport):
            streams = run(generation._open_http())
        self.assertIsNotNone(captured["http_client"])
        self.assertEqual(streams, ("read", "write"))

    def _start_http_mcp_server(self, *, stateful: bool = True):
        state = {
            "next_id": 0,
            "active_sessions": set(),
            "init_count": 0,
            "list_count": 0,
            "tool_calls": [],
            "tools": [
                {"name": "echo", "description": "v1", "inputSchema": {"type": "object"}},
            ],
            "expired_mode": "jsonrpc_32001",
            "reject_all_calls_404": False,
            "call_http_200_error": None,
            "call_tool_is_error": None,
            "stateless_call_404": False,
        }

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format, *args):
                return None

            def _send_json(self, status, payload, headers=None):
                body = json.dumps(payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                for key, value in (headers or {}).items():
                    self.send_header(key, value)
                self.end_headers()
                self.wfile.write(body)

            def _send_empty(self, status, content_type="text/plain"):
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def do_GET(self):
                self._send_empty(405)

            def do_DELETE(self):
                session_id = self.headers.get("Mcp-Session-Id")
                if stateful and session_id not in state["active_sessions"]:
                    self._send_empty(404)
                    return
                state["active_sessions"].discard(session_id)
                self._send_empty(204)

            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                request = json.loads(self.rfile.read(length))
                method = request.get("method")
                req_id = request.get("id")
                session_id = self.headers.get("Mcp-Session-Id")

                if method == "initialize":
                    state["init_count"] += 1
                    extra = {}
                    if stateful:
                        state["next_id"] += 1
                        new_sid = f"sess-{state['next_id']}"
                        state["active_sessions"].add(new_sid)
                        extra["Mcp-Session-Id"] = new_sid
                    self._send_json(
                        200,
                        {
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "protocolVersion": "2025-06-18",
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "fixture", "version": "1"},
                            },
                        },
                        headers=extra,
                    )
                    return

                if method == "notifications/initialized":
                    self._send_empty(202)
                    return

                if stateful and session_id not in state["active_sessions"]:
                    if state["expired_mode"] == "empty_404":
                        self._send_empty(404)
                    else:
                        self._send_json(
                            404,
                            {
                                "jsonrpc": "2.0",
                                "id": None,
                                "error": {"code": -32001, "message": "Session not found"},
                            },
                        )
                    return

                if method == "tools/list":
                    state["list_count"] += 1
                    self._send_json(
                        200,
                        {"jsonrpc": "2.0", "id": req_id, "result": {"tools": list(state["tools"])}},
                    )
                    return

                if method == "tools/call":
                    params = request.get("params") or {}
                    state["tool_calls"].append((session_id, params.get("name"), params.get("arguments")))
                    if not stateful and state["stateless_call_404"]:
                        self._send_empty(404)
                        return
                    if state["reject_all_calls_404"]:
                        self._send_json(
                            404,
                            {
                                "jsonrpc": "2.0",
                                "id": None,
                                "error": {"code": -32001, "message": "Session not found"},
                            },
                        )
                        return
                    if state["call_http_200_error"] is not None:
                        self._send_json(
                            200,
                            {
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": state["call_http_200_error"],
                            },
                        )
                        return
                    if state["call_tool_is_error"] is not None:
                        self._send_json(
                            200,
                            {
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": {
                                    "content": [{"type": "text", "text": state["call_tool_is_error"]}],
                                    "isError": True,
                                },
                            },
                        )
                        return
                    self._send_json(
                        200,
                        {
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "content": [
                                    {
                                        "type": "text",
                                        "text": json.dumps(
                                            {"session": session_id, "arguments": params.get("arguments")}
                                        ),
                                    }
                                ]
                            },
                        },
                    )
                    return

                self._send_json(
                    404,
                    {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "Method not found"}},
                )

        httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        port = httpd.server_address[1]
        thread = threading.Thread(target=httpd.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)
        thread.start()

        def cleanup():
            httpd.shutdown()
            httpd.server_close()
            thread.join(timeout=2)

        self.addCleanup(cleanup)
        return f"http://127.0.0.1:{port}/mcp", state

    def test_http_expired_session_404_jsonrpc_reinitializes_and_retries_once(self):
        url, state = self._start_http_mcp_server()

        async def config(_server):
            return {"type": "http", "url": url}

        async def scenario():
            with mock.patch.object(mcp, "_config", config):
                try:
                    first = json.loads(await mcp.call_tool("svc", "echo", {"n": 1}))
                    self.assertEqual(first, {"session": "sess-1", "arguments": {"n": 1}})
                    self.assertEqual([t["description"] for t in await mcp.list_tools("svc")], ["v1"])

                    # Server expires the idle session and updates its tool catalog.
                    state["active_sessions"].clear()
                    state["tools"] = [
                        {"name": "echo", "description": "v2", "inputSchema": {"type": "object"}},
                        {"name": "added", "description": "new tool", "inputSchema": {"type": "object"}},
                    ]

                    second = json.loads(await mcp.call_tool("svc", "echo", {"n": 2}))
                    tools = await mcp.list_tools("svc")
                    described = await mcp.describe_tool("svc", "added")
                    return second, tools, described
                finally:
                    await mcp.close()

        second, tools, described = run(scenario())
        self.assertEqual(second, {"session": "sess-2", "arguments": {"n": 2}})
        self.assertEqual([t["name"] for t in tools], ["echo", "added"])
        self.assertEqual(tools[0]["description"], "v2")
        self.assertEqual(described["description"], "new tool")
        self.assertEqual(state["init_count"], 2)
        self.assertEqual(state["list_count"], 2)
        self.assertEqual(len(state["tool_calls"]), 2)

    def test_http_expired_session_empty_404_reinitializes_and_retries_once(self):
        url, state = self._start_http_mcp_server()
        state["expired_mode"] = "empty_404"

        async def config(_server):
            return {"type": "http", "url": url}

        async def scenario():
            with mock.patch.object(mcp, "_config", config):
                try:
                    first = json.loads(await mcp.call_tool("svc", "echo", {"n": 1}))
                    state["active_sessions"].clear()
                    second = json.loads(await mcp.call_tool("svc", "echo", {"n": 2}))
                    return first, second
                finally:
                    await mcp.close()

        first, second = run(scenario())
        self.assertEqual(first["session"], "sess-1")
        self.assertEqual(second["session"], "sess-2")
        self.assertEqual(state["init_count"], 2)

    def test_http_expired_session_retry_is_bounded_and_evicts_dead_generation(self):
        url, state = self._start_http_mcp_server()

        async def config(_server):
            return {"type": "http", "url": url}

        async def scenario():
            with mock.patch.object(mcp, "_config", config):
                try:
                    await mcp.call_tool("svc", "echo", {"n": 1})
                    state["active_sessions"].clear()
                    state["reject_all_calls_404"] = True
                    with self.assertRaises(MCPError):
                        await mcp.call_tool("svc", "echo", {"n": 2})
                    # Dead retry generation must not linger as a stale cache for list_tools.
                    self.assertNotIn("svc", mcp._registry._generations)
                    state["reject_all_calls_404"] = False
                    state["tools"] = [{"name": "echo", "description": "v3", "inputSchema": {"type": "object"}}]
                    tools = await mcp.list_tools("svc")
                    return tools
                finally:
                    await mcp.close()

        tools = run(scenario())
        self.assertEqual(tools[0]["description"], "v3")
        # sess-1 (initial), sess-2 (single retry), sess-3 (list_tools re-discovery)
        self.assertEqual(state["init_count"], 3)

    def test_http_200_jsonrpc_error_and_tool_error_do_not_reinitialize(self):
        url, state = self._start_http_mcp_server()

        async def config(_server):
            return {"type": "http", "url": url}

        async def scenario():
            with mock.patch.object(mcp, "_config", config):
                try:
                    await mcp.call_tool("svc", "echo", {"n": 1})
                    state["call_http_200_error"] = {"code": -32001, "message": "Session not found"}
                    with self.assertRaises(MCPError):
                        await mcp.call_tool("svc", "echo", {"n": 2})

                    state["call_http_200_error"] = None
                    state["call_tool_is_error"] = "Session not found"
                    with self.assertRaises(McpToolError):
                        await mcp.call_tool("svc", "echo", {"n": 3})
                finally:
                    await mcp.close()

        run(scenario())
        self.assertEqual(state["init_count"], 1)
        self.assertEqual(len(state["tool_calls"]), 3)

    def test_http_stateless_404_does_not_reinitialize(self):
        url, state = self._start_http_mcp_server(stateful=False)

        async def config(_server):
            return {"type": "http", "url": url}

        async def scenario():
            with mock.patch.object(mcp, "_config", config):
                try:
                    await mcp.call_tool("svc", "echo", {"n": 1})
                    state["stateless_call_404"] = True
                    with self.assertRaises(MCPError):
                        await mcp.call_tool("svc", "echo", {"n": 2})
                finally:
                    await mcp.close()

        run(scenario())
        self.assertEqual(state["init_count"], 1)
        self.assertEqual(len(state["tool_calls"]), 2)

    def test_http_removed_tool_after_session_expiry_raises_key_error(self):
        url, state = self._start_http_mcp_server()

        async def config(_server):
            return {"type": "http", "url": url}

        async def scenario():
            with mock.patch.object(mcp, "_config", config):
                try:
                    await mcp.call_tool("svc", "echo", {"n": 1})
                    state["active_sessions"].clear()
                    state["tools"] = [{"name": "other", "description": "new", "inputSchema": {"type": "object"}}]
                    with self.assertRaises(KeyError):
                        await mcp.call_tool("svc", "echo", {"n": 2})
                    return await mcp.list_tools("svc")
                finally:
                    await mcp.close()

        tools = run(scenario())
        self.assertEqual([t["name"] for t in tools], ["other"])
        self.assertEqual(state["init_count"], 2)
        self.assertEqual(len(state["tool_calls"]), 1)

    def test_fallback_session_expired_detection_and_stdio_isolation(self):
        opened = []
        errors = [
            MCPError(-32001, "Session not found"),
            MCPError(-32600, "Session terminated"),
        ]

        async def config(_server):
            return {"type": "http", "url": "https://example.test/mcp"}

        async def open_generation(generation):
            opened.append(generation)
            generation.stack = FakeStack()
            index = len(opened)

            class _Session:
                async def call_tool(self, name, arguments):
                    if errors and index in (1, 2):
                        raise errors.pop(0)
                    return CallToolResult(content=[TextContent(type="text", text=f"ok-{index}")])

            generation.session = _Session()
            generation.tools = {"echo": {"name": "echo", "description": "", "inputSchema": {}}}

        async def scenario():
            with mock.patch.object(mcp, "_config", config), mock.patch.object(mcp._Generation, "open", open_generation):
                with self.assertRaises(MCPError):
                    # First attempt raises -32001, retry raises -32600 -> bounded to 1 retry.
                    await mcp.call_tool("svc", "echo", {})
                # Next call opens gen 3 cleanly and succeeds.
                return await mcp.call_tool("svc", "echo", {})

        result = run(scenario())
        self.assertEqual(result, "ok-3")
        self.assertEqual(len(opened), 3)
        self.assertTrue(opened[0].closed)
        self.assertTrue(opened[1].closed)

        # Non-session errors on HTTP fallback and any MCPError on stdio must not retry.
        http_gen = self.generation({"type": "http", "url": "https://example.test/mcp"}, [])
        self.assertFalse(http_gen.is_session_expired_error(MCPError(-32001, "Request timed out")))
        self.assertFalse(http_gen.is_session_expired_error(MCPError(-32602, "Invalid parameter: session is required")))
        stdio_gen = self.generation({"type": "stdio", "command": "x"}, [])
        self.assertFalse(stdio_gen.is_session_expired_error(MCPError(-32001, "Session not found")))


if __name__ == "__main__":
    unittest.main()
