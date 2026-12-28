"""`feature_status` of an inventory and of a `ProviderInfo` no core made: what it
starts, and what it answers when the core of the inventory is not the current one."""

import asyncio
import copy
import dataclasses
import json
import pickle
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import fake_core, real_core
from _repository import CURRENT, OLDER_CORE
from _rule_values import CASES
from _rule_facts import FakeCore, ask_real_core, changed_entries, complete, listing_steps
from _scenarios import READ_PROMPT, install_fake, read_observations
from agent_subprocess import Client, ProviderInfo, RunSettingError, _run_check, _status
from agent_subprocess._codec import (
    check as _check,
    errors as _errors,
    frame_reader as _frame_reader,
    json_syntax as _json_syntax,
    providers as _providers,
)
from agent_subprocess._transport import core_transport as _core_transport, decision as _decision, locate as _locate
from agent_subprocess import _protocol_tables as tables

_STALE = _status._STALE
_HELLO = {"type": "hello", "protocol": 1, "core_version": "0.12.0", "features": list(CURRENT)}
_QUERY = dict(operation="run", selected=("reports",))


def listed(executables) -> dict:
    """{provider: inventory entry} of one real listing for runs."""
    client = Client(executables=executables)
    return {info.provider: info for info in asyncio.run(client.list_providers(operation="run"))}


def moved(info: ProviderInfo, **changes) -> ProviderInfo:
    """A copy of `info` whose inventory came from another core or system."""
    result = copy.copy(info)
    inventory = info._inventory
    origin = dataclasses.replace(inventory.origin, **changes)
    object.__setattr__(result, "_inventory", dataclasses.replace(inventory, origin=origin))
    return result


class Starts:
    """The processes `feature_status` starts while this is active."""

    def __init__(self):
        self.processes = []
        self._start = _run_check._start

    def __enter__(self):
        self._patch = patch.object(_run_check, "_start", self._record)
        self._patch.start()
        return self.processes

    def __exit__(self, *error):
        self._patch.stop()

    def _record(self, path):
        self.processes.append(self._start(path))
        return self.processes[-1]


