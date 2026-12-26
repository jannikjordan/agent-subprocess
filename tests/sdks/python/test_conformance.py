"""Run the shared conformance cases in tests/conformance through the public API.

Each run, session or inventory case becomes one test that drives `Client` with the
Rust fake CLI from src/core/crates/fake-cli, located or built by _binaries, and
the core the SDK resolves: the debug core in a checkout, the bundled release
core in the release smoke. Discovery cases call the core's discovery code in
process with a simulated host, so only the Rust harness runs them.

Before a case that leaves a provider to discovery, the runner proves once
that the core confines discovery to the case: the core is this job's debug
core by the build identity manifest, and its debug-only discovery probe
keeps a candidate inside the case and drops one outside it. Otherwise such
cases fail before launch (docs/protocol/runners.md).
"""

import errno
from dataclasses import asdict
import functools
import json
import os
import subprocess
import sys
import tempfile
import types
import unittest
from contextlib import contextmanager
from decimal import Decimal
from pathlib import Path
from unittest.mock import patch

import _binaries
import _case_outcomes
from _binaries import EXPECT_CORE, fake_cli, fake_core, identity_problem, needs_debug_core, real_core
from _case_outcomes import FEATURE_SKIPPED, HOST_EXCLUDED, RELEASE_SKIPPED, missing_features
from _exact_run_fixture import MUTATED, PAYLOAD, assert_exact_request, exact_run_case
from _run_fixture_rules import HOOK_PREFIX, fixture_preflight
from _process_fixture import lock_byte
from _repository import CASES, CORE_FEATURES, PACKAGE_SCRIPT, REPOSITORY, RUNNER, SUPPORTED_FEATURES_FILE
from _scenarios import ScopedCoreTestMixin, install_fake, install_sidecar, read_observations, with_run_id, workspace_directory
from _session_cases import ADAPTER_HOOK, SessionScript, adapter_handoff
from agent_subprocess import (
    Client, CommandResult, Prompt, ReportSpec, ReportType, RunEvent, RunRequest, RunResult, RunSettingError,
    SessionError, SessionFailure,
)
from agent_subprocess import _core, _client, _wire, _run_rules
from agent_subprocess._core import CORE_PATH_VARIABLE, resolve_core

# The release smoke and this runner must classify the same wire-only cases.
sys.path.insert(0, str(PACKAGE_SCRIPT.parent))
from package import check_features, evidence_allows, is_rust_only_case  # noqa: E402

DEFAULT_RUN_DEADLINE = RUNNER["run_deadline_seconds"]
DEFAULT_INVENTORY_DEADLINE = RUNNER["inventory_deadline_seconds"]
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
DISCOVERY_ROOTS = tuple(RUNNER["discovery_roots"])
# The debug core's hooks (src/core/crates/core/src/base/hooks.rs) that replace the
# fixed system and application directories and drop any candidate outside
# the case. A release core ignores them, so it runs only the cases that
# leave nothing to discovery.
SYSTEM_BIN_DIRS_HOOK = HOOK_PREFIX + "SYSTEM_BIN_DIRS"
APPLICATIONS_HOOK = HOOK_PREFIX + "APPLICATIONS"
CONFINE_HOOK = HOOK_PREFIX + "CONFINE"
# What a case's `host_env` may not set: the runner forces these.
RESERVED = (*DISCOVERY_ROOTS, "PATH", CORE_PATH_VARIABLE, SYSTEM_BIN_DIRS_HOOK, APPLICATIONS_HOOK, CONFINE_HOOK)
# Left by a PATH entry that something ran through a shell.
SHELL_RAN = "shell-ran"
# Operations only the Rust harness runs: no public API can produce them.
RUST_ONLY = frozenset(RUNNER["rust_only_operations"])
# Request fields that opt into a feature, passed to RunRequest as given.
OPT_IN_FIELDS = ("output_schema", "session", "resume_session_id", "reports", "answer_deltas", "native_tools", "artifact_dir", "max_turns")
OUTCOMES = _case_outcomes.Outcomes("process conformance")
SESSION_SEAMS = {"x_test_interactive", "x_test_interactive_control"}
# The Rust driver sends the malformed identifier to the core. The public
# SDK validates it before writing, so this one wire expectation differs.
SDK_COMMANDS = {
    "session/mode_identifier_validation": {"malformed": {"outcome": "local_error", "code": "invalid_request"}},
}


def load_cases() -> list[tuple[str, str, dict]]:
    """Return (test name, case path, case) triples in a stable order."""
    return _case_outcomes.load(CASES)


def excluded_tags(case: dict) -> list[str]:
    excluded = [tag for tag in case.get("tags", ()) if not HOST_TAGS[tag]]
    if not evidence_allows(case, os_name=_run_rules.host_os()):
        excluded.append("run_evidence")
    return excluded


def opt_in_fields(spec: dict, workspace: Path | None = None) -> dict:
    """The case request's opt-in fields, as RunRequest keywords."""
    fields = {field: spec[field] for field in OPT_IN_FIELDS if field in spec}
    if "reports" in fields:
        fields["reports"] = report_spec(fields["reports"])
    if fields.get("artifact_dir") == "{cwd}":
        fields["artifact_dir"] = workspace
    for field in ("max_used_percent", "on_unavailable", "system_prompt"):
        if field in spec:
            fields[field] = spec[field]
    if "app_tools" in spec:
        from agent_subprocess import AppToolsConfig, AppToolsServers

        def server_config(server):
            command = workspace if server["command"] == "{cwd}" else server["command"]
            return AppToolsConfig(**{**server, "command": command})

        config = spec["app_tools"]
        if "servers" in config:
            servers = {name: server_config(server) for name, server in config["servers"]}
            fields["app_tools"] = AppToolsServers(servers, native_tools=config.get("native_tools", ()))
        else:
            fields["app_tools"] = server_config(config)
    return {**fields, **exact_schema_fields(spec)}


def report_spec(fixture: dict) -> ReportSpec:
    """Adapt the case schema's `reports.reports` array to the public types."""
    return ReportSpec(tuple(ReportType(item["name"], item["fields"]) for item in fixture["reports"]))


def exact_schema_fields(spec: dict) -> dict:
    """Build the public request from an exact JSON fixture."""
    if "output_schema_json" not in spec:
        return {}
    if "output_schema" in spec:
        raise ValueError("multiple schema fixture forms")
    value = exact_object(spec["output_schema_json"], _wire.MAX_SCHEMA_BYTES)
    return {"output_schema": value}


def exact_object(text: str, byte_limit: int) -> dict:
    """Decode an exact object for a fixture field whose wire value is an object."""
    value = exact_fixture(text, byte_limit)
    if not isinstance(value, dict):
        raise ValueError("exact JSON fixture must be an object")
    return value


