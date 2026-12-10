"""A hard-killed host leaves no core and no provider tree behind.

The host is the Ctrl-C test's application (`_sigint_host.py`): it runs one
session and waits. Its fake Codex holds a lock, starts a grandchild that
holds another, and signals readiness. The test then kills the host without
any chance to clean up (`SIGKILL`, or `TerminateProcess` on Windows). The
core sees stdin end, so it must stop the provider tree and exit: both locks
and the core are gone within 10 s.

The host publishes the core's PID as soon as it launches it. The test holds
a handle to each process from the moment its PID is known (a pidfd on Linux,
a kqueue exit watch on macOS, a process handle on Windows), so a reused PID
can neither pass as alive nor be signalled, and a failed wait is an error,
never evidence of exit. Cleanup ends the host it owns first; the core
answers by stopping the provider tree, and only what is still running then
is killed through its handle. Every handle is ended and closed even when
one of them fails, and the failures are reported together afterwards.
"""

import json
import os
import subprocess
import sys
import tempfile
import unittest
import unittest.mock
from pathlib import Path

import _process_fixture
from _binaries import needs_debug_core, real_core
from _process_fixture import (
    RELEASE_BOUND,
    ProcessHandle,
    end_all,
    eventually,
    lock_held,
)
from _scenarios import READ_PROMPT, codex_scenario, install_fake, launches
from test_host_signals import HOST, IMPORT_ROOT, READY_TIMEOUT

LOCKS = ("leader.lock", "grandchild.lock")
PID_FILES = ("leader.pid", "grandchild.pid")
# Holds the core's provider invocation before exec (a debug core hook, POSIX).
GATE_DELAY = "AGENT_SUBPROCESS_CORE_TEST_GATE_DELAY"
# Where the host publishes the core's PID at launch (see `_sigint_host.py`).
CORE_PID_FILE = "CORE_PID_FILE"


