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
cargo build --locked --manifest-path src/core/Cargo.toml -p agent-subprocess-core
tests/live/live-elevated-direct --holder <session>
```

See the [direct runner controls](../evidence/interactive.md#direct-elevated-checks)
before launching.

## Sandboxed campaign

1. Read the [campaign controls](../evidence/interactive.md#sandboxed-campaign).
2. Start the campaign, check status and finish after the checks.

```sh
tests/live/live-run start --holder <session> [--launches 20] [--minutes 20]
tests/live/live-run status
tests/live/live-run finish --holder <session>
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

## Local calls only

`tests/live/test_live_local_only.py` checks [local calls only](../reference/local-only.md)
with Haiku on a signed-in Linux or macOS host. It sends 13 prompts per host and needs a debug build of the core.
Each row prints one `local_only {json}` line without personal data.

```sh
AGENT_SUBPROCESS_LIVE_LOCAL_ONLY=<absolute claude> \
AGENT_SUBPROCESS_CORE_PATH=<absolute core> CLAUDE_CONFIG_DIR=<account folder> \
PYTHONPATH=src/sdks/python/src:tests/live python3 -m unittest -v test_live_local_only
```

- The account folder is used as it is. Every row compares hashes of its settings.
- No row signs in or signs a real login out.
- A test removes the transcripts, chat folders and claim files that it added, and fails if one stays.
  It names a claim file after its own chats, so a claim that another program added also fails it.
- Each row counts the empty-profile folders in `/tmp` that are new after it, and leaves them.
- `AGENT_SUBPROCESS_LIVE_LOCAL_ONLY_ROOT=1` adds the policy file row and the managed settings row.
- The policy file row writes a root file with `sudo -n` and removes it again. So does the managed
  settings row on Linux. On macOS that row uses the core's test hook instead.
- Use that switch only on a lab host with no policy folder and, on Linux, an empty `/etc/claude-code`.
  A row is skipped while another program that its file would reach runs.
- A test stopped with `SIGKILL` can leave them. Then remove
  `agent-subprocess/policy.toml` with its folder and the files in `/etc/claude-code` by hand.
- Processes and sockets are sampled, so one that lives shorter than the interval can be missed.
- Remote sessions of the account are not listed: that would need an account call.

## Record evidence

Follow the route's receipt requirements. Keep unqualified rows closed until
their checks pass. Record the results in the corresponding evidence page.

## Report timing qualification

### Timing requirements

- Use a local candidate build and the timing observer
  (`tests/sdks/python/_report_timing.py`).
- A public report must arrive before the core receives the final answer's completion.
- Codex must also complete an intermediate message with a different item ID first.
- Claude requires passing fresh ephemeral, fresh persistent and resume witnesses on the
  same OS before enabling any of the three routes.
- The debug fixture bypass (`AGENT_SUBPROCESS_CORE_TEST_FIXTURE_CLI`) never counts as
  live evidence.

### Timing observer

- The observer and public iterator share one run's sequence journal, protected by a
  cross-process lock.
- The proxy records completion before forwarding its native line.
- At public delivery call `_report_timing.record_delivery(log)`.
- After the run finishes, pass the journal and delivery observations to
  `verdict(provider, log, reports)`.
- For deltas, retain the associated native message ordinal and call `delta_verdict`.
- Use `precedes` for order checks.
- Diagnostic clock samples can tie, including across processes.
- Deadlines still bound timeliness.
- Raw timestamp-only evidence or observations from different runs give an inconclusive
  verdict and cannot qualify a cell.
- The legacy `read_log` clock samples remain available for diagnostic displays.

### Provider message boundaries

- For Claude, the observer associates deltas with the primary `message_start` ID and
  records completion only at `stream_event.event.type=message_stop`.
- An `assistant` record completes one content block.
- Thinking, text and tool blocks can share a message ID, so none of those snapshots ends
  the message.
- Missing start/stop events cannot qualify that message.
- Codex still completes at `item.completed`.
- On resume, the observer binds Claude init to the requested session ID.
- For every Claude report row, the final assistant snapshot's text must match the
  primary invocation's successful result.
- Its message ID must have a matching message start and stop before that result.
- This uses the official [streaming message
  flow](https://code.claude.com/docs/en/agent-sdk/streaming-output#message-flow).
- Checked December 16, 2026 with Claude Code 2.1.347, `claude --version` and `claude
  --help` (`--output-format stream-json`, `--include-partial-messages`).


## Delta timing qualification

- A future Claude cell qualifies separately for `prompt_only` on macOS, Linux and
  Windows, or `workspace_read` on macOS, each with a fresh ephemeral run, a fresh
  persistent run and a persistent resume.
- Use an unpublished candidate with only the tested evidence row enabled and the
  calibrated observer in `tests/sdks/python/_report_timing.py`.
- Require public native text before forwarding completion of that same answer message,
  matching authoritative text, timely success and a separate cancel after a delta.
- Commentary alone, snapshots alone or missing causal observations leave the cell off.
- Equal clock samples do not prevent qualification when journal order proves delivery.
- Receipts record observed ordering only.
- A fixture barrier proves the observer independently and does not qualify a live
  provider.
- [Public contract](../reference/results-and-events.md#answer-deltas)
