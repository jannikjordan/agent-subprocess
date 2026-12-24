# Sign in to a provider

Check account status and offer the native sign-in flow.

## Sign in to the provider CLI

Use the host authentication API for account status and sign-out. Codex
sign-out also succeeds when the profile is already signed out. Codex logout
failed on the tested Linux profile without a Secret Service keyring. The
library returned a fixed explanation for the provider's recognized failure
reason.
[Host authentication](../session-contract.md#host-authentication)

Use `list_providers(operation="auth")` before offering sign-in. Read the
`auth_status` entry from `ProviderInfo.feature_status(operation="auth")`.
`cli_missing` calls for installing the official CLI. For `cli_too_old`,
show `ProviderInfo.version` and the feature's `minimum_version` so users
can choose which installation to upgrade. `auth_check_failed` means the
worker could not verify the installation or its account status.

## Codex device sign-in from a GUI

Before signing in, enable device code authorization in ChatGPT Settings >
Security. The user can open the Codex verification page on any device and
enter the displayed code there. Codex manages credentials on the CLI host.

Create one `DeviceSignIn` per dialog on the host's asyncio event loop. The
[sidebar example](../../examples/python/assistant_sidebar/device_sign_in.py)
calls `client.start_sign_in("codex", method="device")` and drains the event
stream while awaiting `session.wait()`. Its callbacks update the dialog
synchronously so the loop can keep processing events.

```python
from device_sign_in import DeviceSignIn

attempt = DeviceSignIn(
    client, dialog.show_challenge, dialog.clear_challenge, deadline_seconds=300,
)
```

Show each `AuthDeviceChallenge` URL and code only in the dialog of the
user who started the attempt. On an Open click, call
`attempt.open_verification_page(open_url)` with the host's browser opener.
The attempt uses the current SDK-validated URL and ignores clicks after
dismissal or completion. Tell the user to enter the code on the provider's
page.

Wire Cancel and dialog close directly to `attempt.dismiss()`. It marks the
attempt dismissed and clears the challenge in the same event-loop callback.
Queued challenges cannot repopulate the dialog. Keep retry disabled until
`attempt.task` settles and the sign-in context has exited. Await the task
for its result and treat `asyncio.CancelledError` as a dismissed dialog.
Have `clear_challenge`
remove both values from the dialog's in-memory state and disable Open,
even if the window has already closed. Keep challenge events, URLs and
codes out of logs, telemetry and durable state.

Use the returned `AuthResult.outcome` to detect completion and
`AuthResult.error.code` to select recovery guidance when an error is present.

| Result | GUI behavior |
| --- | --- |
| `succeeded` | Show the verified account state from `result.status`. |
| `auth_device_disabled` | Ask the user to enable device code authorization in ChatGPT Settings > Security, then retry. |
| `timeout` (`timed_out`) | Offer a fresh attempt and discard the old code. If the verification page reported an error, ask the user to check the Security setting as well. |
| `cancelled` | Leave the dialog dismissed. |

If the verification page reports an expired code while the attempt is
pending, dismiss the attempt through the same handler and wait for settlement
before offering a fresh code. A provider failure can return `auth_flow_failed`
without identifying expiry. Offer a retry with a new code.

Codex `method="browser"` returns `unsupported_setting` before CLI launch.
The [verification record](../verification.md#host-authentication-qualification)
covers Codex device sign-in on Linux and macOS, including success and
timeout from a Linux GUI host. Windows device sign-in is unverified.
The dialog example is tested offline.

## Claude Code sign-in

On Linux, macOS and Windows, check `gui_sign_in` in
`ProviderInfo.feature_status(operation="auth")` before offering Claude sign-in.
Claude Code opens a browser on the CLI host. The user must be able to access
that desktop. On macOS, run the app in the user's Aqua session. A plain SSH
session or system LaunchDaemon gets `desktop_unavailable` in the feature
check. Browser availability and callback completion are checked during the
sign-in attempt.

```python
async with client.start_sign_in("claude", method="gui", deadline_seconds=300) as sign_in:
    result = await sign_in.wait()
```

Show the result's error message if the attempt fails. For
`auth_terminal_required` or `unqualified_platform`, the action is
“Run `claude auth login` once in a terminal on this host, then try again.”
The SDK also supplies that guidance if a launched GUI attempt times out
with a signed-out or unknown account.
[Terminal sign-in API](../session-contract.md#host-authentication)
