# Interactive events

Decode interactive event data and enforce per-frame limits.

See the [example session](sessions.md#example-session) for real event frames in wire order.

## Events

- `sequence` numbers `session_event` frames from 1 without gaps among the frames the
  core wrote.
- Every kind has its `data` schema; tool data, actions and titles appear only here,
  never in diagnostics.
- `turn_id` is required on `turn_started`, `turn_finished` and the kinds that only occur
  in a turn (`answer_delta`, `answer_snapshot`, `tool_call`, `approval_request`,
  `approval_resolved`, `approval_review_started`, `approval_review_completed`), null on
  `session` and `command_result`; `plan`, `usage`, `title` and `notice` carry their turn
  or null.

## Event size limits

- Caps: 256 KiB per text field and 1 MiB of tool data per frame.
- The kinds that carry capped provider content (`answer_snapshot`, `tool_call`,
  `approval_request`, `plan`) say `truncated: true` when a field hit its cap.
- `answer_delta` is never truncated: the core splits a longer text into consecutive
  deltas, and the turn's `answer_snapshot` carries the marker.
- Frame limits apply to identifiers, paths, titles and messages.
- The core caps a `guardian_warning` notice's `message` at 4096 UTF-8 bytes.
- The aggregate cap sums the UTF-8 bytes of the JSON values listed in `x-tool-data` in
  the [session event schema](../../src/protocol/schema/session-event.schema.json).
- Count JSON syntax inside each value and omit its enclosing member name and surrounding
  whitespace.
- Structured values count in full without a separate nesting limit.
- An event over the cap is a frame error, even if it carries `truncated: true`.

## Event kinds

| Kind | Droppable | Data |
| --- | --- | --- |
| `session` | no | native ID, `state`, `approval_mode`, model, `cwd`, title, `title_source` |
| `turn_started` | no | `command_id` of the `send` |
| `answer_delta` | yes | text |
| `answer_snapshot` | no | complete text of one finished message |
| `tool_call` | `updated` only | `call_id`, `tool`, `category`, `status`, input, paths, command, output, `exit_code`, diff, `parent_call_id`; a completed or failed call carries the full capped output |
| `approval_request` | no | see approvals |
| `approval_resolved` | no | `request_id`, `reason`, `decision` sent |
| `approval_review_started` | yes | Opaque `review_id`, optional target `call_id` |
| `approval_review_completed` | no | Opaque `review_id`, optional target `call_id`, `status` of `approved`, `denied`, `timed_out` or `aborted` |
| `plan` | no | entries with `pending`, `in_progress` or `completed` |
| `usage` | no | token counts |
| `title` | no | title and `title_source` |
| `notice` | no | `reason`, with `count` for accounting, `method` for unsupported requests, or `message` for `guardian_warning` |
| `command_result` | no | `command_id`, `outcome`, `error` |
| `turn_finished` | no | `outcome`, `error`, `next_mode` |

The droppable set is the schema annotation `x-droppable`; each SDK
generates its table from it with `scripts/checks/gen_protocol_tables.py`.

## Automatic review events

- Review events report provider verdicts in an `auto_review` session.
- A completion can arrive without a start or a correlated tool call.
- A completion for a known review must match its action and target.
- Several reviews can refer to the same call.
- The core issues opaque review IDs in the reserved `review:` namespace.
- An approval request ID cannot use that prefix.
- An `approval_reply` carrying a review ID is rejected.
- When a verdict exceeds the per-turn history limit, the core interrupts the turn and
  counts distinct discarded verdicts while draining.
- Exhausting the drain reserve ends the session with reason `event_backlog_full`.
