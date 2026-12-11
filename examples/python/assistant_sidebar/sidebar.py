"""Open a console chat and show the actions that need your approval."""

import argparse
import asyncio
import json
import os
import sys
from pathlib import Path
from queue import Queue
from tempfile import TemporaryDirectory
from threading import Thread

from agent_subprocess import (
    AnswerDelta,
    AnswerSnapshot,
    ApprovalRequest,
    ApprovalResolved,
    AssistantSession,
    Client,
    CommandResult,
    PlanUpdate,
    SessionError,
    SessionEvent,
    SessionFinished,
    SessionRequest,
    SessionState,
    TitleChanged,
    ToolCall,
    TurnFinished,
)

FAKE_PROVIDER = Path(__file__).with_name("fake_app_server.py").resolve()


class ArgumentParser(argparse.ArgumentParser):
    """Put the example summary above its usage."""

    def format_help(self) -> str:
        return f"{__doc__}\n\nUsage:{super().format_help().removeprefix('usage:')}"


def parse_args() -> argparse.Namespace:
    """Require an explicit workspace and trust acknowledgement for live chat."""
    parser = ArgumentParser(prog="python sidebar.py")
    chat = parser.add_subparsers(dest="action", required=True).add_parser("chat")
    chat.add_argument("--resume", metavar="ID", help="Resume a native session UUID")
    chat.add_argument("--title", help="Set the native title when opening")
    chat.add_argument("--live", action="store_true", help="Use the installed Codex CLI")
    chat.add_argument("--cwd", type=Path, help="Workspace for a live chat")
    chat.add_argument(
        "--workspace-trusted", action="store_true", help="Acknowledge workspace trust"
    )
    args = parser.parse_args()
    if args.live and (args.cwd is None or not args.workspace_trusted):
        parser.error("--live requires --cwd and --workspace-trusted")
    if not args.live and (args.cwd is not None or args.workspace_trusted):
        parser.error("--cwd and --workspace-trusted apply to --live")
    return args


def show(text: str, *, end: str = "\n") -> None:
    """Send output to the terminal immediately and escape control characters."""
    safe = "".join(
        char if char.isprintable() or char in "\n\t" else ascii(char)[1:-1]
        for char in text
    )
    print(safe, end=end, flush=True)


class Stdin:
    """One blocking reader, with at most one outstanding line."""

    def __init__(self) -> None:
        self.loop = asyncio.get_running_loop()
        self.requests: Queue[asyncio.Future[str | None] | None] = Queue()
        # Joining a reader blocked in stdin would hang Ctrl-C and provider exit.
        Thread(target=self._read, daemon=True).start()

    def prompt(self, text: str) -> asyncio.Future[str | None]:
        """Print a prompt and request its line without blocking the event loop."""
        line = self.loop.create_future()
        show(text, end="")
        self.requests.put(line)
        return line

    def close(self) -> None:
        """Stop the reader when its current read returns."""
        self.requests.put(None)

    def _read(self) -> None:
        while (line := self.requests.get()) is not None:
            try:
                value = sys.stdin.readline()
            except (OSError, ValueError):
                value = ""
            try:
                self.loop.call_soon_threadsafe(
                    line.set_result, value.rstrip("\r\n") if value else None
                )
            except RuntimeError:
                return  # The session ended while readline was blocked.


def accepted(receipt: CommandResult) -> bool:
    """Print a stable error code when the core rejects a command."""
    if receipt.outcome == "accepted":
        return True
    code = receipt.error.code if receipt.error else "rejected"
    show(f"[Command rejected] {code}")
    return False


def show_approval(request: ApprovalRequest) -> None:
    """Render the authoritative preview as structured data."""
    show(f"[Approval] {request.approval_kind}")
    show(json.dumps(request.action, indent=2))


def ask_approval(
    stdin: Stdin, request: ApprovalRequest, refusal: str
) -> asyncio.Future[str | None]:
    """Ask for a decision on the displayed action and its scope."""
    show_approval(request)
    root = request.action.get("grant_root")
    scope = (
        f"writes under {json.dumps(root)} for this provider process"
        if root
        else "this action only"
    )
    show(f"[Approval scope] {scope}")
    return stdin.prompt(f"Type accept to approve, or press Enter to {refusal}. ")


