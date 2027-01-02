# Support table

Check which features have live evidence for each provider and OS.

## Feature support

| Sign | Meaning |
| --- | --- |
| ✅ | Supported on the named live-verified route |
| ⚠️ | Supported with coverage or behavior limits, see the linked reference or notes |
| ❌ | Refused before provider launch |
| Untested | Pending live verification |
| Gated | Implemented behind a qualification gate, refused until the live rows pass |
| No source | The provider offers no inventory source |

- Static SDK refusals raise `RunSettingError` for runs and `SessionError` for sessions.
- See the footnotes for coverage and limits.

| Feature | macOS Claude | macOS Codex | Linux Claude | Linux Codex | Windows Claude | Windows Codex |
| --- | --- | --- | --- | --- | --- | --- |
| [Discovery, compatibility and sign-in checks](discovery-and-versions.md#compatibility-checks) [1] | ⚠️ | ⚠️ | Untested | Untested | Untested | Untested |
| [Model catalog inventory](discovery-and-versions.md#model-catalog) | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| [Codex family selectors in configured runs](discovery-and-versions.md#model-catalog) | ❌ | ✅ | ❌ | ✅ | ❌ | ✅ |
| [Codex family selectors in restricted runs](discovery-and-versions.md#model-catalog) | ❌ | Untested | ❌ | Untested | ❌ | Untested |
| [Codex family selectors in chats](discovery-and-versions.md#model-catalog) | ❌ | Untested | ❌ | Untested | ❌ | Untested |
| [One-shot runs with live events](#provider-compatibility) [2] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Restricted `workspace_read` runs](discovery-and-versions.md#compatibility-checks) [2] | ⚠️ | ⚠️ | ❌ | ❌ | ❌ | ❌ |
| [Persistent interactive chat](chat-sessions.md#interactive-compatibility) | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| [Run resume by session ID](codex.md#codex) [3] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Interactive resume by session ID](chat-sessions.md#interactive-compatibility) | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| [Turns the CLI starts by itself](chat-events.md#turns-claude-starts-by-itself) (Codex starts none), fake-CLI coverage | ⚠️ | ❌ | ⚠️ | ❌ | ⚠️ | ❌ |
| [Context use and compaction events](chat-events.md#context-use-and-compaction) in chats, fake-CLI coverage | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [`compact()` and `context_window`](chat-events.md#compact-now) in chats, fake-CLI coverage | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [`compact()` of a restricted chat](requests.md#compact-a-restricted-chat), Claude on Windows with fake-CLI coverage only | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Ephemeral interactive chat](chat-sessions.md#interactive-compatibility) [4] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Clean run answer deltas (`answer_deltas=True`)](results-and-events.md#provider-delta-support) [5] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ❌ |
| [Configured ephemeral run and manual approvals](../guides/configured-runs.md) [9] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Configured native answer deltas](../maintain/configured-run-checks.md#native-delta-qualification) [9] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Configured `auto_deny`](auto-approve-scope.md#optional-approval-policies) [9] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Ephemeral interactive `ask` with `auto_deny`](../evidence/approvals.md#interactive-approval-policy-qualification) | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| [Configured `auto_approve`](auto-approve-scope.md#optional-approval-policies) [9] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Authentication source](host-auth.md#authentication-source) [13] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Claude sign-in with a link and a pasted code](../guides/sign-in.md#claude-sign-in-with-a-link-and-a-code), real code tested on Linux only | ⚠️ | ❌ | ✅ | ❌ | ⚠️ | ❌ |
| [Typed run usage](usage.md#provider-run-accounting) | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Interactive turn usage](../evidence/usage.md#interactive-turn-usage-qualification), persistent `ask` | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | Gated |
| [Interactive turn usage in Claude app tool sessions](../evidence/usage.md#interactive-turn-usage-qualification) | ⚠️ | ❌ | ⚠️ | ❌ | ⚠️ | ❌ |
| [Claude app tools](app-tool-support.md#app-tool-runs), macOS arm64, Linux x86-64 and Windows x64 | ⚠️ | ❌ | ⚠️ | ❌ | ⚠️ | ❌ |
| [Claude app tool sessions](app-tool-sessions.md#app-tools-in-interactive-sessions), macOS arm64, Linux x86-64 and Windows x64 | ⚠️ | ❌ | ⚠️ | ❌ | ⚠️ | ❌ |
| [Typed run tool inventory](app-tool-support.md#run-tool-inventory), Linux on x86-64 | Untested | No source | ⚠️ | No source | Untested | No source |
| [Pre-terminal run usage](usage.md#provider-run-accounting) | Untested | ⚠️ | Untested | ⚠️ | Untested | ⚠️ |
| [Subscription usage guard](usage-guard.md#provider-guard-support) [11] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Image input](images.md#provider-image-support) [12] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Codex image generation](native-tools.md#codex-image-generation) [14] | ❌ | ⚠️ | ❌ | ⚠️ | ❌ | ⚠️ |
| [CLI update check and update](installers.md#check-and-update-a-cli), official installs ([library runs](../evidence/accounts.md#library-runs)) | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Delete and archive a chat](delete-chats.md), Windows Codex with no fake-CLI run | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Self test](self-test.md), fake-CLI and one live run per provider | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Native run turn limit](usage.md#provider-turn-limit-support) | ⚠️ | ❌ | ❌ | ❌ | ❌ | ❌ |
| [Structured output in fresh ephemeral runs](structured-output.md#provider-schema-support) [6] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Structured output in persistent and resumed runs](structured-output.md#provider-schema-support) [6] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Task reports](reports.md#provider-report-support) [6] | ⚠️ | ⚠️ | ❌ | ⚠️ | ❌ | ⚠️ |
| [SDK to native CLI and back](chat-sessions.md#interactive-compatibility) [7] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Interactive `ask`, `accept_edits`, `plan`](chat-sessions.md#interactive-compatibility) | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| [Interactive `auto_review`](chat-sessions.md#interactive-compatibility) [8] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |
| [Interactive `full_access`](chat-sessions.md#interactive-compatibility) [8] | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ | ⚠️ |

## Coverage notes

- **[1]** Discovery paths exist on all three platforms. These docs record live
   discovery and account checks on macOS; Linux and Windows inference
   receipts do not separately establish every discovery path or inventory check.
- **[2]** The one-shot row covers restricted `prompt_only` runs.
   - Both providers refuse `workspace_read` on Linux and Windows with
     `unsupported_setting` ("Workspace reads require macOS.").
   - Events may be complete answer snapshots.
   - Linux live evidence is x64; Windows live evidence is Windows 11.
   - See [schemas](structured-output.md#provider-schema-support),
     [reports](reports.md#provider-report-support) and
     [deltas](results-and-events.md#provider-delta-support) for those workflow checks.
- **[3]** The [Claude adapter](claude.md#claude-code) and [Codex adapter](codex.md#codex)
   describe restricted resume.
   - Claude's Linux and Windows resume evidence is in [answer
     deltas](results-and-events.md#provider-delta-support); Codex's is in the [schema
     qualification](../evidence/output.md#persistent-and-resumed-structured-output),
     which includes a plain `prompt_only` resume.
   - Interactive resume is a separate row.
- **[4]** Claude Code 2.1.346+ or Codex CLI 0.177.4+, stable versions only.
- **[5]** Claude: fresh ephemeral, fresh persistent and resume with `prompt_only` on all three
   OSes, plus `workspace_read` on macOS.
   - Codex: `prompt_only` on macOS and Linux with Codex CLI 0.180.0 or newer, on the
     [isolated thread](results-and-events.md#restricted-codex-runs); `workspace_read` is
     refused.
   - Interactive Codex chat has its own delta events; the run selector does not govern
     chat.
- **[6]** Verified schemas and Codex reports cover fresh ephemeral `prompt_only`.
   - Both providers also support schemas on fresh persistent and resumed `prompt_only`
     runs on macOS, Linux x64 and Windows 11.
   - Claude reports are supported on all three `prompt_only` routes on macOS and await
     evidence on Linux and Windows.
   - Schema, report and explicit delta selectors cannot be combined.
   - Check mode eligibility with
     [feature_status](feature-checks.md#static-run-feature-checks).
- **[7]** On macOS, Claude TUI handoff passed with a pre-trusted workspace.
   - The Codex `0.177.0` TUI rerun was inconclusive.
   - Handoff via `codex exec resume` passed.
   - Claude used the TUI on Linux, accepting the trust prompt before continuing.
   - Windows Claude used print-mode resume (`claude -p --resume`), not the TUI.
   - Linux and Windows Codex used `codex exec resume`, not the TUI.
   - The Linux and Windows checks provide no untrusted-workspace evidence.
   - Close one writer before opening the other, using the same account, workspace and
     native store.
   - [Linux and Windows
     evidence](../evidence/interactive.md#interactive-rows-on-linux-and-windows-2026-12-18)
     and [macOS evidence](../evidence/interactive.md#interactive-release-evidence)
- **[8]** The library adds no isolation.
   - Claude maps these modes to `auto` and `bypassPermissions`.
   - Codex `auto_review` uses its `workspace-write` sandbox; `full_access` disables its
     sandbox.
   - [Mode evidence](../evidence/interactive.md#interactive-release-evidence)
- **[9]** Configured runs use `permissions="user_cli"`, `session="ephemeral"` and explicit
   workspace consent.
   - Codex requires existing native workspace trust.
   - Claude auto-approve applies to eligible workspace `Read`, `Write` and `Edit`
     requests, Codex auto-approve to patches that only add or edit workspace files.
   - Both policies refuse change requests below `.git`, `.agents`, `.codex`, `.aws` or
     `.claude`.
   - Actions allowed without a card fall outside the policy.

- **[11]** Guarded runs require fresh ephemeral restricted `prompt_only`, with qualified quota windows. See [minimum versions and windows](usage-guard.md#provider-guard-support).
- **[12]** Images require fresh ephemeral restricted `prompt_only` without the usage guard. Claude accepts CLI model selectors. Codex requires a model listed with image input. [Provider limits](images.md#provider-image-support)
- **[13]** Subscription evidence depends on the route. Claude chat reports `None`; API-key reporting has fake-CLI coverage only. [Authentication source coverage](host-auth.md#authentication-source)
- **[14]** Generation requires a fresh ephemeral restricted `prompt_only` run and codex-cli 0.180.0 or newer. [Template images](native-tools.md#template-images) have their own live runs. [Limits and evidence](native-tools.md#codex-image-generation)

## Provider compatibility

- The adapters use the official binaries installed on the worker.
- This table records live restricted-run checks through the Python API and the core on
  macOS 27.2 on 2026-12-08.
- Both CLIs used their existing signed-in accounts and synthetic inputs.
- See [interactive
  compatibility](chat-sessions.md#interactive-compatibility) for chat.

| Provider | Tested CLI version | Model and effort requested | Verified profiles | Answer events |
| --- | --- | --- | --- | --- |
| Codex | `0.174.0` | `gpt-6-luna`, `low` | `prompt_only`, `workspace_read` | Completed snapshots |
| Claude Code | `2.1.339` | `haiku`, `low` | `prompt_only`, `workspace_read` | Text deltas and completed snapshots |