def exact_fixture(text: str, byte_limit: int):
    """Decode one complete JSON fixture with the SDK's exact value rules."""
    field = _wire.Field(lambda _: True, inner=_wire.ExactPayload(byte_limit))
    try:
        value, end = _wire._value(text, 0, field)
        if _wire._skip_space(text, end) == len(text):
            return value.value()
    except (_wire._Syntax, ValueError):
        pass
    raise ValueError("invalid exact JSON fixture")


def exact_vectors() -> dict:
    """Literal payloads shared with the Rust runner."""
    path = REPOSITORY / "tests/conformance/exact-json.json"
    return json.loads(path.read_text(encoding="utf-8"))


def needs_hooks(case: dict, windows: bool = os.name == "nt") -> bool:
    """The release rule of docs/protocol/runners.md: a wire case that leaves a
    provider to discovery, sets a core test hook or requires a debug-only
    (test seam) feature."""
    setup = case.get("setup", {})
    sets_hook = any(key.startswith("AGENT_SUBPROCESS_CORE_TEST_") for key in setup.get("host_env", {}))
    needs_seam = bool(set(case.get("requires", ())) & set(CORE_FEATURES["debug_only"]))
    request = case.get("request", {})
    needs_fake_profile = windows and request.get("provider") == "codex" and setup.get("resume_store") is True
    return case["operation"] != "discover" and (
        "path_executables" in setup or sets_hook or needs_seam or needs_fake_profile
    )


def exclusion(case: dict) -> str | None:
    """The case's exclusion reason on this host and core, None when it must pass.

    Discovery cases and other hosts' cases come first. A release core skips
    a case that needs hooks before its features count, as the Rust harness
    does, so that case stays in the release skip set.
    """
    if is_rust_only_case(case, RUST_ONLY) or excluded_tags(case):
        return HOST_EXCLUDED
    if EXPECT_CORE and needs_hooks(case):
        return RELEASE_SKIPPED
    if unsupported_features(case):
        return FEATURE_SKIPPED
    return None


def unsupported_features(case: dict) -> list[str]:
    """Features missing after accounting for the S14 runner's debug seam."""
    missing = missing_features(case)
    if case["operation"] == "session" and "adapter" in case:
        return [feature for feature in missing if feature not in SESSION_SEAMS]
    return missing


def confined_environment(
    host: dict[str, str], setup: dict, root: Path, path: str, windows: bool = os.name == "nt"
) -> dict[str, str]:
    """The core's environment for a case under `root`: discovery confined to it.

    Starts from `host` without its discovery roots, PATH, core test hooks and
    the variables the case's `host_env` sets, then applies `host_env`, points
    every root into the case, sets PATH to `path` or there, and sets the hooks
    that replace the fixed system and application directories and drop any
    candidate outside the case. Names compare case-insensitively on Windows,
    so no second spelling survives next to a forced value. Raises
    `ValueError` when `host_env` names a variable twice or one the runner
    forces, the core selector included: the proven core is the one started.
    """
    fold = str.upper if windows else str
    host_env = setup.get("host_env", {})
    named = {fold(key) for key in host_env}
    if len(named) != len(host_env):
        raise ValueError(f"host_env names a variable twice: {sorted(host_env)}")
    if forced := sorted(key for key in host_env if fold(key) in {fold(key) for key in RESERVED}):
        raise ValueError(f"host_env may not set {forced}: the runner sets them")
    replaced = {fold(key) for key in (*DISCOVERY_ROOTS, "PATH")} | named
    environment = {
        key: value
        for key, value in host.items()
        if fold(key) not in replaced and not fold(key).startswith(HOOK_PREFIX)
    }
    elsewhere = str(root / "elsewhere")
    environment.update({
        **host_env,
        **dict.fromkeys(DISCOVERY_ROOTS, elsewhere),
        "PATH": path or elsewhere,
        SYSTEM_BIN_DIRS_HOOK: "",
        APPLICATIONS_HOOK: str(root / "Applications"),
        CONFINE_HOOK: str(root),
    })  # fmt: skip
    return environment


def inert_candidate(directory: Path) -> Path:
    """A regular executable file named like the Codex CLI that is no program."""
    directory.mkdir(exist_ok=True)
    candidate = directory / ("codex.exe" if os.name == "nt" else "codex")
    candidate.write_bytes(b"not a program\n")
    candidate.chmod(0o755)
    return candidate


def canary_problem(core: Path) -> str | None:
    """Why the core's discovery probe does not confine discovery, or None.

    The probe must keep exactly the candidate on a PATH entry inside the
    confinement root and report the one on an entry outside it as dropped.
    """
    with tempfile.TemporaryDirectory() as inside, tempfile.TemporaryDirectory() as outside:
        root = Path(inside).resolve()
        kept, dropped = inert_candidate(root / "path-in"), inert_candidate(Path(outside).resolve())
        path = os.pathsep.join((str(kept.parent), str(dropped.parent)))
        try:
            probe = subprocess.run(
                [str(core), "--test-discover", "codex"],
                env=confined_environment(dict(os.environ), {}, root, path),
                stdin=subprocess.DEVNULL,
                capture_output=True,
                timeout=30,
                check=False,
            )
            report = json.loads(probe.stdout)
            found = [Path(entry) for entry in report["kept"]], [Path(entry) for entry in report["dropped"]]
        except (OSError, subprocess.TimeoutExpired, ValueError, KeyError, TypeError) as error:
            return f"the discovery probe of {core} gave no report ({type(error).__name__})"
        if probe.returncode != 0 or found != ([kept], [dropped]):
            return f"the discovery probe kept {found[0]} and dropped {found[1]}; expected {[kept]} and {[dropped]}"
    return None


@functools.cache
def discovery_problem(core: Path) -> str | None:
    """Why discovery under `core` is not proven confined, checked once per run, or None."""
    return identity_problem(core) or canary_problem(core)


def json_equal(actual, expected, *, exact: bool = False) -> bool:
    """JSON equality as the Rust harness checks it: 1 and 1.0 are one number,
    but a boolean is never a number."""
    if isinstance(actual, bool) or isinstance(expected, bool):
        return type(actual) is type(expected) and actual == expected
    if isinstance(actual, (int, float, Decimal)) and isinstance(expected, (int, float, Decimal)):
        return (not exact or isinstance(actual, (int, Decimal))) and actual == expected
    if isinstance(actual, dict) and isinstance(expected, dict):
        return actual.keys() == expected.keys() and all(
            json_equal(actual[k], expected[k], exact=exact) for k in actual
        )
    if isinstance(actual, list) and isinstance(expected, list):
        return len(actual) == len(expected) and all(
            json_equal(a, b, exact=exact) for a, b in zip(actual, expected)
        )
    return type(actual) is type(expected) and actual == expected


FIXTURE_ACCOUNTS = {
    "codex": {"account": {"type": "chatgpt", "planType": "plus"}, "requiresOpenaiAuth": True},
    "claude": {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "pro"},
}
FIXTURE_SESSION_ID = "01234567-89ab-cdef-0123-456789abcdef"


