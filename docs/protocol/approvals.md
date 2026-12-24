# Approval messages

Handle manual approvals, provider decisions and configured approval policies.

The [example session](sessions.md#example-session) shows an approval request, its reply and resolution.

## Approvals

- An `approval_request` carries a core-assigned `request_id`, bound to one provider
  request in one provider process and turn, its `kind`, the `decisions` the core
  accepts, `preview_complete` and the exact `action` as structured provider data.
- Tool output and model text never become an action or a decision.
- The schema binds decisions and action members to the kind:

| `kind` | Decisions | Action members (required when the preview is complete) |
| --- | --- | --- |
| `tool` | `allow`, `allow_for_session`, `deny`, `cancel` | `tool`, `input`, `paths`; `rule` (session scope) whenever `allow_for_session` is offered |
| `question` | `answer`, `deny` | `questions` with their options |
| `plan_exit` | `accept`, `deny` | `plan`, `next_modes` (`ask`, `accept_edits`; never `plan`) |
| `command` | `accept`, `accept_for_session`, `decline`, `cancel` | Command preview: `command`, absolute `cwd`, optional `command_actions`. Network-only preview: `network.host` and `network.protocol`. Either can include `reason`. |
| `file_change` | `accept`, `accept_for_session`, `decline`, `cancel` | `changes`, each with its authoritative `diff` (and `move_path` for a move), `grant_root`; with a `grant_root`, `accept_for_session` is not offered |
| `permissions` | `grant`, `deny` | `permissions` |

When the action exceeded its cap or was not observed in full,
`preview_complete` is false (a request marked `truncated` is never
complete), the action may be partial, and only refusing
decisions (`deny`, `decline`, `cancel`) are offered: an app never
authorizes something it could not show.

## Codex command scope

- The core requests `exec_permission_approvals=false` and
  `request_permissions_tool=false` at each Codex launch.
- Codex 0.175.0 applies CLI overrides as session flags, then applies managed feature
  requirements, which can force either setting on.
- For command approval, the core checks `configRequirements/read` for unambiguous
  requirements that leave both flags disabled.
- It confirms experimental API access on the same connection through
  `collaborationMode/list`, since Codex can filter permission scope without that access.
- On a local request that passes these checks, a complete preview can offer plain
  `accept`.
- The core filters native decisions and omits policy amendments.
- If the requirements or transport checks leave scope uncertain, or the request has
  missing, ambiguous or extra permission scope, the preview is incomplete.
  The core then offers only `decline`, and `cancel` if Codex offered it.
- [CLI session flags](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/config/src/loader/mod.rs#L465-L470), [managed feature
  precedence](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/core/src/config/managed_features.rs#L193-L206), [transport
  filtering](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/transport.rs#L184-L205).

## Reply and resolution

- An `approval_reply` names one offered decision.
- The adapter checks the specific native request instance, its deadline, and the session
  state at the native write boundary.
- The command result reflects the write outcome.
- Applying an approval `cancel` closes the turn to further grants at the adapter.
- Withdrawal or replacement settles the invalidated instance as soon as the core
  receives the event.
- The core rejects a reply to a request that is not pending (never issued, already
  answered or withdrawn: reason `request_not_pending`), a decision or field that does
  not belong to the request's kind (`wrong_kind`, `field_not_allowed`) and a decision
  not offered (`decision_not_offered`), each as `invalid_request`.
- Every request ends with one `approval_resolved`: `answered`, `provider_withdrawn`,
  `timed_out` (`approval_timeout_seconds` denied it), `turn_ended`, `draining` or
  `attestation_failed`; the last three deny it.
- A provider request no decision covers is declined by the core and reported as a
  `notice` with reason `unsupported_request` and its `method`.

## Plan exit

An `accept` reply to Claude `plan_exit` must carry a `next_mode` from the request's `next_modes`.
Any other value returns `invalid_request` with reason `decision_not_offered`.
A valid `accept` in an ephemeral session returns `unsupported_operation`.

For persistent sessions:

1. The core sends the provider a denial with an interrupt. The reply says the plan was approved and work continues in a new turn.
2. The core denies remaining requests (`approval_resolved` with `turn_ended`) and ends the turn as `plan_accepted` with `next_mode`.
3. The core reopens the same native session in the selected mode. A provider that reports late starts `awaiting_attestation`.
4. The app's next `send` starts the work.

## Approval policy

- Policy vocabulary uses the independent `approval_policy` hello feature.
- SDKs omit an unset policy and require this bit before sending an explicit policy in
  either operation.
- A missing bit gives `core_error` without a request write.
- The bit grants no route eligibility.
- Qualified policy evidence is keyed by operation, provider, OS, mode, retention and
  policy value in `protocol/run-evidence.json`.
- Both providers support configured `auto_deny` on macOS, Linux and Windows.
- On those systems, Claude also supports configured `auto_approve` for eligible
  workspace `Read`, `Write` and `Edit` requests.
- Codex supports it for new files and edits inside the workspace.
- Interactive sessions support `auto_deny` only, in fresh ephemeral `ask` sessions.
- [Policy qualification](../reference/auto-approve-scope.md#optional-approval-policies)
