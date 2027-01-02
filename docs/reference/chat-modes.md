# Chat modes

Check workspace consent, approval modes and runtime attestation.

## Workspace and modes

### Workspace consent

- Set `workspace_trusted=True` after your app has approved the workspace for this user.
- Without it, `open_session` raises `RunSettingError` before launch.
- The `user_cli` profile loads the provider's user configuration and applicable
  workspace configuration, including instruction files, hooks, MCP servers and plugins.
- The CLI can act with the access of the worker account and the selected mode.
- Launches disable telemetry and forward a fixed environment allowlist.
- Name any additional variables that hooks or servers need in `env_passthrough`, up to
  64 distinct names.
- [Interactive launch environment](../protocol/sessions.md#opening)

| `approval_mode` | Claude behavior | Codex behavior |
| --- | --- | --- |
| `ask` (default) | Ask the app when Claude requests a tool decision. Claude reports `default` or `manual`. | `workspace-write` with `on-request` and the `user` reviewer. In-workspace edits may proceed without approval. |
| `accept_edits` | Use Claude's `acceptEdits`. File changes Claude permits in this mode may proceed without a host approval. | Same mapping as `ask`. |
| `plan` | Use Claude's `plan`. A plan exit can ask the app to choose `ask` or `accept_edits` for the next turn. | `read-only` with `on-request` and the `user` reviewer. |
| `auto_review` (0.5.1+) | Use Claude's `auto` mode. | `workspace-write` with `on-request` and the `auto_review` reviewer. |
| `full_access` (0.5.1+) | Use Claude's `bypassPermissions`. | `danger-full-access` with `never` and the `user` reviewer. |

With the `haiku` model, Claude Code itself uses Sonnet while it plans, so a
`plan` turn is answered by Sonnet
([Claude Code model configuration](https://code.claude.com/docs/en/model-config)).
The library passes the mode and the model on unchanged.

Observed on 2026-12-18 with Codex 0.178.0 and Claude Code 2.1.351:

- Codex's `workspace-write` may permit writes to `/tmp`. The SDK excludes
  the inherited `$TMPDIR` as an implicit writable root.
- Claude's `acceptEdits` can auto-allow file commands such as `rm`, `mv`,
  `mkdir` and `touch` inside the working directory.
- Claude permission rules match the literal command.
- For example, `Bash(git diff:*)` does not match `git -C <path> diff`.
- A rule allowing `git diff` can allow file writes via `--output` and program execution
  via `diff.external` or `textconv`.
- Use the restricted `workspace_read` profile on macOS for Claude file reads without
  Bash.

See [inherited tool and permission settings](configured-run-behavior.md#check-your-own-allow-rules)
for settings shared with configured runs.

### Mode availability

- Version 0.5.0 supports the first three modes.
- For `auto_review` and `full_access`, check provider inventory for
  `interactive_auto_review` and `interactive_full_access`, respectively.
- The library adds no isolation in either elevated mode.
- Codex `auto_review` uses Codex's own `workspace-write` sandbox.
- Codex `full_access` disables Codex's sandbox.
- The app supplies any additional isolation it needs.
- [Live evidence](../evidence/interactive.md#interactive-release-evidence)

### Native trust

- Claude runs without a workspace trust dialog.
- Codex also checks its own trust configuration, using the workspace entry before the
  repository root.
- An explicitly untrusted workspace ends with `unsupported_setting` and reason
  `workspace_untrusted`.
- For an undecided workspace, get the user's consent before passing
  `trust_workspace=True`.
- A write-capable start can then record trust in Codex's user configuration.
- The core rechecks the native decision after opening the thread.

### Elevated mode checks

- The SDK refuses either elevated mode locally with `unsupported_setting` if the core
  handshake lacks `interactive_permission_modes`.
- The core returns the same error if it lacks evidence for the requested provider and
  mode.
- Where `full_access` is available, missing consent gives `permission_denied` with
  reason `unrestricted_ack_required`.
- The refusal appears in the terminal result for an open and in the command result for a
  switch.

### Claude startup attestation

- The core checks `current_permission_mode` in Claude's `initialize` response before the
  first prompt.
- A matching report is required on resume, reopen, or in an elevated mode.
- A fresh session in a legacy mode may proceed without that report.
- The core checks the workspace, mode, and native session ID against Claude's
  `system/init`.
- If Claude reports an effort that conflicts with the caller's explicit choice, the
  session fails attestation with `unsupported_setting`.

### Early init

- If the reader has observed `system/init` and attestation is still pending, the core
  blocks new prompt writes based on that state.
- The writer uses the reader's latest snapshot when deciding whether to start a write.
- An init emitted after that snapshot can race the write.
- If stdin has already accepted part of the prompt frame, the writer finishes the frame
  even if attestation fails in the meantime.
- On a mismatch, the core rejects the session and stops the CLI.
- A prompt or hooks can still run before the core detects the mismatch, even when the
  early mode matched.
- The core holds approvals until attestation and denies pending requests if attestation
  fails.

### Live startup timing

- In a live check on 2026-12-21 with Claude Code 2.1.353 and Haiku, Claude emitted no
  `system/init` before the first prompt, either with stdin idle or after the
  `initialize` control request.
- The check ran no inference.
- The early-init gate handles init defensively when it arrives early.
- Waiting for init before every first prompt would deadlock startup on the tested
  version.
- The version is test evidence only.
- The core checks the installed CLI's behavior at runtime.

### Mode switches

- Call `set_approval_mode(mode, *, acknowledge_unrestricted=False)` between turns.
- A successful switch reopens the CLI on the same native ID, ends process-scoped grants
  and repeats attestation.
- The core carries the resolved model and any explicit or reported effort to the new
  process.
- If the caller omits `effort` and Claude reports no value, the new process also lets
  Claude select its default.
- If the reopened session becomes ready before the `system/init` check, its state is
  `awaiting_attestation`.
- An unavailable mode or missing acknowledgement leaves the current provider in place.

### Codex attestation

- Codex reports `attested` before the first prompt.
- The check covers the legacy sandbox, explicit null permission profile, approval
  policy, reviewer, workspace, exact runtime roots and one local execution environment
  in the same workspace.
- Resume verifies locality with a metadata-only read on the same connection.
- In the successful live `ask` cold-resume check, Codex CLI 0.177.0 returned
  environments and the core verified locality with that read before sending a turn.
- Fake-CLI tests cover resumes that omit environments.
- A captured workspace mismatch on resume gives `permission_denied`.
- Policy and locality failures give `unsupported_setting`.
- Later settings drift stops turn starts and grants, declines approvals and interrupts
  the active turn.
- Actions Codex already started can still have effects.

Codex needs a saved thread and a reported effort to switch modes. Reopening
expires approval IDs and repeats workspace and permission checks.

### Auto-review cards

- In `auto_review`, Codex can send approval requests to the app.
- The usual preview rules apply to those requests.
- `ApprovalReviewStarted` and `ApprovalReviewCompleted` report Codex's own reviews.
- A completion can arrive on its own, and several reviews can refer to the same
  `call_id`.
- Only IDs from `ApprovalRequest` can be used with `reply()`.
- Codex review warnings appear as `SessionNotice` with reason `guardian_warning` and a
  message capped at 4096 UTF-8 bytes.

In `full_access`, the app can answer questions. If Codex requests an action
approval for the active turn, the core declines it and ends the session
with `unsupported_setting`.
