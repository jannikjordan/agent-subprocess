"""Compare the recorded runs and chats of both providers. See test_rule_recording."""

import unittest

from _rule_values import PROVIDERS
from test_rule_recording import compare


class RuleRecordingChatsTest(unittest.TestCase):
    maxDiff = None

    def test_every_run_and_chat_answers_as_recorded(self):
        compare(self, PROVIDERS)


if __name__ == "__main__":
    unittest.main()
