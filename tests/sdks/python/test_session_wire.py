"""Session codec edge cases and the shared request contract."""

import ast
import json
import pickle
import re
import unittest
from dataclasses import fields, replace
from decimal import Decimal
from pathlib import Path

from _repository import CURRENT
from _asking import chat_refusal, encode_run
from agent_subprocess import Prompt, RunRequest, RunUsage, _protocol_tables
from agent_subprocess._operations.requests import SessionOperation
from agent_subprocess._session_events import SessionResult, public_event
from agent_subprocess._models import SessionRequest
from agent_subprocess._codec.session import SessionFrames, encode_command, encode_open_session, _of_provider_turn
from agent_subprocess._codec.errors import WireError

_HELLO = json.dumps({"type": "hello", "protocol": 1, "core_version": "0.5.0", "features": CURRENT},
                    separators=(",", ":")).encode()
_MODULES = Path(_protocol_tables.__file__).parent
_TRANSPORT_MODULES = sorted(f"_transport/{path.name}" for path in _MODULES.glob("_transport/*.py"))


def provider_literals(source: str) -> list[tuple[int, str]]:
    """Find provider values in shared source without matching inventory prose."""
    return [
        (node.lineno, node.value)
        for node in ast.walk(ast.parse(source))
        if isinstance(node, ast.Constant)
        and isinstance(node.value, str)
        and node.value.casefold() in _protocol_tables.PROVIDERS
    ]


