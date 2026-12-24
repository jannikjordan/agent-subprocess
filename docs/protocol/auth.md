# Host authentication

Send host authentication operations and interpret their progress and results.

- The SDK requires `auth` in `hello.features` before sending an auth request or an auth
  inventory.
- The initial `auth` frame identifies its `auth_id`, `provider` and `action` (`status`,
  `sign_in` or `sign_out`).
- It carries `deadline_seconds` and may override the executable.
- Sign-in also requires `method` (`browser`, `device`, `gui` or `terminal`).
- Authentication rejects executable argument prefixes.
- The route check can refuse a method before starting a CLI.

## Authentication inventory

- If hello also advertises `operation_facts_v1`, the SDK sends `"operation_facts_v1": true` on an auth inventory request.
- Each entry must then include `operation_facts_v1.auth` with `minimum_version` and a
  nullable `reason`: `cli_missing`, `cli_too_old`, `auth_check_failed` or
  `unsupported_setting`.
- A detected path and parsed version are reported in the existing `executable` and
  `version` fields, including when a candidate fails the version floor.
- A legacy request receives the existing inventory shape with string-or-null
  `feature_checks.auth`.
- A core advertising `claude_gui_auth` also includes `operation_facts_v1.gui_sign_in` on
  opt-in auth inventory.
- It contains a nullable `reason`.
- A null reason means the Claude candidate passed preflight, with browser and callback
  checks deferred.
- On macOS, if the desktop access check fails, inventory reports `desktop_unavailable`
  and a GUI sign-in request finishes with `auth_terminal_required` before login launch.
- The SDK requires `claude_gui_auth` before sending `method="gui"`.

## Progress and result

- Progress frames have type `auth_event`, repeat the auth identity and carry a
  contiguous `sequence` starting at 1.
- The core sends `started` before at most one `browser_challenge`, `device_challenge` or
  `terminal_started`, or `gui_started`.
- Sensitive challenge values exist only in their event payloads.
- Both Claude launch events carry an empty `data` object.
- `gui_started` follows confirmed child launch.
- The CLI's standard handles are separate from the protocol transport.
The core can send a keepalive while waiting.

```jsonl
{"type":"auth_keepalive"}
```

- This frame carries no progress or sequence number and lets the core detect a
  disconnected stdout reader.
- The last line has type `finished` with an `auth` member, exclusive of the run,
  inventory, session and trust result members.
- It repeats the auth identity and carries `outcome`, `status`, `plan`, `error` and
  `cancellation`.
- See the [request and result schema](../../protocol/schema/auth.schema.json) and the
  [event schema](../../protocol/schema/auth-event.schema.json).

## Cancellation and frame errors

- `cancel` or stdin EOF stops the operation.
- Invalid attributable requests return `invalid_request`.
- Unattributable initial frames exit without a provider launch.
- Invalid mid-operation input stops the provider and reaps its process before
  settlement.
- On invalid core output, the SDK closes stdin, discards output and lets the existing
  watchdog settle the transfer.
- A watchdog expiry leaves the core responsible for its process tree and locks.
- Codex cancellation waits briefly for a late login ID when necessary, attempts the
  provider cancel RPC when it has an ID, and reaps the App Server before taking any
  follow-up snapshot.

## Claude GUI cleanup and verification

- For Claude GUI sign-in, unsafe cleanup takes precedence over invalid input,
  cancellation and deadlines.
- The core returns `auth_cleanup_unsafe` with an unknown account and skips verification.
- The core retains ownership and the store claim while it continues cleanup after
  reporting that result.
- With safe cleanup, invalid input wins over cancellation, which wins over the deadline.
- After confirmed launch the core reads fresh status on a separate verification budget
  even if the operation was interrupted.
- It reports an ineligible account as `subscription_required`, unreadable status as
  `auth_check_failed`, and a verified signed-out account as `auth_terminal_required`
  when no interruption wins.
- A fresh probe also runs if the Unix exec gate opened before the launch could be
  confirmed.
- Timeout results retain `timed_out` even if status verifies an eligible account.
- A watchdog result always has unknown status.
- Timeout guidance depends on whether the SDK validated `gui_started`.
