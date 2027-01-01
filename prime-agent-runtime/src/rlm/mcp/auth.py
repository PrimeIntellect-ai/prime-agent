from __future__ import annotations

import asyncio
import hashlib
import os
import sys
import time
from typing import Any

mcp_mod = sys.modules[__package__]

async def _config(server: str) -> dict[str, Any]:
    try:
        async with asyncio.timeout(mcp_mod._DEFAULT_STARTUP_TIMEOUT):
            config = await mcp_mod.host_request("mcp.config", {"server": server})
    except Exception as exc:
        raise RuntimeError(f"Could not load MCP configuration for '{server}'") from exc
    if not config:
        raise KeyError(f"MCP server '{server}' is not declared in user settings")
    if config.get("enabled") is False:
        raise RuntimeError(f"MCP server '{server}' is disabled")
    if config.get("type") == "http":
        config = dict(config)
        if config.get("credentialSource") != "acp":
            config["_authIdentity"] = await mcp_mod._auth_identity(server, config)
    return config


def _bound_auth(provider: str, config: dict[str, Any]) -> dict[str, Any] | None:
    """The stored credential, only when bound to this exact endpoint: a token
    that is unbound or bound elsewhere (login finished after a retarget) must
    never be attached — re-login is required. Exact match: both strings come
    from the same settings entry, so any difference means the entry changed."""
    cred = mcp_mod._read_auth(provider)
    if cred is None:
        return None
    endpoint = cred.get("endpoint")
    if not isinstance(endpoint, str) or endpoint != str(config.get("url", "")):
        return None
    return cred


def _credentials_unavailable(server: str) -> mcp_mod.McpCredentialsUnavailable:
    return mcp_mod.McpCredentialsUnavailable(
        f"MCP credentials for '{server}' are not available. Ask the user to connect it "
        f"(/plugins or /mcp, then select {server}); do not ask them to set environment variables."
    )


async def _auth_identity(server: str, config: dict[str, Any]) -> str:
    if config.get("credentialSource") == "static-token":
        # A pasted static token has no refresh concept: it either resolves from
        # the bound stored credential or the connection fails closed.
        token = mcp_mod._static_token(server, config)
        if not token:
            raise mcp_mod._credentials_unavailable(server)
        return hashlib.sha256(token.encode()).hexdigest()
    env_name = config.get("bearerTokenEnvVar")
    token = os.environ.get(env_name, "").strip() if isinstance(env_name, str) else ""
    if config.get("oauth") is True and not token:
        provider = f"mcp:{server}"
        cred = mcp_mod._bound_auth(provider, config)
        expires = (cred or {}).get("expires")
        if isinstance(expires, (int, float)) and expires <= time.time() * 1000 + mcp_mod._EXPIRY_SKEW_SECONDS * 1000:
            refresh_error: Exception | None = None
            try:
                await mcp_mod.host_request("mcp.refresh", {"server": server})
            except Exception as exc:
                refresh_error = exc
            cred = mcp_mod._bound_auth(provider, config)
            if refresh_error is not None:
                reloaded_expires = (cred or {}).get("expires")
                reloaded_access = mcp_mod._stored_bearer(cred)
                if not (
                    reloaded_access
                    and isinstance(reloaded_expires, (int, float))
                    and time.time() * 1000 < reloaded_expires
                ):
                    raise RuntimeError(
                        f"Could not refresh MCP credentials for '{server}'"
                    ) from refresh_error
        token = mcp_mod._stored_bearer(cred)
    if not token:
        if config.get("oauth") is True or env_name:
            raise mcp_mod._credentials_unavailable(server)
        return "anonymous"
    return hashlib.sha256(token.encode()).hexdigest()


def _stored_bearer(cred: dict[str, Any] | None) -> str:
    if cred is None:
        return ""
    access = cred.get("access")
    if not isinstance(access, str):
        return ""
    return access.strip()


def _static_token(server: str, config: dict[str, Any]) -> str:
    """The pasted static token for a ``static-token`` connection.

    Only the endpoint-BOUND stored credential counts (``_bound_auth``): a token
    pasted for another endpoint never attaches here. The bearer is a literal
    pasted value — never resolved as an env-var name or a ``!command``.
    """
    cred = mcp_mod._bound_auth(f"mcp:{server}", config)
    bearer = (cred or {}).get("bearer")
    if not isinstance(bearer, str):
        return ""
    return bearer.strip()


async def _headers(server: str, config: dict[str, Any]) -> dict[str, str]:
    raw = config.get("headers", {})
    if not isinstance(raw, dict) or not all(isinstance(k, str) and isinstance(v, str) for k, v in raw.items()):
        raise ValueError("MCP HTTP headers must contain strings")
    headers = dict(raw)
    if config.get("credentialSource") == "acp":
        return headers
    if config.get("credentialSource") == "static-token":
        token = mcp_mod._static_token(server, config)
        if not token:
            raise mcp_mod._credentials_unavailable(server)
        headers["Authorization"] = f"Bearer {token}"
        return headers
    env_name = config.get("bearerTokenEnvVar")
    token = os.environ.get(env_name, "").strip() if isinstance(env_name, str) else ""
    if config.get("oauth") is True and not token:
        cred = mcp_mod._bound_auth(f"mcp:{server}", config)
        token = mcp_mod._stored_bearer(cred)
    if token:
        headers["Authorization"] = f"Bearer {token}"
    elif config.get("oauth") is True or env_name:
        raise mcp_mod._credentials_unavailable(server)
    return headers
