"""The `check` stage of the transport: one test per row of its state table.

The core is fake-core, which reads exactly the lines the SDK wrote, so the
observed bytes show whether a request followed the check.
"""

import asyncio
import json
import os
import tempfile
import threading
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from _repository import CURRENT
from _binaries import fake_core
from _scenarios import install_sidecar, read_observations, wait_until
from agent_subprocess import Client, Prompt, RunRequest, RunSettingError, _client
from agent_subprocess._codec import errors as _errors
from agent_subprocess._operations import requests as _requests
from agent_subprocess._transport import (
    core_transport as _core_transport,
    decision as _decision,
    handshake as _handshake,
    locate as _locate,
    core_process as _process,
    spawn as _spawn,
)

BOUND = 10
# A deadline that a core start beats also where starting one is slow, below BOUND.
STARTED = 5
RUN_ID = "run-check"
_OBSERVED = "core.observations.jsonl"
_HELLO = {"type": "hello", "protocol": 1, "core_version": "0.18.0", "features": CURRENT}
_DONE = {"type": "finished", "result": {"run_id": RUN_ID, "provider": "codex", "status": "succeeded",
                                        "text": "Ready.", "error": None}}
_LINE = {"read_stdin": {"lines": 1}}
_EOF = {"read_stdin": {}}


def checked(**changes) -> dict:
    return {"emit": {"type": "checked", "id": RUN_ID, "refusal": None, "control_lane": False, **changes}}


def refusal(raise_as="result", **changes) -> dict:
    return {"raise_as": raise_as, "code": "invalid_request", "message": "Synthetic refusal.", "reason": None,
            "tool": None, "remedy": None, **changes}


def frames_sent(log: Path) -> list:
    """The frames a fake core read, in order."""
    read = b"".join(bytes.fromhex(entry["hex"]) for entry in read_observations(log) if entry["event"] == "read")
    return [json.loads(line) for line in read.splitlines()]


def frames_read(log: Path) -> list:
    """The types of the frames a fake core read, in order."""
    return [frame["type"] for frame in frames_sent(log)]


def core_is_gone(case: unittest.TestCase, transport) -> None:
    """The core of `transport` was reaped, its owner thread ended and its pipes are closed."""
    process = transport._process
    case.assertIsNotNone(process.returncode)
    process._thread.join(BOUND)
    case.assertFalse(process._thread.is_alive())
    case.assertTrue(all(pipe is None or _spawn._pipe_closed(pipe) for pipe in process._pipes))


class Checking(_requests.RunOperation):
    """A run whose core is asked first, with an optional payload hook."""

    hook = None

    @property
    def checks(self) -> bool:
        return True

    def check_frame(self, host_cwd=None) -> bytes:
        return json.dumps({"type": "check", "id": self.run_id, "operation": "run", "selection": {}}).encode() + b"\n"

    def payload(self, host_cwd):
        if self.hook is not None:
            self.hook()
        return super().payload(host_cwd)


def operation(hook=None, deadline=30) -> Checking:
    run = Checking(RUN_ID, RunRequest("codex", ".", Prompt.text("Synthetic."), deadline_seconds=deadline))
    object.__setattr__(run, "hook", hook) if hook is not None else None
    return run


class CheckStageTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(folder.cleanup)
        self.root = self.base = Path(folder.name)
        self.core = self.root / ("synthetic-core.exe" if os.name == "nt" else "synthetic-core")

    def transport(self, *steps, run=None, **options):
        # A folder of its own: Windows may still hold the core of the case before.
        self.root = Path(tempfile.mkdtemp(dir=self.base))
        self.core = self.root / self.core.name
        install_sidecar(fake_core(), self.core, {"stdin": "on_demand", "steps": [{"emit": _HELLO}, *steps]},
                        _OBSERVED)
        return _core_transport.CoreTransport(self.core, run or operation(), lambda _: None, **options)

    async def settle(self, transport):
        result = (await asyncio.wait_for(transport.result(), BOUND)).result
        await asyncio.wait_for(transport.closed(), BOUND)
        return result

    def frames(self) -> list:
        """What the SDK wrote, frame by frame."""
        return frames_read(self.core.with_name(_OBSERVED))

    def assert_error(self, result, code, message=None):
        self.assertEqual(result.error.code, code, result.error)
        if message is not None:
            self.assertEqual(result.error.message, message)

    async def test_an_allowed_run_gets_one_check_then_its_request(self):
        transport = self.transport(_LINE, checked(), _LINE, {"emit": _DONE}, _EOF)
        self.assertEqual((await self.settle(transport)).status, "succeeded")
        self.assertEqual(self.frames(), ["check", "run"])
        self.assertIsNone(transport.answer.refusal)

    async def test_a_refusal_settles_and_writes_no_request(self):
        transport = self.transport(_LINE, checked(refusal=refusal()), _EOF)
        self.assert_error(await self.settle(transport), "invalid_request", "Synthetic refusal.")
        self.assertEqual(self.frames(), ["check"])
        self.assertEqual(transport.answer.refusal["raise_as"], "result")

    async def test_a_bad_answer_is_a_bad_frame(self):
        bad = "The core sent an invalid "
        rows = {
            "wrong id": (checked(id="other"), bad + "checked (id)."),
            "unknown raise_as": (checked(refusal=refusal("never")), None),
            "extra member": (checked(extra=1), None),
            "extra refusal member": (checked(refusal=refusal(extra=1)), None),
            "another frame": ({"emit": _DONE}, "The core sent an unexpected or out-of-order frame."),
        }
        for name, (step, message) in rows.items():
            with self.subTest(name):
                transport = self.transport(_LINE, step, _EOF)
                self.assert_error(await self.settle(transport), "core_error", message)
                self.assertIsNone(transport.answer)
                self.assertEqual(self.frames(), ["check"])

    async def test_a_member_that_comes_twice_is_a_bad_frame(self):
        """A second value must not replace the first one, whichever of the two refuses."""
        answer = json.dumps(checked(refusal=refusal())["emit"])
        members = ('"type": "checked"', f'"id": "{RUN_ID}"', '"refusal": {', '"control_lane": false',
                   '"raise_as": "result"', '"code": "invalid_request"', '"message": "Synthetic refusal."',
                   '"reason": null', '"tool": null', '"remedy": null')
        for member in members:
            name = member.split(":")[0]
            again = '"refusal": null, "refusal": {' if name == '"refusal"' else f"{member}, {member}"
            line = answer.replace(member, again, 1).encode() + b"\n"
            with self.subTest(member=name):
                transport = self.transport(_LINE, {"stdout_hex": line.hex()}, _EOF)
                self.assert_error(await self.settle(transport), "core_error")
                self.assertEqual(self.frames(), ["check"])

    async def test_a_second_answer_is_a_bad_frame(self):
        transport = self.transport(_LINE, checked(), _LINE, checked(), _EOF)
        self.assert_error(await self.settle(transport), "core_error",
                          "The core sent an unexpected or out-of-order frame.")

    async def test_whatever_the_core_writes_before_the_request_fails_the_run(self):
        """The payload is ready between the arrival of the bytes and their reading."""
        for name, more in (("a second answer", checked()["emit"]), ("a partial line", None)):
            with self.subTest(name):
                release = threading.Event()
                self.addCleanup(release.set)
                run = operation(lambda: release.wait(BOUND))
                extra = {"emit": more} if more else {"stdout_hex": b'{"type"'.hex()}
                received = _process._CorePipe.data_received
                transport = self.transport(_LINE, checked(), {"wait_for_file": "go", "timeout_ms": 30_000}, extra,
                                           _EOF, run=run)
                self.assertTrue(await wait_until(lambda: transport.answer is not None, BOUND))

                def then_ready(pipe, data):
                    received(pipe, data)
                    if pipe._fd == 1:
                        transport._payload_encoded(_requests.RunOperation.payload(run, None))
                with patch.object(_process._CorePipe, "data_received", then_ready):
                    (self.root / "go").touch()
                    self.assert_error(await self.settle(transport), "core_error",
                                      "The core sent an unexpected or out-of-order frame.")
                release.set()
                await self.gone()
                self.assertEqual(self.frames(), ["check"])

    async def test_a_core_that_got_only_a_check_is_killed_at_the_watchdog(self):
        rows = (("a refusal", [checked(refusal=refusal("setting"))], 30), ("no answer", [], STARTED))
        for name, answer, deadline in rows:
            with self.subTest(name):
                transport = self.transport(_LINE, *answer, {"sleep_ms": 60000}, run=operation(deadline=deadline),
                                           watchdog_seconds=0.5)
                await asyncio.wait_for(transport.closed(), 15)
                self.assertIsNotNone(transport._process.returncode)

    async def test_a_core_whose_request_outgrew_its_frame_is_killed_at_the_watchdog(self):
        """The answer came, but the request was never written."""
        def controlled():
            run = RunRequest("codex", os.path.abspath("."), Prompt.text("Synthetic."), permissions="user_cli",
                             workspace_trusted=True)
            return Checking(RUN_ID, run)

        base = len(controlled().payload(None)[0])
        opted = base + len(',"run_usage":true') + len(',"tool_inventory":true')
        for name, limit, lane in (("an opt-in", base, False), ("the event window", opted, True)):
            credit = {"features": [*CURRENT, "interactive_event_credit"]}
            with self.subTest(name), patch.object(_handshake, "MAX_OUTBOUND_FRAME_BYTES", limit), \
                    patch.dict(_HELLO, credit):
                transport = self.transport(_LINE, checked(control_lane=lane), {"sleep_ms": 60000},
                                           run=controlled(), watchdog_seconds=0.5)
                self.assertEqual((await asyncio.wait_for(transport.result(), BOUND)).result.status, "failed")
                await asyncio.wait_for(transport.closed(), 15)
                self.assertIsNotNone(transport._process.returncode)
                self.assertEqual(self.frames(), ["check"])
                self.assertTrue(transport._unsent)

    async def test_a_write_that_raises_counts_as_a_sent_request(self):
        """It may have reached the core, whose CLI then needs the core's cleanup."""
        write, raised = _core_transport.CoreTransport._write, []

        def failing(transport, data):
            if b'"type":"run"' not in bytes(data):
                return write(transport, data)
            raised.append(transport._unsent)
            raise OSError("synthetic")

        with patch.object(_core_transport.CoreTransport, "_write", failing):
            transport = self.transport(_LINE, checked(), _EOF)
            self.assertTrue(await wait_until(lambda: raised, BOUND))
        self.assertEqual((raised, transport._unsent), ([False], False))
        transport.cancel()
        await asyncio.wait_for(transport.closed(), BOUND)

    async def test_a_refusal_does_not_wait_for_a_core_the_system_will_not_kill(self):
        steps = [{"emit": _HELLO}, _LINE, checked(refusal=refusal("setting")), {"sleep_ms": 8000}]
        install_sidecar(fake_core(), self.core, {"stdin": "on_demand", "steps": steps}, _OBSERVED)
        transports = []

        def short(*args, **kwargs):
            transports.append(_core_transport.CoreTransport(*args, watchdog_seconds=0.5, **kwargs))
            return transports[0]

        with patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: str(self.core)}), \
                patch.object(_client, "CoreTransport", short), \
                patch.object(_client.uuid, "uuid4", return_value=SimpleNamespace(hex=RUN_ID)), \
                patch.object(_process._CoreProcess, "kill", side_effect=PermissionError):
            with self.assertRaises(RunSettingError):
                async with asyncio.timeout(5):
                    async with Client().start(RunRequest("codex", str(self.root), Prompt.text("Synthetic."))):
                        pass
        await asyncio.wait_for(transports[0].closed(), 15)

    async def test_an_early_end_of_the_core_is_a_core_error(self):
        for name, steps in (("exit", [_LINE]), ("closed output", [_LINE, {"close_stdout": True}, _EOF])):
            with self.subTest(name):
                self.assert_error(await self.settle(self.transport(*steps)), "core_error")
                self.assertEqual(self.frames(), ["check"])

    async def test_cancel_once_or_twice_while_checking_writes_no_request(self):
        for times in (1, 2):
            with self.subTest(times=times):
                transport = self.transport(_LINE, {"touch": "asked"}, _EOF, checked())
                await self.wait_for("asked")
                for _ in range(times):
                    transport.cancel()
                self.assert_error(await self.settle(transport), "cancelled")
                self.assertEqual(self.frames(), ["check"])
                self.assertIsNone(transport.answer)

    async def test_a_deadline_that_passes_while_checking_is_a_timeout_and_a_late_answer_changes_nothing(self):
        transport = self.transport(_LINE, _EOF, checked(refusal=refusal()), run=operation(deadline=STARTED))
        self.assert_error(await self.settle(transport), "timeout")
        self.assertEqual(self.frames(), ["check"])
        self.assertIsNone(transport.answer)

    async def test_an_expired_deadline_writes_nothing(self):
        transport = self.transport(_EOF, run=operation(deadline=1e-9))
        self.assert_error(await self.settle(transport), "timeout")
        self.assertEqual(self.frames(), [])

    async def test_an_unusable_deadline_is_never_written_whatever_the_answer(self):
        for name, answer, code in (("allowed", checked(), "invalid_request"),
                                   ("refused", checked(refusal=refusal(code="unsupported_setting")),
                                    "unsupported_setting")):
            with self.subTest(name):
                transport = self.transport(_LINE, answer, _EOF, run=operation(deadline=float("inf")))
                self.assert_error(await self.settle(transport), code)
                self.assertEqual(self.frames(), ["check"])

    async def test_cancel_and_deadline_while_the_payload_is_encoded_drop_it(self):
        for code, deadline in (("cancelled", 30), ("timeout", STARTED)):
            with self.subTest(code):
                entered, release = threading.Event(), threading.Event()
                self.addCleanup(release.set)
                run = operation(lambda: (entered.set(), release.wait(BOUND)), deadline)
                transport = self.transport(_LINE, checked(), _EOF, run=run)
                await asyncio.to_thread(entered.wait, BOUND)
                if code == "cancelled":
                    transport.cancel()
                self.assert_error(await self.settle(transport), code)
                release.set()
                await self.gone()
                self.assertEqual(self.frames(), ["check"])

    async def test_a_payload_that_cannot_be_encoded_fails_the_run(self):
        def fail():
            raise _errors.WireError("invalid_request", "Synthetic payload.")

        def crash():
            raise RuntimeError("synthetic")

        rows = ((fail, "invalid_request", "Synthetic payload."), (crash, "core_error", _decision._INTERNAL))
        for hook, code, message in rows:
            with self.subTest(code), self.assertLogs("agent_subprocess", "ERROR") if hook is crash else _nothing():
                transport = self.transport(_LINE, checked(), _EOF, run=operation(hook))
                self.assert_error(await self.settle(transport), code, message)
                self.assertEqual(self.frames(), ["check"])

    async def test_a_core_that_never_answers_is_let_go_at_the_watchdog(self):
        transport = self.transport(_LINE, {"sleep_ms": 20000}, run=operation(deadline=STARTED), watchdog_seconds=0.5)
        self.assert_error((await asyncio.wait_for(transport.result(), BOUND)).result, "core_error", _decision._EXPIRED)
        await asyncio.wait_for(transport.closed(), 30)

    async def wait_for(self, name: str) -> None:
        self.assertTrue(await wait_until((self.root / name).exists, BOUND), f"the fake core never wrote {name}")

    async def gone(self) -> None:
        """No payload thread stays behind."""
        def none():
            return not [thread for thread in threading.enumerate() if thread.name == "agent-subprocess-payload"]

        self.assertTrue(await wait_until(none, BOUND), "a payload thread stayed")


