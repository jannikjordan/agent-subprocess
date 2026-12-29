# Configured adapters

Configured one-turn adapter startup and settlement checks.

## Private Claude configured adapter

- Configured one-shot runs are enabled on macOS, Linux and Windows.
- The private adapter tests use auth status for subscription and first-party account
  checks, followed by a correlated initialize response before sending the prompt.
- Claude Code 2.1.353 emitted no `system/init` before the first user frame in the live
  check.
- The core also accepts early `system/init`.
- It withholds answer deltas, snapshots, tool cards and results until init and writer
  verification pass.
- A mismatch interrupts the native turn and fails before publishing its answers.
- The existing control deadline bounds this wait.
- [Chat modes](../reference/chat-modes.md#workspace-and-modes) describes the early-init prompt gate and its timing limits.
- The init must report the expected model, workspace, manual mode, session ID, tool and
  MCP arrays, and `apiKeySource="none"`.
- Missing or contradictory startup data refuses the run.
- The same checks apply to later init and mode reports.

### Claude profile discovery

- The installed CLI resolves Anthropic profiles in configured runs.
- The core leaves the selector files unopened.
- Configured runs with Anthropic profile selectors passed live on macOS.
- For restricted runs the core directs Claude Code's automatic profile discovery to a
  private, empty directory.
- The usual subscription store remains available.
- The `workspace_read` tools can read profile files within the allowed workspace.
- The core removes the private run directory after provider cleanup.
- A hard abort or watchdog kill can leave an `agent-subprocess-claude-profiles-*`
  directory in `/private/tmp` or `/private/var/tmp` on macOS, `/tmp`, `/var/tmp` or
  `/dev/shm` on Linux, or `%LOCALAPPDATA%\Temp` on Windows.
- Debug cores can also use validated `TMPDIR`, `TEMP` or `TMP` paths.
- Apart from the core's ownership marker, it holds only files written by that restricted
  Claude run.
- You can delete the directory once the run's processes have exited.
- [Claude Code environment variables](https://code.claude.com/docs/en/env-vars)

### Claude managed model policy

- The file-managed model guard reads `model` from the system `managed-settings.json`,
  then visible `*.json` fragments in `managed-settings.d` in alphabetical order.
- A later model replaces an earlier one.
- A matching or omitted caller selection leaves `--model` absent; a different caller
  selection refuses before any CLI launch.
- A bare lowercase caller alias can match a canonical managed ID from the same model
  family.
- Init attestation uses that same family matcher; full requested IDs must match exactly.
- Other managed keys, including model environment variables, model lists and overrides,
  are left to Claude and can cause an effective-model mismatch refusal.
- [Managed file locations and
  fragments](https://code.claude.com/docs/en/managed-settings)

### Managed policy limits

- This guard does not read server-managed settings, macOS MDM preferences or Windows
  registry policy.
- A caller `--model` can override model choices from those sources.
- The guard therefore does not promise authority preservation for those sources.
- Windows uses the Program Files known folder, never the legacy ProgramData path.
- File and fragment membership changes stop the operation; these checks are
  observations, not an atomic filesystem snapshot.

### Usage and billing

- Account-authorized credits and overage can be consumed during a turn.
- Native quota failures are reported without a library retry, prompt replay, account
  switch or billing action.
- Cancellation cannot undo already authorized charges.
- These private tests qualify no public evidence cell and make no live account,
  retention, platform or native-delta claim.

## Private Codex configured adapter

- Configured one-shot runs are enabled on macOS, Linux and Windows.
- The Codex adapter requires Codex CLI 0.178.0 or newer and launches `app-server
  --listen stdio:// --strict-config` with the stage-A qualified `-c` pins (routing,
  telemetry, remote control, model discovery, fast modes and both permission-request
  features off), without `--profile`.
- Screening is rechecked immediately before the App Server starts.
- On one connection it requires the experimental API, a subscription account from
  `account/read`, requirements that leave approval scopes visible, existing native trust
  (read before and after the thread opens) and the shared store and SQLite containment.

### Thread attestation

- The guarded `thread/start` omits cwd and asks for an ephemeral read-only thread with
  on-request user review.
- The reply must report the canonical cwd and roots, exactly `readOnly` with
  `networkAccess=false`, no permission profile, provider `openai`, a null or bounded
  native service tier, the requested model and effort, well-formed instruction sources,
  an ephemeral thread with a null path and one local environment.
- Any failure ends the run before the prompt.
- An `account/updated` report other than the proven mode and plan, or a completed login,
  fails the run like settings drift: pending approvals are denied and an active turn is
  interrupted.

### Turn approvals

- The single turn forwards only command and file approvals with turn-only choices;
  questions, permission requests, elicitations and unknown requests are refused
  natively.

### Final answer

- The answer is the one final assistant item of the acknowledged turn under the same
  rule as exec, published once after a successful `turn/completed`.
- The ended turn keeps that authority until stdout ends: another outcome or a changed or
  new assistant item fails the run, and a request after stdin closed fails it too.
- Account and settings reports keep their checks after stdin closes.

### Close and settlement

- Codex has up to 15 seconds to reach stdout EOF, exit and settle descendants.
  The session allows 20 seconds for close, including time to publish the verdict.
  The run deadline and cancellation still apply.
- If a configured Codex run has already failed when closing starts,
  Codex gets two seconds.
- A failed turn is classified from `codexErrorInfo`, a final `error` notification
  (retried ones are ignored) or its message, so limits report `quota_exceeded` without
  provider text.
- Success requires an affirmative verdict covering stdout EOF, zero exit and settled
  descendants within the one-turn close budget.
- Native deltas stay off for ordinary configured Codex runs.
- [Close diagnostics](../evidence/usage.md#configured-codex-close-diagnostic)

### Claude close checks

- Claude keeps a two-second exit and settlement allowance after its stdout drain,
  capped by the run deadline.
- If stdout EOF arrives after a validated successful turn but before the close request,
  the run still waits for the exit verdict.
- A nonzero exit within the bound reports `provider_error`.

- Configured one-turn runs for Claude and Codex implement the public wire and manual
  approval API on macOS, Linux and Windows, including native deltas and auto-deny.
- Claude auto-approve enables the bounded file-tool scope, Codex auto-approve new files
  and edits inside the workspace.
- See [configured runs](../guides/configured-runs.md) for consent and discovery,
  [approvals](../reference/auto-approve-scope.md#manual-approvals) for receipts and
  [refusals](../reference/configured-run-behavior.md#compatibility-and-refusals) for remedies.

## Configured preference screening

The [configuration screening contract](../reference/configuration-screening.md#ordinary-preferences-and-validation)
records Darwin system paths, Claude structural validation, effort-cap refusals,
run-time team/model-switch overrides and Codex native tier preferences.
These mappings need installed-version live qualification before enabling an OS
cell. Offline fixtures do not establish native override effectiveness.

Automatic approval scope is evaluated only in Rust using retained native
evidence. Missing proof leaves individual requests ineligible even when their
provider's policy cell is qualified. See the
[approval policy contract](../reference/auto-approve-scope.md#optional-approval-policies).
