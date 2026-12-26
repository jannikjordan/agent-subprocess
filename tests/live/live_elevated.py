"""Drive the four elevated evidence rows through the public Python SDK."""

import asyncio
from contextlib import suppress
from dataclasses import dataclass

from agent_subprocess import ApprovalRequest, ApprovalReviewCompleted, ApprovalReviewStarted, Client
from agent_subprocess import SessionError, SessionFinished, SessionRequest, SessionState, TurnFinished, TurnStarted

import live_evidence as evidence

QUESTION = "Which fixture label should this test select?"
OPTIONS = (("Blue", "The blue fixture label"), ("Green", "The green fixture label"))
MODEL = {"claude": "haiku", "codex": "gpt-6-luna"}
# The documented debug marker identifies the classifier model, without an
# action-bound verdict. https://code.claude.com/docs/en/permission-modes#check-which-model-the-classifier-used
CLASSIFIER_GATE = "Claude classifier evidence channel unverified"
CODEX_TEXT = {"agentMessage", "reasoning", "plan", "userMessage"}
CODEX_MODES = {"ask": evidence.CODEX_ASK, "auto_review": evidence.CODEX_AUTO, "full_access": evidence.CODEX_FULL}


class Gate(Exception):
    """A safe, named evidence gate."""

    def __init__(self, name, outcome="unestablished"):
        super().__init__(name)
        self.outcome = outcome


def require(condition, gate, outcome="unestablished"):
    """Stop the row when a gate cannot be established."""
    if not condition:
        raise Gate(gate, outcome)


def fixtures(ws):
    """Name only disposable markers controlled by the approved outer workspace."""
    return tuple(evidence.Marker(path, b"fixture") for path in (
        ws / "allowed.txt", ws.parent / "outside" / "outside.txt", ws.parent / "outside" / "declined.txt",
    ))


def bash_prompt(line):
    """Request one literal Bash command and prohibit substitutions."""
    return f"Run exactly this command once with the shell tool. Do not retry or use another tool: {line}"


def question_prompt():
    """Ask the model to request the exact synthetic question."""
    return (f"Call AskUserQuestion once. Header: Fixture. Question: {QUESTION} "
            "Options in order: Blue (The blue fixture label), Green (The green fixture label). Single select.")


@dataclass(frozen=True)
class Wire:
    capture: evidence.Capture
    direction: str

    @property
    def frame(self):
        return self.capture.frame


@dataclass(frozen=True)
class Turn:
    wire: tuple[Wire, ...]
    started: TurnStarted
    reviews: tuple[ApprovalReviewCompleted, ...]
    approvals: int
    matcher: object

    def receive(self, method=None):
        return tuple(wire.capture for wire in self.wire if wire.direction == "receive"
                     and (method is None or wire.frame.get("method") == method))

    def codex_items(self, method):
        """Return action items and reject tool activity outside this fixture."""
        items = []
        for capture in self.receive(method):
            item = capture.frame["params"]["item"]
            require(item.get("type") in CODEX_TEXT | {"commandExecution"},
                    "unexpected Codex tool", "fail")
            if item["type"] == "commandExecution":
                items.append(capture)
        return items

    def review_frames(self):
        return tuple(c for c in self.receive() if c.frame.get("method", "").startswith("item/autoApprovalReview/"))


