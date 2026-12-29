# Approval policies and file scope

Choose a policy and check the exact scope of automatic approvals.

## Manual approvals

Omit `approval_policy` for manual approvals.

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


| `approval_policy` | Use it when | Requests are |
| --- | --- | --- |
| omitted | A person can answer | Shown as cards |
| `"auto_deny"` | Nobody answers and nothing may be approved | Always refused |
| `"auto_approve"` | The run should change files in the workspace | Granted only for the file scope below |

- ⚠️ A policy covers only requests the CLI forwards. Native allow rules, preauthorized tools, hooks and MCP servers can
  act without asking. Manual approvals and `auto_deny` give no isolation from those actions.
- A policy does not bypass workspace consent or the ephemeral-only rule. Schemas,
  reports and unqualified live text stay refused.
- While a policy is active, manual replies are rejected.
- You do not need to read events. Receipts and resolutions still appear in
  `events()`. A full queue ends the run with an error.

### Policy availability

Both request types accept keyword-only `approval_policy=None`, `"auto_approve"` or `"auto_deny"`.

| Operation | Qualified policies for both providers on macOS, Linux and Windows |
| --- | --- |
| Configured ephemeral run | `auto_deny`, `auto_approve` |
| Ephemeral chat in `ask` mode | `auto_deny` |

Claude configured `auto_approve` was qualified with Claude Code 2.1.351 and Haiku.
Configured policies also require a qualified manual route.

### Unavailable policies

Disabled-cell errors and `ProviderInfo.feature_status()` use the same provider and OS
cell:

> auto_approve is unavailable for configured {provider} runs on {os}: {qualified_reason}. Omit approval_policy and handle approvals with events() and reply(), or use approval_policy="auto_deny" on a qualified worker.

OS labels are `macOS`, `Linux` and `Windows`. A disabled Codex cell reports `file-change scope qualification incomplete`.

The [feature table](support-table.md#feature-support) shows the open cells per OS. A disabled cell raises `SessionError` at chat open or `RunSettingError` at run entry with `unsupported_setting`. The core decides this before the SDK sends the request, so no provider CLI starts.

Run requests accept `approval_timeout_seconds=None` or a positive finite override, with or without a policy.

The `approval_policy` hello bit declares vocabulary, not qualification or permission.

### Qualification rules

Qualification is separate for each operation, provider, OS, approval mode, retention and policy value. Policies require `ask`, `accept_edits` or `plan`.

Opening an elevated mode with a policy, or switching an active policy into `auto_review` or `full_access`, is refused. No fallback removes the policy. Configured runs refuse elevated modes.

### Preflight example

Check availability before showing a policy option. This example keeps manual
approvals until the selected policy cell has evidence:

```python
checks = provider.feature_status(operation="interactive", approval_mode="ask", session="ephemeral")
auto_deny = next(item for item in checks if item.name == "auto_deny")
request = SessionRequest(
    "codex", workspace, workspace_trusted=True, approval_mode="ask", session="ephemeral",
    approval_timeout_seconds=30,
    approval_policy="auto_deny" if auto_deny.available else None,
)
```

### Automatic refusal

With `auto_deny`, the app still receives `approval_request`, `approval_resolved` and the reply's `command_result`. A `deny` or `decline` lets the turn continue.

When `cancel` is the only refusal, it interrupts the turn and the session can accept the next prompt. Without a refusal choice, the adapter sends its native denial without publishing a card.

Auto-deny and ineligible auto-approve choose offered `deny`, then `decline`, then `cancel`. Without an offered safe refusal, the core uses native denial or interrupts the exact turn under the existing control timeout, even without a chat approval timer.

A card without an offered decision cancels the run or interrupts the chat turn. A missing or rejected SDK policy reply cancels the exchange.

Pending IDs are invalidated when their action changes or the turn stops.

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
- The reply returns original input and grants one use. Lasting grants receive refusal.
- It never adds permission rules or forwards permission suggestions.

⚠️ Keep the workspace trusted and stable:

- The checks cover file type, identity, link count and protected sources. They refuse
  these exclusions even if nothing changes in the workspace.
- The CLI reopens the file after the last check. That gap is not atomic, so there is no
  isolation from other processes that change files.
- Inherited plugins are also outside this boundary.

### Codex scope

Codex `auto_approve` in configured runs covers one-use `accept` for a patch that
only adds files or edits existing ones. One other change, such as a delete or a move,
refuses the whole patch, and so does each of these:

- a request, item or change with an unknown field, a `reason` or a `grantRoot`;
- a location that is null, given for some changes only, or not the shown path in
  the `local` environment;
- a patch that Codex reported again after it started the item;
- more than 256 changes;
- a path outside the canonical workspace, not in its exact canonical spelling,
  through a link, or with a character Codex could not decode;
- an added file that exists already (missing parent folders are fine), or whose
  nearest existing folder is read-only (macOS and Linux);
- an edited file that is missing, not regular, read-only or has several links;
- a `.git`, `.agents`, `.codex`, `.aws` or `.claude` component below the workspace
  root, or a configuration file the run was screened against, also under another
  spelling that some file system treats as the same name.

The paths are checked when the card is made, when the reply arrives and right before the native write.

- Codex repeats a failed patch without its own sandbox under the same `accept`. These scope checks define the boundary.
- A write that fails for another reason, such as a full disk, can apply an edit twice.
- Concurrent changes between the last check and the write are undetected. Keep the workspace trusted and stable.
- The [folder name limits](#protected-folders) apply here too. Build scripts, CI files and Git directories with another name stay in scope.
- A refusal does not end the run except a network request for which Codex offers only `cancel`.
- Many Codex models write with shell commands. Tell the model to use `apply_patch`. Keep manual approvals for runs that need a shell.

### Command refusals

- A request for a command or for network access is never granted.
- Codex accepts `decline` for a command even when it offers only `accept` and `cancel`.
- Under `auto_approve` the core therefore adds `decline` to command cards, also when the
  command is too long to show, and one refused command does not end the run.
- Complete network requests, manual cards and `auto_deny` keep the choices Codex offers.

### Decision enforcement

For a qualified policy, the SDK submits one ordinary reply. It consumes receipts through the shared dispatcher without a public iterator.

The core never creates a positive reply on its own. It rechecks the offered decision, frozen policy, unchanged action and scope at the native write boundary.

A positive automatic reply requires a complete current local preview, an offered refusal and
a one-use choice. Rust retains the native frame and typed evidence bound to the operation
instance, provider generation, thread, turn, request, item and action revision.

Without proof of execution or file effects, the core removes all positive choices. The same evaluator filters public choices,
validates SDK replies and authorizes the final native write.

Python selects an offered one-use choice or refusal without interpreting tools, commands or paths.

See [policy qualification and version checks](../maintain/configured-run-checks.md#versions-for-policies).
