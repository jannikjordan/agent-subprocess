"""Run the shared conformance cases in protocol/conformance through the public API.

Each run or inventory case becomes one test that drives `Client` with the
Rust fake CLI from core/crates/fake-cli, located or built by _binaries, and
the core the SDK resolves: the debug core in a checkout, the bundled release
core in the release smoke. Discovery cases call the core's discovery code in
process with a simulated host, so only the Rust harness runs them.
"""

import errno
import json
import os
import sys
import tempfile
import unittest
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import patch

import _case_outcomes
from _binaries import EXPECT_CORE, fake_cli, needs_debug_core, real_core
from _process_fixture import lock_byte
from _repository import CASES
from _scenarios import install_fake, install_sidecar, read_observations
from agent_subprocess import Client, Prompt, RunRequest

DEFAULT_RUN_DEADLINE = 10
DEFAULT_INVENTORY_DEADLINE = 15
HOST_TAGS = {
    "posix_only": os.name == "posix",
    "windows_only": os.name == "nt",
    "macos_only": sys.platform == "darwin",
    "linux_only": sys.platform.startswith("linux"),
    "non_macos": sys.platform != "darwin",
}
PROVIDERS = ("codex", "claude")
# Discovery roots besides PATH. Process cases point them into their own
# directory so an installed CLI is never a candidate.
DISCOVERY_ROOTS = (
    "HOME",
    "USERPROFILE",
    "LOCALAPPDATA",
    "APPDATA",
    "PROGRAMFILES",
    "PROGRAMW6432",
    "NPM_CONFIG_PREFIX",
    "HOMEBREW_PREFIX",
    "CODEX_INSTALL_DIR",
)
# The debug core's hooks (core/crates/core/src/hooks.rs) that replace the
# fixed system and application directories and drop any candidate outside
# the case. A release core ignores them, so it runs only the cases that
# leave nothing to discovery.
SYSTEM_BIN_DIRS_HOOK = "AGENT_SUBPROCESS_CORE_TEST_SYSTEM_BIN_DIRS"
APPLICATIONS_HOOK = "AGENT_SUBPROCESS_CORE_TEST_APPLICATIONS"
CONFINE_HOOK = "AGENT_SUBPROCESS_CORE_TEST_CONFINE"
# Left by a PATH entry that something ran through a shell.
SHELL_RAN = "shell-ran"
DISCOVER_REASON = "simulated discovery has no wire message; the Rust harness runs it"
# The case paths whose check passed in this process.
PASSED: set[str] = set()


def load_cases() -> list[tuple[str, str, dict]]:
    """Return (test name, case path, case) triples in a stable order."""
    return _case_outcomes.load(CASES)


def excluded_tags(case: dict) -> list[str]:
    return [tag for tag in case.get("tags", ()) if not HOST_TAGS[tag]]


def needs_hooks(case: dict) -> bool:
    """The release rule of docs/protocol.md: a wire case that leaves a provider to discovery."""
    return case["operation"] != "discover" and "path_executables" in case.get("setup", {})


def runs_here(case: dict) -> bool:
    """Whether this host and core run the case: wire cases only, hooks only on a debug core."""
    return (
        case["operation"] != "discover"
        and not excluded_tags(case)
        and not (EXPECT_CORE and needs_hooks(case))
    )


def event_view(event) -> dict:
    return {
        "sequence": event.sequence,
        "kind": event.kind,
        "text": event.text,
        "activity": event.activity,
    }


def result_view(result) -> dict:
    error = result.error
    return {
        "status": result.status,
        "text": result.text,
        "error": None if error is None else {"code": error.code, "message": error.message},
        "native_session_id": result.native_session_id,
        "actual_model": result.actual_model,
        "usage": result.usage,
    }


def provider_view(info, fake: Path, root: Path) -> dict:
    error = info.error
    executable = None
    if info.executable is not None:
        path = Path(info.executable)
        if path == fake:
            executable = "fake"
        elif path.parent.parent == root and path.parent.name.startswith("path-"):
            executable = path.parent.name
        else:
            executable = str(path)
    return {
        "provider": info.provider,
        "executable": executable,
        "version": info.version,
        "compatible": info.compatible,
        "auth_status": info.auth_status,
        "plan": info.plan,
        "limits": [
            {
                "kind": window.kind,
                "used_percent": window.used_percent,
                "resets_at": window.resets_at.isoformat() if window.resets_at else None,
                "window_minutes": window.window_minutes,
            }
            for window in info.limits
        ],
        "usage_status": info.usage_status,
        "error": None if error is None else {"code": error.code, "message": error.message},
    }