class InventoryTest(unittest.TestCase):
    """A listing of a fake Codex and a missing Claude under the real core."""

    @classmethod
    def setUpClass(cls):
        real_core()
        cls.folder = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.folder.cleanup)
        root = Path(cls.folder.name).resolve()
        codex = install_fake(root, "codex", {"steps": [READ_PROMPT]})
        cls.observed = root / "codex.observations.jsonl"
        cls.info = listed({"codex": codex, "claude": str(root / "absent-claude")})["codex"]

    def assert_closed(self, rows, message):
        self.assertTrue(rows)
        self.assertEqual({(row.available, row.code, row.message) for row in rows}, {(False, "core_error", message)})

    def names(self, **query):
        return [row.name for row in self.info.feature_status(**query)]

    def test_a_default_query_starts_nothing(self):
        with Starts() as started:
            for query in ({}, {"operation": "run"}, {"operation": "auth"}):
                self.assertTrue(self.info.feature_status(**query))
        self.assertEqual(started, [])

    def test_any_other_query_starts_one_core_and_no_provider(self):
        before = read_observations(self.observed)
        with Starts() as started:
            self.info.feature_status(**_QUERY)
        self.assertEqual(len(started), 1)
        self.assertIsNotNone(started[0].wait(timeout=30))
        self.assertEqual(read_observations(self.observed), before)

    def test_an_exchanged_or_foreign_core_is_not_asked(self):
        origin = self.info._inventory.origin
        cases = {
            "version": moved(self.info, core_version="0.0.0"),
            "features": moved(self.info, features=origin.features[1:]),
            "system": moved(self.info, system="plan9"),
        }
        for name, info in cases.items():
            with self.subTest(changed=name), Starts() as started:
                self.assert_closed(info.feature_status(**_QUERY), _STALE)
                self.assertEqual(len(started), 0 if name == "system" else 1)
                for process in started:
                    self.assertIsNotNone(process.wait(timeout=30))

    def test_a_missing_core_gives_the_rows_of_a_successful_answer(self):
        gone = Path(self.folder.name) / "absent-core"
        info = moved(self.info, path=gone)
        for query in (_QUERY, dict(operation="interactive", selected=("interrupt",)),
                      dict(permissions="prompt_only", selected=("reports",)),
                      dict(operation="run", permissions="app_tools", selected=("turn_usage",))):
            with self.subTest(query=query):
                answered = self.names(**query)
                with Starts() as started:
                    rows = info.feature_status(**query)
                self.assert_closed(rows, _locate._cannot_run(gone))
                unlisted = [name for name in query["selected"] if name not in answered]
                self.assertEqual([row.name for row in rows], answered + unlisted)
                self.assertEqual(started, [])

    def test_a_failed_listing_never_goes_to_another_core(self):
        client = Client()
        client._core = Path(self.folder.name) / "absent-core"
        info = asyncio.run(client.list_providers())[0]
        with patch.object(_locate, "configured_core", return_value=real_core()), Starts() as started:
            for query in ({}, _QUERY, {"operation": "auth"}):
                with self.subTest(query=query):
                    rows = pickle.loads(pickle.dumps(info)).feature_status(**query)
                    self.assert_closed(rows, info.error.message)
        self.assertEqual(started, [])

    def test_a_pickle_and_a_repr_carry_no_path_of_the_core(self):
        absent = listed({"codex": str(Path(self.folder.name) / "absent-codex"),
                         "claude": str(Path(self.folder.name) / "absent-claude")})["codex"]
        self.assertIsNone(absent.executable)
        # A path of one system does not load on another.
        self.assertNotIn(b"pathlib", pickle.dumps(absent))
        for private in (str(real_core()), "_Origin(", "cli_missing"):
            self.assertNotIn(private, repr(absent._inventory))
        self.assertNotIn(str(real_core()), repr(absent._inventory.origin))

    def test_wrong_native_tools_are_a_wrong_setting_and_run_no_code(self):
        class Hostile:
            def __bool__(self):
                raise AssertionError("ran __bool__")
            __len__ = __str__ = __eq__ = __ne__ = __bool__

        for name, value in (("an object", Hostile()), ("a number", 1), ("none", None),
                            ("an unregistered name", ("shell",)), ("a long name", ("x" * 9_000_000,)),
                            ("many long names", ["x" * 9000] * 1100), ("a name twice", ("web_search",) * 2000)):
            for operation in ("run", "interactive"):
                with self.subTest(wrong=name, operation=operation):
                    with self.assertRaises(RunSettingError) as caught:
                        self.info.feature_status(operation=operation, native_tools=value)
                    self.assertEqual((caught.exception.code, caught.exception.reason, caught.exception.tool),
                                     ("invalid_request", "invalid", "native_tools"))
        with self.assertRaisesRegex(ValueError, "native_tools requires"):
            self.info.feature_status(native_tools=Hostile())

    def test_no_code_of_a_value_or_its_class_runs(self):
        def refuse(*_):
            raise AssertionError("ran code of the value")

        class Meta(type):
            __eq__ = __ne__ = __hash__ = refuse

        class Hostile(metaclass=Meta):
            __eq__ = __ne__ = __hash__ = __bool__ = __len__ = __str__ = refuse

        class Text(str):
            __eq__ = __ne__ = __hash__ = __len__ = __str__ = refuse

        for name, value in (("an instance of a hostile class", Hostile()), ("a str subclass", (Text("web_search"),)),
                            ("a lone surrogate", ("\ud800",)), ("a very long name", ["x" * 9_000_000])):
            with self.subTest(native_tools=name):
                with self.assertRaises(RunSettingError) as caught:
                    self.info.feature_status(operation="run", native_tools=value)
                self.assertEqual((caught.exception.reason, caught.exception.tool), ("invalid", "native_tools"))
        for query, message in (
                (dict(operation=Hostile()), "operation must be run or interactive."),
                (dict(operation="run", session=Hostile()), "Invalid session or resume selector."),
                (dict(operation="run", resume=Hostile()), "Invalid session or resume selector."),
                (dict(operation="run", permissions=Hostile()), "Invalid permissions selector."),
                (dict(operation="run", approval_mode=Hostile()), "Invalid approval_mode selector."),
                (dict(operation="run", selected=Hostile()), "selected must be a tuple of registered feature names."),
                (dict(operation="run", selected=(Text("reports"),)),
                 "selected must be a tuple of registered feature names."),
                (dict(permissions=Hostile()), "Invalid permissions. Expected"),
                (dict(permissions=Text("prompt_only")), "Invalid permissions. Expected"),
                (dict(session=Hostile()), "Invalid session. Expected"),
                (dict(native_tools=Hostile()), "native_tools requires")):
            with self.subTest(query=list(query), message=message):
                with self.assertRaises(ValueError) as caught:
                    self.info.feature_status(**query)
                self.assertIn(message, str(caught.exception))
        # A str subclass names what its text names, as it did before the core answered.
        plain = dict(operation="interactive", permissions="user_cli", session="persistent", approval_mode="ask")
        for extra in ({}, {"selected": ("reports",)}):
            with self.subTest(str_subclass=extra):
                subclassed = {key: Text(value) for key, value in plain.items()}
                self.assertEqual(self.info.feature_status(**subclassed, **extra),
                                 self.info.feature_status(**plain, **extra))
        self.assertEqual(self.info.feature_status(operation=Text("auth")), self.info.feature_status(operation="auth"))

    def test_a_replaced_entry_carries_no_facts_of_the_one_it_was_made_from(self):
        client = Client()
        client._core = Path(self.folder.name) / "absent-core"
        failed = asyncio.run(client.list_providers())[0]
        for name, info in (("listed", self.info), ("failed", failed)):
            changed = dataclasses.replace(info)
            for operation in ("run", "interactive", "auth"):
                with self.subTest(entry=name, operation=operation), \
                        patch.object(_locate, "configured_core", return_value=real_core()):
                    rows = changed.feature_status(operation=operation)
                    self.assertTrue(rows)
                    self.assertEqual([row.name for row in rows if row.available], [])

    def test_a_copy_and_a_pickle_answer_alike(self):
        expected = [self.info.feature_status(), self.info.feature_status(**_QUERY)]
        for name, info in (("copy", copy.copy(self.info)), ("deep copy", copy.deepcopy(self.info)),
                           ("pickle", pickle.loads(pickle.dumps(self.info)))):
            with self.subTest(made_by=name):
                self.assertEqual([info.feature_status(), info.feature_status(**_QUERY)], expected)


