"""Run the shared conformance cases in protocol/conformance against this package.

Each case file becomes one test. Process cases drive the public API with the
Rust fake CLI from core/crates/fake-cli, which is built with cargo on first
use. Set AGENT_SUBPROCESS_FAKE_CLI to an absolute path to use a prebuilt
binary instead. Without either, the process cases are skipped.
"""

import errno
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import chdir, contextmanager
from pathlib import Path
from unittest.mock import patch

from _process_fixture import lock_byte
from agent_subprocess import Client, Prompt, RunRequest, _client, _discovery

REPOSITORY = Path(__file__).resolve().parents[1]
CASES = REPOSITORY / "protocol" / "conformance" / "cases"
FAKE_CLI_VARIABLE = "AGENT_SUBPROCESS_FAKE_CLI"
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
_fake_cli: Path | None = None


def write_scenario(path: Path, scenario: dict, observe: str) -> None:
    """Write a fake CLI scenario whose observations land at `observe`, relative to it."""
    path.write_text(json.dumps({**scenario, "observe": observe}), "utf-8")


def load_cases() -> list[tuple[str, dict]]:
    """Return (test name, case) pairs in a stable order."""
    cases = []
    for path in sorted(CASES.rglob("*.json")):
        relative = path.relative_to(CASES).with_suffix("")
        cases.append(("test_" + "_".join(relative.parts), json.loads(path.read_text("utf-8"))))
    return cases


def fake_cli() -> Path:
    """Locate or build the fake CLI once per test process."""
    global _fake_cli
    if _fake_cli is not None:
        return _fake_cli
    if configured := os.environ.get(FAKE_CLI_VARIABLE):
        path = Path(configured)
        if not path.is_absolute() or not path.is_file():
            raise RuntimeError(f"{FAKE_CLI_VARIABLE} must name an existing absolute file.")
        _fake_cli = path.resolve()
        return _fake_cli
    cargo = shutil.which("cargo")
    if cargo is None:
        raise unittest.SkipTest(
            f"cargo is not on PATH. Install Rust or set {FAKE_CLI_VARIABLE} "
            "to a built fake-cli binary to run the conformance cases."
        )
    build = subprocess.run(
        [cargo, "build", "--quiet", "--package", "fake-cli", "--message-format", "json"],
        cwd=REPOSITORY / "core",
        capture_output=True,
        text=True,
        check=False,
    )
    if build.returncode != 0:
        raise RuntimeError(f"Building fake-cli failed:\n{build.stderr}")
    for line in build.stdout.splitlines():
        message = json.loads(line)
        if (
            message.get("reason") == "compiler-artifact"
            and message["target"]["name"] == "fake-cli"
            and message.get("executable")
        ):
            _fake_cli = Path(message["executable"]).resolve()
            return _fake_cli
    raise RuntimeError("cargo did not report the fake-cli executable.")


def excluded_tags(case: dict) -> list[str]:
    return [tag for tag in case.get("tags", ()) if not HOST_TAGS[tag]]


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


