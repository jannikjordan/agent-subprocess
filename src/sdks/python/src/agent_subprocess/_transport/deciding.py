"""The decisions of a `CoreTransport`: ask, carry out, settle."""

import os

from .._auth import AuthFrames, AuthOperation
from .._codec.results import Finished
from .._models import RunError
from .decision import _INTERRUPTED, Decision, _interrupted, decide

# Windows kills the core at watchdog expiry; POSIX leaves it to exit on its own.
_KILL_AT_EXPIRY = os.name == "nt"


class Deciding:
    """Asks `decide` about the facts and carries out its decision."""

    # Deciding --------------------------------------------------------------

    def _evaluate(self) -> Decision:
        """Ask `decide` about the facts now and carry out its decision.

        The first outcome settles the operation; the cleanup steps keep
        applying after it.
        """
        now = self._loop.time()
        if self._process is None:
            self._accept_startup_report(now)
        decision = decide(self._facts, now, self._watchdog_seconds)
        if self._settled.done() and self._cleaned.done():  # nothing is left to act on
            return decision
        if self._trace is not None:
            self._tell(decision)
        if decision.deadline_passed and self._request_pending or self._unwanted(decision):
            # A request still crossing the pipe is out of time: the core sees
            # a truncated frame and exits, and EOF and exit settle `timed_out`.
            self._give_up_stdin()
        if decision.expire and not self._expired:
            self._expired = True
            self._abandon()
            # A killed core is served until it exits, else left to its `_CoreProcess`. Without a request it has no CLI.
            killed = (self._unsent or _KILL_AT_EXPIRY and not isinstance(self._operation, AuthOperation)) and self._kill("expiry")
            if not killed and not self._released.done():
                self._released.set_result(None)
        if decision.terminate:
            if self._process is None and self._startup is not None and decision.armed is not None:
                remaining = decision.armed[0][0] + self._watchdog_seconds - self._loop.time()
                self._startup.interrupt(remaining)
            self._terminate()
        if decision.outcome is not None and not self._settled.done():
            outcome = decision.outcome
            if isinstance(outcome, RunError):
                if isinstance(self._operation, AuthOperation) and isinstance(self._inbound, AuthFrames):
                    if self._operation.gui_progress_sequence is not None and decision.at == "expiry":
                        # Preserve the GUI operation's interruption at the transport
                        # boundary. No synthetic result can verify provider cleanup.
                        if self._facts.session_failure is not None:
                            outcome = self._facts.session_failure
                        else:
                            assert decision.armed is not None
                            interruption = {"cancel": "cancelled", "deadline": "timeout"}.get(
                                decision.armed[1], decision.cause,
                            )
                            if interruption in _INTERRUPTED:
                                outcome = _interrupted(interruption)
                    outcome = self._operation.failure(outcome, gui_started=self._inbound.gui_started)
                else:
                    outcome = self._operation.failure(outcome)
            self._settle(outcome, decision.at)
        if self._timer is not None:
            self._timer.cancel()
            self._timer = None
        if decision.wake is not None:
            self._timer = self._loop.call_at(decision.wake, self._evaluate)
        return decision

    def _tell(self, decision: Decision) -> None:
        """Record the deadline, the arm and the expiry once each, at their instants."""
        assert self._trace is not None
        if decision.deadline_passed and "deadline" not in self._told:
            self._told.add("deadline")
            self._trace.record("deadline", at=self._facts.deadline)
        if decision.armed is not None and "armed" not in self._told:
            self._told.add("armed")
            self._trace.record(
                "armed", by=decision.armed[1], cause=decision.cause, at=decision.armed[0][0]
            )
        if decision.expire and "expired" not in self._told:
            self._told.add("expired")
            self._trace.record("expired", at=decision.armed[0][0] + self._watchdog_seconds)

    def _settle(self, finished: Finished, at: str) -> None:
        if self._trace is not None:
            self._trace.record("settle", at=at, alive=not self._reaped())
        self._settled.set_result(finished)
        self.flow_changed()
        if self._on_settled is not None:
            self._on_settled(finished)
