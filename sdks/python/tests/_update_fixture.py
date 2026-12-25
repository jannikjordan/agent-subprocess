"""Fake CLIs laid out as the official installers leave them, for the update tests."""

import os
from pathlib import Path

from _binaries import fake_cli
from _scenarios import install_sidecar, read_observations, write_scenario

VERSIONS = {"codex": "codex-cli {}", "claude": "{} (Claude Code)"}
_ENV = ("CODEX_NON_INTERACTIVE", "CODEX_EXEC_SERVER_URL", "DO_NOT_TRACK")


def binary_name(provider):
    return provider + (".exe" if os.name == "nt" else "")


def official_directory(home: Path, provider: str) -> Path:
    """A folder inside the official install root that holds the launcher."""
    if provider == "codex":
        return home / ".codex/packages/standalone/releases/current/bin"
    if os.name == "nt":
        return home / ".local/bin"
    return home / ".local/share/claude/versions/current"


class FakeInstall:
    """One fake CLI, whose `update` runs scripted steps."""

    def __init__(self, directory: Path, provider: str, version: str | None, steps=()):
        self.directory = directory
        self.provider = provider
        self.binary = directory / binary_name(provider)
        self.sidecar = directory / (self.binary.name + ".scenario.json")
        directory.mkdir(parents=True, exist_ok=True)
        install_sidecar(fake_cli(), self.binary, self._scenario(version, steps), "cli.jsonl")

    def _scenario(self, version, steps):
        scenario = {"record_env": list(_ENV), "run": {"steps": list(steps)}}
        if version is not None:
            scenario["version"] = VERSIONS[self.provider].format(version)
        return scenario

    def stage(self, version, steps=()):
        """The step that switches this CLI to `version`, as an update does."""
        write_scenario(self.directory / "next.json", self._scenario(version, steps), "cli.jsonl")
        return {"rename": ["next.json", self.sidecar.name]}

    def script(self, version, *steps):
        """Replace what `update` does."""
        write_scenario(self.sidecar, self._scenario(version, steps), "cli.jsonl")

    def calls(self):
        return read_observations(self.directory / "cli.jsonl")
