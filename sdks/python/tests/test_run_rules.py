"""The shared run-mode rule table, generator and evaluator."""

import importlib.util
import itertools
import json
import re
import tempfile
import unittest
from copy import deepcopy
from pathlib import Path
from unittest.mock import patch

from _repository import REPOSITORY

from agent_subprocess import _protocol_tables, Prompt, ReportSpec, ReportType, RunRequest, RunSettingError
from agent_subprocess._run_rules import preflight, verified
from agent_subprocess._run_rules import FEATURES, RunMode, refusal

SPEC = importlib.util.spec_from_file_location("gen_protocol_tables", REPOSITORY / "scripts" / "gen_protocol_tables.py")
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
DOMAINS = {
    "provider": ("claude", "codex"),
    "os": ("darwin", "linux", "win32"),
    "permissions": ("prompt_only", "workspace_read", "user_cli"),
    "retention": ("ephemeral", "persistent", "resume"),
}


def every_mode():
    """Every selection of the table's domains, with each feature subset."""
    subsets = [combo for size in range(len(FEATURES) + 1) for combo in itertools.combinations(FEATURES, size)]
    for values in itertools.product(*DOMAINS.values(), subsets):
        yield RunMode(*values)


def expected_alternative(feature, provider, os_name, text, *, permissions="prompt_only", eligible=verified):
    """Keep literal remedy wording while deriving its route from the evidence."""
    target = RunMode(provider, os_name, permissions, "ephemeral", (feature,))
    if not eligible(feature, target):
        target = RunMode(provider, os_name, "prompt_only", "ephemeral", (feature,))
    text = text.replace('permissions="prompt_only"', f'permissions="{target.permissions}"')
    if eligible(feature, target):
        return text
    title = {"claude": "Claude", "codex": "Codex"}[provider]
    return f"Requires a {title} build and worker advertising {feature} for prompt_only and fresh ephemeral. {text}"


