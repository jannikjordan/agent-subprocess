"""`Client.self_test()`: one core operation that sends the core's own short prompts."""

from collections.abc import Iterable
from dataclasses import dataclass, field
from typing import Literal
from uuid import uuid4

from . import _protocol_frames as frames
from ._install import accept_operation
from ._models import Provider, RunError, _restore_slots
from ._codec.outbound import _argv, _encode, _provider
from ._codec.results import Finished, OperationFacts
from ._update import VersionCheck

SelfTestFeature = Literal["prompt_only", "output_schema", "persistent", "app_tools", "image_input"]


@dataclass(frozen=True, slots=True)
class SelfTestResult:
    """What was found about one feature: `works`, `broken` or `not_tested`.

    `code` and `message` say why it does not work or was not tested.
    """

    feature: str
    status: str
    code: str | None = None
    message: str | None = None


@dataclass(frozen=True, slots=True)
class SelfTestReport:
    """A snapshot of one host and account.

    `planned_prompts` is what the features need and `sent_prompts` how many the
    core began to write to the CLI, `None` when no result says so. The CLI can
    turn one prompt into more requests to the model. `outcome` is `error` when
    the test did not run to its end, and `error` says why. The test deletes the
    chats it stores; `kept_chats` names those it could not delete.
    """

    provider: Provider
    outcome: str
    results: tuple[SelfTestResult, ...] = ()
    planned_prompts: int = 0
    sent_prompts: int | None = None
    local_only: bool = False
    system: str | None = None
    version: str | None = None
    model: str | None = None
    check: VersionCheck | None = None
    error: RunError | None = None
    kept_chats: tuple[str, ...] = ()

    __setstate__ = _restore_slots


_FRAMES = {"hello": frames.HELLO, "finished": frames.SELF_TEST_FINISHED}


@dataclass(slots=True)
class SelfTestOperation(OperationFacts):
    provider: Provider
    features: Iterable[str]
    max_prompts: int
    budget: float
    model: str | None = None
    model_literal: bool = False
    effort: str | None = None
    executable: object = None
    operation_id: str = field(default_factory=lambda: uuid4().hex)
    greeted: bool = False
    terminal: bool = False

    def __post_init__(self):
        # Read once: the frame and a failed report both name them.
        self.features = tuple(self.features)

    def frame(self, seconds: float) -> bytes:
        _provider(self.provider, launch=True)
        frame = dict(type="self_test", operation_id=self.operation_id, provider=self.provider,
                     features=list(self.features), max_prompts=self.max_prompts, deadline_seconds=seconds)
        if self.model is not None:
            frame["model"] = self.model
            if not self.model_literal:
                frame["model_literal"] = False
        if self.effort is not None:
            frame["effort"] = self.effort
        if self.executable is not None:
            frame["executable"] = _argv(self.executable)
        return _encode(frame)

    def inbound(self):
        return self

    def accept(self, line):
        hello, data = accept_operation(self, line, "self_test", _FRAMES)
        if hello is not None:
            return hello
        error, check = data.get("error"), data.get("check")
        self.terminal = True
        return Finished(SelfTestReport(
            self.provider, data["outcome"], tuple(SelfTestResult(**row) for row in data["results"]),
            data["planned_prompts"], data["sent_prompts"], data["local_only"], data.get("system"),
            data.get("version"), data.get("model"),
            None if check is None else VersionCheck(check["status"], check.get("code"), check.get("message")),
            None if error is None else RunError(**error),
            tuple(data.get("kept_chats", ())),
        ))

    def failure(self, error: RunError) -> Finished:
        rows = tuple(SelfTestResult(feature, "not_tested", error.code, error.message)
                     for feature in dict.fromkeys(self.features))
        return Finished(SelfTestReport(self.provider, "error", rows, error=error))
