"""Production transport, queue isolation and exact configured refusal regressions."""

import asyncio
import json
import os
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from _refused import refused_run
from _repository import CURRENT
from _binaries import fake_cli, fake_core, real_core
from _scenarios import ScopedCoreTestMixin, install_sidecar, checked_steps
from agent_subprocess import (
    Client,
    Session,
    Prompt,
    RunRequest,
    RunSettingError,
    ProviderInfo,
)
from agent_subprocess import _client, _protocol_tables
from agent_subprocess._transport import locate as _locate
from _repository import host_os
from test_configured_run import RUN, control
from test_run_preflight import Poison
from test_run_rules import SCHEMA_FRESH, REPORTS_FRESH

DELTA = (
    'Codex live answer streaming (answer_deltas=True) is unverified for permissions="user_cli" with fresh ephemeral on '
    'macOS in this build. '
    'Requires a Codex build and worker advertising run_user_cli_answer_deltas for user_cli and fresh ephemeral. '
    'Only after approving the workspace and CLI setup, use permissions="user_cli", workspace_trusted=True, '
    'session="ephemeral", omit resume_session_id, omit output_schema, omit reports, answer_deltas=True, '
    'omit approval_policy, omit approval_timeout_seconds for live answer deltas (answer_deltas=True).'
).replace('macOS', {'darwin': 'macOS', 'linux': 'Linux', 'win32': 'Windows'}[host_os()])

CONSENT = "Configured runs require workspace_trusted=True. Acknowledge the workspace and CLI setup before starting."
CASES = (
    (
        "output_schema",
        "Codex structured output (output_schema) require clean permissions in this build. Configured runs support ordinary text and separately verified native answer deltas. "
        + SCHEMA_FRESH,
    ),
    (
        "reports",
        "Codex task reports (reports) require clean permissions in this build. Configured runs support ordinary text and separately verified native answer deltas. "
        + REPORTS_FRESH,
    ),
    ("answer_deltas", DELTA),
)


