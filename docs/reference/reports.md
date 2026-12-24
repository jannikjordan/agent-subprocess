# Reports

Request and display model-reported milestones.

## Task reports

```python
from agent_subprocess import ReportSpec, ReportType

reports = ReportSpec((ReportType("checks_finished", {"passed": "boolean"}),))
```

Pass `reports` to `RunRequest`. A `report` event carries `TaskReport(name, fields)` in its `report` field.

- Field values are `str`, `bool`, `int` for integral numbers or `decimal.Decimal` for
  fractions.
- The types snapshot their input when constructed.
- Request, event and report reprs omit the payloads.
- Each report is a claim by the model, so display it as unverified and never act on it
  without your own check.
- Reports drop with other live events when a queue overflows; the result stays
  authoritative.
- Excluded selections raise `RunSettingError` at operation entry. See [preflight](structured-output.md#structured-output).
- Codex reports are verified only on fresh ephemeral `prompt_only` runs on macOS, Linux
  x64 and Windows 11.
- Claude reports are supported on macOS for fresh ephemeral, fresh persistent and
  resumed `prompt_only` runs.
- Linux and Windows await live qualification.
- [Provider evidence](#provider-report-support) and [inventory
  exception](discovery-and-versions.md#list-providers-and-usage).
- [Wire rules](../protocol/structured-output.md#task-reports)

## Provider report support

- On December 15, 2026, fresh ephemeral `prompt_only` Codex runs passed on Apple Silicon
  macOS and Linux x64 (Debian 13) with codex-cli 0.177.4 (`gpt-6-luna`, low effort), and
  on December 16, 2026 on Windows 11 with the same version.
- On December 21, 2026, Claude Code 2.1.353 (`haiku`) passed fresh ephemeral, fresh
  persistent and resume `prompt_only` runs on Apple Silicon macOS, so those three routes
  are enabled.
- Every other route returns `unsupported_setting` for `reports` before any CLI starts.
- Linux and Windows Claude reports await qualification in
  [#142](https://github.com/jannikjordan/agent-subprocess/issues/142).
- With Claude Code 2.1.347 (`haiku`), the fresh ephemeral run did not emit the
  instructed report line, and the persistent run delivered its report after the final
  answer's completion.
- These failures do not qualify any Claude report route, including resume.

### Timing requirements

- Use a local candidate build and the timing observer
  (`sdks/python/tests/_report_timing.py`).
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

### Native instructions

- Claude Code receives a milestone-first instruction and a report example through
  `--append-system-prompt`.
- Persistent launches keep `--system-prompt-snapshot off`.
- The core associates reports with the current primary session and ignores replay and
  nested answer records.
- Codex exec receives it as `--config developer_instructions=...` with strict config,
  only in fresh ephemeral runs.
- Both instructions can appear in the process list.
- Inventory never lists `reports` for Codex, because no probe can show that Codex
  applies the key without inference.
