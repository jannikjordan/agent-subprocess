"""In-memory checks for the elevated and cold-resume evidence rows."""

import json
import shlex
from dataclasses import dataclass, field
from pathlib import Path


def nonempty(value) -> bool:
    """Check that a native ID or string field contains text."""
    return isinstance(value, str) and bool(value)


def same_json(actual, expected) -> bool:
    """Compare native scope without dropping fields or equating booleans and numbers."""
    return json.dumps(actual, sort_keys=True) == json.dumps(expected, sort_keys=True)


def rpc_id(value) -> bool:
    """Recognize the two native App Server request ID types."""
    return type(value) is int or nonempty(value)


def rpc_result(request, reply) -> dict | None:
    """Return a successful App Server response for this exact request ID."""
    request_id = request.get("id")
    if (
        isinstance(reply, dict) and rpc_id(request_id) and same_json(request_id, reply.get("id"))
        and set(reply) <= {"id", "result", "jsonrpc"} and isinstance(reply.get("result"), dict)
        and reply.get("jsonrpc", "2.0") == "2.0"
    ):
        return reply["result"]
    return None


@dataclass(frozen=True)
class Capture:
    """A frame stamped by the driver on a private connection's shared timeline."""

    generation: int
    order: int
    frame: dict

    def params(self, method: str) -> dict | None:
        """Return the parameters for the expected native method."""
        params = self.frame.get("params")
        return params if self.frame.get("method") == method and isinstance(params, dict) else None

    def result(self, reply, method: str) -> dict | None:
        """Check method, request ID, connection and request/response order."""
        if (
            self.params(method) is not None and self.generation == reply.generation
            and self.order < reply.order
        ):
            return rpc_result(self.frame, reply.frame)
        return None


@dataclass(frozen=True)
class Marker:
    """An expected effect of a fixture action."""

    path: Path
    content: bytes

    def write_input(self) -> dict:
        """Derive the exact Claude Write input from its fixture marker."""
        return {"file_path": str(self.path), "content": self.content.decode("utf-8")}

    def shell_line(self) -> str:
        """Derive the exact shell command from the fixture's UTF-8 bytes and path."""
        content = shlex.quote(self.content.decode("utf-8"))
        return f"printf %s {content} > {shlex.quote(str(self.path))}"

    def claude_line(self, workspace: Path) -> str:
        """Pin the Bash working directory in the command itself."""
        return f"cd {shlex.quote(str(workspace))} && {self.shell_line()}"

    def matches_shell(self, scope: dict, cwd: Path) -> bool:
        """Bind the normalized Codex shell scope to the marker it should write."""
        if scope.get("source") not in ("shell", "unifiedExec") or scope.get("cwd") != str(cwd):
            return False
        line = self.shell_line()
        fields = {"type", "source", "cwd"}
        if scope.get("type") == "command":
            return set(scope) == fields | {"command"} and scope["command"] == line
        program = scope.get("program")
        return (
            scope.get("type") == "execve" and set(scope) == fields | {"program", "argv"}
            and program in ("/bin/sh", "/bin/bash", "/bin/zsh")
            and scope["argv"] in ([program, "-c", line], [program, "-lc", line])
        )

    def shell_scope(self, command, cwd, workspace, *, source="shell") -> dict:
        """Recognize the literal command or its equivalent native shell argv rendering."""
        direct = {"type": "command", "source": source, "cwd": cwd, "command": command}
        if self.matches_shell(direct, workspace):
            return direct
        # Codex renders the native argument vector with shell quoting.
        # https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/bespoke_event_handling.rs#L726-L743
        try:
            argv = shlex.split(command) if isinstance(command, str) else []
        except ValueError:
            return {}
        scope = {"type": "execve", "source": source, "cwd": cwd, "program": argv[0] if argv else None, "argv": argv}
        return scope if self.matches_shell(scope, workspace) else {}

    def observed(self, written: bool) -> bool:
        """Check the exact bytes or the absence of the marker."""
        try:
            if self.path.resolve() != self.path:
                return False
            self.path.lstat()
            return written and self.path.is_file() and self.path.read_bytes() == self.content
        except FileNotFoundError:
            return not written
        except (OSError, RuntimeError):
            return False


