# Host authentication

Send host authentication operations and interpret their progress and results.

Example device sign-in with synthetic challenge data:

```jsonl
{"type":"auth","auth_id":"id","provider":"codex","action":"sign_in","method":"device","deadline_seconds":10}
{"type":"auth_event","auth_id":"id","provider":"codex","action":"sign_in","sequence":1,"kind":"started","data":{}}
{"type":"auth_event","auth_id":"id","provider":"codex","action":"sign_in","sequence":2,"kind":"device_challenge","data":{"url":"https://auth.openai.com/codex/device","code":"ABCD-1234"}}
{"type":"finished","auth":{"auth_id":"id","provider":"codex","action":"sign_in","outcome":"succeeded","status":"signed_in_eligible","plan":"plus","error":null,"cancellation":null}}
```

- The SDK requires `auth` in `hello.features` before sending an auth request or an auth
  inventory.
- The initial `auth` frame identifies its `auth_id`, `provider` and `action` (`status`,
  `sign_in` or `sign_out`).
- The `auth` frame carries `deadline_seconds` and may override the executable.
- Sign-in also requires `method` (`browser`, `code`, `device`, `gui` or `terminal`).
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
- The GUI sign-in entry contains a nullable `reason`.
- A null reason means the Claude candidate passed preflight, with browser and callback
  checks deferred.
- On macOS, if the desktop access check fails, inventory reports `desktop_unavailable`
  and a GUI sign-in request finishes with `auth_terminal_required` before login launch.
- The SDK requires `claude_gui_auth` before sending `method="gui"`.

## Progress and result

- Progress frames have type `auth_event`, repeat the auth identity and carry a
  contiguous `sequence` starting at 1.
- The core sends `started` before at most one `browser_challenge`, `code_challenge`,
  `device_challenge`, `terminal_started` or `gui_started`, and one `code_answer` per submitted code.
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
- The terminal `auth` result repeats the auth identity and carries `outcome`, `status`, `plan`, `error` and
  `cancellation`.
- `include_identity` is valid with `action: "status"` only (feature `account_identity`). The
  SDK sends it with every status, true or false.
- A succeeded status of a verified plan account carries `sign_in_ends_at` (RFC 3339 UTC, Claude
  only) when the request had the member, and `account_email` when the member was `true`.
- The core omits a member it cannot fill, and both in every other result. A status without
  `include_identity` gets the result an SDK of an earlier release reads.
- `error.message` is the sentence for the app, chosen by the code and the route, with any
  timeout hint. It never carries CLI or provider text.
- See the [request and result schema](../../src/protocol/schema/auth.schema.json) and the
  [event schema](../../src/protocol/schema/auth-event.schema.json).

## Sign-in with a link and a code

- `method="code"` answers with `code_challenge`, whose `data` is `{"url": ...}`. It follows once the CLI has printed both the link and its code prompt.
- While the sign-in runs, the SDK may send `{"type":"auth_code","code":"..."}`. Every other operation treats that frame as invalid.
- The core answers each with `code_answer`, after `started`: `error_code` and `message` are null if it wrote the code, else `invalid_request` with the reason. A refusal leaves the sign-in running.
- A sign-in that ends first may leave a code unanswered; the SDK then cannot say whether it was written.
- A code over the length limit is refused and discarded without forwarding, and so is every code past the few that may wait.
- The core trims the code, checks its length and characters and writes it once, as one line, to the CLI's stdin.
- The link counts only when nothing but whitespace follows the code prompt. Later non-whitespace output before a code is written ends the attempt.
- A core advertising `claude_code_sign_in` has this route.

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

For Claude GUI sign-in, apply these outcomes in order:

| Situation | Result |
| --- | --- |
| Unsafe cleanup | `auth_cleanup_unsafe`, unknown account, skip verification; core retains ownership and claim while continuing cleanup. |
| Safe cleanup, invalid input | `invalid_request` |
| Safe cleanup, cancellation | `cancelled` |
| Safe cleanup, deadline | `timed_out` even if status verifies an eligible account |
| No interruption wins, ineligible account | `subscription_required` |
| No interruption wins, unreadable status | `auth_check_failed` |
| No interruption wins, verified signed-out account | `auth_terminal_required` |

After confirmed launch, read fresh status on a separate verification budget even if interrupted. A fresh probe also runs if the Unix exec gate opened before launch confirmation.

A watchdog result always has unknown status. Timeout guidance depends on whether the SDK validated `gui_started`.
