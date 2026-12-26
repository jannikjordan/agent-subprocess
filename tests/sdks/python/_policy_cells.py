"""The Codex auto_approve cells: which are open, and tables in which they are closed."""

from contextlib import contextmanager
from copy import deepcopy
import importlib.util
import json
from pathlib import Path
import tempfile
from unittest.mock import patch

from _repository import REPOSITORY

from agent_subprocess import _protocol_tables

# An OS joins with its own live rows.
CODEX_OPEN = ("darwin", "linux", "win32")
CODEX_REASON = "file-change scope qualification incomplete"


def load_generator():
    """A private copy of the table generator."""
    spec = importlib.util.spec_from_file_location("policy_generator", REPOSITORY / "scripts" / "checks" / "gen_protocol_tables.py")
    generator = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(generator)
    return generator


def close_codex(evidence):
    """The same evidence with every Codex auto_approve cell closed."""
    evidence = deepcopy(evidence)
    for row in evidence["policy_routes"]:
        if (row["provider"], row["policy"]) == ("codex", "auto_approve"):
            row.update(status="PROVISIONAL", enabled=False, qualified_reason=CODEX_REASON)
    return evidence


@contextmanager
def codex_closed():
    """Use generated tables in which Codex auto_approve is closed on every OS."""
    generator = load_generator()
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "evidence.json"
        path.write_text(json.dumps(close_codex(json.loads(generator.RUN_EVIDENCE.read_text()))))
        with patch.object(generator, "RUN_EVIDENCE", path):
            enabled, disabled = generator.policy_tables()
    with (patch.object(_protocol_tables, "POLICY_EVIDENCE", enabled),
          patch.object(_protocol_tables, "POLICY_DISABLED", {row[:6]: row[6] for row in disabled})):
        yield
