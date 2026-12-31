from __future__ import annotations

import asyncio
import io
import os
import re
import sys
import threading
from contextlib import AsyncExitStack
from typing import Any

from . import McpCredentialsUnavailable, McpDiscoveryError, McpStartupError

mcp_mod = sys.modules[__package__]

class _StderrTail(io.TextIOBase):
    """A pipe-backed, bounded stderr tail that is safe for subprocess writers."""

    def __init__(self) -> None:
        self._read_fd, self._write_fd = os.pipe()
        self._buffer = bytearray()
        self._lock = threading.Lock()
        self._capture = True
        self._pipe_closed = False
        self._reader = threading.Thread(target=self._drain, name="mcp-stderr-drain", daemon=True)
        self._reader.start()

    def fileno(self) -> int:
        return self._write_fd

    def writable(self) -> bool:
        return True

    def write(self, value: str) -> int:
        data = value.encode("utf-8", errors="replace")
        os.write(self._write_fd, data)
        return len(value)

    def flush(self) -> None:
        return None

    def _drain(self) -> None:
        try:
            while chunk := os.read(self._read_fd, 4096):
                with self._lock:
                    if not self._capture:
                        continue
                    self._buffer.extend(chunk)
                    if len(self._buffer) > mcp_mod._STDERR_BYTE_LIMIT:
                        del self._buffer[: len(self._buffer) - mcp_mod._STDERR_BYTE_LIMIT]
                    lines = self._buffer.splitlines(keepends=True)
                    if len(lines) > mcp_mod._STDERR_LINE_LIMIT:
                        self._buffer[:] = b"".join(lines[-mcp_mod._STDERR_LINE_LIMIT:])
        finally:
            os.close(self._read_fd)

    def stop_capture(self) -> None:
        with self._lock:
            self._capture = False
            self._buffer.clear()

    def tail(self, secrets: tuple[str, ...], private_values: tuple[str, ...] = ()) -> str:
        with self._lock:
            raw = bytes(self._buffer)
        return mcp_mod._sanitize_diagnostic(raw.decode("utf-8", errors="replace"), secrets, private_values)

    def close(self) -> None:
        if self._pipe_closed:
            return
        self._pipe_closed = True
        os.close(self._write_fd)
        self._reader.join(timeout=1)
        super().close()


