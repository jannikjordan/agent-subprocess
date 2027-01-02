# Results and events

Read streamed events and the terminal result of a run.

## Answer deltas

`RunRequest.answer_deltas=True` requests native live answer text on a verified route. The transport stays unchanged and completed snapshots are never split into generated chunks. Short answers may arrive in one delta.

Set at most one of `output_schema`, `reports` and `answer_deltas=True` in a run.

### Route eligibility

- Explicit Claude deltas are verified for the routes listed in [provider
  evidence](#provider-delta-support); other explicit Claude delta routes raise
  `RunSettingError` with the unverified route and required build.
- Restricted Codex `prompt_only` runs, fresh, persistent and resumed, stream on macOS and
  Linux with Codex CLI 0.180.0 or newer, see [Restricted Codex runs](#restricted-codex-runs).
- Restricted Codex `workspace_read` delta requests raise it for every retention mode: the
  thread that streams has no shell tool to read the workspace.
- On an unqualified host its remedy names the required `run_user_cli_answer_deltas`
  build and workspace consent parameters.
- On a host with verified configured deltas the remedy keeps the consent parameters and
  omits that build prerequisite.
- Configured ordinary text and native deltas have separate qualification cells, enabled
  on macOS, Linux and Windows.
- Do not retry with those parameters automatically.
- [Provider evidence](#provider-delta-support)

### Wire feature

| Selector | Behavior |
| --- | --- |
| `False` | Default streaming, omitted on the wire |
| `True` | Requires `answer_deltas` in the core hello |
| Older core | `core_error` before the SDK writes any request |

Claude continues native `answer_delta` events by default, including schema or report runs when available. Codex sends snapshots unless asked. The hello bit declares wire vocabulary; live support requires qualification.

[Negotiation](../protocol/versioning.md#versioning)

## Events and results

Each event has a run ID, a provider, a kind and a per-run sequence number.
Sequence gives the order observed by the library. The event stream ends with
one `finished` event carrying a `RunResult`, including when startup fails.

- `event.run_id` is the correlation ID of the run.
- It is the same on every event, including each answer delta and snapshot, and equals
  `Session.run_id` and `RunResult.run_id`.
- An application that merges several runs into one stream routes text by this ID.
- `sequence` orders events within one run only.
- Chat events carry a `turn_id` instead.

### Answer rendering

Which runs stream text depends on the route:

| Route | Live answer text |
| --- | --- |
| Restricted Codex run | Complete snapshots. With [`answer_deltas=True`](#restricted-codex-runs), deltas and then a snapshot |
| Restricted or app-only Claude run | Deltas, then a snapshot |
| Configured Codex run | Snapshots. With [`answer_deltas=True`](#answer-deltas), deltas and then a snapshot |
| Configured Claude run | Snapshots. With `answer_deltas=True`, deltas and then a snapshot |
| Codex or Claude [chat](chat-events.md#turns-and-approvals), and app-only sessions | Deltas, then a snapshot |

To stream Codex text, pass `answer_deltas=True` to a `prompt_only` or
[configured run](../guides/configured-runs.md), or use a chat.

### Restricted Codex runs

`answer_deltas=True` moves a `prompt_only` Codex run from `codex exec` to the isolated
App Server thread that [local calls only](local-only.md) uses. Without the selector the
run is launched and checked as before.

- Before the prompt goes out, the thread has to show its settings, features, MCP servers,
  instruction sources, sandbox and account folder as isolated.
- What cannot be shown refuses the run with `unsupported_setting`, and no prompt is sent.
  A computer with managed Codex requirements is refused.
- Deltas belong to one thread, turn and answer message. A new message empties the shown
  text with an `answer_snapshot` of `""`. Reasoning and commentary are never published.
- Only a message that Codex names the final answer when it starts it is streamed, and
  only once Codex has confirmed the turn. Other text arrives with its snapshot.
- Without `local_only`, the account folder's `.env` and a managed configuration act
  while Codex starts, as in a plain run. A managed layer that Codex reports ends the run
  before the prompt.
- A `.env` that only changes proxies, certificates or `PATH` is not detected.
  `local_only=True` refuses to start with either kind of change.
- The completed message is the answer. Its snapshot replaces the deltas.
- Deltas and snapshots count against the same output limit as the answer of a chat.
- A run on the isolated thread has no shell tool.

| Event | Meaning |
| --- | --- |
| `started` | The managed launch is active. Native session metadata can arrive later. |
| `activity` | Available user-visible work status from the runtime, such as a tool starting or completing. |
| `answer_delta` | Append this text to the current response. Produced by a transport that exposes text deltas. |
| `answer_snapshot` | Replace the current response with this complete text. Used for completed messages or to reconcile the displayed answer. |
| `tool_inventory` | Provider-reported native tools and MCP servers when the inventory becomes known. |
| `app_tool` | Call, result or denial of an app tool. |
| `finished` | Terminal result. The successful final text in the result is authoritative. |

### Authentication source

- `RunResult.auth_source`, `SessionResult.auth_source` and `ProviderInfo.auth_source`
  have type `AuthSource | None`.
- `AuthSource` is the literal union of `"subscription"` and `"api_key"`.
- Routes without verified evidence yield `None`.
- See [authentication source](host-auth.md#authentication-source) for the
  admission rules.

### Terminal result

- `RunResult` includes the run ID, provider and a `status` of `succeeded`, `failed`,
  `timed_out` or `cancelled`.
- A successful result carries `text`.
- For a configured one-turn run, `text` is `""` if the provider completes the turn
  without a final answer, for example after carrying out a tool action.
- Provider metadata such as `native_session_id`, `actual_model` and `usage` is optional.
- Requested values remain distinguishable from values observed in provider output.
- Partial text can be displayed during an interrupted run and must retain its
  interrupted status.

### Errors

Unsuccessful results carry a normalized `error` with `code` and `message`. See the [error table](errors.md) for codes and remedies.

### Linux writer claims

- On Linux, claims use `<account-home>/.agent-subprocess/claims` from the OS account
  database, independently of `HOME` and XDG variables.
- Ancestry from `/` must be root/account-owned without group/world write access
  (including ACL masks); claim directories and empty files must be account-owned 0700
  and 0600.
- Unsafe paths fail with `core_error` and are never repaired automatically.
- Stop library operations before repairing ownership, modes or symlinks.
- For upgrade or rollback across the old Linux layout used by 0.5.0 and 0.5.1, stop
  every library operation for the account, including fresh interactive sessions, and
  switch all callers together.
- Empty locks need no transfer; provider stores and native IDs remain usable.
- NFS homes require trusted administration and working `flock`; cross-host coordination
  is not guaranteed.
- [Writer claim guarantees and recovery](../protocol/claims.md#session-writer-claims)

### Success criteria

- Success requires valid terminal output and a clean provider exit.
- Restricted runs also require a usable result.
- Missing or malformed terminal output produces a protocol failure when no recognized
  provider failure explains the exit, even if the process exit code is zero.
- A provider may continue after a denied tool call, so one tool denial alone does not
  determine the run status.

Raw observations can contain prompts, paths or account information. Keep raw
stderr and provider event payloads out of default diagnostics. Use synthetic
fixtures for parser examples and tests.

Configured one-shot runs are enabled on macOS, Linux and Windows. Their private
[screening fixtures](configuration-screening.md) do not change clean or
interactive request validation, launch behavior or error handling.

- Configured one-turn runs for Claude and Codex implement the public wire and manual
  approval API on macOS, Linux and Windows, including native deltas and auto-deny.
- Claude auto-approve enables the bounded file-tool scope, Codex auto-approve new files
  and edits inside the workspace.
- See [configured runs](../guides/configured-runs.md) for consent and discovery,
  [approvals](auto-approve-scope.md#manual-approvals) for receipts and
  [refusals](configured-run-behavior.md#compatibility-and-refusals) for remedies.

## Provider delta support

- Configured Claude and Codex native deltas are implemented through the shared one-turn
  driver.
- Their macOS, Linux and Windows rows are live-qualified and enabled.
- They require separate timing and gate C qualification in addition to the ordinary
  configured route.
- No new permission mode or isolation claim is introduced.
- See [configured
  runs](../maintain/configured-run-checks.md#native-delta-qualification).

- On December 16, 2026, explicit `answer_deltas=True` passed for Claude Code with
  `haiku` on Apple Silicon macOS (Claude Code 2.1.347) for both restricted profiles.
- Each profile passed a fresh ephemeral run, fresh persistent run and persistent resume. The `workspace_read` cells included a tool turn before the answer.
- On Linux x64 (Debian 13, Claude Code 2.1.348) and Windows 11 (Claude Code 2.1.348) the
  `prompt_only` fresh ephemeral run, fresh persistent run and persistent resume passed.
- `ProviderInfo.feature_status()` reports every other Claude explicit delta route unavailable.
- Claude's default native streaming remains enabled.
- Clean Codex exec supplies complete snapshots.
- Restricted Codex runs with `answer_deltas=True` use the isolated App Server thread.

See [delta timing qualification](../maintain/live-checks.md#delta-timing-qualification).
