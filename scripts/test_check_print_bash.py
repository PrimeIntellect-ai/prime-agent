#!/usr/bin/env python3
import copy
import unittest
from check_print_bash import validate


class PrintBashGuards(unittest.TestCase):
    def test_requires_exit_while_held_and_no_wake(self):
        good = {'exited_while_command_held': True, 'request_count': 2,
                'final_answer': 'DONE FAST', 'notice_count': 0}
        validate(good)
        for key, value in [('exited_while_command_held', False),
                           ('request_count', 3), ('request_count', 1),
                           ('final_answer', 'WAITING'), ('notice_count', 1)]:
            changed = {**copy.deepcopy(good), key: value}
            with self.assertRaises(AssertionError):
                validate(changed)


if __name__ == '__main__':
    unittest.main()
