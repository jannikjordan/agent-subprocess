"""Fake CLI scenarios, sidecar installs and observations shared by the runners."""

import asyncio
from contextlib import AsyncExitStack, asynccontextmanager
from unittest.mock import patch
import contextlib
import http.server
import json
import os
import socketserver
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import TextIO

from _binaries import copy_binary, fake_cli, real_core

CODEX_VERSION = "codex-cli 0.171.0"
CODEX_ACCOUNT = {
    "account": {"type": "chatgpt", "planType": "prolite"},
    "requiresOpenaiAuth": True,
}
READ_PROMPT = {"read_stdin": {}}
ANSWER = [
    {"emit": {"type": "thread.started", "thread_id": "test-thread"}},
    {"emit": {"type": "turn.started"}},
    {
        "emit": {
            "type": "item.completed",
            "item": {"type": "agent_message", "text": "Ready."},
        }
    },
    {"emit": {"type": "turn.completed", "usage": {"input_tokens": 2}}},
]


class LoopbackServer(http.server.ThreadingHTTPServer):
    """An HTTP server that skips the reverse lookup of its own address.

    The first lookup in a process can wait for name servers, on some macOS
    hosts longer than a terminal worker may run. Nothing here reads the name.
    """

    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


@contextlib.contextmanager
def serve(handler, tls=None):
    """Serve the synthetic provider or proxy only on loopback."""
    with LoopbackServer(("127.0.0.1", 0), handler) as server:
        if tls:
            server.socket = tls.wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        thread.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            thread.join()


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass


def write_scenario(path: Path, scenario: dict, observe: str) -> None:
    """Write a fake CLI scenario whose observations land at `observe`, relative to it."""
    path.write_text(json.dumps({**scenario, "observe": observe}), "utf-8")


def install_sidecar(fake: Path, binary: Path, scenario: dict, observe: str) -> None:
    """Copy the fake to `binary`, where it reads the sidecar scenario next to it."""
    copy_binary(fake, binary)
    write_scenario(binary.with_name(binary.name + ".scenario.json"), scenario, observe)


WINDOWS = os.name == "nt"
# How long Windows may go on holding a file of a case folder.
REMOVAL_SECONDS = 5


class _CaseFolder(tempfile.TemporaryDirectory):
    """A temporary directory whose removal outlasts a short Windows file lock.

    Windows refused to delete a test core right after its process was reaped
    (WinError 32). Who held it is unproven: a late release by Windows itself or
    a scanner is assumed. A file that stays locked still fails the test.
    """

    def cleanup(self):
        if self._ignore_cleanup_errors:
            return super().cleanup()
        deadline = time.monotonic() + REMOVAL_SECONDS
        while True:
            try:
                super().cleanup()
            except PermissionError as error:
                left = error
            else:
                # A repeated cleanup can return although the folder is still there.
                try:
                    os.lstat(self.name)
                except FileNotFoundError:
                    return
                except OSError as error:
                    left = error
                else:
                    left = OSError(f"The case folder is still there: {self.name}")
            if not WINDOWS or time.monotonic() >= deadline:
                raise left
            time.sleep(0.05)


def workspace_directory(**kwargs) -> tempfile.TemporaryDirectory:
    """Create a private workspace with no host .codex in its ancestry."""
    candidates = [tempfile.gettempdir()]
    if os.name != "nt":
        candidates.append("/tmp")
    elif system := os.environ.get("SystemRoot"):
        candidates.append(str(Path(system) / "Temp"))
    for candidate in dict.fromkeys(candidates):
        try:
            base = Path(candidate).resolve(strict=True)
            for ancestor in (base, *base.parents):
                try:
                    (ancestor / ".codex").lstat()
                except FileNotFoundError:
                    continue
                break
            else:
                return _CaseFolder(dir=base, **kwargs)
        except OSError:
            continue
    raise OSError("No writable temporary directory without .codex ancestors.")


def _open_windows_observation_fd(path: str, flags: int) -> int:
    import _winapi
    import msvcrt

    share_read, share_write, share_delete = 1, 2, 4
    handle = _winapi.CreateFile(
        path,
        _winapi.GENERIC_READ,
        share_read | share_write | share_delete,
        _winapi.NULL,
        _winapi.OPEN_EXISTING,
        0,
        _winapi.NULL,
    )
    try:
        return msvcrt.open_osfhandle(handle, flags)
    except BaseException:
        _winapi.CloseHandle(handle)
        raise


def open_observations(path: Path) -> TextIO:
    """Open one snapshot of the observations log."""
    # Delete sharing lets the fake publish a new snapshot while we read this one.
    opener = _open_windows_observation_fd if sys.platform == "win32" else None
    return open(path, encoding="utf-8", opener=opener)


