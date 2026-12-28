# Protocol and interactive sessions

How the SDK and core exchange messages for runs and chats.

## Protocol

One core process handles a run, a provider inventory or an interactive
session.

Every line is one UTF-8 JSON object with a `type` field, terminated by
`\n`. The core writes only protocol lines to stdout.

Diagnostics go to
stderr, which the SDK drains and discards unless a debug option is set.

| Direction | Message | Content |
| --- | --- | --- |
| core to SDK, first line | `hello` | `protocol` (integer major), `core_version`, `features` (the opt-in request features the core implements) |
| SDK to core | `run` | `run_id`, `provider`, `cwd`, `prompt` (text), `model`, `effort`, `permissions`, `deadline_seconds` (the remaining budget), optional `executable` |
| SDK to core | `list_providers` | `include_usage`, `deadline_seconds`, optional `executables` per provider |
| SDK to core | `cancel` | Request cancellation. Closing stdin has the same effect. |
| core to SDK | `event` | `run_id`, `provider`, `sequence`, `kind`, `text`, `activity` |
| core to SDK, last line | `finished` (run) | Full `RunResult`: `run_id`, `provider`, `status`, `text`, `error` with `code` and `message`, `native_session_id`, `actual_model`, `usage` |
| core to SDK, last line | `finished` (inventory) | `providers`: two entries, `codex` then `claude`, with `error`, `limits` and `usage_status` each |

Executable overrides keep today's semantics: an absolute path, or an
absolute path followed by fixed launcher arguments, for both operations.

### Handshake and feature negotiation

The SDK checks `hello` before sending anything.
A missing, malformed or incompatible `hello` fails with `core_error`, and no provider starts.
Conformance tests assert that no fake CLI was launched.

Within a major version, changes only add optional fields. Readers ignore unknown fields.

1. The core always sends `hello.features` to advertise opt-in request features.
2. The SDK sends an opt-in field only if the core advertised that feature.
3. The core sends an opt-in value (event kind, result field or error code) only for requests that opted in.
4. The core holds that guarantee; an SDK does not check it again.

Inventory `features` needs no request opt-in. The core omits it when the provider lacks interactive support.

The SDK assigns the run ID, so it can route events before the first core line arrives.
The core echoes it in every event and result.

### Frame bounds

| Sender | Maximum line | Covers |
| --- | --- | --- |
| SDK | 8 MiB | 1 MiB prompt after JSON escaping |
| Core | 32 MiB | 4 MiB answer snapshot with worst-case escaping |

| Invalid frame | Handling |
| --- | --- |
| Longer, unterminated or otherwise invalid core frame before `hello` | SDK kills core and reports `core_error`. |
| Invalid core frame after `hello` | SDK reports `core_error`, drains and discards stdout to EOF and closes stdin. |
| Invalid SDK operation frame the core can attribute | Failed `finished` with `invalid_request` before any provider starts. |
| Unattributable SDK frame | Core exits with status 2. SDK reports `core_error`. |
| Invalid later SDK frame | Core stops operation, cleans up and emits failed `finished` with `invalid_request`. |

