"""The neutral frame description admits exactly what the protocol schemas admit.

Every frame of the shared files, and systematic changes of each, is judged twice:
by a plain reader of the description (`_description`) and by the JSON Schema
validator of the Rust tests (`fake-core --check-frames`). Each reader of a frame
is judged alone, and the members of each table are compared with the schema's.
"""

import json
import os
import subprocess
import unittest
from concurrent.futures import ThreadPoolExecutor

from _binaries import fake_core
from _description import Description, Frame
from _description_exceptions import EXCEPTIONS, repaired
from _description_frames import (SCHEMA_OF_TYPE, Changes, _below, _expand, _schema, closed, pruned, root,
                                 shared_frames, unique_members)
from _policy_cells import load_generator

generator = load_generator()
from protocol_writers.model import (FORBIDDEN, EveryMember, Items, Payload, Positions, Table,  # noqa: E402
                                    Variants)

# Members whose nested document the description does not hold: a reader hands it back unread.
OPAQUE = {"operation_facts_v1", "feature_checks"}
# By the frame type, the variants that read its `data` by its `kind`.
DATA_OF_TYPE = {"session_event": "SESSION_DATA", "auth_event": "AUTH_DATA"}


def schema_errors(frames: list[dict]) -> list[list[str]]:
    """The schema errors of each frame, asked in batches that run side by side."""
    pairs = [f'["{SCHEMA_OF_TYPE[frame["type"]]}.schema.json",{json.dumps(frame, ensure_ascii=False)}]'
             for frame in frames]
    core = str(fake_core())  # once: parallel workers would race to build it
    workers = os.cpu_count() or 1
    size = max(1, len(pairs) // workers + 1)
    batches = [pairs[start:start + size] for start in range(0, len(pairs), size)]

    def ask(batch: list) -> list:
        done = subprocess.run([core, "--check-frames"], input=f"[{','.join(batch)}]".encode(),
                              capture_output=True, check=True)
        answers = json.loads(done.stdout)
        if len(answers) != len(batch):
            raise AssertionError(f"{len(answers)} answers for {len(batch)} frames")
        return answers

    with ThreadPoolExecutor(workers) as pool:
        return [errors for answers in pool.map(ask, batches) for errors in answers]


def barrier_codes() -> dict:
    """The error codes of each reader of the barrier, as the schemas state them."""
    definitions = generator.load("common")["$defs"]

    def codes(name: str) -> list:
        node = definitions[name]
        return node.get("enum") or [code for entry in node["anyOf"]
                                    for code in entry.get("enum") or codes(entry["$ref"].rsplit("/", 1)[1])]

    stated = generator.load("commands-done")["properties"]["error_code"]["x-codes"]
    return {reader: [code for name in names for code in codes(name)] for reader, names in stated.items()}


def barrier_frames() -> list[dict]:
    """A failed barrier with every code any reader knows."""
    codes = dict.fromkeys(code for listed in barrier_codes().values() for code in listed)
    return [{"type": "commands_done", "session_ref": "s1", "provider": "codex", "last_sequence": 0,
             "ordinary_count": 0, "close_id": None, "status": "failed", "error_code": code} for code in codes]


def _framed(frame: object) -> bool:
    """Whether a frame still names its schema and is one the description reads."""
    return isinstance(frame, dict) and isinstance(frame.get("type"), str) and frame["type"] in SCHEMA_OF_TYPE


class Reader:
    """A frame judged as each SDK reader of its type reads it."""

    def __init__(self):
        self.description = Description(generator.describe_frames())
        self.dispatch = generator.describe_dispatch()
        self.codes = barrier_codes()

    def readers(self, kind: str) -> dict:
        """The table of each reader of a frame type."""
        tables = self.description.tables
        if SCHEMA_OF_TYPE[kind] == "session-command":
            commands = tables["SESSION_COMMANDS"]
            return {kind: commands.tables.get(kind if commands.by == "type" else None, Table({}, closed=True))}
        chosen = self.dispatch[kind]
        chosen = chosen if isinstance(chosen, dict) else {kind: chosen}
        return {reader: tables[name] for reader, name in chosen.items()}

    def admits(self, frame: Frame) -> dict[str, bool]:
        """Each reader's verdict."""
        self.description.twice = frame.twice
        value = frame.value
        verdicts = {reader: self.description.table(table, value) for reader, table in self.readers(value["type"]).items()}
        kind = value["type"]
        if kind in DATA_OF_TYPE and verdicts[kind]:
            variants = self.description.tables[DATA_OF_TYPE[kind]]
            data = variants.tables.get(value.get(variants.by))
            verdicts[kind] = data is not None and self.description.table(data, value.get("data"))
        return verdicts

    def expected(self, frame: dict, errors: list) -> dict[str, bool]:
        """Each reader's verdict by the schemas."""
        kind = frame["type"]
        if kind == "finished":
            return {reader: not errors and reader in frame for reader in self.dispatch[kind]}
        if kind == "commands_done":
            code = frame.get("error_code")
            return {reader: not errors and (code is None or code in self.codes[reader]) for reader in self.dispatch[kind]}
        return dict.fromkeys(self.readers(kind), not errors)

    def judged(self, frames: list[dict]) -> list[tuple]:
        """(wrong readers, schema errors, read verdicts) of each frame."""
        found = []
        with ThreadPoolExecutor(1) as beside:  # the validators run while this process reads
            answers = beside.submit(schema_errors, frames)
            reads = [self.admits(Frame(json.dumps(frame, ensure_ascii=False))) for frame in frames]
        for frame, errors, read in zip(frames, answers.result(), reads):
            want = self.expected(frame, errors)
            found.append(({reader for reader in read if read[reader] != want[reader]}, errors, read))
        return found

    def differences(self, cases: list, used: dict | None = None) -> list:
        """The cases (change, path, frame) that no rule of the comparison accepts. `used`
        gets each exception with whether its good value was admitted."""
        wrong = [(case, *verdict) for case, verdict in zip(cases, self.judged([frame for *_, frame in cases]))
                 if verdict[0]]
        # A member that no schema knows is ignorable: the frame without it has to agree.
        cut = {index: pruned(case[2], root(case[2])) for index, (case, readers, errors, read) in enumerate(wrong)
               if all(read[reader] for reader in readers)}
        cut = {index: frame for index, frame in cut.items() if frame != wrong[index][0][2]}
        judged = dict(zip(cut, self.judged(list(cut.values()))))
        open_cases = [((*case[:2], cut.get(index, case[2])), errors if index not in judged else judged[index][1])
                      for index, (case, _, errors, _) in enumerate(wrong) if index not in judged or judged[index][0]]
        repairs = [repaired(case[2]) for case, _ in open_cases]
        left = []
        for (case, errors), (matched), after in zip(open_cases, [found for _, found in repairs],
                                                    self.judged([frame for frame, _ in repairs])):
            said = all(any(each.error and each.error in error for each in matched) for error in errors) if errors \
                else all(each.error is None for each in matched)
            if not matched or after[0] or not said:
                left.append(case)
            elif used is not None:
                for each in matched:
                    used[each] = used.get(each, False) or any(after[2].values())
        return left


class ProtocolDescriptionTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.reader = Reader()
        cls.frames = shared_frames() + barrier_frames()

    def test_the_description_admits_what_the_schemas_admit(self):
        self.assertEqual(set(self.reader.dispatch), {kind for kind in SCHEMA_OF_TYPE
                                                     if SCHEMA_OF_TYPE[kind] != "session-command"})
        cases = [("shared", (), frame) for frame in self.frames] + list(Changes(self.frames))
        cases = [case for case in cases if _framed(case[2])]
        used: dict = {}
        differences = {}
        for change, path, frame in self.reader.differences(cases, used):
            key = (frame["type"], change, tuple("*" if type(part) is int else part for part in path))
            differences.setdefault(key, json.dumps(frame)[:600])
        shown = "\n".join(f"{key}\n    {frame}" for key, frame in list(differences.items())[:60])
        self.assertFalse(differences, f"{len(differences)} kinds of difference, {len(cases)} frames:\n{shown}")
        # Every exception is needed, and its good value is one that both admit.
        self.assertEqual([(each.kind, each.path) for each in EXCEPTIONS if not used.get(each)], [])

    def test_every_table_and_code_has_a_frame_it_admits(self):
        """A table no frame reaches would be compared on refusals only."""
        frames = [frame for frame in self.frames if _framed(frame)]
        reached, codes = set(), {reader: set() for reader in self.reader.codes}
        for frame, (wrong, errors, read) in zip(frames, self.reader.judged(frames)):
            for reader, table in self.reader.readers(frame["type"]).items():
                if errors or not read[reader]:
                    continue
                reached.add(f"SESSION_COMMANDS:{reader}" if SCHEMA_OF_TYPE[frame["type"]] == "session-command" else
                            f"{DATA_OF_TYPE[frame['type']]}:{frame['kind']}" if frame["type"] in DATA_OF_TYPE else id(table))
                if frame["type"] in DATA_OF_TYPE:
                    reached.add(id(table))
                if frame["type"] == "commands_done":
                    codes[reader].add(frame["error_code"])
        tables = self.reader.description.tables
        expected = {id(table) for reader in ("hello", "event", "finished", "auth_event", "status", "checked",
                                                  "commands_done")
                    for table in self.reader.readers(reader).values()}
        expected |= {f"{name}:{kind}" for name in (*DATA_OF_TYPE.values(), "SESSION_COMMANDS")
                     for kind in tables[name].tables}
        self.assertEqual(expected - reached, set())
        for reader, listed in self.reader.codes.items():
            self.assertEqual(set(listed) - codes[reader], set(), reader)

    def test_each_table_knows_the_members_of_its_schema(self):
        self.assertEqual(member_differences(self.reader.description), [])

    def test_each_variant_is_picked_by_the_discriminator_of_its_schemas(self):
        tables = self.reader.description.tables
        self.assertEqual({name: {tables[name].by} for name, table in tables.items() if isinstance(table, Variants)},
                         discriminators())

    def test_a_table_read_on_its_own_refuses_another_frame_type(self):
        for name in ("STATUS", "CHECKED"):
            table = self.reader.description.tables[name]
            frame = next(frame for frame in self.frames if frame["type"] == name.lower()
                         and self.reader.description.table(table, frame))
            self.assertTrue(self.reader.description.table(table, frame), name)
            self.assertFalse(self.reader.description.table(table, {**frame, "type": "hello"}), name)

    def test_a_member_the_schemas_call_unique_is_refused_when_written_twice(self):
        unrefused = []
        frames = [frame for frame in self.frames if _framed(frame)]
        places = {}
        for frame, (_, errors, read) in zip(frames, self.reader.judged(frames)):
            if not errors:
                for reader in (reader for reader in read if read[reader]):
                    for path in unique_members(frame, root(frame)):
                        key = (frame["type"], reader, tuple("*" if type(part) is int else part for part in path))
                        places.setdefault(key, (frame, path))
        for (_, reader, shown), (frame, path) in places.items():
            # A reader of `finished` or of the barrier reads its own member only.
            if frame["type"] == "finished" and shown[0] != "type" and reader not in (shown[0], "type"):
                continue
            if self.reader.admits(Frame(written_twice(frame, path)))[reader]:
                unrefused.append((reader, shown))
        self.assertEqual(unrefused, [])

    def test_the_tables_without_a_frame_of_their_own_equal_the_ones_inside_others(self):
        tables = self.reader.description.tables
        rows = tables["STATUS"].members["features"].inner.each
        self.assertEqual(set(tables["STATUS_ROW"].members), set(rows.members))
        for name, field in tables["STATUS_ROW"].members.items():
            self.assertEqual((field.check, field.required), (rows.members[name].check, rows.members[name].required))
        self.assertEqual((tables["STATUS_ROW"].closed, tables["STATUS_ROW"].rules), (rows.closed, rows.rules))
        self.assertEqual(tables["WINDOW"].members, tables["PROVIDER_INFO"].members["limits"].inner.each.members)
        query = _schema("status")["$defs"]["status_answers"]["properties"]["queries"]["items"]["prefixItems"][0]
        answers = tables["PROVIDER_INFO"].members["status_answers"].inner.shape
        key = answers.members["queries"].inner.each.fields[0].inner
        for field, node in zip(key.fields, query["prefixItems"], strict=True):
            enum = [value for _, each in _expand("status", node) for value in each.get("enum", [])]
            listed = [value for value in enum if value is not None]
            stated = field.check.args[0]
            self.assertEqual(stated.kind, "is_bool" if listed == [True, False] else "one_of")
            if stated.kind == "one_of":
                self.assertEqual(list(stated.args), listed)

    def test_the_reader_reads_raw_json(self):
        hello = '{"type":"hello","protocol":%s,"core_version":"1.2.3"}'
        window = '{"type":"finished","providers":[],"truncated":%s}'
        for text, admitted in (
            (hello % "1", True), (hello % "1.0", False), (hello % "1e0", False),
            (hello % "1" + "", True), ((hello % "1")[:-1] + ',"core_version":"1.2.3"}', True),
            ((hello % "1")[:-1] + ',"type":"hello"}', False),
        ):
            self.assertEqual(self.reader.admits(Frame(text))["hello"], admitted, text)
        description = self.reader.description
        for text, admitted in (('{"a":100}', True), ('{"a":100.0000000000000000001}', False)):
            frame = Frame(text)
            self.assertEqual(description.field(_percent(description), frame.value["a"]), admitted, window % text)
        report = description.tables["EVENT"].members["report"]
        limit = report.inner.limit
        base = '{"name":"n","fields":{"a":%s}}'
        room = limit - len('{"name":"n","fields":{"a":""}}')
        for text, admitted in (
            (base % ('"' + "x" * room + '"'), True), (base % ('"' + "x" * (room + 1) + '"'), False),
            (base % ("1." + "0" * (limit - len(base % ""))), False), (base % '1,"a":2', False),
            ('{"name":"n","name":"n","fields":{}}', False),
        ):
            frame = Frame(text)
            description.twice = frame.twice
            self.assertEqual(description.field(report, frame.value), admitted, text[:80])


def written_twice(value: object, path: tuple) -> str:
    """The JSON text of `value` with the member at `path` written twice."""
    head, rest = path[0], path[1:]
    if isinstance(value, list):
        return "[%s]" % ",".join(written_twice(item, rest) if index == head else json.dumps(item)
                                 for index, item in enumerate(value))
    members = [f"{json.dumps(name)}:{written_twice(item, rest) if rest and name == head else json.dumps(item)}"
               for name, item in value.items()]
    if not rest:
        members.append(f"{json.dumps(head)}:{json.dumps(value[head])}")
    return "{%s}" % ",".join(members)


def _percent(description):
    return description.tables["WINDOW"].members["used_percent"]


def member_differences(description: Description) -> list:
    """(place, the schema's members, the table's members) wherever a table knows other
    members than its schema, both read apart from each other."""
    found: list = []

    def walk(table: Table, nodes: list, place: str) -> None:
        listed = {name for _, node in nodes for name, child in node.get("properties", {}).items()
                  if not (isinstance(child, dict) and child.get("x-forbidden"))}
        known = {name for name, field in {**table.head, **table.members}.items() if field != FORBIDDEN}
        listed -= {name for _, node in nodes for name in node.get("x-inventory", {}).get("forbidden", ())}
        if table.closed != closed(nodes):
            found.append((place, "closed", table.closed))
        if listed != known:
            found.append((place, sorted(listed), sorted(known)))
        for name, field in table.members.items():
            if field != FORBIDDEN and name not in OPAQUE:
                inside(field.inner, _below(nodes, name), f"{place}.{name}")

    def inside(inner: object, nodes: list, place: str) -> None:
        match description.resolve(inner):
            case Table() as table:
                walk(table, nodes, place)
            case Items(each=each) if each is not None:
                inside(each, _below(nodes, 0), f"{place}.*")
            case Positions(fields=fields):
                for index, field in enumerate(fields):
                    inside(field.inner, _below(nodes, index), f"{place}.{index}")
            case EveryMember(field=field):
                inside(field.inner, _below(nodes, "any"), f"{place}.*")
            case Payload(shape=shape) if shape is not None:
                walk(shape, nodes, place)
            case _:
                beneath = [*nodes, *_below(nodes, 0)]
                if any("properties" in node for _, node in beneath) and place not in ("SESSION_EVENT.data", "AUTH_EVENT.data"):
                    found.append((place, "no table", None))

    for name, (stem, node) in table_schemas().items():
        table = description.tables[name[0]]
        walk(table.tables[name[1]] if isinstance(table, Variants) else table, list(_expand(stem, node)),
             name[0] if name[1] is None else f"{name[0]}:{name[1]}")
    return found


def discriminators() -> dict:
    """By each family of variants, the member whose constant every one of its schemas states."""
    commands = [branch["properties"] for branch in _schema("session-command")["oneOf"]]
    events = [rule["if"]["properties"] for rule in _schema("session-event")["allOf"] if "data" in rule["then"]["properties"]]
    challenges = [branch["properties"] for branch in _schema("auth-event")["oneOf"]]
    by = {name: set.intersection(*({member for member, node in stated.items() if "const" in node} for stated in found))
          for name, found in (("SESSION_COMMANDS", commands), ("SESSION_DATA", events))}
    # A sign-in event's sequence and action are constants too; its kind alone differs in each branch.
    by["AUTH_DATA"] = {member for member in set.intersection(*(set(stated) for stated in challenges))
                       if len({stated[member].get("const") for stated in challenges}) == len(challenges)}
    return by


def table_schemas() -> dict:
    """The schema of each dispatched table, by (table, variant)."""
    found = {(name, None): (stem, _schema(stem)) for name, stem in (
        ("HELLO", "hello"), ("EVENT", "event"), ("STATUS", "status"), ("CHECKED", "checked"),
        ("SESSION_EVENT", "session-event"), ("COMMANDS_DONE", "commands-done"), ("AUTH_EVENT", "auth-event"),
        ("RUN_COMMANDS_DONE", "commands-done"))}
    for branch in _schema("finished")["oneOf"]:
        if branch["x-table"]:
            found[f"{branch['x-table']}_FINISHED", None] = ("finished", branch)
    for branch in _schema("session-command")["oneOf"]:
        found["SESSION_COMMANDS", branch["properties"]["type"]["const"]] = ("session-command", branch)
    for branch in _schema("auth-event")["oneOf"]:
        found["AUTH_DATA", branch["properties"]["kind"]["const"]] = ("auth-event", branch["properties"]["data"])
    for rule in _schema("session-event")["allOf"]:
        data = rule["then"]["properties"].get("data")
        if data:
            found["SESSION_DATA", rule["if"]["properties"]["kind"]["const"]] = ("session-event", data)
    return found


if __name__ == "__main__":
    unittest.main()
