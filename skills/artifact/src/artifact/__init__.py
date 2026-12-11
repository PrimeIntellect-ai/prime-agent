"""Prime Agent artifact skill: publish artifacts to Hugging Face Spaces."""

from __future__ import annotations

from typing import Any

from .artifact import ArtifactError, _list_artifacts, delete, publish, whoami


async def list(*, namespace: str | None = None, limit: int = 20) -> dict[str, Any]:
    return await _list_artifacts(namespace=namespace, limit=limit)


__all__ = ["ArtifactError", "delete", "list", "publish", "whoami"]
