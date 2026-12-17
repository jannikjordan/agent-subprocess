"""Shared configured-run flow for the two console examples."""

import asyncio
import json
from collections.abc import Awaitable, Callable

from agent_subprocess import ApprovalRequest, ApprovalResolved, CommandResult, RunSettingError

ApprovalHandler = Callable[[ApprovalRequest], Awaitable[str | None]]


async def feature_checks(client, request, show) -> bool:
    """Print discovery's reasons and remedies without authorizing a workspace."""
    providers = await client.list_providers(operation="run")
    info = next(item for item in providers if item.provider == request.provider)
    selected = ("answer_deltas",) if request.answer_deltas else ()
    checks = info.feature_status(
        operation="run", permissions=request.permissions,
        session=request.session, selected=selected,
    )
    required = {"text", "approval_forwarding"}
    if request.answer_deltas:
        required.add("answer_deltas")
    ready = True
    for check in checks:
        if check.name not in required:
            continue
        show(f"[Feature] {check.name}: {'available' if check.available else 'unavailable'}")
        if check.message:
            show(check.message)
        if check.deferred_checks:
            show("[Still checked at launch] " + ", ".join(check.deferred_checks))
        ready = ready and check.available
    return ready


async def approval_event(run, event, show, handler: ApprovalHandler | None = None) -> bool:
    """Render control events and refuse unanswered or incomplete action cards."""
    if isinstance(event, ApprovalRequest):
        show(f"[Approval] {event.request_id}: {event.approval_kind}")
        show(json.dumps(event.action, indent=2))
        show("[Offered decisions] " + ", ".join(event.decisions))
        refusal = next((d for d in ("deny", "decline", "cancel") if d in event.decisions), None)
        if refusal is None:
            show("[Approval] No refusal offered. Cancelling the run.")
            await run.cancel()
            return True
        decision = refusal
        # This small UI handles action-only cards, never lasting grants or questions.
        actionable = (event.preview_complete and not event.truncated
                      and event.approval_kind in {"tool", "command", "file_change"}
                      and not event.action.get("grant_root"))
        if handler is not None and actionable:
            try:
                async with asyncio.timeout(30):
                    answer = await handler(event)
                if answer in event.decisions:
                    decision = answer
            except (TimeoutError, EOFError, OSError):
                pass
        show(f"[Reply] {decision}")
        receipt = await run.reply(event.request_id, decision)
        show_receipt(receipt, show, "Reply receipt")
        if receipt.outcome != "accepted":
            await run.cancel()
        return True
    if isinstance(event, ApprovalResolved):
        show(f"[Approval resolved] {event.request_id}: {event.decision or event.reason}")
        return True
    if isinstance(event, CommandResult):
        show_receipt(event, show, "Stream receipt")
        return True
    return False


def show_receipt(receipt, show, label) -> None:
    """Keep receipt acceptance separate from the approval decision."""
    code = f" ({receipt.error.code})" if receipt.error else ""
    show(f"[{label}] {receipt.outcome}{code}")


async def configured_run(client, request, render, show, handler=None, *, simulated=False):
    """Consume cards and receipts on the ordinary public run handle."""
    ready = await feature_checks(client, request, show)
    if simulated and request.answer_deltas:
        raise RunSettingError("unsupported_setting", "The offline configured fixture supports ordinary text only. Omit --answer-deltas.")
    if simulated:
        show("[Offline fixture] Simulated cards and receipts; no provider is launched.")
    elif not ready:
        raise RunSettingError("unsupported_setting", "Configured selection unavailable. See the feature remedies above.")
    async with client.start(request) as run:
        async for event in run.events():
            if not await approval_event(run, event, show, handler):
                render(event)
        return await run.wait()
