# Local calls only

Keep every operation of the library on this computer: no remote control, no background or cloud work, no hooks or connectors of the account. This page lists what the mode offers, what your host must own and what it cannot promise.

## What your host must own

The library cannot protect itself from someone who controls what it runs. The administrator must own and protect:

- the core and the provider programs, with their folders
- the environment the core starts in
- the policy file

The core does not check who owns a program. Discovery also finds programs in the person's own folder, so a person who can write there decides what runs.

The app's own tool servers are programs of the application too. The core starts them, but does not check what they do or send.

`local_only_status()` therefore lists program ownership as not checked. Give the application's users separate system accounts and no shell, if they must not start programs of their own.

## Turn it on

| Way | Effect |
| --- | --- |
| `Client(local_only=True)` | Turns the mode on for this client. No parameter, variable or setting turns it off again |
| `Client(require_local_only=True)` | Refuses every start unless the host's policy file turned the mode on (`local_only_required`) |
| Policy file | Turns the mode on for every client of the host, older SDKs included |

The policy file and the client add up, and the stricter wins. The file holds exactly one key, `local_only = true` or `local_only = false`:

| System | File |
| --- | --- |
| Linux | `/etc/agent-subprocess/policy.toml` |
| macOS | `/private/etc/agent-subprocess/policy.toml` |
| Windows | None yet. `local_only=True` is refused (`local_only_refused`), `require_local_only=True` too (`local_only_required`) |

The core reads the file at every start. It walks from `/` without following links. Every folder and the file must be owned by root and closed to writes of others, ACLs included.

With the mode on, the policy location must be on ext4, btrfs, xfs, tmpfs or an overlay on Linux, or on APFS or HFS on macOS. Elsewhere a policy file or a client option gives `policy_invalid`, and a host with neither is not affected.

A file that is there and unreadable, damaged, linked twice, not a plain file, owned by someone else or writable for others refuses every start with `policy_invalid`.

Without one of the two options, a host without an `agent-subprocess` folder there is not affected, whatever the folders above look like.

With an option, or with a folder that exists or cannot be looked at, every folder on the way must pass the checks above. Only then does a missing file mean that there is no policy.

`await client.local_only_status()` reads the current state: whether the mode is on and whether the policy or the client turned it on.

It has one row per function: closed by a switch, closed because no call starts it, or not checked. With the mode off it claims nothing as closed. A switch is checked at every run, before the prompt.

## What the mode offers

