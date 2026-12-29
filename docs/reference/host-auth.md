# Host auth

Authentication methods, events and outcomes in the Python SDK.

## Sign-in methods

| Method | Provider | Host | Minimum CLI | Start event |
| --- | --- | --- | --- | --- |
| Device | Codex | Qualified routes | 0.178.0 | `AuthDeviceChallenge` |
| GUI | Claude | Qualified Linux, macOS, Windows desktops | 2.1.351 | `AuthGuiStarted` |
| Terminal | Claude | macOS, Linux with subreaper, Windows console | 2.1.351 | `AuthTerminalStarted` |
| Code | Claude | No desktop or terminal needed | 2.1.351 | `AuthCodeChallenge` |

See [authentication evidence](../evidence/accounts.md#authentication-route-observations).

## Host authentication

| Call | Effect |
| --- | --- |
| `await client.auth_status("codex")` | Read an account snapshot |
| `await client.sign_out("codex")` | Sign out explicitly, succeeding only after a fresh `signed_out` snapshot |

Both calls accept `deadline_seconds` and operate on the worker's installed CLI and credential store.

If Codex is already signed out, no logout request is sent. After a successful logout reply, the core retries status verification for up to three seconds within the operation deadline.

Cancellation or deadline expiry ends the status reads. Recognized logout RPC failures use a fixed description without provider error text or data.

The same status and sign-out calls accept `"claude"`. For the default
Claude credential store, auth leaves `CLAUDE_CONFIG_DIR` unset. A configured
store is passed to the CLI explicitly.

### Claude GUI sign-in

On qualified Linux, macOS and Windows desktops, call `client.start_sign_in("claude", method="gui")`. Claude starts its browser flow on the CLI host and manages input, output and credentials.

`AuthGuiStarted` confirms launch and carries only a sequence number. Success requires fresh eligible account status and a successful child exit. The SDK provides a terminal remedy when GUI sign-in cannot complete.

### Claude terminal sign-in

Call `client.start_sign_in("claude", method="terminal")` from a foreground controlling terminal on macOS, Linux with child subreaper support, or an existing Windows console.

`AuthTerminalStarted` signals launch with direct terminal handles. Complete sign-in there. Whoever provides the terminal, such as an IDE or SSH session, can see Claude's output as with `claude auth login`.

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

Only the subscription sign-in is offered. See the [guide](../guides/sign-in.md#claude-sign-in-with-a-link-and-a-code).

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

For Claude GUI and code sign-in, `auth_cleanup_unsafe` takes precedence over
cancellation or timeout. The account status is `unknown`. For GUI, the core
continues cleanup and retains the store claim after returning the result.

### Check sign-in availability

- Use `list_providers(operation="auth")` and `entry.feature_status(operation="auth")`
  for the worker's candidate checks.
- Both providers return entries for status, browser, device, GUI, terminal, code and sign-out.
- Codex offers device sign-in.
- Claude offers GUI sign-in on qualified desktops and terminal sign-in when the caller
  provides supported handles.
- Claude offers code sign-in when the CLI declares `auth login`. A real code is tested on Linux only.
- On macOS, the GUI route requires graphics access in the caller's login session.
- If that check fails, `gui_sign_in` reports `desktop_unavailable` and sign-in returns
  `auth_terminal_required` before launching login.
- Discovery can still report `not live-verified` for eligible sign-in and sign-out
  routes.
- [Authentication
  verification](../evidence/accounts.md#host-authentication-qualification)