class HandBuiltTest(unittest.TestCase):
    """No core made the value, so no core advertised anything for it."""

    @classmethod
    def setUpClass(cls):
        real_core()

    def test_a_run_question_names_the_feature_a_worker_must_advertise(self):
        for operation, provider, feature, advertised in (
                ("run", "codex", "user_cli", "run_user_cli"),
                ("interactive", "claude", "text", "interactive")):
            with self.subTest(operation=operation):
                rows = {row.name: row for row in ProviderInfo(provider).feature_status(
                    operation=operation, permissions="user_cli")}
                self.assertFalse(rows[feature].available)
                self.assertIn(f"needs a worker advertising {advertised}.", rows[feature].message)

    def test_an_old_pickle_answers_like_a_hand_built_value(self):
        # The layout of release 0.17.0: its private members are dropped.
        state = ["codex", None, None, False, "unknown", None, (), "not_requested", None, (),
                 ("auth",), (), "auth", None, None, None, None, None, None]
        old = object.__new__(ProviderInfo)
        old.__setstate__(state)
        for query in ({}, {"operation": "run"}, {"operation": "auth"}):
            with self.subTest(query=query):
                self.assertEqual(old.feature_status(**query), ProviderInfo("codex").feature_status(**query))

    def test_without_a_core_the_rows_are_named_as_an_answer_names_them(self):
        parts = ("app_tools_multi_server", "app_tools_system_prompt", "turn_usage", "text")
        queries = [{}, {"selected": ("reports",)}, {"operation": "auth"}]
        for operation in ("run", "interactive"):
            for selected in ((), ("reports",), ("turn_usage",), ("app_tools_multi_server",), ("image_input",), parts):
                queries.append({"operation": operation, "selected": selected})
                queries.append({"operation": operation, "selected": selected, "permissions": "app_tools"})
            queries.append({"operation": operation, "native_tools": ("web_search",)})
        for query in queries:
            with self.subTest(query=query):
                answered = [row.name for row in ProviderInfo("claude").feature_status(**query)]
                with patch.object(_locate, "configured_core", return_value=Path(tempfile.gettempdir()) / "absent-core"):
                    closed = ProviderInfo("claude").feature_status(**query)
                self.assertEqual({row.code for row in closed}, {"core_error"})
                names = [row.name for row in closed]
                # The answer's names in its order, and the selected ones it does not list.
                self.assertEqual([name for name in names if name in answered], answered)
                self.assertEqual(set(names) - set(answered), set(query.get("selected", ())) - set(answered))


