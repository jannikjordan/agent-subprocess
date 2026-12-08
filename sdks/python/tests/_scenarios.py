"""Fake Codex scenarios shared by the public behavior tests."""

import json
from pathlib import Path

from _binaries import fake_cli, write_scenario

CODEX_VERSION = "codex-cli 0.171.0"
CODEX_ACCOUNT = {
    "account": {"type": "chatgpt", "planType": "prolite"},
    "requiresOpenaiAuth": True,
}
READ_PROMPT = {"read_stdin": {}}
ANSWER = [
    {"emit": {"type": "thread.started", "thread_id": "test-thread"}},
    {"emit": {"type": "turn.started"}},
    {
        "emit": {
            "type": "item.completed",
            "item": {"type": "agent_message", "text": "Ready."},
        }
    },
    {"emit": {"type": "turn.completed", "usage": {"input_tokens": 2}}},
]


def codex_scenario(*steps: dict) -> dict:
    """A signed-in Codex whose run executes `steps`."""
    return {
        "version": CODEX_VERSION,
        "account": {"result": CODEX_ACCOUNT},
        "run": {"steps": list(steps)},
    }


def install_codex(root: Path, scenario: dict) -> tuple[str, str]:
    """Write the scenario under `root` and return the executable override that uses it."""
    path = root / "codex.scenario.json"
    write_scenario(path, scenario, "codex.observations.jsonl")
    return str(fake_cli()), str(path)


def observations(root: Path) -> list[dict]:
    """What the fake Codex recorded under `root`, empty when it never ran."""
    path = root / "codex.observations.jsonl"
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text("utf-8").splitlines()]


def launches(root: Path) -> list[dict]:
    """The fake's recorded invocations, without its progress entries."""
    return [entry for entry in observations(root) if "argv" in entry]