class LoopShutdownTest(unittest.TestCase):
    def test_a_loop_that_closes_while_checking_ends_the_core(self):
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as folder:
            core = Path(folder) / ("synthetic-core.exe" if os.name == "nt" else "synthetic-core")
            install_sidecar(fake_core(), core, {"stdin": "on_demand", "steps": [
                {"emit": _HELLO}, _LINE, {"touch": "asked"}, _EOF]}, _OBSERVED)

            async def abandon():
                transport = _core_transport.CoreTransport(core, operation(), lambda _: None)
                await wait_until((Path(folder) / "asked").exists, BOUND)
                return transport

            transport = asyncio.run(asyncio.wait_for(abandon(), BOUND))
            self.assertEqual(transport._settled.result().result.status, "cancelled")
            self.assertTrue(asyncio.run(wait_until(lambda: transport._process.returncode is not None, BOUND)))

    def test_a_loop_closed_hard_leaves_no_core_behind_that_got_no_request(self):
        """The core ignores the end of its input, and nothing of the loop runs again."""
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as folder:
            core = Path(folder) / ("synthetic-core.exe" if os.name == "nt" else "synthetic-core")
            install_sidecar(fake_core(), core, {"stdin": "on_demand", "steps": [
                {"emit": _HELLO}, _LINE, {"touch": "asked"}, {"sleep_ms": 60000}]}, _OBSERVED)
            loop = asyncio.new_event_loop()

            async def abandon():
                transport = _core_transport.CoreTransport(core, operation(), lambda _: None, watchdog_seconds=0.5)
                await wait_until((Path(folder) / "asked").exists, BOUND)
                return transport

            transport = loop.run_until_complete(asyncio.wait_for(abandon(), BOUND))
            loop.close()
            transport._process._thread.join(BOUND)
            core_is_gone(self, transport)


def _nothing():
    import contextlib

    return contextlib.nullcontext()


if __name__ == "__main__":
    unittest.main()
