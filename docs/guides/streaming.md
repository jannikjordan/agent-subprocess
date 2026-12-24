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

## Render events

| Event | UI action |
| --- | --- |
| `answer_delta` | Append |
| `answer_snapshot` | Replace current answer |
| `activity` | Show progress |
| `finished` | Use terminal result as authoritative answer and status |

Correlate deltas and snapshots by `event.run_id` when sharing a stream across runs.
Some providers or runs emit no progress between start and completion.

| Codex route | Text events |
| --- | --- |
| Restricted run | Completed snapshots only |
| Interactive chat | Deltas too |
| Configured run with `answer_deltas=True` | Deltas too |

[Streaming by route](../reference/results-and-events.md#events-and-results)

## Handle disconnects

| Work | On browser disconnect |
| --- | --- |
| Request-scoped | Close iterator so session cancels and cleans up |
| Must outlive connection | Run in app worker; subscribe to app job events from browser |