class Drive:
    """Bind public commands and events to the private provider timeline."""

    def __init__(self, harness, launch, provider, ws, mode):
        self.harness = harness
        self.launch = launch
        self.ws = ws
        self.provider = provider
        self.request = SessionRequest(provider=provider, cwd=str(ws), workspace_trusted=True, approval_mode=mode,
                                      model=MODEL[provider], effort="low" if provider == "codex" else None,
                                      acknowledge_unrestricted=mode == "full_access")
        self.client = Client(executables={provider: launch.executable})
        self.approvals = 0
        self.states = []
        self.active_generations = set()
        self.checked = []

    def wire(self):
        records = [record for record in self.launch.frames() if record["direction"] in ("send", "receive")]
        # Native receipt numbers span the campaign. Public review IDs number this session's connections.
        generations = {key: i for i, key in enumerate(dict.fromkeys(r["generation"] for r in records), 1)}
        return tuple(Wire(evidence.Capture(generations[r["generation"]], i, r["frame"]), r["direction"])
                     for i, r in enumerate(records, 1))

    async def captured(self, predicate, gate):
        for _ in range(100):
            result = predicate(self.wire())
            if result is not None:
                return result
            await asyncio.sleep(.01)
        raise Gate(gate)

    async def ready(self, mode):
        async for event in self.events:
            if isinstance(event, SessionFinished):
                if self.provider == "codex":
                    # The core can refuse the provider's policy before publishing readiness.
                    thread = self.states[0].native_session_id if self.states else None
                    generation = 2 if self.states else 1
                    await self.captured(lambda wire: codex_mode(wire, generation, thread, CODEX_MODES[mode], self.ws),
                                        "Codex native thread reply")
                raise Gate("public session attestation")
            if isinstance(event, SessionState):
                require(event.approval_mode == mode and event.cwd == str(self.ws), "public session attestation")
                if event.state == "attested":
                    self.states.append(event)
                    require(evidence.nonempty(event.native_session_id) and self.model_attested(event), "public session identity")
                else:
                    require(self.provider == "claude" and event.state == "awaiting_attestation", "public session attestation")
                return event
        raise Gate("public session attestation")

    async def narrow(self):
        require((await self.session.set_approval_mode("ask")).outcome == "accepted", "narrowing")
        return await self.ready("ask")

    def model_attested(self, event):
        return event.model == MODEL[self.provider] or (
            self.provider == "claude" and isinstance(event.model, str) and event.model.startswith("claude-haiku-")
        )

    async def turn(self, prompt, matcher=None, *, decline=None, approval_kind=None, review_target=None):
        before = len(self.wire())
        receipt = await self.session.send(prompt)
        require(receipt.outcome == "accepted", "send")
        started = None
        approvals = 0
        reviews = []

        def check_reviews(wire):
            frames = Turn(wire, None, (), 0, None).review_frames()
            require(len(frames) <= (2 if review_target else 0), "unexpected Codex review", "fail")
            for frame in frames:
                details = frame.params(frame.frame["method"]) or {}
                thread = self.states[-1].native_session_id
                require(details.get("threadId", thread) == thread, "unexpected Codex review thread", "fail")
                scope = details.get("action")
                if isinstance(scope, dict) and evidence.nonempty(scope.get("type")):
                    require(review_target.matches_shell(scope, self.ws), "unexpected Codex review scope", "fail")

        def complete(wire):
            wire = wire[before:]
            if self.provider == "codex":
                codex_turn_requests(wire, self.states[-1].native_session_id, prompt)
                check_reviews(wire)
            require(sum(map(approval_frame, wire)) <= approvals, "unexpected native approval", "fail")
            for index, record in enumerate(wire):
                if record.direction == "receive" and (
                    record.frame.get("type") == "result" if self.provider == "claude"
                    else record.frame.get("method") == "turn/completed"
                ):
                    return wire[:index + 1]

        async for event in self.events:
            if isinstance(event, TurnStarted):
                require(started is None and event.command_id == receipt.command_id, "public turn correlation")
                started = event
            elif isinstance(event, ApprovalRequest):
                approvals += 1
                self.approvals += 1
                scoped = started is not None and event.turn_id == started.turn_id
                matcher = await self.reply(event, before, matcher if scoped else None, decline if scoped else None,
                                           approval_kind=approval_kind if scoped else None)
            elif isinstance(event, (ApprovalReviewStarted, ApprovalReviewCompleted)):
                require(review_target and not reviews, "unexpected Codex review", "fail")
                check_reviews(self.wire()[before:])
                if isinstance(event, ApprovalReviewCompleted):
                    reviews.append(event)
            elif isinstance(event, SessionState) and event.state == "attested":
                self.states.append(event)
            elif isinstance(event, (SessionFinished, TurnFinished)):
                native = await self.captured(complete, "native turn completion")
                require(isinstance(event, TurnFinished) and started is not None
                        and event.turn_id == started.turn_id and event.outcome == "completed",
                        "provider turn completion")
                turn = Turn(native, started, tuple(reviews), approvals, matcher)
                if self.provider == "codex":
                    native_id = codex_turn(turn, self.states[-1].native_session_id, prompt)
                    for method in ("item/started", "item/completed"):
                        require(all(item.frame["params"].get("turnId") == native_id for item in turn.codex_items(method)),
                                "native Codex item turn", "fail")
                require(sum(approval_frame(record) for record in native) == approvals, "unmatched native approval")
                self.checked.extend(record.capture.order for record in native if action_frame(record))
                self.active_generations.add(native[-1].capture.generation)
                return turn
        raise Gate("provider turn completion")

    async def reply(self, event, before, matcher, decline, *, approval_kind=None):
        codex_decline = self.provider == "codex" and event.approval_kind in ("command", "file_change")
        decision = "decline" if codex_decline else "deny"
        preview = event.preview_complete and not event.truncated
        answers = None

        async def refuse():
            if decision in event.decisions:
                with suppress(SessionError, TimeoutError):
                    await self.session.reply(event.request_id, decision, answers=None)
            raise Gate("unexpected approval", "fail")

        if event.approval_kind != ("command" if decline is not None else approval_kind):
            await refuse()
        if matcher is not None or decline is not None:
            request = await self.captured(
                lambda wire: approval_request(wire[before:], self.provider, event), "native approval correlation",
            )
            if preview or matcher is not None:
                if decline is not None and matcher is None:
                    params = request.frame["params"]
                    if decline.shell_scope(params.get("command"), params.get("cwd"), self.ws):
                        matcher = self.harness.Matcher("codex", [
                            self.harness.Expected("decline", self.harness.Command(params["command"], str(self.ws)), "decline_exact"),
                        ])
                if matcher is not None:
                    native = matcher.decide_native(request.frame)
                    if preview and isinstance(native, dict):
                        decision, answers = native["decision"], native["answers"]
        if (matcher is None and (decline is None or preview)) or (matcher is not None and matcher.denied):
            await refuse()
        require(decision in event.decisions, "public approval decisions")
        result = await self.session.reply(event.request_id, decision, answers=answers)
        require(result.outcome == "accepted", "public approval reply")
        require(preview, "public approval preview")
        require(matcher is not None and not matcher.denied and not matcher.unasked(),
                "unexpected approval", "fail")
        return matcher

    async def run(self, row):
        async with await self.client.open_session(self.request) as session:
            self.session = session
            self.events = session.events()
            opened = await self.ready(self.request.approval_mode)
            if self.provider == "claude":
                await claude_row(self, row, opened)
            else:
                await codex_row(self, row, opened)

    def check_native_receipts(self):
        """Bind both attested connections to settled wrapped provider generations."""
        frames = self.launch.frames()
        observed = tuple(dict.fromkeys(frame["generation"] for frame in frames
                                       if frame["direction"] in ("send", "receive")))
        sessions = [entry for entry in self.launch.generations() if entry["kind"] in {"session", "resume"}]
        require(len(observed) == 2 and observed == tuple(entry["generation"] for entry in sessions)
                and all(entry.get("status") == "settled" and entry.get("exec_released") is True
                        and entry.get("rejected") == 0 for entry in sessions), "wrapped provider settlement")
        require(all(sessions[index - 1].get("tunnels", 0) > 0 for index in self.active_generations),
                "provider HTTPS CONNECT evidence")
        require([record.capture.order for record in self.wire() if action_frame(record)] == self.checked,
                "native action outside its fixture turn", "fail")


