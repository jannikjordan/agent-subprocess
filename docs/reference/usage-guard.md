# Usage guard

Check subscription headroom before running inference.

## Subscription usage guard

### Request and result

```python
from agent_subprocess import RunRequest, Prompt

request = RunRequest(provider="codex", cwd=".", prompt=Prompt.text("Summarize this task."),
                     max_used_percent={"weekly": 90})
```

The five-hour and seven-day windows are account-wide. The terminal `usage_readings` tuple includes only verified requested windows, in session then weekly order. Token and tool counts remain in `usage_summary`.

### Unavailable readings

| Requested reading | `on_unavailable="refuse"` (default) | `on_unavailable="allow"` |
| --- | --- | --- |
| Above threshold | `usage_headroom` | `usage_headroom` |
| Equal to or below threshold | Pass | Pass |
| Provider omits reading | `usage_unavailable` | Pass |
| Reported but unverified | `usage_unavailable` | `usage_unavailable` |

A reading is unverified if too old, tied to another account or missing live evidence. The specific account-mismatch refusals below return `auth_check_failed`.

A verified reading above its threshold takes precedence over unavailable readings. Both policies require a verified account (`auth_check_failed` otherwise).

Without provider and system evidence, the run returns `limit_unsupported` before CLI launch. See [provider status](#provider-guard-support).

### Probe failures

- A failed or unsettled probe without a specific diagnosis returns `usage_probe_failed`.
- A complete Claude auth status reply can report `auth_required` or
  `subscription_required` while the core still owns the probe process and its resources.
- Login failure, invalid routing, timeout, and cancellation stop the run.
- A guard on an excluded route raises `RunSettingError` with `limit_unsupported` at
  entry.
- An older core returns `core_error` as a terminal result and receives no request data.
- The guard cannot be combined with image input.

What a Codex reading proves:

- Codex reports its saved login's account and endpoint.
- The quota reading must match that account.
- The run launches within five seconds of the quota request, with the same
  credential-store and routing settings.
- Codex does not report the account the run uses; a login change in between can go
  unnoticed.
- A quota reading for another account returns `auth_check_failed`. The
  core checks the age again directly before it starts the process.
- The probe loads the user configuration of the
  [account folder](discovery-and-versions.md#account-folder) and the run does not.
- The guard returns `auth_check_failed` if a user or project setting selects the
  credential store, the login method or workspace, an account or identity feature, the
  proxy route or a profile.
- It recognizes them by name, so a new Codex setting whose name refers to a login also
  refuses.

What a Claude reading proves:

- Claude reports its sign-in and its usage in the process that then
  receives the prompt. The `started` event follows the delivery of the
  whole prompt. A refused run has no `started` event.
- Claude can reuse a reading for about a minute.
- The guard accepts a reading up to 90 seconds old.
- The reply carries no time.
- The age comes from `cachedUsageUtilization` in Claude's `.claude.json`, an
  undocumented Claude record that any process of the same user can edit.
- If a Claude version changes or drops the record, or its account or values differ from
  the reply, the reading is unavailable.
- The account and the organization that the running CLI names must match
  the ones in that file, including the organization's ID. Otherwise the
  run returns `auth_check_failed`.
- The usage record names its account but not its organization.
- The guard refuses a reading that is older than the account profile Claude last stored.
- If someone switches between organizations of one account and Claude does not store a
  new profile time, a reading of the previous organization can pass for up to 90
  seconds.
- Claude also renews that profile time now and then without a sign-in. The
  cached reading is then older than the profile, and guarded runs return
  `usage_unavailable` until Claude fetches its usage again, for up to about
  a minute. Retry the run after that.
- The account, the credential backend and the endpoint of the run are Claude's own
  statements.
- If Claude reports an API key as the source of the run, the core stops it.
- That report arrives after the prompt was sent, so it does not prevent the request.
- Only a guarded run lets Claude refresh its usage. It replaces
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` with `DISABLE_TELEMETRY`,
  `DISABLE_ERROR_REPORTING`, `DISABLE_AUTOUPDATER` and
  `DISABLE_FEEDBACK_COMMAND`, and keeps `DO_NOT_TRACK`. Claude may then
  also fetch release notes, availability checks and plugin sources, but
  sends no telemetry.

The worker owner must keep the executable, credential store and routing
stable across admission. Two concurrent runs can act on the same reading.
The library makes no quota reservation.

## Provider guard support

The guard is available on fresh ephemeral restricted `prompt_only`
runs with Claude Code 2.1.357 or codex-cli 0.180.0 or newer. These windows
have live evidence:

| Provider | macOS | Linux | Windows |
| --- | --- | --- | --- |
| Claude | weekly | session, weekly | session, weekly |
| Codex | weekly | weekly | weekly |

The tested account did not report the other windows. If a provider reports
one, a run that requests it is refused.
[Policy for missing readings](#subscription-usage-guard)

- Codex reads its quota in App Server just before `codex exec`.
- Claude reads it in the process of the run and depends on an undocumented Claude
  record.
- Excluded: configured, app-tools, persistent, resume and workspace-read routes, and image input.
- [What a reading proves](#subscription-usage-guard)
- [Run usage](usage.md#provider-run-accounting) covers token accounting.
- [Live witnesses](../evidence/usage.md#subscription-usage-guard)
