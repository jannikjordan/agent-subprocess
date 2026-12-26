"""Regenerate public_api_snapshot.json from the importable package.

Usage: make_api_snapshot.py [--help]

Run it with the checkout's SDK on the path, after test_public_api.py named
the added, removed and changed members and the change was reviewed:
PYTHONPATH=src/sdks/python/src python3 tests/sdks/python/make_api_snapshot.py
"""

import sys

from test_public_api import SNAPSHOT, render, snapshot


def main(arguments: list[str]) -> int:
    if arguments == ["--help"]:
        print(__doc__.strip())
        return 0
    if arguments:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    SNAPSHOT.write_text(render(snapshot()), "utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