class ScriptedCoreTest(unittest.TestCase):
    """A fake core of its own, which answers wrong or not at all."""

    @classmethod
    def setUpClass(cls):
        fake_core()
        cls.folder = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.folder.cleanup)
        cls.core = FakeCore(Path(cls.folder.name).resolve())

    def ask(self, hello=_HELLO, *steps):
        self.core.script(hello, *steps)
        with patch.object(_locate, "configured_core", return_value=self.core.path), Starts() as started:
            rows = ProviderInfo("codex").feature_status(operation="run", selected=("reports",))
        self.assertEqual(len(started), 1)
        self.assertIsNotNone(started[0].wait(timeout=30))
        return {(row.available, row.code, row.message) for row in rows}

    def test_a_bad_status_frame_closes_every_row(self):
        for frame in ({"type": "feature_status"}, {"type": "feature_status", "id": "other", "features": []}):
            with self.subTest(frame=frame):
                ((available, code, _),) = self.ask(_HELLO, {"read_stdin": {"lines": 1}}, {"emit": frame})
                self.assertEqual((available, code), (False, "core_error"))

    def test_an_older_core_is_refused_at_its_hello(self):
        hello = dict(_HELLO, features=[])
        self.assertEqual(self.ask(hello), {(False, "core_error", OLDER_CORE)})

    def test_a_silent_core_is_killed_at_the_watchdog(self):
        with patch.object(_core_transport, "WATCHDOG_SECONDS", 1):
            answer = self.ask(_HELLO, {"read_stdin": {}})
        self.assertEqual(answer, {(False, "core_error", _decision._EXPIRED)})

    def test_an_interrupted_question_leaves_no_core_behind(self):
        class Interrupted(threading.Event):
            def wait(self, timeout=None):
                raise KeyboardInterrupt

        class Dialogue(_run_check._Dialogue):
            def __init__(self):
                super().__init__()
                self.answered = Interrupted()

        self.core.script(_HELLO, {"read_stdin": {}})
        with patch.object(_locate, "configured_core", return_value=self.core.path), \
                patch.object(_run_check, "_Dialogue", Dialogue), Starts() as started:
            with self.assertRaises(KeyboardInterrupt):
                ProviderInfo("codex").feature_status(operation="run", selected=("reports",))
            # The thread may still be starting the core.
            for thread in threading.enumerate():
                if thread.name.startswith("agent-subprocess-check"):
                    thread.join(timeout=30)
        for process in started:
            self.assertIsNotNone(process.wait(timeout=30))


