"""`_decision.decide`: one table of recorded facts and the decision they give.

Times are loop seconds. Every row uses a deadline at 10 and a 5 second
watchdog. An instant is (time, observation number), so two facts on one
clock tick keep the order they were observed in, as on a coarse clock. Rows
whose `now` lies past a deadline or expiry that no callback recorded are the
frames that cross them while their timers are still queued.
"""

import unittest

from agent_subprocess import RunError, RunResult
from agent_subprocess._transport import decision as _decision
from agent_subprocess._codec.results import Finished

DEADLINE = 10.0
WATCHDOG = 5.0
FINISHED = Finished(RunResult("run-1", "codex", "succeeded", text="Ready."))
BAD = "The core did not complete the protocol handshake."
RUNNING = {"process": "running"}
GREETED = {"process": "running", "hello_at": (1, 0)}

# name, facts, now, expected: outcome (an error code, "finished" or None),
# where it settled, greeted, terminate, expire, the arm as (time, trigger),
# and the next wake-up.
ROWS = [
    ("an invalid request settles at once", {"rejected": RunError("invalid_request", "No.")}, 0,
     ("invalid_request", "request", False, False, False, None, None)),
    ("an SDK defect settles at once and the watchdog guards the cleanup",
     {**GREETED, "internal_at": (3, 0), "stdin_closed_at": (3, 1)}, 3,
     ("core_error", "internal", True, False, False, (3, "stdin_close"), 8)),
    ("an SDK defect before hello settles at once",
     {**RUNNING, "internal_at": (2, 0), "stdin_closed_at": (2, 1)}, 2,
     ("core_error", "internal", False, False, False, (2, "stdin_close"), 7)),
    # Before hello.
    ("before hello it waits for the deadline", RUNNING, 3,
     (None, "", False, False, False, None, DEADLINE)),
    ("the deadline before hello terminates a live core and arms", RUNNING, 10,
     (None, "", False, True, False, (10, "terminate"), 15)),
    ("the deadline terminates a launch still in flight", {}, 10,
     (None, "", False, True, False, (10, "terminate"), 15)),
    ("the deadline before hello settles once the core exited", {**RUNNING, "exited_at": (11, 0)}, 11,
     ("timeout", "handshake", False, False, False, (10, "terminate"), 15)),
    ("a launch failing after a cancel stays cancelled",
     {"process": "never", "cancelled_at": (3, 0), "handshake_error": ((4, 0), "cannot start")}, 4,
     ("cancelled", "handshake", False, False, False, None, None)),
    ("a launch failing after the deadline times out",
     {"process": "never", "handshake_error": ((12, 0), "cannot start")}, 12,
     ("timeout", "handshake", False, False, False, None, None)),
    ("a bad first frame before the deadline wins over it",
     {**RUNNING, "handshake_error": ((2, 0), BAD), "exited_at": (2.5, 0), "eof": True}, 2.5,
     ("core_error", "handshake", False, False, False, (2, "terminate"), None)),
    ("a valid hello validated past the deadline is a timeout", {**RUNNING, "hello_at": (10.5, 0)}, 10.5,
     (None, "", False, True, False, (10, "terminate"), 15)),
    ("a malformed hello validated past the deadline is a timeout",
     {**RUNNING, "handshake_error": ((10.5, 0), BAD), "exited_at": (10.6, 0), "eof": True}, 10.6,
     ("timeout", "handshake", False, False, False, (10, "terminate"), None)),
    ("a cancel before hello wins over a later hello",
     {**RUNNING, "cancelled_at": (1, 0), "hello_at": (2, 0)}, 2,
     (None, "", False, True, False, (1, "terminate"), 6)),
    ("a cancel observed after hello on its clock tick came after it",
     {**RUNNING, "hello_at": (2, 0), "cancelled_at": (2, 1)}, 2,
     (None, "", True, False, False, None, DEADLINE)),
    ("a cancel observed before hello on its clock tick wins",
     {**RUNNING, "cancelled_at": (2, 0), "hello_at": (2, 1)}, 2,
     (None, "", False, True, False, (2, "terminate"), 7)),
    ("the deadline on the hello's clock tick wins", {**RUNNING, "hello_at": (10, 0)}, 10,
     (None, "", False, True, False, (10, "terminate"), 15)),
    ("a malformed hello, then a cancel on its clock tick, is a core error",
     {**RUNNING, "handshake_error": ((2, 0), BAD), "cancelled_at": (2, 1), "exited_at": (2, 2), "eof": True}, 2,
     ("core_error", "handshake", False, False, False, (2, "terminate"), None)),
    ("a cancel, then a malformed hello on its clock tick, is cancelled",
     {**RUNNING, "cancelled_at": (2, 0), "handshake_error": ((2, 1), BAD), "exited_at": (2, 2), "eof": True}, 2,
     ("cancelled", "handshake", False, False, False, (2, "terminate"), None)),
    ("a cancel on the deadline's clock tick before hello is a timeout",
     {**RUNNING, "cancelled_at": (10, 0), "exited_at": (10, 1), "eof": True}, 10,
     ("timeout", "handshake", False, False, False, (10, "terminate"), None)),
    ("a refused kill leaves the watchdog armed at the cause",
     {**RUNNING, "cancelled_at": (1, 0), "stdin_closed_at": (1, 1)}, 3,
     (None, "", False, True, False, (1, "terminate"), 6)),
    ("a refused kill after a cancel expires as a core error",
     {**RUNNING, "cancelled_at": (1, 0), "stdin_closed_at": (1, 1)}, 6,
     ("core_error", "expiry", False, True, True, (1, "terminate"), None)),
    ("a refused kill after the deadline expires as a core error",
     {**RUNNING, "stdin_closed_at": (10, 1)}, 15,
     ("core_error", "expiry", False, True, True, (10, "terminate"), None)),
    ("an exit before hello arms the watchdog", {**RUNNING, "exited_at": (3, 0)}, 4,
     (None, "", False, False, False, (3, "core_exit"), 8)),
    ("an exit before hello with stdout held expires as a core error", {**RUNNING, "exited_at": (3, 0)}, 8,
     ("core_error", "expiry", False, False, True, (3, "core_exit"), None)),
    # After hello.
    ("after hello it waits for the deadline", GREETED, 3,
     (None, "", True, False, False, None, DEADLINE)),
    ("a cancel request alone arms nothing", {**GREETED, "cancelled_at": (2, 0)}, 3,
     (None, "", True, False, False, None, DEADLINE)),
    ("the deadline arms from its own instant", GREETED, 12,
     (None, "", True, False, False, (DEADLINE, "deadline"), 15)),
    ("finished past the deadline but within the watchdog succeeds", {**GREETED, "finished": FINISHED}, 14.9,
     ("finished", "finished", True, False, False, (DEADLINE, "deadline"), 15)),
    ("finished validated past deadline and watchdog expires", {**GREETED, "finished": FINISHED}, 15,
     ("core_error", "expiry", True, False, True, (DEADLINE, "deadline"), None)),
    ("the first trigger arms: the cancel write",
     {**GREETED, "cancel_written_at": (4, 0), "stdin_closed_at": (6, 0), "exited_at": (7, 0)}, 8,
     (None, "", True, False, False, (4, "cancel"), 9)),
    ("the deadline arms before a cancel write on its clock tick",
     {**GREETED, "cancelled_at": (10, 0), "cancel_written_at": (10, 1), "eof": True, "exited_at": (10, 2)}, 10,
     ("timeout", "eof_and_exit", True, False, False, (DEADLINE, "deadline"), None)),
    ("giving up stdin arms", {**GREETED, "stdin_closed_at": (3, 0), "eof": True}, 4,
     (None, "", True, False, False, (3, "stdin_close"), 8)),
    ("the exit arms, and expiry settles without EOF", {**GREETED, "exited_at": (3, 0)}, 8,
     ("core_error", "expiry", True, False, True, (3, "core_exit"), None)),
    ("EOF and exit after a cancel are cancelled",
     {**GREETED, "cancelled_at": (2, 0), "cancel_written_at": (2, 1), "eof": True, "exited_at": (3, 0)}, 3,
     ("cancelled", "eof_and_exit", True, False, False, (2, "cancel"), None)),
    ("EOF and exit take the first interruption: the deadline",
     {**GREETED, "cancelled_at": (11, 0), "eof": True, "exited_at": (12, 0)}, 12,
     ("timeout", "eof_and_exit", True, False, False, (DEADLINE, "deadline"), None)),
    ("EOF and exit after a broken frame report it",
     {**GREETED, "problem": "Bad frame.", "stdin_closed_at": (2, 0), "eof": True, "exited_at": (3, 0)}, 3,
     ("core_error", "eof_and_exit", True, False, False, (2, "stdin_close"), None)),
    ("EOF and exit without finished are a core error", {**GREETED, "eof": True, "exited_at": (3, 0)}, 3,
     ("core_error", "eof_and_exit", True, False, False, (3, "core_exit"), None)),
    ("EOF and exit seen only after expiry settle at expiry",
     {**GREETED, "stdin_closed_at": (2, 0), "eof": True, "exited_at": (7.5, 0)}, 7.5,
     ("core_error", "expiry", True, False, True, (2, "stdin_close"), None)),
    ("finished wins over EOF and exit at the same instant",
     {**GREETED, "finished": FINISHED, "eof": True, "exited_at": (3, 0)}, 3,
     ("finished", "finished", True, False, False, (3, "core_exit"), None)),
    # Cleanup after the result.
    ("after finished the watchdog runs until the core is reaped",
     {**GREETED, "finished": FINISHED, "stdin_closed_at": (3, 0)}, 3,
     ("finished", "finished", True, False, False, (3, "stdin_close"), 8)),
    ("a core hung after finished is given up at expiry",
     {**GREETED, "finished": FINISHED, "stdin_closed_at": (3, 0), "exited_at": (4, 0)}, 8,
     ("core_error", "expiry", True, False, True, (3, "stdin_close"), None)),
    ("a reaped core with closed stdout ends the watchdog",
     {**GREETED, "finished": FINISHED, "stdin_closed_at": (3, 0), "exited_at": (4, 0), "eof": True}, 4,
     ("finished", "finished", True, False, False, (3, "stdin_close"), None)),
]  # fmt: skip