class _CaseMixin:
    """Shared temporary directory and assertions for one case."""

    def setUp(self):
        # mkdtemp creates a fresh directory that only this user can open, so
        # scenarios and observations are never shared or predictable.
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    def assert_error(self, actual, expected, context):
        if expected is None:
            self.assertIsNone(actual, context)
            return
        self.assertIsNotNone(actual, context)
        self.assertEqual(actual["code"], expected["code"], context)
        if "message_contains" in expected:
            self.assertIn(expected["message_contains"], actual["message"], context)

    def assert_redacted(self, public, redacted):
        text = json.dumps(public, ensure_ascii=False)
        for secret in redacted:
            self.assertNotIn(secret, text)

    def assert_stream(self, session, request, events, result):
        """Public sequences run from 1, carry the run's identity and end in one `finished`."""
        self.assertEqual([e.sequence for e in events], list(range(1, len(events) + 1)))
        self.assertTrue(all(event.run_id == session.run_id for event in events))
        self.assertTrue(all(event.provider == request.provider for event in events))
        self.assertEqual([event.kind for event in events].count("finished"), 1)
        self.assertEqual(events[-1].kind, "finished")
        self.assertIs(events[-1].result, result)
        self.assertEqual((result.run_id, result.provider), (session.run_id, request.provider))

    def assert_events(self, expected, events):
        views = [event_view(event) for event in events]
        kinds = [view["kind"] for view in views]
        if "kinds" in expected:
            self.assertEqual(kinds, expected["kinds"])
        for matches, selected in (
            (expected.get("head", []), views[: len(expected.get("head", []))]),
            (expected.get("tail", []), views[len(views) - len(expected.get("tail", [])) :]),
        ):
            self.assertEqual(len(selected), len(matches))
            for match, view in zip(matches, selected):
                self.assertEqual({key: view[key] for key in match}, match, kinds)
        if "texts" in expected:
            texts = [view["text"] for view in views if view["text"] is not None]
            self.assertEqual(texts, expected["texts"])
        for kind in expected.get("contains_kinds", ()):
            self.assertIn(kind, kinds)
        self.assertGreaterEqual(len(views), expected.get("min_count", 1))
        self.assertLessEqual(len(views), expected.get("max_count", len(views)))

    def assert_result(self, expected, result):
        view = result_view(result)
        context = view["error"]
        self.assertEqual(view["status"], expected["status"], context)
        if "error" in expected:
            self.assert_error(view["error"], expected["error"], context)
        for key in ("text", "native_session_id", "actual_model", "usage"):
            if key in expected:
                self.assertEqual(view[key], expected[key], key)
        if repeat := expected.get("text_repeat"):
            self.assertEqual(view["text"], repeat["text"] * repeat["count"], "text_repeat")

    def assert_providers(self, expected, providers, fake):
        """The codex then claude entries match the case's, key by key."""
        views = [provider_view(info, fake, self.root) for info in providers]
        self.assertEqual([view["provider"] for view in views], list(PROVIDERS))
        for view, entry in zip(views, expected):
            for key, value in entry.items():
                if key == "error":
                    self.assert_error(view["error"], value, view["provider"])
                else:
                    self.assertEqual(view[key], value, f"{view['provider']} {key}")
        return views