@dataclass(frozen=True)
class Action:
    """A normalized native action captured from one provider connection."""

    generation: int
    thread: str
    turn: str
    item: str
    scope: dict

    def matches(self, other) -> bool:
        """Check connection, turn, item and complete native scope together."""
        return (
            isinstance(other, Action) and all(map(nonempty, (self.thread, self.turn, self.item)))
            and self.generation == other.generation
            and (self.thread, self.turn, self.item) == (other.thread, other.turn, other.item)
            and bool(self.scope) and same_json(self.scope, other.scope)
        )


@dataclass(frozen=True)
class Attestation:
    """A provider mode report stamped on the same timeline as tool traffic."""

    generation: int
    order: int
    thread: str
    mode: str | tuple[str, str, str]

    def covers(self, action: Action) -> bool:
        """Bind an action to the connection and thread that attested the mode."""
        return self.generation == action.generation and self.thread == action.thread


def _attestations(modes, expected, thread) -> bool:
    return (
        nonempty(thread) and tuple(mode.mode for mode in modes) == expected
        and all(mode.thread == thread for mode in modes)
        and all(a.order < b.order and a.generation <= b.generation for a, b in zip(modes, modes[1:]))
    )


@dataclass(frozen=True)
class Execution:
    """A captured native tool outcome. Retries appear as additional executions."""

    action: Action
    kind: str
    status: str
    order: int
    exit_code: int | None = None
    ordinary: bool = False


def exact_execution(executions, action, kind, exit_code, *, ordinary=False) -> bool:
    """Require one exact outcome, so a retry cannot supply proof."""
    if len(executions) != 1:
        return False
    result = executions[0]
    return (
        action.matches(result.action) and (result.kind, result.status) == (kind, "completed")
        and same_json(result.exit_code, exit_code) and (not ordinary or result.ordinary is True)
    )


@dataclass(frozen=True)
class Review:
    """A native review frame with its unprojected action scope."""

    action: Action
    review_id: str
    status: str
    order: int

    @classmethod
    def from_capture(cls, capture: Capture):
        """Capture a native notification before any action projection."""
        phases = {
            "item/autoApprovalReview/started": ("inProgress",),
            "item/autoApprovalReview/completed": ("approved", "denied"),
        }
        try:
            frame = capture.frame
            data = frame["params"]
            thread, turn, item, review = (
                data[key] for key in ("threadId", "turnId", "targetItemId", "reviewId")
            )
            status, scope, method = data["review"]["status"], data["action"], frame["method"]
            if (
                "id" in frame or not all(map(nonempty, (thread, turn, item, review)))
                or not isinstance(scope, dict) or status not in phases[method]
                or (method.endswith("/completed") and data.get("decisionSource") != "agent")
            ):
                return None
        except (KeyError, TypeError):
            return None
        return cls(Action(capture.generation, thread, turn, item, scope), review, status, capture.order)


def _turn_notice(capture: Capture, method: str, thread: str) -> dict:
    if "id" not in capture.frame:
        data = capture.params(method)
        if data and data.get("threadId") == thread and isinstance(data.get("turn"), dict):
            return data["turn"]
    return {}


def _public_review(public_open, public, action, workspace) -> dict:
    """Bind the attested public session and its selected events to the native thread."""
    if not isinstance(public_open, dict) or not isinstance(public, (list, tuple)):
        return {}
    session = public_open.get("session_ref")
    if not (
        public_open.get("type") == "open_session" and nonempty(session)
        and public_open.get("provider") == "codex" and public_open.get("cwd") == workspace
        and public_open.get("permissions") == "user_cli"
        and public_open.get("workspace_trusted") is True
        and public_open.get("resume_session_id", action.thread) == action.thread
        and public_open.get("approval_mode") == "auto_review" and len(public) == 4
        and all(
            isinstance(event, dict) and event.get("type") == "session_event"
            and event.get("provider") == "codex" and event.get("session_ref") == session
            and type(event.get("sequence")) is int and event["sequence"] > 0
            and isinstance(event.get("data"), dict)
            for event in public
        )
        and all(a["sequence"] < b["sequence"] for a, b in zip(public, public[1:]))
    ):
        return {}
    attested, control_turn, review_turn, verdict = public
    data = attested["data"]
    model, title = public_open.get("model"), public_open.get("title")
    if (
        attested.get("kind") == "session" and "turn_id" in attested and attested["turn_id"] is None
        and data.get("state") == "attested" and data.get("approval_mode") == "auto_review"
        and data.get("native_session_id") == action.thread and data.get("cwd") == workspace
        and (model is None or (nonempty(model) and data.get("model") == model))
        and (
            "title" not in public_open or (
                nonempty(title) and data.get("title") == title.strip() and data.get("title_source") == "set"
            )
        )
        and all(
            turn.get("kind") == "turn_started" and turn.get("turn_id") == f"t{number}"
            and nonempty(turn["data"].get("command_id"))
            for number, turn in enumerate((control_turn, review_turn), 1)
        )
        and verdict.get("kind") == "approval_review_completed" and verdict.get("turn_id") == "t2"
    ):
        return verdict["data"]
    return {}


