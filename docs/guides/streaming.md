# Stream a response

Connect streamed answer events to your application.

## Stream an assistant response

Connect a personal assistant to the app's existing stream. Build the
request from your message and page context you can send to the provider.
The browser app handles display and safe Markdown rendering.

```python
from collections.abc import AsyncIterator

from agent_subprocess import Client, RunEvent, RunRequest


async def assistant_events(
    client: Client, request: RunRequest
) -> AsyncIterator[RunEvent]:
    async with client.start(request) as session:
        async for event in session.events():
            yield event
```

Append `answer_delta` and replace the current answer on `answer_snapshot`.
Restricted Codex runs emit completed snapshots only. Interactive Codex chat
also emits deltas, as do configured runs with `answer_deltas=True`. Use
`event.run_id` to correlate each delta and snapshot with its run when several
runs share one stream. [Streaming by route](../session-contract.md#events-and-results)
On `finished`, use the terminal result as the authoritative final answer and
status. Feed `activity` into the progress UI. Some providers or
runs produce no progress between start and completion. On disconnect, close
the iterator so a request-scoped session can cancel and clean up. For work
that should outlive the connection, run it in the app's worker and subscribe
to the app's job events from the browser.
