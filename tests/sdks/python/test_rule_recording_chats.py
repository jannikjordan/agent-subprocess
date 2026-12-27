"""Compare the recorded runs and chats of both providers. See test_rule_recording."""

import unittest

from _rule_answers import SHARDS
from test_rule_recording import compare


class RuleRecordingChatsTest(unittest.TestCase):
    maxDiff = None

    def test_every_run_and_chat_answers_as_recorded(self):
        compare(self, SHARDS)


if __name__ == "__main__":
    unittest.main()
