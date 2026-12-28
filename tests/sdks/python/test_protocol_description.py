"""The neutral frame description admits exactly what the protocol schemas admit.

Every frame of the shared files, and systematic changes of each, is judged twice:
by a plain reader of the description (`_description`) and by the JSON Schema
validator of the Rust tests (`fake-core --check-frames`).
"""

import json
import subprocess
import unittest

from _binaries import fake_core
from _description import Description, is_absolute
from _description_frames import SCHEMA_OF_TYPE, Changes, shared_frames
from _policy_cells import load_generator

generator = load_generator()


def schema_verdicts(frames: list[dict]) -> list[list[str]]:
    """The schema errors of each frame."""
    pairs = [[f"{SCHEMA_OF_TYPE[frame['type']]}.schema.json", frame] for frame in frames]
    done = subprocess.run([str(fake_core()), "--check-frames"], input=json.dumps(pairs).encode(),
                          capture_output=True, check=True)
    return json.loads(done.stdout)


def _framed(frame: object) -> bool:
    """Whether a changed frame still names its schema and is one the description reads.

    A sign-in result (`finished.auth`, `x-table: null`) has its own reader.
    """
    return (isinstance(frame, dict) and isinstance(frame.get("type"), str) and frame["type"] in SCHEMA_OF_TYPE
            and not (frame["type"] == "finished" and "auth" in frame))


class Reader:
    """A frame judged as an SDK reads it: the table its type and members pick."""

    def __init__(self):
        self.description = Description(generator.describe_frames())
        self.dispatch = generator.describe_dispatch()

    def tables(self, frame: dict) -> list:
        """The tables that may read `frame`, with the value each reads."""
        kind = frame["type"]
        if SCHEMA_OF_TYPE[kind] == "session-command":
            return [(self.description.tables["SESSION_COMMANDS"].tables[kind], frame)]
        chosen = self.dispatch[kind]
        if kind == "finished":
            chosen = [table for member, table in chosen.items() if member in frame]
        elif kind == "commands_done":
            chosen = list(chosen.values())  # one reader per operation; the schema admits either
        else:
            chosen = [chosen]
        return [(self.description.tables[name], frame) for name in chosen]

    def admits(self, frame: dict) -> bool:
        if not any(self.description.table(table, value) for table, value in self.tables(frame)):
            return False
        if frame["type"] != "session_event":
            return True
        data = self.description.tables["SESSION_DATA"].tables.get(frame["kind"])
        return data is not None and self.description.table(data, frame["data"])


    def pruned(self, frame: dict) -> dict:
        """`frame` without the members that the tables reading it do not know."""
        for table, _ in self.tables(frame):
            if self.description.table(table, frame):
                return self.description.known(table, frame)
        return frame


def _members(value: object, name: str = ""):
    """(member name, value) of every value in a frame; an item has the name of its array."""
    yield name, value
    if isinstance(value, dict):
        for key, item in value.items():
            yield from _members(item, key)
    elif isinstance(value, list):
        for item in value:
            yield from _members(item, name)


_TOKENS = {"protocol", "last_sequence", "ordinary_count"}
_PATHS = {"executable", "workspace", "profile", "inherited_from", "effective_root"}
_OPT_IN_CODES = set(generator.load("common")["x-opt-in"]["error_codes"])
_CONTENT_BYTES = generator.load("common")["x-limits"]["content_bytes"]


def _any_member(frame: dict, test) -> bool:
    return any(test(name, value) for name, value in _members(frame))


