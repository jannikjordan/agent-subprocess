"""The client's two "local only" options and what `local_only_status` answers.

Which operations the mode offers is the core's alone. Here are the types, the
request members and the question's frame.
"""

import uuid
from dataclasses import dataclass
from typing import Literal

from ._codec.check import LOCAL_ONLY_FEATURE, LocalOnlyAnswer, LocalOnlyFrames
from ._codec.outbound import _encode
from ._codec.results import Hello
from ._models import RunError, RunSettingError
from ._protocol_tables import INPUT_MESSAGES
from ._run_check import ask_core
from ._transport import core_transport, locate


@dataclass(frozen=True, slots=True)
class LocalOnlyFunction:
    """One function a CLI could use to reach beyond this computer."""

    name: str
    state: Literal["closed_by_switch", "closed_no_call", "not_checked"]
    reason: str


@dataclass(frozen=True, slots=True)
class LocalOnlyStatus:
    """Whether local calls only is on, who turned it on, and what it closes."""

    on: bool
    source: Literal["policy", "client"] | None
    functions: tuple[LocalOnlyFunction, ...]


def wishes(local_only: object, require_local_only: object) -> tuple[str, ...]:
    """The request members of the client's options."""
    if type(local_only) is not bool or type(require_local_only) is not bool:
        raise ValueError(INPUT_MESSAGES["local_only_options"])
    named = (("local_only", local_only), ("require_local_only", require_local_only))
    return tuple(name for name, chosen in named if chosen)


def read_status(core: "locate.CoreLocation", members: tuple[str, ...]) -> LocalOnlyStatus:
    """Ask a core of its own, which reads the host's policy now."""
    request_id = uuid.uuid4().hex

    def question(hello: Hello):
        if LOCAL_ONLY_FEATURE not in hello.features:
            return RunError("local_only_refused", INPUT_MESSAGES["old_core_local_only"])
        frame = {"type": "local_only_status", "id": request_id, **dict.fromkeys(members, True)}
        return _encode(frame), LocalOnlyFrames(request_id)

    answer = ask_core(core, question, core_transport.WATCHDOG_SECONDS)
    if not isinstance(answer, LocalOnlyAnswer):
        raise RunSettingError(answer.code, answer.message)
    if answer.error is not None:
        raise RunSettingError(**answer.error)
    return LocalOnlyStatus(answer.on, answer.source,
                           tuple(LocalOnlyFunction(**row) for row in answer.functions))
