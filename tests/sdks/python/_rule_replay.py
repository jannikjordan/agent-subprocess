"""Ask the core each distinct status question once.

`feature_status` starts a core per question, and the core's answer depends only
on the frame and the core's build, so the harness keeps each answer by its frame
without the request id and replays it for a repeat. Only the harness does this.
"""

import functools
import json
import subprocess
from contextlib import contextmanager
from unittest.mock import patch

from agent_subprocess import RunError, _status
from agent_subprocess._transport import decision as _decision
from agent_subprocess._codec.results import Hello

# Concurrent questions; each one is a core process of its own.
WORKERS = 4


@functools.cache
def real_hello(core) -> Hello:
    """What the core of this run says about itself. The input ends only after the
    hello: a core that reads it earlier may exit without writing one."""
    with subprocess.Popen([str(core)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as process:
        line = process.stdout.readline()
        process.communicate(b"\n", timeout=60)
    hello = json.loads(line)
    return Hello(hello["protocol"], hello["core_version"], tuple(hello["features"]))


@contextmanager
def replaying():
    """Replay the answers of repeated status questions inside; yields the answers by frame."""
    answers: dict = {}
    ask = _status.ask_core

    def once(core, question, seconds):
        asked = question(real_hello(core))
        if isinstance(asked, RunError):
            return ask(core, question, seconds)
        frame, decoder = asked
        key = (str(core), frame.replace(decoder._request_id.encode(), b""))
        if (answer := answers.get(key)) is None:
            answer = ask(core, question, seconds)
            # A core that took too long may answer the next time.
            if not (isinstance(answer, RunError) and answer.message == _decision._EXPIRED):
                answers[key] = answer
        return answer

    with patch.object(_status, "ask_core", once):
        yield answers
