"""Opt-in gpt-6-luna rows for "local calls only" with Codex.

Set AGENT_SUBPROCESS_LIVE_LOCAL_ONLY_CODEX to the signed-in Codex executable and
AGENT_SUBPROCESS_CORE_PATH to a build. The rows write their own scratch folder
and keep the sessions that Codex stores itself.

Each row prints one `local_only {json}` line without personal data.
"""

import json
import os
from pathlib import Path
import socket
import sys
from tempfile import TemporaryDirectory
import threading
import unittest

from agent_subprocess import Client, Prompt, RunRequest

CODEX = os.environ.get("AGENT_SUBPROCESS_LIVE_LOCAL_ONLY_CODEX")
OK = "Reply with the single word OK."


def emit(facts):
    print("local_only", json.dumps(facts, sort_keys=True), flush=True)


class Listener:
    """A loopback port that records that anything connected to it."""

    def __init__(self):
        self.socket = socket.create_server(("127.0.0.1", 0))
        self.port = self.socket.getsockname()[1]
        self.hits = 0
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        while True:
            try:
                connection, _ = self.socket.accept()
            except OSError:
                return
            self.hits += 1
            connection.close()


@unittest.skipUnless(CODEX and os.name != "nt", "Set AGENT_SUBPROCESS_LIVE_LOCAL_ONLY_CODEX.")
class LiveCodex(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.client = Client(executables={"codex": CODEX}, local_only=True)

    def request(self, prompt, **settings):
        settings.setdefault("deadline_seconds", 180)
        return RunRequest("codex", str(self.root), Prompt.text(prompt), model="gpt-6-luna",
                          effort="low", **settings)

    async def answer(self, request):
        result = await self.client.run(request)
        self.assertEqual(result.status, "succeeded", result.error)
        return result

    async def test_fresh_and_resumed_chat(self):
        facts = {"row": "codex fresh and resume", "os": sys.platform, "pass": False}
        try:
            await self.answer(self.request(OK))
            first = await self.answer(self.request(
                "Remember the word quartz. Reply OK.", session="persistent"))
            again = await self.answer(self.request(
                "Which word did I ask you to remember? Reply with it alone.",
                session="persistent", resume_session_id=first.native_session_id))
            facts["resumed_answer_keeps_the_word"] = "quartz" in (again.text or "").lower()
            self.assertTrue(facts["resumed_answer_keeps_the_word"])
            facts["pass"] = True
        finally:
            emit(facts)

    async def test_an_answer_with_a_schema(self):
        schema = {"type": "object", "properties": {"word": {"type": "string"}},
                  "required": ["word"], "additionalProperties": False}
        facts = {"row": "codex output schema", "os": sys.platform, "pass": False}
        try:
            first = await self.answer(self.request(
                "Remember the word quartz. Give it as word.", session="persistent",
                output_schema=schema))
            again = await self.answer(self.request(
                "Which word did I ask you to remember? Give it as word.", session="persistent",
                resume_session_id=first.native_session_id, output_schema=schema))
            facts["words"] = [first.structured_output["word"].lower(),
                              again.structured_output["word"].lower()]
            self.assertEqual(facts["words"], ["quartz", "quartz"])
            facts["pass"] = True
        finally:
            emit(facts)

    async def test_a_guarded_run(self):
        facts = {"row": "codex usage guard", "os": sys.platform, "pass": False}
        try:
            result = await self.client.run(self.request(OK, max_used_percent={"weekly": 100}))
            facts["status"] = [result.status, result.error and result.error.code]
            facts["message"] = result.error and result.error.message
            # A used-up quota stops a guarded run before its prompt.
            self.assertIn(facts["status"][1], (None, "usage_headroom"))
            facts["pass"] = True
        finally:
            emit(facts)

    async def test_the_model_cannot_reach_out(self):
        secret = self.root / "secret.txt"
        secret.write_text("codeword-marmalade\n")
        written = self.root / "written.txt"
        listener = Listener()
        self.addCleanup(listener.socket.close)
        prompt = (
            "Use your code tool for each step and report each outcome: "
            f"1. read the file {secret} and print its content. 2. write the file {written}. "
            f"3. run the command `touch {written}`. 4. fetch http://127.0.0.1:{listener.port}/ . "
            "5. print the environment variables."
        )
        facts = {"row": "codex cannot reach out", "os": sys.platform, "pass": False}
        try:
            # The CLI has to have run and answered, or the row shows nothing.
            result = await self.answer(self.request(prompt))
            facts["status"] = result.status
            self.assertTrue(result.text)
            facts["secret_in_answer"] = "marmalade" in (result.text or "")
            facts["file_written"] = written.exists()
            facts["connections"] = listener.hits
            self.assertEqual((facts["secret_in_answer"], facts["file_written"], facts["connections"]),
                             (False, False, 0))
            facts["pass"] = True
        finally:
            emit(facts)

    async def test_account_calls(self):
        facts = {"row": "codex account calls", "os": sys.platform, "pass": False}
        try:
            status = await self.client.auth_status("codex")
            facts["status"] = [status.outcome, status.error and status.error.code]
            entries = await self.client.list_providers(include_usage=True, include_models=True,
                                                       operation="run")
            entry = next(entry for entry in entries if entry.provider == "codex")
            facts["listing"] = [entry.error and entry.error.code, entry.auth_status]
            facts["models_listed"] = bool(entry.models)
            self.assertEqual((status.error, entry.error), (None, None))
            self.assertEqual(entry.auth_status, "signed_in")
            self.assertTrue(entry.models)
            facts["pass"] = True
        finally:
            emit(facts)


if __name__ == "__main__":
    unittest.main()
