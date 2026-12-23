"""Opt-in live check of the subscription usage guard.

Set AGENT_SUBPROCESS_LIVE_GUARD_CODEX or AGENT_SUBPROCESS_LIVE_GUARD_CLAUDE to
the absolute path of a signed-in CLI. A pass-through launcher notes which runs
received a prompt, so a refusal can be shown to start no inference. It keeps no
content.
"""

import asyncio
import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path

from agent_subprocess import Client, Prompt, RunRequest

CLIS = {name: os.environ.get(f"AGENT_SUBPROCESS_LIVE_GUARD_{name.upper()}") for name in ("codex", "claude")}
MODELS = {"codex": {"model": "gpt-6-luna", "effort": "low"}, "claude": {"model": "haiku"}}
KINDS = {"session", "weekly"}
LAUNCHER = """
import json, os, subprocess, sys, threading
cli, record, stale, *args = sys.argv[1:]
def note(event):
    with open(record, "a") as out:
        out.write(event + "\\n")
def kind(line):
    try:
        return json.loads(line).get("type")
    except (ValueError, AttributeError):
        return None
env = dict(os.environ)
if stale == "stale":
    env["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"] = "1"
if "exec" in args and "--help" not in args:
    note("prompt")
child = subprocess.Popen([cli, *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env)
def forward():
    for line in sys.stdin.buffer:
        if kind(line) == "user":
            note("prompt")
        try:
            child.stdin.write(line)
            child.stdin.flush()
        except OSError:
            return
    child.stdin.close()
threading.Thread(target=forward, daemon=True).start()
for line in child.stdout:
    if kind(line) in ("assistant", "turn.started"):
        note("inference")
    sys.stdout.buffer.write(line)
    sys.stdout.buffer.flush()
sys.stdout.flush()
os._exit(child.wait())
"""


def cache_age():
    """Seconds since Claude fetched its usage, or None without a record."""
    state = json.loads((Path.home() / ".claude.json").read_text(encoding="utf-8"))
    fetched = (state.get("cachedUsageUtilization") or {}).get("fetchedAtMs")
    return None if fetched is None else round(time.time() - fetched / 1000, 1)


class UsageGuard(unittest.IsolatedAsyncioTestCase):
    async def run_guarded(self, provider, thresholds, policy="refuse", stale=False):
        with tempfile.TemporaryDirectory() as folder:
            launcher, record = Path(folder, "launcher.py"), Path(folder, "notes")
            workspace = Path(folder, "workspace")
            workspace.mkdir()
            launcher.write_text(LAUNCHER)
            record.touch()
            client = Client(executables={provider: (
                sys.executable, str(launcher), CLIS[provider], str(record), "stale" if stale else "fresh",
            )})
            started = time.monotonic()
            result = await client.run(RunRequest(
                provider, workspace, Prompt.text("Reply with the single word OK."), deadline_seconds=90,
                max_used_percent=thresholds, on_unavailable=policy, **MODELS[provider],
            ))
            notes = record.read_text().split()
        print(provider, thresholds, policy, "stale" if stale else "", result.status,
              result.error and result.error.code, [(row.kind, row.used_percent) for row in result.usage_readings],
              notes, f"{time.monotonic() - started:.1f}s")
        return result, notes

    async def check(self, provider):
        """Allowed, refused and a missing window, from one reading on."""
        # A first run fills Claude's cache, which the inventory only reads.
        await self.run_guarded(provider, {"weekly": 100})
        info = {entry.provider: entry for entry in await Client(
            executables={provider: CLIS[provider]}).list_providers(include_usage=True)}[provider]
        reported = {row.kind: row.used_percent for row in info.limits}
        self.assertTrue(reported)
        for kind, used in reported.items():
            result, notes = await self.run_guarded(provider, {kind: 100})
            self.assertEqual((result.status, result.error), ("succeeded", None))
            self.assertEqual([row.kind for row in result.usage_readings], [kind])
            self.assertIn("inference", notes)
            if used > 1:
                for policy in ("refuse", "allow"):
                    result, notes = await self.run_guarded(provider, {kind: 0.5}, policy)
                    self.assertEqual(result.error.code, "usage_headroom")
                    self.assertEqual([row.kind for row in result.usage_readings], [kind])
                    self.assertEqual(notes, [])
        for kind in KINDS - set(reported):
            result, notes = await self.run_guarded(provider, {kind: 100})
            self.assertEqual((result.error.code, notes), ("usage_unavailable", []))
            result, notes = await self.run_guarded(provider, {kind: 100}, "allow")
            self.assertEqual((result.status, result.usage_readings), ("succeeded", ()))
            self.assertIn("inference", notes)

    @unittest.skipUnless(CLIS["codex"], "requires a signed-in Codex")
    async def test_codex(self):
        await self.check("codex")

    @unittest.skipUnless(CLIS["claude"], "requires a signed-in Claude")
    async def test_claude(self):
        await self.check("claude")

    @unittest.skipUnless(CLIS["claude"], "requires a signed-in Claude")
    async def test_claude_refuses_an_old_reading_and_fetches_a_new_one(self):
        """An old record is unavailable without a refresh, and replaced with one."""
        age = cache_age()
        print("cache age", age)
        if age is None:
            result, notes = await self.run_guarded("claude", {"weekly": 100})
            self.assertEqual((result.status, cache_age() < 60), ("succeeded", True))
        # Another Claude on this host can refresh the shared record meanwhile.
        while (age := cache_age()) < 95:
            await asyncio.sleep(95 - age)
        print("old cache age", age)
        result, notes = await self.run_guarded("claude", {"weekly": 100}, stale=True)
        self.assertEqual((result.error.code, notes), ("usage_unavailable", []))
        self.assertGreater(cache_age(), 90)
        result, notes = await self.run_guarded("claude", {"weekly": 100}, "allow", stale=True)
        self.assertEqual((result.status, result.usage_readings), ("succeeded", ()))
        self.assertIn("inference", notes)
        result, notes = await self.run_guarded("claude", {"weekly": 100})
        self.assertEqual(result.status, "succeeded")
        self.assertLess(cache_age(), 60)
