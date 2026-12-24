# Run from a job queue

Connect the library to your existing durable job system.

## Run from an existing job queue

- Let the queue own the durable job ID and the worker own each live
  session. Map the job and attempt IDs to the library's run ID. Native IDs
  are optional diagnostic metadata.
- Deliver events through the app's job stream and store the result after
  checking its terminal status. For a machine-readable handoff, request
  `output_schema` on a supported route, then authorize the validated object
  in the app before taking an action.
- Route cancellation to the worker that owns the live session.
  Base retry decisions on the error and any side effects of the previous
  attempt. On worker loss, use the queue's reconciliation and retry policy.
  A native provider session ID identifies conversation history. The queue
  supplies the state needed to recover a job.

Use the app's transcript retention and access rules. Keep raw tool output and
provider diagnostics out of browser responses. See the [integration checks](../verification.md#consuming-project-checks)
before enabling a live entry point.

## Check native tools for a background run

Use the operation-scoped inventory for the worker and provider that will
run the job.

```python
_, claude = await client.list_providers(operation="run")
checks = {
    item.name: item
    for item in claude.feature_status(operation="run", permissions="prompt_only")
}
search = checks["web_search"]
if search.available:
    result = await client.run(RunRequest(
        "claude",
        workspace,
        Prompt.text("Use web search to find the official Python documentation on context managers."),
        native_tools=["web_search"],
    ))
else:
    print(search.message)
```

Pass a candidate list to `feature_status(native_tools=[...], operation="run")`
to check it against the rest of the selection. Treat `live_verified=False`
as a provisional route. Restricted Codex runs refuse `web_search` before launch.
See the [provider tool table](../providers.md#native-tools)
for tool reach and runtime limits.
