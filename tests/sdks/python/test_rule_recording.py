"""The public Python API answers every setting as recorded.

The table of cases is tests/conformance/rules/cases.json, the answers are in
recording.json next to it, one section per system. A change of a rule, a text
or the order of checks shows here; a wanted change is recorded again.

Usage:
  python tests/sdks/python/test_rule_recording.py record
  python -m unittest test_rule_recording
"""

import argparse
import asyncio
import json
import sys
import unittest

from _rule_answers import SYSTEM, Recorder, synthetic_host
from _rule_file import cases, inline, load, pack, write
from _rule_values import RECORDING

# Differences listed per failure; the first ones show the cause.
_SHOWN = 15


def answer_this_system() -> dict:
    """The inline sections of this system, asked anew."""
    with synthetic_host() as (root, workspace, fake):
        async def ask():
            recorder = Recorder(root, workspace, fake)
            sections = await recorder.record()
            return inline(sections, recorder.outcomes.items, recorder.statuses.items)

        return asyncio.run(ask())


def record() -> None:
    """Replace this system's section; the other systems keep their answers."""
    found = answer_this_system()
    stored = load()
    systems = {name: inline(sections, stored["outcomes"], stored["statuses"], stored["blocks"])
               for name, sections in stored["systems"].items() if name != SYSTEM}
    write(pack({**systems, SYSTEM: found}, stored))


class RuleRecordingTest(unittest.TestCase):
    maxDiff = None

    def test_every_case_answers_as_recorded(self):
        stored = load()
        self.assertIn(SYSTEM, stored["systems"], f"{RECORDING.name} has no section for {SYSTEM}. "
                      "Run `python tests/sdks/python/test_rule_recording.py record` there.")
        expected = cases(inline(stored["systems"][SYSTEM], stored["outcomes"], stored["statuses"], stored["blocks"]))
        # Through JSON once, so tuples compare as the stored lists do.
        found = json.loads(json.dumps(cases(answer_this_system())))
        different = sorted(key for key in expected.keys() | found.keys() if expected.get(key) != found.get(key))
        self.assertEqual(
            [], [(key, expected.get(key), found.get(key)) for key in different[:_SHOWN]],
            f"{len(different)} cases differ from {RECORDING.name}.",
        )


def main(arguments: list[str]) -> None:
    """Run the command line; see the module docstring."""
    class Parser(argparse.ArgumentParser):
        def format_help(self) -> str:
            summary = __doc__.split("\n\n", 1)[0]
            return f"{summary}\n\nUsage:{super().format_help().removeprefix('usage:')}"

    parser = Parser(prog="test_rule_recording.py")
    parser.add_subparsers(dest="command", required=True).add_parser("record", help="record this system's answers")
    parser.parse_args(arguments)
    record()


if __name__ == "__main__":
    main(sys.argv[1:])