| Call | In the mode |
| --- | --- |
| Claude `prompt_only` and `workspace_read` runs, resume and [`compact()`](requests.md#compact-a-restricted-chat) of chats the mode started, app tools | Offered, with text, resume, answer deltas, output schema, reports, turn limits, run usage, tool inventory report, usage guard. The app's tool servers are not checked |
| Codex `prompt_only` runs, fresh and persistent, resume and [`compact()`](requests.md#compact-a-restricted-chat) of chats the mode started | Offered, with text, answer deltas, output schema, run usage and usage guard |
| Codex `workspace_read` and app tools, reports, turn limits | Refused |
| Claude and Codex status, usage and model reading, sign-out | Offered |
| Sign-in: `code`, `gui` and `terminal` for Claude, `device` for Codex | Offered, see [Sign-in](#sign-in) |
| Claude and Codex update check and update | Offered, see [Updates](#updates) |
| [Self test](self-test.md) | Offered, for the features that the runs above offer |
| Codex [`delete_chat()` and `archive_chat()`](delete-chats.md) of chats the mode started | Offered, without a prompt |
| Interactive chats and `user_cli` runs | Refused |
| Images, image generation, web search and other provider tools | Refused |
| Workspace trust changes, CLI install, other sign-in methods | Refused |
| An `executable` with extra arguments | Refused |
| A route that is not listed | Refused |

A refusal has the code `local_only_refused` and names the function and the rule. A function or option that the mode does not offer is refused before any process starts, with the first reason that `feature_status` gives.

What only the CLI or the account can tell is refused by the proof, after a process has started. A run then sends no prompt, or fails if the report comes later.

A run row also refuses a listed plan that the mode refuses. An open row lists `local_only` in `deferred_checks`, because the start still checks what the question does not tell: the plan and extra `executable` arguments.

A stored answer, such as a listed `ProviderInfo`, is a snapshot: the start decides again. A listing reports installing as refused with the reason `local_only` and checks no prerequisite.

Only personal Claude plans run in the mode. Organization settings can override the library's switches and run a hook while the CLI starts, so Team and Enterprise accounts are refused.

For Codex the plan's name is not looked at. A run is refused when Codex reports any managed requirement or a configuration layer the mode does not know, so an account or a computer with managed settings is refused.

## Codex

A Codex run gets an App Server thread without an environment. There is no place to run a command or change a file.

A run or account call with Codex does not start on a computer with a managed Codex configuration file, because that wins over the switches. This is `/etc/codex/managed_config.toml`, and on macOS a managed preference file of `com.openai.codex`.

Nothing of Codex starts while there is a `.env` in the Codex account folder: `CODEX_HOME`, else `.codex` in your home folder.

- This refuses runs, account calls, model reading and version checks.
- Codex loads that file before anything else. Its lines can set `PATH`, proxies and certificate files, which the core otherwise keeps under control.
- The core never reads the file and looks again before each start.
- A file, a folder, any link and a path that cannot be looked at count, so remove or rename it.
- Codex does not load a `.env` of the workspace or working directory.

Before the thread opens, Codex reports the account folder it uses, its configuration layers, settings and managed requirements. Then it reports features and MCP servers. A report that is missing or not as the mode set it keeps the prompt back.

- Every feature that starts a process, loads code or connects elsewhere is off, and Codex has to report it. A CLI that does not know or report one of these switches is refused, and the refusal names the switch.
- Features that only shape the prompt or the display are switched off for the thread. Codex may leave them out of its report, but not show one as on. Any other feature may be on only where Codex has it on by default.
- MCP servers of your configuration are switched off for the thread.
- The `AGENTS.md` and `AGENTS.override.md` of the account folder are loaded, as in other restricted runs. Claude does not load `CLAUDE.md` in its restricted runs. Any other instruction file refuses the run.
- The kept chat has to lie in the folder that `sessions` of the account folder leads to, which may be your own link. The Codex database has to lie in the account folder.
- Settings of your `config.toml` that replace Codex's instructions or model list refuse the run.
- The model may still be offered Codex's code tool. It is switched off and answers every call with a refusal, so it runs no code, starts no process and reaches no file or network. Such a call is not listed in the run's events.
- A system proxy of the computer and `HTTPS_PROXY` keep working.
- The App Server that performs an account call reports first that it has no managed requirements. An account call has no proof of settings and features.

## Sign-in

Every Claude sign-in starts the CLI with the switches of the mode, after the same check of the managed settings and of the cached organization settings.

The browser that a sign-in opens is your own program. The library neither checks it nor what it sends.

## Updates

`check_cli_update` and `update_cli` work in the mode for Claude and Codex. For both:

- The updater, every probe and the reading of the release source get one closed environment, bound to the account folder of the call. The host's proxy variables stay in it.
- From before the updater to the end of the proof, the update holds the account's sign-in claim. A sign-in or sign-out of this library gets `auth_busy` then, and an update gets it during one.
- An app whose SDK cannot read [the check of the new version](installers.md#check-of-the-new-version) is refused for an update.
- After an update the new version has to show that it is closed, without a prompt and without a model call. A contradiction gives `check.status` `unfit`, anything else that stops the proof gives `unproven`.
- The vendor's installer is trusted code. The mode closes what it starts with, not what it does.

### Codex

- The check starts no updater. The only start of the CLI is `--version`, after the same look for a
  managed Codex configuration and a `.env` file as a run. A Codex that is too old for a run can be
  checked and updated.
- The update needs the official launcher `~/.local/bin/codex`. Another one is refused before the updater.
- The update is refused before the updater where neither `/usr/bin` nor `/bin` can run `sh` or
  `curl`, or where the launcher folder's path holds a colon.
- The updater gets no `CODEX_` variable of the installer, such as `CODEX_RELEASE` or `CODEX_INSTALL_DIR`. Its `PATH` holds the system's program folders and the launcher's folder.
- The `curl` of the installer reads an empty `.curlrc` of a private folder, not yours.
- `codex update` reads no configuration, so no switch of the mode reaches it. It leaves a running Codex daemon alone.
- The proof starts the App Server of the new version and reads what a run reads before its prompt: configuration, requirements, the thread, its features and MCP servers.
- Signed out is allowed. No account and no model list is read. The proof still contacts the vendor, as a start of the App Server does, and writes Codex's databases where your Codex settings put them.
- `unproven` also covers a requirement, a configuration layer or a feature of your computer or account.
- A program of the same user can put a file in the account folder between the check and the start.
- A real update ran closed on Linux and macOS, signed out: planted programs, `curl` settings and
  installer variables had no effect, and a running daemon kept its process. An update with a
  signed-in account has not been shown.

### Claude

The rest of this section is about Claude.

- Every start of the CLI uses an empty Anthropic profile, as runs do.
- The version and help probes of the mode read no settings source either. A version that does not
  know that option is refused, and after an update it is `unfit`.
- The updater starts with `--restricted`, no settings source and the mode's switches, so hooks, variables, servers and plugins of the person's settings do not reach it.
- Before the updater starts, the account and plan are read as for a run. A plan the mode does not
  offer, or one that cannot be told, gives `local_only_refused`. Signed out is allowed.
- The reason: organization settings may reach a process that starts signed in. Whether the updater
  fetches them is not measured.
- The update channel and the minimum version still apply. The library reads them from the person's `settings.json` and passes them on. A value it cannot read refuses the call, and so does a managed source that sets either.
- `DISABLE_UPDATES` in the person's `env`, in a managed `env` or in the environment of the call
  reaches the updater, as without the mode, and `check_cli_update` says
  `updates_disabled` in `reason`.
- A managed source may set `DISABLE_UPDATES` only to `1`, `true`, `yes` or `on`. Any other value
  refuses the call.
- The person's `DISABLE_AUTOUPDATER` and `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` are not
  inherited. The closed environment sets the second itself. Both stop only background updates.
- The person's settings are not changed.
- The proof reads the new version's setup, its settings and its MCP servers.
- That proof starts a process only where a Pro or Max plan is signed in. Otherwise, signed out included, the status is `unproven`.
- A refusal that comes after the updater ran names the version from before in `before`.

This has not been shown with a signed-in account, for either provider: that the updater and the processes it starts stay closed during a real update.

## Resume

The mode resumes only a chat that it started itself. When a persistent run in the mode succeeds, the core keeps an entry beside its session claims: provider, account folder, workspace, permissions and session ID, never any content.

A persistent run needs an existing account folder, which a signed-in account has. A resume needs the same values, and they are checked again before the process starts and before the prompt goes out.

A chat from before, from another tool or without the mode is refused with `local_only_refused`, and so is one whose first run failed or was stopped. An entry lasts as long as the claims do.

A persistent run or chat without the mode that continues such a chat removes its entry before the prompt. It fails if the entry cannot be removed. Another tool that continues the chat is not detected.

`compact()` rewrites the stored chat, so the core removes the entry before the process starts.

If the entry cannot be removed, nothing starts and the run fails with `core_error`. It is then emptied where that works, so the chat cannot be resumed in the mode.

- The entry is written again once every process has ended, also after a stop, a timeout or a failed compaction. The chat can then be continued, and every resume proves itself again.
- After a stop or a failure it is open whether the chat was shortened.
- The entry stays away if the CLI contradicted the proof, before or after the command went out. A missing or late answer keeps it.
- It also stays away if a process did not end or the core did not live to see the end.

A chat whose entry could not be written answers normally and cannot be resumed in the mode. Where `compact()` cannot write it again, the core says so in its log.

The entry keeps foreign sessions out. It is no protection against code that runs as the same user.

## Limits

- A daemon or a remote control that you or another program started as the same user is neither stopped nor searched.
- On macOS, a helper process that detaches completely cannot be proven ended.
- The guarantee covers the functions listed here as they were qualified. A newer CLI that does not give the proof the mode needs is refused.
- A core that predates the mode refuses a client that sets one of the options.
- Before each start of Claude Code the library reads the organization cache and the managed settings, and checks them again. Before each start of Codex it looks for `.env` in the account folder.
- A write by the same user between such a check and the CLI's own read is not detected, so a program of that user can still put a `.env` there.
- Account calls (status, usage, models, sign-out, sign-in) have the check before the start, but not the proof that a run gives before its prompt.
- A report that contradicts the proof fails the run and keeps no entry. The entry goes the moment the report is read. If it cannot be removed it is emptied and resumes nothing.
- A reply that only leaves out a part of the proof fails the run too, but says nothing against the chat: its entry stays.
- If it can be neither removed nor emptied, the run says that it could not be taken back.
- A run succeeds, and keeps an entry, only when both outputs of the CLI were read to their end.
- An answer of Codex about the turn before the prompt was written is a contradiction.
- Claude Code reports its built-in tools only after the prompt. An unasked tool ends the run before any answer is passed on.
- The administrator's managed settings pass only where they repeat a switch, are stricter or are harmless.
- A `managed-mcp.json` is refused, because Claude Code does not combine it with this mode.
