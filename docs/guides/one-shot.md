# Run one prompt

Wait for the result of a prompt in a script or worker.

## Wait for a one-shot result

This example loads instructions from a trusted file chosen by the application.
The settings values come from the consuming project.

```python
from pathlib import Path

from agent_subprocess import Client, Prompt, Provider, RunRequest, RunResult


async def analyze(
    client: Client,
    *,
    provider: Provider,
    model: str,
    effort: str,
    workspace: Path,
    trusted_prompt_file: Path,
) -> RunResult:
    return await client.run(
        RunRequest(
            provider=provider,
            model=model,
            effort=effort,
            cwd=workspace,
            permissions="prompt_only",
            prompt=Prompt.from_file(trusted_prompt_file),
            deadline_seconds=120,
        )
    )
```

### Use the result

- Check `result.status` before using `result.text`.
- Translate failures using `result.error.code` and your app's error handling.
- For workspace files, grant the verified read profile and pass paths in the instructions.

| Caller | How to call the coroutine |
| --- | --- |
| Standalone script | `asyncio.run(...)` at entry point |
| Async worker or web server | Await on existing event loop |

## Usage and job tags

Read `result.usage_summary` for available per-run counters. When streaming,
replace your current reading on each `usage` event, including fields that
become unknown. Pass a job identifier in
`RunRequest.tags` to correlate events, approvals and the result in your
application. [Run usage and tags](../reference/usage.md#run-usage-and-tags)

## Limit turns

Only fresh ephemeral Claude `workspace_read` runs on macOS accept a native turn limit.

1. Check `max_turns` in `ProviderInfo.feature_status(operation="run", permissions="workspace_read")`.
2. Catch `RunSettingError` at operation entry.
3. Handle `limit_unsupported` in the terminal result.

A `limit_turns` result includes any available partial answer in `result.partial_text`.
[Native turn limit](../reference/usage.md#native-turn-limit)

## Save a session

Set `session="persistent"` in `RunRequest` to let the provider save the
conversation. To continue it, pass the saved `native_session_id` as
`resume_session_id` on a new persistent request. Follow the
[resume authorization rules](../reference/requests.md#sessions).

## Structured results and task reports

- Use `RunRequest.output_schema` for a final object validated by the core.
  Check `result.structured_output` after success. Apply application validation
  and authorization before acting on the object.
- Use `RunRequest.reports` for model-reported milestones. They remain unverified claims.

| Feature | Qualified `prompt_only` routes |
| --- | --- |
| Schema, both providers | Fresh ephemeral, fresh persistent and resumed on macOS, Linux and Windows |
| Codex reports | Fresh ephemeral |
| Claude reports | All three routes on macOS; Linux and Windows await live qualification |

Supply the schema on every supported invocation that needs validation.

Catch `RunSettingError` around operation entry for schema, report and
explicit delta requests. Check `ProviderInfo.feature_status()` before
offering a selection, including feature combinations. See the
[structured output](../reference/structured-output.md#structured-output),
[task reports](../reference/reports.md#task-reports) and
[answer delta](../reference/results-and-events.md#answer-deltas) contracts for limits.
