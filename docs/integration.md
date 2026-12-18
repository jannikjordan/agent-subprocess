# Integrate with an existing Python project

Run the [offline example](../examples/python/analysis_job/README.md) to see a
complete request before connecting your own script, local web app or job
worker. These examples use the [public Python API](session-contract.md).
Follow the [personal-use scope](#personal-use) for
subscription-backed runs.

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

## Sign in to the provider CLI

**Prerequisite.** Codex device-code sign-in must be enabled in ChatGPT
Settings > Security (device code authorization). The library cannot enable it.

See [host authentication](session-contract.md#host-authentication) for the
sign-in, status, and sign-out APIs.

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

Set `session="persistent"` in `RunRequest` to let the provider save the
conversation. To continue it, pass the saved `native_session_id` as
`resume_session_id` on a new persistent request. Follow the
[resume authorization rules](session-contract.md#sessions).

## Structured results and task reports

Use `RunRequest.output_schema` for a final object validated by the core,
and check `result.structured_output` after success. Apply application
validation and authorization before acting on that object. Use
`RunRequest.reports` for model-reported milestones, which remain unverified
claims. Claude task reports do not work and are refused on every route;
Codex supports only the verified fresh ephemeral `prompt_only` routes.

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
Restricted Codex runs emit completed snapshots. Interactive Codex chat
also emits deltas.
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

Workspace trust is available for Codex on Linux, macOS and Windows, and
for Claude Code on Linux and macOS. Claude Code on Windows returns
`workspace_trust_unqualified`. The core refuses trust mutations there.
The minimum versions are Codex 0.178.0 and Claude Code 2.1.351. Each eligible
build must also pass runtime store, policy and readback checks. The core
expects an existing Codex `config.toml` in the default or absolute
`CODEX_HOME` and an existing Claude `.claude.json` in the home directory
or the absolute `CLAUDE_CONFIG_DIR`. Managed policy takes precedence. Claude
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

Workspace trust maintenance inherits the CLI's filesystem permission
model. Profile ownership, modes and ACLs are the user's responsibility.
The process account needs OS access to read the store and acquire the
sidecar lock, and the CLI or adapter needs OS access to apply changes.
On Unix, if the creator cannot set a new lock's group to the profile's
group, the lock drops its group permissions. When reopening an older lock,
the core clears those permissions if it runs as the lock owner. Other
callers receive a refusal if the lock still grants additional rights to
the wrong group. Before sharing the profile
across accounts, have an administrator set the lock's group and permissions
while trust operations are stopped.
Include every principal or process that can write or replace the profile
or its files in the maintenance window. Use a profile you can keep stable
for the whole operation. On Unix, Claude's atomic replacement copies the
store's mode and ACL. If the OS prevents retaining ownership, the
replacement keeps the owner and group assigned at creation. Preview refuses
a macOS store with BSD file flags. On Linux, preview compares the store's
SELinux label with an empty staging file's label and removes the probe.
Apply checks the actual replacement's label before writing trust data.
On Windows, the adapter verifies that the replacement preserves or narrows
store access before writing trust data. It preserves explicit ACEs and
the DACL inheritance protection.
If a filtered token cannot retain the store owner, the replacement can
keep the owner assigned by Windows with an OWNER RIGHTS deny entry. This
suppresses implicit owner rights. The other ACEs must still pass the
access comparison, which accounts for deny entries and their order.
[Windows access checks](https://learn.microsoft.com/en-us/windows/win32/secauthz/how-dacls-control-access-to-an-object)
[Windows owner rights](https://learn.microsoft.com/en-us/windows/security/identity-protection/access-control/security-identifiers)

The adapter flushes the file, checks the destination again, and uses a
same-directory write-through rename. The host must exclude other writers
through the rename and readback. Preview refuses encrypted stores and
stores with alternate data streams or explicit integrity labels. Preview
also checks read-only attributes and delete sharing, verifies the DACL of
an empty staging file and removes it. The preview report's `preview_note`
explains that writing, flushing and renaming can still fail, including
when the volume is full. Apply repeats the checks with its own replacement.
If staging fails, `WorkspaceTrustError.result.staging_attempts` lists the
candidate refusals in order. Windows activation requires live qualification.

The private directory for Claude's version check can be under the user's
home, including the default Windows temporary directory. If the selected
temporary directory is inside the workspace or Claude's settings
directory, the operation refuses and identifies the overlap. The version
check also refuses a temporary directory with checkout or Claude project
configuration in its ancestry.

Pass an existing, canonical, absolute path to the exact folder the
provider will trust. The operation refuses the home and filesystem roots,
aliases, ambiguous keys, redirected subfolders and linked checkouts. A
profile alias refusal identifies the selected profile path. A
scope error can provide an effective root for display and a new request.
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
replacement, through readback and helper shutdown. The sidecar lock
serializes library calls and the host must enforce the wider window. The
empty sidecar persists between calls. Codex uses
`.agent-subprocess-config.toml.lock`. Keep it in place so overlapping calls
lock the same file. On Unix, new locks take their read and write mode bits
from the profile directory. If changing the group is denied, the new lock
keeps its creation group and still uses those mode bits.
On Windows, new locks inherit the profile's inheritable ACL entries.
Existing locks retain their permissions. If a lock created by an older
core blocks a worker, adjust its permissions during a maintenance window
with all workers stopped. [Windows file security and access rights](https://learn.microsoft.com/en-us/windows/win32/fileio/file-security-and-access-rights)

For each mutation, preview the selected action with `dry_run=True`.
Render the workspace and profile paths literally with direction isolation,
without parsing markup or control sequences. Show the action, the prior
and proposed stored and effective decisions, any inherited source, and the
effect on future checkouts. Ask for explicit confirmation of that preview.
Keep paths, tokens and reports out of logs. For example, inside exclusive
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