def report_scenario(provider: str, marker: str) -> dict:
    """A fake run whose first primary message reports before the final answer."""
    if provider == "codex":
        def item(item_id, phase, text):
            return {"emit": {"type": "item.completed", "item": {"id": item_id, "type": "agent_message", "phase": phase, "text": text}}}
        steps = [item("progress", "commentary", marker + "\nChecking."), item("final", "final_answer", "Done."),
                 {"emit": {"type": "turn.completed"}}]
        return {"expect_argv": {"contains": ["--config", "--ephemeral"]}, "steps": steps}

    def stream(event):
        return {"emit": {"type": "stream_event", "parent_tool_use_id": None, "event": event}}
    text = marker + "\nDone."
    steps = [
        {"emit": {"type": "system", "subtype": "init", "tools": [], "mcp_servers": []}},
        stream({"type": "message_start", "message": {"id": "primary"}}),
        stream({"type": "content_block_start", "index": 0, "content_block": {"type": "text"}}),
        stream({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        # The completed message arrives while its block is open, as in R2a's reconciliation.
        {"emit": {"type": "assistant", "parent_tool_use_id": None, "uuid": "01234567-89ab-cdef-0123-456789abcdef",
                  "message": {"id": "primary", "content": [{"type": "text", "text": text}]}}},
        stream({"type": "content_block_stop", "index": 0}),
        stream({"type": "message_stop"}),
        {"emit": {"type": "result", "subtype": "success", "is_error": False, "result": text}},
    ]
    for step in steps:
        step["emit"]["session_id"] = FIXTURE_SESSION_ID
    return {"expect_argv": {"contains": ["--append-system-prompt", "--no-session-persistence"]}, "steps": steps}


def inventory_view(value):
    return None if value is None else json.loads(json.dumps(asdict(value)))


def event_view(event) -> dict:
    # getattr: opt-in members exist only once their feature is supported.
    report = getattr(event, "report", None)
    summary = getattr(event, "usage_summary", None)
    app_tool = getattr(event, "app_tool", None)
    return {
        "sequence": event.sequence,
        "kind": event.kind,
        "text": event.text,
        "activity": event.activity,
        "report": None if report is None else {"name": report.name, "fields": dict(report.fields)},
        "usage_summary": None if summary is None else asdict(summary),
        "tool_inventory": inventory_view(getattr(event, "tool_inventory", None)),
        "app_tool": None if app_tool is None else asdict(app_tool),
    }


def result_view(result) -> dict:
    error = result.error
    summary = getattr(result, "usage_summary", None)
    return {
        "status": result.status,
        "auth_source": getattr(result, "auth_source", None),
        "text": result.text,
        "error": None if error is None else {
            key: value for key, value in asdict(error).items() if value is not None
        },
        "native_session_id": result.native_session_id,
        "actual_model": result.actual_model,
        "usage": result.usage,
        "usage_summary": None if summary is None else asdict(summary),
        "structured_output": getattr(result, "structured_output", None),
        "tool_inventory": inventory_view(getattr(result, "tool_inventory", None)),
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
        "features": list(info.features),
        "auth_status": info.auth_status,
        "auth_source": info.auth_source,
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


class _CaseMixin(ScopedCoreTestMixin):
    """Shared temporary directory and assertions for one case."""

    def setUp(self):
        # mkdtemp creates a fresh directory that only this user can open, so
        # scenarios and observations are never shared or predictable.
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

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

    def assert_json(self, actual, expected, context):
        self.assertTrue(json_equal(actual, expected), f"{context}: got {actual!r}, expected {expected!r}")

    def assert_error(self, actual, expected, context):
        if expected is None:
            self.assertIsNone(actual, context)
            return
        self.assertIsNotNone(actual, context)
        self.assertEqual(actual["code"], expected["code"], context)
        for key in ("message", "reason", "tool", "remedy"):
            if key in expected:
                self.assertEqual(expected[key], actual.get(key), context)
        if "message_contains" in expected:
            self.assertIn(expected["message_contains"], actual["message"], context)

    def assert_redacted(self, public, redacted):
        # Decimal fields stay exact in comparisons. Redaction searches their
        # string spelling alongside the other JSON values.
        text = json.dumps(public, ensure_ascii=False, default=str)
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
                self.assert_json({key: view[key] for key in match}, match, kinds)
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
        for key in ("text", "native_session_id", "actual_model", "usage", "usage_summary", "structured_output", "tool_inventory", "auth_source"):
            if key in expected:
                self.assert_json(view[key], expected[key], key)
        if "structured_output_json" in expected:
            literal = expected["structured_output_json"]
            payload = None if literal is None else exact_object(literal, _wire.MAX_STRUCTURED_OUTPUT_BYTES)
            self.assertTrue(
                json_equal(view["structured_output"], payload, exact=True),
                "structured_output exact values or number types differ",
            )
        if repeat := expected.get("text_repeat"):
            self.assertEqual(view["text"], repeat["text"] * repeat["count"], "text_repeat")

    def assert_recorded_file(self, name, entries, expected):
        """The run's file_arg record: its content as JSON, and the path gone after the run."""
        records = [entry["file_arg"] for entry in entries if "file_arg" in entry]
        self.assertEqual(len(records), 1, f"{name}: expected one file_arg record")
        path = records[0]["path"]
        self.assertIsNotNone(path, f"{name}: the file option was absent")
        self.assertTrue(os.path.isabs(path), f"{name}: the recorded path {path} is not absolute")
        if "json" in expected:
            self.assertIsNotNone(records[0]["content"], f"{name}: the file was unreadable")
            self.assert_json(json.loads(records[0]["content"]), expected["json"], name)
        if "json_text" in expected:
            content = records[0]["content"]
            self.assertIsNotNone(content, f"{name}: the file was unreadable")
            self.assert_json(
                exact_fixture(content, _wire.MAX_SCHEMA_BYTES),
                exact_fixture(expected["json_text"], _wire.MAX_SCHEMA_BYTES),
                name,
            )
        if expected.get("absent_after"):
            # lstat: a dangling link is still an entry. Only "not found"
            # proves absence; any other error propagates.
            try:
                os.lstat(path)
            except FileNotFoundError:
                return
            self.fail(f"{name}: {path} still exists after the run")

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
    """Drive the public API with shared process and session scenarios."""

    async def test_exact_run_preserves_wire_and_result(self):
        for expected in (PAYLOAD, MUTATED):
            with self.subTest(expected=expected):
                async with self.case_directory() as root:
                    binary = root / ("fake-core.exe" if os.name == "nt" else "fake-core")
                    case = exact_run_case(expected)
                    scenario = with_run_id(case["core"]["scenario"], "fixture-run")
                    install_sidecar(fake_core(), binary, scenario, "core.jsonl")
                    with (
                        patch.object(_client, "CoreTransport", self.scoped_transport),
                        patch(f"{__name__}.real_core", return_value=binary.resolve()),
                        patch.object(_client.uuid, "uuid4", return_value=types.SimpleNamespace(hex="fixture-run")),
                        patch.dict(os.environ, {CORE_PATH_VARIABLE: str(binary)}),
                    ):
                        if expected == PAYLOAD:
                            await self.check(case)
                        else:
                            with self.assertRaisesRegex(AssertionError, "structured_output exact values"):
                                await self.check(case)
                    assert_exact_request(self, read_observations(root / "core.jsonl"))

    async def test_case_directory_waits_for_a_core_after_finished(self):
        transports = []
        released = []

        def start(*args, **kwargs):
            transport = self.scoped_transport(*args, **kwargs)
            transports.append(transport)
            return transport

        try:
            async with self.case_directory() as root:
                case = exact_run_case(PAYLOAD)
                steps = case["core"]["scenario"]["steps"]
                steps.append({"wait_for_file": "release"})
                binary = root / ("fake-core.exe" if os.name == "nt" else "fake-core")
                install_sidecar(fake_core(), binary, with_run_id(case["core"]["scenario"], "fixture-run"), "core.jsonl")
                with (
                    patch.object(_client, "CoreTransport", start),
                    patch.object(_client.uuid, "uuid4", return_value=types.SimpleNamespace(hex="fixture-run")),
                    patch.dict(os.environ, {CORE_PATH_VARIABLE: str(binary)}),
                    patch.object(_client, "preflight", functools.partial(fixture_preflight, fake_core=True)),
                ):
                    request = RunRequest("codex", root, Prompt.text("Synthetic."), **exact_schema_fields(case["request"]))
                    result = await Client().run(request)
                self.assertEqual(result.status, "succeeded", result)
                self.assertFalse(transports[0]._cleaned.done(), "the barrier must hold the core alive")

                async def release():
                    self.assertTrue(root.is_dir(), "the fixture directory was removed before cleanup")
                    (root / "release").touch()
                    released.append(True)

                self.addAsyncCleanup(release)
            self.assertEqual(released, [True])
            self.assertTrue(transports[0]._cleaned.done(), "the directory outlived its core")
            self.assertFalse(root.exists())
        finally:
            for transport in transports:
                transport._kill("test cleanup")
                await transport.closed()

    async def test_exact_run_fixture_is_portable(self):
        for host in ("linux", "win32"):
            with self.subTest(host=host), patch.object(_run_rules, "host_os", return_value=host):
                await self.test_exact_run_preserves_wire_and_result()

    @needs_debug_core
    async def test_debug_fixture_evidence_is_portable(self):
        schema = {"type": "object", "properties": {"n": {"type": "integer"}},
                  "required": ["n"], "additionalProperties": False}
        for host in ("linux", "win32"):
            with self.subTest(host=host), patch.object(_run_rules, "host_os", return_value=host):
                row = ("output_schema", "codex", host, "prompt_only", "ephemeral")
                without_row = _run_rules._tables.RUN_EVIDENCE - {row}
                with patch.object(_run_rules._tables, "RUN_EVIDENCE", without_row), self.assertRaises(RunSettingError):
                    fixture_preflight(RunRequest("codex", self.root, Prompt.text("Synthetic."), output_schema=schema))
                for provider in PROVIDERS:
                    await self.structured_case(provider, schema, '{"n":1}', '{"n":1}')
                await self.test_reports_through_real_core()

    @needs_debug_core
    async def test_structured_vectors_through_real_core(self):
        def node(value):
            if isinstance(value, dict):
                return {"type": "object", "properties": {k: node(v) for k, v in value.items()},
                        "required": list(value), "additionalProperties": False}
            if isinstance(value, list):
                return {"type": "array", "items": node(value[0]) | {"enum": list(dict.fromkeys(value))}}
            return {"type": "integer" if int(value) == value else "number", "enum": [value]}

        vectors = exact_vectors()
        proof = [(v["input"], v[key], v["equal"] if key == "input" else None)
                 for v in vectors["accept"] for key in ("input", "unequal")]
        proof += [('{"n":1}', v["input"], None) for v in vectors["reject"]]
        for provider in PROVIDERS:
            for source, raw, expected in proof:
                with self.subTest(provider=provider, raw=raw):
                    schema = node(exact_object(source, _wire.MAX_SCHEMA_BYTES))
                    await self.structured_case(provider, schema, raw, expected)
            await self.structured_case(provider, node({"n": 1}), '{"n":1}', '{"n":1}')
            await self.structured_case(provider, node({"n": 1}), '{"n":1}', None, disabled=True)

    async def structured_case(self, provider, schema, raw, expected, *, disabled=False):
        if provider == "codex":
            account = {"account": {"type": "chatgpt", "planType": "plus"}, "requiresOpenaiAuth": True}
            run = {"record_file_arg": "--output-schema", "steps": [
                {"emit": {"type": "item.completed", "item": {"id": "final", "type": "agent_message", "text": raw}}},
                {"emit": {"type": "turn.completed"}},
            ]}
        else:
            account = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "pro"}
            run = {"steps": [
                {"emit": {"type": "system", "subtype": "init", "session_id": FIXTURE_SESSION_ID,
                          "tools": ["StructuredOutput"], "mcp_servers": []}},
                {"emit_raw": '{"type":"result","subtype":"success","is_error":false,"result":"",'
                             f'"session_id":"{FIXTURE_SESSION_ID}","structured_output":' + raw + '}'},
            ]}
        run["steps"].insert(0, {"read_stdin": {"expect": "Return the synthetic value."}})
        literal = _wire._snapshot_exact_object(schema, _wire.MAX_SCHEMA_BYTES).compact().decode()
        hooks = {HOOK_PREFIX + "FIXTURE_CLI": str(fake_cli())}
        result = {"status": "succeeded", "error": None, "structured_output_json": expected}
        observed = {}
        if expected is None:
            code = "unsupported_setting" if disabled else "output_invalid"
            result.update(status="failed", error={"code": code})
        if disabled:
            hooks[HOOK_PREFIX + "EVIDENCE_OFF"] = provider + ":output_schema"
            observed["invocations"] = []
        elif provider == "codex":
            observed["recorded_file"] = {"json_text": literal, "absent_after": True}
        case = {
            "operation": "run", "requires": ["output_schema"], "setup": {"host_env": hooks},
            "request": {"provider": provider, "prompt": {"text": "Return the synthetic value."},
                        "output_schema_json": literal},
            "fake": {provider: {"account": {"result": account}, "run": run}},
            "expect": {"result": result, "observed": {provider: observed}},
        }
        async with self.case_directory():
            await self.check(case)

    @needs_debug_core
    async def test_reports_through_real_core(self):
        """The fixture route carries typed reports end to end and keeps every refusal."""
        marker = '@@report {"name":"checks_finished","fields":{"passed":true,"count":2}}'
        report = {"name": "checks_finished", "fields": {"passed": True, "count": 2}}
        spec = {"reports": [{"name": "checks_finished", "fields": {"passed": "boolean", "count": "integer"}}]}
        for provider in PROVIDERS:
            # Claude reports its init as activity before the primary message.
            head = [{"kind": "started"}, *[{"kind": "activity"}] * (provider == "claude"),
                    {"kind": "report", "report": report}]
            with self.subTest(provider=provider):
                await self.report_case(provider, report_scenario(provider, marker), spec, {
                    "result": {"status": "succeeded", "error": None, "text": "Done."},
                    "events": {"head": head},
                })
            for problem, request, code in (
                ("invalid spec", {"reports": [{"name": "bad name", "fields": {"n": "integer"}}]}, "invalid_request"),
                ("disabled evidence", spec, "unsupported_setting"),
            ):
                with self.subTest(provider=provider, problem=problem):
                    await self.report_case(provider, report_scenario(provider, marker), request, {
                        "result": {"status": "failed", "error": {"code": code}, "text": None},
                        "events": {"kinds": ["finished"]},
                        "observed": {provider: {"invocations": []}},
                    }, disabled=problem == "disabled evidence")

    async def report_case(self, provider, run, reports, expect, *, disabled=False):
        hooks = {HOOK_PREFIX + "FIXTURE_CLI": str(fake_cli())}
        if disabled:
            hooks[HOOK_PREFIX + "EVIDENCE_OFF"] = provider + ":reports"
        case = {
            "operation": "run", "requires": ["reports"], "setup": {"host_env": hooks},
            "request": {"provider": provider, "prompt": {"text": "Report the synthetic milestone."}, "reports": reports},
            "fake": {provider: {"account": {"result": FIXTURE_ACCOUNTS[provider]}, "run": run}},
            "expect": expect,
        }
        async with self.case_directory():
            await self.check(case)

    async def check(self, case):
        """Run one case with its fixtures; refuse unproven discovery before any launch."""
        self.fake = fake_cli()
        self.core = real_core()
        if "path_executables" in case.get("setup", {}) and (problem := discovery_problem(self.core)):
            self.fail(f"refused before launch, discovery is not proven confined: {problem}")
        handlers = {"run": self.check_run, "list_providers": self.check_inventory, "session": self.check_session}
        await handlers[case["operation"]](case)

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
        environment = confined_environment(dict(os.environ), setup, self.root, self.path_directories(setup))
        with patch.dict(os.environ, environment, clear=True):
            # The SDK resolves its core from this environment: it must be the proven one.
            started = resolve_core().resolve()
            if started != self.core:
                self.fail(f"the SDK would start {started}, not the core under test {self.core}")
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
        if "recorded_file" in spec:
            self.assert_recorded_file(name, entries, spec["recorded_file"])

    def prompt(self, spec, images=()):
        from base64 import b64decode
        from agent_subprocess import ImageInput

        attachments = tuple(ImageInput.from_bytes(b64decode(image["data"], validate=True)) for image in images)
        if "file" in spec:
            path = self.root / "task.md"
            path.write_bytes(spec["file"].encode("utf-8"))
            return Prompt.from_file(path, images=attachments)
        return Prompt.text(spec["text"], images=attachments)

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
        if "resume_session_id" in spec and (spec["provider"] != "codex" or setup.get("resume_store")):
            (self.root / "elsewhere" / f".{spec['provider']}").mkdir(parents=True, exist_ok=True)
        request = RunRequest(
            spec["provider"],
            workspace,
            self.prompt(spec["prompt"], spec.get("images", ())),
            model=spec.get("model"),
            effort=spec.get("effort"),
            permissions=spec.get("permissions", "prompt_only"),
            deadline_seconds=spec.get("deadline_seconds", DEFAULT_RUN_DEADLINE),
            **opt_in_fields(spec, workspace),
        )
        client = Client(executables=self.executables(case))
        locks = expect.get("released_locks", ())
        refused = False
        with self.confined_discovery(setup), patch.object(_client, "preflight", functools.partial(fixture_preflight, fake_core="core" in case)):
            try:
                events, result = await self.drive(client, request, case.get("control", {}), lambda: self.assert_released(locks))
            except RunSettingError as error:
                refused = True
                events = []
                from agent_subprocess import RunError
                result = RunResult("preflight", request.provider, "failed", error=RunError(error.code, error.message, error.reason, error.tool, error.remedy))
                self.assert_released(locks)
        self.assert_observed(case, workspace)
        self.assertFalse((self.root / SHELL_RAN).exists(), "a batch shim or script ran through a shell")
        if not refused:
            if "run_usage" not in spec:
                # The raw-core cases without the opt-in still describe the
                # legacy presentation. Public usage is checked by its cases.
                events = [event for event in events if event.kind != "usage"]
            if "tool_inventory" not in spec:
                events = [event for event in events if event.kind != "tool_inventory"]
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
                operation=request.get("operation"),
                deadline_seconds=request.get("deadline_seconds", DEFAULT_INVENTORY_DEADLINE),
            )
        self.assert_observed(case, None)
        views = self.assert_providers(expect["providers"], providers, self.fake)
        self.assert_redacted(views, expect.get("redacted", ()))

    async def check_session(self, case):
        """Run an S14 case on the real core with its declared adapter or fake CLI."""
        workspace = self.root / "workspace"
        workspace.mkdir()
        setup = {**case.get("setup", {})}
        environment = setup["host_env"] = {**setup.get("host_env", {})}
        executables = self.executables(case)
        if "adapter" in case:
            adapter = case["adapter"]
            environment[ADAPTER_HOOK] = adapter_handoff(self.root, adapter)
            if "contain_fake_process" in adapter:
                provider = case["request"]["provider"]
                executables[provider] = install_fake(self.root, provider, adapter["contain_fake_process"])
        for config, relative in (("CLAUDE_CONFIG_DIR", ".claude"), ("CODEX_HOME", ".codex")):
            path = self.root / "elsewhere" / relative
            path.mkdir(parents=True)
            environment.setdefault(config, str(path))
        script = SessionScript(self, case)
        with self.confined_discovery(setup):
            await script.drive(Client(executables=executables), script.request(workspace))
        self.assert_observed(case, workspace)


class RunnerSelfTest(_CaseMixin, unittest.TestCase):
    """The runner's feature rule and opt-in checks fail on known-wrong expectations."""

    def test_evidence_selects_cases_for_simulated_hosts_and_removed_rows(self):
        cases = {path: case for _, path, case in load_cases()}
        verified = cases["reports/codex_persistent_macos"]
        unverified = cases["reports/codex_persistent"]
        for host in ("darwin", "linux", "win32"):
            mode = _run_rules.RunMode("codex", host, "prompt_only", "ephemeral", ("reports",))
            present = _run_rules.verified("reports", mode)
            with self.subTest(host=host), patch.object(_run_rules, "host_os", return_value=host):
                self.assertEqual(bool(excluded_tags(verified)), not present)
                self.assertEqual(bool(excluded_tags(unverified)), present)
                self.assertEqual(exclusion(unverified), HOST_EXCLUDED if present else None)
        rows = json.loads((REPOSITORY / "src/protocol/run-evidence.json").read_text("utf-8"))["routes"]
        self.assertTrue(evidence_allows(verified, os_name="linux", rows=rows))
        without_linux = [row for row in rows if row["os"] != "linux"]
        self.assertFalse(evidence_allows(verified, os_name="linux", rows=without_linux))
        self.assertTrue(evidence_allows(unverified, os_name="linux", rows=without_linux))
        for path, case in cases.items():
            if case.get("run_evidence"):
                self.assertFalse(set(case.get("tags", ())) & {"macos_only", "non_macos"}, path)
                if all(condition["present"] for condition in case["run_evidence"]):
                    self.assertTrue(
                        any(evidence_allows(case, os_name=host) for host in ("darwin", "linux", "win32")),
                        path,
                    )

    def test_a_case_is_skipped_exactly_for_unsupported_features(self):
        case = {"operation": "run", "requires": ["reports", "output_schema"]}
        with patch.object(_case_outcomes, "SUPPORTED_FEATURES", frozenset({"output_schema"})):
            self.assertEqual(missing_features(case), ["reports"])
            self.assertEqual(exclusion(case), FEATURE_SKIPPED)
        with patch.object(_case_outcomes, "SUPPORTED_FEATURES", frozenset({"reports", "output_schema"})):
            self.assertEqual(missing_features(case), [])
            self.assertIsNone(exclusion(case))
        self.assertIsNone(exclusion({"operation": "run"}))
        with self.assertRaisesRegex(ValueError, "unknown"):
            missing_features({"requires": ["reports_resume"]})

    def test_the_core_lists_the_features_of_its_build(self):
        # Independent of the core under test: a core that stops listing a
        # shipped feature fails here instead of skipping its cases.
        with subprocess.Popen([str(real_core())], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as core:
            hello = json.loads(core.stdout.readline())
            core.stdin.close()
            core.wait(timeout=10)
        self.assertEqual(hello["features"], CORE_FEATURES["release" if EXPECT_CORE else "debug"])
        # The package smoke compares the same, but runs on few pull requests.
        check_features("python", set(hello["features"]) - set(CORE_FEATURES["debug_only"]), False)

    def test_supported_features_come_from_the_production_file(self):
        declared = json.loads(SUPPORTED_FEATURES_FILE.read_text("utf-8"))
        self.assertEqual(_case_outcomes.SUPPORTED_FEATURES, frozenset(declared))

    def test_python_declares_both_interactive_features(self):
        self.assertLessEqual({"interactive", "interactive_permission_modes"}, _case_outcomes.SUPPORTED_FEATURES)

    def test_session_command_checker_requires_the_expected_kind_of_receipt(self):
        error = SessionFailure("invalid_request", "Synthetic error.")
        rejected = CommandResult(
            session_ref="session", provider="claude", sequence=1, turn_id=None,
            command_id="mode", outcome="rejected", error=error,
        )
        for result, events, expected in (
            (SessionError(error), [], {"mode": {"outcome": "rejected", "code": "invalid_request"}}),
            (rejected, [rejected], {}),
        ):
            with self.subTest(result=type(result)):
                script = SessionScript(self, {"expect": {}})
                script.commands["mode"] = result
                script.events = events
                with self.assertRaises(AssertionError):
                    script.check_commands(expected)

    def test_a_hook_case_is_release_skipped_before_its_features_count(self):
        hook = {"operation": "run", "requires": ["reports"], "setup": {"path_executables": {}}}
        seam = {"operation": "session", "requires": ["session", *CORE_FEATURES["debug_only"]]}
        # Both core kinds, whichever this run expects: the release smoke sets EXPECT_CORE.
        without_reports = _case_outcomes.SUPPORTED_FEATURES - {"reports"}
        for case in (hook, seam):
            for release, reason in ((False, FEATURE_SKIPPED), (True, RELEASE_SKIPPED)):
                with (
                    self.subTest(case=case, release=release), patch(f"{__name__}.EXPECT_CORE", release),
                    patch.object(_case_outcomes, "SUPPORTED_FEATURES", without_reports),
                ):
                    self.assertEqual(exclusion(case), reason)
                    for operation in RUST_ONLY:
                        self.assertEqual(exclusion({**case, "operation": operation}), HOST_EXCLUDED)

    def test_windows_release_runs_rejected_resumes_without_a_scratch_profile(self):
        cases = {path: case for _, path, case in load_cases()}
        self.assertFalse(needs_hooks(cases["errors/resume_id_not_canonical"], windows=True))
        self.assertFalse(needs_hooks(cases["errors/codex_resume_missing_cd"], windows=True))
        self.assertTrue(needs_hooks(cases["argv/codex_resume_prompt_only"], windows=True))

    def test_a_missing_production_feature_stays_a_feature_skip_on_release(self):
        case = {"operation": "run", "requires": ["reports"]}
        with patch(f"{__name__}.EXPECT_CORE", True), patch.object(_case_outcomes, "SUPPORTED_FEATURES", frozenset()):
            self.assertEqual(exclusion(case), FEATURE_SKIPPED)

    def test_only_the_raw_schema_case_is_excluded_before_feature_checks(self):
        case = {"operation": "run", "requires": ["output_schema"]}
        with patch.object(_case_outcomes, "SUPPORTED_FEATURES", frozenset()):
            self.assertEqual(exclusion({**case, "request": {"output_schema_json": "{}"}}), FEATURE_SKIPPED)
            self.assertEqual(
                exclusion({**case, "request": {"output_schema_members": '{"output_schema":{}}'}}),
                HOST_EXCLUDED,
            )

    def test_a_case_cannot_replace_a_forced_variable(self):
        for host_env, windows in (
            ({CORE_PATH_VARIABLE: "/hook-free/core"}, False),
            ({CONFINE_HOOK: "/"}, False),
            ({"Path": "/elsewhere"}, True),
            ({"agent_subprocess_core_test_confine": "/"}, True),
            ({HOOK_PREFIX + "GATE_DELAY": "a", HOOK_PREFIX.lower() + "gate_delay": "b"}, True),
        ):
            with self.subTest(host_env=host_env, windows=windows), self.assertRaises(ValueError):
                confined_environment({}, {"host_env": host_env}, self.root, "", windows=windows)
        # A host spelling of a case's variable does not survive next to it.
        host = {"Gate": "host"}
        environment = confined_environment(host, {"host_env": {"GATE": "case"}}, self.root, "", windows=True)
        self.assertEqual([key for key in environment if key.upper() == "GATE"], ["GATE"])

    def test_confined_environment_replaces_roots_path_and_hooks(self):
        host = {"Path": "host-path", "PATH": "host-path", "home": "host-home", "KEEP": "1"}
        host[HOOK_PREFIX + "GATE_DELAY"] = "x"
        host[CORE_PATH_VARIABLE] = "/proven/core"
        setup = {"host_env": {HOOK_PREFIX + "SPAWN_DELAY": "run:5"}}
        for windows in (False, True):
            environment = confined_environment(host, setup, self.root, "case-path", windows=windows)
            folded = [key.upper() for key in environment]
            self.assertEqual(environment["KEEP"], "1")
            self.assertEqual(environment[CORE_PATH_VARIABLE], "/proven/core")
            self.assertEqual(environment[HOOK_PREFIX + "SPAWN_DELAY"], "run:5")
            self.assertNotIn(HOOK_PREFIX + "GATE_DELAY", environment)
            self.assertEqual(environment[CONFINE_HOOK], str(self.root))
            self.assertEqual(environment["HOME"], str(self.root / "elsewhere"))
            if windows:
                self.assertEqual((folded.count("PATH"), folded.count("HOME")), (1, 1))
            else:
                self.assertEqual((environment["Path"], environment["home"]), ("host-path", "host-home"))
            self.assertEqual(environment["PATH"], "case-path")
        self.assertEqual(confined_environment({}, {}, self.root, "")["PATH"], str(self.root / "elsewhere"))

    def test_error_message_literal_is_compared_exactly(self):
        self.assert_error({"code": "unsupported_setting", "message": "Synthetic."},
                          {"code": "unsupported_setting", "message": "Synthetic."}, "fixture")
        with self.assertRaises(AssertionError):
            self.assert_error({"code": "unsupported_setting", "message": "Synthetic."},
                              {"code": "unsupported_setting", "message": "Synthetic"}, "fixture")

    def test_opt_in_request_fields_are_projected(self):
        spec = {"provider": "codex", "session": "persistent", "output_schema": {}, "model": "m"}
        self.assertEqual(opt_in_fields(spec), {"session": "persistent", "output_schema": {}})

    def test_exact_fixtures_detect_rounding_and_duplicates(self):
        vectors = exact_vectors()
        for vector in vectors["accept"]:
            with self.subTest(vector=vector["name"]):
                request = opt_in_fields({"output_schema_json": vector["input"]})
                result = types.SimpleNamespace(
                    status="succeeded", error=None, text="", native_session_id=None,
                    actual_model=None, usage=None, structured_output=request["output_schema"],
                )
                self.assert_result(
                    {"status": "succeeded", "structured_output_json": vector["equal"]}, result,
                )
                with self.assertRaises(AssertionError):
                    self.assert_result(
                        {"status": "succeeded", "structured_output_json": vector["unequal"]}, result,
                    )
        for vector in vectors["reject"]:
            with self.subTest(vector=vector["name"]), self.assertRaisesRegex(ValueError, "exact JSON"):
                opt_in_fields({"output_schema_json": vector["input"]})
        with self.assertRaises(ValueError):
            exact_schema_fields({"output_schema_json": '{},"executable":["outside"]'})

    def test_exact_recorded_file_comparison_keeps_all_digits(self):
        vector = next(v for v in exact_vectors()["accept"] if v["name"] == "exact fractional digits")
        path = self.root / "schema.json"
        entries = [{"file_arg": {"path": str(path), "content": vector["input"]}}]
        self.assert_recorded_file("run", entries, {"json_text": vector["equal"], "absent_after": True})
        with self.assertRaises(AssertionError):
            self.assert_recorded_file("run", entries, {"json_text": vector["unequal"]})

    def test_exact_result_requires_an_object_or_fixture_null(self):
        result = types.SimpleNamespace(
            status="succeeded", error=None, text="", native_session_id=None, actual_model=None, usage=None,
        )
        self.assert_result({"status": "succeeded", "structured_output_json": None}, result)
        with self.assertRaisesRegex(ValueError, "must be an object"):
            self.assert_result({"status": "succeeded", "structured_output_json": "null"}, result)
        result.structured_output = {"n": 0.5}
        with self.assertRaisesRegex(AssertionError, "number types"):
            self.assert_result({"status": "succeeded", "structured_output_json": '{"n":0.5}'}, result)

    def test_json_comparison_keeps_value_types(self):
        self.assertTrue(json_equal({"a": [1, {"b": 2.0}]}, {"a": [1.0, {"b": 2}]}))
        for actual, expected in ((True, 1), ({"a": [{"b": True}]}, {"a": [{"b": 1}]}), (0, False), ("1", 1)):
            with self.subTest(actual=actual):
                self.assertFalse(json_equal(actual, expected))

    def test_populated_reports_are_projected_and_compared(self):
        report = types.SimpleNamespace(name="progress", fields={"done": True, "count": 2})
        event = types.SimpleNamespace(sequence=1, kind="report", text=None, activity=None, report=report)
        view = event_view(event)
        json.dumps(view)  # the redaction check serializes views
        self.assert_events({"head": [{"kind": "report", "report": {"name": "progress", "fields": {"done": True, "count": 2}}}]}, [event])
        wrong = ({"name": "other", "fields": {"done": True, "count": 2}}, {"name": "progress", "fields": {"done": 1, "count": 2}})
        for expected in wrong:
            with self.subTest(expected=expected), self.assertRaises(AssertionError):
                self.assert_events({"head": [{"kind": "report", "report": expected}]}, [event])

    def test_wrong_opt_in_expectations_fail(self):
        result = RunResult("r1", "codex", "succeeded", text="Ready.")
        self.assert_result({"status": "succeeded", "structured_output": None}, result)
        with self.assertRaises(AssertionError):
            self.assert_result({"status": "succeeded", "structured_output": {"a": 1}}, result)
        fields = ("status", "text", "error", "native_session_id", "actual_model", "usage")
        nested = types.SimpleNamespace(
            **{name: getattr(result, name) for name in fields}, structured_output={"a": [{"b": True}]}
        )
        self.assert_result({"status": "succeeded", "structured_output": {"a": [{"b": True}]}}, nested)
        with self.assertRaises(AssertionError):
            self.assert_result({"status": "succeeded", "structured_output": {"a": [{"b": 1}]}}, nested)
        event = RunEvent("r1", "codex", 1, "started")
        self.assert_events({"head": [{"kind": "started", "report": None}]}, [event])
        with self.assertRaises(AssertionError):
            self.assert_events({"head": [{"kind": "started", "report": {"name": "a"}}]}, [event])

    def test_recorded_file_checks_content_and_removal(self):
        path = self.root / "schema.json"
        path.write_text("{}", "utf-8")
        record = [{"file_arg": {"path": str(path), "content": '{"a": 1}'}}]
        self.assert_recorded_file("run", record, {"json": {"a": 1}})
        relative = [{"file_arg": {"path": "missing.json", "content": None}}]
        wrong = (
            ({"json": {"a": 2}}, record), ({"json": {"a": True}}, record), ({"absent_after": True}, record),
            ({"absent_after": True}, []), ({"absent_after": True}, relative),
        )
        for expected, entries in wrong:
            with self.subTest(expected=expected, entries=len(entries)), self.assertRaises(AssertionError):
                self.assert_recorded_file("run", entries, expected)
        path.unlink()
        self.assert_recorded_file("run", record, {"absent_after": True})
        if os.name == "posix":
            locked = self.root / "locked"
            locked.mkdir()
            inside = [{"file_arg": {"path": str(locked / "schema.json"), "content": None}}]
            locked.chmod(0o000)
            try:
                if not os.access(locked, os.X_OK):  # root reads through any mode
                    with self.assertRaises(PermissionError):
                        self.assert_recorded_file("run", inside, {"absent_after": True})
            finally:
                locked.chmod(0o700)
            path.symlink_to(self.root / "nowhere")
            with self.assertRaises(AssertionError):
                self.assert_recorded_file("run", record, {"absent_after": True})
        with self.assertRaises(AssertionError):
            self.assert_recorded_file("run", [{"file_arg": {"path": None, "content": None}}], {"absent_after": True})


class DiscoveryProofTest(unittest.IsolatedAsyncioTestCase):
    """Discovery-reaching cases run only under this job's debug core with a confining probe."""

    def setUp(self):
        temporary = workspace_directory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    def manifest(self, core: Path, debug: bool = True) -> Path:
        path = self.root / "fixtures.json"
        entry = {"path": str(core), "sha256": _binaries.sha256(core), "debug_assertions": debug}
        path.write_text(json.dumps({_binaries.DEBUG_CORE_VARIABLE: entry}), "utf-8")
        return path

    def test_the_identity_must_be_the_manifest_debug_core(self):
        core, other = self.root / "core", self.root / "other"
        core.write_bytes(b"core")
        other.write_bytes(b"other")
        with patch.dict(os.environ, {_binaries.MANIFEST_VARIABLE: str(self.manifest(core))}):
            self.assertIsNone(identity_problem(core))
            self.assertIn("not the core", identity_problem(other))
        with patch.dict(os.environ, {_binaries.MANIFEST_VARIABLE: str(self.manifest(core, debug=False))}):
            self.assertIn("no debug build", identity_problem(core))
        with patch.dict(os.environ, {_binaries.MANIFEST_VARIABLE: str(self.root / "missing.json")}):
            with patch.object(_binaries, "REQUIRED", True):
                self.assertIn("no build identity manifest", identity_problem(core))
            with patch.object(_binaries, "REQUIRED", False), self.assertRaises(_binaries.FixtureMissing):
                identity_problem(core)

    @needs_debug_core
    def test_the_canary_passes_only_with_the_debug_core_probe(self):
        self.assertIsNone(canary_problem(real_core()))
        # fake-core stands in for a hook-free core: it has no discovery probe.
        self.assertIn("discovery probe", canary_problem(_binaries.fake_core()))

    @needs_debug_core
    async def test_an_unproven_core_refuses_discovery_cases_before_launch(self):
        # A case whose PATH entry is a fake that would record its launch.
        name, path, case = next(
            (name, path, case) for name, path, case in load_cases()
            if exclusion(case) is None
            and any("scenario" in entry for entry in case.get("setup", {}).get("path_executables", {}).get("entries", ()))
        )  # fmt: skip
        hook_free = _binaries.fake_core()
        manifest = self.manifest(real_core())
        runner = ProcessConformanceTest(name)
        runner.setUp()
        self.addCleanup(runner.doCleanups)
        with (
            patch.dict(os.environ, {_binaries.MANIFEST_VARIABLE: str(manifest)}),
            patch(f"{__name__}.real_core", return_value=hook_free),
        ):
            discovery_problem.cache_clear()
            self.addCleanup(discovery_problem.cache_clear)
            with self.assertRaisesRegex(AssertionError, "refused before launch.*is not the core"):
                await runner.check(case)
        self.assertEqual(list(runner.root.iterdir()), [], f"{path}: something ran or was laid out")


    def test_the_sdk_must_start_the_proven_core(self):
        runner = ProcessConformanceTest(load_cases()[0][0])
        runner.setUp()
        self.addCleanup(runner.doCleanups)
        proven, other = self.root / "proven", self.root / "other"
        with patch.dict(os.environ, {CORE_PATH_VARIABLE: str(other)}):
            runner.core = proven
            with self.assertRaisesRegex(AssertionError, "would start"), runner.confined_discovery({}):
                pass
            runner.core = other
            with runner.confined_discovery({}):
                self.assertEqual(os.environ[CONFINE_HOOK], str(runner.root))


class CaseFilesTest(unittest.TestCase):
    def test_every_area_has_cases(self):
        areas = {path.split("/")[0] for _, path, _ in load_cases()}
        self.assertTrue(
            {"argv", "decode", "discovery", "errors", "inventory", "lifecycle", "session"} <= areas
        )


def load_tests(loader, tests, pattern):
    """Mark a whole-module run, which must account for every case."""
    OUTCOMES.loaded(loader)
    return tests


def tearDownModule():
    """Exactly the cases this host and core must run passed; the smoke also gets the rest.

    The wire cases for this host that did not pass go to the smoke's
    reason-coded manifest, which it compares with the Rust harness's record.
    """
    derived = {path: exclusion(case) for _, path, case in load_cases()}
    OUTCOMES.write_unpassed(derived)
    OUTCOMES.check(derived)


def _case_test(name: str, path: str, case: dict):
    if local_commands := SDK_COMMANDS.get(path):
        expect = case["expect"]
        case = {**case, "expect": {**expect, "commands": {**expect["commands"], **local_commands}}}

    async def test(self):
        if missing := unsupported_features(case):
            OUTCOMES.skip(FEATURE_SKIPPED, path, f"needs features this SDK does not support yet: {', '.join(missing)}")
        await OUTCOMES.record(path, self.check(case))

    test.__doc__ = case["description"]
    # The release smoke records deselected tests by this name.
    test.__name__, test.__qualname__ = name, f"ProcessConformanceTest.{name}"
    if is_rust_only_case(case, RUST_ONLY):
        return unittest.skip("this case needs a wire operation the Rust harness runs")(test)
    if skipped := excluded_tags(case):
        return unittest.skip(f"not for this host: {', '.join(skipped)}")(test)
    return needs_debug_core(test) if needs_hooks(case) else test


for _name, _path, _case in load_cases():
    setattr(ProcessConformanceTest, _name, _case_test(_name, _path, _case))
del _name, _path, _case  # A module-level class alias would load every test twice.