class ProcessConformanceTest(_CaseMixin, unittest.IsolatedAsyncioTestCase):
    """Run and inventory cases through the public API with the fake CLI."""

    @classmethod
    def setUpClass(cls):
        cls.fake = fake_cli()
        real_core()

    def executables(self, case):
        """Overrides for every provider not left to discovery."""
        discovered = case.get("setup", {}).get("path_executables", {}).get("provider")
        executables = {}
        for provider in PROVIDERS:
            if provider == discovered:
                continue
            scenario = case.get("fake", {}).get(provider)
            if scenario is None:
                executables[provider] = self.root / "absent.exe"
                continue
            executables[provider] = install_fake(self.root, provider, scenario)
        return executables

    @contextmanager
    def confined_discovery(self, setup):
        """Confine the core's executable discovery to the case directory.

        The core inherits this environment: discovery roots and PATH point
        into the case, and the debug core's hooks replace the fixed system
        and application directories and drop any candidate outside the case,
        so a host CLI is never launched. The core reports a dropped
        candidate on stderr, which the SDK discards; the Rust harness runs
        the same cases and asserts that report is absent.
        """
        elsewhere = str(self.root / "elsewhere")
        environment = {
            **setup.get("host_env", {}),
            **dict.fromkeys(DISCOVERY_ROOTS, elsewhere),
            "PATH": self.path_directories(setup) or elsewhere,
            SYSTEM_BIN_DIRS_HOOK: "",
            APPLICATIONS_HOOK: str(self.root / "Applications"),
            CONFINE_HOOK: str(self.root),
        }
        with patch.dict(os.environ, environment):
            yield

    def path_directories(self, setup):
        """Lay out the PATH directories of `path_executables` and return them as PATH."""
        spec = setup.get("path_executables")
        if spec is None:
            return ""
        name = spec["provider"] + (".exe" if os.name == "nt" else "")
        directories = []
        for index, entry in enumerate(spec["entries"]):
            directory = self.root / f"path-{index}"
            directory.mkdir()
            binary = directory / name
            if "batch_shim" in entry:
                # Only a batch file: anything that ran it would leave the marker.
                shim = directory / (spec["provider"] + ".cmd")
                shim.write_text(f'@echo ran > "{self.root / SHELL_RAN}"\r\n', "utf-8")
            elif "unusable" in entry:
                binary.write_bytes(b"not an executable\n")
                binary.chmod(0o700)
            elif "launch_error" in entry:
                interpreter = directory / "interpreter"
                if entry["launch_error"] == "permission_denied":
                    interpreter.write_bytes(b"not executable\n")
                binary.write_bytes(f"#!{interpreter}\n".encode())
                binary.chmod(0o700)
            else:
                install_sidecar(self.fake, binary, entry["scenario"], "observations.jsonl")
            directories.append(str(directory))
        return os.pathsep.join(directories)

    def observations(self, relative):
        return read_observations(self.root / relative)

    def assert_observed(self, case, workspace):
        expect = case["expect"]
        sources = [
            (
                f"{provider}.observations.jsonl",
                case.get("fake", {}).get(provider, {}),
                expect.get("observed", {}).get(provider),
            )
            for provider in PROVIDERS
        ]
        path_spec = case.get("setup", {}).get("path_executables", {"entries": []})
        expected_path = expect.get("observed_path", [])
        for index, entry in enumerate(path_spec["entries"]):
            spec = expected_path[index] if index < len(expected_path) else None
            sources.append(
                (f"path-{index}/observations.jsonl", entry.get("scenario", {}), spec)
            )
        for relative, scenario, spec in sources:
            entries = self.observations(relative)
            if spec is not None:
                self.assert_source(relative, entries, scenario, spec, workspace)

    def assert_source(self, name, entries, scenario, spec, workspace):
        launches = [entry for entry in entries if "argv" in entry]
        if "invocations" in spec:
            self.assertEqual([entry["kind"] for entry in launches], spec["invocations"], name)
        for key, value in spec.get("env", {}).items():
            self.assertIn(key, scenario.get("record_env", ()), f"declare {key} in record_env")
            for entry in launches:
                self.assertEqual(entry["env"].get(key), value, f"{name} {key}")
        runs = [entry for entry in launches if entry["kind"] == "run"]
        if "run_cwd" in spec:
            self.assertEqual(len(runs), 1, name)
            self.assertTrue(os.path.samefile(runs[0]["cwd"], workspace))
        if "run_stdin" in spec:
            stdin = [e["stdin"] for e in entries if e["kind"] == "run" and "stdin" in e]
            self.assertEqual(stdin, [spec["run_stdin"]], name)
        for flag in ("usage_requested", "control_eof"):
            if flag in spec:
                seen = any(entry.get(flag) for entry in entries)
                self.assertEqual(seen, spec[flag], f"{name} {flag}")

    def assert_released(self, locks):
        """Check, without a grace period, that no process holds the case's locks."""
        for relative in locks:
            path = self.root / relative
            self.assertTrue(path.exists(), f"{relative} was never created")
            try:
                with path.open("r+b") as stream:
                    lock_byte(stream)
            except OSError as error:
                if error.errno not in (errno.EACCES, errno.EAGAIN):
                    raise
                self.fail(f"A provider process still held {relative} at the terminal result.")

    def prompt(self, spec):
        if "file" in spec:
            path = self.root / "task.md"
            path.write_bytes(spec["file"].encode("utf-8"))
            return Prompt.from_file(path)
        return Prompt.text(spec["text"])

    async def drive(self, client, request, control, on_terminal):
        """Consume the run as `control` says; call `on_terminal` once, when the result arrives."""
        cancel_after = control.get("cancel_after_events")
        leave_after = control.get("leave_after_events")
        events = []
        received = False

        def terminal():
            nonlocal received
            if not received:
                received = True
                on_terminal()

        async with client.start(request) as session:
            if control.get("consume") == "after_result":
                await session.wait()
                terminal()
            stream = session.events()
            async for event in stream:
                events.append(event)
                if event.kind == "finished":
                    terminal()
                if len(events) == cancel_after:
                    await session.cancel()
                if len(events) == leave_after:
                    break
        if leave_after is not None:
            # Leaving the scope settles the run, so the result counts as received here.
            terminal()
            events.extend([event async for event in stream])
        result = await session.wait()
        self.assert_stream(session, request, events, result)
        return events, result

    async def check_run(self, case):
        setup = case.get("setup", {})
        expect = case["expect"]
        workspace = self.root / "workspace.with spaces"
        if setup.get("workspace", "present") == "present":
            workspace.mkdir()
        if setup.get("codex_config_in_parent"):
            (self.root / ".codex").mkdir()
        spec = case["request"]
        request = RunRequest(
            spec["provider"],
            workspace,
            self.prompt(spec["prompt"]),
            model=spec.get("model"),
            effort=spec.get("effort"),
            permissions=spec.get("permissions", "prompt_only"),
            deadline_seconds=spec.get("deadline_seconds", DEFAULT_RUN_DEADLINE),
        )
        client = Client(executables=self.executables(case))
        locks = expect.get("released_locks", ())
        with self.confined_discovery(setup):
            events, result = await self.drive(
                client, request, case.get("control", {}), lambda: self.assert_released(locks)
            )
        self.assert_observed(case, workspace)
        self.assertFalse((self.root / SHELL_RAN).exists(), "a batch shim or script ran through a shell")
        self.assert_events(expect.get("events", {}), events)
        self.assert_result(expect["result"], result)
        self.assert_redacted(
            [[event_view(event) for event in events], result_view(result)],
            expect.get("redacted", ()),
        )

    async def check_inventory(self, case):
        request = case["request"]
        expect = case["expect"]
        with self.confined_discovery(case.get("setup", {})):
            providers = await Client(executables=self.executables(case)).list_providers(
                include_usage=request.get("include_usage", False),
                deadline_seconds=request.get("deadline_seconds", DEFAULT_INVENTORY_DEADLINE),
            )
        self.assert_observed(case, None)
        views = self.assert_providers(expect["providers"], providers, self.fake)
        self.assert_redacted(views, expect.get("redacted", ()))


