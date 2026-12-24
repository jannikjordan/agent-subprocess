# Host auth

Authentication methods, events and outcomes in the Python SDK.

## Host authentication

- `await client.auth_status("codex")` reads a snapshot.
- `await client.sign_out("codex")` explicitly signs out the selected CLI account and
  succeeds only when a fresh snapshot verifies `signed_out`.
- If the Codex profile is already signed out, the call succeeds without a logout
  request.
- After a successful logout reply, the core retries status verification for up to three
  seconds within the operation deadline.
- Sign-out stops reading account status on cancellation or deadline expiry.
- Logout RPC errors report a fixed description for recognized causes.
- The failure excludes provider error text and data.
- Both calls accept `deadline_seconds`.
- These calls act on the worker's installed CLI and its credential store.

The same status and sign-out calls accept `"claude"`. For the default
Claude credential store, auth leaves `CLAUDE_CONFIG_DIR` unset. A configured
store is passed to the CLI explicitly.

### Claude GUI sign-in

- On qualified Linux, macOS and Windows desktops, `client.start_sign_in("claude",
  method="gui")` lets Claude Code start its own browser flow on the CLI host.
- `AuthGuiStarted` confirms the CLI launch and carries only a sequence number.
- The CLI manages input, output and credentials.
- A fresh eligible status and a successful child exit are required for success.
- The SDK provides a terminal remedy when the GUI route cannot complete sign-in.

### Claude terminal sign-in

- If the caller has a terminal, use `client.start_sign_in("claude", method="terminal")`
  from a foreground controlling terminal on macOS or on Linux with child subreaper
  support, or an existing console on Windows.
- `AuthTerminalStarted` signals that the core launched the CLI with direct terminal
  handles.
- Complete the sign-in there.
- Whoever provides the terminal, such as an IDE or SSH session, can see what Claude
  prints just as when you run `claude auth login` there.

### Codex device sign-in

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

### Sign-in result

- `AuthResult` includes the operation's `outcome`, a `status`, an optional `plan` and an
  optional structured `error`.
- Status is `signed_out`, `signed_in_eligible`, `signed_in_ineligible` or `unknown`.
- A successful sign-in requires an eligible account.
- On cancellation, `cancellation` can report `accepted`, `missing_attempt` or
  `missing_acknowledgment`.
- The snapshot can show an account that finished signing in during cleanup.
- The terminal outcome still reflects the cancellation or timeout.

For Claude GUI sign-in, `auth_cleanup_unsafe` takes precedence over
cancellation or timeout. The account status is `unknown`. The core
continues cleanup and retains the store claim after returning the result.

### Check sign-in availability

- Use `list_providers(operation="auth")` and `entry.feature_status(operation="auth")`
  for the worker's candidate checks.
- Both providers return entries for status, browser, device, GUI, terminal and sign-out.
- Codex offers device sign-in.
- Claude offers GUI sign-in on qualified desktops and terminal sign-in when the caller
  provides supported handles.
- On macOS, the GUI route requires graphics access in the caller's login session.
- If that check fails, `gui_sign_in` reports `desktop_unavailable` and sign-in returns
  `auth_terminal_required` before launching login.
- Discovery can still report `not live-verified` for eligible sign-in and sign-out
  routes.
- The recorded live checks cover Codex device sign-in on Linux and macOS, including
  success and timeout from a Linux GUI host.
- Codex sign-out passed on macOS.
- Claude terminal sign-in, status and sign-out passed on Linux.
- Claude GUI sign-in and cancellation passed live on Linux and Windows and in a macOS
  Aqua session.
- An SSH caller on macOS received the terminal sign-in remedy before launch.
- Codex logout failed on the tested Linux profile without a Secret Service keyring.
- The library returned a fixed explanation for the provider's recognized failure reason.
- [Authentication
  verification](../evidence/accounts.md#host-authentication-qualification)
