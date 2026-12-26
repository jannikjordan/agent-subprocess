# Workspace trust operations

Inspect and change provider-native workspace trust through the core.

## Workspace trust

- The SDK requires `workspace_trust` in `hello.features` before sending a workspace
  trust request.
- The operation has its own `operation_id`, provider, action, workspace and deadline.
- It accepts cancel or stdin EOF and returns one `finished.workspace_trust` result.
- That result is exclusive of the run, inventory, session and auth result members.
- The [workspace trust schema](../../src/protocol/schema/workspace-trust.schema.json)
  defines the request and the independent mutation and helper states.

Workspace trust uses the provider CLI's profile permission model. The host
is responsible for profile permissions and must exclude other writers
through readback and helper shutdown. Path alias checks and replacement
detection still apply.

## Workspace trust request

- The core advertises `workspace_trust` in its protocol 1 hello when it understands the
  operation.
- Clients check that bit before sending the [workspace trust
  request](../../src/protocol/schema/workspace-trust.schema.json).
- The bit describes wire support.
- Each provider and OS combination has a separate activation gate.

- The single `workspace_trust` request carries an operation ID, provider, absolute
  folder, action, deadline and maintenance-window assertion.
- Actions are `inspect`, `grant` and `revoke`.
- A mutation preview sets `dry_run` and returns an opaque action-bound token.
- An apply request requires the matching token and `consent: true`.
- Cancel the operation using the usual control frame.

- The core emits one `finished` envelope with a `workspace_trust` result keyed by
  operation ID and provider.
- A success carries a typed report and a failure carries a redacted error.
- A preview can carry `preview_note`.
- The optional field `splits_hard_links` is true when the preview proposes replacing a
  hard-linked store or a verified change has split its links.
- The result omits internal staging diagnostics.
- The error's `message` has a 256-character limit.
- Every terminal result carries independent states for mutation and helper teardown.
- Partial dispatch or loss of the terminal envelope may leave both states uncertain.
- See [the SDK workflow](../guides/workspace-trust.md#maintain-native-workspace-trust)
  for admission and recovery.
