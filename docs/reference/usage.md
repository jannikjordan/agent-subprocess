# Usage

Read token usage, tags and native turn limits.

## Run usage and tags

`RunUsage` is a frozen, slotted value with seven optional integer fields.

| Field | Meaning |
| --- | --- |
| `input_tokens` | Input tokens as counted by the provider |
| `cached_input_tokens` | Input tokens read from cache |
| `cache_write_input_tokens` | Input tokens written to cache |
| `output_tokens` | Output tokens as counted by the provider |
| `reasoning_tokens` | Reasoning output tokens, when reported |
| `turns` | Native turns attributable to the run or submitted prompt |
| `tool_calls` | Tool invocations on routes with complete accounting |

### Usage readings

- A zero is a reading and `None` is unknown.
- Follow the [provider accounting rules](#provider-run-accounting) before combining
  fields.
- A `usage` event carries a replacement reading in `event.usage_summary`.
- An unknown field clears the previous value for that field.
- Use `result.usage_summary` for the terminal reading.
- The SDK keeps received usage events in delivery order even if the ordinary event queue
  overflows.
- If the dedicated reserve fills, the SDK coalesces the newest pending usage event into
  the latest snapshot.
- The terminal result has its own slot.
- Counts on failed, cancelled or timed-out runs may be partial.
- Older cores return `None` for the summary.
- The legacy `RunResult.usage` dictionary remains available.

### Caller tags

- Pass `tags={"job": job_id}` to `RunRequest` to carry caller metadata through a run.
- The SDK snapshots the mapping when the session starts and exposes it on each event,
  direct approval reply receipt and the shared result.
- Up to 16 entries are accepted.
- Keys use 1-64 UTF-8 bytes, each value uses up to 256, and keys and values together use
  up to 2,048.
- Invalid tags settle as `invalid_request` before startup.
- The immutable snapshot survives pickling.
- `dataclasses.asdict()` returns a detached dictionary.
- Tags stay local and are hidden from representations.

## Native turn limit

- `RunRequest.max_turns` is a keyword-only integer.
- The library accepts values from 1 to 2,147,483,647 and returns `invalid_request` for
  integers outside that range.
- The default `None` leaves the provider's turn behavior in effect.
- The core requires native enforcement on a qualified route with a compatible Claude
  installation.
- An ineligible request raises `RunSettingError` with code `limit_unsupported` and a
  remedy before creating a run handle.
- An older core or an incompatible CLI settles the handle with the same code.
- Claude `app_tools` also rejects `max_turns` with `limit_unsupported`.
- [Provider eligibility](#provider-turn-limit-support)

### Cutoff semantics

- The cutoff contract applies on a qualified route.
- Claude can report the requested count in an `error_max_turns` result or report one
  more if the terminal reason is `max_turns`.
- When Claude confirms the cutoff and exits as expected, the result has
  `status="failed"`, `error.code="limit_turns"` and `limits_hit=("max_turns",)`.
- The core builds `partial_text` from answer snapshots and deltas within its 4 MiB
  answer budget.
- An empty string means the cutoff arrived before any answer text.
- Other outcomes leave `partial_text` unset and `limits_hit` empty.

## Interactive turn usage

- `TurnFinished.usage_summary` and `UsageUpdate.usage_summary` carry the same optional
  `RunUsage` type as one-shot runs.
- Use `turn_id` to associate a reading with its turn and replace older readings when a
  new one arrives.
- The terminal summary is available independently of intermediate updates.
- A late Codex update can revise the reading for an already finished turn.
- The original `TurnFinished` remains immutable.
- Failed and interrupted turns may have partial counts.
- An absent summary means usage is unknown or the core predates `turn_usage`.
- The legacy `UsageUpdate.usage` dictionary still carries provider counters, which are
  cumulative for Codex.

- Check `list_providers(operation="interactive")` and
  `feature_status(operation="interactive", ...)` for the `turn_usage` status on the
  selected route.
- An unavailable status means the route has no passing live receipt.
- Events on that route can still carry a summary.
- For app-only sessions, pass `selected=("turn_usage",)`.
- The `turn_usage` entry then follows the profile's `app_tools` entry.
- [Provider accounting](#provider-turn-accounting)

## Provider run accounting

- `RunResult.usage_summary` and the run `usage` event use the fields in the [Run usage and tags](#run-usage-and-tags).
- Claude terminal usage is qualified for default `prompt_only` options on fresh
  ephemeral, fresh persistent and resumed runs on macOS, Linux and Windows, and for
  fresh ephemeral `workspace_read` runs on macOS.
- Codex terminal usage is qualified for default `prompt_only` options on fresh ephemeral
  and fresh persistent runs on macOS, Linux and Windows.
- Configured ephemeral Codex runs on all three platforms support pre-terminal usage.
- Codex restricted resume reported cumulative output on all three platforms, so it has
  no usage receipt.
- Configured runs still need a post-completion update for terminal token accounting.
- Claude terminal usage is also qualified for default options on configured ephemeral
  runs on macOS, Linux and Windows, including a native failure with nonzero counts.

| Provider and route | Native counts and scope | Timing |
| --- | --- | --- |
| Claude restricted print, fresh ephemeral, fresh persistent and resume | `result.usage` and `result.num_turns` for the invocation. Cache reads and writes are separate from regular input. | At the attributable result. |
| Claude configured ephemeral | Same counts for an attested, prompt-attributed top-level result, including a reported failure with counts. | At the attributable result. |
| Codex restricted exec, fresh ephemeral and fresh persistent | `turn.completed.usage`. Cached input is included in input. Nonzero reasoning remains unverified. | At native turn completion. |
| Codex restricted exec, resume | The macOS, Linux and Windows runs reported cumulative output in `turn.completed.usage`. Turn-local accounting remains unqualified. | At native turn completion. |
| Codex configured ephemeral | `thread/tokenUsage/updated` cumulative totals, less a same-thread pre-turn baseline. | Live readings before completion. Terminal token counts require a distinct correlated update after completion within the close window. |
| Codex App Server native resume | Requires a same-thread pre-turn baseline with a matching prior completion followed by a distinct cumulative update. | Provider-only qualification. Public configured runs accept fresh ephemeral requests. |

- Each accepted Codex App Server update replaces the previous reading.
- Fields omitted by a late update become unknown, including in the partial summary of a
  run that fails after native completion.
- A cleared field needs a higher cumulative count to appear in a later reading.
- A failed run with no accepted late update can retain its last live reading.

- Use `list_providers(operation="run")` and `feature_status(operation="run", ...)` to
  check `run_usage` for terminal accounting and `live_usage` for pre-terminal samples.
- Each receipt covers default options for its profile and retention.
- Schema, reports, explicit deltas, native tool selections and approval policies need
  separate evidence.
- Missing evidence leaves counts opportunistic.
- The `workspace_read` profile is limited to macOS.
- [Live verification matrix](../evidence/usage.md#run-usage-qualification)

## Provider turn accounting

- Claude uses the result that identifies the submitted prompt in the attested session.
- It reads cache hits, cache writes and native turns from that result.
- The summary covers the main loop, including in app-only sessions.
- Error results with token counts can provide a lower bound.

- Codex subtracts the preceding boundary from the latest cumulative sample for the turn.
- A late sample can update the previous turn's usage until the next turn reports its
  first sample or native idle activity advances the total.
- The original turn result stays fixed.
- Later arrivals can make affected fields unknown on the new turn.
- A cold resume or a mode change that reopens the thread can use the first replay after
  the resume reply and before turn submission.
- If no replay arrives or a native idle turn advances the counters, the first submitted
  turn has unknown usage and can establish the next boundary.
- Repeats with no growth, including interrupts and standalone compaction, have unknown
  usage.
- In-turn compaction and subagent usage await qualification.

## Provider turn limit support

- The qualified route is a fresh ephemeral Claude print run with
  `permissions="workspace_read"` on macOS and default options.
- Every other route returns `limit_unsupported`.
- Installation discovery and run inventory require Claude Code 2.1.353 or later and
  check the other flags in scoped help.
- Claude can accept `--max-turns` even when help omits it.
- The core verifies session attribution, output drain and exit status at runtime.
- An `error_max_turns` result can report the requested count.
- It can also report one more if its terminal reason is `max_turns`.
- Other counts above the cap return `protocol_error`.
- Extra turns may already have run by then.
- Claude `app_tools` with `max_turns` returns `limit_unsupported` before launch.
- The route passed live with Haiku on December 21, 2026 on Claude Code 2.1.353, whose
  print help does not declare `--max-turns`.
- [Verification](../evidence/usage.md#native-turn-limit-qualification)