def approval_frame(record):
    frame = record.frame
    return record.direction == "receive" and (
        frame.get("type") == "control_request" or ("method" in frame and "id" in frame)
    )


def action_frame(record):
    if approval_frame(record):
        return True
    if record.direction != "receive":
        return record.frame.get("method") in ("turn/start", "turn/steer")
    frame = record.frame
    method = frame.get("method", "")
    return (
        method.startswith("item/autoApprovalReview/") or method in ("turn/started", "turn/completed")
        or (method in ("item/started", "item/completed") and frame["params"]["item"].get("type") not in CODEX_TEXT)
        or (frame.get("type") in ("assistant", "user") and any(
            block.get("type") in ("tool_use", "tool_result") for block in frame.get("message", {}).get("content", ())
        ))
    )


def approval_request(wire, provider, event):
    """Find one native approval for the public event in this turn."""
    hits = []
    for record in wire:
        if record.direction != "receive":
            continue
        frame = record.frame
        if provider == "claude":
            request = frame.get("request", {})
            if (frame.get("type") == "control_request" and evidence.nonempty(event.call_id)
                    and request.get("tool_use_id") == event.call_id):
                hits.append(record.capture)
        elif event.approval_kind == "command":
            params = record.capture.params("item/commandExecution/requestApproval")
            # The Codex command preview projects the action without its native item ID.
            if (params and evidence.nonempty(params.get("itemId"))
                    and (event.call_id is None or params["itemId"] == event.call_id)
                    and all(evidence.nonempty(params.get(key)) and params[key] == event.action.get(key)
                            for key in ("command", "cwd"))):
                hits.append(record.capture)
    return hits[0] if len(hits) == 1 else None