class CaseFilesTest(unittest.TestCase):
    def test_every_area_has_cases(self):
        areas = {path.split("/")[0] for _, path, _ in load_cases()}
        self.assertTrue(
            {"argv", "decode", "discovery", "errors", "inventory", "lifecycle"} <= areas
        )


def tearDownModule():
    """Every case this host and core can run passed; the smoke also gets the rest.

    The wire cases for this host that did not pass are exactly the release
    skip set in the smoke, which compares them with the Rust harness's record.
    """
    cases = load_cases()
    wire = {path for _, path, case in cases if case["operation"] != "discover" and not excluded_tags(case)}
    _case_outcomes.write_unpassed(wire - PASSED)
    expected = {path for _, path, case in cases if runs_here(case)}
    _case_outcomes.check("process conformance", expected, PASSED)


def _case_test(name: str, path: str, case: dict):
    check = "check_run" if case["operation"] == "run" else "check_inventory"

    async def test(self):
        await getattr(self, check)(case)
        PASSED.add(path)

    test.__doc__ = case["description"]
    # The release smoke records deselected tests by this name.
    test.__name__, test.__qualname__ = name, f"ProcessConformanceTest.{name}"
    if case["operation"] == "discover":
        return unittest.skip(DISCOVER_REASON)(test)
    if skipped := excluded_tags(case):
        return unittest.skip(f"not for this host: {', '.join(skipped)}")(test)
    return needs_debug_core(test) if needs_hooks(case) else test


for _name, _path, _case in load_cases():
    setattr(ProcessConformanceTest, _name, _case_test(_name, _path, _case))
del _name, _path, _case  # A module-level class alias would load every test twice.