class SessionWireTest(unittest.TestCase):
    def test_optional_turn_usage_uses_the_run_decoder(self):
        for kind, data in (
            ("usage", {"usage": {"input_tokens": 50}}),
            ("turn_finished", {"outcome": "completed", "error": None}),
        ):
            for payload, expected in (
                ({}, None),
                ({"usage_summary": {"input_tokens": 4, "cached_input_tokens": 0}},
                 RunUsage(input_tokens=4, cached_input_tokens=0)),
            ):
                decoder = SessionFrames("s1", "claude")
                hello = json.loads(_HELLO)
                decoder.accept(json.dumps(hello).encode())
                frame = {"type": "session_event", "session_ref": "s1", "provider": "claude",
                         "sequence": 1, "turn_id": "t1", "kind": kind, "data": {**data, **payload}}
                event = public_event(decoder.accept(json.dumps(frame).encode()))
                self.assertEqual(event.usage_summary, expected)
                if kind == "usage":
                    self.assertEqual(event.usage, data["usage"])

    def test_agent_id_is_left_out_and_never_null(self):
        data = {"request_id": "r1", "reason": "answered", "decision": "allow"}
        for agent in ({}, {"agent_id": "g1"}, {"agent_id": None}):
            with self.subTest(agent=agent):
                decoder = SessionFrames("s1", "claude")
                hello = json.loads(_HELLO)
                decoder.accept(json.dumps(hello).encode())
                frame = json.dumps({"type": "session_event", "session_ref": "s1", "provider": "claude",
                                    "sequence": 1, "turn_id": "t1", "kind": "approval_resolved",
                                    "data": {**data, **agent}}).encode()
                if agent == {"agent_id": None}:
                    with self.assertRaises(WireError):
                        decoder.accept(frame)
                else:
                    decoder.accept(frame)

    def test_provider_turn_members_need_the_negotiated_feature(self):
        carries = (("turn_started", {"command_id": None}), ("turn_finished", {"follows_turn_id": None}),
                   ("turn_finished", {"error": {"reason": "answer_unassigned"}}))
        for kind, data in carries:
            with self.subTest(kind=kind, data=data):
                self.assertTrue(_of_provider_turn(kind, data))
        for kind, data in (("turn_started", {"command_id": "c1"}), ("turn_finished", {"error": None})):
            self.assertFalse(_of_provider_turn(kind, data))

    def finish(self, **members):
        decoder = SessionFrames("s1", "claude")
        hello = json.loads(_HELLO)
        decoder.accept(json.dumps(hello).encode())
        decoder.accept(json.dumps({
            "type": "commands_done", "session_ref": "s1", "provider": "claude", "last_sequence": 0,
            "ordinary_count": 0, "close_id": None, "status": "closed", "error_code": None,
        }).encode())
        return decoder.accept(json.dumps({"type": "finished", "session": {
            "session_ref": "s1", "provider": "claude", "status": "closed", "error": None,
            "native_session_id": None, **members,
        }}).encode())

    def test_session_result_decodes_the_authentication_source(self):
        for source in ("subscription", "api_key"):
            finished = SessionOperation.finished(self.finish(auth_source=source))
            self.assertEqual(finished.result.auth_source, source)
        self.assertIsNone(SessionOperation.finished(self.finish()).result.auth_source)
        with self.assertRaises(WireError):
            self.finish(auth_source="oauth_token")

    def test_session_result_restores_an_older_pickle(self):
        result = SessionOperation.finished(self.finish(auth_source="subscription")).result
        self.assertEqual(pickle.loads(pickle.dumps(result)), result)
        older = object.__new__(SessionResult)
        older.__setstate__([getattr(result, name.name) for name in fields(result)][:-1])
        self.assertEqual(older, replace(result, auth_source=None))

    def test_turn_events_restore_an_older_pickle(self):
        event = public_event({"kind": "turn_finished", "session_ref": "s1", "provider": "claude", "sequence": 1,
                              "turn_id": "t1", "data": {"outcome": "completed", "error": None,
                                                        "follows_turn_id": "t0"}})
        self.assertEqual(pickle.loads(pickle.dumps(event)), event)
        older = object.__new__(type(event))
        older.__setstate__(event.__getstate__()[:-1])
        self.assertEqual(older, replace(event, follows_turn_id=None))

    def test_run_output_error_is_invalid_in_a_session(self):
        decoder = SessionFrames("s1", "claude")
        decoder.accept(_HELLO)
        with self.assertRaises(WireError) as error:
            decoder.accept(
                b'{"type":"finished","session":{"session_ref":"s1","provider":"claude",'
                b'"status":"failed","error":{"code":"output_invalid","message":"Synthetic."},'
                b'"native_session_id":null}}'
            )
        self.assertEqual(error.exception.code, "core_error")

    def test_configured_barrier_only_allows_configured_run_errors(self):
        for configured_run, code, accepted in (
            (True, "unknown_model_family", True),
            (True, "limit_unsupported", True),
            (True, "output_invalid", False),
            (True, "turn_active", False),
            (False, "unknown_model_family", False),
        ):
            with self.subTest(configured_run=configured_run, code=code):
                decoder = SessionFrames("s1", "claude", configured_run=configured_run)
                decoder.accept(_HELLO)
                frame = json.dumps({
                    "type": "commands_done", "session_ref": "s1", "provider": "claude",
                    "last_sequence": 0, "ordinary_count": 0, "close_id": None,
                    "status": "failed", "error_code": code,
                }).encode()
                if accepted:
                    self.assertEqual(decoder.accept(frame)["error_code"], code)
                else:
                    with self.assertRaises(WireError):
                        decoder.accept(frame)

    def test_session_modules_have_no_provider_literals(self):
        names = "|".join(sorted(_protocol_tables.PROVIDERS))
        modules = sorted([*_MODULES.glob("_session*.py"), _MODULES / "_codec/session.py"])
        self.assertGreaterEqual(len(modules), 2)
        for module in modules:
            with self.subTest(module=module.name):
                self.assertNotRegex(module.read_text("utf-8"), re.compile(rf"\b({names})\b", re.I))

    def test_shared_client_and_transport_have_no_provider_literals(self):
        for name in ("_client.py", *_TRANSPORT_MODULES):
            with self.subTest(module=name):
                self.assertEqual(provider_literals((_MODULES / name).read_text("utf-8")), [])

    def test_shared_guard_detects_branches_in_each_session_path(self):
        for name, anchor, provider in (
            ("_client.py", "        await session._open()", "claude"),
            ("_transport/handshake.py", "        self._send_request(budget)", "codex"),
        ):
            with self.subTest(module=name):
                source = (_MODULES / name).read_text("utf-8")
                self.assertIn(anchor, source)
                mutated = source.replace(anchor, f"        if provider == {provider!r}:\n            return\n{anchor}")
                self.assertEqual([value for _, value in provider_literals(mutated)], [provider])

    def test_shared_provider_model_and_effort_fields_and_errors(self):
        run = RunRequest("claude", "/work", Prompt.text("test"))
        session = SessionRequest("claude", "/work", workspace_trusted=True)
        for field in ("provider", "model", "effort"):
            with self.subTest(field=field):
                run_field = next(item for item in fields(run) if item.name == field)
                session_field = next(item for item in fields(session) if item.name == field)
                self.assertIs(run_field, session_field)
                errors = []
                for encode, request in ((encode_run, run), (encode_open_session, session)):
                    with self.assertRaises(WireError) as error:
                        encode("r1", replace(request, **{field: 10}))
                    errors.append((error.exception.code, error.exception.message))
                self.assertEqual(errors[0], errors[1])

        for provider in _protocol_tables.PROVIDERS:
            settings = {"provider": provider, "model": "chosen-model", "effort": "chosen-effort"}
            for encode, request in ((encode_run, run), (encode_open_session, session)):
                frame = json.loads(encode("r1", replace(request, **settings)))
                self.assertEqual({key: frame[key] for key in settings}, settings)
        self.assertIsNone(run.model)
        self.assertIsNone(run.effort)
        self.assertIsNone(session.model)
        self.assertIsNone(session.effort)

    def test_session_options_validate_wire_shape(self):
        request = SessionRequest("claude", Path("work"), workspace_trusted=True)
        invalid = (
            {"permissions": "prompt_only"}, {"workspace_trusted": 1}, {"trust_workspace": "true"},
            {"acknowledge_unrestricted": 1},
            {"approval_mode": "ask now"}, {"resume_session_id": "ABCDEF00-0000-0000-0000-000000000000"},
            {"title": ""}, {"env_passthrough": "NAME"}, {"env_passthrough": ("*",)},
            {"env_passthrough": ("NAME", "NAME")}, {"env_passthrough": ("NAME=x",)},
            {"env_passthrough": tuple(f"VAR_{i}" for i in range(65))},
            {"startup_timeout_seconds": float("inf")}, {"idle_close_seconds": 0},
            {"turn_deadline_seconds": True}, {"approval_timeout_seconds": float("nan")},
            {"session": None}, {"session": "local"}, {"session": "ephemeral", "title": "temporary"},
            {"session": "ephemeral", "resume_session_id": "abcdef00-0000-0000-0000-000000000000"},
        )
        for options in invalid:
            with self.subTest(options=options):
                self.assertEqual(chat_refusal(replace(request, **options)).code, "invalid_request")
        frame = json.loads(encode_open_session("s1", request))
        self.assertEqual(frame["cwd"], "work")
        self.assertTrue(frame["workspace_trusted"])
        self.assertEqual(frame["approval_mode"], "ask")
        self.assertEqual(frame["permissions"], "user_cli")
        self.assertNotIn("trust_workspace", frame)
        self.assertNotIn("session", frame)
        ephemeral = json.loads(encode_open_session("s1", replace(request, session="ephemeral")))
        self.assertEqual(ephemeral["session"], "ephemeral")

    def test_extension_members_are_skipped_even_before_discriminators(self):
        decoder = SessionFrames("s1", "claude")
        decoder.accept(_HELLO)
        deep = "[" * 1500 + "0" + "]" * 1500
        raw = (
            '{"data":{"text":"ok","extension":' + deep + ',"count":"unknown here"},'
            '"turn_id":"t1","kind":"answer_delta","session_ref":"s1",'
            '"provider":"claude","sequence":1,"type":"session_event","ext":' + deep + '}'
        )
        self.assertEqual(decoder.accept(raw.encode())["data"], {"text": "ok"})

    def test_structured_tool_input_preserves_opaque_members_and_precise_numbers(self):
        decoder = SessionFrames("s1", "claude")
        decoder.accept(_HELLO)
        event = decoder.accept(
            b'{"type":"session_event","session_ref":"s1","provider":"claude","sequence":1,'
            b'"kind":"tool_call","turn_id":"t1","data":{"call_id":"k1","tool":"test",'
            b'"category":"other","status":"completed","input":{"extension":[0.100000000000000000001]}}}'
        )
        self.assertEqual(event["data"]["input"], {"extension": [Decimal("0.100000000000000000001")]})

    def test_opaque_json_builds_mixed_containers_below_the_byte_cap_at_depth_1500(self):
        depth = 1500
        decoder = SessionFrames("s1", "claude")
        decoder.accept(_HELLO)
        event = decoder.accept(
            b'{"type":"session_event","session_ref":"s1","provider":"claude","sequence":1,'
            b'"kind":"tool_call","turn_id":"t1","data":{"call_id":"k1","tool":"test",'
            b'"category":"other","status":"completed","input":'
            + b'{"key":[' * depth + b'0.100000000000000000001' + b']}' * depth + b'}}'
        )
        member = event["data"]["input"]
        for _ in range(depth):
            member = member["key"][0]
        self.assertEqual(member, Decimal("0.100000000000000000001"))

    def test_usage_error_omits_untrusted_member_names(self):
        decoder = SessionFrames("s1", "claude")
        decoder.accept(_HELLO)
        with self.assertRaises(WireError) as error:
            decoder.accept(
                b'{"type":"session_event","session_ref":"s1","provider":"claude","sequence":1,'
                b'"kind":"usage","turn_id":null,"data":{"usage":{"opaque-name":false}}}'
            )
        self.assertEqual(error.exception.code, "core_error")
        self.assertNotIn("opaque-name", error.exception.message)

    def test_session_handshake_requires_interactive(self):
        for line, code in (
            (b'{"type":"hello","protocol":1,"core_version":"0.4.0"}', "core_error"),
            (_HELLO.replace(b'"protocol":1', b'"protocol":2'), "core_error"),
        ):
            with self.subTest(line=line), self.assertRaises(WireError) as error:
                SessionFrames("s1", "claude").accept(line)
            self.assertEqual(error.exception.code, code)

    def test_cancel_reuses_the_common_frame(self):
        self.assertEqual(encode_command("cancel"), b'{"type":"cancel"}\n')

    def test_unknown_command_extension_does_not_replace_a_known_field(self):
        self.assertEqual(
            encode_command("set_mode", "c1", approval_mode="future-mode", kind="extension"),
            b'{"type":"set_mode","command_id":"c1","approval_mode":"future-mode"}\n',
        )

    def test_every_event_kind_has_a_data_table(self):
        from agent_subprocess._codec.session import _DATA

        self.assertEqual(set(_DATA), _protocol_tables.SESSION_EVENT_KINDS)
