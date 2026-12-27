"""Configured credit validation and cancellation drain regressions."""

import asyncio
import json
import os
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from _repository import CURRENT
from _binaries import fake_cli, fake_core, real_core
from _scenarios import ScopedCoreTestMixin, install_sidecar, checked_steps
from agent_subprocess import (
    Client,
    RunRequest,
    RunEvent,
    Prompt,
    _client,
    _core,
    _protocol_tables,
    _run_rules,
)
from agent_subprocess._session_queue import CreditedSessionQueue
from agent_subprocess._wire import WireError
from test_configured_run import RUN, control


class ConfiguredSafetyTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    async def test_invalid_window_wire_refuses_before_launch(self):
        windows = [
            {"frames": 0, "bytes": 33554432},
            {"frames": 513, "bytes": 33554432},
            {"frames": 1, "bytes": 33554431},
            {"frames": 1, "bytes": 34603009},
            {"frames": 1},
            {"bytes": 33554432},
            {},
        ]
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            scenario = root / "never.json"
            scenario.write_text(json.dumps({"observe": "provider.jsonl"}))
            for provider in ("claude", "codex"):
                for window in windows:
                    with self.subTest(provider=provider, window=window):
                        child = await asyncio.create_subprocess_exec(
                            str(real_core()),
                            stdin=asyncio.subprocess.PIPE,
                            stdout=asyncio.subprocess.PIPE,
                        )
                        await child.stdout.readline()
                        frame = dict(
                            type="run",
                            run_id=RUN,
                            provider=provider,
                            cwd=str(root),
                            prompt="Synthetic",
                            permissions="user_cli",
                            workspace_trusted=True,
                            deadline_seconds=5,
                            event_window=window,
                            executable=[str(fake_cli()), str(scenario)],
                        )
                        child.stdin.write(json.dumps(frame).encode() + b"\n")
                        await child.stdin.drain()

                        async def terminal():
                            while line := await child.stdout.readline():
                                frame = json.loads(line)
                                if frame["type"] == "finished":
                                    return frame["result"]
                            self.fail("missing terminal")

                        result = await asyncio.wait_for(terminal(), 15)
                        await child.communicate()
                        self.assertEqual(result["error"]["code"], "invalid_request")
                        self.assertFalse((root / "provider.jsonl").exists())

    async def test_cancel_releases_terminal_control_backpressure(self):
        await self.cancel_drain(deltas=False)

    async def test_cancel_combines_core_and_sdk_delta_discards_once(self):
        await self.cancel_drain(deltas=True)

    async def cancel_drain(self, *, deltas):
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            binary = root / ("core.exe" if os.name == "nt" else "core")

            def card(sequence):
                if deltas:
                    return dict(type="event", run_id=RUN, provider="codex", sequence=sequence,
                                kind="answer_delta", text="Synthetic delta")
                return control(
                    "codex",
                    sequence,
                    "approval_request",
                    request_id=f"a{sequence}",
                    kind="tool",
                    decisions=["deny"],
                    preview_complete=True,
                    action={"tool": "Write", "input": {}, "paths": []},
                )

            steps = [
                {
                    "emit": dict(
                        type="hello",
                        protocol=1,
                        core_version="0.6.0",
                        features=[*CURRENT, "interactive_event_credit"],
                    )
                },
                *checked_steps(RUN, True),
                {"read_stdin": {"lines": 1}},
                {"emit": card(1)},
                {
                    "emit": dict(
                        type="commands_done",
                        session_ref=RUN,
                        provider="codex",
                        last_sequence=1,
                        ordinary_count=0,
                        close_id=None,
                        status="cancelled",
                        error_code="cancelled",
                    )
                },
                {"emit": card(2)},
                {"emit": card(3)},
                {"read_stdin": {"lines": 1}},
                {
                    "emit": dict(
                        type="finished",
                        result=dict(
                            run_id=RUN,
                            provider="codex",
                            status="cancelled",
                            text=None,
                            error=dict(
                                code="cancelled", message="Synthetic cancellation."
                            ),
                        ),
                    )
                },
            ]
            if deltas:
                steps.insert(-1, {"emit": control("codex", 4, "notice", reason="events_discarded", count=2)})
            install_sidecar(
                fake_core(),
                binary,
                {"stdin": "on_demand", "steps": steps},
                "core.jsonl",
            )
            blocked = asyncio.Event()
            original = CreditedSessionQueue.offer

            def observed(queue, *args, **kwargs):
                try:
                    return original(queue, *args, **kwargs)
                except WireError as error:
                    if error.code == "consumer_stalled":
                        blocked.set()
                    raise

            negotiate = _client.Session._negotiate

            def one_frame(run, enabled):
                negotiate(run, enabled)
                if enabled:
                    run._credited_queue._frames = 1

            evidence = frozenset(
                {
                    (
                        "run_user_cli",
                        "codex",
                        _run_rules.host_os(),
                        "user_cli",
                        "ephemeral",
                    )
                }
            )
            if deltas:
                evidence = evidence | {("answer_deltas", "codex", _run_rules.host_os(), "user_cli", "ephemeral")}
            with (
                patch.dict(os.environ, {_core.CORE_PATH_VARIABLE: str(binary)}),
                patch.object(_protocol_tables, "RUN_EVIDENCE", evidence),
                patch.object(
                    _client.uuid, "uuid4", return_value=SimpleNamespace(hex=RUN)
                ),
                patch.object(CreditedSessionQueue, "offer", observed),
                patch.object(_client.Session, "_negotiate", one_frame),
                patch.object(_protocol_tables, "EVENT_WINDOW_FRAMES", 1),
            ):
                async with Client().start(
                    RunRequest(
                        "codex",
                        root,
                        Prompt.text("Synthetic"),
                        permissions="user_cli",
                        workspace_trusted=True,
                        answer_deltas=deltas,
                    )
                ) as run:
                    run._transport._watchdog_seconds = 30
                    await asyncio.wait_for(blocked.wait(), 15)
                    result = await asyncio.wait_for(run.cancel(), 5)
                    self.assertEqual(
                        (result.status, result.error.code), ("cancelled", "cancelled")
                    )
                    self.assertIsNone(run._transport._facts.session_failure)
                    self.assertEqual(
                        run._queue.qsize(),
                        1,
                        "only the terminal is in the ordinary queue",
                    )
                    self.assertEqual(len(run._credited_queue._fifo), 1)
                    events = [event async for event in run.events()]
                    self.assertEqual(
                        sum(event.kind == ("answer_delta" if deltas else "approval_request") for event in events), 1
                    )
                    notices = [event for event in events if event.kind == "notice"]
                    self.assertEqual(len(notices), 1)
                    self.assertEqual(
                        (notices[0].reason, notices[0].count, notices[0].sdk_count),
                        ("events_discarded", 4 if deltas else 2, 2),
                    )
                    if deltas:
                        self.assertEqual(notices[0].core_count, 2)
                        self.assertIsInstance(next(event for event in events if event.kind == "answer_delta"), RunEvent)
                    self.assertEqual(sum(event.kind == "finished" for event in events), 1)
                    self.assertEqual(events[-1].result.status, "cancelled")
                    self.assertEqual(len(run._control_sizes), 0)
                    await run._transport.closed()
