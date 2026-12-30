"""Types and wire codec for the explicit official installer operation."""

from dataclasses import dataclass, field
from pathlib import Path
from uuid import uuid4

from . import _protocol_frames as frames, _protocol_tables as tables
from ._models import Provider, RunError
from ._outcome import outcome_holds
from ._codec.errors import _bad_frame
from ._codec.frame_reader import _validate, parse_frame
from ._codec.outbound import _encode, _provider
from ._codec.results import Finished, OperationFacts, _decode_hello

# The core offers Windows recipes only to a request that names this feature.
WINDOWS_INSTALL = "windows_install"
@dataclass(frozen=True, slots=True)
class InstallerAvailability:
    """The recipe source, or the reason the host should offer an external update."""

    source: str | None
    setup_url: str
    reason: str | None
    remedy: str | None

    @property
    def available(self) -> bool:
        """Whether the host can offer the recipe, subject to execution checks."""
        return self.reason is None


@dataclass(frozen=True, slots=True)
class InstalledCli:
    """An executable that reported its version.

    For `install_cli` it also passed the sign-in probe.
    """

    executable: Path = field(repr=False)
    version: str


@dataclass(frozen=True, slots=True)
class InstallResult:
    """The verified destination and ordinary selection, or a typed install failure."""

    provider: Provider
    outcome: str
    destination: InstalledCli | None = None
    selected: InstalledCli | None = None
    error: RunError | None = None
    remedy: str | None = None
    setup_url: str | None = None


def availability(provider, data) -> InstallerAvailability:
    sources, setup = tables.INSTALL_SOURCES[provider]
    if type(data) is dict and data.keys() == tables.INSTALL_AVAILABILITY_MEMBERS:
        source, reason = data["source"], data["reason"]
        # An available installer without a source would offer nothing to run.
        if (data["setup_url"] == setup and source in (None, *sources) and reason in (None, *tables.INSTALL_REASONS)
                and data["remedy"] in (None, *tables.INSTALL_REMEDIES) and (reason is not None or source is not None)):
            return InstallerAvailability(**data)
    raise _bad_frame("Invalid installer availability.")


def known_setup(provider, url) -> bool:
    """Whether a result names no page or the provider's own, which an app may open."""
    return url in (None, tables.INSTALL_SOURCES[provider][1])


def decode_artifact(raw):
    return InstalledCli(Path(raw["executable"]), raw["version"]) if raw is not None else None


def accept_operation(operation, line, member, frames, label="installer", order_first=False):
    """Admit the hello, then the one `finished` frame that answers `operation`.

    Returns `(hello, None)` for the handshake and `(None, result)` after it.
    With `order_first` a frame out of order is refused before its members are read.
    """
    frame = parse_frame(line, tables=frames)
    kind = frame["type"]
    hello = not operation.greeted and kind == "hello"
    expected = hello or operation.greeted and not operation.terminal and kind == "finished"
    if expected or not order_first:
        _validate(frame, kind, frames[kind])
    if hello:
        decoded = _decode_hello(frame)
        operation.greeted = True
        return decoded, None
    if not expected:
        raise _bad_frame(f"Unexpected {label} frame.")
    data = frame[member]
    if (data["operation_id"], data["provider"]) != (operation.operation_id, operation.provider):
        raise _bad_frame(f"{label.capitalize()} result identity mismatch.")
    return None, data


_FRAMES = {"hello": frames.HELLO, "finished": frames.INSTALL_FINISHED}


@dataclass(slots=True)
class InstallOperation(OperationFacts):
    provider: Provider
    budget: float
    custom_executable: bool
    operation_id: str = field(default_factory=lambda: uuid4().hex)
    greeted: bool = False
    terminal: bool = False

    def frame(self, seconds: float) -> bytes:
        _provider(self.provider, launch=True)
        return _encode(dict(type="install_cli", operation_id=self.operation_id, provider=self.provider,
                            deadline_seconds=seconds, custom_executable=self.custom_executable))

    def inbound(self):
        return self

    def accept(self, line):
        hello, data = accept_operation(self, line, "install_cli", _FRAMES)
        if hello is not None:
            return hello
        destination, selected = data.get("destination"), data.get("selected")
        error, remedy, setup = data.get("error"), data.get("remedy"), data.get("setup_url")
        promised = destination is not None and selected is not None
        if not (outcome_holds(data["outcome"] == "installed", error, promised)
                and known_setup(self.provider, setup)):
            raise _bad_frame("Invalid installer outcome.")
        self.terminal = True

        return Finished(InstallResult(
            self.provider, data["outcome"], decode_artifact(destination), decode_artifact(selected),
            RunError(**error) if error else None, remedy, setup,
        ))

    def failure(self, error: RunError) -> Finished:
        return Finished(InstallResult(self.provider, "error", error=error))
