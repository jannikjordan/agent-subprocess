# Provider compatibility

The adapters use the official binaries installed on the worker. This table
records live restricted-run checks through the Python API and the core on
macOS 27.2 on 2026-12-08. Both CLIs used their existing signed-in accounts and
synthetic inputs. See [interactive compatibility](#interactive-compatibility)
for chat.

| Provider | Tested CLI version | Model and effort requested | Verified profiles | Answer events |
| --- | --- | --- | --- | --- |
| Codex | `0.174.0` | `gpt-6-luna`, `low` | `prompt_only`, `workspace_read` | Completed snapshots |
| Claude Code | `2.1.339` | `haiku`, `low` | `prompt_only`, `workspace_read` | Text deltas and completed snapshots |

## Feature support

`S` = supported on a live-verified route. `R` = refused before provider
launch. Static SDK refusals raise `RunSettingError` for runs and
`SessionError` for sessions. See the footnotes for coverage and limits.

| Feature | macOS Claude | macOS Codex | Linux Claude | Linux Codex | Windows Claude | Windows Codex |
| --- | --- | --- | --- | --- | --- | --- |
| [Discovery, compatibility and sign-in checks](#compatibility-checks) [1] | S | S | N | N | N | N |
| [Model catalog inventory](#model-catalog) | S | S | S | S | S | S |
| [Codex family selectors in configured runs](#model-catalog) | R | S | R | S | R | S |
| [Codex family selectors in restricted runs](#model-catalog) | R | R | R | R | R | R |
| [One-shot runs with live events](#provider-compatibility) [2] | S | S | S | S | S | S |
| [Restricted `workspace_read` runs](#compatibility-checks) [2] | S | S | R | R | R | R |
| [Persistent interactive chat](#interactive-compatibility) | S | S | S | S | S | S |
| [Run resume by session ID](#codex) [3] | S | S | S | S | S | S |
| [Interactive resume by session ID](#interactive-compatibility) | S | S | S | S | S | S |
| [Ephemeral interactive chat](#interactive-compatibility) [4] | S | S | S | S | S | S |
| [Clean run answer deltas (`answer_deltas=True`)](#answer-deltas) [5] | S | R | S | R | S | R |
| [Configured ephemeral run and manual approvals](guides/configured-runs.md) [9] | S | S | S | S | S | S |
| [Configured native answer deltas](maintain/configured-run-checks.md#native-delta-qualification) [9] | S | S | S | S | S | S |
| [Configured `auto_deny`](reference/auto-approve-scope.md#optional-approval-policies) [9] | S | S | S | S | S | S |
| [Ephemeral interactive `ask` with `auto_deny`](evidence/approvals.md#interactive-approval-policy-qualification) | S | S | S | S | S | S |
| [Configured `auto_approve`](reference/auto-approve-scope.md#optional-approval-policies) [9] | S | S | S | S | S | S |
| [Authentication source](#authentication-source) [13] | S | S | S | S | S | S |
| [Typed run usage](#run-usage) | S | S | S | S | S | S |
| [Interactive turn usage](evidence/usage.md#interactive-turn-usage-qualification), persistent `ask` | S | S | S | S | S | P |
| [Interactive turn usage in Claude app tool sessions](evidence/usage.md#interactive-turn-usage-qualification) | S | R | S | R | S | R |
| [Claude app tools](#app-tool-runs), macOS arm64, Linux x86-64 and Windows x64 | S | R | S | R | S | R |
| [Claude app tool sessions](session-contract.md#app-tools-in-interactive-sessions), macOS arm64, Linux x86-64 and Windows x64 | S | R | S | R | S | R |
| [Typed run tool inventory](#run-tool-inventory), Linux on x86-64 | N | U | S | U | N | U |
| [Pre-terminal run usage](#run-usage) | N | S | N | S | N | S |
| [Subscription usage guard](#subscription-usage-guard) [11] | S | S | S | S | S | S |
| [Image input](#image-input) [12] | S | S | S | S | S | S |
| [Native run turn limit](#native-turn-limit) | S | R | R | R | R | R |
| [Structured output in fresh ephemeral runs](#structured-output) [6] | S | S | S | S | S | S |
| [Structured output in persistent and resumed runs](#structured-output) [6] | S | S | S | S | S | S |
| [Task reports](#task-reports) [6] | S | S | R | S | R | S |
| [SDK to native CLI and back](#interactive-compatibility) [7] | S | S | S | S | S | S |
| [Interactive `ask`, `accept_edits`, `plan`](#interactive-compatibility) | S | S | S | S | S | S |
| [Interactive `auto_review`](#interactive-compatibility) [8] | S | S | S | S | S | S |
| [Interactive `full_access`](#interactive-compatibility) [8] | S | S | S | S | S | S |

`N` means pending live verification. `P` means implemented behind a
qualification gate and refused until its live rows pass. `U` means the
provider inventory source is unavailable.

1. Discovery paths exist on all three platforms. These docs record live
   discovery and account checks on macOS; Linux and Windows inference
   receipts do not separately establish every discovery path or inventory check.
2. The one-shot row covers restricted `prompt_only` runs. Both providers
   refuse `workspace_read` on Linux and Windows with `unsupported_setting`
   ("Workspace reads require macOS."). Events may be complete answer snapshots.
   Linux live evidence is x64; Windows live evidence is Windows 11. See
   [schemas](#structured-output), [reports](#task-reports) and
   [deltas](#answer-deltas) for those workflow checks.
3. The [Claude adapter](#claude-code) and [Codex adapter](#codex) describe
   restricted resume. Claude's Linux and Windows resume evidence is in
   [answer deltas](#answer-deltas); Codex's is in the
   [schema qualification](evidence/output.md#persistent-and-resumed-structured-output),
   which includes a plain `prompt_only` resume. Interactive resume is a
   separate row.
4. Claude Code 2.1.346+ or Codex CLI 0.177.4+, stable versions only.
5. Claude: fresh ephemeral, fresh persistent and resume with `prompt_only`
   on all three OSes, plus `workspace_read` on macOS. Clean Codex runs
   provide snapshots and refuse this selector. Interactive Codex chat has
   its own delta events; the run selector does not govern chat.
6. Verified schemas and Codex reports cover fresh ephemeral `prompt_only`.
   Both providers also support schemas on fresh persistent and resumed
   `prompt_only` runs on macOS, Linux x64 and Windows 11. Claude reports are
   supported on all three `prompt_only` routes on macOS and await evidence on
   Linux and Windows.
   Schema, report and explicit delta selectors cannot be combined.
   Check mode eligibility with [feature_status](#static-run-feature-checks).
7. On macOS, Claude TUI handoff passed with a pre-trusted workspace.
   The Codex `0.177.0` TUI rerun was inconclusive. Handoff via
   `codex exec resume` passed. Claude used the TUI on Linux, accepting
   the trust prompt before continuing.
   Windows Claude used print-mode resume (`claude -p --resume`), not the
   TUI. Linux and Windows Codex used `codex exec resume`, not the TUI.
   The Linux and Windows checks provide no untrusted-workspace evidence.
   Close one writer before opening the other, using the same account,
   workspace and native store.
   [Linux and Windows evidence](evidence/interactive.md#interactive-rows-on-linux-and-windows-2026-12-18)
   and [macOS evidence](evidence/interactive.md#interactive-release-evidence)
8. The library adds no isolation. Claude maps these modes to `auto` and
   `bypassPermissions`. Codex `auto_review` uses its `workspace-write`
   sandbox; `full_access` disables its sandbox.
   [Mode evidence](evidence/interactive.md#interactive-release-evidence)
9. Configured runs use `permissions="user_cli"`, `session="ephemeral"` and
   explicit workspace consent. Codex requires existing native workspace trust.
   Claude auto-approve applies to eligible workspace `Read`, `Write` and
   `Edit` requests, Codex auto-approve to patches that only add or edit
   workspace files. Neither changes files below `.git`, `.agents`, `.codex`,
   `.aws` or `.claude`.

## Model catalog

Run inventory can ask the installed CLIs for their picker entries without a
prompt. Codex reports its picker ID and native launch selector separately.
Claude reports the CLI's resolved ID when supplied and the CLI's own selector
separately. The current catalog replies omit numeric context windows.

Observed on macOS, Codex CLI `0.179.0` returned nine visible entries through
App Server's stdio `model/list`. Claude Code `2.1.353` returned five entries
from the `initialize` response of a restricted ephemeral stream-JSON process
started with Haiku and no prompt. Inventory
through the SDK and a configured `luna` run at low effort also passed on
macOS, Linux and Windows. [Evidence](evidence/output.md#model-catalog-qualification)

Configured Codex runs can select a family with a bare lowercase word such as
`luna`. The core reads the same App Server connection's catalog before opening
the thread. It checks the newest numeric version against the CLI's order,
validates any explicit effort, and verifies the effective thread model before
sending the prompt. Catalog contents depend on the worker's CLI and account.

Restricted Codex runs use `codex exec --json`, whose answer events are completed
snapshots. Configured runs and [chat](#interactive-compatibility) can stream
deltas. Restricted family selection requires a catalog read with the same
config isolation as `exec` and an effective model to attest. Use a literal
model ID with restricted runs while those checks are pending. See
[configured runs](guides/configured-runs.md) and the [integration guide](guides/model-catalog.md#model-catalog-and-family-selectors).

## Compatibility checks

Before the account check and the prompt, each operation probes the binary:

- Restricted runs check CLI help. Provider inventory reads `--version`
  after its other checks, for at most 5 seconds.
  `ProviderInfo.version` is null when the probe times out or returns an
  unrecognized banner. Inventory accepts prerelease and build suffixes.
- Required version checks for configured runs and ephemeral chat use the
  remaining operation or startup deadline, including CLI startup. A slow
  launch is not limited by the five-second inventory metadata budget.
  Timeout, cancellation and launch errors retain their own error codes.
  Unusable output and versions below the required floor remain
  `unsupported_setting` refusals before any prompt.
- Optional inventory evaluates configured floors from that same metadata
  reply, including a missing reply, without starting another version probe.
  Successful version output is shared by full command arguments within one
  operation. A failed probe is not cached for later required checks. Only
  the `max_turns` check reuses it, so inventory does not probe twice.
- Ephemeral chat checks the CLI version before opening a session.
  [Minimum versions and banner requirements](session-contract.md#interactive-sessions)
- Every option the operation is about to pass must be declared in the `Options:`
  block of the matching `--help` output. An option that is only mentioned in a
  description does not count. Help is read from stdout, up to 256 KiB.
- A candidate that fails returns `unsupported_setting`, naming the missing
  options. Without an override, discovery tries the next candidate.
- Results are not cached across operations.

`ProviderInfo.compatible` means the account check and a `prompt_only` run can
be launched. A run also checks the options of its own profile, model and
effort. If only the usage read needs a missing option, usage is `unavailable`.

### What this does not detect

Permissions are set through CLI flags and configuration that the installed CLI
is trusted to honour. `codex exec` runs with `--strict-config`, which rejects
unknown top-level and `features.*` settings, not unknown nested settings such
as those under `permissions.*`. A future CLI that silently ignores a renamed
nested setting, or changes what a flag or setting means, is not detected yet.
Claude Code ignores unknown `--settings` keys. Administrator-managed
configuration, including its hooks, is trusted and is the administrator's
responsibility.

The library refuses `workspace_read` on Windows and Linux before inference
("Workspace reads require macOS."). The `prompt_only` runner supports both.
Use `Prompt.from_file(...)` on either OS to send the contents of a trusted
task file. Live inference checks cover the
[verified routes](#structured-output) on macOS, Linux x64 and Windows 11.
Separate fixture runs check OS-specific startup, pipes and process cleanup.

## Codex

- `exec` can read the prompt from stdin when the prompt argument is `-`.
  Select the model with `--model` and set reasoning effort with the
  `model_reasoning_effort` config override. Use the caller's selected
  directory as the child working directory. `--skip-git-repo-check` is
  available for authorized workspaces outside Git.
- Every `exec` launch passes `--ignore-rules`, so user and project
  execpolicy `.rules` files cannot allow a command outside the sandbox. A
  CLI without the option fails the help check.
- Restricted Codex runs and the account probe that reads the user's
  Codex home pin the credential-routing endpoints with `--config`:
  `chatgpt_base_url` to Codex's default `https://chatgpt.com/backend-api/`
  and an empty `openai_base_url`, which Codex reads as unset. User and
  profile configuration cannot redirect these endpoints; managed
  requirements still apply. App Server refreshes the model catalog with the account's
  credential at startup, so the account probe turns off API-key model
  discovery: a cached API key fetches nothing. A ChatGPT login keeps
  Codex's catalog routing and cache.
- Account checks, inventory, model listing and the app-tools preflight open
  the user's own Codex databases, as every normal `codex` start does. Codex
  can migrate them, write logs, index sessions or move a corrupt database to
  its backup folder. An empty directory would make App Server index every
  saved session first.
- Residual risk: the account probe reads the user's own Codex
  configuration, and a `model_providers.openai.model_catalog_url` set there
  receives that refresh with the ChatGPT login token, exactly as it does for
  plain `codex`. Codex accepts only its ChatGPT host allowlist there:
  `chatgpt.com`, `chat.openai.com`, `chatgpt-staging.com` and their
  subdomains, staging hosts included
  ([allowlist](https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/http-client/src/chatgpt_hosts.rs)).
  The wrapper keeps Codex's routing here instead of pinning it.
- The realtime endpoint keys are not pinned: an empty value would replace
  the endpoint, and no launch starts a realtime session.
- `prompt_only` disables shell access and other host integrations. Codex
  runs without the user config. The wrapper refuses workspaces with project
  `.codex` configuration so it can avoid loading their hooks or tool servers.
- Both restricted profiles pass `features.image_generation=false`.
  [Codex feature declaration](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/features/src/lib.rs#L2240-L2245)
- `workspace_read` enables Codex's bounded shell profile. Agent commands may
  read the approved workspace and Codex's `:minimal` runtime system paths.
  The temporary directories (`/tmp`, `/var/tmp` and `TMPDIR`) are denied,
  except for a workspace inside them.
  The native sandbox probe allowed the workspace read and denied writes, a
  read outside the workspace, a symlink escape and a loopback connection.
- Sessions: an ephemeral run passes `--ephemeral`; a persistent run omits
  it. A resume puts every option of the fresh run, then `-C <cwd>`, before
  `resume <id> -`, so the restrictions are sent again on each turn; the live
  spike resumed both profiles under them, and an outside read on the
  `workspace_read` resume stayed denied. This was verified only for
  sessions the library created: whether the re-sent restrictions override a
  wider sandbox that another client saved with the session is not proven.
  Never combine `--sandbox` with the `workspace_read` permission keys:
  together, an outside read succeeded on resume. An unknown thread exits
  with `no rollout found for thread id` and no stdout. Denied commands emit
  no `command_execution` event in `exec --json`, so the stream cannot show
  a sandbox denial.
- `exec --json` emits structured work events and completed messages for
  `prompt_only` and `workspace_read` runs. Interactive `user_cli` sessions
  start a private `codex app-server --listen stdio://` with telemetry disabled.
  The core sends explicit workspace roots and sets the approval policy and
  reviewer for the requested mode. It checks effective permissions and
  locality before sending a turn. Chat can stream answer deltas.

[Non-interactive mode](https://learn.chatgpt.com/docs/non-interactive-mode)
[Configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference)
[Permission profiles](https://learn.chatgpt.com/docs/permissions)
[App Server](https://learn.chatgpt.com/docs/app-server)

## Claude Code

- Print mode supports text input and `--model` and `--effort`. Available
  effort levels depend on model and CLI version. The final `result` event
  carries the outcome. Inspect it alongside the process exit status.
- In `prompt_only` and `workspace_read`, Claude starts in safe and
  restricted modes with MCP and approval prompts disabled. The adapter
  checks the capability report at session startup. With Claude Code 2.1.351
  (2026-12-18), `--restricted` also skipped `CLAUDE.md`. When a clean run
  needs instructions from a trusted file, include them in the request prompt.
  `prompt_only` exposes no built-in tools. `workspace_read`
  selects `Read`, `Glob` and `Grep` within the working directory. The live
  fixture read returned only the approved workspace marker and a fixture
  project hook did not run. The live CLI reported `claude-haiku-5-5` for the
  `haiku` alias.
- Stream-json output can contain `keep_alive` lines, which both decoders
  ignore.
- Interactive `user_cli` sessions use `--print` with `stream-json` for both
  input and output, `--include-partial-messages`, and the selected
  `--permission-mode`. The core routes approvals over stdio with
  `--permission-prompts host --permission-prompt-tool stdio`.
  The CLI loads normal settings and workspace configuration.
- In interactive sessions, Claude ends an interrupted turn with
  `aborted_streaming` during text generation or `aborted_tools` during tool
  execution. Both map to `interrupted`.
  [Claude Agent SDK result fields](https://code.claude.com/docs/en/agent-sdk/typescript#sdkresultmessage)
- Sessions: an ephemeral run passes `--no-session-persistence`; a persistent
  run omits it and adds `--system-prompt-snapshot off`, so each turn uses
  the system prompt of its own launch. A resume adds `--resume <id>` with
  the same restrictions. Claude finds a session from any project directory
  and emits no record naming the original directory before the prompt, so
  the library does not check the workspace of a resumed session. An unknown
  ID gives one `result` record with `No conversation found with session ID`.
- Leave login with the official binary. For hosted use, check the intended
  authentication and deployment model against Anthropic's terms.

[Programmatic Claude Code](https://code.claude.com/docs/en/headless)
[CLI reference](https://code.claude.com/docs/en/cli-reference)
[Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance)

## Interactive compatibility

Compatible Claude Code and Codex installations advertise `interactive`.
Version 0.5.0 supports `ask`, `accept_edits` and `plan`. Version 0.5.1 adds
`auto_review` and `full_access` for both providers. Live checks cover macOS,
Linux x64 and Windows 11. The table below records macOS checks.
[Linux and Windows results](evidence/interactive.md#interactive-rows-on-linux-and-windows-2026-12-18)

| Provider | Tested CLI version | Live coverage |
| --- | --- | --- |
| Claude Code | `2.1.340` | Multiple turns, mode reports, host tool and question replies, interrupt and persistent resume with Haiku. Terminal UI handoff in both directions passed separately on `2.1.348`: [evidence and trust precondition](evidence/interactive.md#claude-code-terminal-handoff). |
| Codex | `0.177.0` | App Server startup, command and file approvals, and cold `ask` resume with a same-connection locality check before the first turn. [Live and fake resume evidence](evidence/interactive.md#interactive-release-evidence) |
| Claude Code | `2.1.346` | One file-writing turn each in `auto_review` and `full_access`, in an ephemeral chat, with Haiku. |
| Codex | `0.177.4` | One file-writing turn each in `auto_review` and `full_access`, in an ephemeral chat, with `gpt-6-luna` at low effort. |

Ephemeral interactive sessions require a stable CLI version at or above
the minimum for each provider. Elevated modes use the usual help and
runtime checks.
[Retention contract](session-contract.md#interactive-sessions)

Claude maps `auto_review` to `auto` and `full_access` to `bypassPermissions`.
Codex uses its `auto_review` reviewer with `workspace-write` and uses
`danger-full-access` for `full_access`, which disables Codex's sandbox.
The library adds no isolation in either elevated mode. Supply an independent
host boundary if your app needs isolation.
Both modes return `unsupported_setting` in 0.5.0.
[Live evidence](evidence/interactive.md#interactive-release-evidence)
[Claude permission modes](https://code.claude.com/docs/en/permissions#permission-modes)
[Codex configuration](https://learn.chatgpt.com/docs/config-file/config-reference)

## Model, permissions and metadata

The wrapper forwards model and effort. `actual_model` is present when the
provider reports it. The tested Codex transport omitted it. Missing login,
exhausted usage and an unsupported model are separate outcomes when the
adapter can recognize them. Account and extra-usage settings stay with the
provider CLI and the account owner.

The child inherits a small set of process environment variables. Use a
dedicated trusted host with trusted system and administrator configuration.
Managed configuration can take precedence over CLI options. For separate
users or untrusted workloads, apply an independent OS or container boundary
and validate it before sharing the worker.

## Binary discovery

The default client searches absolute PATH entries first, then known
locations for native installers and package managers. It uses the first
compatible binary. Set an absolute `executables` override to select a specific
installation.

| OS | Known layouts |
| --- | --- |
| macOS (Apple Silicon) | Native user installs, Homebrew, standard npm prefixes, common binary directories, and known Codex desktop application bundles |
| Linux | Native user installs, Linuxbrew, standard npm prefixes and standard system and user binary locations |
| Windows | Native installer locations, WinGet links and recognized packages, and native payloads under standard npm prefixes |

From version 0.5.1, macOS cores and wheels cover Apple Silicon only. On
Intel macOS, the core no longer discovers native Codex binaries from the
npm package. With a source-built core, use an absolute `executables`
override to select the binary.

The full Codex CLI provides `codex app-server` for account probes and
interactive sessions.
[Interactive sessions](session-contract.md#interactive-sessions)

[Codex installation](https://learn.chatgpt.com/docs/cli)
[Claude Code installation](https://code.claude.com/docs/en/setup)

## Subscription sign-in

The library checks the selected CLI account before sending prompt text. Codex
uses a one-shot App Server `account/read` probe. Claude Code uses
`auth status --json`. The check reads the authenticated account and its
plan, and keeps returned identities and diagnostics out of results.

| Error | What the application should show |
| --- | --- |
| `auth_required` | Sign in through `codex login` or `claude auth login` on this worker. |
| `subscription_required` | Select an account with a supported subscription in the CLI. An API key or free account is insufficient. |
| `auth_check_failed` | The CLI returned an unreadable account status, or the Codex home is missing. Check the installed binary. For a missing home, check `CODEX_HOME` and run `codex login` with the same environment to initialize Codex and sign in. |

The check is a snapshot. Quota, workspace policy and concurrent sign-in
changes still affect what the provider accepts when a job starts.

[Codex account status](https://learn.chatgpt.com/docs/app-server#1-check-auth-state)
[Claude CLI authentication](https://code.claude.com/docs/en/cli-reference)

### Host authentication

Host auth checks candidates in discovery order and skips those that fail
its version floor or read-only compatibility checks. Codex checks App
Server help and initialization, then checks the account RPC used by the
operation. Claude checks restricted status and requires a declared command
before a mutation. Explicit executable overrides are checked on their own.
Discovery can advance before a mutation starts. Once a mutation starts,
the operation stays bound to that executable and store.

**Prerequisite.** Codex device-code sign-in must be enabled in ChatGPT
Settings > Security (device code authorization). The library cannot enable it.

Codex host authentication uses a dedicated restricted App Server over
stdio. The core checks App Server help and requires Codex 0.178.0 or newer.
It validates account RPC responses at runtime. `account/read` sets
`refreshToken` to `false`. Device sign-in starts `chatgptDeviceCode` and
the user completes it in ChatGPT on any device. If Codex reports device code
authorization is disabled, the library returns `auth_device_disabled`.
See the [Python GUI flow](guides/sign-in.md#codex-device-sign-in-from-a-gui).
Device sign-in passed live on Linux and macOS. The Linux GUI checks covered
success and timeout. Sign-out passed on macOS.
Codex logout failed on the tested Linux profile without a Secret Service
keyring. The library returned a fixed explanation for the provider's
recognized failure reason.
[Codex App Server authentication](https://learn.chatgpt.com/docs/app-server#authentication)

The SDK refuses `method="browser"` with `unsupported_setting` before CLI
launch. The App Server's `chatgpt` browser flow stays guarded because Codex
may cancel another login when it tries to claim the loopback callback on
ports 1455 and 1457. Browser qualification needs a callback isolation mechanism.
[Codex callback implementation](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/login/src/server.rs)

The core binds the Codex executable, launch environment and home for the
operation. Sign-in and sign-out hold OS-backed locks through process cleanup
and verification. The locks cover the native file-store identity and the
provider's OS account credential namespace, including when `auto` falls
back to files. The shared native lock conservatively serializes mutations
for different Codex homes in the same OS account. A CLI launched outside
the library can still change the account. Codex manages its credentials.
The library exposes the URL and code only in the transient challenge event
and redacts them from every other output it produces, including results,
errors, logs and transcripts. Codex's own log files and SQLite traces under
the Codex home are CLI state outside the library's redaction guarantee.

Claude Code host auth requires 2.1.351 or newer. Status uses the restricted
`auth status --json` probe and checks the reported configuration directory,
exit code and signed-in state. The installed CLI must declare the mutation
in its `auth --help` output. Logout requires a zero exit and a fresh
signed-out snapshot, including when the account was already signed out.

GUI sign-in runs exactly `claude auth login` with null standard handles on
qualified Linux, macOS and Windows hosts. The CLI opens the browser on the
same host and handles the callback. Linux forwards `DISPLAY` and
`DBUS_SESSION_BUS_ADDRESS` from the worker environment. The Unix process
starts a new session without a controlling terminal. Windows uses a
contained process without a console window. The core discards login output
at the OS handles. It does not collect URLs or codes.

On macOS, the core checks for graphics access in the caller's own login
session. A caller in an Aqua session can use the GUI route. A headless
caller, such as a plain SSH session or a system LaunchDaemon, gets
`desktop_unavailable` in inventory and `auth_terminal_required` before launch.
A positive inventory check leaves browser and callback checks deferred.
GUI sign-in requires safe cleanup, exit zero and a fresh eligible account
from the same credential store. If the CLI needs a pasted code, finish
sign-in with `claude auth login` in a terminal on the CLI host.

Terminal sign-in launches exactly `claude auth login` in the caller's
foreground controlling terminal on macOS and Linux or existing console on
Windows. This includes terminals supplied by IDEs, terminal emulators, and
SSH. A missing terminal or a background caller on POSIX returns
`unsupported_setting`. Linux also refuses sign-in if child subreaper support
is unavailable. The library passes direct handles and emits an empty
terminal-started event. Whoever provides the terminal can see what Claude
prints, just as when the user runs `claude auth login` there.

On macOS, the core repeatedly lists descendants during GUI and terminal
sign-in and cleanup. It watches observed descendants that leave Claude's
process group without signalling their reusable process IDs. If any remains after the sign-in
deadline and a short grace period, sign-in fails with unknown account state
and skips the status probe. A descendant can keep running after sign-in
ends, including one that reparented before the core observed it. Helpers
launched by `launchd` are outside the login process tree.
[Claude CLI reference](https://code.claude.com/docs/en/cli-reference)

Claude mutations use the same OS-backed locking as Codex. The locks cover
the configuration directory identity and the provider's shared native
credential namespace. The core owns cancellation, cleanup, terminal mode
restoration and the fresh status read after the SDK watchdog expires. Logout
uses null handles. A failed terminal restore makes sign-in fail. Terminal
sign-in, status and sign-out passed live on Linux.
[Claude authentication verification](evidence/accounts.md#claude-host-authentication)

## Structured output

On December 15, 2026, fresh ephemeral `prompt_only` runs passed on
Apple Silicon macOS with Claude Code 2.1.347 (`haiku`) and codex-cli
0.177.4 (`gpt-6-luna`, low effort), and on Linux x64 (Debian 13) with
Claude Code 2.1.348 (`haiku`) and codex-cli 0.177.4. On December 16,
2026, the same routes passed on Windows 11 with Claude Code 2.1.348 and
codex-cli 0.177.4. On December 21, 2026, fresh persistent and explicit
resume `prompt_only` runs qualified on macOS arm64 with Claude Code 2.1.353
(`haiku`) and Codex CLI 0.179.0 (`gpt-6-luna`, low effort), and on
Linux x64 and Windows 11 with Claude Code 2.1.353 and codex-cli 0.179.0 and
0.178.0. Each qualified run validates the
schema supplied for that invocation. Requests for
`output_schema` outside verified routes return `unsupported_setting`.
[Qualification](evidence/output.md#persistent-and-resumed-structured-output)

Claude Code print mode accepts an inline `--json-schema` argument. The
schema can appear in the process list. Use schemas without secrets. The
core validates terminal `structured_output` from the primary init's session
and ignores nested and replayed records after applying tool checks.
[Claude Code CLI reference](https://code.claude.com/docs/en/cli-reference)

Codex exec takes `--output-schema` with a private file outside the
workspace. The core validates the final assistant item's complete object.
Persistent and resumed candidates require the launched exec process to
identify the thread and emit one ordered turn containing the assistant item.
It removes the schema file after process settlement and before the
terminal result. A forced core exit or refused cleanup can leave private
residue. [Codex non-interactive mode](https://learn.chatgpt.com/docs/non-interactive-mode#create-structured-outputs-with-a-schema)

### Linux schema-file storage

Codex structured output needs a temporary base outside the workspace on
ext4, btrfs, xfs or tmpfs. OverlayFS is accepted for ancestors only. In a
container with `/tmp` on the OverlayFS root, mount a tmpfs for `TMPDIR` or
set `TMPDIR` to a native ext4, btrfs or xfs volume. The directory must be
owned by the process user with mode `0700`, or be a trusted sticky
directory such as a root-owned `1777` temporary directory. Ancestors must
also pass the ownership and permission checks.

The core tries other temporary bases when a candidate fails. If none works
and an OverlayFS base was rejected, the `provider_error` message names
OverlayFS and these fixes. This runtime failure is returned by `wait()`;
static feature availability does not inspect temporary mounts.

The refusal is conservative. A freshly created upper-layer file avoids
lower-layer copy-up, but the helper also binds the base and its ancestors.
It does not establish layer layout or effective mount options at runtime.
The kernel's [inode properties](https://docs.kernel.org/filesystems/overlayfs.html#inode-properties)
depend on layer layout and xino, with fallback on inode overflow.
[redirect_dir](https://docs.kernel.org/filesystems/overlayfs.html#renaming-directories)
also changes lower or merged directory rename behavior, with defaults from
kernel and module settings. A successful sample on one mount cannot prove
the required identity guarantee for every supported mount.

The filesystem check keeps storage on the verified identity model.
Retained handles and device/inode comparisons bind the launch path to the
original objects and reject replacements. Ownership, modes, ACL checks and
no-follow traversal protect the namespace from other principals. Cleanup
checks identity before unlinking, so it refuses a replacement instead of
removing it. The process account and host administrators remain trusted.

Run the real OverlayFS regression on Linux with an existing OverlayFS
directory outside the workspace:

```sh
AGENT_SUBPROCESS_OVERLAY_TEST_BASE=/path/to/overlay-directory \
  cargo test --locked --manifest-path core/Cargo.toml -p agent-subprocess-core \
  platform::schema_file::tests::linux_real_overlay_base_refuses_without_residue --lib
```

The test creates a private base owned by the process user with mode `0700`.
Its ancestors, including the supplied directory, must be owned by root or
the process user and have no group/other write bits, unless they are trusted
sticky directories such as root-owned `1777` `/tmp`. A `0775` ancestor fails
with a precondition error. An explicit non-OverlayFS directory also fails.
Without the variable, the test tries `/tmp` and skips if it is not OverlayFS.

## Answer deltas

Configured Claude and Codex native deltas are implemented through the shared
one-turn driver. Their macOS, Linux and Windows rows are live-qualified and enabled.
They require separate timing and gate C qualification in addition to the ordinary
configured route. No new permission mode or isolation claim is introduced.
See [configured runs](maintain/configured-run-checks.md#native-delta-qualification).

On December 16, 2026, explicit `answer_deltas=True` passed for Claude
Code with `haiku` on Apple Silicon macOS (Claude Code 2.1.347) for
`prompt_only` and `workspace_read`, each with a fresh ephemeral run, a
fresh persistent run and a persistent resume; the `workspace_read` cells
included a tool turn before the answer. On Linux x64 (Debian 13, Claude
Code 2.1.348) and Windows 11 (Claude Code 2.1.348) the `prompt_only`
fresh ephemeral run, fresh persistent run and persistent resume passed.
`ProviderInfo.feature_status()` reports every other Claude D route
unavailable. Claude's default native streaming remains enabled. Clean Codex exec supplies complete
snapshots. Every clean Codex D request is refused before CLI discovery,
including help and account probes. No clean run uses App Server inference.

A future Claude cell qualifies separately for `prompt_only` on macOS, Linux
and Windows, or `workspace_read` on macOS, each with a fresh ephemeral run,
a fresh persistent run and a persistent resume. Use an unpublished candidate
with only the tested evidence row enabled and the calibrated observer in
`sdks/python/tests/_report_timing.py`. Require public native text before
forwarding completion of that same answer message, matching authoritative
text, timely success and a separate cancel after a delta. Commentary alone,
snapshots alone or missing causal observations leave the cell off. Equal
clock samples do not prevent qualification when journal order proves
delivery. Receipts record observed ordering only. A fixture barrier proves
the observer independently and does not qualify a live provider.
[Public contract](session-contract.md#answer-deltas)

## Task reports

On December 15, 2026, fresh ephemeral `prompt_only` Codex runs passed
on Apple Silicon macOS and Linux x64 (Debian 13) with codex-cli 0.177.4
(`gpt-6-luna`, low effort), and on December 16, 2026 on Windows 11 with
the same version. On December 21, 2026, Claude Code 2.1.353 (`haiku`)
passed fresh ephemeral, fresh persistent and resume `prompt_only` runs on
Apple Silicon macOS, so those three routes are enabled. Every other route
returns `unsupported_setting` for `reports` before any CLI starts. Linux and
Windows Claude reports await qualification in
[#142](https://github.com/jannikjordan/agent-subprocess/issues/142). With
Claude Code 2.1.347 (`haiku`), the fresh ephemeral run did not emit the
instructed report line, and the persistent run delivered its report after
the final answer's completion. These failures do not qualify any Claude
report route, including resume.

Use a local candidate build and the timing observer
(`sdks/python/tests/_report_timing.py`). A public report must arrive before
the core receives the final answer's completion. Codex must also complete
an intermediate message with a different item ID first. Claude requires
passing fresh ephemeral, fresh persistent and resume witnesses on the same
OS before enabling any of the three routes. The debug fixture bypass
(`AGENT_SUBPROCESS_CORE_TEST_FIXTURE_CLI`) never counts as live evidence.

The observer and public iterator share one run's sequence journal, protected
by a cross-process lock. The proxy records completion before forwarding its
native line. At public delivery call `_report_timing.record_delivery(log)`.
After the run finishes, pass the journal and delivery observations to
`verdict(provider, log, reports)`. For deltas,
retain the associated native message ordinal and call `delta_verdict`. Use `precedes` for order
checks. Diagnostic clock samples can tie, including across processes.
Deadlines still bound timeliness. Raw timestamp-only evidence or observations
from different runs give an inconclusive verdict and cannot qualify a cell.
The legacy `read_log` clock samples remain available for diagnostic displays.

For Claude, the observer associates deltas with the primary `message_start`
ID and records completion only at `stream_event.event.type=message_stop`.
An `assistant` record completes one content block. Thinking, text and tool
blocks can share a message ID, so none of those snapshots ends the message.
Missing start/stop events cannot qualify that message. Codex still completes
at `item.completed`. On resume, the observer binds Claude init to the requested
session ID. For every Claude report row, the final assistant snapshot's
text must match the primary invocation's successful result. Its message ID
must have a matching message start and stop before that result. This uses
the official
[streaming message flow](https://code.claude.com/docs/en/agent-sdk/streaming-output#message-flow).
Checked December 16, 2026 with Claude Code 2.1.347, `claude --version` and
`claude --help` (`--output-format stream-json`, `--include-partial-messages`).

Claude Code receives a milestone-first instruction and a report example
through `--append-system-prompt`. Persistent launches keep
`--system-prompt-snapshot off`. The core associates reports with the current
primary session and ignores replay and nested answer records. Codex exec
receives it as `--config developer_instructions=...` with strict config,
only in fresh ephemeral runs. Both instructions can appear in the process
list. Inventory never lists `reports` for Codex, because no probe can show
that Codex applies the key without inference.

## Official CLI installers

The SDK installation recipes run on Linux x86-64 and macOS arm64. Claude
Code uses Bash and starts from `https://claude.ai/install.sh` with redirects
limited to `claude.ai` and `downloads.claude.ai`. Codex uses sh and starts from
`https://chatgpt.com/codex/install.sh` with redirects limited to
`chatgpt.com` and `releases.openai.com`. Each hop uses HTTPS certificate
and hostname validation. The core downloads the complete bootstrap to a
private directory under the verified account home. The core checks that the
script still has the identity it had at download before launching it. The
recipes use provider checksums for
their downstream artifacts. Downstream requests run under provider code and
the account's authority.

The core needs a non-elevated user, an account home matching `HOME`, and
system copies of the interpreter, `curl` and the checksum utility
(`sha256sum` on Linux, `shasum` on macOS). Linux requires curl 8.4 or newer
for unknown-length download limits. The core passes `http_proxy`,
`https_proxy`, `all_proxy`, `no_proxy` and their uppercase spellings in the
child environment. Curl ignores uppercase `HTTP_PROXY` and prefers lowercase
when both forms are present. Qualification observed `HTTPS_PROXY` on both
Linux recipes. The installer receives a system PATH and runs with null stdin.
On macOS, the core passes the account's login shell as `SHELL`. The Codex
installer may add a PATH entry to `~/.zprofile` for zsh or the startup file
it uses for the account's other shell.

The core verifies the native binary reached by the launcher in
`~/.local/bin`. Claude Code resolves under `~/.local/share/claude/versions`
and Codex under `~/.codex/packages/standalone/releases`. Verification compares
binary content and reuses sign-in candidate qualification without starting
a login. Ordinary discovery
runs again with the worker's own PATH.

Windows and Intel macOS offer manual setup. Windows qualification found
that preserving Internet origin metadata and honoring the tested execution
policies blocked unattended execution. The PowerShell bootstrap steps also
failed to use the configured proxy. The macOS arm64 backend bounds bootstrap
writes through the system Bash. When auth discovery selects a package
manager installation, inventory and installation report
`package_managed_installation` with the `manual_install` remedy and setup
URL. Detection recognizes Homebrew and npm layouts, known pnpm and Volta
directories, and launchers under `PNPM_HOME` or `VOLTA_HOME/bin`. Shims
outside those paths may be indistinguishable from ordinary launchers. A
lower-priority package copy does not block a selected standalone CLI from
updating.

On macOS, the core waits for observed descendants that leave the installer
process group and refuses to verify the result if they remain live after
the cleanup deadline. A descendant that reparents before the first
observation may evade detection. The SDK route requires a passing macOS
receipt for each provider. [Installer verification](evidence/accounts.md#official-installer-qualification)
[Claude Code setup](https://code.claude.com/docs/en/setup) ·
[Codex CLI setup](https://developers.openai.com/codex/cli/)

## Authentication source

[13] Verified live on macOS arm64, Linux x86-64 and Windows x64:
`subscription` on inventory, restricted `prompt_only` runs, configured runs,
Claude app-only runs, ephemeral Claude app-only sessions and ephemeral Codex
chat. Claude chat reports `None`.
`api_key` has fake-CLI coverage only.
[Evidence](evidence/accounts.md#authentication-source-qualification)

`subscription` means the provider reported sign-in with a supported
ChatGPT or Claude plan, regardless of how its token was obtained.
`ProviderInfo.auth_source` reports `api_key` for Codex `apiKey` on an
OpenAI auth route or Claude `api_key` and `api_key_helper` on a first-party
route or when the provider is unspecified. Claude's explicit `oauth_token`
method, third-party methods, signed-out accounts and unrecognized or
conflicting evidence leave the field empty. Inventory can report an API key
alongside a `subscription_required` error.

Restricted and configured runs require a supported subscription and
refuse API-key accounts. Their results can report `subscription` once the
selected route has verified the account. An earlier refusal leaves the
result field empty, as does a later sign-in contradiction. The account's
address, organization, plan and IDs never enter a result.

| Route | Evidence for `subscription` | Otherwise |
| --- | --- | --- |
| Restricted run | Account check before the run | Refused |
| Configured run | Account check, and Codex `account/read` or Claude's keyless `system/init` in the run's own process | Refused |
| Claude app-only run or session | Account check and the keyless `system/init` of the first turn | Refused |
| Codex chat | The `account/updated` notice Codex sends on its own, with a supported ChatGPT plan and the `openai` model provider | `None` |
| Claude chat | None | `None` |

Chat accepts any account the CLI accepts, including an API key, so its
`auth_source` never affects admission. `None` in a chat result can mean an API
key, a sign-in the library does not recognize, or a session that ended before
the evidence arrived. Use inventory to look up the category before a chat.

A Claude chat stays at `None` because its stream does not name the credential
in use. With `ANTHROPIC_AUTH_TOKEN` set, the `initialize` reply can still name
the stored plan ([observation](evidence/accounts.md#authentication-source-qualification)).
A Codex mode switch starts a new process
that has to report the account again. A reported plan or sign-in change, a
completed login, another model provider, a reported API key or a rejected
sign-in clears the value for the rest of the session. Codex names no account
in its notice, so a switch between two accounts with the same plan can go
unnoticed.

Source formats are documented in the [Codex App Server account API](https://learn.chatgpt.com/docs/app-server#auth-endpoints)
and the [Claude Code CLI reference](https://code.claude.com/docs/en/cli-reference).

## Run usage

`RunResult.usage_summary` and the run `usage` event use the fields in the
[session contract](session-contract.md#run-usage-and-tags). Claude terminal
usage is qualified for default `prompt_only` options on fresh ephemeral,
fresh persistent and resumed runs on macOS, Linux and Windows, and for fresh
ephemeral `workspace_read` runs on macOS. Codex terminal usage is qualified
for default `prompt_only` options on fresh ephemeral and fresh persistent
runs on macOS, Linux and Windows. Configured ephemeral Codex runs on all
three platforms support pre-terminal usage. Codex restricted resume reported
cumulative output on all three platforms, so it has no usage receipt.
Configured runs still need a post-completion update for terminal token
accounting. Claude terminal usage is also qualified for default options on
configured ephemeral runs on macOS, Linux and Windows, including a native
failure with nonzero counts.

| Provider and route | Native counts and scope | Timing |
| --- | --- | --- |
| Claude restricted print, fresh ephemeral, fresh persistent and resume | `result.usage` and `result.num_turns` for the invocation. Cache reads and writes are separate from regular input. | At the attributable result. |
| Claude configured ephemeral | Same counts for an attested, prompt-attributed top-level result, including a reported failure with counts. | At the attributable result. |
| Codex restricted exec, fresh ephemeral and fresh persistent | `turn.completed.usage`. Cached input is included in input. Nonzero reasoning remains unverified. | At native turn completion. |
| Codex restricted exec, resume | The macOS, Linux and Windows runs reported cumulative output in `turn.completed.usage`. Turn-local accounting remains unqualified. | At native turn completion. |
| Codex configured ephemeral | `thread/tokenUsage/updated` cumulative totals, less a same-thread pre-turn baseline. | Live readings before completion. Terminal token counts require a distinct correlated update after completion within the close window. |
| Codex App Server native resume | Requires a same-thread pre-turn baseline with a matching prior completion followed by a distinct cumulative update. | Provider-only qualification. Public configured runs accept fresh ephemeral requests. |

Each accepted Codex App Server update replaces the previous reading.
Fields omitted by a late update become unknown, including in the partial
summary of a run that fails after native completion. A cleared field needs
a higher cumulative count to appear in a later reading. A failed run with
no accepted late update can retain its last live reading.

Use `list_providers(operation="run")` and
`feature_status(operation="run", ...)` to check `run_usage` for terminal
accounting and `live_usage` for pre-terminal samples. Each receipt covers
default options for its profile and retention. Schema, reports, explicit
deltas, native tool selections and approval policies need separate evidence.
Missing evidence leaves counts opportunistic. The `workspace_read` profile
is limited to macOS. [Live verification matrix](evidence/usage.md#run-usage-qualification)

## Interactive turn usage

Claude uses the result that identifies the submitted prompt in the attested
session. It reads cache hits, cache writes and native turns from that result.
The summary covers the main loop, including in app-only sessions. Error
results with token counts can provide a lower bound.

Codex subtracts the preceding boundary from the latest cumulative sample for
the turn. A late sample can update the previous turn's usage until the next
turn reports its first sample or native idle activity advances the total.
The original turn result stays fixed. Later arrivals can make affected
fields unknown on the new turn. A cold resume
or a mode change that reopens the thread can use the first replay after the
resume reply and before turn submission. If no replay arrives or a native
idle turn advances the counters, the first submitted turn has unknown usage
and can establish the next boundary.
Repeats with no growth, including interrupts and standalone compaction,
have unknown usage. In-turn compaction and subagent usage await qualification.

## Native turn limit

The qualified route is a fresh ephemeral Claude print run with
`permissions="workspace_read"` on macOS and default options. Every other
route returns `limit_unsupported`.
Installation discovery and run inventory require Claude Code 2.1.353 or
later and check the other flags in scoped help. Claude can accept
`--max-turns` even when help omits it.
The core verifies session attribution, output drain and exit status at
runtime. An `error_max_turns` result can report the requested count.
It can also report one more if its terminal reason is `max_turns`.
Other counts above the cap return `protocol_error`. Extra turns may
already have run by then.
Claude `app_tools` with `max_turns` returns `limit_unsupported` before launch.
The route passed live with Haiku on December 21, 2026 on Claude Code
2.1.353, whose print help does not declare `--max-turns`.
[Verification](evidence/usage.md#native-turn-limit-qualification)

## List providers and usage

`await Client().list_providers()` returns one `ProviderInfo` per provider.
Each entry describes the detected executable, its version, whether the
CLI is compatible, sign-in status, and the plan when available.

`features` includes `output_schema` and, for Claude, `answer_deltas` when
the displayed executable has the required help for the verified fresh
ephemeral `prompt_only` route. Claude also lists `reports` when the selected
executable meets the help checks for the verified macOS route. Codex
inventory omits `reports` because its instruction key requires inference
to verify. Use `feature_status()` for static Codex report eligibility, then
let launch perform the deferred checks.
Interactive discovery can select another compatible installation.
A direct run checks the installation it selects.

```python
async def show_providers(client):
    for provider in await client.list_providers(include_usage=True):
        print(provider.provider, provider.version, provider.auth_status)
        for window in provider.limits:
            reset = window.resets_at.isoformat() if window.resets_at else None
            print(window.kind, window.used_percent, reset)
```

Usage is opt-in. `limits` contains reported session or weekly windows,
with usage as a percentage and a UTC reset time when supplied. A reported
zero is a real reading. Use `usage_status` to distinguish a skipped check
from unavailable quota data. A signed-in account can have unavailable limits.

Codex uses App Server's `account/rateLimits/read`. Claude uses a read-only
`get_usage` control request when supported. These checks can contact provider
status services. They start no inference session and expose no account email,
account ID or raw status response.

[Codex rate limits](https://learn.chatgpt.com/docs/app-server#6-rate-limits-chatgpt)
[Claude usage control](https://github.com/anthropics/claude-agent-sdk-typescript/blob/main/CHANGELOG.md#03169)

## Process containment in the Rust core

The `agent-subprocess-core` binary in `core/crates/core` implements
protocol version 1 and holds the adapters, compatibility checks and
discovery. The Python SDK runs every operation on it. It cleans up every provider
process on the paths it controls: completion, cancellation, deadline,
protocol errors, stdin EOF (the SDK host died) and a Rust panic, which
aborts after signalling every live provider group.

The core writes `finished` only after it has confirmed that the process tree
is gone. After the grace period every check follows a forced stop of the
whole tree, and a failed stop or check is retried. A provider process that
cannot be ended therefore keeps the core running for as long as it lives.
The SDK watchdog then reports `core_error`, but the core still owns the
cleanup until it ends.

On macOS and Linux every invocation, including version and account probes,
runs in its own process group:

- **Start:** the child creates its group and reports ready. The core
  registers the group, then lets the child continue. The child marks every
  inherited descriptor above stderr close-on-exec, so the CLI gets no
  unrelated SDK handles. It then starts the CLI with `execve`, which never
  searches PATH and never hands a file the OS refuses to execute to
  `/bin/sh`. If the core dies before it lets the child continue, the child
  exits without running the CLI. The core waits for the child's reports
  without blocking, so cancellation and the deadline also interrupt a
  start-up that hangs; a child that never passed the gate is killed and
  reaped directly.
- **Descriptors:** the core lists its open descriptors before the fork
  (`/proc/self/fd` on Linux, `proc_pidinfo` on macOS) and the child marks
  exactly those. Linux also applies `close_range(CLOSE_RANGE_CLOEXEC)` in
  the child when the kernel supports it, which covers the whole table at
  exec time. On Linux either the list or `close_range` is enough; the run
  fails with `provider_error` only without both. On macOS it fails without
  a complete list. A descriptor the child cannot mark also fails the run
  with `provider_error` before the CLI starts, unless it was closed since
  the listing. On macOS a descriptor that another core thread opens
  without close-on-exec between the listing and the fork would still be
  inherited. The core's own code opens every descriptor close-on-exec, so
  only descriptors the SDK passed in at start-up need the listing.
- **Visibility:** before the first provider starts, the core checks that it
  can list the members of its own process group (`/proc` on Linux,
  `proc_listpids` on macOS), and on Linux that `/proc` is its own PID
  namespace: `/proc/self` names its PID and, where the kernel reports it
  (Linux 4.1 and later), the `NStgid` line of `/proc/self/status` lists
  that PID alone. Without that it fails with
  `provider_error`.
  On Linux a process whose status the core may not read, for example under
  `hidepid=1` or `hidepid=2` or a non-dumpable process, is placed with
  `getpgid`: outside a provider group it is skipped whoever owns it, and
  inside one it counts as still running, so cleanup keeps retrying, unless
  `waitid` (without reaping) shows it is an exited child of the core, such
  as an orphan the core adopted; the orphan drain then reaps it. With
  `hidepid=2` a process can be missing from `/proc` altogether, which the
  child subreaper below covers. The leader's exit is proven by `waitid`,
  not by `/proc`, so a non-dumpable leader hidden even as a zombie still
  completes cleanup.
- **Confirmation:** the group leader stays unreaped until the group is
  confirmed empty, so its group ID cannot be reused while the core or its
  panic hook may still signal it. On Linux a group SIGKILL and a fork
  complete atomically, so after the SIGKILL the group is empty when only
  zombies remain whose thread count in `/proc/<pid>/stat` is at most one:
  a zombie leader can still have a live thread, for example one stuck in
  kernel I/O. Process status is read as bytes, so an unusual name of any
  process cannot break the scan. On macOS a dying member can still finish
  a fork, so the listing must show the leader and nothing else.
- **Descendants outside the group (Linux):** the core is a child
  subreaper, so every descendant whose parent died, also one that started
  its own session, becomes the core's child, whatever `/proc` shows of
  it. Every such child descends from one of the operation's provider
  trees, so the core owns it. Once per operation, after every provider
  tree was confirmed and released and before `finished`, the core reaps
  whatever exited with `waitid(P_ALL)`, kills each living child named in
  its own child list (`/proc/self/task/*/children`, readable under
  `hidepid`) together with the process group it leads, and repeats until
  `waitid` reports that the core has no child left. An orphan adopted
  while this runs, such as the child of a helper that was just killed, is
  caught by the next pass. Without the child lists (a kernel built
  without `CONFIG_PROC_CHILDREN`) cleanup relies on the group scan alone.
  On macOS a CLI that starts its own session still escapes cleanup.

On Linux the direct CLI child also receives SIGKILL through
`PR_SET_PDEATHSIG` when the core dies. If the core alone is killed with
SIGKILL, for example by the OOM killer, the CLI's descendants on Linux and
the whole CLI group on macOS can outlive it. Version 0.3 has the same
exposure when its Python host is killed. The fault tests assert this
residual so a change in behavior is noticed.

On Windows each invocation starts inside a non-inheritable Job Object with
`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, assigned at creation through
`PROC_THREAD_ATTRIBUTE_JOB_LIST`. No provider process runs outside the job,
also under a parent job. When the core exits for any reason, Windows ends
the provider tree. If the job cannot be created or assigned, the operation
fails with `provider_error` and no provider starts. When `CreateProcessW`
fails for a reason other than the executable or its image, the core starts
its own executable suspended in the same job to tell the two apart; if that
probe is inconclusive the launch also fails with `provider_error`.

The job's active process count can reach zero before a process has
terminated, so cleanup does not rely on it alone. The core keeps the CLI's
process handle and, before every termination of the job (also the one
that frees output pipes a descendant holds after the CLI exited), opens a
handle to every process the job lists. Requesting termination is separate
from confirming it: after that best-effort pass the job is always
terminated at once. A PID that could not be opened stays unresolved until a
later attempt opens it or shows that it no longer exists, and `finished`
waits until then. If that never succeeds, cleanup retries without limit,
as on POSIX, and the SDK watchdog reports `core_error`; the processes are
already terminated. If the job's process list could not be read, a member
may have gone unseen, so confirmation then also sweeps the system's
process list, which keeps a process until its object is deleted, and
retains every process there that is in the job. The sweep counts only a
complete snapshot. System and other users' processes routinely refuse to
be opened, so a refused process keeps cleanup unconfirmed only when its
chain of parents in the snapshot reaches a process the core retained as a
member, including one the same sweep retained; other refused processes are
skipped. A member whose parent ended
before the core ever retained it breaks that chain, and is then missed
only if the core may not open it either, which needs a member that changed
its own security descriptor. An unrelated refused process whose recorded
parent ID a member reused keeps cleanup retrying until it ends. Confirmation
holds only when every
handle has signaled, the job reports no active process and no process
joined the job during the check. A process that joins and leaves the job
between two checks, before Windows signals its handle, is not observed.
The checks run every 10 ms during cleanup, so this needs a member that is
created and killed within that window.

## Windows setup

Use the native `codex.exe` or `claude.exe` from the provider. If the CLI was
installed using a command shim, point the client at the native executable
with the `executables` setting. The process runner uses Win32 Job Objects
for cancellation and cleanup, and requires the default Python Proactor
event loop. Hosted or embedded applications using a Selector event loop
can run the library in a dedicated worker process. If the Python host
has no console, the SDK starts the core without opening one.

Codex's elevated Windows sandbox can fail to start shell commands when Codex
runs inside an SSH session: its command runner does not connect and the
command times out. `codex exec` and a direct App Server client fail the same
way without this library. Run tool turns from a signed-in desktop session.
[Evidence](evidence/usage.md#run-usage-qualification)

Restricted Claude runs can use a shared temporary base with grants to
other accounts if those grants cannot replace entries or change permissions.

[Codex release binaries](https://github.com/openai/codex/releases)
[Claude Code setup on Windows](https://code.claude.com/docs/en/setup#setup-on-windows)
[Python subprocess support](https://docs.python.org/3/library/asyncio-subprocess.html)

The Corduno reference app has separate runtime evidence for older versions.
[Corduno provider evidence](https://github.com/getcorduno/documentation/blob/59f041cd0061105c63e58772fa54e1b0d82bbb71/evidence/providers.md)

### Static run feature checks

Use `ProviderInfo.feature_status()` for S/T/D eligibility by permission profile,
session mode and resume selection. It shares the preflight rules and performs
no CLI probes. A positive result still defers installation, help, account,
workspace and runtime checks to launch. Codex reports also defer the
`developer_instructions` key check. The flat `features` tuple continues to
report only the inventory's positive capability identifiers.

### Operation-aware feature checks

```python
codex, claude = await client.list_providers(operation="run")
options = codex.feature_status(operation="run", permissions="prompt_only")
chat_codex, chat_claude = await client.list_providers(operation="interactive")
chat_options = chat_codex.feature_status(operation="interactive", approval_mode="ask")
for option in options:
    if not option.available:
        print(option.name, option.code, option.message)
```

Default `list_providers()` keeps the existing probe sequence and results. Pass
`operation="run"` or `operation="interactive"` to collect facts for that operation.
This opt-in can launch extra help probes, or a version probe for a distinct chat
fallback. Replies are cached per inventory and candidate: one version reply and
one help reply per needed surface. No inference runs.

`feature_status()` stays synchronous and never starts a process. An explicit
query for an unprobed operation returns unavailable, explains that the surface
was not probed, and names `list_providers(operation=...)` as the remedy.
Omitting `operation` from `feature_status()` preserves the static S/T/D checks described above. Explicit
queries return immutable records in stable order for text, permission profiles,
S/T/D, retention, approvals, timeout and interactive controls and modes. Use
`selected=("output_schema",)` to check each option together with that selection.
Run selectors default to `prompt_only` and fresh ephemeral; interactive queries
default to `user_cli`, fresh persistent and `ask`, matching `SessionRequest`.
Pass `session="ephemeral"` explicitly for ephemeral chat checks. Those checks
require the ephemeral hello bit and minimum CLI version. `set_mode` and
`set_title` require `session="persistent"`. Profile and retention capability
checks use the same launch requirements as execution.

`available=True` means eligible to request from that operation's recorded
candidate. Check `deferred_checks` for account, workspace, credentials and
runtime requirements. Chat also defers workspace trust and RPC checks. Discovery
does not grant trust or authorize execution. Codex reports remain absent from
the flat `features` tuple because their instruction key is checked at launch;
an eligible report record lists `developer_instructions` as deferred.

Base fields describe the run candidate. A chat fallback uses its own facts.
Execution rechecks its selected candidate. Explicit executables never fall back.

Missing worker bits return `core_error`, for example: `Codex reports needs a
worker advertising reports. Upgrade the SDK and bundled core together.` Missing
installations return `cli_missing` with installation guidance. An ephemeral chat
check can expose `minimum_version="0.177.4"` for Codex or `"2.1.346"` for Claude;
its refusal names the detected stable version or says it could not be verified.
Older cores keep ordinary inventory and static checks. Unknown optional facts
are ignored; malformed known facts fail decoding.

Configured one-shot runs (`operation="run", permissions="user_cli"`), native deltas
and `auto_deny` are enabled for both providers on macOS, Linux and Windows.
Claude configured `auto_approve` is enabled on those OS, qualified with Claude
Code 2.1.351 and Haiku. It grants one-use `Read`, `Write` and `Edit` for regular
workspace files using absolute native paths. New files require `Write` and an
existing workspace directory. Other tools (including Bash, WebFetch, NotebookEdit
and MCP), outside-workspace paths, nonregular or protected targets, multiply
linked modification targets, Windows special path forms and unknown request or
input fields are refused, as are changes below `.git`, `.agents`, `.codex`,
`.aws` or `.claude` in the workspace. Fresh ephemeral interactive `ask` sessions qualify
`auto_deny` separately. See the [interactive qualification procedure](evidence/approvals.md#interactive-approval-policy-qualification).

These checks assume a trusted stable workspace. Static file-type and identity
exclusions apply independently of concurrency; rechecking identities before the
CLI reopens a path provides no isolation against concurrent filesystem changes.
Tools already allowed by the user's setup execute without a card and never
reach the policy. See the [complete file-tool scope](reference/auto-approve-scope.md#optional-approval-policies).

Codex configured `auto_approve` accepts patches that only add files or edit
existing ones inside the workspace, once per request. Requests for shell commands,
deletes and moves are always refused, and many models write files with shell
commands: tell the model in the prompt to use `apply_patch`. Commands that Codex or
the user's own rules allow without asking run without a card and never reach the
policy. See the
[limits](reference/auto-approve-scope.md#optional-approval-policies) and the
[complete scope](session-contract.md#optional-approval-policies).
The `approval_policy` hello bit declares vocabulary only.
A cell needs its own operation, provider, OS, mode, retention and policy receipt;
chat evidence cannot qualify a run. Run policies also need a configured manual route.

The private [ordinary-source screening fixtures](reference/configuration-screening.md)
cover Claude settings. They do not qualify or enable configured runs.

The configured one-turn lifecycle is enabled on qualified routes and also exercised through typed Rust test fixtures.
It reuses the session driver for approvals, interruption and drain, screens
Claude and Codex settings before adapter preparation, and checks configuration
stability until cleanup completes. No provider, feature bit or evidence cell is
enabled by these fixtures. Public activation and qualification remain separate
for each provider.

### Private Claude configured adapter

Configured one-shot runs are enabled on macOS, Linux and Windows. The private adapter tests
use auth status for subscription and first-party account checks, followed by a
correlated initialize response before sending the prompt. Claude Code 2.1.353
emitted no `system/init` before the first user frame in the live check. The
core also accepts early `system/init`. It withholds answer deltas,
snapshots, tool cards and results until init and writer verification pass.
A mismatch interrupts the native turn and fails before publishing its answers.
The existing control deadline bounds this wait. The session contract describes
the [early-init prompt gate and its timing limits](session-contract.md#workspace-and-modes).
The init must report the expected model, workspace, manual mode, session ID,
tool and MCP arrays, and `apiKeySource="none"`. Missing or contradictory startup
data refuses the run. The same checks apply to later init and mode reports.

The installed CLI resolves Anthropic profiles in configured runs. The core
leaves the selector files unopened. Configured runs with Anthropic profile
selectors passed live on macOS. For restricted runs the core directs
Claude Code's automatic profile discovery to a private, empty directory.
The usual subscription store remains available. The `workspace_read` tools
can read profile files within the allowed workspace. The core removes the
private run directory after provider cleanup. A hard abort or watchdog kill
can leave an `agent-subprocess-claude-profiles-*` directory in `/private/tmp`
or `/private/var/tmp` on macOS, `/tmp`, `/var/tmp` or `/dev/shm` on Linux,
or `%LOCALAPPDATA%\Temp` on Windows. Debug cores can also use validated
`TMPDIR`, `TEMP` or `TMP` paths. Apart from the core's ownership marker, it
holds only files written by that restricted Claude run. You can delete the
directory once the run's processes have exited.
[Claude Code environment variables](https://code.claude.com/docs/en/env-vars)

The file-managed model guard reads `model` from the system
`managed-settings.json`, then visible `*.json` fragments in
`managed-settings.d` in alphabetical order. A later model replaces an earlier
one. A matching or omitted caller selection leaves `--model` absent; a different
caller selection refuses before any CLI launch. A bare lowercase caller alias
can match a canonical managed ID from the same model family. Init attestation
uses that same family matcher; full requested IDs must match exactly. Other managed keys, including model environment variables, model
lists and overrides, are left to Claude and can cause an effective-model
mismatch refusal. [Managed file locations and fragments](https://code.claude.com/docs/en/managed-settings)

This guard does not read server-managed settings, macOS MDM preferences or
Windows registry policy. A caller `--model` can override model choices from
those sources. The guard therefore does not promise authority preservation for
those sources. Windows uses the Program Files known folder, never the legacy
ProgramData path. File and fragment membership changes stop the operation;
these checks are observations, not an atomic filesystem snapshot.

Account-authorized credits and overage can be consumed during a turn. Native
quota failures are reported without a library retry, prompt replay, account
switch or billing action. Cancellation cannot undo already authorized charges.
These private tests qualify no public evidence cell and make no live account,
retention, platform or native-delta claim.

### Private Codex configured adapter

Configured one-shot runs are enabled on macOS, Linux and Windows. The Codex
adapter requires Codex CLI 0.178.0 or newer and launches `app-server --listen stdio://
--strict-config` with the stage-A qualified `-c` pins (routing, telemetry, remote
control, model discovery, fast modes and both permission-request features off),
without `--profile`. Screening is rechecked immediately before the App Server
starts. On one connection it requires the experimental API, a subscription
account from `account/read`, requirements that leave approval scopes visible,
existing native trust (read before and after the thread opens) and the shared
store and SQLite containment. The guarded `thread/start` omits cwd and asks for
an ephemeral read-only thread with on-request user review. The reply must report
the canonical cwd and roots, exactly `readOnly` with `networkAccess=false`,
no permission profile, provider `openai`, a null or bounded native service tier,
the requested model and effort, well-formed instruction sources, an ephemeral
thread with a null path and one local environment. Any failure ends the run
before the prompt. An `account/updated` report other than the proven mode and
plan, or a completed login, fails the run like settings drift: pending approvals
are denied and an active turn is interrupted. The single turn forwards only
command and file approvals with turn-only choices; questions, permission
requests, elicitations and unknown requests are refused natively. The answer is
the one final assistant item of the acknowledged turn under the same rule as
exec, published once after a successful `turn/completed`. The ended turn keeps
that authority until stdout ends: another outcome or a changed or new assistant
item fails the run, and a request after stdin closed fails it too. Account and
settings reports keep their checks after stdin closes. Stdout must end within
the shared two-second close deadline that also bounds the exit and settlement
check, capped by the session close deadline. A failed turn
is classified from `codexErrorInfo`, a final `error` notification (retried ones
are ignored) or its message, so limits report `quota_exceeded` without provider
text. Success requires an affirmative verdict covering stdout EOF, zero exit
and settled descendants within the one-turn close budget. Native deltas stay
off for ordinary configured Codex runs.
[Close diagnostics](evidence/usage.md#configured-codex-close-diagnostic)

Claude uses the same two-second exit and settlement allowance after its stdout
drain, capped by the run deadline. If stdout EOF arrives after a validated
successful turn but before the close request, the run still waits for the exit
verdict. A nonzero exit within the bound reports `provider_error`.

Configured one-turn runs for Claude and Codex implement the public wire and manual
approval API on macOS, Linux and Windows, including native deltas and auto-deny.
Claude auto-approve enables the bounded file-tool scope, Codex auto-approve
new files and edits inside the workspace. See
[configured runs](guides/configured-runs.md) for consent and discovery,
[approvals](reference/auto-approve-scope.md#manual-approvals) for receipts and
[refusals](reference/configured-run-behavior.md#compatibility-and-refusals) for remedies.

### Configured preference screening

The [configuration screening contract](reference/configuration-screening.md#ordinary-preferences-and-validation)
records Darwin system paths, Claude structural validation, effort-cap refusals,
run-time team/model-switch overrides and Codex native tier preferences.
These mappings need installed-version live qualification before enabling an OS
cell. Offline fixtures do not establish native override effectiveness.

Automatic approval scope is evaluated only in Rust using retained native
evidence. Missing proof leaves individual requests ineligible even when their
provider's policy cell is qualified. See the
[approval policy contract](session-contract.md#optional-approval-policies).

## Native tools

An empty `native_tools` list adds no tools to a restricted run.
Claude accepts `web_search` for fresh ephemeral `prompt_only` runs on macOS,
Linux and Windows and `workspace_read` runs on macOS. Discovery reports
`live_verified=False` for these candidates. Persistent runs, resume,
configured runs and combinations with structured output, task reports or
explicit answer deltas are closed.

Restricted Codex runs refuse `web_search` before launch. The
`features.shell_tool=false` setting can remove the shell command tools.
Model metadata can still select Code Mode and expose its separate `exec`
tool. `codex features list` reports configuration flags, so it cannot verify
the absence of `exec` from the tools offered to the model. See the
[Codex configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference),
[tool mode selection](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/core/src/tools/mod.rs#L82-L104)
and [Code Mode registration](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/core/src/tools/spec_plan.rs#L1273-L1357).

For Claude, startup checks that the installed CLI declares the required
options before sending the prompt. The core monitors incoming tool events
and checks the registry, permission mode and MCP list as soon as init
arrives. The core drains native output before reporting success.
Ask the model to use search when selecting this tool.
An unexpected tool call can happen before the core sees it and stops the run.
Stopping the process tree cannot undo effects that have already occurred.

The table describes candidate behavior for qualification. Provider retention,
limits and any tool-specific charges under the library's profiles still need
verification. Tool output and delegated context can add to model usage.

| Name | Provider candidates | Data and effects to verify |
| --- | --- | --- |
| `web_search` | Claude `WebSearch` | Claude sends queries to Anthropic and returns titles and URLs. Requests to public sites originate at the provider. |
| `web_fetch` | Claude `WebFetch` | The tool fetches the supplied URL and returns page content for processing. Fetch stays closed until private-network denial can be enforced across DNS and redirects. Codex has no qualified independent fetch selector. |
| `image_generation` | Codex native generation | An image prompt goes to OpenAI. Codex keeps its own copy under `$CODEX_HOME/generated_images`. The restricted exec stream emits a tool marker without image bytes or a saved path, so artifact publication stays closed. |
| `sub_agents` | Codex delegation and Claude `Agent` | Delegated prompts and context go to child inference, which can use additional quota. Delegation stays closed until child filesystem, network, tool and approval restrictions and cancellation are enforceable. |
| `codex_browser_use` | Deferred | Can expose browser state. Browser reach, data transfers and usage need qualification. |
| `codex_computer_use` | Deferred | Can expose desktop state. Desktop access, data transfers and usage need qualification. |
| `codex_memories` | Deferred | Can persist context. Local and provider retention need qualification. |
| `codex_view_image` | Deferred | Can read local image content. Verify readable paths and what goes to inference. |

Upstream references include the [Codex configuration
reference](https://learn.chatgpt.com/docs/config-file/config-reference),
[Codex native registration](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/core/src/tools/spec_plan.rs),
[Claude tools](https://code.claude.com/docs/en/tools-reference) and
[Claude subagents](https://code.claude.com/docs/en/sub-agents).

OpenAI documents [hosted Codex search](https://learn.chatgpt.com/docs/web-search)
and its [Responses API actions](https://developers.openai.com/api/docs/guides/tools-web-search).
See the [Codex image tool destination](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/skills/src/assets/samples/imagegen/SKILL.md#L34-L41)
and [exec image-event mapping](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/exec/src/event_processor_with_jsonl_output.rs#L347-L352).

## App tool runs

Claude's `app_tools` route uses fresh ephemeral print mode with stream JSON
on stdin and stdout. The core starts the app MCP servers and registers each
as an `sdk` server. Claude reaches them through `mcp_message` requests on
the CLI control channel. The app supplies an exact tool allowlist per server. The optional native allowlist accepts
`Read`, `Grep` and `Glob` and defaults to empty.

The Claude route is available on macOS arm64, Linux x86-64 and Windows x64 and has the
same code on every platform. Elsewhere it returns `unsupported_setting` before launch until its
[live rows](evidence/tools-and-images.md#claude-app-tools) pass on that platform. Codex
has no app tools route.

| Request | Run inventory flag | Interactive inventory flag |
| --- | --- | --- |
| Named servers via `AppToolsServers` | `app_tools_multi_server`, available on macOS arm64, Linux x86-64 and Windows x64 | `app_tools_multi_server`, available on macOS arm64, Linux x86-64 and Windows x64 |
| App system prompt via `system_prompt` | `app_tools_system_prompt`, available on macOS arm64, Linux x86-64 and Windows x64 | `app_tools_system_prompt`, available on macOS arm64, Linux x86-64 and Windows x64 |

The base profile requires Claude Code 2.1.354 or newer on macOS and 2.1.353 or
newer on Linux and Windows. Both additions require 2.1.357 or newer. Every other OS and architecture
needs its own [live evidence](evidence/tools-and-images.md#claude-app-tools) per operation
first. Before opening the route, pass the flag in `selected` to
`feature_status` with `permissions="app_tools"` and `session="ephemeral"`.

The launch uses `--restricted`, strict MCP configuration, empty setting
sources and explicit settings for disabling hooks, connectors, fast mode
and auto memory. A Haiku spike on Claude Code 2.1.353 observed
`--safe-mode` suppressing the app server. The app launch omits that flag.
Managed (admin) settings, including managed hooks, apply as in the CLI and
run outside the relay. If the CLI reports that a managed setting blocks its
MCP launch, the run fails with `managed_mcp_conflict`,
`mcp_sideload_disabled` or `mcp_server_filtered`.

With `system_prompt`, the launch adds `--system-prompt-file` and the path of a
private temporary file. The CLI documents the flag, but its help names it only
in prose. The core therefore looks for the declared `--system-prompt` option.
A CLI without the file flag exits on the unknown option. Nothing at runtime
notices a CLI that accepts the flag and ignores it: Claude reports no system
prompt that the core could check. Only the
[live rows](evidence/tools-and-images.md#claude-app-tools) prove that the text takes effect.

The prompt waits for a completed MCP handshake through the core and a
connected `mcp_status` reply with the exact tool list for every server. The core also polls
during the turn. `system/init` supplies the full inventory and effective
mode. See the [permission boundary](session-contract.md#app-tools).

The core stops every app server and its process group when the run ends. If the
core itself is killed, the operating system decides what remains:

| Platform | After the core is killed |
| --- | --- |
| Windows | The job object ends the app server and its descendants. |
| Linux | The parent-death signal kills the app server. Its descendants can remain. |
| macOS | Nothing is killed. The app server sees its stdin close. A server that ignores EOF remains, and so can its descendants. |

Let the app server exit when stdin closes.

A killed core also leaves the private system prompt file in the temporary
directory. Only the worker account can read it.

## Run tool inventory

Claude `app_tools` runs report MCP inventory from `mcp_status` before the
prompt. Native tools become known at `system/init`. Other Claude runs
use the inventory in `system/init` for reporting only, just after the
prompt. The inventory includes only names, server status, provenance and
known tool lists.

Codex run adapters currently have no MCP inventory RPC. The SDK reports
inventory as unavailable for Codex and for Claude runs without usable
metadata. An observed empty inventory is represented by empty lists.

## Subscription usage guard

[11] The guard is available on fresh ephemeral restricted `prompt_only`
runs with Claude Code 2.1.357 or codex-cli 0.180.0 or newer. These windows
have live evidence:

| Provider | macOS | Linux | Windows |
| --- | --- | --- | --- |
| Claude | weekly | session, weekly | session, weekly |
| Codex | weekly | weekly | weekly |

The tested account did not report the other windows. If a provider reports
one, a run that requests it is refused.
[Policy for missing readings](session-contract.md#subscription-usage-guard)

Codex reads its quota in App Server just before `codex exec`. Claude reads
it in the process of the run and depends on an undocumented Claude record.
[What a reading proves](session-contract.md#subscription-usage-guard)
Configured, app-tools, persistent, resume and workspace-read routes and
image input are excluded. [Run usage](#run-usage) covers token accounting.
[Live witnesses](evidence/usage.md#subscription-usage-guard)

## Image input

[12] Claude accepts images on fresh ephemeral restricted `prompt_only`
runs with explicit `haiku`. This works on macOS, Linux and Windows with
Claude Code 2.1.357 or newer, while `haiku` resolves to `claude-haiku-5-5`.
The core sends the images first, in a message that starts no inference, and
sends the prompt only after Claude replayed every image unchanged. Images cannot be combined with the subscription
usage guard. The `image_generation` native tool has independent
qualification.

Codex accepts images on the same kind of run. This works on macOS, Linux and
Windows with codex-cli 0.180.0 or newer. The run uses a Codex App Server
with an isolated ephemeral thread. The core puts the images into the thread
without a turn, and starts the turn with the prompt only after Codex
reported that it recorded every image. Limits:

- Any model that Codex's own catalog lists with image input can be selected.
  Only `gpt-6-luna` is live-tested.
- In the live rows `gpt-6-luna` misread stills of 512x256 pixels, with
  `codex exec` as well. The cause is not known. That Codex kept the images is
  no proof of a right answer.
- Codex marks the two App Server features behind this route as experimental.
  If a release drops one, image runs are refused before the prompt is sent.
- The usage guard, chat, persistent, resumed and `user_cli` runs do not
  accept images.

[Codex image runs](session-contract.md#codex-image-runs)
[Live witnesses](evidence/tools-and-images.md#image-input-qualification)
