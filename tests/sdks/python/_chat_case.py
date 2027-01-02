"""A temporary account folder with chats of the test's own, behind a fake Codex."""

import hashlib
import json
import os
import struct
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

from _binaries import real_core
from _scenarios import workspace_directory
from agent_subprocess import Client

if sys.platform != "win32":
    import fcntl

HERE = Path(__file__).resolve().parent
HELP = HERE.parents[1] / "conformance" / "help" / "codex-app-server.txt"
ROOT_ID = "00000000-0000-4000-8000-0000000000a1"
CHILD = "00000000-0000-4000-8000-0000000000c1"
GRANDCHILD = "00000000-0000-4000-8000-0000000000c2"
OTHER = "00000000-0000-4000-8000-0000000000b1"
CLAIMS = (".agent-subprocess" if sys.platform == "linux" else "agent-subprocess", "claims")


class ChatCase(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        real_core()
        self.root = Path(self.enterContext(workspace_directory())).resolve()
        self.home, self.work = self.root / "home", self.root / "work"
        for folder in (self.home, self.work):
            folder.mkdir(mode=0o700)
        self.codex = self.root / "codex"
        script = (HERE / "_chat_app_server.py").read_text("utf-8")
        script = script.replace("#!/usr/bin/env python3", f"#!{sys.executable}").replace("@HELP@", str(HELP))
        self.codex.write_text(script, "utf-8")
        self.codex.chmod(0o700)
        self.enterContext(patch.dict(os.environ, {
            "HOME": str(self.root), "CODEX_HOME": str(self.home),
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.root),
        }))
        self.client = Client(executables={"codex": self.codex})
        self.chats = {}

    def chat(self, chat, parent=None, cwd=None, home=None, mode=None):
        """Store one chat of this test below the account folder."""
        home = home or self.home
        day = home / "sessions" / "2027" / "01" / "02"
        day.mkdir(parents=True, exist_ok=True, mode=0o700)
        (day / f"rollout-2027-01-02T00-00-00-{chat}.jsonl").write_text("{}\n", "utf-8")
        self.chats[chat] = {"cwd": str(cwd or self.work), "parent": parent}
        self.mode(mode, home)

    def mode(self, mode, home=None, config=None):
        (home or self.home).joinpath("fake.json").write_text(
            json.dumps({"chats": self.chats, "mode": mode, "config": config or {}}), "utf-8")

    def family(self, mode=None):
        self.chat(ROOT_ID)
        self.chat(CHILD, ROOT_ID)
        self.chat(GRANDCHILD, CHILD)
        self.chat(OTHER)
        self.mode(mode)

    def stored(self, home=None):
        return sorted(path.name[-42:-6] for path in (home or self.home).glob("*sessions/**/rollout-*.jsonl"))

    def requests(self):
        log = self.home / "requests.jsonl"
        return [json.loads(line)["method"] for line in log.read_text("utf-8").splitlines()] if log.exists() else []

    def claim_file(self, chat, suffix):
        info = os.stat(self.home)
        key = b"codex\0" + struct.pack("<QQ", info.st_dev, info.st_ino) + chat.encode()
        folder = self.root.joinpath(*CLAIMS)
        folder.mkdir(parents=True, exist_ok=True, mode=0o700)
        folder.parent.chmod(0o700)
        return folder / f"{hashlib.sha256(key).hexdigest()}.{suffix}"

    def markers(self):
        return sorted(self.root.joinpath(*CLAIMS).glob("*.deleting"))

    def entry(self, chat, mode="prompt_only"):
        """What a run of "local calls only" keeps about a chat it started."""
        def identity(path):
            info = os.stat(path)
            return [info.st_dev, info.st_ino]

        path = self.claim_file(chat, "entry")
        path.write_text(json.dumps({
            "provider": "codex", "store": identity(self.home), "workspace": identity(self.work),
            "path": hashlib.sha256(os.fsencode(self.work)).hexdigest(), "mode": mode, "id": chat,
        }), "utf-8")
        path.chmod(0o600)
        return path

    async def delete(self, chat=ROOT_ID, cwd=None, client=None, **more):
        return await (client or self.client).delete_chat("codex", chat, cwd=cwd or self.work, **more)

    async def archive(self, chat=ROOT_ID):
        return await self.client.archive_chat("codex", chat, cwd=self.work)

    def assert_failed(self, result, code, words=""):
        self.assertEqual(result.outcome, "error", result)
        self.assertEqual(result.error.code, code, result)
        self.assertIn(words, result.error.message)
