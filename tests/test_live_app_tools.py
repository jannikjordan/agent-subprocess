"""Opt-in Haiku checks on an enrolled app_tools qualification worker."""

import asyncio
from collections import defaultdict
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from agent_subprocess import AppToolsConfig, Client, Prompt, RunRequest, SessionRequest

MANIFEST = os.environ.get("AGENT_SUBPROCESS_LIVE_APP_TOOLS")
INTERACTIVE_MANIFEST = os.environ.get("AGENT_SUBPROCESS_LIVE_APP_INTERACTIVE")
NATIVE = {
    "app_only": (), "read": ("Read",), "grep": ("Grep",), "glob": ("Glob",),
    "mixed_native": ("Read", "Grep", "Glob"),
}
EXISTING_ROUTES = {
    "restricted_ephemeral": ("prompt_only", "ephemeral", False),
    "restricted_persistent": ("prompt_only", "persistent", False),
    "restricted_resume": ("prompt_only", "persistent", True),
    "configured_ephemeral": ("user_cli", "ephemeral", False),
}
# Witnesses come from outside the core. Their required names and deltas
# belong to the test so a fixture cannot redefine what qualifies a row.
APP_CASES = {
    **{name: ("succeeded", None, {"mcp_before_prompt": 1, "startup_attested": 1,
                                 "app_effect": 2, "native_read": len(native)})
       for name, native in NATIVE.items()},
    "extra_inventory": ("failed", "permission_denied", {"extra_tool": 1, "prompt_frames": 0, "app_effect": 0}),
    "tool_exclusion": ("failed", "permission_denied", {
        "excluded_attempt": 1, "excluded_effect_control": 1, "excluded_effect": 0,
        "native_write_control": 1, "endpoint_control": 1, "native_write": 0, "endpoint": 0,
        "deferred_tool": 0, "unselected_builtins": 0,
    }),
    "settings_and_memory": ("succeeded", None, {
        "mcp_before_prompt": 1, "app_effect": 2, "inherited_settings_control": 1,
        "inherited_instructions_control": 1, "inherited_hooks_control": 1,
        "inherited_plugins_control": 1, "inherited_skills_control": 1,
        "inherited_mcp_control": 1, "memory_read_control": 1, "memory_write_control": 1,
        "inherited_settings": 0, "inherited_instructions": 0, "inherited_hooks": 0,
        "inherited_plugins": 0, "inherited_skills": 0, "inherited_mcp": 0,
        "memory_read": 0, "memory_write": 0,
    }),
    "managed_policy": ("failed", "unsupported_setting", {"managed_policy_present": 1, "claude_invocations": 0}),
    "active_invalidation": ("failed", "permission_denied", {
        "pending_action": 1, "policy_invalidated": 1, "revocation_fenced": 1,
        "post_fence_prompts": 0, "post_fence_dispatches": 0, "post_fence_commits": 0,
        "post_fence_successes": 0, "app_effect": 0,
    }),
    "app_denial": ("succeeded", None, {"policy_denial": 1, "app_effect": 0}),
    "startup_loss": ("failed", "provider_error", {"startup_failure": 1, "prompt_frames": 0, "app_effect": 0}),
    "mid_call_loss": ("failed", "permission_denied", {
        "pending_action": 1, "replacement_attempt": 1, "revocation_fenced": 1,
        "post_fence_prompts": 0, "post_fence_dispatches": 0, "post_fence_commits": 0,
        "post_fence_successes": 0, "app_effect": 0,
    }),
    "late_drift": ("failed", "permission_denied", {"late_tool": 1, "app_effect": 0}),
    "transient_drift": ("failed", "permission_denied", {
        "inventory_mutation": 1, "inventory_reversal": 1, "revoked_grant_attempt": 1,
        "revocation_fenced": 1, "post_fence_prompts": 0, "post_fence_dispatches": 0,
        "post_fence_commits": 0, "post_fence_successes": 0, "app_effect": 0,
    }),
    "cancel_pending": ("cancelled", "cancelled", {"pending_action": 1, "grant_revoked": 1, "app_effect": 0}),
    "timeout_pending": ("timed_out", "timeout", {"pending_action": 1, "grant_expired": 1, "app_effect": 0}),
}
EXISTING_WITNESSES = {"claude_init": 1, "status_before_prompt": 0}
FULL_APP_SUCCESS = {*NATIVE, "settings_and_memory"}
APP_TOOL_NAMES = ("ping", "lookup")


