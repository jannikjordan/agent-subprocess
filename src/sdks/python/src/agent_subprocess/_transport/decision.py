"""The pure decision of one core operation: recorded facts in, outcome and cleanup out."""

import math
from dataclasses import dataclass

from .._codec.results import Finished
from .._models import RunError

_INTERRUPTED = {
    "cancelled": "The run was cancelled.",
    "timeout": "The run exceeded its deadline.",
}
_EXITED = "The core exited without a result."
_EXPIRED = "The core did not finish within the watchdog period."
_INTERNAL = "The SDK failed while it handled the core."


# An instant is (loop time, observation number): events on one clock tick
# keep the order the transport observed them in.
Instant = tuple[float, int]
# The scheduled deadline comes before every observation on its own tick.
_DEADLINE_ORDER = -1
_NEVER: Instant = (math.inf, 0)


@dataclass(slots=True)
class Facts:
    """What happened to one operation, each at the instant it was observed.

    The transport only records facts; `decide` alone turns them into an
    outcome and a cleanup step, so every settle point applies the same rules.
    """

    deadline: float = math.inf
    # "pending" until the launch ends, then "running" or "never".
    process: str = "pending"
    rejected: RunError | None = None
    internal_at: Instant | None = None
    cancelled_at: Instant | None = None
    hello_at: Instant | None = None
    # The first handshake failure (bad first frame, EOF before hello, launch).
    handshake_error: tuple[Instant, str | RunError] | None = None
    cancel_written_at: Instant | None = None
    stdin_closed_at: Instant | None = None
    close_started_at: Instant | None = None
    exited_at: Instant | None = None
    reader_paused: bool = False
    reader_resumed_at: Instant | None = None
    # Stdout ended or the SDK closed its read handle.
    eof: bool = False
    finished: Finished | None = None
    # Why the core broke the protocol after the handshake.
    problem: str | None = None
    session_failure: RunError | None = None


@dataclass(frozen=True, slots=True)
class Decision:
    """The outcome for a set of facts at one instant, and what to do meanwhile.

    The outcome counts only the first time it is not None; the cleanup
    fields keep applying after that, until the core is reaped and its
    stdout is closed.
    """

    outcome: RunError | Finished | None = None
    at: str = ""
    # The handshake succeeded.
    greeted: bool = False
    # The budget to send, if the request may be written now: what is left
    # now, on the SDK's clock. The core counts it from the frame's receipt.
    budget: float | None = None
    # The handshake failed: kill the core once it is attached.
    terminate: bool = False
    # The code of the first handshake cause, which a `terminate` arm stands for.
    cause: str | None = None
    # The watchdog ran out: stop serving the core.
    expire: bool = False
    # (instant, trigger) of the one watchdog arm, once there is one.
    armed: tuple[Instant, str] | None = None
    deadline_passed: bool = False
    # When the decision can next change by time alone.
    wake: float | None = None


def decide(facts: Facts, now: float, watchdog: float) -> Decision:
    """Decide the operation's outcome and cleanup from `facts` as of `now`.

    Pure. An elapsed deadline counts from the deadline instant, whether or
    not its timer ran, and a watchdog counts from its first trigger's
    instant, so a callback still queued behind a slow frame changes nothing.
    Before the handshake the first of cancel, deadline and handshake failure
    wins, the core is terminated and the watchdog arms at that instant; the
    cause settles once no core runs. After it, the first of the deadline,
    the cancel write, giving up stdin and the core's exit arms the watchdog,
    and the operation settles at a validated `finished` or once stdout EOF
    and the exit were both observed. The request may be written only before
    the deadline, with the budget left at that instant.
    Expiry settles as `core_error` and takes precedence; until stdout is
    closed and the core reaped, the watchdog keeps running after any
    settlement.
    """
    if facts.rejected is not None:
        return Decision(facts.rejected, "request")
    passed = now >= facts.deadline
    deadline = (facts.deadline, _DEADLINE_ORDER) if passed else None
    hello = facts.hello_at or _NEVER
    causes = [
        (at, error)
        for at, error in (
            (facts.cancelled_at, _interrupted("cancelled")),
            (deadline, _interrupted("timeout")),
            *_handshake_failure(facts),
        )
        if at is not None and at < hello
    ]
    first = min(causes, key=lambda cause: cause[0]) if causes else None
    greeted = facts.hello_at is not None and first is None
    started = facts.process != "never"
    if greeted:
        exit_arm = facts.exited_at
        if facts.reader_paused:
            exit_arm = None
        elif exit_arm is not None and facts.reader_resumed_at is not None:
            exit_arm = max(exit_arm, facts.reader_resumed_at)
        triggers = (
            (deadline, "deadline"),
            (facts.cancel_written_at, "cancel"),
            (facts.stdin_closed_at, "stdin_close"),
            (facts.close_started_at, "close"),
            (exit_arm, "core_exit"),
        )
    else:
        triggers = (
            (first[0] if first is not None and started else None, "terminate"),
            (facts.stdin_closed_at, "stdin_close"),
            (facts.exited_at, "core_exit"),
        )
    armed = min(((at, cause) for at, cause in triggers if at is not None), default=None)
    expiry = None if armed is None else armed[0][0] + watchdog
    expired = expiry is not None and now >= expiry
    cleaned = not started or facts.exited_at is not None and facts.eof
    outcome, at = _outcome(facts, first, greeted, expired, deadline)
    wakes = [] if cleaned or expired or expiry is None else [expiry]
    if outcome is None and not passed and math.isfinite(facts.deadline):
        wakes.append(facts.deadline)
    writable = greeted and outcome is None and not passed
    return Decision(
        outcome,
        at,
        greeted=greeted,
        budget=facts.deadline - now if writable else None,
        terminate=first is not None and started and facts.exited_at is None,
        cause=None if first is None else first[1].code,
        expire=expired,
        armed=armed,
        deadline_passed=passed,
        wake=min(wakes, default=None),
    )


def _outcome(facts: Facts, first, greeted: bool, expired: bool, deadline) -> tuple:
    """The outcome and where it settles, or (None, "") while it is still open."""
    if expired:
        return RunError("core_error", _EXPIRED), "expiry"
    if facts.internal_at is not None:
        return RunError("core_error", _INTERNAL), "internal"
    if not greeted:
        if first is not None and (facts.process == "never" or facts.exited_at is not None):
            return first[1], "handshake"
        return None, ""
    if facts.finished is not None:
        return facts.finished, "finished"
    if facts.eof and facts.exited_at is not None:
        if facts.session_failure is not None:
            return facts.session_failure, "session_failure"
        interruptions = [
            (at, code)
            for at, code in ((facts.cancelled_at, "cancelled"), (deadline, "timeout"))
            if at is not None
        ]
        if interruptions:
            return _interrupted(min(interruptions)[1]), "eof_and_exit"
        return RunError("core_error", facts.problem or _EXITED), "eof_and_exit"
    return None, ""


def _interrupted(code: str) -> RunError:
    return RunError(code, _INTERRUPTED[code])


def _handshake_failure(facts: Facts) -> list[tuple[Instant, RunError]]:
    if facts.handshake_error is None:
        return []
    at, message = facts.handshake_error
    return [(at, message if isinstance(message, RunError) else RunError("core_error", message))]
