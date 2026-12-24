# Qualify live routes

Run signed-in provider checks after the fixture suites pass.

## Live checks

- Live checks confirm behavior that fake CLI cases already cover.
- The direct and sandboxed runners use macOS, outside CI, with the maintainer's signed-in Claude Code and Codex installs.
- Interactive checks can load the user's hooks, MCP servers and plugins.
- The direct and sandboxed runners pass additional controls.
- Live Claude Code checks select `--model haiku` explicitly.
- Live Codex checks use `gpt-6-luna` with low effort.
- Workspaces hold synthetic files only.
- The harness and the checks never write, move or delete anything in `~/.claude`, `~/.claude.json` or `~/.codex`; the CLIs write their own session stores.
- Evidence records versions, outcomes and counts, never transcripts, session or thread IDs, titles, file contents or anything from the user's configuration.

## Elevated sessions

The direct runner uses the default signed-in accounts and adds no isolation.
Codex auto review retains its native workspace-write sandbox.
A pass establishes an ephemeral file write and completed turn, with no containment evidence.

1. Build the candidate core.
2. Run the four elevated rows.

```sh
cargo build --locked --manifest-path core/Cargo.toml -p agent-subprocess-core
scripts/live-elevated-direct --holder <session>
```

See the [direct runner controls](../evidence/interactive.md#direct-elevated-checks)
before launching.

## Sandboxed campaign

1. Read the [campaign controls](../evidence/interactive.md#sandboxed-campaign).
2. Start the campaign, check status and finish after the checks.

```sh
scripts/live-run start --holder <session> [--launches 20] [--minutes 20]
scripts/live-run status
scripts/live-run finish --holder <session>
```

Each command accepts `--dry-run` (no CLI or writes) and `--help`.

⚠️ If launch stops, preserve the control record and scratch directory.
Follow the [stopped launch interlock](../evidence/interactive.md#stopped-launch-interlock).

## Choose a qualification procedure

| Route | Procedure and evidence |
| --- | --- |
| Interactive approvals | [Policy qualification](../evidence/approvals.md#interactive-approval-policy-qualification) |
| Codex file changes | [Live rows](../evidence/approvals.md#codex-file-change-scope) |
| Elevated interactive modes | [Direct checks](../evidence/interactive.md#direct-elevated-checks) |
| Sandboxed campaign | [Campaign](../evidence/interactive.md#sandboxed-campaign) |
| Stopped launch | [Interlock](../evidence/interactive.md#stopped-launch-interlock) |
| Workspace trust | [Qualification](../evidence/trust.md#workspace-trust-qualification) |
| Account source | [Authentication source](../evidence/accounts.md#authentication-source-qualification) |
| Installers | [macOS procedure](../evidence/accounts.md#macos-arm64-sdk-installer-qualification) |
| Model catalog | [Qualification](../evidence/output.md#model-catalog-qualification) |
| Structured output | [Persistent and resumed output](../evidence/output.md#persistent-and-resumed-structured-output) |
| Task reports | [Claude reports](../evidence/output.md#claude-task-report-qualification) |
| Run usage | [Qualification](../evidence/usage.md#run-usage-qualification) |
| Chat turn usage | [Qualification](../evidence/usage.md#interactive-turn-usage-qualification) |
| Turn limit | [Qualification](../evidence/usage.md#native-turn-limit-qualification) |
| Usage guard | [Qualification](../evidence/usage.md#subscription-usage-guard) |
| App tools | [Runs](../evidence/tools-and-images.md#claude-app-tools), [sessions](../evidence/tools-and-images.md#claude-app-tool-sessions) |
| Images | [Qualification](../evidence/tools-and-images.md#image-input-qualification) |

## Record evidence

Follow the route's receipt requirements. Keep unqualified rows closed until
their checks pass. Record the results in the corresponding evidence page.
