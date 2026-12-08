"""`_core.decide`: one table of recorded facts and the outcome they decide.

Times are loop seconds. Every row uses a deadline at 10 and a 5 second
watchdog. Rows whose `now` lies past a deadline or expiry that no callback
recorded are the frames that cross them while their timers are still queued.
"""

import unittest

from agent_subprocess import RunError, RunResult, _core
from agent_subprocess._wire import Finished

DEADLINE = 10.0
WATCHDOG = 5.0
FINISHED = Finished(RunResult("run-1", "codex", "succeeded", text="Ready."))
BAD = (2.0, "The core did not complete the protocol handshake.")

# name, facts, now, expected: outcome (an error code, "finished" or None),
# where it settled, terminate, expire, the arm, and the next wake-up.
ROWS = [
    ("an invalid request settles at once", {"rejected": RunError("invalid_request", "No.")}, 0,
     ("invalid_request", "request", False, False, None, None)),
    ("an SDK defect settles at once", {"internal": True}, 0,
     ("core_error", "internal", False, False, None, None)),
    ("before hello it waits for the deadline", {"process": "running"}, 3,
     (None, "", False, False, None, DEADLINE)),
    ("the deadline before hello terminates a live core", {"process": "running"}, 10,
     (None, "", True, False, None, None)),
    ("the deadline before hello settles once the core exited", {"process": "running", "exited_at": 11}, 11,
     ("timeout", "handshake", False, False, None, None)),
    ("a launch failing after a cancel stays cancelled",
     {"process": "never", "cancelled_at": 3, "handshake_error": (4, "cannot start")}, 4,
     ("cancelled", "handshake", False, False, None, None)),
    ("a launch failing after the deadline times out",
     {"process": "never", "handshake_error": (12, "cannot start")}, 12,
     ("timeout", "handshake", False, False, None, None)),
    ("a bad first frame before the deadline wins over it",
     {"process": "running", "handshake_error": BAD, "exited_at": 11}, 11,
     ("core_error", "handshake", False, False, None, None)),
    ("a valid hello validated past the deadline is a timeout",
     {"process": "running", "hello_at": 10.5}, 10.5,
     (None, "", True, False, None, None)),
    ("a malformed hello validated past the deadline is a timeout",
     {"process": "running", "handshake_error": (10.5, BAD[1]), "exited_at": 10.6}, 10.6,
     ("timeout", "handshake", False, False, None, None)),
    ("a cancel before hello wins over a later hello",
     {"process": "running", "cancelled_at": 1, "hello_at": 2}, 2,
     (None, "", True, False, None, None)),
    ("a cancel on the hello's clock tick came after it",
     {"process": "running", "cancelled_at": 2, "hello_at": 2}, 2,
     (None, "", False, False, None, DEADLINE)),
    ("the deadline on the hello's clock tick wins",
     {"process": "running", "hello_at": 10}, 10,
     (None, "", True, False, None, None)),
    ("a refused kill arms the watchdog from its instant",
     {"process": "running", "cancelled_at": 1, "kill_failed_at": 2}, 3,
     (None, "", True, False, (2, "kill_failed"), 7)),
    ("a refused kill settles the first cause at expiry",
     {"process": "running", "cancelled_at": 1, "kill_failed_at": 2}, 7,
     ("cancelled", "expiry", True, True, (2, "kill_failed"), None)),
    ("after hello it waits for the deadline", {"process": "running", "hello_at": 1}, 3,
     (None, "", False, False, None, DEADLINE)),
    ("a cancel request alone arms nothing", {"process": "running", "hello_at": 1, "cancelled_at": 2}, 3,
     (None, "", False, False, None, DEADLINE)),
    ("the deadline arms from its own instant", {"process": "running", "hello_at": 1}, 12,
     (None, "", False, False, (DEADLINE, "deadline"), 15)),
    ("finished past the deadline but within the watchdog succeeds",
     {"process": "running", "hello_at": 1, "finished": FINISHED}, 14.9,
     ("finished", "finished", False, False, (DEADLINE, "deadline"), None)),
    ("finished validated past deadline and watchdog expires",
     {"process": "running", "hello_at": 1, "finished": FINISHED}, 15,
     ("core_error", "expiry", False, True, (DEADLINE, "deadline"), None)),
    ("the first trigger arms: the cancel write",
     {"process": "running", "hello_at": 1, "cancel_written_at": 4, "stdin_closed_at": 6, "exited_at": 7}, 8,
     (None, "", False, False, (4, "cancel"), 9)),
    ("giving up stdin arms", {"process": "running", "hello_at": 1, "stdin_closed_at": 3, "eof": True}, 4,
     (None, "", False, False, (3, "stdin_close"), 8)),
    ("the exit arms, and expiry settles without EOF", {"process": "running", "hello_at": 1, "exited_at": 3}, 8,
     ("core_error", "expiry", False, True, (3, "core_exit"), None)),
    ("EOF and exit after a cancel are cancelled",
     {"process": "running", "hello_at": 1, "cancelled_at": 2, "cancel_written_at": 2, "eof": True,
      "exited_at": 3}, 3,
     ("cancelled", "eof_and_exit", False, False, (2, "cancel"), None)),
    ("EOF and exit take the first interruption: the deadline",
     {"process": "running", "hello_at": 1, "cancelled_at": 11, "eof": True, "exited_at": 12}, 12,
     ("timeout", "eof_and_exit", False, False, (DEADLINE, "deadline"), None)),
    ("EOF and exit after a broken frame report it",
     {"process": "running", "hello_at": 1, "problem": "Bad frame.", "stdin_closed_at": 2, "eof": True,
      "exited_at": 3}, 3,
     ("core_error", "eof_and_exit", False, False, (2, "stdin_close"), None)),
    ("EOF and exit without finished are a core error",
     {"process": "running", "hello_at": 1, "eof": True, "exited_at": 3}, 3,
     ("core_error", "eof_and_exit", False, False, (3, "core_exit"), None)),
    ("EOF and exit seen only after expiry settle at expiry",
     {"process": "running", "hello_at": 1, "stdin_closed_at": 2, "eof": True, "exited_at": 7.5}, 7.5,
     ("core_error", "expiry", False, True, (2, "stdin_close"), None)),
    ("finished wins over EOF and exit at the same instant",
     {"process": "running", "hello_at": 1, "finished": FINISHED, "eof": True, "exited_at": 3}, 3,
     ("finished", "finished", False, False, (3, "core_exit"), None)),
]  # fmt: skip


class DecideTest(unittest.TestCase):
    def test_the_table(self):
        for name, facts, now, expected in ROWS:
            with self.subTest(name):
                decision = _core.decide(_core.Facts(deadline=DEADLINE, **facts), now, WATCHDOG)
                outcome = decision.outcome
                if isinstance(outcome, RunError):
                    outcome = outcome.code
                elif outcome is FINISHED:
                    outcome = "finished"
                actual = (
                    outcome, decision.at, decision.terminate, decision.expire, decision.armed, decision.wake
                )
                self.assertEqual(actual, expected)

    def test_a_problem_keeps_its_message(self):
        facts = _core.Facts(deadline=DEADLINE, process="running", hello_at=1, problem="Bad frame.", eof=True)
        facts.exited_at = 3
        self.assertEqual(_core.decide(facts, 3, WATCHDOG).outcome.message, "Bad frame.")

    def test_it_is_pure(self):
        facts = _core.Facts(deadline=DEADLINE, process="running", hello_at=1, exited_at=3)
        before = repr(facts)
        first = _core.decide(facts, 9, WATCHDOG)
        self.assertEqual((repr(facts), _core.decide(facts, 9, WATCHDOG)), (before, first))


if __name__ == "__main__":
    unittest.main()
