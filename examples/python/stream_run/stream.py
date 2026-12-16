"""Run one prompt, print each event as it arrives, then print the typed result."""

import argparse
import asyncio
import sys
from pathlib import Path

from agent_subprocess import Client, Prompt, RunEvent, RunRequest, RunResult, RunSettingError

EXAMPLE_DIR = Path(__file__).resolve().parent
# The offline example shares the fake CLI of the ticket-count example.
FAKE_PROVIDER = EXAMPLE_DIR.parent / "analysis_job" / "fake_provider.py"
PROMPT = """Synthetic closed tickets per day:
Monday,3
Tuesday,6
Wednesday,9
How many tickets closed, and which day had the most?"""


class ArgumentParser(argparse.ArgumentParser):
    """Print the example summary before the command's usage."""

    def format_help(self) -> str:
        """Format the command help with the project usage header."""
        return f"{__doc__}\n\nUsage:{super().format_help().removeprefix('usage:')}"


def parse_args() -> argparse.Namespace:
    """Parse the provider settings."""
    parser = ArgumentParser(prog="python stream.py")
    parser.add_argument("--provider", choices=("codex", "claude"), default="claude")
    parser.add_argument("--prompt", default=PROMPT, help="Prompt text, for --live")
    parser.add_argument(
        "--answer-deltas", action="store_true", help="Require native live text"
    )
    parser.add_argument("--model", help="Provider model name or alias")
    parser.add_argument(
        "--live", action="store_true", help="Use the installed provider CLI and its login"
    )
    return parser.parse_args()


def describe_event(event: RunEvent, answer: str | None = None) -> str:
    """One line per event: its order, its kind and what it carries."""
    if event.kind == "report" and event.report is not None:
        return f"{event.sequence:>2} report (unverified): {event.report.name} {dict(event.report.fields)!r}"
    detail = (
        answer
        if answer is not None
        else event.text
        if event.text is not None
        else event.activity
    )
    line = f"{event.sequence:>2} {event.kind}"
    return line if detail is None else f"{line}: {detail!r}"


def describe_result(result: RunResult) -> str:
    """The terminal outcome: the status, then the answer or the error."""
    lines = [f"status: {result.status}"]
    if result.error:
        lines.append(f"error: {result.error.code}: {result.error.message}")
    if result.text is not None:
        lines.append(f"text: {result.text}")
    if result.usage:
        lines.append(f"usage: {result.usage}")
    return "\n".join(lines)


def show(line: str) -> None:
    """Print at once, so output that goes to a pipe streams too."""
    print(line, flush=True)


async def stream(client: Client, request: RunRequest) -> RunResult:
    """Show every event and the result, also when the caller cancels."""
    session = None
    answer = ""
    try:
        # Leaving this block cancels a run that is still active and waits for
        # its result.
        async with client.start(request) as session:
            async for event in session.events():
                if event.kind == "answer_delta":
                    answer += event.text or ""
                elif event.kind == "answer_snapshot":
                    answer = event.text or ""
                show(
                    describe_event(
                        event,
                        answer
                        if event.kind in {"answer_delta", "answer_snapshot"}
                        else None,
                    )
                )
            result = await session.wait()
    except asyncio.CancelledError:
        # On Ctrl-C, asyncio.run cancels this task. The session has settled by
        # now, so report its result before the cancellation goes on.
        if session is not None:
            show(describe_result(await session.wait()))
        raise
    show(describe_result(result))
    return result


def main() -> int:
    """Use the fake CLI unless the caller requests a live provider."""
    args = parse_args()
    executables = None
    if not args.live:
        executables = {args.provider: (sys.executable, str(FAKE_PROVIDER), args.provider)}
    request = RunRequest(
        provider=args.provider,
        cwd=EXAMPLE_DIR,
        prompt=Prompt.text(args.prompt),
        model=args.model,
        deadline_seconds=60,
        answer_deltas=args.answer_deltas,
    )

    try:
        result = asyncio.run(stream(Client(executables=executables), request))
    except RunSettingError as error:
        show(f"error: {error.code}: {error.message}")
        return 1
    except KeyboardInterrupt:
        return 130
    return 0 if result.status == "succeeded" else 1


if __name__ == "__main__":
    raise SystemExit(main())
