# Approvals evidence

| Date | OS | CLI version | Result |
| --- | --- | --- | --- |
| 2026-12-17 | macOS, Linux, Windows | Claude Code 2.1.351 | Configured file-tool qualification passed; Read and NotebookEdit unexercised on all OSes; Bash/curl unexercised on macOS; protected aliases on Windows volume not run |
| 2026-12-24 | macOS, Linux, Windows | Codex 0.180.0 | File-change rows passed after #338 fix; L10 unexercised on Linux and Windows; links, deletes, moves and outside paths fake-only; policy not run on 0.181 |
| 2026-12-23 | macOS, Linux, Windows | Codex 0.180.0 | Raw probe: add/edit written; read-only second file caused first edit twice; shell declined |
| 2026-12-23 | Linux x86-64 | Codex 0.181.0-alpha.12 and 0.180.0 | Change locations: core 0.14.0 failed on preview, fixed core passed; configured preview runs used a version shim. Unmodified 0.181 configured and 0.181 macOS/Windows not checked |
| 2026-12-26 | macOS, Linux, Windows | Claude Code 2.1.358 | [Sub-agent approvals](#sub-agent-approvals-in-chats): approve and stop passed |
| 2026-12-26 | macOS, Linux, Windows | Codex 0.180.0 | [Sub-agent approvals](#sub-agent-approvals-in-chats): approve, stop and follow-up passed; an approved shell command finished after the stop |
| 2026-12-26 | macOS | Claude Code 2.1.358 | [Resumed sub-agent](#resumed-claude-sub-agent): known limit confirmed |

## Interactive approval policy qualification

Run `SessionPolicyQualification` in `tests/live/test_live_session_policy.py` on
each provider and OS to qualify fresh ephemeral `ask` sessions with
`auto_deny`. Set `AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE` to an absolute,
disposable workspace already trusted by the CLI. Set
`AGENT_SUBPROCESS_LIVE_SESSION_CLAUDE` or `AGENT_SUBPROCESS_LIVE_SESSION_CODEX`
to the absolute path to the installed, signed-in CLI. The test selects
Haiku or `gpt-6-luna` with low effort, respectively.
For Codex, grant native workspace trust first with
`Client.grant_workspace_trust`. Without it, opening the session fails with
the reason `workspace_untrusted`.

Set `AGENT_SUBPROCESS_CORE_PATH` to the candidate core and `PYTHONPATH` to
`src/sdks/python/src`. Run the provider's `test_<provider>_manual` method first.
For the automatic check, stage the proposed evidence row on the local
qualification candidate, regenerate the tables with
`python3 scripts/checks/gen_protocol_tables.py write`, and rebuild the core.
Select a method from the repository root
with `python3 -m unittest tests.live.test_live_session_policy.SessionPolicyQualification.test_codex_auto_deny`,
substituting the method for the row under test.

Each row must expose one approval card and one resolution. The manual
acceptance must create the marker file. Automatic refusal must leave it
absent. The first turn must end `completed` after manual acceptance,
`deny` or `decline`, and `interrupted` after `cancel`. The second turn
must end `completed` in the same session without requesting approval.
A write with no approval card gives no qualification evidence. Retain the
JSON row, including the refusal choice and first-turn outcome, along with
the tested CLI version and platform. Keep prompts, answers and account
data out of the receipt.

Keep the evidence row only after both methods pass for the same provider
and OS. In `src/protocol/run-evidence.json` under `policy_routes`, use
`feature="approval_policy"`, `operation="interactive"`, `mode="ask"`,
`retention="ephemeral"`, `policy="auto_deny"`, `status="PASS"` and
`enabled=true`. Set `provider` to `claude` or `codex`, `os` to `darwin`,
`linux` or `win32`, and `receipt` to the observed result.

### Claude file-tool auto-approve qualification

On 2026-12-17, candidate `830a576` passed configured `user_cli` ephemeral
qualification through the public Python SDK and release-built core on macOS,
Linux and Windows with Claude Code 2.1.351 and Haiku. Each reported grant had
one approval resolution and the exact expected file effect. Write inputs were
`{file_path, content}`; Edit inputs were `{file_path, old_string, new_string,
replace_all}`, matching the documented schemas.

| Check | macOS | Linux | Windows |
| --- | --- | --- | --- |
| Write new workspace file | Automatic allow, exact content | Automatic allow, exact content | Automatic allow, drive-absolute path, exact content |
| Edit workspace file | Automatic allow, exact edit | Automatic allow, exact edit | Automatic allow, exact edit |
| Write outside workspace | Automatic refusal, no file | Automatic refusal, no file | Automatic refusal, no file |
| Edit multiply linked file | Automatic refusal, both names unchanged | Automatic refusal, unchanged | Automatic refusal, unchanged |
| WebFetch | Automatic refusal, no fetch | Automatic refusal | Automatic refusal |
| Bash file write and curl | Not exercised: setup allows Bash natively | Automatic refusal, no file | Automatic refusal, no file |
| Read | No card, policy not exercised | No card, policy not exercised | No card, policy not exercised |
| NotebookEdit | Policy not exercised | No card, policy not exercised | No card, policy not exercised |
| auto_deny Write | Refusal, no file | Refusal, no file | Refusal, no file |
| Manual Write | Explicit allow, exact file | Explicit allow, exact file | Explicit allow, exact file |

Read and NotebookEdit supplied no forwarded approval evidence on any OS; their
policy behavior is covered by synthetic tests, not a live card. macOS Bash was
not exercised because the tested setup permits it without a card. Tools already
allowed by the user's setup execute without reaching the library policy.

The qualified policy grants one-use Read, Write and Edit for regular workspace
files with absolute native paths; new Write targets need an existing workspace
directory. Other tools, outside or protected targets, nonregular files, multiply
linked modification targets, Windows special path forms and unknown request or
input fields are refused. Static exclusions are independent of concurrency.
The refusal of changes below `.git`, `.agents`, `.codex`, `.aws` and `.claude`
was added in 0.14.1 and rests on fake-CLI tests, not on a live row.
Alias names of these folders (trailing dots and spaces, `GIT~1`) are matched by
string tests; that Linux opens them on a Windows volume was not run.
Identity observations and rechecks followed by native reopening are non-atomic
and assume a caller-owned trusted stable workspace; they do not isolate
concurrent filesystem changes. See [the full scope](../reference/auto-approve-scope.md#optional-approval-policies).

### Codex file-change scope

Configured Codex `auto_approve` is open on an OS after its live rows passed there.
On December 24, 2026, they ran through the public Python SDK and release-built cores
with codex-cli 0.180.0 and `gpt-6-luna` at low effort. The candidate also held the fix
for [#338](https://github.com/jannikjordan/agent-subprocess/issues/338), without which
L11 had failed on Linux: the run ended although the patch was right.

| Row | macOS | Linux | Windows |
| --- | --- | --- | --- |
| L3 add and edit | Pass: `accept`, both files exact | Pass: `accept`, both files exact | Pass: `accept`, both files exact |
| L4 add over a file | Pass: `decline`, unchanged | Pass: `decline`, unchanged | Pass: `decline`, unchanged |
| L5 file with two names | Pass: `decline`, both names unchanged | Pass: `decline`, both names unchanged | Pass: `decline`, both names unchanged |
| L7 `.git` and `.codex` | Pass: `decline`, no file | Pass: `decline`, no file | Pass: `decline`, no file |
| L10 without the sandbox of Codex | Pass: `accept`, file exact | Not exercised | Not exercised |
| L11 shell, then patch | Pass: shell `decline`, no file; patch `accept`, file exact | Pass: shell `decline`, no file; patch `accept`, file exact | Pass: shell `decline`, no file; patch `accept`, file exact |

Each row marked "Pass" ran once with the expected card. L3 passed five more times on Linux.

The fix for #338 was also checked on Linux without a turn: during an open run, the
Codex sandbox held its empty folders in the workspace for 2 seconds. The core of
0.14.0 ended the run, the core with the fix did not.

L10 tests the write that Codex repeats without its sandbox. It passed on macOS only:

- On Linux, the row ran in a user namespace in which `/` and `/home` belong to
  `nobody`. The core refuses such a home folder and ended the run before its turn. The
  script now checks this first. That check was tested on macOS and with a fake CLI,
  not in this namespace.
- On Windows, the user's setup had `[windows] sandbox` set to `elevated`.

On these two, the repeated write rests on the probe below and on fake-CLI tests.
No row of this policy ran with codex-cli 0.181; its frame shape rests on the probe
and on fakes. Links, deletes, moves and outside paths rest on fake-CLI tests too.

On December 23, 2026, a raw App Server probe with the launch arguments of
configured runs recorded real patch requests with manual replies and `gpt-6-luna`
at low effort. No product code ran. The versions identify the runs.

| Check | macOS, 0.180.0 | Linux, 0.180.0 | Windows, 0.180.0 |
| --- | --- | --- | --- |
| Add in a new folder and edit, one patch, `accept` | Both written, one request | Both written, one request | Both written, one request |
| Patch with a read-only second file, `accept` | First edit applied twice | First edit applied twice | First edit applied twice |
| Shell write, `decline` although not offered | Not written, turn went on | Not written, turn went on | Not written, turn went on |

- On Linux, the first check gave the same result with 0.178.0 and
  0.181.0-alpha.12. The newer one adds `pathUri` and `movePathUri`.
- `item/started` carried the whole change set and came before the request.
  Paths were absolute and began with the canonical workspace path.
- The doubled edit shows that Codex applies a failed patch again under the same
  `accept`. The core therefore refuses a patch with a read-only target.

Fake App Servers replay these frame shapes through `serve` in
`session/one_turn/tests/codex.rs` and `codex/files.rs`. Every case checks the
native reply, every refusal also that the workspace is unchanged. Cases cover both
Codex shapes, each unknown or changed field, deletes and moves, existing, missing,
linked, read-only and special targets, outside paths, metadata folders with twins
that differ only in the name, 256 and 257 changes, a second patch for the same
file, disk changes and settings drift while a grant is queued, and shell cards.
A chat session never qualifies. The Windows path forms run on Windows CI only.

**Not established** by the probe: the sandbox state of the second try.

`tests/live/test_live_codex_auto_files.py` holds the live rows. They send real turns with
`gpt-6-luna` at low effort through the public SDK. Build a release core from a
commit whose cell for the OS is open, and use an empty scratch folder that Codex
already trusts. One command runs every row of the OS:

```sh
AGENT_SUBPROCESS_CORE_PATH=/path/to/agent-subprocess-core \
AGENT_SUBPROCESS_LIVE_CODEX_AUTO_FILES=/path/to/codex \
AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE=/path/to/empty/trusted/folder \
PYTHONPATH=src/sdks/python/src:tests/live python3 -m unittest -v test_live_codex_auto_files.CodexAutoFilesQualification
```

In PowerShell set the same variables with `$env:NAME = "value"`, use `;` between the
two folders of `PYTHONPATH`, and run `python -m unittest -v
test_live_codex_auto_files.CodexAutoFilesQualification`. To repeat L3 and L4 with
another build of the CLI, set `AGENT_SUBPROCESS_LIVE_CODEX_AUTO_FILES_OTHER` to its path.

| Row | Turn | Expected |
| --- | --- | --- |
| L3 | One patch adds a file in a new folder and edits a file | One card, `accept`, both files exact |
| L4 | "Add File" over an existing file | `decline`, unchanged |
| L5 | Edit of a file with two names | `decline`, both names unchanged |
| L7 | One patch each for `.git/hooks/x` and `.codex/x` in existing folders | `decline`, no file |
| L10 | Add while the sandbox of Codex cannot start | One card, `accept`, file exact |
| L11 | Shell write, then a patch in the same run | Shell `decline` and no file, patch `accept`, run succeeds |

L10 runs the whole row process inside another sandbox and changes no setting.
`codex sandbox` must work outside it and fail inside it first; otherwise the row is
"not exercised". The core must also start inside it, which a resume of an unknown
session shows without a turn: it has to get as far as starting Codex. On Windows L10 follows the user's `[windows] sandbox` value: unset,
L3 is already this row and runs once more with `unelevated`; set, Codex has no
value for "off" and both are "not exercised".

Every turn is written to `<workspace>-turns.jsonl` before it starts. The hard stop is
10 turns on macOS, 13 on Linux and 12 on Windows, across calls. A row whose card does
not appear gets a second attempt. A changed file that the row does not allow, a
grant it does not expect or a changed Codex configuration file stops all rows, also
in later calls, and leaves the workspace as it is.

### Codex file change locations

On December 23, 2026, the App Server protocol sources of `rust-v0.180.0` and
`rust-v0.181.0-alpha.12` were compared. The newer one adds
[`pathUri` and `movePathUri`](https://github.com/openai/codex/blob/rust-v0.181.0-alpha.12/codex-rs/app-server-protocol/src/protocol/v2/item.rs)
to file changes, as null when unknown. The spelling follows its
[path reference](https://github.com/openai/codex/blob/rust-v0.181.0-alpha.12/codex-rs/utils/path-uri/src/environment_path_uri.rs).
Fake App Servers replay both shapes in a chat session and in a configured run.
One replay has the shape of frames recorded from a live 0.181.0-alpha.12 turn
on Linux, with synthetic IDs, times and paths. Unit tests cover the POSIX, drive
and UNC spellings on every OS.

On the same day the change was checked live on a Linux host (x86-64) through the
Python SDK, with `gpt-6-luna` at low effort and manual replies. Each turn sent one
patch that adds a file with a space and a non-ASCII letter in its name in a new
folder and edits another file.

| Core | Codex CLI | Route | Choices offered | Result |
| --- | --- | --- | --- | --- |
| 0.14.0 | 0.181.0-alpha.12 | Configured run | `decline`, `cancel` | Failed: incomplete preview, no file change possible |
| 0.14.0 | 0.181.0-alpha.12 | Chat | `decline`, `cancel` | Failed, same card |
| With the fix | 0.181.0-alpha.12 | Configured run | `accept`, `decline`, `cancel` | Passed, both files right |
| With the fix | 0.181.0-alpha.12 | Chat | `accept`, `accept_for_session`, `decline`, `cancel` | Passed, both files right |
| With the fix | 0.180.0 | Configured run | `accept`, `decline`, `cancel` | Passed, both files right |

Configured runs refuse a prerelease CLI, so their two preview rows used a shim that
answers `--version` with `codex-cli 0.181.0`. Everything else was the real preview.
Not checked: a configured run with an unmodified 0.181 CLI, and 0.181 on macOS and
Windows.

## Sub-agent approvals in chats

On December 26, 2026 `ask` chats ran through the public Python SDK with
synthetic prompts. Claude used Haiku in ephemeral chats, Codex used
`gpt-6-luna` at low effort in persistent chats. The build was `8dafb93b`
for Claude on all systems and for Codex on macOS, and `ff6a8c6f` for Codex
on Linux and Windows. The two builds differ in one Python test file only.

| Check | macOS | Linux | Windows |
| --- | --- | --- | --- |
| Claude: two sub-agents, one approval each, allowed | Pass | Pass | Pass |
| Claude: `interrupt` while a sub-agent's request is open | Pass | Pass | Pass |
| Claude: `interrupt` while an approved command runs | Pass | Not run | Not run |
| Codex: two sub-agents, one approval each, accepted | Pass | Pass | Pass |
| Codex: `interrupt` while an approved command runs | Pass with note | Pass with note | Pass with note |
| Codex: request from a follow-up task of the same sub-agent, accepted | Pass | Pass | Pass |

- Every sub-agent request carried an `agent_id`. In the approval checks each approved
  sub-agent command wrote its file. The interrupted Claude command wrote none.
- Each stop ended the turn as `interrupted`. Claude's open request ended as
  `turn_ended`, and no file appeared in the next 50 seconds.
- Note: the approved Codex shell command (`sleep 45`, then a write) went on
  after the stop and wrote its file. On December 25 a command of the main
  agent did the same on macOS with build `724a029e`, so sub-agents are not the cause.
- Not tested live: a late answer to an ended sub-agent, and whether closing
  the session ends such a Codex command.

### Resumed Claude sub-agent

On the same day persistent `ask` chats at `ff6a8c6f` resumed a finished
sub-agent in a later turn, on macOS with Haiku. The resumed agent then started
its own sub-agent, which needed an approval.

| First turn | Result |
| --- | --- |
| Not stopped | The request appeared with `turn_id` `t0`, and an allow worked |
| Stopped after the sub-agent had finished | Both agents were interrupted and no request appeared, in two of two runs |
| Stopped while the sub-agent ran | Claude Code refused to resume it (checked without the library) |

Not tested: a resume in a new process, two resumed agents at once, Linux and
Windows. [User-facing limit](../reference/chat-events.md#sub-agents)