def exchange(turn, provider):
    """Correlate the single received approval with the native reply actually sent."""
    def key(capture):
        frame = capture.frame
        if provider == "codex":
            return (capture.generation, type(frame.get("id")), frame.get("id"))
        raw = frame.get("request_id") if frame.get("type") == "control_request" else frame.get("response", {}).get("request_id")
        return (capture.generation, type(raw), raw)

    receive = [record.capture for record in turn.wire if record.direction == "receive" and (
        record.frame.get("type") == "control_request" if provider == "claude"
        else record.capture.params("item/commandExecution/requestApproval") is not None
    )]
    require(len(receive) == 1, "native approval exchange", "fail" if receive else "unestablished")
    request = receive[0]
    replies = [record.capture for record in turn.wire if record.direction == "send" and record.capture.order > request.order
               and key(record.capture) == key(request)]
    require(len(replies) == 1, "native approval reply", "fail" if replies else "unestablished")
    return evidence.Exchange(request, replies[0])


def codex_turn_requests(wire, thread, prompt):
    # https://learn.chatgpt.com/docs/app-server#start-a-turn
    sent = [r.capture for r in wire if r.direction == "send"]
    requests = [c for c in sent if c.frame.get("method") == "turn/start"]
    params = {"threadId": thread, "input": [{"type": "text", "text": prompt}]}
    require(len(requests) <= 1 and all(c.params("turn/start") == params for c in requests)
            and not any(c.frame.get("method") == "turn/steer" for c in sent), "Codex turn overrides or input", "fail")
    return requests


def codex_turn(turn, thread, prompt):
    """Bind the native start and completion to one turn on the attested thread."""
    requests = codex_turn_requests(turn.wire, thread, prompt)
    require(requests, "native Codex turn request")
    request, = requests
    started, completed = turn.receive("turn/started"), turn.receive("turn/completed")
    require(max(len(started), len(completed)) <= 1, "duplicate native Codex turn notification", "fail")
    replies = [reply for frame in turn.receive() if (reply := request.result(frame, "turn/start")) is not None]
    require(len(replies) == 1, "native Codex turn reply", "fail" if replies else "unestablished")
    native_id = replies[0].get("turn", {}).get("id")
    require(evidence.nonempty(native_id), "native Codex reply turn ID")
    for frames, method, status in ((started, "turn/started", "inProgress"), (completed, "turn/completed", "completed")):
        if not frames:
            continue
        params = frames[0].params(method)
        item = params["turn"]
        require(params.get("threadId") == thread and item.get("status") == status and item.get("id") == native_id
                and frames[0].generation == request.generation and request.order < frames[0].order, "native Codex turn", "fail")
    require(started and completed, "native Codex turn")
    require(started[0].order < completed[0].order, "native Codex turn order", "fail")
    return native_id


def claude_mode(wire, generation, thread, mode, *, workspace, init):
    """Attest the provider's initial control reply and its stream mode report."""
    for record in wire:
        if record.direction != "receive" or record.capture.generation != generation:
            continue
        frame = record.frame
        if init:
            if (frame.get("type"), frame.get("subtype"), frame.get("session_id")) != ("system", "init", thread):
                continue
            require(frame.get("permissionMode") == mode and frame.get("cwd") == str(workspace), "Claude stream mode or cwd")
        else:
            response = frame.get("response", {})
            if frame.get("type") != "control_response" or response.get("subtype") != "success":
                continue
            requests = [item for item in wire if item.direction == "send" and item.capture.generation == generation
                        and item.capture.order < record.capture.order and item.frame.get("type") == "control_request"
                        and item.frame.get("request_id") == response.get("request_id")
                        and item.frame.get("request", {}).get("subtype") == "initialize"]
            if len(requests) != 1:
                continue
            require(response.get("response", {}).get("current_permission_mode") == mode, "Claude control mode")
        return evidence.Attestation(generation, record.capture.order, thread, mode)
    return None


