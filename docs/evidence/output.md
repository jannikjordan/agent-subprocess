# Output evidence

| Date | OS | CLI version | Result |
| --- | --- | --- | --- |
| 2026-12-21 | macOS arm64, Linux x64, Windows x64 | Codex 0.179.0 (Windows 0.178.0), Claude 2.1.353 | Catalog and persistent/resumed structured output passed; restricted Codex family selection refused pending isolation/attestation; Linux and Windows Codex follow-ups did not repeat unknown-ID/failure cases |
| 2026-12-21 | macOS arm64 | Claude 2.1.353 | Fresh ephemeral, persistent and resumed task reports passed |

## Model catalog qualification

Fake CLIs cover catalog parsing and configured Codex selection, including
refusal before a turn for a missing family. The configured Codex row requires
`resolved_model` and `actual_model` to match the newest visible `luna` ID
returned by the catalog under the run's configuration. Use Haiku for Claude
inventory and run checks. Restricted Codex rows also require equivalent
catalog isolation and effective model attestation, so restricted family
selection stays refused.

On December 21, 2026, both rows passed through the Python SDK and a debug
core on macOS arm64, a lab Linux host (x86-64) and a lab Windows host (x64).
No receipt route covers the catalog, so this section is the evidence. The
versions identify the runs.

| Host | Codex CLI | Claude Code | Codex entries | Claude entries |
| --- | --- | --- | --- | --- |
| macOS | 0.179.0 | 2.1.353 | 9 | 5 |
| Linux | 0.179.0 | 2.1.353 | 9 | 5 |
| Windows | 0.178.0 | 2.1.353 | 9 | 5 |

- Inventory: `list_providers(operation="run", include_models=True)` reported
  no catalog error. Each entry had a picker `id` and a launch `model`. On
  macOS, the Claude entries `default` and `opus` shared one ID, no ID had a
  context suffix such as `[1m]` and `context_window` was absent.
- Family selector: a configured `user_cli` run in a synthetic trusted
  workspace with `model="luna"` and low effort succeeded. Each catalog held
  `gpt-6-luna` and `gpt-5.6-luna`, and `resolved_model` and `actual_model`
  were both `gpt-6-luna`.
- Configuration: on Linux and Windows, trust was granted and revoked through
  the SDK, and the Codex `config.toml` hash matched before and after.

## Persistent and resumed structured output

### macOS arm64, 2026-12-21

Claude Code 2.1.353 (`haiku`) and Codex CLI 0.179.0 (`gpt-6-luna`, low
effort) ran fresh persistent `prompt_only` requests with one schema, then
resumed the returned ID with a different schema and a different synthetic
answer. All four runs succeeded with the validated object for that
invocation, a native session ID and a usage event before `finished`. An
unknown resume ID returned `session_not_found` before any inference for both
providers with the schema option installed. No private schema file remained
in the temp root afterward. The Claude runs reported two turns each.

On macOS, Linux x86-64 and Windows, run a fresh persistent `prompt_only`
request and resume the returned ID. Supply different schemas on the two
turns and choose distinct synthetic marker values, so prior output cannot
satisfy the resumed schema. Capture the selected CLI's help, flag scope,
native event order, session continuity, validated result and cleanup. For
Codex, also verify plain persistent runs and resume on each host. Check
private schema-file cleanup after success and failure.

On December 21, 2026, a lab Windows host passed all four routes with a local
build that enabled them (Claude Code 2.1.353 with Haiku, codex-cli 0.178.0
with `gpt-6-luna`). Each fresh persistent run returned an object matching
its own schema. Each resume used a different schema and a distinct marker
and returned an object matching only the new schema in the same session.
An unknown resume ID returned `session_not_found` with the schema option
installed, for both providers. The temporary directory had no new entries
after the runs. The Codex native event order is recorded in a separate
Windows section below.

For Claude, select Haiku and capture primary init and result session IDs,
the absence or position of replay/nested records, and the terminal object's
validation. Check that the exact unknown ID before init gives
`session_not_found` with the schema option installed.

