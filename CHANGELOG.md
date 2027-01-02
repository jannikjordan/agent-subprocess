# Changelog

## 0.32.0

<!-- Generated from changes/ -->

### Upgrade notes

- Before the first `delete_chat()`, update all apps of one user: older versions ignore the record of an unfinished delete.

### Added

- **Chats:** `delete_chat()` and `archive_chat()` work for Codex and Claude Code, and `self_test()` deletes its own chat. [Guide](docs/reference/delete-chats.md)

### Fixed

- **Sessions:** a failed Claude session reports its first error, even when a later clean-up step fails too.

## 0.31.0

<!-- Generated from changes/ -->

### Upgrade notes

- Expect the next message to wait for running sub-agents after `answer_unassigned`. The session drains if one runs on for 30 s.
- No changes needed in consuming projects.
- No changes needed in consuming projects.

### Added

- **Codex compact():** `compact("codex", ...)` shortens a restricted chat. [Compact](docs/reference/requests.md#compact-a-restricted-chat)
- **Live Codex text:** `prompt_only` runs take `answer_deltas=True`. [Details](docs/reference/results-and-events.md#restricted-codex-runs)

### Fixed

- **Claude turns:** A turn the library gives up now stops like one you interrupt, sub-agents too: nothing more is approved.
- **Sessions:** close() after a failure now raises the reason the session ended, whatever the timing.
- **Local calls only:** Claude discovery now reports the mode's refusal, not another CLI's error.
- **Workspace trust:** A flag that is no boolean now names the fault instead of a transport error.

## 0.30.0

<!-- Generated from changes/ -->

### Upgrade notes

- No changes needed in consuming projects.

### Added

- **Self test:** `self_test()` shows which features work here, with a known prompt count. [Self test](docs/reference/self-test.md)

## 0.29.0

<!-- Generated from changes/ -->

### Upgrade notes

- No changes needed in consuming projects.

### Added

- **Codex updates with local calls only:** `check_cli_update("codex")` and `update_cli("codex")` work. [Updates](docs/reference/local-only.md#updates)

## 0.28.0

<!-- Generated from changes/ -->

### Upgrade notes

- Update a core that you build or ship yourself together with the SDK. An older core is refused.
- Read `check.status` after `update_cli`. An unusable new version is now `updated` with `unfit`, and `after` can be `None`.
- Move `.env` out of the Codex account folder where you use local calls only. Codex is refused otherwise.
- Retry `auth_busy` from `update_cli` and sign-ins with local calls only. No other change is needed to update in the mode.

### Added

- **Updates:** `update_cli` says in `check` whether the new version starts and fits. [Check](docs/reference/installers.md#check-of-the-new-version)
- **Sign-in with local calls only:** Claude's `gui` and `terminal` sign-ins work with the mode on, beside sign-in by code. [Sign-in](docs/reference/local-only.md#sign-in)
- **Updates with local calls only:** Your update channel and minimum version still apply.
- **Updates with local calls only:** `DISABLE_UPDATES` still counts, and the check says so.
- **Updates with local calls only:** `check_cli_update` and `update_cli` work for Claude. [Updates](docs/reference/local-only.md#updates)
- **Codex update check with local calls only:** `check_cli_update("codex")` works; `update_cli("codex")` stays refused. [Updates](docs/reference/local-only.md#updates)

### Fixed

- **Local calls only:** A `.env` in the Codex account folder now refuses every Codex start.

## 0.27.0

<!-- Generated from changes/ -->

### Upgrade notes

- No changes needed in consuming projects.

### Added

- **Compact:** `client.compact()` shortens a restricted Claude chat. [Guide](docs/reference/requests.md#compact-a-restricted-chat)

## 0.26.0

<!-- Generated from changes/ -->

### Upgrade notes

- Expect Codex runs and account calls to start with `local_only`, where they were refused before. Nothing else changes.

### Added

- **Local calls only:** Codex now offers `prompt_only` text runs with resume and `output_schema`, and its account calls. [Guide](docs/reference/local-only.md)

## 0.25.0

<!-- Generated from changes/ -->

### Upgrade notes

- Handle `auth_mismatch`, `credentials_refused` and `credit_exhausted` if you pass `ApiKeyAuth`.

### Added

- **API key:** Claude `prompt_only` runs take your own [API key](docs/reference/api-key.md).

## 0.24.0

<!-- Generated from changes/ -->

### Upgrade notes

- Handle the new codes `local_only_refused`, `local_only_required`, `policy_invalid` and installer reason `local_only`. A host policy causes them.

### Added

- **Local calls only:** `Client(local_only=True)` or a host policy keeps every call local. [Guide](docs/reference/local-only.md)

### Fixed

- **App tools sessions:** a session that fails to start no longer leaves its profile folder in the temporary directory.

### Maintenance

- **Release:** main returns to dev as a tested merge without a sync PR or review request.

## 0.23.0

<!-- Generated from changes/ -->

### Upgrade notes

- No changes needed in consuming projects.

### Added

- **Account status:** shows when a Claude plan sign-in ends and, on request, the account address. [Guide](docs/guides/sign-in.md)

## 0.22.1

<!-- Generated from changes/ -->

### Upgrade notes

- No changes needed in consuming projects.

### Fixed

- **Sub-agents:** A stop no longer repeats or loses the `agent_limit` notice.
- **Claude:** A stop right at the start of a later turn now stops it.
- **Chats:** On Windows with Python 3.11 or 3.12, a chat could stay open after the app had stopped reading. It now ends with an error.

## 0.22.0

<!-- Generated from changes/ -->

### Upgrade notes

- Check `CLAUDE_CONFIG_DIR` and `CODEX_HOME`: runs now use that account, not the default one.
- Create the `CODEX_HOME` folder before a call. Restricted runs now fail with `unsupported_setting` without it.
- In restricted runs with a folder set, handle `auth_check_failed` (CLI reports none) and `core_error` (reports another).
- Expect the usage guard to read `.claude.json` inside `CLAUDE_CONFIG_DIR`, not in the home folder.
- Open a new Claude chat if `/clear` ends one with `unsupported_setting`, after more than 4,096 task runs.
- Update a separately installed core too. A 0.21 core ignores the folder in restricted runs and app tools.

### Fixed

- **Accounts:** Every call uses the `CLAUDE_CONFIG_DIR` or `CODEX_HOME` folder you set. [Guide](docs/guides/sign-in.md#which-account-folder-counts)
- **Claude chats:** A late result of an old background shell ends its turn as interrupted.
- **Claude chats:** The first tool call of a named app server no longer ends the chat with `core_error`.

## 0.21.0

<!-- Generated from changes/ -->

### Upgrade notes

- A chat now also yields `ContextUpdate` and `CompactionUpdate`. Skip event kinds that your app does not handle.
- Update a separately installed core together with the SDK. A 0.20 core is refused.

### Added

- **Chats:** `compact()` asks the CLI to shorten the context now. [Guide](docs/reference/chat-events.md#compact-now)
- **Chats:** `ContextUpdate` shows how full a chat is, `CompactionUpdate` when the CLI compacts it. [Guide](docs/reference/chat-events.md)
- **Chats:** `context_window` sets the window size the CLI works with. [Guide](docs/reference/chat-events.md#context-window)

### Fixed

- **Sub-agents:** Limits broken by joined trees are reported during an interrupt or close too.
- **Sub-agents:** Moved tasks and approvals keep the turn they are shown with.

### Maintenance

- **Docs:** Sign-in status is now part of host auth, and approval policies are part of the approval scope page.
- **Tests:** Core tests no longer fail when a busy machine stalls for a few seconds.

## 0.20.0

<!-- Generated from changes/ -->

### Upgrade notes

- Use an allowed effort in configured runs. Limits on `haiku` and `claude-3-5-haiku-...` IDs now cover both.
- Update a separately installed core together with the SDK. A 0.19 core is refused.
- Read sign-in events while the sign-in runs. Unread challenges are now dropped once it ends.

### Added

- **Claude sign-in:** `method="code"` signs in with a link and a pasted code. `auth_code_rejected` means Claude refused the code. [Guide](docs/guides/sign-in.md)

### Fixed

- **Claude effort limits:** a limit on one model no longer refuses the new short name of an unrelated one.
- **New Claude models:** suffixes of 1-16 ASCII letters or digits in brackets, such as `[2m]`, work. [Guide](docs/guides/model-catalog.md)
- **Models:** reading Claude usage and the Claude model list no longer names `haiku` or an effort. Neither read sends a prompt.

## 0.19.0

<!-- Generated from changes/ -->

### Upgrade notes

- Set `model_literal=True` in Codex chats whose model ID is one plain lowercase word. Such a word is a short name now.
- Pass a mapping to `Client(executables=...)`. A truthy value without usable `.items()` raises `ValueError`.
- Call `feature_status` outside an event loop. It can now start the core and block for a moment.
- Replace `ModelInfo.model` with `id`, and `aliases` with `family` and `is_latest`. [Table](docs/guides/model-catalog.md#upgrade-from-018)
- Read stored model lists again. A pickled `ModelInfo` from 0.18 loads with `family` as `None`.
- List providers again instead of loading a `ProviderInfo` pickled by 0.18. It no longer carries what `feature_status` needs.
- Match `TurnFinished` by `turn_id`, not by order. Chats can contain turns your app did not send.
- Update the core together with the SDK. An older core now ends every operation with one `core_error` and receives no request.
- Handle `session_busy` for `user_cli` runs. It was reported as `core_error` without a resume.
- Handle `invalid_request` for a `/` command that Claude refuses. Put a word before the slash to send it as text.
- Handle `provider_error` in Claude chats when an answer cannot be assigned. With `provider_turns`, its reason is `answer_unassigned`.
- Set the app's `SystemDrive` to the Windows drive for Codex `user_cli` runs, or they fail with `unsupported_setting`.

### Added

- **Codex short names:** `sol` or `luna` now work in chats and restricted runs. [Guide](docs/guides/model-catalog.md)
- **Chats:** `SessionRequest.sub_agents` shows sub-agents' work within limits, ending with `AgentsFinished`, or switches them off.

### Fixed

- **Claude sign-in:** The browser method now says to use `gui` or `terminal` instead.
- **Claude `/clear`:** background sub-agents of the old session are now stopped, not left running.
- **Claude chats:** `/clear` no longer ends the chat. It goes on in a new native session, whose ID a new `SessionState` reports.
- **Windows:** CLI processes get the Windows drive as `SystemDrive`, not the app's value.
- **Status:** a failed inventory cleanup no longer reports run, chat or sign-in features as available.
- **Chats:** An answer Claude writes by itself after background work now arrives as its own turn. It no longer ends your turn or mixes up answers.
- **Python:** `Client(executables=...)` raises `ValueError` for a truthy value without usable `.items()`.
- **Python:** requests are read once; no core outlives a closed loop or cancelled refusal.
- **Python:** A run sends a `str` subclass as its characters and reads a launcher once, so what the core checks is what runs.
- **Sessions:** a busy native session ends a configured run with `session_busy`.
- **Claude:** a prompt it refuses as a command fails with `invalid_request`, not as an answer.
- **Images:** reading a path on Windows no longer blocks other programs writing into its folders.
- **Workspace trust:** A refused path, dry run or preview token now shows its own reason and message.

### Changed

- **Model list:** Claude has no `default` entry now; `is_default` marks that model if the CLI names it. [Guide](docs/guides/model-catalog.md)
- **Model list:** Both providers list each model once, with `family`, `is_latest` and `is_default`.
- **Chats:** `TurnStarted.command_id` can be `None` and `TurnFinished.follows_turn_id` is new.
- **Python:** the core decides whether a chat is allowed and which decision an approval policy sends.
- **Python:** the core decides whether a run is allowed; `client.start` returns after its answer. [Lifecycle](docs/reference/run-lifecycle.md)
- **Python:** building a `Session` directly now waits for one short core check before it returns.
- **Status:** After a failed listing, `feature_status` gives its reason, in the same rows as an answered question.
- **Status:** `feature_status` shows the core's answer; a question with `selected` starts the core once.
- **Sign-in:** A core result that contradicts itself, such as a failed one naming a timeout, is now refused.

### Maintenance

- **CI:** the parallel Python tests no longer crash on macOS when only ended processes are left.
- **Rust core:** The Codex and Claude Code adapters are split into small files by job.
- **Chats:** the core checks them before any CLI starts and names the policy decision when asked.
- **Rust core:** File checks, sign-in setup and installer steps each share one implementation.
- **Rust core:** Long files and functions are split by job, repeated failures have one constructor, and unneeded lint allows are gone.
- **Rust core:** Runs and the provider list are split into small files, and a prompt is sent only with the results of its checks.
- **Rust core:** The chat session driver is split by job, and a configured run is an explicit mode.
- **Settings:** the core can tell whether a run is allowed before any provider CLI starts.
- **Core:** Sign-in, status and logout results carry the sentences the Python SDK shows.
- **Status:** the core answers chat and legacy status too; an inventory can carry the default answers.
- **Status:** the core can answer which run and sign-in features a provider entry allows.
- **Core:** Refused workspace trust arguments carry the Python SDK's sentences.
- **Test fakes:** the scripted CLI and core stand-ins are split into one file per job.
- **Tests:** two tests no longer fail when parallel load delays a pipe or a Windows file release.
- **SDKs:** the generator describes protocol frames without a language, with every constraint of the schemas, and also writes the C# tables.
- **CI:** the Python test modules run side by side.
- **Cleanup:** descendants and the console end with a dropped run. Apps notice no change.
- **Python SDK:** the frame tables, codes and opt-in maps come from the protocol schemas.
- **Core:** Python shows sign-in, install, update and trust answers as the core sends them.
- **Settings:** a recording of the Python answers for every setting guards the move into the core.
- **SDKs:** check for provider and capability decisions that belong in the core.

## 0.18.0

<!-- Generated from changes/ -->

### Upgrade notes

- Set `AGENT_SUBPROCESS_CORE_INHERIT_TERMINAL=1` for terminal sign-in and auth inventories if you start the core without an SDK. [Details](docs/protocol/transport.md#keep-the-terminal-for-sign-in)
- Create stored pickles of `SessionError` and `WorkspaceTrustError` again. Those from older releases still fail to load.
- Use `#subdirectory=src/sdks/python` and build the core from `src/core` when you install from Git. The old folders are gone.

### Fixed

- **Errors:** New pickles and copies of `SessionError` and `WorkspaceTrustError` can be loaded again.

### Changed

- **Core:** Started as a plain child on macOS and Linux, it leaves the host's terminal, except for terminal sign-in and auth inventories. (#269)

### Maintenance

- **Repository:** Clean code rules and a size check for Python and Rust guard later changes.
- **Rust core:** The source files are sorted into folders by topic.
- **Rust core:** Starting and ending child processes has one shared home in smaller files.
- **Rust core:** The wire protocol is split into small files with one reader for request fields.
- **Rust core:** The code for provider launches and event decoding is split into small files.
- **Repository:** Source, tests, examples and docs moved into new folders. Installed wheels work as before.

## 0.17.0

<!-- Generated from changes/ -->

### Upgrade notes

- Use a configured run or chat if a Codex job needs sub-agents. Restricted runs no longer offer them.
- Handle `image_generation_failed` and `quota_exceeded` (reason `image_limit`) if you request `image_generation`.
- Drop a `None` `agent_id` when you write approval events as protocol JSON. The schema rejects null.
- Update a separately installed core with the SDK. `image_generation` and sub-agent approvals need both.
- Expect `idle_close_seconds` to count only while no sub-agent runs.
- Expect `interrupt` to take longer in chats with sub-agents. It waits up to 30 seconds for them to end.
- Expect a mode change to stop running sub-agents before the CLI restarts.
- Accept `t0` as `turn_id` of a sub-agent's approval. It means that no turn is known.
- Answer sub-agent approvals, also after `TurnFinished`, or set `approval_timeout_seconds`.

### Added

- **Codex images:** `RunError.resets_at` says when an image limit ends, if Codex reports it. [Details](docs/reference/errors.md)
- **Codex images:** `image_generation` turns a prompt into PNG files. It also takes `images` as templates. [Guide](docs/reference/native-tools.md#codex-image-generation)

### Fixed

- **Codex:** restricted runs no longer offer sub-agent tools.
- **Sub-agents:** chats show their approval requests, and `interrupt` stops them. [Details](docs/reference/chat-events.md#sub-agents)

## 0.16.0

<!-- Generated from changes/ -->

### Upgrade notes

- Remove your own check that limits Claude images to Haiku. The model choice alone no longer causes `unsupported_input`.
- Run installs and updates one after another. A second one for the same account returns `installer_busy`.
- Handle `update_check_failed` if you call `check_cli_update`. It means the available version could not be read.
- Pass `deadline_seconds=120` to `install_cli` to keep its old default; it is now 600 seconds.
- Offer `install_cli` on Windows when its `InstallerAvailability.available` is true. [Details](docs/reference/installers.md#windows-installers)
- Allow the two new Windows `source` URLs if your app checks `InstallerAvailability.source`. [Details](docs/reference/installers.md#windows-installers)
- Update the Python SDK and a separately installed core together to use `check_cli_update` and `update_cli`.

### Added

- **Windows install:** `install_cli` runs the official Claude Code and Codex installers. [Details](docs/reference/installers.md#windows-installers)
- **CLI updates:** `check_cli_update` and `update_cli` cover official installs on macOS, Linux and Windows. [Details](docs/reference/installers.md#check-and-update-a-cli)

### Changed

- **Images:** Claude image runs accept all model selectors supported by Claude Code. [Guide](docs/guides/images.md)

## 0.15.1

<!-- Generated from changes/ -->

### Upgrade notes

- No changes needed in consuming projects.

### Fixed

- **Codex:** Configured runs allow more time for clean shutdown on busy hosts.

## 0.15.0

<!-- Generated from changes/ -->

### Upgrade notes

- Update the Python SDK and a separately installed core together, and check the `auto_approve` feature before you offer it for Codex. Remove code that expects Codex `auto_approve` to raise `RunSettingError`. Requests for shell commands, deletes and moves are still refused, so keep the manual route for runs that need them.
- No code changes needed for configured Codex runs on Linux. A stopped run can leave empty `.git`, `.codex`, `.agents` and `.aws` folders in the workspace. To clean up, wait until no Codex run is active there and use `rmdir`, which removes only empty folders; do not use `rm -r`. (#338)

### Added

- Codex configured runs support `approval_policy="auto_approve"` for new files and edits inside the workspace. Every other approval request is refused. A refused shell command or patch does not end the run. (#173)

### Fixed

- Claude `auto_approve` in configured runs no longer lets `Write` create a file whose name differs only in spelling, such as letter case, from an absent configuration file that the run was checked against. (#173)
- Configured Codex runs on Linux no longer fail with "configuration changed" when Codex's own sandbox briefly creates empty `.git` and `.codex` folders in the workspace. Real configuration changes still stop the run. (#338)

### Changed

- For configured Codex runs, `feature_status()` now reports `auto_approve` as available on macOS, Linux and Windows. (#173)

## 0.14.1

<!-- Generated from changes/ -->

### Upgrade notes

- No code changes needed for Codex file changes. Update before you install codex-cli 0.181: with an older version of this library, its file changes can only be declined.
- If a configured Claude run with `approval_policy="auto_approve"` must change files below `.git`, `.agents`, `.codex`, `.aws` or `.claude`, omit `approval_policy` and answer the cards with `events()` and `reply()`; the policy now refuses these changes and the run goes on without them.

### Fixed

- Codex file changes can be accepted again with codex-cli 0.181, which adds `pathUri` to every change and `movePathUri` to updates. Chat sessions show their tool events again. A location that names another environment or another file still offers only refusal. (#333)
- Claude `auto_approve` in configured runs no longer grants `Write` and `Edit` below `.git`, `.agents`, `.codex`, `.aws` or `.claude` in the workspace. `Read` is unchanged. (#335)

## 0.14.0

<!-- Generated from changes/ -->

### Upgrade notes

- No changes needed in consuming projects, unless an app relies on Codex images being refused with `unsupported_input`: these runs now start. To use them, pass the same `images` argument as for Claude, with a Codex model or none, and first check that the `image_input` entry of `feature_status(operation="run")` is available on the `ProviderInfo` from `list_providers(operation="run")`.
- No changes needed in consuming projects, unless an app handles `app_server_lost`: a missing MCP status reply from Claude now has the reason `app_mcp_timeout`, with the same code `provider_error`.

### Added

- Codex accepts PNG and JPEG images on macOS, Linux and Windows with codex-cli 0.180.0 or newer, in fresh ephemeral restricted `prompt_only` runs. It gets the prompt only after it confirmed every image. (#276)

### Fixed

- Claude `app_tools` runs and sessions report a missing MCP status reply from Claude as `app_mcp_timeout`, no longer as `app_server_lost`. (#320)

## 0.13.1

<!-- Generated from changes/ -->

### Upgrade notes

- No changes needed in consuming projects. An app that splits long `app_tools` calls only to stay below 30 seconds can stop doing so.

### Fixed

- Claude `app_tools` calls that take 30 seconds or longer no longer end the run or session with `permission_denied`. (#324)

### Maintenance

- Release notes open with upgrade notes for consuming projects, and a release cannot be cut without them.

## 0.13.0

<!-- Generated from changes/ -->

### Upgrade notes

- **App tools runs:** remove `host_policy_attested` from `RunRequest`. The argument no longer exists, and Python raises `TypeError` if you still pass it. A supervisor is no longer needed.
- **Chats with `user_cli`:** nothing changes if you already pass `workspace_trusted=True`. Without it, `open_session` now raises `RunSettingError` right away instead of reporting the error on the event stream. If you handle that case, catch the error around `open_session`.
- No other changes are needed in consuming projects.

### Added

- Fresh ephemeral `ask` chats can refuse every forwarded approval automatically with `auto_deny`, for Claude and Codex on macOS, Linux and Windows. [Session approval policies](docs/session-contract.md#optional-approval-policies)
- Claude app-only sessions run a chat with only the tools of the app, on macOS arm64, Linux x86-64 and Windows x64, and report app calls as typed session events. [App-only sessions](docs/session-contract.md#app-tools-in-interactive-sessions)
- Claude app-only runs and sessions accept several named app servers and an app supplied `system_prompt`, on macOS arm64, Linux x86-64 and Windows x64 with Claude Code 2.1.357 or newer. Call events name their server. [App tools](docs/session-contract.md#app-tools)
- Provider inventory and the results of runs and sessions report `auth_source`: a subscription or an API key. Claude chat reports none. [Authentication source](docs/providers.md#authentication-source)
- `TurnFinished` reports typed token usage for persistent `ask` chats, for Claude on macOS, Linux and Windows and for Codex on macOS and Linux, and for Claude app-only sessions. [Interactive turn usage](docs/session-contract.md#interactive-turn-usage)
- Restricted ephemeral Claude Haiku runs accept PNG and JPEG images on macOS, Linux and Windows. The prompt is sent only after Claude accepted every image unchanged. [Image input](docs/integration.md#attach-an-image)
- The SDK installs and updates the official Codex and Claude Code CLIs on macOS arm64. [CLI installation](docs/integration.md#install-the-provider-cli)
- Configured ephemeral Claude runs report typed `run_usage` on macOS, Linux and Windows. [Run usage](docs/providers.md#run-usage)
- The subscription usage guard (`max_used_percent`) works for restricted Codex and Claude runs. It refuses a run before inference when a limit is above your threshold or the reading cannot be trusted. [Usage guard](docs/integration.md#guard-a-subscription-run)

### Fixed

- Fix slow Codex account checks and inventory on hosts with many saved sessions. The check no longer makes Codex index them again. It now opens Codex's own databases, as a normal `codex` start does.

### Changed

- `SessionRequest.workspace_trusted` now defaults to `False`. `user_cli` sessions still need `workspace_trusted=True`; without it, `open_session` now raises `RunSettingError` before launch instead of ending the event stream with an error. (#277)
- Claude `app_tools` runs no longer need a supervisor: the core starts the app server itself and forwards only allowed calls, on macOS arm64, Linux x86-64 and Windows x64. `RunRequest.host_policy_attested` is removed, so drop the argument. The core refuses requests from older SDKs that still send it. [App tool runs](docs/session-contract.md#app-tools)
- Document `run_id` as the correlation ID of every run event, and which routes stream answer deltas or only snapshots.

### Maintenance

- Bot release pull requests get their required check as a commit status, and a release syncs to dev by fast-forward when its tree is already tested.
- Debug builds of the core no longer overflow the 1 MiB main thread stack of Windows during configured runs.

## 0.12.0

<!-- Generated from changes/ -->

### Added

- One-shot runs expose typed `RunUsage` and terminal summaries on supported cores. SDK request tags follow events, approval receipts, and results. (#250) [Run usage and tags](docs/session-contract.md#run-usage-and-tags)
- Added an opt-in subscription usage guard and typed quota readings. Guarded routes remain unavailable until live qualification for the provider and platform. (#251) [Subscription usage guard](docs/session-contract.md#subscription-usage-guard)
- Added immutable PNG and JPEG attachments to Python prompts and image input negotiation. Claude routes stay unavailable until live qualification. Codex returns `unsupported_input` before CLI discovery. (#252) [Image input](docs/session-contract.md#image-input)
- Claude `app_tools` checks exact MCP inventory before prompting and supervisor generation before prompts or success. It emits typed app calls and stays disabled until live qualification. (#253) [App tool runs](docs/providers.md#app-tool-runs)
- Claude reports typed tool and MCP inventory when available: `app_tools` reports MCP inventory before prompting, other routes at init. Codex reports unavailable. (#268) [Tool inventory](docs/session-contract.md#tool-inventory)
- Qualified macOS Codex terminal usage for fresh restricted prompt runs and pre-terminal usage for configured ephemeral runs. [Run usage evidence](docs/verification.md#run-usage-qualification)
- macOS Claude terminal usage is qualified for default `prompt_only` fresh and resumed runs and fresh ephemeral `workspace_read`. (#275) [Run usage evidence](docs/verification.md#run-usage-qualification)
- Prepare persistent and resumed structured runs for both providers with per-invocation output validation and live qualification gates.
- Add CLI model inventories and Codex family selectors for configured runs.
- Add Linux x64 support for structured output on fresh persistent and resumed Claude `prompt_only` runs and pre-terminal usage on configured Codex runs.
- Qualify terminal run usage on Linux for fresh Claude and Codex prompt runs and Claude prompt resume.
- On macOS, fresh persistent and resumed `prompt_only` runs support structured output with Claude and Codex. Claude task reports are available for fresh ephemeral, fresh persistent and resumed `prompt_only` runs. [Structured output evidence](docs/verification.md#persistent-and-resumed-structured-output) and [task report evidence](docs/verification.md#claude-task-report-qualification).
- Qualify persistent and resumed `prompt_only` structured output with both providers on Windows and with Codex on Linux. On Windows, qualify run usage for fresh and resumed Claude prompt runs and fresh Codex prompt runs, and Codex pre-terminal usage in configured runs. Verify the model catalog inventory and Codex family selectors in configured runs on macOS, Linux and Windows. [Schema](docs/verification.md#persistent-and-resumed-structured-output), [usage](docs/verification.md#run-usage-qualification) and [model catalog](docs/verification.md#model-catalog-qualification) evidence
- Added opt-in `max_turns` and typed cutoff results. Fresh ephemeral Claude `workspace_read` runs on macOS are qualified; other routes refuse it. (#250) [Native turn limit](docs/session-contract.md#native-turn-limit)

### Fixed

- Claude's task-report instruction includes a concrete example and asks for delivery at the milestone. Only current-invocation reports count toward qualification.
- Late Codex App Server usage updates clear omitted token counts in usage events and terminal summaries. (#265)
- Claude's capped runs reconcile duplicate answer records.
- Configured Codex requires timely proof of clean shutdown and responds to cancellation during close. Debug builds on macOS and Linux can record close timing while retaining process containment.
- Require version-neutral PRs to record changelog updates in fragments and preserve CHANGELOG.md apart from CRLF normalization.
- Preserve Claude usage guard sign-in and subscription errors when probe cleanup is delayed.
- Claude waits for attestation before writing the prompt when `system/init` arrives early. [Session contract](docs/session-contract.md#workspace-and-modes)
- Allow Claude Code turn-limit qualification when print help omits the native `--max-turns` option.
- Claude's native turn limit accepts the CLI's extra reported turn at a confirmed cutoff and uses the library's existing input range.
- Run usage discovery returns `unsupported_setting` for routes without a matching qualification receipt. Counts can still arrive when available. [Run usage](docs/providers.md#run-usage)

### Changed

- Codex `RunRequest.model` values made only of lowercase letters, such as `luna`, are now family selectors. Restricted runs refuse them with `model_catalog_unavailable`; pass a full model ID or set `model_literal=True`. Runs can also emit `usage` and `tool_inventory` events without an opt-in, so ignore event kinds you do not handle. [Model selectors](docs/integration.md#model-catalog-and-family-selectors)

### Maintenance

- Dev and test builds use line-table debug info and no incremental compilation, which shrinks local build output.
- Release notes use per-PR changelog fragments.

## 0.11.0

Released 2026-12-20.

### Added

- Claude GUI sign-in now works in macOS Aqua sessions. If the desktop check fails, inventory reports `desktop_unavailable` and sign-in returns `auth_terminal_required` before launch. Live macOS checks covered success, cancellation and SSH refusal. (#247) [Claude GUI sign-in](docs/verification.md#claude-gui-sign-in)

### Changes for consuming projects

- Apps running in a macOS desktop session can offer Claude GUI sign-in. Check `ProviderInfo.feature_status(operation="auth")` for `gui_sign_in` before offering it. On macOS, `install_cli()` reports `manual_install` by default and `update_override` for an explicit executable override. [Provider setup](docs/integration.md#sign-in-to-the-provider-cli)

### Verification

- Codex device sign-in from a GUI host passed live checks for success and timeout on Linux. [Authentication verification](docs/verification.md#host-authentication-qualification)

### Maintenance

- The release PR opener dispatches release checks before recovering a missing review request. Redundant reviewer requests no longer fail the opener, and obsolete bootstrap steps are gone. (#246)
- Fixed two recurring CI flakes by removing a race in the Windows cancellation harness and capturing macOS IPC witnesses with `log stream`. (#248)

## 0.10.0

Released 2026-12-20.

### Added

- Auth inventory negotiates `operation_facts_v1` to distinguish missing, outdated and unverifiable CLI installations. Auth operations can select a compatible user-local installation past an incompatible PATH entry. [Provider setup](docs/integration.md#sign-in-to-the-provider-cli)
- `Client.install_cli()` runs official installers on qualified x86-64 Linux systems and reports the verified destination, no change or a discovery mismatch. Check `ProviderInfo.installer` before prompting the user. An explicit executable override takes precedence and reports `update_override`. Windows and macOS otherwise report `manual_install`. Fresh install, no-change, upgrade, proxy and cancellation were verified live on Linux. [CLI installation](docs/integration.md#install-the-provider-cli)
- Claude GUI sign-in uses the CLI's browser flow on Linux and Windows. Handle the new `AuthGuiStarted` event if your auth event handler is exhaustive. Live checks covered success and cancellation on both platforms. macOS reports `unqualified_platform`. [Claude Code sign-in](docs/integration.md#claude-code-sign-in)

### Changes for consuming projects

- On Windows, the SDK now starts the core without a console when the app has none. No visible console window appeared during the live Windows GUI check.
- Restricted Claude runs on Windows accept shared temporary bases with grants to other accounts as long as those grants cannot replace entries or change permissions. Live checks passed from Windows administrator accounts.
- Claude auth status leaves `CLAUDE_CONFIG_DIR` unset for the default store. Leave the variable unset when using that store.

### Documentation

- The [Codex GUI sign-in guide](docs/integration.md#codex-device-sign-in-from-a-gui) covers device challenges, cancellation and recovery with an offline example. The live GUI smoke test is pending.

### Fixed

- Release sync runs the full CI inventory, including packaging, and publishes `ci-ok (dev)` on the bot PR's exact sync commit so GitHub can evaluate it for auto-merge. It waits for the status outside the release lock and retries once if checks fail or the status is missing.

## 0.9.0

Released 2026-12-18.

### Added

- Codex adds device-code sign-in, account status and sign-out. The sign-in stream exposes the short-lived challenge and the timeout message points to ChatGPT Security settings. Device sign-in passed live on Linux and macOS, and sign-out passed on macOS. Codex logout failed on the tested Linux profile without a Secret Service keyring. The library returned a fixed explanation for the provider's recognized failure reason. [Host authentication](https://github.com/jannikjordan/agent-subprocess/blob/v0.9.0/docs/session-contract.md#host-authentication)
- Claude Code adds account status, verified sign-out and terminal sign-in from a foreground macOS or Linux terminal or an existing Windows console. Linux requires child subreaper support. All three operations passed live on Linux. [Claude host authentication](https://github.com/jannikjordan/agent-subprocess/blob/v0.9.0/docs/verification.md#claude-host-authentication)
- Both providers add native workspace trust inspection, grant and revoke behind a host-enforced maintenance window, with a preview and explicit consent for changes. Native grant and revoke passed live for both providers on Linux, macOS and Windows, including elevated and filtered Windows tokens. Claude's configured-run trust check passed on Linux and macOS and remains unverified on Windows. [Workspace trust](https://github.com/jannikjordan/agent-subprocess/blob/v0.9.0/docs/session-contract.md#workspace-trust-operations)
- Restricted ephemeral Claude runs offer provisional opt-in `web_search` for `prompt_only` on Linux, macOS and Windows and `workspace_read` on macOS. Startup checks and runtime tool monitoring enforce the selection. These routes still need live verification. [Issue #208](https://github.com/jannikjordan/agent-subprocess/issues/208)

### Changes for consumers

- Workspace trust follows the installed CLI's profile permission model. Let the OS assign ownership and ACLs. The core follows profile and store symlinks, initializes missing stores on confirmed writes, and preserves Claude's Unix modes using Claude Code's fallback rules.
- Trust previews can return `preview_note`, and previews and verified changes can report `splits_hard_links`. Show these effects during confirmation and remove any UI or parser dependency on Windows staging diagnostics such as `staging_attempts`.
- A Codex sign-out request succeeds when the profile is already signed out. After a successful logout reply, the core briefly retries status verification. Treat an already signed-out result as success. [Issue #217](https://github.com/jannikjordan/agent-subprocess/issues/217)
- Configured Codex runs report the `workspace_untrusted` reason when the native CLI requires trust. Use that reason to direct users to workspace trust setup.
- A completed configured Codex or Claude turn can succeed with empty text, such as a tool-only turn. Use the result status to detect success and handle `protocol_error` for incomplete or ambiguous Codex answers and native Claude answer truncation. [Issue #201](https://github.com/jannikjordan/agent-subprocess/issues/201) [Pull request #210](https://github.com/jannikjordan/agent-subprocess/pull/210)

### Fixed

- Codex trust tolerates advisory App Server notifications, verifies unrelated on-disk settings, and removes trust-only project tables on revoke. Revoke checks the expected loss of inherited trust in linked checkouts within the parent and sibling readback scope.
- Claude grant previews describe inheritance by future linked checkouts. Revoke keeps the project entry, preserves unrelated store bytes and removes trust from the exact legacy backslash key on Windows. [Issue #228](https://github.com/jannikjordan/agent-subprocess/issues/228)
- Claude on Windows uses its native sibling-file replacement pattern, accepts the default temporary directory under the user's home, and refuses read-only or delete-locked stores during preview. Cleanup removes leftover staging files.
- Configured Claude runs let Claude Code resolve Anthropic profile selectors. This passed live on macOS. Restricted runs use a private, empty directory for automatic profile discovery.
- Workspace trust scope checks accept trailing backslashes in Git configuration comments.
- Restricted Codex runs refuse `web_search` before launch because the effective tool list can include local `exec`, and explicitly disable native image generation. [Issue #208](https://github.com/jannikjordan/agent-subprocess/issues/208)
- Configured Codex uses the startup deadline to verify the App Server experimental API. A stalled probe reports a timeout. [Issue #199](https://github.com/jannikjordan/agent-subprocess/issues/199)

### Documentation

- Document persistent workspace trust lock files and Claude's local policy cache.
- Record verified Linux and Windows interactive routes and native CLI handoff limits, and clarify `workspace_read` refusals, GitHub release installation and settings inherited by configured runs and chat.

## 0.8.0

Released 2026-12-17.

### Added

- Claude configured ephemeral runs support `approval_policy="auto_approve"`
  on macOS, Linux and Windows. The policy can grant one use of a forwarded
  `Read`, `Write` or `Edit` request for an eligible file inside the workspace.
  `Write` and `Edit` passed live checks with Claude Code 2.1.351 and Haiku.
  Fixtures cover forwarded `Read` requests. Other forwarded requests are
  refused. Native allow rules, hooks and plugins can act outside this approval
  flow. Use a trusted workspace and keep it stable during the run.
  [File-tool scope](https://github.com/jannikjordan/agent-subprocess/blob/v0.8.0/docs/configured-runs.md#optional-approval-policies)

### Changed

- Claude auto-approve requires the 0.8.0 core. Update the Python SDK and any
  separately installed core together. Call `list_providers(operation="run")`
  and use `ProviderInfo.feature_status()` with `operation="run"`,
  `permissions="user_cli"` and `session="ephemeral"`. Check the returned
  `auto_approve` feature before setting `approval_policy="auto_approve"`.
  With the 0.8.0 SDK and the 0.7.0 core, discovery can report the policy as
  available. The core refuses the request after SDK preflight and returns a
  `RunResult` with `status == "failed"` and `error.code == "unsupported_setting"`.
  Catch `RunSettingError` at run entry for unsupported selections. Interactive
  approval policies remain unavailable.
- Codex configured auto-approve is unavailable on macOS, Linux and Windows.
  Discovery and run preflight now give the same reason, missing native
  patch-locality proof. Continue to handle approvals manually or use
  `auto_deny` on a qualified worker. [Issue #173](https://github.com/jannikjordan/agent-subprocess/issues/173)
- The core now decides which native approval requests qualify for automatic
  grants. The Python SDK selects from the one-use choices the core offers and
  requires an offered refusal. SDKs implementing the approval protocol should
  use those choices without inferring eligibility from action previews.
- Configured runs still require workspace and CLI setup consent through
  `workspace_trusted=True`. Codex also requires the CLI to already trust the
  workspace. Claude task reports remain unavailable in every mode.
  [Workspace trust](https://github.com/jannikjordan/agent-subprocess/issues/175)
  [Claude task reports](https://github.com/jannikjordan/agent-subprocess/issues/142)
- Offline CI checks the Python SDK on Python 3.11 and 3.15.

### Fixed

- Required CLI version checks for configured runs and ephemeral chat now use
  the operation or startup deadline. They preserve timeout, cancellation and
  launch errors. Optional inventory keeps its five-second version probe and
  uses that probe's result for configured discovery without a second check.
- When a Codex store lookup fails because the home is missing, fresh operations
  now return `auth_check_failed` with sign-in instructions, including for
  ephemeral configured runs. Resume returns `session_not_found` for that
  store lookup failure.
- Configured one-turn close checks allow up to two seconds after the answer,
  within the existing deadline, for provider exit and cleanup.
- Configured Claude runs wait for pending writer verification and deferred
  frames when stdout closes early. If a valid completed turn closes stdout
  before the runner requests close, the process exit still determines whether
  the run can succeed.
- The Python SDK enforces wire decimal limits on both standard-library
  decimal backends, including the pure Python implementation.

## 0.7.0

Released 2026-12-17.

### Added

- Run one configured turn with `RunRequest(permissions="user_cli",
  workspace_trusted=True, session="ephemeral")`, loading the user's own CLI
  settings, instructions, skills, hooks, plugins and MCP servers. Ordinary
  configured runs, explicit native answer deltas and `auto_deny` are enabled
  for Claude Code and Codex on macOS, Linux and Windows, qualified with
  Claude Code 2.1.348 and codex-cli 0.178.0. Clean runs remain the default.
- Add `Session.reply()` for configured manual approvals, with bounded receipts
  settled independently of event iteration. `Client.run()` has no manual
  approval handler. Unanswered requests are denied or interrupted.
- Add keyword-only `approval_policy` to run and interactive requests and
  `approval_timeout_seconds` to run requests. Configured `auto_deny` is enabled;
  interactive policies and both providers' `auto_approve` remain disabled.
  Codex auto-grants were not qualified
  ([#173](https://github.com/jannikjordan/agent-subprocess/issues/173)); Claude
  granted network tools ([#174](https://github.com/jannikjordan/agent-subprocess/issues/174)).
- Add opt-in `list_providers(operation="run" | "interactive")` and matching
  `ProviderInfo.feature_status(operation=...)` checks using candidate facts
  and worker capabilities. Inventory collects the selected operation's help
  or fallback-version probes; synchronous feature checks never start a process.
- Add `run_user_cli` and `approval_policy` wire capabilities, and negotiate
  configured deltas independently from ordinary snapshot support.

### Changed

- Consuming projects opting into configured runs must acknowledge the workspace
  and its CLI setup. This profile adds no isolation. Native account spending
  preferences, including paid overage, remain the account owner's choice;
  API-key authentication and other inference providers are refused.
- Configured Codex requires an already trusted native workspace.
  `workspace_trusted=True` acknowledges application consent and writes no Codex
  trust entry. Establish trust in Codex before starting
  ([#175](https://github.com/jannikjordan/agent-subprocess/issues/175)).
- Check configured eligibility with `list_providers(operation="run")` followed
  by `feature_status(operation="run", permissions="user_cli")`. Handle
  `RunSettingError` at operation entry for excluded settings. Configured
  persistent runs, resume, schemas and task reports remain refused.
- SDKs implementing the wire protocol should negotiate `interactive_event_credit`
  and the terminal command barrier to avoid approval-reply stalls under
  backpressure. Older cores and SDKs retain the legacy transport behavior.
  Upgrade the Python SDK and any separately deployed core together for new
  capabilities; existing clean-run defaults are unchanged.
- Screen ordinary configured settings before launch and detect settings drift.
  Refuse settings that prevent enforcement of the requested model, effort,
  account or approval mode. Retain safe native preferences and environment
  settings; disable Claude teams and model switching for configured runs.

### Fixed

- Prevent awaited interactive replies from stalling behind lossless event
  backlogs. Register commands before pipe writes, consume receipts independently
  of iteration, and settle waiters on EOF, write failure or cancellation.
  Exhausted control buffers wait for consumer progress within the existing
  watchdog; stopped consumers still fail with `consumer_stalled`.
- Recheck approval decisions, native scope and frozen policy at native write.
  Bound refusal writes and stop granting after a refusal write fails.
  Preserve manual Codex command acceptance and denial, and classify interrupted
  configured turns as cancelled.
- Validate configured event windows before provider launch. Release terminal
  control backpressure on cancellation without retaining discarded controls.
- Fix Claude configured startup ordering, retain answer frames until init checks
  pass, and interrupt turns on model or account mismatches. Accept canonical
  model aliases and bounded display names while refusing mismatches and malformed
  metadata without exposing field values. Keep omitted effort metadata unknown.
- Screen Codex's Darwin system configuration through the fixed OS path while
  retaining user-path symlink refusals. Preserve ordinary model, effort and tier
  preferences in native requests.
- Keep configured errors within the run wire schema so workspace-trust remedies
  reach Python callers. Make policy discovery refusals match request preflight.
- Explain refused OverlayFS temporary storage in Codex structured-output errors
  when no safe schema-file base exists. The remedy is a tmpfs for `TMPDIR` or a
  native volume; verified native storage fallbacks still work.

## 0.6.0

### Upgrade: catch entry errors and coordinate Linux callers

Consuming projects should catch `RunSettingError` at operation entry for
schema, report and explicit delta requests. Linux upgrades must stop all
library operations and switch callers together for the new writer-claim
location. See the entries below for supported routes and migration details.

### Added

- Add `RunRequest.answer_deltas=False` and the `answer_deltas` wire feature.
  Explicit live deltas work for Claude on macOS (`prompt_only` and
  `workspace_read`, fresh, persistent and resume), Linux and Windows
  (`prompt_only`, fresh, persistent and resume); other routes raise
  `RunSettingError`. Clean Codex exec supplies snapshots, so explicit Codex
  delta requests are always refused. `ProviderInfo.feature_status()` covers
  deltas and combinations with schemas or reports. Default Claude streaming keeps its
  native text deltas.
- Enable live-verified Linux x64 and Windows 11 routes: structured output
  for Claude and Codex and task reports for Codex, each fresh ephemeral
  `prompt_only`.

- Add `ProviderInfo.feature_status()` and immutable `FeatureStatus` records
  for static schema, report and delta eligibility by run mode.
  The projection uses the same rules as preflight without starting a process.
- Refuse excluded schema, report or delta selections with `RunSettingError`
  at operation entry,
  before payload conversion, a handle or any core launch. Catch around
  `client.run`, `client.start` context entry or direct `Session` construction.
  Runtime refusals remain results returned by `wait()`.

- Add `RunRequest.output_schema` and `RunResult.structured_output` for
  fresh ephemeral `prompt_only` runs on macOS, verified with Claude Code
  2.1.347 and codex-cli 0.177.4. Invalid final objects report
  `output_invalid`. Python raises `RunSettingError` on a refused schema setting.
- Add `RunRequest.reports` with `ReportSpec` and `ReportType`, and typed
  `report` events carrying a `TaskReport`, for fresh ephemeral
  `prompt_only` Codex runs on macOS, verified with codex-cli 0.177.4.
  Claude Code task reports do not work and remain refused on every route
  ([#142](https://github.com/jannikjordan/agent-subprocess/issues/142)).
  Other report requests raise `RunSettingError` before any CLI starts.

- Verify persistent Claude Code handoff from Python to the native terminal
  UI and back, keeping the same native session ID without a fork. The
  workspace must already be trusted in the terminal UI.
  [Handoff evidence](docs/verification.md#claude-code-terminal-handoff)

- The `analysis_job` and `stream_run` examples now refuse schema-valid
  results the application did not authorize, show task reports as
  unverified without acting on them, and use `answer_deltas`,
  `RunSettingError` and `ProviderInfo.feature_status()`.

### Fixed

- Retry failed Windows job termination while draining pending pipe reads.
  Contained writers are stopped when termination becomes available again,
  so completed results and missing-terminal errors need not wait for the
  operation deadline after a temporary cleanup failure.

- On Windows, keep draining CLI output while an IOCP read completion is pending.
  A pending read no longer starts the cleanup idle timer and discards buffered
  help or account status under load. EOF, cancellation or the operation deadline
  ends the drain. An external writer can therefore delay delivery until the
  deadline. Probes requiring complete output and runs missing a terminal result
  report `timeout` instead of an early open-stream `protocol_error`; a terminal
  result completed in time can still stand.

- Keep valid CLIs in discovery on slow hosts by restarting the post-exit
  drain grace on output consumption and starting it only after unfinished
  readers have observed no available output after exit. On Unix, silent external
  pipe holders still get the bounded open-stream error.

- Move Linux writer claims to `<account-home>/.agent-subprocess/claims` so
  persistent resume works with untouched 0775 `.local/state` ancestors.
  The OS account database selects the home, ignoring `HOME` and XDG overrides.
  Ownership, symlink, ancestry and ACL-mask checks remain enforced, with 0700
  claim directories and empty 0600 files. Unsafe paths return `core_error`;
  stop operations before repairing them. Upgrade or rollback from the old
  layout (0.5.0 and 0.5.1) requires stopping all library operations for the
  account, including fresh interactive sessions, and switching all callers
  together. Empty locks need no transfer; native IDs and provider stores are
  unchanged. NFS homes assume trusted administration and working `flock`,
  without a cross-host guarantee.

- Reject repeated recognized run fields before selector and mode validation,
  including a failed numeric decode followed by a valid replacement.

- Preserve run selector errors for out-of-range JSON numbers before any CLI starts.

- Accept newer stable CLI releases for ephemeral interactive sessions.
  The minimums are Claude Code 2.1.346 and Codex CLI 0.177.4.
- Keep the Python asyncio loop responsive while the SDK prepares a request,
  checks the core executable and starts the core process. The process owner
  cleans up a late launch even after startup exceeds the watchdog.
- Fix intermittent rejection of interactive follow-up messages sent
  immediately after `turn_finished`.
- Give interactive providers the remaining grace period to exit after stdin
  closes on explicit or idle session close.

## 0.5.1

### Release scope

- **Elevated permission modes.** Interactive sessions in Python accept
  `auto_review` and `full_access` for Claude Code and Codex. Release cores
  list `interactive_auto_review` and `interactive_full_access` in provider
  inventory. The library adds no isolation in these modes; see the entries
  below.
- **macOS.** Release builds and wheels cover Apple Silicon only.

### Added

- Enable interactive `auto_review` and `full_access` for Claude Code and
  Codex, verified on Claude Code 2.1.346 and Codex CLI 0.177.4. The library
  adds no isolation in either mode. The app supplies any independent
  isolation it needs. Codex `auto_review` still uses Codex's own
  `workspace-write` sandbox. Codex `full_access` disables Codex's sandbox.
- Add `scripts/live-elevated-direct` to verify elevated Claude Code and
  Codex sessions on macOS through the Python SDK. `isolation=none` records
  that the runner adds no isolation. The Codex auto-review row still uses
  Codex's native `workspace-write` sandbox.
- Add maintainer tooling for sandboxed elevated checks: `scripts/live-run`
  (`start --elevated`), `scripts/live-elevated` (with `--dry-run` for fake
  CLIs) and `scripts/live-claude-probe` for Claude Code sandbox diagnostics.
  See each script's `--help` and [verification](docs/verification.md).
- Add ephemeral interactive sessions in the Python SDK with
  `SessionRequest(session="ephemeral")`. Verified on Claude Code 2.1.346
  and Codex CLI 0.177.4.

### Changed

- macOS CI and release smoke tests run only on macOS 26 (Apple Silicon).
- Unpickling a `SessionRequest` from 0.5.0 restores `session="persistent"`.

### Removed

- macOS Intel (x86_64) core builds and Python wheels are no longer published.
  macOS releases support Apple Silicon only.
- The core no longer discovers the Codex npm package's native binary on
  Intel macOS. With a source-built core, use an absolute path in
  `executables` to select the binary. [Binary discovery](docs/providers.md#binary-discovery)

## 0.5.0

### Release scope

- **Claude Code.** Python supports persistent one-shot runs and resume, plus
  interactive chat in `ask`, `accept_edits` and `plan`. Native terminal
  handoff is not verified live. Claude does not offer `allow_for_session` in
  this release. Plan updates from TodoWrite and task tools have fake CLI
  coverage only, and live Bash approval was not established.
- **Codex.** Python supports persistent one-shot runs and resume, plus
  interactive chat in `ask`, `accept_edits` and `plan`. Two-way handoff with
  the native terminal UI passed the live check on Codex CLI 0.175.0. The
  check on 0.177.0 verified handoff via `codex exec resume`, and the terminal
  UI rerun was inconclusive. Interactive chat streams answer deltas.
  Restricted runs still use `codex exec` and emit complete answer messages.
  Interactive plan notifications have fake CLI coverage only. Standalone
  permission requests, file approvals with a non-null `grant_root`, and
  network escalation were not verified live.
- Both providers exclude `auto_review` and `full_access` from release
  inventory and refuse them with `unsupported_setting`. Fake CLI tests cover
  all four provider/mode pairs. Live checks remain unverified because the
  test host lacked authorized controls for per-process credential isolation
  and confirmation of descendant exit.
- Final JSON Schema output and opt-in task reports remain paused until after
  0.5.0 for both providers, including reports on Codex resume.
  Interactive input is text only. Resume does not restore the transcript,
  and follow-up messages must wait for the active turn to finish. The SDK
  has no API to list native sessions.

### Integration changes

- Update the Python SDK and any separately deployed core together. On older
  cores, persistent runs fail with `core_error` and interactive opens fail
  with `unsupported_setting`. Remove any arguments from custom core launchers.
- Pickled `RunRequest` and `ProviderInfo` objects from 0.4.0 are incompatible
  with 0.5.0. Rebuild queued requests from saved fields and refresh cached
  inventory when upgrading.
- Bind each saved session ID to its user, provider, account and workspace.
  Handle `session_not_found` and `session_busy` on resume. For a fresh Codex
  chat, wait for a completed turn before offering Resume. Restricted Codex
  resume was verified for library-created sessions. It remains unverified
  whether reapplying restrictions overrides a wider sandbox saved by another
  client.
- Check `ProviderInfo.features` for `interactive` before offering chat.
  Have the user approve the workspace before setting `workspace_trusted=True`.
  Interactive `user_cli` sessions load the provider's user configuration and
  applicable workspace configuration, including hooks and MCP servers.
  Restricted runs use launch settings that suppress inherited hooks and MCP
  servers. Get consent before enabling `trust_workspace` for an undecided
  Codex workspace, since a write-capable session can record trust in Codex's
  configuration. Present only the decisions offered on each approval request.
  [Python session contract](docs/session-contract.md)

### Added

- Python can open interactive Claude Code and Codex sessions with `Client.open_session`.
  The session exposes typed events and commands for turns, approvals,
  interruption, titles, approval modes, close and resume. See the
  [Python session contract](docs/session-contract.md#interactive-sessions).

- Protocol 1 defines `auto_review` and `full_access`, per-request
  full-access acknowledgement, and approval review events.
- Every Claude interactive session resume requires a matching mode report
  before the first prompt.
- Codex attests local workspace roots and legacy permissions before the
  first turn, drains on settings drift, and offers single-use command
  acceptance for complete previews. The live `ask` cold-resume check
  passed on Codex CLI 0.177.0.
- The [console chat example](examples/python/assistant_sidebar/README.md)
  streams answers and tool activity, shows approval scope, and resumes by ID.
- Persistent resumes and interactive sessions share a per-user writer claim
  keyed by provider, store directory identity and native session ID.
  A competing library operation receives `session_busy`. Cleanup releases
  the claim before `finished`.
- The interactive core validates approval replies and denies
  outstanding requests during shutdown. Command results take priority
  over queued events, and the core holds one unwritten turn completion
  at a time. Conformance cases cover these rules under backpressure.
- Protocol 1 defines the opt-in `interactive` feature on the wire: the
  `open_session` frame, the session commands
  with one `command_result` each, `session_event` kinds with per-kind
  approval rules, a session `finished`, session error codes with a typed
  `reason`, and the backpressure and draining rules in `docs/protocol.md`.
  Run and inventory errors omit `reason`.
  `protocol/conformance/codec` holds the first common codec vectors, and
  `scripts/gen_protocol_tables.py` generates the Python SDK's
  wire tables from the schemas, with a drift test.
- The fake CLI scripts interactive sessions. A `session` section runs the
  Claude stream-json mode or the Codex App Server mode with one engine.
  Scripts consume frames in wire
  order (`expect`, exact matching, `defer` for input a CLI queues),
  capture values, send recorded frame templates (Claude Code 2.1.340,
  codex-cli 0.175.0), and can stop reading for backpressure tests. The fake
  records every frame it receives and each step, fails on input the script
  never consumed, bounds every wait, and records `completed` only when the
  script ran to its end. An `agents` section answers `claude agents --json`.
- The conformance suite gains the interactive case format
  (`session-case.schema.json`): `session` cases driven through the public
  session API against a scripted adapter, raw `frames` cases for the wire
  rules, and the first cases for turns, approvals, close and
  backpressure. Python runs the shared session cases in the debug suite.
  `docs/sdk-conformance.md` starts the SDK runner contract,
  `protocol/conformance/runner.json` holds the shared runner constants the
  runners read, and `protocol/conformance/core-features.json` lists the
  features each core build must advertise, so a core cannot skip a
  shipped feature's cases by no longer listing it; its test seam features
  put a case in the release skip set, as test hooks do.
- The core lists the request features it implements in `hello.features`.
  The Python SDK returns `core_error` before writing a `run` request that
  opts into an unadvertised feature. A valid interactive open returns
  `unsupported_setting` if the core does not advertise `interactive`.
  The SDK also rejects unsolicited run opt-in values (`report` events,
  `structured_output`, the `output_invalid` and `session_not_found` codes)
  as `core_error`. Conformance cases can declare `requires`. The Python
  runner skips cases with unsupported features and lists them by name.
  `sdks/python/tests/make_api_snapshot.py`
  regenerates the public API snapshot, and its test names added, removed and
  changed members separately.
- The core implements the opt-in `session` feature and lists it in
  `hello.features`. `run.session` is `ephemeral` (the default, unchanged
  provider arguments) or `persistent`, which lets the CLI keep the session;
  `run.resume_session_id` continues one by its lowercase UUID, with the
  same restrictions as a fresh run. For Codex this is verified only for
  sessions the library created; whether the re-sent restrictions override
  a wider sandbox saved by another client is not proven. When the provider
  reports at startup that it has no session with that ID, the run ends
  `failed` with the new `session_not_found` code. Each provider is enabled
  by a recorded live check.
- Python `RunRequest` gains `session` (`"ephemeral"` by default or
  `"persistent"`) and `resume_session_id` (hidden from `repr`), and the
  package exports `SessionMode`, so an application can continue a
  conversation: run with `session="persistent"`, keep the result's
  `native_session_id`, and pass it back with the next prompt. The
  application decides which stored ID a user may resume (see
  `docs/session-contract.md`). A core without the `session` feature fails
  a persistent or resume request with `core_error` before any provider
  starts; an explicit `session="ephemeral"` is not sent and still works.

### Changed

- A release core refuses command-line arguments: started with any, it
  writes one line to stderr and exits with status 2 before `hello`. The
  release staging checks this on every target. Debug builds do the same,
  except for a discovery probe that the conformance runners use to prove
  discovery stays confined.

### Fixed

- Codex accepts the `emittedAtMs` timestamp on App Server notifications
  sent by CLI 0.177.0, including during interactive startup.
- Claude interactive sessions can change approval modes without an explicit
  effort setting when the CLI omits it from the startup report. A report that
  conflicts with an explicit effort fails attestation.
- Interrupting Claude during text generation now ends the turn as
  `interrupted`.

## 0.4.0

The Rust core now runs every operation. Consuming projects have to adapt:

- Install the release wheel for your platform. It bundles the core.
- A source, Git or sdist install has no core. Operations return `core_error`
  until `AGENT_SUBPROCESS_CORE_PATH` names a built one.
- Handle the `core_error` code.
- To roll back, pin `v0.3.0`, the last pure Python release.

### Changed

- Run every Python operation on the bundled `agent-subprocess-core`
  through protocol version 1. The pure Python provider runtime is
  removed; the public API is unchanged. Results now report `core_error`
  when the core is missing, breaks the protocol or misses the 30 s
  watchdog. `AGENT_SUBPROCESS_CORE_PATH` names a built core instead of
  the bundled one; an empty or relative value raises `ValueError`. A
  relative or empty `cwd` resolves against the host's working directory.
  The core process has one owner from launch until it is reaped and its
  pipes are closed, an SDK thread that reaps it whether or not the event
  loop still runs and closes the pipes of a loop the caller closed. After a
  watchdog expiry on POSIX, cleanup stays with the core and is not
  awaited, and no operation state stays alive. On Windows the SDK kills
  the core at expiry and waits for the exit; a core the OS refuses to
  kill is left to its owner thread as on POSIX. Requests the wire
  cannot carry settle before the core starts; an unknown provider and a
  permission profile that is not text stay `unsupported_setting`, and a
  directly built `Session` still resolves a relative program against the
  host's working directory when its operation is prepared. A valid
  `finished` returns while the core may
  still be exiting. A shut-down event loop counts as a cancel: the SDK
  serves the core until it exits or the watchdog expires, and a session
  nobody awaited still publishes its result. The SDK sends the budget left at
  its write, and the core counts it from the receipt of the complete
  request frame, so only pipe transit goes uncounted. A request still
  being written at the deadline is aborted, and a request whose budget ran
  out in transit times out before any setting is checked. A run whose CLI
  exited and sent its terminal record within the budget succeeds even when
  its cleanup ends past the deadline.
  The core's own output cap can give
  `stream_truncated` while the SDK queue has room.
- Move the Python package to `sdks/python`. Git installs of revisions
  that contain `sdks/python/pyproject.toml` need `#subdirectory=sdks/python`
  in the URL.
- Install from a release wheel to get the core. Download the wheel for your
  platform, check it against `SHA256SUMS` and install the file, for example
  on macOS arm64:
  `python -m pip install ./agent_subprocess-0.4.0-py3-none-macosx_11_0_arm64.whl`.
  A source, Git or sdist install has no core: operations that need it return
  `core_error` until `AGENT_SUBPROCESS_CORE_PATH` names a built one, and
  invalid requests keep their documented errors. `v0.3.0` is the pure Python
  rollback pin.
- A terminal Ctrl-C reaches only the host process, whose cancellation closes
  the run. When the host process dies, the core stops the provider processes.
  On macOS and Linux, killing the core itself can leave some of them running;
  see `docs/providers.md`.
- Move the offline example to `examples/python/analysis_job` and add a
  streaming example in `examples/python/stream_run`.
- Accept any installed Codex and Claude Code version. Exact version checks are
  replaced by a check that each CLI's help declares the options the operation
  passes. A CLI without them reports `unsupported_setting` with their names.
  See `docs/providers.md` for what this check does not detect.
- Run `codex exec` with `--strict-config`.
- Pass Codex settings with `--config` instead of `-c`.
- Report `permission_denied`, not `cli_missing`, when discovery finds only a
  CLI the host refuses to launch, also behind the Windows bootstrap, and
  prefer that denial over other launch errors.
- Read `--version` only for the provider inventory, after the other checks and
  for at most 5 seconds. Runs no longer probe it.
- Deny the temporary directories in the Codex `workspace_read` profile, except
  for a workspace inside them.
- Remove `cli_versions` from the protocol's `hello` message. This is a change
  before the first release of protocol version 1.

### Added

- Specify version 1 of the core wire protocol in `docs/protocol.md`, with
  JSON Schemas for every message in `protocol/schema`. The protocol adds
  the `core_error` code.
- Add a shared conformance suite in `protocol/conformance` and a Rust fake
  CLI in `core/crates/fake-cli`. The Python test suite runs the cases that
  apply to its host against the current package; the process cases need
  the fake CLI, built with cargo or named by `AGENT_SUBPROCESS_FAKE_CLI`,
  and are skipped without it. Release checks now run the core tests and
  the conformance cases on pull requests into `dev` and `main`.
- Add the `agent-subprocess-core` binary in `core/crates/core`. It speaks
  protocol version 1 and matches the Python package's adapters, discovery,
  subscription checks and process cleanup. Its tests
  run the conformance cases and fault tests on Linux, macOS and Windows.
  The fake CLI can run `before` steps in account probes.
- Build release assets for six targets: macOS arm64 and x64, Linux x64 and
  arm64 (static musl) and Windows x64 and arm64. Each Python wheel bundles
  the core at `agent_subprocess/_core/`. Smoke tests install each wheel on a clean runner of
  its platform and run the conformance cases against the bundled core.
  Releases attach the wheels, the sdist, the cores and `SHA256SUMS`, and
  become public only after every uploaded file matches by SHA-256. The
  sdist leaves out the repository tests. A
  manual run of the release workflow is a dry run.

### Fixed

- Pass `--ignore-rules` to every `codex exec` launch. With only
  `--ignore-user-config`, Codex still loaded user and project execpolicy
  `.rules` files, whose allow rules could run a command outside the sandbox
  without approval. A Codex CLI without the option is refused as
  `unsupported_setting`.
- Pin `chatgpt_base_url` and `openai_base_url` on every Codex launch, and
  turn off API-key model discovery in the account probe. The probe reads
  the user's Codex home, whose configuration could otherwise send the
  account's credentials to another endpoint.
- Accept a run's output only until its deadline, checked by the clock.
  When a descendant held the CLI's output open after the CLI exited, the
  core kept decoding during cleanup, so a terminal record sent after the
  deadline could turn the run into a success. A terminal result completed
  in time now stands when the drain reaches the deadline or the stream is
  left open. The Python package reported `timeout` when the deadline came
  first and `protocol_error` when both grace periods ran out first.
- Report the real outcome when a CLI exits at once after an answer overflow.
  On macOS, stopping the exited process group raised a permission error that
  surfaced as `permission_denied`. The core owns the provider process group:
  it reaps the group leader only after cleanup, so the group ID cannot be
  reused while it is signalled, and it retries a forced stop until the group
  is confirmed gone. A host whose process table it cannot read fails with
  `provider_error` before any CLI starts.
- Count an exit status above 255 by its low byte on macOS, as `waitpid` and Linux report it.
- Match the Python runtime in the core where it differed:
  - Environment values that are not UTF-8 are kept for discovery and the
    CLI's environment. One such entry no longer drops the whole `PATH`.
  - Without `HOME`, the Codex project-config check finds the home
    directory in the user database.
  - A stale temporary-directory variable no longer blocks every run and
    inventory. The probe directory goes to the first of `TMPDIR`, `TEMP`,
    `TMP`, the platform defaults and the current directory that can hold
    files, as with Python's `tempfile`. It is private to the user, also on
    Windows, and cleanup removes only the directory the core created. Codex
    probes skip a directory whose path is not valid Unicode.
  - Claude reset times with ISO week dates or fractional UTC offsets keep
    their `resets_at`.
  - Deeply nested members that the core ignores in native events and in
    account and usage replies no longer fail a run or a probe.
  - A usage count that is not a whole number drops only that count; `-0`
    counts as 0.
  - Accepted difference: the core leaves usage counts above 2^64-1 out of
    `usage`, as the protocol's count limit requires. The Python runtime
    reported them.
  - Accepted difference: Codex runs in a workspace whose path is not valid
    Unicode fail with `unsupported_setting`, since Codex settings cannot
    name it. The Python runtime passed a changed path.

## 0.3.0

- Rename the Python distribution to `agent-subprocess` and the import to
  `agent_subprocess`. Update dependency declarations and imports when
  upgrading from an earlier release.
- Publish the library and documentation under the MIT license.
- Add a one-command offline example and guides for people and agents
  integrating the library.

## 0.2.1

- Publish a GitHub source tag and release notes automatically after an
  approved version bump reaches `main`.
- This first tagged release includes cross-platform CLI discovery,
  subscription checks, provider inventory and the offline example.

## 0.2.0

- Discover supported Codex and Claude Code installations through PATH and
  known native, Homebrew, WinGet, npm and macOS desktop layouts.
- Check subscription sign-in before sending a prompt. Distinguish missing
  sign-in, unsupported account types and unavailable status.
- Report installed CLI paths, versions, sign-in state and available quota
  windows through `Client.list_providers()`.
- Run Python sessions on Windows with a Win32 Job Object for process-tree
  cleanup. Prompt files and offline examples work on macOS, Windows and Linux.

## 0.1.0

- Run pinned Codex and Claude Code CLIs from Python on macOS and Linux.
- Stream activity and answer updates, wait for the terminal result, and
  cancel or time out a run.
- Support inline and file-backed prompts, with `workspace_read` on verified
  macOS CLI versions. Include an offline integration example.
