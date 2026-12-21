"""Smoke-test the public Python API from the example application."""

import argparse
import asyncio
import io
import json
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from contextlib import redirect_stdout, redirect_stderr
from unittest.mock import patch

from agent_subprocess import Client, ProviderInfo, RunSettingError

from analyze import analyze, main, workspace_prompt

sys.path.append(str(Path(__file__).resolve().parents[1]))
from _test_support import require_core, scripted_provider  # noqa: E402


class AnalysisJobTest(unittest.TestCase):
    """Exercise both providers through the example's normal commands.

    These start the core, so they need a platform wheel or the override.
    """

    @classmethod
    def setUpClass(cls) -> None:
        require_core()

    def test_minimal_example_runs_outside_the_checkout(self) -> None:
        """The minimal script finds its fixture and prompt beside the script."""
        script = Path(__file__).with_name("minimal.py").resolve()
        with TemporaryDirectory() as directory:
            result = subprocess.run(
                [sys.executable, str(script)],
                cwd=directory,
                capture_output=True,
                text=True,
                timeout=15,
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout,
            "18 tickets closed. Wednesday had the highest count with 9.\n",
        )
        self.assertEqual(result.stderr, "")

    def test_offline_results_and_events(self) -> None:
        """Keep final text separate from progress for both providers."""
        script = Path(__file__).with_name("analyze.py")
        updates = {"codex": "answer_snapshot", "claude": "answer_delta"}
        for provider, update in updates.items():
            for command in ("run", "stream"):
                with self.subTest(provider=provider, command=command):
                    result = subprocess.run(
                        [sys.executable, str(script), command, "--provider", provider],
                        capture_output=True,
                        text=True,
                        timeout=15,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(
                        result.stdout,
                        "18 tickets closed. Wednesday had the highest count with 9.\n",
                    )
                    if command == "stream":
                        self.assertIn("Provider process started.", result.stderr)
                        self.assertIn(update, result.stderr)
                    else:
                        self.assertEqual(result.stderr, "")

    def test_schema_valid_object_still_needs_application_authorization(self) -> None:
        """The core accepts the shape; the app refuses the proposed publish action."""
        providers = [
            provider
            for provider in ("codex", "claude")
            if next(
                s.available
                for s in ProviderInfo(provider).feature_status()
                if s.name == "output_schema"
            )
        ]
        if not providers:
            self.skipTest("No verified structured-output route on this host.")
        for provider in providers:
            for action, expected in (("display", 0), ("publish", 1)):
                with (
                    self.subTest(provider=provider, action=action),
                    TemporaryDirectory() as directory,
                ):
                    proposal = {"action": action, "summary": "Synthetic summary."}
                    if provider == "claude":
                        session_id = "00000000-0000-4000-8000-000000000001"
                        events = [
                            {
                                "kind": "system",
                                "subtype": "init",
                                "session_id": session_id,
                                "tools": ["StructuredOutput"],
                                "mcp_servers": [],
                            },
                            {
                                "kind": "result",
                                "subtype": "success",
                                "is_error": False,
                                "result": "",
                                "session_id": session_id,
                                "structured_output": proposal,
                            },
                        ]
                    else:
                        events = [
                            {
                                "kind": "item.completed",
                                "item": {
                                    "id": "final",
                                    "type": "agent_message",
                                    "phase": "final_answer",
                                    "text": json.dumps(proposal),
                                },
                            },
                            {"kind": "turn.completed"},
                        ]
                    executable = scripted_provider(directory, events)
                    args = argparse.Namespace(
                        provider=provider,
                        provider_read=False,
                        cwd=Path(directory),
                        prompt_file=Path(__file__).with_name("task.md"),
                        model=None,
                        effort=None,
                        command="stream" if action == "publish" else "run",
                        structured=True,
                        answer_deltas=False,
                    )
                    output, errors = io.StringIO(), io.StringIO()
                    with redirect_stdout(output), redirect_stderr(errors):
                        code = asyncio.run(
                            analyze(
                                args,
                                Client(
                                    executables={
                                        provider: (
                                            sys.executable,
                                            str(executable),
                                            provider,
                                        )
                                    }
                                ),
                            )
                        )
                    self.assertEqual(code, expected, errors.getvalue())
                    if action == "display":
                        self.assertEqual(output.getvalue(), "Synthetic summary.\n")
                    else:
                        self.assertEqual(output.getvalue(), "")
                        self.assertIn("Summary action is not authorized.\n", errors.getvalue())
                        self.assertNotIn("Synthetic summary.", errors.getvalue())


class ArgumentTest(unittest.TestCase):
    """Argument and path checks that end before any core starts, so they always run."""

    def test_selection_error_is_handled_at_command_boundary(self) -> None:
        """A pre-entry refusal prints a stable error without a traceback."""
        with (
            patch("analyze.parse_args") as parse,
            patch(
                "analyze.analyze",
                side_effect=RunSettingError(
                    "unsupported_setting", "Selection excluded."
                ),
            ),
        ):
            parse.return_value.live = False
            parse.return_value.provider = "claude"
            errors = io.StringIO()
            with redirect_stderr(errors):
                self.assertEqual(main(), 1)
            self.assertEqual(
                errors.getvalue(), "unsupported_setting: Selection excluded.\n"
            )

    def test_provider_side_read_requires_live_opt_in(self) -> None:
        """Require explicit approval before choosing provider-side file reads."""
        script = Path(__file__).with_name("analyze.py")
        result = subprocess.run(
            [
                sys.executable,
                str(script),
                "run",
                "--provider",
                "claude",
                "--provider-read",
            ],
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("--provider-read requires --live", result.stderr)

    def test_provider_side_read_keeps_the_file_inside_the_workspace(self) -> None:
        """Use a relative path and reject paths that leave the workspace."""
        with TemporaryDirectory() as directory:
            root = Path(directory)
            workspace = root / "workspace"
            workspace.mkdir()
            prompt_file = workspace / "task with spaces.md"
            prompt_file.write_text("Example.", encoding="utf-8")

            prompt = workspace_prompt(workspace, Path(prompt_file.name))
            self.assertEqual(
                prompt.content,
                'Read "task with spaces.md" and follow its instructions.',
            )

            outside = root / "outside.md"
            outside.write_text("Outside the job workspace.", encoding="utf-8")
            with self.assertRaises(ValueError):
                workspace_prompt(workspace, Path("..") / outside.name)

    def test_provider_side_read_rejects_symlink_escape(self) -> None:
        """Resolve a symlink before accepting the prompt path."""
        with TemporaryDirectory() as directory:
            root = Path(directory)
            workspace = root / "workspace"
            workspace.mkdir()
            outside = root / "outside.md"
            outside.write_text("Outside the job workspace.", encoding="utf-8")
            link = workspace / "linked.md"
            try:
                link.symlink_to(outside)
            except OSError as error:
                if getattr(error, "winerror", None) == 1314:
                    self.skipTest("Windows host cannot create symlinks.")
                raise
            with self.assertRaises(ValueError):
                workspace_prompt(workspace, Path(link.name))
