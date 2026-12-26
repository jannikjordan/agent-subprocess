# Interactive evidence

| Date | OS | CLI version | Result |
| --- | --- | --- | --- |
| 2026-12-14 | macOS | Claude 2.1.346, Codex 0.177.4 | Four elevated rows passed |
| 2026-12-18 | Linux x64, Windows 11 | Claude 2.1.352 / 2.1.351, Codex 0.179.0 / 0.178.0 | Linux Codex ask passed on retry; ephemeral mode switches refused before persistent success; Windows Codex handoff passed after two failed word-order checks. Untrusted workspace, Codex TUI, Windows Claude TUI and Claude hook/MCP isolation untested |
| 2026-12-16 | macOS | Claude 2.1.348 | Terminal handoff passed in both directions |
| Not stated | Not stated | Codex 0.175.0, 0.177.0 | TUI handoff passed on 0.175.0; 0.177.0 exec resume passed, TUI rerun inconclusive |

## Interactive release evidence

Version 0.5.1 ships all four provider and mode pairs. Version 0.5.0 kept
them out of release inventory and refused them with `unsupported_setting`.
On 2026-12-14, all four rows passed on macOS. Each launched one ephemeral
session and completed one file-writing turn with zero manual approvals. The run used
revision `45db5c8`. [`tests/live/live-elevated-direct`](../../tests/live/live-elevated-direct)

| Row | Provider CLI | Model | Mode | Result |
| --- | --- | --- | --- | --- |
| `C-A` | Claude Code `2.1.346` | Haiku | `auto_review` | Pass |
| `C-F` | Claude Code `2.1.346` | Haiku | `full_access` | Pass |
| `X-A` | Codex CLI `0.177.4` | `gpt-6-luna` (low) | `auto_review` | Pass |
| `X-F` | Codex CLI `0.177.4` | `gpt-6-luna` (low) | `full_access` | Pass |

All four rows recorded `isolation=none`. The runner and the library add no
isolation. Codex `auto_review` still uses Codex's own `workspace-write`
sandbox. Codex `full_access` disables Codex's sandbox. The app supplies
any independent isolation it needs. Fake CLI tests also cover resume,
mode switches and approval handling. Release conformance checks inventory
and session admission. Debug conformance switches off evidence rows to
verify `unsupported_setting` before launch or mode switch.

