"""Core requirement shared by the standalone example suites."""

import os
import unittest
from pathlib import Path

import agent_subprocess


def require_core() -> None:
    """Skip without a core locally and fail when CI requires one."""
    if agent_subprocess._core_path() is not None:
        return
    message = "No core: install a platform wheel or set AGENT_SUBPROCESS_CORE_PATH to a built core."
    if any(
        os.environ.get(name) == "1"
        for name in ("AGENT_SUBPROCESS_REQUIRE_CASES", "AGENT_SUBPROCESS_EXPECT_CORE")
    ):
        raise RuntimeError(message)
    raise unittest.SkipTest(message)


def scripted_provider(directory, events):
    """Reuse the example CLI's probes and prompt checks with chosen native events."""
    shared = Path(__file__).resolve().parent / "analysis_job"
    script = Path(directory) / "scripted_provider.py"
    script.write_text(
        f"import sys\nsys.path.insert(0, {str(shared)!r})\nimport fake_provider as fake\n"
        f"def response():\n    for event in {events!r}:\n        fake.emit(**event)\n"
        "fake.codex = fake.claude = response\nraise SystemExit(fake.main())\n",
        encoding="utf-8",
    )
    return script


class ConfiguredDemo:
    """In-memory UI fixture, separate from SDK qualification and provider tests."""

    def __init__(self, request):
        self.request = request
        self.decision = None
        self.cancelled = False
        self.receipt = None

    async def list_providers(self, **kwargs):
        """Show actual static eligibility, including disabled configured cells."""
        from agent_subprocess import ProviderInfo
        return (ProviderInfo(self.request.provider),)

    def start(self, request):
        """Supply the public-shaped fake handle without patching SDK gates."""
        from contextlib import asynccontextmanager

        @asynccontextmanager
        async def opened():
            yield self
        return opened()

    async def reply(self, request_id, decision):
        """Record one offered decision and return its synthetic receipt."""
        from agent_subprocess import CommandResult
        assert request_id == "demo-approval" and decision in {"allow", "deny"}
        self.decision = decision
        self.receipt = CommandResult(
            **self.metadata(3, turn_id=None), command_id="demo-reply", outcome="accepted", error=None,
        )
        return self.receipt

    def metadata(self, sequence, *, turn_id="demo-turn"):
        """Use one stable run identity for every control event."""
        return dict(session_ref="demo-run", provider=self.request.provider,
                    sequence=sequence, turn_id=turn_id)

    async def events(self):
        """Yield the synthetic action card, resolution, receipt and terminal event."""
        from agent_subprocess import ApprovalRequest, ApprovalResolved, RunEvent
        yield ApprovalRequest(
            **self.metadata(1), request_id="demo-approval", approval_kind="tool",
            decisions=("allow", "deny"), preview_complete=True,
            action={"tool": "Write", "input": {"file_path": "notes.txt", "content": "Synthetic notes"},
                    "paths": ["notes.txt"]},
        )
        assert self.decision is not None or self.cancelled, "The example left a card unanswered."
        if self.receipt is not None:
            yield ApprovalResolved(
                **self.metadata(2), request_id="demo-approval", reason="answered", decision=self.decision,
            )
            yield self.receipt
        result = await self.wait()
        yield RunEvent("demo-run", self.request.provider, 4, "answer_snapshot", text=result.text)
        yield RunEvent("demo-run", self.request.provider, 5, "finished", result=result)

    async def cancel(self):
        """Settle the fixture when the example cannot safely answer."""
        self.cancelled = True
        return await self.wait()

    async def wait(self):
        """Return a deterministic result without writing the previewed file."""
        from agent_subprocess import RunResult
        return RunResult("demo-run", self.request.provider,
                         "cancelled" if self.cancelled else "succeeded",
                         f"Synthetic action decision: {self.decision}. No files changed.")
