# Configured run approvals

Choose a policy and check the exact scope of automatic approvals.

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

## Timeouts and cancellation

| Setting or event | Effect |
| --- | --- |
| `approval_timeout_seconds` | Positive, finite, at most ten years. Default 30 seconds |
| Run deadline | Limits the whole run, including approvals and cleanup. It also caps the approval timeout |
| No reply | The core denies the request, or interrupts one it cannot deny directly |
| Control buffer full | Run fails with `consumer_stalled` |
| Cancellation | Ends waiting replies and gives one terminal result |

## Codex command cards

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

## Approve file changes

See the [examples for both policies](../guides/configured-runs.md#deny-everything).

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

### Protected folders

`auto_approve` refuses requests to change a file below these folders inside the workspace.
Actions that run without a card fall outside this policy.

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

### Claude scope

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

- Known outer metadata is ignored.
- A blocked path must resolve to the input's target.
- The reply returns original input and grants one use.
- It never adds permission rules or forwards permission suggestions.

⚠️ Keep the workspace trusted and stable:

- The checks cover file type, identity, link count and protected sources. They refuse
  these exclusions even if nothing changes in the workspace.
- The CLI reopens the file after the last check. That gap is not atomic, so there is no
  isolation from other processes that change files.
- Tools your own setup already allows run without a card. The policy never sees them.
- Inherited hooks and plugins are outside this boundary too.

### Codex scope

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
[session contract](../session-contract.md#optional-approval-policies) lists every rule.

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

### How the core decides

- The core decides which requests a policy may answer. It uses the same evaluator and
  scope checks as chat.
- It keeps the native evidence until the decision is submitted. The Claude file tools use
  this shared contract too.
- Without proof of the execution or file effect, it removes all positive choices.
- The Python SDK picks only a one-use choice the core qualified, or an offered refusal.
  It settles each decision through the shared receipt dispatcher, with or without an
  event iterator.

See [policy qualification and version checks](../maintain/configured-run-checks.md#versions-for-policies).