class DecideTest(unittest.TestCase):
    def test_the_table(self):
        for name, facts, now, expected in ROWS:
            with self.subTest(name):
                decision = _decision.decide(_decision.Facts(deadline=DEADLINE, **facts), now, WATCHDOG)
                outcome = decision.outcome
                if isinstance(outcome, RunError):
                    outcome = outcome.code
                elif outcome is FINISHED:
                    outcome = "finished"
                armed = None if decision.armed is None else (decision.armed[0][0], decision.armed[1])
                actual = (
                    outcome,
                    decision.at,
                    decision.greeted,
                    decision.terminate,
                    decision.expire,
                    armed,
                    decision.wake,
                )
                self.assertEqual(actual, expected)

    def test_the_request_carries_the_budget_left_at_the_write(self):
        # The core counts the budget from the frame's receipt, so the SDK
        # sends what is left now, on its own clock.
        cases = [
            ("greeted before the deadline", GREETED, 3, DEADLINE - 3),
            ("greeted, but the deadline passed before the write", {**GREETED}, 10, None),
            ("not greeted", RUNNING, 3, None),
            ("settled", {**GREETED, "internal_at": (2, 0)}, 3, None),
        ]
        for name, facts, now, budget in cases:
            with self.subTest(name):
                decision = _decision.decide(_decision.Facts(deadline=DEADLINE, **facts), now, WATCHDOG)
                self.assertEqual(decision.budget, budget)

    def test_a_terminate_arm_names_its_cause(self):
        cases = [
            ({**RUNNING, "cancelled_at": (1, 0)}, 2, "cancelled"),
            (RUNNING, 10, "timeout"),
            ({**RUNNING, "handshake_error": ((2, 0), BAD)}, 2, "core_error"),
            (GREETED, 3, None),
        ]
        for facts, now, cause in cases:
            with self.subTest(cause):
                decision = _decision.decide(_decision.Facts(deadline=DEADLINE, **facts), now, WATCHDOG)
                self.assertEqual(decision.cause, cause)

    def test_a_problem_keeps_its_message(self):
        facts = _decision.Facts(
            deadline=DEADLINE, **GREETED, problem="Bad frame.", eof=True, exited_at=(3, 0)
        )
        self.assertEqual(_decision.decide(facts, 3, WATCHDOG).outcome.message, "Bad frame.")

    def test_session_backpressure_delays_only_the_exit_watchdog(self):
        facts = _decision.Facts(**GREETED, exited_at=(3, 0), reader_paused=True)
        self.assertIsNone(_decision.decide(facts, 50, WATCHDOG).armed)
        facts.close_started_at = (51, 0)
        self.assertEqual(_decision.decide(facts, 51, WATCHDOG).wake, 56)
        facts.close_started_at = None
        facts.reader_paused, facts.reader_resumed_at = False, (52, 0)
        self.assertEqual(_decision.decide(facts, 52, WATCHDOG).wake, 57)

    def test_it_is_pure(self):
        facts = _decision.Facts(deadline=DEADLINE, **GREETED, exited_at=(3, 0))
        before = repr(facts)
        first = _decision.decide(facts, 9, WATCHDOG)
        self.assertEqual((repr(facts), _decision.decide(facts, 9, WATCHDOG)), (before, first))


if __name__ == "__main__":
    unittest.main()
