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
  `approval_resolved`, `approval_review_started`, `approval_review_completed`, `agent_update`,
  `compaction`), null on
  `session`, `context` and `command_result`; `plan`, `usage`, `title` and `notice` carry their turn
  or null.

## Event size limits

- Caps: 256 KiB per text field and 1 MiB of tool data per frame.
- The kinds that carry capped provider content (`answer_snapshot`, `tool_call`,
  `approval_request`, `plan`, `agent_update`) say `truncated: true` when a field hit its cap.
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
| `context` | no | `used_tokens`, `window_tokens`, each a whole number or null |
| `compaction` | no | `status`, `trigger`, `message` |
| `command_result` | no | `command_id`, `outcome`, `error` |
| `turn_finished` | no | `outcome`, `error`, `next_mode` |
| `agent_update` | no | see [sub-agents](#sub-agents) |

The droppable set is the schema annotation `x-droppable`; each SDK
generates its table from it with `scripts/checks/gen_protocol_tables.py`.

## Context and compaction

- A core with these events lists `chat_context` in `hello.features`. An SDK
  then sends `context_events: true` in `open_session`. Without it no frame
  differs.
- `context.used_tokens` is the fill: Codex `tokenUsage.last.totalTokens`, Claude
  `totalTokens` of `get_context_usage`.
- Each `compaction` with `status: started` has one end before the turn's
  `turn_finished`. The core writes a missing end: `interrupted` if the turn was
  interrupted or a plan accepted, else `failed`.
- A `compaction` is never discarded. While an SDK closes or drains, its
  compaction frames wait in a lane of their own, as large as the core's places
  (`compaction_places` in `x-limits`). Over that it reports `consumer_stalled`.
- A `context` reading is optional, and a newer one replaces one the core has not
  written yet. Waiting for event credit, it starts no credit deadline. A draining
  SDK with a full queue drops it.
- Required frames of a drain take the place of a waiting reading. A new identity
  after a reset removes it.

## Sub-agents

A chat decides with `sub_agents` in `open_session` what happens with sub-agents.

| `sub_agents` | Behavior |
| --- | --- |
| absent | The CLI decides. Only the approvals of sub-agents are shown. |
| `false` | Sub-agents are switched off in the CLI. An agent that starts anyway interrupts the turn, which fails with `unsupported_setting`. |
| object | Their text and tools are shown. `max_active` (default 3), `max_starts` (12) and `max_depth` (1) are whole numbers of 1 or more. |

- A core with this view lists `sub_agents` in `hello.features`. It needs
  `agent_approvals` and `provider_turns` in the same `open_session`, else
  `invalid_request`. App tools and `sub_agents` exclude each other.
- The core counts all three limits: tasks at once, tasks one user turn starts
  and depth below the main agent.
- A CLI that has a setting also gets it: Claude `max_active` and `max_depth`,
  Codex `agents.max_concurrent_threads_per_session`.
- Over a limit, the whole session tree is stopped. Each interrupted turn fails
  with `agent_limit`; with no turn open a `notice` with that reason is sent.
- A limit broken when a turn of the CLI's own joins the tree of an earlier turn
  is reported during an interrupt or close too.
- After more than 1,024 executions of one chat moved to a later turn, a late
  event of an ended one can name its first turn.
- A session keeps places for the ends of 32 executions and 8 trees.
- `agents_finished` (`turn_id`, `complete`) follows the `turn_finished` of a
  turn that had agents, once every execution of it has ended.
- An expected turn of the CLI is waited for 30 idle seconds, at most 5 minutes;
  then `complete` is false.
- Each execution ends exactly once, also before `session` ends.
- Codex children are read once with `thread/read`. A model provider other than
  OpenAI ends the session.
- Claude workflows are off while `sub_agents` is set.
- `answer_delta`, `answer_snapshot`, `tool_call`, `approval_request` and
  `approval_resolved` of a sub-agent carry `agent_id` and `execution`. The
  answer of the turn is what has no `agent_id`.
- `agent_update` reports each execution twice: `running`, then `completed`,
  `failed` or `stopped`. It carries `agent_id`, `execution`, `state`,
  `parent_agent_id`, `call_id`, `name`, `task`, `model`, `result` and
  `truncated`. A field the CLI does not report is null.
- `execution` counts the tasks of one agent from 1.
- Events of a sub-agent can come after the `turn_finished` of the turn they
  belong to. A `/clear` ends the old agents before the new session is reported.
- Provider IDs never appear. Without the object, no frame carries `execution`
  or `agent_update`.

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
