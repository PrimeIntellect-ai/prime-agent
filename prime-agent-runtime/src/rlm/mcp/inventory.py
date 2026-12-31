from __future__ import annotations

import asyncio
import re
import sys
from typing import Any

mcp_mod = sys.modules[__package__]

async def _host_inventory(request_type: str, payload: dict[str, Any]) -> dict[str, Any]:
    outcome: str | None = None
    try:
        async with asyncio.timeout(mcp_mod._INVENTORY_TIMEOUT):
            result = await mcp_mod.host_request(request_type, payload)
    except TimeoutError:
        outcome = "timed out"
    except Exception:
        outcome = "failed"
    if outcome is not None:
        # Raised outside the handler so the original exception is not chained:
        # arbitrary host/bridge error text (which can embed credential-bearing
        # URLs, query strings, headers and HTTP bodies) is never echoed, and
        # not even reachable through __cause__/__context__.
        raise RuntimeError(f"MCP {request_type} request {outcome}")
    if not isinstance(result, dict):
        raise RuntimeError(f"MCP {request_type} returned a malformed response")
    return result


def _inventory_entries(result: dict[str, Any], key: str) -> list[dict[str, Any]]:
    entries = result.get(key)
    if not isinstance(entries, list) or not all(isinstance(entry, dict) for entry in entries):
        raise RuntimeError(f"MCP {key} inventory from the host is malformed")
    return entries


def _plugin_page(result: dict[str, Any]) -> dict[str, Any]:
    entries = _inventory_entries(result, "plugins")
    next_cursor = result.get("nextCursor")
    if next_cursor is not None and (not isinstance(next_cursor, str) or not next_cursor):
        raise RuntimeError("MCP plugin inventory from the host is malformed")
    return {
        "plugins": [_sanitize_inventory_entry(entry) for entry in entries],
        "nextCursor": next_cursor,
    }


def _sanitize_inventory_entry(entry: dict[str, Any]) -> dict[str, Any]:
    """Copy one inventory entry, dropping secret-looking keys defensively.

    The host must already whitelist safe metadata; this is a second line of
    defense for catalog and connection records only. Never applied to live tool
    schemas or tool results.
    """
    cleaned: dict[str, Any] = {}
    for key, value in entry.items():
        if isinstance(key, str) and mcp_mod._SECRET_KEY_PATTERN.search(key):
            continue
        cleaned[key] = _sanitize_inventory_value(value)
    return cleaned


def _sanitize_inventory_value(value: Any) -> Any:
    if isinstance(value, dict):
        return _sanitize_inventory_entry(value)
    if isinstance(value, list):
        return [_sanitize_inventory_value(item) for item in value]
    return value

_SEARCH_FAILURE_HINTS: tuple[tuple[type[BaseException], str], ...] = (
    (mcp_mod.McpCredentialsUnavailable, "credentials for this connection are not available; the user must connect it"),
    (mcp_mod.McpStartupError, "the MCP server failed during startup"),
    (KeyError, "the connection or tool is not declared"),
    (PermissionError, "policy excludes this connection or tool"),
    (TimeoutError, "opening or querying the connection timed out"),
)


def _bounded_error(exc: BaseException) -> str:
    """A fixed, redaction-safe summary of one connection's search failure.

    Raw exception text can embed credential-bearing URLs and HTTP bodies, so
    only the exception type name and a fixed hint are ever surfaced.
    """
    hint = "the connection could not be opened or searched"
    for failure_type, message in _SEARCH_FAILURE_HINTS:
        if isinstance(exc, failure_type):
            hint = message
            break
    return f"{type(exc).__name__}: {hint}"



def _validate_limit(value: Any, label: str, maximum: int) -> None:
    if isinstance(value, bool) or not isinstance(value, int) or not 1 <= value <= maximum:
        raise ValueError(f"{label} must be an integer between 1 and {maximum}")


def _validate_cursor(value: Any) -> None:
    if not isinstance(value, str) or not value or len(value) > mcp_mod._MAX_CURSOR_CHARS:
        raise ValueError(
            f"cursor must be a non-empty string of at most {mcp_mod._MAX_CURSOR_CHARS} characters"
        )