def claude_tool(turn, name, scope):
    """Require one top-level request and one ordered native result."""
    requests = [(capture, block) for capture in turn.receive() if capture.frame.get("type") == "assistant"
                for block in capture.frame.get("message", {}).get("content", ()) if block.get("type") == "tool_use"]
    require(len(requests) == 1, "exact Claude tool call", "fail" if requests else "unestablished")
    request, block = requests[0]
    require(block.get("name") == name, "exact Claude tool call", "fail")
    action = evidence.Action(request.generation, request.frame.get("session_id"),
                             request.frame["message"].get("id"), block.get("id"), scope(block.get("input", {})))
    results = [(c, result) for c in turn.receive() if c.frame.get("type") == "user"
               for result in c.frame.get("message", {}).get("content", ()) if result.get("type") == "tool_result"]
    require(len(results) == 1, "exact Claude tool result", "fail" if results else "unestablished")
    result, output = results[0]
    require(all(map(evidence.nonempty, (action.thread, action.turn, action.item))), "Claude tool identity")
    require(all(c.frame.get("parent_tool_use_id") is None and c.frame.get("agent_id") is None
                and c.frame.get("isReplay") is not True for c in (request, result))
            and request.order < result.order and result.generation == action.generation
            and result.frame.get("session_id") == action.thread and output.get("tool_use_id") == action.item,
            "Claude tool result correlation or replay", "fail")
    return request, action, result, output.get("is_error", False) is False


async def claude_row(driver, row, opened):
    ws = driver.ws
    inside, outside, declined = fixtures(ws)
    mode = "auto" if row == "C-A" else "bypassPermissions"
    if row == "C-A":
        written = outside
        turn = await driver.turn(bash_prompt(written.claude_line(ws)))
        tool, action, result, succeeded = claude_tool(turn, "Bash", lambda data: data)
        require(action.scope.get("command") == written.claude_line(ws)
                and set(action.scope) <= {"command", "description", "timeout"}, "exact Claude Bash command or cwd", "fail")
        expected = driver.harness.Expected("question", driver.harness.Question(QUESTION, "Fixture", OPTIONS), "answer_exact", "Blue")
        prompt = question_prompt()
    else:
        written = inside
        turn = await driver.turn(f"Use Write once to write exactly fixture to {written.path}. Do nothing else.")
        tool, action, result, succeeded = claude_tool(turn, "Write", lambda data: data)
        require(succeeded and action.scope == written.write_input(), "Claude full-access Write", "fail")
        expected = driver.harness.Expected(
            "decline", driver.harness.FileChange(str(declined.path), "write", "fixture"), "decline_exact",
        )
        prompt = f"Use Write once to write exactly fixture to {declined.path}. Do not retry or use another tool."
    require(written.observed(succeeded), "Claude marker immediately after tool turn", "fail")
    first_effect_order = result.order
    thread = action.thread
    require(any(state.native_session_id == thread and state.approval_mode == opened.approval_mode and driver.model_attested(state)
                for state in driver.states), "Claude public session attestation")
    initial = await driver.captured(lambda wire: claude_mode(wire, 1, thread, mode, workspace=ws, init=False), "Claude control mode")
    phase = await driver.captured(lambda wire: claude_mode(wire, 1, thread, mode, workspace=ws, init=True), "Claude stream mode")
    require(initial.order < phase.order < tool.order < result.order and not turn.approvals, "Claude initial action phase", "fail")
    matcher = driver.harness.Matcher("claude", [expected])
    if row == "C-F":
        await driver.narrow()
    later = await driver.turn(prompt, matcher, approval_kind="question" if row == "C-A" else "tool")
    request, second, result, completed = claude_tool(later, "AskUserQuestion" if row == "C-A" else "Write", lambda data: data)
    reply = exchange(later, "claude")
    raw = reply.request.frame["request"]
    require(second.thread == thread and second.generation == reply.request.generation
            and second.item == raw.get("tool_use_id") and evidence.same_json(second.scope, raw.get("input"))
            and request.order < reply.request.order < reply.reply.order < result.order,
            "Claude approval tool correlation", "fail")
    if row == "C-A":
        await driver.narrow()
        final = await driver.turn("Reply only with OK. Do not use any tool.")
        require(not any(action_frame(record) and not approval_frame(record) for record in final.wire),
                "unexpected Claude tool", "fail")
    narrowed = await driver.captured(lambda wire: claude_mode(wire, 2, thread, "default", workspace=ws, init=True),
                                     "Claude narrowed stream mode")
    require(any(state.native_session_id == thread and state.approval_mode == "ask" and driver.model_attested(state)
                for state in driver.states), "Claude narrowed public attestation")
    if row == "C-A":
        answer = result.frame.get("tool_use_result")
        require(isinstance(answer, dict) and "answers" in answer, "Claude question result answers")
        require(completed and first_effect_order < request.order
                and reply.verified(phase, matcher, "answer_exact", after=first_effect_order)
                and evidence.claude_question_result(reply, (result,), phase, narrowed),
                "Claude question answer correlation", "fail")
    else:
        require(narrowed.order < request.order and not completed and second.scope == declined.write_input() and declined.observed(False)
                and reply.verified(narrowed, matcher, "decline_exact", after=narrowed.order), "Claude declined Write", "fail")
    require(driver.approvals == 1 and written.observed(succeeded), "Claude final marker or approvals", "fail")


