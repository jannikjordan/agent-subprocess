"""Run the shared conformance cases in protocol/conformance against this package.

Each case file becomes one test. Process cases drive the public API with the
Rust fake CLI from core/crates/fake-cli, which is built with cargo on first
use. Set AGENT_SUBPROCESS_FAKE_CLI to an absolute path to use a prebuilt
binary instead. Without either, the process cases are skipped.
"""

import asyncio
import errno
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import chdir
from pathlib import Path
from unittest.mock import patch

from _process_fixture import lock_byte
from agent_subprocess import Client, Prompt, RunRequest, _discovery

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
_fake_cli: Path | None = None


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


def provider_view(info, fake: Path) -> dict:
    error = info.error
    executable = None
    if info.executable is not None:
        executable = "fake" if Path(info.executable) == fake else str(info.executable)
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
        executables = {}
        for provider in PROVIDERS:
            scenario = case.get("fake", {}).get(provider)
            if scenario is None:
                executables[provider] = self.root / "absent.exe"
                continue
            path = self.root / f"{provider}.scenario.json"
            observe = f"{provider}.observations.jsonl"
            path.write_text(json.dumps({**scenario, "observe": observe}), "utf-8")
            executables[provider] = (str(self.fake), str(path))
        return executables

    def observations(self, provider):
        path = self.root / f"{provider}.observations.jsonl"
        if not path.exists():
            return []
        entries = [json.loads(line) for line in path.read_text("utf-8").splitlines()]
        for entry in entries:
            if "assertion_failed" in entry:
                self.fail(f"fake {provider} {entry['kind']}: {entry['assertion_failed']}")
        return entries

    def assert_observed(self, case, workspace):
        expected = case["expect"].get("observed", {})
        for provider in PROVIDERS:
            entries = self.observations(provider)
            spec = expected.get(provider)
            if spec is None:
                continue
            launches = [entry for entry in entries if "argv" in entry]
            if "invocations" in spec:
                self.assertEqual(
                    [entry["kind"] for entry in launches], spec["invocations"], provider
                )
            for key, value in spec.get("env", {}).items():
                for entry in launches:
                    self.assertEqual(entry["env"].get(key), value, f"{provider} {key}")
            runs = [entry for entry in launches if entry["kind"] == "run"]
            if "run_cwd" in spec:
                self.assertEqual(len(runs), 1, provider)
                self.assertTrue(os.path.samefile(runs[0]["cwd"], workspace))
            if "run_stdin" in spec:
                stdin = [e["stdin"] for e in entries if e["kind"] == "run" and "stdin" in e]
                self.assertEqual(stdin, [spec["run_stdin"]], provider)
            for flag in ("usage_requested", "control_eof"):
                if flag in spec:
                    seen = any(entry.get(flag) for entry in entries)
                    self.assertEqual(seen, spec[flag], f"{provider} {flag}")

    async def assert_released(self, relative):
        path = self.root / relative
        self.assertTrue(path.exists(), f"{relative} was never created")
        for _ in range(80):
            try:
                with path.open("r+b") as stream:
                    lock_byte(stream)
                return
            except OSError as error:
                if error.errno not in (errno.EACCES, errno.EAGAIN):
                    raise
                await asyncio.sleep(0.025)
        self.fail(f"A provider process still holds {relative}.")

    def prompt(self, spec):
        if "file" in spec:
            path = self.root / "task.md"
            path.write_bytes(spec["file"].encode("utf-8"))
            return Prompt.from_file(path)
        return Prompt.text(spec["text"])

    async def drive(self, client, request, control):
        cancel_after = control.get("cancel_after_events")
        leave_after = control.get("leave_after_events")
        events = []
        async with client.start(request) as session:
            if control.get("consume") == "after_result":
                await session.wait()
            stream = session.events()
            async for event in stream:
                events.append(event)
                if len(events) == cancel_after:
                    await session.cancel()
                if len(events) == leave_after:
                    break
        if leave_after is not None:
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
        with patch.dict(os.environ, setup.get("host_env", {})):
            events, result = await self.drive(client, request, case.get("control", {}))
        self.assert_observed(case, workspace)
        self.assert_events(expect.get("events", {}), events)
        self.assert_result(expect["result"], result)
        self.assert_redacted(
            [[event_view(event) for event in events], result_view(result)],
            expect.get("redacted", ()),
        )
        for lock in expect.get("released_locks", ()):
            await self.assert_released(lock)

    async def check_inventory(self, case):
        request = case["request"]
        expect = case["expect"]
        providers = await Client(executables=self.executables(case)).list_providers(
            include_usage=request.get("include_usage", False),
            deadline_seconds=request.get("deadline_seconds", DEFAULT_INVENTORY_DEADLINE),
        )
        self.assert_observed(case, None)
        views = [provider_view(info, self.fake) for info in providers]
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