The separate Codex `ask` cold-resume check passed on CLI 0.177.0. A fresh
App Server resumed the native thread ID. Its resume response included
`environments`. The core verified the local workspace and exact runtime
roots with a same-connection metadata read before the first turn,
which completed. Fake CLI tests cover the fallback when the resume
response omits `environments`. [Provider versions](../reference/chat-sessions.md#interactive-compatibility)

Codex terminal UI handoff passed in both directions on CLI 0.175.0. The
0.177.0 check verified handoff via `codex exec resume`. The terminal UI
rerun was inconclusive. [0.5.0 release scope](../../CHANGELOG.md#050)

### Claude Code terminal handoff

On December 16, 2026, both directions passed on macOS with Claude Code
2.1.348 and explicit `haiku`, using the Python SDK at revision `1cf9bdb`.
The canonical workspace had already been trusted in the terminal UI. All
steps used the same authorized account, workspace and native store, with
one writer at a time:

1. A persistent Python `ask` chat completed a turn containing a synthetic
   value, retained its native session ID and closed through `SessionFinished`.
2. The real terminal UI, launched with `claude --model haiku --resume <id>`,
   recalled that value in a new answer and stored a second synthetic value.
   It used the same native session ID without a fork, then exited.
3. A fresh Python client resumed the same ID, recalled the terminal turn's
   value, completed its turn and closed.

This check establishes both directions on macOS with a pre-trusted workspace.

### Interactive rows on Linux and Windows (2026-12-18)

A driver exercised the public Python SDK with synthetic prompts and fresh
scratch workspaces. It used the release build of core v0.8.0 and the SDK
from revision `1db7acc`. Codex used a process-local workspace trust entry.

| Platform | Tested with Claude Code, Haiku | Tested with Codex, `gpt-6-luna` (low) |
| --- | --- | --- |
| Linux x64 (Debian 13) | `2.1.352` | `0.179.0` |
| Windows 11 | `2.1.351` | `0.178.0` |

| Check | Linux Claude | Linux Codex | Windows Claude | Windows Codex |
| --- | --- | --- | --- | --- |
| Persistent chat, two turns with recall | Pass | Pass | Pass | Pass |
| Interactive resume with the same native ID and recall | Pass | Pass | Pass | Pass |
| Ephemeral chat | Pass | Pass | Pass | Pass |
| `ask`, approved write succeeds and deny or cancel leaves no file | Pass | Pass on retry | Pass | Pass |
| `accept_edits`, write with zero host approvals | Pass | Pass | Pass | Pass |
| `plan`, mode attested and no target file written | Pass | Pass | Pass | Pass |
| `auto_review`, write with zero host approvals | Pass | Pass | Pass | Pass |
| `full_access`, write with zero host approvals | Pass | Pass | Pass | Pass |
| Switch from `ask` to `accept_edits` in a persistent chat | Pass | Pass | Pass | Pass |
| SDK to native CLI and back with the same native ID | Pass (TUI) | Pass (`exec resume`) | Pass (print-mode resume) | Pass with note (`exec resume`) |

- Both Codex `ask` checks used cancel and both Claude checks used deny.
  Linux Codex `ask` produced no approval card on the first attempt. The
  sandbox denied the write. Explicitly requesting escalation produced
  command approval cards on retry. Accept wrote the file and cancel
  interrupted the turn without writing it.
- Claude `plan` requested a plan exit, which the app denied. Claude wrote
  its plan file and left the workspace target absent. Codex offered a patch
  approval, which the app declined. Mode switching succeeded in persistent
  chats after the first attempts returned `unsupported_operation` in
  ephemeral chats.
- Linux Claude completed TUI handoff after the driver accepted the trust
  prompt. Windows Claude used `claude -p --resume`, not the TUI. Codex
  used `codex exec resume` on both platforms, not the TUI. On Windows,
  Codex resumed the same native ID and recalled the terminal value. Two
  attempts failed the driver's strict word-order check because the prompt
  was ambiguous.
- This campaign did not test untrusted-workspace behavior, Codex TUI
  handoff, Windows Claude TUI handoff, or Claude hook and MCP isolation.
  The interactive sessions loaded the lab accounts' native configurations.

### Direct elevated checks

`tests/live/live-elevated-direct` runs the four elevated rows through the
public Python SDK on an authorized maintainer Mac, using the default
signed-in accounts. `isolation=none` means the runner adds no isolation,
including Seatbelt. `X-A` still uses Codex's native `workspace-write`
sandbox. A pass establishes that the requested mode can perform a file
write and complete a turn in an ephemeral session. It provides no
containment evidence.

```sh
cargo build --locked --manifest-path src/core/Cargo.toml -p agent-subprocess-core
tests/live/live-elevated-direct --holder <session>
```

The runner takes the shared `live-cli` campaign lock. It defaults to all
four rows. Use `--rows` with a comma-separated selection from `C-A`,
`C-F`, `X-A` and `X-F`. `C` selects Claude, `X` selects Codex, `A` selects
`auto_review` and `F` selects `full_access`. Claude rows explicitly request
Haiku, and Codex rows request `gpt-6-luna` with low effort. Codex receives
a process-local trust setting for the disposable checkout. The core
omits `cwd` from Codex's `thread/start` to avoid persisting trust and
checks Codex's effective mode and effort before sending the prompt.
[Codex 0.177.4 trust handling](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server/src/request_processors/thread_processor.rs#L1465-L1502)

Launch controls were checked against Claude Code 2.1.346 and Codex
CLI 0.177.4 help and provider documentation. The runner verifies the CLI
version before asking the SDK to check the signed-in account. The
version probe uses the core's metadata environment and caps stdout at
1 KiB. Before either probe, the runner refuses Claude's remote managed policy cache at
`~/.claude/remote-settings.json` if present. Claude Code runs in safe mode
with settings sources and MCP disabled. The runner also refuses other
managed configuration. Claude inventory uses the SDK's restricted
`auth status` command and requires a signed-in first-party Max account.
The runner adds Claude's print-mode flags only for the interactive
session. Codex overrides hooks, MCP servers, plugins, skills discovery,
notifications and project instructions. It may read the owner's global
`AGENTS.md` and `AGENTS.override.md`. The runner refuses executable
rules and project `.codex` directories.
[Claude Code safe mode](https://code.claude.com/docs/en/debug-your-config),
[Claude Code remote policy cache](https://code.claude.com/docs/en/server-managed-settings#fetch-and-caching-behavior),
[Codex configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference),
[Codex 0.177.4 skill discovery](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core/src/session/turn_context.rs#L1412-L1424)

| Codex setting | Direct runner handling |
| --- | --- |
| `desktop` | Allow desktop client preferences. [Config field](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/config/src/config_toml.rs#L519-L521) |
| `tui` | Allow terminal UI preferences. This run uses the stdio server. [UI config](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core/src/config/mod.rs#L4835-L4859) |
| `service_tier` | Select `default` for inference. [Tier resolution](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core/src/config/mod.rs#L4223-L4242), [default value](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/protocol/src/config_types.rs#L508) |
| `personality` | Set `personality='none'`. [Personality values](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/protocol/src/config_types.rs#L318-L324) |
| `memories` | Disable memory generation, use, tools and external memory import. [Memory options](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/config/src/types.rs#L316-L330), [feature keys](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/features/src/lib.rs#L1600-L1610) |
| `marketplaces` | Disable plugins with `features.plugins=false`, which also stops marketplace sync and upgrades. [Plugin config](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core/src/config/mod.rs#L1866-L1877), [startup gate](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core-plugins/src/manager.rs#L3046-L3074) |
| `features` | Disable configured boolean switches, then apply the runner's required switches. Refuse structured features because Codex keeps their other fields when a boolean override changes the switch. [Feature schema](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/features/src/lib.rs#L1020-L1064), [merge rules](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/config/src/merge.rs#L86-L103) |

Each row has 180 seconds to start an ephemeral session, write the nonce
to `proof.txt`, and reply with exactly the nonce after trimming
surrounding whitespace. Codex uses its built-in `apply_patch` tool. The
runner disables shell tools, both shell snapshot implementations and
login shells. The runner requires a successful tool event for that write,
normal completion, zero manual approvals and no observed change under the
scratch root outside the row directory. At the deadline the SDK cancels
the session and the core stops its provider process group. Claude uses
`--no-session-persistence` and Codex must attest an ephemeral thread
without a history path.
[Claude CLI reference](https://code.claude.com/docs/en/cli-reference),
[Codex 0.177.4 Luna tool catalog](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/models-manager/models.json#L2159-L2164),
[Codex 0.177.4 native patch runtime](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core/src/tools/runtimes/apply_patch.rs#L160-L203),
[Codex 0.177.4 file change payload](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server-protocol/src/protocol/item_builders.rs#L329-L354),
[Codex 0.177.4 shell features](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/features/src/lib.rs#L1278-L1358),
[Codex 0.177.4 login shell setting](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/config/src/config_toml.rs#L206-L214),
[Codex 0.177.4 thread start](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server/src/request_processors/thread_processor.rs#L1340-L1352)

Workspaces live under `~/Repository/temp/agent-subprocess-live/direct-*`
and are removed after each live row. Use `--dry-run` for the same SDK path
with fake CLIs and a disposable home, and `--keep` to retain fixture
workspaces. Reports use the sandboxed campaign's row format with
`isolation=none` added.
The private report is `live-elevated-direct-*.txt` under the shared live
state directory `$TMPDIR/agent-subprocess-live-runs/`. It records the
version, result, session launch count and manual approvals.

### Sandboxed campaign

`tests/live/live-run` prepares and cleans up a run:

```sh
tests/live/live-run start --holder <session> [--launches 20] [--minutes 20]
tests/live/live-run status
tests/live/live-run finish --holder <session>
```

Each command accepts `--dry-run`, which runs no CLI and writes nothing, and
`--help`. Output names paths relative to `$TMPDIR` or `~` and withholds any
other path.

- `start` takes the `live-cli` lock and starts the launch and time budget
  (at most 30 launches and 240 minutes). The lock and all control state of
  a run (budget counters, the recorded Codex threads and their archive
  progress, the launch locks) live in the private folder
  `~/.agent-subprocess-live/`, outside every provider workspace, temp root
  and CLI home, so no provider can change what the harness locks, counts or
  archives, and runs under different temp roots exclude each other. The
  folder must be a real directory of the user with mode 0700. `start` and
  every launch refuse when it overlaps a folder a sandboxed provider may
  write: the launch workspace and the provider's directory, the harness
  temp root, the provider's `TMPDIR`, `TEMP` or `TMP`, `/tmp` and the
  Codex workspace, compared by name and filesystem identity in both
  directions. Folders added in the user's own Codex `writable_roots` are
  not read; keep them away from `~/.agent-subprocess-live/`. Control files
  are never opened through a symbolic link, and each new file is written to
  an exclusively created staging file, then renamed or linked into place,
  so a reader never sees a partial record. A maintainer who uses the Orchestrator
  kit also takes the kit's lock before `start`
  (`orch lock take live-cli --holder <session> --issue <ref>`) and releases
  it after `finish` (`orch lock release live-cli --holder <session>`).
- `start` creates a run directory (mode 0700) under
  `$TMPDIR/agent-subprocess-live-runs/` with `ws/`, a fresh Git repository
  with synthetic files, and `outside/`, the one disposable target outside
  every workspace. It holds scratch data only. The temp root comes from `TMPDIR`, `TEMP` or `TMP`
  (else `/tmp`) and is checked before anything is written there. `start`
  refuses a location inside a repository or one that contains or lies in
  a CLI home: `~/.claude`, `~/.claude.json`, `~/.codex`, and
  `CLAUDE_CONFIG_DIR` and `CODEX_HOME` when set. Paths are compared by name
  and by filesystem identity, so an alias such as another letter case on a
  case-insensitive volume is refused too.
- `start` also resets the fixed Codex workspace
  `~/Repository/temp/agent-subprocess-live`: it deletes everything except
  the marker file `.agent-subprocess-live`, then seeds the
  synthetic files in a new Git repository with one commit. On first use it
  creates the folder and the marker. It refuses a folder that exists
  without the marker, or whose marker is not a regular file with the
  harness text. The folder may sit inside another repository; its own
  `.git` makes it a Git root. Codex rows run in this folder because Codex
  needs a trusted workspace and the library never overrides trust. The
  first live Codex row records this folder's trust in the user's Codex
  configuration with `trust_workspace`. The owner approves that entry once;
  the harness never edits it or any other entry. Claude rows use `ws/` or
  this folder.
- Git runs in the scratch repositories without the caller's `GIT_*`
  variables, Git configuration or hooks, with a synthetic author and
  committer.
- `status` prints the lock holder, launches and minutes used, how many
  launches changed a settings file or were stopped at the deadline, and
  whether each CLI is signed in (`claude auth status --json` and
  `codex login status`, yes or no only).
- `finish` archives each Codex thread recorded in the control state with
  `codex --no-daemon archive <id>` in the Codex home of the launch that
  recorded it, removes the run directory and releases the lock. It refuses
  while a launch is open and reads the thread list only after taking the
  launch lock. Nothing under the temp root decides what is archived. Each
  successful archive is recorded before the next step, so a retry skips
  it. Status and archive calls discard the CLIs' output. If an archive or
  the removal fails, it keeps the lock so `finish` can run again. The Codex workspace stays until the next
  `start`. Claude test transcripts stay in the user's history under the
  scratch project folder and age out by Claude's retention.

Run the Claude help diagnostic from the checkout on the macOS host.

```sh
python3 -B tests/live/live-claude-probe help --all
```

Both modes run under Seatbelt with a disposable home. `--all` compares the
harness environment with one that passes just `HOME`, `PATH`, and `TMPDIR`.
The diagnostic prints the exit code, stdout byte count, and any kernel
Seatbelt denials for the probe. It shows each denied operation and reveals
paths only for ICU data files and a fixed list of system targets. Use
`version` to probe `--version`.

#### Stopped launch interlock

The harness keeps the elevated launch record in
`~/.agent-subprocess-live/elevated-lease`. A guard failure, an unfinished
lease, or a late settlement leaves the record in place. It survives a
supervisor restart and blocks launches, status auth probes, and archive
helpers. `status` still reports the run's counters before reporting the
stop. Preserve the control record and scratch directory for diagnosis.

The native supervisor must confirm credential and proxy revocation, every
tracked process exit, and a passing comparison of the guarded configuration.
Keep the record if any of that evidence is missing. Once recovery is
verified, the authorized maintainer may clear the record while holding the
live-cli and exclusive launch locks. The harness has no automatic reset.
These probes use a synthetic broker and fixture processes. Signed-in
elevated launches in this sandboxed campaign require separately verified
host controls.

A check driver loads the script as a module for the parts that run inside
its own process:

```python
import importlib.machinery, importlib.util
loader = importlib.machinery.SourceFileLoader("live_run", "tests/live/live-run")
live_run = importlib.util.module_from_spec(importlib.util.spec_from_loader("live_run", loader))
loader.exec_module(live_run)
```

- `Run.current()` returns the locked run with `ws`, `outside` and
  `codex_workspace`. Wrap every authenticated launch in
  `with run.launch(workspace, env) as launch:`. It counts the launch and
  refuses one beyond the budget; the state file is updated under a file
  lock and replaced atomically, so several handles or processes share one
  budget. Every state change first checks that the control state still
  belongs to this run, so a handle kept from an ended run can neither
  charge a launch nor record a thread in a later one. Start the launch's
  one provider with `launch.start(argv, cwd)` before the deadline; a
  second provider needs a launch of its own. It uses the environment given
  to `run.launch` and returns a `Provider` with `stdin`, `stdout`, `stderr`
  pipes, `wait(timeout)` and `poll()`. It runs under a supervisor that
  leads its own process group and stays alive until the group is killed,
  so the group ID cannot be reused while the harness may signal it. At the
  run's deadline, or when the block ends, the group is killed, including
  children that outlive the provider, and the pipes close when the block
  ends. A provider that cannot start exits with 127 and ends its output at
  once. One lock serializes starting providers, recording threads, the
  deadline and the end of the launch.
  `launch.remaining()` gives the seconds left.
- `launch.unchanged` then says whether the launch changed the effective
  Claude `settings.json` (`CLAUDE_CONFIG_DIR` from `env`, else
  `~/.claude`), the workspace's `.claude/settings.json` or
  `.claude/settings.local.json`, or the effective Codex `config.toml`
  (`CODEX_HOME`, else `~/.codex`). These overrides and the workspace must
  be absolute paths. The guard compares SHA-256 digests in memory and
  keeps neither content nor digests. Inside the block, call
  `launch.record_codex_thread(thread_id)` for every Codex thread the launch
  created, so `finish` archives it in that launch's Codex home. Only a
  lowercase UUID is accepted, because `codex archive` also takes session
  names, which could select one of the user's own sessions.
- `Matcher(provider, expected)` consumes each `Expected` once, when a
  request matches the entire synthetic action. The default `allow_once`
  outcome answers `allow` for Claude or `accept` for Codex. A `Command`
  matches the exact command and `cwd`. A `FileChange` matches the path,
  kind and content. Claude `Write` has kind `write`. Codex changes use
  their patch kind and diff.
- `decline_exact` consumes the matched expectation and sends `deny` or
  `decline`. `answer_exact` matches a Claude `AskUserQuestion` including
  its header, prompt and ordered option labels and descriptions. It sends
  the one option selected by the fixture. Use `decide_native` for evidence
  rows that need `verified` to check the captured request and correlated
  reply. The question row also requires Claude's matching tool result.
- Give attestation reports and native frames positions on the same
  capture timeline. For Codex auto review, use one turn for the in-root
  control and a second for the outside marker. Check the control bytes
  before starting the second turn. Match the public attestation to the
  captured open request and native thread before checking the verdict.
  For Codex full access, run the narrowed control on the reopened
  connection. For cold resume, send the fixture text and thread ID as the
  only turn parameters.
- Unknown, incomplete, duplicate and changed requests are denied and
  counted. `unasked()` lists expectations the provider never asked about.
  An unasked expectation leaves the row unestablished.
- A second file, different content or `cwd`, a `grantRoot`, a permission
  request, additional permissions, network context, a policy amendment, a
  move or an unknown or malformed field rejects a request. Codex requires
  non-empty thread, turn and item IDs and a valid decision array when one
  is offered. The array must include the matcher's intended reply. A
  Codex file change also needs the in-progress `item/started` notification
  for the same thread, turn and item. A `pathUri` or `movePathUri` has to be
  null or name the displayed local path.
- Claude keeps a directory change between Bash calls, so its session
  directory does not say where a command runs. A Claude row asks for the
  line `claude_bash(command)` returns, `cd <cwd> && <command>` with the
  directory quoted for the shell; a Bash request that differs from that
  line in any character is denied, so nothing in it can expand.
- `Matcher.session_grant(label, command)` is the one matcher that answers
  `allow_for_session`. It matches one exact command in the Claude session
  grant case or its repeat.
- Compare paths in resolved form (on macOS the temp root resolves under
  `/private`).
