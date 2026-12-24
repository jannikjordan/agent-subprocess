# Configured one-turn runs

The library implements configured runs for Claude and Codex through the same
`Client.start()` and `Client.run()` entry points as clean runs. Live-qualified
ordinary runs, native deltas and `auto_deny` are enabled for Claude and Codex on
macOS, Linux and Windows. Route eligibility is checked separately from wire
feature negotiation. Check the returned provider's
`feature_status(operation="run", permissions="user_cli")` before offering it.

A completed Codex or Claude turn can return `status="succeeded"` with
`text=""`, for example when it performs a tool action without a final reply.
Claude uses the native terminal text when supplied. For streams that omit
it, only a final assistant message supplies fallback text. Unfinished or
malformed answers and contradictory completion records fail the run.
Read the `finished` result for the final text when streaming.

The enabled cells cover ordinary ephemeral configured runs, native answer deltas
and `auto_deny`, and `auto_approve` for a bounded set of file changes:

| Provider | macOS (`darwin`) | Linux | Windows (`win32`) | `auto_approve` |
| --- | --- | --- | --- | --- |
| Claude | Enabled | Enabled | Enabled | Enabled: bounded file tools |
| Codex | Enabled | Enabled | Enabled | Enabled: new files and edits |

Request `permissions="user_cli"`, `workspace_trusted=True` and
`session="ephemeral"` only after acknowledging the workspace and its CLI setup.
The default remains `permissions="prompt_only"`. Configured runs load the native
CLI setup and add no isolation. Instructions, hooks, plugins and tool servers can
cause external effects. Native account spending settings, including paid overage,
remain the account owner's choice. API-key authentication and other inference
providers are refused. Provider rate limits remain classified failures; native
retries are bounded by cancellation and the run deadline.