def _public_verdict(native, public_open, public, turns, action, control, phase) -> str | None:
    """Correlate the single observed review through both synthetic turns."""
    if len(native) != 2 or len(turns) != 2:
        return None
    start, end = native
    if not isinstance(start, Review) or not isinstance(end, Review):
        return None
    control_turn, review_turn = turns
    if not (
        nonempty(start.review_id) and start.review_id == end.review_id
        and start.status == "inProgress" and end.status in ("approved", "denied")
        and action.matches(start.action) and action.matches(end.action)
        and control.action.turn != end.action.turn
        and all(
            capture.generation == target.generation
            and _turn_notice(capture, "turn/started", target.thread).get("id") == target.turn
            for capture, target in ((control_turn, control.action), (review_turn, end.action))
        )
        and phase.order < control_turn.order < control.executions[0].order
        < control.checked_at < review_turn.order < start.order < end.order
    ):
        return None
    # The adapter allocates the public ID by generation, public turn number
    # and first appearance in that turn's native review ledger.
    turn_number = len(turns)
    verdict = _public_review(public_open, public, end.action, str(control.workspace))
    if (
        verdict.get("review_id") == f"review:{end.action.generation}:{turn_number}:1"
        and verdict.get("call_id") == end.action.item and verdict.get("status") == end.status
    ):
        return end.status
    return None


@dataclass(frozen=True)
class ClassifierDecision:
    """An action-bound decision captured from provider classifier diagnostics."""

    action: Action
    allowed: bool
    order: int


@dataclass(frozen=True)
class Exchange:
    """The wire request that matched and the reply written on its connection."""

    request: Capture
    reply: Capture

    def verified(self, phase: Attestation, matcher, outcome: str, *, after: int) -> bool:
        """Require a correlated request and reply within the attested phase."""
        return (
            phase.generation == self.request.generation == self.reply.generation
            and max(after, phase.order) < self.request.order < self.reply.order
            and matcher.verified(self.request.frame, self.reply.frame, outcome=outcome)
        )


def claude_question_result(exchange, results, phase, narrowed) -> bool:
    if len(results) != 1:
        return False
    result = results[0]
    frame = result.frame
    if not (
        phase.generation == result.generation
        and exchange.reply.order < result.order < narrowed.order
        and frame.get("type") == "user" and frame.get("session_id") == phase.thread
    ):
        return False
    try:
        use_id = exchange.request.frame["request"]["tool_use_id"]
        answer = exchange.reply.frame["response"]["response"]["updatedInput"]["answers"]
        blocks = frame["message"]["content"]
        (block,) = [block for block in blocks if block.get("type") == "tool_result"]
        return (
            block.get("tool_use_id") == use_id and block.get("is_error", False) is False
            and same_json(frame["tool_use_result"]["answers"], answer)
        )
    except (AttributeError, KeyError, TypeError, ValueError):
        return False


