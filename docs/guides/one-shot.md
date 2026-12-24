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

Check `result.status` before using `result.text`. Translate a failed result
with `result.error.code` through the application's existing error handling.
If the analysis also needs workspace files, grant the verified read profile
and pass their paths in the instructions. A standalone script can call the
coroutine with `asyncio.run(...)` at its entry point. Inside an async worker
or web server, await it on the existing event loop.

## Usage and job tags

Read `result.usage_summary` for available per-run counters. When streaming,
replace your current reading on each `usage` event, including fields that
become unknown. Pass a job identifier in
`RunRequest.tags` to correlate events, approvals and the result in your
application. [Run usage and tags](../session-contract.md#run-usage-and-tags)

## Limit turns

Only fresh ephemeral Claude `workspace_read` runs on macOS accept a native
turn limit. Check `max_turns` in
`ProviderInfo.feature_status(operation="run", permissions="workspace_read")`.
Catch `RunSettingError` at operation entry and handle `limit_unsupported`
in the terminal result as well. A `limit_turns` result includes any
available partial answer in `result.partial_text`.
[Native turn limit](../session-contract.md#native-turn-limit)

## Save a session

Set `session="persistent"` in `RunRequest` to let the provider save the
conversation. To continue it, pass the saved `native_session_id` as
`resume_session_id` on a new persistent request. Follow the
[resume authorization rules](../session-contract.md#sessions).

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
[structured output](../session-contract.md#structured-output),
[task reports](../session-contract.md#task-reports) and
[answer delta](../session-contract.md#answer-deltas) contracts for limits.
