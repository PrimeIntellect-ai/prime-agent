from __future__ import annotations

import asyncio
import importlib
import unittest
from unittest.mock import AsyncMock, Mock, patch


rlm_module = importlib.import_module("rlm")


class AskUserChoiceTest(unittest.TestCase):
    def test_ask_user_choice_rejects_bad_arguments_without_a_host_request(self) -> None:
        cases = [
            ((7, ["a", "b"]), {}, TypeError, "ask_user_choice: question must be a str, got int"),
            (("  ", ["a", "b"]), {}, ValueError, "ask_user_choice: question must be 1-500 characters, got 0"),
            (("q" * 501, ["a", "b"]), {}, ValueError, "ask_user_choice: question must be 1-500 characters, got 501"),
            (("q", ["a"]), {}, ValueError, "ask_user_choice: options must be a list of 2-9 strings, got 1"),
            (("q", [str(i) for i in range(10)]), {}, ValueError, "ask_user_choice: options must be a list of 2-9 strings, got 10"),
            (("q", "ab"), {}, ValueError, "ask_user_choice: options must be a list of 2-9 strings, got str"),
            (("q", ["a", " "]), {}, ValueError, "ask_user_choice: option 1 must be a non-empty single line of at most 80 characters"),
            (("q", ["a", "b\nc"]), {}, ValueError, "ask_user_choice: option 1 must be a non-empty single line of at most 80 characters"),
            (("q", ["x" * 81, "b"]), {}, ValueError, "ask_user_choice: option 0 must be a non-empty single line of at most 80 characters"),
            (("q", ["a", 3]), {}, ValueError, "ask_user_choice: option 1 must be a non-empty single line of at most 80 characters"),
            (("q", ["a", "b", " a "]), {}, ValueError, "ask_user_choice: option 2 duplicates option 0"),
            (("q", ["a", "b"]), {"timeout_s": 0}, ValueError, "ask_user_choice: timeout_s must be a positive number of seconds up to 604800, got 0"),
            (("q", ["a", "b"]), {"timeout_s": 604801}, ValueError, "ask_user_choice: timeout_s must be a positive number of seconds up to 604800, got 604801"),
            (("q", ["a", "b"]), {"timeout_s": True}, ValueError, "ask_user_choice: timeout_s must be a positive number of seconds up to 604800, got True"),
            (("q", ["a", "b"]), {"timeout_s": "5"}, ValueError, "ask_user_choice: timeout_s must be a positive number of seconds up to 604800, got '5'"),
        ]
        host_request = AsyncMock()
        host_request_sync = Mock()
        with patch.object(rlm_module, "host_request", host_request), patch.object(
            rlm_module, "host_request_sync", host_request_sync
        ):
            for args, kwargs, error_type, message in cases:
                with self.subTest(message=message):
                    with self.assertRaises(error_type) as raised:
                        asyncio.run(rlm_module.rlm.ask_user_choice(*args, **kwargs))
                    self.assertEqual(str(raised.exception), message)
        host_request.assert_not_called()
        host_request_sync.assert_not_called()


if __name__ == "__main__":
    unittest.main()
