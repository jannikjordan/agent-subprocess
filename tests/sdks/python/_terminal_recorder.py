"""Stand in for a provider CLI: record its session, group and terminal, then become the real fake.

Usage: `<copy of this file> [provider arguments...]`

A copy needs a shebang line, because a sign-in probe accepts one executable
without fixed arguments; `record_terminal` in test_core_terminal.py adds it. The
fake CLI replaces this process, so the PID and with it the group stay.
"""

import json
import os
import sys


def opens_terminal():
    """Whether this process has a controlling terminal it can open."""
    try:
        os.close(os.open("/dev/tty", os.O_RDWR | os.O_NOCTTY))
    except OSError:
        return False
    return True


def main():
    own = os.path.abspath(__file__)
    before = opens_terminal()
    # A session leader without a terminal gets one by opening a pty like this.
    slave = os.ttyname(os.openpty()[1])
    os.open(slave, os.O_RDWR)
    record = {
        "argv": sys.argv[1:], "pid": os.getpid(), "parent": os.getppid(),
        "session": os.getsid(0), "group": os.getpgrp(),
        "terminal": before, "terminal_after_pty": opens_terminal(),
    }
    with open(own + ".terminal.jsonl", "a", encoding="utf-8") as records:
        records.write(json.dumps(record) + "\n")
    os.execv(own + ".fake", [own + ".fake", *sys.argv[1:]])


if __name__ == "__main__":
    main()