class ContradictionTest(unittest.TestCase):
    """A fake core reports facts that contradict each other, one change of the case
    table per kind of contradiction: the real core never calls a feature of such an
    entry available."""

    @classmethod
    def setUpClass(cls):
        real_core()
        cls.folder = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.folder.cleanup)
        cls.core = FakeCore(Path(cls.folder.name).resolve())

    def assert_nothing_available(self, operation: str, change: str) -> None:
        (paths, *only), = [rest for name, *rest in CASES["facts"]["changes"][operation] if name == change]
        auth = operation == "auth"
        hello = dict(_HELLO, features=complete(CASES["facts"]["hello"]))
        self.core.script(hello, *listing_steps(changed_entries(paths, auth, *only)))
        infos = asyncio.run(self.core.client().list_providers(operation=operation))
        for info in infos:
            if only and info.provider != only[0]:
                continue
            with self.subTest(provider=info.provider):
                ask_real_core(info)
                rows = info.feature_status(operation=operation)
                self.assertTrue(rows)
                self.assertEqual({(row.available, row.code) for row in rows}, {(False, "core_error")})

    def test_run_checks_of_another_version(self):
        self.assert_nothing_available("run", "version_contradicts")

    def test_auth_detection_facts_of_no_known_shape(self):
        self.assert_nothing_available("auth", "reason_unknown")

    def test_a_detection_reason_without_its_error(self):
        self.assert_nothing_available("auth", "cli_missing_other_code")

    def test_an_executable_for_a_missing_cli(self):
        self.assert_nothing_available("auth", "cli_missing_with_version")

    def test_gui_sign_in_facts_of_no_known_shape(self):
        self.assert_nothing_available("auth", "gui_extra_member")

    def test_gui_sign_in_facts_that_contradict_their_entry(self):
        self.assert_nothing_available("auth", "gui_unknown")

    def test_an_outdated_cli_that_is_new_enough(self):
        self.assert_nothing_available("auth", "too_old_but_new")


class InventoryFactsTest(unittest.TestCase):
    """The facts a status question gives back to the core."""

    def test_whole_numbers_stay_whole_at_any_size(self):
        line = '{"version": [%d, %d], "used": 0.5}' % (10 ** 19, -(2 ** 64))
        parsed = _json_syntax._DECODER.decode(line)
        facts = _providers._inventory_facts({"version": parsed["version"], "limits": parsed["used"]})
        self.assertEqual(json.dumps(facts), '{"version": [10000000000000000000, -18446744073709551616], "limits": 0.5}')

    def test_a_whole_number_written_as_a_decimal_stays_whole(self):
        line = '{"version": 9007199254740993.0, "plan": 1E+3, "limits": [-9007199254740993.00, 0.5, 100.0]}'
        facts = _providers._inventory_facts(_json_syntax._DECODER.decode(line))
        self.assertEqual(json.dumps(facts),
                         '{"version": 9007199254740993, "plan": 1000, "limits": [-9007199254740993, 0.5, 100]}')

    def test_a_huge_exponent_builds_no_giant_number(self):
        parsed = _json_syntax._DECODER.decode('{"window_minutes": 1E+999999999}')
        # No field allows it, and as a fact it would not be written out digit by digit.
        with self.assertRaisesRegex(_errors.WireError, "window_minutes"):
            _frame_reader._validate(dict(parsed, kind="session", used_percent=1, resets_at=None), "limits", _frame_reader._WINDOW)
        self.assertEqual(_providers._inventory_facts({"limits": parsed["window_minutes"]}), {"limits": float("inf")})


