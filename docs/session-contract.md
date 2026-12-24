# Python session contract

Import the public types from `agent_subprocess`. See the
[compatibility record](providers.md) for supported runtime features.

## Request

| Field | Meaning |
| --- | --- |
| `provider` | `codex` or `claude`; any other value is `unsupported_setting` |
| `model`, `effort` | Provider-specific values. Omission delegates the choice to that provider. The wrapper forwards explicit values and surfaces provider errors, except that a bare lowercase Codex run model selects a [family](guides/model-catalog.md#model-catalog-and-family-selectors) unless `model_literal=True`. Compare the reported actual model when the provider resolves an alias. |
| `cwd` | An existing host directory selected by the caller, a `str` or `os.PathLike` whose text is valid UTF-8 (otherwise `invalid_request`). It is sent as given: a relative path resolves against the host's working directory, which the core inherits, and an empty path means that directory. Relative paths inside the task resolve from this workspace. |
| `permissions` | `prompt_only` is the default and disables host tools. On macOS, `workspace_read` permits read-only task access within the approved workspace. Consult the provider guide for runtime filesystem exceptions. Linux and Windows refuse `workspace_read` ("Workspace reads require macOS."). Unsupported profiles and non-text values fail before inference with `unsupported_setting`. |
| `prompt` | One starting prompt, up to 1 MiB encoded as UTF-8. `Prompt.text(...)` carries text. `Prompt.from_file(...)` loads a regular UTF-8 file using the application's access before starting a provider process. |
| `session` | `ephemeral` (the default) keeps no provider session. `persistent` lets the CLI store the session so a later run can continue it; see [sessions](#sessions). Any other value is `invalid_request`. |
| `resume_session_id` | The `native_session_id` of an earlier persistent run to continue. It needs `session="persistent"` and a lowercase canonical UUID, otherwise `invalid_request` before any provider starts. Hidden from `repr`. |
| `output_schema` | Optional mapping for a validated final object. See [structured output](#structured-output). |
| `answer_deltas` | Boolean, default `False`. Set `True` to require verified native live text. See [answer deltas](#answer-deltas). |
| `reports` | Optional `ReportSpec` of `ReportType` milestones. See [task reports](#task-reports). |
| `deadline_seconds` | Positive time limit for the run, including startup and the core's handshake. A request still being written to the core when it ends is aborted and the run times out. A result the core produced within it counts even when read later. Image runs can report unconfirmed cleanup while the core continues settlement. |

Pass an instruction like `Read task.md and follow its instructions.` as text
when the provider should open the file itself. The application approves the
workspace and the requested permission profile independently of prompt text.

## Structured output

Set `RunRequest.output_schema` on a verified route. The SDK snapshots
the mapping once when preparing the operation. Successful runs return
`RunResult.structured_output` as a dict. Numbers are Python `int` for
integral values and `decimal.Decimal` for fractions. Schemas accept finite
`float` values via their shortest decimal spelling, as well as `int`
and `Decimal` within the wire limits. Request and result reprs omit both
payloads. [Schema subset and numeric limits](protocol.md#structured-output)

Pass the schema on every invocation that needs a validated object. Use
`feature_status` with the selected retention and resume settings. Both
providers support schemas for fresh ephemeral `prompt_only` runs on macOS,
Linux x64 and Windows 11. Fresh persistent and resumed `prompt_only` runs
support schemas with either provider on the same platforms.

The result has `structured_output=None` when the run fails or the caller
omits the schema. A supported request that lacks a conforming final
object fails with `output_invalid`. A core that lacks the wire feature
fails with `core_error` before the SDK sends the request.

For schema, report and explicit delta requests, Python checks the selection before creating a handle or
starting the core. Catch `RunSettingError(ValueError)` around
`await client.run(request)`, entry to `async with client.start(request)`,
or direct `Session(request, executable)` construction. Building `RunRequest`
alone does no work. The exception has read-only `code` and `message`, with
`str(error) == error.message`. A valid excluded selection uses
`unsupported_setting`; invalid selector domains and retention pairs use
`invalid_request`. Messages name the feature, the reason and complete
replacement settings. A missing evidence cell explicitly names the required
build and worker, so changing a local flag alone may not enable it.

Preflight reads feature presence before visiting either payload, even when
a malformed schema or report spec would fail conversion. It checks the
deadline and selector domains first. It emits no event and leaves no handle
to clean up. Once a handle exists, discovery, compatibility and runtime
failures remain failed results with one terminal event. `Session.wait()`
returns that result. Bare legacy requests retain their existing result path.
[Provider availability](providers.md#structured-output)

On Linux, Codex also needs a private schema-file base outside the workspace
on ext4, btrfs, xfs or tmpfs. If temporary storage is on OverlayFS and no
safe fallback works, `wait()` returns `provider_error` with the cause and
fix: mount a tmpfs for `TMPDIR` or set `TMPDIR` to a native volume.
[Storage permissions and identity checks](providers.md#linux-schema-file-storage)

## Task reports

Set `RunRequest.reports=ReportSpec((ReportType("checks_finished",
{"passed": "boolean"}),))` to receive `report` events whose `report` is a
`TaskReport(name, fields)`. Field values are `str`, `bool`, `int` for
integral numbers or `decimal.Decimal` for fractions. The types snapshot
their input when constructed. Request, event and report reprs omit the
payloads. Each report is a claim by the model, so display it as
unverified and never act on it without your own check. Reports drop with
other live events when a queue overflows; the result stays
authoritative. Excluded selections raise `RunSettingError` at operation
entry as described above. Codex
reports are verified only on fresh ephemeral `prompt_only` runs on macOS,
Linux x64 and Windows 11.
Claude reports are supported on macOS for fresh ephemeral, fresh persistent
and resumed `prompt_only` runs. Linux and Windows await live qualification.
[Provider evidence](providers.md#task-reports) and
[inventory exception](providers.md#list-providers-and-usage).
[Wire rules](protocol.md#task-reports)

## Answer deltas

`RunRequest.answer_deltas=True` requests native live answer text on a verified
route. It does not choose a different transport or generate chunks from a
completed snapshot. Short answers may arrive in one delta. Set at most one
of `output_schema`, `reports` and `answer_deltas=True` in a run.

Claude D is verified for the routes listed in
[provider evidence](providers.md#answer-deltas); other Claude D routes raise
`RunSettingError` with the unverified route and required build. Clean Codex D
raises it for both permission profiles and every retention mode: isolated
exec sends snapshots, and Codex CLI 0.177.4 App Server lacks the isolation
switches. On an unqualified host its remedy names the required
`run_user_cli_answer_deltas` build and workspace consent parameters. On a host
with verified configured deltas the remedy keeps the consent parameters and
omits that build prerequisite. Configured ordinary text and native deltas have
separate qualification cells, enabled on macOS, Linux and Windows. Do not retry with those parameters automatically.
[Provider evidence](providers.md#answer-deltas)

`False` preserves default streaming and is omitted on the wire. Claude
continues to emit native `answer_delta` events by default, including during
schema or report runs when available. Codex retains its snapshots. A true
selector needs `answer_deltas` in the core's hello; an eligible request to
an older core fails with `core_error` before the SDK writes any request.
The bit describes wire vocabulary and does not establish a provider's live
support. [Negotiation](protocol.md#versioning)

## Run usage and tags

`RunUsage` is a frozen, slotted value with seven optional integer fields.

| Field | Meaning |
| --- | --- |
| `input_tokens` | Input tokens as counted by the provider |
| `cached_input_tokens` | Input tokens read from cache |
| `cache_write_input_tokens` | Input tokens written to cache |
| `output_tokens` | Output tokens as counted by the provider |
| `reasoning_tokens` | Reasoning output tokens, when reported |
| `turns` | Native turns attributable to the run or submitted prompt |
| `tool_calls` | Tool invocations on routes with complete accounting |

A zero is a reading and `None` is unknown. Follow the
[provider accounting rules](providers.md#run-usage) before combining fields.
A `usage` event carries a replacement reading in `event.usage_summary`.
An unknown field clears the previous value for that field.
Use `result.usage_summary` for the terminal reading. The SDK keeps received
usage events in delivery order even if the ordinary event queue overflows.
If the dedicated reserve fills, the SDK coalesces the newest pending usage
event into the latest snapshot. The terminal result has its own slot. Counts
on failed, cancelled or timed-out runs may be partial. Older cores return `None` for
the summary. The legacy `RunResult.usage` dictionary remains available.

Pass `tags={"job": job_id}` to `RunRequest` to carry caller metadata through
a run. The SDK snapshots the mapping when the session starts and exposes it
on each event, direct approval reply receipt and the shared result. Up to
16 entries are accepted. Keys use 1-64 UTF-8 bytes, each value uses up to 256,
and keys and values together use up to 2,048. Invalid tags settle as
`invalid_request` before startup. The immutable snapshot survives pickling.
`dataclasses.asdict()` returns a detached dictionary. Tags stay local and
are hidden from representations.

## Native turn limit

`RunRequest.max_turns` is a keyword-only integer. The library accepts
values from 1 to 2,147,483,647 and returns `invalid_request` for integers
outside that range.
The default `None` leaves the provider's turn behavior in effect. The core
requires native enforcement on a qualified route with a compatible Claude
installation. An ineligible request raises `RunSettingError` with code
`limit_unsupported` and a remedy before creating a run handle. An older core
or an incompatible CLI settles the handle with the same code.
[Provider eligibility](providers.md#native-turn-limit)
Claude `app_tools` also rejects `max_turns` with `limit_unsupported`.

The cutoff contract applies on a qualified route. Claude can report
the requested count in an `error_max_turns` result or report one more if
the terminal reason is `max_turns`. When Claude confirms the cutoff and
exits as expected,
the result has `status="failed"`, `error.code="limit_turns"` and
`limits_hit=("max_turns",)`. The core builds `partial_text` from answer
snapshots and deltas within its 4 MiB answer budget. An empty string means
the cutoff arrived before any answer text. Other outcomes leave
`partial_text` unset and `limits_hit` empty.

## Sessions

A persistent run returns the provider's session ID as `native_session_id`
when the core reports it in `finished`. If the core dies before that, the
SDK synthesizes the failed result without provider metadata, so the ID is
absent even if the provider had started the session.
Pass it as `resume_session_id` with `session="persistent"` to send a
follow-up message in the same conversation. A failed or cancelled persistent
run also returns the ID once the provider reported it; whether that session
can be resumed is up to the provider.

The application is the authorization boundary for resumes:

- Resume only an ID your application stored, bound to the user or
  principal, the provider, the account or worker, the canonical workspace
  and the history scope it belongs to. The library checks that the ID is a
  UUID and never establishes who owns it.
- The CLI looks the ID up in its own store. Claude Code finds a session
  from any project directory, so a resume from another workspace continues
  the stored history there. An ID unknown to the selected provider ends
  `failed` with `session_not_found`. A resume that conflicts with another
  library writer returns `failed` with `session_busy`.
- Each resumed run gets the request's permission profile again and is
  checked like a fresh run. For Codex, this was verified for sessions the
  library created. Whether the re-sent restrictions override a wider
  sandbox saved by another client is not verified.
- Serialize concurrent runs on one session yourself; the providers do not
  define what two simultaneous resumes do.
- The provider CLI stores persistent sessions in its own session history,
  and the library never deletes them. Use `ephemeral` for anything that
  should not be kept.

A core without the `session` feature (added in 0.5.0) fails a
persistent request, or one with a `resume_session_id`, with `core_error`
before it starts a provider. An explicit `session="ephemeral"` is the
default and is not sent, so it works with such a core.

## Interactive sessions

Use `await client.open_session(SessionRequest(...))` for a conversation with
more than one turn. Pass the provider, workspace and optional model and
effort as you would for a run. Check `ProviderInfo.features` for
`interactive`. Packaged cores advertise it for compatible Claude Code and
Codex CLI installations. A disabled provider or an older core without
interactive support returns `unsupported_setting` before CLI launch.

Interactive sessions are persistent by default. Since 0.5.1, select
`SessionRequest(session="ephemeral", ...)` to keep the conversation out
of native session history. An older core without this option refuses the
request before launching a provider. Ephemeral sessions require Claude Code
2.1.346 or newer, or Codex CLI 0.177.4 or newer. The core returns
`unsupported_setting` if the version is older or the banner is invalid.
The banner must be exactly `X.Y.Z (Claude Code)` or `codex-cli X.Y.Z`,
with an optional final LF or CRLF. Each component is a decimal unsigned
32-bit integer without leading zeros. Suffixes, surrounding whitespace
and extra lines make the banner invalid.

An ephemeral request with `resume_session_id` or `title` fails with
`invalid_request`. During the chat,
`set_title()` and `set_approval_mode()` return a rejected command result
with `unsupported_operation`. Codex verifies any requested effort before
accepting a turn in an ephemeral session.

```python
from agent_subprocess import (
    AnswerSnapshot, ApprovalRequest, Client, SessionError, SessionFinished, SessionRequest,
    SessionState, TurnFinished,
)


async def converse(trusted_workspace, prompts):
    request = SessionRequest(
        "claude", trusted_workspace, model="haiku", workspace_trusted=True,
        approval_mode="ask",
    )
    async with await Client().open_session(request) as session:
        events = session.events()
        async for event in events:
            if isinstance(event, SessionFinished):
                return event.result
            if isinstance(event, SessionState):
                break
        try:
            for prompt in prompts:
                receipt = await session.send(prompt)
                if receipt.outcome == "rejected":
                    break
                async for event in events:
                    if isinstance(event, ApprovalRequest) and "deny" in event.decisions:
                        await session.reply(event.request_id, "deny")
                    elif isinstance(event, AnswerSnapshot):
                        print(event.text)
                    elif isinstance(event, TurnFinished):
                        break
                    elif isinstance(event, SessionFinished):
                        return event.result
        except SessionError as error:
            print(error.code)
        try:
            await session.close()
        except SessionError:
            # Startup or another terminal failure may have closed it already.
            pass
        async for event in events:
            if isinstance(event, SessionFinished):
                return event.result
```

### Workspace and modes

Set `workspace_trusted=True` after your app has approved the workspace for
this user. Without it, `open_session` raises `RunSettingError` before launch.
The `user_cli` profile loads the provider's user configuration
and applicable workspace configuration, including instruction files, hooks,
MCP servers and plugins. The CLI can act with the access of the worker
account and the selected mode. Launches disable telemetry and forward a
fixed environment allowlist. Name any additional variables that hooks or
servers need in `env_passthrough`, up to 64 distinct names.
[Interactive launch environment](protocol.md#opening)

| `approval_mode` | Claude behavior | Codex behavior |
| --- | --- | --- |
| `ask` (default) | Ask the app when Claude requests a tool decision. Claude reports `default` or `manual`. | `workspace-write` with `on-request` and the `user` reviewer. In-workspace edits may proceed without approval. |
| `accept_edits` | Use Claude's `acceptEdits`. File changes Claude permits in this mode may proceed without a host approval. | Same mapping as `ask`. |
| `plan` | Use Claude's `plan`. A plan exit can ask the app to choose `ask` or `accept_edits` for the next turn. | `read-only` with `on-request` and the `user` reviewer. |
| `auto_review` (0.5.1+) | Use Claude's `auto` mode. | `workspace-write` with `on-request` and the `auto_review` reviewer. |
| `full_access` (0.5.1+) | Use Claude's `bypassPermissions`. | `danger-full-access` with `never` and the `user` reviewer. |

Observed on 2026-12-18 with Codex 0.178.0 and Claude Code 2.1.351:

- Codex's `workspace-write` may permit writes to `/tmp`. The SDK excludes
  the inherited `$TMPDIR` as an implicit writable root.
- Claude's `acceptEdits` can auto-allow file commands such as `rm`, `mv`,
  `mkdir` and `touch` inside the working directory.
- Claude permission rules match the literal command. For example,
  `Bash(git diff:*)` does not match `git -C <path> diff`. A rule allowing
  `git diff` can allow file writes via `--output` and program execution
  via `diff.external` or `textconv`. Use the restricted `workspace_read`
  profile on macOS for Claude file reads without Bash.

See [inherited tool and permission settings](reference/configured-run-behavior.md#check-your-own-allow-rules)
for settings shared with configured runs.

Version 0.5.0 supports the first three modes. For `auto_review` and
`full_access`, check provider inventory for `interactive_auto_review` and
`interactive_full_access`, respectively. The library adds no isolation in
either elevated mode. Codex `auto_review` uses Codex's own `workspace-write`
sandbox. Codex `full_access` disables Codex's sandbox. The app supplies
any additional isolation it needs. [Live evidence](evidence/interactive.md#interactive-release-evidence)

Claude runs without a workspace trust dialog. Codex also checks its own
trust configuration, using the workspace entry before the repository root.
An explicitly untrusted workspace ends with `unsupported_setting` and
reason `workspace_untrusted`. For an undecided workspace, get the user's
consent before passing `trust_workspace=True`. A write-capable start can
then record trust in Codex's user configuration. The core rechecks the
native decision after opening the thread.

The SDK refuses either elevated mode locally with `unsupported_setting` if
the core handshake lacks `interactive_permission_modes`. The core returns
the same error if it lacks evidence for the requested provider and mode.
Where `full_access` is available, missing consent gives `permission_denied`
with reason `unrestricted_ack_required`. The refusal appears in the
terminal result for an open and in the command result for a switch.

The core checks `current_permission_mode` in Claude's `initialize` response
before the first prompt. A matching report is required on resume, reopen,
or in an elevated mode. A fresh session in a legacy mode may proceed
without that report. The core checks the workspace, mode, and native
session ID against Claude's `system/init`. If Claude reports an effort that
conflicts with the caller's explicit choice, the session fails attestation
with `unsupported_setting`.

If the reader has observed `system/init` and attestation is still pending,
the core blocks new prompt writes based on that state. The writer uses the
reader's latest snapshot when deciding whether to start a write. An init
emitted after that snapshot can race the write. If stdin has already accepted
part of the prompt frame, the writer finishes the frame even if attestation
fails in the meantime. On a mismatch, the core rejects the session and stops
the CLI. A prompt or hooks can still run before the core detects the mismatch,
even when the early mode matched. The core holds approvals until attestation
and denies pending requests if attestation fails.

In a live check on 2026-12-21 with Claude Code 2.1.353 and Haiku, Claude
emitted no `system/init` before the first prompt, either with stdin idle or
after the `initialize` control request. The check ran no inference. The
early-init gate handles init defensively when it arrives early. Waiting for
init before every first prompt would deadlock startup on the tested version.
The version is test evidence only. The core checks the installed CLI's
behavior at runtime.

Call `set_approval_mode(mode, *, acknowledge_unrestricted=False)` between
turns. A successful switch reopens the CLI on the same native ID, ends
process-scoped grants and repeats attestation. The core carries the resolved
model and any explicit or reported effort to the new process. If the caller
omits `effort` and Claude reports no value, the new process also lets Claude
select its default. If the reopened session becomes ready before the
`system/init` check, its state is `awaiting_attestation`. An unavailable mode
or missing acknowledgement leaves the current provider in place.

Codex reports `attested` before the first prompt. The check covers the
legacy sandbox, explicit null permission profile, approval policy, reviewer,
workspace, exact runtime roots and one local execution environment in the
same workspace. Resume verifies locality with a metadata-only read on the
same connection. In the successful live `ask` cold-resume check, Codex
CLI 0.177.0 returned environments and the core verified locality with
that read before sending a turn. Fake-CLI tests cover resumes that omit
environments. A captured workspace mismatch on resume gives
`permission_denied`. Policy and locality failures give `unsupported_setting`.
Later settings drift stops turn starts
and grants, declines approvals and interrupts the active turn. Actions
Codex already started can still have effects.

Codex needs a saved thread and a reported effort to switch modes. Reopening
expires approval IDs and repeats workspace and permission checks.

In `auto_review`, Codex can send approval requests to the app. The usual
preview rules apply to those requests. `ApprovalReviewStarted` and
`ApprovalReviewCompleted` report Codex's own reviews. A completion can
arrive on its own, and several reviews can refer to the same `call_id`.
Only IDs from `ApprovalRequest` can be used with `reply()`. Codex review
warnings appear as `SessionNotice` with reason `guardian_warning` and
a message capped at 4096 UTF-8 bytes.

In `full_access`, the app can answer questions. If Codex requests an action
approval for the active turn, the core declines it and ends the session
with `unsupported_setting`.

### Optional approval policies

Both request types accept keyword-only `approval_policy=None`, `"auto_approve"`
or `"auto_deny"`. Omission preserves manual chat behavior. Configured ephemeral
runs enable `auto_deny` for Claude and Codex on macOS, Linux and Windows.
Claude configured `auto_approve` is enabled on these OS, qualified with Claude
Code 2.1.351 and Haiku. Interactive `auto_deny` is enabled for
both providers on these OS with `approval_mode="ask"` and `session="ephemeral"`. Interactive
sessions have no `auto_approve` for either provider, so the file scope below
applies to configured Claude runs only and manual cards are unaffected. Codex configured
`auto_approve` has its own scope at the end of this section. Disabled-cell errors and
`ProviderInfo.feature_status()` use the same provider and OS cell:

> auto_approve is unavailable for configured {provider} runs on {os}: {qualified_reason}. Omit approval_policy and handle approvals with events() and reply(), or use approval_policy="auto_deny" on a qualified worker.

OS labels are `macOS`, `Linux` and `Windows`. A disabled Codex cell reports
`file-change scope qualification incomplete`. The
[feature table](providers.md#feature-support) shows the open cells per OS.
A disabled cell raises `SessionError` at chat open or `RunSettingError` at run entry
with `unsupported_setting`, before transport allocation or provider launch.
`approval_timeout_seconds=None` is also present on run requests, with positive
finite overrides for configured runs, with or without a policy.
The `approval_policy` hello bit declares vocabulary, not qualification or permission.

Qualification is separate for each operation, provider, OS, approval mode,
retention and policy value. Policies require `ask`, `accept_edits` or `plan`.
Opening an elevated mode with a policy, or switching an active policy into
`auto_review` or `full_access`, is refused. No fallback removes the policy.

Check availability before showing a policy option. This example keeps manual
approvals until the selected policy cell has evidence:

```python
checks = provider.feature_status(operation="interactive", approval_mode="ask", session="ephemeral")
auto_deny = next(item for item in checks if item.name == "auto_deny")
request = SessionRequest(
    "codex", workspace, workspace_trusted=True, approval_mode="ask", session="ephemeral",
    approval_timeout_seconds=30,
    approval_policy="auto_deny" if auto_deny.available else None,
)
```

Native allow rules, preauthorized tools, hooks and MCP can act without a host
request. Neither manual mode nor auto-deny confines them. Workspace consent
is still required. Tools already allowed by the user's setup run without a card
and never reach the policy.

For a qualified policy, the SDK submits one ordinary reply and rejects competing
manual replies. It consumes receipts without a public iterator. The core never
creates a positive reply. It rechecks the offered decision, frozen policy,
unchanged action and scope at the native write boundary. A positive automatic
reply requires a complete current local preview, an offered refusal and a
one-use choice. Rust retains the native frame and typed evidence bound to the
operation instance, provider generation, thread, turn, request, item and action
revision. Missing proof prevents automatic approval. The same evaluator filters
public choices, validates SDK replies and authorizes the final native write.
Python selects an offered one-use choice or refusal without interpreting tools,
commands or paths.

With `auto_deny`, the app still receives `approval_request`,
`approval_resolved` and the reply's `command_result`. A `deny` or `decline`
lets the turn continue. When `cancel` is the only refusal, it interrupts the
turn and the session can accept the next prompt. If the provider offers no
refusal choice, the adapter sends its native denial without publishing a card.

Claude's closed action set is one-use `Read`, `Write` and `Edit` on regular files
inside the canonical workspace, with absolute native paths and closed documented
inputs. Only `Write` may create a file, and its workspace parent directory must
already exist. Bash, WebFetch, NotebookEdit, MCP and all other tools are refused.
Outside-workspace paths, symlink targets, nonregular or protected files, multiply
linked modification targets, Windows special path forms and unknown request or
input fields are refused. So are `Write` and `Edit` below a `.git`, `.agents`,
`.codex`, `.aws` or `.claude` component inside the workspace
([rule and limits](reference/auto-approve-scope.md#optional-approval-policies)). Known outer metadata is ignored; blocked paths must
resolve to the same target. Permission suggestions never become rules or native
permission updates. Questions, plan exits and lasting grants receive refusal.

Static file-type, identity and link-count exclusions apply even in an unchanged
workspace. Identity rechecks followed by native reopening are non-atomic
observations under the caller's trusted stable-workspace boundary. They provide
no isolation against concurrent filesystem changes. Policy controls apply only
to forwarded requests and do not isolate inherited hooks, plugins, MCP servers
or actions the CLI permits without asking.

Codex `auto_approve` in configured runs covers one-use `accept` for a patch that
only adds files or edits existing ones. One other change, such as a delete or a move,
refuses the whole patch, and so does each of these:

- a request, item or change with an unknown field, a `reason` or a `grantRoot`;
- a location that is null, given for some changes only, or not the shown path in
  the `local` environment;
- a patch that Codex reported again after it started the item;
- more than 256 changes;
- a path outside the canonical workspace, not in its exact canonical spelling,
  through a link, or with a character Codex could not decode;
- an added file that exists already (missing parent folders are fine), or whose
  nearest existing folder is read-only (macOS and Linux);
- an edited file that is missing, not regular, read-only or has several links;
- a `.git`, `.agents`, `.codex`, `.aws` or `.claude` component below the workspace
  root, or a configuration file the run was screened against, also under another
  spelling that some file system treats as the same name.

The paths are checked when the card is made, when the reply arrives and right
before the native write. Codex repeats a failed patch without its own sandbox
under the same `accept`, so these checks are the boundary, not that sandbox.

A request for a command is never granted. Commands that Codex or the user's own rules
allow without asking never reach the policy. Codex accepts `decline` for a command even when it
offers only `accept` and `cancel`. Under `auto_approve` the core therefore adds
`decline` to command cards, also when the command is too long to show, and one
refused command does not end the run. Complete network requests, manual cards and
`auto_deny` keep the choices Codex offers.

Auto-deny and ineligible auto-approve choose offered `deny`, then `decline`,
then `cancel`. Without an offered safe refusal, the core uses native denial or
interrupts the exact turn under the existing control timeout, even without a
chat approval timer. A missing or rejected SDK policy reply cancels the exchange.
Pending IDs are invalidated when their action changes or the turn stops.

Configured ephemeral runs use the same policy evaluator and native scope checks.
Their `ask` policy cells require separate qualification for each provider, OS and
policy value, plus a qualified manual route. The SDK consumes policy receipts
without an iterator and rejects competing manual run replies. See
[configured run policies](reference/auto-approve-scope.md#optional-approval-policies) for
request settings, bounds and mixed-version refusals.

### Interactive turn usage

`TurnFinished.usage_summary` and `UsageUpdate.usage_summary` carry the
same optional `RunUsage` type as one-shot runs. Use `turn_id` to associate
a reading with its turn and replace older readings when a new one arrives.
The terminal summary is available independently of intermediate updates.
A late Codex update can revise the reading for an already finished turn.
The original `TurnFinished` remains immutable. Failed and interrupted
turns may have partial counts. An absent summary means usage is unknown
or the core predates `turn_usage`. The legacy `UsageUpdate.usage` dictionary
still carries provider counters, which are cumulative for Codex.

Check `list_providers(operation="interactive")` and
`feature_status(operation="interactive", ...)` for the `turn_usage` status
on the selected route. An unavailable status means the route has no passing
live receipt. Events on that route can still carry a summary. For app-only
sessions, pass `selected=("turn_usage",)`. The `turn_usage` entry then follows
the profile's `app_tools` entry.
[Provider accounting](providers.md#interactive-turn-usage)

### Turns and approvals

Use one `events()` iterator for the entire session. Wait for `TurnFinished`
before sending the next message. Use `TurnStarted.command_id` and `turn_id`
to associate updates with an accepted send. The answer can include deltas
followed by a snapshot of the completed message. Tool, plan and usage
updates depend on what the provider reports. Claude plan updates from
TodoWrite and task tools have fake-CLI coverage only.
Codex plan notifications have fake-CLI coverage and await live verification.

Each command returns a `CommandResult`, also present in the event stream.
Check `outcome` and `error` before proceeding. A command that fails locally
or loses the core before it can receive a receipt raises `SessionError`
with a `code` and possible `reason`. Opening the handle does not imply the
provider is ready. `SessionState` reports readiness and attestation, and
`SessionFinished.result` is the authoritative terminal outcome. Handle
`SessionError` around commands that may race startup or settlement.

Python waits asynchronously for command admission, then registers each command
before scheduling its write. A bounded dispatcher serializes writes and consumes
receipts before putting them in `events()`. Admission waits are cancellable;
close or terminal loss settles callers still waiting for admission.
With a core advertising `interactive_event_credit`, Python negotiates an event
window before opening the session. Awaiting `reply()` inside iteration can then
settle even when lossless events fill the window. Receipts have their own bounded
storage and are decoded continuously. Cancellation of a command waiter leaves
its submitted command and public result in flight.

The negotiated FIFO holds at most 512 events and 34,603,008 encoded bytes,
including each line feed. Every non-droppable event except a command receipt
uses credit. Consuming an event returns its credit. Optional deltas and tool
updates use unused capacity and may be evicted with one `stream_truncated`
notice after the affected turn ends. Snapshots remain distinct finished
messages and are never coalesced. Up to 16,385 public command receipts, each
at most 2,048 encoded bytes, have independent storage. Public iteration merges
receipts and events in wire sequence order.

The core sends a `commands_done` barrier after cleanup and every admitted
command's receipt. Python then settles unadmitted command waiters and stops
submitting decisions. Remaining lossless events drain in order before the
terminal result, with bounded reader backpressure. An abandoned consumer can
still fail with `consumer_stalled` after 30 seconds without progress. Explicit
close and cancellation use counted draining and report discarded events.
Provider failures, withdrawn approvals and the core's event backlog bound
still apply. Always check command outcomes and the terminal result, and clear
pending approval cards on terminal loss. Automatic policies fail closed if
credit pressure persists for 30 seconds; they never grant an action to free
capacity.

Without feature advertisement or an event window, both peers use the legacy
path and send no extension frames. The legacy SDK queue and control reserve
are each bounded by 256 frames, and the reserve also has a byte cap. If an
iterator awaits a reply behind a larger lossless burst, the reader cannot
reach the receipt. After 30 seconds without progress it reports
`consumer_stalled`. With an older peer, consume events concurrently with the
reply, then inspect its result from a separate task.

Show the exact `ApprovalRequest.action` and the offered `decisions`.
Send the user's choice through `reply` with that request's ID only while
it is pending. Incomplete previews offer refusal decisions. Claude tool
requests can offer `allow`, `deny` and `cancel`. For a question, send
`answer` and the selected `answers` mapping, or `deny`. In a persistent
Claude chat, accept a plan exit with `accept` and an offered `next_mode`.
The core ends the plan turn as `plan_accepted` and reopens in the selected
mode before the next turn. In an ephemeral chat, offer only `deny` even if
`decisions` includes `accept`. If `accept` is absent from `decisions`, the
core rejects it first with `invalid_request` and reason
`decision_not_offered`. An otherwise valid `accept` in an ephemeral chat
returns `unsupported_operation`.
`ApprovalResolved` marks the request as no longer pending. Automated review
completions, when a provider emits them, are observations. Their
`review_id` cannot be used with `reply`.

Codex command approvals use the decisions offered on the request. A complete
command preview may offer a single-use `accept`. When the core cannot verify
that the request exposes all of its permission scope, it offers refusal
decisions. Use `decline` when offered and `cancel` to interrupt the turn.
File approvals include the authoritative patch. A non-null `grant_root`
requests permission to write beneath that root for the rest of the native
process. Show this scope alongside the patch before asking for `accept`.
The core omits `accept_for_session` for this request. Permission grants,
when offered, cover the displayed permissions for the current turn.

Codex 0.181 adds `pathUri` and `movePathUri` to file changes. The core compares
them with the displayed paths and does not forward them. If one names another
environment or another file, only refusal is offered. A missing or null value
means Codex does not state the location, and the patch can be accepted. The
core ignores other new fields of a change, because path, kind and diff are still
shown in full. An unknown field in the kind of a change or in the request itself
leaves only refusal: it could add a target or widen what accepting grants.

The core retains the normalized decision scope independently of the queued
reply and checks it again at each native write attempt. Reusing an ID or
changing a queued decision, reply fields or permission scope cannot authorize
a different action. Withdrawal, turn completion and cancellation invalidate
pending grants before they reach provider stdin.

A native refusal can be sent even when the displayed choices contain only
acceptance or cancellation. This does not add a choice to the card or authorize
an unoffered cancellation. Refusal writes have a 30-second control budget.
If the write stalls, the core cancels it and closes the exchange within the
five-second close grace period, then stops the provider. An expired approval
retains its shorter, one-second refusal-write budget. These bounds apply even when `approval_timeout_seconds` is omitted;
manual chat still waits for the caller's decision until another lifecycle
limit ends the wait.

### Closing, titles and resume

`interrupt()` waits for the provider's acknowledgement of an interruption.
An optional `turn_deadline_seconds` interrupts an overdue turn, and
`idle_close_seconds` closes an idle session. `startup_timeout_seconds`
bounds readiness. `approval_timeout_seconds` bounds an unanswered approval.
`close()` ends the session and waits for cleanup. It works without a
running event consumer. Under backpressure, an `events_discarded` notice
reports discarded updates before `SessionFinished`. Leaving the async
context settles the session, including on task cancellation.

For a persistent chat, pass `title` at open or call `set_title` between turns.
Mid-session renaming requires Claude's connected `/rename` command. Resumed Claude
sessions report unknown titles until a title is set. Keep the provider's
lowercase canonical UUID from `SessionState.native_session_id` or
`SessionFinished.result.native_session_id` and pass it as `resume_session_id`
when reopening a saved session. A fresh Codex thread can report an ID
before its first turn creates a saved rollout. Wait for a completed turn
before offering Resume for a new Codex thread. On resume,
`SessionFinished.result.error.code == "session_not_found"` means the
native CLI could not find the saved session. Offer a new chat and keep
the app's transcript available.

Use the same account, workspace and store on resume. The application owns
its transcript and any authorization to resume. Codex sets names through
App Server and reports the native thread name when available. See the [resume
policy above](#sessions).

The library allows one writer per provider session ID and store for an OS
user. It checks for a native Claude writer at resume when `claude agents`
is available. A native writer started later can still overlap, so close
one app before opening the other. The verified handoff command varies by
platform and provider.
[macOS Claude steps](evidence/interactive.md#claude-code-terminal-handoff)
and [Linux and Windows results](evidence/interactive.md#interactive-rows-on-linux-and-windows-2026-12-18)

## Run and cancellation

- Every operation runs on one `agent-subprocess-core` process: the core
  that the platform wheel bundles, or the absolute path in
  `AGENT_SUBPROCESS_CORE_PATH`. That variable is trusted deployment
  input, it takes precedence over the bundled core, and the core is never
  searched on PATH. An empty or relative value raises `ValueError` from
  `Client()` and from a directly built `Session`; a core that is missing
  or cannot start gives `core_error` and starts no provider.
- `Client()` resolves the official CLI using PATH and the known locations in
  the [provider guide](providers.md#binary-discovery). The optional
  `executables` mapping selects a trusted absolute path or a tuple with the
  absolute executable path followed by fixed launcher arguments. Choose
  executables in deployment configuration. A directly built
  `Session(request, executable)` also accepts a relative program. Windows uses native `.exe`
  launchers and the default Proactor event loop. Each run checks that the
  CLI declares the options it needs and the subscription sign-in before
  sending the prompt. See
  [compatibility checks](providers.md#compatibility-checks). Use
  `await client.run(request)` to get a `RunResult` without a streaming consumer.
- `async with client.start(request) as session` starts a run. Use
  `session.events()` for one async event iterator, `await session.wait()` for
  the result and `await session.cancel()` to request cancellation. Events
  and `wait()` refer to the same run. A directly built `Session` resolves
  a relative program against the host's working directory. The SDK captures
  it with one synchronous `os.getcwd()` call on the session's first loop
  step, before another loop turn can change it. The owner thread resolves
  paths, converts request path objects, checks the executable and creates
  the core process. Leaving the context requests cleanup
  of a still-active run. Expected startup failures yield a session with a
  failed result and a `finished` event. A request the wire cannot carry
  (an invalid deadline, prompt text or run ID, an unknown provider, a
  permission profile that is not text) settles that way before the core
  starts, so no process is launched for it.
  A request rejection recorded by the owner before the watchdog expires
  takes priority over expiry.
- Startup guarantees bounded caller waiting, finite SDK-controlled startup
  waits and retries, and eventual owner termination once external
  operations return and the OS permits cleanup. Alongside the working
  directory snapshot, the event loop makes short synchronous calls to
  start the owner thread and attach pipes through asyncio. On POSIX,
  attachment includes inspecting the descriptors and setting them to
  nonblocking mode. A caller's `__fspath__()` or process creation can occupy
  the owner thread indefinitely. The owner keeps supervising a child even
  when cleanup outlasts the watchdog. If a kill is refused and stdin fails
  to close, a child waiting for EOF can stay alive. The owner retries
  once if it still owns an open stdin. On Windows, a failed close can leave
  a child-side pipe descriptor open and prevent EOF. If a paused loop has
  begun registering a pipe, the owner leaves that handle with the loop
  until it resumes or closes.
- A valid `finished` from the core settles the run at once, even while the
  core is still exiting; the SDK reaps it in the background under the
  watchdog below. When the event loop shuts down first (`asyncio.run`
  cancelling the tasks it leaves behind), the SDK treats that as a cancel:
  it keeps serving the core until it exits or the watchdog expires, so
  shutdown waits at most that long, and a session nobody awaited still
  publishes its terminal `finished` and result, which a later loop can
  read. The core process has one owner from launch until it is reaped and
  its pipes are closed, a thread of the SDK's own that reaps it on every
  platform whether or not the event loop still runs, so asyncio's child
  watcher is never involved. If the caller closes the loop before the SDK
  closed the core's pipes, that owner closes them. A
  POSIX core still running at expiry keeps running to finish its provider
  cleanup: the SDK closes its pipes and drops the operation's state, and
  the owner reaps the core later, even after the loop closed, without
  calling back into a closed loop. On Windows the SDK kills the core at
  expiry and keeps serving it until the exit confirms the kill; a core the
  OS refuses to kill is left to its owner the same way as on POSIX.
- Use an application-owned run ID to route events and cancellation. The
  library supplies its own run ID for correlation. The native session ID has
  meaning only to its provider.
- For Windows probes and one-shot runs, a pending named-pipe read can be
  awaiting an IOCP completion with data already in flight. After CLI exit and
  after requesting job termination, the core waits for output EOF, cancellation
  or the operation deadline. Session preflight probes use the session startup
  deadline. An idle grace period cannot prove that these pipes have no unread
  output. A pipe that never completes its read reaches the deadline rather
  than a grace timeout. Established interactive sessions use separate close
  and stderr-drain bounds.
- Configured one-turn close checks allow two seconds for provider scheduling
  after the answer. Codex shares that bound across stdout EOF, zero exit and
  descendant settlement, capped by the session close deadline. Claude gets the
  same exit and settlement allowance after stdout drain, capped by the run
  deadline. Exceeding the close bound is a `protocol_error`; cleanup must still
  confirm the provider tree has stopped before completion is reported.
- The core continually drains provider stdout and stderr, and the SDK
  drains the core. A client waiting
  without reading events can still finish. If the queue fills at 128 pending
  events, the remaining live updates are dropped and `stream_truncated`
  precedes `finished`. The core bounds its own output buffer too, so a
  reader that stalls the core can also get `stream_truncated` while the
  SDK queue still had room; it is one marker either way. The final result remains authoritative. The runner
  caps native records at 1 MiB and total emitted answer text at 4 MiB.
  Configured Claude runs apply a 4 MiB cumulative limit to answer previews
  and a separate 4 MiB limit to the reconciled final snapshot.
  Cancellation and deadline handling stop the managed process group on POSIX
  or the Win32 Job Object on Windows, then resolve the same terminal outcome
  for both readers. On POSIX the group leader stays unreaped until cleanup
  ends, so its group ID cannot be reused while the group is signalled.
  As in the Rust core, cleanup ends only once the process table shows the
  group gone: after the grace period every check follows a forced stop, and
  a refused signal is retried rather than reported. A provider process that
  cannot be ended therefore keeps the run from finishing for as long as it
  lives. A host where the library cannot list its own process group (on
  Linux, a `/proc` from another PID namespace) gets `provider_error` before
  any CLI starts. Process ownership is supported on Linux, macOS and Windows
  only; other POSIX systems fail with `provider_error` the same way. An exit
  status above 255 counts by its low byte, as
  `waitpid` reports it.
- Watchdog exception: from the first of cancellation, the deadline, a
  broken protocol, the core's exit or the closing of its stdin, the SDK
  waits 30 s for its `finished`. If none
  comes, the result is `failed` with `core_error` and the SDK stops
  waiting. On Windows it kills the core, whose Job Object ends the
  provider tree, and waits for that exit. On POSIX, or when Windows
  refuses the kill, cleanup then stays with the core and is not awaited:
  the SDK closes its pipes to the core, drops the operation's state and
  leaves the process to its owner thread, which outlives the event loop.
- During startup, cancellation waits for the owner to confirm that no child
  was created or that it was reaped. If startup exceeds the watchdog, the
  SDK settles and releases the operation. The owner still kills and reaps
  any child whose process creation or pipe attachment outlasts the watchdog,
  even if the loop has stopped.

## Host authentication

`await client.auth_status("codex")` reads a snapshot. `await client.sign_out("codex")`
explicitly signs out the selected CLI account and succeeds only when a fresh
snapshot verifies `signed_out`. If the Codex profile is already signed out,
the call succeeds without a logout request. After a successful logout reply,
the core retries status verification for up to three seconds within the
operation deadline. Sign-out stops reading account status on cancellation
or deadline expiry. Logout RPC errors report a fixed description for
recognized causes. The failure excludes provider error text and data.
Both calls accept `deadline_seconds`. These
calls act on the worker's installed CLI and its credential store.

The same status and sign-out calls accept `"claude"`. For the default
Claude credential store, auth leaves `CLAUDE_CONFIG_DIR` unset. A configured
store is passed to the CLI explicitly.

On qualified Linux, macOS and Windows desktops,
`client.start_sign_in("claude", method="gui")` lets Claude Code start its own
browser flow on the CLI host. `AuthGuiStarted` confirms the CLI launch and
carries only a sequence number. The CLI manages input, output and credentials.
A fresh eligible status and a successful child exit are required for success.
The SDK provides a terminal remedy when the GUI route cannot complete sign-in.

If the caller has a terminal, use
`client.start_sign_in("claude", method="terminal")` from a foreground
controlling terminal on macOS or on Linux with child subreaper support,
or an existing console on Windows.
`AuthTerminalStarted` signals that the core launched the CLI with direct
terminal handles. Complete the sign-in there. Whoever provides the
terminal, such as an IDE or SSH session, can see what Claude prints just as
when you run `claude auth login` there.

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

Show the challenge to the user who requested the login. Treat both values as
transient and keep them out of host logs, transcripts and serialized
application state. The event stream ends with one `AuthFinished`. You can
call `wait()` without consuming the stream, and `cancel()` explicitly
ends a pending attempt. Leaving the context cancels and cleans up an
unfinished attempt.

`AuthResult` includes the operation's `outcome`, a `status`, an optional
`plan` and an optional structured `error`. Status is `signed_out`,
`signed_in_eligible`, `signed_in_ineligible` or `unknown`. A successful
sign-in requires an eligible account. On cancellation, `cancellation` can
report `accepted`, `missing_attempt` or `missing_acknowledgment`. The
snapshot can show an account that finished signing in during cleanup.
The terminal outcome still reflects the cancellation or timeout.

For Claude GUI sign-in, `auth_cleanup_unsafe` takes precedence over
cancellation or timeout. The account status is `unknown`. The core
continues cleanup and retains the store claim after returning the result.

Use `list_providers(operation="auth")` and
`entry.feature_status(operation="auth")` for the worker's candidate checks.
Both providers return entries for status, browser, device, GUI, terminal and
sign-out. Codex offers device sign-in. Claude offers GUI sign-in on qualified
desktops and terminal sign-in when the caller provides supported handles.
On macOS, the GUI route requires graphics access in the caller's login
session. If that check fails, `gui_sign_in` reports `desktop_unavailable`
and sign-in returns `auth_terminal_required` before launching login.
Discovery can still report `not live-verified` for eligible sign-in and
sign-out routes. The recorded live checks cover Codex device sign-in on
Linux and macOS, including success and timeout from a Linux GUI host.
Codex sign-out passed on macOS. Claude terminal sign-in, status and sign-out
passed on Linux. Claude GUI sign-in and cancellation passed live on Linux
and Windows and in a macOS Aqua session. An SSH caller on macOS received the
terminal sign-in remedy before launch. Codex logout failed on the tested
Linux profile without a Secret Service keyring. The library returned a
fixed explanation for the provider's recognized failure reason.
[Authentication verification](evidence/accounts.md#host-authentication-qualification)

## Workspace trust operations

The Python client exposes `inspect_workspace_trust()`,
`grant_workspace_trust()`, and `revoke_workspace_trust()`. Each takes a
provider, an absolute folder, and `maintenance_window=True`. The caller
must enforce the maintenance window. For a grant or revoke, request a
preview with `dry_run=True`. Applying the change requires explicit
`consent=True` and the current preview token for that action and folder.

A `WorkspaceTrustResult` reports the mutation state and helper state
separately. On failure, `WorkspaceTrustError.result` carries those states.
The core enables native trust operations for Codex and Claude Code on
Linux, macOS and Windows. Preview reports can include `preview_note` with
a limitation to show the user. `splits_hard_links` is true when a preview
proposes or a verified change completes a replacement that leaves other
hard links pointing at the old file. The report omits internal staging
details. [Integration guide](guides/workspace-trust.md#maintain-native-workspace-trust)

## Provider inventory

Use `await client.list_providers(include_usage=False, deadline_seconds=15)` to
inspect availability without a prompt. The result contains `ProviderInfo`
entries for both providers, including missing or incompatible CLIs. Inspect
`auth_status` and `error` to decide what the user should do next. Ask for
usage explicitly to get `RateLimitWindow` entries where reported. The
`output_schema` feature describes the selected executable's verified
fresh ephemeral `prompt_only` run. See
[provider inventory](providers.md#list-providers-and-usage).

`info.feature_status(permissions="prompt_only", session="ephemeral",
resume=False, selected=())` returns an immutable tuple of `FeatureStatus`
records for `output_schema`, `reports` and `answer_deltas`, in that order.
Each record has `name`, `available`, `code`, `message`, `minimum_version` and
`deferred_checks`. Each query checks one feature with any `selected` features
against the same packaged rules as preflight. It starts no process.
Availability describes static eligibility in this build. Installation,
capability, account, workspace and runtime checks remain deferred to the core.
This projection does not use or change the inventory's flat positive
`features` tuple and cannot authorize a run. Codex reports defer the
`developer_instructions` check until launch. Interactive discovery and future
run options are outside this projection.


## Events and results

Each event has a run ID, a provider, a kind and a per-run sequence number.
Sequence gives the order observed by the library. The event stream ends with
one `finished` event carrying a `RunResult`, including when startup fails.

`event.run_id` is the correlation ID of the run. It is the same on every
event, including each answer delta and snapshot, and equals
`Session.run_id` and `RunResult.run_id`. An application that merges several
runs into one stream routes text by this ID. `sequence` orders events within
one run only. Chat events carry a `turn_id` instead.

Which runs stream text depends on the route:

| Route | Live answer text |
| --- | --- |
| Restricted Codex run | Complete snapshots only, because `codex exec --json` reports finished messages |
| Restricted or app-only Claude run | Deltas, then a snapshot |
| Configured Codex run | Snapshots. With [`answer_deltas=True`](#answer-deltas), deltas and then a snapshot |
| Configured Claude run | Snapshots. With `answer_deltas=True`, deltas and then a snapshot |
| Codex or Claude [chat](#turns-and-approvals), and app-only sessions | Deltas, then a snapshot |

To stream Codex text, use a [configured run](guides/configured-runs.md) with
`answer_deltas=True` or a chat. Restricted Codex runs refuse the selector.

| Event | Meaning |
| --- | --- |
| `started` | The managed launch is active. Native session metadata can arrive later. |
| `activity` | Available user-visible work status from the runtime, such as a tool starting or completing. |
| `answer_delta` | Append this text to the current response. Produced by a transport that exposes text deltas. |
| `answer_snapshot` | Replace the current response with this complete text. Used for completed messages or to reconcile the displayed answer. |
| `tool_inventory` | Provider-reported native tools and MCP servers when the inventory becomes known. |
| `app_tool` | Call, result or denial of an app tool. |
| `finished` | Terminal result. The successful final text in the result is authoritative. |

`RunResult.auth_source`, `SessionResult.auth_source` and
`ProviderInfo.auth_source` have type
`AuthSource | None`. `AuthSource` is the literal union of
`"subscription"` and `"api_key"`. Older cores and routes without
verified evidence yield `None`. See [authentication source](providers.md#authentication-source)
for the admission rules.

`RunResult` includes the run ID, provider and a `status` of `succeeded`,
`failed`, `timed_out` or `cancelled`. A successful result carries `text`.
For a configured one-turn run, `text` is `""` if the provider completes the
turn without a final answer, for example after carrying out a tool action.
Provider metadata such as `native_session_id`,
`actual_model` and `usage` is optional. Requested values remain distinguishable
from values observed in provider output. Partial text can be displayed during
an interrupted run and must retain its interrupted status.

Unsuccessful results carry a normalized `error` with `code` and `message`.
Expected codes include `cli_missing`, `invalid_request`,
`unsupported_setting`, `permission_denied`, `auth_required`,
`subscription_required`, `auth_check_failed`, `quota_exceeded`, `provider_error`,
`protocol_error`, `core_error`, `timeout`, `cancelled` and, for resumed
sessions only, `session_not_found` and `session_busy`. `core_error`
covers a missing core, a protocol failure, a missed watchdog, or a store
resolution or writer claim setup failure. A missing Codex home on a fresh
operation returns `auth_check_failed` with instructions to check `CODEX_HOME`
and run `codex login` in the same environment. This also applies to ephemeral
configured runs, which retain store identity and SQLite locality checks. A
missing store on resume remains `session_not_found`.

On Linux, claims use `<account-home>/.agent-subprocess/claims` from the OS
account database, independently of `HOME` and XDG variables. Ancestry from `/`
must be root/account-owned without group/world write access (including ACL
masks); claim directories and empty files must be account-owned 0700 and 0600.
Unsafe paths fail with `core_error` and are never repaired automatically.
Stop library operations before repairing ownership, modes or symlinks.
For upgrade or rollback across the old Linux layout used by 0.5.0 and 0.5.1,
stop every library operation for the account, including fresh interactive
sessions, and switch all callers together. Empty locks need no transfer;
provider stores and native IDs remain usable. NFS homes require trusted
administration and working `flock`; cross-host coordination is not guaranteed.
[Writer claim guarantees and recovery](protocol.md#session-writer-claims)

Success requires valid terminal output and a clean provider exit. Restricted
runs also require a usable result. Missing or malformed terminal output
produces a protocol failure when no recognized provider failure explains the
exit, even if the process exit code is zero.
A provider may continue after a denied tool call, so one tool denial alone
does not determine the run status.

Raw observations can contain prompts, paths or account information. Keep raw
stderr and provider event payloads out of default diagnostics. Use synthetic
fixtures for parser examples and tests.

Configured one-shot runs are enabled on macOS, Linux and Windows. Their private
[screening fixtures](reference/configuration-screening.md) do not change clean or
interactive request validation, launch behavior or error handling.

Configured one-turn runs for Claude and Codex implement the public wire and manual
approval API on macOS, Linux and Windows, including native deltas and auto-deny.
Claude auto-approve enables the bounded file-tool scope, Codex auto-approve
new files and edits inside the workspace. See
[configured runs](guides/configured-runs.md) for consent and discovery,
[approvals](reference/auto-approve-scope.md#manual-approvals) for receipts and
[refusals](reference/configured-run-behavior.md#compatibility-and-refusals) for remedies.

### One-shot native tool selections

`RunRequest(native_tools=...)` accepts a list or tuple of distinct registered
tool names and stores an immutable tuple. Check [native tool
availability](providers.md#native-tools) before requesting a tool.
`SessionRequest` recognizes the field and rejects nonempty selections on
interactive `user_cli` routes.

A refused selection raises `RunSettingError` on run entry or `SessionError`
on interactive entry. The error carries a `tool`, `reason` and `remedy`.
Malformed selections use `invalid_request`. Closed tool cells use
`unsupported_setting`.

An image selection requires `artifact_dir`. The result contract exposes
`RunResult.artifacts`, a tuple of `RunArtifact` records with an absolute
`path`, `media_type` and `byte_count` for each published file. All
`image_generation` routes are currently closed.

### App tools

The Claude app tools profile is available on macOS arm64, Linux x86-64 and Windows x64.
Other platforms refuse it until their [live rows](evidence/tools-and-images.md#claude-app-tools) pass.

`permissions="app_tools"` selects a fresh ephemeral Claude run with
app-owned stdio MCP servers. An `AppToolsConfig` registers one server named
`app`. Supply an absolute worker-local executable, literal argv
and 1-32 unique app tool names matching `[a-z][a-z0-9_]{0,63}`. The config
accepts at most 64 arguments and 8 KiB of UTF-8 across the command, arguments
and tool names, measured before JSON escaping. The optional native allowlist
accepts only distinct `Read`, `Grep` and `Glob`. These tools can read paths accessible to the worker,
including absolute paths and symlink targets. Apply OS-level confinement
where the app needs a filesystem boundary. The profile supports usage and
SDK-local tags.

Use `AppToolsServers({"catalog": catalog, "lookup": lookup})` to name
1-8 servers, each configured with an `AppToolsConfig`. Names contain 1-32
lowercase ASCII letters or digits, with optional single hyphens or
underscores between them. Claude Code reserves `workspace`,
`claude-in-chrome` and `computer-use`
([MCP reference](https://code.claude.com/docs/en/mcp)), and `widgets` in cloud
sessions and on self-hosted runners
([changelog](https://code.claude.com/docs/en/changelog)). A request with one of
these names returns `invalid_request`.
The 8 KiB budget applies across all servers and counts the server name
once per server and once per allowed tool. Set the native read allowlist on the wrapper for a
run. Leave each nested `native_tools` empty. Named servers are
available on macOS arm64, Linux x86-64 and Windows x64 with Claude Code 2.1.357
or newer. Check them with
`feature_status(..., selected=("app_tools_multi_server",))`, which returns this
entry after the one for the profile.

Set `system_prompt` on the request to give Claude the app's own instructions.
It works with both server configurations and only with
`permissions="app_tools"`; other profiles refuse it with
`unsupported_setting`. Supply 1 byte to 16 KiB of UTF-8 text. Blank text and
NUL characters return `invalid_request`.

- The text replaces Claude's default system prompt. The CLI still adds a
  line of its own that identifies the agent, and managed settings still apply.
- The core writes the text to a private temporary file that only the worker
  account can access and passes its path with `--system-prompt-file`. It
  removes the file after Claude exits.
- The text stays out of the process arguments, events, errors and `repr`.
  The model reads it and can repeat it in an answer, so keep secrets out.
- Claude Code treats a line containing only
  `__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__` as a cache marker
  ([CLI reference](https://code.claude.com/docs/en/cli-reference)).

The prompt is guidance for the model. The tool allowlists and the app's own
checks remain the permission boundary. Check availability with
`feature_status(..., selected=("app_tools_system_prompt",))`. It is
available on the same platforms and from the same version as named servers. A
request with named servers and a system prompt needs both.

The core guarantees this boundary:

- The core forwards only allowlisted app tools.
- Built-in tools are switched off by CLI flags and confirmed absent in
  `init`, just after the prompt; any deviation stops the CLI. Selected
  native read tools are the explicit exception.
- Managed (admin) settings, including managed hooks, apply as in the CLI and
  run outside the relay.

Two limits remain. A CLI that ignores its flags could act before the core
detects it. An app action already handed over may finish after a cancel.

The core starts each app server in the restricted environment used for CLI
launches, completes its MCP handshake and reads its tool list once. A
server that does not start or lacks an allowlisted tool ends the run with
`app_server_startup` before Claude starts. Claude sees only the allowlisted
definitions. The list stays fixed for the run: change notices are ignored,
and server requests such as sampling, roots and elicitation are refused.

The core checks subscription authentication and the credential store before
the launch, and the store again before the prompt. The prompt also waits
until Claude has completed its MCP handshake with the core and `mcp_status`
shows every requested server connected with exactly its requested tools.
An incomplete inventory can finish within the shared startup deadline.
On `system/init`, the core checks the complete tool inventory, server,
`dontAsk` mode, workspace, subscription authentication, model, session ID
and any reported explicit effort. It also refuses loaded skills and slash
commands. Assistant output and tool calls require a valid init.

Claude also sends records that only inform a user interface, such as status
and lifecycle notices, before, during and after the turn. The core ignores
them, including types it does not know, and publishes nothing about them.
An unknown control request, a background task or a record of any type that
names a different permission mode still ends the run. More than 65,536
ignored records end it too. `keep_alive` lines do not count toward that limit.

A call reaches the app only while the turn is open, between a valid init and
the turn's result. Its tool-use ID must come from an earlier Claude record of
the same turn, name the same tool and be unused. Any other call gets an MCP
error and the turn continues. The core checks this again when it writes the
first byte to the app server. From that byte on, the call counts as handed
over. When Claude withdraws a call, the core drops it if the app has seen
nothing of it. Otherwise the core finishes writing it and sends
`notifications/cancelled`. Claude's final answer, cancellation, timeout and
failure end all writes to the app. They drop the waiting calls, and a partly
written call is never completed. On Windows one exception remains: if the core
already gave the last bytes of a call to the system, the call can still arrive.
As on every run, a cancel that arrives after the core has settled the result
does not change it.

The app server has to run until Claude has finished, also after the final
answer. If it exits, or sends a frame that is larger than 4 MiB or violates
MCP, the run ends with `app_server_lost`. If Claude failed first, the run
reports Claude's failure. If Claude does not answer a status request within 30
seconds while the app servers still run, the run ends with `app_mcp_timeout`,
even if its result has arrived. During a turn the core asks again 250
milliseconds after each reply, but not after the result, so it can miss a
server change since the last reply. The core does not restart the server. A
tool result can contain `text`, `image`, `audio`, `resource_link` and
`resource` blocks with their required fields. These are all types of MCP
2025-11-25, and the core accepts them for every supported revision. Any other
type violates MCP. The core discards a reply whose valid ID matches no open
call. The allowlisted tool definitions together can also take up to 4 MiB. At
most 32 calls can wait for one app server at a time, and at most 128 for all
servers of a request together. The core refuses more. The run also fails if
Claude reports success for a call the app did not complete.

The core sets no time limit for a single call. The run deadline or the
session's turn deadline ends it, or Claude's own
[tool time limit](https://code.claude.com/docs/en/mcp), about 28 hours by default.

The app still authorizes each call for its user and validates the arguments.
A cancelled or failed run can have committed an action. Use app-owned
idempotency before retrying.

App calls emit `app_tool` events with the unqualified name, call ID and
`call`, `result` or `denied` phase. `call` means the core started to write the
call to the app. `result` follows the server's reply, with `is_error=True` for
a tool or protocol error or a cancelled call. `denied` means the core or
Claude refused the call, or it was withdrawn before the app saw it. Native read calls use ordinary activity events. Events carry no
tool arguments, results or provider diagnostics.

The provider guide lists [what can remain after a core kill](providers.md#app-tool-runs).

#### App tools in interactive sessions

Use `SessionRequest(permissions="app_tools", session="ephemeral", app_tools=...)`
with Claude and the same server configuration as the run profile. Omit workspace trust,
approval, environment passthrough, title, resume and native tool settings.
The session reports `approval_mode="ask"` and emits no approval requests.
App servers live across turns, and a `system_prompt` applies to every turn. Check
`feature_status(operation="interactive", permissions="app_tools", session="ephemeral")`
on the worker's Claude inventory before opening. The profile is available on
macOS arm64, Linux x86-64 and Windows x64. Every other OS and architecture needs its own
[passing live session checks](evidence/tools-and-images.md#claude-app-tool-sessions) first.

The core forwards only allowlisted app tools. Built-in tools are switched off
by CLI flags and confirmed absent in `init`, just after each prompt. Any
deviation stops the CLI. A CLI that ignores its flags could act before the
core detects it. Managed (admin) settings, including managed hooks, apply as
in the CLI and run outside the relay.

Before releasing the first prompt, the core checks the subscription and
credential store, completes both MCP handshakes and checks the connected tool
inventory. The inventory stays fixed for the session. A call needs an unused
tool-use ID registered for that server and tool in the current turn after a
valid `system/init`. A refusal returns an MCP error to Claude. The core drops late
replies and refuses calls it can attribute to earlier turns.

A delayed record that names no earlier prompt, message, call or result cannot be told apart from the open turn, so its call can reach the app once, for an allowlisted tool only.

An interrupt revokes the turn's app calls and lets the session take a new turn
after Claude acknowledges the interrupt and finishes the old turn. An interrupt
before the turn starts can end that turn as `failed`. The interrupted
prompt stays in Claude's conversation, so a later turn can still act on it and
call allowlisted tools. Open a new session to rule that out. The core drops calls
it has not started writing to the server. It completes a started write and
sends MCP cancellation for an interrupted turn. Close, cancel and
terminal failure instead close the pipe and stop the app server. An app
action already handed over may still finish. On Windows, a write already
handed to the operating system can still arrive. The app authorizes each call,
validates arguments and owns idempotency.

`ToolCall` events carry the unqualified tool name in `tool`, an opaque
`call_id`, category `mcp`, and status `started`, `completed`, `failed` or
`declined`. Arguments and results are absent. A server that cannot start fails
the session with `provider_error` and reason `app_server_startup`. Loss of any
server ends the session with `app_server_lost` and stops the remaining
servers. An MCP timeout or a missing status report from Claude ends it with
`app_mcp_timeout`. The core never restarts a server during the session. The
[provider guide](providers.md#app-tool-runs) describes what can remain if the
core itself is killed.


### Tool inventory

Read `RunEvent.tool_inventory` on a `tool_inventory` event and
`RunResult.tool_inventory` for the latest usable observation. The
`ToolInventory` contains native tool names and typed `McpServer` entries
with name, status, source and tool names. `None` means unavailable. An
empty tuple means the provider reported an empty list. Claude `app_tools`
runs report MCP inventory from `mcp_status` before the prompt, with
`native_tools=None` until init. Other Claude runs use the inventory in
`system/init` for reporting only, just after the prompt. An MCP server can
also have unknown provenance or tool names.

## Subscription usage guard

Pass `max_used_percent={"session": 80, "weekly": 90}` on a fresh
ephemeral restricted `prompt_only` run to check subscription headroom
before inference. A value strictly above its threshold returns
`usage_headroom`. Equality passes. The five-hour and seven-day windows
are account-wide. The terminal `usage_readings` tuple includes only
verified, requested windows, in session then weekly order. These
snapshots measure quota utilization. Token and tool counts remain in
`usage_summary`.

The guard opens per provider and system, and each window needs its own
live evidence. See [provider status](providers.md#subscription-usage-guard).
Without evidence for the provider and system, the run returns
`limit_unsupported` and starts no CLI.

The default `on_unavailable="refuse"` returns `usage_unavailable` if a
requested window is unavailable and no verified reading exceeds its
threshold. A window counts as unavailable when the provider does not
report it, its reading is too old or does not belong to the signed-in
account, or the window has no live evidence. Explicit `"allow"` covers only
a requested window that the provider does not report. If the provider
reports it and the core cannot verify the reading, the run still returns
`usage_unavailable`, so a reported number is never ignored. `"allow"` also
still requires a verified account and returns `auth_check_failed` without
one.

A failed or unsettled probe without a specific diagnosis returns
`usage_probe_failed`. A complete Claude auth status reply can report
`auth_required` or `subscription_required` while the core still owns
the probe process and its resources. Login failure, invalid routing,
timeout, and cancellation stop the run. A guard on
an excluded route raises `RunSettingError` with `limit_unsupported` at entry. An
older core without the hello bit returns the same code as a terminal
result before receiving request data. The guard cannot be combined with
image input.

What a Codex reading proves:

- Codex reports its saved login's account and endpoint. The quota reading
  must match that account. The run launches within five seconds of the
  quota request, with the same credential-store and routing settings.
  Codex does not report the account the run uses; a login change in
  between can go unnoticed.
- A quota reading for another account returns `auth_check_failed`. The
  core checks the age again directly before it starts the process.
- The probe loads the user configuration and the run does not. The guard
  returns `auth_check_failed` if a user or project setting selects the
  credential store, the login method or workspace, an account or identity
  feature, the proxy route or a profile. It recognizes them by name, so a
  new Codex setting whose name refers to a login also refuses.

What a Claude reading proves:

- Claude reports its sign-in and its usage in the process that then
  receives the prompt. The `started` event follows the delivery of the
  whole prompt. A refused run has no `started` event.
- Claude can reuse a reading for about a minute. The guard accepts a
  reading up to 90 seconds old. The reply carries no time. The age comes
  from `cachedUsageUtilization` in Claude's `.claude.json`, an
  undocumented Claude record that any process of the same user can edit.
  If a Claude version changes or drops the record, or its account or values
  differ from the reply, the reading is unavailable.
- The account and the organization that the running CLI names must match
  the ones in that file, including the organization's ID. Otherwise the
  run returns `auth_check_failed`.
- The usage record names its account but not its organization. The guard
  refuses a reading that is older than the account profile Claude last
  stored. If someone switches between organizations of one account and
  Claude does not store a new profile time, a reading of the previous
  organization can pass for up to 90 seconds.
- Claude also renews that profile time now and then without a sign-in. The
  cached reading is then older than the profile, and guarded runs return
  `usage_unavailable` until Claude fetches its usage again, for up to about
  a minute. Retry the run after that.
- The account, the credential backend and the endpoint of the run are
  Claude's own statements. If Claude reports an API key as the source of
  the run, the core stops it. That report arrives after the prompt was
  sent, so it does not prevent the request.
- Only a guarded run lets Claude refresh its usage. It replaces
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` with `DISABLE_TELEMETRY`,
  `DISABLE_ERROR_REPORTING`, `DISABLE_AUTOUPDATER` and
  `DISABLE_FEEDBACK_COMMAND`, and keeps `DO_NOT_TRACK`. Claude may then
  also fetch release notes, availability checks and plugin sources, but
  sends no telemetry.

The worker owner must keep the executable, credential store and routing
stable across admission. Two concurrent runs can act on the same reading.
The library makes no quota reservation.

## Image input

Restricted runs accept images on the hosts listed under
[provider status](providers.md#image-input). The rules for the attachments
and for cleanup are the same for both providers.

Attach an ordered sequence of `ImageInput` objects to a nonempty
`Prompt.text` or `Prompt.from_file`. `ImageInput.from_bytes` copies
the bytes at construction. `ImageInput.from_path` reads a regular file
once with the application's access, refuses links, special files and
unqualified filesystems, and retains only bytes. The SDK keeps source
paths and image data out of representations. Linux requires metadata-only
file handles, a trusted procfs reopen, and descriptor-based `statmount`
support to verify locality before filesystem metadata calls. Use
`from_bytes` on macOS and wherever these checks are unavailable.

Each run accepts up to four attachments, at most 1 MiB decoded per image
and 1.5 MiB total base64. The validator accepts single PNG and supported
JPEG rasters within 4,096 pixels on either axis and 4,194,304 pixels
overall. The PNG validator accepts only critical raster chunks. A malformed
envelope fails with `invalid_request`. Closed routes and cores without
`image_input` return `unsupported_input`
before provider launch. A qualified route rejects malformed media as
`invalid_request` and validator failures as `image_validation_failed`.

Claude requires explicit `model="haiku"`. The core verifies the resolved
canonical model before sending any user content. An omitted or
different explicit model, or a `haiku` alias that resolves to another
model, returns `unsupported_input`.
Image input has separate qualification from native image generation.
The usage guard and image input cannot be combined.

Claude receives the images before the prompt and replays them after its own
conversion. The core sends the prompt only if every image came back in order
with the same type and bytes. Otherwise the run ends with
`unsupported_input` and no inference. Claude Code 2.1.357 converts images
over 2,000 pixels on one side or over 500 KiB, although the validator
accepts them, so scale them down first. The same code ends a run whose
images were not accepted within 30 seconds of the launch. A failure that
Claude reports itself before that, such as a missing sign-in or a crash,
keeps its own code.

The replay proves what Claude Code accepted, not what the model received.
After the prompt was sent, Claude Code itself can still strip an image from
the request, and the provider can drop or refuse one. The core cannot see
either.
Compaction is turned off for these runs, and a compaction record fails the
run.

### Codex image runs

Codex runs images through its App Server instead of `codex exec`, in an
ephemeral thread without tools, MCP servers, environments or a workspace
path. The core refuses the run before it sends an image if Codex does not
confirm that isolation, or if Codex's model catalog does not list image
input for the model. An omitted model or effort takes the catalog's default,
not the value from `config.toml`.

Codex records the images first, without a turn. The core sends the prompt
only after Codex accepted them and reported one message with every image in
its place. Codex may return an image in another encoding, so the core
compares the number and kind of the parts and refuses one that carries the
bytes of another attached image. It cannot detect a swap of images that Codex
re-encoded. A missing image, or no confirmation within
30 seconds of the launch, ends the run with `unsupported_input`, and the
prompt is not sent.

After that the 30 seconds no longer apply. A compaction fails the run with
`protocol_error` and any tool use with `permission_denied`, both without an
answer. If Codex switches to another model, `actual_model` names it, and a
model not listed with image input fails the run with `protocol_error`. The
answer arrives as one snapshot at the end.

These runs differ from Codex text runs:

- App Server loads `config.toml`. The core overrides three values that can
  lose or inflate images: `features.unified_image_budget`,
  `model_auto_compact_token_limit` and
  `model_post_turn_compact_threshold_percent`. Settings such as
  `model_verbosity`, `personality` and `model_context_window` can still
  apply. A very small context window can force a compaction, which fails the
  run.
- The thread has short instructions of its own instead of Codex's.
- Hooks from the user or a project do not run. Hooks that an administrator
  manages do.
- A managed policy can turn the image budget off. Codex then reports large
  records, and the run fails with `protocol_error` above 8 MiB.
- Codex can keep thread IDs and configuration rows in its own log and state
  databases. The [live rows](evidence/tools-and-images.md#codex-images) found no image,
  prompt, instructions or thread ID there.

Codex marks the isolation and the image report as experimental. If a release
drops one of them, image runs end with `unsupported_input` before the prompt
and text runs are unaffected. The core cannot see what the provider does with an
image after the request.

### Cleanup

An unsettled image process or verified private residue produces
`image_cleanup_error`. If cleanup is the only failure,
`RunResult.error.code` is also `image_cleanup_failed`. Existing primary
errors such as timeout or cancellation are preserved. The core reports
unconfirmed cleanup after its bounded grace period and keeps ownership
of the process tree and its resources while it continues settlement.
A forced core exit can prevent the cleanup field from reaching the SDK.
