"""Kernel-owned generic MCP client registry.

Two surfaces, one module:

- Dispatch: ``list_tools(connection)`` / ``call_tool(connection, tool, arguments)``
  open a configured MCP server (host-resolved via ``mcp.config``), discover its
  tools, and call them. Adding a service is data, not a new Python module.
- Discovery: ``list_plugins`` / ``search_plugins`` (host-owned catalog),
  ``list_connections`` (the user's actual connections), ``search_tools`` /
  ``describe_tool`` (live tool metadata). Inventory calls are bounded and never
  return credentials; live tool schemas and results are passed through
  unmodified.
- Host view: ``status(servers, timeout_ms)`` feeds the daemon's MCP
  connections view (one bounded per-server listing, errors reported per
  server).
"""

from __future__ import annotations

import asyncio
import copy
import hashlib
import io
import os
import re
import threading
import time
from contextlib import AsyncExitStack
from collections.abc import Awaitable, Callable
from typing import Any, TypeVar

from .. import host_request
from ..mcp_base import (
    _EXPIRY_SKEW_SECONDS,
    McpToolError,
    _parse_result,
    _read_auth,
    _resolve_streamable_http,
)

__all__ = [
    "McpCredentialsUnavailable",
    "McpDiscoveryError",
    "McpStartupError",
    "McpToolError",
    "call_tool",
    "close",
    "describe_tool",
    "list_connections",
    "list_plugins",
    "list_tools",
    "reload",
    "search_plugins",
    "search_tools",
]

_DEFAULT_STARTUP_TIMEOUT = 20.0
_DEFAULT_CALL_TIMEOUT = 60.0
# Must stay strictly below the host's KERNEL_SHUTDOWN_TIMEOUT_MS (5s) kill deadline.
_SHUTDOWN_TIMEOUT = 2.5
_T = TypeVar("_T")
_STDERR_BYTE_LIMIT = 8 * 1024
_STDERR_LINE_LIMIT = 40
_SAFE_ENV = ("HOME", "PATH", "TMPDIR", "TEMP", "TMP", "SystemRoot", "WINDIR")
_ANSI_ESCAPE = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\)?)")
_CONTROL_CHAR = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]")
# Host-backed inventory requests are interactive-sized, not tool-call-sized.
_INVENTORY_TIMEOUT = 15.0
_DEFAULT_PLUGIN_LIMIT = 50
_MAX_PLUGIN_LIMIT = 200
_DEFAULT_PLUGIN_SEARCH_LIMIT = 10
_MAX_PLUGIN_SEARCH_LIMIT = 50
_MAX_CURSOR_CHARS = 512
_PLUGIN_CONNECTION_STATUSES = ("connected", "not_connected")
# tools/list pagination: a server that paginates must not wedge discovery.
_MAX_TOOL_PAGES = 25
_DEFAULT_TOOL_SEARCH_LIMIT = 20
_MAX_TOOL_SEARCH_LIMIT = 50
_MAX_TOOL_SEARCH_SERVERS = 8
# Defensive only: the host must already whitelist safe metadata in inventory
# entries. Never applied to live tool schemas or results — argument names there
# are server-defined and legitimately credential-like.
_SECRET_KEY_PATTERN = re.compile(r"token|secret|password|credential|authorization|api[_-]?key|private[_-]?key", re.I)


class McpStartupError(RuntimeError):
    """A stdio server failed while completing the MCP startup handshake."""



class McpDiscoveryError(RuntimeError):
    """Raised when a server's tools/list pagination cannot complete honestly.

    A repeated or malformed pagination cursor, or more pages than allowed,
    means the inventory cannot be trusted — a partial tool map is never
    published as if complete."""


class McpCredentialsUnavailable(RuntimeError):
    """Raised when a configured connection has no usable credentials.

    The user must connect the service first (`/plugins` or `/mcp`, then select
    the service)."""


import sys as _sys
import types as _types

def _validate_name(value: str, label: str) -> None:
    if not isinstance(value, str) or not value:
        raise TypeError(f"{label} must be a non-empty string")

