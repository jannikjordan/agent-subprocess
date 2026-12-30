"""Drive S14 scripts through the public session API."""

import asyncio
import json
from contextvars import ContextVar
from dataclasses import asdict
from functools import partial
from types import SimpleNamespace
from unittest.mock import patch
from uuid import uuid4

from _repository import RUNNER
from _scenarios import wait_for_path
from agent_subprocess import AppToolsConfig, CommandResult, SessionError, SessionFinished, SessionRequest
from agent_subprocess import _protocol_tables, _session_api
from agent_subprocess._operations.requests import SessionOperation
from agent_subprocess._session_queue import SessionQueue
from agent_subprocess._transport.handshake import Handshake

BOUND = 45
ADAPTER_HOOK = "AGENT_SUBPROCESS_CORE_TEST_ADAPTER"
COMMANDS = {
    "send": "send", "interrupt": "interrupt", "set_mode": "set_approval_mode",
    "set_title": "set_title", "close": "close", "reply": "reply",
}
METADATA = {"kind", "session_ref", "provider", "sequence", "turn_id"}
_command_name = ContextVar("script_command", default=None)


def small_window(test, frames):
    """Negotiate an event window of `frames` and bound the queue by the same
    for the rest of the test. Returns the event set once that queue is full."""
    full = asyncio.Event()

    class ObservedQueue(SessionQueue):
        def offer(self, event, wire_bytes):
            accepted = super().offer(event, wire_bytes)
            if len(self._fifo) == frames:
                full.set()
            return accepted

    test.enterContext(patch.object(_protocol_tables, "EVENT_WINDOW_FRAMES", frames))
    test.enterContext(patch.object(_session_api, "SessionQueue", partial(ObservedQueue, frames=frames)))
    return full


def older_sdk_request(*members):
    """Write chat requests without `members`, as an SDK that did not know them."""
    original = Handshake._send_request

    def send(transport, remaining):
        if isinstance(transport._operation, SessionOperation):
            for member in members:
                transport._request = transport._request.replace(f',"{member}":true'.encode(), b"")
        return original(transport, remaining)

    return patch.object(Handshake, "_send_request", send)


def scripted_id():
    """Use S14's names for seam barriers that refer to admitted commands."""
    name = _command_name.get()
    return SimpleNamespace(hex=name) if name is not None else uuid4()


def adapter_handoff(root, adapter):
    """Write the core's S14 seam handoff in the confined case directory."""
    handoff = root / "adapter.json"
    handoff.write_text(json.dumps({"adapter": adapter, "case_dir": str(root)}), "utf-8")
    return str(handoff)


def subset(actual, expected, aliases):
    """Compare a JSON pattern, including references to earlier captures."""
    if isinstance(expected, dict):
        if set(expected) == {"$alias"}:
            return actual == aliases[expected["$alias"]]
        return isinstance(actual, dict) and all(
            key in actual and subset(actual[key], value, aliases) for key, value in expected.items()
        )
    if isinstance(expected, list):
        return isinstance(actual, (list, tuple)) and len(actual) == len(expected) and all(
            subset(value, pattern, aliases) for value, pattern in zip(actual, expected, strict=True)
        )
    if isinstance(actual, bool) or isinstance(expected, bool):
        return type(actual) is type(expected) and actual == expected
    return actual == expected


def event_data(event):
    """Project public attributes onto the names used by S14 patterns."""
    data = {key: value for key, value in asdict(event).items() if key not in METADATA}
    if event.kind == "approval_request":
        data["kind"] = data.pop("approval_kind")
    return data


def session_request(workspace, settings):
    """Build the public request with the conformance workspace and profile defaults."""
    fields = dict(settings)
    fields.setdefault("workspace_trusted", fields.get("permissions") != "app_tools")
    if "app_tools" in fields:
        config = fields["app_tools"]
        fields["app_tools"] = AppToolsConfig(**{
            **config, "command": config["command"].replace("{cwd}", str(workspace)),
        })
    return SessionRequest(cwd=workspace, **fields)