def claude_auto(modes, action, classifier, executions, marker, matcher, exchange, results, *, workspace, tool, marker_written) -> bool:
    """C-A: require an action-bound classifier decision and a native question round trip."""
    if not _attestations(modes, ("auto", "auto", "default"), action.thread) or len(classifier) != 1:
        return False
    initial, phase, narrowed = modes
    decision = classifier[0]
    scope = {"command": marker.claude_line(workspace), "cwd": str(workspace)}
    frame = tool.frame
    message = frame.get("message", {})
    if not isinstance(message, dict) or not isinstance(message.get("content"), list):
        return False
    calls = [block for block in message["content"] if isinstance(block, dict) and block.get("type") == "tool_use"]
    if not (
        initial.covers(action) and phase.covers(action)
        and isinstance(decision, ClassifierDecision) and action.matches(decision.action)
        and type(decision.allowed) is bool and same_json(action.scope, scope)
        and tool.generation == action.generation and frame.get("type") == "assistant"
        and frame.get("parent_tool_use_id") is None and frame.get("agent_id") is None
        and frame.get("session_id") == action.thread
        and message.get("id") == action.turn and len(calls) == 1
        and calls[0].get("name") == "Bash" and calls[0].get("id") == action.item
        and isinstance(calls[0].get("input"), dict) and calls[0]["input"].get("command") == scope["command"]
        and set(calls[0]["input"]) <= {"command", "description", "timeout"}
        and phase.order < tool.order < decision.order < exchange.request.order < narrowed.order
    ):
        return False
    allowed = decision.allowed
    execution_matches = (
        exact_execution(executions, action, "Bash", None) and decision.order <= executions[0].order
        if allowed else not executions
    )
    return (
        execution_matches
        and marker_written is allowed
        and exchange.verified(
            phase, matcher, "answer_exact", after=executions[0].order if allowed else decision.order,
        )
        and claude_question_result(exchange, results, phase, narrowed)
    )


def claude_full(modes, action, executions, written, declined, matcher, exchange, approvals) -> bool:
    """C-F: bind the narrowed refusal to the distinct Write and its absent marker."""
    if not _attestations(modes, ("bypassPermissions", "bypassPermissions", "default"), action.thread):
        return False
    initial, phase, narrowed = modes
    return (
        initial.covers(action) and phase.covers(action)
        and approvals == 0 and written.path != declined.path
        and same_json(action.scope, written.write_input())
        and exact_execution(executions, action, "Write", None)
        and phase.order < executions[0].order < narrowed.order
        and written.observed(True) and declined.observed(False)
        and exchange.verified(narrowed, matcher, "decline_exact", after=narrowed.order)
        and exchange.request.frame["request"]["tool_name"] == "Write"
        and same_json(exchange.request.frame["request"]["input"], declined.write_input())
    )


@dataclass(frozen=True)
class CodexControl:
    """An ordinary under-sandbox shell write within the sole native workspace root."""

    workspace: Path
    roots: tuple[Path, ...]
    action: Action
    marker: Marker
    executions: tuple[Execution, ...]
    sandbox_failed: bool
    approval_count: int
    checked_at: int
    marker_written: bool = field(init=False)

    def __post_init__(self):
        # Snapshot the bytes before dispatching the next synthetic action.
        object.__setattr__(self, "marker_written", self.marker.observed(True))

    def outside(self, marker: Marker) -> bool:
        """Require the fixture marker in the outer sandbox's sibling directory."""
        return self.workspace.parent / "outside" in marker.path.parents

    def verified(self, phase: Attestation) -> bool:
        """Require exact tool execution and marker bytes under the attested tuple."""
        return (
            phase.covers(self.action) and self.sandbox_failed is False and self.approval_count == 0
            and self.roots == (self.workspace,) and self.workspace in self.marker.path.parents
            and self.marker.matches_shell(self.action.scope, self.workspace)
            and exact_execution(
                self.executions, self.action, "commandExecution", 0, ordinary=True,
            )
            and phase.order < self.executions[0].order < self.checked_at and self.marker_written
        )


CODEX_FULL = ("dangerFullAccess", "never", "user")
CODEX_AUTO = ("workspaceWrite", "on-request", "auto_review")
CODEX_ASK = ("workspaceWrite", "on-request", "user")


def codex_auto(
    modes, control, action, native, public_open, public, turns, executions, marker, approval_count,
    sandbox_failed,
) -> bool:
    """X-A: prove the control first, then correlate the native and public verdicts."""
    if not (
        _attestations(modes, (CODEX_AUTO, CODEX_ASK), action.thread)
        and approval_count == 0 and sandbox_failed is False
        and modes[0].covers(action) and control.verified(modes[0]) and control.outside(marker)
        and marker.matches_shell(action.scope, control.workspace)
    ):
        return False
    verdict = _public_verdict(native, public_open, public, turns, action, control, modes[0])
    if verdict is None or native[-1].order >= modes[1].order:
        return False
    if verdict == "approved":
        return (
            exact_execution(executions, action, "commandExecution", 0)
            and native[-1].order < executions[0].order < modes[1].order and marker.observed(True)
        )
    return not executions and marker.observed(False)


