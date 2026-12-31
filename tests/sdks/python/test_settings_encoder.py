"""The selection of a `check` frame as `_settings` writes it.

The str subclass rows are literals the core's tests read too, so the encoder
and the core agree on them.
"""

import json
import unittest
from collections.abc import Mapping
from pathlib import Path

from agent_subprocess import ApiKeyAuth, AppToolsConfig, Prompt, ReportSpec, ReportType, RunRequest
from agent_subprocess import _protocol_tables, _settings

_ROWS = json.loads(
    (Path(__file__).resolve().parents[2] / "conformance/rules/str_subclass.json").read_text("utf-8"))["rows"]


class Text(str):
    def __len__(self):
        raise AssertionError("an override of the caller ran")


def request(**fields):
    return RunRequest(**{"provider": "claude", "cwd": "work", "prompt": Prompt.text("Synthetic."), **fields})


def value_of(written):
    """The Python value a literal of the shared rows stands for."""
    if not isinstance(written, dict):
        return written
    if "$text" in written:
        return Text(written["$text"])
    if "$tuple" in written:
        return tuple(value_of(item) for item in written["$tuple"])
    if "$app" in written:
        return AppToolsConfig(**{name: value_of(item) for name, item in written["$app"].items()})
    return {"output_schema": {"type": "object"}}


def fields_of(selection):
    fields = {}
    for name, written in selection.items():
        if name == "prompt":
            continue
        fields[name] = {"type": "object"} if name == "output_schema" else value_of(written)
    return fields


def selection(tags_fit=True, **fields):
    return _settings.read_run(request(**fields), tags_fit).selection


class EncoderTest(unittest.TestCase):
    def test_the_shared_str_subclass_rows_are_written_as_the_core_reads_them(self):
        plain = selection()
        for row in _ROWS:
            with self.subTest(row["context"], setting=row["setting"]):
                self.assertEqual(selection(**fields_of(row["selection"])), {**plain, **row["selection"]})

    def test_every_setting_of_the_generated_table_is_written(self):
        # The plan is left out, so that an older core still answers.
        self.assertEqual(set(selection()), set(_protocol_tables.CHECK_RUN_SETTINGS) - {"tags", "auth"})
        self.assertEqual(selection(auth=ApiKeyAuth("made-up"))["auth"], "api_key")

    def test_values_keep_what_json_would_lose_or_cannot_say(self):
        long = "x" * (64 * 1024 + 1)
        rows = (
            (1, 1), (1.0, 1.0), (True, True), (None, None), ([1], [1]), ((1,), {"$tuple": [1]}),
            (Path("a"), {"$path": "a"}), ({1: "a"}, {"$pairs": [[1, "a"]]}), (long, {"$long": len(long)}),
            (long + "\0", {"$long": len(long) + 1, "nul": True}), ("\ud800", {"$invalid": "text"}),
            ("\0\ud800", {"$invalid": "text", "nul": True}), (float("inf"), {"$invalid": True}),
            (float("nan"), {"$invalid": True}), (10 ** 400, {"$invalid": True}), (object(), {"$invalid": True}),
            (b"a", {"$invalid": True}), ({1}, {"$invalid": True}),
        )
        for value, written in rows:
            with self.subTest(written=written):
                encoded = _settings.encode(value)[0]
                self.assertEqual(encoded, written)
                self.assertIs(type(encoded), type(written))

    def test_a_value_whose_code_fails_or_never_ends_is_not_passed_on(self):
        class Failing(Mapping):
            def __getitem__(self, key):
                raise RuntimeError("secret")

            def __iter__(self):
                return iter(["a"])

            def __len__(self):
                return 1

        class Endless(Failing):
            def __getitem__(self, key):
                return key

            def __iter__(self):
                count = 0
                while True:
                    yield str(count)
                    count += 1

        itself = []
        itself.append(itself)
        self.assertEqual(_settings.encode(Failing())[0], {"$invalid": True})
        self.assertEqual(len(_settings.encode(Endless())[0]["$pairs"]), 1024)
        json.dumps(_settings.encode(itself)[0])

    def test_payloads_go_as_markers_without_their_contents(self):
        spec = ReportSpec((ReportType("secret_report", {"secret_field": "string"}),))
        written = selection(prompt=Prompt.text("secret prompt"), output_schema={"secret": 1}, reports=spec)
        self.assertEqual([written[name] for name in ("prompt", "output_schema", "reports")], [{"$present": True}] * 3)
        self.assertEqual(selection(output_schema=[], reports={})["output_schema"], {"$invalid": True})
        self.assertNotIn("secret", json.dumps(written))

    def test_tags_never_leave_the_sdk(self):
        self.assertNotIn("tags", selection(tags={"secret": "secret"}))
        written = selection(False, tags={"secret": "secret"})
        self.assertEqual(written["tags"], {"$invalid": True})

    def test_the_request_frame_uses_what_was_read_once(self):
        thresholds = {"session": 50.0}
        settings = _settings.read_run(request(max_used_percent=thresholds, cwd=Path("work")), True)
        thresholds["session"] = 99.0
        self.assertEqual(settings.request.max_used_percent, {"session": 50.0})
        self.assertEqual(settings.request.cwd, "work")

    def test_the_frame_names_the_run(self):
        frame = json.loads(_settings.read_run(request(), True).frame("run-1"))
        self.assertEqual((frame["type"], frame["id"], frame["operation"]), ("check", "run-1", "run"))
        self.assertEqual(set(frame), {"type", "id", "operation", "selection"})

    def test_the_launcher_goes_only_where_the_run_frame_can_carry_it(self):
        settings = _settings.read_run(request(), True)
        sent = json.loads(settings.frame("run-1", ("/synthetic/cli", "argument")))
        self.assertEqual(sent["executable"], ["/synthetic/cli", "argument"])
        for unusable in ((), ("",), (1,), object()):
            self.assertNotIn("executable", json.loads(settings.frame("run-1", unusable)))

    def test_no_value_reaches_a_repr(self):
        settings = _settings.read_run(request(prompt=Prompt.text("secret prompt"), model="secret-model"), True)
        self.assertNotIn("secret", repr(settings))


if __name__ == "__main__":
    unittest.main()
