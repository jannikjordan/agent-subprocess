# Host auth

Authentication methods, events and outcomes in the Python SDK.

## Sign-in methods

| Method | Provider | Host | Minimum CLI | Start event |
| --- | --- | --- | --- | --- |
| Device | Codex | Qualified routes | 0.178.0 | `AuthDeviceChallenge` |
| GUI | Claude | Qualified Linux, macOS, Windows desktops | 2.1.351 | `AuthGuiStarted` |
| Terminal | Claude | macOS, Linux with subreaper, Windows console | 2.1.351 | `AuthTerminalStarted` |
| Code | Claude | macOS, Windows, Linux with subreaper support. No desktop or terminal needed | 2.1.351 | `AuthCodeChallenge` |

See [authentication evidence](../evidence/accounts.md#authentication-route-observations).

## Subscription sign-in

- The library checks the selected CLI account before sending run prompts.
- Codex uses a one-shot App Server `account/read` probe.
- Claude Code uses `auth status --json`.
- The check reads account and plan, keeping identities and diagnostics out of results.
  The one exception is [the account address](#sign-in-end-and-account-address), and only
  when the app asks for it.

See [authentication errors](errors.md) for account remedies.

The check is a snapshot. Quota, workspace policy and concurrent sign-in
changes still affect what the provider accepts when a job starts.

[Codex account status](https://learn.chatgpt.com/docs/app-server#1-check-auth-state)
[Claude CLI authentication](https://code.claude.com/docs/en/cli-reference)

## Host authentication

| Call | Effect |
| --- | --- |
| `await client.auth_status("codex")` | Read an account snapshot |
| `await client.sign_out("codex")` | Sign out explicitly, succeeding only after a fresh `signed_out` snapshot |

Host auth checks candidates in discovery order and skips those failing the version floor or read-only compatibility checks. Explicit overrides are checked individually.

| Provider | Compatibility checks |
| --- | --- |
| Codex | App Server help, initialization and the account RPC used by the operation |
| Claude | Restricted status and a declared command before mutation |

Discovery can advance before mutation starts. Once a mutation starts, it stays bound to that executable and store.

### Sign-in end and account address

`auth_status` can tell two more things about a verified plan account. Both are `None`
otherwise, and in every sign-in, sign-out and inventory result.

```python
status = await client.auth_status("claude", include_identity=True)
status.sign_in_ends_at  # aware UTC datetime or None
status.account_email    # str or None
```

| Field | Claude | Codex | When it is filled |
| --- | --- | --- | --- |
| `sign_in_ends_at` | `loginExpiresAt` of `claude auth status --json` | Always `None` | The CLI reports a time with a time zone |
| `account_email` | `email` of the same status | `account.email` of the same `account/read` | Only with `include_identity=True`; at most 254 characters, no control characters |

- A Claude value that is missing, unreadable or reported twice is `None` and leaves the status as
  it is. A Codex reply with a repeated member is refused as a whole, as before.
- API keys, clouds, tokens from the environment and accounts without a supported plan give `None` for both.
- `sign_in_ends_at` is what the CLI said at that call. It can lie in the past and can change with the next sign-in.
- The address is personal data. It is in no `repr`, log, error or other result, but it is
  part of the value: storing or pickling an `AuthResult` stores it too.
- A core without the `account_identity` feature is older than the SDK and is refused, as for every operation.

Both calls accept `deadline_seconds` and operate on the worker's installed CLI and credential store.

If Codex is already signed out, no logout request is sent. After a successful logout reply, the core retries status verification for up to three seconds within the operation deadline.

Cancellation or deadline expiry ends the status reads. Recognized logout RPC failures use a fixed description without provider error text or data.

The same status and sign-out calls accept `"claude"`. For the default
Claude credential store, auth leaves `CLAUDE_CONFIG_DIR` unset. A configured
store is passed to the CLI explicitly.

### Claude status

- Status uses the restricted `auth status --json` probe and checks the reported
  configuration directory, exit code and signed-in state.
- The installed CLI must declare the mutation in its `auth --help` output.
- Logout requires a zero exit and a fresh signed-out snapshot, including when the
  account was already signed out.

### Claude GUI sign-in

Call `client.start_sign_in("claude", method="gui")`.

`AuthGuiStarted` confirms launch and carries only a sequence number. The SDK provides a terminal remedy when GUI sign-in cannot complete.

- GUI sign-in runs exactly `claude auth login` with null standard handles on qualified
  Linux, macOS and Windows hosts.
- The CLI opens the browser on the same host and handles the callback.
- Linux forwards `DISPLAY` and `DBUS_SESSION_BUS_ADDRESS` from the worker environment.
- The Unix process starts a new session without a controlling terminal.
- Windows uses a contained process without a console window.
- The core discards login output at the OS handles, including URLs and codes.

### macOS GUI requirements

- macOS GUI sign-in requires graphics access in the caller's own Aqua login session.
- A headless caller, such as a plain SSH session or a system LaunchDaemon, gets
  `desktop_unavailable` in inventory and `auth_terminal_required` before launch.
- A positive inventory check leaves browser and callback checks deferred.
- GUI sign-in requires safe cleanup, exit zero and a fresh eligible account from the
  same credential store.
- If the CLI needs a pasted code, finish sign-in with `claude auth login` in a terminal
  on the CLI host.

### Claude terminal sign-in

Call `client.start_sign_in("claude", method="terminal")` from the foreground terminal on macOS or Linux, or an existing Windows console.

`AuthTerminalStarted` signals launch with direct terminal handles and only a sequence number. Complete sign-in there. The core runs exactly `claude auth login`.

The terminal provider (IDE, terminal emulator or SSH) can see Claude's output as with `claude auth login`.

- A missing terminal or a background POSIX caller returns `unsupported_setting`.
- Linux refuses terminal sign-in without child subreaper support.

### macOS descendant cleanup

- On macOS, the core repeatedly lists descendants during GUI, terminal and code sign-in and cleanup.
- It watches observed descendants that leave Claude's process group without signalling
  their reusable process IDs.
- If any remains after the sign-in deadline and a short grace period, sign-in fails with
  unknown account state and skips the status probe.
- A descendant can keep running after sign-in ends, including one that reparented before
  the core observed it.
- Helpers launched by `launchd` are outside the login process tree.

### Claude mutation locking

- Claude mutations use the same OS-backed locking as Codex.
- The locks cover the configuration directory identity and the provider's shared native
  credential namespace.
- The core owns cancellation, cleanup, terminal mode restoration and the fresh status
  read after the SDK watchdog expires.
- Logout uses null handles.
- A failed terminal restore makes sign-in fail.
- [Claude authentication
  verification](../evidence/accounts.md#claude-host-authentication)

### Claude sign-in with a link and a code

Call `client.start_sign_in("claude", method="code")`. The core runs `claude auth login` over pipes.

| Member | Effect |
| --- | --- |
| `AuthCodeChallenge.url` | The provider's sign-in link, usable on any device |
| `await session.submit_code(code)` | Write the code once; returns `None`, `invalid_request` when nothing was written, or `auth_flow_failed` when the sign-in ended before the answer |

| Ending | `error.code` |
| --- | --- |
| The CLI did not accept the code | `auth_code_rejected` |
| No usable link within 30 seconds, or output the library cannot read | `unsupported_setting` |
| The CLI failed otherwise | `auth_flow_failed` |

Only the subscription sign-in is offered. A real code is tested on Linux only. See the [guide](../guides/sign-in.md#claude-sign-in-with-a-link-and-a-code).

### Codex device sign-in

**Prerequisite.** Codex device-code sign-in must be enabled in ChatGPT
Settings > Security (device code authorization). The library cannot enable it.

Codex host auth uses a dedicated restricted App Server over stdio and validates account RPC replies at runtime.

| Operation | Native behavior |
| --- | --- |
| Account status | `account/read` with `refreshToken=false` |
| Device sign-in | `chatgptDeviceCode`; user completes it in ChatGPT on any device |
| Device authorization disabled | `auth_device_disabled` |

```python
from agent_subprocess import AuthDeviceChallenge, Client

async def sign_in(client: Client, show_device_challenge):
    async with client.start_sign_in(
        "codex", method="device", deadline_seconds=300,
    ) as sign_in:
        async for event in sign_in.events():
            if isinstance(event, AuthDeviceChallenge):
                show_device_challenge(event.url, event.code)
        return await sign_in.wait()
```

- Show the challenge to the user who requested the login.
- Treat both values as transient and keep them out of host logs, transcripts and
  serialized application state.
- The event stream ends with one `AuthFinished`.
- You can call `wait()` without consuming the stream, and `cancel()` explicitly ends a
  pending attempt.
- Leaving the context cancels and cleans up an unfinished attempt.

### Codex method restrictions

- The SDK refuses `method="browser"` with `unsupported_setting` before CLI launch.
- The App Server's `chatgpt` browser flow stays guarded because Codex may cancel another
  login when it tries to claim the loopback callback on ports 1455 and 1457.
- Browser qualification needs a callback isolation mechanism.
- [Codex callback
  implementation](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/login/src/server.rs)

### Mutation locking

- The core binds the Codex executable, launch environment and home for the operation.
- Sign-in and sign-out hold OS-backed locks through process cleanup and verification.
- The locks cover the native file-store identity and the provider's OS account
  credential namespace, including when `auto` falls back to files.
- The shared native lock conservatively serializes mutations for different Codex homes
  in the same OS account.
- A CLI launched outside the library can still change the account.
- Codex manages its credentials.
- The library exposes the URL and code only in the transient challenge event and redacts
  them from every other output it produces, including results, errors, logs and
  transcripts.
- Codex's own log files and SQLite traces under the Codex home are CLI state outside the
  library's redaction guarantee.

### Sign-in result

- `AuthResult` includes the operation's `outcome`, a `status`, an optional `plan` and an
  optional structured `error`.
- Status is `signed_out`, `signed_in_eligible`, `signed_in_ineligible` or `unknown`.
- A successful sign-in requires an eligible account.
- On cancellation, `cancellation` can report `accepted`, `missing_attempt` or
  `missing_acknowledgment`.
- The snapshot can show an account that finished signing in during cleanup.
- The terminal outcome still reflects the cancellation or timeout.

For Claude GUI and code sign-in, `auth_cleanup_unsafe` takes precedence over
cancellation or timeout. The account status is `unknown`. For GUI, the core
continues cleanup and retains the store claim after returning the result.

### Check sign-in availability

- Use `list_providers(operation="auth")` and `entry.feature_status(operation="auth")`
  for the worker's candidate checks.
- Both providers return entries for status, browser, device, GUI, terminal, code and sign-out.
- Claude offers code sign-in when the CLI declares `auth login`.
- Discovery can still report `not live-verified` for eligible sign-in and sign-out
  routes.
- [Authentication
  verification](../evidence/accounts.md#host-authentication-qualification)

## Authentication source

Verified live on macOS arm64, Linux x86-64 and Windows x64:
`subscription` on inventory, restricted `prompt_only` runs, configured runs,
Claude app-only runs, ephemeral Claude app-only sessions and ephemeral Codex
chat. Claude chat reports `None`.
`api_key` has fake-CLI coverage only.
[Evidence](../evidence/accounts.md#authentication-source-qualification)

- `subscription` means the provider reported sign-in with a supported ChatGPT or Claude
  plan, regardless of how its token was obtained.
- `ProviderInfo.auth_source` reports `api_key` for Codex `apiKey` on an OpenAI auth
  route or Claude `api_key` and `api_key_helper` on a first-party route or when the
  provider is unspecified.
- Claude's explicit `oauth_token` method, third-party methods, signed-out accounts and
  unrecognized or conflicting evidence leave the field empty.
- Inventory can report an API key alongside a `subscription_required` error.

- Restricted and configured runs require a supported subscription and refuse API-key
  accounts. A restricted Claude run can take a [key from the application](api-key.md).
- Their results can report `subscription` once the selected route has verified the
  account.
- An earlier refusal leaves the result field empty, as does a later sign-in
  contradiction.
- The account's address, organization, plan and IDs never enter a result.

| Route | Evidence for `subscription` | Otherwise |
| --- | --- | --- |
| Restricted run | Account check before the run | Refused |
| Configured run | Account check, and Codex `account/read` or Claude's keyless `system/init` in the run's own process | Refused |
| Claude app-only run or session | Account check and the keyless `system/init` of the first turn | Refused |
| Codex chat | The `account/updated` notice Codex sends on its own, with a supported ChatGPT plan and the `openai` model provider | `None` |
| Claude chat | None | `None` |

- Chat accepts any account the CLI accepts, including an API key, so its `auth_source`
  never affects admission.
- `None` in a chat result can mean an API key, a sign-in the library does not recognize,
  or a session that ended before the evidence arrived.
- Use inventory to look up the category before a chat.

- A Claude chat stays at `None` because its stream does not name the credential in use.
- With `ANTHROPIC_AUTH_TOKEN` set, the `initialize` reply can still name the stored plan
  ([observation](../evidence/accounts.md#authentication-source-qualification)).
- A Codex mode switch starts a new process that has to report the account again.
- A reported plan or sign-in change, a completed login, another model provider, a
  reported API key or a rejected sign-in clears the value for the rest of the session.
- Codex names no account in its notice, so a switch between two accounts with the same
  plan can go unnoticed.

Source formats are documented in the [Codex App Server account API](https://learn.chatgpt.com/docs/app-server#auth-endpoints)
and the [Claude Code CLI reference](https://code.claude.com/docs/en/cli-reference).