class DeliveredAnswersTest(unittest.TestCase):
    """The default answers as a core sends them: a wrong shape is a bad frame."""

    def test_a_wrong_shape_is_refused(self):
        row = {"name": "text", "available": True, "code": None, "message": None, "minimum_version": None,
               "reason": None, "remedy": None, "live_verified": None, "deferred_checks": [],
               "eligible_native_tools": []}
        key = ["run", "prompt_only", None, False, "ask"]
        good = {"queries": [[key, [0]]], "answers": [row]}
        self.assertEqual(len(_providers._status_answers(good)), 1)
        for name, value in (
                ("no queries", {"answers": [row]}),
                ("a row beyond the list", dict(good, queries=[[key, [1]]])),
                ("a number that is none", dict(good, queries=[[key, [True]]])),
                ("a short key", dict(good, queries=[[key[:4], [0]]])),
                ("a row with another member", dict(good, answers=[dict(row, other=1)])),
                ("a row of another type", dict(good, answers=[dict(row, available=1)])),
                ("a number for resume", dict(good, queries=[[[*key[:3], 0, key[4]], [0]]])),
                ("an unknown operation", dict(good, queries=[[["chat", *key[1:]], [0]]])),
                ("an unknown profile", dict(good, queries=[[[key[0], "all", *key[2:]], [0]]])),
                ("an unknown session", dict(good, queries=[[[*key[:2], "kept", *key[3:]], [0]]])),
                ("an unknown approval mode", dict(good, queries=[[[*key[:4], "never"], [0]]])),
                ("a key twice", dict(good, queries=[[key, [0]], [key, [0]]])),
                ("an answer without rows", dict(good, queries=[[key, []]])),
                ("an unknown row name", dict(good, answers=[dict(row, name="bogus")])),
                ("a row name twice", dict(good, queries=[[key, [0, 0]]])),
                ("queries that are no list", {"queries": {}, "answers": [row]}),
                ("queries as text", {"queries": "", "answers": [row]}),
                ("answers that are no list", {"queries": [], "answers": {}}),
                ("answers as text", {"queries": [], "answers": ""}),
                ("both empty objects", {"queries": {}, "answers": {}}),
                ("a query that is no pair", dict(good, queries=[{"a": 1, "b": 2}])),
                ("a query as text", dict(good, queries=["ab"])),
                ("a key that is no list", dict(good, queries=[["abcde", [0]]])),
                ("numbers that are no list", dict(good, queries=[[key, {}]])),
                ("numbers as text", dict(good, queries=[[key, ""]])),
                ("no object", [])):
            with self.subTest(wrong=name), self.assertRaises(_errors.WireError):
                _providers._status_answers(json.loads(json.dumps(value)))

    def test_a_wrong_fresh_answer_is_refused(self):
        row = {"name": "text", "available": True, "code": None, "message": None, "minimum_version": None,
               "reason": None, "remedy": None, "live_verified": None, "deferred_checks": [],
               "eligible_native_tools": []}
        refusal = {"raise_as": "setting", "code": "invalid_request", "message": "No.",
                   "reason": None, "tool": None, "remedy": None}

        def answer(**members):
            frame = {"type": "status", "id": "q", "refusal": None, "features": [row], **members}
            return _check.StatusFrames("q").accept(json.dumps(frame).encode())

        self.assertEqual(len(answer().features), 1)
        self.assertEqual(answer(refusal=refusal, features=[]).refusal, refusal)
        for name, members in (
                ("no rows", {"features": []}),
                ("a refusal beside rows", {"refusal": refusal}),
                ("a refusal as the run's result", {"refusal": dict(refusal, raise_as="result"), "features": []}),
                ("an unknown row name", {"features": [dict(row, name="bogus")]}),
                ("a row name twice", {"features": [row, row]}),
                ("rows that are no list", {"features": {}}),
                ("a refusal that is no object", {"refusal": [], "features": []}),
                ("row checks that are no list", {"features": [dict(row, deferred_checks={})]}),
                ("row tools as text", {"features": [dict(row, eligible_native_tools="")]})):
            with self.subTest(wrong=name), self.assertRaises(_errors.WireError):
                answer(**members)


if __name__ == "__main__":
    unittest.main()
