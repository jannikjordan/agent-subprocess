"""Fake CLIs laid out as the official installers leave them, for the update tests."""

import os
import subprocess
import sys
from pathlib import Path

from _binaries import copy_binary, fake_cli
from _scenarios import install_sidecar, read_observations, write_scenario

VERSIONS = {"codex": "codex-cli {}", "claude": "{} (Claude Code)"}
_ENV = ("CODEX_NON_INTERACTIVE", "CODEX_EXEC_SERVER_URL", "DO_NOT_TRACK", "CODEX_HOME",
        "CLAUDE_CONFIG_DIR", "CLAUDE_CODE_DISABLE_CRON", "HTTPS_PROXY", "PLANTED_VARIABLE",
        "DISABLE_UPDATES", "ANTHROPIC_CONFIG_DIR", "ANTHROPIC_PROFILE", "PATH", "CURL_HOME",
        "CODEX_RELEASE", "CODEX_INSTALL_DIR")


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
        # What `auth status` answers, for every version that names no other.
        self.account = None
        directory.mkdir(parents=True, exist_ok=True)
        install_sidecar(fake_cli(), self.binary, self._scenario(version, steps), "cli.jsonl")

    def _scenario(self, version, steps, help=None, session=None, account=None):
        scenario = {"record_env": list(_ENV), "run": {"steps": list(steps)}}
        if help is not None:
            scenario["help"] = help
        if session is not None:
            scenario["session"] = {"script": session}
        if (account or self.account) is not None:
            scenario["account"] = {"report_config_dir": True, "result": account or self.account}
        if isinstance(version, dict):
            scenario["version"] = version
        elif version is not None:
            scenario["version"] = VERSIONS[self.provider].format(version)
        return scenario

    def stage(self, version, steps=(), help=None, session=None, account=None):
        """The step that switches this CLI to `version`, as an update does.

        `help` changes what the new version's help probes answer, `session` is
        the dialogue of its stream-json process and `account` its sign-in.
        """
        write_scenario(self.directory / "next.json", self._scenario(version, steps, help, session, account), "cli.jsonl")
        return {"rename": ["next.json", self.sidecar.name]}

    def stage_binary(self, version):
        """The steps that replace the executable itself, as the vendor's updater does."""
        new = self.directory / ("new-" + self.binary.name)
        copy_binary(fake_cli(), new)
        if sys.platform == "darwin":
            # Appended bytes would break the signature, so sign it under another name.
            subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", "--identifier", "switched", str(new)],
                           check=True, capture_output=True)
        else:
            with new.open("ab") as binary:
                binary.write(b"switched")
        return ({"rename": [self.binary.name, "old-" + self.binary.name]},
                {"rename": [new.name, self.binary.name]}, self.stage(version))

    def script(self, version, *steps):
        """Replace what `update` does."""
        write_scenario(self.sidecar, self._scenario(version, steps), "cli.jsonl")

    def calls(self):
        return read_observations(self.directory / "cli.jsonl")
