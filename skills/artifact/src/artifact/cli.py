"""Command-line interface for the artifact skill."""

from __future__ import annotations

import argparse
import asyncio
import json
import sys
from typing import Any, Sequence

from .artifact import ArtifactError, _list_artifacts, delete, publish, whoami


async def _dispatch(args: argparse.Namespace) -> dict[str, Any]:
    if args.command == "publish":
        return await publish(
            args.path,
            title=args.title,
            slug=args.slug,
            namespace=args.namespace,
            private=not args.public,
            update=args.update,
        )
    if args.command == "list":
        return await _list_artifacts(namespace=args.namespace, limit=args.limit)
    if args.command == "delete":
        return await delete(args.repo_id)
    return await whoami()


def _main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="artifact",
        description="Publish artifacts to private Hugging Face Spaces and manage them.",
    )
    commands = parser.add_subparsers(dest="command", required=True)

    publish_command = commands.add_parser(
        "publish", help="publish a file or directory as an artifact"
    )
    publish_command.add_argument("path", help="artifact file or directory to publish")
    publish_command.add_argument(
        "--title", help="artifact title (defaults to the file or directory name)"
    )
    publish_command.add_argument(
        "--slug", help="Space slug (with --update, reuses it exactly)"
    )
    publish_command.add_argument(
        "--namespace", help="Hugging Face user or organization"
    )
    publish_command.add_argument(
        "--public", action="store_true", help="publish publicly (default is private)"
    )
    publish_command.add_argument(
        "--update",
        action="store_true",
        help="update the Space named by --slug in place",
    )

    list_command = commands.add_parser("list", help="list published artifacts")
    list_command.add_argument(
        "--namespace", help="Hugging Face user or organization"
    )
    list_command.add_argument(
        "--limit", type=int, default=20, help="maximum artifacts to list"
    )

    delete_command = commands.add_parser(
        "delete", help="delete a published artifact Space"
    )
    delete_command.add_argument("repo_id", help="artifact repo id (namespace/slug)")

    commands.add_parser(
        "whoami", help="show the Hugging Face account and default namespace"
    )

    args = parser.parse_args(argv)
    try:
        result = asyncio.run(_dispatch(args))
    except (ArtifactError, ValueError, FileNotFoundError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(_main())
