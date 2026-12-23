# Integrate with an existing Python project

Run the [offline example](../examples/python/analysis_job/README.md) to see a
complete request before connecting your own script, local web app or job
worker. These examples use the [public Python API](session-contract.md).
Follow the [personal-use scope](#personal-use) for
subscription-backed runs.

## Model catalog and family selectors

Call `await client.list_providers(operation="run", include_models=True)`
to get the installed CLI's model list on each `ProviderInfo`. Omitting
`operation` selects run inventory when `include_models=True`. Auth and
interactive inventory ignore the flag.

Each `ModelInfo` has an `id`, a native launch selector in `model`,
a display name and the CLI's reported effort levels. `context_window` is
`None` when the CLI omits it. `models=None` means unrequested or unavailable,
and `models=()` means the CLI returned an empty catalog. A failed catalog
probe sets `model_catalog_error` alongside the installation and account facts.
Use `feature_status(operation="run", permissions="user_cli")` to check
whether a configured run is eligible for Codex family selection. Each run
checks its own catalog.

In a configured Codex `RunRequest`, a bare lowercase word such as
`model="luna"` selects the newest eligible ID for that family. Use
`model_literal=True` to pass an alphabetic ID verbatim. Values with digits,
dots or hyphens already pass through literally. An unreadable catalog,
missing family, ambiguous order or unsupported effort produces a typed
`RunResult.error` before the prompt is sent. Restricted runs accept literal
IDs and refuse family selectors.

`RunResult.resolved_model` reports the concrete ID selected for a Codex
family, including if the run later fails. For literal Codex IDs and Claude
names such as `haiku`, it echoes the supplied selector. `actual_model`
reports the provider's observed model when available. `resolved_model`
is `None` when omitted, unresolved or returned by an older core.

## Personal use

The subscription-backed integration is for personal, non-commercial
automation. Sign in to the installed CLI with your own account and use its
documented interfaces for one-shot runs or interactive chat. Keep customer
data out of both. The providers' account terms prohibit sharing your
subscription or credentials, including routing other people's requests
through your account.
[Codex CLI docs](https://learn.chatgpt.com/docs/non-interactive-mode) ·
[Claude Code CLI docs](https://code.claude.com/docs/en/headless) ·
[OpenAI terms](https://openai.com/policies/eu-terms-of-use/) ·
[Anthropic terms](https://www.anthropic.com/legal/consumer-terms)

## Set up the worker

1. Install the library with its core: the
   [platform wheel](versioning.md#install-a-release-wheel), or a
   [source install](versioning.md#install-from-source) with
   `AGENT_SUBPROCESS_CORE_PATH` set by your deployment.
2. Use a supported host with the official provider CLI installed and
   authorized for the intended workload. Check the [compatibility record](providers.md)
   for the OS and permission profile, and what the compatibility checks cover. On Windows, install
   the native executable and run with Python's default Proactor event loop.
3. Resolve the provider, model, effort, deadline and workspace from trusted
   application settings. Validate model and provider choices against the
   app's allowlist. Resolve workspace paths against the configured root for
   the job.
4. Choose the prompt source in the application. Use `Prompt.text(...)` for
   inline instructions. Use `Prompt.from_file(...)` to load a trusted file
   in Python and send its contents as the starting prompt. Use a text prompt
   such as `Read task.md and follow its instructions.` with `workspace_read`
   when the CLI itself should open a file relative to its working directory.
   Python-side file loading uses the application's own permissions.

## Install the provider CLI

Call `list_providers(operation="auth")` and check `ProviderInfo.installer`
separately from the CLI detection status. A missing CLI can have an
available installer. An older core may omit installer availability.

Show the provider and `installer.source` before asking the user to confirm.
After confirmation, call `await client.install_cli(provider)`. The helper
runs the official installer as the worker's OS user on Linux x86-64 and
macOS arm64. On Intel macOS and Windows, show `installer.setup_url` for
manual setup. If `installer.reason` or the install error reason is
`package_managed_installation`, direct the user to the existing package manager.
Update custom executable overrides externally or change the path in the client.

On `installer_no_change`, the destination was absent or its binary content
stayed the same. On `installer_selection_mismatch`, the installer changed
and verified the destination but ordinary discovery would select a different
CLI or no CLI. Use `result.destination.executable` as an explicit override
if the user wants that installation. Recheck inventory after failures,
timeouts or cancellation before retrying. [Installer details](providers.md#official-cli-installers)

## Sign in to the provider CLI

Use the host authentication API for account status and sign-out. Codex
sign-out also succeeds when the profile is already signed out. Codex logout
failed on the tested Linux profile without a Secret Service keyring. The
library returned a fixed explanation for the provider's recognized failure
reason.
[Host authentication](session-contract.md#host-authentication)

Use `list_providers(operation="auth")` before offering sign-in. Read the
`auth_status` entry from `ProviderInfo.feature_status(operation="auth")`.
`cli_missing` calls for installing the official CLI. For `cli_too_old`,
show `ProviderInfo.version` and the feature's `minimum_version` so users
can choose which installation to upgrade. `auth_check_failed` means the
worker could not verify the installation or its account status.

### Codex device sign-in from a GUI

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
The [verification record](verification.md#host-authentication-qualification)
covers Codex device sign-in on Linux and macOS, including success and
timeout from a Linux GUI host. Windows device sign-in is unverified.
The dialog example is tested offline.

### Claude Code sign-in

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
[Terminal sign-in API](session-contract.md#host-authentication)

## Wait for a one-shot result

This example loads instructions from a trusted file chosen by the application.
The settings values come from the consuming project.

```python
from pathlib import Path

from agent_subprocess import Client, Prompt, Provider, RunRequest, RunResult


async def analyze(
    client: Client,
    *,
    provider: Provider,
    model: str,
    effort: str,
    workspace: Path,
    trusted_prompt_file: Path,
) -> RunResult:
    return await client.run(
        RunRequest(
            provider=provider,
            model=model,
            effort=effort,
            cwd=workspace,
            permissions="prompt_only",
            prompt=Prompt.from_file(trusted_prompt_file),
            deadline_seconds=120,
        )
    )
```

Check `result.status` before using `result.text`. Translate a failed result
with `result.error.code` through the application's existing error handling.
If the analysis also needs workspace files, grant the verified read profile
and pass their paths in the instructions. A standalone script can call the
coroutine with `asyncio.run(...)` at its entry point. Inside an async worker
or web server, await it on the existing event loop.

Read `result.usage_summary` for available per-run counters. When streaming,
replace your current reading on each `usage` event, including fields that
become unknown. Pass a job identifier in
`RunRequest.tags` to correlate events, approvals and the result in your
application. [Run usage and tags](session-contract.md#run-usage-and-tags)

Only fresh ephemeral Claude `workspace_read` runs on macOS accept a native
turn limit. Check `max_turns` in
`ProviderInfo.feature_status(operation="run", permissions="workspace_read")`.
Catch `RunSettingError` at operation entry and handle `limit_unsupported`
in the terminal result as well. A `limit_turns` result includes any
available partial answer in `result.partial_text`.
[Native turn limit](session-contract.md#native-turn-limit)

Set `session="persistent"` in `RunRequest` to let the provider save the
conversation. To continue it, pass the saved `native_session_id` as
`resume_session_id` on a new persistent request. Follow the
[resume authorization rules](session-contract.md#sessions).

## Structured results and task reports

Use `RunRequest.output_schema` for a final object validated by the core,
and check `result.structured_output` after success. Apply application
validation and authorization before acting on that object. Use
`RunRequest.reports` for model-reported milestones, which remain unverified
claims. Codex reports are verified on fresh ephemeral `prompt_only`.
Both providers support schemas for fresh ephemeral `prompt_only` runs on
macOS, Linux and Windows. Fresh persistent and resumed `prompt_only` runs
support schemas with either provider on the same platforms.
Claude reports are supported on all three `prompt_only` routes on macOS and
await live qualification on Linux and Windows.
On a supported route, supply the schema on each invocation that needs validation.

Catch `RunSettingError` around operation entry for schema, report and
explicit delta requests. Check `ProviderInfo.feature_status()` before
offering a selection, including feature combinations. See the
[structured output](session-contract.md#structured-output),
[task reports](session-contract.md#task-reports) and
[answer delta](session-contract.md#answer-deltas) contracts for limits.

## Stream an assistant response

Connect a personal assistant to the app's existing stream. Build the
request from your message and page context you can send to the provider.
The browser app handles display and safe Markdown rendering.

```python
from collections.abc import AsyncIterator

from agent_subprocess import Client, RunEvent, RunRequest


async def assistant_events(
    client: Client, request: RunRequest
) -> AsyncIterator[RunEvent]:
    async with client.start(request) as session:
        async for event in session.events():
            yield event
```

Append `answer_delta` and replace the current answer on `answer_snapshot`.
Restricted Codex runs emit completed snapshots only. Interactive Codex chat
also emits deltas, as do configured runs with `answer_deltas=True`. Use
`event.run_id` to correlate each delta and snapshot with its run when several
runs share one stream. [Streaming by route](session-contract.md#events-and-results)
On `finished`, use the terminal result as the authoritative final answer and
status. Feed `activity` into the progress UI. Some providers or
runs produce no progress between start and completion. On disconnect, close
the iterator so a request-scoped session can cancel and clean up. For work
that should outlive the connection, run it in the app's worker and subscribe
to the app's job events from the browser.

## Embed an interactive chat

Open one `AssistantSession` per chat with
`await client.open_session(SessionRequest(...))`. The app owns the UI, the
transcript and who can use the chat. Check `ProviderInfo.features` for
`interactive`. The handle can arrive before provider readiness. Start
reading `events()` immediately and let either readiness or a terminal
result end the app's startup indicator.
Use the [console example](../examples/python/assistant_sidebar/README.md)
to exercise the flow with a fake Codex App Server.

### Choose the workspace

Resolve the workspace against directories this user may use, then set
`workspace_trusted=True` after the user trusts it. The `user_cli` profile
loads applicable user and workspace settings, instructions, skills, hooks,
MCP servers and plugins. The selected mode and the worker's OS permissions
govern what the provider can do. Use an independent host boundary if your
app needs isolation. Telemetry is off. The core forwards an environment
allowlist plus the variable names you pass in `env_passthrough`. Include
the names a trusted hook or server needs to work.

Claude starts without a workspace trust dialog. Codex also applies its own
trust decision, checking the exact working directory before the Git root.
An explicitly untrusted workspace returns `unsupported_setting` with
reason `workspace_untrusted`. An undecided workspace returns the same
refusal unless `trust_workspace=True`. Ask the user before setting it
because Codex can persist a trust entry in its configuration. The core
rechecks the decision after the thread opens.

Choose `ask`, `accept_edits` or `plan`. From 0.5.1, both providers also
offer `auto_review` and `full_access`. Check `ProviderInfo.features` for
`interactive_auto_review` or `interactive_full_access` before offering the
mode. For each `full_access` request, pass `acknowledge_unrestricted=True`
after getting the user's consent. The library adds no isolation in either
elevated mode. Codex `auto_review` keeps Codex's `workspace-write` sandbox.
Codex `full_access` disables Codex's sandbox.

In Codex, both `ask` and `accept_edits` allow ordinary workspace writes
without prompting. The core checks Codex workspace and permissions before
the first prompt. It holds Claude approvals until it has checked Claude's
startup report. Claude's first prompt and hooks can run before the final
startup check.
[Workspace and mode contract](session-contract.md#workspace-and-modes)

### Run turns and render events

A successful open yields a ready `SessionState`, then turn events after
the app sends a message. The stream ends with `SessionFinished`. A refused
open can yield `SessionFinished` as its first event, with no
`SessionState`. Read `SessionFinished.result.error` for startup refusals.
For example, Codex workspace refusal has `error.code == "unsupported_setting"`
and `error.reason == "workspace_untrusted"`.

1. Keep one `events()` iterator for the entire session. Read it through
   `SessionFinished`, which carries the terminal result. Start accepting
   messages after `SessionState` reports readiness. Claude can report
   `awaiting_attestation` before the first turn.
2. Send plain text with `await session.send(text)`. Check the
   `CommandResult` for acceptance and catch `SessionError` for local or
   transport failures. Use `TurnStarted.command_id` to associate the
   accepted send with its `turn_id`. Wait for `TurnFinished` before
   sending again or switching modes. To stop the current turn, call
   `interrupt()` and wait for its outcome. Follow-up messages during a
   turn return `turn_active`.
3. Append answer deltas as they arrive and replace the completed message
   with its snapshot. Correlate tool updates by `call_id`. Display
   available diffs, plans and titles as data. Escape provider text for
   the rendering surface. Deltas and progress updates can be dropped
   under load, so use completed snapshots and tool events to reconcile
   the display.
4. To end the chat, leave the async context or call `close()`. The core
   denies pending approvals while the provider channel is writable and
   cleans up the process. Use the terminal result to report how it ended.

### Ask for approval

Render the structured `ApprovalRequest.action` and its scope. Offer only
decisions in `ApprovalRequest.decisions`. When `preview_complete` is
false, show that the preview is incomplete and offer refusal only. Use
`reply(request_id, decision, ...)` with the opaque ID of that exact
request and check the returned command result. Let the event reader keep
running while the user decides. Remove the prompt when `ApprovalResolved`
arrives, including after withdrawal or expiry. The core rejects late
replies. Set `approval_timeout_seconds` if an unanswered prompt should expire.

| Request kind | Action and scope to show | Decisions when offered |
| --- | --- | --- |
| Claude `tool` | Tool name, full input and paths | `allow` for the displayed call, `deny`, or `cancel` to deny and interrupt |
| Claude or Codex `question` | Exact questions and options | `answer` with answers keyed as requested, or `deny` |
| Claude `plan_exit` | Plan text and proposed next mode | `deny`, or in a persistent chat, `accept` with `next_mode="ask"` or `"accept_edits"`. |
| Codex `command` | Command, working directory and action details, or the host and protocol of a network-only request | `accept` for this request, `decline` or `cancel`. Show the native process scope if `accept_for_session` is offered. |
| Codex `file_change` | Authoritative patch, paths and any `grant_root` | `accept`, `accept_for_session`, `decline` or `cancel`. With a grant root, `accept` grants writes under that root for the native process and `accept_for_session` is omitted. |
| Codex `permissions` | Requested filesystem and network permissions | `grant` for the exact displayed set for this turn, or `deny` |

In a persistent Claude chat, accepting a plan exit ends the turn and
reopens the session in the selected mode. In an ephemeral chat, offer only
`deny` even if `decisions` includes `accept`. If `accept` is absent from
`decisions`, the core rejects it first with `invalid_request` and reason
`decision_not_offered`. An otherwise valid `accept` in an ephemeral chat
returns `unsupported_operation`.

The core declines unsupported native requests, such as Codex MCP
elicitation, and emits a notice. A mode change reopens the provider
process, expiring outstanding approval IDs and process-scoped grants.
[Command and approval contract](session-contract.md#turns-and-approvals)

### Resume and hand off

Interactive chats are persistent by default. To keep a chat out of native
session history, pass `session="ephemeral"` in `SessionRequest` with a
[supported CLI version](session-contract.md#interactive-sessions). Choose
the approval mode at open. Ephemeral chat cannot resume, set a title or
change approval modes. The app manages its own transcript in either case.

For a persistent chat, save the native UUID from
`SessionState.native_session_id` alongside the provider, workspace, store
and the app's authorization for that chat.
Use the same account, workspace and store on resume. Pass the saved UUID
in `SessionRequest.resume_session_id`, or accept an authorized ID the
user supplies from the native CLI. A fresh Codex thread can report an ID
before its first turn creates a saved rollout. For a new Codex chat,
wait for `TurnFinished.outcome == "completed"` before offering Resume.
If `SessionFinished.result.error.code` is `session_not_found` on resume,
show that the native history is unavailable and offer to start a new chat.
Keep the app's transcript available. The SDK has no history listing or
transcript restore. On a successful resume, show the app's stored
transcript or identify the session that continued. Inline selections
as text. The SDK accepts text messages and has no attachment input.

Pass `title` when opening or use `set_title()` between turns if the CLI
supports it. A resumed Claude session may have an unknown title.
The core holds one library writer claim per OS user, provider store and
native ID until cleanup. On `session_busy`, close the other writer
before retrying. Codex also enforces its native writer lock. Claude's
check is advisory, so close the app session before opening it in the
terminal and close the terminal session before reopening it in the app.

Linux writer claims live at `<account-home>/.agent-subprocess/claims`, with
0700 directories and empty 0600 files. The OS account database selects the home;
`HOME` and XDG overrides do not move claims. Unsafe ownership, writable home
ancestry or symlinks cause `core_error`; stop operations before repairing them.
For upgrade or rollback from the old Linux layout (0.5.0 and 0.5.1), stop all
library operations for the account, including fresh interactive sessions,
then switch all callers together. No lock transfer is needed; native IDs and
provider stores are unchanged. NFS homes require trusted administration and
working `flock`, with no cross-host guarantee.
[Claim validation and recovery](protocol.md#session-writer-claims)

Use the native resume command with the ID to hand off a persistent session.
Close the current writer before opening the other app. A Claude TUI handoff
requires accepting workspace trust before continuing the conversation.
[macOS checks](verification.md#interactive-release-evidence)
and [Linux and Windows checks](verification.md#interactive-rows-on-linux-and-windows-2026-12-18)
[Titles and handoff contract](session-contract.md#closing-titles-and-resume)

## Run from an existing job queue

- Let the queue own the durable job ID and the worker own each live
  session. Map the job and attempt IDs to the library's run ID. Native IDs
  are optional diagnostic metadata.
- Deliver events through the app's job stream and store the result after
  checking its terminal status. For a machine-readable handoff, request
  `output_schema` on a supported route, then authorize the validated object
  in the app before taking an action.
- Route cancellation to the worker that owns the live session.
  Base retry decisions on the error and any side effects of the previous
  attempt. On worker loss, use the queue's reconciliation and retry policy.
  A native provider session ID identifies conversation history. The queue
  supplies the state needed to recover a job.

Use the app's transcript retention and access rules. Keep raw tool output and
provider diagnostics out of browser responses. See the [integration checks](verification.md#consuming-project-checks)
before enabling a live entry point.

### Check native tools for a background run

Use the operation-scoped inventory for the worker and provider that will
run the job.

```python
_, claude = await client.list_providers(operation="run")
checks = {
    item.name: item
    for item in claude.feature_status(operation="run", permissions="prompt_only")
}
search = checks["web_search"]
if search.available:
    result = await client.run(RunRequest(
        "claude",
        workspace,
        Prompt.text("Use web search to find the official Python documentation on context managers."),
        native_tools=["web_search"],
    ))
else:
    print(search.message)
```

Pass a candidate list to `feature_status(native_tools=[...], operation="run")`
to check it against the rest of the selection. Treat `live_verified=False`
as a provisional route. Restricted Codex runs refuse `web_search` before launch.
See the [provider tool table](providers.md#native-tools)
for tool reach and runtime limits.

## Maintain native workspace trust

The Python SDK exposes async `Client.inspect_workspace_trust`,
`Client.grant_workspace_trust` and `Client.revoke_workspace_trust`. Native
trust persists in the selected worker profile. Later provider sessions can
load workspace settings, instructions, hooks and tool servers based on
that trust. The separate `workspace_trusted` run acknowledgement still
applies to each configured run.

Native trust grants and revocations passed live for Codex and Claude Code
on Linux, macOS and Windows. Windows checks covered elevated and filtered
tokens. Claude's configured-run deny, allow, deny sequence passed on Linux
and macOS. On Windows, the native CLI confirmed that a linked checkout
inherited and lost trust. Claude's configured-run sequence on Windows
remains unverified. [Trust verification](verification.md#follow-up-trust-checks-2026-12-18)
The minimum versions are Codex 0.178.0 and Claude Code 2.1.351. Each eligible
build must also pass runtime store, policy and readback checks. Codex
uses `config.toml` in its default profile or the absolute `CODEX_HOME`.
Claude uses `.claude.json` in the home directory or the absolute
`CLAUDE_CONFIG_DIR`. Managed policy takes precedence. Claude
trust maintenance checks system policy files, macOS managed preferences
or Windows registry policy where applicable, and the profile's local
server-managed settings cache. Run Claude once in this profile so the cache is current, then
close it before opening the maintenance window. The library only sees
server policy already delivered to that cache. The cache file can be
absent when the profile receives no server-managed policy. Codex App
Server startup may create ancillary files in the selected profile, even
during preview or inspection. Trust-store verification covers `config.toml`, while the
host maintenance window covers the entire profile. Codex checks the parent
and sibling directories for trust changes. Use a workspace parent with at
most 128 entries and 31 sibling directories. Codex deletes project tables
that contain only trust on revoke. Move comments attached to the trust entry
or to a table that revoke would delete before requesting a preview. Claude
revoke removes the trust field and keeps the project entry, even if it
becomes empty. When grant adds a trust field to an existing project entry,
revoke restores that entry's original bytes if no other edits intervene.
Trust edits preserve the order, whitespace and final newline of unrelated
content.
On Windows, the library uses Claude's forward-slash project key and
preserves its case. It refuses paths whose Unicode spelling would change
under Claude's NFC normalization. Inspect ignores legacy backslash trust entries.
Revoke removes the trust field from the exact legacy backslash entry.
[Claude managed settings](https://code.claude.com/docs/en/managed-settings)

The process account needs OS access to read the store and acquire the
sidecar lock. The CLI or adapter needs OS access to apply changes.
The adapter follows profile and store symlinks and checks that they still
resolve to the same target before writing. A missing store represents empty
trust state. A confirmed change initializes it through the provider's
writer. Preview and inspection leave the store file absent.

Claude stages a file beside the resolved store, flushes it, and renames
it into place. On Unix, staging starts with the existing read, write and
execute bits, subject to the umask, or `0600` for a new store. After
writing, the adapter reapplies the full existing mode, including special
bits. If `fchmod` returns `ENOTSUP`, `EOPNOTSUPP`, `ENOSYS`, `EINVAL`
or `EPERM`, the replacement retains its creation permissions. Other mode
errors stop the atomic write. The OS assigns ownership, ACLs and labels.
Windows assigns the replacement's owner and permissions. Preview refuses
read-only or delete-locked stores. Windows checks staging and rename access
during apply. The adapter refuses alternate data streams because replacement
would discard them.

Windows live qualification on dev revision `0d4f2c2` passed with elevated
and filtered tokens and covered an Administrators-owned store. Claude Code's
native trust check reported trusted after grant and untrusted after revoke.

[Claude Code 2.1.352 package](https://registry.npmjs.org/@anthropic-ai%2fclaude-code/2.1.352)
[Codex config writer](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/utils/path-utils/src/lib.rs#L86)

A replacement updates the selected store path. Other hard links retain the
previous file. The SDK sets `report.splits_hard_links` when a preview
proposes this split or a verified change completes it.

The private directory for Claude's version check can be under the user's
home, including the default Windows temporary directory. If the selected
temporary directory is inside the workspace or Claude's settings
directory, the operation refuses and identifies the overlap. The version
check also refuses a temporary directory with checkout or Claude project
configuration in its ancestry.

Pass an existing, canonical, absolute path to the exact folder the
provider will trust. The operation refuses the home and filesystem roots,
workspace aliases, ambiguous keys, redirected subfolders and linked
checkouts. A scope error can provide an effective root for display and a
new request.
A main checkout with any registered linked checkout cannot receive a
grant. Trust can cover descendants. A linked checkout created after a
main-checkout grant can inherit trust. Codex and Claude report
`future_linked_checkouts="may_inherit"` in the grant preview for a main
checkout. Show this effect when confirming a grant. Revoking a main checkout
can remove inherited trust from registered linked checkouts. Codex verifies
the expected loss of inherited trust in its parent and sibling readbacks.

The host must exclude all writers to the profile and its aliases before
each call, including native, IDE, background, SDK and manual writers. Hold
that exclusion, including protection against workspace and profile path
replacement, through readback and helper shutdown. The sidecar serializes
library writes and the host must enforce the wider window. Inspection and
preview check the store without creating or acquiring a sidecar. The empty
sidecar persists beside the resolved store, for example
`.agent-subprocess-config.toml.lock`. Keep it in place so overlapping
calls lock the same file. New locks use OS-assigned permissions and
existing locks keep their permissions.

For each mutation, preview the selected action with `dry_run=True`.
Render the workspace and profile paths literally with direction isolation,
without parsing markup or control sequences. Show the action, the prior
and proposed stored and effective decisions, any inherited source, and the
effect on future checkouts. Show `report.preview_note` when present and
explain the effect if `report.splits_hard_links` is true. Ask for explicit
confirmation of that preview. Keep paths, tokens and reports out of logs. For example, inside exclusive
maintenance windows held by the host:

```python
preview = await client.grant_workspace_trust(
    "codex", folder, maintenance_window=True, dry_run=True
)
# Display preview.report and obtain explicit confirmation before applying.
if confirmed:
    result = await client.grant_workspace_trust(
        "codex", folder, maintenance_window=True, consent=True,
        preview_token=preview.report.preview_token,
    )
```

The host may release its window while the user reviews the preview.
Reacquire it before apply. A stale preview or action change requires a
fresh preview and confirmation. To reverse a change, preview the inverse
against the current state and ask again. Revoke removes stored positive
trust and preserves an explicit denial. A moved or deleted folder's
stale entry needs native or manual cleanup.

Read both states on the result, including `WorkspaceTrustError.result`.
Keep profile admission closed while `helper_state` is `unconfirmed`.
On macOS, the core polls helper descendants during Codex trust operations.
If the core observes a descendant leave the helper's process group or
cannot confirm settlement, it skips readback and reports an unknown
mutation state. A descendant can keep running after the operation ends,
including one that reparented before the core observed it. Helpers
launched by `launchd` are outside the process tree.
After confirmed teardown, an `unknown` mutation permits a new
inspection under a verified window. Use that result to decide whether
to offer another preview. Avoid automatic mutation retries after
cancellation, caller loss or an uncertain result.

The [core protocol](protocol.md#workspace-trust) describes the wire format.
The [2026-12-18 live checks](verification.md#live-signed-in-checks-2026-12-18)
record the tested CLI versions and results for each operating system.

## Run with app-owned tools

Check the selected worker before opening a run or granting app authority.
Await `Client.list_providers(operation="run")` and inspect the Claude
entry's `feature_status(operation="run", permissions="app_tools")`. The
profile is available on macOS arm64, Linux x86-64 and Windows x64. Other platforms refuse it until their
[live rows](verification.md#claude-app-tools) pass. The transport support in
the core handshake is independent of route availability.

The core starts the app server and forwards only the tools you list. Give
the server an executable that speaks MCP over stdio and exits when its stdin
closes. The server runs with the worker's rights, so it must check for each
call which user it acts for. Pass a reference to that authorization in argv,
never a secret, because other local processes can read argv.

After a cancel, no new call reaches the server. An action it already started
may still finish, so make actions idempotent. Managed (admin) Claude settings
apply as in the CLI.

This example assumes the application has a store of short-lived grants.

```python
from agent_subprocess import AppToolsConfig, Prompt, RunRequest

providers = await client.list_providers(operation="run")
claude = next(info for info in providers if info.provider == "claude")
profile, = claude.feature_status(operation="run", permissions="app_tools")
if profile.available:
    app_names = ("lookup",)
    grant = await grants.create(caller=caller, allowed_tools=app_names)
    try:
        request = RunRequest(
            "claude", worker.workspace, Prompt.text("Look up the requested record."),
            permissions="app_tools", model="haiku",
            app_tools=AppToolsConfig(
                worker.server_executable, ("--run-ref", grant.reference),
                allowed_tools=app_names, native_tools=("Read",),
            ),
        )
        async with client.start(request) as run:
            async for event in run.events():
                if event.tool_inventory is not None:
                    show_inventory(event.tool_inventory)
                if event.app_tool is not None:
                    show_tool_status(event.app_tool)
            result = await run.wait()
    finally:
        await grants.revoke(grant)
```

The example opts into `Read`. Use the default empty native list for an
app-only inventory. The app server authorizes each lookup before effects.
See the [app tools contract](session-contract.md#app-tools) for the exact
guarantee, its limits and the reach of native read tools.

For any run, check `result.tool_inventory` before displaying the loaded
tools. A value of `None` means the provider did not supply a usable
inventory. If streaming, update the display on each `tool_inventory` event.
Claude `app_tools` runs report MCP inventory before the prompt. Other
Claude runs use the inventory in `system/init` for reporting only, just
after the prompt.

## Open a session with app-owned tools

Check the interactive inventory for the worker that will run the session.
Use a fresh ephemeral Claude session with one stdio MCP server, or several
through `AppToolsServers`. The allowlists and grants apply for the whole
session.

```python
from agent_subprocess import AppToolsConfig, SessionRequest, ToolCall

providers = await client.list_providers(operation="interactive")
claude = next(info for info in providers if info.provider == "claude")
profile, = claude.feature_status(
    operation="interactive", permissions="app_tools", session="ephemeral",
)
if profile.available:
    app_names = ("lookup",)
    grant = await grants.create(caller=caller, allowed_tools=app_names)
    try:
        request = SessionRequest(
            "claude", worker.workspace, model="haiku",
            permissions="app_tools", session="ephemeral",
            app_tools=AppToolsConfig(
                worker.server_executable, ("--grant-ref", grant.reference),
                allowed_tools=app_names,
            ),
        )
        async with await client.open_session(request) as session:
            await session.send("Look up the requested record.")
            async for event in session.events():
                if isinstance(event, ToolCall):
                    show_tool_status(event.tool, event.call_id, event.status)
                elif event.kind == "turn_finished":
                    await session.close()
    finally:
        await grants.revoke(grant)
```

For multi-turn chat, send the next message after `turn_finished` and close
when the user leaves. Invalid app tool settings raise `RunSettingError`
before the SDK launches the core. The stream delivers worker and provider
failures in `SessionFinished`. See the [app-only session contract](session-contract.md#app-tools-in-interactive-sessions).

## Guard a subscription run

```python
from agent_subprocess import Client, Prompt, RunRequest

result = await Client().run(RunRequest(
    "claude",
    workspace,
    Prompt.text("Summarize the supplied text."),
    model="haiku",
    max_used_percent={"weekly": 90},
))
if result.error:
    print(result.error.code)
for reading in result.usage_readings:
    print(reading.kind, reading.used_percent, reading.resets_at)
```

The windows with live evidence depend on the provider and system, see
[provider status](providers.md#subscription-usage-guard). The default
policy refuses a run when a requested reading is unavailable.
`on_unavailable="allow"` runs only if the provider did not report the window,
and only for a verified account. Run inventory reports route availability through
`feature_status(operation="run")`.
[Subscription usage guard](session-contract.md#subscription-usage-guard)

## Attach an image

```python
from agent_subprocess import Client, ImageInput, Prompt, RunRequest

prompt = Prompt.text(
    "Describe the large shape near the top.",
    images=(ImageInput.from_bytes(upload_bytes),),
)
result = await Client().run(RunRequest(
    "claude", workspace, prompt, model="haiku",
))
```

Image input works on the hosts listed under
[provider status](providers.md#image-input). Elsewhere the example returns
`unsupported_input`. Call `list_providers(operation="run")` and check the
`image_input` entry of `ProviderInfo.feature_status(operation="run")` before
offering it.
Claude needs `model="haiku"`. For Codex, 0.180.0 or newer, pass `"codex"`
and any model that its catalog lists with image input, or omit the model to
use the catalog's default. For Claude, keep each image within 2,000 pixels per side and
500 KiB. Claude converts larger ones, and the core then refuses the run
before inference. Codex scales large images itself. The validated PNG or JPEG bytes go to the selected CLI,
which may forward image metadata along with the image. Claude Code could
keep a copy of its own: the [live rows](verification.md#image-input-qualification)
check only for files named after the session. Use a fresh, ephemeral
restricted `prompt_only` request. Image combinations with schema, reports,
deltas, native tools, turn limits and the subscription usage guard are
excluded.
[Image input contract](session-contract.md#image-input)
