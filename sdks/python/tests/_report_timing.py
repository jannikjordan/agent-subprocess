"""Local causal observer for report and delta qualification.

The proxy and public iterator append to one run's journal under a shared
cross-process lock. Each record gets a unique sequence number. Completion
is recorded before forwarding its native line; delivery is recorded after
public iteration yields. Delivery ordered before completion therefore
proves it preceded core receipt, even when both clock samples are equal.
Times describe receipt only, not when a provider emitted buffered output.

The journal holds local message ordinals, order and diagnostic times, never
raw records or provider IDs. Call `record_delivery(log)` at public delivery;
raw timestamps lack causal evidence and produce an inconclusive verdict.
"""

import json
import os
import subprocess
import sys
import time
import uuid
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

from _process_fixture import locked_byte

PASS, FAIL, INCONCLUSIVE = "pass", "fail", "inconclusive"


@dataclass(frozen=True, slots=True)
class Observation:
    """One observation ordered within a run; time is diagnostic only."""

    run: str
    order: int
    timestamp_ns: int


def install(root: Path, argv: list[str], log: Path, *, clock_quantum_ns: int = 1) -> list[str]:
    """Install the portable proxy; optional clock quantization calibrates tests."""
    if type(clock_quantum_ns) is not int or clock_quantum_ns < 1:
        raise ValueError("The observer clock quantum must be a positive integer.")
    # Exclusive creation prevents evidence from different runs sharing a journal.
    log.touch(exist_ok=False)
    with _order_path(log).open("x", encoding="utf-8") as state:
        json.dump({"run": uuid.uuid4().hex, "order": 0, "quantum": clock_quantum_ns}, state)
    config = root / "observer.json"
    config.write_text(json.dumps({"argv": argv, "log": str(log)}), "utf-8")
    launcher = root / "observer.py"
    launcher.write_text(
        "import runpy, sys\n"
        f"sys.path.insert(0, {str(Path(__file__).parent)!r})\n"
        f"sys.argv.insert(1, {str(config)!r})\n"
        f"runpy.run_path({str(Path(__file__))!r}, run_name='__main__')\n",
        "utf-8",
    )
    return [sys.executable, str(launcher)]


def _order_path(log: Path) -> Path:
    return log.with_name(log.name + ".order")


@contextmanager
def _journal(log: Path):
    with _order_path(log).open("r+b", buffering=0) as state, locked_byte(state, bound=5):
        yield state


def _record(log: Path, kind: str, message: int | None) -> Observation:
    with _journal(log) as stream:
        state = json.loads(stream.read())
        state["order"] += 1
        at = time.monotonic_ns() // state["quantum"] * state["quantum"]
        observation = Observation(state["run"], state["order"], at)
        stream.seek(0)
        stream.write(json.dumps(state).encode("utf-8"))
        stream.truncate()
        with log.open("a", encoding="utf-8") as journal:
            journal.write(json.dumps({"kind": kind, "message": message, "run": observation.run,
                                      "order": observation.order, "t": at}) + "\n")
        return observation


def record_delivery(log: Path, message: int | None = None) -> Observation:
    """Record public delivery before releasing a barrier or cancelling the run."""
    return _record(log, "delivery", message)


