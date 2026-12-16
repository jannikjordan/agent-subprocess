"""Fake CLI scenarios, sidecar installs and observations shared by the runners."""

import asyncio
import json
import os
import shutil
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path
from typing import TextIO

from _binaries import fake_cli, real_core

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


def write_scenario(path: Path, scenario: dict, observe: str) -> None:
    """Write a fake CLI scenario whose observations land at `observe`, relative to it."""
    path.write_text(json.dumps({**scenario, "observe": observe}), "utf-8")


def install_sidecar(fake: Path, binary: Path, scenario: dict, observe: str) -> None:
    """Copy the fake to `binary`, where it reads the sidecar scenario next to it."""
    shutil.copy2(fake, binary)
    write_scenario(binary.with_name(binary.name + ".scenario.json"), scenario, observe)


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
                return tempfile.TemporaryDirectory(dir=base, **kwargs)
        except OSError:
            continue
    raise OSError("No writable temporary directory without .codex ancestors.")


@contextmanager
def scratch_directory(parent: Path, release_seconds: float = 5.0):
    """A temporary directory under `parent` that holds a copied executable.

    The SDK reports a run before the OS lets go of the core's image, and
    Windows refuses to delete a running image (WinError 5) until the exiting
    process is gone: about 0.1 s on a slow disk. The removal therefore
    retries for `release_seconds` instead of racing that exit.
    """
    directory = Path(tempfile.mkdtemp(dir=parent))
    try:
        yield directory
    finally:
        give_up = time.monotonic() + release_seconds
        while True:
            try:
                shutil.rmtree(directory)
                break
            except PermissionError:
                if time.monotonic() > give_up:
                    raise
                time.sleep(0.05)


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
