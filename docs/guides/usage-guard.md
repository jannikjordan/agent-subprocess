# Guard subscription usage

Check subscription usage before starting a run.

## Guard a subscription run

```python
from agent_subprocess import Client, Prompt, RunRequest

result = await Client().run(RunRequest(
    "claude",
    workspace,
    Prompt.text("Summarize the supplied text."),
    model="haiku",
    max_used_percent={"weekly": 90},
))
if result.error:
    print(result.error.code)
for reading in result.usage_readings:
    print(reading.kind, reading.used_percent, reading.resets_at)
```

## Check support

- The usage windows with live evidence depend on provider and OS. See [provider status](../reference/usage-guard.md#provider-guard-support).
- Run inventory reports availability through `feature_status(operation="run")`.

| Policy | Unavailable reading |
| --- | --- |
| Default | Refuse run |
| `on_unavailable="allow"` | Allow only if provider did not report window and account is verified |

[Subscription usage guard](../reference/usage-guard.md#subscription-usage-guard)