class Messages:
    """Number primary messages; Claude message_stop and Codex item.completed end them."""

    def __init__(self, resume: str | None = None) -> None:
        self._ordinals: dict[str, int] = {}
        self._completed: set[int] = set()
        self._current: int | None = None
        self._open_items: set[tuple[str, str, str]] = set()
        self._claude_resume = resume
        self._claude_session: str | None = None
        self._claude_last_completed: int | None = None
        self._claude_snapshot: tuple[int, str] | None = None
        self._claude_finished = False

    def _ordinal(self, key: str) -> int:
        return self._ordinals.setdefault(key, len(self._ordinals) + 1)

    def _claude_primary(self, record: dict) -> bool:
        return (not self._claude_finished
                and record.get("parent_tool_use_id") is None
                and record.get("agent_id") is None
                and record.get("isReplay", False) is False
                and (self._claude_session is None or record.get("session_id") == self._claude_session))

    def completion(self, record: dict) -> int | None:
        """The ordinal this record completes for the first time, if any."""
        ordinal = None
        method, params = record.get("method"), record.get("params") or {}
        item = params.get("item") or {}
        key = (params.get("threadId"), params.get("turnId"), item.get("id"))
        eligible = item.get("type") == "agentMessage" and item.get("phase") in (None, "final_answer")
        if method == "item/started" and eligible and all(isinstance(x, str) and x for x in key):
            self._open_items.add(key)
        elif method == "item/completed":
            if key in self._open_items and eligible:
                ordinal = self._ordinal("app:" + str(key))
            self._open_items.discard(key)
        kind = record.get("type")
        if kind == "item.completed" and (record.get("item") or {}).get("type") == "agent_message":
            ordinal = self._ordinal("codex:" + str(record["item"].get("id")))
        elif kind == "system" and record.get("subtype") == "init" and self._claude_primary(record):
            session = record.get("session_id")
            if (self._claude_session is None and isinstance(session, str) and session
                    and self._claude_resume in (None, session)):
                self._claude_session = session
                self._current = None
                self._claude_last_completed = None
                self._claude_snapshot = None
        elif kind == "assistant" and self._claude_stream(record):
            message = record.get("message") or {}
            identity = message.get("id")
            text = [block.get("text") for block in (message.get("content") or [])
                    if block.get("type") == "text"]
            if text:
                self._claude_snapshot = None
                if isinstance(identity, str) and identity and all(isinstance(part, str) for part in text):
                    self._claude_snapshot = self._ordinal("claude:" + identity), "".join(text)
        elif kind == "stream_event" and self._claude_stream(record):
            event = record.get("event") or {}
            if event.get("type") == "message_start":
                identity = (event.get("message") or {}).get("id")
                self._current = self._ordinal("claude:" + identity) if isinstance(identity, str) and identity else None
                self._claude_last_completed = None
            elif event.get("type") == "message_stop":
                ordinal = self._current
                self._current = None
                if ordinal is not None and ordinal not in self._completed:
                    self._claude_last_completed = ordinal
        # Claude assistant snapshots complete individual blocks, even when they
        # share a message ID. Only message_stop proves that all blocks ended.
        if ordinal is None or ordinal in self._completed:
            return None
        self._completed.add(ordinal)
        return ordinal

    def claude_result(self, record: dict) -> int | None:
        """Bind the final message to the primary invocation's native result."""
        if (record.get("type") != "result" or self._claude_session is None
                or not self._claude_primary(record)):
            return None
        self._claude_finished = True
        if (record.get("subtype") == "success" and record.get("is_error") is False
                and self._claude_snapshot == (self._claude_last_completed, record.get("result"))):
            return self._claude_last_completed
        return None

    def _claude_stream(self, record: dict) -> bool:
        return (self._claude_resume is None or self._claude_session is not None) and self._claude_primary(record)

    def delta(self, record: dict) -> int | None:
        """The primary message ordinal of a native text delta, when associated."""
        params = record.get("params") or {}
        if record.get("method") == "item/agentMessage/delta" and isinstance(params.get("delta"), str) and params["delta"]:
            key = (params.get("threadId"), params.get("turnId"), params.get("itemId"))
            if key in self._open_items:
                return self._ordinal("app:" + str(key))
            return None
        event = record.get("event") or {}
        if (record.get("type") == "stream_event" and self._claude_stream(record)
                and event.get("type") == "content_block_delta"
                and (event.get("delta") or {}).get("type") == "text_delta"
                and self._current not in self._completed):
            return self._current
        return None