def read_observations(path: Path) -> list[dict]:
    """What a fake recorded at `path`, empty when it never ran.

    A failed assertion of the fake fails the test, whoever reads the file.
    """
    try:
        with open_observations(path) as snapshot:
            entries = [json.loads(line) for line in snapshot]
    except FileNotFoundError:
        return []
    for entry in entries:
        if "assertion_failed" in entry:
            raise AssertionError(f"fake {path.name} {entry['kind']}: {entry['assertion_failed']}")
    return entries


def codex_scenario(*steps: dict) -> dict:
    """A signed-in Codex whose run executes `steps`."""
    return {
        "version": CODEX_VERSION,
        "account": {"result": CODEX_ACCOUNT},
        "run": {"steps": list(steps)},
    }


def install_fake(root: Path, provider: str, scenario: dict) -> tuple[str, str]:
    """Write the scenario under `root` and return the executable override that uses it.

    The override runs under the real core, which this requires on its own
    (`real_core`), so a staged fake CLI never stands in for the core's setup.
    """
    real_core()
    path = root / f"{provider}.scenario.json"
    write_scenario(path, scenario, f"{provider}.observations.jsonl")
    return str(fake_cli()), str(path)


def observations(root: Path, provider: str = "codex") -> list[dict]:
    """What the fake `provider` recorded under `root`."""
    return read_observations(root / f"{provider}.observations.jsonl")


def launches(root: Path, provider: str = "codex") -> list[dict]:
    """The fake's recorded invocations, without its progress entries."""
    return [entry for entry in observations(root, provider) if "argv" in entry]


def checked_steps(run_id: str, control_lane: bool = False) -> list[dict]:
    """What a fake core does before a run's request: read the check and allow it."""
    answer = {"type": "checked", "id": run_id, "refusal": None, "control_lane": control_lane}
    return [{"read_stdin": {"lines": 1}}, {"emit": answer}]


def allowing(scenario: dict, run_id: str) -> dict:
    """A run scenario whose core first allows the check, right after its hello."""
    hello, *rest = scenario["steps"]
    return {**scenario, "steps": [hello, *checked_steps(run_id), *rest]}


def with_run_id(value, run_id: str):
    """The scenario with every `{run_id}` replaced, so the core can echo the SDK's ID."""
    if isinstance(value, str):
        return value.replace("{run_id}", run_id)
    if isinstance(value, list):
        return [with_run_id(item, run_id) for item in value]
    if isinstance(value, dict):
        return {key: with_run_id(item, run_id) for key, item in value.items()}
    return value


async def wait_until(condition, bound: float) -> bool:
    """Poll observed state until it holds or the monotonic deadline expires."""
    give_up = time.monotonic() + bound
    while not condition():
        if time.monotonic() >= give_up:
            return False
        await asyncio.sleep(0.01)
    return True


async def wait_for_path(path: Path, bound: float) -> bool:
    """Wait until `path` exists; False once `bound` seconds passed."""
    return await wait_until(path.exists, bound)


class ScopedCoreTestMixin:
    """Reap test cores before removing their executable or observation files."""

    async def asyncSetUp(self):
        """Track public transports for the lifetime of an async test."""
        from agent_subprocess import _client, _session_api

        self.enterContext(patch.object(_client, "CoreTransport", self.scoped_transport))
        self.enterContext(patch.object(_session_api, "CoreTransport", self.scoped_transport))

    def scoped_transport(self, *args, **kwargs):
        """Retain the fixture until its core and pipe handles have closed."""
        from agent_subprocess._transport import core_transport as _core_transport

        transport = _core_transport.CoreTransport(*args, **kwargs)
        self.addAsyncCleanup(transport.closed)
        return transport

    @asynccontextmanager
    async def case_directory(self, **kwargs):
        """Finish this case's cleanup before deleting its private workspace."""
        with workspace_directory(**kwargs) as directory:
            root = Path(directory).resolve()
            with patch.object(self, "root", root, create=True):
                async with self.core_scope():
                    yield root

    @asynccontextmanager
    async def core_scope(self):
        """Drain this group's transports before reusing its fixture files."""
        cleanup = AsyncExitStack()
        try:
            with patch.object(self, "addAsyncCleanup", cleanup.push_async_callback):
                yield
        finally:
            # Shielding alone lets the caller unwind while cleanup still runs.
            # Retain and join the task before a containing directory can exit.
            async def close():
                try:
                    await cleanup.aclose()
                except BaseException as error:
                    # Carry the error back to the owner, including cancellation.
                    # A cancelled shield may otherwise log it as unobserved.
                    return error
                return None

            closing = asyncio.create_task(close())
            cancelled = None
            while True:
                try:
                    await asyncio.shield(closing)
                    break
                except asyncio.CancelledError as error:
                    cancelled = error
                    if closing.done():
                        break
            cleanup_error = closing.result()
            if cleanup_error is not None:
                raise cleanup_error
            if cancelled is not None:
                raise cancelled