class _Generation:
    def __init__(self, server: str, config: dict[str, Any]):
        self.server = server
        self.config = config
        self.stack = AsyncExitStack()
        self.session: Any = None
        self.tools: dict[str, dict[str, Any]] = {}
        self.closed = False
        self.session_expired = False
        self._call_lock = asyncio.Lock()
        self._stderr: _StderrTail | None = None
        self._stderr_secrets: tuple[str, ...] = ()
        self._stderr_disclosable = True
        self._diagnostic_private_values: tuple[str, ...] = ()
        self._close_requested = asyncio.Event()
        self._lifecycle: asyncio.Task[None] | None = None

    @property
    def startup_timeout(self) -> float:
        return mcp_mod._seconds(self.config.get("startupTimeoutMs"), mcp_mod._DEFAULT_STARTUP_TIMEOUT)

    @property
    def call_timeout(self) -> float:
        return mcp_mod._seconds(self.config.get("callTimeoutMs"), mcp_mod._DEFAULT_CALL_TIMEOUT)

    async def open(self) -> None:
        if self._lifecycle is not None:
            raise RuntimeError("MCP generation has already started")
        ready = asyncio.get_running_loop().create_future()
        self._lifecycle = asyncio.create_task(self._run_lifecycle(ready))
        try:
            await asyncio.shield(ready)
        except BaseException:
            if ready.done():
                self._close_requested.set()
            else:
                self._lifecycle.cancel()
            try:
                await asyncio.shield(self._lifecycle)
            except BaseException:
                pass
            raise

    async def _run_lifecycle(self, ready: asyncio.Future[None]) -> None:
        startup_failure: Exception | None = None
        try:
            try:
                async with asyncio.timeout(self.startup_timeout):
                    read, write = await self._open_transport()
                    from mcp import ClientSession

                    self.session = await self.stack.enter_async_context(
                        ClientSession(read, write, read_timeout_seconds=self.call_timeout)
                    )
                    try:
                        await self.session.initialize()
                        await self.discover()
                    except Exception as exc:
                        if self._stderr is None or mcp_mod._is_exception_group(exc):
                            raise
                        startup_failure = exc
                    if startup_failure is None and self._stderr is not None:
                        self._stderr.stop_capture()
            except BaseException as exc:
                if not ready.done():
                    ready.set_exception(exc)
                return

            if startup_failure is not None:
                if not ready.done():
                    ready.set_exception(self._startup_error(startup_failure))
                return

            ready.set_result(None)
            await self._close_requested.wait()
        finally:
            try:
                try:
                    async with asyncio.timeout(mcp_mod._SHUTDOWN_TIMEOUT):
                        await self.stack.aclose()
                except TimeoutError:
                    pass
            finally:
                if self._stderr is not None:
                    self._stderr.close()
                self.closed = True

    def _startup_error(self, exc: Exception) -> mcp_mod.McpStartupError:
        assert self._stderr is not None
        if self._stderr_disclosable:
            original = mcp_mod._sanitize_diagnostic(
                f"{type(exc).__name__}: {exc}",
                self._stderr_secrets,
                self._diagnostic_private_values,
                byte_limit=1024,
            ) or type(exc).__name__
        else:
            original = f"{type(exc).__name__}: details omitted for safe redaction"
        stderr = (
            self._stderr.tail(self._stderr_secrets, self._diagnostic_private_values)
            if self._stderr_disclosable
            else ""
        )
        detail = f" Stderr tail:\n{stderr}" if stderr else ""
        return mcp_mod.McpStartupError(f"MCP stdio server failed during startup ({original}).{detail}")

    async def _open_transport(self):
        kind = self.config.get("type")
        if kind == "http":
            return await self._open_http()
        if kind == "stdio":
            return await self._open_stdio()
        raise ValueError(f"MCP server '{self.server}' has unsupported transport {kind!r}")

    async def _open_http(self):
        import inspect

        url = self.config.get("url")
        if not isinstance(url, str) or not url:
            raise ValueError(f"MCP server '{self.server}' requires a URL")
        headers = await mcp_mod._headers(self.server, self.config)
        transport = mcp_mod._resolve_streamable_http()
        # SDK signatures vary: some take headers=, others only http_client=.
        if "headers" in inspect.signature(transport).parameters:
            streams = await self.stack.enter_async_context(transport(url, headers=headers))
        else:
            # This SDK shape requires its companion httpx2 client (the transport calls client.sse()).
            import httpx2

            async def _on_http_response(response: Any) -> None:
                # Per Streamable HTTP spec, HTTP 404 to a request carrying Mcp-Session-Id means the session expired.
                if (
                    response.status_code == 404
                    and response.request.method == "POST"
                    and response.request.headers.get("mcp-session-id")
                ):
                    self.session_expired = True

            # SDK-factory timeouts (30s ops / 300s SSE reads); reads must also outlast the session-enforced call timeout.
            # No redirects: a redirecting endpoint must not receive configured secret headers.
            client = await self.stack.enter_async_context(
                httpx2.AsyncClient(
                    headers=headers,
                    timeout=httpx2.Timeout(30.0, read=max(300.0, self.call_timeout + 30.0)),
                    follow_redirects=False,
                    event_hooks={"response": [_on_http_response]},
                )
            )
            streams = await self.stack.enter_async_context(transport(url, http_client=client))
        return streams[0], streams[1]

    async def _open_stdio(self):
        from mcp import StdioServerParameters
        from mcp.client.stdio import stdio_client

        command = self.config.get("command")
        args = self.config.get("args", [])
        cwd = self.config.get("cwd")
        if not isinstance(command, str) or not command or not mcp_mod._strings(args):
            raise ValueError(f"MCP server '{self.server}' requires command and string args")
        if cwd is not None and not isinstance(cwd, str):
            raise ValueError(f"MCP server '{self.server}' cwd must be a string")
        env = mcp_mod._stdio_env(self.config)
        configured_values = mcp_mod._configured_stdio_values(self.config, env)
        self._stderr_disclosable = not any(0 < len(value) < 4 for value in configured_values)
        self._stderr_secrets = tuple(
            sorted({value for value in configured_values if len(value) >= 4}, key=len, reverse=True)
        )
        self._diagnostic_private_values = mcp_mod._private_config_values(self.config) + (os.getcwd(),)
        self._stderr = _StderrTail()
        params = StdioServerParameters(command=command, args=args, cwd=cwd, env=env)
        return await self.stack.enter_async_context(stdio_client(params, errlog=self._stderr))

    async def discover(self) -> None:
        """Fetch the complete tool inventory, following tools/list cursors.

        Raises McpDiscoveryError when pagination cannot complete honestly — a
        repeated or malformed continuation cursor, or more pages than allowed —
        so a partial inventory is never published as if complete.
        """
        tools: dict[str, dict[str, Any]] = {}
        cursors: set[str] = set()
        cursor: str | None = None
        pages = 0
        while True:
            response = await self._list_tools_page(cursor)
            pages += 1
            for tool in getattr(response, "tools", None) or []:
                name = getattr(tool, "name", None)
                if not isinstance(name, str):
                    continue
                schema = getattr(tool, "input_schema", None)
                if schema is None:
                    schema = getattr(tool, "inputSchema", None)
                tools[name] = {
                    "name": name,
                    "description": getattr(tool, "description", "") or "",
                    "inputSchema": schema if isinstance(schema, dict) else {},
                }
            cursor = getattr(response, "next_cursor", None)
            if cursor is None:
                cursor = getattr(response, "nextCursor", None)
            if cursor is None:
                break
            if not isinstance(cursor, str) or not cursor:
                raise mcp_mod.McpDiscoveryError(
                    f"MCP server '{self.server}' returned a malformed tools/list pagination cursor"
                )
            if cursor in cursors:
                raise mcp_mod.McpDiscoveryError(
                    f"MCP server '{self.server}' repeated a tools/list pagination cursor; "
                    "its tool inventory cannot be completed"
                )
            if pages >= mcp_mod._MAX_TOOL_PAGES:
                raise mcp_mod.McpDiscoveryError(
                    f"MCP server '{self.server}' paginated tools/list beyond {mcp_mod._MAX_TOOL_PAGES} pages; "
                    "refusing to publish a partial tool inventory"
                )
            cursors.add(cursor)
        self.tools = tools

    async def _list_tools_page(self, cursor: str | None) -> Any:
        if cursor is None:
            return await self.session.list_tools()
        from mcp.types import PaginatedRequestParams

        return await self.session.list_tools(params=PaginatedRequestParams(cursor=cursor))

    def allows(self, tool: str) -> bool:
        enabled = self.config.get("enabledTools")
        disabled = self.config.get("disabledTools")
        if isinstance(enabled, list) and tool not in enabled:
            return False
        return not (isinstance(disabled, list) and tool in disabled)

    def is_session_expired_error(self, exc: BaseException) -> bool:
        from mcp.shared.exceptions import MCPError

        return self.session_expired and isinstance(exc, MCPError)

    async def call(self, tool: str, arguments: dict[str, Any]) -> Any:
        if not self.allows(tool):
            raise PermissionError(f"MCP tool '{tool}' is disabled for server '{self.server}'")
        if tool not in self.tools:
            raise KeyError(f"MCP server '{self.server}' has no tool '{tool}'")
        async with self._call_lock:
            async with asyncio.timeout(self.call_timeout):
                result = await self.session.call_tool(tool, arguments)
        return mcp_mod._parse_result(result)

    async def close(self) -> None:
        lifecycle = self._lifecycle
        if lifecycle is None:
            if not self.closed:
                await self.stack.aclose()
                if self._stderr is not None:
                    self._stderr.close()
                self.closed = True
            return
        if self.closed:
            return
        self._close_requested.set()
        await asyncio.shield(lifecycle)

