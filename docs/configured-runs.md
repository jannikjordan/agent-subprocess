# Configured one-turn runs

The library implements configured runs for Claude and Codex through the same
`Client.start()` and `Client.run()` entry points as clean runs. All packaged
provider and OS cells are currently PROVISIONAL and disabled pending real-account
qualification. A wire feature advertises implemented vocabulary, not permission
to launch an unqualified route. Check the returned provider's
`feature_status(operation="run", permissions="user_cli")` before offering it.

Request `permissions="user_cli"`, `workspace_trusted=True` and
`session="ephemeral"` only after acknowledging the workspace and its CLI setup.
The default remains `permissions="prompt_only"`. Configured runs load the native
CLI setup and add no isolation. Instructions, hooks, plugins and tool servers can
cause external effects. Native account spending settings, including paid overage,
remain the account owner's choice. API-key authentication and other inference
providers are refused. Provider rate limits remain classified failures; native
retries are bounded by cancellation and the run deadline.

Only ordinary text is supported on this configured route. Persistent runs,
resume, output schemas, reports and explicit answer deltas are refused before
provider launch. Approval policies remain separately disabled. No request is
replayed using a weaker profile or a different provider.

## Manual approvals

Use `Client.start()` and iterate `run.events()`. Configured runs also deliver
`ApprovalRequest`, `ApprovalResolved` and `CommandResult` events. Their
`session_ref` equals the run's `run_id`. Answer an offered decision with
`await run.reply(card.request_id, decision)`. The returned `CommandResult` is
settled independently of event consumption, so awaiting it inside iteration is
supported. Receipts remain visible on the stream. Display only the decisions
actually offered on the card. Grants lasting beyond the turn and unverified
native scopes are excluded.

Set `approval_timeout_seconds` to a positive finite duration within ten years.
The run deadline bounds the operation, including approvals and cleanup. Without
a reply, the core denies the request or interrupts a native request that cannot
be denied directly. `Client.run()` does not supply an approval handler. Control
buffer exhaustion fails closed with `consumer_stalled`; cancellation settles
pending reply waiters and ends with one terminal run result.

## Compatibility and refusals

The hello bit is `run_user_cli`. It is independent of `interactive` and
`approval_policy`. Current SDKs refuse a core missing a required bit with
`core_error` before writing the request. Upgrade the SDK and bundled core
together. Earlier SDKs sending bare `permissions="user_cli"` are refused with
`invalid_request`, including when no schema, reports or deltas were requested.

Catch `RunSettingError` around context entry or `Client.run()`. Missing consent
returns `invalid_request` with this remedy:

> Configured runs require workspace_trusted=True. Acknowledge the workspace and CLI setup before starting.

An unqualified provider/OS cell returns `unsupported_setting`:

> Configured runs are unverified for this provider and OS. Use a worker with verified run_user_cli support and permissions="user_cli", workspace_trusted=True, session="ephemeral".

Required help and minimum stable CLI versions are checked independently of chat:
Claude Code 2.1.348 and Codex CLI 0.178.0. An explicit incompatible executable
fails without fallback. Automatic discovery can select a later compatible
installation. Inventory keeps the base installation's executable and version;
a configured failure never borrows a chat candidate's evidence.

`protocol/run-evidence.json` holds the qualification cells. Enabling one requires
both `status="PASS"` and `enabled=true`, followed by regenerating protocol tables.
Synthetic evidence in tests does not qualify a real account or host. See
[provider verification](providers.md) and [the session contract](session-contract.md).

## Reproducing mixed-version checks

`sdks/python/tests/test_configured_versions.py` accepts external frozen artifacts:

- `AGENT_SUBPROCESS_FROZEN_060_SDK`: the `sdks/python/src` directory extracted
  from v0.6.0, with its adjacent `pyproject.toml`.
- `AGENT_SUBPROCESS_PRIOR_CORE`: the native core binary built from v0.6.0.
- `AGENT_SUBPROCESS_CORE_PATH`: the candidate core binary under test.

Run `PYTHONPATH=sdks/python/src:sdks/python/tests python3 -m unittest test_configured_versions -v`. The fixture helpers use the local fake
CLI and fake core; `AGENT_SUBPROCESS_FAKE_CLI` and `AGENT_SUBPROCESS_FAKE_CORE`
can name prebuilt binaries. Artifact-dependent tests skip with the missing
variable's name when unset. A supplied invalid path fails. The raw-wire and
scripted missing-bit checks run independently of frozen artifacts.

The checks run the frozen SDK in a separate interpreter against the candidate,
including clean execution, inventory and missing-consent refusals for both
providers. They also check current Python against the actual prior core and
scripted missing capabilities. Refusals require zero provider launches;
missing-capability handshakes must leave core stdin untouched. Artifacts remain
outside the repository and no account or live provider is used.

Configured runs use the bounded control reader for replies and immediate startup
cancellation. Streamed run events retain the same run identity through either
launch route. Protected control traffic has its own queue allowance and preserves
all 128 ordinary event slots. Excluded schemas, reports and deltas use the shared
feature-specific refusal rules, including required build names and exact remedies.
Workspace consent is checked before feature payloads are read.

Raw-wire callers keep stdin open through the terminal result. Closing it during
startup signals cancellation, just as an explicit cancel frame does.

Invalid event-window bounds or missing members return `invalid_request` before
provider launch. Cancelling during terminal control backpressure uses the shared
counted drain: discarded controls are omitted from delivery and summarized once
in an `events_discarded` notice with core and SDK counts.


## Optional approval policies

Configured runs accept `approval_policy="auto_approve"` or
`approval_policy="auto_deny"` and a positive finite
`approval_timeout_seconds` of at most ten years. Omit the policy for manual
cards. The default approval bound is 30 seconds, capped by the run deadline;
an explicit approval bound is also capped by that deadline. No reply means deny.

Policy qualification is separate from the manual route. All twelve configured
policy cells (two providers, three operating systems, two policies) are
`PROVISIONAL` and disabled in `protocol/run-evidence.json`. Gate C must qualify
both the manual route and the selected policy cell before either can launch.
Setting a policy does not bypass workspace consent, the ephemeral-only route,
or refusals for schemas, reports and deltas.

On a qualified worker, select the policy explicitly:

```python
request = RunRequest(
    "codex", workspace, Prompt.text("Inspect the workspace"),
    permissions="user_cli", workspace_trusted=True, session="ephemeral",
    approval_policy="auto_deny", approval_timeout_seconds=30,
)
```

This example currently raises `RunSettingError` before transport allocation.
The refusal says to omit `approval_policy` and handle approvals with `events()`
and `reply()`. The manual route still needs its own qualification. A worker
missing the `approval_policy` hello bit returns `core_error` with the remedy
`Upgrade the SDK and bundled core together.` The manual `run_user_cli` bit and
credit support cannot substitute for the policy bit. Omitting the policy keeps
manual runs independent of that bit.

Automatic decisions use the same evaluator and native scope checks as chat.
Auto-approve can execute arbitrary code. It accepts only complete one-use
local actions with an offered refusal. Network requests, additional permissions,
lasting grants, changed input, questions and plan exits are refused. Auto-deny
chooses an offered refusal. An accept-only request receives native denial or
bounded interruption, never an automatic grant. Elevated modes remain rejected
for configured runs.

The SDK submits each decision through the shared receipt dispatcher and settles
it without an event iterator. Manual replies while a policy is active are
rejected. Receipts and approval resolutions remain observable in `events()`;
queue saturation fails closed. Native rules, hooks and MCP can act without a
host approval request, so auto-deny provides no isolation for those actions.
