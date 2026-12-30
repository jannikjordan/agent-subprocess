# Sign in to a provider

Check account status and offer the native sign-in flow.

## Sign in to the provider CLI

Use the [host authentication API](../reference/host-auth.md#host-authentication) for account status and sign-out.

| Codex sign-out case | Result |
| --- | --- |
| Already signed out | Success |
| Tested Linux profile without Secret Service keyring | Failure with fixed explanation for recognized provider reason |

1. Before offering sign-in, call `list_providers(operation="auth")`.
2. Read `auth_status` from `ProviderInfo.feature_status(operation="auth")`.

| Result | What to do |
| --- | --- |
| `cli_missing` | Install official CLI |
| `cli_too_old` | Show `ProviderInfo.version` and feature's `minimum_version` so user can choose installation to upgrade |
| `auth_check_failed` | Show that worker could not verify installation or account status |

## Show when the sign-in ends and whose account it is

- `client.auth_status("claude")` fills `sign_in_ends_at` when Claude Code reports the end of
  the sign-in. An app can then ask the person to sign in again in time.
- `include_identity=True` also fills `account_email`, for example to show who is signed in.
  Show the address only to that person, and keep it out of logs.

[Fields and limits](../reference/host-auth.md#sign-in-end-and-account-address)

## Codex device sign-in from a GUI

Before signing in, enable device code authorization in ChatGPT Settings >
Security. The user can open the Codex verification page on any device and
enter the displayed code there. Codex manages credentials on the CLI host.

Create one `DeviceSignIn` per dialog on the host's asyncio event loop. The
[sidebar example](../examples/python/assistant_sidebar/device_sign_in.py)
calls `client.start_sign_in("codex", method="device")` and drains the event
stream while awaiting `session.wait()`. Its callbacks update the dialog
synchronously so the loop can keep processing events.

```python
from device_sign_in import DeviceSignIn

attempt = DeviceSignIn(
    client, dialog.show_challenge, dialog.clear_challenge, deadline_seconds=300,
)
```

### Show the challenge

1. Show each `AuthDeviceChallenge` URL and code only in the initiating user's dialog.
2. On Open, call `attempt.open_verification_page(open_url)` with the host's browser opener.
3. Tell the user to enter the code on the provider's page.

The attempt uses the current SDK-validated URL and ignores clicks after dismissal or completion.

### Dismiss or retry

```mermaid
flowchart TD
    A["Cancel or close"] --> B["attempt.dismiss()"]
    B --> C["Mark dismissed and clear challenge"]
    C --> D["Wait for task and context exit"]
    D --> E["Enable retry"]
```

- Wire Cancel and dialog close directly to `attempt.dismiss()`.
- Dismissal marks the attempt and clears the challenge in the same event-loop callback.
- Queued challenges cannot repopulate the dialog.
- Disable retry until `attempt.task` settles and the sign-in context exits.
- Await the task result. Treat `asyncio.CancelledError` as dismissal.
- Have `clear_challenge` remove URL and code from memory and disable Open, even after closure.
- ⚠️ Keep challenge events, URLs and codes out of logs, telemetry and durable state.

Use the returned `AuthResult.outcome` to detect completion and
`AuthResult.error.code` to select recovery guidance when an error is present.

| Result | GUI behavior |
| --- | --- |
| `succeeded` | Show the verified account state from `result.status`. |
| `auth_device_disabled` | Ask the user to enable device code authorization in ChatGPT Settings > Security, then retry. |
| `timeout` (`timed_out`) | Offer fresh attempt; discard old code. On verification page error, ask user to check Security setting too. |
| `cancelled` | Leave the dialog dismissed. |

If the verification page reports an expired code while the attempt is
pending, dismiss the attempt through the same handler and wait for settlement
before offering a fresh code. A provider failure can return `auth_flow_failed`
without identifying expiry. Offer a retry with a new code.

### Qualification

| Route | Status |
| --- | --- |
| Codex `method="browser"` | `unsupported_setting` before CLI launch |
| Device on Linux/macOS | ✅ including success and timeout from Linux GUI host |
| Device on Windows | Unverified |
| Dialog example | Offline tested |

[Verification record](../evidence/accounts.md#host-authentication-qualification)

## Claude sign-in with a link and a code

Use this route on a server without a desktop or terminal. The person opens the
link on any device and pastes the code the page shows back into your app.
Check `code_sign_in` in `ProviderInfo.feature_status(operation="auth")` first.

```python
async with client.start_sign_in("claude", method="code", deadline_seconds=900) as sign_in:
    async for event in sign_in.events():
        if isinstance(event, AuthCodeChallenge):
            show_link(event.url)
    result = await sign_in.wait()

# In the handler of your form, while the loop above runs:
refusal = await sign_in.submit_code(code)
```

| `submit_code` returns | Meaning |
| --- | --- |
| `None` | The CLI has the code. `wait()` says whether it accepted it. |
| `invalid_request` | Nothing was written: no code is awaited, or it has the wrong format. A wrong format can be corrected. |
| `auth_flow_failed` | The sign-in ended before the code's delivery was confirmed. `wait()` has the outcome. |

- A code is written once. A wrong or expired one ends the attempt:
  `auth_code_rejected` if Claude Code says so, else possibly `auth_flow_failed`.
  Start again for a new link.
- Show the link only to the person signing in, and keep link and code out of
  logs, telemetry and durable state.
- The library changes no credentials itself; the CLI does.
- Sign-ins that change Claude credentials run one at a time for each OS user,
  also with different `CLAUDE_CONFIG_DIR` folders. A second one gets `auth_busy`.
- The library points `BROWSER` at a program that does not exist, so nothing
  opens on the host. This is tested on macOS only.

## Which account folder counts

- Set `CLAUDE_CONFIG_DIR` or `CODEX_HOME` for a call to use another account.
- Sign-in, status, runs and chats all use that folder.
- An app with several accounts sets the variables before each call and changes them only
  after that call, sign-in or chat has started its core. They belong to the whole process.
- For accounts that work at the same time, use one worker process for each account.
- Details: [account folder](../reference/discovery-and-versions.md#account-folder).

## Claude Code sign-in

These steps are for `method="gui"`.

1. Before offering sign-in on Linux, macOS and Windows, check `gui_sign_in` in `ProviderInfo.feature_status(operation="auth")`.
2. Ensure the user can access the CLI host desktop, where Claude opens its browser.
3. On macOS, run the app in the user's Aqua session.

| macOS launch context | Feature check |
| --- | --- |
| Plain SSH or system LaunchDaemon | `desktop_unavailable` |

Browser availability and callback completion are checked during the sign-in attempt.

```python
async with client.start_sign_in("claude", method="gui", deadline_seconds=300) as sign_in:
    result = await sign_in.wait()
```

### Recover from failed sign-in

Show the result's error message on failure. For these cases, run `claude auth login` once in a terminal on this host, then retry:

- `auth_terminal_required`
- `unqualified_platform`
- Launched GUI attempt times out with signed-out or unknown account (SDK supplies same guidance).

[Terminal sign-in API](../reference/host-auth.md#host-authentication)
