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

The windows with live evidence depend on the provider and system, see
[provider status](../providers.md#subscription-usage-guard). The default
policy refuses a run when a requested reading is unavailable.
`on_unavailable="allow"` runs only if the provider did not report the window,
and only for a verified account. Run inventory reports route availability through
`feature_status(operation="run")`.
[Subscription usage guard](../session-contract.md#subscription-usage-guard)