# The differences that stay, by whether the description admits the frame: each with its reason
# and a test of the frame. A reason that no frame needs any more fails the test.
REFUSED_BY_THE_DESCRIPTION = {
    "x-integer token or unsigned: a count is written as an integer, not as 1.0": lambda path, frame: _any_member(
        frame, lambda name, value: name in _TOKENS and type(value) is float),
    "x-check display_path and executable_path: an absolute path without control characters": lambda path, frame: _any_member(
        frame, lambda name, value: name in _PATHS and isinstance(value, str)
        and (not is_absolute(value) or not value.isprintable())),
    "x-max-bytes: a byte limit that the schema does not state": lambda path, frame: _any_member(
        frame, lambda name, value: isinstance(value, str) and len(value.encode()) > _CONTENT_BYTES),
    "x-names: a status row names a feature some registry knows": lambda path, frame: (
        frame["type"] == "status" and path == ("features", 0, "name")),
    "x-inventory: an inventory error carries no opt-in code": lambda path, frame: path[-2:] == ("error", "code")
        and _any_member(frame, lambda name, value: name == "code" and value in _OPT_IN_CODES),
    "x-frame: a reply names no review and carries only a valid usage summary": lambda path, frame: (
        frame["type"] == "approval_reply" and ("usage_summary" in frame or frame["request_id"].startswith("review:"))),
    "the validator compares integers beyond 64 bits as floating point": lambda path, frame: _any_member(
        frame, lambda name, value: type(value) is int and not -2**63 <= value < 2**64),
}
ADMITTED_BY_THE_DESCRIPTION = {
    "x-frame: an echoed operation ID and a setup page are read as any short string": lambda path, frame: (
        path[:1] in (("cli_update",), ("install_cli",)) and path[1:] in (("operation_id",), ("setup_url",))),
    "x-payload: a nested payload has its own reader": lambda path, frame: bool(
        {"operation_facts_v1", "status_answers", "report"} & set(path)),
    "format date-time: a time is parsed later": lambda path, frame: path[-1:] == ("resets_at",),
}


class ProtocolDescriptionTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.reader = Reader()
        cls.frames = shared_frames()
        cls.changes = list(Changes(cls.frames))

    def differences(self, cases: list) -> list:
        """(change, path, frame, admitted by the description) where the two verdicts differ."""
        verdicts = schema_verdicts([frame for _, _, frame in cases])
        found = [(change, path, frame, read) for (change, path, frame), errors in zip(cases, verdicts)
                 if (read := self.reader.admits(frame)) != (not errors)]
        # Unknown members stay ignorable: without them the schema must admit the frame too.
        extended = [index for index, case in enumerate(found) if case[3] and self.reader.pruned(case[2]) != case[2]]
        pruned = schema_verdicts([self.reader.pruned(found[index][2]) for index in extended])
        ignorable = {index for index, errors in zip(extended, pruned) if not errors}
        return [case for index, case in enumerate(found) if index not in ignorable]

    def test_the_description_admits_what_the_schemas_admit(self):
        self.assertEqual(set(self.reader.dispatch), {kind for kind in SCHEMA_OF_TYPE
                                                     if SCHEMA_OF_TYPE[kind] != "session-command"})
        cases = [case for case in [("shared", (), frame) for frame in self.frames] + self.changes if _framed(case[2])]
        differences, used = {}, set()
        for change, path, frame, read in self.differences(cases):
            allowed = ADMITTED_BY_THE_DESCRIPTION if read else REFUSED_BY_THE_DESCRIPTION
            reasons = [reason for reason, test in allowed.items() if test(path, frame)]
            used.update(reasons)
            if not reasons:
                key = (frame["type"], change, tuple("*" if type(part) is int else part for part in path), read)
                differences.setdefault(key, json.dumps(frame)[:600])
        shown = "\n".join(f"{key}\n    {frame}" for key, frame in list(differences.items())[:60])
        self.assertFalse(differences, f"{len(differences)} kinds of difference, {len(cases)} frames:\n{shown}")
        self.assertEqual(used, {*REFUSED_BY_THE_DESCRIPTION, *ADMITTED_BY_THE_DESCRIPTION})

    def test_every_table_has_a_shared_frame_it_admits(self):
        """A table no frame reaches would be compared on refusals only."""
        frames = [frame for frame in self.frames if _framed(frame)]
        verdicts = schema_verdicts(frames)
        valid = [frame for frame, errors in zip(frames, verdicts) if not errors]
        reached = {"SESSION_DATA:" + frame["kind"] for frame in valid if frame["type"] == "session_event"}
        for frame in valid:
            for table, value in self.reader.tables(frame):
                if self.reader.description.table(table, value):
                    reached.add(next(name for name, each in self.reader.description.tables.items() if each is table)
                                if SCHEMA_OF_TYPE[frame["type"]] != "session-command" else
                                "SESSION_COMMANDS:" + frame["type"])
        tables = self.reader.description.tables
        expected = {name for name in tables if name.endswith(("HELLO", "EVENT", "_FINISHED", "STATUS", "CHECKED", "_DONE"))}
        expected |= {f"{name}:{kind}" for name in ("SESSION_DATA", "SESSION_COMMANDS") for kind in tables[name].tables}
        self.assertEqual(expected - reached, set())


if __name__ == "__main__":
    unittest.main()
