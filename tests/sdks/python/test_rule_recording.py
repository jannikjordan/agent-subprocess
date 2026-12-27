"""The public Python API answers every setting as recorded.

The table of cases is tests/conformance/rules/cases.json, the answers are in
recording.json next to it, one section per system. A change of a rule, a text
or the order of checks shows here; a wanted change is recorded again.

`record` and `check` ask every case. The tests ask every case on Linux, and
elsewhere those `_rule_selection` picks.

Usage:
  python tests/sdks/python/test_rule_recording.py record
  python tests/sdks/python/test_rule_recording.py check
  python -m unittest test_rule_recording test_rule_recording_chats
"""

import argparse
import asyncio
import json
import os
import subprocess
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from _rule_answers import QUERY_SHARDS, SHARDS, SYSTEM, Recorder, synthetic_host
from _rule_facts import _queries
from _rule_file import cases, inline, load, pack, write
from _rule_intended import apply
from _rule_older_core import CASES_PER_SYSTEM, answers, check_refusals, covered
from _rule_replay import replaying
from _rule_selection import SKIPPED, Selection, selection
from _rule_values import RECORDING
from test_conformance import json_equal

GROUPS = (*SHARDS, *QUERY_SHARDS)
# The sections of the provider groups; every other section is a query.
_CHAT_SECTIONS = ("run", "open_session", "accepted", "policy")
_GROUP_SECONDS = 900
# `every` starts a core for tens of thousands of questions, slow on Windows.
_EVERY_GROUP_SECONDS = 3600
# Differences listed per failure; the first ones show the cause.
_SHOWN = 15


def answer_group(group: str, every: bool) -> dict:
    """The inline sections of one group of this system, asked anew."""
    with synthetic_host() as (root, workspace, fake):
        async def ask():
            recorder = Recorder(root, workspace, fake, Selection() if every else selection(SYSTEM))
            sections = await recorder.record(group)
            return inline(sections, recorder.outcomes.items, recorder.statuses.items)

        return asyncio.run(ask())


def _worker(group: str, folder: Path, every: bool) -> dict:
    """One group asked in its own process, whose environment its cases may change."""
    target = folder / f"{group.replace('/', '-')}.json"
    options = ["--every"] if every else []
    finished = subprocess.run([sys.executable, __file__, "group", group, str(target), *options], check=False,
                              capture_output=True, text=True, errors="replace",
                              timeout=_EVERY_GROUP_SECONDS if every else _GROUP_SECONDS)
    if finished.returncode:
        raise RuntimeError(f"The {group} cases could not be asked.\n{finished.stderr[-4000:]}")
    return json.loads(target.read_text("utf-8"))


def answer_this_system(groups: tuple[str, ...], every: bool) -> dict:
    """The inline sections of this system, the groups side by side."""
    workers = max(1, min(len(groups), (os.cpu_count() or 2) // 2))
    result: dict = {}
    with tempfile.TemporaryDirectory() as folder, ThreadPoolExecutor(workers) as pool:
        for sections in pool.map(lambda group: _worker(group, Path(folder), every), groups):
            for name, cases_of in sections.items():
                result.setdefault(name, {}).update(cases_of)
    return result


def record() -> None:
    """Replace this system's section; the other systems keep their answers."""
    found = answer_this_system(GROUPS, every=True)
    stored = load(complete=False)
    systems = {name: inline(sections, stored["outcomes"], stored["statuses"], stored["blocks"])
               for name, sections in stored["systems"].items() if name != SYSTEM}
    write(pack({**systems, SYSTEM: found}, stored))


def differences(groups: tuple[str, ...], every: bool) -> tuple[list, int]:
    """The (case, recorded, answered) of `groups` that differ, and how many cases
    were asked."""
    stored = load()
    expected = cases(inline(stored["systems"][SYSTEM], stored["outcomes"], stored["statuses"], stored["blocks"]))
    check_refusals(expected)
    older = [key for key in expected if covered(key)]
    if len(older) != CASES_PER_SYSTEM:
        raise RuntimeError(f"{len(older)} recorded cases lack a feature, {CASES_PER_SYSTEM} expected.")
    with replaying():
        expected.update(answers(older, _queries))
    apply(expected)
    chats = not set(groups) & set(QUERY_SHARDS)
    if groups != GROUPS:
        expected = {key: answer for key, answer in expected.items()
                    if (key.split(" ", 1)[0] in _CHAT_SECTIONS) is chats}
    may_skip = (Selection() if every else selection(SYSTEM)).left_out(expected)
    # Through JSON once, so tuples compare as the stored lists do.
    found = json.loads(json.dumps(cases(answer_this_system(groups, every))))
    skipped = {key for key, answer in found.items() if answer == SKIPPED}

    def differs(key: str) -> bool:
        # A missing case is not a null answer, and only a left out one may be unasked.
        if key not in expected or key not in found or (key in skipped) != (key in may_skip):
            return True
        # json_equal keeps True apart from 1.
        return key not in skipped and not json_equal(found[key], expected[key])

    different = sorted(filter(differs, expected.keys() | found.keys()))
    asked = len(found) - len(skipped)
    if not different and asked != len(expected) - len(may_skip):
        raise RuntimeError(f"{asked} cases asked, {len(expected) - len(may_skip)} expected.")
    return [(key, expected.get(key), found.get(key)) for key in different], asked


def compare(test: unittest.TestCase, groups: tuple[str, ...]) -> None:
    """Ask the cases of `groups` this system takes and compare them with its recording."""
    different, _ = differences(groups, every=False)
    test.assertEqual([], different[:_SHOWN], f"{len(different)} cases differ from {RECORDING.name}.")


def check() -> int:
    """Compare every case of this system."""
    different, asked = differences(GROUPS, every=True)
    for key, recorded, answered in different[:_SHOWN]:
        print(f"{key}\n  recorded {json.dumps(recorded)[:300]}\n  answered {json.dumps(answered)[:300]}")
    print(f"{SYSTEM}: {asked} cases asked, {len(different)} differ from {RECORDING.name}.")
    return 1 if different else 0


class RuleRecordingTest(unittest.TestCase):
    """The query sections; the chats are in test_rule_recording_chats."""
    maxDiff = None

    def test_every_query_answers_as_recorded(self):
        compare(self, QUERY_SHARDS)


def main(arguments: list[str]) -> None:
    """Run the command line; see the module docstring."""
    class Parser(argparse.ArgumentParser):
        def format_help(self) -> str:
            summary = __doc__.split("\n\n", 1)[0]
            return f"{summary}\n\nUsage:{super().format_help().removeprefix('usage:')}"

    parser = Parser(prog="test_rule_recording.py")
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("record", help="record this system's answers")
    commands.add_parser("check", help="compare every case of this system, not only the selected ones")
    group = commands.add_parser("group", help="write one group's answers, as the workers do")
    group.add_argument("name", choices=GROUPS)
    group.add_argument("target", type=Path)
    group.add_argument("--every", action="store_true", help="ask every case")
    options = parser.parse_args(arguments)
    if options.command == "record":
        record()
    elif options.command == "check":
        sys.exit(check())
    else:
        options.target.write_text(json.dumps(answer_group(options.name, options.every)), "utf-8")


if __name__ == "__main__":
    main(sys.argv[1:])
