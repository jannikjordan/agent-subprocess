# Version negotiation

Check wire compatibility and gate opt-in fields on the core feature list.

| Feature | Request field | Opt-in core values | Rules |
| --- | --- | --- | --- |
| `reports` | `reports` | `report` event kind and member on any event | [Reports](structured-output.md#task-reports) |
| `output_schema` | `output_schema` | `structured_output`, `output_invalid` | [Schema](structured-output.md) |
| `session` | `resume_session_id` | `session_not_found`, `session_busy` | [Run retention](run.md#retention-and-resume) |
| `run_usage` | `run_usage: true` | `usage` event, terminal `usage_summary` | [Usage](events.md#run-usage) |
| `max_turns` | `max_turns` | `limit_unsupported`, `limit_turns`, `limits_hit`, `partial_text` | [Turn limit](run-limits.md#native-turn-limit) |
| `answer_deltas` | `answer_deltas: true` | Existing answer delta events | [Deltas](#answer-deltas) |
| `interactive` | `open_session` | Session frames, commands and interactive codes | [Sessions](sessions.md) |
| `interactive_ephemeral` | `session: "ephemeral"` | Ephemeral session | [Retention](sessions.md#ephemeral-sessions) |
| `interactive_permission_modes` | Elevated approval mode | Mode attestation | [Modes](#interactive-feature-bits) |
| `turn_usage` | Interactive operation | Optional `usage_summary` | [Events](session-events.md) |
| `chat_context` | `context_events: true` | `context` and `compaction` events | [Events](session-events.md#context-and-compaction) |
| `chat_compact` | `compact` command, `context_window` | A compaction turn | [Sessions](sessions.md#commands-and-turns) |
| `auth` | `auth` or auth inventory | Auth progress and result | [Auth](auth.md) |
| `account_identity` | `include_identity: true` on a status | `account_email` on its result | [Auth](auth.md) |
| `claude_gui_auth` | `method: "gui"` | `gui_started`, GUI eligibility | [Auth](auth.md) |
| `claude_code_sign_in` | `method: "code"`, `auth_code` | `code_challenge`, `code_answer` | [Auth](auth.md#sign-in-with-a-link-and-a-code) |
| `operation_facts_v1` | `operation_facts_v1: true` | Structured operation facts | [Auth inventory](auth.md#authentication-inventory) |
| `install_cli` | `install_cli` | Installer result | [Installation](inventory.md#install-cli) |
| `cli_update` | `cli_update` | Check or update result | [Updates](inventory.md#check-and-update) |
| `self_test` | `self_test` | Self test report | [Self test](inventory.md#self-test) |
| `chat_change` | `chat_change` | Delete and archive of a chat | [Delete and archive](../reference/delete-chats.md) |
| `windows_install` | `windows_install: true` | Windows installer sources | [Installation](inventory.md#install-cli) |
| `run_user_cli` | `permissions: "user_cli"` | Configured run support, `session_busy` without images or `max_used_percent` | [Configured runs](../reference/configured-run-behavior.md) |
| `usage_headroom` | `max_used_percent` | `usage_readings`, guard errors | [Limits](run-limits.md) |
| `image_input` | `images` | Image cleanup error | [Limits](run-limits.md) |
| `interactive_event_credit` | `event_window` | Credit protocol and command barrier | [Credit](event-credit.md) |
| `interactive_app_tools` | App-only `open_session` | App tool session events | [App tools](app-tools.md) |
| `app_tools_multi_server` | `app_tools.servers` | Named server events | [App tools](app-tools.md) |
| `app_tools_system_prompt` | `system_prompt` | App system prompt support | [App tools](app-tools.md) |
| `workspace_trust` | `workspace_trust` | Trust result | [Trust](workspace-trust.md) |
| `approval_policy` | `approval_policy` | Explicit policy support | [Approvals](approvals.md) |
| `native_tools` | `native_tools`, `artifact_dir` | Native tool refusals, artifacts | [Native tools](native-tools.md) |
| `tool_inventory` | `tool_inventory: true` | Tool inventory event and result | [App tools](app-tools.md#tool-inventory) |
| `app_tools` | `permissions: "app_tools"` | App tool events | [App tools](app-tools.md) |
| `auth_source` | No request option | Optional `auth_source` | [Inventory](inventory.md#provider-inventory) |
| `model_catalog` | `include_models: true` | Models or catalog error | [Inventory](inventory.md) |
| `model_names` | `model_names: true` on `list_providers` | Model entries with `family`, `is_latest`, `is_default` | [Inventory](inventory.md#model-catalog-extensions) |
| `codex_model_aliases` | `model_selector`, `model_literal` | `resolved_model`, model errors | [Inventory](inventory.md) |
| `chat_model_names` | `model_literal` on `open_session` | Model reasons on session errors | [Sessions](sessions.md) |
| `settings_check` | `check` | `checked` | [Settings check](run.md#settings-check) |
| `feature_status` | `feature_status` | `status` | [Status questions](run.md#status-questions) |
| `policy_decision` | `policy_decision: true` | `policy_decision` on approval events | [Approvals](approvals.md#approval-policy) |

## Versioning

- `hello.protocol` carries the protocol major version. These protocol pages and the
  schemas describe version 1. The schema IDs end in `/v1/`.
- Within a major version, changes only add optional fields.
  - Readers ignore fields they do not know.
  - Removing or retyping a field, or changing a rule in the protocol pages (`docs/protocol/`), needs a new major
    version.
  - These rules apply from the first release of protocol version 1.
- The core, the protocol and every SDK release together under one version number, and
  each SDK pins the exact core version it bundles.
  - A new error code or activity name is therefore a minor contract change: it is listed
    in the changelog, and an SDK only ever meets the values of its pinned core.
- `hello.core_version` is the core's release version.
- New request features are opt-in.
  - The core lists the request features it implements on the wire in `hello.features`.
  - The SDK sends an opt-in request field only if `hello.features` lists its feature. The core sends opt-in values only when the request carried its field.

- That is the core's guarantee, held by its conformance tests. SDKs pass frames on
  and check their shape, run and order.
- The core always sends `hello.features`.
- Inventory `features` needs no request opt-in.
- The core omits inventory `features` when the entry has no verified features.
- Requests without opt-in fields see the same statuses, codes, events, result fields
  and provider arguments as before.

## Answer deltas

- `answer_deltas=true` requires the `answer_deltas` hello bit.
  - SDKs omit false; the core treats an explicit false as absent and rejects non-booleans.
  - This bit adds a run selector, with no new event kind.
  - Default Claude `answer_delta` events remain valid without it.
  - Wire support does not establish a verified provider route.
  - [Delta contract](../reference/results-and-events.md#answer-deltas)

## Interactive feature bits

- The interactive session is opt-in as a whole (feature `interactive`): the
  `open_session` frame, the commands, `session_event`, the session result of `finished`
  and the codes `turn_active`, `session_closing` and `unsupported_operation` appear only
  in a session the SDK opened.
  - Configured runs and native tool requests can also carry an error `reason`.
  - A run uses `run_error_code`, an inventory uses the shared codes except resume
    errors, and a session uses `session_error`.
  - See [interactive sessions](sessions.md#interactive-sessions).
- An SDK requires `interactive_permission_modes` in `hello.features` before requesting
  `auto_review` or `full_access`.
  - Without it, the SDK returns `unsupported_setting` locally and sends no frame.
  - Provider inventory lists `interactive_auto_review` and `interactive_full_access`
    only for verified provider modes.
  - Version 0.5.1 advertises both features for compatible Claude Code and Codex
    installations.
  - Version 0.5.0 omits both and returns `unsupported_setting` before launch or mode
    switch.
  - The core adds no isolation in either elevated mode.
  - Codex `auto_review` uses Codex's own `workspace-write` sandbox.
  - Codex `full_access` disables Codex's sandbox.
  - [Verification](../evidence/interactive.md#interactive-release-evidence)
- Version 0.5.1 adds `interactive_ephemeral` to `hello.features`.
  - See [ephemeral sessions](sessions.md#ephemeral-sessions) for retention checks.
  - Version 0.5.1 does not implement `reports` or `output_schema`.
  - Later cores list both; see [structured output](structured-output.md#structured-output) and [task reports](structured-output.md#task-reports).
- `turn_usage` advertises optional `usage_summary` on session `usage` and
  `turn_finished` event data.
  - Both use the shared `run_usage` schema.
  - A missing summary indicates unknown usage.
  - The feature bit describes the wire fields, and interactive inventory carries route
    qualification.
