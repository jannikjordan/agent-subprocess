# Run messages

Encode one-shot run requests and interpret the terminal result.

## Messages

| Direction | Frame | Schema | Content |
| --- | --- | --- | --- |
| core to SDK, first | `hello` | [hello](../../src/protocol/schema/hello.schema.json) | `protocol`, `core_version`, `features` |
| SDK to core | `run` | [run](../../src/protocol/schema/run.schema.json) | `run_id`, `provider`, `cwd`, `prompt`, `model`, `effort`, `permissions`, `deadline_seconds`, optional `executable`, opt-in `session`, `resume_session_id`, `output_schema`, `reports`, [`auth`](../reference/api-key.md) |
| SDK to core | `list_providers` | [list-providers](../../src/protocol/schema/list-providers.schema.json) | `include_usage`, `deadline_seconds`, optional `executables` per provider, optional [`status_answers`](#delivered-status-answers) |
| SDK to core | `cancel` | [cancel](../../src/protocol/schema/cancel.schema.json) | No fields |
| core to SDK | `event` | [event](../../src/protocol/schema/event.schema.json) | `run_id`, `provider`, `sequence`, `kind`, `text`, `activity`, opt-in `report` |
| core to SDK, last | `finished` | [finished](../../src/protocol/schema/finished.schema.json) | A run `result` and optional `truncated`, or the inventory `providers` |

The frames of an [interactive session](sessions.md#interactive-sessions) are listed
there.

[`message.schema.json`](../../src/protocol/schema/message.schema.json) accepts any
single frame. [`common.schema.json`](../../src/protocol/schema/common.schema.json)
holds the shared types.

### Run

- The SDK assigns the run ID before it starts the core, so it can route events and
  cancellation from the first moment.
- The core echoes the ID in every event and in the result.
- `prompt` is text: the SDK reads prompt files (a regular file, at most 1 MiB plus one
  byte read, strict UTF-8) and the core never opens them.
- `deadline_seconds` is the remaining budget when the SDK writes the frame; the core
  counts it from its receipt of the complete request frame (see
  [deadlines](deadlines.md#deadlines-and-cancellation)).
- An SDK rejects a deadline that is not a finite number above zero with
  `invalid_request` before it starts the core, because JSON cannot carry infinity or
  NaN.

The core validates the remaining request fields. Each failure produces a `finished` result, never a protocol error.

| Field | Requirement |
| --- | --- |
| `cwd` | Existing working directory |
| `model`, `effort` | Plain identifiers |
| `prompt` | Nonempty UTF-8, at most 1 MiB, no NUL |
| `permissions` | Profile supported on this host |

## Settings check

A core that lists `settings_check` answers whether a run or a chat is allowed before the
SDK writes it ([`check`](../../src/protocol/schema/check.schema.json),
[`checked`](../../src/protocol/schema/checked.schema.json)). No CLI starts for it.

- At most one `check` per process. Then comes the end of input (exit 0, no `finished`)
  or the checked request: one `run` with `run_id`, or for `operation: "open_session"`
  one `open_session` with `session_ref`, equal to the check's `id`.
- Anything else, and a frame the core cannot read completely, ends it with exit status 2.
- `refusal` is null or has every field. `raise_as` tells an SDK whether to raise a
  setting error (`setting`), a session error (`session`, chats only) or to report a
  failed result (`result`).
- An optional `executable` beside `selection` is the launcher of the request to come,
  shaped as in `run`. It is no setting, and only debug test seams read it.
- `control_lane` tells whether the run takes approvals and session commands. It is
  false for a chat.
- The answer says nothing about what needs the payload, the machine or a CLI. The
  run or chat still refuses those, and asks the same rules again.
- `run` and `open_session` without `check` stay valid.

## Status questions

A core that lists `feature_status` answers which features a run or a chat could use, or
which sign-in routes are open
([`feature_status`](../../src/protocol/schema/feature-status.schema.json),
[`status`](../../src/protocol/schema/status.schema.json)). No CLI starts and no provider
file is read.

- One question per process, as its first frame. Then only the end of input follows
  (exit 0, no `finished`); anything else ends the core with exit status 2.
- `facts` is one provider's [inventory](inventory.md#provider-inventory) entry as the
  core sent it, without `status_answers`. An unknown member or value, a value beyond its
  limit or facts that contradict one another make the frame invalid.
- A query with `operation: null` asks the static rules of schema, reports and answer
  deltas.
- A name repeated in `selected` counts once. `permissions: "app_tools"` answers before
  `native_tools` is read.
- The answer shares the selection rules of `check`. What a check defers stays in
  `deferred_checks`, so the run asks again.
- The core does not check where `facts` come from. The SDK sends each entry only to
  the core that reported it, on the same system.

### Delivered status answers

With `status_answers: true`, `list_providers` adds to each entry the answer to every
question without selected features or native tools, so an SDK can read it without
another process. Without the member, or with `false`, the frame does not change.

- `answers` holds each row once. `queries` lists `[key, numbers]`, where each number is
  an index into `answers`. The reader checks that it is below the length of `answers`.
- A key is `[operation, permissions, session, resume, approval_mode]`, `null` where the
  question carries no such member. Sign-in has one key, `["auth", null, null, null, null]`.
- A delivered answer equals the answer to the same fresh question.
- An entry the core cannot read back gets no `status_answers`. A fresh question about it
  is invalid too.
- Remove `status_answers` from an entry before sending it as `facts`.

## Retention and resume

- `compact: true` (feature `run_compact`) asks to shorten the resumed chat instead of
  answering. The frame has no `prompt`: the core writes the command. It takes Claude,
  `permissions: "prompt_only"`, `session: "persistent"` and `resume_session_id`, and no
  other run option. A failed result can carry `compact_message`. See
  [Compact a restricted chat](../reference/requests.md#compact-a-restricted-chat).
- `session` (opt-in feature `session`) is `ephemeral`, the default, or `persistent`.
- An ephemeral run keeps no native session (Claude `--no-session-persistence`, Codex
  `--ephemeral`).
- A persistent run drops that flag so the CLI stores the session.
- The result's `native_session_id` names it, also when the run failed or was cancelled
  after the ID was observed.
- Claude persistent runs also send `--system-prompt-snapshot off`, so each launch's own
  restrictions apply.
- `resume_session_id` continues such a session: it needs `persistent` and a lowercase
  canonical UUID, otherwise `invalid_request` before any launch.
- Claude gets `--resume <id>`; Codex gets every option of a fresh run, then `-C <cwd>`,
  then `resume <id> -`, and each side is checked against its own help (`codex exec`,
  `codex exec resume`, whose usage line must name that subcommand and its `SESSION_ID`).
- A resumed run is held to its permission profile exactly like a fresh one.
- The CLI looks the ID up in the selected provider's own session store.
- When it reports at startup that it found no session with that ID, the run ends
  `failed` with `session_not_found`; the same text later in a run, or naming another ID,
  is an ordinary failure.
- A UUID can exist in more than one store, so the core cannot tell whose ID it is:
  callers bind each stored ID to the provider, account and workspace that created it and
  resume only there.
- A request that carries `resume_session_id` must send a string; `null` is
  `invalid_request`.
- A persistent Claude run reports the session ID from its first record, so a run refused
  for its tools still returns it.
- A provider without passing live evidence for sessions answers a persistent request
  with `unsupported_setting` before any launch.

## Example run

```jsonl
{"type":"hello","protocol":1,"core_version":"0.25.0","features":["auth","claude_gui_auth","claude_code_sign_in","account_identity","operation_facts_v1","install_cli","cli_update","windows_install","run_user_cli","run_usage","turn_usage","max_turns","usage_headroom","image_input","session","interactive","interactive_event_credit","interactive_permission_modes","interactive_ephemeral","interactive_app_tools","agent_approvals","provider_turns","sub_agents","chat_context","chat_compact","app_tools_multi_server","app_tools_system_prompt","output_schema","reports","answer_deltas","workspace_trust","approval_policy","native_tools","image_generation","tool_inventory","app_tools","auth_source","model_catalog","codex_model_aliases","model_names","chat_model_names","settings_check","policy_decision","feature_status"]}
{"type":"run","run_id":"6f1c2a9e","provider":"claude","cwd":"/work/analysis","prompt":"Read task.md and follow its instructions.","model":"haiku","effort":"low","permissions":"workspace_read","deadline_seconds":118.5}
{"type":"event","run_id":"6f1c2a9e","provider":"claude","sequence":1,"kind":"started","text":null,"activity":null}
{"type":"event","run_id":"6f1c2a9e","provider":"claude","sequence":2,"kind":"activity","text":null,"activity":"turn_started"}
{"type":"event","run_id":"6f1c2a9e","provider":"claude","sequence":3,"kind":"answer_delta","text":"Read","activity":null}
{"type":"event","run_id":"6f1c2a9e","provider":"claude","sequence":4,"kind":"answer_snapshot","text":"Ready.","activity":null}
{"type":"finished","result":{"run_id":"6f1c2a9e","provider":"claude","status":"succeeded","text":"Ready.","error":null,"native_session_id":"test-session","actual_model":"test-model","usage":{"output_tokens":2}}}
```

A cancelled run whose core writer queue overflowed:

```jsonl
{"type":"cancel"}
{"type":"finished","result":{"run_id":"6f1c2a9e","provider":"codex","status":"cancelled","text":null,"error":{"code":"cancelled","message":"The run was cancelled."},"native_session_id":null,"actual_model":null,"usage":null},"truncated":true}
```
