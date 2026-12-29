"""What a refused run or chat leaves behind, one assertion set for every entry test.

The core is asked, so one core starts: it gets exactly the check, then the end
of input, and is gone before the caller learns of the refusal. No request is
encoded, no provider CLI starts, and the request's ID reaches nothing the
application can see.
"""

import json
import logging
import os
import tempfile
import types
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import patch

from _binaries import real_core
from _scenarios import install_fake, observations
from agent_subprocess import RunSettingError, _client, _run_check, _session_api
from agent_subprocess._operations import requests as _requests
from agent_subprocess._transport import core_transport as _core_transport, locate as _locate

SENTINEL = "5e471e1-never-seen"


class _Written:
    """The sync path's stdin: what was written, and whether it was closed."""

    def __init__(self, pipe, core):
        self._pipe, self._core = pipe, core

    def write(self, data) -> int:
        count = self._pipe.write(data)
        self._core["read"] += bytes(data[:count])
        return count

    def close(self) -> None:
        self._core["closed"] = True
        self._pipe.close()

    @property
    def closed(self) -> bool:
        return self._pipe.closed


@contextmanager
def _watched_cores():
    """Every core of either path, with what it was sent and whether it is gone."""
    cores: list[dict] = []
    start, write, give_up = _run_check._start, _core_transport.CoreTransport.write_frame, _core_transport.CoreTransport._give_up_stdin

    def started(path):
        process = start(path)
        core = {"read": b"", "closed": False, "gone": lambda: process.poll() is not None}
        process.stdin = _Written(process.stdin, core)
        cores.append(core)
        return process

    def of(transport) -> dict:
        for core in cores:
            if core.get("transport") is transport:
                return core
        core = {"transport": transport, "read": b"", "closed": False,
                "gone": lambda: transport._facts.exited_at is not None}
        cores.append(core)
        return core

    def written(transport, frame):
        of(transport)["read"] += frame
        return write(transport, frame)

    def given_up(transport):
        give_up(transport)
        of(transport)["closed"] = transport._stdin_closed()

    with patch.object(_run_check, "_start", started), patch.object(_core_transport.CoreTransport, "write_frame", written), \
            patch.object(_core_transport.CoreTransport, "_give_up_stdin", given_up):
        yield cores


@contextmanager
def refused_run(test):
    """Expect one refused run or chat inside; yields the fake CLI's argv by provider.
    The real core is asked unless the block names another."""
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as directory, \
            patch.dict(os.environ, {_locate.CORE_PATH_VARIABLE: str(real_core())}):
        root = Path(directory).resolve()
        executables = {name: install_fake(root, name, {"run": {"steps": []}}) for name in ("claude", "codex")}
        records: list[str] = []
        handler = logging.Handler(logging.DEBUG)
        handler.emit = lambda record: records.append(record.getMessage())
        logger = logging.getLogger("agent_subprocess")
        logger.addHandler(handler)
        try:
            with _watched_cores() as cores, \
                    patch.object(_client.uuid, "uuid4", return_value=types.SimpleNamespace(hex=SENTINEL)), \
                    patch.object(_session_api, "uuid4", return_value=types.SimpleNamespace(hex=SENTINEL)), \
                    patch.object(_requests.RunOperation, "payload", side_effect=AssertionError("encoded")), \
                    patch.object(_requests.SessionOperation, "payload", side_effect=AssertionError("encoded")):
                yield executables
        finally:
            logger.removeHandler(handler)
        test.assertEqual(len(cores), 1, "one core was asked")
        sent = [json.loads(line)["type"] for line in cores[0]["read"].splitlines()]
        test.assertEqual(sent, ["check"])
        test.assertTrue(cores[0]["closed"], "the core got no end of input")
        test.assertTrue(cores[0]["gone"](), "the core is still there")
        for name in executables:
            test.assertEqual(observations(root, name), [], "a provider was launched")
        test.assertNotIn(SENTINEL, "".join(records))


def assert_hides_run_id(test, error: RunSettingError) -> None:
    test.assertNotIn(SENTINEL, f"{error} {error!r} {vars(error)!r}")