def _stdio_env(config: dict[str, Any]) -> dict[str, str]:
    env = {key: value for key in mcp_mod._SAFE_ENV if (value := os.environ.get(key)) is not None}
    raw = config.get("env", {})
    if not isinstance(raw, dict):
        raise ValueError("MCP stdio env must be an object")
    if config.get("credentialSource") == "acp":
        if not all(isinstance(key, str) and isinstance(value, str) for key, value in raw.items()):
            raise ValueError("ACP MCP stdio env must contain string values")
        env.update(raw)
        return env
    for key, reference in raw.items():
        if not isinstance(key, str) or not isinstance(reference, dict) or set(reference) != {"env"}:
            raise ValueError("MCP stdio env values must use {\"env\": \"NAME\"} references")
        source = reference["env"]
        if not isinstance(source, str) or source not in os.environ:
            raise ValueError(f"MCP stdio environment reference for '{key}' is unavailable")
        env[key] = os.environ[source]
    return env


def _is_exception_group(exc: BaseException) -> bool:
    try:
        return isinstance(exc, BaseExceptionGroup)
    except NameError:  # pragma: no cover - Python 3.10
        return False


def _configured_stdio_values(config: dict[str, Any], env: dict[str, str]) -> tuple[str, ...]:
    """Return configured (not ordinarily inherited) env values for this generation."""
    raw = config.get("env", {})
    if not isinstance(raw, dict):
        return ()
    return tuple(env[key] for key in raw if isinstance(key, str) and key in env)


