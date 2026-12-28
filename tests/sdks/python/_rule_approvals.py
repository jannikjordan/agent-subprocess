"""What a run or a chat writes to the core when an approval waits.

The fake core asks once per case. The record holds what the application saw and
what the SDK wrote after its request: the manual reply, the policy's own reply,
the cancellation, and what follows a rejected receipt.
"""

import asyncio
import json

from _rule_facts import _HELLO, _OBSERVED, _READ, _RUN_ID, control_lane
from _rule_public import reduce
from _rule_values import CASES, PROVIDERS, request_fields
from agent_subprocess import RunRequest, SessionRequest
from agent_subprocess._session_events import ApprovalRequest, SessionError
from agent_subprocess._codec.session import _DATA

_PAUSE = {"sleep_ms": 200}


def _frame(sequence: int, provider: str, kind: str, turn: str | None, data: dict) -> dict:
    return {"emit": {"type": "session_event", "session_ref": _RUN_ID, "provider": provider,
                     "sequence": sequence, "kind": kind, "turn_id": turn, "data": data}}


def _finished(operation: str, provider: str) -> dict:
    if operation == "run":
        return {"emit": {"type": "finished", "result": {
            "run_id": _RUN_ID, "provider": provider, "status": "succeeded", "text": "Ready.", "error": None}}}
    return {"emit": {"type": "finished", "session": {
        "session_ref": _RUN_ID, "provider": provider, "status": "closed", "error": None,
        "native_session_id": "synthetic"}}}


def _core_answer(policy: str, decisions: list) -> str | None:
    """What the core names on the cards of the case table (`approval::policy_decision`)."""
    refused = next((choice for choice in ("deny", "decline", "cancel") if choice in decisions), None)
    proven = [choice for choice in ("allow", "accept") if choice in decisions]
    eligible = policy == "auto_approve" and refused and len(proven) == 1
    return proven[0] if eligible else refused


def _script(operation: str, provider: str, decisions: list, receipt: str, policy: str | None) -> list:
    """The steps after the request. The core answers the reply it was sent."""
    number = 1
    steps = []
    if operation == "open_session":
        steps.append(_frame(number, provider, "session", None, {
            "native_session_id": "synthetic", "state": "attested", "approval_mode": "ask", "model": None,
            "cwd": "/synthetic", "title": None, "title_source": "unknown"}))
        number += 1
    action = {"tool": "Read", "input": {"path": "a"}, "paths": ["a"]}
    kind = "tool" if set(decisions) <= set(CASES["approvals"]["tool_decisions"]) else "command"
    if kind == "command":
        action = {"command": "echo synthetic", "cwd": "/synthetic"}
    data = {"request_id": "a1", "kind": kind, "preview_complete": True, "decisions": decisions, "action": action}
    if policy and "policy_decision" in _DATA["approval_request"]:
        data["policy_decision"] = _core_answer(policy, decisions)
    steps.append(_frame(number, provider, "approval_request", "turn-1", data))
    error = None if receipt == "accepted" else {"code": "invalid_request", "message": "Synthetic."}
    steps += [_READ, _frame(number + 1, provider, "command_result", None, {
        "command_id": _RUN_ID, "outcome": receipt, "error": error})]
    # A policy gives up on a rejected reply; the core waits for that too.
    if policy and error:
        steps.append(_READ)
    # A current core ends the commands before it finishes.
    done = {"emit": {"type": "commands_done", "session_ref": _RUN_ID, "provider": provider, "last_sequence": number + 1,
                     "ordinary_count": 1, "close_id": None, "status": "closed", "error_code": None}}
    return [*steps, _PAUSE, done, _finished(operation, provider)]


def approval_cases(recorder):
    """(name, call, steps) for each card, policy and receipt on both routes."""
    table = CASES["approvals"]
    workspace = str(recorder.workspace)
    for operation in ("run", "open_session"):
        base = CASES["bases"][operation]["configured" if operation == "run" else "chat"]
        for provider, policy, chosen in table["routes"][operation]:
            fields = request_fields(provider, base, chosen, workspace)
            for decisions in table["cards"]:
                # A policy chooses itself; an app names a decision of its own.
                replies = [None] if policy else table["replies"]
                if not policy and decisions not in table["replied_cards"]:
                    continue
                for reply in replies:
                    for receipt in ("accepted", "rejected"):
                        name = f"{operation}/{provider}/{policy}/{','.join(decisions)}/{reply}/{receipt}"
                        call = _asked(operation, fields, decisions, reply)
                        lane = control_lane(fields) if operation == "run" else False
                        yield name, call, _script(operation, provider, decisions, receipt, policy), lane
    for provider in PROVIDERS:
        fields = request_fields(provider, CASES["bases"]["run"]["plain"], {}, workspace)
        steps = [_PAUSE, _finished("run", provider)]
        yield f"run/{provider}/unforwarded", _reply_unasked(fields), steps, control_lane(fields)


def _reply_unasked(fields: dict):
    """Reply on a run that forwards no approvals."""
    async def call(client, core):
        async with client.start(RunRequest(**fields)) as session:
            try:
                answered = await session.reply("a1", "allow")
            except SessionError as error:
                answered = error
            return [answered, await session.wait()]

    return call


def _asked(operation: str, fields: dict, decisions: list, reply: str | None):
    """Make the request, and answer the card as the case says."""
    choice = None if reply is None else {"first": decisions[0], "last": decisions[-1]}.get(reply, reply)

    async def answer(handle) -> list:
        seen = []
        async for event in handle.events():
            seen.append(event)
            if isinstance(event, ApprovalRequest):
                # With a policy active this asks for the restriction on manual replies.
                try:
                    seen.append(await handle.reply(event.request_id, choice or decisions[0]))
                except SessionError as error:
                    seen.append(error)
        return seen

    async def call(client, core):
        if operation == "run":
            async with client.start(RunRequest(**fields)) as session:
                return [await answer(session), await session.wait()]
        return await answer(await client.open_session(SessionRequest(**fields)))

    return call


def written(core) -> list:
    """The frames the SDK wrote after its request, in order."""
    log = core.path.with_name(_OBSERVED).read_text("utf-8")
    sent = b"".join(bytes.fromhex(entry["hex"]) for entry in map(json.loads, log.splitlines())
                    if entry["event"] == "read")
    frames = [json.loads(line) for line in sent.splitlines()]
    requests = [index for index, frame in enumerate(frames) if frame["type"] in ("run", "open_session")]
    after = frames[requests[0] + 1:] if requests else []
    return after