class SessionScript:
    """Run and check one case's commands, stream, barriers and terminal result."""

    def __init__(self, test, case):
        self.test = test
        self.root = test.root
        self.case = case
        self.expect = case["expect"]
        self.aliases = {}
        self.commands = {}
        self.pending = {}
        self.started = {}
        self.events = []
        self.paused = False

    def request(self, workspace):
        """Add the runner-owned working directory and default workspace trust."""
        return session_request(workspace, self.case["request"])

    def case_path(self, relative):
        """Resolve a file barrier within the fixture directory."""
        path = (self.root / relative).resolve()
        self.test.assertTrue(path.is_relative_to(self.root) and path != self.root, relative)
        return path

    async def drive(self, client, request, *, session_ref=None):
        """Run the script under a bound and settle the session on assertion failure."""
        clock = asyncio.get_running_loop().time
        async with asyncio.timeout(BOUND), asyncio.TaskGroup() as tasks:
            with patch.object(_session_api, "uuid4", scripted_id):
                token = _command_name.set(session_ref)
                try:
                    session = await client.open_session(request)
                finally:
                    _command_name.reset(token)
                self.opened = clock()
                stream = session.events()
                try:
                    async with session:
                        for index, step in enumerate(self.case["script"]):
                            await self.step(tasks, session, stream, index, step)
                        self.paused = False
                        async for event in stream:
                            self.events.append(event)
                        self.settled = clock()
                finally:
                    await stream.aclose()
        self.check_outcome()

    async def command(self, session, name, kind, value, entered):
        async def submit():
            method = getattr(session, COMMANDS[kind])
            if kind == "reply":
                reply = value.copy()
                if "request" in reply:
                    reply["request_id"] = self.aliases[reply.pop("request")]
                return await method(**reply)
            if kind in ("interrupt", "close"):
                return await method()
            return await method(value)

        token = _command_name.set(name)
        self.started[name] = asyncio.get_running_loop().time()
        entered.set()
        try:
            self.commands[name] = await submit()
        except SessionError as error:
            self.commands[name] = error
        finally:
            _command_name.reset(token)

    async def step(self, tasks, session, stream, index, step):
        """Execute a script action and preserve the stream even across individual waits."""
        keys = step.keys() - {"as", "wait", "capture"}
        self.test.assertEqual(len(keys), 1, step)
        kind, = keys
        value = step[kind]
        if kind in COMMANDS:
            name = step.get("as", f"c{index}")
            self.test.assertNotIn(name, self.pending)
            self.test.assertNotIn(name, self.commands)
            entered = asyncio.Event()
            task = tasks.create_task(self.command(session, name, kind, value, entered))
            # A background command must enter the API before the next step can race it.
            await entered.wait()
            if step.get("wait", True):
                await task
            else:
                self.pending[name] = task
        elif kind == "await_command":
            await self.pending.pop(value)
        elif kind == "await_event":
            self.test.assertFalse(self.paused, "await_event while consumption is stopped")
            async for event in stream:
                self.events.append(event)
                if self.matches(event, value):
                    if capture := step.get("capture"):
                        identifier = getattr(event, "request_id", None) or getattr(event, "call_id", None) or event.turn_id
                        self.test.assertIsNotNone(identifier, value)
                        self.aliases[capture] = identifier
                    break
            else:
                self.test.fail(f"stream ended before {value!r}")
        elif kind == "consume":
            self.paused = value == "stop"
        elif kind == "touch":
            self.case_path(value).touch()
        elif kind == "wait_for_file":
            bound = min(BOUND, value.get("timeout_ms", BOUND * 1000) / 1000)
            self.test.assertTrue(await wait_for_path(self.case_path(value["path"]), bound), value["path"])
        else:
            self.test.fail(f"unsupported session script action: {kind}")

    def matches(self, event, pattern):
        if event.kind != pattern["kind"]:
            return False
        turn = pattern.get("turn")
        if turn is not None:
            turn_id = event.turn_id
            if turn_id is None or self.aliases.get(turn, turn_id) != turn_id:
                return False
            if turn not in self.aliases and turn_id in self.aliases.values():
                return False
        if not subset(event_data(event), pattern.get("data", {}), self.aliases):
            return False
        if turn is not None:
            self.aliases[turn] = event.turn_id
        return True

    def check_outcome(self):
        test, expect = self.test, self.expect
        test.assertTrue(self.events, "empty SDK stream")
        test.assertIsInstance(self.events[-1], SessionFinished)
        self.check_pattern(asdict(self.events[-1].result), expect["result"])
        self.check_commands(expect.get("commands", {}))
        self.check_events(expect.get("events", {}))
        if timing := expect.get("timing"):
            origin = self.started[timing["from_command"]] if "from_command" in timing else self.opened
            elapsed = self.settled - origin
            test.assertGreaterEqual(elapsed, timing["seconds"] - RUNNER["epsilon_seconds"])
            test.assertLessEqual(elapsed, timing["seconds"] + RUNNER["slack_seconds"])
        if "adapter" in expect:
            actual = json.loads((self.root / "adapter-observed.json").read_text("utf-8"))
            self.check_pattern(actual, expect["adapter"])
        if "released_locks" in expect:
            test.assert_released(expect["released_locks"])
        if "redacted" in expect:
            test.assert_redacted([repr(event) for event in self.events], expect["redacted"])
        # The raw close proof checks the bounded published wire and the debug cleanup marker.
        supported = {"result", "events", "commands", "timing", "adapter", "observed", "released_locks",
                     "redacted", "cleanup_before_finished", "held_terminal_max_bytes"}
        test.assertFalse(expect.keys() - supported, "unchecked session expectation")

    def check_pattern(self, actual, expected):
        self.test.assertTrue(subset(actual, expected, self.aliases), f"{actual!r} did not match {expected!r}")

    def check_events(self, expect):
        test = self.test
        kinds = [event.kind for event in self.events]
        test.assertEqual(kinds.count("finished"), 1)
        if "kinds" in expect:
            test.assertEqual(kinds, expect["kinds"])
        for kind, count in expect.get("counts", {}).items():
            test.assertEqual(kinds.count(kind), count, kind)
        for kind in expect.get("absent", ()):
            test.assertNotIn(kind, kinds)
        remaining = iter(self.events)
        for pattern in expect.get("in_order", ()):
            test.assertTrue(any(self.matches(event, pattern) for event in remaining), pattern)

    def check_commands(self, expect):
        test = self.test
        results = [event for event in self.events if isinstance(event, CommandResult)]
        for name, result in self.commands.items():
            if isinstance(result, SessionError):
                test.assertFalse(any(event.command_id == name for event in results), name)
                actual = {"outcome": "local_error", "code": result.code, "reason": result.reason}
            else:
                test.assertEqual([event for event in results if event.command_id == name], [result], name)
                self.aliases[name] = result.command_id
                actual = {"outcome": result.outcome}
                if result.error:
                    actual.update(code=result.error.code, reason=result.error.reason)
            self.check_pattern(actual, expect.get(name, {"outcome": "accepted"}))
        test.assertFalse(expect.keys() - self.commands.keys(), "missing command results")