from . import auth, generation, inventory, registry
from .auth import (
    _auth_identity,
    _bound_auth,
    _config,
    _credentials_unavailable,
    _headers,
    _static_token,
    _stored_bearer,
)
from .generation import (
    _Generation,
    _StderrTail,
    _configured_stdio_values,
    _is_exception_group,
    _private_config_values,
    _sanitize_diagnostic,
    _seconds,
    _stdio_env,
    _strings,
)
from .inventory import (
    _SEARCH_FAILURE_HINTS,
    _bounded_error,
    _host_inventory,
    _inventory_entries,
    _plugin_page,
    _sanitize_inventory_entry,
    _sanitize_inventory_value,
    _validate_cursor,
    _validate_limit,
)
from .registry import _Registry, _dispatch, _match_tools

async def list_tools(server: str) -> list[dict[str, Any]]:
    return await _dispatch(lambda: registry._registry.tools(server))


async def status(servers: list[str], timeout_ms: float) -> list[dict[str, Any]]:
    """Per-server tool listing for the host's MCP connections view.

    Each requested server is listed concurrently, bounded by `timeout_ms`
    per server; a server that fails or times out reports its error instead
    of failing the whole request. Opening a not-yet-connected server is
    intended: the view exists to show what each connection offers.
    """
    timeout = max(timeout_ms, 1.0) / 1000.0

    async def _one(server: str) -> dict[str, Any]:
        try:
            tools = await asyncio.wait_for(list_tools(server), timeout=timeout)
        except BaseException as exc:  # noqa: BLE001 - one broken server reports alone
            return {"server": server, "tools": None, "error": f"{type(exc).__name__}: {exc}"}
        return {
            "server": server,
            "tools": [
                {"name": tool.get("name"), "description": tool.get("description") or ""}
                for tool in tools
            ],
            "error": None,
        }

    results = await asyncio.gather(*(_one(server) for server in servers))
    return list(results)


async def call_tool(server: str, tool: str, arguments: dict[str, Any] | None = None) -> Any:
    _validate_name(tool, "tool")
    if arguments is not None and not isinstance(arguments, dict):
        raise TypeError("arguments must be a dict or None")
    return await _dispatch(lambda: registry._registry.call(server, tool, arguments or {}))


async def reload(server: str | None = None) -> None:
    if server is not None:
        _validate_name(server, "server")
    await _dispatch(lambda: registry._registry.reload(server), timeout=_SHUTDOWN_TIMEOUT + 1)


async def close() -> None:
    await _dispatch(registry._registry.shutdown, timeout=_SHUTDOWN_TIMEOUT + 1)


# -- discovery / inventory surface ---------------------------------------------


async def list_connections() -> list[dict[str, Any]]:
    """The user's current MCP connections (host-owned records, no secrets).

    Each entry carries at least ``connectionId``; other fields are host-defined
    (label, service, status, account). ``connectionId`` is the name
    ``list_tools``/``call_tool`` accept.
    """
    result = await _host_inventory("mcp.list_connections", {})
    connections = _inventory_entries(result, "connections")
    for entry in connections:
        connection_id = entry.get("connectionId")
        if not isinstance(connection_id, str) or not connection_id:
            raise RuntimeError("MCP connection inventory from the host is malformed")
    return [_sanitize_inventory_entry(entry) for entry in connections]


async def list_plugins(
    connection_status: str | None = None,
    limit: int = _DEFAULT_PLUGIN_LIMIT,
    cursor: str | None = None,
) -> dict[str, Any]:
    """One bounded page of the supported-service catalog (host-owned).

    Returns ``{"plugins": [...], "nextCursor": str | None}``; while
    ``nextCursor`` is not None, more entries exist — pass it back as ``cursor``.
    ``connection_status`` filters to ``"connected"`` or ``"not_connected"``.
    """
    if connection_status is not None and connection_status not in _PLUGIN_CONNECTION_STATUSES:
        raise ValueError("connection_status must be None, 'connected' or 'not_connected'")
    _validate_limit(limit, "limit", _MAX_PLUGIN_LIMIT)
    payload: dict[str, Any] = {"limit": limit}
    if connection_status is not None:
        payload["connectionStatus"] = connection_status
    if cursor is not None:
        _validate_cursor(cursor)
        payload["cursor"] = cursor
    result = await _host_inventory("mcp.list_plugins", payload)
    return _plugin_page(result)


