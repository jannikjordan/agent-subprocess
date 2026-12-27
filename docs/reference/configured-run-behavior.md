# Configured run behavior

Look up configured run results, inherited setup and startup refusals.

## Check your own allow rules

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

## Claude profiles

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

## Run accounting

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

More: [provider routes](usage.md#provider-run-accounting) ·
[run tags](usage.md#run-usage-and-tags)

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
[Configuration screening](../reference/configuration-screening.md#ordinary-preferences-and-validation)
describes how Claude guarantee fields are validated and lists the exact environment
allowlist.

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
| Codex on Windows without a usable `SystemDrive` variable | `unsupported_setting` [6] |

**[1]** The message is:

> Configured runs require workspace_trusted=True. Acknowledge the workspace and CLI setup before starting.

**[2]** The message is:

> Configured runs are unverified for this provider and OS. Use a worker with verified run_user_cli support and permissions="user_cli", workspace_trusted=True, session="ephemeral".

**[3]** Raised as `RunSettingError` before the transport is allocated. The message says
to omit `approval_policy` and answer approvals with `events()` and `reply()`. The manual
route still needs its own qualification.

**[4]** The SDK refuses before it writes the request. Upgrade the SDK and bundled core together.

A missing policy feature gives the exact message:

> The core does not support approval_policy. Upgrade the SDK and bundled core together.

**[5]** This also applies when no schema, reports or deltas were requested.

**[6]** Windows resolves the `ProgramData` folder, which holds Codex system settings, with this
variable. The library screens the folder Codex reads: set the variable in the application's
environment to the Windows drive, such as `C:`. Codex and Claude Code processes receive it.

## Features the core must announce

The core lists its features as bits in its first message ("hello").

| Request | Required bits |
| --- | --- |
| Ordinary configured run | `run_user_cli` |
| With `answer_deltas=True` | `run_user_cli` and `answer_deltas` |
| With `approval_policy` | also `approval_policy` |

- `interactive` is not required for a run, with or without deltas.
- Neither `run_user_cli` nor credit support can replace the policy bit.
- Without a policy, manual runs do not depend on the policy bit.

## Minimum CLI versions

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

## Model checks

- The model guard for managed settings files (C16) omits `--model` when an administrator
  sets the model. It refuses a conflicting choice before launch.
- The effective model is verified at `system/init`, after the prompt was sent.
- A bare lowercase alias such as `haiku` must match the reported `claude-haiku-...`
  family.
- A full model ID must match exactly.
- Decorated aliases and other unknown shapes fail. Identifier validation can reject a
  malformed request before launch.

## Metadata in `system/init`

- Tool and connector names are for information only. They are bounded strings and may
  contain spaces, dots and Unicode.
- Unused plugin, slash-command, agent and skill metadata does not change behavior.
  Neither do unknown extra members.
- An error about invalid metadata names the field, without its contents.
