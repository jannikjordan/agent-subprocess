# Results and events

Read streamed events and the terminal result of a run.

## Answer deltas

- `RunRequest.answer_deltas=True` requests native live answer text on a verified route.
- It does not choose a different transport or generate chunks from a completed snapshot.
- Short answers may arrive in one delta.
- Set at most one of `output_schema`, `reports` and `answer_deltas=True` in a run.

### Route eligibility

- Explicit Claude deltas are verified for the routes listed in [provider
  evidence](#provider-delta-support); other explicit Claude delta routes raise
  `RunSettingError` with the unverified route and required build.
- Restricted Codex delta requests raise it for both permission profiles and every retention mode:
  isolated exec sends snapshots, and Codex CLI 0.177.4 App Server lacks the isolation
  switches.
- On an unqualified host its remedy names the required `run_user_cli_answer_deltas`
  build and workspace consent parameters.
- On a host with verified configured deltas the remedy keeps the consent parameters and
  omits that build prerequisite.
- Configured ordinary text and native deltas have separate qualification cells, enabled
  on macOS, Linux and Windows.
- Do not retry with those parameters automatically.
- [Provider evidence](#provider-delta-support)

### Wire feature

- `False` preserves default streaming and is omitted on the wire.
- Claude continues to emit native `answer_delta` events by default, including during
  schema or report runs when available.
- Codex retains its snapshots.
- A true selector needs `answer_deltas` in the core's hello; an eligible request to an
  older core fails with `core_error` before the SDK writes any request.
- The bit describes wire vocabulary and does not establish a provider's live support.
- [Negotiation](../protocol/versioning.md#versioning)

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
| Restricted Codex run | Complete snapshots only, because `codex exec --json` reports finished messages |
| Restricted or app-only Claude run | Deltas, then a snapshot |
| Configured Codex run | Snapshots. With [`answer_deltas=True`](#answer-deltas), deltas and then a snapshot |
| Configured Claude run | Snapshots. With `answer_deltas=True`, deltas and then a snapshot |
| Codex or Claude [chat](chat-events.md#turns-and-approvals), and app-only sessions | Deltas, then a snapshot |

To stream Codex text, use a [configured run](../guides/configured-runs.md) with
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

### Authentication source

- `RunResult.auth_source`, `SessionResult.auth_source` and `ProviderInfo.auth_source`
  have type `AuthSource | None`.
- `AuthSource` is the literal union of `"subscription"` and `"api_key"`.
- Older cores and routes without verified evidence yield `None`.
- See [authentication source](sign-in-status.md#authentication-source) for the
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
- Every restricted Codex explicit delta request is refused before CLI discovery, including help and
  account probes.
- No clean run uses App Server inference.

- A future Claude cell qualifies separately for `prompt_only` on macOS, Linux and
  Windows, or `workspace_read` on macOS, each with a fresh ephemeral run, a fresh
  persistent run and a persistent resume.
- Use an unpublished candidate with only the tested evidence row enabled and the
  calibrated observer in `sdks/python/tests/_report_timing.py`.
- Require public native text before forwarding completion of that same answer message,
  matching authoritative text, timely success and a separate cancel after a delta.
- Commentary alone, snapshots alone or missing causal observations leave the cell off.
- Equal clock samples do not prevent qualification when journal order proves delivery.
- Receipts record observed ordering only.
- A fixture barrier proves the observer independently and does not qualify a live
  provider.
- [Public contract](#answer-deltas)
