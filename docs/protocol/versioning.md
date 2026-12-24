# Version negotiation

Check wire compatibility and gate opt-in fields on the core feature list.

## Versioning

- `hello.protocol` carries the protocol major version. This page and the
  schemas describe version 1. The schema IDs end in `/v1/`.
- Within a major version, changes only add optional fields.
  - Readers ignore fields they do not know.
  - Removing or retyping a field, or changing a rule on this page, needs a new major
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

| Feature | Request field | Opt-in core values |
| --- | --- | --- |
| `reports` | `reports` | `report` event kind and member on any event |
| `output_schema` | `output_schema` | `structured_output`, `output_invalid` |
| `session` | `resume_session_id` | `session_not_found`, `session_busy` |

- An SDK treats an unsolicited opt-in value as a frame error.
- The core always sends `hello.features`.
- Inventory `features` needs no request opt-in.
- The core omits it when the entry has no verified features.
- Requests without opt-in fields see the same statuses, codes, events, result fields
  and provider arguments as before.

## Run usage

- The SDK adds `run_usage:true` to a run request when `hello.features` lists
  `run_usage`.
  - The core then may send `event.kind="usage"` and `finished.result.usage_summary`.
  - The usage event requires `usage_summary` and omits `text`, `activity` and `report`.
  - Other event kinds cannot carry the summary.
  - Both payloads use the same seven nullable unsigned 64-bit counts.
  - Requests without the opt-in receive legacy frames.

## Native turn limit

- A positive `max_turns` integer requires `max_turns` in hello.
  - The core accepts exact integral JSON numbers such as `1.0`.
  - The number token uses the [shared exact decimal limits](structured-output.md#structured-output), including a 64-byte limit on its spelling.
  - Omit the field by default.
  - An older core receives no request when a cap is set.
  - A core that refuses the cap sends `limit_unsupported` with a remedy.
  - A verified cutoff sends `failed` with `limit_turns`, `limits_hit` set to
    `["max_turns"]` and `partial_text` set to the bounded answer earned before cutoff.
  - Both fields are required for that outcome.
  - The wire schema caps `partial_text` at 4,194,304 Unicode characters.
  - The core enforces a 4 MiB UTF-8 answer budget when building the text.
  - These codes and fields require the request opt-in and do not change protocol major
    1.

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
  - See [opening](sessions.md#opening) for retention checks.
  - The release does not implement `reports` or `output_schema`.
  - Later cores list both; see [structured output](structured-output.md#structured-output) and [task reports](structured-output.md#task-reports).
- `turn_usage` advertises optional `usage_summary` on session `usage` and
  `turn_finished` event data.
  - Both use the shared `run_usage` schema.
  - A missing summary indicates unknown usage.
  - The feature bit describes the wire fields, and interactive inventory carries route
    qualification.

## Usage snapshots

- A usage event replaces the previous reading.
- An all-null observation clears it.
- The core retains accepted accounting before trying to enqueue the event and omits the
  terminal summary if every count is unknown.
- A terminal result from the core is authoritative, including when it omits the summary.
- If the SDK must synthesize a terminal result, it uses the latest validated reading.
- The SDK keeps received usage events through ordinary queue overflow.
- A full usage reserve coalesces its newest pending event into the latest snapshot.
- The terminal frame bypasses this reserve.
- Discovery rows for `run_usage` and `live_usage` use the existing `[feature, profile, retention]` shape and qualify default options.
- Request tags are local to the SDK and have no wire representation.