Codex exec's documented output may omit turn IDs. Capture `thread.started`,
one `turn.started`, the current final assistant item's `item.completed`
and `turn.completed` in order, followed by clean exit. Verify the ID in
`thread.started` is a canonical lowercase UUID and matches the requested
resume ID on resume. Any turn ID seen after the start must agree with the
ID established by `turn.started`. Record whether a prior-turn assistant item
replayed. A visible replay needs an unambiguous distinction from
current-turn completions.
Leave the route unqualified if its ordered records cannot account for
which invocation produced the final item.
[Codex exec event reference](https://learn.chatgpt.com/docs/non-interactive-mode#make-output-machine-readable)

### Lab Linux host x86-64, 2026-12-21

Claude Code 2.1.353 (`haiku`, reported `claude-haiku-5-5`) and codex-cli
0.179.0 (`gpt-6-luna`, low effort) ran fresh persistent `prompt_only`
requests with schema `alpha`, then resumed the returned ID with a different
schema `beta` and a different marker. Both providers returned the validated
object for each turn, the resumed run kept the session ID, and each run
emitted one usage event before `finished`. The Codex resumed run reported
cumulative usage, as in the [usage rows](usage.md#lab-linux-host-x86-64-2026-12-21). An unknown resume ID with the schema
option returned `session_not_found` on both providers. An invalid Claude
object (wrong type for the schema) returned `output_invalid`. No schema
residue remained in the temporary folder after the runs. The Claude routes
qualified here. The Codex routes needed the ordered native records and an
explicit replay observation, which the next section records.

### Lab Linux host x86-64, Codex persistent and resume, 2026-12-21

Codex 0.179.0 (`gpt-6-luna`, low effort), release path through the Python SDK
with a pass-through wrapper that recorded each `codex exec` invocation's flags,
native stdout and exit status. Transcripts stay outside Git. The help of
`exec` and `exec resume` listed `--output-schema`. Fresh persistent `prompt_only`
with schema `alpha`, then resume of the returned ID with schema `beta` and a
different marker. Both argv lists carried `--json` and `--output-schema
<private file>`, and the resume argv had `resume <id>` after the schema flag.
Each schema file had mode 600 and was gone after the run, and both processes
exited 0.

Native records, in order, for both runs: `thread.started`, `turn.started`, one
`item.completed` of type `agent_message`, `turn.completed`. Neither run
carried a turn ID. The fresh `thread_id` was a canonical lowercase UUID and the
resume run's `thread.started` carried the same ID. Replay observation: the
resumed stream held exactly one assistant item, the current turn's `beta`
object, so no prior-turn assistant item replayed and nothing needed
distinguishing. The SDK returned the validated `alpha` then `beta` objects
with one session ID, one usage event and `finished` each. A plain persistent
run followed by a resume without a schema showed the same record order and
recalled the earlier marker. The two receipts are in the registry. The
Claude rows and the unknown-ID and failure cases were not repeated here.

### Lab Windows host x64, Codex persistent and resume, 2026-12-21

Codex 0.178.0 (`gpt-6-luna`, low effort) through the Python SDK, with a
pass-through `codex.exe` first on `PATH` that recorded each invocation's flags,
native stdout and exit status. Transcripts stay outside Git. The help of `exec`
and `exec resume` listed `--output-schema`. A fresh persistent `prompt_only`
run with schema `alpha` was followed by a resume of the returned ID with schema
`beta` and a different marker. Both argv lists carried `--json` and
`--output-schema <private file>`, and the resume argv had `resume <id>` after
the schema flag. Each schema file was gone after its run and both processes
exited 0.

Native records, in order, for both runs: `thread.started`, `turn.started`, one
`item.completed` of type `agent_message`, `turn.completed`. Neither run carried
a turn ID. The fresh `thread_id` was a canonical lowercase UUID and the resume
run's `thread.started` carried the same ID. The resumed stream held exactly one
assistant item, the current turn's `beta` object, so no prior-turn assistant
item replayed. The SDK returned the validated `alpha` then `beta` objects with
one session ID, one usage event and `finished` each. A plain persistent run
followed by a resume without a schema showed the same record order and recalled
the earlier marker. The unknown-ID and failure cases were not repeated here.

## Claude task-report qualification

On macOS arm64 on December 21, 2026, Claude Code 2.1.353 (`haiku`) passed
fresh ephemeral, fresh persistent and resume in one sequence through the
causal observer. Each run delivered one `checks_finished` report before the
final message's `message_stop`, the observer verdict was `pass`, and the
final prose matched the result. The prompts did not spell out the marker
line.

Run the macOS Haiku R2c.2 fresh ephemeral, fresh persistent and resume
sequence on an unpublished candidate. Use ordinary prompts that request
the task without spelling out the marker line. With the causal observer,
capture primary init and native result attribution, public marker delivery
before the final message's `message_stop`, the valid declared payload and
normal final prose. Check that the observer binds resume to the requested
persistent ID and matches the final assistant snapshot's text to that
invocation's result. The snapshot's message ID must have its own
`message_stop` paired with `message_start`.
Enable all three routes together only after the full sequence passes.
