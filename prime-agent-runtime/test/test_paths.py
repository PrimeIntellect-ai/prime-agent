from __future__ import annotations

import importlib
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

harness = importlib.import_module("rlm.harness")
mcp_base = importlib.import_module("rlm.mcp_base")


class AgentDirectoryTest(unittest.TestCase):
    def test_resolution_uses_priority_and_reads_environment_at_call_time(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            primary = root / "primary"
            legacy = root / "legacy"
            with mock.patch.dict(
                os.environ,
                {
                    "PRIME_AGENT_CODING_AGENT_DIR": str(primary),
                    "PI_CODING_AGENT_DIR": str(legacy),
                },
            ):
                self.assertEqual(harness._agent_dir(), primary.resolve())
                self.assertEqual(mcp_base._agent_dir(), primary.resolve())

            with mock.patch.dict(
                os.environ,
                {
                    "PRIME_AGENT_CODING_AGENT_DIR": "",
                    "PI_CODING_AGENT_DIR": str(legacy),
                },
            ):
                self.assertEqual(harness._agent_dir(), legacy.resolve())

            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "PRIME_AGENT_CODING_AGENT_DIR": "",
                        "PI_CODING_AGENT_DIR": "",
                    },
                ),
                mock.patch.object(Path, "home", return_value=root),
            ):
                self.assertEqual(
                    mcp_base._agent_dir(), (root / ".prime" / "agent").resolve()
                )

    def test_relative_override_is_resolved_against_the_current_directory(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir).resolve()
            previous_cwd = Path.cwd()
            try:
                os.chdir(root)
                with mock.patch.dict(
                    os.environ,
                    {
                        "PRIME_AGENT_CODING_AGENT_DIR": "relative-agent",
                        "PI_CODING_AGENT_DIR": "",
                    },
                ):
                    self.assertEqual(harness._agent_dir(), root / "relative-agent")
            finally:
                os.chdir(previous_cwd)

    def test_tilde_override_expands_from_the_home_environment(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir).resolve()
            with mock.patch.dict(
                os.environ,
                {
                    "PRIME_AGENT_CODING_AGENT_DIR": "~/tilde-agent",
                    "PI_CODING_AGENT_DIR": "",
                    "HOME": str(root),
                    "USERPROFILE": str(root),
                },
            ):
                self.assertEqual(mcp_base._agent_dir(), root / "tilde-agent")
