"""Decide whether an installed CLI accepts the invocations an operation launches.

Only the binary's own help decides: it has to declare the options of every
launch. The version is metadata for the provider inventory.
"""

import asyncio
import re
from collections.abc import Sequence
from pathlib import Path

from ._models import Provider
from ._process import run_child
from ._providers import Failure, Launch

_MAX_HELP_BYTES = 262_144
_MAX_VERSION_BYTES = 1024
# The version is metadata, so a stalled probe may not hold up the inventory.
_VERSION_SECONDS = 5.0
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
        # Incompatible until checked.
        self.problem: str | None = "The CLI was not checked."
        self._probe = (cwd, stop, deadline)
        self._help: dict[tuple[str, ...], set[str] | None] = {}

    @property
    def compatible(self) -> bool:
        return self.problem is None

    async def check(self, launches: Sequence[Launch]) -> None:
        """Verify the options of every launch."""
        self.problem = await self.missing(launches)

    async def missing(self, launches: Sequence[Launch]) -> str | None:
        """Describe why a launch is unsupported, or return None."""
        absent: set[str] = set()
        for launch in launches:
            for scope, options in launch.required:
                declared = await self._read_help(scope)
                if declared is None:
                    return "The CLI did not report readable help."
                absent |= options - declared
        if absent:
            return f"The CLI lacks required options: {', '.join(sorted(absent))}."
        return None

    async def read_version(self) -> str | None:
        """Return the version metadata, or None when the probe does not deliver it.

        Only a cancellation is raised: metadata never fails an operation.
        """
        _, _, deadline = self._probe
        limit = asyncio.get_running_loop().time() + _VERSION_SECONDS
        try:
            output = await self._capture(
                ("--version",), _MAX_VERSION_BYTES, min(deadline, limit)
            )
        except Failure as failure:
            if failure.error.code == "cancelled":
                raise
            return None
        except OSError:
            return None
        line = (output or b"").strip()
        if _VERSION_OUTPUT[self.provider].fullmatch(line):
            return line.decode("ascii")
        return None

    async def _read_help(self, scope: tuple[str, ...]) -> set[str] | None:
        if scope not in self._help:
            output = await self._capture(
                (*scope, "--help"), _MAX_HELP_BYTES, self._probe[2]
            )
            try:
                text = (output or b"").decode("utf-8")
            except UnicodeDecodeError:
                text = ""
            self._help[scope] = declared_options(self.provider, text) or None
        return self._help[scope]

    async def _capture(
        self, args: tuple[str, ...], limit: int, deadline: float
    ) -> bytes | None:
        """Return the stdout of a successful probe within the limit, else None."""
        output = bytearray()

        def collect(record: bytes) -> None:
            if len(output) + len(record) > limit:
                raise Failure("unsupported_setting", "The CLI sent too much output.")
            output.extend(record)

        cwd, stop, _ = self._probe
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
