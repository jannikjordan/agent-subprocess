# Interactive sessions

Open an interactive session, send commands and follow turn boundaries.

- An interactive session is the third operation, opt-in feature `interactive`: one core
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
   `set_mode`, `set_title`, `close`) at any time; each gets exactly one
   `command_result` event.
4. The core writes `session_event` frames for the session and its turns.
5. After `close`, `cancel`, stdin EOF, a startup failure or the provider's
   exit, the core drains, cleans up and writes `finished` with a session
   result last.

| Direction | Frame | Schema | Content |
| --- | --- | --- | --- |
| SDK to core | commands | [session-command](../../protocol/schema/session-command.schema.json) | `command_id` and the command's fields |
| SDK to core | `cancel` | [cancel](../../protocol/schema/cancel.schema.json) | Drains like `close`, without a `command_result` |
| core to SDK | `session_event` | [session-event](../../protocol/schema/session-event.schema.json) | `session_ref`, `provider`, `sequence`, `kind`, `turn_id`, `data` |
| core to SDK, last | `finished` | [finished](../../protocol/schema/finished.schema.json) | `session`: `session_ref`, `provider`, `status`, `error`, `native_session_id`, optional [`auth_source`](inventory.md#provider-inventory) |

### Open session request

Use the [open-session schema](../../protocol/schema/open-session.schema.json).

| Field group | Members |
| --- | --- |
| Identity | `session_ref`, `provider`, `cwd` |
| Profile | `permissions` (`user_cli` or `app_tools`), `workspace_trusted`, `approval_mode` |
| Optional model and history | `model`, `effort`, `session`, `resume_session_id`, `title` |
| Bounds | Four [session bounds](flow-control.md#session-bounds) |
| Optional launch | `executable`, `env_passthrough`, `trust_workspace`, `acknowledge_unrestricted` |

[App-only sessions](app-tools.md#interactive-app-only-sessions) use their own shape.

### Example session

```jsonl
{"type":"hello","protocol":1,"core_version":"0.15.0","features":["auth","claude_gui_auth","operation_facts_v1","install_cli","run_user_cli","run_usage","turn_usage","max_turns","usage_headroom","image_input","session","interactive","interactive_event_credit","interactive_permission_modes","interactive_ephemeral","interactive_app_tools","app_tools_multi_server","app_tools_system_prompt","output_schema","reports","answer_deltas","workspace_trust","approval_policy","native_tools","tool_inventory","app_tools","auth_source","model_catalog","codex_model_aliases"]}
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
- The core reserves its telemetry variables and
  `CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS`.
- It excludes the latter from the child environment.
- Unknown or unavailable approval modes and a provider without interactive support
  return `unsupported_setting`.
- Another library writer on the same native session returns `session_busy`.
- `startup_timeout_seconds` (default 120) bounds the start until the session is ready;
  expiry finishes `timed_out` with `timeout`.

## Ephemeral sessions

- The SDK sends `session: "ephemeral"` only when hello advertises
  `interactive_ephemeral`.
- Otherwise the SDK returns `unsupported_setting` without writing the request.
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
- The SDK omits the acknowledgement for legacy modes.

## Workspace trust for configured sessions

Workspace trust for `user_cli`. `workspace_trusted: true` is the app's acknowledgement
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

## Codex store location

- Codex session open requires the SQLite directory to resolve within the claimed
  `CODEX_HOME`.
- The core checks managed requirements, the effective `sqlite_home` setting and the
  child environment before opening or resuming a thread.
- An external or unverifiable directory returns `unsupported_setting`.
- Keep the SQLite configuration stable while the App Server starts.
- Codex opens its thread store at launch, and its configuration RPCs read the current
  settings.

## Mode attestation

- The first `session` event reports the native session ID once known, the mode, model,
  workspace and title.
- `state` is `attested` once the core has checked the provider's mode and workspace.
- Codex reports these in the thread response.
- Claude sessions may start in `awaiting_attestation` until the first turn's
  `system/init`.

- The Claude adapter routes host prompts over stdio in both opt-in modes.
- `auto_review` requires `auto` and `full_access` requires `bypassPermissions` in
  `initialize.response.current_permission_mode` before the first user frame.
- Every explicit resume and mode-change reopen requires a matching initialize mode,
  including legacy modes.
- Claude may omit this field only on a fresh legacy session.
- The core checks mode, workspace and native ID in `system/init`.
- A valid pre-prompt report pins the ID and acquires the writer claim before any user
  frame.
- For resumes, reopens and opt-in modes, the core waits for the first turn's
  `system/init` before exposing approvals.
- It also checks mode reports in later `system/status` messages.
- On drift the core stops grants and turns, denies pending and arriving approvals while
  writable, and interrupts and drains to `unsupported_setting`.
- An active turn ends as `failed` with that error.
- A startup hook or native tool may already have run by the time the core sees a
  mismatch.
- A later `session` event reports attestation or reopen.

## Mixed versions

- Mixed versions: an SDK sends `open_session` only to a core that lists `interactive`.
- Against a core that does not, the SDK settles the session `failed` with
  `unsupported_setting` without writing a request and ends the core as after a failed
  handshake: the core works but does not offer the operation, so this is not
  `core_error`.
- An SDK that does not know `interactive` never sends session frames, and a core never
  sends a `session_event`, a session result or an interactive error code or reason to a
  run or an inventory.

### Commands and turns

- `command_id` is assigned by the SDK and unique within the session.
  - Every admitted command gets exactly one `command_result`, `accepted` or `rejected`
    with an error.
  - The core retains up to 16,384 distinct IDs, including IDs of rejected commands.
  - A reused ID is a frame error.
  - The next new ID after the limit is rejected with `command_limit` and the session
    ends `failed` with the same code.
- Turns run one at a time.
  - An accepted `send` yields `turn_started` with the core's `turn_id` and the command's
    ID; every event of the turn carries the `turn_id`, and `turn_finished` closes it
    exactly once with `completed`, `interrupted`, `failed` (with an error) or
    `plan_accepted` (with `next_mode`, see approvals).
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
  - An idle interrupt is accepted.
  - The core reads the acknowledgement even while the SDK reads no events.
  - If it takes more than 30 s, the session drains with a provider failure.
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