Settlement after an invalid core frame follows [deadlines and cancellation](lifecycle.md).
See [frame errors](../protocol/transport.md#frame-errors) for the full table.

### Truncated streams

| Overflow | Behavior |
| --- | --- |
| SDK queue at 128 pending events | SDK drops further live updates. |
| Core writer | Core sets `truncated: true` on `finished`, never an event. |

If either side truncated, the SDK emits one `activity` event with `stream_truncated` immediately before `finished`.
Public sequence numbers stay contiguous.
A conformance case overflows both queues in one run.

### Interactive sessions

Python has exposed interactive sessions since 0.5.0. The future C# and Node.js
SDKs use the same core contract.

The `session` operation is opt-in. The core advertises `interactive` in
`hello.features` and, per provider, in the inventory entry's `features` only
when that provider's checks pass.

An SDK sends session frames only after it
sees the feature. A new SDK on an old core, or a provider with the feature
off, gets `unsupported_setting` before any provider starts.

| Direction | Message | Content |
| --- | --- | --- |
| SDK to core | `open_session` | `session_ref`, provider, `cwd`, `permissions` (`user_cli` or `app_tools`) |
| SDK to core | commands: `send`, `approval_reply`, `interrupt`, `set_mode`, `set_title`, `close` | each carries an SDK-assigned `command_id` |
| core to SDK | `command_result` | exactly one per command: `accepted`, or `rejected` with a typed code |
| core to SDK | events | session, turn start and finish, answer deltas and snapshots, tool calls, approval requests and resolutions, plan, usage, title, notice |
| core to SDK, last line | `finished` | always last |

The `user_cli` profile takes workspace consent and an approval mode.
The `app_tools` profile takes app server configurations and requires a fresh ephemeral Claude session.
See [wire fields](../protocol/sessions.md#interactive-sessions).

Wire enums for modes, decision kinds, tool categories and event kinds are
opaque to the SDKs. Only the core knows what a provider does.

Tool output, approval actions and titles are content. In core-to-SDK output they appear
only in event payloads.

Content in any message, including titles in requests
and commands, stays out of diagnostics and of SDK `repr` and default log
output.

#### Turns

One turn at a time. A `send` during a running turn is rejected
with `turn_active`; the app waits for `turn_finished` or interrupts the
active turn. Every event of a turn
carries its `turn_id`, and `turn_finished` closes it exactly once.

#### Approval modes

`ask`, `accept_edits` and `plan` shipped in 0.5.0.
Version 0.5.1 adds `auto_review` and `full_access` for both providers. The
core adds no isolation in either mode.

Codex `auto_review` keeps Codex's
`workspace-write` sandbox. Codex `full_access` disables the Codex sandbox.
A mode change in a persistent session reopens the provider between turns
on the same native session and expires process-scoped grants.

#### Retention

Interactive chat is persistent by default. Version 0.5.1
added ephemeral chat.

See the
[CLI version requirements](../reference/chat-sessions.md#interactive-sessions).
Ephemeral chats cannot resume, set a title or switch modes.

#### Attestation

The core compares what the provider reports with what
was requested and fails closed on any difference.

##### Codex

Before the first prompt, the thread response must show the
requested sandbox, approval policy, approvals reviewer, `cwd` and
runtime roots.

On resume, a metadata-only read on the same connection
verifies the local environment and its roots. The stored thread workspace must equal the requested one.

A stored thread workspace that differs on resume is `permission_denied`.

Any other difference, an effective `cwd` mismatch included, is
`unsupported_setting`. No turn starts and the provider closes.

Codex `ask` and `accept_edits` both map to workspace-write with approval on
request and the user as reviewer, because workspace-write already edits
inside the workspace without asking. `plan` is read-only.

##### Claude

Claude must report the expected mode in `initialize` on resume or
reopen. A fresh session in a base mode can proceed if the report is
missing.

The core checks mode and workspace again in `system/init`
before granting approvals.

When `system/init` arrives during the first
turn, the prompt and hooks can run before that check.

#### Approvals

Each request has an opaque, core-assigned ID bound to its
provider process, turn and item. The core offers only decisions it can
honor and shows the exact action.

Anything outside the supported set
(MCP elicitation, dynamic tool calls, unknown requests) is declined by the
core with a typed notice.

Stale, duplicate or unoffered replies are
rejected and never forwarded. Persistent grants and policy amendments are
never offered.

Tool output and model text never appear as decision data.

If the action to approve is cut off by a cap or was never observed (for example a patch
without its item data), the request is marked incomplete and only denial
or cancellation is offered.

When the provider withdraws a request, the ID
is invalid from that moment: the core emits `approval_resolved` and
rejects any later reply instead of forwarding it.

#### Closing

On `close`, cancel, SDK exit, deadline or provider exit the
core denies every open and newly arriving request while the provider
channel is writable, interrupts, closes provider stdin, waits a bounded
grace period and falls back to process containment.

A provider that has
already exited needs no denial.

Provider reading never waits on the SDK's
event queue, so an app that stops reading cannot hang a close. Droppable
events are coalesced or counted.

On ordinary completion every queued
non-droppable frame (approvals, `command_result`, the final snapshot and
`turn_finished`) is written before `finished`.

On an explicit `close` the
core may discard queued events it cannot deliver within the grace period;
it reports the count in an `events_discarded` notice before `finished`.

#### Persistence and handoff

Persistent chats use the native CLI history.

A fresh Codex thread can report an ID before its first turn creates a
saved rollout. The app can offer Resume after a completed turn and
handles `session_not_found` if the stored thread is missing.

A library-side claim allows one library writer per
native session (`session_busy` on contention), and each provider's own
locking or live-session listing is used where it exists.

The library never
lists sessions and never reads transcript or history files. The app may
supply a native ID it obtained, and the library resumes it.

Authorization
stays with the app: it decides that this user, provider, account and
workspace may resume that ID, as for one-shot resume.

Codex also checks the
stored thread workspace against the requested one. Claude has no
workspace metadata to check, and the live-session check the core runs for
it is advisory only.

Titles are set
only through official CLI paths; a provider without one reports the
operation as unsupported.

#### User configuration and environment

The `user_cli` profile is not a
sandbox. It forwards a fixed allowlist of environment variables plus the
names the app lists, and it forces telemetry off.

Both providers require `workspace_trusted: true`, the
app's acknowledgement. For Codex the library never overrides trust.

An explicitly untrusted workspace is refused with `unsupported_setting` and
no app option changes that. An undecided workspace is refused unless the
app also sets `trust_workspace`.

Codex then records trust in the user's
`config.toml`, as the native CLI does, and the app should ask its user
first.

#### Current limits

No transcript restore on resume, plain-text user
input only, and one active turn at a time.
