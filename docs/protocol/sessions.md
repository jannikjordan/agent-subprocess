# Interactive sessions

Open an interactive session, send commands and follow turn boundaries.

- An interactive session is an operation behind the opt-in feature `interactive`: one core
  process per open chat, alive until the app closes it.
- It carries frames in both directions after the operation frame.
- A core that implements it lists `interactive` in `hello.features`; the provider
  inventory says which providers support it.
- Restricted runs are unchanged.

A peer advertising `interactive_event_credit` also supports the optional
[event window and terminal command barrier](event-credit.md#negotiated-interactive-event-credit).

1. The core writes `hello`; the SDK checks it and writes `open_session`.
2. The core starts the provider, attests it and writes a `session` event.
3. The SDK writes commands (`send`, `approval_reply`, `interrupt`,
   `set_mode`, `set_title`, `compact`, `close`) at any time; each gets exactly
   one `command_result` event.
4. The core writes `session_event` frames for the session and its turns.
5. After `close`, `cancel`, stdin EOF, a startup failure or the provider's
   exit, the core drains, cleans up and writes `finished` with a session
   result last.

| Direction | Frame | Schema | Content |
| --- | --- | --- | --- |
| SDK to core | commands | [session-command](../../src/protocol/schema/session-command.schema.json) | `command_id` and the command's fields |
| SDK to core | `cancel` | [cancel](../../src/protocol/schema/cancel.schema.json) | Drains like `close`, without a `command_result` |
| core to SDK | `session_event` | [session-event](../../src/protocol/schema/session-event.schema.json) | `session_ref`, `provider`, `sequence`, `kind`, `turn_id`, `data` |
| core to SDK, last | `finished` | [finished](../../src/protocol/schema/finished.schema.json) | `session`: `session_ref`, `provider`, `status`, `error`, `native_session_id`, optional [`auth_source`](inventory.md#provider-inventory) |

### Open session request

Use the [open-session schema](../../src/protocol/schema/open-session.schema.json).

| Field group | Members |
| --- | --- |
| Identity | `session_ref`, `provider`, `cwd` |
| Profile | `permissions` (`user_cli` or `app_tools`), `workspace_trusted`, `approval_mode` |
| Optional model and history | `model`, `model_literal` ([short names](inventory.md#model-catalog-extensions)), `effort`, `session`, `resume_session_id`, `title` |
| Optional bounds | `startup_timeout_seconds`, `turn_deadline_seconds`, `approval_timeout_seconds`, `idle_close_seconds` ([effects](flow-control.md#session-bounds)) |
| Optional context | `context_events` (needs `chat_context`), `context_window` (needs `chat_compact`) ([features](versioning.md#version-negotiation)) |
| Optional launch | `executable`, `env_passthrough`, `trust_workspace`, `acknowledge_unrestricted` |

[App-only sessions](app-tools.md#interactive-app-only-sessions) use their own shape.

### Example session

```jsonl
{"type":"hello","protocol":1,"core_version":"0.27.0","features":["auth","claude_gui_auth","claude_code_sign_in","account_identity","operation_facts_v1","install_cli","cli_update","windows_install","run_user_cli","run_usage","turn_usage","max_turns","usage_headroom","image_input","session","interactive","interactive_event_credit","interactive_permission_modes","interactive_ephemeral","interactive_app_tools","agent_approvals","provider_turns","sub_agents","chat_context","chat_compact","app_tools_multi_server","app_tools_system_prompt","output_schema","reports","answer_deltas","workspace_trust","approval_policy","native_tools","image_generation","tool_inventory","app_tools","auth_source","model_catalog","codex_model_aliases","model_names","chat_model_names","settings_check","policy_decision","feature_status"]}
{"type":"open_session","session_ref":"s-41","provider":"claude","cwd":"/work/app","permissions":"user_cli","workspace_trusted":true,"approval_mode":"ask","model":"haiku","env_passthrough":["ANTHROPIC_BASE_URL"]}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":1,"kind":"session","turn_id":null,"data":{"native_session_id":null,"state":"awaiting_attestation","approval_mode":"ask","model":"haiku","cwd":"/work/app","title":null,"title_source":"unknown"}}
{"type":"send","command_id":"c1","text":"Add a test for parse()."}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":2,"kind":"command_result","turn_id":null,"data":{"command_id":"c1","outcome":"accepted","error":null}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":3,"kind":"turn_started","turn_id":"t1","data":{"command_id":"c1"}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":4,"kind":"session","turn_id":null,"data":{"native_session_id":"7d0b3c4e-2f1a-4c55-9a7e-1b2c3d4e5f60","state":"attested","approval_mode":"ask","model":"haiku","cwd":"/work/app","title":null,"title_source":"unknown"}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":5,"kind":"approval_request","turn_id":"t1","data":{"request_id":"a1","kind":"tool","call_id":"k1","decisions":["allow","deny","cancel"],"preview_complete":true,"action":{"tool":"Write","input":{"file_path":"/work/app/test_parse.py","content":"def test_parse(): ..."},"paths":["/work/app/test_parse.py"]}}}
{"type":"approval_reply","command_id":"c2","request_id":"a1","decision":"allow"}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":6,"kind":"command_result","turn_id":null,"data":{"command_id":"c2","outcome":"accepted","error":null}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":7,"kind":"approval_resolved","turn_id":"t1","data":{"request_id":"a1","reason":"answered","decision":"allow"}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":8,"kind":"answer_snapshot","turn_id":"t1","data":{"text":"Added test_parse.py."}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":9,"kind":"turn_finished","turn_id":"t1","data":{"outcome":"completed","error":null}}
{"type":"set_title","command_id":"c3","title":"Parser tests"}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":10,"kind":"command_result","turn_id":null,"data":{"command_id":"c3","outcome":"rejected","error":{"code":"unsupported_operation","message":"The provider cannot rename an open session."}}}
{"type":"interrupt","command_id":"c4"}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":11,"kind":"command_result","turn_id":null,"data":{"command_id":"c4","outcome":"accepted","error":null}}
{"type":"set_mode","command_id":"c5","approval_mode":"plan"}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":12,"kind":"command_result","turn_id":null,"data":{"command_id":"c5","outcome":"accepted","error":null}}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":13,"kind":"session","turn_id":null,"data":{"native_session_id":"7d0b3c4e-2f1a-4c55-9a7e-1b2c3d4e5f60","state":"awaiting_attestation","approval_mode":"plan","model":"haiku","cwd":"/work/app","title":null,"title_source":"unknown"}}
{"type":"close","command_id":"c6"}
{"type":"session_event","session_ref":"s-41","provider":"claude","sequence":14,"kind":"command_result","turn_id":null,"data":{"command_id":"c6","outcome":"accepted","error":null}}
{"type":"finished","session":{"session_ref":"s-41","provider":"claude","status":"closed","error":null,"native_session_id":"7d0b3c4e-2f1a-4c55-9a7e-1b2c3d4e5f60"}}
```

### Opening

- The core validates `open_session` before it starts any provider and answers a refused
  setting with a failed `finished`.
- With `user_cli`, missing or false `workspace_trusted` returns `invalid_request`.
- A `resume_session_id` that isn't a lowercase canonical UUID, a missing working
  directory or a reserved name in `env_passthrough` also returns `invalid_request`.
- The core reserves its telemetry variables, `CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS`
  and its own [terminal variable](transport.md#keep-the-terminal-for-sign-in).
- The core excludes the last two from the child environment.
- Unknown or unavailable approval modes and a provider without interactive support
  return `unsupported_setting`.
- Another library writer on the same native session returns `session_busy`.
- `startup_timeout_seconds` (default 120) bounds the start until the session is ready;
  expiry finishes `timed_out` with `timeout`.

## Ephemeral sessions

- The SDK sends `session: "ephemeral"` only when hello advertises
  `interactive_ephemeral`.
- Without `interactive_ephemeral`, the SDK returns `unsupported_setting` without writing the request.
- Omission keeps the persistent default.
- Combining an ephemeral open with `resume_session_id` or `title` returns
  `invalid_request`.
- An open ephemeral session rejects `set_title` and `set_mode` with
  `unsupported_operation`.
- Ephemeral sessions check the [CLI version and banner](../reference/chat-sessions.md#interactive-sessions).
- Claude launch also requires `--no-session-persistence` in the CLI help.
- Codex receives `thread/start.ephemeral: true` and must report an ephemeral thread with
  no on-disk path.
- If an effort was requested, Codex must report that effort before the thread becomes
  ready.
- A mismatch returns `unsupported_setting` with `session_retention_mismatch` or
  `effort_mismatch`.

## Approval modes

- The approval modes are `ask`, `accept_edits`, `plan`, `auto_review` and `full_access`.
- Each open, resume or switch to an available `full_access` mode requires
  `acknowledge_unrestricted: true` on that frame.
- Omission or `false` returns `permission_denied` with reason
  `unrestricted_ack_required`.
- A malformed acknowledgement returns `invalid_request`.
- Selecting `auto_review` is its opt-in.
- The other modes ignore the acknowledgement. The SDK sends it as the app gave it.

## Workspace trust for configured sessions

For `user_cli`, `workspace_trusted: true` is the app's acknowledgement
that its user trusts the folder; without it nothing starts. The library
never overrides a provider's own trust decision:

- Codex starts the App Server and checks the projects map returned by `config/read`
  before opening the thread.
  - It checks the exact `cwd` entry first, then the Git repository root.
  - An explicit `untrusted` entry is refused with `unsupported_setting` and reason
    `workspace_untrusted`.
  - An undecided workspace gets the same error unless `trust_workspace` is true.
  - With that opt-in, Codex may persist trust in the user's `config.toml` at the scope
    Codex chooses.
  - The app should ask its user before setting the opt-in.
  - Without it, a fresh `thread/start` inherits the App Server's working directory.
  - Codex requires an explicit request `cwd` to write a trust entry during startup.
  - The core checks trust again before accepting a prompt.
  - [Codex 0.175.0 trust-write
    condition](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/request_processors/thread_processor.rs#L1440-L1477)
- Claude: print mode shows no trust dialog and runs the project's hooks
  and MCP servers; `workspace_trusted` is the only gate, and
  `trust_workspace` writes nothing.

See [session attestation](session-attestation.md) for the core's store and mode checks.

## Mixed versions

- An SDK sends `open_session` only to a core that lists `interactive`.
- A core older than the SDK, one without `interactive` included, receives nothing. The
  session settles `failed` with `core_error`:
  `The core is older than this SDK. Update the core or remove AGENT_SUBPROCESS_CORE_PATH.`
- An SDK that does not know `interactive` never sends session frames, and a core never
  sends a `session_event`, a session result or an interactive error code or reason to a
  run or an inventory.

## Commands and turns

| Command | When | Result or error |
| --- | --- | --- |
| `send` | Ready, no active turn; pending during startup | Turn boundaries on acceptance; `turn_active` during turn |
| `interrupt` | During turn, pending send or idle | Provider acknowledgement; idle accepted; pending send rejected before dispatch |
| `set_mode` | Between turns | Reopen same native session; `turn_active` during turn; `unsupported_operation` in ephemeral sessions and before a fresh Codex thread's first turn |
| `set_title` | Provider supports official path | Otherwise `unsupported_operation` |
| `compact` | Between turns | A turn of its own; `turn_active` during a turn; `unsupported_operation` where the CLI offers none |
| `approval_reply` | Pending request, offered decision | [Approval results](approvals.md#reply-and-resolution) |
| `close` | Any time | Drain; further commands rejected with `session_closing` |

- `command_id` is assigned by the SDK and unique within the session.
  - Every admitted command gets exactly one `command_result`, `accepted` or `rejected`
    with an error.
  - The core retains up to 16,384 distinct IDs, including IDs of rejected commands.
  - A reused ID is a frame error.
  - The next new ID after the limit is rejected with `command_limit` and the session
    ends `failed` with the same code.
- Turns of the app run one at a time. A turn the CLI starts by itself can run beside one ([below](#turns-the-cli-starts-by-itself)).
  - An accepted `send` yields `turn_started` with the core's `turn_id` and the command's
    ID; every event of the turn carries the `turn_id`, and `turn_finished` closes it
    exactly once with `completed`, `interrupted`, `failed` (with an error) or
    `plan_accepted` (with `next_mode`, see approvals).
  - Only `usage` can follow `turn_finished`, and after `/clear` the `failed` end of a
    tool call still open.
  - `send` while a turn runs is `turn_active`.
- A `send` received during startup stays pending. The core accepts it
  after dispatch to a ready adapter. If startup fails or the send is
  interrupted before dispatch, the core rejects the command and emits
  neither turn boundary.
- `send.text` is nonempty, free of NUL and at most 1 MiB of UTF-8; the
  SDK rejects a longer text as `invalid_request` before writing.
- `interrupt` requests cancellation of a running turn.
  - Its `command_result` follows the provider's acknowledgement.
  - The turn outcome can still be `completed` if the turn finished as the interrupt
    arrived.
  - Before dispatch, an interrupt rejects a pending send without turn boundaries.
  - An idle interrupt is accepted. With running sub-agents it [stops them](approvals.md#sub-agent-requests) first.
  - The core reads the acknowledgement even while the SDK reads no events.
  - Claude ignores an interrupt that arrives before a later turn's `system/init`. Every `init` of a stopped turn that is still open gets it again.
  - The turn ends once the newest one is acknowledged. A turn still waiting for its `init` stays open, at most 10 s. The 30 s below count from the first.
  - If the interrupt acknowledgement takes more than 30 s, the session drains with a provider failure.
- `set_mode` is accepted only between turns (`turn_active` otherwise) and reopens the
  provider on the same native session in the new mode; the new mode is reported once
  attested.
  - The core checks mode availability and acknowledgement before closing the current
    provider.
  - A rejected switch leaves the current session usable.
  - A fresh Codex thread returns `unsupported_operation` for `set_mode` before its first
    turn.
  - [Codex 0.175.0 creates the rollout on the first
    turn](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/request_processors/thread_processor.rs#L1791-L1799).
  - Codex also returns `unsupported_operation` when its effective reasoning effort is
    unset and cannot be carried across a reopen.
- `set_title` uses the provider's official path, else `unsupported_operation`.
- Precedence when commands meet: `close` over `interrupt` over `send`.
  After `close` or `cancel` the session is draining and rejects every
  further command with `session_closing`.
- Values such as `approval_mode`, `decision` and `next_mode` are open
  identifiers in commands: the SDK forwards them unchanged and the core
  decides. In core frames every enumeration is closed.
- `compact` takes no other member; a frame with one is rejected.

```jsonl
{"type":"compact","command_id":"c7"}
```

## Turns the CLI starts by itself

After a background agent or shell task ended, Claude can answer on its own, also while a message waits for its answer. A Codex child's result does not wake its parent.

- A core that shows such turns lists `provider_turns` in `hello.features`. An SDK then sends `provider_turns: true` in `open_session`. The app sets nothing.
- `turn_started` of such a turn has `command_id: null`. Its `turn_finished` names in `follows_turn_id` the user turn whose background work caused it, or null when unknown.
- At most one turn of the app is open. A turn of the CLI stays open beside it until its requests are settled, so more than one can be. `interrupt` and `turn_deadline_seconds` apply to all of them.
- The core shows at most 16 turns of the CLI whose `turn_finished` is not written yet. Further ones run unseen and their requests are refused.
- A request inside a turn of the CLI is bound to that turn. An automatic policy grants it only while a turn of the app is open too.
- A result with the CLI's `task-notification` origin and no message ID never ends a turn of the app.
- A missing message ID proves nothing. While background work ran or ended since the last result, or the user turn waits for its own `init`, the owner of the main agent's frames is unclear.
- The core then holds those frames until the CLI names the message or the result names its cause, at most 5 s, 64 frames or 1 MiB. A reply taken before the background work keeps the rest in the user turn.
- A sub-agent's request is held too when the SDK knows no sub-agent requests. Only approvals under an automatic policy are not held. They are decided at once.
- If the part of such a decision becomes a turn of the CLI, the grant is withdrawn. A request that reuses an ID withdraws the earlier card at once.
- At a bound the frames are shown as a turn of their own: an answer that cannot be placed. It ends when the message is named; the user turn then continues.
- A replay, a sub-agent's result and a record or request of another session change nothing.
- A result without any sign, when nothing is held, counts once and proves nothing. A result that names the message and whose answer no frame showed brings the answer with it.
- A result without any sign, after a reply that could not be placed, ends that turn. Without a new `init` within 10 s the core interrupts the CLI.
- Once the CLI accepted the interrupt and ended the turn of that message, the user turn ends as `failed` with `provider_error` and reason `answer_unassigned`.
- `send` is refused until then. A refused or unfinished interrupt ends the session.
- Without `provider_turns` none of this is shown, requests inside such a turn are refused, and the failure carries no reason. The user turn still never ends with another answer.
- One-turn runs end with their own result. A later turn of the CLI does not fail them.
- Events of a turn of the CLI can come before the `turn_finished` of the turn before it. Match them by `turn_id`.
