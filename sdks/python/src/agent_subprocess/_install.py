"""Types and wire codec for the explicit official installer operation."""

from dataclasses import dataclass, field
from pathlib import Path
from uuid import uuid4

from ._models import Provider, RunError
from ._wire import (
    Field, Finished, MissingCoreFeature, _FORBIDDEN, _HELLO, _bad_frame,
    _decode_hello, _encode, _is_object, _one_of, _provider, _validate, parse_frame,
)

# The script of the Unix recipe, the script of the Windows one, and the setup page.
_SOURCES = {
    "claude": (("https://claude.ai/install.sh", "https://claude.ai/install.cmd"),
               "https://code.claude.com/docs/en/setup"),
    "codex": (("https://chatgpt.com/codex/install.sh", "https://chatgpt.com/codex/install.ps1"),
              "https://developers.openai.com/codex/cli/"),
}
# The core offers Windows recipes only to a request that names this feature.
WINDOWS_INSTALL = "windows_install"
_REASONS = (
    "custom_executable", "unqualified_platform", "elevated_context", "missing_prerequisite",
    "unsafe_home", "prerequisite_check_failed", "package_managed_installation",
)
_CODES = (
    "invalid_request", "cancelled", "timeout", "core_error", "installer_unavailable",
    "installer_busy", "installer_download_failed", "installer_execution_failed",
    "installer_verification_failed", "installer_no_change", "installer_selection_mismatch",
)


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
    sources, setup = _SOURCES[provider]
    if type(data) is dict and data.keys() == {"source", "setup_url", "reason", "remedy"}:
        reason = data["reason"]
        expected = "update_override" if reason == "custom_executable" else "manual_install"
        if data["setup_url"] == setup and (
            reason is None and data["source"] in sources and data["remedy"] is None
            or reason in _REASONS and data["source"] is None and data["remedy"] == expected
        ):
            return InstallerAvailability(**data)
    raise _bad_frame("Invalid installer availability.")


def _text(value):
    return isinstance(value, str) and 0 < len(value) <= 256


def _executable(value):
    return (isinstance(value, str) and 0 < len(value) <= 4096
            and not any(ord(char) < 32 or ord(char) == 127 for char in value)
            and Path(value).is_absolute())


_ARTIFACT = {"executable": Field(_executable, unique=True), "version": Field(_text, unique=True)}


def artifact_field():
    """The optional member of a result that names one executable and its version."""
    return Field(_is_object, inner=_ARTIFACT, required=False, unique=True)


def error_field(codes):
    """The optional typed error of an installer or update result."""
    return Field(_is_object, inner={
        "code": Field(_one_of(*codes), unique=True),
        "message": Field(_text, unique=True),
        "reason": Field(_one_of(*_REASONS), required=False, unique=True),
    }, required=False, unique=True)


def decode_artifact(raw):
    return InstalledCli(Path(raw["executable"]), raw["version"]) if raw is not None else None


def accept_operation(operation, line, member, frames):
    """Admit the hello, then the one `finished` frame that answers `operation`.

    Returns `(hello, None)` for the handshake and `(None, result)` after it.
    """
    frame = parse_frame(line, tables=frames)
    kind = frame["type"]
    _validate(frame, kind, frames[kind])
    if not operation.greeted and kind == "hello":
        hello = _decode_hello(frame)
        if member not in hello.features:
            raise MissingCoreFeature("unsupported_setting", f"The core does not support {member}.")
        operation.greeted = True
        return hello, None
    if not operation.greeted or operation.terminal or kind != "finished":
        raise _bad_frame("Unexpected installer frame.")
    data = frame[member]
    if (data["operation_id"], data["provider"]) != (operation.operation_id, operation.provider):
        raise _bad_frame("Installer result identity mismatch.")
    return None, data


_RESULT = {
    "operation_id": Field(_text, unique=True),
    "provider": Field(_one_of(*_SOURCES), unique=True),
    "outcome": Field(_one_of("installed", "error"), unique=True),
    "destination": artifact_field(),
    "selected": artifact_field(),
    "error": error_field(_CODES),
    "remedy": Field(_one_of("manual_install", "update_override", "use_verified_executable"),
                    required=False, unique=True),
    "setup_url": Field(_text, required=False, unique=True),
}
_FRAMES = {"hello": _HELLO, "finished": {
    "install_cli": Field(_is_object, inner=_RESULT, unique=True),
    "result": _FORBIDDEN, "providers": _FORBIDDEN, "session": _FORBIDDEN, "auth": _FORBIDDEN,
    "workspace_trust": _FORBIDDEN, "cli_update": _FORBIDDEN,
}}


@dataclass(slots=True)
class InstallOperation:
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
        code = error["code"] if error else None
        reason = error.get("reason") if error else None
        no_artifacts = destination is None and selected is None
        if data["outcome"] == "installed":
            valid = error is None and destination is not None and destination == selected and remedy is None and setup is None
        elif code == "installer_selection_mismatch":
            valid = (reason is None and destination is not None and destination != selected
                     and remedy == "use_verified_executable" and setup is None)
        elif code == "installer_unavailable":
            valid = (no_artifacts and reason in _REASONS and setup == _SOURCES[self.provider][1]
                     and remedy == ("update_override" if reason == "custom_executable" else "manual_install"))
        else:
            valid = error is not None and reason is None and no_artifacts and remedy is None and setup is None
        if not valid:
            raise _bad_frame("Invalid installer outcome.")
        self.terminal = True

        return Finished(InstallResult(
            self.provider, data["outcome"], decode_artifact(destination), decode_artifact(selected),
            RunError(**error) if error else None, remedy, setup,
        ))

    def failure(self, error: RunError) -> Finished:
        return Finished(InstallResult(self.provider, "error", error=error))