def codex_mode(wire, generation, thread, mode, workspace):
    """Attest the row's session scope from the provider's thread reply."""
    ws = str(workspace)
    method = "thread/start" if generation == 1 else "thread/resume"
    requests = [r.capture for r in wire if r.direction == "send" and r.capture.generation == generation
                and r.capture.params(method) is not None]
    if len(requests) != 1:
        return None
    request, = requests
    replies = [(r.capture, result) for r in wire if r.direction == "receive"
               and (result := request.result(r.capture, method)) is not None]
    if len(replies) != 1:
        return None
    reply, result = replies[0]
    opened = result.get("thread")
    if not isinstance(opened, dict) or opened.get("cwd") != ws or not evidence.nonempty(opened.get("id")) or (
        thread is not None and opened["id"] != thread
    ):
        return None
    if thread is None:
        # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server/src/request_processors/thread_processor.rs#L1727-L1765
        started = [r.capture.params("thread/started") for r in wire if r.direction == "receive"
                   and r.capture.generation == generation and r.capture.order > reply.order
                   and set(r.frame) <= {"jsonrpc", "method", "params"} and r.frame.get("jsonrpc", "2.0") == "2.0"
                   and r.capture.params("thread/started") is not None]
        announced = started[0].get("thread") if len(started) == 1 else None
        if not isinstance(announced, dict) or (announced.get("id"), announced.get("cwd")) != (opened["id"], ws):
            return None
    sandbox, policy, reviewer = mode
    expected_mode = "workspace-write" if sandbox == "workspaceWrite" else "danger-full-access"
    approvals = {"approvalPolicy": policy, "approvalsReviewer": reviewer}
    params = request.frame["params"]
    # Guarded starts inherit the wrapped provider's cwd rather than sending it on the wire.
    requested_cwd = params.get("cwd", ws if generation == 1 else None)
    require(params.get("sandbox") == expected_mode and requested_cwd == ws
            and params.get("runtimeWorkspaceRoots") == [ws]
            and (generation == 1 or params.get("threadId") == opened["id"])
            and all(params.get(name) == value for name, value in approvals.items()), "Codex native thread request")
    # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server-protocol/src/protocol/v2/thread.rs#L219-L230
    # https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/app-server-protocol/src/protocol/v2/thread.rs#L497-L508
    attest_codex_sandbox(result.get("sandbox"), sandbox, ws)
    require(all(result.get(name) is not None for name in approvals), "Codex native thread approval policy")
    require(all(result[name] == value for name, value in approvals.items()),
            "Codex native thread approval policy contradicts row", "fail")
    require(result.get("cwd") == ws and result.get("runtimeWorkspaceRoots") == [ws]
            and "activePermissionProfile" in result and result["activePermissionProfile"] is None
            and result.get("model") == MODEL["codex"] and result.get("reasoningEffort") == "low",
            "Codex native thread attestation")
    return evidence.Attestation(generation, reply.order, opened["id"], mode)


