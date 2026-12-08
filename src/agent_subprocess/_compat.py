"""Decide whether an installed CLI accepts the invocations an operation launches.

CLI versions are never compared. The required options are read from the argv
that will be launched and looked up in the binary's own help.
"""

import asyncio
import re
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path

from ._models import Provider
from ._process import run_child
from ._providers import Failure

_MAX_HELP_BYTES = 262_144
_SEMVER = rb"[0-9]{1,9}(?:\.[0-9]{1,9}){2}(?:[-+][A-Za-z0-9][A-Za-z0-9.+-]{0,40})?"
_VERSION_OUTPUT = {
    "codex": re.compile(rb"codex-cli " + _SEMVER),
    "claude": re.compile(_SEMVER + rb" \(Claude Code\)"),
}
# Where each help layout declares options. Deeper lines are descriptions.
_DECLARATION = {
    "codex": re.compile(r"(?:  (?=-[^-])|      (?=--))(-.*)"),
    "claude": re.compile(r"  (-.*)"),
}
_SHORT_OPTIONS = {"-c": "--config"}


@dataclass(frozen=True, slots=True)
class Requirement:
    """Arguments of one launch and the subcommand whose help declares them."""

    command: tuple[str, ...]
    args: Sequence[str]

    @property
    def options(self) -> set[str]:
        return {
            _SHORT_OPTIONS.get(arg, arg)
            for arg in self.args
            if arg.startswith("-") and arg != "-"
        }


def declared_options(provider: Provider, text: str) -> set[str]:
    """Return the option names declared in the `Options:` block of a help text."""
    options: set[str] = set()
    inside = False
    for line in text.split("\n"):
        line = line.rstrip()
        if not line:
            continue
        if not line.startswith(" "):
            inside = line == "Options:"
            continue
        match = _DECLARATION[provider].fullmatch(line) if inside else None
        if match is None:
            continue
        column = match[1].split("  ", 1)[0]
        for alias in column.split(", "):
            if not alias.startswith("-"):
                break
            options.add(alias.split()[0])
    return options


class Installation:
    """A candidate CLI. Each help text is read at most once per instance."""

    def __init__(
        self,
        provider: Provider,
        argv: tuple[str, ...],
        cwd: Path,
        stop: asyncio.Future[None],
        deadline: float,
    ) -> None:
        self.provider = provider
        self.argv = argv
        self.version: str | None = None
        self.problem: str | None = "The CLI did not report a usable version."
        self._probe = (cwd, stop, deadline)
        self._help: dict[tuple[str, ...], set[str] | None] = {}

    @property
    def compatible(self) -> bool:
        return self.problem is None

    async def check(self, requirements: Sequence[Requirement]) -> None:
        """Read the version, then verify the options of every requirement."""
        self.version = await self._read_version()
        if self.version is not None:
            self.problem = await self.missing(requirements)

    async def missing(self, requirements: Sequence[Requirement]) -> str | None:
        """Describe why a launch is unsupported, or return None."""
        absent: set[str] = set()
        for requirement in requirements:
            declared = await self._read_help(requirement.command)
            if declared is None:
                return "The CLI did not report readable help."
            absent |= requirement.options - declared
        if absent:
            return f"The CLI lacks required options: {', '.join(sorted(absent))}."
        return None

    async def _read_version(self) -> str | None:
        output = await self._capture(("--version",), 1024)
        line = (output or b"").strip()
        if _VERSION_OUTPUT[self.provider].fullmatch(line):
            return line.decode("ascii")
        return None

    async def _read_help(self, command: tuple[str, ...]) -> set[str] | None:
        if command not in self._help:
            output = await self._capture((*command, "--help"), _MAX_HELP_BYTES)
            try:
                text = (output or b"").decode("utf-8")
            except UnicodeDecodeError:
                text = ""
            self._help[command] = declared_options(self.provider, text) or None
        return self._help[command]

    async def _capture(self, args: tuple[str, ...], limit: int) -> bytes | None:
        """Return the stdout of a successful probe within the limit, else None."""
        output = bytearray()

        def collect(record: bytes) -> None:
            if len(output) + len(record) > limit:
                raise Failure("unsupported_setting", "The CLI sent too much output.")
            output.extend(record)

        cwd, stop, deadline = self._probe
        try:
            code, _ = await run_child(
                [*self.argv, *args],
                cwd,
                b"",
                collect,
                stop,
                deadline,
                blank_records=True,
            )
        except Failure as failure:
            # Oversized or unreadable output rejects the candidate only.
            if failure.error.code not in ("unsupported_setting", "protocol_error"):
                raise
            return None
        return bytes(output) if code == 0 else None
