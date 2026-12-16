"""Verify that fixture observation readers can coexist with atomic replacement."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

from _binaries import fake_cli
from _scenarios import CODEX_VERSION, open_observations, read_observations, workspace_directory, write_scenario


class WorkspaceDirectoryTest(unittest.TestCase):
    def test_workspace_avoids_config_above_the_default_temp(self):
        with tempfile.TemporaryDirectory() as directory:
            profile = Path(directory).resolve()
            (profile / ".codex").mkdir()
            temporary = profile / "nested" / "temp"
            temporary.mkdir(parents=True)
            with patch("tempfile.gettempdir", return_value=str(temporary)):
                with workspace_directory() as workspace:
                    root = Path(workspace).resolve()
                    self.assertNotIn(profile, root.parents)
                    self.assertFalse(any((p / ".codex").exists() for p in (root, *root.parents)))


class ObservationReaderTest(unittest.TestCase):
    def test_windows_opener_shares_read_write_and_delete(self):
        winapi = SimpleNamespace(
            CreateFile=Mock(return_value=42),
            CloseHandle=Mock(),
            GENERIC_READ=0x80000000,
            NULL=0,
            OPEN_EXISTING=3,
        )
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "observations.jsonl"
            path.write_text("{}\n", encoding="utf-8")
            msvcrt = SimpleNamespace(
                open_osfhandle=Mock(side_effect=lambda _, flags: os.open(path, flags))
            )
            modules = {"_winapi": winapi, "msvcrt": msvcrt}
            with patch.dict(sys.modules, modules), patch.object(sys, "platform", "win32"):
                self.assertEqual(read_observations(path), [{}])
            winapi.CreateFile.assert_called_once_with(
                str(path), winapi.GENERIC_READ, 7, 0, winapi.OPEN_EXISTING, 0, 0
            )
            winapi.CloseHandle.assert_not_called()

    def test_held_reader_keeps_the_old_snapshot_during_publication(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log = root / "observations.jsonl"
            scenario = root / "scenario.json"
            write_scenario(scenario, {"version": CODEX_VERSION}, log.name)
            command = [str(fake_cli()), str(scenario), "--version"]
            subprocess.run(command, cwd=root, capture_output=True, timeout=10, check=True)
            first = read_observations(log)
            self.assertEqual(len(first), 1)

            with open_observations(log) as held:
                subprocess.run(command, cwd=root, capture_output=True, timeout=10, check=True)
                self.assertEqual([json.loads(line) for line in held], first)
                fresh = read_observations(log)
                self.assertEqual(fresh[:1], first)
                self.assertEqual(len(fresh), 2)
