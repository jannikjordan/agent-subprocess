# Sign in status

Provider account checks and native sign-in behavior.

## Sign-in methods

| Method | Provider | Host | Minimum CLI | Start event |
| --- | --- | --- | --- | --- |
| Code | Claude | macOS, Windows, or Linux with subreaper support; real code tested on Linux only | 2.1.351 | `AuthCodeChallenge` |
| Device | Codex | Qualified routes | 0.178.0 | `AuthDeviceChallenge` |
| GUI | Claude | Qualified Linux, macOS, Windows desktops | 2.1.351 | `AuthGuiStarted` |
| Terminal | Claude | macOS, Linux with subreaper, Windows console | 2.1.351 | `AuthTerminalStarted` |

See [authentication evidence](../evidence/accounts.md#authentication-route-observations).

## Subscription sign-in

- The library checks the selected CLI account before sending prompt text.
- Codex uses a one-shot App Server `account/read` probe.
- Claude Code uses `auth status --json`.
- The check reads the authenticated account and its plan, and keeps returned identities
  and diagnostics out of results.

See [authentication errors](errors.md) for account remedies.

The check is a snapshot. Quota, workspace policy and concurrent sign-in
changes still affect what the provider accepts when a job starts.

[Codex account status](https://learn.chatgpt.com/docs/app-server#1-check-auth-state)
[Claude CLI authentication](https://code.claude.com/docs/en/cli-reference)

## Host authentication

Host auth checks candidates in discovery order and skips those failing the version floor or read-only compatibility checks. Explicit overrides are checked individually.

| Provider | Compatibility checks |
| --- | --- |
| Codex | App Server help, initialization and the account RPC used by the operation |
| Claude | Restricted status and a declared command before mutation |

Discovery can advance before mutation starts. Once a mutation starts, it stays bound to that executable and store.

### Codex device sign-in

**Prerequisite.** Codex device-code sign-in must be enabled in ChatGPT
Settings > Security (device code authorization). The library cannot enable it.

Codex host authentication uses a dedicated restricted App Server over stdio. The core checks App Server help, requires Codex 0.178.0 or newer, and validates account RPC responses at runtime.

| Operation | Native behavior |
| --- | --- |
| Account status | `account/read` with `refreshToken=false` |
| Device sign-in | `chatgptDeviceCode`; user completes it in ChatGPT on any device |
| Device authorization disabled | `auth_device_disabled` |

[Python GUI flow](../guides/sign-in.md#codex-device-sign-in-from-a-gui) · [Codex App Server authentication](https://learn.chatgpt.com/docs/app-server#authentication)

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

### Claude status

- Claude Code host auth requires 2.1.351 or newer.
- Status uses the restricted `auth status --json` probe and checks the reported
  configuration directory, exit code and signed-in state.
- The installed CLI must declare the mutation in its `auth --help` output.
- Logout requires a zero exit and a fresh signed-out snapshot, including when the
  account was already signed out.

### Claude GUI sign-in

- GUI sign-in runs exactly `claude auth login` with null standard handles on qualified
  Linux, macOS and Windows hosts.
- The CLI opens the browser on the same host and handles the callback.
- Linux forwards `DISPLAY` and `DBUS_SESSION_BUS_ADDRESS` from the worker environment.
- The Unix process starts a new session without a controlling terminal.
- Windows uses a contained process without a console window.
- The core discards login output at the OS handles.
- It does not collect URLs or codes.

### macOS GUI requirements

- On macOS, the core checks for graphics access in the caller's own login session.
- A caller in an Aqua session can use the GUI route.
- A headless caller, such as a plain SSH session or a system LaunchDaemon, gets
  `desktop_unavailable` in inventory and `auth_terminal_required` before launch.
- A positive inventory check leaves browser and callback checks deferred.
- GUI sign-in requires safe cleanup, exit zero and a fresh eligible account from the
  same credential store.
- If the CLI needs a pasted code, finish sign-in with `claude auth login` in a terminal
  on the CLI host.

### Terminal sign-in

- Terminal sign-in launches exactly `claude auth login` in the caller's foreground
  controlling terminal on macOS and Linux or existing console on Windows.
- This includes terminals supplied by IDEs, terminal emulators, and SSH.
- A missing terminal or a background caller on POSIX returns `unsupported_setting`.
- Linux also refuses sign-in if child subreaper support is unavailable.
- The library passes direct handles and emits an empty terminal-started event.
- Whoever provides the terminal can see what Claude prints, just as when the user runs
  `claude auth login` there.

### macOS descendant cleanup

- On macOS, the core repeatedly lists descendants during GUI and terminal sign-in and
  cleanup.
- It watches observed descendants that leave Claude's process group without signalling
  their reusable process IDs.
- If any remains after the sign-in deadline and a short grace period, sign-in fails with
  unknown account state and skips the status probe.
- A descendant can keep running after sign-in ends, including one that reparented before
  the core observed it.
- Helpers launched by `launchd` are outside the login process tree.
- [Claude CLI reference](https://code.claude.com/docs/en/cli-reference)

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
  accounts.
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