def proxy(config_path: str, args: list[str]) -> int:
    """Forward native output only after its causal observation is committed."""
    config = json.loads(Path(config_path).read_text("utf-8"))
    log = Path(config["log"])
    # The core passes a resume ID as a separate argument to the observed CLI.
    resume = next((value for flag, value in zip(args, args[1:]) if flag == "--resume"), None)
    messages = Messages(resume)
    child = subprocess.Popen([*config["argv"], *args], stdout=subprocess.PIPE)
    out = sys.stdout.buffer
    for line in child.stdout:
        try:
            record = json.loads(line)
        except ValueError:
            record = None
        if isinstance(record, dict):
            for kind, observe in (("completion", messages.completion), ("delta", messages.delta),
                                  ("result", messages.claude_result)):
                message = observe(record)
                if message is not None:
                    _record(log, kind, message)
        out.write(line)
        out.flush()
    return child.wait()


def read_log(log: Path) -> list[tuple[int, int]]:
    """Keep clock samples readable by existing live probes, for diagnostics only."""
    return [(message, stamp.timestamp_ns) for message, stamp in read_completions(log)]


def read_completions(log: Path) -> list[tuple[int, Observation]]:
    """The primary completion ordinals and their causal observations."""
    return _read_log(log, "completion")


def read_deltas(log: Path) -> list[tuple[int, Observation]]:
    """The associated native delta ordinals and their causal observations."""
    return _read_log(log, "delta")


def _read_log(log: Path, kind: str) -> list[tuple[int, Observation]]:
    if not log.exists():
        return []
    with _journal(log):
        entries = [json.loads(line) for line in log.read_text("utf-8").splitlines()]
    return [(entry["message"], Observation(entry["run"], entry["order"], entry["t"]))
            for entry in entries if entry["kind"] == kind]


def _same_run(observations) -> bool:
    return (all(isinstance(item, Observation) and item.order > 0 for item in observations)
            and len({item.run for item in observations}) == 1)


def precedes(first: Observation, second: Observation) -> bool:
    """Whether two observations prove strict order in the same run."""
    return _same_run((first, second)) and first.order < second.order


def verdict(provider: str, log: Path, reports: list[Observation]) -> str:
    """Qualify public report delivery for a completed run."""
    if provider == "claude":
        results = _read_log(log, "result")
        if len(results) != 1:
            return FAIL
        final, result = results[0]
        completions = [(message, stamp) for message, stamp in read_completions(log)
                       if message == final and precedes(stamp, result)]
    else:
        completions = read_completions(log)
    return _verdict(provider, completions, reports)


def _verdict(provider: str, completions: list[tuple[int, Observation]], reports: list[Observation]) -> str:
    """Qualify causal report delivery before final completion, never from time alone."""
    if not completions or not reports:
        return FAIL
    if not _same_run([stamp for _, stamp in completions] + reports):
        return INCONCLUSIVE
    final, completed = completions[-1]
    if provider == "codex" and len({message for message, _ in completions}) < 2:
        return FAIL
    for report in reports:
        if precedes(report, completed) and (provider != "codex" or any(
            message != final and precedes(stamp, report) for message, stamp in completions
        )):
            return PASS
    return INCONCLUSIVE if any(report.order == completed.order for report in reports) else FAIL


def delta_verdict(completions: list[tuple[int, Observation]], deltas: list[tuple[int, Observation]]) -> str:
    """Qualify final-message native text; the caller checks snapshot parity and success."""
    if not completions or not deltas:
        return FAIL
    if not _same_run([stamp for _, stamp in completions] + [stamp for _, stamp in deltas]):
        return INCONCLUSIVE
    final, completed = completions[-1]
    matching = [stamp for message, stamp in deltas if message == final]
    if any(precedes(stamp, completed) for stamp in matching):
        return PASS
    return INCONCLUSIVE if any(stamp.order == completed.order for stamp in matching) else FAIL


if __name__ == "__main__":
    os.umask(0o077)
    sys.exit(proxy(sys.argv[1], sys.argv[2:]))