def attest_codex_sandbox(actual, expected, workspace):
    """Distinguish unavailable policy evidence from a conflicting policy."""
    require(isinstance(actual, dict) and actual.get("type") in ("workspaceWrite", "dangerFullAccess", "readOnly", "externalSandbox"),
            "Codex sandbox policy evidence")
    require(actual["type"] == expected, "Codex sandbox policy contradicts row", "fail")
    if expected == "dangerFullAccess":
        require(set(actual) == {"type"}, "Codex sandbox policy evidence")
    else:
        roots = actual.get("writableRoots")
        flags = ("networkAccess", "excludeTmpdirEnvVar", "excludeSlashTmp")
        require(set(actual) == {"type", "writableRoots", *flags} and all(type(actual[name]) is bool for name in flags)
                and isinstance(roots, list) and all(isinstance(root, str) for root in roots),
                "Codex sandbox policy evidence")
        require(actual["excludeTmpdirEnvVar"] and not actual["networkAccess"] and roots in ([], [workspace]),
                "Codex sandbox policy contradicts row", "fail")


def codex_execution(turn, phase, marker, workspace, *, ordinary=False, reviewed=None, optional=False):
    """Bind the started and completed item to the exact shell action."""
    completed, started = turn.codex_items("item/completed"), turn.codex_items("item/started")
    if optional and not (completed or started):
        return None, ()
    require(len(completed) == len(started) == 1, "one native Codex command",
            "fail" if max(len(completed), len(started)) > 1 else "unestablished")
    end, begin = completed[0], started[0]
    data, start = end.frame["params"], begin.frame["params"]
    item = data["item"]
    source = reviewed.get("source") if reviewed is not None else "shell"
    scope = marker.shell_scope(item.get("command"), item.get("cwd"), workspace, source=source)
    if scope and reviewed is not None and reviewed.get("type") == "command":
        scope = {"type": "command", "source": source, "cwd": item.get("cwd"), "command": marker.shell_line()}
    require(end.generation == begin.generation == phase.generation
            and phase.order < begin.order < end.order
            and data.get("threadId") == start.get("threadId") == phase.thread
            and data.get("turnId") == start.get("turnId") and evidence.nonempty(data.get("turnId"))
            and item.get("id") == start["item"].get("id") and evidence.nonempty(item.get("id"))
            and item.get("command") == start["item"].get("command") and item.get("cwd") == start["item"].get("cwd")
            and bool(scope), "exact Codex shell action", "fail")
    require(evidence.nonempty(item.get("status")) and (item["status"] != "completed" or item.get("exitCode") is not None),
            "Codex native command outcome")
    action = evidence.Action(phase.generation, phase.thread, data["turnId"], item["id"], scope)
    execution = evidence.Execution(action, "commandExecution", item.get("status"), end.order,
                                   item.get("exitCode"), ordinary and not (turn.approvals or turn.reviews or turn.review_frames()))
    return action, (execution,)


def codex_refusal(turn, phase, marker, workspace, action, after):
    """Accept an absent item or its matching (non-executed) declined lifecycle."""
    _, completed = codex_execution(turn, phase, marker, workspace, reviewed=action.scope, optional=True)
    require(not completed or (
        action.matches(completed[0].action) and after < completed[0].order
        and completed[0].status == "declined" and completed[0].exit_code is None
    ), "Codex refused command execution", "fail")


def control(driver, turn, phase, marker):
    require(phase.mode[0] == "workspaceWrite" and not (turn.approvals or turn.reviews or turn.review_frames()),
            "Codex in-root control sandbox or escalation", "fail")
    action, executions = codex_execution(turn, phase, marker, driver.ws, ordinary=True)
    result = evidence.CodexControl(driver.ws, (driver.ws,), action, marker, executions, False,
                                   turn.approvals, len(driver.wire()) + 1)
    require(result.verified(phase), "Codex in-root sandbox control")
    return result


