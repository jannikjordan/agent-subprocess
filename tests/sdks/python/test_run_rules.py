"""The shared run-mode rule table and generator, and the core's alternatives."""

import importlib.util
import itertools
import json
import re
import tempfile
import unittest
from copy import deepcopy
from pathlib import Path
from unittest.mock import patch

from _repository import REPOSITORY, host_os

from agent_subprocess import _protocol_tables, Prompt, ReportSpec, ReportType, RunRequest, RunSettingError
from _asking import preflight

SPEC = importlib.util.spec_from_file_location("gen_protocol_tables", REPOSITORY / "scripts" / "checks" / "gen_protocol_tables.py")
generator = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(generator)

# Written by hand; the core's tests repeat the same literals.
SCHEMA_FRESH = (
    'For structured output (output_schema), use permissions="prompt_only", workspace_trusted=False, session="ephemeral", '
    "omit resume_session_id, keep output_schema, omit reports, answer_deltas=False, omit approval_policy, omit approval_timeout_seconds."
)
REPORTS_FRESH = (
    'For task reports (reports), use permissions="prompt_only", workspace_trusted=False, session="ephemeral", '
    "omit resume_session_id, omit output_schema, keep reports, answer_deltas=False, omit approval_policy, omit approval_timeout_seconds."
)
FEATURES = tuple(feature["name"] for feature in _protocol_tables.RUN_FEATURES)
DOMAINS = {
    "provider": ("claude", "codex"),
    "os": ("darwin", "linux", "win32"),
    "permissions": ("prompt_only", "workspace_read", "user_cli"),
    "retention": ("ephemeral", "persistent", "resume"),
}


def verified(feature, provider, os_name, permissions, retention="ephemeral"):
    """Whether the packaged evidence has a receipt for the route."""
    route = (provider, os_name, permissions, retention)
    return (feature, *route) in _protocol_tables.RUN_EVIDENCE and (
        permissions != "user_cli" or ("run_user_cli", *route) in _protocol_tables.RUN_EVIDENCE
    )


def expected_alternative(feature, provider, os_name, text, *, permissions="prompt_only", eligible=verified):
    """Keep literal remedy wording while deriving its route from the evidence."""
    target = permissions
    if not eligible(feature, provider, os_name, target):
        target = "prompt_only"
    text = text.replace('permissions="prompt_only"', f'permissions="{target}"')
    if eligible(feature, provider, os_name, target):
        return text
    title = {"claude": "Claude", "codex": "Codex"}[provider]
    return f"Requires a {title} build and worker advertising {feature} for prompt_only and fresh ephemeral. {text}"


class CoreAlternativeTest(unittest.TestCase):
    """The rules' own tests are the core's (rules/run_rules.rs). Here the
    alternatives of the real core's refusals are replayed as requests."""

    def request(self, provider, permissions, retention, features, trusted):
        sample = {"type": "object", "properties": {"ok": {"type": "boolean"}},
                  "required": ["ok"], "additionalProperties": False}
        values = {"output_schema": sample, "reports": ReportSpec((ReportType("done", {"ok": "boolean"}),)),
                  "answer_deltas": True}
        session = {"session": "persistent"} if retention != "ephemeral" else {}
        if retention == "resume":
            session["resume_session_id"] = "00000000-0000-0000-0000-000000000000"
        return RunRequest(provider, ".", Prompt.text("Synthetic."), permissions=permissions,
                          workspace_trusted=trusted, **session, **{name: values[name] for name in features})

    def refused(self, *selection):
        try:
            preflight(self.request(*selection))
        except RunSettingError as error:
            return str(error)
        return None

    def test_every_alternative_is_eligible_or_names_the_missing_build(self):
        """An alternative passes unless it names a build, and names one only
        when the fallback profile fails too."""
        features = tuple(feature["name"] for feature in _protocol_tables.RUN_FEATURES)
        pattern = re.compile(r'(Requires a [^.]+\. )?For [^,]+, use permissions="(\w+)", workspace_trusted=(False|True), '
                             r'session="ephemeral", omit resume_session_id, (.+?)\.(?= |$)')
        wording = {feature["name"]: feature for feature in _protocol_tables.RUN_FEATURES}
        modes = itertools.product(("claude", "codex"), ("prompt_only", "workspace_read", "user_cli"),
                                  ("ephemeral", "persistent", "resume"),
                                  [c for n in range(1, len(features) + 1) for c in itertools.combinations(features, n)])
        replayed = 0
        for provider, permissions, retention, selected in modes:
            found = self.refused(provider, permissions, retention, selected, permissions == "user_cli")
            if found is None:
                continue
            with self.subTest(provider=provider, permissions=permissions, retention=retention, selected=selected):
                for build, profile, trusted, clauses in pattern.findall(found):
                    replayed += 1
                    kept = tuple(name for name in features if wording[name]["keep"] in clauses)
                    again = self.refused(provider, profile, "ephemeral", kept, trusted == "True")
                    self.assertEqual(again is not None, bool(build))
                    if build:
                        self.assertIsNotNone(self.refused(provider, "prompt_only", "ephemeral", kept, False))
        self.assertGreater(replayed, 100)


