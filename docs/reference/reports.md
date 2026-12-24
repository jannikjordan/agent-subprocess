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

See [report timing qualification](../maintain/live-checks.md#report-timing-qualification) for the maintainer procedure.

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
