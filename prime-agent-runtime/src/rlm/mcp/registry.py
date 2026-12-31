from __future__ import annotations

import asyncio
import copy
import sys
from collections.abc import Awaitable, Callable
from typing import Any

from . import _T, _validate_name
from .generation import _Generation

mcp_mod = sys.modules[__package__]

class _Registry:
    def __init__(self):
        self._owner_loop: asyncio.AbstractEventLoop | None = None
        self._generations: dict[str, _Generation] = {}
        self._locks: dict[str, asyncio.Lock] = {}
        self._operations: set[asyncio.Task[Any]] = set()
        self._state = "open"
        self._shutdown_task: asyncio.Task[None] | None = None

    def bind_owner(self) -> asyncio.AbstractEventLoop:
        loop = asyncio.get_running_loop()
        if self._owner_loop is None:
            self._owner_loop = loop
        return self._owner_loop

    def _assert_owner(self) -> None:
        loop = asyncio.get_running_loop()
        if self._owner_loop is None:
            self._owner_loop = loop
        elif loop is not self._owner_loop:
            raise RuntimeError("MCP registry state must only be accessed on its owner loop")

    def _accepting_work(self) -> None:
        self._assert_owner()
        if self._state != "open":
            raise RuntimeError(f"MCP registry is {self._state.replace('_', ' ')}")

    async def _tracked(self, operation: Callable[[], Awaitable[_T]]) -> _T:
        self._accepting_work()
        task = asyncio.current_task()
        assert task is not None
        self._operations.add(task)
        try:
            return await operation()
        finally:
            self._operations.discard(task)

    async def get(self, server: str) -> _Generation:
        return await self._tracked(lambda: self._get(server))

    async def _get(self, server: str) -> _Generation:
        self._accepting_work()
        mcp_mod._validate_name(server, "server")
        lock = self._locks.setdefault(server, asyncio.Lock())
        async with lock:
            return await self._get_locked(server)

    async def _discard_locked(self, server: str, generation: _Generation) -> None:
        await generation.close()
        if self._generations.get(server) is generation:
            self._generations.pop(server, None)

    async def _get_locked(self, server: str) -> _Generation:
        self._accepting_work()
        current = self._generations.get(server)
        config = await mcp_mod._config(server)
        self._accepting_work()
        if current and current.config == config and not current.closed and not current.session_expired:
            return current
        if current:
            await self._discard_locked(server, current)
        self._accepting_work()
        generation = mcp_mod._Generation(server, config)
        self._generations[server] = generation
        try:
            await generation.open()
        except BaseException:
            if self._generations.get(server) is generation:
                self._generations.pop(server, None)
            raise
        return generation

    async def tools(self, server: str) -> list[dict[str, Any]]:
        async def operation() -> list[dict[str, Any]]:
            generation = await self._get(server)
            return [
                copy.deepcopy(tool) for name, tool in generation.tools.items() if generation.allows(name)
            ]

        return await self._tracked(operation)

    async def search(self, server: str, query: str, limit: int) -> list[dict[str, Any]]:
        async def operation() -> list[dict[str, Any]]:
            generation = await self._get(server)
            return _match_tools(generation, query, limit)

        return await self._tracked(operation)

    async def describe(self, server: str, tool: str) -> dict[str, Any]:
        async def operation() -> dict[str, Any]:
            generation = await self._get(server)
            if tool not in generation.tools:
                raise KeyError(f"MCP server '{server}' has no tool '{tool}'")
            if not generation.allows(tool):
                raise PermissionError(f"MCP tool '{tool}' is disabled for server '{server}'")
            return copy.deepcopy(generation.tools[tool])

        return await self._tracked(operation)

    async def call(self, server: str, tool: str, arguments: dict[str, Any]) -> Any:
        async def operation() -> Any:
            self._accepting_work()
            mcp_mod._validate_name(server, "server")
            lock = self._locks.setdefault(server, asyncio.Lock())
            async with lock:
                generation = await self._get_locked(server)
                try:
                    return await generation.call(tool, arguments)
                except Exception as exc:
                    if not generation.is_session_expired_error(exc):
                        raise
                    await self._discard_locked(server, generation)
                    generation = await self._get_locked(server)
                    try:
                        return await generation.call(tool, arguments)
                    except Exception as retry_exc:
                        if generation.is_session_expired_error(retry_exc):
                            await self._discard_locked(server, generation)
                        raise

        return await self._tracked(operation)

    async def reload(self, server: str | None = None) -> None:
        async def operation() -> None:
            names = [server] if server is not None else list(set(self._locks) | set(self._generations))
            results = await asyncio.gather(*(self._close_name(name) for name in names), return_exceptions=True)
            for result in results:
                if isinstance(result, BaseException):
                    raise result

        await self._tracked(operation)

    async def _close_name(self, name: str) -> None:
        self._assert_owner()
        lock = self._locks.setdefault(name, asyncio.Lock())
        async with lock:
            generation = self._generations.get(name)
            if generation:
                await generation.close()
                if generation.closed and self._generations.get(name) is generation:
                    self._generations.pop(name, None)

    async def shutdown(self) -> None:
        self._assert_owner()
        if self._state == "shut_down":
            return
        task = self._shutdown_task
        if task is None or task.done():
            self._state = "shutting_down"
            task = asyncio.create_task(self._shutdown_once())
            self._shutdown_task = task
        await asyncio.shield(task)

    async def _shutdown_once(self) -> None:
        self._assert_owner()
        async with asyncio.timeout(mcp_mod._SHUTDOWN_TIMEOUT):
            operations = list(self._operations)
            for operation in operations:
                operation.cancel()
            if operations:
                await asyncio.gather(*operations, return_exceptions=True)
            names = set(self._locks) | set(self._generations)
            await asyncio.gather(*(self._close_name(name) for name in names), return_exceptions=True)
        self._state = "shut_down"


_registry = _Registry()


async def _dispatch(
    operation: Callable[[], Awaitable[_T]], *, timeout: float | None = None
) -> _T:
    current = asyncio.get_running_loop()
    owner = _registry.bind_owner()
    if current is owner:
        return await operation()
    if owner.is_closed() or not owner.is_running():
        raise RuntimeError("MCP owner loop is unavailable")

    coroutine = operation()
    try:
        submitted = asyncio.run_coroutine_threadsafe(coroutine, owner)
    except BaseException:
        coroutine.close()
        raise RuntimeError("Could not schedule work on the MCP owner loop") from None
    wrapped = asyncio.wrap_future(submitted)
    try:
        done, _ = await asyncio.wait({wrapped}, timeout=timeout)
        if not done:
            submitted.cancel()
            raise RuntimeError("Timed out waiting for the MCP owner loop")
        return await wrapped
    finally:
        if not wrapped.done():
            wrapped.cancel()


def _match_tools(generation: _Generation, query: str, limit: int) -> list[dict[str, Any]]:
    needle = query.lower()
    matches: list[dict[str, Any]] = []
    for name, tool in generation.tools.items():
        if not generation.allows(name):
            continue
        haystack = f"{name}\n{tool.get('description') or ''}".lower()
        if needle not in haystack:
            continue
        matches.append(
            {"connectionId": generation.server, "name": name, "description": tool.get("description") or ""}
        )
        if len(matches) >= limit:
            break
    return matches