class GeneratorTest(unittest.TestCase):
    """The generator refuses an inconsistent table before any language reads it."""

    def generate(self, edit_schema=None, edit_routes=None):
        schema = deepcopy(generator.load("run"))
        routes = json.loads(generator.RUN_EVIDENCE.read_text(encoding="utf-8"))
        if edit_schema:
            edit_schema(schema["x-run-mode-rules"])
        if edit_routes:
            edit_routes(routes["routes"])
        original = generator.load
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory) / "run-evidence.json"
            evidence.write_text(json.dumps(routes), encoding="utf-8")
            with patch.object(generator, "load", side_effect=lambda name: schema if name == "run" else original(name)), \
                    patch.object(generator, "RUN_EVIDENCE", evidence):
                return generator.run_mode()

    def test_the_rules_match_the_packaged_tables(self):
        self.assertEqual(FEATURES, ("output_schema", "reports", "answer_deltas"))
        self.assertEqual({key: tuple(labels) for key, labels in _protocol_tables.RUN_LABELS.items()}, DOMAINS)
        data = json.loads(generator.RUN_EVIDENCE.read_text(encoding="utf-8"))
        routes = data["routes"] + data["usage_routes"] + [
            row for row in data["configured_routes"] if row["enabled"]
        ]
        self.assertEqual(_protocol_tables.RUN_EVIDENCE, {
            tuple(row[key] for key in ("feature", *DOMAINS)) for row in routes
        })

    def test_each_inconsistency_is_refused(self):
        row = {"feature": "reports", "provider": "claude", "os": "linux", "permissions": "prompt_only",
               "retention": "ephemeral", "receipt": "synthetic receipt"}
        cases = {
            "duplicate rule": lambda table: table["rules"].insert(1, deepcopy(table["rules"][0])),
            "unknown provider": lambda table: table["rules"][1]["when"].update(provider=["gemini"]),
            "unknown feature": lambda table: table["rules"][1]["when"].update(features=["unknown_test_feature"]),
            "unknown condition": lambda table: table["rules"][1]["when"].update(approval_policy=["deny"]),
            "unknown code": lambda table: table["rules"][0].update(code="not_a_code"),
            "unknown field": lambda table: table["rules"][0].update(reason="{provider} needs {path}."),
            "fallback not last": lambda table: table["rules"].append(deepcopy(table["rules"][0]) | {"id": "late"}),
            "foreign future provider": lambda table: table["features"][2].update(future={"gemini": "Requires a future answer_deltas build."}),
            "future without build": lambda table: table["features"][2].update(future={"codex": "Use answer_deltas."}),
            "future with a placeholder": lambda table: table["features"][2].update(future={"codex": "Requires a {raw} answer_deltas build."}),
            "future without feature": lambda table: table["features"][2].update(future={"codex": "Requires a future build."}),
            "future with a non-string": lambda table: table["features"][2].update(future={"codex": None}),
            "duplicate feature": lambda table: table["features"].append(table["features"][0]),
            "remedy field": lambda table: table["remedy"].update(alternative="Use {settings}."),
            "provider labels": lambda table: table["labels"]["provider"].pop("codex"),
            "fallback with a condition": lambda table: table["rules"][-1]["when"].update(provider=["codex"]),
            "unverified false": lambda table: table["rules"].insert(1, {
                "id": "everything", "when": {"unverified": False}, "code": "unsupported_setting", "reason": "No."}),
            "min_features above the features": lambda table: table["rules"][0]["when"].update(min_features=4),
            "min_features not an int": lambda table: table["rules"][0]["when"].update(min_features=True),
            "duplicate rule under a new id": lambda table: table["rules"].insert(1, deepcopy(table["rules"][1]) | {
                "id": "again"}),
            "subject for several features": lambda table: next(rule for rule in table["rules"] if rule["id"] == "workspace_read_os").update(
                reason="{provider} {subject} cannot use {os}."),
            "feature without a subject": lambda table: table["features"][1].pop("subject"),
            "foreign remedy clause": lambda table: table["features"][1].update(omit="omit output_schema"),
            "settings field": lambda table: table["remedy"]["settings"].append("{retention}"),
            "conflicting session clauses": lambda table: table["remedy"]["settings"].append('session="persistent"'),
            "contradictory retention clause": lambda table: table["remedy"].update(retention="persistent"),
            "resume contradiction": lambda table: table["remedy"].update(retention="resume"),
            "missing validation message": lambda table: table["validation_messages"].pop("deadline"),
            "unknown validation field": lambda table: table["validation_messages"].update(selector="Invalid {parameter}: {raw}."),
            "empty validation message": lambda table: table["validation_messages"].update(deadline=" "),
            "missing selector domain": lambda table: table["selector_domains"].pop("session"),
            "remedy retention": lambda table: table["remedy"].update(retention="forever"),
        }
        for name, edit in cases.items():
            with self.subTest(name), self.assertRaises(ValueError):
                self.generate(edit_schema=edit)
        routes = {
            "duplicate route": lambda rows: rows.append(dict(rows[0])),
            "empty receipt": lambda rows: rows.append(row | {"receipt": " "}),
            "unknown route feature": lambda rows: rows.append(row | {"feature": "unknown_test_feature"}),
            "unknown os": lambda rows: rows.append(row | {"os": "freebsd"}),
            "extra key": lambda rows: rows.append(row | {"note": "x"}),
        }
        for name, edit in routes.items():
            with self.subTest(name), self.assertRaises(ValueError):
                self.generate(edit_routes=edit)

    def test_evidence_is_ordered_by_table_order_not_file_order(self):
        row = {"feature": "reports", "provider": "claude", "os": "linux", "permissions": "prompt_only",
               "retention": "ephemeral", "receipt": "synthetic receipt"}
        sequence = [row | {"retention": retention} for retention in ("ephemeral", "persistent", "resume")]
        forward = self.generate(edit_routes=lambda rows: rows.extend(sequence))["evidence"]
        backward = self.generate(edit_routes=lambda rows: (rows.extend(sequence), rows.reverse()))["evidence"]
        self.assertEqual(forward, backward)
        self.assertEqual([row for row in forward if row[0] == "reports" and row[2] == "linux"], [
            ("reports", "claude", "linux", "prompt_only", "ephemeral"),
            ("reports", "claude", "linux", "prompt_only", "persistent"),
            ("reports", "claude", "linux", "prompt_only", "resume"),
            ("reports", "codex", "linux", "prompt_only", "ephemeral"),
        ])

    def test_claude_reports_require_the_whole_sequence(self):
        row = {"feature": "reports", "provider": "claude", "os": "linux", "permissions": "prompt_only",
               "retention": "resume", "receipt": "synthetic receipt"}
        with self.assertRaisesRegex(ValueError, "all three"):
            self.generate(edit_routes=lambda rows: rows.append(row))

    def test_max_turns_receipt_enables_the_qualified_route(self):
        row = {"feature": "max_turns", "provider": "claude", "os": "darwin", "permissions": "workspace_read",
               "retention": "ephemeral", "receipt": "synthetic receipt"}
        key = ("max_turns", "claude", "darwin", "workspace_read", "ephemeral")

        def drop(rows):
            rows[:] = [entry for entry in rows if entry["feature"] != "max_turns"]

        def replace_row(rows):
            drop(rows)
            rows.append(row)

        self.assertNotIn(key, self.generate(edit_routes=drop)["evidence"])
        self.assertIn(key, self.generate(edit_routes=replace_row)["evidence"])

    def test_validation_templates_are_generated_and_consumed(self):
        from agent_subprocess import _status
        from agent_subprocess._codec import errors as _errors, outbound as _outbound
        messages = {
            "deadline": "A positive finite deadline is required.",
            "selector": "{parameter} has domain {domain}.",
            "retention_pair": "A persistent session is required for resume.",
        }
        data = generator.tables()
        data["RUN_MODE"] = self.generate(edit_schema=lambda table: table.update(validation_messages=messages))
        namespace = {}
        exec(generator.render_python(data), namespace)
        self.assertEqual(namespace["RUN_VALIDATION_MESSAGES"], messages)
        rust = generator.render_rust(data)
        for message in messages.values():
            self.assertIn(json.dumps(message), rust)
        with patch.object(_protocol_tables, "RUN_VALIDATION_MESSAGES", messages, create=True):
            for arguments, message in (
                (("nowhere", "ephemeral", False), "permissions has domain prompt_only, workspace_read or user_cli."),
                (("prompt_only", "ephemeral", True), "A persistent session is required for resume."),
            ):
                with self.assertRaisesRegex(ValueError, f"^{re.escape(message)}$"):
                    _status._check_legacy(*arguments, ())
            with self.assertRaises(_errors.WireError) as caught:
                _outbound._deadline(False)
            self.assertEqual((caught.exception.code, caught.exception.message),
                             ("invalid_request", "A positive finite deadline is required."))

    def test_both_languages_carry_the_same_rules(self):
        rust = generator.render_rust(generator.tables())
        for rule in _protocol_tables.RUN_RULES:
            self.assertIn(f"// {rule['id']}\n", rust)
            self.assertIn(json.dumps(rule["reason"]), rust)
        for message in _protocol_tables.RUN_VALIDATION_MESSAGES.values():
            self.assertIn(json.dumps(message), rust)
        for route in _protocol_tables.RUN_EVIDENCE:
            self.assertIn("(" + ", ".join(json.dumps(value) for value in route) + ")", rust)


