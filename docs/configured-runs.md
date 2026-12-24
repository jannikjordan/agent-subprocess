# Configured one-turn runs

Run one prompt with your own CLI setup: your settings, instructions, hooks,
plugins and tool servers. The default stays `permissions="prompt_only"`.

✅ yes · ❌ no · ⚠️ warning · 💡 tip

| On this page | |
| --- | --- |
| **Use it** | [Start a run](#start-a-configured-run) · [What you accept](#what-you-accept) · [Results](#results) |
| **Approve actions** | [Manual approvals](#manual-approvals) · [Automatic policies](#optional-approval-policies) |
| **Set options** | [Live text](#live-answer-text) · [Preferences](#user-preferences-on-configured-runs) · [Tools](#native-tool-selectors) |
| **Fix problems** | [Errors](#compatibility-and-refusals) · [Codex on Linux](#codex-sandbox-folders-on-linux) |
| **Look inside** | [Startup checks](#startup-checks-and-result-metadata) · [For maintainers](#for-maintainers) |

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

### What is enabled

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
at startup, see [errors](#compatibility-and-refusals).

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

### Codex needs its own workspace trust

Codex runs only in a workspace the CLI already trusts. `workspace_trusted=True`
does not create that trust. Set it up in Codex first.
([Issue #175](https://github.com/jannikjordan/agent-subprocess/issues/175))

An untrusted workspace returns `unsupported_setting` with the reason
`workspace_untrusted`. The message explains how to review the trust.

### Check your own allow rules

Observed on 2026-12-18 with Codex 0.178.0 and Claude Code 2.1.351:

**Codex** configuration can act outside the shell sandbox through:

- execpolicy rules
- MCP servers, such as a JavaScript REPL
- app connectors

`-c mcp_servers={}` does not turn servers off. It merges with the user's MCP
configuration, so their servers stay enabled.

**Claude** user allow rules can widen what runs without a card:

- In a standalone CLI call with `dontAsk`, they widened the `--allowedTools` list.
- Configured runs and interactive `ask` start Claude in host `manual` mode. Both
  use `user_cli` and inherit the user's allow rules.

⚠️ Review these rules before you rely on an approval policy.

### Claude profiles

- Claude Code picks the user's Anthropic profile for configured runs.
  [Claude Code authentication](https://code.claude.com/docs/en/authentication#anthropic-profiles-and-federation-credentials)
- The core does not open the files that select a profile. It passes on the
  allowlisted overrides for the profile name and config directory.
- The selected account must still pass the subscription and first-party checks.
- Restricted Claude runs look for profiles in a private, empty directory instead.
- ⚠️ The `workspace_read` tools can still read selector files inside the allowed
  workspace.

## Results

Read the final text from the `finished` result when you stream.

| Case | What you get |
| --- | --- |
| Turn ends without a final reply, for example after a tool action | `status="succeeded"`, `text=""` |
| Claude sends its final text | That text |
| Claude's stream omits the final text | The last final assistant message, nothing else |
| Unfinished or malformed answer | The run fails |
| Contradictory completion records | The run fails |

- `RunResult.actual_model` is the model that was observed.
- There are no separate result fields for account, route or service tier. The core
  checks account and route internally. Qualification receipts record what is
  observable.

### Run accounting

Runs can deliver optional `RunUsage` readings next to answers and approvals.

| Provider | How tokens are assigned to the run |
| --- | --- |
| Claude | By the confirmed session, a unique result ID and the prompt UUID |
| Codex | Each cumulative field minus an observed starting value |

<details>
<summary>Codex counting rules</summary>

- A thread proved to be fresh and empty starts at zero.
- Only notifications for the confirmed thread and turn count.
- An unknown starting value leaves that field unknown.
- A successful completion leaves provisional counts out of the success summary.
- Matching updates during the bounded close phase qualify fields with new evidence.
- Updates that go backwards cannot qualify any field.
- If the run later fails, it keeps the partial counts accepted so far.

</details>

The SDK adds your request tags to approval cards, resolutions and receipts. That
includes the value returned by `Session.reply()`.

More: [provider routes](providers.md#run-usage) ·
[run tags](session-contract.md#run-usage-and-tags)

## Manual approvals

Manual approval is the default. Omit `approval_policy` to use it.

```mermaid
sequenceDiagram
    participant App
    participant Core
    participant CLI
    CLI->>Core: wants to act
    Core->>App: ApprovalRequest (offered decisions)
    alt you answer in time
        App->>Core: run.reply(request_id, decision)
        Core-->>App: CommandResult (receipt)
    else no answer
        Core->>Core: deny, or interrupt the request
    end
    Core->>CLI: decision
    Core-->>App: ApprovalResolved
```

- Use `Client.start()` and iterate `run.events()`. `Client.run()` has no approval
  handler.
- The stream delivers `ApprovalRequest`, `ApprovalResolved` and `CommandResult`.
  Their `session_ref` equals the run's `run_id`.
- Show only the decisions offered on the card.
- You can await `run.reply()` inside the event loop. The receipt does not depend on
  reading further events, and it also appears on the stream.
- Grants that last beyond the turn and unverified native scopes are never offered.

### Timeouts and cancellation

| Setting or event | Effect |
| --- | --- |
| `approval_timeout_seconds` | Positive, finite, at most ten years. Default 30 seconds |
| Run deadline | Limits the whole run, including approvals and cleanup. It also caps the approval timeout |
| No reply | The core denies the request, or interrupts one it cannot deny directly |
| Control buffer full | Run fails with `consumer_stalled` |
| Cancellation | Ends waiting replies and gives one terminal result |

### Codex command cards

| Decision | Effect |
| --- | --- |
| `accept` | Permits the command |
| `decline` | Denies it. The turn continues |
| `cancel` | Ends the turn with a cancelled result |

- To refuse, choose `decline` when it is offered. If only `accept` and `cancel` are
  offered, use `cancel`. The shared refusal selector for chat uses the same order.
- Persistent grants are removed from the card.
- You can still review a complete card that lacks the native `environmentId`.
  Automatic policies keep their own scope checks.

<sub>Mapping checked against the generated App Server schema of the installed
0.178.0 and the
[native approval definitions](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/protocol/src/approvals.rs).</sub>

## Optional approval policies

A policy answers approval requests for you.

```mermaid
flowchart TD
    act["CLI wants to act"] --> asks{"Does it ask?"}
    asks -->|"no: own allow rule, hook, MCP"| runs["Runs without a card"]
    asks -->|yes| policy{"approval_policy"}
    policy -->|omitted| card["You get a card"]
    policy -->|auto_deny| deny["Refused"]
    policy -->|auto_approve| scope{"In the allowed<br>file scope?"}
    scope -->|yes| once["Granted once"]
    scope -->|no| deny
```

| `approval_policy` | Use it when | Requests are |
| --- | --- | --- |
| omitted | A person can answer | Shown as cards |
| `"auto_deny"` | Nobody answers and nothing may be approved | Always refused |
| `"auto_approve"` | The run should change files in the workspace | Granted only for the file scope below |

- ⚠️ A policy covers only requests the CLI forwards. Rules, hooks and MCP servers can
  act without asking. `auto_deny` gives no isolation from those actions.
- A policy does not bypass workspace consent or the ephemeral-only rule. Schemas,
  reports and unqualified live text stay refused.
- While a policy is active, manual replies are rejected.
- You do not need to read events. Receipts and resolutions still appear in
  `events()`. A full queue ends the run with an error.
- Elevated modes stay rejected for configured runs.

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

### Approve file changes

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

| Request | Claude | Codex |
| --- | --- | --- |
| Read a workspace file | ✅ `Read` | ❌ patches only |
| Create a file in an existing folder | ✅ `Write` | ✅ |
| Create a file in a new folder | ❌ | ✅ |
| Edit an existing file | ✅ `Write`, `Edit` | ✅ |
| Delete or move a file | ❌ | ❌ |
| Shell command | ❌ | ❌ |
| Network request | ❌ | ❌ |
| Path outside the workspace | ❌ | ❌ |
| Change in a [protected folder](#protected-folders) | ❌ | ❌ |

#### Protected folders

`auto_approve` never changes a file below these folders:

```text
.git   .agents   .codex   .aws   .claude
```

- The rule applies in any letter case, at any depth, and even if the folder does not
  exist yet.
- Claude applies it to `Write` and `Edit` since 0.14.1. `Read` stays granted.
- Changes to `.gitignore`, `.gitattributes` and `.github/` stay granted.
- A workspace that itself lies below such a folder works normally, for example
  `.claude/worktrees/x`.
- 💡 To let a run change these files, omit `approval_policy` and answer the cards with
  `events()` and `reply()`.

⚠️ The rule goes by folder name. It does **not** protect:

- **A Git directory with another name:** a bare repository, a `--separate-git-dir`
  folder in the workspace, or a workspace that is itself a `.git` folder. In the last
  case `hooks/` lies at the root.
- **Some Windows short names on Linux:** forms other than `NAME~number`, with the
  full folder name.
- **Other files that run later:** build scripts, `package.json`, `.husky/` or CI files.

#### Claude scope

Only `Read`, `Write` and `Edit` can be granted, each for one use. Requirements:

- The input has only the documented fields.
- The path is absolute, native and points to a regular file in the canonical workspace.
- `Write` creates a file only in a workspace directory that exists.

Everything else is refused:

- **Tools:** every other forwarded tool, including Bash, WebFetch, NotebookEdit and MCP.
- **Requests:** questions, plan exits, and unknown request or input fields.
- **Paths:** relative paths, symlink targets, targets that are not regular files and
  protected targets.
- **Hard links:** changes to files with several names.
- **Windows path forms:** namespaces, alternate data streams, reserved device names,
  names ending in a dot or space, and other unqualified forms.
- **Look-alike names:** a new file that some file system treats as an absent screened
  configuration file. Example: `CONFIG.TOML` for `config.toml`. This applies on every OS.

Known outer metadata is ignored. A blocked path must resolve to the input's target.
The reply returns the original input and grants one use. It never adds permission
rules or forwards permission suggestions.

⚠️ Keep the workspace trusted and stable:

- The checks cover file type, identity, link count and protected sources. They refuse
  these exclusions even if nothing changes in the workspace.
- The CLI reopens the file after the last check. That gap is not atomic, so there is no
  isolation from other processes that change files.
- Tools your own setup already allows run without a card. The policy never sees them.
- Inherited hooks and plugins are outside this boundary too.

#### Codex scope

Codex asks for a whole patch. The policy accepts it completely and once, or not at all.

- ✅ **Granted:** new files, also in new folders, and edits of existing files inside the
  workspace. At most 256 changes per patch.
- ❌ **Refused**, when Codex asks:
  - shell commands and network requests
  - deletes and moves
  - paths outside the workspace and links
  - files with several names and read-only files
  - the [protected folders](#protected-folders)
  - configuration files the run was checked against

A refusal does not end the run. The exception is a network request for which Codex
offers only `cancel`. The
[session contract](session-contract.md#optional-approval-policies) lists every rule.

💡 Many Codex models write files with shell commands, and those requests stay refused.
Tell the model in the prompt to use `apply_patch`. Keep manual approvals for runs that
need a shell.

⚠️ Limits:

- The policy sees only what Codex asks for. Commands that Codex or the user's rules
  allow, hooks and MCP servers act without a card.
- The [folder name limits](#protected-folders) apply here too. Build scripts, CI files
  and Git directories with another name stay in scope.
- If a write fails, Codex applies the whole patch again **without its own sandbox**,
  under the same `accept`. The core refuses read-only targets for that reason.
- A write that fails for another reason, such as a full disk, can still apply an edit
  twice.
- A change by another process between the last check and the write is not detected. Keep
  the workspace trusted and stable.

#### How the core decides

- The core decides which requests a policy may answer. It uses the same evaluator and
  scope checks as chat.
- It keeps the native evidence until the decision is submitted. The Claude file tools use
  this shared contract too.
- Without proof of the execution or file effect, it removes all positive choices.
- The Python SDK picks only a one-use choice the core qualified, or an offered refusal.
  It settles each decision through the shared receipt dispatcher, with or without an
  event iterator.

### Versions for policies

| Policy | Tested with | Date |
| --- | --- | --- |
| `auto_deny` | Claude Code 2.1.348, codex-cli 0.178.0 | 2026-12-16 |
| Claude `auto_approve` | Claude Code 2.1.351, Haiku | 2026-12-17 |
| Codex `auto_approve` | codex-cli 0.180.0 ([evidence](verification.md#codex-file-change-scope)) | 2026-12-24 |

⚠️ Update the Python SDK and a separately installed core together. The feature check
knows only the SDK's own table.

| Combination | What happens with `auto_approve` |
| --- | --- |
| Claude, core older than 0.8.0 | Refused. Claude `auto_approve` needs the 0.8.0 core |
| Claude, 0.8.0 SDK with 0.7.0 core | The check can say available and preflight passes. Then the core refuses |
| Codex, newer SDK with older core | The core refuses the run |
| Codex, older SDK | `RunSettingError`, whatever the core supports |

When the core refuses, `Client.run()` and `Session.wait()` return a `RunResult` with
`status == "failed"` and `error.code == "unsupported_setting"`.

Interactive sessions follow the same refusal rules. They are qualified separately per
provider and OS. [Session approval policies](session-contract.md#optional-approval-policies)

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

## User preferences on configured runs

| Preference | Behavior |
| --- | --- |
| Service tier, effort, display | Accepted from the user's setup |
| Explicit model or effort in the request | Overrides ordinary defaults. The effective choice is still checked |
| Claude effort cap that could lower your explicit effort | Refused before launch |
| Missing native effort metadata | Stays unknown |
| Claude agent teams, automatic main-model switching | Turned off for this run by an overlay |
| Codex fast features | Keep their qualified pins |

⚠️ Service-tier preferences can use account credits. This profile adds no spending cap.

These preferences do not enable a feature on any further OS.
[Configuration screening](configuration-screening.md#ordinary-preferences-and-validation)
describes how Claude guarantee fields are validated and lists the exact environment
allowlist.

## Native tool selectors

Omit `native_tools` on configured runs and interactive `user_cli` sessions. The CLI
manages its tools through the user's configuration there.

A nonempty selection fails before launch with `unsupported_setting` and the reason
`configured`.

## Compatibility and refusals

Catch `RunSettingError` around `Client.run()` or the `async with client.start(...)`
block.

| Problem | Error |
| --- | --- |
| `workspace_trusted=True` is missing | `invalid_request` [1] |
| Provider and OS are not qualified | `unsupported_setting` [2] |
| Policy is not qualified | `unsupported_setting` [3] |
| Core lacks a required feature | `core_error` [4] |
| Earlier SDK sends a bare `permissions="user_cli"` | `invalid_request` [5] |
| Invalid event-window bounds or missing members | `invalid_request`, before the CLI starts |

**[1]** The message is:

> Configured runs require workspace_trusted=True. Acknowledge the workspace and CLI setup before starting.

**[2]** The message is:

> Configured runs are unverified for this provider and OS. Use a worker with verified run_user_cli support and permissions="user_cli", workspace_trusted=True, session="ephemeral".

**[3]** Raised as `RunSettingError` before the transport is allocated. The message says
to omit `approval_policy` and answer approvals with `events()` and `reply()`. The manual
route still needs its own qualification.

**[4]** The SDK refuses before it writes the request. A missing policy feature gives the
remedy `Upgrade the SDK and bundled core together.`

**[5]** This also applies when no schema, reports or deltas were requested.

### Features the core must announce

The core lists its features as bits in its first message ("hello").

| Request | Required bits |
| --- | --- |
| Ordinary configured run | `run_user_cli` |
| With `answer_deltas=True` | `run_user_cli` and `answer_deltas` |
| With `approval_policy` | also `approval_policy` |

- `interactive` is not required for a run, with or without deltas.
- Neither `run_user_cli` nor credit support can replace the policy bit.
- Without a policy, manual runs do not depend on the policy bit.

### Minimum CLI versions

| CLI | Minimum stable version |
| --- | --- |
| Claude Code | 2.1.348 |
| Codex CLI | 0.178.0 |

- The help output and minimum version are checked separately from chat.
- An executable you name explicitly fails if it is incompatible. There is no fallback.
- Automatic discovery can choose a later compatible installation.
- Inventory keeps the executable and version of the base installation. A configured
  failure never borrows evidence from a chat candidate.

## Codex sandbox folders on Linux

While a command runs, Codex's sandbox creates these empty folders where they are missing:

```text
.git   .agents   .codex   .aws
```

They appear in every folder Codex may write to. That includes the workspace and, by
default, `/tmp`. A configured Codex run accepts their appearance. Two limits remain:

**⚠️ Runs at the same time.** The run can end with `unsupported_setting` ("configuration
changed") in these cases:

- A Codex run starts while another Codex command has the folders there, and they
  disappear.
- They appear or disappear during a Claude run.

Do not run them at the same time in one workspace, or in workspaces below a shared
writable folder.

**⚠️ Stopped runs.** A cancelled, timed out or killed run can leave the empty folders
behind. When no Codex command is running there, remove them:

```sh
rmdir .git .agents .codex .aws
```

`rmdir` removes the empty ones and refuses any folder with content.

## Startup checks and result metadata

Claude's output is held back until the core has verified the session.

```mermaid
sequenceDiagram
    participant Core
    participant Claude
    Core->>Claude: initialize
    Claude-->>Core: confirms manual mode
    Core->>Claude: prompt
    Claude-->>Core: system/init
    Note over Core: Check model, account source,<br>workspace and writer
    alt checks pass
        Core->>Core: release answers, cards and results
    else mismatch
        Core->>Claude: interrupt the turn
        Core->>Core: return the typed failure
    end
```

- Until the checks pass, the core holds back deltas, snapshots, tool cards and results.
- The startup/control deadline limits the wait.
- A CLI that sends `system/init` before the prompt also works.
- Tool-use frames and user frames with tool results wait in the same bounded queue, in
  order. Only system and control traffic bypasses the check. A full queue ends the run
  with an error.

### Model checks

- The model guard for managed settings files (C16) omits `--model` when an administrator
  sets the model. It refuses a conflicting choice before launch.
- The effective model is verified at `system/init`, after the prompt was sent.
- A bare lowercase alias such as `haiku` must match the reported `claude-haiku-...`
  family.
- A full model ID must match exactly.
- Decorated aliases and other unknown shapes fail. Identifier validation can reject a
  malformed request before launch.

### Metadata in `system/init`

- Tool and connector names are for information only. They are bounded strings and may
  contain spaces, dots and Unicode.
- Unused plugin, slash-command, agent and skill metadata does not change behavior.
  Neither do unknown extra members.
- An error about invalid metadata names the field, without its contents.

## For maintainers

### Enable a feature

`protocol/run-evidence.json` holds one row per provider, OS and feature. To enable a row:

1. Set both `status="PASS"` and `enabled=true`.
2. Regenerate the protocol tables.

- A configured `answer_deltas` row also needs an enabled `run_user_cli` row for the same
  provider and OS.
- All six configured delta rows passed native timing and gate C checks.
- An ordinary snapshot qualification does not qualify deltas.
- Synthetic evidence in tests does not qualify a real account or host.

See [provider verification](providers.md) and [the session contract](session-contract.md).

### Native delta qualification

A test must prove that text reaches the app before the CLI has finished the answer.

**With fake CLIs.** Run `configured_deltas_public_python_native_barrier` in the core test
suite. `AGENT_SUBPROCESS_TEST_PYTHON` can select the Python interpreter.

- The candidate core's typed fixture runs the public Python SDK against fake native
  providers through a byte relay.
- Public iteration records each delta in the causal journal before it releases that
  item's completion.
- Both providers must agree with the snapshot, finish within the deadline, and cancel
  separately after a delta.
- Python tests also check the four combinations of hello bits and the return of credit.

**With real CLIs.** Real qualification reuses the causal observer in
`sdks/python/tests/_report_timing.py`. Its journal compares public delivery with the
native completion of the same answer item, on one monotonic clock.

These do **not** prove native streaming:

- clock samples alone
- tied observations
- commentary alone
- a snapshot that arrives after completion

Gate C must repeat the public Python timing and cancel checks on each candidate before
its row is enabled.

### Reproducing mixed-version checks

```sh
PYTHONPATH=sdks/python/src:sdks/python/tests python3 -m unittest test_configured_versions -v
```

`sdks/python/tests/test_configured_versions.py` accepts external frozen artifacts:

| Variable | Points to |
| --- | --- |
| `AGENT_SUBPROCESS_FROZEN_060_SDK` | `sdks/python/src` extracted from v0.6.0, with its `pyproject.toml` next to it |
| `AGENT_SUBPROCESS_PRIOR_CORE` | The native core binary built from v0.6.0 |
| `AGENT_SUBPROCESS_CORE_PATH` | The candidate core binary under test |
| `AGENT_SUBPROCESS_FAKE_CLI`, `AGENT_SUBPROCESS_FAKE_CORE` | Optional prebuilt fake binaries |

- Tests that need an artifact are skipped if its variable is unset. The skip names the
  variable.
- An invalid path fails.
- The raw-wire and scripted missing-bit checks need no frozen artifacts.
- Artifacts stay outside the repository. No account or live provider is used.

<details>
<summary>What the checks cover</summary>

- The frozen SDK runs in a separate interpreter against the candidate. This includes clean
  execution, inventory and missing-consent refusals for both providers.
- The current Python SDK runs against the actual prior core and against scripted missing
  capabilities.
- Refusals must start no provider.
- Handshakes with a missing capability must leave the core's stdin untouched.

</details>

### Wire behavior

- Raw-wire callers keep stdin open until the terminal result. Closing it during startup
  cancels the run, like an explicit cancel frame.
- Replies and immediate startup cancellation use the bounded control reader.
- Streamed events keep the same run identity on either launch route.
- Protected control traffic has its own queue allowance. All 128 ordinary event slots
  stay available.
- Excluded schemas, reports and unqualified deltas use the shared refusal rules for each
  feature. These include the required build names and exact remedies.
- Workspace consent is checked before feature payloads are read.
- Cancelling while terminal control traffic is backed up uses the shared counted drain. It
  leaves discarded controls and configured deltas out of delivery. One `events_discarded`
  notice reports them, with core and SDK counts.
