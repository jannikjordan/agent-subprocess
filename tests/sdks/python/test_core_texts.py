"""Compare the texts this SDK still holds with the ones the core now answers with.

The core takes its sentences from `auth.schema.json` and is checked against the
rows of `auth-texts.json`; the same rows run through the decoder here, so both
give one answer until the SDK copies are gone.
"""

import json
import subprocess
from pathlib import Path
from unittest import TestCase

from _binaries import real_core
from _repository import REPOSITORY, SCHEMA_DIR

from agent_subprocess import RunError, _auth, _core, _install, _trust
from agent_subprocess import _protocol_tables as tables
from agent_subprocess._wire import WireError

def _schema(name):
    return json.loads((SCHEMA_DIR / f"{name}.schema.json").read_text("utf-8"))


_AUTH = _schema("auth")
_MESSAGES = _AUTH["x-auth-messages"]
_REMEDY = _AUTH["x-auth-status"]["terminal_remedy"]
_ROWS = json.loads((REPOSITORY / "tests" / "conformance" / "auth-texts.json").read_text("utf-8"))["rows"]
_ADDRESSES = json.loads((REPOSITORY / "tests" / "conformance" / "auth-addresses.json").read_text("utf-8"))
_ID = "0" * 32


def _shown(provider, action, method, sequence, status, code, raised):
    """The message the decoder shows for a failed result with `raised` as the core's."""
    operation = _auth.AuthOperation(_ID, provider, action, method, 10.0, None)
    frames = _auth.AuthFrames(operation)
    frames.sequence = sequence
    outcome = {"timeout": "timed_out", "cancelled": "cancelled"}.get(code, "failed")
    finished = frames._result({"type": "finished", "auth": {
        **operation.identity(), "outcome": outcome, "status": status, "plan": None,
        "cancellation": None, "error": {"code": code, "message": raised},
    }})
    return finished.result.error.message


class CoreTextTests(TestCase):
    def test_every_row_reads_the_same_in_the_sdk(self):
        for row in _ROWS:
            with self.subTest(row=row):
                self.assertEqual(_shown(*row[:-1]), row[-1])

    def test_every_auth_code_and_logout_message_has_a_row(self):
        codes = {row[5] for row in _ROWS}
        self.assertEqual(set(_AUTH["$defs"]["error_code"]["enum"]) - codes, set())
        self.assertEqual(set(_AUTH["x-auth-logout"].values()) - {row[6] for row in _ROWS}, set())

    def test_the_sdk_judges_the_shared_sign_in_addresses_as_the_core_does(self):
        for name, accepted in (("accepted", True), ("refused", False)):
            for url in _ADDRESSES[name]:
                with self.subTest(url=url):
                    self.assertEqual(_auth._browser_url(url), accepted)

    def test_sdk_sentences_are_those_of_the_schema(self):
        # What the core writes elsewhere: the CLI detection and the OS errors.
        elsewhere = {
            "auth_terminal_required": _REMEDY,
            "unqualified_platform": _REMEDY,
            "cli_missing": "Install the requested official provider CLI.",
            "provider_error": "The host could not run the provider CLI.",
        }
        for code, text in _auth._MESSAGES.items():
            with self.subTest(code=code):
                self.assertEqual(text, elsewhere.get(code) or _MESSAGES[code])
        self.assertEqual(_auth._TERMINAL_REMEDY, _REMEDY)
        self.assertEqual(_auth._CODEX_LOGOUT_MESSAGES, set(_AUTH["x-auth-logout"].values()))
        self.assertEqual(_auth._BROWSER, _MESSAGES["browser_sign_in"])
        self.assertEqual(_auth._PROBLEM, _MESSAGES["bad_frame"])
        self.assertEqual(_auth._DEVICE_TIMEOUT, _AUTH["x-auth-device-timeout-hint"])

    def test_the_terminal_table_is_what_the_sdk_decides(self):
        for provider in tables.PROVIDERS:
            for method in (*tables.AUTH_METHODS, None):
                with self.subTest(provider=provider, method=method):
                    operation = _auth.AuthOperation(_ID, provider, "sign_in", method, 10.0, None)
                    self.assertEqual(operation.needs_caller_terminal,
                                     (provider, method) in tables.AUTH_TERMINAL_ROUTES)
        self.assertIn(f'"{tables.AUTH_NO_CONSOLE}"', Path(_core.__file__).read_text("utf-8"))

    def test_the_timeout_hints_are_what_the_sdk_adds_without_a_core(self):
        for provider in tables.PROVIDERS:
            for method in tables.AUTH_METHODS:
                with self.subTest(provider=provider, method=method):
                    operation = _auth.AuthOperation(_ID, provider, "sign_in", method, 10.0, None)
                    finished = operation.failure(RunError("timeout", "Late."), gui_started=operation.is_gui)
                    hint = tables.AUTH_TIMEOUT_HINTS.get((provider, method))
                    self.assertEqual(finished.result.error.message, f"Late. {hint}" if hint else "Late.")

    def test_installer_sources_and_codes_are_those_of_the_schemas(self):
        install = _schema("install-cli")
        self.assertEqual(_install._SOURCES, tables.INSTALL_SOURCES)
        # The frame constraint of a source and a setup page lists the same addresses.
        sources = {source for pair, _ in tables.INSTALL_SOURCES.values() for source in pair}
        definitions = install["$defs"]
        self.assertEqual(set(definitions["availability"]["properties"]["source"]["enum"]), sources | {None})
        self.assertEqual(set(definitions["setup_url"]["enum"]),
                         {setup for _, setup in tables.INSTALL_SOURCES.values()})
        self.assertEqual(set(_install._REASONS), set(definitions["reason"]["enum"]))
        error = definitions["result"]["properties"]["error"]["properties"]
        self.assertEqual(set(_install._CODES), set(error["code"]["enum"]))

    def test_trust_requests_the_sdk_refuses_get_the_core_s_own_sentences(self):
        # Argument checks that run before any core: the SDK keeps these sentences,
        # and a core sent the same request answers more generally.
        absolute = str(Path.cwd().resolve())
        for changes, sdk, core in (
            ({"folder": "relative"}, "Use an absolute workspace path without control characters.",
             "Use an unambiguous absolute workspace path."),
            ({"dry_run": True}, "Workspace trust inspection cannot be a dry run.",
             "Invalid workspace trust request."),
            ({"action": "grant", "consent": True, "preview_token": "nonsense"}, "Invalid workspace trust preview token.",
             "A current preview token for this change is required."),
            ({"consent": "yes"}, "Workspace trust flags must be booleans.", "Invalid workspace trust request."),
        ):
            request = {"folder": absolute, "action": "inspect", "maintenance_window": True,
                       "dry_run": False, "consent": False, "preview_token": None, **changes}
            with self.subTest(changes=changes):
                operation = _trust.TrustOperation("codex", budget=10.0, executable=None, **request)
                with self.assertRaises(WireError) as refused:
                    operation.frame(10.0)
                self.assertEqual(str(refused.exception), sdk)
                self.assertEqual(_core_answer(request), core)


def _core_answer(request):
    """The message of the real core for a trust request sent as it is."""
    frame = {"type": "workspace_trust", "operation_id": _ID, "provider": "codex", "deadline_seconds": 10.0,
             **{key: value for key, value in request.items() if value is not None}}
    with subprocess.Popen([real_core()], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as core:
        core.stdout.readline()
        core.stdin.write(json.dumps(frame).encode() + b"\n")
        core.stdin.flush()
        answer = json.loads(core.stdout.readline())
        core.stdin.close()
    return answer["workspace_trust"]["error"]["message"]
