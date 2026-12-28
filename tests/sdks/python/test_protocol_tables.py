"""The generated wire tables match src/protocol/schema (SI2 drift test)."""

import importlib.util
import json
import shutil
import tempfile
import unittest
from contextlib import redirect_stderr
from copy import deepcopy
from io import StringIO
from pathlib import Path
from unittest.mock import patch

from _repository import CORE_FEATURES, CURRENT
from _policy_cells import CODEX_OPEN, CODEX_REASON, close_codex, load_generator

from agent_subprocess import _protocol_tables
from agent_subprocess._codec.session import SessionFrames
from agent_subprocess._codec.errors import WireError

generator = load_generator()


class ProtocolTablesTest(unittest.TestCase):
    def test_hello_requires_every_release_feature_but_event_credit(self):
        """One named exception until B5; nothing else may drop out unseen."""
        self.assertEqual(_protocol_tables.REQUIRED_FEATURES,
                         tuple(name for name in CORE_FEATURES["release"] if name != "interactive_event_credit"))
        self.assertIn("settings_check", _protocol_tables.REQUIRED_FEATURES)

    def test_the_packaged_tables_equal_the_schemas(self):
        self.assertEqual(generator.main(["check"]), 0)

    def test_interactive_policy_evidence_requires_the_qualified_shape_and_status(self):
        evidence = json.loads(generator.RUN_EVIDENCE.read_text())
        row = dict(feature="approval_policy", operation="interactive", provider="codex",
                   os="linux", mode="ask", retention="ephemeral", policy="auto_deny",
                   status="PASS", enabled=True, receipt="Fixture manual and automatic evidence")
        key = ("interactive", "codex", "linux", "ask", "ephemeral", "auto_deny")
        baseline = [entry for entry in evidence["policy_routes"]
                    if tuple(entry[name] for name in ("operation", "provider", "os", "mode", "retention", "policy")) != key]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "evidence.json"
            with patch.object(generator, "RUN_EVIDENCE", path):
                for entry in (row, dict(row, status="PROVISIONAL", enabled=False)):
                    evidence["policy_routes"] = [*baseline, entry]
                    path.write_text(json.dumps(evidence), encoding="utf-8")
                    self.assertEqual(key in generator.policy_evidence(), entry["enabled"])
                for entry in (dict(row, mode="plan"), dict(row, retention="persistent"),
                              dict(row, policy="auto_approve"), dict(row, status="PROVISIONAL"),
                              {name: value for name, value in row.items() if name not in ("status", "enabled")}):
                    with self.subTest(entry=entry), self.assertRaises(ValueError):
                        evidence["policy_routes"] = [*baseline, entry]
                        path.write_text(json.dumps(evidence), encoding="utf-8")
                        generator.policy_evidence()

    def test_image_routes_need_their_own_receipt(self):
        def row(provider, **changes):
            return {"feature": "image_input", "provider": provider, "os": "linux", "permissions": "prompt_only",
                    "retention": "ephemeral", "window": "", "minimum": "1.2.3",
                    "receipt": "fixture receipt", **changes}

        def routes(entry):
            path.write_text(json.dumps({"admission_routes": [entry]}), encoding="utf-8")
            return generator.admission_routes()

        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "evidence.json"
            with patch.object(generator, "RUN_EVIDENCE", path):
                key = ("linux", "prompt_only", "ephemeral", "", (1, 2, 3))
                self.assertEqual(routes(row("codex")), (("image_input", "codex", *key),))
                self.assertEqual(routes(row("claude")), (("image_input", "claude", *key),))
                for entry in (row("codex", receipt=None), row("codex", feature="usage_headroom_with_images")):
                    with self.subTest(entry=entry), self.assertRaises(ValueError):
                        routes(entry)

    def test_macos_installer_routes_require_unique_providers_with_receipts(self):
        row = {"provider": "codex", "receipt": "fixture receipt"}
        evidence = json.loads(generator.RUN_EVIDENCE.read_text())
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "evidence.json"
            with patch.object(generator, "RUN_EVIDENCE", path):
                evidence["macos_installer_routes"] = [row]
                path.write_text(json.dumps(evidence))
                self.assertEqual(generator.macos_installer_routes(), ("codex",))
                for rows in (None, [{}], [row, row], [{**row, "provider": "other"}],
                             [{**row, "receipt": None}], [{**row, "receipt": " "}]):
                    with self.subTest(rows=rows), self.assertRaises(ValueError):
                        evidence["macos_installer_routes"] = rows
                        path.write_text(json.dumps(evidence))
                        generator.macos_installer_routes()

    def test_disabled_policy_reasons_are_closed_and_generated_for_both_languages(self):
        rows = generator.policy_tables()[1]
        namespace = {}
        data = generator.tables()
        exec(generator.render_python(data), namespace)
        rust = generator.render_rust(data)
        self.assertEqual({row[:6] for row in rows}, {
            ('run', 'codex', os_name, 'ask', 'ephemeral', 'auto_approve')
            for os_name in ('darwin', 'linux', 'win32') if os_name not in CODEX_OPEN})
        self.assertEqual(namespace["POLICY_DISABLED"], _protocol_tables.POLICY_DISABLED)
        for row in rows:
            self.assertEqual(namespace["POLICY_DISABLED"][row[:6]], row[6])
            self.assertIn("(" + ", ".join(map(generator.rust_str, row)) + ")", rust)
        original = close_codex(json.loads(generator.RUN_EVIDENCE.read_text()))
        for mutation in ("missing", "unknown", "wrong_provider", "enabled", "duplicate"):
            changed = deepcopy(original)
            row = next(r for r in changed["policy_routes"] if r["policy"] == "auto_approve" and r["provider"] == "codex")
            if mutation == "missing":
                del row["qualified_reason"]
            elif mutation == "unknown":
                row["qualified_reason"] = "unreviewed explanation"
            elif mutation == "wrong_provider":
                row["qualified_reason"] = (CODEX_REASON if row["provider"] == "claude"
                                           else "file-tool scope qualification incomplete")
            elif mutation == "enabled":
                row.update(enabled=True, status="PASS")
            else:
                changed["policy_routes"].append(deepcopy(row))
            with self.subTest(mutation=mutation), tempfile.TemporaryDirectory() as directory:
                evidence = Path(directory) / "evidence.json"
                evidence.write_text(json.dumps(changed))
                with patch.object(generator, "RUN_EVIDENCE", evidence), self.assertRaises(ValueError):
                    generator.policy_tables()

    def test_a_frame_table_is_refused_without_the_annotation_it_needs(self):
        integer = {"type": "integer", "minimum": 0}
        walker = generator.frames_writer.Walker(generator.load)
        with self.assertRaisesRegex(ValueError, "x-integer"):
            walker.field("hello", integer)
        finished = deepcopy(generator.load("finished"))
        del finished["oneOf"][-1]["x-table"]
        walker = generator.frames_writer.Walker(lambda name: finished if name == "finished" else generator.load(name))
        with self.assertRaisesRegex(ValueError, "x-table"):
            generator.frames_writer.finished(walker)

    def test_every_frame_annotation_counts(self):
        changes = {
            "x-integer": lambda value: "token", "x-payload": lambda value: "plain",
            "x-check": lambda value: "is_str", "x-unique": lambda value: not value,
            "x-unique-items": lambda value: not value, "x-distinct": lambda value: not value,
            "x-closed": lambda value: not value, "x-forbidden": lambda value: False,
            "x-max-bytes": lambda value: "other_bytes", "x-frame": lambda value: {"type": "boolean"},
            "x-codes": lambda value: {}, "x-inventory": lambda value: {"forbidden": []},
            "x-names": lambda value: ["sample"], "x-table": lambda value: "SAMPLE",
        }
        self.assertEqual(set(changes), set(generator.frames_writer.annotations.FRAME_ANNOTATIONS))

        def mutated(node, name, mutate):
            if isinstance(node, list):
                return [mutated(item, name, mutate) for item in node]
            if not isinstance(node, dict):
                return node
            members = [(key, mutated(value, name, mutate)) for key, value in node.items()]
            return dict(mutate(key, value) if key == name else (key, value) for key, value in members)

        original = generator.render_frames({})
        for name, change in changes.items():
            for how, mutate in (("changed", lambda key, value: (key, change(value))),
                                ("misspelled", lambda key, value: (key + "s", value))):
                with self.subTest(annotation=name, how=how), patch.object(
                        generator, "load",
                        lambda stem, load=generator.load: mutated(load(stem), name, mutate)):
                    try:
                        self.assertNotEqual(generator.render_frames({}), original)
                    except ValueError:
                        pass

    def test_a_constraint_the_tables_do_not_translate_is_refused(self):
        walker = generator.frames_writer.Walker(generator.load)
        for node in (
            {"type": "string", "minLength": 2}, {"type": "string", "format": "uri", "maxProperties": 1},
            {"type": "integer", "minimum": 0, "multipleOf": 2, "x-integer": "whole"},
            {"type": "number", "minimum": 0}, {"type": "object", "maxProperties": 2},
            {"enum": ["a"], "maxLength": 1}, {"type": "object", "x-payload": "json", "maxProperties": 1},
            {"type": "string", "maxLength": 8, "x-check": "is_nonempty_str"},
            {"type": "string", "minLength": 1, "maxLength": 8, "x-check": "prompt_text"},
            {"type": "string", "minLength": 1, "x-check": "executable_path"},
        ):
            with self.subTest(node=node), self.assertRaises(ValueError):
                walker.field("hello", node)

    def test_a_new_operation_needs_a_schema_change_only(self):
        finished = deepcopy(generator.load("finished"))
        finished["oneOf"].append({
            "x-table": "SAMPLE", "required": ["type", "sample"],
            "properties": {"sample": {"type": "object", "required": ["count"], "properties": {
                "count": {"type": "integer", "minimum": 0, "x-integer": "whole"}}}},
        })
        with patch.object(generator, "load", lambda name, load=generator.load: (
                finished if name == "finished" else load(name))):
            namespace = {"__package__": "agent_subprocess"}
            exec(generator.render_frames({}), namespace)
        table = namespace["SAMPLE_FINISHED"]
        self.assertTrue(table["sample"].inner["count"].check(0))
        self.assertFalse(table["result"].check({}))
        self.assertFalse(namespace["RUN_FINISHED"]["sample"].check({}))

    def test_a_stale_table_fails_the_check(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            targets = {name: root / path.relative_to(generator.ROOT) for name, path in generator.TARGETS.items()}
            script = Path(generator.__file__)
            for path in set(generator.INPUTS) | set(generator.TARGETS.values()) | set(generator.SCRIPTS):
                copied = root / path.relative_to(generator.ROOT)
                copied.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(path, copied)
            stale = targets["python"]
            stale.write_text(stale.read_text(encoding="utf-8").replace('"plan_accepted"', '"plan_done"'), encoding="utf-8")
            spec = importlib.util.spec_from_file_location("copied_generator", root / script.relative_to(generator.ROOT))
            copied_generator = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(copied_generator)
            with redirect_stderr(StringIO()) as error:
                self.assertEqual(copied_generator.main(["check"]), 1)
                self.assertIn("_protocol_tables.py", error.getvalue())
                self.assertEqual(copied_generator.main(["write"]), 0)
                self.assertEqual(copied_generator.main(["check"]), 0)

    def test_the_tables_carry_the_interactive_values(self):
        self.assertIn("plan_accepted", _protocol_tables.TURN_OUTCOMES)
        self.assertIn("awaiting_attestation", _protocol_tables.SESSION_STATES)
        self.assertIn("events_discarded", _protocol_tables.NOTICE_REASONS)
        self.assertEqual(_protocol_tables.SDK_NOTICE_REASONS, {"stream_truncated"})
        self.assertEqual(_protocol_tables.SDK_ERROR_CODES, {"consumer_stalled"})
        self.assertIn("workspace_untrusted", _protocol_tables.ERROR_REASONS)
        self.assertEqual(_protocol_tables.ERROR_REASONS_BY_CODE["permission_denied"], {"unrestricted_ack_required"})
        self.assertEqual(_protocol_tables.DROPPABLE, {
            ("answer_delta", None), ("tool_call", "updated"), ("approval_review_started", None),
        })
        for kind, status in _protocol_tables.DROPPABLE:
            self.assertIn(kind, _protocol_tables.SESSION_EVENT_KINDS)
            self.assertTrue(status is None or status in _protocol_tables.TOOL_STATUSES)

    def test_every_closed_enum_of_a_session_frame_has_a_table(self):
        reachable = generator.closed_enums("session-event") | generator.closed_enums("common", "/$defs/session_result")
        tabled = {(schema, path) for _, schema, path in generator.ENUMS}
        self.assertEqual(reachable - tabled, set())
        self.assertIn(("session-event", "/$defs/approval_action/properties/changes/items/properties/kind"), reachable)

    def test_regeneration_applies_changed_complete_preview_requirements(self):
        event = (
            b'{"type":"session_event","session_ref":"s1","provider":"claude","sequence":1,'
            b'"kind":"approval_request","turn_id":"t1","data":{"request_id":"a1","kind":"tool",'
            b'"decisions":["allow"],"preview_complete":true,"action":{"tool":"test","input":{}}}}'
        )
        decoder = SessionFrames("s1", "claude")
        decoder.accept(json.dumps({"type": "hello", "protocol": 1, "core_version": "0.5.0", "features": CURRENT}).encode())
        with self.assertRaises(WireError) as error:
            decoder.accept(event)
        self.assertEqual(error.exception.code, "core_error")

        schema = deepcopy(generator.load("session-event"))
        rules = schema["$defs"]["approval"]["allOf"]
        rule = next(rule for rule in rules if rule["if"]["properties"] == {
            "kind": {"const": "tool"}, "preview_complete": {"const": True},
        })
        rule["then"]["properties"]["action"]["required"].remove("paths")
        load_original = generator.load
        with patch.object(generator, "load", side_effect=lambda name: (
            schema if name == "session-event" else load_original(name)
        )):
            generated = {}
            exec(generator.render_python(generator.tables()), generated)
        with patch.object(_protocol_tables, "APPROVAL_REQUIRED_ACTION", generated["APPROVAL_REQUIRED_ACTION"]):
            self.assertEqual(decoder.accept(event)["data"]["action"], {"tool": "test", "input": {}})

    def test_session_codes_extend_the_run_codes(self):
        self.assertEqual(_protocol_tables.PROVIDERS, {"codex", "claude"})
        self.assertFalse(_protocol_tables.SESSION_ERROR_CODES & _protocol_tables.ERROR_CODES)
        self.assertIn("session_closing", _protocol_tables.SESSION_ERROR_CODES)
        self.assertEqual(_protocol_tables.PLAN_EXIT_MODES, {"ask", "accept_edits"})

    def test_sdk_only_values_never_come_from_the_core(self):
        self.assertFalse(_protocol_tables.SDK_ERROR_CODES & (_protocol_tables.ERROR_CODES | _protocol_tables.SESSION_ERROR_CODES))
        self.assertFalse(_protocol_tables.SDK_NOTICE_REASONS & _protocol_tables.NOTICE_REASONS)


if __name__ == "__main__":
    unittest.main()