class HostDeathTest(unittest.TestCase):
    def setUp(self):
        real_core()  # the host resolves it through the exported override
        temporary = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        (self.root / "workspace").mkdir()
        self.handles: dict[str, ProcessHandle] = {}
        self.outcome: tuple[bool, ExceptionGroup | None] | None = None

    def start_host(self, *steps: dict, environment: dict[str, str] | None = None) -> subprocess.Popen:
        """Run the host with a fake Codex whose tree holds both locks, then `steps`."""
        scenario = codex_scenario(
            READ_PROMPT,
            {"write_pid": "leader.pid"},
            {"hold_lock": "leader.lock"},
            {
                "spawn": {
                    "steps": [
                        {"write_pid": "grandchild.pid"},
                        {"hold_lock": "grandchild.lock"},
                        {"touch": "grandchild.started"},
                        {"sleep_ms": 60_000},
                    ]
                }
            },
            {"wait_for_file": "grandchild.started"},
            *steps,
        )
        launcher = install_fake(self.root, "codex", scenario)
        environment = {**os.environ, **(environment or {}), "PYTHONPATH": str(IMPORT_ROOT)}
        environment[CORE_PID_FILE] = str(self.root / "core.pid")
        host = subprocess.Popen(
            [sys.executable, str(HOST), *launcher, str(self.root / "workspace")],
            env=environment,
            stdout=subprocess.DEVNULL,
        )
        self.addCleanup(self.release, host)
        return host

    def release(self, host: subprocess.Popen) -> bool:
        """`end_all` once; the test body and the cleanup both call it and get its outcome."""
        if self.outcome is None:
            try:
                self.outcome = end_all(host, self.handles), None
            except ExceptionGroup as failed:
                self.outcome = False, failed
        ended, failed = self.outcome
        if failed is not None:
            raise failed
        return ended

    def hold(self, name: str, pid: int) -> None:
        """Open a handle at once; `release` ends and closes it."""
        self.handles[name] = ProcessHandle(pid)

    def known_pids(self) -> dict[str, int]:
        """The PIDs the fixture has published so far: the core and the provider tree."""
        pids = {}
        for name in ("core.pid", *PID_FILES):
            try:
                pids[name.removesuffix(".pid")] = int((self.root / name).read_text())
            # Not written yet, half written, or (Windows) being replaced by the
            # host's atomic rename, which denies the read for that moment.
            except (FileNotFoundError, PermissionError, ValueError):
                pass
        return pids

    def hold_until_ready(self, host: subprocess.Popen, bound: float = READY_TIMEOUT) -> bool:
        """Wait for readiness, holding each process the moment its PID appears."""

        def ready() -> bool:
            for name, pid in self.known_pids().items():
                if name not in self.handles:
                    self.hold(name, pid)
            return (self.root / "ready").exists() or host.poll() is not None

        return eventually(ready, bound) and ready()

    def test_a_killed_host_releases_the_core_and_the_provider_tree(self):
        host = self.start_host({"touch": "ready"}, {"sleep_ms": 60_000})
        ready = self.hold_until_ready(host)
        self.assertTrue(ready and host.poll() is None, "the provider tree never got ready")
        self.assertEqual(sorted(self.handles), ["core", "grandchild", "leader"])
        runs = [entry for entry in launches(self.root) if entry["kind"] == "run"]
        self.assertEqual(runs[0]["ppid"], self.handles["core"].pid, "the published core is not the provider's parent")
        self.assertNotEqual(self.handles["core"].pid, host.pid, "the host itself started the provider")
        self.assertFalse(any(handle.exited() for handle in self.handles.values()), "a process ended early")
        self.assertTrue(all(lock_held(self.root / lock) for lock in LOCKS), "a lock was not held")
        host.kill()
        host.wait()
        released = eventually(
            lambda: self.handles["core"].exited()
            and not any(lock_held(self.root / lock) for lock in LOCKS),
            RELEASE_BOUND,
        )
        self.assertTrue(released, "the core or a provider lock outlived the host by 10 s")
        self.assertTrue(all(handle.exited() for handle in self.handles.values()), "a provider outlived the host")

    @needs_debug_core
    def test_a_killed_session_host_denies_the_open_approval(self):
        launcher = install_fake(self.root, "codex", codex_scenario(
            {"write_pid": "leader.pid"}, {"hold_lock": "leader.lock"},
            {"touch": "provider-ready"}, {"sleep_ms": 60_000},
        ))
        script = {
            "contain_fake_process": {},
            "start": [{"wait_for_file": {"path": "provider-ready"}}, {"report": {}}],
            "turns": [[
                {"approval": {"kind": "tool", "preview_complete": True,
                              "decisions": ["allow", "deny"],
                              "action": {"tool": "Write", "input": {}, "paths": []}}, "as": "write"},
                {"await_reply": "write"}, {"await_interrupt": {}},
            ]],
        }
        adapter = self.root / "adapter.json"
        adapter.write_text(json.dumps({"adapter": script, "case_dir": str(self.root)}), encoding="utf-8")
        request = {"type": "open_session", "session_ref": "s1", "provider": "codex",
                   "cwd": str(self.root / "workspace"), "executable": launcher, "permissions": "user_cli",
                   "workspace_trusted": True, "approval_mode": "ask"}
        host = subprocess.Popen([sys.executable, "-c", r"""
import json, subprocess, sys
from pathlib import Path
core = subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
Path("core.pid").write_text(str(core.pid))
assert json.loads(core.stdout.readline())["type"] == "hello"
core.stdin.write(sys.argv[2] + "\n")
core.stdin.write(json.dumps({"type":"send","command_id":"work","text":"Synthetic task."}) + "\n")
core.stdin.flush()
for line in core.stdout:
    if json.loads(line).get("kind") == "approval_request":
        Path("ready").touch()
        core.wait()
        break
""", str(real_core()), json.dumps(request)], cwd=self.root, env={
            **os.environ, "AGENT_SUBPROCESS_CORE_TEST_ADAPTER": str(adapter),
        })
        self.addCleanup(self.release, host)
        self.assertTrue(self.hold_until_ready(host) and host.poll() is None)
        self.assertEqual(sorted(self.handles), ["core", "leader"])
        self.assertTrue(lock_held(self.root / "leader.lock"))
        host.kill()
        host.wait(timeout=RELEASE_BOUND)
        self.assertTrue(eventually(lambda: all(handle.exited() for handle in self.handles.values()), RELEASE_BOUND))
        self.assertFalse(lock_held(self.root / "leader.lock"))
        observed = json.loads((self.root / "adapter-observed.json").read_text(encoding="utf-8"))
        self.assertEqual(observed["replies"], [{"approval": "write", "decision": "deny", "fields": {}}])

    def test_a_fixture_that_fails_before_readiness_still_holds_and_ends_the_core(self):
        # The provider tree never signals readiness; the core was published at
        # launch, so the test holds it anyway and its cleanup ends everything.
        host = self.start_host({"sleep_ms": 60_000})
        self.assertFalse(self.hold_until_ready(host, bound=3), "the fixture got ready")
        self.assertIn("core", self.handles, "the core was not published at launch")
        self.assertTrue(self.release(host), "a process outlived the host's death")
        self.assertFalse(any(lock_held(self.root / lock) for lock in LOCKS), "a provider lock outlived the cleanup")

    @needs_debug_core
    @unittest.skipIf(os.name == "nt", "the exec gate that holds the provider is POSIX only")
    def test_a_core_whose_provider_never_launched_is_held_and_ended(self):
        # The core holds its provider before exec, so nothing but the PID the
        # host published at launch can lead the test to the core.
        host = self.start_host({"touch": "ready"}, environment={GATE_DELAY: "run:60000"})
        self.assertTrue(eventually(lambda: "core" in self.known_pids(), READY_TIMEOUT), "the core was never published")
        self.assertFalse(self.hold_until_ready(host, bound=2), "the provider ran")
        self.assertEqual(sorted(self.handles), ["core"])
        runs = [entry for entry in launches(self.root) if entry["kind"] == "run"]
        self.assertEqual(runs, [], "the provider was launched")
        self.assertTrue(self.release(host), "the core outlived the host's death")