class Display:
    """Render updates and reconcile the streamed answer with each snapshot."""

    def __init__(self) -> None:
        self.streamed = ""

    def event(self, event: SessionEvent) -> None:
        """Print updates that are useful in the console."""
        if isinstance(event, SessionState):
            show(f"[Session ID] {event.native_session_id}")
            if event.title is not None:
                show(f"[Title] {json.dumps(event.title)}")
        elif isinstance(event, AnswerDelta):
            self.streamed += event.text
            show(event.text, end="")
        elif isinstance(event, AnswerSnapshot):
            if event.text.startswith(self.streamed):
                show(event.text[len(self.streamed) :])
            else:
                show(f"\n[Answer snapshot] {event.text}")
            if event.truncated:
                show("[Answer snapshot truncated]")
            self.streamed = ""
        elif isinstance(event, ToolCall):
            show(f"\n[Tool] {event.status} {event.tool} ({event.category})")
            if event.paths:
                show(json.dumps(event.paths))
            for detail in (event.command, event.output, event.diff):
                if detail:
                    show(detail)
            if event.truncated:
                show("[Tool output truncated]")
        elif isinstance(event, PlanUpdate):
            show(f"\n[Plan] {json.dumps(event.entries, indent=2)}")
        elif isinstance(event, ApprovalResolved):
            show(f"\n[Approval resolved] {event.decision or event.reason}")
        elif isinstance(event, TitleChanged):
            show(f"[Title] {json.dumps(event.title)}")
        elif isinstance(event, TurnFinished):
            self.streamed = ""
            show(f"[Turn] {event.outcome}")


async def chat(client: Client, request: SessionRequest) -> int:
    """Read session events and stdin independently until the session settles."""
    async with await client.open_session(request) as session:
        return await converse(session)


async def converse(session: AssistantSession) -> int:
    """Route input only to the prompt that requested it."""
    events = session.events()
    incoming = asyncio.create_task(anext(events, None))
    stdin = Stdin()
    display = Display()
    approvals: dict[str, tuple[ApprovalRequest, str]] = {}
    line = None
    prompt_id = None
    ready = closing = False
    try:
        while True:
            if line is None and not closing:
                prompt_id = next(iter(approvals), None)
                if prompt_id is not None:
                    line = ask_approval(stdin, *approvals[prompt_id])
                elif ready:
                    line = stdin.prompt("You> ")

            waiting = (incoming,) if line is None else (incoming, line)
            done, _ = await asyncio.wait(waiting, return_when=asyncio.FIRST_COMPLETED)
            # Apply resolutions first when a line and an event arrive together.
            if incoming in done:
                event = incoming.result()
                if event is None:
                    return 1
                if isinstance(event, SessionFinished):
                    result = event.result
                    code = f" ({result.error.code})" if result.error else ""
                    show(f"\n[Session] {result.status}{code}")
                    return 0 if result.status == "closed" else 1
                incoming = asyncio.create_task(anext(events, None))
                display.event(event)
                if isinstance(event, (SessionState, TurnFinished)):
                    ready = True
                elif isinstance(event, ApprovalRequest) and not closing:
                    refusal = next(
                        (
                            choice
                            for choice in ("decline", "deny", "cancel")
                            if choice in event.decisions
                        ),
                        None,
                    )
                    if refusal is None:
                        show_approval(event)
                        show(
                            "[Approval] No refusal choice offered. Closing the session."
                        )
                        closing = True
                        accepted(await session.close())
                    elif event.preview_complete and "accept" in event.decisions:
                        approvals[event.request_id] = (event, refusal)
                    else:
                        show_approval(event)
                        if not event.preview_complete:
                            show("[Approval] Incomplete preview. Refusing.")
                        accepted(await session.reply(event.request_id, refusal))
                elif isinstance(event, ApprovalResolved):
                    expired = approvals.pop(event.request_id, None)
                    if (
                        expired is not None
                        and prompt_id == event.request_id
                        and line not in done
                    ):
                        show(
                            "[Input] Press Enter to clear the expired approval prompt."
                        )

            if line in done:
                value = line.result()
                line = None
                if not sys.stdin.isatty():
                    show("")
                if closing:
                    continue
                if value is None or (prompt_id is None and value == "/quit"):
                    closing = True
                    accepted(await session.close())
                elif prompt_id is not None:
                    # A blocked readline stays bound to its expired prompt.
                    if prompt_id in approvals:
                        _, refusal = approvals.pop(prompt_id)
                        decision = "accept" if value == "accept" else refusal
                        accepted(await session.reply(prompt_id, decision))
                elif value.strip():
                    ready = not accepted(await session.send(value))
    finally:
        stdin.close()
        incoming.cancel()
        await asyncio.gather(incoming, return_exceptions=True)


def run(args: argparse.Namespace, cwd: Path, client: Client) -> int:
    """Run the chat for the selected client and workspace."""
    request = SessionRequest(
        "codex",
        cwd,
        workspace_trusted=True,
        resume_session_id=args.resume,
        title=args.title,
    )
    return asyncio.run(chat(client, request))


def main() -> int:
    """Use a fake provider unless live mode was explicitly selected."""
    args = parse_args()
    try:
        if args.live:
            return run(args, args.cwd.resolve(), Client())
        with TemporaryDirectory() as temporary:
            scratch = Path(temporary).resolve()
            workspace = scratch / "workspace"
            workspace.mkdir()
            home = scratch / "fake-home"
            home.mkdir()
            os.environ["CODEX_HOME"] = str(home)
            client = Client(executables={"codex": (sys.executable, FAKE_PROVIDER)})
            return run(args, workspace, client)
    except KeyboardInterrupt:
        show("\n[Session] interrupted")
        return 130
    except SessionError as error:
        show(f"[Session] {error.code}")
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