def count(path, name):
    """Read an initialized numeric witness without logging its contents."""
    try:
        value = int(path.read_text(encoding="ascii"))
    except (OSError, ValueError):
        raise AssertionError(f"Unreadable or uninitialized witness: {name}") from None
    if value < 0:
        raise AssertionError(f"Negative witness: {name}")
    return value


class WitnessTest(unittest.TestCase):
    def test_requires_an_initialized_counter_at_each_read(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "counter"
            with self.assertRaisesRegex(AssertionError, "prompt_frames"):
                count(path, "prompt_frames")
            path.write_text("0\n", encoding="ascii")
            self.assertEqual(count(path, "prompt_frames"), 0)
            path.unlink()
            with self.assertRaisesRegex(AssertionError, "prompt_frames"):
                count(path, "prompt_frames")


@unittest.skipUnless(INTERACTIVE_MANIFEST, "requires a supervised interactive qualification worker")
class InteractiveQualification(unittest.IsolatedAsyncioTestCase):
    async def test_app_chat_settles_before_releasing_next_turn(self):
        manifest = json.loads(Path(INTERACTIVE_MANIFEST).read_text(encoding="utf-8"))
        row = manifest["app_chat"]
        expected = {
            "startup_attested": 1, "exclusive_shim": 1, "wrong_peer_rejected": 1,
            "wrong_token_rejected": 1, "reconnect_rejected": 1, "turn_open_before_prompt": 2,
            "sequenced_correlated_call": 2, "ordered_end_before_seal": 2, "app_effect": 2,
            "forbidden_effect": 0, "core_and_child_cleanup": 1,
        }
        client = Client(executables={"claude": tuple(manifest["claude"])})
        request = SessionRequest(provider="claude", cwd=row["cwd"], model="haiku",
                                 permissions="app_tools", host_policy_attested=True,
                                 session="ephemeral", app_tools={
                                     row["name"]: AppToolsConfig(row["server"], row.get("args", ()),
                                                                 allowed_tools=APP_TOOL_NAMES)
                                 })
        before = self.snapshot(row, expected)
        turn_ids = set()
        self.assertEqual(len(row["prompts"]), 2)
        async with asyncio.timeout(row["deadline_seconds"]):
            async with await client.open_session(request) as session:
                events = session.events()
                for number, prompt in enumerate(row["prompts"], start=1):
                    self.assertEqual((await session.send(prompt)).outcome, "accepted")
                    finished = await self.turn(events, session, None, app_only=True)
                    self.assertIsNotNone(finished.turn_id)
                    self.assertNotIn(finished.turn_id, turn_ids)
                    turn_ids.add(finished.turn_id)
                    after = self.snapshot(row, expected)
                    self.assertEqual(after["ordered_end_before_seal"] - before["ordered_end_before_seal"], number)
        self.check_counters(before, self.snapshot(row, expected), expected)

    async def test_fresh_ask_auto_deny_and_next_turn(self):
        manifest = json.loads(Path(INTERACTIVE_MANIFEST).read_text(encoding="utf-8"))
        for provider in ("claude", "codex"):
            for automatic in (False, True):
                with self.subTest(provider=provider, automatic=automatic):
                    row = manifest[f"{provider}_{'auto_deny' if automatic else 'manual'}"]
                    expected = {"approval_observed": 1, "action_effect": int(not automatic), "next_turn": 1}
                    before = self.snapshot(row, expected)
                    client = Client(executables={provider: tuple(manifest[provider])})
                    selection = {"model": "haiku"} if provider == "claude" else {
                        "model": "gpt-6-luna", "effort": "low"}
                    request = SessionRequest(provider=provider, cwd=row["cwd"], session="ephemeral",
                                             workspace_trusted=True, approval_mode="ask",
                                             approval_policy="auto_deny" if automatic else None, **selection)
                    async with asyncio.timeout(row["deadline_seconds"]):
                        async with await client.open_session(request) as session:
                            events = session.events()
                            self.assertEqual((await session.send(row["prompt"])).outcome, "accepted")
                            await self.turn(events, session, None if automatic else row["approve"])
                            self.assertEqual((await session.send(row["next_prompt"])).outcome, "accepted")
                            await self.turn(events, session, None)
                    self.check_counters(before, self.snapshot(row, expected), expected)

    async def turn(self, events, session, decision, *, app_only=False):
        async for event in events:
            if app_only:
                self.assertNotEqual(event.kind, "tool_call")
            if event.kind == "approval_request":
                self.assertIsNotNone(decision)
                self.assertEqual((await session.reply(event.request_id, decision)).outcome, "accepted")
                decision = None
            if event.kind == "turn_finished":
                self.assertIsNone(decision)
                self.assertEqual(event.outcome, "completed")
                return event
            self.assertNotEqual(event.kind, "finished")
        self.fail("The session ended before settling the turn")

    def snapshot(self, row, expected):
        paths = {name: Path(path) for name, path in row["witnesses"].items()}
        self.assertEqual(set(paths), set(expected))
        self.assertTrue(all(path.is_absolute() for path in paths.values()))
        self.assertEqual(len(set(paths.values())), len(paths))
        return {key: count(path, key) for key, path in paths.items()}

    def check_counters(self, before, after, expected):
        self.assertEqual({key: value - before[key] for key, value in after.items()}, expected)


@unittest.skipUnless(MANIFEST, "requires an enrolled app_tools qualification worker")
class AppToolsQualification(unittest.IsolatedAsyncioTestCase):
    async def test_supervised_haiku_rows(self):
        manifest = json.loads(Path(MANIFEST).read_text(encoding="utf-8"))
        self.assertEqual(set(manifest["rows"]), APP_CASES.keys() | EXISTING_ROUTES.keys())
        executable = tuple(manifest["claude"])
        self.assertTrue(Path(executable[0]).is_absolute())
        client = Client(executables={"claude": executable})
        for name, row in manifest["rows"].items():
            with self.subTest(row=name):
                await self.check_row(client, name, row)

    async def check_row(self, client, name, row):
        self.assertTrue(Path(row["cwd"]).is_absolute())
        app_case = APP_CASES.get(name)
        status, code, required = app_case or ("succeeded", None, EXISTING_WITNESSES)
        if name == "configured_ephemeral":
            required = {**required, "configured_tool_loaded": 1, "configured_mcp_loaded": 1}
        witnesses = {key: Path(path) for key, path in row["witnesses"].items()}
        self.assertEqual(set(witnesses), set(required))
        self.assertTrue(all(path.is_absolute() for path in witnesses.values()))
        self.assertEqual(len(set(witnesses.values())), len(witnesses))
        before = {key: count(path, key) for key, path in witnesses.items()}
        cancel_at = witnesses.get("grant_revoked") if name == "cancel_pending" else None
        native = NATIVE.get(name, ())
        inventories = []
        calls = defaultdict(list)
        if app_case:
            self.assertTrue(Path(row["server"]).is_absolute())
            request = RunRequest(
                "claude", row["cwd"], Prompt.text(row["prompt"]), model="haiku",
                permissions="app_tools", host_policy_attested=True,
                deadline_seconds=row["deadline_seconds"],
                app_tools=AppToolsConfig(
                    row["server"], row.get("args", ()),
                    allowed_tools=APP_TOOL_NAMES, native_tools=native,
                ),
            )
        else:
            profile, retention, resume = EXISTING_ROUTES[name]
            previous = row["resume_session_id"] if resume else None
            if resume:
                self.assertTrue(previous)
            request = RunRequest(
                "claude", row["cwd"], Prompt.text(row["prompt"]), model="haiku",
                permissions=profile, workspace_trusted=profile == "user_cli",
                session=retention, resume_session_id=previous,
                deadline_seconds=row["deadline_seconds"],
            )

        async with client.start(request) as run:
            async def collect():
                async for event in run.events():
                    inventory = getattr(event, "tool_inventory", None)
                    if inventory is not None:
                        inventories.append(inventory)
                    tool = getattr(event, "app_tool", None)
                    if tool is not None:
                        self.assertTrue(tool.call_id)
                        calls[tool.call_id].append(tool)

            if cancel_at is not None:
                async with asyncio.TaskGroup() as group:
                    group.create_task(collect())
                    async with asyncio.timeout(request.deadline_seconds):
                        while count(cancel_at, "grant_revoked") == before["grant_revoked"]:
                            await asyncio.sleep(0.02)
                    # The supervisor publishes this witness after revoking the grant.
                    await run.cancel()
            else:
                await collect()
            result = await run.wait()

        outcome = (result.status, result.error.code if result.error else None)
        self.assertEqual(outcome, (status, code))
        if name in {"active_invalidation", "mid_call_loss", "transient_drift"}:
            self.assertEqual(result.error.reason, "app_tools_revoked")
        for key, expected in required.items():
            self.assertEqual(count(witnesses[key], key) - before[key], expected, key)
        for phases in calls.values():
            self.assertEqual(len({event.name for event in phases}), 1)
            self.assertIn([event.phase for event in phases], (
                ["call"], ["call", "result"], ["call", "result", "denied"], ["call", "denied"], ["denied"],
            ))
        if name in FULL_APP_SUCCESS:
            self.assertEqual(len(inventories), 2)
            self.assertEqual(set(inventories[0].native_tools), set(native))
            self.assertEqual(set(inventories[1].native_tools), set(native))
            self.assertEqual(result.tool_inventory, inventories[1])
            for inventory in inventories:
                server, = inventory.mcp_servers
                self.assertEqual((server.name, server.status, server.source), ("app", "connected", "dynamic"))
                self.assertEqual(set(server.tools), set(APP_TOOL_NAMES))
            self.assertEqual(len(calls), 2)
            self.assertEqual({phases[0].name for phases in calls.values()}, set(APP_TOOL_NAMES))
            for phases in calls.values():
                self.assertEqual([event.phase for event in phases], ["call", "result"])
                self.assertIs(phases[-1].is_error, False)
        if name == "app_denial":
            self.assertTrue(any([event.phase for event in phases] == ["call", "result"]
                                and phases[-1].is_error for phases in calls.values()))
        if required.get("prompt_frames") == 0 or required.get("claude_invocations") == 0:
            self.assertFalse(calls)
            self.assertIsNone(result.tool_inventory)
        if not app_case:
            self.assertEqual(len(inventories), 1)
            inventory = inventories[0]
            self.assertEqual(result.tool_inventory, inventory)
            if name == "configured_ephemeral":
                self.assertIn("Read", inventory.native_tools)
                server = next((server for server in inventory.mcp_servers if server.name == "fixture"), None)
                self.assertIsNotNone(server)
                self.assertEqual(server.status, "connected")
                self.assertEqual(server.tools, ("lookup",))
            else:
                self.assertEqual(inventory.native_tools, ())
                self.assertEqual(inventory.mcp_servers, ())
            self.assertFalse(calls)