class EvaluatorTest(unittest.TestCase):
    def test_verified_routes_and_plain_runs_pass(self):
        for feature, provider, os_name, permissions, retention in _protocol_tables.RUN_EVIDENCE:
            mode = RunMode(provider, os_name, permissions, retention, (feature,))
            with self.subTest(mode=mode):
                self.assertIsNone(refusal(mode))
        for provider in DOMAINS["provider"]:
            # Plain runs keep their established result paths.
            self.assertIsNone(refusal(RunMode(provider, "linux", "workspace_read", "resume", ())))

    def test_removing_each_evidence_row_restores_refusal(self):
        evidence = _protocol_tables.RUN_EVIDENCE
        for row in evidence:
            feature, provider, os_name, permissions, retention = row
            if feature == "run_user_cli":
                continue  # Manual route gating is checked by configured preflight tests.
            mode = RunMode(provider, os_name, permissions, retention, (feature,))
            with self.subTest(mode=mode), patch.object(_protocol_tables, "RUN_EVIDENCE", evidence - {row}):
                code, message = refusal(mode)
                self.assertEqual(code, "unsupported_setting")
                self.assertIn("is unverified", message)

    def test_missing_usage_receipts_have_one_reason_per_feature(self):
        mode = RunMode("claude", "darwin", "prompt_only", "ephemeral", ("run_usage", "live_usage"))
        code, message = refusal(mode, lambda *_: False)
        self.assertEqual(code, "unsupported_setting")
        self.assertIn("Claude run_usage is unverified", message)
        self.assertIn("Claude live_usage is unverified", message)

    def test_a_combination_names_every_feature_and_one_alternative_each(self):
        mode = RunMode("claude", "darwin", "prompt_only", "ephemeral", ("reports", "output_schema"))
        self.assertEqual(refusal(mode), (
            "unsupported_setting",
            "Claude cannot combine structured output (output_schema), task reports (reports) in one run. "
            f"{SCHEMA_FRESH} Requires a Claude build and worker advertising reports for prompt_only and "
            f"fresh ephemeral. {REPORTS_FRESH}",
        ))

    def test_every_matching_exclusion_joins_in_table_order(self):
        mode = RunMode("codex", "linux", "workspace_read", "persistent", ("reports",))
        self.assertEqual(refusal(mode), (
            "unsupported_setting",
            "Codex task reports (reports) require fresh ephemeral exec instructions. Codex task reports "
            '(reports) cannot use permissions="workspace_read" on Linux. Workspace reads require macOS. '
            f"{REPORTS_FRESH}",
        ))
        mode = RunMode("claude", "win32", "workspace_read", "ephemeral", ("output_schema",))
        self.assertEqual(refusal(mode), (
            "unsupported_setting",
            'Claude structured output (output_schema) cannot use permissions="workspace_read" on Windows. '
            f"Workspace reads require macOS. {SCHEMA_FRESH}",
        ))

    def test_a_route_without_evidence_is_unverified_with_a_verified_alternative(self):
        mode = RunMode("claude", "darwin", "workspace_read", "resume", ("output_schema",))
        self.assertEqual(refusal(mode), (
            "unsupported_setting",
            'Claude structured output (output_schema) is unverified for permissions="workspace_read" '
            f"with persistent resume on macOS in this build. {SCHEMA_FRESH}",
        ))
        # A plural feature label still reads as one subject with "is".
        mode = RunMode("claude", "darwin", "prompt_only", "ephemeral", ("reports",))
        self.assertEqual(refusal(mode), (
            "unsupported_setting",
            'Claude task reporting (reports) is unverified for permissions="prompt_only" with fresh ephemeral '
            "on macOS in this build. Requires a Claude build and worker advertising reports for prompt_only and "
            f"fresh ephemeral. {REPORTS_FRESH}",
        ))

    def test_the_alternative_keeps_an_eligible_requested_profile(self):
        def read(feature, mode):
            return feature == "output_schema" and mode.retention == "ephemeral"

        mode = RunMode("codex", "darwin", "workspace_read", "persistent", ("output_schema",))
        self.assertEqual(refusal(mode, read), (
            "unsupported_setting",
            'Codex structured output (output_schema) is unverified for permissions="workspace_read" with '
            'fresh persistent on macOS in this build. For structured output (output_schema), use '
            'permissions="workspace_read", workspace_trusted=False, session="ephemeral", omit resume_session_id, keep output_schema, '
            "omit reports, answer_deltas=False, omit approval_policy, omit approval_timeout_seconds.",
        ))
        # An exclusion is static: evidence never lifts it.
        mode = RunMode("codex", "darwin", "prompt_only", "resume", ("reports",))
        self.assertEqual(refusal(mode, lambda *_: True), (
            "unsupported_setting",
            f"Codex task reports (reports) require fresh ephemeral exec instructions. {REPORTS_FRESH}",
        ))

    def test_every_alternative_is_eligible_or_names_the_missing_build(self):
        """Replay each rendered alternative as a request: it passes unless it names a build,
        and it names a build only when the fallback profile fails too."""
        wording = {feature["name"]: feature for feature in _protocol_tables.RUN_FEATURES}
        pattern = re.compile(r'(Requires a [^.]+\. )?For [^,]+, use permissions="(\w+)", workspace_trusted=(False|True), session="ephemeral", '
                             r"omit resume_session_id, (.+?)\.(?= |$)")
        for eligible in (None, lambda *_: True, lambda *_: False,
                         lambda feature, mode: mode.provider == "codex" and verified(feature, mode)):
            for mode in every_mode():
                with self.subTest(mode=mode, all_eligible=eligible is not None):
                    found = refusal(mode) if eligible is None else refusal(mode, eligible)
                    if found is None:
                        continue
                    alternatives = pattern.findall(found[1])
                    current = tuple(feature for feature in mode.requested() if mode.provider not in wording[feature]["future"])
                    self.assertEqual(len(alternatives), len(current))
                    for feature in set(mode.requested()) - set(current):
                        future = wording[feature]["future"][mode.provider]
                        configured = RunMode(mode.provider, mode.os, "user_cli", "ephemeral", (feature,))
                        qualified = (refusal(configured) if eligible is None else refusal(configured, eligible)) is None
                        self.assertIn(future.split(". ", 1)[1] if qualified else future, found[1])
                        self.assertEqual(future in found[1], not qualified)
                    for (build, permissions, trusted, clauses), feature in zip(alternatives, current):
                        kept = tuple(name for name in FEATURES if wording[name]["keep"] in clauses)
                        self.assertEqual(kept, (feature,))
                        omitted = tuple(name for name in FEATURES if wording[name]["omit"] in clauses)
                        self.assertEqual(omitted, tuple(name for name in FEATURES if name != feature))
                        replay = RunMode(mode.provider, mode.os, permissions, "ephemeral", kept)
                        again = refusal(replay) if eligible is None else refusal(replay, eligible)
                        self.assertEqual(again is not None, bool(build))
                        sample = {"type": "object", "properties": {"ok": {"type": "boolean"}},
                                  "required": ["ok"], "additionalProperties": False} if feature == "output_schema" else True if feature == "answer_deltas" else ReportSpec((ReportType("done", {"ok": "boolean"}),))
                        request = RunRequest(replay.provider, ".", Prompt.text("Synthetic."),
                                             permissions=replay.permissions, workspace_trusted=trusted == "True", **{feature: sample})
                        if build:
                            with self.assertRaises(RunSettingError):
                                preflight(request, os=replay.os, eligible=verified if eligible is None else eligible)
                        else:
                            rows = _protocol_tables.RUN_EVIDENCE
                            if permissions == "user_cli":
                                rows = rows | {(name, replay.provider, replay.os, permissions, "ephemeral")
                                               for name in (feature, "run_user_cli")}
                            with patch.object(_protocol_tables, "RUN_EVIDENCE", rows), patch("agent_subprocess._run_rules.host_os", return_value=replay.os):
                                preflight(request, os=replay.os, eligible=verified if eligible is None else eligible)
                        if build:
                            fallback = RunMode(mode.provider, mode.os, "prompt_only", "ephemeral", kept)
                            again = refusal(fallback) if eligible is None else refusal(fallback, eligible)
                            self.assertIsNotNone(again)
                    # No message carries a path, an ID or a raw selector the table does not label.
                    self.assertNotIn("/", found[1].replace("(s)", ""))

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
        row = {"feature": "reports", "provider": "claude", "os": "darwin", "permissions": "prompt_only",
               "retention": "ephemeral", "receipt": "synthetic receipt"}
        sequence = [row | {"retention": retention} for retention in ("ephemeral", "persistent", "resume")]
        forward = self.generate(edit_routes=lambda rows: rows.extend(sequence))["evidence"]
        backward = self.generate(edit_routes=lambda rows: (rows.extend(sequence), rows.reverse()))["evidence"]
        self.assertEqual(forward, backward)
        self.assertEqual([row for row in forward if row[0] == "reports" and row[2] == "darwin"], [
            ("reports", "claude", "darwin", "prompt_only", "ephemeral"),
            ("reports", "claude", "darwin", "prompt_only", "persistent"),
            ("reports", "claude", "darwin", "prompt_only", "resume"),
            ("reports", "codex", "darwin", "prompt_only", "ephemeral"),
        ])

    def test_claude_reports_require_the_whole_sequence(self):
        row = {"feature": "reports", "provider": "claude", "os": "darwin", "permissions": "prompt_only",
               "retention": "resume", "receipt": "synthetic receipt"}
        with self.assertRaisesRegex(ValueError, "all three"):
            self.generate(edit_routes=lambda rows: rows.append(row))

    def test_max_turns_receipt_requires_verified_bounds(self):
        row = {"feature": "max_turns", "provider": "claude", "os": "darwin", "permissions": "workspace_read",
               "retention": "ephemeral", "receipt": "synthetic receipt"}
        for bounds in ({}, {"native_min": 2, "native_max": 1}, {"native_min": True, "native_max": 3}):
            with self.subTest(bounds=bounds), self.assertRaises(ValueError):
                self.generate(edit_routes=lambda rows: rows.append(row | bounds))
        tables = self.generate(edit_routes=lambda rows: rows.append(row | {"native_min": 2, "native_max": 3}))
        self.assertEqual(tables["native_turn_bounds"], (2, 3))

    def test_validation_templates_are_generated_and_consumed(self):
        from agent_subprocess import _wire
        from agent_subprocess._run_rules import invalid_selector, selection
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
            self.assertEqual(invalid_selector("permissions"), ("invalid_request", "permissions has domain prompt_only, workspace_read or user_cli."))
            self.assertEqual(selection("prompt_only", "ephemeral", "00000000-0000-0000-0000-000000000000"),
                             ("invalid_request", "A persistent session is required for resume."))
            with self.assertRaises(_wire.WireError) as caught:
                _wire._deadline(False)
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

    def test_native_bounds_can_be_narrower_than_the_wire(self):
        for bounds, value, code in (
            (None, 2, "limit_unsupported"),
            ((2, 3), 1, "limit_unsupported"), ((2, 3), 2, None),
            ((2, 3), 3, None), ((2, 3), 4, "limit_unsupported"),
            ((2, 3), 0, "invalid_request"),
        ):
            request = RunRequest(provider="claude", cwd=Path.cwd(), prompt=Prompt.text("Synthetic"),
                                 permissions="workspace_read", max_turns=value)
            with self.subTest(bounds=bounds, value=value), patch.object(_protocol_tables, "NATIVE_TURN_BOUNDS", bounds):
                if code is None:
                    preflight(request, os="darwin", eligible=lambda *_: True)
                else:
                    with self.assertRaises(RunSettingError) as raised:
                        preflight(request, os="darwin", eligible=lambda *_: True)
                    self.assertEqual(raised.exception.code, code)


if __name__ == "__main__":
    unittest.main()
