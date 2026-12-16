"""Local timing observer for report and delta qualification (R2c.2).

A proxy sits between the core and a provider CLI and samples the host's
monotonic clock right before it forwards the first completion record of
each primary answer message, and each associated native delta. The test
samples the same clock when public iteration yields a report or delta. A
report qualifies only if it was delivered before the proxy forwarded the final message's completion, so before the
core could receive it. Receipt times cannot show when a provider emitted a
buffered completion, and a tie proves nothing.

The proxy keeps no raw record. Its log holds only message ordinals and
times; provider item and message IDs stay in its memory.

Use as a launcher: `install(root, argv, log)` writes a Python entry point
and its config and returns the executable override `[python, entry_point]`.
"""

import json
import os
import subprocess
import sys
import time
from pathlib import Path

PASS, FAIL, INCONCLUSIVE = "pass", "fail", "inconclusive"


def install(root: Path, argv: list[str], log: Path) -> list[str]:
    """Write a portable proxy entry point; return its native interpreter override."""
    config = root / "observer.json"
    config.write_text(json.dumps({"argv": argv, "log": str(log)}), "utf-8")
    launcher = root / "observer.py"
    # A native interpreter works on Windows and keeps the fixture's two-argument prefix.
    launcher.write_text(
        "import runpy, sys\n"
        f"sys.argv.insert(1, {str(config)!r})\n"
        f"runpy.run_path({str(Path(__file__))!r}, run_name='__main__')\n",
        "utf-8",
    )
    return [sys.executable, str(launcher)]


class Messages:
    """Number primary answer messages and report each first completion once."""

    def __init__(self) -> None:
        self._ordinals: dict[str, int] = {}
        self._completed: set[int] = set()
        self._current: int | None = None

    def _ordinal(self, key: str) -> int:
        return self._ordinals.setdefault(key, len(self._ordinals) + 1)

    def completion(self, record: dict) -> int | None:
        """The ordinal this record completes for the first time, if any."""
        ordinal = None
        kind = record.get("type")
        if kind == "item.completed" and (record.get("item") or {}).get("type") == "agent_message":
            ordinal = self._ordinal("codex:" + str(record["item"].get("id")))
        elif kind == "stream_event" and record.get("parent_tool_use_id") is None:
            event = record.get("event") or {}
            if event.get("type") == "message_start":
                identity = (event.get("message") or {}).get("id")
                self._current = self._ordinal("claude:" + identity) if isinstance(identity, str) and identity else None
            elif event.get("type") == "message_stop":
                ordinal = self._current
        elif kind == "assistant" and record.get("parent_tool_use_id") is None:
            ordinal = self._ordinal("claude:" + str((record.get("message") or {}).get("id")))
        if ordinal is None or ordinal in self._completed:
            return None
        self._completed.add(ordinal)
        return ordinal


    def delta(self, record: dict) -> int | None:
        """The primary message ordinal of a native text delta, when associated."""
        event = record.get("event") or {}
        if (record.get("type") == "stream_event" and record.get("parent_tool_use_id") is None
                and event.get("type") == "content_block_delta"
                and (event.get("delta") or {}).get("type") == "text_delta"
                and self._current not in self._completed):
            return self._current
        return None


def proxy(config_path: str, args: list[str]) -> int:
    """Run the provider, forward its output and log completion times."""
    config = json.loads(Path(config_path).read_text("utf-8"))
    messages = Messages()
    child = subprocess.Popen([*config["argv"], *args], stdout=subprocess.PIPE)
    out = sys.stdout.buffer
    with open(config["log"], "a", encoding="utf-8") as log:
        for line in child.stdout:
            try:
                record = json.loads(line)
            except ValueError:
                record = None
            ordinal = messages.completion(record) if isinstance(record, dict) else None
            native_delta = messages.delta(record) if isinstance(record, dict) else None
            for kind, message in (("completion", ordinal), ("delta", native_delta)):
                if message is not None:
                    log.write(json.dumps({"kind": kind, "message": message, "t": time.monotonic_ns()}) + "\n")
                    log.flush()
            out.write(line)
            out.flush()
    return child.wait()


def read_log(log: Path) -> list[tuple[int, int]]:
    """The (message ordinal, forward time) pairs, in forwarding order."""
    return _read_log(log, "completion")


def read_deltas(log: Path) -> list[tuple[int, int]]:
    """The associated (message ordinal, native delta forward time) pairs."""
    return _read_log(log, "delta")


def _read_log(log: Path, kind: str) -> list[tuple[int, int]]:
    if not log.exists():
        return []
    entries = [json.loads(line) for line in log.read_text("utf-8").splitlines()]
    return [(entry["message"], entry["t"]) for entry in entries if entry.get("kind", "completion") == kind]


def verdict(provider: str, completions: list[tuple[int, int]], reports: list[int]) -> str:
    """Qualify one run: a public report before the final message's completion.

    Codex must also complete an intermediate message distinct from its final
    one, so a report taken from the final item never qualifies.
    """
    if not completions or not reports:
        return FAIL
    final, final_at = completions[-1]
    if provider == "codex" and len({message for message, _ in completions}) < 2:
        return FAIL
    first = min(reports)
    if first == final_at:
        return INCONCLUSIVE
    return PASS if first < final_at else FAIL


def delta_verdict(completions: list[tuple[int, int]], deltas: list[tuple[int, int]]) -> str:
    """Qualify public native text against the final answer message's completion.

    The caller separately checks authoritative text parity and terminal success.
    Message ordinals are local observer data and never enter the public protocol.
    """
    if not completions:
        return FAIL
    final, completed_at = completions[-1]
    comparisons = [at - completed_at for message, at in deltas if message == final]
    if any(difference < 0 for difference in comparisons):
        return PASS
    return INCONCLUSIVE if 0 in comparisons else FAIL


if __name__ == "__main__":
    os.umask(0o077)
    sys.exit(proxy(sys.argv[1], sys.argv[2:]))