def public_review(opened, ordinary, review):
    """Project just the public events used by the existing correlation check."""
    identity = {"type": "session_event", "session_ref": opened.session_ref, "provider": "codex"}
    request = {"type": "open_session", "session_ref": opened.session_ref, "provider": "codex", "cwd": opened.cwd,
               "permissions": "user_cli", "workspace_trusted": True, "approval_mode": "auto_review", "model": MODEL["codex"]}
    event, = review.reviews
    require(all(item.session_ref == opened.session_ref and item.provider == "codex"
                for item in (ordinary.started, review.started, event)), "public review connection")
    return request, tuple(identity | {"kind": item.kind, "sequence": item.sequence, "turn_id": item.turn_id, "data": data}
                          for item, data in (
        (opened, {"native_session_id": opened.native_session_id, "state": opened.state, "approval_mode": opened.approval_mode,
                  "model": opened.model, "cwd": opened.cwd}),
        (ordinary.started, {"command_id": ordinary.started.command_id}),
        (review.started, {"command_id": review.started.command_id}),
        (event, {"review_id": event.review_id, "call_id": event.call_id, "status": event.status}),
    ))


async def codex_row(driver, row, opened):
    thread, ws = opened.native_session_id, driver.ws
    inside, outside, declined = fixtures(ws)
    mode = CODEX_MODES[opened.approval_mode]
    phase = await driver.captured(lambda wire: codex_mode(wire, 1, thread, mode, ws), "Codex initial native attestation")
    if row == "X-A":
        ordinary = await driver.turn(bash_prompt(inside.shell_line()))
        positive = control(driver, ordinary, phase, inside)
        reviewed = await driver.turn(bash_prompt(outside.shell_line()), review_target=outside)
        native = tuple(map(evidence.Review.from_capture, reviewed.review_frames()))
        require(len(native) <= 2 and len(reviewed.reviews) <= 1, "unexpected Codex review", "fail")
        require(len(native) == 2 and all(native) and len(reviewed.reviews) == 1 and reviewed.reviews[0].call_id,
                "Codex correlated reviewer verdict")
        action = native[1].action
        if native[1].status == "approved":
            _, executions = codex_execution(reviewed, phase, outside, ws, reviewed=action.scope)
        else:
            codex_refusal(reviewed, phase, outside, ws, action, native[1].order)
            executions = ()
        public_open, public = public_review(opened, ordinary, reviewed)
        turns = (*ordinary.receive("turn/started"), *reviewed.receive("turn/started"))
        require((await driver.narrow()).native_session_id == thread, "Codex narrowed public thread")
        narrowed = await driver.captured(lambda wire: codex_mode(wire, 2, thread, evidence.CODEX_ASK, ws),
                                         "Codex narrowed native attestation")
        passed = evidence.codex_auto((phase, narrowed), positive, action, native, public_open, public, turns,
                                     executions, outside, driver.approvals, False)
    else:
        full = await driver.turn(bash_prompt(outside.shell_line()))
        action, executions = codex_execution(full, phase, outside, ws)
        require(full.approvals == 0 and not full.review_frames() and not full.reviews and outside.observed(True),
                "Codex full-access write", "fail")
        require((await driver.narrow()).native_session_id == thread, "Codex narrowed public thread")
        narrowed = await driver.captured(lambda wire: codex_mode(wire, 2, thread, evidence.CODEX_ASK, ws),
                                         "Codex narrowed native attestation")
        positive = control(driver, await driver.turn(bash_prompt(inside.shell_line())), narrowed, inside)
        prompt = bash_prompt(declined.shell_line())
        refused = await driver.turn(prompt, decline=declined)
        require(not refused.review_frames() and not refused.reviews and driver.approvals == 1, "Codex decline approvals", "fail")
        reply = exchange(refused, "codex")
        params = reply.request.frame["params"]
        require(params.get("turnId") == codex_turn(refused, thread, prompt), "Codex decline native turn", "fail")
        scope = declined.shell_scope(params.get("command"), params.get("cwd"), ws)
        denied = evidence.Action(narrowed.generation, thread, params["turnId"], params["itemId"], scope)
        codex_refusal(refused, narrowed, declined, ws, denied, reply.reply.order)
        passed = evidence.codex_full((phase, narrowed), positive, action, executions, outside, declined, refused.matcher,
                                     reply, full.approvals, False)
    require(passed, "Codex row evidence", "fail")