class _FakeHandle:
    """A held process that exits once killed, unless it refuses; it logs each step."""

    def __init__(self, log: list[str], name: str, refuse: bool = False):
        self.log, self.name, self.refuse, self.pid = log, name, refuse, 0
        self.killed = False

    def exited(self) -> bool:
        return self.killed

    def kill(self) -> None:
        self.log.append(f"kill {self.name}")
        if self.refuse:
            raise PermissionError(f"{self.name} refused termination")
        self.killed = True

    def close(self) -> None:
        self.log.append(f"close {self.name}")


class _FakeHost:
    def __init__(self, refuse: bool = False):
        self.refuse = refuse

    def kill(self) -> None:
        if self.refuse:
            raise PermissionError("the host refused termination")

    def wait(self, timeout: float) -> int:
        return -9


class EndAllTest(unittest.TestCase):
    """Cleanup processes every handle, then reports every failure, every time."""

    def end_all(self, host: _FakeHost, handles: dict) -> list[str]:
        """The failures `end_all` raised together, as text."""
        with unittest.mock.patch.object(_process_fixture, "RELEASE_BOUND", 0.1):
            with self.assertRaises(ExceptionGroup) as failed:
                end_all(host, handles)
        return [str(error) for error in failed.exception.exceptions]

    def test_a_handle_refusing_termination_leaves_the_others_ended_and_closed(self):
        log: list[str] = []
        handles = {"core": _FakeHandle(log, "core", refuse=True), "leader": _FakeHandle(log, "leader")}
        failures = self.end_all(_FakeHost(), handles)
        self.assertEqual(log, ["kill core", "close core", "kill leader", "close leader"])
        self.assertEqual(failures, ["core refused termination", "core (PID 0) still runs after its kill"])

    def test_a_host_refusing_termination_still_ends_every_handle(self):
        log: list[str] = []
        handles = {"core": _FakeHandle(log, "core"), "leader": _FakeHandle(log, "leader")}
        self.assertEqual(self.end_all(_FakeHost(refuse=True), handles), ["the host refused termination"])
        self.assertEqual(log, ["kill core", "close core", "kill leader", "close leader"])

    def test_a_second_release_repeats_the_first_failure(self):
        case = HostDeathTest()
        case.outcome, case.handles = None, {"core": _FakeHandle([], "core", refuse=True)}
        with unittest.mock.patch.object(_process_fixture, "RELEASE_BOUND", 0.1):
            for _ in range(2):
                with self.assertRaises(ExceptionGroup):
                    case.release(_FakeHost())


if __name__ == "__main__":
    unittest.main()
