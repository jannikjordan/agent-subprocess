"""The public Python API answers every setting as recorded.

The table of cases is tests/conformance/rules/cases.json, the answers are in
recording.json next to it, one section per system. A change of a rule, a text
or the order of checks shows here; a wanted change is recorded again.

Usage:
  python tests/sdks/python/test_rule_recording.py record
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

from _rule_answers import SYSTEM, Recorder, synthetic_host
from _rule_file import cases, inline, load, pack, write
from _rule_values import PROVIDERS, RECORDING
from test_conformance import json_equal

GROUPS = (*PROVIDERS, "queries")
# The sections of the provider groups; every other section is a query.
_CHAT_SECTIONS = ("run", "open_session", "accepted", "policy")
_GROUP_SECONDS = 900
# Differences listed per failure; the first ones show the cause.
_SHOWN = 15


def answer_group(group: str) -> dict:
    """The inline sections of one group of this system, asked anew."""
    with synthetic_host() as (root, workspace, fake):
        async def ask():
            recorder = Recorder(root, workspace, fake)
            sections = await recorder.record(group)
            return inline(sections, recorder.outcomes.items, recorder.statuses.items)

        return asyncio.run(ask())


def _worker(group: str, folder: Path) -> dict:
    """One group asked in its own process, whose environment its cases may change."""
    target = folder / f"{group}.json"
    finished = subprocess.run([sys.executable, __file__, "group", group, str(target)], check=False,
                              capture_output=True, text=True, errors="replace", timeout=_GROUP_SECONDS)
    if finished.returncode:
        raise RuntimeError(f"The {group} cases could not be asked.\n{finished.stderr[-4000:]}")
    return json.loads(target.read_text("utf-8"))


def answer_this_system(groups: tuple[str, ...] = GROUPS) -> dict:
    """The inline sections of this system, the groups side by side."""
    workers = max(1, min(len(groups), (os.cpu_count() or 2) // 2))
    result: dict = {}
    with tempfile.TemporaryDirectory() as folder, ThreadPoolExecutor(workers) as pool:
        for sections in pool.map(lambda group: _worker(group, Path(folder)), groups):
            for name, cases_of in sections.items():
                result.setdefault(name, {}).update(cases_of)
    return result


def record() -> None:
    """Replace this system's section; the other systems keep their answers."""
    found = answer_this_system()
    stored = load()
    systems = {name: inline(sections, stored["outcomes"], stored["statuses"], stored["blocks"])
               for name, sections in stored["systems"].items() if name != SYSTEM}
    write(pack({**systems, SYSTEM: found}, stored))


def compare(test: unittest.TestCase, groups: tuple[str, ...]) -> None:
    """Ask `groups` anew and compare their cases with this system's recording."""
    stored = load()
    test.assertIn(SYSTEM, stored["systems"], f"{RECORDING.name} has no section for {SYSTEM}. "
                  "Run `python tests/sdks/python/test_rule_recording.py record` there.")
    expected = cases(inline(stored["systems"][SYSTEM], stored["outcomes"], stored["statuses"], stored["blocks"]))
    chats = "queries" not in groups
    expected = {key: answer for key, answer in expected.items() if (key.split(" ", 1)[0] in _CHAT_SECTIONS) is chats}
    # Through JSON once, so tuples compare as the stored lists do.
    found = json.loads(json.dumps(cases(answer_this_system(groups))))
    # json_equal keeps True apart from 1; a missing case is not a null answer.
    different = sorted(key for key in expected.keys() | found.keys()
                       if key not in expected or key not in found or not json_equal(found[key], expected[key]))
    test.assertEqual(
        [], [(key, expected.get(key), found.get(key)) for key in different[:_SHOWN]],
        f"{len(different)} cases differ from {RECORDING.name}.",
    )


class RuleRecordingTest(unittest.TestCase):
    """The query sections; the chats are in test_rule_recording_chats."""
    maxDiff = None

    def test_every_query_answers_as_recorded(self):
        compare(self, ("queries",))


def main(arguments: list[str]) -> None:
    """Run the command line; see the module docstring."""
    class Parser(argparse.ArgumentParser):
        def format_help(self) -> str:
            summary = __doc__.split("\n\n", 1)[0]
            return f"{summary}\n\nUsage:{super().format_help().removeprefix('usage:')}"

    parser = Parser(prog="test_rule_recording.py")
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("record", help="record this system's answers")
    group = commands.add_parser("group", help="write one group's answers, as the workers do")
    group.add_argument("name", choices=GROUPS)
    group.add_argument("target", type=Path)
    options = parser.parse_args(arguments)
    if options.command == "record":
        record()
    else:
        options.target.write_text(json.dumps(answer_group(options.name)), "utf-8")


if __name__ == "__main__":
    main(sys.argv[1:])