class ProcessConformanceTest(_CaseMixin, unittest.IsolatedAsyncioTestCase):
    """Run and inventory cases through the public API with the fake CLI."""

    @classmethod
    def setUpClass(cls):
        cls.fake = fake_cli()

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
            path = self.root / f"{provider}.scenario.json"
            write_scenario(path, scenario, f"{provider}.observations.jsonl")
            executables[provider] = (str(self.fake), str(path))
        return executables

    @contextmanager
    def confined_discovery(self, setup):
        """Confine executable discovery to the case directory and fail on any escape.

        Environment roots point into the case, the fixed system and application
        directories are replaced, and a guard drops (and later reports) every
        candidate outside the case, so a host CLI is never launched.
        """
        outside = []
        search = _client.executable_candidates

        def guarded(provider, env):
            for candidate in search(provider, env):
                if candidate.is_relative_to(self.root):
                    yield candidate
                else:
                    outside.append(candidate)

        elsewhere = str(self.root / "elsewhere")
        environment = {
            **setup.get("host_env", {}),
            **dict.fromkeys(DISCOVERY_ROOTS, elsewhere),
            "PATH": self.path_directories(setup) or elsewhere,
        }
        with (
            patch.dict(os.environ, environment),
            patch.object(_discovery, "_SYSTEM_BIN_DIRS", {}),
            patch.object(_discovery, "_MAC_APPLICATIONS", self.root / "Applications"),
            patch.object(_client, "executable_candidates", guarded),
        ):
            yield
        self.assertEqual(outside, [], "discovery considered a candidate outside the case")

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
            if "unusable" in entry:
                binary.write_bytes(b"not an executable\n")
                binary.chmod(0o700)
            elif "launch_error" in entry:
                interpreter = directory / "interpreter"
                if entry["launch_error"] == "permission_denied":
                    interpreter.write_bytes(b"not executable\n")
                binary.write_bytes(f"#!{interpreter}\n".encode())
                binary.chmod(0o700)
            else:
                shutil.copy2(self.fake, binary)
                sidecar = binary.with_name(binary.name + ".scenario.json")
                write_scenario(sidecar, entry["scenario"], "observations.jsonl")
            directories.append(str(directory))
        return os.pathsep.join(directories)

    def observations(self, relative):
        path = self.root / relative
        if not path.exists():
            return []
        entries = [json.loads(line) for line in path.read_text("utf-8").splitlines()]
        for entry in entries:
            if "assertion_failed" in entry:
                self.fail(f"fake {relative} {entry['kind']}: {entry['assertion_failed']}")
        return entries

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
        self.assertEqual([e.sequence for e in events], list(range(1, len(events) + 1)))
        self.assertTrue(all(event.run_id == session.run_id for event in events))
        self.assertTrue(all(event.provider == request.provider for event in events))
        self.assertEqual([event.kind for event in events].count("finished"), 1)
        self.assertEqual(events[-1].kind, "finished")
        self.assertIs(events[-1].result, result)
        self.assertEqual((result.run_id, result.provider), (session.run_id, request.provider))
        return events, result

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
        views = [provider_view(info, self.fake, self.root) for info in providers]
        self.assertEqual([view["provider"] for view in views], list(PROVIDERS))
        for view, expected in zip(views, expect["providers"]):
            for key, value in expected.items():
                if key == "error":
                    self.assert_error(view["error"], value, view["provider"])
                else:
                    self.assertEqual(view[key], value, f"{view['provider']} {key}")
        self.assert_redacted(views, expect.get("redacted", ()))


class DiscoveryConformanceTest(_CaseMixin, unittest.TestCase):
    """Discovery cases simulate a host layout and check the search order."""

    def check_discovery(self, case):
        request = case["request"]
        root = self.root

        def expand(value):
            return value.replace("{root}", str(root))

        for directory in request.get("directories", ()):
            (root / directory).mkdir(parents=True, exist_ok=True)
        for name in request.get("files", ()):
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"fixture")
            path.chmod(0o700)
        for link in request.get("symlinks", ()):
            (root / link["path"]).symlink_to(root / link["target"])
        env = {
            key: os.pathsep.join(map(expand, value)) if isinstance(value, list) else expand(value)
            for key, value in request.get("env", {}).items()
        }
        platform = request["platform"]
        system_dirs = {platform: tuple(map(expand, request.get("system_bin_dirs", ())))}
        with (
            chdir(root),
            patch.object(_discovery.sys, "platform", platform),
            patch.object(_discovery, "_machine", return_value=request.get("machine", "x64")),
            patch.object(_discovery, "_SYSTEM_BIN_DIRS", system_dirs),
            patch.object(_discovery, "_MAC_APPLICATIONS", root / "Applications"),
        ):
            candidates = list(_discovery.executable_candidates(request["provider"], env))
        self.assertEqual(candidates, [root / name for name in case["expect"]["candidates"]])


class CaseFilesTest(unittest.TestCase):
    def test_every_area_has_cases(self):
        areas = {path.parent.name for path in CASES.rglob("*.json")}
        self.assertTrue(
            {"argv", "decode", "discovery", "errors", "inventory", "lifecycle"} <= areas
        )


def _case_test(case):
    skipped = excluded_tags(case)
    if case["operation"] == "discover":

        def test(self):
            self.check_discovery(case)

    else:
        check = "check_run" if case["operation"] == "run" else "check_inventory"

        async def test(self):
            await getattr(self, check)(case)

    test.__doc__ = case["description"]
    if skipped:
        test = unittest.skip(f"not for this host: {', '.join(skipped)}")(test)
    return test


for _name, _case in load_cases():
    _target = DiscoveryConformanceTest if _case["operation"] == "discover" else ProcessConformanceTest
    setattr(_target, _name, _case_test(_case))
del _name, _case, _target  # A module-level class alias would load every test twice.
