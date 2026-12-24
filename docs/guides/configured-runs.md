# Configured one-turn runs

Run one prompt with your own CLI setup. The default stays `permissions="prompt_only"`.

## Start a configured run

```python
import asyncio
from pathlib import Path

from agent_subprocess import ApprovalRequest, Client, Prompt, RunRequest

request = RunRequest(
    "claude", Path("/path/to/workspace"), Prompt.text("Fix the typo in README.md"),
    permissions="user_cli",   # load the user's CLI setup
    workspace_trusted=True,   # your app confirms the workspace and that setup
    session="ephemeral",      # the only supported session type
)

async def main():
    async with Client().start(request) as run:
        async for event in run.events():
            if isinstance(event, ApprovalRequest):
                print(event.action)
                decision = await asyncio.to_thread(input, f"{event.decisions}: ")
                await run.reply(event.request_id, decision)
        result = await run.wait()
    print(result.status, result.text)

asyncio.run(main())
```

Three settings are required: `permissions="user_cli"`, `workspace_trusted=True`
and `session="ephemeral"`. Set them only after you have accepted the
[workspace and its CLI setup](#what-you-accept). `Client.run()` works too, but it
cannot answer approval requests.

## What is enabled

Both CLIs support the same features on macOS (`darwin`), Linux and Windows
(`win32`):

| Feature | Claude | Codex |
| --- | --- | --- |
| Ordinary run with manual approvals | ✅ | ✅ |
| Live answer text (`answer_deltas=True`) | ✅ | ✅ |
| `auto_deny` | ✅ | ✅ |
| `auto_approve` | ✅ bounded file tools | ✅ new files and edits |
| Persistent runs and resume | ❌ | ❌ |
| Output schemas and reports | ❌ | ❌ |

- Each feature is tested ("qualified") separately per provider and OS. One
  enabled feature does not enable another.
- ❌ features are refused before the CLI starts.
- An unsupported choice fails. The library never switches the profile or provider.

💡 Check a feature before you offer it:

```python
providers = await client.list_providers(operation="run")
claude = next(item for item in providers if item.provider == "claude")
checks = claude.feature_status(operation="run", permissions="user_cli")
```

This check is about the route. The SDK and core also compare their own features
at startup, see [errors](../reference/configured-run-behavior.md#compatibility-and-refusals).

## What you accept

`workspace_trusted=True` records that your application accepts the workspace
and its CLI setup.

- ⚠️ Configured runs add **no isolation**.
- ⚠️ Instructions, hooks, plugins and tool servers can cause external
  effects.
- ⚠️ Permission rules, hooks, plugins and tool servers can act without an
  approval card.
- ⚠️ An ephemeral session only skips the main session history. Memory, caches and
  extensions can still write data.
- ⚠️ Spending settings of the account apply, including paid overage. They are the
  account owner's choice.

| Topic | Rule |
| --- | --- |
| API keys, other inference providers | ❌ Refused |
| Provider rate limits | Reported as a classified failure |
| Native retries | End with cancellation or the run deadline |

## Codex needs its own workspace trust

Codex runs only in a workspace the CLI already trusts. `workspace_trusted=True`
does not create that trust. Set it up in Codex first.
([Issue #175](https://github.com/jannikjordan/agent-subprocess/issues/175))

An untrusted workspace returns `unsupported_setting` with the reason
`workspace_untrusted`. The message explains how to review the trust.

## Live answer text

Set `answer_deltas=True` to require native live text ("deltas").

- Use it only where the delta feature is enabled for that provider and OS. All six
  combinations are.
- Deltas are the CLI's own text. The library never cuts a finished answer into chunks.
- The final result always comes from the complete answer snapshot.
- Ordinary runs with snapshots keep working where deltas are not qualified.
- Deltas and approvals share one bounded event queue. Your app frees space by reading
  events.
- If the queue fills up, the run fails. Text is never invented or merged.

## Native tool selectors

Omit `native_tools` on configured runs and interactive `user_cli` sessions. The CLI
manages its tools through the user's configuration there.

A nonempty selection fails before launch with `unsupported_setting` and the reason
`configured`.

<a id="approvals-and-results"></a>

## Use an approval policy

Choose a policy only for a qualified route. It covers forwarded requests only.

### Deny everything

```python
request = RunRequest(
    "codex", workspace, Prompt.text("Inspect the workspace"),
    permissions="user_cli", workspace_trusted=True, session="ephemeral",
    approval_policy="auto_deny", approval_timeout_seconds=30,
)
```

If a request offers only acceptance, the core denies it natively or interrupts it.
It never grants it. The example works on qualified macOS, Linux and Windows workers.

### Approve eligible file changes

Check the feature first, and keep manual cards otherwise:

```python
providers = await client.list_providers(operation="run")
codex = next(item for item in providers if item.provider == "codex")
checks = codex.feature_status(operation="run", permissions="user_cli")
auto_approve = next(item for item in checks if item.name == "auto_approve")
request = RunRequest(
    "codex", workspace, Prompt.text("Add a changelog entry. Change files with apply_patch only."),
    permissions="user_cli", workspace_trusted=True, session="ephemeral",
    approval_policy="auto_approve" if auto_approve.available else None,
)
```

Without the policy, answer the cards with `events()` and `reply()`. An unanswered
card is refused.

See the [exact scope and policy rules](../reference/auto-approve-scope.md).

## Continue

- [Manual approvals and automatic policies](../reference/auto-approve-scope.md)
- [Inherited allow rules, preferences, results and errors](../reference/configured-run-behavior.md)
- [Configuration screening](../reference/configuration-screening.md)
- [Qualification and version checks](../maintain/configured-run-checks.md)