async def search_plugins(query: str, limit: int = _DEFAULT_PLUGIN_SEARCH_LIMIT) -> dict[str, Any]:
    """Bounded search of the supported-service catalog by the host.

    Matches service ids, labels, aliases, descriptions, categories and
    publishers. Returns ``{"plugins": [...], "nextCursor": None}``; narrow the
    query rather than expecting exhaustive pages.
    """
    if not isinstance(query, str) or not query.strip():
        raise TypeError("query must be a non-empty string")
    _validate_limit(limit, "limit", _MAX_PLUGIN_SEARCH_LIMIT)
    payload: dict[str, Any] = {"query": query.strip(), "limit": limit}
    result = await _host_inventory("mcp.search_plugins", payload)
    return _plugin_page(result)


async def search_tools(
    query: str,
    connection_id: str | None = None,
    limit: int = _DEFAULT_TOOL_SEARCH_LIMIT,
) -> dict[str, Any]:
    """Search live tool names/descriptions and report the search scope.

    With ``connection_id`` only that connection is searched and its errors
    propagate. Without it, at most ``_MAX_TOOL_SEARCH_SERVERS`` connections the
    host reports as connected are searched in host order; per-connection
    failures are reported as fixed, redaction-safe summaries, not raised.

    Returns ``{"tools": [{connectionId, name, description}, ...], "searched":
    [connectionId, ...], "unavailable": [{connectionId, error}, ...],
    "truncated": bool}``. ``truncated`` means matches or servers may remain —
    narrow the query or search a specific connection.
    """
    if not isinstance(query, str) or not query.strip():
        raise TypeError("query must be a non-empty string")
    _validate_limit(limit, "limit", _MAX_TOOL_SEARCH_LIMIT)
    needle = query.strip()
    if connection_id is not None:
        _validate_name(connection_id, "connection")
        tools = await _dispatch(lambda: registry._registry.search(connection_id, needle, limit))
        return {"tools": tools, "searched": [connection_id], "unavailable": [], "truncated": len(tools) >= limit}
    candidates = [
        entry["connectionId"]
        for entry in await list_connections()
        if entry.get("status") == "connected"
    ]
    scoped = candidates[:_MAX_TOOL_SEARCH_SERVERS]
    tools: list[dict[str, Any]] = []
    searched: list[str] = []
    unavailable: list[dict[str, Any]] = []
    for connection in scoped:
        try:
            found = await _dispatch(lambda cid=connection: registry._registry.search(cid, needle, limit))
        except Exception as exc:
            unavailable.append({"connectionId": connection, "error": _bounded_error(exc)})
            continue
        searched.append(connection)
        if len(tools) < limit:
            tools.extend(found[: limit - len(tools)])
    truncated = len(tools) >= limit or len(candidates) > len(scoped)
    return {"tools": tools, "searched": searched, "unavailable": unavailable, "truncated": truncated}


async def describe_tool(connection_id: str, tool: str) -> dict[str, Any]:
    """One live tool's ``{"name", "description", "inputSchema"}``.

    Raises ``KeyError`` when the tool or connection is unknown and
    ``PermissionError`` when policy (``enabledTools``/``disabledTools``)
    excludes the tool. Schemas pass through unmodified.
    """
    _validate_name(connection_id, "connection")
    _validate_name(tool, "tool")
    return await _dispatch(lambda: registry._registry.describe(connection_id, tool))



class _McpModule(_types.ModuleType):
    @property
    def _registry(self):
        return registry._registry

    @_registry.setter
    def _registry(self, value):
        registry._registry = value

    @_registry.deleter
    def _registry(self):
        del registry._registry

    def __dir__(self):
        return sorted(set(_types.ModuleType.__dir__(self)) | {"_registry"})


_sys.modules[__name__].__class__ = _McpModule