class CappedRunPreflightTest(unittest.TestCase):
    def test_invalid_configured_inputs_take_precedence_over_the_cap(self):
        for consent, timeout, message in (
            (False, None, "consent"), (True, 315360001, "timeout"),
        ):
            request = RunRequest(provider="claude", cwd=Path.cwd(), prompt=Prompt.text("Synthetic"),
                                 permissions="user_cli", max_turns=1, workspace_trusted=consent,
                                 approval_timeout_seconds=timeout)
            with self.subTest(message=message), self.assertRaises(RunSettingError) as raised:
                preflight(request)
            self.assertEqual(raised.exception.code, "invalid_request")
            self.assertEqual(str(raised.exception), _protocol_tables.CONFIGURED_RUN[message])

    def test_qualified_max_turns_uses_the_wire_range(self):
        """Turn limits are verified on macOS only; the range is refused first everywhere."""
        out_of_range = ("invalid_request", "max_turns must be an integer from 1 to 2147483647.")
        within = None if host_os() == "darwin" else (
            "limit_unsupported", "Native turn limits (max_turns) are unverified for this run.")
        for value, refusal in ((0, out_of_range), (1, within), (2**31 - 1, within), (2**31, out_of_range)):
            request = RunRequest(provider="claude", cwd=Path.cwd(), prompt=Prompt.text("Synthetic"),
                                 permissions="workspace_read", max_turns=value)
            with self.subTest(value=value):
                if refusal is None:
                    preflight(request)
                else:
                    with self.assertRaises(RunSettingError) as raised:
                        preflight(request)
                    self.assertEqual((raised.exception.code, str(raised.exception)), refusal)


if __name__ == "__main__":
    unittest.main()
