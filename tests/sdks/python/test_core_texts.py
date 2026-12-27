"""Compare the texts this SDK still holds with the ones the core now answers with.

The core takes its sentences from `auth.schema.json` and is checked against the
rows of `auth-texts.json`; the same rows run through the decoder here, so both
give one answer until the SDK copies are gone.
"""

import json
import re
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


def _device_shown(data):
    """Whether the decoder hands a device challenge with `data` to the app."""
    operation = _auth.AuthOperation(_ID, "codex", "sign_in", "device", 10.0, None)
    frames = _auth.AuthFrames(operation)
    frames.sequence = 1
    return frames._event({"type": "auth_event", **operation.identity(), "sequence": 2,
                          "kind": "device_challenge", "data": data}) is not None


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

    def test_the_sdk_judges_the_shared_device_addresses_and_codes_as_the_core_does(self):
        for list_, member, other, value in (
            ("urls", "url", "code", "ABCD"),
            ("codes", "code", "url", tables.AUTH_DEVICE_ADDRESS["url"]),
        ):
            for verdict, accepted in (("accepted", True), ("refused", False)):
                for case in _ADDRESSES["device"][list_][verdict]:
                    with self.subTest(case=case):
                        self.assertEqual(_device_shown({member: case, other: value}), accepted)

    def test_the_device_code_constraint_of_the_schema_judges_the_shared_codes(self):
        # Read as Python reads a pattern, whose `$` would also match before a last line break.
        (code,) = [data["code"] for frame in _schema("auth-event")["oneOf"]
                   if "code" in (data := frame["properties"]["data"].get("properties", {}))]
        for verdict, accepted in (("accepted", True), ("refused", False)):
            for case in _ADDRESSES["device"]["codes"][verdict]:
                with self.subTest(case=case):
                    self.assertEqual(code["minLength"] <= len(case) <= code["maxLength"]
                                     and re.search(code["pattern"], case) is not None, accepted)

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
        # The frame constraints of a source and a setup page name the same definitions.
        sources = {source for pair, _ in tables.INSTALL_SOURCES.values() for source in pair}
        definitions = install["$defs"]

        def named(node):
            return {definitions[choice["$ref"].rsplit("/", 1)[1]]["const"]
                    for choice in node["anyOf"] if "$ref" in choice}

        self.assertEqual(named(definitions["availability"]["properties"]["source"]), sources)
        self.assertEqual(named(definitions["setup_url"]),
                         {setup for _, setup in tables.INSTALL_SOURCES.values()})
        self.assertEqual(set(_install._REASONS), set(definitions["reason"]["enum"]))
        error = definitions["result"]["properties"]["error"]["properties"]
        self.assertEqual(set(_install._CODES), set(error["code"]["enum"]))

    def test_trust_requests_the_sdk_refuses_read_the_same_from_the_core(self):
        # Each case also breaks a later rule, so the order shows too. The type
        # check of the flags stays in the SDK, which the core answers generally.
        absolute = str(Path.cwd().resolve())
        grant = {"action": "grant", "consent": True}
        relative = "Use an absolute workspace path without control characters."
        dry_run = "Workspace trust inspection cannot be a dry run."
        token = "Invalid workspace trust preview token."
        for changes, sentence in (
            ({"folder": "relative"}, relative),
            ({"folder": ""}, relative),
            ({"folder": absolute + "\x07"}, relative),
            ({"folder": absolute + "\x85"}, relative),
            ({"folder": absolute + "\u202e"}, relative),
            ({"folder": "relative", "dry_run": True, "preview_token": "x", "maintenance_window": False}, relative),
            ({"dry_run": True}, dry_run),
            ({"dry_run": True, "preview_token": "x", "maintenance_window": False}, dry_run),
            ({**grant, "preview_token": "nonsense"}, token),
            ({**grant, "preview_token": "v1:" + "A" * 64}, token),
            ({**grant, "preview_token": "v1:" + "a" * 63}, token),
            ({**grant, "preview_token": "", "consent": False}, token),
            ({"preview_token": "nonsense", "maintenance_window": False}, token),
        ):
            with self.subTest(changes=changes):
                request = self._trust_request(absolute, changes)
                with self.assertRaises(WireError) as refused:
                    _trust.TrustOperation("codex", budget=10.0, executable=None, **request).frame(10.0)
                self.assertEqual((refused.exception.code, str(refused.exception)), ("invalid_request", sentence))
                self.assertEqual(_core_answer(request), ("invalid_request", sentence))

    def test_a_trust_flag_of_the_wrong_type_stays_an_sdk_check(self):
        request = self._trust_request(str(Path.cwd().resolve()), {"consent": "yes"})
        with self.assertRaises(WireError) as refused:
            _trust.TrustOperation("codex", budget=10.0, executable=None, **request).frame(10.0)
        self.assertEqual(str(refused.exception), "Workspace trust flags must be booleans.")
        self.assertEqual(_core_answer(request), ("invalid_request", "Invalid workspace trust request."))

    @staticmethod
    def _trust_request(folder, changes):
        return {"folder": folder, "action": "inspect", "maintenance_window": True,
                "dry_run": False, "consent": False, "preview_token": None, **changes}


def _core_answer(request):
    """The code and message of the real core for a trust request sent as it is."""
    frame = {"type": "workspace_trust", "operation_id": _ID, "provider": "codex", "deadline_seconds": 10.0,
             **{key: value for key, value in request.items() if value is not None}}
    with subprocess.Popen([real_core()], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as core:
        core.stdout.readline()
        core.stdin.write(json.dumps(frame).encode() + b"\n")
        core.stdin.flush()
        answer = json.loads(core.stdout.readline())
        core.stdin.close()
    error = answer["workspace_trust"]["error"]
    return error["code"], error["message"]