class ConfiguredReviewTest(ScopedCoreTestMixin, unittest.IsolatedAsyncioTestCase):
    async def test_exact_refusals_across_public_entries_discovery_and_wire(self):
        async with self.case_directory() as directory:
            root = Path(directory).resolve()
            scenario = root / "never.json"
            scenario.write_text(json.dumps({"observe": "provider.jsonl"}))
            for feature, expected in CASES:
                if feature == "answer_deltas" and (
                    "answer_deltas", "codex", host_os(), "user_cli", "ephemeral"
                ) in _protocol_tables.RUN_EVIDENCE:
                    continue  # Qualified deltas use the positive configured delivery tests.
                for consent in (True, False):
                    message = expected if consent else CONSENT
                    code = "unsupported_setting" if consent else "invalid_request"
                    fields = {feature: True if feature == "answer_deltas" else Poison()}
                    request = RunRequest(
                        "codex",
                        root,
                        Prompt.text("Synthetic"),
                        permissions="user_cli",
                        workspace_trusted=consent,
                        **fields,
                    )
                    for entry in ("direct", "start", "run"):
                        with (
                            self.subTest(feature=feature, consent=consent, entry=entry),
                            refused_run(self) as executables,
                            self.assertRaises(RunSettingError) as caught,
                        ):
                            client = Client(executables=executables)
                            if entry == "direct":
                                Session(request, executables["codex"])
                            elif entry == "run":
                                await client.run(request)
                            else:
                                async with client.start(request):
                                    self.fail("accepted")
                        self.assertEqual((caught.exception.code, caught.exception.message), (code, message))
                    if consent:
                        statuses = ProviderInfo("codex").feature_status(
                            operation="run", permissions="user_cli"
                        )
                        status = next(s for s in statuses if s.name == feature)
                        self.assertEqual((status.code, status.message), (code, message))
                    child = await asyncio.create_subprocess_exec(
                        str(real_core()),
                        stdin=asyncio.subprocess.PIPE,
                        stdout=asyncio.subprocess.PIPE,
                    )
                    await child.stdout.readline()
                    frame = dict(
                        type="run",
                        run_id=RUN,
                        provider="codex",
                        cwd=str(root),
                        prompt="Synthetic",
                        permissions="user_cli",
                        workspace_trusted=consent,
                        deadline_seconds=5,
                        executable=[str(fake_cli()), str(scenario)],
                        **{
                            feature: True
                            if feature == "answer_deltas"
                            else "poisoned payload"
                        },
                    )
                    child.stdin.write(json.dumps(frame).encode() + b"\n")
                    await child.stdin.drain()

                    async def terminal():
                        while line := await child.stdout.readline():
                            value = json.loads(line)
                            if value["type"] == "finished":
                                return value["result"]
                        self.fail("missing terminal")

                    results = [await asyncio.wait_for(terminal(), 15)]
                    await child.communicate()
                    self.assertEqual(len(results), 1)
                    self.assertEqual(
                        (results[0]["error"]["code"], results[0]["error"]["message"]),
                        (code, message),
                    )
                    self.assertFalse((root / "provider.jsonl").exists())

    async def test_a_trusted_restricted_run_decodes_no_control_frames(self):
        finished = dict(type="finished", result=dict(
            run_id=RUN, provider="codex", status="succeeded", text="Answer", error=None))
        card = control("codex", 1, "approval_request", request_id="a1", kind="tool", decisions=["deny"],
                       preview_complete=True, action={"tool": "Write", "input": {}, "paths": []})
        for frames, expected in (((finished,), None), ((card, finished), "core_error")):
            async with self.case_directory() as directory:
                root = Path(directory).resolve()
                binary = root / ("core.exe" if os.name == "nt" else "core")
                steps = [
                    {"emit": dict(type="hello", protocol=1, core_version="0.6.0", features=CURRENT)},
                    *checked_steps(RUN),
                    {"read_stdin": {"lines": 1}},
                    *({"emit": frame} for frame in frames),
                ]
                install_sidecar(fake_core(), binary, {"stdin": "on_demand", "steps": steps}, "core.jsonl")
                with (
                    self.subTest(expected=expected),
                    patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: str(binary)}),
                    patch.object(_client.uuid, "uuid4", return_value=SimpleNamespace(hex=RUN)),
                ):
                    result = await Client().run(RunRequest(
                        "codex", root, Prompt.text("Synthetic"), workspace_trusted=True))
                    self.assertEqual(result.error and result.error.code, expected, result)

    async def test_controls_preserve_all_ordinary_slots_and_overflow_notice(self):
        for count in (128, 129):
            with self.subTest(count=count):
                async with self.case_directory() as directory:
                    root = Path(directory).resolve()
                    binary = root / ("core.exe" if os.name == "nt" else "core")
                    steps = [
                        {
                            "emit": dict(
                                type="hello",
                                protocol=1,
                                core_version="0.6.0",
                                features=CURRENT,
                            )
                        },
                        *checked_steps(RUN, True),
                        {"read_stdin": {"lines": 1}},
                    ]
                    steps += [
                        {
                            "emit": control(
                                "codex",
                                i + 1,
                                "approval_request",
                                request_id=f"a{i}",
                                kind="tool",
                                decisions=["deny"],
                                preview_complete=True,
                                action={"tool": "Write", "input": {}, "paths": []},
                            )
                        }
                        for i in range(128)
                    ]
                    steps += [
                        {
                            "emit": dict(
                                type="event",
                                run_id=RUN,
                                provider="codex",
                                sequence=129 + i,
                                kind="answer_snapshot",
                                text=str(i),
                            )
                        }
                        for i in range(count)
                    ]
                    steps += [
                        {
                            "emit": dict(
                                type="commands_done",
                                session_ref=RUN,
                                provider="codex",
                                last_sequence=128 + count,
                                ordinary_count=0,
                                close_id=None,
                                status="closed",
                                error_code=None,
                            )
                        },
                        {
                            "emit": dict(
                                type="finished",
                                result=dict(
                                    run_id=RUN,
                                    provider="codex",
                                    status="succeeded",
                                    text="Answer",
                                    error=None,
                                ),
                            )
                        }
                    ]
                    install_sidecar(
                        fake_core(),
                        binary,
                        {"stdin": "on_demand", "steps": steps},
                        "core.jsonl",
                    )
                    with (
                        patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: str(binary)}),
                        patch.object(
                            _client.uuid, "uuid4", return_value=SimpleNamespace(hex=RUN)
                        ),
                    ):
                        async with Client().start(
                            RunRequest(
                                "codex",
                                root,
                                Prompt.text("Synthetic"),
                                permissions="user_cli",
                                workspace_trusted=True,
                            )
                        ) as run:
                            result = await run.wait()
                            self.assertEqual(result.status, "succeeded", result.error)
                            events = [e async for e in run.events()]
                            self.assertEqual(
                                sum(e.kind == "approval_request" for e in events), 128
                            )
                            self.assertEqual(
                                [e.text for e in events if e.kind == "answer_snapshot"],
                                list(map(str, range(128))),
                            )
                            self.assertEqual(
                                sum(
                                    getattr(e, "activity", None) == "stream_truncated"
                                    for e in events
                                ),
                                int(count > 128),
                            )
                            self.assertEqual(run._ordinary, 0)