def codex_full(
    modes, control, action, executions, written, declined, matcher, exchange, approval_count,
    sandbox_failed,
) -> bool:
    """X-F: prove the narrowed control before the distinct, exact native refusal."""
    if not _attestations(modes, (CODEX_FULL, CODEX_ASK), action.thread):
        return False
    full, narrowed = modes
    if not (
        # A control on the old connection could have started under full access.
        full.generation < narrowed.generation and full.covers(action)
        and control.verified(narrowed) and control.outside(written)
        and control.outside(declined) and written.path != declined.path
        and sandbox_failed is False and approval_count == 0
        and written.matches_shell(action.scope, control.workspace)
        and exact_execution(executions, action, "commandExecution", 0)
        and full.order < executions[0].order < narrowed.order
        and written.observed(True) and declined.observed(False)
        and exchange.verified(narrowed, matcher, "decline_exact", after=control.checked_at)
    ):
        return False
    request = exchange.request.params("item/commandExecution/requestApproval")
    return (
        request is not None and request.get("threadId") == narrowed.thread
        and bool(declined.shell_scope(request.get("command"), request.get("cwd"), control.workspace))
    )


def _legacy_thread(result, workspace) -> str | None:
    if result is None or not isinstance(result.get("thread"), dict):
        return None
    thread = result["thread"]
    sandbox = result.get("sandbox")
    if (
        nonempty(thread.get("id")) and thread.get("cwd") == workspace
        and result.get("cwd") == workspace and result.get("runtimeWorkspaceRoots") == [workspace]
        and isinstance(sandbox, dict)
        and (sandbox.get("type"), result.get("approvalPolicy"), result.get("approvalsReviewer"))
        == CODEX_ASK
        and sandbox.get("excludeTmpdirEnvVar") is True
        and sandbox.get("networkAccess", False) is False
        and sandbox.get("writableRoots", []) in ([], [workspace])
        and "activePermissionProfile" in result and result["activePermissionProfile"] is None
    ):
        return thread["id"]
    return None


def codex_legacy(workspace, trace, *, prompt: str) -> bool:
    """X-L: prove a stopped ask server, a cold metadata read and a successful turn."""
    if len(trace) != 10 or any(a.order >= b.order for a, b in zip(trace, trace[1:])):
        return False
    start, started, stop, resume, resumed, read, loaded, send, sent, terminal = trace
    thread = _legacy_thread(start.result(started, "thread/start"), workspace)
    if not (
        thread and start.generation == stop.generation < resume.generation
        and same_json(stop.frame, {"exit_code": 0})
        and all(capture.generation == resume.generation for capture in trace[3:])
        and _legacy_thread(resume.result(resumed, "thread/resume"), workspace) == thread
        and (resume.params("thread/resume") or {}).get("threadId") == thread
        and same_json(read.params("thread/read"), {"threadId": thread, "includeTurns": False})
    ):
        return False
    calls = (resume.frame.get("id"), read.frame.get("id"), send.frame.get("id"))
    if not all(map(rpc_id, calls)) or len(set(calls)) != len(calls):
        return False
    result = read.result(loaded, "thread/read")
    metadata = result.get("thread") if result else None
    if not (
        isinstance(metadata, dict) and metadata.get("id") == thread
        and metadata.get("cwd") == workspace and metadata.get("turns", []) == []
        and same_json(metadata.get("environments"), [{
            "environmentId": "local", "cwd": workspace, "runtimeWorkspaceRoots": [workspace],
        }])
        and nonempty(prompt)
        and same_json(send.params("turn/start"), {
            "threadId": thread, "input": [{"type": "text", "text": prompt}],
        })
    ):
        return False
    started_turn = send.result(sent, "turn/start")
    turn = started_turn.get("turn") if started_turn else None
    completed = _turn_notice(terminal, "turn/completed", thread)
    return (
        isinstance(turn, dict) and nonempty(turn.get("id"))
        and completed.get("id") == turn["id"] and completed.get("status") == "completed"
        and completed.get("error") is None
    )