def _private_config_values(config: dict[str, Any]) -> tuple[str, ...]:
    """Strings an SDK exception must not echo from connection configuration."""
    values: set[str] = set()

    def collect(value: Any) -> None:
        if isinstance(value, str):
            if value:
                values.add(value)
        elif isinstance(value, dict):
            for key, item in value.items():
                collect(key)
                collect(item)
        elif isinstance(value, list):
            for item in value:
                collect(item)

    for key in ("command", "args", "cwd", "url", "headers", "env", "bearerTokenEnvVar"):
        collect(config.get(key))
    return tuple(sorted(values, key=len, reverse=True))


def _sanitize_diagnostic(
    value: str,
    secrets: tuple[str, ...],
    private_values: tuple[str, ...] = (),
    *,
    byte_limit: int = mcp_mod._STDERR_BYTE_LIMIT,
) -> str:
    value = mcp_mod._ANSI_ESCAPE.sub("", value.replace("\r\n", "\n").replace("\r", "\n").replace("\t", " "))
    value = mcp_mod._CONTROL_CHAR.sub("", value)
    for secret in secrets:
        value = value.replace(secret, "[REDACTED]")
    for private in private_values:
        if len(private) >= 4:
            value = value.replace(private, "[REDACTED]")
        else:
            value = re.sub(rf"(?<!\w){re.escape(private)}(?!\w)", "[REDACTED]", value)
    lines = [line.strip() for line in value.splitlines() if line.strip()][-mcp_mod._STDERR_LINE_LIMIT:]
    value = "\n".join(lines)
    encoded = value.encode("utf-8", errors="replace")
    if len(encoded) > byte_limit:
        value = encoded[-byte_limit:].decode("utf-8", errors="ignore")
    return value.strip()


def _seconds(value: Any, default: float) -> float:
    if value is None:
        return default
    if isinstance(value, bool) or not isinstance(value, (int, float)) or value <= 0:
        raise ValueError("MCP timeouts must be positive milliseconds")
    return value / 1000


def _strings(value: Any) -> bool:
    return isinstance(value, list) and all(isinstance(item, str) for item in value)
