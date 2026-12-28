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
from _description import Description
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

    def test_every_frame_annotation_counts_at_every_place(self):
        changes = {
            "x-integer": lambda value: "token" if value != "token" else "whole",
            "x-payload": lambda value: "plain" if value != "plain" else "json",
            "x-check": lambda value: "is_str" if value != "is_str" else "text_map",
            "x-unique": lambda value: not value, "x-unique-items": lambda value: not value,
            "x-distinct": lambda value: not value, "x-closed": lambda value: not value,
            "x-forbidden": lambda value: 1, "x-max-bytes": lambda value: "other_bytes",
            "x-frame": lambda value: {"type": "boolean"}, "x-codes": lambda value: {},
            "x-inventory": lambda value: {"forbidden": []}, "x-names": lambda value: ["sample"],
            "x-table": lambda value: "SAMPLE",
        }
        self.assertEqual(set(changes), set(generator.frames_writer.schema_rules.FRAME_ANNOTATIONS))
        schemas = {path.name.removesuffix(".schema.json"): generator.load(path.name.removesuffix(".schema.json"))
                   for path in generator.SCHEMAS.glob("*.schema.json")}
        places = [(stem, path, name) for stem, schema in schemas.items()
                  for path, node in self.nodes(schema) for name in node if name in changes]
        self.assertEqual({name for _, _, name in places}, set(changes))
        original = generator.render_frames({})
        for stem, path, name in places:
            for how in ("changed", "misspelled"):
                schema = deepcopy(schemas[stem])
                node = self.node_at(schema, path)
                value = node.pop(name)
                node[name if how == "changed" else name + "s"] = changes[name](value) if how == "changed" else value
                with self.subTest(place=(stem, *path, name), how=how), patch.object(
                        generator, "load", lambda other: schema if other == stem else schemas[other]):
                    try:
                        self.assertNotEqual(generator.render_frames({}), original)
                    except ValueError:
                        pass

    def nodes(self, node, path=()):
        """Every object of a schema, with its path."""
        if isinstance(node, dict):
            yield path, node
        for key, value in node.items() if isinstance(node, dict) else enumerate(node) if isinstance(node, list) else ():
            yield from self.nodes(value, (*path, key))

    def test_the_inventory_rules_an_sdk_applies_are_described(self):
        description = Description(generator.describe_frames())
        setup = "https://developers.openai.com/codex/cli/"
        offered = {"reason": None, "source": "https://chatgpt.com/codex/install.sh", "setup_url": setup, "remedy": None}
        for facts, admitted in (
            (offered, True),
            ({**offered, "reason": "unsafe_home", "source": None}, True),
            ({**offered, "source": None}, False),  # nothing to offer and no reason why
            ({**offered, "source": "https://claude.ai/install.sh"}, False),  # another provider's
        ):
            with self.subTest(facts=facts):
                self.assertIs(description.table("INSTALLER_CODEX", facts), admitted)
        self.assertEqual(_protocol_tables.INVENTORY_OPERATION_FACTS,
                         (("auth", "install_cli"), ("auth", "gui_sign_in")))
        self.assertEqual(_protocol_tables.PUBLIC_AUTH_REASONS, ("cli_too_old",))

    def described(self, stem: str, change):
        """The frame description of the schemas, with `change` applied to a copy of one."""
        schema = deepcopy(generator.load(stem))
        change(schema)
        load = generator.load
        with patch.object(generator, "load", lambda other: schema if other == stem else load(other)):
            return generator.describe_frames()

    def test_no_constraint_of_a_frame_is_dropped(self):
        branch = lambda schema: schema["oneOf"][0]
        payload = ("$defs", "provider_info", "properties", "operation_facts_v1")
        cases = (
            ("finished", lambda schema: schema.update(required=["type"])),
            ("session-command", lambda schema: schema.update(**{"not": {"required": ["x"]}})),
            ("session-command", lambda schema: branch(schema)["required"].append("undeclared")),
            ("commands-done", lambda schema: schema["required"].append("undeclared")),
            ("common", lambda schema: self.node_at(schema, payload).update(allOf=[{"required": ["auth"]}])),
        )
        for stem, change in cases:
            with self.subTest(stem=stem), self.assertRaises(ValueError):
                self.described(stem, change)

    def test_a_condition_in_the_data_of_a_session_event_stays_a_rule(self):
        only_kind = {"if": {"properties": {"kind": {"const": "session"}}},
                     "then": {"properties": {"data": {"$ref": "common.schema.json#/$defs/wire_id"}}}}
        tables = self.described("session-event", lambda schema: schema["$defs"]["session"].update(allOf=[only_kind]))
        self.assertEqual([rule.kind for rule in tables["SESSION_DATA"].tables["session"].rules], ["if"])

    def test_the_excluded_errors_of_an_inventory_entry_come_from_the_schema(self):
        def change(schema):
            excluded = schema["$defs"]["provider_info"]["properties"]["error"]["not"]
            excluded["anyOf"].append({"required": ["message"]})

        description = Description(self.described("common", change))
        entry = {"provider": "codex", "executable": None, "version": None, "compatible": False,
                 "auth_status": "unknown", "plan": None, "limits": [], "usage_status": "not_requested",
                 "error": {"code": "cli_missing", "message": "m"}}
        self.assertFalse(description.table("PROVIDER_INFO", entry))
        self.assertTrue(Description(generator.describe_frames()).table("PROVIDER_INFO", entry))

    def test_every_hand_checked_limit_comes_from_the_schema(self):
        common = generator.load("common")
        limits = common["x-limits"]
        images = generator.load("run")["properties"]["images"]
        self.assertEqual(images["maxItems"], limits["images"])
        self.assertEqual(images["items"]["properties"]["data"]["maxLength"], (limits["image_bytes"] + 2) // 3 * 4)
        changed = deepcopy(common)
        changed["x-limits"] = {name: value + 1 for name, value in limits.items()}
        changed["x-usage-window-minutes"] = {"session": 1, "weekly": 2}
        load = generator.load
        with patch.object(generator, "load", lambda stem: changed if stem == "common" else load(stem)):
            python, core = generator.render_python(generator.tables()), generator.RENDERERS["rust_limits"](generator.tables())
        self.assertIn(f"MAX_TAGS_BYTES = {limits['tags_bytes'] + 1}", python)
        self.assertIn("USAGE_WINDOW_MINUTES = {'session': 1, 'weekly': 2}", python)
        self.assertIn(f"const IMAGES: usize = {limits['images'] + 1};", core)
        self.assertIn("const WEEKLY_WINDOW_MINUTES: u32 = 2;", core)

    def test_the_kinds_a_queue_keeps_and_the_literal_model_come_from_the_schemas(self):
        self.assertEqual(_protocol_tables.IDENTITY_KINDS, {"session"})
        self.assertLess(_protocol_tables.IDENTITY_KINDS, _protocol_tables.PROTECTED_KINDS)
        tables = generator.RENDERERS["csharp_tables"](generator.tables())
        self.assertIn('public const string Feature = "settings_check";', tables)
        common = deepcopy(generator.load("common"))
        common["x-literal-model"]["feature"] = "unknown"
        load = generator.load
        with patch.object(generator, "load", lambda stem: common if stem == "common" else load(stem)), \
                self.assertRaises(ValueError):
            generator.RENDERERS["csharp_tables"](generator.tables())

    def node_at(self, schema, path):
        for key in path:
            schema = schema[key]
        return schema

    def test_a_constraint_the_tables_do_not_translate_is_refused(self):
        rules = generator.frames_writer.schema_rules
        # One real node of each kind, and the two places a specialized builder reads.
        kinds = {
            "object": lambda node: node.get("type") == "object", "array": lambda node: node.get("type") == "array",
            "string": lambda node: node.get("type") == "string", "integer": lambda node: node.get("type") == "integer",
            "number": lambda node: node.get("type") == "number", "boolean": lambda node: node.get("type") == "boolean",
            "check": lambda node: "x-check" in node, "payload": lambda node: "x-payload" in node,
            "bytes": lambda node: "x-max-bytes" in node,
        }
        common = generator.load("common")
        places = {kind: next((stem, path) for stem in rules.FRAME_SCHEMAS
                             for path, node in self.nodes(generator.load(stem))
                             if fits(node) and "/".join((stem, *map(str, path))) not in rules.SPECIAL)
                  for kind, fits in kinds.items()}
        places |= {"status row": ("status", ("$defs", "row")),
                   "status features": ("status", ("properties", "features"))}
        for kind, (stem, path) in places.items():
            schema = deepcopy(generator.load(stem))
            self.node_at(schema, path)["multipleOf"] = 2
            with self.subTest(kind=kind), self.assertRaisesRegex(ValueError, "multipleOf"):
                rules.check_schemas(lambda name: schema if name == stem else common, [stem])
        for node in ({"type": "integer", "x-integer": 1}, {"x-forbidden": 1}, {"x-droppable": {"x-uniqe": True}},
                     {"type": "string", "minLength": 1, "x-check": "executable_path"},
                     {"oneOf": [{"x-table": "A"}, {"x-table": "A"}]}):
            with self.subTest(node=node), self.assertRaises(ValueError):
                rules.check_schemas(lambda name: node if name == "hello" else common, ["hello"])

    def test_a_constraint_beside_a_reference_is_checked_with_the_referred_node(self):
        rules = generator.frames_writer.schema_rules
        common = deepcopy(generator.load("common"))
        common["$defs"]["run_usage"]["properties"]["turns"]["exclusiveMinimum"] = 0
        with self.assertRaisesRegex(ValueError, "exclusiveMinimum"):
            rules.check_schemas(lambda _: common, ["common"])

    def test_a_new_operation_needs_a_schema_change_only(self):
        finished = deepcopy(generator.load("finished"))
        for branch in finished["oneOf"]:
            if "not" in branch:
                branch["not"]["anyOf"].append({"required": ["sample"]})
        finished["oneOf"].append({
            "x-table": "SAMPLE", "required": ["type", "sample"], "additionalProperties": False,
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

    def test_constraints_across_members_reach_the_description_and_the_csharp_tables(self):
        described = generator.describe_frames()
        rule = generator.frames_writer.rules.Rule
        approval = described["SESSION_DATA"].tables["approval_request"]
        grant = rule("if", (
            rule("member", ("decisions", rule("all", (
                rule("is", ("array",)), rule("contains", (rule("in", ("allow_for_session",)),)))))),
            rule("member", ("action", rule("requires", ("rule",)))), rule("all")))
        self.assertIn(grant.args[1], [each.args[1] for each in approval.rules if each.kind == "if"])
        source = generator.RENDERERS["csharp_frames"]({})
        for decision in ("allow_for_session", "accept_for_session", "grant_root", "preview_complete"):
            self.assertIn(json.dumps(decision), source)
        # A keyword that no rule stands for must not be dropped.
        changed = deepcopy(generator.load("session-event"))
        changed["$defs"]["notice"]["allOf"][0]["then"]["multipleOf"] = 1
        with patch.object(generator, "load", lambda name, load=generator.load: (
                changed if name == "session-event" else load(name))), self.assertRaisesRegex(ValueError, "multipleOf"):
            generator.describe_frames()

    def test_a_successful_run_with_a_null_error_needs_no_failure_member(self):
        """A condition on the members of `error` holds only for an object."""
        description = Description(generator.describe_frames())
        result = {"run_id": "r1", "provider": "claude", "status": "succeeded", "text": "x", "error": None}
        frame = {"type": "finished", "result": result}
        self.assertTrue(description.table("RUN_FINISHED", frame))
        frame["result"] = {**result, "status": "failed", "text": None,
                           "error": {"code": "usage_headroom", "message": "x"}}
        self.assertFalse(description.table("RUN_FINISHED", frame))  # no usage readings

    def test_a_structure_whose_constraints_would_be_dropped_is_refused(self):
        session = generator.load("session-event")
        other_shape, own_value = deepcopy(session), deepcopy(session)
        other_shape["allOf"][0]["then"]["required"] = ["turn_id"]
        own_value["$defs"]["approval_request_id"]["pattern"] = "^a$"
        walker = generator.frames_writer.Walker(generator.load)
        # A variant that states more than which `data` it takes becomes a rule.
        self.assertFalse(generator.frames_writer.rules.variant(other_shape["allOf"][0]))
        self.assertTrue(generator.frames_writer.rules.variant(session["allOf"][0]))
        with self.assertRaisesRegex(ValueError, "do not join pattern"):
            walker.resolve("session-event", {"$ref": "common.schema.json#/$defs/wire_id", "pattern": "^a$"})

    def test_overlapping_constraints_are_kept_or_refused(self):
        generator.describe_frames()  # puts the writers on the import path
        from protocol_writers.schema_fields import merged_node

        referred = {"type": ["string", "null"], "format": "date-time"}
        self.assertEqual(merged_node(referred, {"type": "string"}), {"type": "string", "format": "date-time"})
        for own in ({"type": "integer"}, {"format": "uri"}):
            with self.assertRaisesRegex(ValueError, "do not join"):
                merged_node(referred, own)
        nested = [{"properties": {"a": {"allOf": [{"required": [name]}]}}} for name in ("b", "c")]
        self.assertEqual(merged_node(*nested)["properties"]["a"]["allOf"], [{"required": ["b"]}, {"required": ["c"]}])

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
