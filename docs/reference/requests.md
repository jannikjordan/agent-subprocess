# Requests

Request fields and retention rules for one-shot runs.

## Python session contract

Import the public types from `agent_subprocess`. See the
[compatibility record](support-table.md#feature-support) for supported runtime features.

## Request

| Field | Meaning |
| --- | --- |
| `provider` | `codex` or `claude`; other values return `unsupported_setting` |
| `model`, `effort` | Provider-specific selectors; omission delegates the choice to the provider |
| `cwd` | Existing host directory, `str` or `os.PathLike` with valid UTF-8 text |
| `permissions` | `prompt_only` (default), or `workspace_read` on macOS |
| `prompt` | One starting prompt, up to 1 MiB encoded as UTF-8 |
| `session` | `ephemeral` (default) or `persistent`; other values return `invalid_request` |
| `resume_session_id` | Lowercase canonical UUID of an earlier persistent run, hidden from `repr` |
| `output_schema` | Optional mapping for a [validated final object](structured-output.md) |
| `answer_deltas` | Boolean, default `False`. Set `True` to require [verified native live text](results-and-events.md#answer-deltas). A restricted Codex run then uses the [isolated thread](results-and-events.md#restricted-codex-runs) |
| `reports` | Optional `ReportSpec` of `ReportType` [milestones](reports.md) |
| `auth` | `"subscription"` (default) or `ApiKeyAuth(key)` for a Claude `prompt_only` run. See [API key](api-key.md) |
| `deadline_seconds` | Positive time limit including startup and core handshake |

### Model selection

- The wrapper forwards explicit model and effort values and surfaces provider errors.
- A bare lowercase Codex run or chat model selects a [family](../guides/model-catalog.md#model-catalog-and-family-selectors) unless `model_literal=True`.
- Compare the reported actual model when the provider resolves an alias.

### Workspace and prompt

- Invalid UTF-8 in `cwd` returns `invalid_request`. A relative path resolves against the host working directory, which the core inherits.
- The path is sent as given. An empty path means that directory. Relative paths in the task resolve from this workspace.
- `prompt_only` disables host tools. `workspace_read` allows read-only task access inside the approved macOS workspace. See [Codex](codex.md) and [Claude](claude.md) for runtime filesystem exceptions.
- Linux and Windows refuse `workspace_read` ("Workspace reads require macOS."). Unsupported profiles and non-text values fail before inference with `unsupported_setting`.
- `Prompt.text(...)` carries text. `Prompt.from_file(...)` loads a regular UTF-8 file using the application's access before starting a provider process.

### Retention and deadlines

- `ephemeral` keeps no provider session. `persistent` lets the CLI store it for a later run.
- `resume_session_id` requires `session="persistent"` and the earlier run's `native_session_id`. Invalid pairs or IDs return `invalid_request` before provider launch.
- The deadline aborts a request still being written to the core. The run times out.
- A result the core produced within the deadline counts even when read later. Image runs can report unconfirmed cleanup while the core continues settlement.

Pass an instruction like `Read task.md and follow its instructions.` as text
when the provider should open the file itself. The application approves the
workspace and the requested permission profile independently of prompt text.

## Sessions

- A persistent run returns the provider's session ID as `native_session_id` when the
  core reports it in `finished`.
- If the core dies before that, the SDK synthesizes the failed result without provider
  metadata, so the ID is absent even if the provider had started the session.
- Pass it as `resume_session_id` with `session="persistent"` to send a follow-up message
  in the same conversation.
- A failed or cancelled persistent run also returns the ID once the provider reported
  it; whether that session can be resumed is up to the provider.

The application is the authorization boundary for resumes:

- Resume only an ID your application stored, bound to the user or
  principal, the provider, the account or worker, the canonical workspace
  and the history scope it belongs to. The library checks that the ID is a
  UUID and never establishes who owns it.
- The CLI looks the ID up in its own store.
- Claude Code finds a session from any project directory, so a resume from another
  workspace continues the stored history there.
- An ID unknown to the selected provider ends `failed` with `session_not_found`.
- A resume that conflicts with another library writer returns `failed` with
  `session_busy`.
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

## Compact a restricted chat

`await client.compact("claude", session_id, cwd=workspace)` shortens the stored history of a persistent `prompt_only` chat of Claude or, with `"codex"`, of Codex. `model` and `deadline_seconds` (default 300) are optional. A later run with the same `resume_session_id` goes on with the shortened chat.

It returns a `CompactResult`:

| Field | Meaning |
| --- | --- |
| `provider` | `claude` or `codex` |
| `status` | `succeeded`, `failed` or `timed_out` from this method; a cancel raises instead |
| `error` | The `RunError` of anything but success |
| `message` | The CLI's sentence for a failure, at most 4096 bytes. It can quote your content: hidden from `repr`, keep it out of logs |

There is no answer and no usage. It costs at least one model request of your plan. An older core refuses with `unsupported_setting` and is sent nothing.

Both providers:

- The deadline ends the process and gives `timed_out`.
- Cancelling the task that awaits `compact()` ends the process, then raises `asyncio.CancelledError`.
- A second cancel stops that wait and raises at once. The core still ends the process; until it has, the chat answers `session_busy`.
- While another run holds the chat, it returns `session_busy`, and the other way round.
- Images, tools, structured output, reports, answer deltas, the usage guard, turn limits, `workspace_read`, app tools and API keys cannot be combined with it.

Claude:

- The CLI runs in a fresh process with every protection of a `prompt_only` run, except that this one launch takes the CLI's own commands. The core writes `/compact` itself. In every other run, `/compact` as a prompt stays blocked.
- Before the command goes out, the CLI has to show that every command it offers is its own and that exactly one answers to `compact`.
- It also has to show that only the library's flag settings are in force and no MCP server is connected. Without local calls only, a machine with managed settings is therefore refused.
- A foreign command or skill refuses with `unsupported_setting`, and so does a skill named `compact`.
- Success needs the CLI's record of a manual compaction of this chat, then the result of this command with no model turn.
- It also needs a clean end of the process and no stop. Replayed records and records after the result do not count. Context usage is never used.
- The run is checked as strictly as one with local calls only: an event of an unknown kind, progress of a tool or another session ends it.
- Should a CLI answer the command as a prompt, the result fails. It says that this cost a model request and that the text now stands in the chat.
- After a stop or a failure it is open whether the chat was shortened. It can be continued; see [local calls only](local-only.md#resume) for the mode.

Codex, on macOS and Linux with Codex CLI 0.180.0 or newer:

- A fresh App Server resumes the chat on the [isolated thread](results-and-events.md#restricted-codex-runs) with the same proof as a run with live text. What cannot be shown isolated refuses before the request.
- The core asks Codex to compact the thread. No text of your app is sent.
- Success needs the empty reply to the request, then one new turn that holds one started and completed compaction and completes, and a clean end of the process and no stop.
- A second turn, another kind of item, a request of the server or another order fails the call.
