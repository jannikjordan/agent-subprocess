"""Claude's sign-in with a link and a code, through the real core and a synthetic CLI."""

import asyncio
import json
import os
import pickle
import sys
import uuid
from pathlib import Path
from unittest import IsolatedAsyncioTestCase
from unittest.mock import patch

from _binaries import fake_cli, needs_debug_core, real_core
from _scenarios import install_sidecar, launches, observations, wait_for_path, workspace_directory

from agent_subprocess import AuthCodeChallenge, AuthFinished, AuthStarted, Client
from agent_subprocess import _protocol_frames as frames
from agent_subprocess._auth import _admitted

PROMPT = "Paste code here if prompted > "
NOT_AWAITED = "No sign-in code is awaited now."
FORMAT = "The code does not have the format of a sign-in code."
UNCONFIRMED = "The sign-in ended before the code's delivery was confirmed. Its result says how it ended."
OUT = {"loggedIn": False, "authMethod": "none"}
ELIGIBLE = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "pro"}


@needs_debug_core
class CodeSignInTest(IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        real_core()
        self.root = Path(self.enterContext(workspace_directory())).resolve()
        self.enterContext(patch.dict(os.environ, {
            "AGENT_SUBPROCESS_CORE_TEST_CONFINE": str(self.root),
        }))
        self.enterContext(patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(self.config("claude-config"))}))
        self.secret = uuid.uuid4().hex
        self.link = f"https://claude.ai/oauth/authorize?z-{self.secret}"
        self.code = f"{self.secret}#{uuid.uuid4().hex}"

    def config(self, name):
        path = self.root / name
        path.mkdir(exist_ok=True)
        return path

    def install(self, before, account=OUT, **login):
        binary = self.root / f"claude-{uuid.uuid4().hex}{fake_cli().suffix}"
        install_sidecar(fake_cli(), binary, {
            "version": "2.1.358 (Claude Code)",
            "record_env": ["CLAUDE_CONFIG_DIR", "BROWSER"],
            "account": {"expect_argv": ["--safe-mode", "--restricted", "auth", "status", "--json"],
                        "report_config_dir": True, "result": account},
            "logout": {"expect_argv": ["auth", "logout"]},
            "login": {"expect_argv": ["auth", "login"], "before": before, **login},
        }, "claude.observations.jsonl")
        return Client(executables={"claude": binary})

    def shown(self, link=None):
        return {"stdout": f"Opening browser to sign in\nIf the browser didn't open, visit:\n{link or self.link}\n{PROMPT}"}

    def accepting(self, then=(), checking=()):
        """A CLI that takes the code; `checking` delays the account check after it."""
        account = {"expect_argv": ["--safe-mode", "--restricted", "auth", "status", "--json"],
                   "report_config_dir": True, "result": ELIGIBLE, "before": list(checking)}
        return self.install([self.shown(), {"read_line": {"expect": self.code}}, *then], next_account=account)

    async def sign_in(self, client, act=None, deadline=30):
        """The event types, the result and what `act` returned at the challenge."""
        seen, acted = [], None
        async with client.start_sign_in("claude", method="code", deadline_seconds=deadline) as session:
            async for event in session.events():
                seen.append(event)
                if isinstance(event, AuthCodeChallenge) and act is not None:
                    acted = await act(session, event)
            result = await session.wait()
        return seen, result, acted

    async def submit_right(self, session, _event):
        return await session.submit_code(f"  {self.code}\n")

    def assert_failed(self, result, code, status="signed_out"):
        self.assertEqual((result.outcome, result.status, result.error.code), ("failed", status, code))

    async def test_success_hands_over_the_link_and_takes_the_code(self):
        events, result, answer = await self.sign_in(self.accepting(), self.submit_right)
        self.assertEqual(list(map(type, events)), [AuthStarted, AuthCodeChallenge, AuthFinished])
        self.assertEqual(events[1].url, self.link)
        self.assertIsNone(answer)
        self.assertEqual((result.outcome, result.status, result.plan), ("succeeded", "signed_in_eligible", "pro"))
        login = next(row for row in launches(self.root, "claude") if row["argv"] == ["auth", "login"])
        self.assertFalse(Path(login["env"]["BROWSER"]).exists())

    async def test_a_wrong_code_ends_the_attempt(self):
        client = self.install([self.shown(), {"read_line": {}},
                               {"stderr": "Couldn't log in: That code wasn't accepted. Sign in again.\n"},
                               {"exit": 1}], account=ELIGIBLE)
        _, result, answer = await self.sign_in(client, self.submit_right)
        self.assertIsNone(answer)
        # The valid sign-in the account had is still reported.
        self.assert_failed(result, "auth_code_rejected", "signed_in_eligible")

    async def test_a_crash_after_the_code_is_not_a_rejection(self):
        client = self.install([self.shown(), {"read_line": {}}, {"exit": 3}])
        _, result, _ = await self.sign_in(client, self.submit_right)
        self.assert_failed(result, "auth_flow_failed")

    async def test_cancel_before_the_link(self):
        client = self.install([{"sleep_ms": 30000}])
        async with client.start_sign_in("claude", method="code", deadline_seconds=30) as session:
            early = await session.submit_code(self.code)
            result = await session.cancel()
        self.assertEqual((result.outcome, early.code, early.message), ("cancelled", "invalid_request", NOT_AWAITED))

    async def test_cancel_after_the_link(self):
        client = self.install([self.shown(), {"sleep_ms": 30000}])

        async def cancel(session, _event):
            await session.cancel()
            return await session.submit_code(self.code)

        _, result, late = await self.sign_in(client, cancel)
        self.assertEqual((result.outcome, late.message), ("cancelled", NOT_AWAITED))

    async def test_a_code_before_the_link_is_refused_and_not_written(self):
        client = self.install([{"sleep_ms": 1500}, self.shown(), {"read_line": {"expect": self.code}},
                               {"exit": 1}])

        async def early_then_right():
            async with client.start_sign_in("claude", method="code", deadline_seconds=30) as session:
                events = session.events()
                await anext(events)
                early = await session.submit_code(self.code)
                challenge = await anext(events)
                return early, challenge, await session.submit_code(self.code), await session.wait()

        early, challenge, later, result = await early_then_right()
        self.assertEqual((early.message, later), (NOT_AWAITED, None))
        self.assertIsInstance(challenge, AuthCodeChallenge)
        self.assert_failed(result, "auth_flow_failed")

    async def test_only_one_of_two_codes_is_written(self):
        async def twice(session, _event):
            return await asyncio.gather(session.submit_code(self.code), session.submit_code(self.code))

        _, result, (first, second) = await self.sign_in(self.accepting(then=[{"sleep_ms": 500}]), twice)
        self.assertEqual((first, second.message, result.outcome), (None, NOT_AWAITED, "succeeded"))

    async def test_a_badly_formed_code_is_refused_and_the_attempt_goes_on(self):
        async def bad_then_right(session, _event):
            refused = [await session.submit_code(bad) for bad in
                       ("", "short", "a" * 3000, f"{self.code}\n/logout", f"{self.code}\x1b[A", f"{self.code} x")]
            return refused, await session.submit_code(self.code)

        _, result, (refused, answer) = await self.sign_in(self.accepting(), bad_then_right)
        self.assertEqual({(error.code, error.message) for error in refused}, {("invalid_request", FORMAT)})
        self.assertEqual((answer, result.outcome), (None, "succeeded"))

    async def test_deadline(self):
        _, result, _ = await self.sign_in(self.install([self.shown(), {"sleep_ms": 30000}]), deadline=3)
        self.assertEqual((result.outcome, result.error.code), ("timed_out", "timeout"))

    async def test_output_that_does_not_fit_ends_at_once(self):
        for link in ("https://example.com/oauth/authorize?z-abc",
                     "https://claude.ai/oauth/authorize?redirect_uri=http%3A%2F%2Flocalhost%3A1%2Fcallback",
                     f"{self.link}\n{self.link}", "no link here"):
            with self.subTest(link=link):
                events, result, _ = await self.sign_in(self.install([self.shown(link), {"sleep_ms": 30000}]))
                self.assertEqual(list(map(type, events)), [AuthStarted, AuthFinished])
                self.assert_failed(result, "unsupported_setting")

    async def test_no_output_ends_before_the_deadline(self):
        self.enterContext(patch.dict(os.environ, {
            "AGENT_SUBPROCESS_CORE_TEST_SPAWN_DELAY": "claude-auth-link-wait:500",
        }))
        for before, code in (([{"sleep_ms": 30000}], "unsupported_setting"), ([{"exit": 0}], "unsupported_setting"),
                             ([{"exit": 7}], "auth_flow_failed")):
            with self.subTest(before=before):
                _, result, _ = await self.sign_in(self.install(before))
                self.assert_failed(result, code)

    async def test_two_people_with_their_own_folders(self):
        """Claude's sign-ins of one OS user share a lock, so a second one is told it is busy."""
        first = self.install([self.shown(), {"sleep_ms": 30000}])
        second = self.install([self.shown()])

        async def while_held(_session, _event):
            with patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(self.config("other"))}):
                _, result, _ = await self.sign_in(second)
            await _session.cancel()
            return result

        _, _, other = await self.sign_in(first, while_held)
        self.assert_failed(other, "auth_busy", "unknown")

    async def test_a_code_the_sign_in_never_answered_is_not_called_unwritten(self):
        marker = self.root / "checking"
        client = self.accepting(checking=[{"touch": marker.name}, {"sleep_ms": 800}])

        async def during_the_check(session, _event):
            await session.submit_code(self.code)
            self.assertTrue(await wait_for_path(marker, 6))
            return await session.submit_code(self.code)

        _, result, late = await self.sign_in(client, during_the_check)
        self.assertEqual((result.outcome, late.code, late.message), ("succeeded", "auth_flow_failed", UNCONFIRMED))

    async def test_output_after_the_prompt_ends_the_attempt_without_the_code(self):
        question = {"stdout": "\nDelete everything? "}
        for before in ([{"stdout": self.shown()["stdout"] + question["stdout"]}],
                       [self.shown(), {"sleep_ms": 500}, question]):
            with self.subTest(before=len(before)):
                client = self.install([*before, {"sleep_ms": 30000}])
                _, result, _ = await self.sign_in(client)
                self.assert_failed(result, "unsupported_setting")
        self.assertFalse([row for row in observations(self.root, "claude") if "line" in row])

    async def test_an_exit_without_a_written_code_is_no_success(self):
        client = self.install([self.shown(), {"sleep_ms": 500}, {"exit": 0}], account=ELIGIBLE)
        _, result, _ = await self.sign_in(client)
        self.assert_failed(result, "auth_flow_failed", "signed_in_eligible")

    async def test_the_rejection_text_counts_only_after_the_code(self):
        earlier = {"stderr": "That code wasn't accepted\n"}
        client = self.install([earlier, {"sleep_ms": 300}, self.shown(), {"read_line": {}}, {"exit": 1}])
        _, result, _ = await self.sign_in(client, self.submit_right)
        self.assert_failed(result, "auth_flow_failed")

    async def test_the_end_drops_unread_challenges(self):
        client = self.install([self.shown(), {"sleep_ms": 500}, {"exit": 1}])
        async with client.start_sign_in("claude", method="code", deadline_seconds=30) as session:
            await session.wait()
            seen = [type(event) async for event in session.events()]
        self.assertEqual(seen, [AuthStarted, AuthFinished])

    async def test_a_process_left_behind_keeps_the_sign_in_unverified(self):
        if sys.platform != "darwin":
            self.skipTest("Darwin observes escaped descendants without signalling them")
        for end in ("cancel", "failure"):
            with self.subTest(end=end):
                running = f"{end}-running"
                escaped = {"spawn": {"steps": [{"setsid": True}, {"touch": running}, {"sleep_ms": 12000}]}}
                last = {"sleep_ms": 30000} if end == "cancel" else {"exit": 1}
                # The pause lets the core see the child before it is reparented.
                client = self.install([escaped, {"wait_for_file": running}, {"sleep_ms": 500}, self.shown(), last])

                async def cancel(session, _event):
                    return await session.cancel() if end == "cancel" else None

                _, result, _ = await self.sign_in(client, cancel, deadline=6)
                self.assert_failed(result, "auth_cleanup_unsafe", "unknown")

    async def test_the_status_offers_the_route(self):
        client = self.install([])
        claude = next(info for info in await client.list_providers(operation="auth") if info.provider == "claude")
        check = next(row for row in claude.feature_status(operation="auth") if row.name == "code_sign_in")
        self.assertEqual((check.available, check.message, check.minimum_version), (True, None, "2.1.351"))

    def test_a_code_answer_carries_only_the_core_texts(self):
        def admitted(error_code, message):
            frame = {"type": "auth_event", "auth_id": "a", "provider": "claude", "action": "sign_in", "sequence": 2,
                     "kind": "code_answer", "data": {"error_code": error_code, "message": message}}
            members = {name: value for name, value in frame.items() if name != "type"}
            return _admitted(members, frames.AUTH_EVENT) and frames.AUTH_EVENT_RULE(members)

        self.assertTrue(admitted(None, None))
        self.assertTrue(admitted("invalid_request", FORMAT))
        self.assertTrue(admitted("invalid_request", NOT_AWAITED))
        for pair in ((None, FORMAT), ("invalid_request", None), ("invalid_request", self.code),
                     ("auth_flow_failed", FORMAT)):
            self.assertFalse(admitted(*pair), pair)

    async def test_link_and_code_stay_out_of_errors_repr_logs_and_arguments(self):
        client = self.install([self.shown(), {"read_line": {}}, {"stderr": f"{self.link} {self.code}\n"},
                               {"exit": 1}])
        with self.assertNoLogs("agent_subprocess", level="DEBUG"):
            events, result, answer = await self.sign_in(client, self.submit_right)
        texts = repr((events, result, answer))
        self.assertNotIn(self.secret, texts)
        self.assertNotIn(self.secret, json.dumps([row["argv"] for row in launches(self.root, "claude")]))
        with self.assertRaises(TypeError):
            pickle.dumps(events[1])