Claude Code resolves the user's Anthropic profile for configured runs.
The core leaves selector files unopened and passes the allowlisted profile
name and config directory overrides through to Claude. The selected account
must still pass the subscription and first-party checks. Restricted Claude
runs use a private, empty directory for automatic profile discovery. The
`workspace_read` tools can still read selectors inside the allowed workspace.
[Claude Code authentication](https://code.claude.com/docs/en/authentication#anthropic-profiles-and-federation-credentials)

The following observations were made on 2026-12-18 with Codex 0.178.0 and
Claude Code 2.1.351.

- Codex user configuration can act outside the shell sandbox through
  execpolicy rules, MCP servers such as a JavaScript REPL, and app
  connectors. `-c mcp_servers={}` merges with the user's MCP configuration,
  leaving their servers enabled.
- In a standalone Claude CLI invocation, user allow rules widened the tool
  list passed via `--allowedTools` under `dontAsk`. SDK configured runs and
  interactive `ask` launch Claude in host `manual` mode. Both routes use
  `user_cli` and inherit user allow rules. Review those rules before relying
  on a host approval policy.

Ordinary snapshots and explicit native answer deltas have independent
qualification. Set `answer_deltas=True` only when the configured delta cell for
that provider and OS is verified. Persistent runs, resume, output schemas and
reports are refused before provider launch. Each automatic approval policy
requires its own qualification in addition to the ordinary run route.
An unsupported selection fails under the requested profile and provider.

Codex configured runs require a workspace the CLI already trusts.
`workspace_trusted=True` records application consent. Establish native trust
in Codex before starting the run. [Issue #175](https://github.com/jannikjordan/agent-subprocess/issues/175)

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

Ordinary configured runs require the `run_user_cli` hello bit. Configured
`answer_deltas=True` requires both `run_user_cli` and `answer_deltas`; neither
`interactive` nor `approval_policy` is required. Current SDKs refuse a core missing a required bit with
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
A configured `answer_deltas` row also requires an enabled `run_user_cli` row for
the same provider and OS. All six configured delta cells passed native timing
and gate C checks. An ordinary snapshot qualification does not qualify deltas.
Synthetic evidence in tests does not qualify a real account or host. See
[provider verification](providers.md) and [the session contract](session-contract.md).

On Linux, Codex's sandbox creates empty `.git`, `.agents`, `.codex` and `.aws`
folders in its writable folders while a command runs, where they are missing. That
includes the workspace and, by default, `/tmp`. A configured Codex run accepts their
appearance. Two limits remain:

- A run that starts while another Codex command has these folders there can end with
  `unsupported_setting` ("configuration changed") when they disappear. A configured
  Claude run can end the same way when they appear or disappear. Do not run them at the
  same time in one workspace, or in workspaces below a shared writable folder.
- A cancelled, timed out or killed run can leave the empty folders behind. When no Codex
  command is running there, `rmdir .git .agents .codex .aws` removes the empty ones and
  refuses any folder with content.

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
all 128 ordinary event slots. Excluded schemas, reports and unqualified deltas use the shared
feature-specific refusal rules, including required build names and exact remedies.
Workspace consent is checked before feature payloads are read.

Raw-wire callers keep stdin open through the terminal result. Closing it during
startup signals cancellation, just as an explicit cancel frame does.

Invalid event-window bounds or missing members return `invalid_request` before
provider launch. Cancelling during terminal control backpressure uses the shared
counted drain: discarded controls and configured deltas are omitted from delivery
and summarized once in an `events_discarded` notice with core and SDK counts.

## Native delta qualification

Configured deltas forward native text only. They never split a completed
snapshot into chunks. The final result comes from the authoritative snapshot;
ordinary configured snapshots remain usable when delta qualification fails.

The candidate core's typed fixture runs the public Python SDK against fake native
providers through a byte relay. Public iteration records each delta in the causal
journal before releasing that item's completion. Both providers must agree with
the snapshot, finish within the deadline, and cancel separately after a delta.
Run `configured_deltas_public_python_native_barrier` in the core test suite;
`AGENT_SUBPROCESS_TEST_PYTHON` can select the Python interpreter. Python tests
also check the four hello-bit combinations and credit return. Configured delta events share the
bounded event-credit lane with approvals. The consumer returns credit when it
iterates them. A full lane fails closed rather than inventing or merging text.

Real qualification reuses the causal observer in
`sdks/python/tests/_report_timing.py`. Its journal orders public delivery against
native receipt of the same answer item's completion on one monotonic clock.
Clock samples alone, tied observations, commentary alone and a snapshot arriving
after completion do not prove native streaming. Gate C must repeat the public
Python timing and cancel checks on each candidate before enabling its cell.

## Run accounting

Configured runs can deliver optional `RunUsage` readings alongside answer
and approval events. Claude attributes counts using the attested session,
a unique result ID and the prompt UUID. Codex subtracts an observed baseline
from each cumulative field. A proved fresh empty thread starts at zero.
Only notifications for the confirmed thread and turn contribute. A successful
completion leaves provisional counts out of the success summary. Correlated
updates in the bounded close drain qualify fields with new evidence.
Regressing updates cannot qualify any field. If the run later fails, it
retains the accepted partial counts. An unknown baseline leaves that field
unknown. [Provider routes](providers.md#run-usage)

The SDK attaches request tags to approval cards, approval resolutions and
command receipts, including the value returned by `Session.reply()`.
[Run tags](session-contract.md#run-usage-and-tags)

## Startup checks and result metadata

Claude sends the prompt after the correlated initialize response confirms manual
mode. The first `system/init` normally follows that prompt. Until its model,
account source, workspace and writer checks pass, the core withholds all answer
deltas, snapshots, tool cards and results. A mismatch interrupts the native turn
and returns the existing typed failure. The startup/control deadline bounds the
wait. A CLI that emits init before the prompt remains supported.
Tool-use frames and native user frames carrying tool results wait in the same
bounded queue, preserving their order. Only system and control traffic bypass
verification. Queue exhaustion fails closed.

The C16 file-managed model guard still omits `--model` for an authoritative
managed selection and refuses a conflicting caller selection before launch.
Effective-model verification happens at init, after prompt dispatch. The CLI
resolves bare lowercase aliases such as `haiku`; the core matches them to the
reported `claude-haiku-...` family. Requested full IDs require exact equality.
Decorated aliases and other unknown shapes fail closed. Existing identifier
validation can reject malformed requests before launch.

Init tool and connector names are informational bounded strings, including spaces,
dots and Unicode. Unused plugin, slash-command, agent and skill metadata and extra
unknown members do not select behavior. Invalid init metadata names the failing
field in the error message without including its contents.

Codex command cards use chat's native decision mapping: `accept` permits the
command, `decline` denies it and lets the turn continue, and `cancel` ends the
turn with a cancelled result. For a denial, select the offered `decline` choice;
when native offers only `accept` and `cancel`, refusal uses `cancel` and ends the
turn. The shared chat refusal selector follows this same order. Persistent grants are removed. A missing native
`environmentId` does not prevent manual review of an otherwise complete card.
Automatic policies retain their separate scope checks.
The mapping was checked against the installed 0.178.0 generated App Server schema
and [native approval definitions](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/protocol/src/approvals.rs).

An untrusted Codex workspace returns `unsupported_setting` with reason
`workspace_untrusted` and a message explaining how to review workspace trust.

`RunResult.actual_model` reports the observed model. This API has no separate
account, route or service-tier result fields. Account and route checks are
internal launch/turn checks; qualification receipts record what is observable.

## Optional approval policies

Configured runs accept `approval_policy="auto_approve"` or
`approval_policy="auto_deny"` and a positive finite
`approval_timeout_seconds` of at most ten years. Omit the policy for manual
cards. The default approval bound is 30 seconds, capped by the run deadline;
an explicit approval bound is also capped by that deadline. No reply means deny.

Policy qualification is separate from the manual route. Both providers enable
`auto_deny` on macOS, Linux and Windows. The tested CLIs were Claude Code 2.1.348
and codex-cli 0.178.0 on 2026-12-16. `protocol/run-evidence.json` is the qualification source.
Interactive sessions use the same refusal rules and have their own provider and
OS qualification. [Session approval policies](session-contract.md#optional-approval-policies)

Claude `auto_approve` is enabled on macOS, Linux and Windows, qualified with
Claude Code 2.1.351 and Haiku on 2026-12-17. It offers one-use approval only for
`Read`, `Write` and `Edit` with closed documented inputs and absolute native
paths to regular files inside the canonical workspace. `Write` may create a
file only in an existing workspace directory. Relative paths, symlink targets,
nonregular or protected targets, and multiply linked modification targets are
refused. Windows namespaces, alternate data streams, reserved device names,
trailing-dot/space aliases and other unqualified path forms are refused. So is a
new file whose name some file system treats as the name of an absent screened
configuration file, for example `CONFIG.TOML` for `config.toml`, on every OS.

Since 0.14.1, `Write` and `Edit` are also refused when any path component below
the workspace root is `.git`, `.agents`, `.codex`, `.aws` or `.claude`, in any
letter case, at any depth and whether or not it exists. `Read` stays granted,
as do changes to `.gitignore`, `.gitattributes` and `.github/`. A workspace that
itself lies below such a folder, for example `.claude/worktrees/x`, works as any
other. To let a run change these files, omit `approval_policy` and answer its
cards with `events()` and `reply()`.

This rule goes by folder name and has limits:

- A Git directory under another name is not protected: a bare repository, a
  `--separate-git-dir` folder in the workspace, or a workspace that is itself a
  `.git` folder, whose `hooks/` lies at the root.
- On Linux, short names that Windows makes in another form than `NAME~number`,
  with the full folder name, are not recognized.
- Other files that run later, such as build scripts, `package.json`, `.husky/`
  or CI files, stay in scope.

Claude `auto_approve` requires the 0.8.0 core. Update the Python SDK and any
separately installed core together. With the 0.8.0 SDK and the 0.7.0 core,
discovery can report the policy as available. The request passes SDK preflight,
then the core refuses it. `Client.run()` and `Session.wait()` return
a `RunResult` with `status == "failed"` and `error.code == "unsupported_setting"`.

Every other forwarded tool, including Bash, WebFetch, NotebookEdit and MCP,
is refused, as are questions, plan exits and unknown request or input fields.
Known outer metadata is ignored; any blocked path must resolve to the input's
target. The reply contains the retained original input and grants one use;
it never adds permission rules or forwards permission suggestions.

The caller must keep the workspace trusted and stable. File type, identity,
link-count and protected-source checks refuse static exclusions even when the
workspace does not change. Identity rechecks followed by the CLI reopening a
file are non-atomic observations, so they provide no isolation against concurrent
filesystem changes. Tools the user's own setup already allows run without an
approval card and never reach this policy. Inherited hooks and plugins also
remain outside this approval boundary.

Codex `auto_approve` is enabled on macOS, Linux and Windows, qualified with codex-cli
0.180.0 on 2026-12-24 ([evidence](verification.md#codex-file-change-scope)). It accepts a
patch only as a whole and once:

- **Granted**: new files, also in new folders, and edits of existing files inside the
  workspace, up to 256 changes per patch.
- **Refused**, when Codex asks: shell commands, deletes, moves, network requests, paths outside the
  workspace, links, files with several names, read-only files, the folders named above,
  and configuration files the run was checked against.

The [session contract](session-contract.md#optional-approval-policies) lists every rule. A
refusal does not end the run, except for a network request for which Codex offers
only `cancel`.

Check the feature before you offer the policy, and keep manual cards otherwise:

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

Without the policy, answer the cards with `events()` and `reply()`; an unanswered card
is refused. Update the Python SDK and a separately installed core together. The check
knows the SDK's own table, and an older core still refuses the run (`status == "failed"`,
`unsupported_setting`). An older SDK refuses with `RunSettingError`, whatever the core
supports.

Know these limits:

- The policy sees only what Codex asks for. Commands that Codex or the user's own
  rules allow without asking, hooks and MCP servers act without a card.
- Many Codex models write files with shell commands, and requests for them stay
  refused. Tell the model in the prompt to use `apply_patch`, and keep the manual route for runs that
  need a shell.
- The limits of the folder names above apply to Codex too: build scripts, CI files
  and Git directories under another name stay in scope.
- When a write fails, Codex applies the whole patch again without its own sandbox,
  under the same `accept`. The core refuses read-only targets for that reason. A write
  that fails for another reason, such as a full disk, can still apply an edit twice.
- Another process that changes the workspace between the last check and the write
  is not detected. Keep the workspace trusted and stable.

The core owns automatic action eligibility and retains native evidence through
submission. Missing execution or file-effect proof removes positive choices.
The Python dispatcher selects only core-qualified one-use choices or an offered
refusal. Claude file-tool qualification uses this shared contract.

Setting a policy does not bypass workspace consent, the ephemeral-only route,
or refusals for schemas, reports and unqualified delta routes.

On a qualified worker, select the policy explicitly:

```python
request = RunRequest(
    "codex", workspace, Prompt.text("Inspect the workspace"),
    permissions="user_cli", workspace_trusted=True, session="ephemeral",
    approval_policy="auto_deny", approval_timeout_seconds=30,
)
```

This example is accepted on qualified macOS, Linux and Windows workers. When the
SDK rejects a policy cell at preflight, it raises `RunSettingError`
(`unsupported_setting`) before allocating the transport.
The refusal says to omit `approval_policy` and handle approvals with `events()`
and `reply()`. The manual route still needs its own qualification. A worker
missing the `approval_policy` hello bit returns `core_error` with the remedy
`Upgrade the SDK and bundled core together.` The manual `run_user_cli` bit and
credit support cannot substitute for the policy bit. Omitting the policy keeps
manual runs independent of that bit.

Automatic decisions use the same evaluator and native scope checks as chat.
Claude auto-approve covers the bounded file-tool scope above, with an offered
refusal for every eligible request. Codex auto-approve covers new files and edits.
The policy controls forwarded requests; native allow rules can permit other
actions without a card.
Auto-deny chooses an offered refusal. An accept-only request receives native denial or
bounded interruption, never an automatic grant. Elevated modes remain rejected
for configured runs.

The SDK submits each decision through the shared receipt dispatcher and settles
it without an event iterator. Manual replies while a policy is active are
rejected. Receipts and approval resolutions remain observable in `events()`;
queue saturation fails closed. Native rules, hooks and MCP can act without a
host approval request, so auto-deny provides no isolation for those actions.

## User preferences on configured runs

Configured runs accept ordinary service-tier, effort and display preferences.
Explicit model and effort requests override ordinary defaults and remain subject
to effective-selection checks. Claude effort caps that could lower a caller's
explicit effort refuse before launch. Missing native effort metadata remains
unknown. Claude disables agent teams and automatic main-model switching with a
per-run overlay; Codex retains its qualified fast-feature pins. See
[configuration screening](configuration-screening.md#ordinary-preferences-and-validation)
for Claude guarantee-field validation and the exact env allowlist.

Native permission rules, hooks, plugins and tool servers can act without a host
approval card. Ephemeral main-session history does not suppress memory, cache or
extension side effects. Service-tier preferences can use account credits; this
profile adds no spending cap. These changes do not qualify any new OS cell.

## Native tool selectors

Omit `native_tools` on configured runs and interactive `user_cli` sessions.
A nonempty selection fails before launch with `unsupported_setting` and the
`configured` reason. The native CLI manages its tools through the user's
configuration on these routes.
